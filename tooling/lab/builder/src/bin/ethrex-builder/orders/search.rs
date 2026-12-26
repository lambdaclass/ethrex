mod conflicts;
use super::*;
use alloy_primitives::U256;
pub(super) use conflicts::compare;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::{
    tracing::LevmCallTracer,
    vm::{VM, VMType, VmScratch},
};
use ethrex_vm::{Evm, VmDatabase};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub(super) struct Plan {
    pub indices: Vec<usize>,
    revisions: Vec<usize>,
}

pub(super) fn opening(r: &Replay) -> Result<U256> {
    Ok(r.db
        .get_account_state(r.block.header.coinbase)?
        .map(|a| U256::from_be_bytes(a.balance.to_big_endian()))
        .unwrap_or_default())
}

#[derive(Clone)]
struct State {
    db: GeneralizedDatabase,
    gas: u64,
    blobs: usize,
    plan: Plan,
}

struct Simulator<'a> {
    r: &'a Replay,
    t: &'a Tape,
    limit: u64,
    max_blobs: usize,
    scratch: VmScratch,
}

impl State {
    fn new(r: &Replay) -> Self {
        Self {
            db: Evm::new_for_l1(r.db.clone(), Arc::new(NativeCrypto)).db,
            gas: 0,
            blobs: 0,
            plan: Plan::default(),
        }
    }

    fn score(&mut self, r: &Replay) -> Result<U256> {
        Ok(U256::from_be_bytes(
            self.db
                .get_account(r.block.header.coinbase)?
                .info
                .balance
                .to_big_endian(),
        ))
    }
}

impl<'a> Simulator<'a> {
    fn new(r: &'a Replay, t: &'a Tape, limit: u64) -> Result<Self> {
        let max_blobs = r
            .config
            .get_fork_blob_schedule(r.block.header.timestamp)
            .context("missing blob schedule")?
            .max as usize;
        Ok(Self {
            r,
            t,
            limit,
            max_blobs,
            scratch: VmScratch::new(),
        })
    }

    // Every attempt has a private journal. A disallowed revert or invalid
    // nonce in the last transaction also discards all preceding writes.
    fn append(
        &mut self,
        state: &State,
        revision: usize,
        mut access: Option<&mut conflicts::Access>,
    ) -> Option<State> {
        let order = &self.t.orders[revision];
        if order.indices.iter().any(|i| state.plan.indices.contains(i)) {
            return None;
        }
        let mut next = state.clone();
        for &i in &order.indices {
            let tx = &self.r.block.body.transactions[i];
            next.blobs += tx.blob_versioned_hashes().len();
            if tx.gas_limit() > self.limit - next.gas || next.blobs > self.max_blobs {
                return None;
            }
            if access.is_some() {
                next.db.tx_reads = Some(Default::default());
                next.db.tx_touched = Some(Default::default());
            }
            let mut vm = VM::new_with_scratch(
                self.r.environments[i].clone(),
                &mut next.db,
                tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
                &mut self.scratch,
            )
            .ok()?;
            let result = vm.execute();
            vm.reclaim_into_scratch(&mut self.scratch);
            if let Some(a) = access.as_deref_mut() {
                a.record(&mut next.db);
            }
            let report = result.ok()?;
            if !report.is_success() && !order.allow_reverts {
                return None;
            }
            next.gas += report.gas_spent;
        }
        next.plan.indices.extend(&order.indices);
        next.plan.revisions.push(revision);
        Some(next)
    }
}

pub(super) fn plan(r: &Replay, t: &Tape, active: &[usize], limit: u64, rank: bool) -> Result<Plan> {
    greedy(r, t, active, limit, rank, false)
}

