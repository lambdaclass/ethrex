//! Market makers that trade their own tokens at prices they change every block.
//!
//! They send new prices to a block builder many times a second, and the builder puts the latest
//! at the front of its block. So the chain's state hardly ever shows a price that can still be
//! had. The builder tells what it would write, as changes to storage. With those on top of the
//! head, the makers are pools like others: swaps in them give a curve.
//!
//! Makers come and go, so the builder's word on who they are counts too. A contract of its feed
//! that fills a swap through the interface below is a maker, named here or not.
//!
//! A swap with such a leg only goes through in a block that has those prices. So the engine sends
//! a second route along, without makers, that the router runs when the first gives less.

use crate::{
    Ahead, AheadError, Kind, Pool, QuoteEngine, Snapshot, State, WETH, as_erc20, ask::NextBlock,
    hex, pinned, probe::trace, router, swap::Bench,
};
use ethrex_blockchain::vm::ReplayedVmDatabase;
use ethrex_common::{Address, H160, types::AccountUpdate};
use ethrex_quote::AnyPool;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};
use tracing::info;

/// Makers that trade with anybody, all through the same interface. They are tried for every pair
/// that is always followed, whatever the feed says of them.
pub const MAKERS: [(&str, Address); 13] = [
    ("bebop", at(b"b09aaa8933626d7e4c48d65dad2d77021cfbca9a")),
    ("fermi", at(b"f6d5b2fefec7b420d9990b95790adfd3d4c4f977")),
    ("kipseli", at(b"71e790dd841c8a9061487cb3e78c288e75ce0b3d")),
    ("tempest", at(b"00000003f1ec2379e79f58e12ec6c4f51ee92149")),
    ("taurus", at(b"20861433d9119b866eeb398cb1ad46652a3cf953")),
    ("metric", at(b"99ab7c1c5eab47801f7937075998527a550fba8a")),
    ("el_zorro", at(b"79d282a9e14a9ed1f30f458f9529822448d09b01")),
    ("stelaxis", at(b"77047af6cd8f7f84d96a020a2833d24916b75fde")),
    ("goliath", at(b"4367985a63063fc970b009c6e599e9225181f551")),
    ("wilbrr", at(b"5f4ae506d1ae7531544d7f6c6548ad598176c685")),
    ("jolt", at(b"c72f21e158b62658fdcb745d786a43a205030f3c")),
    ("blockzen", at(b"c96f780a5d0e16aed2f83b5a7fd043c5edf07ce0")),
    ("blazar", at(b"b405eff42177073ec145515e67e1adca8144c44c")),
];

/// Pools tried at once.
const THREADS: usize = 8;
/// Contracts of the feed looked at first in one round, each for one pair. Most of those a feed names
/// are parts of a maker that do not trade by themselves.
const NEW: usize = 64;
/// Blocks until one that did not trade is tried again.
const REST: u64 = 300;
/// Answers remembered about which contracts trade.
const MAX_KNOWN: usize = 20_000;

/// Whether a contract traded a pair, and the block of the last try.
pub(crate) type Traded = HashMap<(Address, Address, Address), (bool, u64)>;

const fn at(address: &[u8]) -> Address {
    H160(hex(address))
}

/// What a builder would write at the front of its next block.
#[derive(Clone, Debug)]
pub struct MakerPrices {
    /// The block it is building, and its time. Makers refuse prices of another block.
    pub number: u64,
    pub time: u64,
    pub changes: Vec<AccountUpdate>,
    /// Whose prices they are.
    pub venues: Vec<Venue>,
}

/// A maker as the builder describes it.
#[derive(Clone, Debug, Default)]
pub struct Venue {
    pub name: String,
    /// Its contracts. Which of them trades is found by trying.
    pub contracts: Vec<Address>,
    /// The tokens it trades against each other, in any order.
    pub pairs: Vec<(Address, Address)>,
}

