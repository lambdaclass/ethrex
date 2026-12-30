//! Signed transaction continuations on a bounded, witness-derived projection.
//! All arms must match uninterrupted LEVM and an independent Ethrex trie.
mod projection;
use super::{
    Replay,
    branch::{self, Prefix},
    load, percentile,
};
use alloy_primitives::U256;
use anyhow::{Context, Result, ensure};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    db::{Database, gen_db::GeneralizedDatabase},
    vm::VmScratch,
};
use ethrex_vm::Evm;
use ethrexdb::{
    At, BranchLimits, EthrexAccountUpdate, H256, StateBranch,
    build_flat_block_update_from_account_updates,
};
pub(super) use projection::Projection;
use projection::Reader;
pub(super) use projection::convert;
use std::{hint::black_box, sync::Arc, time::Instant};

#[derive(Clone, Copy, Debug)]
enum Arm {
    // Memory execution checkpoint, apply all state edits per candidate.
    Merged,
    // Memory execution checkpoint, reuse the prefix Merkle overlay.
    Hybrid,
    // Read suffix accounts and storage from the private database prefix.
    Native,
    // Keep only the highest gross beneficiary balance, finalize it once.
    Deferred,
}

#[derive(Debug, PartialEq)]
struct Outcome {
    gas: u64,
    beneficiary: U256,
    root: Option<H256>,
}

// Break ties in arrival order. Beneficiary balance is a fixture score only.
fn winner(rows: &[Outcome]) -> usize {
    rows.iter()
        .enumerate()
        .max_by_key(|(i, row)| (row.beneficiary, std::cmp::Reverse(*i)))
        .expect("a batch always has candidates")
        .0
}

enum Checkpoint {
    Memory(Prefix),
    Native(Arc<dyn Database>),
}

impl Checkpoint {
    fn child(&self) -> GeneralizedDatabase {
        match self {
            Self::Memory(prefix) => prefix.tracked_child(),
            Self::Native(store) => GeneralizedDatabase::new(store.clone()),
        }
    }
}

struct Batch<'a> {
    replay: &'a Replay,
    prefix: usize,
    tails: Vec<Vec<usize>>,
    known: Arc<Projection>,
    base: StateBranch,
}

fn apply(
    branch: &StateBranch,
    number: u64,
    tag: usize,
    changes: &[EthrexAccountUpdate],
) -> Result<StateBranch> {
    let label = ethrexdb::keccak256(&(tag as u64).to_be_bytes());
    let update =
        build_flat_block_update_from_account_updates(branch.block(), number, label, changes);
    Ok(branch.apply(&update)?)
}

impl Batch<'_> {
    fn evaluate(&self, arm: Arm, check: bool) -> Result<Vec<Outcome>> {
        let r = self.replay;
        let number = r.block.header.number;
        let mut scratch = VmScratch::new();
        let mut db = Evm::new_for_l1(r.db.clone(), Arc::new(NativeCrypto)).db;
        let (prefix_gas, _) = branch::execute(r, &mut db, 0..self.prefix, check, &mut scratch)?;
        let updates = db.get_state_transitions_tx()?;
        let mut edits = convert(&updates);
        let split = edits.len();
        let shared = matches!(arm, Arm::Hybrid | Arm::Native) && self.prefix > 0;
        let parent = if shared {
            apply(&self.base, number, 0, &edits)?
        } else {
            self.base.fork()
        };
        let checkpoint = if matches!(arm, Arm::Native) {
            drop(db);
            let reader = Reader {
                branch: parent.fork(),
                base: r.db.clone(),
                known: self.known.clone(),
                new_codes: updates
                    .iter()
                    .filter_map(|u| u.code.as_ref().map(|c| (c.hash, c.clone())))
                    .collect(),
            };
            let store = Evm::new_for_l1(reader, Arc::new(NativeCrypto)).db.store;
            Checkpoint::Native(store)
        } else {
            Checkpoint::Memory(Prefix::from_executed(r, self.prefix, db)?)
        };
        let mut outcomes = Vec::with_capacity(self.tails.len());
        let mut best: Option<(usize, U256, GeneralizedDatabase)> = None;
        for (i, tail) in self.tails.iter().enumerate() {
            let mut child = checkpoint.child();

            let (gas, beneficiary) =
                branch::execute(r, &mut child, tail.iter().copied(), check, &mut scratch)?;
            let root = if matches!(arm, Arm::Deferred) {
                if best
                    .as_ref()
                    .is_none_or(|(_, score, _)| beneficiary > *score)
                {
                    best = Some((i, beneficiary, child));
                }
                None
            } else {
                let delta = convert(&child.get_state_transitions()?);
                let state = if shared {
                    apply(&parent, number, i + 1, &delta)?
                } else {
                    edits.truncate(split);
                    edits.extend(delta);
                    apply(&parent, number, i + 1, &edits)?
                };
                Some(state.state_root())
            };
            outcomes.push(Outcome {
                gas: prefix_gas + gas,
                beneficiary,
                root,
            });
        }
        if let Some((i, _, mut best)) = best {
            edits.extend(convert(&best.get_state_transitions()?));
            outcomes[i].root = Some(apply(&parent, number, i + 1, &edits)?.state_root());
        }
        Ok(outcomes)
    }
}

