//! Reads the prices that market makers have given a block builder (`--quote.makers`).
//!
//! Titan serves them as the storage it would write at the front of its next block.

use ethrex_common::{Address, H256, U256, types::AccountUpdate};
use ethrex_quote_engine::{AheadError, MakerPrices, QuoteEngine, Venue as Maker};
use serde::{Deserialize, Deserializer, de::Error};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Between two looks. Makers change their prices more often than anybody can trade on them.
const PAUSE: Duration = Duration::from_millis(1_000);
const TIMEOUT: Duration = Duration::from_secs(3);
/// Some hundred kilobytes are usual.
const MAX_ANSWER: usize = 16 << 20;
/// Mainnet's first slot, and the seconds each takes.
const FIRST_SLOT: u64 = 1_606_824_023;
const SLOT: u64 = 12;

#[derive(Debug, Deserialize)]
struct Answer {
    result: Venues,
}

#[derive(Debug, Deserialize)]
struct Venues {
    venues: Vec<Venue>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Venue {
    #[serde(default)]
    maker: String,
    /// The contract that tells the maker's prices. Often the one that trades too.
    #[serde(default)]
    quote_address: Option<Address>,
    #[serde(default)]
    priced_addresses: Vec<Address>,
    #[serde(default)]
    asset_pairs: Vec<Pair>,
    slot: u64,
    block_number: u64,
    #[serde(default)]
    timestamp: u64,
    state_override: HashMap<Address, Change>,
}

#[derive(Debug, Deserialize)]
struct Pair {
    token_1: Address,
    token_2: Address,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Change {
    #[serde(default)]
    state_diff: HashMap<H256, Word>,
}

/// With or without leading zeros.
#[derive(Debug)]
struct Word(U256);

impl<'de> Deserialize<'de> for Word {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let digits = text.strip_prefix("0x").unwrap_or(&text);
        U256::from_str_radix(digits, 16)
            .map(Self)
            .map_err(D::Error::custom)
    }
}

/// The prices for the latest block in the answer. Makers can share a contract, so the newest
/// price for a slot counts.
fn read(answer: &[u8]) -> Result<Option<MakerPrices>, serde_json::Error> {
    let mut venues = serde_json::from_slice::<Answer>(answer)?.result.venues;
    let Some((slot, number)) = venues.iter().map(|v| (v.slot, v.block_number)).max() else {
        return Ok(None);
    };
    venues.retain(|venue| (venue.slot, venue.block_number) == (slot, number));
    venues.sort_by_key(|venue| venue.timestamp);
    let mut changes: BTreeMap<Address, AccountUpdate> = BTreeMap::new();
    let mut makers = Vec::new();
    for venue in venues {
        let contracts = venue
            .quote_address
            .into_iter()
            .chain(venue.priced_addresses);
        let pairs = venue.asset_pairs.iter();
        makers.push(Maker {
            name: venue.maker,
            contracts: contracts.collect(),
            pairs: pairs.map(|pair| (pair.token_1, pair.token_2)).collect(),
        });
        for (address, change) in venue.state_override {
            let update = changes
                .entry(address)
                .or_insert_with(|| AccountUpdate::new(address));
            let slots = change.state_diff.into_iter();
            update
                .added_storage
                .extend(slots.map(|(slot, word)| (slot, word.0)));
        }
    }
    let time = slot
        .checked_mul(SLOT)
        .and_then(|time| time.checked_add(FIRST_SLOT));
    Ok(time.map(|time| MakerPrices {
        number,
        time,
        changes: changes.into_values().collect(),
        venues: makers,
    }))
}

fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        // Prices are taken from the address that the node was given, and from no other.
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, reqwest::Error> {
    let question = json!({
        "jsonrpc": "2.0", "id": 1, "method": "titan_getPammVenues", "params": [],
    });
    let mut response = client
        .post(url)
        .json(&question)
        .send()
        .await?
        .error_for_status()?;
    let mut answer = Vec::new();
    while let Some(part) = response.chunk().await? {
        answer.extend_from_slice(&part);
        if answer.len() > MAX_ANSWER {
            // Nothing, which does not parse.
            answer.clear();
            break;
        }
    }
    Ok(answer)
}

/// Keeps the engine's makers at the prices served at `url`, until cancelled.
pub async fn follow_makers(engine: Arc<QuoteEngine>, url: String, cancel: CancellationToken) {
    let client = match client() {
        Ok(client) => client,
        Err(error) => {
            warn!(%error, "Market makers are off");
            return;
        }
    };
    let mut last = Vec::new();
    // Tell of trouble once, not every second.
    let mut trouble = false;
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(PAUSE) => {}
        }
        let answer = match fetch(&client, &url).await {
            Ok(answer) => answer,
            Err(error) => {
                if !std::mem::replace(&mut trouble, true) {
                    warn!(%error, "No prices from the market makers");
                }
                continue;
            }
        };
        if answer == last {
            continue;
        }
        let prices = match read(&answer) {
            Ok(Some(prices)) => prices,
            Ok(None) => continue,
            Err(error) => {
                if !std::mem::replace(&mut trouble, true) {
                    warn!(%error, "Cannot read the prices of the market makers");
                }
                continue;
            }
        };
        trouble = false;
        let engine = Arc::clone(&engine);
        match tokio::task::spawn_blocking(move || engine.price_makers(&prices)).await {
            Ok(Ok(_)) => last = answer,
            // The node or the builder is a block behind. The next look settles it.
            Ok(Err(AheadError::OtherBlock(_) | AheadError::NotReady)) => {}
            Ok(Err(error)) => debug!(%error, "Market makers not priced"),
            Err(error) => warn!(%error, "Pricing the market makers failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_newest_prices_of_the_latest_block() {
        let shared = Address::repeat_byte(7);
        let venue = |slot: u64, timestamp: u64, value: &str| {
            json!({
                "maker": "someone", "quoteAddress": Address::repeat_byte(8),
                "pricedAddresses": [shared],
                "assetPairs": [{ "token_1": Address::repeat_byte(1), "token_2": Address::repeat_byte(2) }],
                "slot": slot, "blockNumber": slot + 100, "timestamp": timestamp,
                "stateOverride": { format!("{shared:#x}"): {
                    "nonce": "0x1", "stateDiff": { format!("{:#x}", H256::zero()): value },
                }},
            })
        };
        let answer =
            |venues: Vec<serde_json::Value>| json!({ "result": { "venues": venues } }).to_string();
        let all = answer(vec![
            venue(5, 30, "0x0b"),
            venue(5, 20, "0x0a"),
            venue(4, 90, "0x0c"),
        ]);
        let prices = read(all.as_bytes()).unwrap().unwrap();
        assert_eq!((prices.number, prices.time), (105, FIRST_SLOT + 60));
        let [change] = &prices.changes[..] else {
            panic!("{prices:?}")
        };
        assert_eq!(change.address, shared);
        assert_eq!(prices.venues.len(), 2);
        let maker = &prices.venues[0];
        assert_eq!(maker.name, "someone");
        assert_eq!(maker.contracts, [Address::repeat_byte(8), shared]);
        assert_eq!(
            maker.pairs,
            [(Address::repeat_byte(1), Address::repeat_byte(2))]
        );
        assert_eq!(change.added_storage[&H256::zero()], U256::from(0x0b));
        assert!(read(answer(vec![]).as_bytes()).unwrap().is_none());
        assert!(read(&all.as_bytes()[..all.len() - 5]).is_err());
    }

    /// Prices from another address than the one given are not taken.
    #[tokio::test]
    async fn does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let elsewhere = format!("{url}/elsewhere");
        let server = tokio::spawn(async move {
            let mut asked = Vec::new();
            loop {
                let next = tokio::time::timeout(Duration::from_millis(300), listener.accept());
                let Ok(Ok((mut stream, _))) = next.await else {
                    return asked;
                };
                let mut question = [0; 1024];
                let read = stream.read(&mut question).await.unwrap();
                let question = String::from_utf8_lossy(&question[..read]);
                asked.push(question.lines().next().unwrap_or_default().to_owned());
                let answer = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {elsewhere}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        let answer = fetch(&client().unwrap(), &url).await;
        assert!(answer.is_err() || answer.is_ok_and(|answer| answer.is_empty()));
        assert_eq!(server.await.unwrap(), ["POST / HTTP/1.1"]);
    }
}
