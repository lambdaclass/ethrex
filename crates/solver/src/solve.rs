use crate::auction::{
    Allowance, Amount, Asset, Auction, Interaction, Order, Side, Solution, Trade,
};
use ethereum_types::{Address, H160, U256, U512};
use futures::{StreamExt, stream};
use std::{collections::BTreeMap, future::Future, time::Duration};

/// How orders name ETH.
const ETH: Address = H160([0xee; 20]);
/// What settling one order takes besides the swap. Whole settlements run on mainnet's state took
/// 95,000 to 130,000, depending on the tokens. Owners that are contracts can take more.
const SETTLE_GAS: u64 = 120_000;
/// How far above the reference prices a limit may be, in 1e-4. Those prices can be a little
/// old.
const MARGIN: u64 = 100;
/// The share of a partly fillable order to try, halved each time.
const HALVINGS: u32 = 6;
/// Tries to find what to sell for an exact output.
const TRIES: usize = 6;
/// Runs of a swap, with a larger fee if the one before took more gas than thought.
const RUNS: usize = 2;

/// The best route for an amount sold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quote {
    pub amount_out: U256,
    pub gas: u64,
}

/// The same as a call that was run.
#[derive(Clone, Debug)]
pub struct Swap {
    pub quote: Quote,
    pub to: Address,
    pub data: String,
}

/// Who finds the routes. ETH is address zero. `None` if there is no route.
pub trait Quotes: Sync {
    fn route(
        &self,
        token_in: Address,
        token_out: Address,
        amount: U256,
        gas_price: U256,
    ) -> impl Future<Output = Option<Quote>> + Send;

    fn swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount: U256,
        gas_price: U256,
    ) -> impl Future<Output = Option<Swap>> + Send;
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Orders to look for a route for. An auction has thousands, and few that can be filled.
    pub orders: usize,
    /// Orders to work on at the same time.
    pub at_once: usize,
    pub time: Duration,
    /// How much of the gas the owner pays, in 1e-4. The rest is on the solver.
    pub gas_share: u32,
}

/// A solution for each order that can be filled, the best first. When the time is over, those
/// found so far.
pub async fn solve(auction: &Auction, quotes: &impl Quotes, limits: Limits) -> Vec<Solution> {
    let picked = pick(auction, limits.orders);
    let fills: Vec<_> = picked
        .into_iter()
        .map(|order| fill(auction, order, quotes, limits.gas_share))
        .collect();
    let mut found = Vec::new();
    let mut fills = stream::iter(fills).buffer_unordered(limits.at_once.max(1));
    let all = async {
        while let Some(fill) = fills.next().await {
            found.extend(fill);
        }
    };
    let _ = tokio::time::timeout(limits.time, all).await;
    drop(fills);
    found.sort_by_key(|solution| std::cmp::Reverse(solution.score));
    for (id, solution) in (0..).zip(&mut found) {
        solution.id = id;
    }
    found
}

/// `a * b / c`, down. `None` if it does not fit or `c` is zero.
fn ratio(a: U256, b: U256, c: U256) -> Option<U256> {
    let whole = a.full_mul(b).checked_div(U512::from(c))?;
    whole.try_into().ok()
}

fn ratio_up(a: U256, b: U256, c: U256) -> Option<U256> {
    let c = U512::from(c);
    if c.is_zero() {
        return None;
    }
    let (whole, rest) = a.full_mul(b).div_mod(c);
    let whole: U256 = whole.try_into().ok()?;
    if rest.is_zero() {
        Some(whole)
    } else {
        whole.checked_add(U256::one())
    }
}

fn wei() -> U256 {
    U256::exp10(18)
}

fn price(auction: &Auction, token: Address) -> Option<U256> {
    auction.tokens.get(&token)?.price()
}

/// The orders that the reference prices say can be filled, those with the most to win first.
fn pick(auction: &Auction, most: usize) -> Vec<&Order> {
    let mut picked: Vec<_> = auction
        .orders
        .iter()
        .filter(|order| order.plain())
        .filter_map(|order| {
            let sold = price(auction, order.sell_token)?;
            let bought = price(auction, order.buy_token)?;
            let sold = ratio(order.sell_amount, sold, wei())?;
            let bought = ratio(order.buy_amount, bought, wei())?;
            let room = sold
                .checked_add(ratio(sold, MARGIN.into(), 10_000.into())?)?
                .checked_sub(bought)?;
            Some((room, order))
        })
        .collect();
    picked.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.uid.cmp(&y.uid)));
    picked.truncate(most);
    picked.into_iter().map(|(_, order)| order).collect()
}

