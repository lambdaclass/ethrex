//! Pools whose rules are not written down here, followed by trying swaps in them.
//!
//! V4 pools with hooks that run around a swap are one sort, vaults (ERC-4626), which turn a
//! token into shares and back, another. A few swaps each way give a curve to search with. The
//! storage those swaps read is watched, and only when some of it changes are they run again.

use crate::{
    Kind, Pool, QuoteError, Snapshot, State, as_erc20,
    ask::NextBlock,
    asked::{Identity, Pairs, identity, ordered},
    convert, ekubo, find,
    load::{Place, View, read},
    many::each,
    swap::Bench,
};
use ethrex_common::{Address, H256, U256, seeded_hash::SeededHashMap};
use ethrex_quote::SampledPool;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{debug, trace};

/// Selectors of `asset()` and `decimals()`.
const ASSET: [u8; 4] = [0x38, 0xd5, 0x2e, 0x0f];
const DECIMALS: [u8; 4] = [0x31, 0x3c, 0xe5, 0x67];

/// Pools followed at most: each can take milliseconds.
const MAX_POOLS: usize = 128;
/// The first sample is this part of a token, and the next ones each this many times the last.
const FIRST: u128 = 1_000;
const STEP: u128 = 4;
const MAX_STEPS: usize = 20;
/// Sampling ends once the rate has fallen this far.
const FAR: f64 = 0.5;
/// Samples are added until the line between two is this close to what lies between.
const FINE: f64 = 1e-5;
/// Samples this close to a line are on it.
const STRAIGHT: f64 = 1e-7;
/// A curve is smooth between four samples if they tell a fifth this closely. All five together tell
/// what lies between much closer than that.
const SMOOTH: f64 = 2e-6;
/// Points worked out are put this much under the curve, so that they do not promise too much.
const UNDER: f64 = 3e-7;
/// Outputs below this are only ever tried.
const LARGE: u128 = 1_000_000;
/// Contracts round, so amounts can be this much off, in the smallest units.
const UNITS: f64 = 1.5;
/// Points worked out between two samples at most.
const MAX_FILLED: usize = 100;
/// Or until there are this many each way.
const MAX_SAMPLES: usize = 160;
/// Blocks until a pool that refused every swap is tried again, if nothing changes before.
const REST: u64 = 300;
/// Pools of a kind that anybody can open, that are followed for one pair.
const MOST_OPEN: usize = 32;
/// How long all pools of a block may be looked at for what they lean on. They may be tried for as
/// long again, and for as long be looked at for what they read. Anybody can make some that take long on purpose. Seventeen real ones took 70 ms, and
/// twenty times that without optimization.
const LONGEST: Duration = Duration::from_secs(if cfg!(debug_assertions) { 30 } else { 1 });

#[derive(Clone, Debug)]
pub(crate) struct Source {
    /// The pool, with its last curve if it has one.
    pool: Pool,
    works: bool,
    /// It goes by the state of other pools that are followed.
    leans: bool,
    /// The storage the samples read, and what was there.
    watched: Arc<BTreeMap<(Address, H256), U256>>,
    /// The storage roots of the accounts watched when that was last seen to be so.
    roots: Arc<BTreeMap<Address, H256>>,
    /// Whether nothing watched had changed as of a block.
    checked: Option<(H256, bool)>,
    /// The outcome changes with time alone.
    restless: bool,
    /// How many swaps it took last time, selling token0 and then token1.
    tries: [usize; 2],
    sampled_at: Option<u64>,
    /// The block it was last sampled in.
    sampled_in: H256,
    /// How many times in a row there was no time to sample it. Those that have waited longest come
    /// first.
    missed: u32,
    decimals: Option<[u32; 2]>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Known {
    sources: Vec<Source>,
    /// How many to follow beyond [`MAX_POOLS`].
    pub extra: usize,
    /// Those whose curves [`Self::hold`] found to hold no more.
    pub lost: Vec<Source>,
}

impl Known {
    /// Adds a pool to follow. It has no curve until [`Self::refresh`].
    pub fn add(&mut self, address: Address, [token0, token1]: [Address; 2], kind: Kind) {
        // One pool of many tokens counts once for each pair of them.
        let known = |s: &Source| {
            let pool = &s.pool;
            (pool.address, pool.kind, pool.token0, pool.token1) == (address, kind, token0, token1)
        };
        if self.sources.iter().any(known) {
            return;
        }
        // Anybody can open V4 pools with hooks of their own, and pools in Balancer's vault, for any
        // pair. They must not fill the room of all others.
        let open = |kind: &Kind| matches!(kind, Kind::V4 { .. } | Kind::Balancer);
        let pair = |a, b| ordered(as_erc20(a), as_erc20(b));
        let rival = |s: &Source| {
            open(&s.pool.kind) && pair(s.pool.token0, s.pool.token1) == pair(token0, token1)
        };
        let all = MAX_POOLS + self.extra;
        let among =
            |which: &dyn Fn(&Source) -> bool| self.sources.iter().filter(|s| which(s)).count();
        // A vault can be anybody's too, where any token is followed. There are few that matter, so
        // those past their share are there as long as nothing else needs the room.
        let vault = |kind: &Kind| matches!(kind, Kind::Vault);
        let vaults = among(&|s| vault(&s.pool.kind));
        let spare = !vault(&kind) && vaults > all / 8;
        let crowded = open(&kind) && among(&rival) >= MOST_OPEN;
        let many = open(&kind) && among(&|s| open(&s.pool.kind)) >= all / 4 * 3;
        if crowded || many || self.sources.len() >= all {
            // One that was tried and is of no use makes room: for an open kind, one of those.
            let useless = |s: &Source| s.sampled_at.is_some() && !s.works;
            let place = self.sources.iter().position(|s| {
                useless(s) && (!open(&kind) || open(&s.pool.kind)) && (!crowded || rival(s))
            });
            let last_vault = || {
                let of_no_use = |s: &Source| vault(&s.pool.kind) && useless(s);
                let first = self.sources.iter().position(of_no_use);
                first.or_else(|| self.sources.iter().rposition(|s| vault(&s.pool.kind)))
            };
            let place = place.or_else(|| last_vault().filter(|_| spare && !crowded && !many));
            let Some(place) = place else {
                debug!(pool = ?address, "No room for another pool that needs trying");
                return;
            };
            self.sources.remove(place);
        }
        self.sources.push(Source {
            pool: Pool {
                address,
                token0,
                token1,
                kind,
                state: State::Unknown,
            },
            works: false,
            leans: false,
            watched: Arc::default(),
            roots: Arc::default(),
            checked: None,
            restless: true,
            tries: [usize::MAX; 2],
            sampled_at: None,
            sampled_in: H256::zero(),
            missed: 0,
            decimals: None,
        });
    }

