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
use std::fs;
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
/// Balance every other simulation pins on its senders (100 ETH). Calls carry no fee
/// fields, so their value is the only cost a sender pays, and a pinned balance keeps a
/// request valid when the sender's real balance changes after the harvest.
const CALLER_BALANCE: &str = "0x56bc75e2d63100000";
/// Bundle sizes drawn for `eth_callBundle`.
const BUNDLE_SIZES: &[usize] = &[1, 1, 2, 2, 3, 5];
/// Deepest pin allowed; the node serves state about 128 blocks back, and runs take time.
const MAX_PIN_DEPTH: u64 = 100;

/// Wrapped-ether `Deposit(address,uint256)`; such logs carry exactly 2 topics.
const DEPOSIT_TOPIC: &str = "0xe1fffcc4923d04b559f4d29a8bfc6cda04eb5b0d3c460751c2402c5c5cc9109c";
const SELECTOR_DEPOSIT: &str = "0xd0e30db0";
const SELECTOR_TRANSFER: &str = "0xa9059cbb";
/// Blocks in a state-mutating simulation, and calls in each block.
const MUTATING_BLOCKS: usize = 8;
const MUTATING_CALLS_PER_BLOCK: usize = 6;
/// Senders of one state-mutating simulation, drawn from a fixed set.
const MUTATING_SENDERS: usize = 4;
const MUTATING_SENDER_SET: usize = 16;
/// Wrapped by each sender at the start of a state-mutating simulation (1 ETH).
const WRAP_VALUE: &str = "0xde0b6b3a7640000";
/// Value of each later transfer, deposit and wrapped-ether transfer (0.001 ETH).
const TRANSFER_VALUE: &str = "0x38d7ea4c68000";
/// Token units moved by each token transfer.
const TOKEN_TRANSFER_AMOUNT: u64 = 1000;
/// Token balance a state override gives each sender (10^24 units).
const TOKEN_SENDER_BALANCE: &str = "0xd3c21bcecceda1000000";
/// Gas of a transfer or deposit, and of a token transfer, generous for proxies.
const TRANSFER_GAS: &str = "0x186a0";
const TOKEN_TRANSFER_GAS: &str = "0x30d40";
/// Contracts tried as wrapped ether, tokens probed for their balance slot, and the
/// tokens kept.
const WRAPPED_CANDIDATES: usize = 3;
const PROBED_TOKENS: usize = 12;
const MUTATING_TOKENS: usize = 8;
/// Storage slots probed for a token's balance mapping, and holders tried per token.
const MAX_BALANCE_SLOT: u64 = 10;
const PROBED_HOLDERS: usize = 3;
/// Blocks this close to the head stay out of the cold pool: they are the ones a node has
/// just written and is most likely to still hold in memory.
const COLD_HEAD_MARGIN: u64 = 1024;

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
    /// Distinct historical blocks per cold target, for `bench --mode cold-sweep` (0: no
    /// cold pool). Each of the four cold targets gets its own blocks, none shared with
    /// another cold target or with the rest of the workload, drawn from the whole retained
    /// window except the last 1024 blocks.
    #[arg(long, default_value_t = 2048)]
    pub cold_blocks: usize,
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

fn all_mutating_blocks_succeed(result: &Value) -> bool {
    result
        .as_array()
        .is_some_and(|blocks| blocks.len() == MUTATING_BLOCKS)
        && all_simulated_calls_succeed(result)
}

/// Every simulated call succeeded, and every call that returned data returned `true`, as
/// a token transfer does; a token that answers a failed transfer with `false` is caught.
fn simulated_transfers_succeed(result: &Value) -> bool {
    all_simulated_calls_succeed(result)
        && result.as_array().into_iter().flatten().all(|block| {
            block["calls"].as_array().into_iter().flatten().all(|call| {
                call["returnData"]
                    .as_str()
                    .is_some_and(|data| data == "0x" || is_one(data))
            })
        })
}