// A small first candidate can finish while the other worker searches.
// Only stop between atomic orders, after measuring a positive balance delta.
fn greedy(
    r: &Replay,
    t: &Tape,
    active: &[usize],
    limit: u64,
    rank: bool,
    first_paying: bool,
) -> Result<Plan> {
    let target = if first_paying {
        Some(opening(r)?)
    } else {
        None
    };
    let mut state = State::new(r);
    let mut sim = Simulator::new(r, t, limit)?;
    let header = &r.block.header;
    let txs = &r.block.body.transactions;
    let mut pending = active.to_vec();
    if rank {
        pending.sort_by_cached_key(|&i| {
            std::cmp::Reverse(
                t.orders[i]
                    .indices
                    .iter()
                    .filter_map(|&j| txs[j].effective_gas_tip(header.base_fee_per_gas))
                    .max()
                    .unwrap_or_default(),
            )
        });
    }
    if first_paying {
        pending.truncate(16);
    }
    while !pending.is_empty() && limit - state.gas >= 21000 {
        let prev = state.plan.indices.len();
        let mut retry = vec![];
        for revision in pending {
            let first = t.orders[revision].indices[0];
            let nonce = state.db.get_account(r.senders[first])?.info.nonce;
            if txs[first].nonce() > nonce {
                retry.push(revision);
            } else if txs[first].nonce() == nonce
                && let Some(next) = sim.append(&state, revision, None)
            {
                state = next;
                if let Some(initial) = target
                    && state.score(r)? > initial
                {
                    return Ok(state.plan);
                }
            }
        }
        if state.plan.indices.len() == prev {
            break;
        }
        pending = retry;
    }
    Ok(if first_paying {
        Plan::default()
    } else {
        state.plan
    })
}

fn check(t: &Tape, plan: &Plan, payload: &payload::Payload, expected: Option<U256>) -> Result<()> {
    ensure!(
        expected.is_none_or(|s| s == payload.balance),
        "simulation score disagreement"
    );
    let mut cursor = 0;
    for &id in &plan.revisions {
        let o = &t.orders[id];
        let end = cursor + o.indices.len();
        ensure!(
            plan.indices.get(cursor..end) == Some(o.indices.as_slice()),
            "broken bundle"
        );
        ensure!(
            o.allow_reverts || payload.receipts[cursor..end].iter().all(|r| r.succeeded),
            "disallowed bundle revert"
        );
        cursor = end;
    }
    ensure!(cursor == plan.indices.len(), "unaccounted transaction");
    Ok(())
}

// Stable tip sorting keeps longer bundles first on a tie.
fn tip_longer(r: &Replay, t: &Tape, active: &[usize]) -> Result<Plan> {
    let mut ids = active.to_vec();
    ids.sort_by_key(|&id| std::cmp::Reverse(t.orders[id].indices.len()));
    plan(r, t, &ids, r.block.header.gas_limit, true)
}

#[derive(Clone, Copy)]
enum Policy {
    First,
    Tip,
    Arrival,
    Longer,
    Conflict,
}

struct Ready {
    us: u64,
    plan: Plan,
    score: U256,
    bytes: Vec<u8>,
}

fn best<'a>(ready: &'a [Ready], active: &[usize], us: u64) -> Option<&'a Ready> {
    ready
        .iter()
        .filter(|r| {
            r.us <= us
                && r.plan
                    .revisions
                    .iter()
                    .all(|i| active.binary_search(i).is_ok())
        })
        .max_by_key(|r| (r.score, std::cmp::Reverse(r.us)))
}

const LIMIT: u64 = 100_000;
pub(super) fn run(r: &Replay, t: &Tape, output: Option<String>, mode: &str) -> Result<()> {
    let verifier = Baseline::prepared(r)?;
    let initial = opening(r)?;
    let start = Instant::now();
    let now = || start.elapsed().as_micros() as u64;
    let fallback = || -> Result<Ready> {
        let payload = payload::build(r, &verifier, &[])?;
        let bytes = payload.engine_request()?;
        Ok(Ready {
            us: now(),
            plan: Plan {
                indices: vec![],
                revisions: vec![],
            },
            score: payload.balance,
            bytes,
        })
    };
    let mut ready: Vec<Ready> = Vec::new();
    let mut failures = vec![];
    // Capture completion before joining. A later challenger cannot backdate
    // its result and a slow challenger cannot erase a completed fallback.
    let mut secondary = Vec::new();
    let mut extra_failures = Vec::new();
    std::thread::scope(|scope| -> Result<()> {
        use Policy::*;
        let worker = if mode != "search" {
            Some(scope.spawn(|| -> Result<()> {
                secondary.push(fallback()?);
                if mode == "early" {
                    explore(
                        r,
                        t,
                        &verifier,
                        now,
                        &mut secondary,
                        &mut extra_failures,
                        &[First, Longer, Tip, Arrival],
                    )?;
                }
                Ok(())
            }))
        } else {
            ready.push(fallback()?);
            None
        };
        let policies: &[Policy] = match mode {
            "early" => &[Conflict],
            "conflict" => &[Conflict, Longer, Tip, Arrival],
            "conflict-late" => &[Longer, Tip, Arrival, Conflict],
            "longer" => &[Longer, Tip, Arrival],
            _ => &[Tip, Arrival],
        };
        explore(r, t, &verifier, now, &mut ready, &mut failures, policies)?;
        if let Some(worker) = worker {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("fallback worker failed"))??;
        }
        Ok(())
    })?;
    ready.extend(secondary);
    failures.extend(extra_failures);
    failures.sort_unstable();
    for ms in [5, 10, 20, 50, 100] {
        let active = t.active(ms * 1000);
        let failed = failures.partition_point(|us| *us <= ms * 1000);
        print!("{},{ms},{},", r.block.header.number, active.len());
        if let Some(row) = best(&ready, &active, ms * 1000) {
            if ms == 100
                && let Some(path) = &output
            {
                std::fs::write(path, &row.bytes)?;
            }
            println!(
                "{},{},{},{},{}",
                row.us,
                row.plan.indices.len(),
                row.score.saturating_sub(initial),
                row.bytes.len(),
                failed
            );
        } else {
            println!("miss,0,0,0,{failed}");
            ensure!(
                ms != 100 || output.is_none(),
                "no eligible payload by 100 ms"
            );
        }
    }
    Ok(())
}