    /// Whether one of the pools does.
    pub fn trades(&self, on: impl Fn(&Pool) -> bool) -> bool {
        self.sources.iter().any(|source| on(&source.pool))
    }

    /// Drops the pools that trade none of `pairs`.
    pub fn keep(&mut self, pairs: &Pairs) {
        self.sources
            .retain(|source| pairs.has(source.pool.token0, source.pool.token1));
    }

    /// Drops the pools that are not among these.
    pub fn keep_only(&mut self, pools: &[Pool]) {
        let there: HashSet<_> = pools.iter().map(identity).collect();
        self.sources
            .retain(|source| there.contains(&identity(&source.pool)));
    }

    /// Whether a pool is followed here, if it is one of those that have to be tried. One in a snapshot
    /// may have made room for another since.
    pub fn has(&self, pool: &Pool) -> bool {
        !matches!(pool.state, State::Sampled(_))
            || self
                .sources
                .iter()
                .any(|s| identity(&s.pool) == identity(pool))
    }

    /// Whether there are pools that there has been no occasion to sample yet.
    pub fn untried(&self) -> bool {
        self.sources.iter().any(Source::untried)
    }

    /// Whether there is anything to refresh.
    pub fn waiting(&self) -> bool {
        !self.sources.is_empty()
    }

    /// Looks for vaults: a token of a pair that holds the other.
    pub fn find_vaults(&mut self, next: &mut NextBlock, pairs: &[(Address, Address)]) {
        for (a, b) in pairs {
            for (vault, asset) in [(*a, *b), (*b, *a)] {
                if next.word(vault, ASSET) == Some(U256::from_big_endian(asset.as_bytes())) {
                    self.add(vault, [asset, vault], Kind::Vault);
                }
            }
        }
    }

    /// Adds the contracts that turn one token of a pair into the other.
    pub fn find_converters(&mut self, pairs: &[(Address, Address)]) {
        for (a, b) in pairs {
            for (address, tokens, kind) in convert::between(*a, *b) {
                self.add(address, tokens, kind);
            }
        }
    }

    /// Adds the pools that registries on chain know for the pairs. `followed` tells the Curve
    /// pools that need no trying.
    pub fn find_pools(
        &mut self,
        next: &mut NextBlock,
        pairs: &[(Address, Address)],
        followed: impl Fn(Address) -> bool,
        traded: &find::Traded,
    ) {
        for pair in pairs {
            let mut found = find::pools(next, *pair, &followed);
            found.extend(traded.between(pair.0, pair.1));
            for (address, tokens, kind) in found {
                self.add(address, tokens, kind);
            }
        }
    }

    /// The pools whose curves still hold. Time alone moves some, unless this is the block they
    /// were sampled in. `at` is the hash of the view's block, if it is one of the chain.
    pub fn settled(
        &mut self,
        view: &View,
        same_block: bool,
        at: Option<H256>,
    ) -> Result<Vec<Pool>, QuoteError> {
        let timely = |source: &&mut Source| source.works && (same_block || !source.restless);
        let sources = self.sources.iter_mut().filter(timely).collect();
        let pools = each(
            sources,
            || Ok(Roots::default()),
            |roots, source| {
                let unchanged = source.unchanged(view, roots, at)?;
                Ok(unchanged.then(|| source.pool.clone()))
            },
        )?;
        Ok(pools.into_iter().flatten().collect())
    }

    /// Those of `had`, pools with a curve, whose curves hold after some changes to the block they
    /// were given for. The others of `had` are lost. Follows none of `had` from then on.
    pub fn hold(
        &mut self,
        view: &View,
        same_block: bool,
        had: &HashSet<Identity>,
    ) -> HashSet<Identity> {
        let mut held = HashSet::new();
        let known = |source: &mut Source| had.contains(&identity(&source.pool));
        for source in self.sources.extract_if(.., known) {
            let timely = same_block || !source.restless;
            if source.works && timely && !view.moves(&source.watched) {
                held.insert(identity(&source.pool));
            } else {
                self.lost.push(source);
            }
        }
        held
    }