/// As the node names it.
fn named(token: Address) -> Address {
    if token == ETH { Address::zero() } else { token }
}

/// Fills an order, or as much as can be filled of one that allows parts.
async fn fill(
    auction: &Auction,
    order: &Order,
    quotes: &impl Quotes,
    gas_share: u32,
) -> Option<Solution> {
    let whole = match order.kind {
        Side::Sell => order.sell_amount,
        Side::Buy => order.buy_amount,
    };
    let halvings = if order.partially_fillable {
        HALVINGS
    } else {
        0
    };
    for n in 0..=halvings {
        let part = whole >> n;
        if part.is_zero() {
            break;
        }
        let filled = match order.kind {
            Side::Sell => sell(auction, order, part, quotes, gas_share).await,
            Side::Buy => buy(auction, order, part, quotes, gas_share).await,
        };
        if filled.is_some() {
            return filled;
        }
    }
    None
}

/// What the owner pays for the gas of a settlement, in the token sold.
fn fee(auction: &Auction, order: &Order, gas: u64, share: u32) -> Option<U256> {
    let cost = auction
        .effective_gas_price
        .checked_mul(gas.checked_add(SETTLE_GAS)?.into())?;
    let cost = ratio_up(cost, share.into(), 10_000.into())?;
    ratio_up(cost, wei(), price(auction, order.sell_token)?)
}

async fn sell(
    auction: &Auction,
    order: &Order,
    part: U256,
    quotes: &impl Quotes,
    gas_share: u32,
) -> Option<Solution> {
    let (from, to) = (named(order.sell_token), named(order.buy_token));
    let gas_price = auction.effective_gas_price;
    // The owner's limit holds for all that they give, the fee too.
    let least = ratio_up(order.buy_amount, part, order.sell_amount)?;
    let first = quotes.route(from, to, part, gas_price).await?;
    if first.amount_out < least {
        return None;
    }
    let mut gas = first.gas;
    for _ in 0..RUNS {
        let fee = fee(auction, order, gas, gas_share)?;
        let sold = part.checked_sub(fee).filter(|sold| !sold.is_zero())?;
        let swap = quotes.swap(from, to, sold, gas_price).await?;
        let got = swap.quote.amount_out;
        let surplus = got.checked_sub(least)?;
        if swap.quote.gas <= gas {
            let score = ratio(surplus, price(auction, order.buy_token)?, wei())?;
            return solution(order, swap, sold, got, fee, score);
        }
        gas = more(swap.quote.gas);
    }
    None
}

async fn buy(
    auction: &Auction,
    order: &Order,
    part: U256,
    quotes: &impl Quotes,
    gas_share: u32,
) -> Option<Solution> {
    let (from, to) = (named(order.sell_token), named(order.buy_token));
    let gas_price = auction.effective_gas_price;
    let most = ratio(order.sell_amount, part, order.buy_amount)?;
    // Goes from what the reference prices say to the least that brings enough.
    let worth = ratio(part, price(auction, order.buy_token)?, wei())?;
    let mut sold = ratio_up(worth, wei(), price(auction, order.sell_token)?)?.min(most);
    let mut enough: Option<(U256, u64)> = None;
    for _ in 0..TRIES {
        let quote = quotes.route(from, to, sold, gas_price).await?;
        if quote.amount_out >= part {
            if enough.is_none_or(|(least, _)| sold < least) {
                enough = Some((sold, quote.gas));
            }
            // Within 0.1 basis points is as good as it gets with prices that move.
            if quote.amount_out - part <= part / 100_000 {
                break;
            }
        }
        // A little more than in proportion, as larger trades get worse prices.
        let next = ratio_up(sold, part, quote.amount_out)?;
        let next = next
            .checked_add(next / 1_000_000)?
            .checked_add(U256::one())?;
        if next == sold || next > most && sold == most {
            break;
        }
        sold = next.min(most);
    }
    let (sold, mut gas) = enough?;
    for _ in 0..RUNS {
        let fee = fee(auction, order, gas, gas_share)?;
        // What the owner keeps of the most they would give.
        let kept = most.checked_sub(sold.checked_add(fee)?)?;
        let swap = quotes.swap(from, to, sold, gas_price).await?;
        if swap.quote.amount_out < part {
            return None;
        }
        if swap.quote.gas <= gas {
            // Counted in the token bought, at the price of the limit.
            let surplus = ratio(kept, order.buy_amount, order.sell_amount)?;
            let score = ratio(surplus, price(auction, order.buy_token)?, wei())?;
            return solution(order, swap, sold, part, fee, score);
        }
        gas = more(swap.quote.gas);
    }
    None
}

