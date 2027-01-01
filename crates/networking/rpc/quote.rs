//! `quote_*`: swap quotes from the node's own pool engine (`--quote.pairs`, `--quote.any`).

use crate::eth::{RpcEvmClass, acquire_rpc_evm_permit, spawn_rpc_evm_blocking};
use crate::subscription_manager::{SubscriptionManagerProtocol, subscription_notification};
use crate::{RpcApiContext, RpcErr, RpcHandler};
use ethrex_common::{Address, H256, U256, types::MempoolTransaction};
use ethrex_crypto::NativeCrypto;
use ethrex_quote_engine::{
    Ahead, Exchange, Feed, Held, Kind, MAKERS, Order, Pool, QuoteEngine, Route, SWAP_GAS, Snapshot,
    State, SwapError,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};
use spawned_concurrency::error::ActorError;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc::Sender};

/// The gas that `legCost` is the cost of.
const LEG_GAS: f64 = 120_000.0;

fn snapshot(context: &RpcApiContext) -> Result<Arc<Snapshot>, RpcErr> {
    engine(context)?.snapshot().ok_or_else(|| {
        RpcErr::ServerError("no quotes yet; the node has no state for its head".to_string())
    })
}

fn parse_one<T: DeserializeOwned>(params: &Option<Vec<Box<RawValue>>>) -> Result<T, RpcErr> {
    let [request] = params.as_deref().unwrap_or_default() else {
        return Err(RpcErr::BadParams("expected 1 param".to_owned()));
    };
    serde_json::from_str(request.get()).map_err(|e| RpcErr::BadParams(e.to_string()))
}

fn in_128_bits(amount: U256, name: &str) -> Result<u128, RpcErr> {
    u128::try_from(amount)
        .map_err(|_| RpcErr::BadParams(format!("{name} does not fit in 128 bits")))
}

fn describe(pool: &Pool) -> Value {
    let fee = match pool.kind {
        Kind::V2 {
            exchange: Exchange::Pancake,
        } => 2_500,
        Kind::V2 { .. } => 3_000,
        Kind::V3 { fee, .. } | Kind::V4 { fee, .. } | Kind::Fluid { fee } => fee,
        Kind::Ekubo { fee, .. } => (fee as f64 / 2f64.powi(64) * 1e6).round() as u32,
        _ => 0,
    };
    let mut described = json!({
        "address": pool.address,
        "protocol": pool.protocol(),
        "feePpm": fee,
        "token0": pool.token0,
        "token1": pool.token1,
    });
    if matches!(pool.state, State::Sampled(_)) {
        // Known by trying swaps in it, so amounts from it are close but not exact.
        described["sampled"] = json!(true);
    }
    if pool.kind == Kind::Maker {
        let maker = MAKERS.iter().find(|(_, address)| *address == pool.address);
        // Others of the feed go by their address.
        let name = maker.map_or_else(|| format!("{:#x}", pool.address), |m| m.0.to_owned());
        described["maker"] = json!(name);
    }
    if let Kind::Ekubo {
        id,
        spacing,
        extension,
        fee,
    } = pool.kind
    {
        described["id"] = json!(id);
        described["tickSpacing"] = json!(spacing);
        described["extension"] = json!(extension);
        // As the contract takes it, in parts of 2^64.
        described["fee"] = json!(format!("{fee:#x}"));
    }
    if let Kind::V4 {
        id, spacing, hooks, ..
    } = pool.kind
    {
        // What it takes to call the pool, which is not a contract of its own.
        described["id"] = json!(id);
        described["tickSpacing"] = json!(spacing);
        described["hooks"] = json!(hooks);
    }
    if let (Kind::Curve { tokens }, State::Stable(stable)) = (pool.kind, &pool.state) {
        let state = stable.state();
        // In units of 1e-10. Some pools charge more as they leave balance, up to this many times.
        described["feePpm"] = json!(state.fee as f64 / 1e4);
        if state.offpeg > 0 {
            described["maxFeeMultiplier"] = json!(state.offpeg as f64 / 1e10);
        }
        // What `exchange` takes for token0 and token1.
        described["tokenIndexes"] = json!(tokens);
    }
    described
}

/// `quote_exactInput`: the pool giving the most for an exact input, as of the block in the
/// answer.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExactInputRequest {
    token_in: Address,
    token_out: Address,
    amount_in: U256,
}

