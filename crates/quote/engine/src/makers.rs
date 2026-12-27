//! Market makers that trade their own tokens at prices they change every block.
//!
//! They send new prices to a block builder many times a second, and the builder puts the latest
//! at the front of its block. So the chain's state hardly ever shows a price that can still be
//! had. The builder tells what it would write, as changes to storage. With those on top of the
//! head, the makers are pools like others: swaps in them give a curve.
//!
//! A swap with such a leg only goes through in a block that has those prices. So the engine sends
//! a second route along, without makers, that the router runs when the first gives less.

use crate::{
    Ahead, AheadError, Kind, Pool, QuoteEngine, Snapshot, State, WETH, ask::NextBlock, hex,
    probe::trace, router, swap::Bench,
};
use ethrex_blockchain::vm::{ReplayedVmDatabase, StoreVmDatabase};
use ethrex_common::{Address, H160, types::AccountUpdate};
use std::{collections::HashSet, sync::Arc};

/// Makers that trade with anybody, all through the same interface.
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
        let state = StoreVmDatabase::new(self.store.clone(), head.clone())
            .map_err(|_| crate::QuoteError::StateUnavailable(head.number))?;
        let state = ReplayedVmDatabase::new(state, changes.clone());
        let mut next = NextBlock::over(state, &head);
        let mut pools = Vec::new();
        for (token0, token1) in &self.pairs {
            let decimals = [*token0, *token1].map(|token| next.decimals(token).unwrap_or(18));
            for (_, address) in MAKERS {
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
        let share = pools.len().div_ceil(THREADS).max(1);
        std::thread::scope(|scope| {
            let threads: Vec<_> = pools
                .chunks_mut(share)
                .map(|pools| {
                    scope.spawn(|| {
                        for (pool, decimals) in pools {
                            pool.state = trace(&bench, pool, *decimals).0;
                        }
                    })
                })
                .collect();
            for thread in threads {
                thread.join().map_err(|_| crate::QuoteError::Panicked)?;
            }
            Ok::<_, crate::QuoteError>(())
        })?;
        let priced = pools.into_iter().map(|(pool, _)| pool);
        let priced = priced.filter(|pool| matches!(pool.state, State::Sampled(_)));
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
            without_makers: Some(snapshot),
        });
        self.makers.store(Some(Arc::clone(&ahead)));
        Ok(ahead)
    }

    /// The changes that are a builder's to make: none to tokens, pools and the router.
    fn allowed(&self, snapshot: &Snapshot, changes: &[AccountUpdate]) -> Vec<AccountUpdate> {
        let pools = snapshot.pools.iter();
        let mut fixed: HashSet<Address> = pools
            .flat_map(|pool| [pool.address, pool.token0, pool.token1])
            .collect();
        fixed.extend(&self.core);
        fixed.extend([WETH, router()]);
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
            time: makers.time,
            without_makers: Some(snapshot),
        });
        // Newer prices stay.
        self.makers
            .compare_and_swap(&makers, Some(Arc::clone(&ahead)));
        Some(ahead)
    }
}
