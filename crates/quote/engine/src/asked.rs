//! Follows any token from the moment somebody asks for it.
//!
//! The node holds the state of every pool, so nothing has to be indexed ahead. The first request
//! for a token looks in the factories for its pools with [`CORE`], and from then on they are
//! followed like the others. Routes for a pair only see the core and that pair, so a token that
//! one person asks for never plays a part in the routes of another.

use crate::{
    Kind, NEXT_SEARCH, Pool, QuoteEngine, QuoteError, Snapshot, State, WETH, as_erc20,
    ask::NextBlock, hex, next_header, swap::Bench, uniswap, view_at,
};
use ethrex_common::{Address, H160, H256};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, atomic::Ordering},
    time::Instant,
};
use tracing::debug;

/// The tokens that others are looked up against, and that routes go through.
pub const CORE: [Address; 5] = [
    WETH,
    H160(hex(b"a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48")), // USDC
    H160(hex(b"dac17f958d2ee523a2206206994597c13d831ec7")), // USDT
    H160(hex(b"2260fac5e5542a773aa44fbcfedf7c193bc2c599")), // WBTC
    H160(hex(b"6b175474e89094c44da98b954eedeac495271d0f")), // DAI
];

/// Tokens and pairs followed because somebody asked. Beyond this, those that nobody has asked for
/// the longest are dropped.
const MAX_ASKED: usize = 1_000;
/// Room for the pools of those tokens whose prices take trying swaps.
pub(crate) const EXTRA_TRIED: usize = 900;

type Pair = (Address, Address);

/// The two tokens in the order of [`Pairs`].
pub(crate) fn ordered(a: Address, b: Address) -> Pair {
    let (a, b) = (as_erc20(a), as_erc20(b));
    (a.min(b), a.max(b))
}

/// The token pairs followed: each in order, and ETH as WETH.
#[derive(Clone, Debug, Default)]
pub(crate) struct Pairs {
    list: Vec<Pair>,
    set: HashSet<Pair>,
}

impl Pairs {
    pub fn new(pairs: &[Pair]) -> Self {
        Self {
            list: pairs.to_vec(),
            set: pairs.iter().copied().collect(),
        }
    }

    pub fn list(&self) -> &[Pair] {
        &self.list
    }

    pub fn has(&self, a: Address, b: Address) -> bool {
        self.set.contains(&ordered(a, b))
    }

    fn add(&mut self, pairs: &[Pair]) {
        for pair in pairs {
            if self.set.insert(*pair) {
                self.list.push(*pair);
            }
        }
    }

    fn drop(&mut self, pairs: &[Pair]) {
        for pair in pairs {
            self.set.remove(pair);
        }
        self.list.retain(|pair| self.set.contains(pair));
    }
}

/// What was asked for: a token, as a pair with itself, or two that are both outside the core.
type Entry = Pair;

struct Times {
    asked: Instant,
    /// The block at which its pools were looked up.
    searched: u64,
}

/// Blocks for which what has no pool is not looked up again. A new pool shows a little late.
const BARREN: u64 = 10;
/// Remembered at most.
const MAX_BARREN: usize = 65_536;

#[derive(Default)]
pub(crate) struct Asked {
    followed: HashMap<Entry, Times>,
    /// What had no pool, and the block at which it was looked up. Anybody can name tokens that do
    /// not exist, and two that do often have no pool of their own.
    barren: HashMap<Entry, u64>,
    /// What lasting subscriptions are on, and how many of them. These are not dropped.
    held: HashMap<Entry, usize>,
}

/// Keeps tokens followed until it is dropped. See [`QuoteEngine::hold`].
pub struct Held {
    engine: Arc<QuoteEngine>,
    entries: HashSet<Entry>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut asked = self.engine.asked.lock().unwrap_or_else(|e| e.into_inner());
        for entry in &self.entries {
            if let Some(times) = asked.held.get_mut(entry) {
                *times -= 1;
                if *times == 0 {
                    asked.held.remove(entry);
                }
            }
        }
    }
}

impl Asked {
    fn is_barren(&self, entry: &Entry, block: u64) -> bool {
        let looked = self.barren.get(entry);
        looked.is_some_and(|at| block.abs_diff(*at) < BARREN)
    }

    fn note_barren(&mut self, entry: Entry, block: u64) {
        if self.barren.len() >= MAX_BARREN {
            self.barren.retain(|_, at| block.abs_diff(*at) < BARREN);
            if self.barren.len() >= MAX_BARREN {
                self.barren.clear();
            }
        }
        self.barren.insert(entry, block);
    }
}

pub(crate) type Identity = (Address, H256, Address, Address);