impl RpcHandler for ExactInputRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        parse_one(params)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let amount = in_128_bits(self.amount_in, "amountIn")?;
        follow(&engine(&context)?, self.token_in, self.token_out).await?;
        let snapshot = snapshot(&context)?;
        let (pool, out) = snapshot
            .best(self.token_in, self.token_out, amount)
            .ok_or_else(|| RpcErr::ServerError("no pool can fill this swap".to_string()))?;
        Ok(json!({
            "blockNumber": format!("{:#x}", snapshot.number),
            "blockHash": snapshot.hash,
            "amountOut": format!("{out:#x}"),
            "pool": describe(pool),
        }))
    }
}

/// `quote_route`: the best way to spend an exact input over all the pools, split between them
/// and through other tokens where that pays. Legs come in an order that can be executed. A
/// `borrowed` leg spends a token before it is in hand, so it takes a flash loan or flash swap.
/// ETH (address zero, in V4 and Fluid pools) and WETH count as one token, so a leg may need wrapping first.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteRequest {
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    /// What 120,000 gas, about a swap, costs in `tokenOut`, so that pools that do not earn their
    /// gas are left out. Each pool counts with the gas it takes. `amountOut` is before this cost.
    leg_cost: Option<U256>,
    /// Or the gas price in wei, from which the node works that out.
    gas_price: Option<U256>,
    after: Option<After>,
    /// Count market makers in, where the node has their prices (`--quote.makers`). A route
    /// through one only fills in a block with those prices: `makerPrices` in the answer.
    #[serde(default)]
    makers: bool,
}

/// The state to quote on, if not the head's own.
async fn ahead(
    context: &RpcApiContext,
    after: Option<&After>,
    makers: bool,
) -> Result<Option<Arc<Ahead>>, RpcErr> {
    one_state(after, makers)?;
    match after {
        Some(after) => after.run(context).await.map(Some),
        None if makers => Ok(engine(context)?.makers()),
        None => Ok(None),
    }
}

/// Whether a route relies on prices that only some blocks have.
fn uses_makers(snapshot: &Snapshot, route: &Route) -> bool {
    let mut pools = route
        .legs
        .iter()
        .filter_map(|leg| snapshot.pools.get(leg.pool));
    pools.any(|pool| pool.kind == Kind::Maker)
}

/// What a unit of gas costs in `tokenOut`, from whichever of the two was given.
fn gas_cost(
    snapshot: &Snapshot,
    token_out: Address,
    leg_cost: Option<U256>,
    gas_price: Option<U256>,
) -> Result<f64, RpcErr> {
    match (leg_cost, gas_price) {
        (None, None) => Ok(0.0),
        (Some(cost), None) => Ok(in_128_bits(cost, "legCost")? as f64 / LEG_GAS),
        (None, Some(price)) => {
            let wei = in_128_bits(price, "gasPrice")? as f64;
            let worth = snapshot.worth_of_wei(token_out).ok_or_else(|| {
                RpcErr::ServerError("no pool links tokenOut to ETH; use legCost".to_string())
            })?;
            Ok(wei * worth)
        }
        (Some(_), Some(_)) => one_cost(leg_cost, gas_price).map(|()| 0.0),
    }
}

/// Both tell the same.
fn one_cost(leg_cost: Option<U256>, gas_price: Option<U256>) -> Result<(), RpcErr> {
    if leg_cost.is_some() && gas_price.is_some() {
        let reason = "give legCost or gasPrice, not both";
        return Err(RpcErr::BadParams(reason.to_owned()));
    }
    for (cost, name) in [(leg_cost, "legCost"), (gas_price, "gasPrice")] {
        cost.map(|cost| in_128_bits(cost, name)).transpose()?;
    }
    Ok(())
}

/// One state to quote on, with no more transactions than allowed.
fn one_state(after: Option<&After>, makers: bool) -> Result<(), RpcErr> {
    match after {
        Some(_) if makers => Err(RpcErr::BadParams(
            "give after or makers, not both".to_owned(),
        )),
        Some(after) => after.check(),
        None => Ok(()),
    }
}

/// Quote for the state after transactions that wait in the mempool, rather than the head's.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum After {
    /// All that fit in the next block, the best paid first.
    Pending(Pending),
    /// These, in this order.
    These(Vec<H256>),
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Pending {
    Pending,
}

/// Transactions that one request can name.
const MAX_AFTER: usize = 64;

/// Turns for one kind of work, and how many may wait for one. Those that come then are turned away
/// at once, so that nobody waits behind a crowd.
struct Turns {
    at_once: Semaphore,
    here: Semaphore,
}

impl Turns {
    const fn new(at_once: usize, waiting: usize) -> Self {
        Self {
            at_once: Semaphore::const_new(at_once),
            here: Semaphore::const_new(at_once + waiting),
        }
    }