    /// Samples the other pools again, and gives those that work. With `new`, only pools that there
    /// has been no occasion to sample yet.
    pub fn refresh(
        &mut self,
        bench: &Bench,
        next: &mut NextBlock,
        view: &View,
        snapshot: &Snapshot,
        new: bool,
    ) -> Result<Vec<Pool>, QuoteError> {
        let number = snapshot.number;
        let others = &Others::new(snapshot);
        let mut stale = Vec::new();
        let mut roots = Roots::default();
        for source in &mut self.sources {
            if new && !source.untried() {
                continue;
            }
            let holds = match source.sampled_at {
                None => false,
                // This does not change with the pools it goes through.
                Some(at) if source.leans => number.abs_diff(at) < REST,
                // In the same block, time has not moved either.
                Some(_) if source.works => !source.restless || source.sampled_in == snapshot.hash,
                Some(at) => number.abs_diff(at) < REST,
            };
            let at = Some(snapshot.hash);
            if !holds || !source.leans && !source.unchanged(view, &mut roots, at)? {
                stale.push(source);
            }
        }
        for source in &mut stale {
            if source.decimals.is_none() {
                let tokens = [source.pool.token0, source.pool.token1];
                // ETH itself has no contract to ask, and 18 of them.
                source.decimals = Some(tokens.map(|token| next.decimals(token).unwrap_or(18)));
            }
        }
        sample_all(&mut stale, bench, view, others, LONGEST, || true)?;
        for source in &mut stale {
            source.sampled_at = (source.missed == 0).then_some(number);
            source.sampled_in = snapshot.hash;
        }
        let working = stale.iter().filter(|source| source.works);
        Ok(working.map(|source| source.pool.clone()).collect())
    }
}

/// Samples these pools as they are on the state of `bench`, which is that of `view`, and gives those
/// that work. `None` if `go_on` said no before the end, or if there was no time for all.
pub(crate) fn sample_again(
    mut sources: Vec<Source>,
    bench: &Bench,
    view: &View,
    snapshot: &Snapshot,
    go_on: impl Fn() -> bool + Sync,
) -> Result<Option<Vec<Pool>>, QuoteError> {
    let mut all: Vec<_> = sources.iter_mut().collect();
    let others = Others::new(snapshot);
    sample_all(&mut all, bench, view, &others, LONGEST, &go_on)?;
    if !go_on() || sources.iter().any(|source| source.missed > 0) {
        return Ok(None);
    }
    let working = sources.into_iter().filter(|source| source.works);
    Ok(Some(working.map(|source| source.pool).collect()))
}

/// The two ways through each pool that leans on no other. First those that have waited longest, and of
/// these the ones that took the most tries last time. The ways of a pool stay together, as one
/// without the other is of no use.
fn ways(sources: &[&mut Source]) -> Vec<(usize, bool)> {
    let mut pools: Vec<_> = sources
        .iter()
        .enumerate()
        .filter(|(_, source)| !source.leans)
        .map(|(i, source)| {
            let [zero, one] = source.tries;
            (source.missed, zero.max(one), i, zero >= one)
        })
        .collect();
    pools.sort_unstable_by(|a, b| b.cmp(a));
    let ways = pools
        .into_iter()
        .flat_map(|(_, _, i, first)| [(i, first), (i, !first)]);
    ways.collect()
}

/// Samples pools until `go_on` says no, which leaves them as they were. Those that it has no time for
/// are left out, and told by `missed`.
fn sample_all(
    stale: &mut [&mut Source],
    bench: &Bench,
    view: &View,
    others: &Others,
    longest: Duration,
    go_on: impl Fn() -> bool + Sync,
) -> Result<(), QuoteError> {
    let started = Instant::now();
    let in_time = |since: Instant| since.elapsed() < longest;
    let nothing = || Ok(());
    // Some hooks hold nothing, and send each swap on through pools that routes use anyway.
    // Counting both would count the same money twice.
    stale.sort_by_key(|source| Reverse(source.missed));
    let all: Vec<_> = stale.iter_mut().collect();
    let looked = each(all, nothing, |(), source| {
        // Others need no look.
        let hooked = matches!(source.pool.kind, Kind::V4 { .. });
        if !go_on() || hooked && !in_time(started) {
            return Ok(false);
        }
        let decimals = source.decimals.unwrap_or([18; 2]);
        source.leans = source.leans_on(bench, others, decimals.map(|n| 10u128.saturating_pow(n)));
        Ok(true)
    })?;
    // The time for this starts now, so that it cannot be gone already.
    let since = Instant::now();
    let sampled = &*stale;
    let sides = each(ways(sampled), nothing, |(), (i, zero_for_one)| {
        let ready = looked.get(i).is_some_and(|looked| *looked) && go_on() && in_time(since);
        let source = sampled.get(i).filter(|_| ready);
        let side = source.map(|source| {
            let decimals = source.decimals.unwrap_or([18; 2]);
            Side::try_all(bench, &source.pool, zero_for_one, decimals)
        });
        Ok((i, zero_for_one, side))
    })?;
    if !go_on() {
        return Ok(());
    }
    let mut both: Vec<[Option<Side>; 2]> = stale.iter().map(|_| [None, None]).collect();
    for (i, zero_for_one, side) in sides {
        if let Some(both) = both.get_mut(i) {
            both[usize::from(!zero_for_one)] = side;
        }
    }
    let all: Vec<_> = stale.iter_mut().zip(both).zip(looked).collect();
    let since = Instant::now();
    each(all, nothing, |(), ((source, sides), looked)| {
        let missed = std::mem::take(&mut source.missed);
        match sides {
            [Some(zero), Some(one)] if in_time(since) => source.take_in(bench, view, [zero, one]),
            _ if looked && source.leans => source.take_in(bench, view, Default::default()),
            // Half of a pool is none, and what it was a block ago may not be so any more.
            _ => {
                source.forget();
                source.missed = missed.saturating_add(1);
                Ok(())
            }
        }
    })?;
    let took = started.elapsed();
    trace!(pools = stale.len(), ?took, "Pools tried");
    Ok(())
}

impl Source {
    fn untried(&self) -> bool {
        self.sampled_at.is_none() && self.missed == 0
    }

    /// Whether what is watched still holds what it did. `at` as for [`Known::settled`]: one block
    /// is looked at once.
    fn unchanged(
        &mut self,
        view: &View,
        roots: &mut Roots,
        at: Option<H256>,
    ) -> Result<bool, QuoteError> {
        if let (Some(at), Some((block, unchanged))) = (at, self.checked)
            && at == block
        {
            return Ok(unchanged);
        }
        let unchanged = self.look(view, roots)?;
        self.checked = at.map(|at| (at, unchanged));
        Ok(unchanged)
    }