fn explore(
    r: &Replay,
    t: &Tape,
    verifier: &Baseline,
    now: impl Fn() -> u64,
    ready: &mut Vec<Ready>,
    failures: &mut Vec<u64>,
    policies: &[Policy],
) -> Result<()> {
    let mut last = None;
    while now() < LIMIT {
        let elapsed = now();
        let active = t.active(elapsed);
        if last.as_ref() == Some(&active) {
            let next = t
                .orders
                .iter()
                .find(|o| o.time > t.start.saturating_add(elapsed / 1000))
                .map(|o| (o.time - t.start).saturating_mul(1000));
            let Some(next) = next.filter(|&x| x <= LIMIT) else {
                break;
            };
            std::thread::sleep(Duration::from_micros(next.saturating_sub(now())));
            continue;
        }
        // Pick from the visible prefix only. On a large tape, expensive
        // component probing competes with the first full greedy block.
        let selected = match policies {
            [Policy::Conflict] if active.len() > 16 => &[Policy::Tip, Policy::Arrival][..],
            [Policy::First, ..] if active.len() > 16 => &[Policy::First][..],
            _ => policies,
        };
        for policy in selected {
            if now() >= LIMIT {
                break;
            }
            let limit = r.block.header.gas_limit;
            let (plan, expected) = match policy {
                Policy::First => (greedy(r, t, &active, limit, true, true)?, None),
                Policy::Tip => (plan(r, t, &active, limit, true)?, None),
                Policy::Arrival => (plan(r, t, &active, limit, false)?, None),
                Policy::Longer => (tip_longer(r, t, &active)?, None),
                Policy::Conflict => {
                    let result = conflicts::optimize(r, t, &active, || now() >= LIMIT)?;
                    (result.plan, Some(result.score))
                }
            };
            if plan.indices.is_empty()
                || ready.iter().any(|x| x.plan.revisions == plan.revisions)
                || now() >= LIMIT
            {
                continue;
            }
            let candidate = payload::build(r, verifier, &plan.indices).and_then(|payload| {
                check(t, &plan, &payload, expected)?;
                Ok((payload.balance, payload.engine_request()?))
            });
            match candidate {
                Ok((score, bytes)) => {
                    ready.push(Ready {
                        us: now(),
                        score,
                        plan,
                        bytes,
                    });
                }
                Err(e) => {
                    failures.push(now());
                    eprintln!("discarded unverified candidate: {e}");
                }
            }
        }
        last = Some(active);
    }
    Ok(())
}

