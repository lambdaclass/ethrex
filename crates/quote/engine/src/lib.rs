//! Keeps native pool quotes current with the node's canonical head.
//!
//! The engine runs inside the node, because EthrexDB allows one process at a time. It follows
//! committed forkchoice updates and never runs on the block validation path. Readers take the
//! latest [`Snapshot`], which is immutable and belongs to exactly one block.
//!
//! A new block only touches the pools its logs bloom names. A swap costs two storage reads,
//! because the pool keeps its tables. Only a pool whose liquidity changed is loaded again.

mod load;

use arc_swap::ArcSwapOption;
use ethrex_common::{Address, Bloom, BloomInput, H256, types::BlockHeader};
use ethrex_quote::{AnyPool, Edge, Route, V2Pool, V3Pool, route};
use ethrex_storage::{StateView, Store, error::StoreError};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Blocks walked back to reach the last snapshot before giving up and reloading everything.
const MAX_CATCH_UP: usize = 32;

/// `keccak("Mint(address,address,int24,int24,uint128,uint256,uint256)")`
const MINT: H256 = H256(hex(
    b"7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde",
));
/// `keccak("Burn(address,int24,int24,uint128,uint256,uint256)")`
const BURN: H256 = H256(hex(
    b"0c396cd989a39f4459b5fa1aed6a9a8dcdbc45908acfd67e028cd568da98982c",
));

const V2_FACTORY: Address = ethrex_common::H160(hex(b"5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f"));
const V3_FACTORY: Address = ethrex_common::H160(hex(b"1f98431c8ad98523631ae4a59f267346ea31f984"));
/// `getPair` in the V2 factory and `getPool` in the V3 factory.
const GET_PAIR: u64 = 2;
const GET_POOL: u64 = 5;
/// V3 fee tiers with their tick spacing.
const TIERS: [(u32, i32); 4] = [(100, 1), (500, 10), (3_000, 60), (10_000, 200)];

const fn hex<const N: usize>(s: &[u8]) -> [u8; N] {
    const fn digit(c: u8) -> u8 {
        if c <= b'9' { c - b'0' } else { c - b'a' + 10 }
    }
    assert!(s.len() == 2 * N);
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        out[i] = digit(s[2 * i]) << 4 | digit(s[2 * i + 1]);
        i += 1;
    }
    out
}

#[derive(Debug, thiserror::Error)]
pub enum QuoteError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the node no longer holds the state of block {0}")]
    StateUnavailable(u64),
    #[error("pool {0:#x} has inconsistent storage")]
    Inconsistent(Address),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    V2,
    V3 { fee: u32, spacing: i32 },
}

#[derive(Clone, Debug)]
pub enum State {
    V2(V2Pool),
    V3(V3Pool),
}

#[derive(Clone, Debug)]
pub struct Pool {
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    pub kind: Kind,
    pub state: State,
}

impl Pool {
    /// Output for an exact input. `None` if the pool cannot fill it from the loaded ticks.
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        match &self.state {
            State::V2(pool) => pool.quote(amount_in, zero_for_one),
            State::V3(pool) => pool.quote(amount_in, zero_for_one),
        }
    }

    /// Output for an exact input, and this pool after that swap.
    pub fn swap(&self, amount_in: u128, zero_for_one: bool) -> Option<(u128, Self)> {
        let (out, state) = match &self.state {
            State::V2(pool) => {
                let (out, pool) = pool.swap(amount_in, zero_for_one)?;
                (out, State::V2(pool))
            }
            State::V3(pool) => {
                let (out, pool) = pool.swap(amount_in, zero_for_one)?;
                (out, State::V3(pool))
            }
        };
        Some((
            out,
            Self {
                state,
                ..self.clone()
            },
        ))
    }
}

/// Every pool as of one block.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub number: u64,
    pub hash: H256,
    pub pools: Vec<Pool>,
}

impl Snapshot {
    /// The pool giving the most for `amount_in`, and what it gives.
    pub fn best(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: u128,
    ) -> Option<(&Pool, u128)> {
        self.pools
            .iter()
            .filter_map(|pool| {
                let zero_for_one = match (token_in, token_out) {
                    (a, b) if a == pool.token0 && b == pool.token1 => true,
                    (a, b) if a == pool.token1 && b == pool.token0 => false,
                    _ => return None,
                };
                Some((pool, pool.quote(amount_in, zero_for_one)?))
            })
            .max_by_key(|(_, out)| *out)
    }

