//! Runs real blocks again with their transaction list changed: some left out, some put in between, some with other
//! calldata. Everything after the change runs again on the state it now finds, so contracts that decide at execution time
//! decide anew.
//!
//! ```text
//! cargo run --release -p ethrex --example block_variants -- <datadir of the network> <blocks.rlp> <plan.jsonl> <out.jsonl>
//! ```
//!
//! **It writes to the datadir. Give it a copy.** The file has to have the blocks after the head.
//!
//! A line of the plan is `{"block": n, "name": "...", "ops": [...]}`, with operations on the positions of the real block:
//! `{"drop": i}`, `{"data": i, "input": "0x.."}`, or `{"before": i, "from": "0x..", "to": "0x..", "input": "0x..", "gas": n}`.
//! What is put in needs no signature, pays nothing and does not check its nonce. Nor do later transactions of the same sender.
//!
//! Each block first runs unchanged and is compared with the receipts of its import. For a variant, only transactions that
//! end differently from the unchanged run are written.

use ethrex::{
    initializers::{init_blockchain, init_store, regenerate_head_state},
    utils::read_chain_file,
};
use ethrex_blockchain::{
    BlockchainOptions, fork_choice::apply_fork_choice_with_deep_reorg, vm::StoreVmDatabase,
};
use ethrex_common::{
    Address, H256, U256,
    types::{Block, BlockHeader, EIP1559Transaction, Log, Transaction, TxKind},
};
use ethrex_config::networks::{Network, PublicNetwork};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::Store;
use ethrex_vm::{Evm, SimTxConfig};
use eyre::{OptionExt, WrapErr, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    io::{BufWriter, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};

/// What became of a transaction. `Err` holds why it could not run at all.
type Outcome = Result<(bool, u64, Vec<Log>), String>;

enum Step<'a> {
    Real(usize, &'a Transaction, Address),
    Changed(usize, Transaction, Address),
    New(Transaction, Address),
}

fn hex_bytes(value: &Value) -> eyre::Result<Vec<u8>> {
    let text = value.as_str().ok_or_eyre("hex text expected")?;
    Ok(hex::decode(text.trim_start_matches("0x"))?)
}

fn address(value: &Value) -> eyre::Result<Address> {
    let bytes = hex_bytes(value)?;
    ensure!(bytes.len() == 20, "an address has 20 bytes");
    Ok(Address::from_slice(&bytes))
}

fn call(to: Address, input: Vec<u8>, gas: u64, nonce: u64, chain_id: u64) -> Transaction {
    Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::zero(),
        max_fee_per_gas: U256::zero(),
        gas_limit: gas,
        to: TxKind::Call(to),
        value: U256::zero(),
        data: input.into(),
        ..Default::default()
    })
}

fn steps<'a>(
    real: &'a [(Transaction, Address)],
    ops: &[Value],
    chain_id: u64,
) -> eyre::Result<Vec<Step<'a>>> {
    let mut dropped = HashSet::new();
    let mut data = BTreeMap::new();
    let mut before: BTreeMap<usize, Vec<(Transaction, Address)>> = BTreeMap::new();
    let place = |value: &Value| -> eyre::Result<usize> {
        let i = usize::try_from(value.as_u64().ok_or_eyre("a position is a number")?)?;
        ensure!(i < real.len(), "position {i} of {}", real.len());
        Ok(i)
    };
    for op in ops {
        if let Some(i) = op.get("drop") {
            dropped.insert(place(i)?);
        } else if let Some(i) = op.get("data") {
            data.insert(place(i)?, hex_bytes(&op["input"])?);
        } else if let Some(i) = op.get("before") {
            let gas = op["gas"].as_u64().unwrap_or(1_000_000);
            let tx = call(address(&op["to"])?, hex_bytes(&op["input"])?, gas, 0, chain_id);
            before.entry(place(i)?).or_default().push((tx, address(&op["from"])?));
        } else {
            bail!("unknown operation {op}");
        }
    }
    let mut out = Vec::new();
    for (i, (tx, sender)) in real.iter().enumerate() {
        for (tx, from) in before.remove(&i).unwrap_or_default() {
            out.push(Step::New(tx, from));
        }
        if dropped.contains(&i) {
            continue;
        }
        if let Some(input) = data.remove(&i) {
            let TxKind::Call(to) = tx.to() else {
                bail!("transaction {i} creates a contract");
            };
            let tx = call(to, input, tx.gas_limit(), tx.nonce(), chain_id);
            out.push(Step::Changed(i, tx, *sender));
        } else {
            out.push(Step::Real(i, tx, *sender));
        }
    }
    Ok(out)
}