/// The gas of a run with room for the next one, which sells a little less.
fn more(gas: u64) -> u64 {
    gas.saturating_add(gas / 20)
}

/// `sold` goes through the market and `got` to the owner.
fn solution(
    order: &Order,
    swap: Swap,
    sold: U256,
    got: U256,
    fee: U256,
    score: U256,
) -> Option<Solution> {
    if score.is_zero() {
        return None;
    }
    let executed = match order.kind {
        Side::Sell => sold,
        Side::Buy => got,
    };
    Some(Solution {
        id: 0,
        // `sold` of one is worth `got` of the other.
        prices: BTreeMap::from([
            (order.sell_token, Amount(got)),
            (order.buy_token, Amount(sold)),
        ]),
        trades: vec![Trade::Fulfillment {
            order: order.uid.clone(),
            executed_amount: Amount(executed),
            fee: Amount(fee),
        }],
        interactions: vec![Interaction::Custom {
            internalize: false,
            target: swap.to,
            value: Amount(U256::zero()),
            call_data: swap.data,
            allowances: vec![Allowance {
                token: order.sell_token,
                spender: swap.to,
                amount: Amount(sold),
            }],
            inputs: vec![Asset {
                token: order.sell_token,
                amount: Amount(sold),
            }],
            outputs: vec![Asset {
                token: order.buy_token,
                amount: Amount(swap.quote.amount_out),
            }],
        }],
        gas: swap.quote.gas.saturating_add(SETTLE_GAS),
        score,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicU64, Ordering};

    const A: Address = H160([0xaa; 20]);
    const B: Address = H160([0xbb; 20]);
    const ROUTER: Address = H160([0x11; 20]);

    /// One pool, with as much of both tokens and no fee.
    struct OnePool {
        depth: U256,
        /// The gas that a run takes, where the estimate says 100,000.
        gas: u64,
        delay: Duration,
        asked: AtomicU64,
    }

    impl OnePool {
        fn new() -> Self {
            Self {
                depth: wei() * 1_000_000,
                gas: 90_000,
                delay: Duration::ZERO,
                asked: AtomicU64::new(0),
            }
        }

        fn out(&self, amount: U256) -> U256 {
            ratio(self.depth, amount, self.depth + amount).unwrap()
        }
    }

    impl Quotes for OnePool {
        async fn route(&self, _: Address, _: Address, amount: U256, _: U256) -> Option<Quote> {
            tokio::time::sleep(self.delay).await;
            self.asked.fetch_add(1, Ordering::Relaxed);
            Some(Quote {
                amount_out: self.out(amount),
                gas: 100_000,
            })
        }

        async fn swap(&self, _: Address, to: Address, amount: U256, _: U256) -> Option<Swap> {
            // ETH has to come under the name the node knows.
            assert_ne!(to, ETH);
            Some(Swap {
                quote: Quote {
                    amount_out: self.out(amount),
                    gas: self.gas,
                },
                to: ROUTER,
                data: "0x01".to_owned(),
            })
        }
    }

    const LIMITS: Limits = Limits {
        orders: 10,
        at_once: 2,
        time: Duration::from_secs(5),
        gas_share: 10_000,
    };

    fn order(uid: &str, kind: &str, sell: U256, buy: U256) -> Value {
        json!({
            "uid": uid, "sellToken": A, "buyToken": B, "kind": kind, "owner": A,
            "sellAmount": sell.to_string(), "buyAmount": buy.to_string(),
            "partiallyFillable": false, "sellTokenSource": "erc20",
            "buyTokenDestination": "erc20", "signingScheme": "eip712",
        })
    }

    /// Both tokens are worth one ETH each. Settling costs about 0.002 of them.
    fn auction(orders: Vec<Value>) -> Auction {
        let token = json!({"referencePrice": wei().to_string(), "trusted": true,
            "availableBalance": "0", "decimals": 18});
        serde_json::from_value(json!({
            "id": "1", "tokens": {format!("{A:?}"): token, format!("{B:?}"): token,
                format!("{ETH:?}"): token},
            "orders": orders, "liquidity": [], "effectiveGasPrice": "10000000000",
            "deadline": "2026-12-26T00:00:00Z", "surplusCapturingJitOrderOwners": [],
        }))
        .unwrap()
    }

    fn number(value: &Value) -> U256 {
        U256::from_dec_str(value.as_str().unwrap()).unwrap()
    }

    /// Settles as the contract does: what the owner gives and gets.
    fn settle(order: &Value, solution: &Solution) -> (U256, U256) {
        let solution = serde_json::to_value(solution).unwrap();
        let trade = &solution["trades"][0];
        let price = |side: &str| {
            let token = order[side].as_str().unwrap();
            number(&solution["prices"][token])
        };
        let (sell, buy) = (price("sellToken"), price("buyToken"));
        let (executed, fee) = (number(&trade["executedAmount"]), number(&trade["fee"]));
        let (gives, gets) = if order["kind"] == "sell" {
            (executed, ratio_up(executed, sell, buy).unwrap())
        } else {
            (ratio(executed, buy, sell).unwrap(), executed)
        };
        // The swap has what it sells, and brings what the owner gets.
        let swap = &solution["interactions"][0];
        assert_eq!(number(&swap["inputs"][0]["amount"]), gives);
        assert!(number(&swap["outputs"][0]["amount"]) >= gets);
        // The fee pays for all the gas.
        let gas = U256::from(solution["gas"].as_u64().unwrap()) * U256::exp10(10);
        assert!(fee >= gas);
        (gives + fee, gets)
    }

    #[tokio::test]
    async fn fills_sell_orders_within_their_limit() {
        let order = order("0x01", "sell", wei() * 100, wei() * 99);
        let found = solve(&auction(vec![order.clone()]), &OnePool::new(), LIMITS).await;
        let [one] = &found[..] else {
            panic!("{found:?}")
        };
        let (gives, gets) = settle(&order, one);
        assert_eq!(gives, wei() * 100);
        assert_eq!(one.score, gets - wei() * 99);
        assert!(gets > wei() * 999 / 10);
    }

    #[tokio::test]
    async fn fills_buy_orders_exactly_and_sells_little_more_than_needed() {
        let order = order("0x01", "buy", wei() * 101, wei() * 100);
        let pool = OnePool::new();
        let found = solve(&auction(vec![order.clone()]), &pool, LIMITS).await;
        let [one] = &found[..] else {
            panic!("{found:?}")
        };
        let (gives, gets) = settle(&order, one);
        assert_eq!(gets, wei() * 100);
        assert!(gives < wei() * 101);
        // The least that brings enough is 100.01.
        let least = ratio_up(pool.depth, wei() * 100, pool.depth - wei() * 100).unwrap();
        let fee = U256::from(100_000 + SETTLE_GAS) * U256::exp10(10);
        assert!(gives >= least + fee && gives < least + fee + least / 50_000);
    }

    #[tokio::test]
    async fn leaves_orders_that_gas_or_the_limit_rule_out() {
        // The pool gives 99.99 for 100, and the gas takes 0.0022 of that.
        let near = wei() * 9_998 / 100;
        let orders = vec![
            order("0x01", "sell", wei() * 100, wei() * 100),
            order("0x02", "sell", wei() / 1_000, U256::one()),
            order("0x03", "sell", wei() * 100, wei() * 9_999 / 100),
            order("0x04", "buy", wei() * 100, wei() * 100),
            order("0x05", "sell", wei() * 100, near),
        ];
        let found = solve(&auction(orders.clone()), &OnePool::new(), LIMITS).await;
        let [one] = &found[..] else {
            panic!("{found:?}")
        };
        let (gives, gets) = settle(&orders[4], one);
        assert!(gives <= wei() * 100 && gets >= near);
    }

    #[tokio::test]
    async fn fills_part_of_an_order_that_allows_it() {
        // All of it would move the price by a half.
        let (sell, buy) = (wei() * 1_000_000, wei() * 900_000);
        let whole = order("0x01", "sell", sell, buy);
        let mut parts = whole.clone();
        parts["partiallyFillable"] = json!(true);
        assert!(
            solve(&auction(vec![whole]), &OnePool::new(), LIMITS)
                .await
                .is_empty()
        );
        let found = solve(&auction(vec![parts.clone()]), &OnePool::new(), LIMITS).await;
        let [one] = &found[..] else {
            panic!("{found:?}")
        };
        let (gives, gets) = settle(&parts, one);
        assert_eq!(gives, sell / 16);
        // The same limit holds for the part.
        assert!(gets.full_mul(sell) >= buy.full_mul(gives));
    }

    #[tokio::test]
    async fn pays_for_the_gas_that_the_run_took() {
        let order = order("0x01", "sell", wei() * 100, wei() * 99);
        let mut pool = OnePool::new();
        pool.gas = 400_000;
        let found = solve(&auction(vec![order.clone()]), &pool, LIMITS).await;
        settle(&order, &found[0]);
        assert_eq!(found[0].gas, 400_000 + SETTLE_GAS);
    }

    #[tokio::test]
    async fn the_solver_can_pay_the_gas() {
        // No room for gas: the pool gives 99.99.
        let order = order("0x01", "sell", wei() * 100, wei() * 99_989 / 1_000);
        let auction = auction(vec![order]);
        let score = |gas_share| {
            let auction = &auction;
            async move {
                let limits = Limits {
                    gas_share,
                    ..LIMITS
                };
                let found = solve(auction, &OnePool::new(), limits).await;
                found.first().map(|solution| {
                    let Trade::Fulfillment { fee, .. } = &solution.trades[0];
                    (fee.0, solution.score)
                })
            }
        };
        assert_eq!(score(10_000).await, None);
        // The gas is 0.0022.
        let (half, less) = score(2_500).await.unwrap();
        let (none, more) = score(0).await.unwrap();
        assert_eq!((half, none), (wei() * 550 / 1_000_000, U256::zero()));
        assert!(more > less);
    }

    #[tokio::test]
    async fn picks_the_orders_with_the_most_to_win() {
        let mut flashloan = order("0x06", "sell", wei() * 100, wei() * 50);
        flashloan["flashloanHint"] = json!({"amount": "1"});
        let mut inside = order("0x07", "sell", wei() * 100, wei() * 50);
        inside["sellTokenSource"] = json!("internal");
        let mut unknown = order("0x08", "sell", wei() * 100, wei() * 50);
        unknown["buyToken"] = json!(ROUTER);
        let auction = auction(vec![
            order("0x01", "sell", wei() * 100, wei() * 99),
            order("0x02", "sell", wei() * 100, wei() * 90),
            order("0x03", "sell", wei() * 100, wei() * 200),
            order("0x04", "sell", wei() * 100, wei() * 95),
            flashloan,
            inside,
            unknown,
        ]);
        let picked: Vec<_> = pick(&auction, 2).iter().map(|o| o.uid.clone()).collect();
        assert_eq!(picked, ["0x02", "0x04"]);
        let found = solve(&auction, &OnePool::new(), LIMITS).await;
        let order: Vec<_> = found
            .iter()
            .map(|s| match &s.trades[0] {
                Trade::Fulfillment { order, .. } => (s.id, order.as_str()),
            })
            .collect();
        assert_eq!(order, [(0, "0x02"), (1, "0x04"), (2, "0x01")]);
    }

    #[tokio::test]
    async fn eth_goes_by_its_own_name_in_the_answer() {
        let mut order = order("0x01", "sell", wei() * 100, wei() * 99);
        order["buyToken"] = json!(ETH);
        let found = solve(&auction(vec![order.clone()]), &OnePool::new(), LIMITS).await;
        settle(&order, &found[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_what_it_found_when_the_time_is_over() {
        let mut pool = OnePool::new();
        pool.delay = Duration::from_secs(2);
        let orders = (0..10).map(|n| order(&format!("0x{n}"), "sell", wei() * 100, wei() * 99));
        let found = solve(&auction(orders.collect()), &pool, LIMITS).await;
        // Two at once, two seconds each, for five seconds.
        assert_eq!(found.len(), 4);
    }

    #[tokio::test]
    async fn huge_numbers_do_no_harm() {
        let all = [U256::one(), U256::MAX, U256::MAX / 2];
        let mut orders = Vec::new();
        for (n, sell) in all.into_iter().enumerate() {
            for buy in all {
                for kind in ["sell", "buy"] {
                    let mut order = order(&format!("0x{n}"), kind, sell, buy);
                    order["partiallyFillable"] = json!(true);
                    orders.push(order);
                }
            }
        }
        let auction = auction(orders);
        let pool = OnePool {
            depth: wei(),
            ..OnePool::new()
        };
        // Only that it ends without a panic: the pool here cannot add such numbers.
        let careful = Careful(pool);
        solve(
            &auction,
            &careful,
            Limits {
                orders: 100,
                ..LIMITS
            },
        )
        .await;
    }

    struct Careful(OnePool);

    impl Quotes for Careful {
        async fn route(&self, a: Address, b: Address, n: U256, g: U256) -> Option<Quote> {
            self.0.depth.checked_add(n)?;
            self.0.route(a, b, n, g).await
        }

        async fn swap(&self, a: Address, b: Address, n: U256, g: U256) -> Option<Swap> {
            self.0.depth.checked_add(n)?;
            self.0.swap(a, b, n, g).await
        }
    }
}
