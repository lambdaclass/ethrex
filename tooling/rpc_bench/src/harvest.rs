//! `harvest`: builds a validated workload from the chain a synced node serves.
//!
//! - Historical reads (blocks, receipts, transactions by number or hash) are sampled
//!   from the window of blocks whose bodies the node retains, found by binary search.
//! - Addresses, token contracts, pools and call shapes come from the transactions and
//!   logs of the most recent blocks, so latest-state reads and simulations exercise
//!   accounts and contracts that are actually in use.
//! - Bundles and block traces need the state of a recent block, which the node keeps
//!   for about 128 blocks; they are pinned to blocks a few dozen below the head and
//!   re-pinned by `bench` before each run (see [`head_relative_targets`]).
//!
//! Every candidate is sent to the node once and kept only if it returns a usable result
//! (no `error`, non-null, and for calls, simulations and bundles, a successful
//! execution). Results that never change are fingerprinted for parity checks.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::cli::{parse_duration, unix_now};
use crate::client::{RpcClient, hex_quantity, parse_hex_u64, parse_quantity};
use crate::jsonrpc::{self, Verdict};
use crate::prng::Prng;
use crate::workload::{self, HeadRelativeParams, Request, Target, Workload, WorkloadMeta};

/// ERC-20 `Transfer(address,address,uint256)`; ERC-20 logs carry exactly 3 topics.
const TRANSFER_TOPIC: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
/// Constant-product pair `Sync(uint112,uint112)`.
const PAIR_SYNC_TOPIC: &str = "0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e062b03a9fffbbad1";
/// Concentrated-liquidity pool `Swap(address,address,int256,int256,uint160,uint128,int24)`.
const POOL_SWAP_TOPIC: &str = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
const SELECTOR_BALANCE_OF: &str = "0x70a08231";
const SELECTOR_TOTAL_SUPPLY: &str = "0x18160ddd";
const SELECTOR_GET_RESERVES: &str = "0x0902f1ac";
const SELECTOR_SLOT0: &str = "0x3850c7bd";
/// Balance given to senders by simulations with state overrides (10^27 wei).
const OVERRIDE_BALANCE: &str = "0x33b2e3c9fd0803ce8000000";
/// Bundle sizes drawn for `eth_callBundle`.
const BUNDLE_SIZES: &[usize] = &[1, 1, 2, 2, 3, 5];
/// Deepest pin allowed; the node serves state about 128 blocks back, and runs take time.
const MAX_PIN_DEPTH: u64 = 100;

#[derive(Debug, Clone, clap::Args)]
pub struct HarvestArgs {
    /// Node JSON-RPC URL.
    #[arg(long, default_value = "http://127.0.0.1:8545")]
    pub url: String,
    /// Output directory for the workload bundle.
    #[arg(long)]
    pub out: PathBuf,
    #[arg(long, default_value_t = 42)]
    pub seed: u64,
    /// Sample historical reads from at most the last N blocks (0: the whole retained
    /// body window). Use the same value on both sides of an A/B comparison.
    #[arg(long, default_value_t = 0)]
    pub window_blocks: u64,
    /// Recent blocks mined for addresses, contracts and call shapes.
    #[arg(long, default_value_t = 64)]
    pub harvest_blocks: u64,
    /// Requests per variant for point reads.
    #[arg(long, default_value_t = 256)]
    pub sample: usize,
    /// Requests per variant for simulations and batches.
    #[arg(long, default_value_t = 64)]
    pub heavy_sample: usize,
    /// Distinct recent blocks pinned by bundles and traces.
    #[arg(long, default_value_t = 24)]
    pub pinned_blocks: usize,
    /// Shallowest pin, in blocks below the head.
    #[arg(long, default_value_t = 2)]
    pub pin_depth_min: u64,
    /// Deepest pin, in blocks below the head.
    #[arg(long, default_value_t = 48)]
    pub pin_depth_max: u64,
    /// Requests in flight while harvesting and validating.
    #[arg(long, default_value_t = 16)]
    pub concurrency: usize,
    #[arg(long, value_parser = parse_duration, default_value = "60s")]
    pub timeout: Duration,
}

/// A transaction from a recent block.
#[derive(Debug, Clone)]
struct Tx {
    hash: String,
    from: String,
    to: Option<String>,
    input: String,
    value: String,
    gas: String,
    tx_type: u64,
}

#[derive(Debug, Clone)]
struct RecentBlock {
    txs: Vec<Tx>,
    logs: Vec<(String, Vec<String>)>,
}