// Match each returned atomic order to an entire active revision, then score it
// on a fresh parent. The upstream adapter's mock root never enters a payload.
pub(super) fn score(r: &Replay, t: &Tape) -> Result<()> {
    #[derive(Deserialize)]
    struct Selection {
        orders: Vec<Vec<H256>>,
        gross: String,
    }
    let proposed: Selection = serde_json::from_reader(std::io::stdin())?;
    let mut active = HashMap::new();
    for id in t.active(0) {
        let hashes: Vec<_> = t.orders[id]
            .indices
            .iter()
            .map(|&i| r.block.body.transactions[i].hash(&NativeCrypto))
            .collect();
        ensure!(
            active.insert(hashes, id).is_none(),
            "ambiguous repeated order"
        );
    }
    let mut plan = Plan::default();
    for hashes in proposed.orders {
        let id = active
            .remove(&hashes)
            .context("unknown, repeated or partial order")?;
        plan.revisions.push(id);
        plan.indices.extend(&t.orders[id].indices);
    }
    let candidate = payload::build(r, &Baseline::prepared(r)?, &plan.indices)?;
    check(t, &plan, &candidate, None)?;
    let gross = candidate
        .balance
        .checked_sub(opening(r)?)
        .context("negative result")?;
    ensure!(
        gross.to_string() == proposed.gross,
        "gross disagreement (reported {}, replayed {gross})",
        proposed.gross
    );
    println!(
        "{}",
        serde_json::json!({"indices":plan.indices,"gross":gross.to_string()})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tape() -> Tape {
        let order = |id: &str, time, indices| Order {
            id: id.into(),
            time,
            indices,
            allow_reverts: true,
        };
        Tape {
            start: 100,
            orders: vec![
                order("a", 98, vec![0]),
                order("a", 108, vec![1]),
                order("a", 110, vec![]),
                order("a", 112, vec![0]),
            ],
        }
    }

    #[test]
    fn deadlines_and_revocations_cannot_resurrect_a_candidate() {
        let t = tape();
        let candidate = |us, score, revisions| Ready {
            us,
            plan: Plan {
                indices: vec![],
                revisions,
            },
            score: U256::from(score as u64),
            bytes: vec![],
        };
        let rows = [
            candidate(1000, 0, vec![]),
            candidate(2000, 9, vec![0]),
            candidate(9000, 10, vec![1]),
        ];
        for (us, at) in [
            (999, None),
            (1000, Some(1000)),
            (7999, Some(2000)),
            (8000, Some(1000)),
            (9000, Some(9000)),
            (10000, Some(1000)),
            (13000, Some(1000)),
        ] {
            assert_eq!(best(&rows, &t.active(us), us).map(|r| r.us), at);
        }
    }

    #[test]
    fn atomic_failure_releases_sender_for_another_order() -> Result<()> {
        let r = load(25087668, true)?;
        let mut t = tape();
        // Repeating a signed transaction consumes the wrong nonce on the second
        // attempt. The parser would reject this duplicate before execution.
        t.orders[0].indices = vec![0, 0];
        let p = plan(&r, &t, &[0, 3], r.block.header.gas_limit, false)?;
        assert_eq!(p.revisions, vec![3]);
        assert_eq!(p.indices, vec![0]);
        assert!(plan(&r, &t, &[3], 20000, true)?.indices.is_empty());
        Ok(())
    }

    #[test]
    fn early_candidate_preserves_the_entire_bundle() -> Result<()> {
        let r = load(25087668, true)?;
        let mut t = tape();
        t.orders[0].indices = vec![0, 1, 2];
        let limit = r.block.header.gas_limit;
        let seed = greedy(&r, &t, &[0], limit, true, true)?;
        assert_eq!(seed.indices, [0, 1, 2]);
        assert_eq!(seed.revisions, [0]);
        // Enough gas for the first transfer alone cannot admit a partial order.
        assert!(
            greedy(&r, &t, &[0], 100_000, true, true)?
                .indices
                .is_empty()
        );
        t.orders[0].indices = vec![3];
        assert!(greedy(&r, &t, &[0], limit, true, true)?.indices.is_empty());
        Ok(())
    }

    #[test]
    fn invalid_traces_fail_closed() -> Result<()> {
        let r = load(25087668, true)?;
        let tx = r.block.body.transactions[0].hash(&NativeCrypto);
        let event = |at_ms, txs| Event {
            id: "a".into(),
            at_ms,
            txs,
            allow_reverts: false,
        };
        let trace = |events| Trace {
            block: 25087668,
            parent: r.block.header.parent_hash,
            start_ms: 100,
            events,
        };
        assert!(Tape::parse(&r, trace(vec![event(10, vec![H256::zero()])])).is_err());
        assert!(Tape::parse(&r, trace(vec![event(10, vec![tx, tx])])).is_err());
        assert!(Tape::parse(&r, trace(vec![event(10, vec![tx]), event(9, vec![])])).is_err());
        let mut wrong = trace(vec![]);
        wrong.parent = H256::zero();
        assert!(Tape::parse(&r, wrong).is_err());
        Ok(())
    }
}