    async fn next(&'static self) -> Result<Turn, RpcErr> {
        let busy = || RpcErr::ServerError("too many requests for quotes of this kind".to_owned());
        let here = self.here.try_acquire().map_err(|_| busy())?;
        let turn = tokio::time::timeout(QUEUE, self.at_once.acquire()).await;
        let turn = turn.map_err(|_| busy())?;
        Ok(Turn {
            _turn: turn.map_err(|e| RpcErr::Internal(e.to_string()))?,
            _here: here,
        })
    }
}

/// Lasts until it is dropped.
struct Turn {
    _turn: SemaphorePermit<'static>,
    _here: SemaphorePermit<'static>,
}

/// One request at a time looks up new tokens: they would wait for each other in the engine, and with
/// them the update for the next block.
static LOOK_UP: Turns = Turns::new(1, 64);
/// Requests that ask a maker at once. They mostly wait for a network, and run a contract once or
/// twice, so they take no slot of those that run contracts all along. Others do without.
static ASK_MAKER: Semaphore = Semaphore::const_new(2);
/// Requests that run pending transactions. They wait for their turn before they take a slot that
/// requests of other kinds need too. One is enough for `pending`, as all of them share an answer.
static RUN_PENDING: Turns = Turns::new(1, 64);
static RUN_THESE: Turns = Turns::new(2, 8);
/// Searches for a route. They mostly take less than a millisecond, but hundreds of pools can make it
/// many, so they stay off the threads that answer everybody.
static SEARCH: Turns = Turns::new(8, 1_024);
/// Subscriptions that work out what to tell at once. There can be thousands, and each does after
/// every block, on threads that the engine API needs too.
static TELL: Semaphore = Semaphore::const_new(4);
/// How long to wait for a turn.
const QUEUE: Duration = Duration::from_secs(5);

/// Runs what is too long for an async thread, in one of the slots that all public requests share
/// which run contracts. They leave the engine API its threads.
async fn run_heavy<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, RpcErr> + Send + 'static,
) -> Result<T, RpcErr> {
    let permit = acquire_rpc_evm_permit(RpcEvmClass::Heavy, None, "quote queue timeout").await?;
    spawn_rpc_evm_blocking(permit, work).await
}

/// [`run_heavy`] with such a turn. The work keeps it until it is done, also if the request is
/// dropped before.
async fn run_in_turn<T: Send + 'static>(
    turn: Turn,
    work: impl FnOnce() -> Result<T, RpcErr> + Send + 'static,
) -> Result<T, RpcErr> {
    run_heavy(move || {
        let _turn = turn;
        work()
    })
    .await
}

/// Keeps the tokens of a subscription followed for as long as it lasts.
fn hold(engine: &Arc<QuoteEngine>, pairs: &[(Address, Address)]) -> Result<Held, RpcErr> {
    let held = engine.hold(pairs);
    held.ok_or_else(|| RpcErr::ServerError("subscriptions are on too many tokens".to_owned()))
}

/// The turn to look up tokens. It does nothing if all is `settled` once its turn comes.
async fn look_up(
    settled: impl FnOnce() -> bool,
    work: impl FnOnce() -> Result<(), RpcErr> + Send + 'static,
) -> Result<(), RpcErr> {
    let turn = LOOK_UP.next().await?;
    if settled() {
        return Ok(());
    }
    run_in_turn(turn, work).await
}

impl After {
    fn check(&self) -> Result<(), RpcErr> {
        match self {
            Self::These(hashes) if hashes.len() > MAX_AFTER => Err(RpcErr::BadParams(format!(
                "after takes at most {MAX_AFTER} transactions"
            ))),
            _ => Ok(()),
        }
    }

    /// Runs the transactions, which can take some hundred milliseconds.
    async fn run(&self, context: &RpcApiContext) -> Result<Arc<Ahead>, RpcErr> {
        self.check()?;
        let engine = engine(context)?;
        let blockchain = Arc::clone(&context.blockchain);
        let after = self.clone();
        let of = match self {
            Self::Pending(_) => &RUN_PENDING,
            Self::These(_) => &RUN_THESE,
        };
        let turn = of.next().await?;
        let run = move || match after {
            Self::Pending(_) => engine
                .after_mempool(&blockchain.mempool)
                .map_err(|e| RpcErr::ServerError(e.to_string())),
            Self::These(hashes) => {
                let mut transactions = Vec::with_capacity(hashes.len());
                for hash in hashes {
                    let transaction = blockchain
                        .mempool
                        .get_transaction_by_hash(hash)?
                        .ok_or_else(|| {
                            RpcErr::ServerError(format!("no transaction {hash:#x} in the mempool"))
                        })?;
                    let sender = transaction
                        .sender(&NativeCrypto)
                        .map_err(|e| RpcErr::Internal(e.to_string()))?;
                    transactions.push(MempoolTransaction::new(transaction, sender));
                }
                let ahead = engine.after(transactions);
                ahead
                    .map(Arc::new)
                    .map_err(|e| RpcErr::ServerError(e.to_string()))
            }
        };
        run_in_turn(turn, run).await
    }
}

