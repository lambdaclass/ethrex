//! What quotes on the block being built cost, on a real chain's state.
//!
//! ```text
//! cargo run --release -p ethrex --features quote --example quote_costs -- \
//!     <datadir of the network> <blocks.rlp> <blocks to use> <blocks to pass over> <follow|alone|profile|dump>
//! ```
//!
//! **It writes to the datadir, of Mainnet. Give it a copy.** The file has to have the blocks after
//! the head.
//!
//! At each height three builders on one store make a block from the transactions of the real next
//! one, in turns. With `follow` the quotes follow the third. The first two show how much builders
//! differ by themselves. Then the real block is imported and the next height begins.
//!
//! With `profile` one builder makes the block, and `after_block` and `update` run with their stacks
//! sampled, into `after_block.folded` and `update.folded`. That needs the feature
//! `cpu_profiling`. With `dump` nothing is built: the pools and the real swaps in them go to
//! `pools.jsonl` and `swaps.jsonl`, and `events.csv` counts all events. The files are made in the
//! directory `OUT` names, or here.
//!
//! Prints one line per measurement: `COST,<block>,<round>,<builder>,<what>,<value>`, times in µs.

mod dump;
mod profile;

use ethrex::{
    initializers::{init_blockchain, init_store, regenerate_head_state},
    utils::read_chain_file,
};
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    fork_choice::apply_fork_choice_with_deep_reorg,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H256,
    types::{Block, MempoolTransaction, TxType},
    utils::keccak,
};
use ethrex_config::networks::{Network, PublicNetwork};
use ethrex_crypto::NativeCrypto;
use ethrex_quote_engine::{Ahead, BuildingQuotes, CORE, Order, QuoteEngine, Snapshot, WETH};
use ethrex_storage::Store;
use eyre::{OptionExt, ensure};
use std::{
    collections::HashMap,
    io::Write,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[cfg(all(feature = "jemalloc", not(target_env = "msvc")))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Blocks looked at for the tokens that people trade.
const LOOK_BACK: u64 = 100;
/// Tokens followed besides those that always are.
const TOKENS: usize = 100;
/// Builds of each builder at each height.
const ROUNDS: usize = 6;
/// Time between two builds, longer than any quote takes.
const PAUSE: Duration = Duration::from_millis(60);
/// Runs of `after_block` at each height when its stacks are sampled.
const PROFILED: usize = 40;
/// Longest wait for the quotes of a block.
const PATIENCE: Duration = Duration::from_secs(5);

fn micros(time: Duration) -> f64 {
    time.as_secs_f64() * 1e6
}

/// The tokens with the most transfers in recent blocks, and how many blocks had receipts.
fn traded(store: &Store) -> eyre::Result<(Vec<Address>, u64)> {
    let transfer = keccak(b"Transfer(address,address,uint256)");
    let mut count: HashMap<Address, usize> = HashMap::new();
    let (_, head) = store.canonical_head_snapshot();
    let (mut hash, mut parent) = (head.hash(), head.parent_hash);
    let mut seen = 0;
    for _ in 0..LOOK_BACK {
        let receipts = store.get_receipts_for_block_sync(&hash)?;
        seen += u64::from(!receipts.is_empty());
        for log in receipts.iter().flat_map(|receipt| &receipt.logs) {
            if log.topics.first() == Some(&transfer) && log.topics.len() == 3 {
                *count.entry(log.address).or_default() += 1;
            }
        }
        let Some(header) = store.get_block_header_by_hash(parent)? else {
            break;
        };
        (hash, parent) = (parent, header.parent_hash);
    }
    let mut tokens: Vec<_> = count.into_iter().collect();
    tokens.sort_unstable_by_key(|(token, count)| (std::cmp::Reverse(*count), *token));
    let tokens = tokens.into_iter().map(|(token, _)| token);
    Ok((
        tokens
            .filter(|token| !CORE.contains(token))
            .take(TOKENS)
            .collect(),
        seen,
    ))
}

fn template(store: &Store, real: &Block, random: u64) -> eyre::Result<Block> {
    let args = BuildPayloadArgs {
        parent: real.header.parent_hash,
        timestamp: real.header.timestamp,
        fee_recipient: real.header.coinbase,
        random: H256::from_low_u64_be(random),
        withdrawals: real.body.withdrawals.clone(),
        beacon_root: real.header.parent_beacon_block_root,
        slot_number: real.header.slot_number,
        version: 3,
        elasticity_multiplier: 2,
        gas_ceil: real.header.gas_limit,
    };
    Ok(create_payload(&args, store, Default::default())?)
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [datadir, blocks, take, skip, mode] = &args[..] else {
        eyre::bail!(
            "give a datadir, a file of blocks, how many, how many to pass over, and the mode"
        );
    };
    let mode = mode.as_str();
    ensure!(
        ["follow", "alone", "profile", "dump"].contains(&mode),
        "follow, alone, profile or dump, not {mode}"
    );
    let follow = mode == "follow";
    let out = std::env::var("OUT").unwrap_or_else(|_| ".".to_owned());
    ensure!(
        !std::fs::metadata(datadir)?.permissions().readonly(),
        "{datadir} is read-only: give a copy"
    );

    tracing_subscriber::fmt()
        .with_env_filter("warn")
        .with_writer(std::io::stderr)
        .init();
    let blocks = read_chain_file(Path::new(blocks)).map_err(|e| eyre::eyre!("{e:#}"))?;
    let (taken, passed): (usize, usize) = (take.parse()?, skip.parse()?);

    let started = Instant::now();
    let genesis = Network::PublicNetwork(PublicNetwork::Mainnet).get_genesis()?;
    let store = init_store(Path::new(datadir), genesis).await?;
    let node = init_blockchain(store.clone(), BlockchainOptions::default());
    regenerate_head_state(&store, &node).await?;
    node.set_synced();
    let (_, head) = store.canonical_head_snapshot();
    println!(
        "NOTE,at block {} after {:?}",
        head.number,
        started.elapsed()
    );
    // The node goes back to the state on disk when it cannot run the blocks after it.
    ensure!(
        blocks
            .iter()
            .any(|block| block.header.parent_hash == head.hash()),
        "no block follows the head, {}",
        head.number
    );
    let import = async |block: Block| -> eyre::Result<()> {
        let hash = block.hash();
        let importing = Arc::clone(&node);
        tokio::task::spawn_blocking(move || importing.add_block_pipeline(block, None)).await??;
        apply_fork_choice_with_deep_reorg(&node, hash, H256::zero(), H256::zero()).await?;
        Ok(())
    };
    let mut ahead = blocks
        .into_iter()
        .filter(|block| block.header.number > head.number);
    // Those that an earlier run has imported are gone already.
    for block in ahead.by_ref().take(passed) {
        import(block).await?;
    }

    let engine = Arc::new(QuoteEngine::for_any_token(store.clone(), &[]));
    let started = Instant::now();
    engine.update()?;
    println!("NOTE,first load took {:?}", started.elapsed());
    let (tokens, seen) = traded(&store)?;
    let started = Instant::now();
    for token in &tokens {
        engine.follow_tokens(*token, WETH)?;
    }
    let pools = engine.snapshot().ok_or_eyre("no quotes")?.pools.len();
    println!(
        "NOTE,{pools} pools for {} tokens from {seen} blocks after {:?}",
        tokens.len(),
        started.elapsed()
    );

    if mode == "dump" {
        let file = |name: &str| std::fs::File::create(Path::new(&out).join(name));
        let mut to = std::io::BufWriter::new(file("pools.jsonl")?);
        dump::pools(&mut to, &*engine.snapshot().ok_or_eyre("no quotes")?)?;
        to.flush()?;
        let mut to = std::io::BufWriter::new(file("swaps.jsonl")?);
        let mut events = dump::Events::default();
        for real in ahead.take(taken) {
            let before = engine.snapshot().ok_or_eyre("no quotes")?;
            let hash = real.hash();
            import(real).await?;
            let receipts = store.get_receipts_for_block_sync(&hash)?;
            let logs: Vec<_> = receipts.iter().flat_map(|receipt| &receipt.logs).collect();
            dump::swaps(&mut to, &before, &logs)?;
            events.add(&logs);
            engine.update()?;
        }
        to.flush()?;
        events.write(&mut file("events.csv")?)?;
        store.shutdown().await?;
        return Ok(());
    }

    let options = || BlockchainOptions {
        // The builder does not use what this warms, and it would run for every builder here.
        mempool_prewarm_enabled: false,
        ..BlockchainOptions::default()
    };
    let builders = [0; 3].map(|_| Arc::new(Blockchain::new(store.clone(), options())));
    let building = Arc::new(BuildingQuotes::new(Arc::clone(&engine)));
    let stop = CancellationToken::new();
    let following = follow
        .then(|| builders[2].follow_built_blocks())
        .flatten()
        .map(|feed| tokio::spawn(Arc::clone(&building).run(feed, stop.clone())));

    let mut id = 0;
    for real in ahead.take(taken) {
        let number = real.header.number;
        // Blobs do not come with blocks, so transactions that carry some cannot be built with.
        let mut transactions = Vec::new();
        for transaction in &real.body.transactions {
            if transaction.tx_type() != TxType::EIP4844 {
                let sender = transaction.sender(&NativeCrypto)?;
                let hash = transaction.hash(&NativeCrypto);
                transactions.push((hash, MempoolTransaction::new(transaction.clone(), sender)));
            }
        }
        for builder in &builders {
            for (hash, transaction) in &transactions {
                let sender = transaction.sender();
                let pool = &builder.mempool;
                pool.add_transaction(*hash, sender, transaction.clone(), None, None)?;
            }
        }
        let mut last = None;
        if mode == "profile" {
            id += 1;
            let payload = template(&store, &real, id)?;
            Arc::clone(&builders[0])
                .initiate_payload_build(payload, id)
                .await?;
            tokio::time::sleep(PAUSE).await;
            let built = builders[0].get_payload(id).await?;
            let file = format!("{out}/after_block.folded");
            profile::sampled(&file, || {
                for round in 0..PROFILED {
                    let started = Instant::now();
                    engine.after_block(&built)?;
                    let took = micros(started.elapsed());
                    println!("COST,{number},{round},-,after_block,{took:.1}");
                }
                eyre::Ok(())
            })??;
            last = Some(built);
        }
        for round in 0..if mode == "profile" { 0 } else { ROUNDS } {
            for turn in 0..builders.len() {
                let which = (turn + round + usize::try_from(number)?) % builders.len();
                let builder = &builders[which];
                id += 1;
                let payload = template(&store, &real, id)?;
                let print = |what: &str, value: f64| {
                    println!("COST,{number},{round},{which},{what},{value:.1}");
                };
                let started = Instant::now();
                Arc::clone(builder)
                    .initiate_payload_build(payload, id)
                    .await?;
                print("build", micros(started.elapsed()));
                let ready = Instant::now();
                while follow && which == 2 && building.latest().is_none() {
                    if ready.elapsed() > Duration::from_secs(5) {
                        println!("NOTE,no quotes on block {number}");
                        break;
                    }
                    tokio::time::sleep(Duration::from_micros(50)).await;
                }
                if follow && which == 2 {
                    print("quotes ready", micros(ready.elapsed()));
                }
                tokio::time::sleep(PAUSE).await;
                let started = Instant::now();
                let built = builder.get_payload(id).await?;
                print("fetch", micros(started.elapsed()));
                print("transactions", built.payload.body.transactions.len() as f64);
                print("gas", built.payload.header.gas_used as f64);
                last = Some(built);
            }
        }

        // The same without anybody else at work.
        let built = last.ok_or_eyre("nothing built")?;
        let order = Order {
            token_in: WETH,
            token_out: CORE[1],
            amount_in: 10 * 10u128.pow(18),
            gas_price: 0.0,
            sender: None,
            recipient: None,
            slippage: 50,
            deadline: None,
            tip: 0,
        };
        for round in 0..ROUNDS {
            let print = |what: &str, started: Instant| {
                let took = micros(started.elapsed());
                println!("COST,{number},{round},-,{what},{took:.1}");
            };
            let started = Instant::now();
            let ahead = engine.after_block(&built)?;
            print("after_block", started);
            let started = Instant::now();
            let all = engine.with_all_pools(&ahead)?;
            print("with_all_pools", started);
            if round == 0 {
                let there = |ahead: &Ahead| ahead.snapshot.pools.len() as f64;
                let tried = all.map_or(0.0, |all| there(&all) - there(&ahead));
                println!("COST,{number},0,-,pools tried again,{tried}");
            }
            let started = Instant::now();
            let tried = engine.swap_after(&order, &ahead);
            print(
                if tried.is_ok() {
                    "swap_after"
                } else {
                    "swap_after failed"
                },
                started,
            );
            let started = Instant::now();
            let tried = engine.swap(&order);
            print(if tried.is_ok() { "swap" } else { "swap failed" }, started);
        }

        for builder in &builders {
            for (hash, _) in &transactions {
                builder.mempool.remove_transaction(hash)?;
            }
        }
        let started = Instant::now();
        import(real).await?;
        println!("COST,{number},0,-,import,{:.1}", micros(started.elapsed()));
        let update = || -> eyre::Result<()> {
            let started = Instant::now();
            std::thread::scope(|scope| {
                // The first snapshot of a block comes before the sampled pools are ready.
                scope.spawn(|| {
                    let shown = |s: Arc<Snapshot>| s.number >= number;
                    while !engine.snapshot().is_some_and(shown) && started.elapsed() < PATIENCE {
                        std::thread::sleep(Duration::from_micros(20));
                    }
                    let took = micros(started.elapsed());
                    println!("COST,{number},0,-,first quotes,{took:.1}");
                });
                engine.update()
            })?;
            println!("COST,{number},0,-,update,{:.1}", micros(started.elapsed()));
            Ok(())
        };
        if mode == "profile" {
            profile::sampled(&format!("{out}/update.folded"), update)??;
        } else {
            update()?;
        }
    }
    let pools = engine.snapshot().ok_or_eyre("no quotes")?.pools.len();
    println!("NOTE,{pools} pools at the end");
    stop.cancel();
    if let Some(following) = following {
        following.await?;
    }
    store.shutdown().await?;
    Ok(())
}
