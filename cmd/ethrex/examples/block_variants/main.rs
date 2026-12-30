//! Runs real blocks again with their transaction list changed: some left out, some put in between, some with other
//! calldata. Everything after the change runs again on the state it now finds, so contracts that decide at execution time
//! decide anew.
//!
//! ```text
//! cargo run --release -p ethrex --example block_variants -- <datadir of the network> <blocks.rlp> <plan.jsonl> <out.jsonl>
//! ```
//!
//! **It writes to the datadir. Give it a copy.** The file has to have the blocks after the head. Instead of a database it can
//! run from one file per block, see `traced.rs`, with several blocks at once:
//!
//! ```text
//! cargo run --release -p ethrex --example block_variants -- traced <folder> <plan.jsonl> <out.jsonl>
//! ```
//!
//! A line of the plan is `{"block": n, "name": "...", "ops": [...]}`, with operations on the positions of the real block:
//! `{"drop": i}`, `{"data": i, "input": "0x.."}`, or `{"before": i, "from": "0x..", "to": "0x..", "input": "0x..", "gas": n}`.
//! `{"ask": i, "to": "0x..", "input": "0x.."}` asks a contract something just before position `i`: what it answers is written, what it
//! changes is taken back. What is put in needs no signature, pays nothing and does not check its nonce. Nor do later transactions of the same sender.
//!
//! Each block first runs unchanged and is compared with the receipts of its import. For a variant, only transactions that
//! end differently from the unchanged run are written.