fn engine(context: &RpcApiContext) -> Result<Arc<QuoteEngine>, RpcErr> {
    context.quotes.clone().ok_or_else(|| {
        RpcErr::ServerError(
            "quotes are off; start the node with --quote.pairs or --quote.any".to_string(),
        )
    })
}

/// Has the engine follow two tokens, if it follows any token and does not know these yet.
async fn follow(engine: &Arc<QuoteEngine>, a: Address, b: Address) -> Result<(), RpcErr> {
    if engine.follows(a, b) {
        return Ok(());
    }
    let worker = Arc::clone(engine);
    // Somebody before may have asked for the same. If not, this reads the state and runs contracts.
    look_up(
        || engine.follows(a, b),
        move || {
            let done = worker.follow_tokens(a, b);
            done.map_err(|e| RpcErr::Internal(e.to_string()))
        },
    )
    .await
}

fn describe_legs(snapshot: &Snapshot, route: &Route) -> Vec<Value> {
    let legs = route.legs.iter().filter_map(|leg| {
        let pool = snapshot.pools.get(leg.pool)?;
        let (token_in, token_out) = if leg.zero_for_one {
            (pool.token0, pool.token1)
        } else {
            (pool.token1, pool.token0)
        };
        Some(json!({
            "pool": describe(pool),
            "tokenIn": token_in,
            "tokenOut": token_out,
            "amountIn": format!("{:#x}", leg.amount_in),
            "amountOut": format!("{:#x}", leg.amount_out),
            "borrowed": leg.borrowed,
        }))
    });
    legs.collect()
}

impl RpcHandler for RouteRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        parse_one(params)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        // Before any work is done for it.
        self.amount()?;
        one_cost(self.leg_cost, self.gas_price)?;
        one_state(self.after.as_ref(), self.makers)?;
        follow(&engine(&context)?, self.token_in, self.token_out).await?;
        let ahead = ahead(&context, self.after.as_ref(), self.makers).await?;
        let snapshot = match &ahead {
            Some(ahead) => Arc::clone(&ahead.snapshot),
            None => snapshot(&context)?,
        };
        let turn = SEARCH.next().await?;
        let route = self
            .find_apart(turn, &snapshot)
            .await?
            .ok_or_else(|| RpcErr::ServerError("no route can fill this swap".to_string()))?;
        let mut answer = describe_route(&snapshot, &route);
        if let Some(ahead) = ahead.filter(|_| self.after.is_some()) {
            answer["transactionsAhead"] = json!(ahead.transactions);
        }
        Ok(answer)
    }
}

impl RouteRequest {
    fn amount(&self) -> Result<u128, RpcErr> {
        match in_128_bits(self.amount_in, "amountIn")? {
            0 => Err(RpcErr::BadParams("amountIn is zero".to_owned())),
            amount => Ok(amount),
        }
    }

    /// [`Self::find`] on a thread of its own, which keeps `turn` until it is done.
    async fn find_apart<T: Send + 'static>(
        &self,
        turn: T,
        snapshot: &Arc<Snapshot>,
    ) -> Result<Option<Route>, RpcErr> {
        let (request, snapshot) = (self.clone(), Arc::clone(snapshot));
        let found = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            request.find(&snapshot)
        });
        found.await.map_err(|e| RpcErr::Internal(e.to_string()))?
    }

    fn find(&self, snapshot: &Snapshot) -> Result<Option<Route>, RpcErr> {
        let amount = self.amount()?;
        let gas_price = gas_cost(snapshot, self.token_out, self.leg_cost, self.gas_price)?;
        Ok(snapshot.route(self.token_in, self.token_out, amount, gas_price))
    }
}

fn describe_route(snapshot: &Snapshot, route: &Route) -> Value {
    json!({
        "blockNumber": format!("{:#x}", snapshot.number),
        "blockHash": snapshot.hash,
        "amountOut": format!("{:#x}", route.amount_out),
        "gas": format!("{:#x}", route.gas + SWAP_GAS),
        "legs": describe_legs(snapshot, route),
        "makerPrices": uses_makers(snapshot, route),
    })
}