/// What makes two pools the same, whatever their state.
pub(crate) fn identity(pool: &Pool) -> Identity {
    let id = match pool.kind {
        Kind::V4 { id, .. } | Kind::Ekubo { id, .. } => id,
        _ => H256::zero(),
    };
    (pool.address, id, pool.token0, pool.token1)
}

impl QuoteEngine {
    /// What has to be followed to route between two tokens. Nothing for tokens of the core.
    fn entries(&self, a: Address, b: Address) -> Vec<Entry> {
        let mut outside: Vec<Address> = [a, b].map(as_erc20).to_vec();
        outside.retain(|token| !self.core.contains(token));
        outside.dedup();
        let mut entries: Vec<Entry> = outside.iter().map(|token| (*token, *token)).collect();
        if let [a, b] = outside[..] {
            entries.push(ordered(a, b));
        }
        entries
    }

    fn pairs_of(&self, (a, b): Entry) -> Vec<Pair> {
        if a != b {
            return vec![(a, b)];
        }
        self.core.iter().map(|core| ordered(a, *core)).collect()
    }

    /// Whether there is nothing to look up for an entry as of a block: it is followed, or had no pool
    /// a moment ago.
    fn settled(asked: &Asked, entry: &Entry, block: u64) -> bool {
        let followed = asked.followed.get(entry);
        followed.is_some_and(|times| block.abs_diff(times.searched) < NEXT_SEARCH)
            || asked.is_barren(entry, block)
    }

    /// Whether the snapshot already has the pools to route between two tokens, or there were none a
    /// moment ago. If not, and it follows any token, [`Self::follow_tokens`] gets them.
    pub fn follows(&self, a: Address, b: Address) -> bool {
        let Some(snapshot) = self.snapshot().filter(|_| self.any) else {
            return true;
        };
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = true;
        for entry in self.entries(a, b) {
            all &= Self::settled(&asked, &entry, snapshot.number);
            if let Some(times) = asked.followed.get_mut(&entry) {
                times.asked = Instant::now();
            }
        }
        all
    }

    /// Keeps the tokens of some pairs from being dropped once they are followed. `None` if too many
    /// are held already: half of the room stays for what is asked for once. Without that, more
    /// subscriptions than there is room for would push out each other's tokens over and over.
    pub fn hold(self: &Arc<Self>, pairs: &[(Address, Address)]) -> Option<Held> {
        let pairs = pairs.iter().filter(|_| self.any);
        let entries: HashSet<_> = pairs.flat_map(|(a, b)| self.entries(*a, *b)).collect();
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        let new = entries.iter().filter(|e| !asked.held.contains_key(e));
        let new = new.count();
        if new > 0 && asked.held.len() + new > self.max_asked.div_ceil(2) {
            return None;
        }
        for entry in &entries {
            *asked.held.entry(*entry).or_default() += 1;
        }
        drop(asked);
        Some(Held {
            engine: Arc::clone(self),
            entries,
        })
    }

    /// Looks up the pools of two tokens that are not followed yet, or not looked up for an hour,
    /// and adds them to the snapshot. It waits for an update that is under way.
    pub fn follow_tokens(&self, a: Address, b: Address) -> Result<(), QuoteError> {
        let started = Instant::now();
        let mut guard = self.known.lock().unwrap_or_else(|e| e.into_inner());
        // Somebody else may have asked for the same meanwhile.
        if self.follows(a, b) {
            return Ok(());
        }
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        let known = &mut *guard;
        let pairs = known.pairs.clone();
        let done = self.look_up(a, b, &snapshot, known);
        if done.is_err() {
            // As if nobody had asked.
            known.pairs = pairs;
            known.probed.keep(&known.pairs);
        }
        if let Some(snapshot) = done? {
            // They are out, so what goes wrong from here on takes nothing back.
            self.ready_for_builder(&snapshot, known)?;
        }
        debug!(?a, ?b, took = ?started.elapsed(), "Tokens followed");
        Ok(())
    }