/// Runs a list of transactions as the block of `header` on the state of `parent`. Nothing is written.
fn run(
    store: &Store,
    parent: &BlockHeader,
    header: &BlockHeader,
    steps: &[Step],
) -> eyre::Result<(BTreeMap<usize, Outcome>, Vec<Outcome>)> {
    let db = StoreVmDatabase::new_with_state_view(store.clone(), parent.clone())?;
    let mut evm = Evm::new_for_l1(db, Arc::new(NativeCrypto));
    evm.apply_system_calls(header)?;
    let loose = SimTxConfig {
        validate: false,
        trace_transfers: false,
    };
    // Senders whose nonce no longer fits, because a transaction of theirs was put in or left out.
    let mut off: HashSet<Address> = steps
        .iter()
        .filter_map(|step| match step {
            Step::New(_, from) | Step::Changed(_, _, from) => Some(*from),
            Step::Real(..) => None,
        })
        .collect();
    let mut gas = 0;
    let (mut old, mut new) = (BTreeMap::new(), Vec::new());
    let mut last: BTreeMap<Address, u64> = BTreeMap::new();
    for step in steps {
        let (tx, sender) = match step {
            Step::Real(_, tx, sender) => (*tx, *sender),
            Step::Changed(_, tx, sender) | Step::New(tx, sender) => (tx, *sender),
        };
        if let Step::Real(..) = step
            && !off.contains(&sender)
            && evm.get_account_nonce(sender)? < tx.nonce()
        {
            off.insert(sender);
        }
        last.insert(sender, tx.nonce());
        let outcome = if off.contains(&sender) {
            evm.execute_tx_simulate(tx, header, &mut gas, sender, &loose)
                .map(|report| (report.is_success(), report.gas_spent, report.logs))
                .map_err(|e| format!("{e:?}"))
        } else {
            evm.execute_tx(tx, header, &mut gas, sender)
                .map(|(_, report)| (report.is_success(), report.gas_spent, report.logs))
                .map_err(|e| format!("{e:?}"))
        };
        match step {
            Step::Real(i, ..) | Step::Changed(i, ..) => {
                old.insert(*i, outcome);
            }
            Step::New(..) => new.push(outcome),
        }
    }
    Ok((old, new))
}