    fn look(&mut self, view: &View, roots: &mut Roots) -> Result<bool, QuoteError> {
        let mut moved = Vec::new();
        let mut account: Option<(Address, bool)> = None;
        for ((address, slot), value) in &*self.watched {
            let same = match account {
                Some((last, same)) if last == *address => same,
                _ => {
                    // Most accounts have not changed at all, and one read tells.
                    let root = storage_root(view, roots, *address)?;
                    let same = root.is_some() && root == self.roots.get(address).copied();
                    if !same {
                        moved.extend(root.map(|root| (*address, root)));
                    }
                    account = Some((*address, same));
                    same
                }
            };
            if !same && read(view, *address, *slot)? != *value {
                return Ok(false);
            }
        }
        if !moved.is_empty() {
            Arc::make_mut(&mut self.roots).extend(moved);
        }
        Ok(true)
    }

    /// Whether swaps of these sizes read other pools that are followed.
    fn leans_on(&self, bench: &Bench, others: &Others, amounts: [u128; 2]) -> bool {
        let sides = [true, false].into_iter().zip(amounts);
        matches!(self.pool.kind, Kind::V4 { .. })
            && sides.into_iter().any(|(zero_for_one, amount)| {
                let reads = bench.reads(&self.pool, zero_for_one, amount);
                others.any_in(&self.pool, &reads)
            })
    }

    /// As if it had never given anything.
    fn forget(&mut self) {
        self.works = false;
        self.watched = Arc::default();
        self.roots = Arc::default();
        self.checked = None;
        self.pool.state = State::Unknown;
    }

    /// Takes in what a pool gave both ways, and what it goes by.
    fn take_in(&mut self, bench: &Bench, view: &View, sides: [Side; 2]) -> Result<(), QuoteError> {
        if self.leans {
            self.forget();
            return Ok(());
        }
        // What the smallest and the largest swaps read. The rest read something in between.
        let mut reads = Vec::new();
        for (zero_for_one, side) in [true, false].into_iter().zip(&sides) {
            let ends = [side.curve.first(), side.curve.last()]
                .into_iter()
                .flatten();
            let ends: Vec<u128> = ends.map(|sample| sample.0).collect();
            let tried = if ends.is_empty() { vec![FIRST] } else { ends };
            for amount in tried {
                reads.extend(bench.reads(&self.pool, zero_for_one, amount));
            }
        }
        self.tries = [&sides[0], &sides[1]].map(|side| side.tries);
        self.restless = sides.iter().any(|side| side.restless);
        self.pool.state = joined(&self.pool, sides);
        self.works = matches!(self.pool.state, State::Sampled(_));
        let (pool, tries, restless) = (&self.pool, self.tries, self.restless);
        trace!(kind = ?pool.kind, address = ?pool.address, ?tries, restless, works = self.works);
        // The balances of the V4 manager and Balancer's vault change with every other pool. They
        // do not set prices.
        let tokens = [self.pool.token0, self.pool.token1];
        let aside = |address: &Address| {
            matches!(self.pool.kind, Kind::V4 { .. } | Kind::Balancer) && tokens.contains(address)
        };
        let mut watched = BTreeMap::new();
        for (address, slot) in reads.into_iter().filter(|(address, _)| !aside(address)) {
            watched.insert((address, slot), read(view, address, slot)?);
        }
        let mut roots = Roots::default();
        for (address, _) in watched.keys() {
            storage_root(view, &mut roots, *address)?;
        }
        self.watched = Arc::new(watched);
        self.roots = Arc::new(roots.into_iter().collect());
        self.checked = None;
        Ok(())
    }
}

/// Where the other pools followed keep their prices.
pub(crate) struct Others(HashSet<(Address, Option<H256>)>);

impl Others {
    /// Whether a pool that has just been tried goes by the state of these: it may fill swaps from
    /// them, and then the same money would count twice.
    pub fn lend_to(&self, bench: &Bench, pool: &Pool) -> bool {
        let State::Sampled(curve) = &pool.state else {
            return false;
        };
        [true, false].into_iter().any(|side| {
            let amount = curve.max_in(side) / 2;
            amount > 0 && self.any_in(pool, &bench.reads(pool, side, amount))
        })
    }

    pub fn new(snapshot: &Snapshot) -> Self {
        // Vaults and converters are left out: others read them for their rate, which swaps in
        // them do not move.
        let moved = |pool: &&Pool| !matches!(pool.kind, Kind::Vault | Kind::Converter(_));
        let pools = snapshot.pools.iter().filter(moved);
        Self(pools.map(Self::place).collect())
    }

    /// The contract, and for V4, whose pools share one, the slot with the price.
    fn place(pool: &Pool) -> (Address, Option<H256>) {
        let slot = match pool.kind {
            Kind::V4 { .. } => Some(Place::new(pool.address, pool.kind).price()),
            Kind::Ekubo { id, .. } => Some(ekubo::price_slot(pool.address, id)),
            _ => None,
        };
        (pool.address, slot)
    }