/// A block from the historical sample.
#[derive(Debug, Clone)]
struct SampledBlock {
    number: u64,
    hash: String,
    tx_hashes: Vec<String>,
}

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn parse_tx(tx: &Value) -> Option<Tx> {
    Some(Tx {
        hash: str_of(tx, "hash")?.to_string(),
        from: str_of(tx, "from")?.to_lowercase(),
        to: str_of(tx, "to").map(str::to_lowercase),
        input: str_of(tx, "input").unwrap_or("0x").to_string(),
        value: str_of(tx, "value").unwrap_or("0x0").to_string(),
        gas: str_of(tx, "gas").unwrap_or("0x0").to_string(),
        tx_type: str_of(tx, "type")
            .and_then(|t| parse_hex_u64(t).ok())
            .unwrap_or(0),
    })
}

/// The address in the low 20 bytes of a 32-byte topic.
fn topic_address(topic: &str) -> Option<String> {
    let digits = topic.strip_prefix("0x")?;
    (digits.len() == 64).then(|| format!("0x{}", &digits[24..]).to_lowercase())
}

fn abi_address(address: &str) -> Option<String> {
    let digits = address.strip_prefix("0x")?;
    (digits.len() == 40).then(|| format!("{:0>64}", digits.to_lowercase()))
}

/// Smallest `n` in `[lo, hi]` with `predicate(n)`, for a predicate that is false below
/// some point and true from there on; `hi` when only `hi` qualifies.
pub async fn first_true<F, Fut>(mut lo: u64, mut hi: u64, mut predicate: F) -> Result<u64>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if predicate(mid).await? {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(hi)
}

/// Runs `f` over `items` with bounded concurrency, keeping input order.
async fn ordered<T, U, F, Fut>(items: Vec<T>, concurrency: usize, f: F) -> Vec<U>
where
    F: Fn(T) -> Fut,
    Fut: Future<Output = U>,
{
    futures_util::stream::iter(items.into_iter().map(f))
        .buffered(concurrency.max(1))
        .collect()
        .await
}

/// An extra check on a result beyond "present and not null".
type Check = fn(&Value) -> bool;

fn non_empty_return(result: &Value) -> bool {
    result.as_str().is_some_and(|data| data.len() > 2)
}

fn all_simulated_calls_succeed(result: &Value) -> bool {
    let Some(blocks) = result.as_array() else {
        return false;
    };
    !blocks.is_empty()
        && blocks.iter().all(|block| {
            block["calls"].as_array().is_some_and(|calls| {
                !calls.is_empty()
                    && calls
                        .iter()
                        .all(|call| call["status"].as_str() == Some("0x1"))
            })
        })
}

fn all_bundle_txs_succeed(result: &Value) -> bool {
    result["results"].as_array().is_some_and(|results| {
        !results.is_empty()
            && results
                .iter()
                .all(|r| r.get("error").is_none() && r.get("revert").is_none())
    })
}

fn has_transactions(result: &Value) -> bool {
    result.as_array().is_some_and(|items| !items.is_empty())
}

/// A candidate plus how to judge it.
struct Candidate {
    request: Request,
    check: Option<Check>,
    fingerprint: bool,
}

impl Candidate {
    fn new(variant: &str, method: &str, params: Value) -> Self {
        Self {
            request: Request::new(variant, jsonrpc::request(method, params)),
            check: None,
            fingerprint: false,
        }
    }

    fn check(mut self, check: Check) -> Self {
        self.check = Some(check);
        self
    }

    fn fingerprinted(mut self) -> Self {
        self.fingerprint = true;
        self
    }

    fn pinned(mut self, block: u64) -> Self {
        self.request.block = Some(block);
        self
    }
}

/// Sends each candidate once; keeps the ones answered with a usable result.
async fn validate(
    client: &RpcClient,
    candidates: Vec<Candidate>,
    concurrency: usize,
) -> (Vec<Request>, usize, BTreeMap<String, usize>) {
    let total = candidates.len();
    let checked = ordered(candidates, concurrency, |candidate| async move {
        let body = match serde_json::to_vec(&candidate.request.body) {
            Ok(body) => Bytes::from(body),
            Err(e) => return Err(format!("serialize: {e}")),
        };
        let batch_len = candidate.request.batch_len();
        let (status, reply) = client.post(body).await.map_err(|e| format!("{e:#}"))?;
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        match jsonrpc::classify(&reply, batch_len) {
            Verdict::Ok => {}
            Verdict::NullResult => return Err("null result".to_string()),
            Verdict::RpcError => return Err(jsonrpc::error_summary(&reply)),
            Verdict::Malformed => return Err("malformed response".to_string()),
        }
        if let Some(check) = candidate.check {
            let value: Value = serde_json::from_slice(&reply).map_err(|e| e.to_string())?;
            if !check(&value["result"]) {
                return Err("result failed the semantic check".to_string());
            }
        }
        let mut request = candidate.request;
        if candidate.fingerprint {
            request.fingerprint = jsonrpc::fingerprint(&reply, batch_len);
        }
        Ok(request)
    })
    .await;
    let mut kept = Vec::new();
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    for outcome in checked {
        match outcome {
            Ok(request) => kept.push(request),
            Err(reason) => *reasons.entry(jsonrpc::truncate(&reason, 80)).or_insert(0) += 1,
        }
    }
    let rejected = total - kept.len();
    (kept, rejected, reasons)
}

