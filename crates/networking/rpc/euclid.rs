//! Asks the market maker Euclid for signed orders (`--quote.euclid`).
//!
//! `GET /levels` shows its prices to everybody. `POST /firm` answers with a call that fills an order
//! of 1inch's fifth router, good for one trade and about half a minute. No account is needed. What
//! the calls take and give was learned from the service itself, and the order from 1inch's contract.

use bytes::Bytes;
use ethrex_common::{Address, H160, U256};
use ethrex_quote_engine::{MakerByRequest, Request, Signed};
use serde::Deserialize;
use serde_json::json;
use std::{
    sync::{Mutex, TryLockError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::runtime::Handle;
use tracing::debug;

const TIMEOUT: Duration = Duration::from_millis(1_500);
/// Prices this old are asked for again.
const FRESH: Duration = Duration::from_secs(1);
/// Orders are asked for one at a time, and this long apart, however many swaps want one.
const APART: Duration = Duration::from_millis(200);
/// An order has to stay good for a block at least, in seconds.
const LEAST: u64 = 12;
/// Far more than it sends.
const MAX_ANSWER: usize = 1 << 20;
/// 1inch's fifth aggregation router, which holds the money of nobody but takes that of those who
/// approved it. It fills this one sort of order here.
const FILLER: Address = H160([
    0x11, 0x11, 0x11, 0x12, 0x54, 0xee, 0xb2, 0x54, 0x77, 0xb6, 0x8f, 0xb8, 0x5e, 0xd9, 0x29, 0xf7,
    0x3a, 0x96, 0x05, 0x82,
]);
/// Selector of `fillOrderRFQTo((uint256,address,address,address,address,uint256,uint256),bytes,
/// uint256,address)`.
const FILL: [u8; 4] = [0x5a, 0x09, 0x98, 0x43];
/// Words in such a call: the order, where the signature starts, the amount, who gets the output, and
/// the signature's length and 65 bytes.
const WORDS: usize = 14;
/// The mainnet.
const CHAIN: u64 = 1;

#[derive(Debug, Deserialize)]
struct Levels {
    chain_id: u64,
    pairs: Vec<Pair>,
}

/// Prices are of a whole base token in quote tokens, and sizes in whole base tokens, best first.
#[derive(Clone, Debug, Deserialize)]
struct Pair {
    base_address: Address,
    quote_address: Address,
    bids: Vec<[String; 2]>,
    asks: Vec<[String; 2]>,
}

#[derive(Debug, Deserialize)]
struct Firm {
    tx_to: Address,
    calldata: String,
}

pub struct Euclid {
    url: String,
    client: reqwest::Client,
    runtime: Handle,
    pairs: Mutex<Option<(Instant, Vec<Pair>)>>,
    /// When it was last asked to sign. Held while it is.
    signed: Mutex<Option<Instant>>,
}

impl Euclid {
    /// Waits for the network on `runtime`, so it must be asked from outside of its async threads.
    pub fn new(url: String, runtime: Handle) -> Result<Self, reqwest::Error> {
        Ok(Self {
            url: url.trim_end_matches('/').to_owned(),
            // What it is told is for this service only.
            client: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            runtime,
            pairs: Mutex::default(),
            signed: Mutex::default(),
        })
    }

    /// `None` if there is no answer, or one that makes no sense.
    fn ask<T: for<'a> Deserialize<'a>>(&self, question: reqwest::RequestBuilder) -> Option<T> {
        let answer = async {
            let mut response = question.send().await?.error_for_status()?;
            let mut answer = Vec::new();
            while let Some(part) = response.chunk().await? {
                answer.extend_from_slice(&part);
                if answer.len() > MAX_ANSWER {
                    // Nothing, which does not parse.
                    answer.clear();
                    break;
                }
            }
            Ok::<_, reqwest::Error>(answer)
        };
        let answer = self.runtime.block_on(answer);
        let answer = answer.inspect_err(|error| debug!(%error, "No answer from Euclid"));
        // It turns trades down with other fields.
        let read = serde_json::from_slice(&answer.ok()?);
        read.inspect_err(|error| debug!(%error, "Euclid does not sign"))
            .ok()
    }

    fn pairs(&self) -> Vec<Pair> {
        // Those who come while somebody asks do without, rather than wait for a slow answer.
        let mut held = match self.pairs.try_lock() {
            Ok(held) => held,
            Err(TryLockError::Poisoned(held)) => held.into_inner(),
            Err(TryLockError::WouldBlock) => return Vec::new(),
        };
        if let Some((at, pairs)) = &*held
            && at.elapsed() < FRESH
        {
            return pairs.clone();
        }
        let levels = self.ask::<Levels>(self.client.get(format!("{}/levels", self.url)));
        let pairs = levels
            .filter(|levels| levels.chain_id == CHAIN)
            .map_or_else(Vec::new, |levels| levels.pairs);
        *held = Some((Instant::now(), pairs.clone()));
        pairs
    }
}

impl MakerByRequest for Euclid {
    fn name(&self) -> &'static str {
        "euclid"
    }

    fn trades(&self, request: &Request) -> bool {
        self.pairs()
            .iter()
            .any(|pair| sells(pair, request).is_some())
    }

    fn about(&self, request: &Request, decimals: [u32; 2]) -> Option<u128> {
        let pairs = self.pairs();
        pairs.iter().find_map(|pair| about(pair, request, decimals))
    }

    fn sign(&self, request: &Request) -> Option<Signed> {
        // Those who come meanwhile do without.
        let mut last = match self.signed.try_lock() {
            Ok(last) => last,
            Err(TryLockError::Poisoned(last)) => last.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        if last.is_some_and(|at| at.elapsed() < APART) {
            return None;
        }
        *last = Some(Instant::now());
        let question = json!({
            "chain_id": CHAIN,
            "token_in": request.sold,
            "token_out": request.bought,
            "amount_in": request.amount.to_string(),
            "sender": request.sender,
            "receiver": request.recipient,
        });
        let question = self
            .client
            .post(format!("{}/firm", self.url))
            .json(&question);
        let firm = self.ask::<Firm>(question)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        let signed = check(&firm, request, now);
        if signed.is_none() {
            debug!(?firm, ?request, "Euclid signed something else");
        }
        signed
    }
}

/// Whether a trade sells the base token of a pair, or buys it. `None` if it is another pair.
fn sells(pair: &Pair, request: &Request) -> Option<bool> {
    match (request.sold, request.bought) {
        ends if ends == (pair.base_address, pair.quote_address) => Some(true),
        ends if ends == (pair.quote_address, pair.base_address) => Some(false),
        _ => None,
    }
}

/// What a pair's prices give for a trade. `None` if it is another pair, or too much for it.
fn about(pair: &Pair, request: &Request, [sold, bought]: [u32; 2]) -> Option<u128> {
    let sells = sells(pair, request)?;
    let mut left = request.amount as f64 / 10f64.powi(sold as i32);
    let mut out = 0.0;
    for [price, size] in if sells { &pair.bids } else { &pair.asks } {
        let (price, size): (f64, f64) = (price.parse().ok()?, size.parse().ok()?);
        if !(price.is_finite() && price > 0.0 && size.is_finite() && size > 0.0) {
            return None;
        }
        // What this level takes, and gives for each unit of that.
        let (most, rate) = if sells {
            (size, price)
        } else {
            (size * price, 1.0 / price)
        };
        let part = left.min(most);
        out += part * rate;
        left -= part;
        if left <= 0.0 {
            // A cast would make the largest number of what is none, which beats any route.
            let out = out * 10f64.powi(bought as i32);
            return (out.is_finite() && out < 2f64.powi(127)).then_some(out as u128);
        }
    }
    None
}

/// The order, if it is for this trade, by this sender, and lasts. What it pays is read from what is
/// signed, not from what the service says next to it.
fn check(firm: &Firm, request: &Request, now: u64) -> Option<Signed> {
    let data = hex::decode(firm.calldata.strip_prefix("0x")?).ok()?;
    let words: Vec<U256> = data
        .strip_prefix(&FILL)?
        .as_chunks::<32>()
        .0
        .iter()
        .map(|word| U256::from_big_endian(word))
        .collect();
    let [
        info,
        gives,
        takes,
        _,
        filler,
        making,
        taking,
        start,
        amount,
        target,
        length,
        ..,
    ] = words[..]
    else {
        return None;
    };
    let address = |address: Address| U256::from_big_endian(address.as_bytes());
    let until = (info >> 64).low_u64();
    // Only a number and the time are in there. The rest would be for the filler's side.
    let sound = (info >> 128).is_zero()
        && firm.tx_to == FILLER
        && words.len() == WORDS
        && data.len() == FILL.len() + 32 * WORDS
        && gives == address(request.bought)
        && takes == address(request.sold)
        // Without a name here, anybody could fill it.
        && filler == address(request.sender)
        // Any flag would be in the high bits of the amount.
        && taking == request.amount.into()
        && amount == taking
        && start == U256::from(10 * 32)
        && length == U256::from(65)
        && target == address(request.recipient)
        // Zero stands for never.
        && until >= now.saturating_add(LEAST);
    let amount_out = u128::try_from(making).ok().filter(|out| *out > 0)?;
    sound.then(|| Signed {
        to: FILLER,
        data: Bytes::from(data),
        amount_out,
        until,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WETH: &str = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
    const USDC: &str = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";

    /// An order that the service signed on 28 December 2026.
    fn firm() -> Firm {
        let words = [
            "00000000000000000000000000000000000000006b32a628db0c72cfc464c650",
            "000000000000000000000000a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
            "000000000000000000000000c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
            "0000000000000000000000002e5c8ab45381393443cbb18542b7f4c38c560492",
            "00000000000000000000000000000000000000000000000000000000005e11e3",
            "00000000000000000000000000000000000000000000000000000000002ee0e1",
            "00000000000000000000000000000000000000000000000000071afd498d0000",
            "0000000000000000000000000000000000000000000000000000000000000140",
            "00000000000000000000000000000000000000000000000000071afd498d0000",
            "00000000000000000000000000000000000000000000000000000000005e11e2",
            "0000000000000000000000000000000000000000000000000000000000000041",
            "078e218a1ea947862780caaf5f4aaf04d5df8bc1352529c4d7bcdea6e59b142a",
            "0796a39975cb5b9ad77237cede39ddf15e0d5a02935a32b5729d88b1b2c98b43",
            "1b00000000000000000000000000000000000000000000000000000000000000",
        ];
        let answer = json!({
            "tx_to": "0x1111111254eeb25477b68fb85ed929f73a960582",
            "calldata": format!("0x5a099843{}", words.concat()),
            "partial_fill_offset": 8, "amount_in": "2000000000000000", "amount_out": "3072225",
        });
        serde_json::from_value(answer).unwrap()
    }

    fn request() -> Request {
        Request {
            sold: WETH.parse().unwrap(),
            bought: USDC.parse().unwrap(),
            amount: 2_000_000_000_000_000,
            sender: Address::from_low_u64_be(0x5e11e3),
            recipient: Address::from_low_u64_be(0x5e11e2),
        }
    }

    /// What is asked about can be any contract, so the service's list is looked at first.
    #[test]
    fn knows_which_tokens_are_traded() {
        let pair = Pair {
            base_address: WETH.parse().unwrap(),
            quote_address: USDC.parse().unwrap(),
            bids: Vec::new(),
            asks: Vec::new(),
        };
        let (sold, bought) = (request().sold, request().bought);
        assert_eq!(sells(&pair, &request()), Some(true));
        let back = Request {
            sold: bought,
            bought: sold,
            ..request()
        };
        assert_eq!(sells(&pair, &back), Some(false));
        let other = Request {
            sold: Address::repeat_byte(9),
            ..request()
        };
        assert_eq!(sells(&pair, &other), None);
    }

    #[test]
    fn takes_an_order_only_for_the_trade_asked_for() {
        let (until, now) = (0x6b32a628, 0x6b32a628 - 29);
        let signed = check(&firm(), &request(), now).unwrap();
        assert_eq!((signed.amount_out, signed.until), (3_072_225, until));
        assert_eq!((signed.to, signed.data.len()), (FILLER, 452));
        // Too late for the next block.
        assert!(check(&firm(), &request(), until - LEAST + 1).is_none());
        let other = Address::repeat_byte(9);
        for wrong in [
            Request {
                sold: other,
                ..request()
            },
            Request {
                bought: other,
                ..request()
            },
            Request {
                amount: 1,
                ..request()
            },
            Request {
                sender: other,
                ..request()
            },
            Request {
                recipient: other,
                ..request()
            },
        ] {
            assert!(check(&firm(), &wrong, now).is_none(), "{wrong:?}");
        }
        // One that anybody may fill, and one that never ends.
        let blank = |word: usize| {
            let (call, at) = (firm().calldata, 10 + 64 * word);
            format!("{}{:064}{}", &call[..at], 0, &call[at + 64..])
        };
        for calldata in [blank(4), blank(0)] {
            assert!(check(&Firm { calldata, ..firm() }, &request(), now).is_none());
        }
        let marked = firm().calldata.replacen("0x5a09984300", "0x5a09984380", 1);
        assert_ne!(marked, firm().calldata);
        assert!(
            check(
                &Firm {
                    calldata: marked,
                    ..firm()
                },
                &request(),
                now
            )
            .is_none()
        );
        let elsewhere = Firm {
            tx_to: other,
            ..firm()
        };
        assert!(check(&elsewhere, &request(), now).is_none());
        // Flags on the amount, a call of another sort, one cut short, and one with more.
        let call = firm().calldata;
        let amount = 2 + 8 + 8 * 64;
        let flagged = format!("{}4{}", &call[..amount], &call[amount + 1..]);
        for calldata in [
            flagged,
            call.replacen("5a099843", "5a099844", 1),
            call[..call.len() - 64].to_owned(),
            format!("{call}{:064x}", 0),
            "0x".to_owned(),
        ] {
            assert!(check(&Firm { calldata, ..firm() }, &request(), now).is_none());
        }
    }

    #[test]
    fn reads_what_the_prices_give() {
        let pair: Pair = serde_json::from_value(json!({
            "base_symbol": "ETH", "quote_symbol": "USDC",
            "base_address": WETH, "quote_address": USDC,
            "bids": [["1531.5", "0.001"], ["1500", "0.005"]],
            "asks": [["1550", "0.002"]], "timestamp": 1_798_480_959_632u64,
        }))
        .unwrap();
        let sell = |amount| {
            about(
                &pair,
                &Request {
                    amount,
                    ..request()
                },
                [18, 6],
            )
        };
        assert_eq!(sell(1_000_000_000_000_000), Some(1_531_500));
        // On into the next level, and past the last.
        assert_eq!(sell(2_000_000_000_000_000), Some(3_031_500));
        assert_eq!(sell(7_000_000_000_000_000), None);
        let back = Request {
            sold: request().bought,
            bought: request().sold,
            amount: 1_550_000,
            ..request()
        };
        let out = about(&pair, &back, [6, 18]).unwrap();
        assert!(out.abs_diff(1_000_000_000_000_000) < 1_000, "{out}");
        assert_eq!(
            about(
                &pair,
                &Request {
                    amount: 3_200_000,
                    ..back
                },
                [6, 18]
            ),
            None
        );
        // Absurd prices are no offer, let alone the best there is.
        for price in ["1e300", "1e308", "1e40"] {
            let absurd = Pair {
                bids: vec![[price.to_owned(), "1000".to_owned()]],
                ..pair.clone()
            };
            assert_eq!(about(&absurd, &request(), [18, 36]), None, "{price}");
        }
        let other = Request {
            bought: Address::repeat_byte(9),
            ..request()
        };
        assert_eq!(about(&pair, &other, [18, 6]), None);
    }
}
