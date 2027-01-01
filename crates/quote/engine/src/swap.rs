//! Swaps ready to send: the route as a call to the router contract, run in the node's EVM on
//! the latest state before it is handed out.
//!
//! The run needs neither the sender's tokens nor the router to be there: both are lent to it for
//! the test. So the output and the gas are what the transaction gets if it is the first in the
//! next block and the sender holds and has approved the tokens.

use crate::{
    Ahead, Exchange, Kind, Pool, QuoteEngine, QuoteError, Snapshot, V4_MANAGER, as_erc20,
    ask::next_header,
    building::quietly,
    ekubo, hex, pinned, pinned_apart,
    request::{Filled, Signed},
};
use bytes::Bytes;
use ethrex_blockchain::vm::{
    OverlaidVmDatabase, ReplayedVmDatabase, StateOverride, StorageMode, StoreVmDatabase,
    synthetic_code,
};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::POST_OSAKA_GAS_LIMIT_CAP,
    types::{AccountUpdate, BlockHeader, Code, GenericTransaction, TxKind},
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::CachingDatabase;
use ethrex_quote::{Leg, Route};
use ethrex_vm::{DynVmDatabase, Evm, ExecutionResult, VmDatabase, backends::ExecutionGasCap};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

/// Built by `contracts/build.sh`.
const ROUTER_INIT: &str = include_str!("../contracts/Router.init.hex");
const ROUTER_CODE: &str = include_str!("../contracts/Router.hex");
/// A contract, the same on most chains, that deploys any code at an address that follows from
/// the code. So the router's address is known before anyone has deployed it.
const DEPLOYER: Address = H160(hex(b"4e59b44847b379578588920ca78fbf26c0b4956c"));

/// What the router calls each kind of pool, and the marks it adds.
const V2: u8 = 0;
const V3: u8 = 1;
const V4: u8 = 2;
const CURVE: u8 = 3;
const FLUID: u8 = 4;
const VAULT: u8 = 5;
const RING: u8 = 6;
const MAKER: u8 = 7;
const CONVERTER: u8 = 8;
const BALANCER: u8 = 9;
const MAVERICK: u8 = 10;
const CURVE_UNEQUAL: u8 = 11;
const EKUBO: u8 = 12;
const EKUBO_V2: u8 = 13;
const FORWARD: u8 = 0x80;
const LOAN: u8 = 0x40;
/// Marks two routes, the second for when the first does not work out.
const TRY: u8 = 2;

/// Selector of `swap(address,uint256,address,uint256,address,uint256,bytes)`.
static SWAP: LazyLock<[u8; 4]> =
    LazyLock::new(|| selector("swap(address,uint256,address,uint256,address,uint256,bytes)"));
static ROUTER: LazyLock<(Address, (H256, Code))> = LazyLock::new(|| {
    let code = |text: &str| hex::decode(text.trim()).unwrap_or_default();
    let init = keccak(code(ROUTER_INIT));
    let hash = keccak([&[0xff], DEPLOYER.as_bytes(), &[0; 32], &init.0].concat());
    (
        Address::from(hash),
        synthetic_code(code(ROUTER_CODE).into()),
    )
});

/// Sends the test when the caller does not say who will send the swap.
const SOMEONE: Address = H160(hex(b"00000000000000000000000000000000005e11e2"));
/// The most a transaction may take.
pub(crate) const GAS: u64 = POST_OSAKA_GAS_LIMIT_CAP;
/// How long the search for a swap that works may go on. Pools and tokens that fail are tried one by
/// one, and anybody can make hundreds that take all the gas they get. Mostly the first one works.
const LONGEST: Duration = Duration::from_secs(if cfg!(debug_assertions) { 60 } else { 3 });
/// The most that a token may take to answer a question. A balance is a few reads.
pub(crate) const ANSWER_GAS: u64 = 500_000;
/// Slots that are tried for the one that an answer goes by. Anybody can write a token that reads
/// thousands.
const MOST_READ: usize = 32;
/// What a swap takes whatever its route: the transaction, and moving the tokens in and out.
/// Measured.
pub const SWAP_GAS: u64 = 90_000;
/// Routes tried, each without the pools that failed before.
const TRIES: usize = 4;
/// Seconds a swap stays good if the caller does not say.
pub(crate) const PATIENCE: u64 = 20 * 60;

/// The router's address, whether or not it is deployed there.
pub fn router() -> Address {
    ROUTER.0
}

