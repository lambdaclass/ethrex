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
    Ahead, AheadError, Kind, Pool, QuoteEngine, Snapshot, State, WETH, as_erc20,
    ask::NextBlock,
    hex, pinned,
    probe::{Others, trace},
    router,
    swap::Bench,
};
use ethrex_blockchain::vm::ReplayedVmDatabase;
use ethrex_common::{Address, H160, types::AccountUpdate, utils::keccak};
use ethrex_quote::SampledPool;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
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
/// Contracts of the feed that traded lately, tried in one round, each for one pair.
const OLD: usize = 256;
/// Contracts of the feed read in one round. It names some 100.
const NAMED: usize = 2_000;
/// Blocks until one that did not trade is tried again.
const REST: u64 = 300;
/// Blocks that one that traded can go without. Makers pause for a moment.
const PAUSE: u64 = 25;
/// Prices are for one block, so a round that takes longer is of no use.
const LONGEST: Duration = Duration::from_secs(6);
/// Answers remembered about which contracts trade.
const MAX_KNOWN: usize = 20_000;

/// What became of a contract and a pair.
#[derive(Clone, Copy, Default)]
pub(crate) struct Tried {
    /// The block of the last try, and of the last one that went well.
    at: u64,
    traded: Option<u64>,
}

impl Tried {
    /// Whether it traded lately.
    fn trades(&self, block: u64) -> bool {
        self.traded.is_some_and(|at| block <= at + PAUSE)
    }

    fn rests(&self, block: u64) -> bool {
        !self.trades(block) && block < self.at + REST
    }
}

pub(crate) type Traded = HashMap<(Address, Address, Address), Tried>;