    /// Whether something read is another pool's than this one's. Tokens can be pools too, such
    /// as vaults, but those read here are its own.
    fn any_in(&self, pool: &Pool, reads: &[(Address, H256)]) -> bool {
        let own = Self::place(pool);
        let mut reads = reads
            .iter()
            .filter(|(address, _)| ![pool.token0, pool.token1].contains(address));
        reads.any(|(address, slot)| {
            let at = (*address, Some(*slot));
            at != own && (self.0.contains(&at) || self.0.contains(&(*address, None)))
        })
    }
}

/// Storage roots read so far.
type Roots = SeededHashMap<Address, H256>;

/// The storage root of an account. `None` if a view has changes on top, which it does not tell.
fn storage_root(
    view: &View,
    roots: &mut Roots,
    account: Address,
) -> Result<Option<H256>, QuoteError> {
    if view.changes(&account) {
        return Ok(None);
    }
    if let Some(root) = roots.get(&account) {
        return Ok(Some(*root));
    }
    let root = view.storage_root(account)?;
    roots.insert(account, root);
    Ok(Some(root))
}

/// Inputs, and what came out.
type Samples = Vec<(u128, u128)>;

/// What a pool gave one way.
#[derive(Default)]
struct Side {
    curve: Samples,
    gas: Vec<(u128, u32)>,
    /// Time alone changes it.
    restless: bool,
    tries: usize,
}

impl Side {
    fn try_all(bench: &Bench, pool: &Pool, zero_for_one: bool, decimals: [u32; 2]) -> Self {
        let Some(mut sampler) = bench.sampler(pool, zero_for_one) else {
            return Self::default();
        };
        let mut tries = 0;
        let give = |amount| {
            tries += 1;
            sampler.give(amount)
        };
        let (curve, tried) = explore(give, decimals[usize::from(!zero_for_one)]);
        let gas = std::mem::take(&mut sampler.gas);
        let middle = tried.get(tried.len() / 2);
        let restless =
            middle.is_some_and(|(amount, out)| sampler.give_later(*amount) != Some(*out));
        Self {
            curve,
            gas,
            restless,
            tries,
        }
    }
}

/// A pool's state from what it gave both ways, or `Unknown` if it refuses every swap.
fn joined(pool: &Pool, sides: [Side; 2]) -> State {
    let [zero, one] = sides;
    let traced = SampledPool::new([zero.curve, one.curve]);
    let traced = traced.map(|traced| traced.with_gas([zero.gas, one.gas]));
    traced.map_or(State::Unknown, |traced| {
        // V4 pools all live in the manager, but do not move each other.
        let traced = match pool.kind {
            Kind::V4 { .. } => traced,
            _ => traced.owned_by(pool.address.0),
        };
        State::Sampled(Arc::new(traced))
    })
}

/// Tries a pool both ways.
pub(crate) fn trace(bench: &Bench, pool: &Pool, decimals: [u32; 2]) -> State {
    let sides = [true, false].map(|side| Side::try_all(bench, pool, side, decimals));
    joined(pool, sides)
}

/// A smooth stretch of a pool's curve: a polynomial through five of its points. It tells the input
/// for each unit of output, which is a line where a pool keeps the product of what it holds.
struct Smooth {
    /// Inputs are counted in this, to keep numbers small.
    unit: f64,
    at: [f64; 5],
    /// Newton's divided differences.
    parts: [f64; 5],
}

impl Smooth {
    /// `None` if the middle point is not where the other four say. Then something happens within:
    /// the price passes a tick, or a hook changes its mind.
    fn through(points: [(u128, u128); 5]) -> Option<Self> {
        let rising = points
            .windows(2)
            .all(|p| p[0].0 < p[1].0 && p[0].1 < p[1].1);
        // Where a unit counts for much, any curve would do.
        if !rising || points[0].1 < LARGE {
            return None;
        }
        // The middle one last, so that the others stand without it.
        let points = [0, 1, 3, 4, 2].map(|i| points[i]);
        let unit = points[0].0 as f64;
        let at = points.map(|point| point.0 as f64 / unit);
        let mut parts = points.map(|point| point.0 as f64 / point.1 as f64);
        let price = parts[4];
        for order in 1..5 {
            for i in (order..5).rev() {
                parts[i] = (parts[i] - parts[i - 1]) / (at[i] - at[i - order]);
            }
        }
        let smooth = Self { unit, at, parts };
        // How far the middle point pulled the curve away from the other four.
        let pull = parts[4] * (0..4).map(|i| at[4] - at[i]).product::<f64>();
        (pull.abs() / price <= SMOOTH + UNITS / points[4].1 as f64).then_some(smooth)
    }

    /// Whether a point lies on it.
    fn has(&self, (amount, out): (u128, u128)) -> bool {
        let out = out as f64;
        (self.at(amount) - out).abs() <= out * SMOOTH + UNITS
    }

    fn at(&self, amount: u128) -> f64 {
        let x = amount as f64 / self.unit;
        let terms = self.parts.iter().zip(&self.at).rev();
        amount as f64 / terms.fold(0.0, |sum, (part, at)| sum * (x - at) + part)
    }