/// `eth_subscribe` to `quoteRoute`: the answer of `quote_route` now, and again whenever it
/// changes. Nothing is sent for blocks that leave it as it was.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RouteSubscription {
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    leg_cost: Option<U256>,
    gas_price: Option<U256>,
    /// Smallest change of `amountOut` to tell of, in 1e-4 of the amount told last. With zero,
    /// also tells when only the way there changes.
    #[serde(default)]
    min_change_bps: u32,
}

pub(crate) async fn subscribe_route(
    param: Option<&RawValue>,
    context: &RpcApiContext,
    sender: Sender<String>,
) -> Result<Result<Option<String>, ActorError>, RpcErr> {
    let param = param.map(|param| vec![param.to_owned()]);
    let request: RouteSubscription = parse_one(&param)?;
    let min_change = request.min_change_bps;
    let request = RouteRequest {
        token_in: request.token_in,
        token_out: request.token_out,
        amount_in: request.amount_in,
        leg_cost: request.leg_cost,
        gas_price: request.gas_price,
        after: None,
        makers: false,
    };
    // Bad requests fail here rather than in silence later.
    request.amount()?;
    one_cost(request.leg_cost, request.gas_price)?;
    let held = hold(&engine(context)?, &[(request.token_in, request.token_out)])?;
    follow(&engine(context)?, request.token_in, request.token_out).await?;
    let turn = SEARCH.next().await?;
    request.find_apart(turn, &snapshot(context)?).await?;
    let (Some(engine), Some(ws)) = (context.quotes.clone(), context.ws.as_ref()) else {
        return Err(RpcErr::Internal("quotes are off".to_owned()));
    };
    let subscribed = ws.subscription_manager.subscribe_task(sender.clone());
    let (id, stop) = match subscribed.await {
        Ok(Some(subscribed)) => subscribed,
        Ok(None) => return Ok(Ok(None)),
        Err(error) => return Ok(Err(error)),
    };
    let subscription = id.clone();
    tokio::spawn(async move {
        let _held = held;
        tokio::select! {
            () = stop.cancelled() => {}
            () = sender.closed() => {}
            () = tell_routes(&engine, &request, min_change, &subscription, &sender) => {}
        }
    });
    Ok(Ok(Some(id)))
}

/// Sends the route, and again what it changes to, for as long as the engine runs.
async fn tell_routes(
    engine: &Arc<QuoteEngine>,
    request: &RouteRequest,
    min_change: u32,
    subscription: &str,
    sender: &Sender<String>,
) {
    let mut changes = engine.changes();
    // Tell the current route at once.
    changes.mark_changed();
    let mut told: Option<Option<Route>> = None;
    while changes.changed().await.is_ok() {
        // Its tokens stay followed as long as it lasts.
        if let Err(error) = follow(engine, request.token_in, request.token_out).await {
            tracing::debug!(%error, "Tokens of a subscription not followed");
        }
        let Some(snapshot) = engine.snapshot() else {
            continue;
        };
        let Ok(turn) = TELL.acquire().await else {
            return;
        };
        let Ok(route) = request.find_apart(turn, &snapshot).await else {
            continue;
        };
        if told
            .as_ref()
            .is_some_and(|told| !differs(told.as_ref(), route.as_ref(), min_change))
        {
            continue;
        }
        let answer = match &route {
            Some(route) => describe_route(&snapshot, route),
            None => json!({
                "blockNumber": format!("{:#x}", snapshot.number),
                "blockHash": snapshot.hash,
                "amountOut": null,
                "legs": [],
            }),
        };
        // A client that is behind gets the next change instead, whatever it is.
        let notification = subscription_notification(subscription, &answer.to_string());
        told = sender.try_send(notification).is_ok().then_some(route);
    }
}

/// Pairs that one `quotePools` subscription can name.
const MAX_STREAMED_PAIRS: usize = 64;
/// Messages waiting for a client before its pools wait too, so that it later gets one message
/// with the changes of several blocks. Each can be large.
const MAX_WAITING: usize = 8;

/// `eth_subscribe` to `quotePools`: every pool with all its state, and then what changes. The
/// messages are those of `ethrex_quote::stream`, which also has a client.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PoolSubscription {
    /// Only the pools that routes between the two tokens of each pair can use.
    #[serde(default)]
    pairs: Vec<(Address, Address)>,
}