fn show(outcome: &Outcome) -> Value {
    match outcome {
        Err(why) => json!({ "error": why }),
        Ok((ok, gas, logs)) => {
            let logs: Vec<Value> = logs
                .iter()
                .map(|log| {
                    json!([
                        format!("{:#x}", log.address),
                        log.topics.iter().map(|t| format!("{t:#x}")).collect::<Vec<_>>(),
                        hex::encode(&log.data)
                    ])
                })
                .collect();
            json!({ "ok": ok, "gas": gas, "logs": logs })
        }
    }
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [datadir, blocks, plan, out] = &args[..] else {
        bail!("give a datadir, a file of blocks, a plan and where to write");
    };
    ensure!(
        !std::fs::metadata(datadir)?.permissions().readonly(),
        "{datadir} is read-only: give a copy"
    );
    tracing_subscriber::fmt()
        .with_env_filter("warn")
        .with_writer(std::io::stderr)
        .init();
    let mut plans: BTreeMap<u64, Vec<(String, Vec<Value>)>> = BTreeMap::new();
    for line in std::fs::read_to_string(plan)?.lines() {
        let line: Value = serde_json::from_str(line)?;
        let block = line["block"].as_u64().ok_or_eyre("no block")?;
        let name = line["name"].as_str().ok_or_eyre("no name")?.to_owned();
        let ops = line["ops"].as_array().ok_or_eyre("no ops")?.clone();
        plans.entry(block).or_default().push((name, ops));
    }
    let blocks = read_chain_file(Path::new(blocks)).map_err(|e| eyre::eyre!("{e:#}"))?;
    let genesis = Network::PublicNetwork(PublicNetwork::Mainnet).get_genesis()?;
    let chain_id = genesis.config.chain_id;
    let store = init_store(Path::new(datadir), genesis).await?;
    let node = init_blockchain(store.clone(), BlockchainOptions::default());
    regenerate_head_state(&store, &node).await?;
    node.set_synced();
    let (_, head) = store.canonical_head_snapshot();
    ensure!(
        blocks.iter().any(|block| block.header.parent_hash == head.hash()),
        "no block follows the head, {}",
        head.number
    );
    let mut to = BufWriter::new(std::fs::File::create(out)?);
    for block in blocks.into_iter().filter(|b| b.header.number > head.number) {
        let Block { header, body } = &block;
        let parent = store
            .get_block_header_by_hash(header.parent_hash)?
            .ok_or_eyre("no parent")?;
        let real = body
            .transactions
            .iter()
            .map(|tx| Ok((tx.clone(), tx.sender(&NativeCrypto)?)))
            .collect::<eyre::Result<Vec<_>>>()?;
        let started = Instant::now();
        let (base, _) = run(&store, &parent, header, &steps(&real, &[], chain_id)?)?;
        let took = started.elapsed();
        let mut lines = Vec::new();
        for (name, ops) in plans.remove(&header.number).unwrap_or_default() {
            let started = Instant::now();
            let changed = steps(&real, &ops, chain_id).wrap_err_with(|| name.clone())?;
            let (old, new) = run(&store, &parent, header, &changed)?;
            let differ: BTreeMap<String, Value> = base
                .iter()
                .filter(|(i, before)| old.get(i).is_some_and(|after| after != *before))
                .map(|(i, before)| (i.to_string(), json!([show(before), show(&old[i])])))
                .collect();
            lines.push(json!({
                "block": header.number, "name": name, "new": new.iter().map(show).collect::<Vec<_>>(),
                "differ": differ, "us": started.elapsed().as_micros() as u64,
            }));
        }
        let (number, hash) = (header.number, block.hash());
        let importing = Arc::clone(&node);
        tokio::task::spawn_blocking(move || importing.add_block_pipeline(block, None)).await??;
        apply_fork_choice_with_deep_reorg(&node, hash, H256::zero(), H256::zero()).await?;
        let receipts = store.get_receipts_for_block_sync(&hash)?;
        ensure!(receipts.len() == base.len(), "{number}: receipts are missing");
        let mut spent = 0;
        let wrong: Vec<usize> = receipts
            .iter()
            .enumerate()
            .filter(|(i, receipt)| {
                let gas = receipt.cumulative_gas_used - std::mem::replace(&mut spent, receipt.cumulative_gas_used);
                !matches!(&base[i], Ok((ok, g, logs)) if (*ok, *g, logs) == (receipt.succeeded, gas, &receipt.logs))
            })
            .map(|(i, _)| i)
            .collect();
        writeln!(
            to,
            "{}",
            json!({ "block": number, "name": "", "txs": base.len(), "wrong": wrong, "us": took.as_micros() as u64 })
        )?;
        for line in lines {
            writeln!(to, "{line}")?;
        }
    }
    to.flush()?;
    ensure!(plans.is_empty(), "blocks of the plan not in the file: {:?}", plans.keys());
    store.shutdown().await?;
    Ok(())
}