    /// Points between two that were tried, until lines will do. A little under it, and never above
    /// what the tries around them allow: each further unit of input gives less than the one before.
    fn fill(&self, tried: &[(u128, u128)], i: usize, points: &mut Samples) {
        let Some([from, to]) = tried.get(i..i + 2) else {
            return;
        };
        let (from, to) = (*from, *to);
        let beyond = |a: Option<&(u128, u128)>, b: Option<&(u128, u128)>| {
            let ((x0, y0), (x1, y1)) = (*a?, *b?);
            let rate = y1.saturating_sub(y0) as f64 / x1.saturating_sub(x0).max(1) as f64;
            Some(move |x: u128| y1 as f64 + rate * (x as f64 - x1 as f64))
        };
        let before = i
            .checked_sub(1)
            .and_then(|before| beyond(tried.get(before), tried.get(i)));
        let after = beyond(tried.get(i + 1), tried.get(i + 2));
        let most_at = |x: u128| {
            let lines = [
                before.as_ref().map(|line| line(x)),
                after.as_ref().map(|line| line(x)),
            ];
            lines.into_iter().flatten().fold(to.1 as f64, f64::min)
        };
        let mut stretches = vec![(from, to)];
        let most = points.len() + MAX_FILLED;
        while points.len() < most
            && let Some((from, to)) = stretches.pop()
        {
            let Some(middle) = halfway(from, to) else {
                continue;
            };
            let out = self.at(middle).min(most_at(middle)).max(from.1 as f64);
            if bends(from, (middle, out), to) {
                let point = (middle, (out * (1.0 - UNDER) - UNITS) as u128);
                points.push(point);
                stretches.extend([(from, point), (point, to)]);
            }
        }
    }
}

/// The input halfway between two, by ratio.
fn halfway(from: (u128, u128), to: (u128, u128)) -> Option<u128> {
    let middle = (from.0 as f64 * to.0 as f64).sqrt() as u128;
    (from.0 < middle && middle < to.0).then_some(middle)
}

/// How far a line between two points passes from one between them.
fn misses(from: (u128, u128), (amount, out): (u128, f64), to: (u128, u128)) -> f64 {
    let rate = to.1.saturating_sub(from.1) as f64 / to.0.saturating_sub(from.0).max(1) as f64;
    let line = from.1 as f64 + rate * (amount - from.0) as f64;
    (out - line).abs()
}

/// Whether a line between two points will not do for one between them.
fn bends(from: (u128, u128), point: (u128, f64), to: (u128, u128)) -> bool {
    misses(from, point, to) > point.1 * FINE + UNITS
}

/// Finds inputs that tell a pool's curve, from a thousandth of a token up. Gives the curve, and the
/// part of it that was tried: where a few tries show a curve of the usual sort, the points between
/// them are worked out.
fn explore(mut give: impl FnMut(u128) -> Option<u128>, decimals: u32) -> (Samples, Samples) {
    let mut give = |amount| Some((amount, give(amount)?));
    let first = (10u128.saturating_pow(decimals) / FIRST).max(1);
    let rate = |a: (u128, u128), b: (u128, u128)| {
        b.1.saturating_sub(a.1) as f64 / b.0.saturating_sub(a.0).max(1) as f64
    };
    let mut samples: Vec<(u128, u128)> = Vec::new();
    let mut amount = first;
    for _ in 0..MAX_STEPS {
        let sample = give(amount).filter(|sample| sample.1 > 0);
        match (sample, samples.last()) {
            (Some(sample), last) => {
                let start = samples.first().map_or(0.0, |first| rate((0, 0), *first));
                let now = rate(last.copied().unwrap_or_default(), sample);
                samples.push(sample);
                if now < start * FAR {
                    break;
                }
            }
            // Too small still.
            (None, None) => {}
            (None, Some((low, _))) => {
                // The largest that fits lies in between.
                let (mut low, mut high) = (*low, amount);
                for _ in 0..7 {
                    let middle = low + (high - low) / 2;
                    match give(middle) {
                        Some(sample) => {
                            samples.push(sample);
                            low = middle;
                        }
                        None => high = middle,
                    }
                }
                break;
            }
        }
        let Some(more) = amount.checked_mul(STEP) else {
            break;
        };
        amount = more;
    }
    let mut filled = Vec::new();
    // Where one lies on the line between its neighbours, there is nothing to look for around it.
    let straight = |i: usize| match samples.get(i..i + 3) {
        // Without room for rounding: small amounts are tried on.
        Some([from, middle, to]) => {
            misses(*from, (middle.0, middle.1 as f64), *to) <= middle.1 as f64 * STRAIGHT
        }
        _ => false,
    };
    let stretches = samples.windows(2).enumerate();
    let stretches = stretches.filter(|(i, _)| !straight(*i) && !(*i > 0 && straight(i - 1)));
    let mut stretches: Vec<_> = stretches.map(|(_, ends)| (ends[0], ends[1])).collect();
    // Halve each other stretch, by ratio, until lines will do.
    // The widest first, in case the samples run out.
    stretches.reverse();
    let mut stretches = VecDeque::from(stretches);
    while samples.len() < MAX_SAMPLES
        && let Some((from, to)) = stretches.pop_front()
    {
        let Some(sample) = halfway(from, to).and_then(&mut give) else {
            continue;
        };
        samples.push(sample);
        if !bends(from, (sample.0, sample.1 as f64), to) {
            continue;
        }
        // Two more, and it shows whether the points between them have to be tried too.
        let mut points = vec![from];
        for (from, to) in [(from, sample), (sample, to)] {
            if let Some(point) = halfway(from, to).and_then(&mut give) {
                samples.push(point);
                points.push(point);
            }
            points.push(to);
        }
        let mut curve = points[..].try_into().ok().and_then(Smooth::through);
        // What changes in there can cancel out in the middle. So try once more at both ends.
        if let (Some(smooth), &[a, b, c, d, e]) = (&curve, &points[..]) {
            let ends = [(a, b), (d, e)].map(|(a, b)| halfway(a, b).and_then(&mut give));
            samples.extend(ends.into_iter().flatten());
            let on = |point: &Option<(u128, u128)>| point.is_none_or(|point| smooth.has(point));
            if !ends.iter().all(on) {
                curve = None;
            }
            points = [
                Some(a),
                ends[0],
                Some(b),
                Some(c),
                Some(d),
                ends[1],
                Some(e),
            ]
            .into_iter()
            .flatten()
            .collect();
        }
        for (i, ends) in points.windows(2).enumerate() {
            if let Some(curve) = &curve {
                curve.fill(&points, i, &mut filled);
            } else {
                stretches.push_back((ends[0], ends[1]));
            }
        }
    }
    samples.sort_unstable();
    let mut curve = samples.clone();
    curve.extend(filled);
    curve.sort_unstable();
    (curve, samples)
}

impl NextBlock {
    /// A contract's answer of one word.
    fn word(&mut self, to: Address, question: [u8; 4]) -> Option<U256> {
        let answer = self.ask(to, question.to_vec())?;
        (answer.len() == 32).then(|| U256::from_big_endian(&answer))
    }