mod traced;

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
use ethrex_vm::{Evm, SimTxConfig, VmDatabase};
use eyre::{OptionExt, WrapErr, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    io::{BufWriter, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

/// What became of a transaction. `Err` holds why it could not run at all.
type Outcome = Result<(bool, u64, Vec<Log>), String>;

enum Step<'a> {
    Real(usize, &'a Transaction, Address),
    Changed(usize, Transaction, Address),
    New(Transaction, Address),
    Ask(Transaction),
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
    let mut before: BTreeMap<usize, Vec<(Transaction, Option<Address>)>> = BTreeMap::new();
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
            before.entry(place(i)?).or_default().push((tx, Some(address(&op["from"])?)));
        } else if let Some(i) = op.get("ask") {
            let gas = op["gas"].as_u64().unwrap_or(1_500_000);
            let tx = call(address(&op["to"])?, hex_bytes(&op["input"])?, gas, 0, chain_id);
            before.entry(place(i)?).or_default().push((tx, None));
        } else {
            bail!("unknown operation {op}");
        }
    }
    let mut out = Vec::new();
    for (i, (tx, sender)) in real.iter().enumerate() {
        for (tx, from) in before.remove(&i).unwrap_or_default() {
            out.push(match from {
                Some(from) => Step::New(tx, from),
                None => Step::Ask(tx),
            });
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

/// Runs a list of transactions as the block of `header` on the state in `db`. Nothing is written.
fn run(
    db: impl VmDatabase + 'static,
    header: &BlockHeader,
    steps: &[Step],
) -> eyre::Result<(BTreeMap<usize, Outcome>, Vec<Value>)> {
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
            Step::Real(..) | Step::Ask(..) => None,
        })
        .collect();
    let mut gas = 0;
    let (mut old, mut new) = (BTreeMap::new(), Vec::new());
    for step in steps {
        let (tx, sender) = match step {
            Step::Real(_, tx, sender) => (*tx, *sender),
            Step::Changed(_, tx, sender) | Step::New(tx, sender) => (tx, *sender),
            Step::Ask(tx) => {
                let mut none = 0;
                // on a copy, which takes back whatever it changes
                let answer = evm.clone().execute_tx_simulate(tx, header, &mut none, Address::zero(), &loose);
                new.push(match answer {
                    Ok(report) => json!({ "ok": report.is_success(), "output": hex::encode(&report.output) }),
                    Err(e) => json!({ "error": format!("{e:?}") }),
                });
                continue;
            }
        };
        if let Step::Real(..) = step
            && !off.contains(&sender)
            && evm.get_account_nonce(sender)? < tx.nonce()
        {
            off.insert(sender);
        }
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
            Step::New(..) => new.push(show(&outcome)),
            Step::Ask(..) => {}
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

type Plans = BTreeMap<u64, Vec<(String, Vec<Value>)>>;

fn plans(path: &str) -> eyre::Result<Plans> {
    let mut plans = Plans::new();
    for line in std::fs::read_to_string(path)?.lines() {
        let line: Value = serde_json::from_str(line)?;
        let block = line["block"].as_u64().ok_or_eyre("no block")?;
        let name = line["name"].as_str().ok_or_eyre("no name")?.to_owned();
        let ops = line["ops"].as_array().ok_or_eyre("no ops")?.clone();
        plans.entry(block).or_default().push((name, ops));
    }
    Ok(plans)
}

fn senders(block: &Block) -> eyre::Result<Vec<(Transaction, Address)>> {
    let transactions = block.body.transactions.iter();
    transactions
        .map(|tx| Ok((tx.clone(), tx.sender(&NativeCrypto)?)))
        .collect()
}

fn line(
    number: u64,
    name: &str,
    base: &BTreeMap<usize, Outcome>,
    old: &BTreeMap<usize, Outcome>,
    new: &[Value],
) -> Value {
    let differ: BTreeMap<String, Value> = base
        .iter()
        .filter_map(|(i, before)| Some((i, before, old.get(i)?)))
        .filter(|(_, before, after)| before != after)
        .map(|(i, before, after)| (i.to_string(), json!([show(before), show(after)])))
        .collect();
    json!({ "block": number, "name": name, "new": new, "differ": differ })
}

/// Positions whose outcome is not that of the real receipts.
fn unlike<'a>(
    base: &BTreeMap<usize, Outcome>,
    receipts: impl Iterator<Item = (bool, u64, &'a Vec<Log>)>,
) -> Vec<usize> {
    let mut spent = 0;
    receipts
        .enumerate()
        .filter(|(i, (succeeded, total, logs))| {
            let gas = total - std::mem::replace(&mut spent, *total);
            !matches!(base.get(i), Some(Ok((ok, g, l))) if (*ok, *g, l) == (*succeeded, gas, *logs))
        })
        .map(|(i, _)| i)
        .collect()
}

fn from_files(folder: &str, plan: &str, out: &str) -> eyre::Result<()> {
    let config = Network::PublicNetwork(PublicNetwork::Mainnet).get_genesis()?.config;
    let mut plans = plans(plan)?;
    let work: Vec<_> = traced::numbers(Path::new(folder))?
        .into_iter()
        .map(|(number, path)| (path, plans.remove(&number).unwrap_or_default()))
        .collect();
    ensure!(plans.is_empty(), "no file for blocks {:?}", plans.keys());
    let to = Mutex::new(BufWriter::new(std::fs::File::create(out)?));
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()?.get();
    std::thread::scope(|scope| -> eyre::Result<()> {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> eyre::Result<()> {
                    while let Some((path, variants)) = work.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let (db, block, receipts) = traced::Traced::load(path, config)?;
                        let (header, real) = (&block.header, senders(&block)?);
                        let started = Instant::now();
                        let (base, _) = run(db.clone(), header, &steps(&real, &[], config.chain_id)?)?;
                        let took = started.elapsed();
                        let real_ones = receipts
                            .iter()
                            .map(|r| (r.succeeded, r.cumulative_gas_used, &r.logs));
                        ensure!(receipts.len() == base.len(), "{}: receipts are missing", header.number);
                        let mut lines = vec![json!({
                            "block": header.number, "name": "", "txs": base.len(), "wrong": unlike(&base, real_ones),
                            "missing": db.take_missing(), "us": took.as_micros() as u64,
                        })];
                        for (name, ops) in variants {
                            let changed = steps(&real, ops, config.chain_id).wrap_err_with(|| name.clone())?;
                            let (old, new) = run(db.clone(), header, &changed)?;
                            let mut line = line(header.number, name, &base, &old, &new);
                            line["missing"] = json!(db.take_missing());
                            lines.push(line);
                        }
                        let mut to = to.lock().unwrap_or_else(|e| e.into_inner());
                        for line in lines {
                            writeln!(to, "{line}")?;
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        for worker in workers {
            worker.join().map_err(|_| eyre::eyre!("a worker panicked"))??;
        }
        Ok(())
    })?;
    to.into_inner().unwrap_or_else(|e| e.into_inner()).flush()?;
    Ok(())
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [datadir, blocks, plan, out] = &args[..] else {
        bail!("give a datadir, a file of blocks, a plan and where to write");
    };
    if datadir == "traced" {
        return from_files(blocks, plan, out);
    }
    ensure!(
        !std::fs::metadata(datadir)?.permissions().readonly(),
        "{datadir} is read-only: give a copy"
    );
    tracing_subscriber::fmt()
        .with_env_filter("warn")
        .with_writer(std::io::stderr)
        .init();
    let mut plans = plans(plan)?;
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
        let header = &block.header;
        let parent = store
            .get_block_header_by_hash(header.parent_hash)?
            .ok_or_eyre("no parent")?;
        let state = || StoreVmDatabase::new_with_state_view(store.clone(), parent.clone());
        let real = senders(&block)?;
        let started = Instant::now();
        let (base, _) = run(state()?, header, &steps(&real, &[], chain_id)?)?;
        let took = started.elapsed();
        let mut lines = Vec::new();
        for (name, ops) in plans.remove(&header.number).unwrap_or_default() {
            let started = Instant::now();
            let changed = steps(&real, &ops, chain_id).wrap_err_with(|| name.clone())?;
            let (old, new) = run(state()?, header, &changed)?;
            let mut line = line(header.number, &name, &base, &old, &new);
            line["us"] = json!(started.elapsed().as_micros() as u64);
            lines.push(line);
        }
        let (number, hash) = (header.number, block.hash());
        let importing = Arc::clone(&node);
        tokio::task::spawn_blocking(move || importing.add_block_pipeline(block, None)).await??;
        apply_fork_choice_with_deep_reorg(&node, hash, H256::zero(), H256::zero()).await?;
        let receipts = store.get_receipts_for_block_sync(&hash)?;
        ensure!(receipts.len() == base.len(), "{number}: receipts are missing");
        let real_ones = receipts
            .iter()
            .map(|r| (r.succeeded, r.cumulative_gas_used, &r.logs));
        writeln!(
            to,
            "{}",
            json!({ "block": number, "name": "", "txs": base.len(), "wrong": unlike(&base, real_ones), "us": took.as_micros() as u64 })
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