/// A contract to try for one pair.
struct Candidate {
    pool: Pool,
    decimals: [u32; 2],
    /// Whether there was time for it.
    tried: bool,
}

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
        for (address, (token0, token1)) in self.candidates(&snapshot, &prices.venues) {
            let decimals = [token0, token1].map(|token| next.decimals(token).unwrap_or(18));
            pools.push(Candidate {
                pool: Pool {
                    address,
                    token0,
                    token1,
                    kind: Kind::Maker,
                    state: State::Unknown,
                },
                decimals,
                tried: false,
            });
        }
        let started = Instant::now();
        // Whether the prices still are for the next block.
        let timely = || {
            let now = self.current.load();
            started.elapsed() < LONGEST && now.as_ref().is_some_and(|now| now.hash == snapshot.hash)
        };
        let others = Others::new(&snapshot);
        let share = pools.len().div_ceil(THREADS).max(1);
        std::thread::scope(|scope| {
            let threads: Vec<_> = pools
                .chunks_mut(share)
                .map(|pools| {
                    scope.spawn(|| {
                        for candidate in pools {
                            if !timely() {
                                break;
                            }
                            let pool = &mut candidate.pool;
                            pool.state = trace(&bench, pool, candidate.decimals);
                            if !self.vetted(pool, snapshot.number) && others.lend_to(&bench, pool) {
                                pool.state = State::Unknown;
                            }
                            candidate.tried = true;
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
        let priced = pools.into_iter().map(|candidate| candidate.pool);
        let priced = priced.filter_map(|pool| owned(pool, &prices.venues));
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

    /// The contracts to try, each for a pair: the makers named here for all that is always followed,
    /// and those of the feed for what it says they trade. Those that did not trade lately rest, and
    /// only so many are looked at in one round.
    fn candidates(
        &self,
        snapshot: &Snapshot,
        venues: &[Venue],
    ) -> Vec<(Address, (Address, Address))> {
        let pairs = self.traded_pairs(snapshot, venues);
        let mut found = Vec::new();
        for pair in &self.pairs {
            found.extend(MAKERS.iter().map(|(_, address)| (*address, *pair)));
        }
        let mut seen: HashSet<_> = found.iter().copied().collect();
        let fixed = self.fixed(snapshot);
        let traded = self.traded.lock().unwrap_or_else(|e| e.into_inner());
        let (mut new, mut old, mut read) = (0, 0, 0);
        for venue in venues {
            let theirs: HashSet<_> = venue.pairs.iter().map(ordered).collect();
            for address in &venue.contracts {
                read += 1;
                if read > NAMED {
                    return found;
                }
                if fixed.contains(address) {
                    continue;
                }
                for pair in pairs.iter().filter(|pair| theirs.contains(pair)) {
                    let known = traded.get(&(*address, pair.0, pair.1));
                    if known.is_some_and(|known| known.rests(snapshot.number))
                        || seen.contains(&(*address, *pair))
                    {
                        continue;
                    }
                    let trades = known.is_some_and(|known| known.trades(snapshot.number));
                    let (count, most) = if trades {
                        (&mut old, OLD)
                    } else {
                        (&mut new, NEW)
                    };
                    // The turn of the others comes once these rest.
                    if *count < most {
                        *count += 1;
                        seen.insert((*address, *pair));
                        found.push((*address, *pair));
                    }
                }
            }
        }
        found
    }

    /// Whether a contract was looked into before, by us or in an earlier round.
    fn vetted(&self, pool: &Pool, block: u64) -> bool {
        let traded = self.traded.lock().unwrap_or_else(|e| e.into_inner());
        let known = traded.get(&(pool.address, pool.token0, pool.token1));
        self.always(pool.address, (pool.token0, pool.token1))
            || known.is_some_and(|known| known.trades(block))
    }

    /// Notes which contracts of the feed traded.
    fn remember(&self, pools: &[Candidate], venues: &[Venue], block: u64) {
        let mut traded = self.traded.lock().unwrap_or_else(|e| e.into_inner());
        if traded.len() > MAX_KNOWN {
            traded.clear();
        }
        for pool in pools.iter().filter(|c| c.tried).map(|c| &c.pool) {
            if self.always(pool.address, (pool.token0, pool.token1)) {
                continue;
            }
            let known = traded
                .entry((pool.address, pool.token0, pool.token1))
                .or_default();
            known.at = block;
            if matches!(pool.state, State::Sampled(_)) && known.traded.replace(block).is_none() {
                info!(name = maker(pool.address, venues), address = ?pool.address, token0 = ?pool.token0, token1 = ?pool.token1, "Market maker found");
            }
        }
    }

    /// What no builder has a say over: tokens, pools with their hooks, and the router.
    fn fixed(&self, snapshot: &Snapshot) -> HashSet<Address> {
        let pools = snapshot.pools.iter();
        let mut fixed: HashSet<Address> = pools
            .flat_map(|pool| [pool.address, pool.token0, pool.token1])
            .collect();
        // What runs at swaps in pools that others own.
        fixed.extend(snapshot.pools.iter().filter_map(|pool| match pool.kind {
            Kind::V4 { hooks, .. } => Some(hooks),
            Kind::Ekubo { extension, .. } => Some(extension),
            _ => None,
        }));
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

/// Two tokens in the order that pools have them.
fn ordered((a, b): &(Address, Address)) -> (Address, Address) {
    (*a.min(b), *a.max(b))
}

/// Whose contract it is. Feeds write names in their own way, and makers move to new contracts, so
/// one that starts like a name here is that maker.
fn maker(address: Address, venues: &[Venue]) -> String {
    let plain = |name: &str| -> String {
        let letters = name.chars().filter(|c| c.is_alphanumeric());
        letters.flat_map(char::to_lowercase).collect()
    };
    if let Some((name, _)) = MAKERS.iter().find(|(_, maker)| *maker == address) {
        return plain(name);
    }
    let venue = venues.iter().find(|v| v.contracts.contains(&address));
    let name = venue.map(|venue| plain(&venue.name)).unwrap_or_default();
    if name.is_empty() {
        return format!("{address:#x}");
    }
    let known = MAKERS.iter().map(|(known, _)| plain(known));
    known
        .into_iter()
        .find(|known| name.starts_with(known.as_str()))
        .unwrap_or(name)
}

/// A pool that traded, marked with its maker. All contracts of a maker can pay with the same money,
/// so a route may use only one of them, for only one pair.
fn owned(mut pool: Pool, venues: &[Venue]) -> Option<Pool> {
    let State::Sampled(curve) = &pool.state else {
        return None;
    };
    let owner = keccak(maker(pool.address, venues).as_bytes());
    let owner = Address::from(owner);
    pool.state = State::Sampled(Arc::new(SampledPool::clone(curve).owned_by(owner.0)));
    Some(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contracts_belong_to_their_maker() {
        let new = Address::repeat_byte;
        let venue = |name: &str, contract: u8| Venue {
            name: name.to_owned(),
            contracts: vec![new(contract)],
            pairs: Vec::new(),
        };
        let venues = [
            venue("TaurusFi", 1),
            venue("ElZorro", 2),
            venue("Some One", 3),
            venue("", 4),
            venue("", 5),
        ];
        let named = |name: &str| MAKERS.iter().find(|m| m.0 == name).unwrap().1;
        // A new contract of a maker known here is still that maker, listed or not.
        assert_eq!(maker(new(1), &venues), maker(named("taurus"), &venues));
        assert_eq!(maker(new(2), &venues), maker(named("el_zorro"), &[]));
        assert_eq!(maker(new(3), &venues), "someone");
        // Without a name each stands for itself.
        assert_ne!(maker(new(4), &venues), maker(new(5), &venues));
    }

    #[test]
    fn a_maker_that_pauses_is_not_forgotten() {
        let traded = Tried {
            at: 110,
            traded: Some(100),
        };
        assert!(traded.trades(125) && !traded.rests(125));
        assert!(traded.rests(126) && !traded.rests(110 + REST));
        let never = Tried {
            at: 100,
            traded: None,
        };
        assert!(never.rests(101) && !never.rests(100 + REST));
    }
}