    pub(crate) fn decimals(&mut self, token: Address) -> Option<u32> {
        let decimals = self.word(token, DECIMALS)?;
        u32::try_from(decimals).ok().filter(|n| *n <= 36)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However many pools take all the time there is, each gets its turn before long.
    #[test]
    fn those_that_wait_longest_come_first() {
        let [a, b] = [1, 2].map(Address::from_low_u64_be);
        let mut known = Known::default();
        for n in 10..50 {
            known.add(Address::from_low_u64_be(n), [a, b], Kind::Maverick);
        }
        // One takes few tries, the others as many as they can, and some of them only one way.
        for (i, source) in known.sources.iter_mut().enumerate() {
            source.tries = match i {
                20 => [3; 2],
                _ if i % 3 == 0 => [160, 3],
                _ => [160; 2],
            };
        }
        let mut turns = vec![0; known.sources.len()];
        for _ in 0..100 {
            let mut all: Vec<_> = known.sources.iter_mut().collect();
            // No more than eight ways in each block.
            let ways = ways(&all);
            let given = &ways[..8];
            for (i, source) in all.iter_mut().enumerate() {
                if [true, false].iter().all(|way| given.contains(&(i, *way))) {
                    (source.missed, turns[i]) = (0, turns[i] + 1);
                } else {
                    source.missed += 1;
                }
            }
        }
        // Four of forty at a time.
        assert!(turns.iter().all(|turns| *turns >= 9), "{turns:?}");
    }

    /// Whoever opens pools with hooks for one pair leaves room for those of others, and for good
    /// ones of the same pair that come later, as long as theirs refuse to trade.
    #[test]
    fn pools_with_hooks_do_not_take_all_the_room() {
        let [a, b, c] = [1, 2, 3].map(Address::from_low_u64_be);
        let hooked = |n: u64| Kind::V4 {
            id: H256::from_low_u64_be(n),
            fee: 0,
            spacing: 1,
            hooks: Address::from_low_u64_be(n),
        };
        let mut known = Known::default();
        let has = |known: &Known, kind| known.sources.iter().any(|s| s.pool.kind == kind);
        for n in 0..1_000 {
            known.add(a, [a, b], hooked(n));
        }
        assert_eq!(known.sources.len(), MOST_OPEN);
        // The same pair again, as ETH and WETH are one, and another kind that anybody can open.
        known.add(b, [a, b], Kind::Balancer);
        assert!(!has(&known, Kind::Balancer));
        // Another pair, and another kind of pool.
        known.add(a, [a, c], hooked(5_000));
        known.add(b, [a, b], Kind::Vault);
        assert!(has(&known, hooked(5_000)) && has(&known, Kind::Vault));
        // None makes room before it has been tried, nor if it works.
        known.add(a, [a, b], hooked(6_000));
        assert!(!has(&known, hooked(6_000)));
        for source in &mut known.sources {
            source.sampled_at = Some(1);
            source.works = source.pool.kind != hooked(3);
        }
        known.add(a, [a, b], hooked(7_000));
        assert!(has(&known, hooked(7_000)) && !has(&known, hooked(3)));
        known.add(a, [a, b], hooked(8_000));
        assert!(!has(&known, hooked(8_000)));
        assert_eq!(known.sources.len(), MOST_OPEN + 2);
        // Those of many pairs leave a quarter of the room.
        for (n, token) in (0..1_000).zip((10..18).cycle()) {
            known.add(a, [a, Address::from_low_u64_be(token)], hooked(10_000 + n));
        }
        assert_eq!(known.sources.len(), MAX_POOLS / 4 * 3 + 1);
        // Vaults may take the rest, until others need it.
        for n in 100..200 {
            known.add(Address::from_low_u64_be(n), [a, b], Kind::Vault);
        }
        assert_eq!(known.sources.len(), MAX_POOLS);
        let last = known.sources.last().unwrap().pool.clone();
        let curve = SampledPool::new([vec![(10, 9)], vec![(10, 9)]]).unwrap();
        let last = Pool {
            state: State::Sampled(Arc::new(curve)),
            ..last
        };
        assert!(last.kind == Kind::Vault && known.has(&last));
        for n in 200..300 {
            known.add(Address::from_low_u64_be(n), [a, b], Kind::Maverick);
        }
        assert_eq!(known.sources.len(), MAX_POOLS);
        let vaults = known.sources.iter().filter(|s| s.pool.kind == Kind::Vault);
        assert_eq!(vaults.count(), MAX_POOLS / 8);
        // A snapshot with one that made room has to let go of it.
        assert!(!known.has(&last));
    }

    /// A pool that gives more further on: the points before that may not be above the line back
    /// from there, whatever a smooth curve says.
    #[test]
    fn filled_points_keep_under_what_the_tries_allow() {
        let gives = |x: u128| 10u128.pow(15) * x / (10u128.pow(15) + x);
        let xs = [1u128, 4, 16, 64, 256].map(|x| x * 10u128.pow(12));
        let smooth = Smooth::through(xs.map(|x| (x, gives(x)))).unwrap();
        let (from, to) = ((xs[2], gives(xs[2])), (xs[3], gives(xs[3])));
        let slope = (to.1 - from.1) as f64 / (to.0 - from.0) as f64;
        // Beyond the stretch the pool gives nearly as much for each unit as within it.
        let next = (
            xs[4],
            to.1 + (slope * 0.999 * (xs[4] - to.0) as f64) as u128,
        );
        let mut points = Vec::new();
        smooth.fill(&[from, to, next], 0, &mut points);
        assert!(!points.is_empty());
        let line = |x: u128| to.1 as f64 - slope * 0.999 * (to.0 - x) as f64;
        for (x, y) in points {
            assert!(y as f64 <= line(x), "{x}: {y} above {}", line(x));
        }
    }

    #[test]
    fn tells_pools_that_go_through_others() {
        use crate::Exchange;
        let token = Address::from_low_u64_be;
        let pool = |address: Address, kind| Pool {
            address,
            token0: token(1),
            token1: token(2),
            kind,
            state: State::Unknown,
        };
        let v3 = Kind::V3 {
            exchange: Exchange::Uniswap,
            fee: 500,
            spacing: 10,
        };
        let v4 = |id| Kind::V4 {
            id: H256::from_low_u64_be(id),
            fee: 0,
            spacing: 1,
            hooks: token(7),
        };
        let manager = crate::V4_MANAGER;
        let price = |id| Place::new(manager, v4(id)).price();
        let pools = vec![
            pool(token(10), v3),
            pool(token(11), Kind::Vault),
            pool(manager, v4(20)),
            pool(manager, v4(21)),
        ];
        let others = Others::new(&Snapshot::new(1, H256::zero(), pools, &[]));
        let hooked = pool(manager, v4(20));
        let any =
            |address, slot| others.any_in(&hooked, &[(token(9), H256::zero()), (address, slot)]);
        assert!(any(token(10), H256::zero()) && any(manager, price(21)));
        // Its own price, a pool not followed, its hook, its token, and a rate.
        assert!(!any(manager, price(20)) && !any(manager, price(22)));
        assert!(!any(token(7), H256::zero()) && !any(token(1), H256::zero()));
        assert!(!any(token(11), H256::zero()));
    }

    /// Pools with liquidity in several ranges, some of them narrow, where worked out points could
    /// promise too much.
    #[test]
    fn does_not_promise_what_no_try_showed() {
        use ethrex_quote::{
            V3Pool,
            math::sqrt_price_at_tick,
            v3::{Ticks, V3State},
        };
        let mut seed = 3u64;
        let mut random = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let (mut over, mut under, mut tries, mut sides) = (Vec::new(), 0.0f64, 0, 0);
        for round in 0..1_500 {
            let mut net: BTreeMap<i32, i128> = BTreeMap::new();
            let mut liquidity = 0;
            for i in 0..1 + random(8) {
                let size = 10i128.pow(19 + random(5) as u32) * (1 + random(9) as i128);
                let (from, to) = if i == 0 {
                    (-20_000, 20_000)
                } else {
                    let from = random(8_000) as i32 / 10 * 10 - 4_000;
                    let wide = [50, 5_000][random(2) as usize];
                    (from, from + 10 + random(wide) as i32 / 10 * 10)
                };
                *net.entry(from).or_default() += size;
                *net.entry(to).or_default() -= size;
                if (from..to).contains(&0) {
                    liquidity += size as u128;
                }
            }
            net.retain(|_, net| *net != 0);
            let ticks = Ticks {
                spacing: 10,
                lo: -20_480,
                hi: 20_470,
                list: net.into_iter().collect(),
            };
            let state = V3State {
                sqrt_price: sqrt_price_at_tick(0).unwrap(),
                tick: 0,
                liquidity,
                fees: [500; 2],
                ticks: Arc::new(ticks),
            };
            let pool = V3Pool::new(&state).unwrap();
            for side in [true, false] {
                let give = |amount| {
                    tries += 1;
                    pool.quote(amount, side)
                };
                let (curve, _) = explore(give, 18);
                sides += 1;
                let sampled = SampledPool::new([curve, vec![]]).unwrap();
                let most = sampled.max_in(true) as f64;
                for i in 1..400 {
                    let amount = (1e15f64.ln() + (most / 1e15).ln() * f64::from(i) / 400.0).exp();
                    let (Some(real), Some(ours)) = (
                        pool.quote(amount as u128, side),
                        sampled.quote(amount as u128, true),
                    ) else {
                        continue;
                    };
                    let off = ours as f64 / real as f64 - 1.0;
                    if off > 1e-6 {
                        over.push((off, round, side, amount));
                    }
                    under = under.max(-off);
                }
            }
        }
        over.sort_by(|a, b| b.0.total_cmp(&a.0));
        println!(
            "{} tries a side, {} quotes over, {:?}, under {under:.1e}",
            tries / sides,
            over.len(),
            over.first()
        );
        assert!(
            over.first().is_none_or(|(off, ..)| *off < 1e-5),
            "{:?}",
            over.first()
        );

        // A few units of output, and then no more.
        let steps = [(1_000, 4), (1_414, 6), (2_000, 9), (2_828, 29), (4_000, 62)];
        let e12 = 1_000_000_000_000;
        let give = |amount| {
            let step = steps.iter().rfind(|(least, _)| amount >= least * e12);
            step.filter(|_| amount <= 4_000 * e12).map(|(_, out)| *out)
        };
        let (curve, _) = explore(give, 18);
        assert!(curve.iter().all(|(_, out)| *out <= 62), "{curve:?}");
    }

    #[test]
    fn explores_up_to_what_fits() {
        // A pool of a million tokens a side that takes at most 200,000.
        let e6 = 1_000_000u128;
        let give = |x: u128| {
            let all = e6 * e6;
            (x <= 200_000 * e6 && x > 5_000).then(|| all * x / (all + x))
        };
        let mut tries = 0;
        let counted = |x| {
            tries += 1;
            give(x)
        };
        let (samples, tried) = explore(counted, 6);
        assert!(
            samples.is_sorted() && samples.len() > tried.len(),
            "{} {}",
            samples.len(),
            tried.len()
        );
        assert!(tries < 80, "{tries}");
        assert!(samples[0].0 < 20_000 && samples.last().unwrap().0 > 180_000 * e6);
        let pool = SampledPool::new([samples, vec![]]).unwrap();
        for amount in [e6, 300 * e6, 20_000 * e6, 150_000 * e6] {
            let real = give(amount).unwrap();
            let guess = pool.quote(amount, true).unwrap();
            assert!(
                guess <= real + 1 && guess as f64 > real as f64 * 0.999,
                "{guess} {real}"
            );
        }
        assert_eq!(explore(|_| None, 18), (vec![], vec![]));
    }
}