pub(crate) async fn subscribe_pools(
    param: Option<&RawValue>,
    context: &RpcApiContext,
    sender: Sender<String>,
) -> Result<Result<Option<String>, ActorError>, RpcErr> {
    let request: PoolSubscription = match param.filter(|param| param.get() != "null") {
        Some(param) => parse_one(&Some(vec![param.to_owned()]))?,
        None => PoolSubscription::default(),
    };
    if request.pairs.len() > MAX_STREAMED_PAIRS {
        let reason = format!("at most {MAX_STREAMED_PAIRS} pairs");
        return Err(RpcErr::BadParams(reason));
    }
    let engine = engine(context)?;
    let held = hold(&engine, &request.pairs)?;
    for (a, b) in &request.pairs {
        follow(&engine, *a, *b).await?;
    }
    let Some(ws) = context.ws.as_ref() else {
        return Err(RpcErr::Internal("WebSocket server not enabled".to_owned()));
    };
    let subscribed = ws.subscription_manager.subscribe_task(sender.clone());
    let (id, stop) = match subscribed.await {
        Ok(Some(subscribed)) => subscribed,
        Ok(None) => return Ok(Ok(None)),
        Err(error) => return Ok(Err(error)),
    };
    let subscription = id.clone();
    tokio::spawn(async move {
        let _held = held;
        tokio::select! {
            () = stop.cancelled() => {}
            () = sender.closed() => {}
            () = stream_pools(&engine, request.pairs, &subscription, &sender) => {}
        }
    });
    Ok(Ok(Some(id)))
}

/// Sends the pools and their changes for as long as the engine runs.
async fn stream_pools(
    engine: &Arc<QuoteEngine>,
    pairs: Vec<(Address, Address)>,
    subscription: &str,
    sender: &Sender<String>,
) {
    let mut feed = Feed::new(pairs.clone());
    let mut changes = engine.changes();
    changes.mark_changed();
    while changes.changed().await.is_ok() {
        // The tokens stay followed as long as the subscription lasts.
        for (a, b) in &pairs {
            if let Err(error) = follow(engine, *a, *b).await {
                tracing::debug!(%error, "Tokens of a subscription not followed");
            }
        }
        loop {
            while sender.max_capacity() - sender.capacity() > MAX_WAITING {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let Some(snapshot) = engine.snapshot() else {
                break;
            };
            let Ok(turn) = TELL.acquire().await else {
                return;
            };
            // Up to some milliseconds for hundreds of pools at once.
            let told = tokio::task::spawn_blocking(move || {
                let _turn = turn;
                let update = feed.next(&snapshot);
                (update.map(|update| serde_json::to_string(&update)), feed)
            });
            let Ok((update, now)) = told.await else {
                return;
            };
            feed = now;
            match update {
                Some(Ok(update)) => {
                    let notification = subscription_notification(subscription, &update);
                    if sender.send(notification).await.is_err() {
                        return;
                    }
                }
                Some(Err(error)) => {
                    tracing::warn!(%error, "Pools not streamed");
                    return;
                }
                None => break,
            }
        }
    }
}

/// Whether a route is worth telling of after another.
fn differs(old: Option<&Route>, new: Option<&Route>, min_change: u32) -> bool {
    let (Some(old), Some(new)) = (old, new) else {
        return old.is_some() != new.is_some();
    };
    if min_change == 0 {
        // By amounts, as a pool's place in the list is not fixed.
        let amounts = |route: &Route| -> Vec<_> {
            let legs = route.legs.iter();
            legs.map(|leg| (leg.amount_in, leg.amount_out)).collect()
        };
        return amounts(old) != amounts(new);
    }
    let change = U256::from(old.amount_out.abs_diff(new.amount_out)) * U256::from(10_000);
    change >= U256::from(old.amount_out) * U256::from(min_change)
}

/// `quote_swap`: the best route as a transaction to send. The node has run it on the state of
/// the block in the answer: `amountOut` is what came out, and `gasUsed` what it took.
///
/// The transaction calls the router at `to`, which takes `tokenIn` from the sender. With a
/// `sender`, `lacksBalance` and `lacksApproval` say what is still missing before it can be
/// sent. Pools that fail in the run are left out of the route.
///
/// A route through market makers comes with a `fallback`: the route that the same transaction
/// takes in a block without their prices, and what that gave. `minAmountOut` holds for both.
/// Send `gasLimit` along, since an estimate on the head's state only sees the fallback.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwapRequest {
    /// Address zero for ETH itself, as for `token_out`.
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    leg_cost: Option<U256>,
    gas_price: Option<U256>,
    after: Option<After>,
    /// As in `quote_route`.
    #[serde(default)]
    makers: bool,
    sender: Option<Address>,
    /// Who gets the output: the sender if not given.
    recipient: Option<Address>,
    /// How much less than quoted to accept, in 1e-4.
    #[serde(default = "usual_slippage")]
    slippage_bps: u32,
    /// Unix time. 20 minutes if not given.
    deadline: Option<u64>,
    /// The transaction's `maxPriorityFeePerGas`, in wei. Some pools charge more to those that pay a
    /// tip, so the run pays it too.
    #[serde(default)]
    priority_fee: U256,
    /// Ask the maker of `--quote.euclid` for a signed order too, if its prices look better than the
    /// best route. It learns the trade, the sender and the recipient then.
    #[serde(default)]
    requests: bool,
}