impl QuoteEngine {
    /// Takes new prices, and works out what each maker gives for them. Fails if they are not for
    /// the block after the snapshot's.
    pub fn price_makers(&self, prices: &MakerPrices) -> Result<Arc<Ahead>, AheadError> {
        let snapshot = self.snapshot().ok_or(AheadError::NotReady)?;
        if prices.number != snapshot.number + 1 {
            return Err(AheadError::OtherBlock(prices.number));
        }
        let head = self.header(&snapshot)?;
        let changes = self.allowed(&snapshot, &prices.changes);
        let bench = Bench::after(self, &head, changes.clone(), Some(prices.time))?;
        let state = pinned(&self.store, &head)?;
        let state = ReplayedVmDatabase::new(state, changes.clone());
        let mut next = NextBlock::over(state, &head);
        let mut pools = Vec::new();
        for (token0, token1) in &self.traded_pairs(&snapshot, &prices.venues) {
            let decimals = [*token0, *token1].map(|token| next.decimals(token).unwrap_or(18));
            for address in self.candidates(&snapshot, &prices.venues, (*token0, *token1)) {
                let pool = Pool {
                    address,
                    token0: *token0,
                    token1: *token1,
                    kind: Kind::Maker,
                    state: State::Unknown,
                };
                pools.push((pool, decimals));
            }
        }
        self.limit_new(&mut pools);
        let share = pools.len().div_ceil(THREADS).max(1);
        std::thread::scope(|scope| {
            let threads: Vec<_> = pools
                .chunks_mut(share)
                .map(|pools| {
                    scope.spawn(|| {
                        for (pool, decimals) in pools {
                            pool.state = trace(&bench, pool, *decimals);
                        }
                    })
                })
                .collect();
            for thread in threads {
                thread.join().map_err(|_| crate::QuoteError::Panicked)?;
            }
            Ok::<_, crate::QuoteError>(())
        })?;
        self.remember(&pools, &prices.venues, snapshot.number);
        let priced = pools.into_iter().map(|(pool, _)| pool);
        let priced = priced.filter(|pool| matches!(pool.state, State::Sampled(_)));
        let priced = once(priced.collect(), &prices.venues);
        let all = snapshot.pools.iter().cloned().chain(priced).collect();
        let ahead = Arc::new(Ahead {
            snapshot: Arc::new(Snapshot::new(
                snapshot.number,
                snapshot.hash,
                all,
                &self.core,
            )),
            transactions: 0,
            changes,
            time: Some(prices.time),
            built: None,
            lost: Vec::new(),
            without_makers: Some(snapshot),
        });
        self.makers.store(Some(Arc::clone(&ahead)));
        Ok(ahead)
    }

    /// The pairs always followed, and those of pools followed for others that a maker trades.
    fn traded_pairs(&self, snapshot: &Snapshot, venues: &[Venue]) -> Vec<(Address, Address)> {
        let ordered = |(a, b): &(Address, Address)| (*a.min(b), *a.max(b));
        let theirs: HashSet<_> = venues.iter().flat_map(|v| &v.pairs).map(ordered).collect();
        let mut pairs = self.pairs.clone();
        let mut seen: HashSet<_> = pairs.iter().copied().collect();
        let asked = snapshot.pools.iter();
        let asked = asked.map(|pool| ordered(&(as_erc20(pool.token0), as_erc20(pool.token1))));
        pairs.extend(asked.filter(|pair| theirs.contains(pair) && seen.insert(*pair)));
        pairs
    }

    /// Whether a contract is tried whatever became of the last try.
    fn always(&self, address: Address, pair: (Address, Address)) -> bool {
        MAKERS.iter().any(|(_, maker)| *maker == address) && self.pairs.contains(&pair)
    }

    /// The contracts to try for a pair: the makers named here, and those of the feed that say they
    /// trade it, unless they did not lately.
    fn candidates(
        &self,
        snapshot: &Snapshot,
        venues: &[Venue],
        (token0, token1): (Address, Address),
    ) -> Vec<Address> {
        let named = MAKERS.iter().map(|(_, address)| *address);
        let mut found: Vec<Address> = named
            .filter(|address| self.always(*address, (token0, token1)))
            .collect();
        let trades =
            |pair: &(Address, Address)| *pair == (token0, token1) || *pair == (token1, token0);
        let fixed = self.fixed(snapshot);
        let traded = self.traded.lock().unwrap_or_else(|e| e.into_inner());
        for venue in venues.iter().filter(|venue| venue.pairs.iter().any(trades)) {
            for address in &venue.contracts {
                let rests = traded
                    .get(&(*address, token0, token1))
                    .is_some_and(|(works, at)| !works && snapshot.number < at + REST);
                if !rests && !fixed.contains(address) && !found.contains(address) {
                    found.push(*address);
                }
            }
        }
        found
    }