    /// The best way to spend `amount_in` over all the pools, through any of their tokens. Each
    /// leg names its pool by index in `pools`. `leg_cost` is what a swap costs in `token_out`.
    pub fn route(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: u128,
        leg_cost: u128,
    ) -> Option<Route> {
        let mut tokens = vec![token_in, token_out];
        let mut number = |token: Address| {
            let known = tokens.iter().position(|t| *t == token);
            known.unwrap_or_else(|| {
                tokens.push(token);
                tokens.len() - 1
            })
        };
        let edges: Vec<Edge> = self
            .pools
            .iter()
            .map(|pool| Edge {
                pool: match &pool.state {
                    State::V2(pool) => AnyPool::V2(pool),
                    State::V3(pool) => AnyPool::V3(pool),
                },
                token0: number(pool.token0),
                token1: number(pool.token1),
            })
            .collect();
        if token_in == token_out {
            return None;
        }
        route(&edges, 0, 1, amount_in, leg_cost)
    }
}

/// What one update did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Update {
    /// Pools whose price or reserves were read again.
    pub moved: usize,
    /// Pools loaded from scratch.
    pub loaded: usize,
}

pub struct QuoteEngine {
    store: Store,
    pairs: Vec<(Address, Address)>,
    current: ArcSwapOption<Snapshot>,
    /// Held while updating, so two updates cannot publish out of order.
    updating: Mutex<()>,
}

impl QuoteEngine {
    /// An engine for the Uniswap V2 and V3 pools of each token pair, found in the factories'
    /// storage. It has no snapshot until the first successful [`Self::update`].
    pub fn new(store: Store, pairs: &[(Address, Address)]) -> Self {
        let mut pairs: Vec<_> = pairs.iter().map(|(a, b)| (*a.min(b), *a.max(b))).collect();
        pairs.sort_unstable();
        pairs.dedup();
        Self {
            store,
            pairs,
            current: ArcSwapOption::empty(),
            updating: Mutex::new(()),
        }
    }

    /// The latest snapshot. It names its block, which trails the head until the next update
    /// and while the node lacks the head's state.
    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.current.load_full()
    }

    /// Brings the snapshot to the canonical head. On error the old snapshot stays; it still
    /// names the block it belongs to.
    pub fn update(&self) -> Result<Update, QuoteError> {
        let _guard = self.updating.lock().unwrap_or_else(|e| e.into_inner());
        let old = self.current.load_full();
        let (_, head) = self.store.canonical_head_snapshot();
        let hash = head.hash();
        if old.as_ref().is_some_and(|old| old.hash == hash) {
            return Ok(Update::default());
        }
        let recent = match old {
            Some(old) => self.blocks_since(&old, &head)?.map(|blocks| (old, blocks)),
            None => None,
        };
        let Some((old, blocks)) = recent else {
            let snapshot = load_all(&self.store, &self.pairs, &head)?;
            let loaded = snapshot.pools.len();
            self.current.store(Some(Arc::new(snapshot)));
            return Ok(Update { moved: 0, loaded });
        };
        let view = view_at(&self.store, &head)?;
        let mut done = Update::default();
        let mut pools = old.pools.clone();
        let resized = self.resized(&blocks, &pools)?;
        for pool in &mut pools {
            let touched = |block: &Block| names(&block.bloom, pool.address.as_bytes());
            if !blocks.iter().any(touched) {
                continue;
            }
            pool.state = match (&pool.state, pool.kind) {
                (State::V3(v3), Kind::V3 { fee, spacing }) => {
                    let now = load::price(&view, pool.address)?;
                    let moved = (!resized.contains(&pool.address))
                        .then(|| v3.moved_to(now.sqrt_price, now.tick, now.liquidity))
                        .flatten();
                    if moved.is_some() {
                        done.moved += 1;
                    } else {
                        done.loaded += 1;
                    }
                    State::V3(match moved {
                        Some(v3) => v3,
                        None => load::v3(&view, pool.address, fee, spacing)?,
                    })
                }
                _ => {
                    done.moved += 1;
                    State::V2(load::v2(&view, pool.address)?)
                }
            };
        }
        self.current.store(Some(Arc::new(Snapshot {
            number: head.number,
            hash,
            pools,
        })));
        Ok(done)
    }

    /// The blocks after `old` up to `head`, or `None` if `head` does not descend from it closely
    /// enough.
    fn blocks_since(
        &self,
        old: &Snapshot,
        head: &BlockHeader,
    ) -> Result<Option<Vec<Block>>, QuoteError> {
        let block = |header: &BlockHeader| Block {
            hash: header.hash(),
            bloom: header.logs_bloom,
        };
        let mut blocks = vec![block(head)];
        let mut parent = head.parent_hash;
        while parent != old.hash {
            if blocks.len() == MAX_CATCH_UP {
                return Ok(None);
            }
            match self.store.get_block_header_by_hash(parent)? {
                Some(header) if header.number > old.number => {
                    blocks.push(block(&header));
                    parent = header.parent_hash;
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(blocks))
    }

    /// Pools whose liquidity changed in `blocks`. The bloom rules most blocks out; receipts
    /// settle the rest. Without receipts, every pool the block touched counts.
    fn resized(&self, blocks: &[Block], pools: &[Pool]) -> Result<HashSet<Address>, QuoteError> {
        let mut resized = HashSet::new();
        for block in blocks {
            let touched = |pool: &&Pool| names(&block.bloom, pool.address.as_bytes());
            let liquidity = names(&block.bloom, &MINT.0) || names(&block.bloom, &BURN.0);
            if !liquidity || !pools.iter().any(|pool| touched(&pool)) {
                continue;
            }
            let receipts = self.store.get_receipts_for_block_sync(&block.hash)?;
            if receipts.is_empty() {
                resized.extend(pools.iter().filter(touched).map(|pool| pool.address));
            }
            let logs = receipts.iter().flat_map(|receipt| &receipt.logs);
            resized.extend(
                logs.filter(
                    |log| matches!(log.topics.first(), Some(t) if *t == MINT || *t == BURN),
                )
                .map(|log| log.address),
            );
        }
        Ok(resized)
    }

    /// Follows the canonical head until cancelled.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) {
        let mut commits = self.store.canonical_commit_changes();
        // Load the current head now rather than at the next block.
        commits.mark_changed();
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                changed = commits.changed() => if changed.is_err() { return },
            }
            let engine = Arc::clone(&self);
            match tokio::task::spawn_blocking(move || engine.update()).await {
                Ok(Ok(done)) => debug!(?done, "Quote pools updated"),
                // Normal while syncing.
                Ok(Err(error @ QuoteError::StateUnavailable(_))) => debug!(%error, "No quotes yet"),
                Ok(Err(error)) => warn!(%error, "Quote pools not updated"),
                Err(error) => warn!(%error, "Quote update task failed"),
            }
        }
    }
}