/// Validates the candidates of one target and keeps at most `keep` per variant.
async fn build_target(
    client: &RpcClient,
    name: &str,
    candidates: Vec<Candidate>,
    keep: usize,
    concurrency: usize,
) -> Result<Target> {
    let class = workload::class_of(name).with_context(|| format!("unknown target {name}"))?;
    let (kept, rejected, reasons) = validate(client, candidates, concurrency).await;
    let mut per_variant: BTreeMap<String, usize> = BTreeMap::new();
    let requests: Vec<Request> = kept
        .into_iter()
        .filter(|request| {
            let count = per_variant.entry(request.variant.clone()).or_insert(0);
            *count += 1;
            *count <= keep
        })
        .collect();
    let mut line = format!("{name:28} kept {:5}", requests.len());
    if rejected > 0 {
        line.push_str(&format!("  rejected {rejected}"));
        if let Some((reason, count)) = reasons.iter().max_by_key(|(_, count)| **count) {
            line.push_str(&format!(" (mostly {count}x {reason})"));
        }
    }
    eprintln!("{line}");
    Ok(Target {
        name: name.to_string(),
        class,
        requests,
        rejected,
    })
}

/// Builds the head-relative targets in `names` against `head`: block traces and
/// bundles of real transactions replayed on their parent state.
///
/// Depths below the head and bundle sizes come from `params.seed` alone, so two runs
/// at different heads pin the same depths with the same bundle shapes.
pub async fn head_relative_targets(
    client: &RpcClient,
    params: &HeadRelativeParams,
    head: u64,
    names: &[&str],
    concurrency: usize,
) -> Result<Vec<Target>> {
    ensure!(
        params.depth_min >= 1 && params.depth_min <= params.depth_max,
        "pin depths must satisfy 1 <= min <= max"
    );
    ensure!(
        params.depth_max <= MAX_PIN_DEPTH,
        "pins deeper than {MAX_PIN_DEPTH} blocks fall out of the node's state window"
    );
    let mut rng = Prng::derive(params.seed, "pinned");
    let mut depths: Vec<u64> = (params.depth_min..=params.depth_max).collect();
    rng.shuffle(&mut depths);
    depths.truncate(params.blocks.max(1));
    depths.sort_unstable();
    // Each pin: a block number and the bundle size drawn for its depth.
    let pins: Vec<(u64, usize)> = depths
        .iter()
        .map(|depth| (*depth, *rng.pick(BUNDLE_SIZES).unwrap_or(&1)))
        .filter_map(|(depth, size)| Some((head.checked_sub(depth).filter(|n| *n >= 1)?, size)))
        .collect();

    let blocks = ordered(pins, concurrency, |(number, size)| async move {
        let block = client
            .optional("eth_getBlockByNumber", json!([hex_quantity(number), true]))
            .await
            .ok()
            .flatten()?;
        let receipts = client
            .optional("eth_getBlockReceipts", json!([hex_quantity(number)]))
            .await
            .ok()
            .flatten();
        Some((number, size, block, receipts))
    })
    .await;

    let mut targets = Vec::new();
    for name in names {
        let mut candidates = Vec::new();
        for (number, size, block, receipts) in blocks.iter().flatten() {
            let Some(txs) = block["transactions"].as_array().filter(|t| !t.is_empty()) else {
                continue;
            };
            let number_hex = hex_quantity(*number);
            match *name {
                "debug_traceBlockByNumber" => {
                    candidates.push(
                        Candidate::new(
                            "callTracer",
                            name,
                            json!([number_hex, {"tracer": "callTracer"}]),
                        )
                        .check(has_transactions)
                        .pinned(*number),
                    );
                    candidates.push(
                        Candidate::new(
                            "prestateDiff",
                            name,
                            json!([number_hex, {"tracer": "prestateTracer", "tracerConfig": {"diffMode": true}}]),
                        )
                        .check(has_transactions)
                        .pinned(*number),
                    );
                }
                "debug_traceBlockByHash" => {
                    let Some(hash) = str_of(block, "hash") else {
                        continue;
                    };
                    candidates.push(
                        Candidate::new("callTracer", name, json!([hash, {"tracer": "callTracer"}]))
                            .check(has_transactions)
                            .pinned(*number),
                    );
                }
                "eth_callBundle" => {
                    // The block's first transactions, in order, on the parent state:
                    // exactly what the chain executed. Stop before a blob transaction
                    // (its sidecar is not available) or one that failed on chain.
                    let statuses: Vec<Option<&str>> = receipts
                        .as_ref()
                        .and_then(Value::as_array)
                        .map(|r| r.iter().map(|r| str_of(r, "status")).collect())
                        .unwrap_or_default();
                    let mut hashes = Vec::new();
                    for (index, tx) in txs.iter().enumerate().take(*size) {
                        let Some(tx) = parse_tx(tx) else { break };
                        if tx.tx_type == 3 || statuses.get(index).copied().flatten() != Some("0x1")
                        {
                            break;
                        }
                        hashes.push(tx.hash);
                    }
                    if hashes.is_empty() {
                        continue;
                    }
                    let mut raw_txs = Vec::with_capacity(hashes.len());
                    for hash in &hashes {
                        match client
                            .optional("eth_getRawTransactionByHash", json!([hash]))
                            .await
                        {
                            Ok(Some(Value::String(raw))) => raw_txs.push(raw),
                            _ => break,
                        }
                    }
                    if raw_txs.len() != hashes.len() {
                        continue;
                    }
                    let mut bundle = json!({
                        "txs": raw_txs,
                        "blockNumber": number_hex,
                        "stateBlockNumber": hex_quantity(number - 1),
                    });
                    for (from, to) in [
                        ("miner", "coinbase"),
                        ("timestamp", "timestamp"),
                        ("baseFeePerGas", "baseFee"),
                    ] {
                        if let Some(value) = block.get(from).filter(|v| !v.is_null()) {
                            bundle[to] = value.clone();
                        }
                    }
                    candidates.push(
                        Candidate::new("default", name, json!([bundle]))
                            .check(all_bundle_txs_succeed)
                            .pinned(*number),
                    );
                }
                other => anyhow::bail!("{other} is not a head-relative target"),
            }
        }
        targets.push(build_target(client, name, candidates, usize::MAX, concurrency).await?);
    }
    Ok(targets)
}