    /// Leaves out contracts never seen to trade beyond [`NEW`]. Their turn comes once those before
    /// them rest.
    fn limit_new(&self, pools: &mut Vec<(Pool, [u32; 2])>) {
        let traded = self.traded.lock().unwrap_or_else(|e| e.into_inner());
        let mut new = 0;
        pools.retain(|(pool, _)| {
            let known = traded.get(&(pool.address, pool.token0, pool.token1));
            let always = self.always(pool.address, (pool.token0, pool.token1));
            if always || known.is_some_and(|(works, _)| *works) {
                return true;
            }
            new += 1;
            new <= NEW
        });
    }

    /// Notes which contracts of the feed traded.
    fn remember(&self, pools: &[(Pool, [u32; 2])], venues: &[Venue], block: u64) {
        let mut traded = self.traded.lock().unwrap_or_else(|e| e.into_inner());
        if traded.len() > MAX_KNOWN {
            traded.clear();
        }
        for (pool, _) in pools {
            if self.always(pool.address, (pool.token0, pool.token1)) {
                continue;
            }
            let works = matches!(pool.state, State::Sampled(_));
            let key = (pool.address, pool.token0, pool.token1);
            let before = traded.insert(key, (works, block));
            if works && !before.is_some_and(|(works, _)| works) {
                let venue = venues.iter().find(|v| v.contracts.contains(&pool.address));
                let name = venue.map(|venue| venue.name.as_str()).unwrap_or_default();
                info!(name, address = ?pool.address, token0 = ?pool.token0, token1 = ?pool.token1, "Market maker found");
            }
        }
    }

    /// What no builder has a say over: tokens, pools and the router.
    fn fixed(&self, snapshot: &Snapshot) -> HashSet<Address> {
        let pools = snapshot.pools.iter();
        let mut fixed: HashSet<Address> = pools
            .flat_map(|pool| [pool.address, pool.token0, pool.token1])
            .collect();
        fixed.extend(&self.core);
        fixed.extend([WETH, router()]);
        fixed
    }

    /// The changes that are a builder's to make.
    fn allowed(&self, snapshot: &Snapshot, changes: &[AccountUpdate]) -> Vec<AccountUpdate> {
        let fixed = self.fixed(snapshot);
        let allowed = changes.iter().filter(|c| !fixed.contains(&c.address));
        allowed.cloned().collect()
    }

    /// The pools with the makers among them, if their prices are for the next block.
    pub fn makers(&self) -> Option<Arc<Ahead>> {
        let makers = self.makers.load_full()?;
        let snapshot = self.snapshot()?;
        if makers.snapshot.hash != snapshot.hash {
            return None;
        }
        let base = makers.without_makers.as_ref()?;
        if Arc::ptr_eq(base, &snapshot) {
            return Some(makers);
        }
        // Pools were added since.
        let priced = makers.snapshot.pools.iter();
        let priced = priced.filter(|pool| pool.kind == Kind::Maker).cloned();
        let all = snapshot.pools.iter().cloned().chain(priced).collect();
        let ahead = Arc::new(Ahead {
            snapshot: Arc::new(Snapshot::new(
                snapshot.number,
                snapshot.hash,
                all,
                &self.core,
            )),
            transactions: 0,
            changes: self.allowed(&snapshot, &makers.changes),
            built: None,
            time: makers.time,
            lost: Vec::new(),
            without_makers: Some(snapshot),
        });
        // Newer prices stay.
        self.makers
            .compare_and_swap(&makers, Some(Arc::clone(&ahead)));
        Some(ahead)
    }
}

/// One pool for each pair of a maker. Several of its contracts can trade, all with the same money,
/// which must not count twice. The one with the least between its prices stays.
fn once(pools: Vec<Pool>, venues: &[Venue]) -> Vec<Pool> {
    let name = |pool: &Pool| {
        let venue = venues.iter().find(|v| v.contracts.contains(&pool.address));
        venue.map_or_else(
            || format!("{:#x}", pool.address),
            |venue| venue.name.to_lowercase(),
        )
    };
    // What is left of a little after going there and back.
    let worth = |pool: &Pool| {
        let State::Sampled(curve) = &pool.state else {
            return 0.0;
        };
        let curve = AnyPool::Sampled(curve);
        curve.price(true) * curve.price(false)
    };
    let mut best: BTreeMap<(String, Address, Address), Pool> = BTreeMap::new();
    for pool in pools {
        let key = (name(&pool), pool.token0, pool.token1);
        match best.get(&key) {
            Some(other) if worth(other) >= worth(&pool) => {}
            _ => {
                best.insert(key, pool);
            }
        }
    }
    best.into_values().collect()
}