#[derive(Clone, Copy, Debug)]
pub struct Order {
    /// Address zero for ETH itself, as for `token_out`.
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: u128,
    /// What a unit of gas costs in `token_out`.
    pub gas_price: f64,
    pub sender: Option<Address>,
    /// The sender if not given.
    pub recipient: Option<Address>,
    /// How much less than quoted to accept, in 1e-4.
    pub slippage: u32,
    /// Unix time.
    pub deadline: Option<u64>,
    /// What the transaction will pay a builder for each unit of gas, in wei. Some pools charge more
    /// for it. Only the test runs know: the search goes by the fees without a tip.
    pub tip: u64,
}

/// A transaction, and what it did when tried on the state of `snapshot`.
#[derive(Clone, Debug)]
pub struct Swap {
    pub snapshot: Arc<Snapshot>,
    pub route: Route,
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
    pub min_out: u128,
    /// What came out in the test, and the gas it took.
    pub amount_out: u128,
    pub gas: u64,
    /// Gas to send along.
    pub gas_limit: u64,
    /// What runs instead in a block without the makers' prices.
    pub fallback: Option<Fallback>,
    /// The maker whose signed order this fills, at its contract instead of the router. There is no
    /// route then.
    pub filled: Option<Filled>,
    /// The router still has to be deployed.
    pub undeployed: bool,
    /// What the sender still lacks: tokens, and leave for the router to take them. Only known
    /// with a sender.
    pub lacks: Option<Lacks>,
}