fn usual_slippage() -> u32 {
    50
}

impl RpcHandler for SwapRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let request: Self = parse_one(params)?;
        if request.sender.is_none() && request.recipient.is_none() {
            return Err(RpcErr::BadParams("give a sender or a recipient".to_owned()));
        }
        if request.slippage_bps > 10_000 {
            return Err(RpcErr::BadParams("slippageBps is over 10000".to_owned()));
        }
        if request.requests && request.after.is_some() {
            // An order is run on the head's state, so the two could not be compared.
            return Err(RpcErr::BadParams(
                "give after or requests, not both".to_owned(),
            ));
        }
        Ok(request)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let amount_in = in_128_bits(self.amount_in, "amountIn")?;
        if amount_in == 0 {
            return Err(RpcErr::BadParams("amountIn is zero".to_owned()));
        }
        // All of this before any work is done for it.
        one_cost(self.leg_cost, self.gas_price)?;
        one_state(self.after.as_ref(), self.makers)?;
        let tip = u64::try_from(self.priority_fee)
            .map_err(|_| RpcErr::BadParams("priorityFee is too large".to_owned()))?;
        follow(&engine(&context)?, self.token_in, self.token_out).await?;
        let ahead = ahead(&context, self.after.as_ref(), self.makers).await?;
        let current = match &ahead {
            Some(ahead) => Arc::clone(&ahead.snapshot),
            None => snapshot(&context)?,
        };
        let gas_price = gas_cost(&current, self.token_out, self.leg_cost, self.gas_price)?;
        let order = Order {
            token_in: self.token_in,
            token_out: self.token_out,
            amount_in,
            gas_price,
            sender: self.sender,
            recipient: self.recipient,
            slippage: self.slippage_bps,
            deadline: self.deadline,
            tip,
        };
        let engine = engine(&context)?;
        let transactions = ahead.as_ref().map(|ahead| ahead.transactions);
        let transactions = transactions.filter(|_| self.after.is_some());
        // It runs transactions.
        let finder = Arc::clone(&engine);
        let mut swap = run_heavy(move || {
            Ok(match ahead {
                Some(ahead) => finder.swap_after(&order, &ahead),
                None => finder.swap(&order),
            })
        })
        .await?;
        if self.requests
            && let Ok(asking) = ASK_MAKER.try_acquire()
        {
            let asked = tokio::task::spawn_blocking(move || {
                // Until it is done, even if the request is dropped before.
                let _asking = asking;
                engine.or_by_request(&order, swap)
            });
            swap = asked.await.map_err(|e| RpcErr::Internal(e.to_string()))?;
        }
        let swap = swap.map_err(|e| match e {
            SwapError::Quote(e) => RpcErr::Internal(e.to_string()),
            e => RpcErr::ServerError(e.to_string()),
        })?;
        let mut answer = json!({
            "blockNumber": format!("{:#x}", swap.snapshot.number),
            "blockHash": swap.snapshot.hash,
            "amountOut": format!("{:#x}", swap.amount_out),
            "minAmountOut": format!("{:#x}", swap.min_out),
            "gasUsed": format!("{:#x}", swap.gas),
            "gasLimit": format!("{:#x}", swap.gas_limit),
            "to": swap.to,
            "value": format!("{:#x}", swap.value),
            "data": format!("0x{}", hex::encode(&swap.data)),
            "routerDeployed": !swap.undeployed,
            "legs": describe_legs(&swap.snapshot, &swap.route),
            "makerPrices": uses_makers(&swap.snapshot, &swap.route),
        });
        if let Some(filled) = &swap.filled {
            // Our router has no part in it.
            answer["routerDeployed"] = Value::Null;
            answer["order"] = json!({
                "maker": filled.maker,
                "until": filled.until,
            });
        }
        if let Some(transactions) = transactions {
            answer["transactionsAhead"] = json!(transactions);
        }
        if let Some(fallback) = &swap.fallback {
            answer["fallback"] = json!({
                "amountOut": format!("{:#x}", fallback.amount_out),
                "gasUsed": format!("{:#x}", fallback.gas),
                "legs": describe_legs(&fallback.snapshot, &fallback.route),
            });
        }
        if let Some(lacks) = swap.lacks {
            answer["lacksBalance"] = json!(lacks.balance);
            answer["lacksApproval"] = json!(lacks.approval);
        }
        Ok(answer)
    }
}

