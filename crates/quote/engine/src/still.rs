//! What a block that may never land leaves as it was.
//!
//! The pools of the head are known, and so is every slot that the block changes. A pool that goes
//! by none of those is the same after the block, so it needs no reading. That holds for a block
//! that comes when the next one usually does: fees, interest and rates that move with time were
//! worked out for that time already.
//!
//! Most pools tell by their logs. The rest is asked of contracts, and what the contracts read to
//! answer is learned once for each head.

use crate::{
    Exchange, Kind, Known, Pool, QuoteEngine, QuoteError, Snapshot, State, V4_MANAGER,
    ask::NextBlock, asked::identity, ekubo, fluid, limits, load::View, many::each, view_at,
};
use ethrex_common::{
    Address, H256,
    types::{BlockHeader, Log},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Accounts and storage slots, in order.
type Slots = Box<[(Address, Option<H256>)]>;

/// What contracts read to tell about pools as of one block.
#[derive(Clone, Debug, Default)]
pub(crate) struct Learned {
    /// The hash of the block.
    at: H256,
    /// `None` where they do not tell: those pools never count as still.
    by_pool: Arc<HashMap<Address, Option<Slots>>>,
}

/// What contracts are asked about.
enum Asked<'a> {
    Fluid(&'a fluid::Source),
    Pool(&'a Pool),
}

/// Whether contracts have to be asked about a pool that has a state of its own.
fn asks(pool: &Pool) -> bool {
    let (Kind::V2 { exchange } | Kind::V3 { exchange, .. }) = pool.kind else {
        return false;
    };
    matches!(exchange, Exchange::Ring | Exchange::Slipstream)
}

impl QuoteEngine {
    /// Learns what the pools of a snapshot go by, if that is not known yet.
    pub(crate) fn learn(
        &self,
        header: &BlockHeader,
        snapshot: &Snapshot,
        known: &mut Known,
    ) -> Result<(), QuoteError> {
        let learned = &known.learned;
        let asked = |pool: &&Pool| asks(pool);
        let mut pools = snapshot.pools.iter().filter(asked);
        if learned.at == snapshot.hash
            && known
                .fluid
                .addresses()
                .chain(pools.by_ref().map(|pool| pool.address))
                .all(|pool| learned.by_pool.contains_key(&pool))
        {
            return Ok(());
        }
        let view = view_at(&self.store, header)?;
        let asked = snapshot.pools.iter().filter(asked).map(Asked::Pool);
        let asked = known.fluid.sources().map(Asked::Fluid).chain(asked);
        let tools = || NextBlock::after(&self.store, header);
        let by_pool = each(asked.collect(), tools, |next, asked| match asked {
            Asked::Fluid(source) => Ok((source.address, source.learn(next, &view)?)),
            Asked::Pool(pool) => {
                next.listen();
                if matches!(pool.state, State::V2(_)) {
                    limits(next, &view, pool)?;
                } else {
                    next.fee(pool.address);
                }
                Ok((pool.address, next.heard()))
            }
        })?;
        known.learned = Learned {
            at: snapshot.hash,
            by_pool: Arc::new(
                by_pool
                    .into_iter()
                    .map(|(pool, slots)| (pool, slots.map(order)))
                    .collect(),
            ),
        };
        Ok(())
    }
}

fn order(mut slots: Vec<(Address, Option<H256>)>) -> Slots {
    slots.sort_unstable();
    slots.dedup();
    slots.into()
}

/// Splits the pools of `old` by whether a block with these logs and changes left them alone. Takes
/// what is still out of `known`, so that following the others does not look at it.
///
/// The first list has the pools that are still and a gap for each other one. The second has those
/// others, without the sampled ones: their curves hold no more.
pub(crate) fn split(
    old: &Snapshot,
    logs: &[Log],
    view: &View,
    on_time: bool,
    known: &mut Known,
) -> (Vec<Option<Pool>>, Vec<Pool>) {
    let mut told = HashSet::new();
    let mut told_v4 = HashSet::new();
    let mut told_ekubo = HashSet::new();
    for log in logs {
        if let Some(id) = ekubo::pool_in(log) {
            told_ekubo.insert(id);
        } else if log.address == V4_MANAGER {
            told_v4.extend(log.topics.get(1).copied());
        } else {
            told.insert(log.address);
        }
    }
    let learned = &known.learned.by_pool;
    let fresh = known.learned.at == old.hash;
    // What contracts said of a pool, they would say again.
    let same = |pool: Address| {
        let slots = learned.get(&pool).filter(|_| fresh && on_time);
        let slots = slots.and_then(Option::as_ref);
        slots.is_some_and(|slots| !view.changes_any(slots))
    };
    known.fluid.forget(same);
    let curves: HashSet<Address> = known
        .curve
        .sources
        .iter()
        .filter(|source| on_time || !source.restless())
        .map(|source| source.address)
        .filter(|pool| !told.contains(pool) && !view.changes(pool))
        .collect();
    known
        .curve
        .sources
        .retain(|source| !curves.contains(&source.address));
    let sampled = old
        .pools
        .iter()
        .filter(|p| matches!(p.state, State::Sampled(_)));
    let sampled = known
        .probed
        .hold(view, on_time, &sampled.map(identity).collect());

    let mut moved = Vec::new();
    let still = old.pools.iter().map(|pool| {
        let still = match (&pool.state, pool.kind) {
            (State::Sampled(_), _) => sampled.contains(&identity(pool)),
            (State::Fluid(_), _) => same(pool.address),
            (State::Stable(_), _) => curves.contains(&pool.address),
            (_, Kind::V4 { id, .. }) => !told_v4.contains(&id),
            (_, Kind::Ekubo { id, .. }) => !told_ekubo.contains(&id),
            _ => !told.contains(&pool.address) && (!asks(pool) || same(pool.address)),
        };
        if !still && !matches!(pool.state, State::Sampled(_)) {
            moved.push(pool.clone());
        }
        still.then(|| pool.clone())
    });
    let still = still.collect();
    (still, moved)
}

/// Puts the pools that were followed back in their places, and new ones at the end.
pub(crate) fn join(old: &Snapshot, mut still: Vec<Option<Pool>>, moved: Vec<Pool>) -> Vec<Pool> {
    let mut moved: HashMap<_, _> = moved.into_iter().map(|p| (identity(&p), p)).collect();
    for (place, pool) in still.iter_mut().zip(&old.pools) {
        if place.is_none() {
            *place = moved.remove(&identity(pool));
        }
    }
    let mut new: Vec<_> = moved.into_iter().collect();
    new.sort_unstable_by_key(|(identity, _)| *identity);
    still
        .into_iter()
        .flatten()
        .chain(new.into_iter().map(|(_, pool)| pool))
        .collect()
}