fn candidates(r: &Replay, prefix: usize) -> Vec<Vec<usize>> {
    let n = r.senders.len();
    let mut tails: Vec<Vec<usize>> = (prefix + 1..=n)
        .map(|end| (prefix..end).collect())
        .collect();
    // Only swap adjacent 21k transfers from distinct senders. Recheck all
    // outcomes on the original witness before accepting the order.
    let simple = |i: usize| {
        let prev = i
            .checked_sub(1)
            .map_or(0, |p| r.receipts[p].cumulative_gas_used);
        r.receipts[i].succeeded && r.receipts[i].cumulative_gas_used - prev == 21000
    };
    if let Some(i) =
        (prefix..n - 1).find(|&i| simple(i) && simple(i + 1) && r.senders[i] != r.senders[i + 1])
    {
        let mut alternate: Vec<_> = (prefix..n).collect();
        alternate.swap(i - prefix, i - prefix + 1);
        tails.push(alternate);
    }
    tails
}

fn bench(r: &Replay, prefix: usize, rounds: usize) -> Result<()> {
    let n = r.senders.len();
    ensure!(prefix < n);
    let tails = candidates(r, prefix);
    // Independently execute each whole candidate to discover witness reads,
    // then rebuild the projected state with Ethrex's unrelated trie code.
    let mut oracle = Vec::new();
    for tail in &tails {
        let mut db = Evm::new_for_l1(r.db.clone(), Arc::new(NativeCrypto)).db;
        let (gas, balance) = branch::execute(
            r,
            &mut db,
            (0..prefix).chain(tail.iter().copied()),
            true,
            &mut VmScratch::new(),
        )?;
        oracle.push((gas, balance, db.get_state_transitions()?));
    }
    let known = Arc::new(r.db.captured_reads()?);
    let reference: Vec<_> = oracle
        .into_iter()
        .map(|(gas, beneficiary, updates)| Outcome {
            gas,
            beneficiary,
            root: Some(H256(known.root(&updates).0)),
        })
        .collect();
    let database = known.open(r.block.header.number, r.block.header.parent_hash)?;
    let original = database.head_block();
    let base = database.begin_branch(At::Head, BranchLimits::default())?;
    let batch = Batch {
        replay: r,
        prefix,
        tails,
        known,
        base,
    };
    let arms = [Arm::Merged, Arm::Hybrid, Arm::Native, Arm::Deferred];
    let mut times: [Vec<u128>; 4] = Default::default();
    let winner_index = winner(&reference);
    let validate = |arm: Arm, actual: &[Outcome]| -> Result<()> {
        ensure!(
            actual.len() == reference.len() && winner(actual) == winner_index,
            "candidate count or winning index changed"
        );
        for (i, (row, expected)) in actual.iter().zip(&reference).enumerate() {
            let root = if matches!(arm, Arm::Deferred) && i != winner_index {
                None
            } else {
                expected.root
            };
            ensure!(
                (row.gas, row.beneficiary, row.root) == (expected.gas, expected.beneficiary, root),
                "{arm:?} candidate {i}: {row:?} != {expected:?}"
            );
        }
        Ok(())
    };
    for arm in arms {
        let actual = batch
            .evaluate(arm, true)
            .with_context(|| format!("{arm:?}"))?;
        validate(arm, &actual)?;
    }
    // Every arm occupies each position once and follows each other arm once.
    let orders = [[0, 1, 3, 2], [1, 2, 0, 3], [2, 3, 1, 0], [3, 0, 2, 1]];
    for round in 0..rounds {
        for i in orders[round % orders.len()] {
            let start = Instant::now();
            let result = black_box(batch.evaluate(arms[i], false)?);
            times[i].push(start.elapsed().as_nanos());
            validate(arms[i], &result)?;
        }
    }
    ensure!(
        database.head_block() == original && database.active_overlay_count() == 0,
        "published speculative update"
    );
    let p50 = times.each_mut().map(|x| percentile(x, 50));
    let p95 = times.each_mut().map(|x| percentile(x, 95));
    println!(
        "{},{},{},{},{},{},{},{winner_index},{},{},{},{},{},{},{},{}",
        r.block.header.number,
        prefix,
        batch.tails.len(),
        batch.tails.len() - (n - prefix),
        rounds,
        batch.known.accounts.len(),
        batch.known.slots.len(),
        p50[0],
        p50[1],
        p50[2],
        p50[3],
        p95[0],
        p95[1],
        p95[2],
        p95[3]
    );
    Ok(())
}

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let rounds = args
        .next()
        .context("usage: replay candidates ROUNDS [BLOCK ...]")?
        .parse::<usize>()?;
    ensure!(
        (4..=600).contains(&rounds) && rounds.is_multiple_of(4),
        "expected a multiple of four in 4..600"
    );
    let mut blocks = args
        .map(|s| s.parse::<u64>())
        .collect::<Result<Vec<_>, _>>()?;
    if blocks.is_empty() {
        blocks.extend(super::BLOCKS);
    }
    println!(
        "block,prefix,candidates,swaps,rounds,accounts,slots,winner,merged_ns,hybrid_ns,native_ns,deferred_ns,merged_p95_ns,hybrid_p95_ns,native_p95_ns,deferred_p95_ns"
    );
    for number in blocks {
        let r = load(number, true)?;
        bench(&r, r.senders.len().saturating_sub(8), rounds)
            .with_context(|| format!("block {number}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::{Address, H256 as Key};
    use ethrex_vm::VmDatabase;

    #[test]
    fn every_policy_matches_sequential_evm_with_and_without_prefix() -> Result<()> {
        for prefix in [0, 2, 3] {
            let replay = load(25087668, true)?;
            bench(&replay, prefix, 4)?;
        }
        Ok(())
    }

    #[test]
    fn empty_projection_does_not_invent_missing_values() -> Result<()> {
        let r = load(25087668, true)?;
        let mut known = Projection::default();
        let absent = Address::from_low_u64_be(9);
        known.accounts.insert(absent, None);
        known.slots.insert((absent, Key::zero()), None);
        let db = known.open(r.block.header.number, r.block.header.parent_hash)?;
        let reader = Reader {
            base: r.db,
            known: Arc::new(known),
            branch: db.begin_branch(At::Head, Default::default())?,
            new_codes: Default::default(),
        };
        assert_eq!(reader.get_account_state(absent)?, None);
        assert_eq!(reader.get_storage_slot(absent, Key::zero())?, None);
        assert!(reader.get_account_state(Address::zero()).is_err());
        assert!(
            reader
                .get_storage_slot(absent, Key::from_low_u64_be(1))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn tied_scores_keep_earliest_candidate() {
        let row = |score: u64| Outcome {
            gas: 0,
            beneficiary: U256::from(score),
            root: None,
        };
        assert_eq!(winner(&[row(1), row(2), row(2)]), 1);
    }
}
