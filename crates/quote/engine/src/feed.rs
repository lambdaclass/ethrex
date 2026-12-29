//! What to tell somebody who keeps a copy of the pools: all of them, and then what changed.
//!
//! A feed remembers what it told last and compares it with the snapshot of the moment. So a
//! reorg, or blocks that were skipped because the client is slow, need nothing special.

use crate::{Kind, Pool, Snapshot, State, as_erc20, asked::identity};
use ethrex_common::{Address, H256};
use ethrex_quote::{
    V3Pool,
    stream::{self, About, Added, Changed, EkuboKey, Update, V4Key},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Pools told of in one message. More go in the next ones.
const MOST_AT_ONCE: usize = 500;

type Identity = (Address, H256, Address, Address);

/// The pools as one client knows them.
#[derive(Debug, Default)]
pub struct Feed {
    /// Tells only of the pools that routes between the two tokens of each pair can use. Of all
    /// if there are none.
    pairs: Vec<(Address, Address)>,
    told: HashMap<Identity, State>,
    /// Numbers given so far. A pool that comes back gets its old one.
    numbers: HashMap<Identity, u32>,
    /// The block told of last, and whether that was complete.
    block: Option<(H256, bool)>,
}

impl Feed {
    pub fn new(pairs: Vec<(Address, Address)>) -> Self {
        Self {
            pairs,
            ..Self::default()
        }
    }

    /// The next message to send. `None` if there is nothing to tell. Ask again after sending
    /// one, as a snapshot can take several.
    pub fn next(&mut self, snapshot: &Snapshot) -> Option<Update> {
        let wanted = Wanted::new(&self.pairs, snapshot);
        let mut update = Update {
            block_number: snapshot.number,
            block_hash: snapshot.hash.0,
            complete: false,
            added: Vec::new(),
            changed: Vec::new(),
            removed: Vec::new(),
        };
        let mut seen = HashSet::with_capacity(self.told.len());
        let mut more = false;
        // Read first: it can turn true at any time, and then the pools are what they are now.
        let complete = snapshot.complete();
        for (i, pool) in snapshot.pools.iter().enumerate() {
            if !wanted.has(snapshot, i) {
                continue;
            }
            let identity = identity(pool);
            let told = self.told.get(&identity);
            let Some(state) = change(told, &pool.state) else {
                seen.insert(identity);
                continue;
            };
            if update.added.len() + update.changed.len() == MOST_AT_ONCE {
                // What was known of it stays until then.
                seen.insert(identity);
                more = true;
                continue;
            }
            if !seen.insert(identity) {
                continue;
            }
            let next = self.numbers.len() as u32;
            let number = *self.numbers.entry(identity).or_insert(next);
            if told.is_some() {
                update.changed.push(Changed {
                    pool: number,
                    state,
                });
            } else {
                update.added.push(Added {
                    pool: number,
                    about: pool.about(),
                    state,
                });
            }
            self.told.insert(identity, pool.state.clone());
        }
        let numbers = &self.numbers;
        self.told.retain(|identity, _| {
            let stays = seen.contains(identity);
            if !stays {
                update.removed.extend(numbers.get(identity));
            }
            stays
        });
        update.removed.sort_unstable();
        update.complete = complete && !more;
        let now = Some((snapshot.hash, update.complete));
        let nothing =
            update.added.is_empty() && update.changed.is_empty() && update.removed.is_empty();
        // A block without changes is told of once, when it is complete.
        if nothing && (!update.complete || self.block == now) {
            return None;
        }
        self.block = now;
        Some(update)
    }
}

/// What to tell of a pool's state, given what was told before.
fn change(old: Option<&State>, new: &State) -> Option<stream::State> {
    Some(match (old, new) {
        (_, State::Unknown) => return None,
        (Some(State::V2(old)), State::V2(new)) if old == new => return None,
        (_, State::V2(new)) => stream::State::V2(new.into()),
        (Some(State::Stable(old)), State::Stable(new))
            if Arc::ptr_eq(old, new) || old.state() == new.state() =>
        {
            return None;
        }
        (_, State::Stable(new)) => stream::State::Curve(new.state().clone()),
        (Some(State::Fluid(old)), State::Fluid(new))
            if Arc::ptr_eq(old, new) || old.state() == new.state() =>
        {
            return None;
        }
        (_, State::Fluid(new)) => stream::State::Fluid(Box::new(new.state().clone())),
        (Some(State::Sampled(old)), State::Sampled(new))
            if Arc::ptr_eq(old, new) || old.same(new) =>
        {
            return None;
        }
        (_, State::Sampled(new)) => stream::State::Sampled(new.samples()),
        (old, State::Ekubo(new)) => {
            let mut state = stream::Ekubo::from(new);
            if let Some(State::Ekubo(old)) = old
                && (Arc::ptr_eq(old.ticks(), new.ticks()) || old.ticks() == new.ticks())
            {
                state.ticks = None;
                let mut before = stream::Ekubo::from(old);
                before.ticks = None;
                if before == state {
                    return None;
                }
            }
            stream::State::Ekubo(state)
        }
        (old, State::V3(new)) => {
            let mut state = stream::V3::from(new);
            if let Some(State::V3(old)) = old {
                let same = |old: &V3Pool| {
                    Arc::ptr_eq(old.ticks(), new.ticks()) || old.ticks() == new.ticks()
                };
                if same(old) {
                    state.ticks = None;
                    let mut before = stream::V3::from(old);
                    before.ticks = None;
                    if before == state {
                        return None;
                    }
                }
            }
            stream::State::V3(state)
        }
    })
}

/// Which pools of a snapshot a client wants.
struct Wanted {
    all: bool,
    tokens: HashSet<usize>,
    pairs: HashSet<[usize; 2]>,
}

impl Wanted {
    fn new(pairs: &[(Address, Address)], snapshot: &Snapshot) -> Self {
        let number = |token: Address| snapshot.token(as_erc20(token));
        let numbers = pairs.iter().map(|(a, b)| [number(*a), number(*b)]);
        let mut wanted = Self {
            all: pairs.is_empty(),
            tokens: HashSet::new(),
            pairs: HashSet::new(),
        };
        for pair in numbers {
            wanted.tokens.extend(pair.into_iter().flatten());
            if let [Some(a), Some(b)] = pair {
                wanted.pairs.insert([a.min(b), a.max(b)]);
            }
        }
        wanted
    }

    fn has(&self, snapshot: &Snapshot, pool: usize) -> bool {
        let Some([a, b]) = snapshot.ends.get(pool).copied() else {
            return false;
        };
        let inner = |token: usize| token < snapshot.core;
        self.all
            || match (inner(a), inner(b)) {
                (true, true) => true,
                (true, false) => self.tokens.contains(&b),
                (false, true) => self.tokens.contains(&a),
                (false, false) => self.pairs.contains(&[a.min(b), a.max(b)]),
            }
    }
}

impl Pool {
    fn about(&self) -> About {
        About {
            protocol: self.protocol().to_owned(),
            address: self.address.0,
            token0: self.token0.0,
            token1: self.token1.0,
            gas: self.gas(),
            token_indexes: match self.kind {
                Kind::Curve { tokens } | Kind::CurveTried { tokens, .. } => Some(tokens),
                _ => None,
            },
            ekubo: match self.kind {
                Kind::Ekubo {
                    id,
                    fee,
                    spacing,
                    extension,
                } => Some(EkuboKey {
                    id: id.0,
                    fee,
                    tick_spacing: spacing,
                    extension: extension.0,
                }),
                _ => None,
            },
            v4: match self.kind {
                Kind::V4 {
                    id,
                    fee,
                    spacing,
                    hooks,
                } => Some(V4Key {
                    id: id.0,
                    fee,
                    tick_spacing: spacing,
                    hooks: hooks.0,
                }),
                _ => None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Exchange;
    use ethrex_quote::{V2Pool, stream::Book};
    use std::sync::atomic::Ordering;

    fn token(i: u64) -> Address {
        Address::from_low_u64_be(i)
    }

    fn pool(i: u64, tokens: [u64; 2], reserve: u128) -> Pool {
        Pool {
            address: token(1_000_000 + i),
            token0: token(tokens[0]),
            token1: token(tokens[1]),
            kind: Kind::V2 {
                exchange: Exchange::Uniswap,
            },
            state: State::V2(V2Pool::new(reserve, reserve)),
        }
    }

    fn snapshot(number: u64, pools: Vec<Pool>, complete: bool) -> Snapshot {
        let core = [token(1), token(2)];
        let snapshot = Snapshot::new(number, H256::from_low_u64_be(number), pools, &core);
        snapshot.complete.store(complete, Ordering::Release);
        snapshot
    }

    fn tell(feed: &mut Feed, snapshot: &Snapshot) -> Vec<Update> {
        // One more than any test needs, so that a feed that never ends is seen.
        let told: Vec<_> = std::iter::from_fn(|| feed.next(snapshot)).take(9).collect();
        assert!(told.len() < 9, "never ends");
        told
    }

    /// Only the last message of a block says that it is the last.
    #[test]
    fn many_pools_come_in_several_messages() {
        let many = |reserve| (0..1_200).map(|i| pool(i, [1, 2], reserve)).collect();
        let (mut feed, mut book) = (Feed::default(), Book::default());
        for (number, reserve) in [(1, 1_000), (2, 2_000)] {
            let told = tell(&mut feed, &snapshot(number, many(reserve), true));
            let sizes = told
                .iter()
                .map(|u| (u.added.len() + u.changed.len(), u.complete));
            let sizes: Vec<_> = sizes.collect();
            assert_eq!(sizes, [(500, false), (500, false), (200, true)]);
            for update in told {
                assert!(update.removed.is_empty());
                book.apply(update).unwrap();
            }
            assert_eq!(book.pools().len(), 1_200);
        }
        assert_eq!(
            tell(&mut feed, &snapshot(3, vec![], true))[0].removed.len(),
            1_200
        );
    }

    #[test]
    fn a_block_ends_once() {
        let mut feed = Feed::default();
        let pools = vec![pool(0, [1, 2], 5)];
        assert_eq!(tell(&mut feed, &snapshot(1, pools.clone(), false)).len(), 1);
        for (number, complete, messages) in [
            (1, false, 0),
            (1, true, 1),
            (1, true, 0),
            (2, false, 0),
            (2, true, 1),
        ] {
            let told = tell(&mut feed, &snapshot(number, pools.clone(), complete));
            assert_eq!(told.len(), messages, "{number} {complete}");
            assert!(told.iter().all(|u| u.complete && u.added.is_empty()));
        }
    }

    #[test]
    fn tells_of_the_pools_that_routes_of_a_pair_can_use() {
        // Outside the core are 3, 4 and 5.
        let ends = [
            [1, 2],
            [1, 3],
            [3, 2],
            [1, 4],
            [3, 4],
            [5, 1],
            [3, 5],
            [4, 5],
        ];
        let pools: Vec<_> = (0..).zip(ends).map(|(i, ends)| pool(i, ends, 5)).collect();
        let snapshot = snapshot(1, pools, true);
        for (pairs, wanted) in [
            (vec![], vec![0, 1, 2, 3, 4, 5, 6, 7]),
            (vec![(1, 2)], vec![0]),
            (vec![(3, 1)], vec![0, 1, 2]),
            (vec![(4, 3)], vec![0, 1, 2, 3, 4]),
            (vec![(3, 1), (4, 1)], vec![0, 1, 2, 3]),
            (vec![(9, 1)], vec![0]),
        ] {
            let mut feed = Feed::new(pairs.iter().map(|(a, b)| (token(*a), token(*b))).collect());
            let told = tell(&mut feed, &snapshot);
            let got = told[0].added.iter();
            let got: Vec<_> = got
                .map(|pool| Address::from(pool.about.address).to_low_u64_be() - 1_000_000)
                .collect();
            assert_eq!(got, wanted, "{pairs:?}");
        }
    }
}