/// A route without market makers, and what the same transaction did when tried without their
/// prices.
#[derive(Clone, Debug)]
pub struct Fallback {
    pub snapshot: Arc<Snapshot>,
    pub route: Route,
    pub amount_out: u128,
    pub gas: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lacks {
    pub balance: bool,
    pub approval: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SwapError {
    #[error(transparent)]
    Quote(#[from] QuoteError),
    #[error("no quotes yet")]
    NotReady,
    #[error("no route can fill this swap")]
    NoRoute,
    #[error("cannot test swaps of token {0:#x}: its balances are not kept in a plain mapping")]
    OddToken(Address),
    #[error("every route found failed when tried: {0}")]
    Failed(String),
}

impl QuoteEngine {
    /// Finds the best route, builds the transaction and tries it. Pools that fail are left out
    /// and the search goes on.
    pub fn swap(&self, order: &Order) -> Result<Swap, SwapError> {
        let snapshot = self.snapshot().ok_or(SwapError::NotReady)?;
        self.swap_from(order, snapshot, Vec::new(), None)
    }

    /// As [`Self::swap`], after the transactions that `ahead` has run. If that is the prices of
    /// market makers, the swap also has a route for blocks without them.
    pub fn swap_after(&self, order: &Order, ahead: &Ahead) -> Result<Swap, SwapError> {
        if let Some(built) = &ahead.built {
            return quietly(|| {
                let snapshot = Arc::clone(&ahead.snapshot);
                let bench = Bench::in_block(self, &self.header(&snapshot)?, ahead, built)?;
                self.swap_on(order, snapshot, &bench, built.timestamp)
            });
        }
        let snapshot = Arc::clone(&ahead.snapshot);
        let swap = self.swap_from(order, snapshot, ahead.changes.clone(), ahead.time)?;
        let Some(without) = &ahead.without_makers else {
            return Ok(swap);
        };
        let pools = &swap.snapshot.pools;
        let mut legs = swap.route.legs.iter();
        if !legs.any(|leg| pools[leg.pool].kind == Kind::Maker) {
            return Ok(swap);
        }
        match self.swap_from(order, Arc::clone(without), Vec::new(), ahead.time) {
            Ok(spare) => self.with_fallback(order, ahead, swap, spare),
            // Nobody else fills it.
            Err(SwapError::NoRoute | SwapError::Failed(_)) => Ok(swap),
            Err(error) => Err(error),
        }
    }

    /// One transaction of two swaps: `first`, which needs the prices in `ahead`, and `spare` for
    /// when it gives less than `spare` would. Gives `spare` alone where makers do not pay.
    fn with_fallback(
        &self,
        order: &Order,
        ahead: &Ahead,
        first: Swap,
        spare: Swap,
    ) -> Result<Swap, SwapError> {
        let encoded = |swap: &Swap| {
            encode(
                &swap.snapshot.pools,
                &swap.route,
                order.token_in,
                order.amount_in,
            )
            .ok_or(SwapError::NoRoute)
        };
        let (tried, other) = (encoded(&first)?, encoded(&spare)?);
        let most = u32::try_from(first.gas_limit).unwrap_or(u32::MAX);
        let length = u32::try_from(tried.len()).map_err(|_| SwapError::NoRoute)?;
        let mut legs = vec![TRY];
        legs.extend(spare.amount_out.to_be_bytes());
        legs.extend(most.to_be_bytes());
        legs.extend(small(length));
        legs.extend(tried);
        legs.extend(other);
        let header = self.header(&first.snapshot)?;
        let sender = order.sender.unwrap_or(SOMEONE);
        let deadline = order.deadline.unwrap_or(header.timestamp + PATIENCE);
        let to = order.recipient.unwrap_or(sender);
        let data = call(order, spare.min_out, to, deadline, &legs);
        // The first route may use up all it gets before it fails.
        let gas_limit = u64::from(most) + spare.gas_limit;
        if gas_limit > GAS {
            // No transaction may take that much.
            return Ok(spare);
        }
        let run = |changes| {
            let bench = Bench::after(self, &header, changes, ahead.time)?;
            let (token, amount) = (order.token_in, order.amount_in);
            bench.run(token, amount, sender, data.clone(), gas_limit, order.tip)
        };
        let (Ok((with, gas)), Ok((without, fallback_gas))) =
            (run(ahead.changes.clone())?, run(Vec::new())?)
        else {
            return Ok(spare);
        };
        // About every other block has the prices. So what they add has to pay for the gas lost in
        // the others.
        let extra = |gas: u64| (gas as f64 - spare.gas as f64) * order.gas_price;
        let gain = with as f64 - spare.amount_out as f64 - extra(gas);
        let loss = spare.amount_out as f64 - without as f64 + extra(fallback_gas);
        if gain <= loss {
            return Ok(spare);
        }
        Ok(Swap {
            data,
            min_out: spare.min_out,
            amount_out: with,
            gas,
            gas_limit,
            fallback: Some(Fallback {
                snapshot: spare.snapshot,
                route: spare.route,
                amount_out: without,
                gas: fallback_gas,
            }),
            ..first
        })
    }

    fn swap_from(
        &self,
        order: &Order,
        snapshot: Arc<Snapshot>,
        changes: Vec<AccountUpdate>,
        time: Option<u64>,
    ) -> Result<Swap, SwapError> {
        let header = self.header(&snapshot)?;
        let bench = Bench::after(self, &header, changes, time)?;
        self.swap_on(order, snapshot, &bench, header.timestamp)
    }

    /// `now` is what a swap without a deadline of its own counts from.
    fn swap_on(
        &self,
        order: &Order,
        snapshot: Arc<Snapshot>,
        bench: &Bench,
        now: u64,
    ) -> Result<Swap, SwapError> {
        let sender = order.sender.unwrap_or(SOMEONE);
        let deadline = order.deadline.unwrap_or(now + PATIENCE);
        let mut left_out = Vec::new();
        let mut reason = String::new();
        let mut tries = 0;
        let started = Instant::now();
        while tries < TRIES && started.elapsed() < LONGEST {
            let route = snapshot
                .route_without(
                    order.token_in,
                    order.token_out,
                    order.amount_in,
                    order.gas_price,
                    &left_out,
                )
                // Dust can be worth nothing.
                .filter(|route| route.amount_out > 0)
                .ok_or(if left_out.is_empty() {
                    SwapError::NoRoute
                } else {
                    SwapError::Failed(reason.clone())
                })?;
            // Each time around leaves out another pool, so this ends.
            let unfunded = bench.unfunded(&snapshot.pools, &route);
            if !unfunded.is_empty() {
                left_out.extend(unfunded);
                reason = "nobody lends enough for the route".to_owned();
                continue;
            }
            tries += 1;
            let min_out = keep(route.amount_out, order.slippage);
            let legs = encode(&snapshot.pools, &route, order.token_in, order.amount_in)
                .ok_or(SwapError::NoRoute)?;
            let data = call(
                order,
                min_out,
                order.recipient.unwrap_or(sender),
                deadline,
                &legs,
            );
            let (token, amount) = (order.token_in, order.amount_in);
            match bench.run(token, amount, sender, data.clone(), GAS, order.tip)? {
                Ok((amount_out, gas)) => {
                    let lacks = match order.sender {
                        Some(sender) => {
                            Some(bench.lacks(order.token_in, order.amount_in, sender, router())?)
                        }
                        None => None,
                    };
                    return Ok(Swap {
                        route,
                        to: router(),
                        value: value(order.token_in, order.amount_in),
                        data,
                        min_out,
                        amount_out,
                        gas,
                        gas_limit: (gas + gas / 2).min(GAS),
                        fallback: None,
                        filled: None,
                        undeployed: bench.undeployed(),
                        lacks,
                        snapshot,
                    });
                }
                Err(why) => reason = why,
            }
            // Find the pools to blame: those that fail alone too.
            let before = left_out.len();
            for leg in &route.legs {
                if started.elapsed() >= LONGEST {
                    return Err(SwapError::Failed(reason));
                }
                let pool = &snapshot.pools[leg.pool];
                let (sold, bought) = sides(pool, leg.zero_for_one);
                let (sold, bought) = (as_erc20(sold), as_erc20(bought));
                let alone = Route {
                    legs: vec![Leg {
                        borrowed: false,
                        ..*leg
                    }],
                    amount_out: leg.amount_out,
                    gas: 0,
                };
                let legs = encode(&snapshot.pools, &alone, sold, leg.amount_in);
                let legs = legs.ok_or(SwapError::NoRoute)?;
                let part = Order {
                    token_in: sold,
                    token_out: bought,
                    amount_in: leg.amount_in,
                    ..*order
                };
                let least = keep(leg.amount_out, order.slippage);
                let data = call(&part, least, SOMEONE, deadline, &legs);
                if !matches!(
                    bench.run(sold, leg.amount_in, SOMEONE, data, GAS, order.tip),
                    Ok(Ok(_))
                ) {
                    left_out.push(leg.pool);
                }
            }
            if left_out.len() == before {
                // They only fail together. Go on without the one that matters least, or without
                // more of them if it is gas that they lack.
                let mut legs: Vec<&Leg> = route.legs.iter().collect();
                legs.sort_unstable_by_key(|leg| leg.amount_in);
                let short = route.gas + SWAP_GAS > GAS / 4 * 3;
                let without = if short { legs.len().div_ceil(4) } else { 1 };
                left_out.extend(legs.iter().take(without).map(|leg| leg.pool));
            }
        }
        Err(SwapError::Failed(reason))
    }
}

/// `amount` less a share in 1e-4.
fn keep(amount: u128, slippage: u32) -> u128 {
    let kept = U256::from(amount) * U256::from(10_000 - slippage.min(10_000)) / 10_000;
    kept.low_u128().max(1)
}

fn value(token: Address, amount: u128) -> U256 {
    if token.is_zero() {
        amount.into()
    } else {
        U256::zero()
    }
}

/// The token sold and the token bought, zero for ETH.
fn sides(pool: &Pool, zero_for_one: bool) -> (Address, Address) {
    if zero_for_one {
        (pool.token0, pool.token1)
    } else {
        (pool.token1, pool.token0)
    }
}

/// The last three bytes of a number.
fn small(n: u32) -> [u8; 3] {
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

/// The route in the router's own format, which `Router.sol` describes.
fn encode(pools: &[Pool], route: &Route, token_in: Address, amount_in: u128) -> Option<Vec<u8>> {
    let mut held: HashMap<Address, u128> = HashMap::from([(as_erc20(token_in), amount_in)]);
    let mut owed: HashMap<Address, u128> = HashMap::new();
    let mut in_lock = false;
    let mut legs = vec![0];
    for leg in &route.legs {
        let pool = pools.get(leg.pool)?;
        let (sold, bought) = sides(pool, leg.zero_for_one);
        let token = as_erc20(sold);
        let (kind, first, second, hooks) = match pool.kind {
            Kind::V2 { exchange } => {
                let kind = if exchange == Exchange::Ring { RING } else { V2 };
                (kind, exchange.keep(), 0, Address::zero())
            }
            Kind::V3 { .. } => (V3, 0, 0, Address::zero()),
            Kind::V4 {
                fee,
                spacing,
                hooks,
                ..
            } => (V4, fee, spacing as u32, hooks),
            Kind::Ekubo { extension, .. } => {
                let old = pool.address == ekubo::CORE_V2;
                (if old { EKUBO_V2 } else { EKUBO }, 0, 0, extension)
            }
            Kind::Curve { .. } => {
                let (from, to) = pool.turned(leg.zero_for_one)?;
                (CURVE, from as u32, to as u32, Address::zero())
            }
            Kind::CurveTried { unequal, .. } => {
                let (from, to) = pool.turned(leg.zero_for_one)?;
                let kind = if unequal { CURVE_UNEQUAL } else { CURVE };
                (kind, from as u32, to as u32, Address::zero())
            }
            Kind::Balancer => (BALANCER, 0, 0, Address::zero()),
            Kind::Maverick => (MAVERICK, 0, 0, Address::zero()),
            Kind::Fluid { .. } => (FLUID, 0, 0, Address::zero()),
            Kind::Vault => (VAULT, 0, 0, Address::zero()),
            Kind::Maker => (MAKER, 0, 0, Address::zero()),
            Kind::Converter(how) => (CONVERTER, how as u32, 0, Address::zero()),
        };
        let has = held.entry(token).or_default();
        let planned = if leg.borrowed {
            *owed.entry(token).or_default() += leg.amount_in;
            leg.amount_in
        } else {
            let free = has.checked_sub(owed.get(&token).copied().unwrap_or_default())?;
            *has = has.checked_sub(leg.amount_in)?;
            free
        };
        *held.entry(as_erc20(bought)).or_default() += leg.amount_out;
        in_lock |= leg.borrowed || kind == V4;
        let direction = if leg.zero_for_one { FORWARD } else { 0 };
        let loan = if leg.borrowed { LOAN } else { 0 };
        legs.push(kind | direction | loan);
        legs.extend(match pool.kind {
            Kind::Ekubo { fee, spacing, .. } => {
                // The contract is always the same, so the rest of the settings goes there.
                let marked = spacing != 0 && kind == EKUBO;
                let ranges = if marked { 1 << 31 } else { 0 };
                let mut place = [0; 20];
                place[..8].copy_from_slice(&fee.to_be_bytes());
                place[8..12].copy_from_slice(&(ranges | spacing.unsigned_abs()).to_be_bytes());
                place
            }
            _ => pool.address.0,
        });
        legs.extend(sold.0);
        legs.extend(bought.0);
        legs.extend(leg.amount_in.to_be_bytes());
        legs.extend(planned.to_be_bytes());
        legs.extend(small(first));
        legs.extend(small(second));
        legs.extend(hooks.0);
    }
    legs[0] = u8::from(in_lock);
    Some(legs)
}

/// Calldata of the router's `swap`.
fn call(order: &Order, min_out: u128, to: Address, deadline: u64, legs: &[u8]) -> Bytes {
    let word = |n: u128| U256::from(n).to_big_endian();
    let mut data = SWAP.to_vec();
    data.extend(H256::from(order.token_in).0);
    data.extend(word(order.amount_in));
    data.extend(H256::from(order.token_out).0);
    data.extend(word(min_out));
    data.extend(H256::from(to).0);
    data.extend(word(deadline.into()));
    data.extend(word(7 * 32));
    data.extend(word(legs.len() as u128));
    data.extend(legs);
    data.resize(data.len().next_multiple_of(32) + 4, 0);
    data.into()
}

fn selector(signature: &str) -> [u8; 4] {
    let hash = keccak(signature.as_bytes());
    [hash.0[0], hash.0[1], hash.0[2], hash.0[3]]
}

/// Where transactions are tried: the state of a block, with what is missing added.
pub(crate) struct Bench<'a> {
    engine: &'a QuoteEngine,
    state: ReplayedVmDatabase<StoreVmDatabase>,
    next: BlockHeader,
    /// It has changes that are in no block yet.
    ahead: bool,
}

type Overrides = BTreeMap<Address, StateOverride>;

impl<'a> Bench<'a> {
    pub fn new(engine: &'a QuoteEngine, head: &BlockHeader) -> Result<Self, QuoteError> {
        Self::after(engine, head, Vec::new(), None)
    }

    /// On the state of `head` with changes on top. `time` is the next block's, if known.
    pub fn after(
        engine: &'a QuoteEngine,
        head: &BlockHeader,
        changes: Vec<AccountUpdate>,
        time: Option<u64>,
    ) -> Result<Self, QuoteError> {
        let mut next = next_header(head);
        next.timestamp = time.unwrap_or(next.timestamp);
        let state = pinned(&engine.store, head)?;
        Ok(Self {
            ahead: !changes.is_empty(),
            engine,
            state: ReplayedVmDatabase::new(state, changes),
            next,
        })
    }

    /// In a block that the node has built, after its transactions.
    pub fn in_block(
        engine: &'a QuoteEngine,
        head: &BlockHeader,
        ahead: &Ahead,
        built: &BlockHeader,
    ) -> Result<Self, QuoteError> {
        Ok(Self {
            engine,
            state: ReplayedVmDatabase::new(
                pinned_apart(&engine.store, head)?,
                ahead.changes.clone(),
            ),
            next: built.clone(),
            ahead: true,
        })
    }

    fn overlaid(
        &self,
        overrides: Overrides,
    ) -> OverlaidVmDatabase<ReplayedVmDatabase<StoreVmDatabase>> {
        // Blocks from this one on have no hash yet. Its parent has one.
        let first = self.next.number;
        OverlaidVmDatabase::new(self.state.clone(), Arc::new(overrides), first)
    }

    fn vm(&self, overrides: Overrides) -> Evm {
        let state = self.overlaid(overrides);
        Evm::new_for_l1(state, Arc::new(NativeCrypto))
    }

    /// Runs a call to the router from `sender`, who has just enough of `token`, all approved.
    /// Gives the output and the gas, or why it failed.
    fn run(
        &self,
        token: Address,
        amount: u128,
        sender: Address,
        data: Bytes,
        gas: u64,
        tip: u64,
    ) -> Result<Result<(u128, u64), String>, SwapError> {
        let (overrides, tx) = self.prepare(token, amount, sender, data)?;
        Ok(self.execute(overrides, tx, gas, tip, 32))
    }

    /// Fills a maker's order from `sender`, lent what it takes as in [`Self::run`].
    pub fn fill(
        &self,
        order: &Order,
        sender: Address,
        signed: &Signed,
    ) -> Result<Result<(u128, u64), String>, SwapError> {
        let (token, amount) = (order.token_in, order.amount_in);
        let (overrides, tx) =
            self.prepare_at(signed.to, token, amount, sender, signed.data.clone())?;
        // What was paid, what was taken, and which order it was.
        Ok(self.execute(overrides, tx, GAS, order.tip, 96))
    }

    /// The first number of an answer that is `size` bytes long, and the gas.
    fn execute(
        &self,
        mut overrides: Overrides,
        mut tx: GenericTransaction,
        gas: u64,
        tip: u64,
        size: usize,
    ) -> Result<(u128, u64), String> {
        tx.gas = Some(gas);
        if tip > 0 {
            // Contracts tell the tip from the gas price, which then has to be paid.
            let base = self.next.base_fee_per_gas.unwrap_or_default();
            let price = U256::from(base) + U256::from(tip);
            tx.gas_price = price;
            let purse = overrides.entry(tx.from).or_default();
            purse.balance = Some(tx.value + price * U256::from(gas));
        }
        let done =
            self.vm(overrides)
                .simulate_tx_from_generic(&tx, &self.next, ExecutionGasCap::Lifted);
        match done {
            Ok(ExecutionResult::Success {
                output, gas_used, ..
            }) if output.len() == size => {
                let first = U256::from_big_endian(&output[..32]);
                u128::try_from(first)
                    .map(|out| (out, gas_used))
                    .map_err(|_| "too much".to_owned())
            }
            Ok(ExecutionResult::Success { .. }) => Err("no answer".to_owned()),
            Ok(ExecutionResult::Revert { output, .. }) => {
                Err(format!("reverted with 0x{}", hex::encode(output)))
            }
            Ok(ExecutionResult::Halt { reason, .. }) => Err(reason),
            Err(error) => Err(error.to_string()),
        }
    }

    /// What a run needs: the router and the sender's tokens in place, and the call.
    fn prepare(
        &self,
        token: Address,
        amount: u128,
        sender: Address,
        data: Bytes,
    ) -> Result<(Overrides, GenericTransaction), SwapError> {
        let (router, code) = &*ROUTER;
        let (mut overrides, tx) = self.prepare_at(*router, token, amount, sender, data)?;
        overrides.entry(*router).or_default().code = Some(code.clone());
        Ok((overrides, tx))
    }

    /// The same for any contract that takes the token from its caller.
    fn prepare_at(
        &self,
        to: Address,
        token: Address,
        amount: u128,
        sender: Address,
        data: Bytes,
    ) -> Result<(Overrides, GenericTransaction), SwapError> {
        let mut overrides = Overrides::new();
        // Gas is free here, so ETH is only needed to be sold.
        overrides.entry(sender).or_default().balance = Some(value(token, amount));
        if !token.is_zero() {
            let mut slots = BTreeMap::new();
            for question in [
                question("balanceOf(address)", &[sender]),
                question("allowance(address,address)", &[sender, to]),
            ] {
                slots.insert(self.slot(token, question)?, U256::from(amount));
            }
            overrides.entry(token).or_default().storage_mode = StorageMode::Diff(slots);
        }
        let tx = GenericTransaction {
            from: sender,
            to: TxKind::Call(to),
            value: value(token, amount),
            input: data,
            gas: Some(GAS),
            ..Default::default()
        };
        Ok((overrides, tx))
    }

    /// The test of a swap in one pool.
    fn alone(
        &self,
        pool: &Pool,
        zero_for_one: bool,
        amount: u128,
    ) -> Result<(Overrides, GenericTransaction), SwapError> {
        let (sold, data) = swap_alone(pool, zero_for_one, amount).ok_or(SwapError::NoRoute)?;
        self.prepare(sold, amount, SOMEONE, data)
    }

    /// Tries swaps in one pool. `None` if one of the tokens is too odd for that.
    pub fn sampler(&self, pool: &Pool, zero_for_one: bool) -> Option<Sampler> {
        let (overrides, mut tx) = self.alone(pool, zero_for_one, MOST).ok()?;
        tx.gas = Some(SWAP_GAS + SAMPLE_GAS);
        let state = self.overlaid(overrides);
        let state: DynVmDatabase = Box::new(state);
        Some(Sampler {
            state: Arc::new(CachingDatabase::new(Arc::new(state), true)),
            tx,
            next: self.next.clone(),
            later: next_header(&self.next),
            pool: pool.clone(),
            zero_for_one,
            gas: Vec::new(),
            left: ALL_SAMPLES_GAS,
        })
    }

    /// The storage that a swap in one pool goes by, whether or not it succeeds, without what
    /// only the test needs.
    pub fn reads(&self, pool: &Pool, zero_for_one: bool, amount: u128) -> Vec<(Address, H256)> {
        let Ok((overrides, mut tx)) = self.alone(pool, zero_for_one, amount) else {
            return Vec::new();
        };
        // As for the samples themselves.
        tx.gas = Some(SWAP_GAS + SAMPLE_GAS);
        let lent = overrides.clone();
        let Ok((_, list, _)) = self.vm(overrides).create_access_list(&tx, &self.next) else {
            return Vec::new();
        };
        let is_lent = |address: &Address, slot: &H256| {
            matches!(
                lent.get(address).map(|o| &o.storage_mode),
                Some(StorageMode::Diff(slots)) if slots.contains_key(slot)
            )
        };
        list.into_iter()
            .flat_map(|(address, slots)| slots.into_iter().map(move |slot| (address, slot)))
            .filter(|(address, slot)| *address != router() && !is_lent(address, slot))
            .collect()
    }

    /// The storage slot of a token that decides its answer to a question. Tokens differ in where
    /// they keep balances, so this looks at what the answer reads.
    fn slot(&self, token: Address, question: Bytes) -> Result<H256, SwapError> {
        let key = (token, question.clone());
        let slots = || self.engine.slots.lock().unwrap_or_else(|e| e.into_inner());
        let tx = GenericTransaction {
            to: TxKind::Call(token),
            input: question,
            gas: Some(ANSWER_GAS),
            ..Default::default()
        };
        // Whether the answer is what the slot holds.
        let answers = |slot: H256, marker: u64| {
            let marker = U256::from(marker);
            let changed = StateOverride {
                storage_mode: StorageMode::Diff(BTreeMap::from([(slot, marker)])),
                ..StateOverride::default()
            };
            let mut vm = self.vm(Overrides::from([(token, changed)]));
            let done = vm.simulate_tx_from_generic(&tx, &self.next, ExecutionGasCap::Lifted);
            matches!(done, Ok(ExecutionResult::Success { output, .. })
                if output.len() == 32 && U256::from_big_endian(&output) == marker)
        };
        // Two, as one could be the answer whatever the slot holds.
        let decides = |slot| answers(slot, 0x5e11_e2f0_0d5e) && answers(slot, 0x5e11_e2f0_0d5f);
        let known = slots().get(&key).copied();
        // The transactions ahead can have changed the token's code.
        if let Some(slot) = known.filter(|slot| !self.ahead || decides(*slot)) {
            return Ok(slot);
        }
        let odd = || SwapError::OddToken(token);
        let read = self
            .vm(Overrides::new())
            .create_access_list(&tx, &self.next)
            .map_err(|_| odd())?;
        let of_token = read.1.into_iter().filter(|(address, _)| *address == token);
        let slot = of_token
            .flat_map(|(_, slots)| slots)
            .take(MOST_READ)
            .find(|slot| decides(*slot))
            .ok_or_else(odd)?;
        // Transactions that never land must not decide where to look later.
        if !self.ahead {
            let mut slots = slots();
            if slots.len() >= MAX_SLOTS {
                slots.clear();
            }
            slots.insert(key, slot);
        }
        Ok(slot)
    }

    /// What a token answers to a question about a number.
    fn ask(&self, vm: &mut Evm, token: Address, input: Bytes) -> Option<U256> {
        let tx = GenericTransaction {
            to: TxKind::Call(token),
            input,
            gas: Some(ANSWER_GAS),
            ..Default::default()
        };
        match vm.simulate_tx_from_generic(&tx, &self.next, ExecutionGasCap::Lifted) {
            Ok(ExecutionResult::Success { output, .. }) if output.len() == 32 => {
                Some(U256::from_big_endian(&output))
            }
            _ => None,
        }
    }

    /// The pools of legs that need a loan of a token that the lender, the V4 manager, does not
    /// have that much of.
    fn unfunded(&self, pools: &[Pool], route: &Route) -> Vec<usize> {
        let mut loans: BTreeMap<Address, (U256, Vec<usize>)> = BTreeMap::new();
        for leg in route.legs.iter().filter(|leg| leg.borrowed) {
            let (sold, _) = sides(&pools[leg.pool], leg.zero_for_one);
            let (total, legs) = loans.entry(as_erc20(sold)).or_default();
            *total += leg.amount_in.into();
            legs.push(leg.pool);
        }
        if loans.is_empty() {
            return Vec::new();
        }
        let mut vm = self.vm(Overrides::new());
        loans.retain(|token, (total, _)| {
            let question = question("balanceOf(address)", &[V4_MANAGER]);
            self.ask(&mut vm, *token, question)
                .is_none_or(|has| has < *total)
        });
        loans.into_values().flat_map(|(_, legs)| legs).collect()
    }

    /// What `sender` really has, and has let `spender` take.
    pub fn lacks(
        &self,
        token: Address,
        amount: u128,
        sender: Address,
        spender: Address,
    ) -> Result<Lacks, SwapError> {
        if token.is_zero() {
            let state = self.state.get_account_state(sender);
            let has = state.ok().flatten().map(|account| account.balance);
            return Ok(Lacks {
                balance: has.unwrap_or_default() < amount.into(),
                approval: false,
            });
        }
        let mut vm = self.vm(Overrides::new());
        let mut enough = |input| {
            let has = self.ask(&mut vm, token, input);
            has.map(|has| has >= amount.into())
                .ok_or(SwapError::OddToken(token))
        };
        Ok(Lacks {
            balance: !enough(question("balanceOf(address)", &[sender]))?,
            approval: !enough(question("allowance(address,address)", &[sender, spender]))?,
        })
    }

    fn undeployed(&self) -> bool {
        let account = self.state.get_account_state(router()).ok().flatten();
        account.is_none_or(|account| account.code_hash != ROUTER.1.0)
    }
}

/// The most a sample may take. Some pools with hooks take up to 27 million for a large swap,
/// more than a transaction may, and seconds to try them all.
const SAMPLE_GAS: u64 = 4_000_000;
/// What all samples of a pool may take one way: a tenth of a second or so.
const ALL_SAMPLES_GAS: u64 = 100_000_000;
/// More than any sample sells.
const MOST: u128 = u128::MAX >> 1;

/// One pool, one way, for as many swaps as needed. Each starts from the same state, and what
/// they read stays in memory.
pub(crate) struct Sampler {
    state: Arc<CachingDatabase>,
    tx: GenericTransaction,
    next: BlockHeader,
    later: BlockHeader,
    pool: Pool,
    zero_for_one: bool,
    /// What each swap took, by input, without what a transaction takes anyway.
    pub gas: Vec<(u128, u32)>,
    /// The gas left for more samples.
    left: u64,
}

impl Sampler {
    /// What the pool gives for an input. `None` if it refuses, or if this pool had its share.
    pub fn give(&mut self, amount: u128) -> Option<u128> {
        if self.left == 0 {
            return None;
        }
        self.run(amount, false)
    }

    /// The same one block later.
    pub fn give_later(&mut self, amount: u128) -> Option<u128> {
        self.run(amount, true)
    }

    fn run(&mut self, amount: u128, later: bool) -> Option<u128> {
        self.tx.input = swap_alone(&self.pool, self.zero_for_one, amount)?.1;
        let header = if later { &self.later } else { &self.next };
        let mut vm = Evm::new_from_db_for_l1(Arc::clone(&self.state), Arc::new(NativeCrypto));
        let done = vm.simulate_tx_from_generic(&self.tx, header, ExecutionGasCap::Lifted);
        let took = done.as_ref().map_or(0, ExecutionResult::gas_used);
        self.left = self.left.saturating_sub(took);
        match done {
            Ok(ExecutionResult::Success { output, .. }) if output.len() == 32 => {
                let gas = took.saturating_sub(SWAP_GAS);
                self.gas
                    .push((amount, u32::try_from(gas).unwrap_or(u32::MAX)));
                u128::try_from(U256::from_big_endian(&output)).ok()
            }
            _ => None,
        }
    }
}

/// The token sold and the call for a swap in one pool.
fn swap_alone(pool: &Pool, zero_for_one: bool, amount: u128) -> Option<(Address, Bytes)> {
    let (sold, bought) = sides(pool, zero_for_one);
    let (sold, bought) = (as_erc20(sold), as_erc20(bought));
    let route = Route {
        legs: vec![Leg {
            pool: 0,
            zero_for_one,
            amount_in: amount,
            amount_out: 0,
            borrowed: false,
        }],
        amount_out: 0,
        gas: 0,
    };
    let legs = encode(std::slice::from_ref(pool), &route, sold, amount)?;
    let order = Order {
        token_in: sold,
        token_out: bought,
        amount_in: amount,
        gas_price: 0.0,
        sender: None,
        recipient: None,
        slippage: 0,
        deadline: None,
        tip: 0,
    };
    Some((sold, call(&order, 1, SOMEONE, u64::MAX, &legs)))
}

/// Answers remembered about where tokens keep balances.
const MAX_SLOTS: usize = 10_000;

fn question(signature: &str, who: &[Address]) -> Bytes {
    let mut data = selector(signature).to_vec();
    data.extend(who.iter().flat_map(|address| H256::from(*address).0));
    data.into()
}
