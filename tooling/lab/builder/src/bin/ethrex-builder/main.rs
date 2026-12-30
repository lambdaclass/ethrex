//! Mainnet fixture replay and matched warm checkpoint experiment.
#![forbid(unsafe_code)]
mod branch;
mod cache_scale;
#[cfg(feature = "branches")]
mod candidates;
mod flashbots;
#[cfg(feature = "branches")]
mod full;
mod index;
mod interactions;
mod landed;
mod orders;
mod parent;
mod payload;
mod prepared;
use anyhow::{Context, Result, ensure};
use ethrex_common::{
    Address,
    types::{
        Block, ChainConfig, Receipt,
        block_execution_witness::{
            ExecutionWitness, GuestProgramState, RpcExecutionWitness, decode_witness_headers,
        },
        validate_block_body,
    },
    validate_block_pre_execution, validate_gas_used, validate_receipts_root_and_logs_bloom,
    validate_requests_hash,
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{Environment, vm::VmScratch};
use ethrex_vm::{Evm, GuestProgramStateWrapper};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc};

#[derive(Deserialize)]
struct Fixture {
    blocks: Vec<Block>,
    witness: RpcExecutionWitness,
}

struct Replay {
    block: Block,
    db: parent::Parent,
    receipts: Vec<Receipt>,
    senders: Vec<Address>,
    environments: Vec<Environment>,
    config: ChainConfig,
    base: parent::Authenticated,
}

fn witness_db(w: ExecutionWitness, b: &Block) -> Result<GuestProgramStateWrapper> {
    let state = GuestProgramState::from_witness(w, &NativeCrypto)?;
    let db = GuestProgramStateWrapper::new(state, Arc::new(NativeCrypto));
    db.initialize_block_header_hashes(std::slice::from_ref(b))?;
    ensure!(
        db.get_first_invalid_block_hash()?.is_none(),
        "bad ancestor hash"
    );
    let parent = db.get_block_parent_header(b.header.number)?;
    ensure!(
        parent.hash() == b.header.parent_hash && db.state_trie_root()? == parent.state_root,
        "bad parent"
    );
    Ok(db)
}

fn load(number: u64, cached: bool) -> Result<Replay> {
    let file = format!("{number}.json.gz");
    let checks = include_str!("../../../fixtures/SHA256SUMS");
    let expected = checks
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find(|(_, name)| *name == file)
        .context("unknown fixture")?
        .0;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    #[cfg(feature = "branches")]
    let root = root
        .parent()
        .context("integration manifest outside repository")?;
    let bytes = std::fs::read(root.join("fixtures").join(file))
        .context("run sh fixtures/fetch.sh first")?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == expected,
        "fixture hash mismatch"
    );
    let Fixture { blocks, witness } =
        serde_json::from_reader(flate2::read::GzDecoder::new(&bytes[..]))?;
    let [block]: [Block; 1] = blocks
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected one block"))?;
    ensure!(block.header.number == number);
    let config: ChainConfig =
        serde_json::from_str(include_str!("../../../fixtures/mainnet-config.json"))?;
    let headers = decode_witness_headers(&witness.headers)?;
    let w = witness.into_execution_witness(config, number, &headers, &NativeCrypto)?;
    let mut canonical = witness_db(w.clone(), &block)?;
    validate_block_body(&block.header, &block.body, &NativeCrypto)?;
    validate_block_pre_execution(
        &block,
        &canonical.get_block_parent_header(number)?,
        &config,
        2,
    )?;
    let mut evm = Evm::new_for_l1(canonical.clone(), Arc::new(NativeCrypto));
    let (result, _) = evm.execute_block(&block)?;
    validate_gas_used(result.block_gas_used, &block.header)?;
    validate_receipts_root_and_logs_bloom(&block.header, &result.receipts, &NativeCrypto)?;
    validate_requests_hash(&block.header, &config, &result.requests)?;
    canonical.apply_account_updates(&evm.get_state_transitions()?)?;
    ensure!(
        canonical.state_trie_root()? == block.header.state_root,
        "post-state mismatch"
    );
    // Start a fresh parent and apply pre-block system operations exactly once.
    // Neither engine sees the canonical post-state.
    let base = parent::Authenticated::new(w, &block)?;
    let mut db = base.fork(&block)?;
    // REVM sometimes requests code missing from a minimal LEVM witness.
    // Supplement only the content-addressed bytecode table after validation.
    for line in include_str!("../../../fixtures/code-preimages.txt").lines() {
        let mut fields = line.split_ascii_whitespace();
        let block_id = fields.next().context("missing block")?.parse::<u64>()?;
        if block_id != number {
            continue;
        }
        let hash = fields.next().context("missing code hash")?;
        let data = alloy_primitives::hex::decode(fields.next().context("missing bytecode")?)?;
        ensure!(fields.next().is_none());
        let code = ethrex_common::types::Code::from_bytecode(data.into(), &NativeCrypto);
        ensure!(
            alloy_primitives::hex::encode(code.hash.0) == hash,
            "bytecode hash mismatch"
        );
        db.write_lock()?.codes_hashed.insert(code.hash, code);
    }
    let mut start = Evm::new_for_l1(db.clone(), Arc::new(NativeCrypto));
    start.apply_system_calls(&block.header)?;
    db.apply_account_updates(&start.get_state_transitions()?)?;
    let senders = block
        .body
        .transactions
        .iter()
        .map(|t| t.sender(&NativeCrypto))
        .collect::<Result<Vec<_>, _>>()?;
    eprintln!(
        "verified {number} {:?}, {} transactions, {} gas",
        block.hash(),
        senders.len(),
        result.block_gas_used
    );
    let environments = prepared::environments(&block, &config, &senders)?;
    Ok(Replay {
        base,
        environments,
        block,
        db: parent::Parent::new(db, cached),
        receipts: result.receipts,
        senders,
        config,
    })
}

