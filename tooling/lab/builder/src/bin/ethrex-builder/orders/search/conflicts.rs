//! Conflict hints decide where to spend search effort. Only execution against
//! the actual prefix can decide feasibility and beneficiary value.
use super::*;
use ethrex_common::Address;
use serde_json::json;

type Slot = (Address, H256);
#[derive(Default)]
pub(super) struct Access {
    reads: HashSet<Slot>,
    writes: HashSet<Slot>,
}

impl Access {
    pub(super) fn record(&mut self, db: &mut GeneralizedDatabase) {
        if let Some(reads) = db.tx_reads.take() {
            self.reads.extend(reads.slots.into_keys());
        }
        if let Some(writes) = db.tx_touched.take() {
            self.writes.extend(writes.slots);
        }
    }
}

struct Groups(Vec<usize>);
impl Groups {
    fn root(&mut self, mut i: usize) -> usize {
        while self.0[i] != i {
            self.0[i] = self.0[self.0[i]];
            i = self.0[i];
        }
        i
    }
    fn join(&mut self, i: usize, j: usize) {
        let (a, b) = (self.root(i), self.root(j));
        self.0[a.max(b)] = a.min(b);
    }
}

// One writer per key suffices to connect all writers and readers. Two
// read-only accesses to a popular slot do not imply a conflict.
fn components(
    sim: &mut Simulator<'_>,
    parent: &State,
    active: &[usize],
    stop: &impl Fn() -> bool,
) -> Vec<Vec<usize>> {
    let mut groups = Groups((0..active.len()).collect());
    let mut senders = HashMap::new();
    let mut writers = HashMap::new();
    let mut reads = vec![];
    for (i, &id) in active.iter().enumerate() {
        if stop() {
            return vec![];
        }
        for &tx in &sim.t.orders[id].indices {
            if let Some(j) = senders.insert(sim.r.senders[tx], i) {
                groups.join(i, j);
            }
        }
        let mut access = Access::default();
        sim.append(parent, id, Some(&mut access));
        for key in access.writes {
            if let Some(j) = writers.insert(key, i) {
                groups.join(i, j);
            }
        }
        reads.push(access.reads);
    }
    for (i, keys) in reads.into_iter().enumerate() {
        for key in keys {
            if let Some(&j) = writers.get(&key) {
                groups.join(i, j);
            }
        }
    }
    let mut parts = vec![vec![]; active.len()];
    for (i, &id) in active.iter().enumerate() {
        parts[groups.root(i)].push(id);
    }
    parts.into_iter().filter(|p| !p.is_empty()).collect()
}

pub(super) struct Outcome {
    pub(super) plan: Plan,
    pub(super) score: U256,
    groups: Vec<usize>,
    attempts: usize,
    bounded: bool,
}

const EXACT: usize = 5;
const MAX_ORDERS: usize = 256;
const MAX_ATTEMPTS: usize = 2048;

struct Search<'a, F> {
    sim: Simulator<'a>,
    stop: F,
    attempts: usize,
    bounded: bool,
}

// Each successful prefix is also a possible stopping point. Never prune
// on profit alone, a loss-making first order may unlock a valuable backrun.
impl<F: Fn() -> bool> Search<'_, F> {
    fn visit(
        &mut self,
        state: &State,
        ids: &[usize],
        depth: usize,
        best: &mut (U256, State),
    ) -> Result<()> {
        if depth == 0 {
            return Ok(());
        }
        for &id in ids {
            if state.plan.revisions.contains(&id) {
                continue;
            }
            if self.attempts >= MAX_ATTEMPTS || (self.stop)() {
                self.bounded = true;
                break;
            }
            self.attempts += 1;
            if let Some(mut next) = self.sim.append(state, id, None) {
                let score = next.score(self.sim.r)?;
                if score > best.0 {
                    *best = (score, next.clone());
                }
                self.visit(&next, ids, depth - 1, best)?;
            }
        }
        Ok(())
    }
}

pub(super) fn optimize(
    r: &Replay,
    t: &Tape,
    active: &[usize],
    stop: impl Fn() -> bool,
) -> Result<Outcome> {
    let mut current = State::new(r);
    let mut score = current.score(r)?;
    let mut search = Search {
        sim: Simulator::new(r, t, r.block.header.gas_limit)?,
        stop,
        attempts: 0,
        bounded: active.len() > EXACT,
    };
    let ids = &active[..active.len().min(MAX_ORDERS)];
    let mut parts = components(&mut search.sim, &current, ids, &search.stop);
    let groups = parts.iter().map(Vec::len).collect();
    if ids.len() <= EXACT {
        // A failed parent probe can hide a dependency. Include cross-group
        // orderings too when the entire space is tractable.
        parts = vec![ids.to_vec()];
    }
    for group in parts {
        // Bound stack depth even if every transaction has the same sender.
        // Later windows continue from the selected earlier prefix.
        for window in group.chunks(EXACT) {
            let mut best = (score, current.clone());
            search.visit(&current, window, window.len(), &mut best)?;
            (score, current) = best;
            if (search.stop)() || search.attempts >= MAX_ATTEMPTS {
                search.bounded = true;
                break;
            }
        }
        if (search.stop)() || search.attempts >= MAX_ATTEMPTS {
            break;
        }
    }
    Ok(Outcome {
        plan: current.plan,
        score,
        groups,
        attempts: search.attempts,
        bounded: search.bounded,
    })
}