    /// Publishes the pools of two tokens, and only then tells that they are followed. Gives the
    /// snapshot if there is a new one.
    fn look_up(
        &self,
        a: Address,
        b: Address,
        snapshot: &Arc<Snapshot>,
        known: &mut crate::Known,
    ) -> Result<Option<Arc<Snapshot>>, QuoteError> {
        let header = self.header(snapshot)?;
        let view = view_at(&self.store, &header)?;
        let mut next = NextBlock::after(&self.store, &header)?;
        let mut pools = snapshot.pools.clone();
        let mut have: HashSet<_> = pools.iter().map(identity).collect();
        let mut added = 0;
        // Others only get to know once the pools are there for them.
        let mut looked = Vec::new();
        let time = next_header(&header).timestamp;
        let mut entries = self.entries(a, b);
        {
            let asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
            entries.retain(|entry| !Self::settled(&asked, entry, snapshot.number));
        }
        for entry in entries {
            let pairs = self.pairs_of(entry);
            let mut found = uniswap(&view, &mut next, &pairs, known)?;
            // That chose anew among the pools that anybody can make. Others of these pairs have to
            // go, or there would be more than the most.
            let id = |pool: &Pool| match (&pool.kind, &pool.state) {
                (Kind::V4 { .. }, State::V3(_)) | (Kind::Ekubo { .. }, _) => pool.name(),
                _ => None,
            };
            let (ours, chosen) = (Pairs::new(&pairs), found.iter().filter_map(id));
            let chosen: HashSet<H256> = chosen.collect();
            let before = pools.len();
            pools.retain(|pool| {
                let stays = id(pool).is_none_or(|id| chosen.contains(&id))
                    || !ours.has(pool.token0, pool.token1);
                if !stays {
                    have.remove(&identity(pool));
                }
                stays
            });
            added += before - pools.len();
            found.extend(known.curve.listed(&view, time, &pairs, &pools)?);
            found.extend(known.curve.search(&view, time, &pairs, &pools)?);
            found.extend(known.fluid.listed(&mut next, &view, &pairs)?);
            known.find_probed(&mut next, &pairs);
            found.retain(|pool| have.insert(identity(pool)));
            added += found.len();
            pools.extend(found);
            // An address without pools must not push out a token that has some.
            let on = |pool: &Pool| pairs.contains(&ordered(pool.token0, pool.token1));
            let any = pools.iter().any(on) || known.probed.trades(on);
            if any {
                known.pairs.add(&pairs);
            } else {
                known.pairs.drop(&pairs);
            }
            looked.push((entry, any));
        }
        // Only those that came with these tokens. Others have had their time in this block.
        if known.probed.untried() {
            let bench = Bench::new(self, &header)?;
            let now = Snapshot::new(snapshot.number, snapshot.hash, pools, &self.core);
            let fresh = known.probed.refresh(&bench, &mut next, &view, &now, true)?;
            pools = now.pools;
            for pool in fresh {
                pools.retain(|old| identity(old) != identity(&pool));
                pools.push(pool);
                added += 1;
            }
        }
        // One that made room for these is not followed any more.
        let before = pools.len();
        pools.retain(|pool| known.probed.has(pool));
        added += before - pools.len();
        // Held until the snapshot is out, so that nobody is told of pools that are not in it yet.
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        for (entry, any) in looked {
            asked.barren.remove(&entry);
            if any {
                let times = Times {
                    asked: Instant::now(),
                    searched: snapshot.number,
                };
                asked.followed.insert(entry, times);
            } else {
                asked.followed.remove(&entry);
                asked.note_barren(entry, snapshot.number);
            }
        }
        if self.forget(&mut asked, known) {
            pools.retain(|pool| {
                let stays = known.pairs.has(pool.token0, pool.token1);
                if !stays {
                    known.let_go(pool);
                }
                stays
            });
        } else if added == 0 {
            return Ok(None);
        }
        let complete = snapshot.complete();
        let snapshot = Snapshot::new(snapshot.number, snapshot.hash, pools, &self.core);
        snapshot.complete.store(complete, Ordering::Release);
        let snapshot = Arc::new(snapshot);
        self.publish(&snapshot);
        Ok(Some(snapshot))
    }

    /// Drops what was asked for longest ago, down to [`MAX_ASKED`]. Tells if it dropped any.
    fn forget(&self, asked: &mut Asked, known: &mut crate::Known) -> bool {
        if asked.followed.len() <= self.max_asked {
            return false;
        }
        let excess = asked.followed.len() - self.max_asked;
        let free = asked.followed.iter();
        let free = free.filter(|(entry, _)| !asked.held.contains_key(entry));
        let mut by_age: Vec<(Instant, Entry)> = free.map(|(e, times)| (times.asked, *e)).collect();
        by_age.sort_unstable();
        for (_, entry) in by_age.iter().take(excess) {
            asked.followed.remove(entry);
            known.pairs.drop(&self.pairs_of(*entry));
        }
        known.probed.keep(&known.pairs);
        known.fluid.keep(&known.pairs);
        known.curve.keep(&known.pairs);
        true
    }
}

/// How many can be asked for before the first are dropped.
pub(crate) const fn most() -> usize {
    MAX_ASKED
}