/// `quote_pools`: the pools quoted, and the block they are at.
#[derive(Debug)]
pub struct PoolsRequest;

impl RpcHandler for PoolsRequest {
    fn parse(_: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(Self)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let snapshot = snapshot(&context)?;
        Ok(json!({
            "blockNumber": format!("{:#x}", snapshot.number),
            "blockHash": snapshot.hash,
            "pools": snapshot.pools.iter().map(describe).collect::<Vec<_>>(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_quote_engine::Leg;

    fn parse<T: RpcHandler>(request: Value) -> Result<T, RpcErr> {
        T::parse(&Some(vec![
            RawValue::from_string(request.to_string()).unwrap(),
        ]))
    }

    #[test]
    fn tells_only_of_changes_that_matter() {
        let route = |amount_out| Route {
            legs: vec![Leg {
                pool: 0,
                zero_for_one: true,
                amount_in: 5,
                amount_out,
                borrowed: false,
            }],
            amount_out,
            gas: 0,
        };
        let (a, b) = (route(10_000), route(10_004));
        assert!(differs(None, Some(&a), 50) && differs(Some(&a), None, 50));
        assert!(!differs(None, None, 0) && !differs(Some(&a), Some(&a), 0));
        assert!(differs(Some(&a), Some(&b), 0) && differs(Some(&a), Some(&b), 4));
        assert!(!differs(Some(&a), Some(&b), 5));
    }

    /// Beyond those at work and a few who wait, nobody has to wait to hear that it is too much.
    #[tokio::test]
    async fn a_crowd_is_turned_away_at_once() {
        static FEW: Turns = Turns::new(1, 2);
        let first = FEW.next().await.unwrap();
        let waiting: Vec<_> = (0..2).map(|_| tokio::spawn(FEW.next())).collect();
        tokio::task::yield_now().await;
        let started = std::time::Instant::now();
        assert!(FEW.next().await.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(first);
        // Each of these lets go of its turn at once.
        for turn in waiting {
            assert!(turn.await.unwrap().is_ok());
        }
        assert!(FEW.next().await.is_ok());
    }

    /// A look-up whose request is gone goes on, and the next one waits for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_request_keeps_its_turn_until_the_work_is_done() {
        let (started, wait) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn(look_up(
            || false,
            move || {
                started.send(()).unwrap();
                let _ = finished.recv();
                Ok(())
            },
        ));
        tokio::task::spawn_blocking(move || wait.recv().unwrap())
            .await
            .unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let next = look_up(|| false, || Ok(()));
        tokio::pin!(next);
        let early = tokio::time::timeout(Duration::from_millis(200), &mut next).await;
        assert!(early.is_err(), "two look-ups at once");
        finish.send(()).unwrap();
        next.await.unwrap();
    }

    #[test]
    fn swaps_need_someone_to_pay_and_sane_numbers() {
        let one = Address::repeat_byte(1);
        let base = json!({"tokenIn": one, "tokenOut": Address::zero(), "amountIn": "0x5"});
        assert!(parse::<RouteRequest>(base.clone()).is_ok());
        assert!(parse::<SwapRequest>(base.clone()).is_err());
        let with = |field: &str, value: Value| {
            let mut request = base.clone();
            request["sender"] = json!(one);
            request[field] = value;
            parse::<SwapRequest>(request)
        };
        assert_eq!(
            with("gasPrice", json!("0x3b9aca00")).unwrap().slippage_bps,
            50
        );
        assert!(with("slippageBps", json!(10_001)).is_err());
        assert!(with("slippage", json!(1)).is_err());
        assert!(with("after", json!("pending")).is_ok());
        assert!(with("after", json!([H256::zero()])).is_ok());
        assert!(with("after", json!("latest")).is_err());
        let after = |count| After::These(vec![H256::zero(); count]).check();
        assert!(after(MAX_AFTER).is_ok() && after(MAX_AFTER + 1).is_err());
        assert!(with("makers", json!(true)).unwrap().makers);
        assert!(with("requests", json!(true)).unwrap().requests);
    }
}