pub(in crate::orders) fn compare(r: &Replay, t: &Tape, elapsed: u64) -> Result<()> {
    let active = t.active(elapsed);
    let initial = opening(r)?;
    let verifier = Baseline::prepared(r)?;
    let result = optimize(r, t, &active, || false)?;
    let mut rows = vec![];
    for (name, plan, expected) in [
        (
            "tip",
            plan(r, t, &active, r.block.header.gas_limit, true)?,
            None,
        ),
        (
            "arrival",
            plan(r, t, &active, r.block.header.gas_limit, false)?,
            None,
        ),
        ("tip-longer", tip_longer(r, t, &active)?, None),
        ("conflict", result.plan, Some(result.score)),
    ] {
        let payload = payload::build(r, &verifier, &plan.indices)?;
        check(t, &plan, &payload, expected)?;
        let delta = if payload.balance >= initial {
            (payload.balance - initial).to_string()
        } else {
            format!("-{}", initial - payload.balance)
        };
        rows.push(json!({"policy":name,"indices":plan.indices,"revisions":plan.revisions,"delta_wei":delta,
            "payload_sha256":format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&payload.bytes))}));
    }
    println!(
        "{}",
        json!({"block":r.block.header.number,"visible_us":elapsed,"active":active.len(),
        "components":result.groups,"attempts":result.attempts,"bounded":result.bounded,"results":rows})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tape(orders: Vec<Vec<usize>>) -> Tape {
        Tape {
            start: 0,
            orders: orders
                .into_iter()
                .enumerate()
                .map(|(i, indices)| Order {
                    id: i.to_string(),
                    time: 0,
                    indices,
                    allow_reverts: false,
                })
                .collect(),
        }
    }

    #[test]
    fn zero_tip_backrun_beats_both_greedy_plans_and_matches_fresh_payload() -> Result<()> {
        let r = load(25087668, true)?;
        let mut t = tape(vec![vec![0], vec![1], vec![1, 2]]);
        t.orders.push(Order {
            id: "2".into(),
            time: 10,
            indices: vec![],
            allow_reverts: false,
        });
        let active = t.active(9999);
        for rank in [false, true] {
            assert_eq!(
                plan(&r, &t, &active, r.block.header.gas_limit, rank)?.indices,
                [0, 1]
            );
        }
        // The longer order is deferred on a nonce gap. The singleton then
        // consumes the shared transaction before the deferred retry.
        assert_eq!(tip_longer(&r, &t, &active)?.indices, [0, 1]);
        let no_gap = tape(vec![vec![0, 1], vec![0, 1, 2]]);
        assert_eq!(tip_longer(&r, &no_gap, &[0, 1])?.indices, [0, 1, 2]);
        let winner = optimize(&r, &t, &active, || false)?;
        assert!(!winner.bounded);
        assert_eq!(winner.plan.revisions, [0, 2]);
        assert_eq!(winner.plan.indices, [0, 1, 2]);
        let start = opening(&r)?;
        assert_eq!(winner.score - start, U256::from(37_413_374_251_400_686_u64));
        let payload = payload::build(&r, &Baseline::prepared(&r)?, &winner.plan.indices)?;
        check(&t, &winner.plan, &payload, Some(winner.score))?;
        assert!(check(&t, &winner.plan, &payload, Some(start)).is_err());
        let after = optimize(&r, &t, &t.active(10000), || false)?;
        assert_eq!(after.plan.indices, [0, 1]);
        Ok(())
    }

    #[test]
    fn simulation_isolates_failed_orders_and_obeys_work_limits() -> Result<()> {
        let r = load(25087668, true)?;
        let t = tape(vec![
            vec![0, 0],
            vec![1, 2],
            vec![0],
            vec![0],
            vec![1],
            vec![0],
        ]);
        let outcome = optimize(&r, &t, &t.active(0), || false)?;
        assert!(outcome.bounded && outcome.attempts <= MAX_ATTEMPTS);
        assert_eq!(outcome.plan.indices, [0, 1, 2]);
        let interrupted = optimize(&r, &t, &t.active(0), || true)?;
        assert_eq!(interrupted.attempts, 0);
        assert!(interrupted.plan.indices.is_empty());
        assert_eq!(interrupted.score, opening(&r)?);
        Ok(())
    }

    #[test]
    fn slot_writers_connect_distinct_senders() -> Result<()> {
        let r = load(25087668, true)?;
        assert_ne!(r.senders[0], r.senders[2]);
        let t = tape(vec![vec![0, 1], vec![2], vec![3]]);
        let mut sim = Simulator::new(&r, &t, r.block.header.gas_limit)?;
        let groups = components(&mut sim, &State::new(&r), &t.active(0), &|| false);
        assert_eq!(groups, vec![vec![0, 1], vec![2]]);
        Ok(())
    }
}