pub async fn run(args: HarvestArgs) -> Result<()> {
    ensure!(
        args.sample > 0 && args.heavy_sample > 0,
        "sample sizes must be positive"
    );
    ensure!(args.harvest_blocks > 0, "--harvest-blocks must be positive");
    let client = RpcClient::new(&args.url, args.timeout)?;
    let mut rng = Prng::derive(args.seed, "harvest");
    let concurrency = args.concurrency.max(1);

    let chain_id = parse_quantity(&client.expect("eth_chainId", json!([])).await?)?;
    if client.expect("eth_syncing", json!([])).await? != Value::Bool(false) {
        eprintln!("warning: the node reports it is syncing; results may be partial");
    }
    let head = client.block_number().await?;
    ensure!(
        head > args.harvest_blocks,
        "the chain is too short to harvest"
    );

    // The retention floor: the oldest block whose body the node still serves. Search
    // from block 1, since the genesis block is always present.
    let floor = first_true(1, head, |n| {
        let client = &client;
        async move {
            Ok(client
                .optional("eth_getBlockByNumber", json!([hex_quantity(n), false]))
                .await?
                .is_some())
        }
    })
    .await?;
    let margin = ((head - floor) / 50).max(1);
    let mut sample_from = (floor + margin).min(head);
    if args.window_blocks > 0 {
        sample_from = sample_from.max(head.saturating_sub(args.window_blocks));
    }
    eprintln!(
        "chain {chain_id}, head {head}, body floor {floor}, sampling blocks {sample_from}..={head} ({} blocks)",
        head - sample_from + 1
    );

    // Recent activity: transactions and logs of the last `harvest_blocks` blocks.
    let recent_numbers: Vec<u64> = (head - args.harvest_blocks + 1..=head).collect();
    let recent: Vec<RecentBlock> = ordered(recent_numbers, concurrency, |number| {
        let client = &client;
        async move {
            let block = client
                .optional("eth_getBlockByNumber", json!([hex_quantity(number), true]))
                .await
                .ok()
                .flatten()?;
            let receipts = client
                .optional("eth_getBlockReceipts", json!([hex_quantity(number)]))
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null);
            let txs = block["transactions"]
                .as_array()
                .map(|txs| txs.iter().filter_map(parse_tx).collect())
                .unwrap_or_default();
            let logs = receipts
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|receipt| receipt["logs"].as_array().cloned().unwrap_or_default())
                .filter_map(|log| {
                    let address = str_of(&log, "address")?.to_lowercase();
                    let topics = log["topics"]
                        .as_array()?
                        .iter()
                        .filter_map(|t| t.as_str().map(str::to_lowercase))
                        .collect();
                    Some((address, topics))
                })
                .collect();
            Some(RecentBlock { txs, logs })
        }
    })
    .await
    .into_iter()
    .flatten()
    .collect();
    let recent_txs: Vec<&Tx> = recent.iter().flat_map(|b| &b.txs).collect();
    eprintln!(
        "mined {} recent blocks: {} transactions, {} logs",
        recent.len(),
        recent_txs.len(),
        recent.iter().map(|b| b.logs.len()).sum::<usize>()
    );
    ensure!(
        !recent_txs.is_empty(),
        "no transactions in the recent blocks"
    );

    // Contracts seen in logs, ranked by activity; holders from transfer topics.
    let mut tokens: BTreeMap<String, usize> = BTreeMap::new();
    let mut holders: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut pairs: BTreeMap<String, usize> = BTreeMap::new();
    let mut pools: BTreeMap<String, usize> = BTreeMap::new();
    for (address, topics) in recent.iter().flat_map(|b| &b.logs) {
        match topics.first().map(String::as_str) {
            Some(TRANSFER_TOPIC) if topics.len() == 3 => {
                *tokens.entry(address.clone()).or_insert(0) += 1;
                let set = holders.entry(address.clone()).or_default();
                set.extend(topics[1..].iter().filter_map(|t| topic_address(t)));
            }
            Some(PAIR_SYNC_TOPIC) => *pairs.entry(address.clone()).or_insert(0) += 1,
            Some(POOL_SWAP_TOPIC) => *pools.entry(address.clone()).or_insert(0) += 1,
            _ => {}
        }
    }
    let ranked = |counts: &BTreeMap<String, usize>, n: usize| -> Vec<String> {
        let mut items: Vec<(&String, &usize)> = counts.iter().collect();
        items.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        items.into_iter().take(n).map(|(a, _)| a.clone()).collect()
    };
    let top_tokens = ranked(&tokens, 48);
    let top_pairs = ranked(&pairs, 32);
    let top_pools = ranked(&pools, 32);

    // Split addresses into accounts without code and contracts.
    let mut addresses: BTreeSet<String> = BTreeSet::new();
    for tx in &recent_txs {
        addresses.insert(tx.from.clone());
        if let Some(to) = &tx.to {
            addresses.insert(to.clone());
        }
    }
    let mut addresses: Vec<String> = addresses.into_iter().collect();
    rng.shuffle(&mut addresses);
    addresses.truncate(args.sample * 4);
    let classified = ordered(addresses, concurrency, |address| {
        let client = &client;
        async move {
            let code = client
                .optional("eth_getCode", json!([address, "latest"]))
                .await
                .ok()
                .flatten();
            let has_code = code
                .as_ref()
                .and_then(Value::as_str)
                .map(|code| code.len() > 2);
            (address, has_code)
        }
    })
    .await;
    let eoas: Vec<String> = classified
        .iter()
        .filter(|(_, c)| *c == Some(false))
        .map(|(a, _)| a.clone())
        .collect();
    let contracts: Vec<String> = classified
        .iter()
        .filter(|(_, c)| *c == Some(true))
        .map(|(a, _)| a.clone())
        .collect();
    eprintln!(
        "{} accounts without code, {} contracts, {} tokens, {} pairs, {} pools",
        eoas.len(),
        contracts.len(),
        top_tokens.len(),
        top_pairs.len(),
        top_pools.len()
    );

    // Historical sample across the retained window.
    let mut numbers: BTreeSet<u64> = BTreeSet::new();
    let wanted = args.sample.min((head - sample_from + 1) as usize);
    while numbers.len() < wanted {
        numbers.insert(rng.range_inclusive(sample_from, head));
    }
    let mut numbers: Vec<u64> = numbers.into_iter().collect();
    rng.shuffle(&mut numbers);
    let sampled: Vec<SampledBlock> = ordered(numbers, concurrency, |number| {
        let client = &client;
        async move {
            let block = client
                .optional("eth_getBlockByNumber", json!([hex_quantity(number), false]))
                .await
                .ok()
                .flatten()?;
            Some(SampledBlock {
                number,
                hash: str_of(&block, "hash")?.to_string(),
                tx_hashes: block["transactions"]
                    .as_array()
                    .map(|t| {
                        t.iter()
                            .filter_map(|h| h.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        }
    })
    .await
    .into_iter()
    .flatten()
    .collect();
    ensure!(!sampled.is_empty(), "no historical block could be read");

    let mut targets: Vec<Target> = Vec::new();
    let n = args.sample;
    let keep = args.sample;

    for method in [
        "eth_syncing",
        "eth_chainId",
        "eth_blockNumber",
        "eth_gasPrice",
    ] {
        let candidates = vec![Candidate::new("default", method, json!([]))];
        targets.push(build_target(&client, method, candidates, keep, concurrency).await?);
    }

    let pick_many = |rng: &mut Prng, pool: &[String], count: usize| -> Vec<String> {
        (0..count.min(pool.len() * 4))
            .filter_map(|_| rng.pick(pool).cloned())
            .collect()
    };
    let nonce_accounts = if eoas.is_empty() { &contracts } else { &eoas };
    let candidates = pick_many(&mut rng, nonce_accounts, n)
        .into_iter()
        .map(|a| Candidate::new("default", "eth_getTransactionCount", json!([a, "latest"])))
        .collect();
    targets.push(
        build_target(
            &client,
            "eth_getTransactionCount",
            candidates,
            keep,
            concurrency,
        )
        .await?,
    );

    let all_accounts: Vec<String> = eoas.iter().chain(&contracts).cloned().collect();
    let candidates = pick_many(&mut rng, &all_accounts, n)
        .into_iter()
        .map(|a| Candidate::new("default", "eth_getBalance", json!([a, "latest"])))
        .collect();
    targets.push(build_target(&client, "eth_getBalance", candidates, keep, concurrency).await?);

    // eth_call: token balances of real holders, supplies, pair reserves, pool prices.
    let mut candidates = Vec::new();
    let call = |variant: &str, to: &str, data: String| {
        Candidate::new(
            variant,
            "eth_call",
            json!([{"to": to, "data": data}, "latest"]),
        )
        .check(non_empty_return)
    };
    for _ in 0..n * 2 {
        let Some(token) = rng.pick(&top_tokens) else {
            break;
        };
        let token_holders: Vec<&String> = holders
            .get(token)
            .map(|h| h.iter().collect())
            .unwrap_or_default();
        if let Some(holder) = rng.pick(&token_holders).and_then(|h| abi_address(h)) {
            candidates.push(call(
                "erc20_balanceOf",
                token,
                format!("{SELECTOR_BALANCE_OF}{holder}"),
            ));
        }
    }
    for token in &top_tokens {
        candidates.push(call(
            "erc20_totalSupply",
            token,
            SELECTOR_TOTAL_SUPPLY.to_string(),
        ));
    }
    for pair in &top_pairs {
        candidates.push(call(
            "pair_getReserves",
            pair,
            SELECTOR_GET_RESERVES.to_string(),
        ));
    }
    for pool in &top_pools {
        candidates.push(call("pool_slot0", pool, SELECTOR_SLOT0.to_string()));
    }
    targets.push(build_target(&client, "eth_call", candidates, keep, concurrency).await?);

    // Historical block and receipt reads.
    let all_tx_hashes: Vec<&String> = sampled.iter().flat_map(|b| &b.tx_hashes).collect();
    let candidates = (0..n * 2)
        .filter_map(|_| rng.pick(&all_tx_hashes))
        .map(|hash| {
            Candidate::new("default", "eth_getTransactionReceipt", json!([hash])).fingerprinted()
        })
        .collect();
    targets.push(
        build_target(
            &client,
            "eth_getTransactionReceipt",
            candidates,
            keep,
            concurrency,
        )
        .await?,
    );

    let mut candidates = Vec::new();
    for block in &sampled {
        let number = hex_quantity(block.number);
        candidates.push(
            Candidate::new("hashes", "eth_getBlockByNumber", json!([number, false]))
                .fingerprinted(),
        );
        candidates.push(
            Candidate::new("full", "eth_getBlockByNumber", json!([number, true])).fingerprinted(),
        );
    }
    candidates.push(Candidate::new(
        "latest",
        "eth_getBlockByNumber",
        json!(["latest", false]),
    ));
    targets.push(
        build_target(
            &client,
            "eth_getBlockByNumber",
            candidates,
            keep,
            concurrency,
        )
        .await?,
    );

    let mut candidates = Vec::new();
    for block in &sampled {
        candidates.push(
            Candidate::new("hashes", "eth_getBlockByHash", json!([block.hash, false]))
                .fingerprinted(),
        );
        candidates.push(
            Candidate::new("full", "eth_getBlockByHash", json!([block.hash, true])).fingerprinted(),
        );
    }
    targets.push(build_target(&client, "eth_getBlockByHash", candidates, keep, concurrency).await?);

    let candidates = sampled
        .iter()
        .map(|block| {
            Candidate::new(
                "default",
                "eth_getBlockReceipts",
                json!([hex_quantity(block.number)]),
            )
            .fingerprinted()
        })
        .collect();
    targets.push(
        build_target(
            &client,
            "eth_getBlockReceipts",
            candidates,
            keep,
            concurrency,
        )
        .await?,
    );

    // Batches of validated point reads.
    let bodies_of = |name: &str| -> Vec<Value> {
        targets
            .iter()
            .find(|t| t.name == name)
            .map(|t| t.requests.iter().map(|r| r.body.clone()).collect())
            .unwrap_or_default()
    };
    let balance_calls = bodies_of("eth_getBalance");
    let nonce_calls = bodies_of("eth_getTransactionCount");
    let mut mixed_calls = Vec::new();
    for name in [
        "eth_getBalance",
        "eth_getTransactionCount",
        "eth_call",
        "eth_getTransactionReceipt",
        "eth_getBlockByNumber",
    ] {
        mixed_calls.extend(bodies_of(name));
    }
    for (name, size) in [("batch10", 10), ("batch50", 50)] {
        let mut candidates = Vec::new();
        for (variant, calls) in [
            ("getBalance", &balance_calls),
            ("getTransactionCount", &nonce_calls),
            ("mixed", &mixed_calls),
        ] {
            if calls.is_empty() {
                continue;
            }
            for _ in 0..args.heavy_sample * 2 {
                let items: Vec<(String, Value)> = (0..size)
                    .filter_map(|_| rng.pick(calls))
                    .filter_map(|body| {
                        Some((body["method"].as_str()?.to_string(), body["params"].clone()))
                    })
                    .collect();
                candidates.push(Candidate {
                    request: Request::new(variant, jsonrpc::batch(&items)),
                    check: None,
                    fingerprint: false,
                });
            }
        }
        targets
            .push(build_target(&client, name, candidates, args.heavy_sample, concurrency).await?);
    }

    // eth_simulateV1 at the latest block, built from real recent contract calls.
    let calls_by_block: Vec<Vec<&Tx>> = recent
        .iter()
        .map(|b| {
            b.txs
                .iter()
                .filter(|tx| tx.to.is_some() && tx.input.len() > 2)
                .collect()
        })
        .filter(|calls: &Vec<&Tx>| !calls.is_empty())
        .collect();
    let mut candidates = Vec::new();
    if !calls_by_block.is_empty() {
        let group = |rng: &mut Prng, max_len: u64| -> Vec<&Tx> {
            let Some(block) = rng.pick(&calls_by_block) else {
                return Vec::new();
            };
            let len = (rng.range_inclusive(1, max_len) as usize).min(block.len());
            let start = rng.index(block.len() - len + 1);
            block[start..start + len].to_vec()
        };
        let call_object = |tx: &Tx| json!({"from": tx.from, "to": tx.to, "input": tx.input, "value": tx.value, "gas": tx.gas});
        let overrides = |txs: &[&Tx]| {
            let mut map = serde_json::Map::new();
            for tx in txs {
                map.insert(tx.from.clone(), json!({"balance": OVERRIDE_BALANCE}));
            }
            Value::Object(map)
        };
        // Most real calls no longer succeed at the latest block (spent balances, moved
        // prices), and a multi-block spec needs all of its calls to succeed, so draw
        // generously.
        for _ in 0..args.heavy_sample * 8 {
            for (variant, blocks, with_overrides) in [
                ("1block", 1, false),
                ("1block_overrides", 1, true),
                ("3block", 3, false),
                ("3block_overrides", 3, true),
            ] {
                let max_calls = if blocks == 1 { 3 } else { 2 };
                let block_calls: Vec<Value> = (0..blocks)
                    .map(|i| {
                        let txs = group(&mut rng, max_calls);
                        let mut state_call = json!({"calls": txs.iter().map(|tx| call_object(tx)).collect::<Vec<_>>()});
                        if with_overrides && i == 0 {
                            state_call["stateOverrides"] = overrides(&txs);
                        }
                        state_call
                    })
                    .collect();
                candidates.push(
                    Candidate::new(
                        variant,
                        "eth_simulateV1",
                        json!([{"blockStateCalls": block_calls}, "latest"]),
                    )
                    .check(all_simulated_calls_succeed),
                );
            }
        }
    }
    targets.push(
        build_target(
            &client,
            "eth_simulateV1",
            candidates,
            args.heavy_sample,
            concurrency,
        )
        .await?,
    );

    let head_relative = HeadRelativeParams {
        seed: args.seed,
        blocks: args.pinned_blocks,
        depth_min: args.pin_depth_min,
        depth_max: args.pin_depth_max,
    };
    let pin_head = client.block_number().await?;
    targets.extend(
        head_relative_targets(
            &client,
            &head_relative,
            pin_head,
            workload::HEAD_RELATIVE_TARGETS,
            concurrency,
        )
        .await?,
    );

    // Keep the catalog's order.
    targets.sort_by_key(|t| {
        workload::TARGETS
            .iter()
            .position(|(name, _)| *name == t.name)
            .unwrap_or(usize::MAX)
    });
    let empty: Vec<&str> = targets
        .iter()
        .filter(|t| t.requests.is_empty())
        .map(|t| t.name.as_str())
        .collect();
    if !empty.is_empty() {
        eprintln!(
            "warning: no usable request for {} (is the debug namespace enabled?)",
            empty.join(", ")
        );
    }
    let workload = Workload {
        meta: WorkloadMeta {
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            url: args.url.clone(),
            chain_id,
            created_at_unix: unix_now(),
            seed: args.seed,
            head,
            body_floor: floor,
            sample_from,
            harvest_blocks: args.harvest_blocks,
            head_relative,
            targets: Vec::new(),
        },
        targets,
    };
    workload.save(&args.out)?;
    eprintln!("workload written to {}", args.out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn first_true_finds_the_retention_floor() {
        for floor in [1u64, 2, 17, 999, 1000] {
            let found = first_true(1, 1000, |n| async move { Ok(n >= floor) })
                .await
                .unwrap();
            assert_eq!(found, floor);
        }
        // Only the head qualifies.
        let found = first_true(1, 50, |n| async move { Ok(n == 50) })
            .await
            .unwrap();
        assert_eq!(found, 50);
    }

    #[tokio::test]
    async fn first_true_propagates_errors() {
        let result = first_true(1, 10, |_| async { anyhow::bail!("node down") }).await;
        assert!(result.is_err());
    }

    #[test]
    fn addresses_from_topics_and_abi_encoding() {
        let topic = "0x000000000000000000000000A0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
        assert_eq!(
            topic_address(topic).unwrap(),
            "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"
        );
        assert!(topic_address("0x1234").is_none());
        assert_eq!(
            abi_address("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48").unwrap(),
            "000000000000000000000000a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"
        );
        assert!(abi_address("0x12").is_none());
    }

    #[test]
    fn semantic_checks_reject_failed_executions() {
        assert!(non_empty_return(&json!("0x01")));
        assert!(!non_empty_return(&json!("0x")));
        assert!(all_simulated_calls_succeed(
            &json!([{"calls": [{"status": "0x1"}]}])
        ));
        assert!(!all_simulated_calls_succeed(
            &json!([{"calls": [{"status": "0x1"}]}, {"calls": [{"status": "0x0", "error": {"code": 3}}]}])
        ));
        assert!(!all_simulated_calls_succeed(&json!([{"calls": []}])));
        assert!(!all_simulated_calls_succeed(&json!([])));
        assert!(all_bundle_txs_succeed(
            &json!({"results": [{"gasUsed": 21000}]})
        ));
        assert!(!all_bundle_txs_succeed(
            &json!({"results": [{"revert": "0x08c379a0"}]})
        ));
        assert!(!all_bundle_txs_succeed(
            &json!({"results": [{"error": "nonce too low"}]})
        ));
        assert!(!all_bundle_txs_succeed(&json!({"results": []})));
        assert!(has_transactions(&json!([{"txHash": "0x1"}])));
        assert!(!has_transactions(&json!([])));
    }

    #[test]
    fn transactions_parse_from_block_json() {
        let tx = json!({"hash": "0xab", "from": "0xAA", "to": null, "input": "0x60", "value": "0x0", "gas": "0x5208", "type": "0x2"});
        let parsed = parse_tx(&tx).unwrap();
        assert_eq!(parsed.from, "0xaa");
        assert!(parsed.to.is_none());
        assert_eq!(parsed.tx_type, 2);
        assert!(parse_tx(&json!({"from": "0x1"})).is_none());
    }
}