/// What an update needs to know about one block.
struct Block {
    hash: H256,
    bloom: Bloom,
}

/// Whether a logs bloom may contain an address or topic.
fn names(bloom: &Bloom, item: &[u8]) -> bool {
    bloom.contains_input(BloomInput::Raw(item))
}

fn view_at(store: &Store, header: &BlockHeader) -> Result<StateView, QuoteError> {
    store
        .state_view(header.state_root)?
        .ok_or(QuoteError::StateUnavailable(header.number))
}

fn load_all(
    store: &Store,
    pairs: &[(Address, Address)],
    head: &BlockHeader,
) -> Result<Snapshot, QuoteError> {
    let view = view_at(store, head)?;
    let mut pools = Vec::new();
    for (token0, token1) in pairs.iter().copied() {
        let entry = |factory: Address, slot: u64, fee: Option<u32>| {
            let mut key = load::mapping(token0.into(), load::index(slot));
            key = load::mapping(token1.into(), key);
            if let Some(fee) = fee {
                key = load::mapping(load::index(fee.into()), key);
            }
            let word = load::read(&view, factory, key)?;
            Ok::<_, QuoteError>(Address::from(H256(word.to_big_endian())))
        };
        let mut add = |address, kind, state| {
            pools.push(Pool {
                address,
                token0,
                token1,
                kind,
                state,
            });
        };
        let address = entry(V2_FACTORY, GET_PAIR, None)?;
        if !address.is_zero() {
            add(address, Kind::V2, State::V2(load::v2(&view, address)?));
        }
        for (fee, spacing) in TIERS {
            let address = entry(V3_FACTORY, GET_POOL, Some(fee))?;
            // A pool can exist without a price.
            if address.is_zero() || load::price(&view, address)?.sqrt_price.is_zero() {
                continue;
            }
            let state = State::V3(load::v3(&view, address, fee, spacing)?);
            add(address, Kind::V3 { fee, spacing }, state);
        }
    }
    Ok(Snapshot {
        number: head.number,
        hash: head.hash(),
        pools,
    })
}