/// Whether a hex word or quantity equals 1.
fn is_one(hex: &str) -> bool {
    hex.strip_prefix("0x")
        .is_some_and(|digits| digits.trim_start_matches('0') == "1")
}

/// Whether two hex quantities or words hold the same number.
fn same_number(a: &str, b: &str) -> bool {
    let digits = |text: &str| {
        text.strip_prefix("0x")
            .map(|d| d.trim_start_matches('0').to_lowercase())
    };
    matches!((digits(a), digits(b)), (Some(a), Some(b)) if a == b)
}

/// A number as a 32-byte ABI word, without the `0x` prefix.
fn abi_word(n: u64) -> String {
    format!("{n:064x}")
}

/// A hex quantity as a 32-byte word, without the `0x` prefix.
fn quantity_word(quantity: &str) -> Option<String> {
    let digits = quantity.strip_prefix("0x")?;
    (digits.len() <= 64).then(|| format!("{digits:0>64}"))
}

/// An address no account is likely to hold yet: a transfer to it creates an account.
fn fresh_address(rng: &mut Prng) -> String {
    format!(
        "0x{:016x}{:016x}{:08x}",
        rng.next_u64(),
        rng.next_u64(),
        rng.next_u64() as u32
    )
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

/// `count` distinct blocks drawn uniformly from `lo..=hi`, leaving out `exclude`, in the
/// order drawn; `None` when the range holds fewer eligible blocks.
fn draw_cold_blocks(
    rng: &mut Prng,
    lo: u64,
    hi: u64,
    exclude: &BTreeSet<u64>,
    count: usize,
) -> Option<Vec<u64>> {
    if count == 0 {
        return Some(Vec::new());
    }
    if hi < lo {
        return None;
    }
    let excluded = exclude.range(lo..=hi).count() as u64;
    let eligible = (hi - lo).saturating_add(1).saturating_sub(excluded);
    let wanted = count as u64;
    if eligible < wanted {
        return None;
    }
    // When most of the range is wanted, rejection sampling would keep drawing blocks it
    // already has; shuffling the whole range is exact and bounded.
    if eligible <= wanted.saturating_mul(4) {
        let mut all: Vec<u64> = (lo..=hi).filter(|n| !exclude.contains(n)).collect();
        rng.shuffle(&mut all);
        all.truncate(count);
        return Some(all);
    }
    let mut seen = BTreeSet::new();
    let mut drawn = Vec::with_capacity(count);
    while drawn.len() < count {
        let number = rng.range_inclusive(lo, hi);
        if !exclude.contains(&number) && seen.insert(number) {
            drawn.push(number);
        }
    }
    Some(drawn)
}

/// The cold pool: `per_target` consecutive blocks of `blocks` for each of
/// [`workload::COLD_TARGETS`], one request per block, so no block is read by two cold
/// requests. A node that keeps blocks and receipts in memory keys them by block hash, and
/// answers a transaction's receipt from its block's receipts, so any two requests on one
/// block could share a cached result. Requests keep the order drawn: `bench --mode
/// cold-sweep` sends them in that order and never reuses one.
async fn cold_targets(
    client: &RpcClient,
    blocks: &[u64],
    per_target: usize,
    rng: &mut Prng,
    concurrency: usize,
) -> Result<Vec<Target>> {
    let chunk = |index: usize| &blocks[index * per_target..(index + 1) * per_target];
    // Block hashes and transaction hashes for the targets that address blocks by hash or
    // receipts by transaction.
    let lookups: Vec<u64> = workload::COLD_TARGETS
        .iter()
        .enumerate()
        .filter(|(_, name)| matches!(**name, "eth_getTransactionReceipt" | "eth_getBlockByHash"))
        .flat_map(|(index, _)| chunk(index).iter().copied())
        .collect();
    let headers: BTreeMap<u64, SampledBlock> = ordered(lookups, concurrency, |number| async move {
        let block = client
            .optional("eth_getBlockByNumber", json!([hex_quantity(number), false]))
            .await
            .ok()
            .flatten()?;
        let sampled = SampledBlock {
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
        };
        Some((number, sampled))
    })
    .await
    .into_iter()
    .flatten()
    .collect();

    let mut targets = Vec::new();
    for (index, name) in workload::COLD_TARGETS.iter().enumerate() {
        // Block reads alternate between hash-only and hydrated blocks.
        let shape = |position: usize| {
            if position.is_multiple_of(2) {
                ("hashes", false)
            } else {
                ("full", true)
            }
        };
        let mut candidates = Vec::with_capacity(per_target);
        for (position, &number) in chunk(index).iter().enumerate() {
            let candidate = match *name {
                "eth_getTransactionReceipt" => {
                    let Some(tx) = headers.get(&number).and_then(|b| rng.pick(&b.tx_hashes)) else {
                        continue;
                    };
                    Candidate::new("default", name, json!([tx]))
                }
                "eth_getBlockByNumber" => {
                    let (variant, hydrated) = shape(position);
                    Candidate::new(variant, name, json!([hex_quantity(number), hydrated]))
                }
                "eth_getBlockByHash" => {
                    let Some(block) = headers.get(&number) else {
                        continue;
                    };
                    let (variant, hydrated) = shape(position);
                    Candidate::new(variant, name, json!([block.hash, hydrated]))
                }
                "eth_getBlockReceipts" => {
                    Candidate::new("default", name, json!([hex_quantity(number)]))
                }
                other => anyhow::bail!("{other} has no cold pool"),
            };
            candidates.push(candidate.fingerprinted());
        }
        targets.push(build_target(client, name, candidates, usize::MAX, concurrency).await?);
    }
    Ok(targets)
}

/// What state-mutating simulations touch besides plain ETH balances.
#[derive(Debug, Default)]
struct MutatingContracts {
    /// Wrapped-ether contracts: `deposit()` mints a balance that `transfer` then moves.
    wrapped: Vec<String>,
    /// Tokens and the slot of their balance mapping, so an override can fund a sender.
    tokens: Vec<(String, u64)>,
    /// Balance-mapping key of each `(sender, slot)`.
    keys: BTreeMap<(String, u64), String>,
}

/// The storage key of `holder` in a mapping at `slot`, `keccak256(holder . slot)`,
/// hashed by the node so the tool needs no hash function of its own.
async fn mapping_key(client: &RpcClient, holder: &str, slot: u64) -> Option<String> {
    let data = format!("0x{}{}", abi_address(holder)?, abi_word(slot));
    match client.optional("web3_sha3", json!([data])).await {
        Ok(Some(Value::String(key))) => Some(key),
        _ => None,
    }
}

/// The slot of `token`'s balance mapping: the one whose entry for a real holder equals
/// that holder's `balanceOf`. `None` for tokens that keep balances any other way.
async fn balance_slot(client: &RpcClient, token: &str, holders: &[String]) -> Option<u64> {
    for holder in holders.iter().take(PROBED_HOLDERS) {
        let Some(word) = abi_address(holder) else {
            continue;
        };
        let call = json!([{"to": token, "data": format!("{SELECTOR_BALANCE_OF}{word}")}, "latest"]);
        let balance = match client.optional("eth_call", call).await {
            Ok(Some(Value::String(balance))) if !same_number(&balance, "0x0") => balance,
            _ => continue,
        };
        for slot in 0..=MAX_BALANCE_SLOT {
            // Without web3_sha3 no slot can be probed.
            let key = mapping_key(client, holder, slot).await?;
            if let Ok(Some(Value::String(stored))) = client
                .optional("eth_getStorageAt", json!([token, key, "latest"]))
                .await
                && same_number(&stored, &balance)
            {
                return Some(slot);
            }
        }
    }
    None
}

fn eth_transfer(from: &str, to: &str) -> Value {
    json!({"from": from, "to": to, "value": TRANSFER_VALUE, "gas": TRANSFER_GAS})
}

fn wrap(from: &str, wrapped: &str, value: &str) -> Value {
    json!({"from": from, "to": wrapped, "value": value, "input": SELECTOR_DEPOSIT, "gas": TRANSFER_GAS})
}

/// An ERC-20 `transfer(to, amount)` call; `amount` is a 32-byte word without `0x`.
fn token_transfer(from: &str, token: &str, to: &str, amount: &str, gas: &str) -> Option<Value> {
    let input = format!("{SELECTOR_TRANSFER}{}{amount}", abi_address(to)?);
    Some(json!({"from": from, "to": token, "input": input, "gas": gas}))
}

/// `eth_simulateV1` parameters for one block at the latest state.
fn one_block_simulation(overrides: Value, calls: Vec<Value>) -> Value {
    json!([{"blockStateCalls": [{"stateOverrides": overrides, "calls": calls}]}, "latest"])
}

/// Finds wrapped-ether contracts and tokens that state-mutating simulations can use, and
/// keeps only those a one-block simulation proves usable: a deposit then a transfer of it,
/// or a transfer funded by a balance override on the probed slot.
async fn mutating_contracts(
    client: &RpcClient,
    wrapped_candidates: &[String],
    tokens: &[String],
    holders: &BTreeMap<String, BTreeSet<String>>,
    senders: &[String],
    rng: &mut Prng,
    concurrency: usize,
) -> MutatingContracts {
    let mut found = MutatingContracts::default();
    let Some(sender) = senders.first() else {
        return found;
    };
    let recipient = fresh_address(rng);
    let sender_balance = json!({"balance": CALLER_BALANCE});
    let simulate = |params: Value| async move {
        client
            .optional("eth_simulateV1", params)
            .await
            .ok()
            .flatten()
            .is_some_and(|result| simulated_transfers_succeed(&result))
    };

    for wrapped in wrapped_candidates.iter().take(WRAPPED_CANDIDATES) {
        let Some(amount) = quantity_word(TRANSFER_VALUE) else {
            break;
        };
        let Some(transfer) = token_transfer(sender, wrapped, &recipient, &amount, TRANSFER_GAS)
        else {
            continue;
        };
        let calls = vec![wrap(sender, wrapped, WRAP_VALUE), transfer];
        let overrides = json!({ sender.as_str(): sender_balance.clone() });
        if simulate(one_block_simulation(overrides, calls)).await {
            found.wrapped.push(wrapped.clone());
        }
    }

    let probed: Vec<String> = tokens
        .iter()
        .filter(|token| !found.wrapped.contains(token))
        .take(PROBED_TOKENS)
        .cloned()
        .collect();
    let slots = ordered(probed, concurrency, |token| async move {
        let token_holders: Vec<String> = holders
            .get(&token)
            .map(|h| h.iter().cloned().collect())
            .unwrap_or_default();
        let slot = balance_slot(client, &token, &token_holders).await;
        (token, slot)
    })
    .await;
    let Some(balance_word) = quantity_word(TOKEN_SENDER_BALANCE) else {
        return found;
    };
    let balance_word = format!("0x{balance_word}");
    let amount = abi_word(TOKEN_TRANSFER_AMOUNT);
    for (token, slot) in slots {
        if found.tokens.len() >= MUTATING_TOKENS {
            break;
        }
        let Some(slot) = slot else {
            continue;
        };
        let Some(key) = mapping_key(client, sender, slot).await else {
            continue;
        };
        let Some(transfer) =
            token_transfer(sender, &token, &recipient, &amount, TOKEN_TRANSFER_GAS)
        else {
            continue;
        };
        let overrides = json!({
            sender.as_str(): sender_balance.clone(),
            token.as_str(): {"stateDiff": {key: balance_word}},
        });
        if simulate(one_block_simulation(overrides, vec![transfer])).await {
            found.tokens.push((token, slot));
        }
    }

    // Every sender's balance key in every slot in use.
    let slots: BTreeSet<u64> = found.tokens.iter().map(|(_, slot)| *slot).collect();
    let pairs: Vec<(String, u64)> = senders
        .iter()
        .flat_map(|sender| slots.iter().map(move |slot| (sender.clone(), *slot)))
        .collect();
    let keys = ordered(pairs, concurrency, |(sender, slot)| async move {
        let key = mapping_key(client, &sender, slot).await;
        ((sender, slot), key)
    })
    .await;
    for (pair, key) in keys {
        match key {
            Some(key) => {
                found.keys.insert(pair, key);
            }
            // A sender without a key cannot be funded; drop the tokens rather than send
            // transfers that would revert.
            None => {
                found.tokens.clear();
                found.keys.clear();
                break;
            }
        }
    }
    found
}

/// One state-mutating simulation: [`MUTATING_BLOCKS`] blocks at the latest state, whose
/// senders are funded by overrides and wrap ether in the first block, then move ether,
/// wrapped ether and tokens to existing accounts and to new ones. Every call succeeds
/// whatever the live state does after the harvest, and every block changes state, so the
/// node computes a new state root for each.
fn mutating_simulation(
    rng: &mut Prng,
    sender_set: &[String],
    recipients: &[String],
    contracts: &MutatingContracts,
) -> Option<Value> {
    #[derive(Clone, Copy)]
    enum Kind {
        Ether,
        Wrap,
        WrappedTransfer,
        TokenTransfer,
    }
    let mut senders = sender_set.to_vec();
    rng.shuffle(&mut senders);
    senders.truncate(MUTATING_SENDERS);
    if senders.is_empty() {
        return None;
    }
    let mut overrides = serde_json::Map::new();
    for sender in &senders {
        overrides.insert(sender.clone(), json!({"balance": CALLER_BALANCE}));
    }
    let balance_word = format!("0x{}", quantity_word(TOKEN_SENDER_BALANCE)?);
    for (token, slot) in &contracts.tokens {
        let mut diff = serde_json::Map::new();
        for sender in &senders {
            let key = contracts.keys.get(&(sender.clone(), *slot))?;
            diff.insert(key.clone(), json!(balance_word));
        }
        overrides.insert(token.clone(), json!({"stateDiff": diff}));
    }

    let wrapped = rng.pick(&contracts.wrapped).cloned();
    let mut kinds = vec![Kind::Ether];
    if wrapped.is_some() {
        kinds.extend([Kind::Wrap, Kind::WrappedTransfer]);
    }
    if !contracts.tokens.is_empty() {
        kinds.push(Kind::TokenTransfer);
    }
    let wrapped_amount = quantity_word(TRANSFER_VALUE)?;
    let token_amount = abi_word(TOKEN_TRANSFER_AMOUNT);

    let mut blocks = Vec::with_capacity(MUTATING_BLOCKS);
    for index in 0..MUTATING_BLOCKS {
        let mut calls = Vec::new();
        if index == 0
            && let Some(wrapped) = &wrapped
        {
            for sender in &senders {
                calls.push(wrap(sender, wrapped, WRAP_VALUE));
            }
        }
        for _ in 0..MUTATING_CALLS_PER_BLOCK {
            let from = rng.pick(&senders)?.clone();
            // Half the recipients exist, half are new accounts.
            let to = match rng.pick(recipients) {
                Some(existing) if rng.below(2) == 0 => existing.clone(),
                _ => fresh_address(rng),
            };
            let call = match (*rng.pick(&kinds)?, &wrapped) {
                (Kind::Wrap, Some(wrapped)) => wrap(&from, wrapped, TRANSFER_VALUE),
                (Kind::WrappedTransfer, Some(wrapped)) => {
                    token_transfer(&from, wrapped, &to, &wrapped_amount, TRANSFER_GAS)?
                }
                (Kind::TokenTransfer, _) => {
                    let (token, _) = rng.pick(&contracts.tokens)?;
                    token_transfer(&from, token, &to, &token_amount, TOKEN_TRANSFER_GAS)?
                }
                _ => eth_transfer(&from, &to),
            };
            calls.push(call);
        }
        let mut block = json!({ "calls": calls });
        if index == 0 {
            block["stateOverrides"] = Value::Object(overrides.clone());
        }
        blocks.push(block);
    }
    Some(json!([{"blockStateCalls": blocks}, "latest"]))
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
    // The cold pool spans the whole retained window but the newest blocks. Check now that
    // it fits, before the long part of the harvest.
    let cold_from = floor + margin;
    let cold_to = head.saturating_sub(COLD_HEAD_MARGIN.max(args.harvest_blocks));
    if args.cold_blocks > 0 {
        let span = if cold_to >= cold_from {
            cold_to - cold_from + 1
        } else {
            0
        };
        let needed = args
            .cold_blocks
            .saturating_mul(workload::COLD_TARGETS.len())
            .saturating_add(args.sample) as u64;
        ensure!(
            span >= needed,
            "a cold pool of {} blocks per target needs {needed} blocks in {cold_from}..={cold_to} \
             (the four cold targets plus room for the warm sample), and the node retains {span}; \
             lower --cold-blocks, or pass --cold-blocks 0 to harvest without a cold pool",
            args.cold_blocks
        );
    }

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
    let mut deposits: BTreeMap<String, usize> = BTreeMap::new();
    for (address, topics) in recent.iter().flat_map(|b| &b.logs) {
        match topics.first().map(String::as_str) {
            Some(TRANSFER_TOPIC) if topics.len() == 3 => {
                *tokens.entry(address.clone()).or_insert(0) += 1;
                let set = holders.entry(address.clone()).or_default();
                set.extend(topics[1..].iter().filter_map(|t| topic_address(t)));
            }
            Some(PAIR_SYNC_TOPIC) => *pairs.entry(address.clone()).or_insert(0) += 1,
            Some(POOL_SWAP_TOPIC) => *pools.entry(address.clone()).or_insert(0) += 1,
            Some(DEPOSIT_TOPIC) if topics.len() == 2 => {
                *deposits.entry(address.clone()).or_insert(0) += 1
            }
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
        let overrides = |txs: &[&Tx], balance: &str| {
            let mut map = serde_json::Map::new();
            for tx in txs {
                map.insert(tx.from.clone(), json!({ "balance": balance }));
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
                let groups: Vec<Vec<&Tx>> =
                    (0..blocks).map(|_| group(&mut rng, max_calls)).collect();
                // Every sender in every block gets a pinned balance, so a sender that
                // spends its ether after the harvest cannot turn the request into an
                // insufficient-funds error.
                let senders: Vec<&Tx> = groups.iter().flatten().copied().collect();
                let balance = if with_overrides {
                    OVERRIDE_BALANCE
                } else {
                    CALLER_BALANCE
                };
                let block_calls: Vec<Value> = groups
                    .iter()
                    .enumerate()
                    .map(|(i, txs)| {
                        let mut state_call = json!({"calls": txs.iter().map(|tx| call_object(tx)).collect::<Vec<_>>()});
                        if i == 0 {
                            state_call["stateOverrides"] = overrides(&senders, balance);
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
    // State-mutating simulations over eight blocks, drawn from their own stream so the
    // draws above stay as they were.
    let mut mutating_rng = Prng::derive(args.seed, "mutating");
    let mut senders = eoas.clone();
    mutating_rng.shuffle(&mut senders);
    senders.truncate(MUTATING_SENDER_SET);
    while senders.len() < MUTATING_SENDERS {
        senders.push(fresh_address(&mut mutating_rng));
    }
    let contracts = mutating_contracts(
        &client,
        &ranked(&deposits, WRAPPED_CANDIDATES),
        &top_tokens,
        &holders,
        &senders,
        &mut mutating_rng,
        concurrency,
    )
    .await;
    eprintln!(
        "state-mutating simulations: {} senders, {} wrapped-ether contracts, {} tokens with a known balance slot",
        senders.len(),
        contracts.wrapped.len(),
        contracts.tokens.len()
    );
    for _ in 0..args.heavy_sample * 2 {
        if let Some(params) = mutating_simulation(&mut mutating_rng, &senders, &eoas, &contracts) {
            candidates.push(
                Candidate::new("8block_mutating", "eth_simulateV1", params)
                    .check(all_mutating_blocks_succeed),
            );
        }
    }
    let simulations = build_target(
        &client,
        "eth_simulateV1",
        candidates,
        args.heavy_sample,
        concurrency,
    )
    .await?;
    let kept = simulations.info().variants;
    eprintln!("  eth_simulateV1 variants: {kept:?}");
    if !kept.contains_key("8block_mutating") {
        eprintln!("warning: no state-mutating simulation survived validation");
    }
    targets.push(simulations);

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

    // A cold pool left by an earlier harvest into this directory would not match the new
    // sample, so it is replaced or removed.
    let cold_dir = args.out.join(workload::COLD_DIR);
    if cold_dir.exists() {
        fs::remove_dir_all(&cold_dir)
            .with_context(|| format!("removing the old cold pool {}", cold_dir.display()))?;
    }
    if args.cold_blocks > 0 {
        let warm: BTreeSet<u64> = sampled.iter().map(|b| b.number).collect();
        let mut cold_rng = Prng::derive(args.seed, "cold");
        let total = args.cold_blocks * workload::COLD_TARGETS.len();
        let blocks = draw_cold_blocks(&mut cold_rng, cold_from, cold_to, &warm, total)
            .with_context(|| {
                format!("{cold_from}..={cold_to} holds fewer than {total} blocks outside the warm sample")
            })?;
        eprintln!(
            "cold pool: {} blocks for each of {}, drawn from {cold_from}..={cold_to}",
            args.cold_blocks,
            workload::COLD_TARGETS.join(", ")
        );
        let cold = Workload {
            meta: WorkloadMeta {
                sample_from: cold_from,
                ..workload.meta.clone()
            },
            targets: cold_targets(
                &client,
                &blocks,
                args.cold_blocks,
                &mut cold_rng,
                concurrency,
            )
            .await?,
        };
        cold.save(&cold_dir)?;
        eprintln!("cold pool written to {}", cold_dir.display());
    }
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
    fn cold_blocks_are_distinct_in_range_and_outside_the_warm_sample() {
        let warm: BTreeSet<u64> = [105, 150, 151].into_iter().collect();
        for (lo, hi, count) in [(100, 10_000, 500), (100, 160, 55), (100, 160, 58)] {
            let draw = |seed| draw_cold_blocks(&mut Prng::new(seed), lo, hi, &warm, count).unwrap();
            let blocks = draw(1);
            assert_eq!(blocks, draw(1));
            assert_ne!(blocks, draw(2));
            assert_eq!(blocks.len(), count);
            let distinct: BTreeSet<u64> = blocks.iter().copied().collect();
            assert_eq!(distinct.len(), count);
            assert!(
                blocks
                    .iter()
                    .all(|n| (lo..=hi).contains(n) && !warm.contains(n))
            );
        }
        // 61 blocks in 100..=160, 3 of them warm: 58 fit, 59 do not.
        assert!(draw_cold_blocks(&mut Prng::new(1), 100, 160, &warm, 59).is_none());
        assert!(draw_cold_blocks(&mut Prng::new(1), 200, 100, &warm, 1).is_none());
        assert_eq!(
            draw_cold_blocks(&mut Prng::new(1), 200, 100, &warm, 0),
            Some(Vec::new())
        );
    }

    #[test]
    fn mutating_simulations_fund_every_sender_and_mutate_every_block() {
        let senders: Vec<String> = (1..=6).map(|i| format!("0x{i:040x}")).collect();
        let recipients: Vec<String> = (7..=9).map(|i| format!("0x{i:040x}")).collect();
        let token = format!("0x{:040x}", 0xaa);
        let wrapped = format!("0x{:040x}", 0xbb);
        let mut contracts = MutatingContracts {
            wrapped: vec![wrapped.clone()],
            tokens: vec![(token.clone(), 3)],
            keys: BTreeMap::new(),
        };
        for (i, sender) in senders.iter().enumerate() {
            contracts
                .keys
                .insert((sender.clone(), 3), format!("0x{i:064x}"));
        }
        let params =
            mutating_simulation(&mut Prng::new(9), &senders, &recipients, &contracts).unwrap();
        assert_eq!(params[1], "latest");
        let blocks = params[0]["blockStateCalls"].as_array().unwrap();
        assert_eq!(blocks.len(), MUTATING_BLOCKS);
        let overrides = blocks[0]["stateOverrides"].as_object().unwrap();
        let funded: Vec<&String> = overrides
            .iter()
            .filter(|(_, o)| o["balance"] == CALLER_BALANCE)
            .map(|(a, _)| a)
            .collect();
        assert_eq!(funded.len(), MUTATING_SENDERS);
        assert_eq!(
            overrides[&token]["stateDiff"].as_object().unwrap().len(),
            MUTATING_SENDERS
        );
        // Each sender wraps first, then every block makes its calls, all from funded
        // senders and all with explicit gas.
        let first = blocks[0]["calls"].as_array().unwrap();
        assert_eq!(first.len(), MUTATING_SENDERS + MUTATING_CALLS_PER_BLOCK);
        for call in &first[..MUTATING_SENDERS] {
            assert_eq!(call["to"], wrapped.as_str());
            assert_eq!(call["value"], WRAP_VALUE);
        }
        for (index, block) in blocks.iter().enumerate() {
            assert_eq!(index == 0, block.get("stateOverrides").is_some());
            for call in block["calls"].as_array().unwrap() {
                assert!(funded.contains(&&call["from"].as_str().unwrap().to_string()));
                assert!(call["gas"].is_string());
                let mutates = call.get("value").is_some()
                    || call["input"]
                        .as_str()
                        .is_some_and(|input| input.starts_with(SELECTOR_TRANSFER));
                assert!(mutates, "{call}");
            }
        }
        // The same seed draws the same simulation; without tokens or wrapped ether, only
        // ether moves.
        assert_eq!(
            Some(params),
            mutating_simulation(&mut Prng::new(9), &senders, &recipients, &contracts)
        );
        let ether_only = mutating_simulation(
            &mut Prng::new(9),
            &senders,
            &[],
            &MutatingContracts::default(),
        )
        .unwrap();
        for block in ether_only[0]["blockStateCalls"].as_array().unwrap() {
            for call in block["calls"].as_array().unwrap() {
                assert_eq!(call["value"], TRANSFER_VALUE);
                assert!(call.get("input").is_none());
            }
        }
    }

    #[test]
    fn transfer_results_and_hex_words() {
        assert!(simulated_transfers_succeed(&json!([{"calls": [
            {"status": "0x1", "returnData": "0x"},
            {"status": "0x1", "returnData": format!("0x{:064x}", 1)},
        ]}])));
        assert!(!simulated_transfers_succeed(&json!([{"calls": [
            {"status": "0x1", "returnData": format!("0x{:064x}", 0)},
        ]}])));
        assert!(!simulated_transfers_succeed(
            &json!([{"calls": [{"status": "0x0", "returnData": "0x"}]}])
        ));
        let eight = json!(vec![json!({"calls": [{"status": "0x1"}]}); MUTATING_BLOCKS]);
        assert!(all_mutating_blocks_succeed(&eight));
        assert!(!all_mutating_blocks_succeed(
            &json!([{"calls": [{"status": "0x1"}]}])
        ));
        assert!(same_number("0x00ff", "0xFF"));
        assert!(same_number("0x0", "0x"));
        assert!(!same_number("0x1", "0x10"));
        assert!(!same_number("1", "1"));
        assert_eq!(abi_word(1000), format!("{:0>64}", "3e8"));
        assert_eq!(quantity_word("0x38d7ea4c68000").unwrap().len(), 64);
        assert!(quantity_word("38d7").is_none());
        assert_eq!(fresh_address(&mut Prng::new(3)).len(), 42);
        assert!(abi_address(&fresh_address(&mut Prng::new(3))).is_some());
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