impl Replay {
    fn check(
        &self,
        i: usize,
        gas: u64,
        success: bool,
        logs: &[ethrex_common::types::Log],
    ) -> Result<()> {
        let receipt = &self.receipts[i];
        let prev = if i == 0 {
            0
        } else {
            self.receipts[i - 1].cumulative_gas_used
        };
        ensure!(
            gas + prev == receipt.cumulative_gas_used
                && success == receipt.succeeded
                && logs == receipt.logs,
            "receipt mismatch at tx {i} (gas {gas} vs {})",
            receipt.cumulative_gas_used - prev
        );
        Ok(())
    }
}

const BLOCKS: [u64; 5] = [25087668, 25087647, 25087308, 25087554, 25087407];

use std::{hint::black_box, time::Instant};

fn percentile(samples: &mut [u128], pct: usize) -> u128 {
    samples.sort_unstable();
    samples[(samples.len() * pct).div_ceil(100) - 1]
}

fn measure(r: &Replay, prefix: usize, rounds: usize) -> Result<()> {
    let mut scratch = VmScratch::new();
    let head = Arc::new(branch::Prefix::new(r, prefix)?);
    let cache = flashbots::Baseline::new(r, prefix)?;
    let mut index = index::Index::new();
    index.insert(&cache.ids[..prefix], head.clone());
    let remaining = r.senders.len() - prefix;
    let mut lengths = vec![1, 4.min(remaining), 8.min(remaining), remaining];
    lengths.dedup();
    for suffix in lengths {
        let end = prefix + suffix;
        // The persistent handles are scoped to one parent, environment and
        // exact ordering. Verify all outcomes before turning off receipt checks.
        let expected = head.suffix(r, end, true, &mut scratch)?;
        ensure!(
            cache.suffix(r, end, true)? == expected,
            "suffix gas or beneficiary mismatch"
        );
        let mut samples: [Vec<u128>; 3] = std::array::from_fn(|_| Vec::with_capacity(rounds));
        let mut lookup: [Vec<u128>; 2] = std::array::from_fn(|_| Vec::with_capacity(rounds));
        const ORDER: [[usize; 3]; 6] = [
            [0, 1, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
            [0, 2, 1],
            [1, 0, 2],
        ];
        for round in 0..rounds {
            for arm in ORDER[round % 6] {
                let start = Instant::now();
                let observed = match arm {
                    0 => {
                        let (n, found) =
                            index.get(&cache.ids[..end]).context("missing checkpoint")?;
                        ensure!(n == found.len);
                        found.suffix(r, end, false, &mut scratch)?
                    }
                    1 => {
                        ensure!(cache.lookup(end)? == head.len);
                        head.suffix(r, end, false, &mut scratch)?
                    }
                    _ => cache.suffix(r, end, false)?,
                };
                let elapsed = start.elapsed().as_nanos();
                ensure!(black_box(observed) == expected, "timed result changed");
                samples[arm].push(elapsed);
            }
            for which in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                let n = if which == 0 {
                    let (n, found) = index
                        .get(black_box(&cache.ids[..end]))
                        .context("no match")?;
                    drop(black_box(found));
                    n
                } else {
                    cache.lookup(black_box(end))?
                };
                lookup[which].push(start.elapsed().as_nanos());
                ensure!(n == prefix);
            }
        }
        let p50 = samples.each_mut().map(|s| percentile(s, 50));
        let p95 = samples.each_mut().map(|s| percentile(s, 95));
        println!(
            "{},{prefix},{suffix},{rounds},{},{},{},{},{},{},{},{},{}",
            r.block.header.number,
            expected.0,
            percentile(&mut lookup[0], 50),
            percentile(&mut lookup[1], 50),
            p50[0],
            p50[1],
            p50[2],
            p95[0],
            p95[1],
            p95[2]
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("landed") {
        return landed::run(std::env::args().nth(2).context("expected file")?);
    }
    if std::env::args().nth(1).as_deref() == Some("interactions") {
        return interactions::run(std::env::args().nth(2).context("expected block")?.parse()?);
    }
    #[cfg(feature = "branches")]
    if std::env::args().nth(1).as_deref() == Some("full") {
        return full::run(std::env::args().skip(2));
    }
    if std::env::args().nth(1).as_deref() == Some("orders") {
        return orders::run(std::env::args().skip(2));
    }
    if std::env::args().nth(1).as_deref() == Some("payload") {
        return payload::run(std::env::args().skip(2));
    }
    #[cfg(feature = "branches")]
    if std::env::args().nth(1).as_deref() == Some("candidates") {
        return candidates::run(std::env::args().skip(2));
    }
    if std::env::args().skip(1).eq(["cache-scale"]) {
        return cache_scale::run(&load(25087407, true)?, 100);
    }
    let mut args = std::env::args().skip(1).peekable();
    let cached = args.next_if(|a| a == "--uncached-parent").is_none();
    let args = args
        .map(|a| a.parse::<u64>())
        .collect::<Result<Vec<_>, _>>()?;
    let rounds = args.first().copied().unwrap_or(24);
    ensure!(
        (6..=600).contains(&rounds) && rounds % 6 == 0,
        "rounds must be a multiple of 6 within 6..600"
    );
    let blocks = if args.len() > 1 {
        &args[1..]
    } else {
        &BLOCKS[..]
    };
    println!(
        "block,prefix,suffix,rounds,suffix_gas,index_ns,rb_cache_ns,index_levm_ns,rb_cache_levm_ns,rb_cache_revm_ns,index_levm_p95_ns,rb_cache_levm_p95_ns,rb_cache_revm_p95_ns"
    );
    for &n in blocks {
        let r = load(n, cached).with_context(|| format!("block {n}"))?;
        let len = r.senders.len();
        measure(&r, len / 2, rounds as usize)?;
        if len > 16 {
            measure(&r, len - 8, rounds as usize)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_bundled_mainnet_block() -> Result<()> {
        let mut scratch = VmScratch::new();
        let mut outcomes = Vec::new();
        for cached in [true, false] {
            let replay = load(25087668, cached)?;
            ensure!(replay.senders.len() == 4 && replay.block.header.gas_used == 535994);
            let head = branch::Prefix::new(&replay, 2)?;
            let baseline = flashbots::Baseline::new(&replay, 2)?;
            for end in [4, 3, 4, 3] {
                let result = head.suffix(&replay, end, true, &mut scratch)?;
                ensure!(result == baseline.suffix(&replay, end, true)?);
                outcomes.push(result);
            }
        }
        for pair in outcomes.as_chunks::<2>().0 {
            assert_eq!(pair, &outcomes[..2]);
        }
        Ok(())
    }

    #[test]
    fn nearest_rank() {
        let mut data = [5, 1, 4, 2, 3, 6];
        assert_eq!(percentile(&mut data, 50), 3);
        assert_eq!(percentile(&mut data, 95), 6);
    }
}
