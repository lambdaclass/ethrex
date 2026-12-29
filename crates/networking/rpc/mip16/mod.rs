//! MIP-16 (`eth_queryBlocks`, `eth_queryTransactions`, `eth_queryLogs`,
//! `eth_queryTraces`, `eth_queryTransfers`) RPC implementation backed by
//! the standalone `HMAN0002` / `HIST0003` / `LVWL0003` tiered index.

pub mod index;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

static CONFIGURED_MIP16_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn configure_mip16_dir(dir: PathBuf) {
    let _ = CONFIGURED_MIP16_DIR.set(dir);
}

pub fn configured_mip16_dir() -> Option<PathBuf> {
    if let Some(p) = CONFIGURED_MIP16_DIR.get() {
        return Some(p.clone());
    }
    std::env::var_os("ETHREX_MIP16_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

use ethrex_blockchain::Blockchain;
use ethrex_common::tracing::{CallTraceFrame, CallType};
use ethrex_common::types::{
    Block, BlockBody, BlockHash, BlockHeader, Receipt, Transaction, TxKind,
    calculate_base_fee_per_blob_gas,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::Store;
use serde_json::{Map, Value, json, value::RawValue};
use tracing::{info, warn};

use crate::eth::{RpcEvmClass, acquire_rpc_evm_permit, spawn_rpc_evm_blocking_with_timeout};
use crate::rpc::RpcApiContext;
use crate::types::block::RpcBlock;
use crate::types::receipt::{RpcReceipt, RpcReceiptBlockInfo, RpcReceiptTxInfo};
use crate::types::transaction::RpcTransaction;
use crate::utils::RpcErr;

use self::index::{
    BlockEvent, BlockTx, Engine, EngineConfig, TAG_ETH_IN, TAG_ETH_OUT,
    TAG_INT_ETH_IN, TAG_INT_ETH_OUT, TAG_LOG_ADDR, TAG_LOG_T0_T1, TAG_LOG_T0_T2, TAG_TRACE_FROM,
    TAG_TRACE_TO, TAG_TRACE_TO_SEL, TAG_TX_ETH_IN, TAG_TX_ETH_OUT, TAG_TX_FROM, TAG_TX_TO,
    TAG_TX_TO_SEL, build_frame_clauses, build_log_clauses, build_tx_clauses, hash_tag_addr,
    hash_tag_addr_sel, hash_tag_addr_t0, hash_tag_t0_ti, hash_tag_topic,
};

const DEFAULT_MAX_OBJECTS: usize = 10_000;
const PAGE_SCAN_BUDGET: Duration = Duration::from_secs(10);
const MAX_SCAN_BLOCKS_PER_PAGE: usize = 50_000;
const YIELD_EVERY_BLOCKS: usize = 256;
const TRACE_REEXEC: u32 = 1024;
const TRACE_TIMEOUT: Duration = Duration::from_secs(30);
const TRACE_TIMEOUT_MSG: &str = "trace query budget exceeded";

// --- Standalone Indexer ---

pub struct Mip16Indexer {
    engine: Arc<Engine>,
}

impl Mip16Indexer {
    pub fn open(dir: &Path, _storage: &Store) -> std::io::Result<Self> {
        let (engine, recovered) = Engine::open(dir, 1, EngineConfig::default())?;
        if recovered {
            info!(dir = %dir.display(), "MIP-16 index recovered from live.wal");
        }
        Ok(Self {
            engine: Arc::new(engine),
        })
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn mark_clean(&self) {
        if let Err(e) = self.engine.mark_clean() {
            warn!("MIP-16 mark_clean failed: {e}");
        }
    }

    pub async fn mark_clean_async(&self) {
        let eng = Arc::clone(&self.engine);
        if let Err(e) = tokio::task::spawn_blocking(move || eng.mark_clean()).await {
            warn!("MIP-16 mark_clean task join failed: {e}");
        }
    }

    /// Synchronize the index up to the current canonical head, rolling back live reorgs if needed.
    pub async fn sync_to_head(&self, storage: &Store, blockchain: &Arc<Blockchain>) {
        let Ok(head_num) = storage.get_latest_block_number() else {
            return;
        };
        let prev_range = self.engine.indexed_range();
        let eng = Arc::clone(&self.engine);
        let st_reconcile = storage.clone();
        let mut next_num = match tokio::task::spawn_blocking(move || {
            eng.reconcile(head_num, |n| {
                st_reconcile
                    .get_canonical_block_hash_sync(n)
                    .ok()
                    .flatten()
                    .map(|h| h.0)
            })
        })
        .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                warn!("MIP-16 reconcile failed: {e}");
                return;
            }
            Err(e) => {
                warn!("MIP-16 reconcile task failed: {e}");
                return;
            }
        };
        let mut dirty = self.engine.indexed_range() != prev_range;
        if head_num > 0 && next_num <= head_num {
            if self.engine.indexed_range().is_none() {
                let mut start = next_num;
                let Ok(earliest) = storage.get_earliest_block_number().await else {
                    return;
                };
                start = start.max(earliest);
                let block_ready = async |bn: u64| -> Result<bool, ()> {
                    // A run of empty blocks can precede pruned receipts.
                    // Distinguish confirmed pruning (`Ok(false)`) from transient read errors (`Err(())`).
                    for n in bn..=head_num {
                        let block = match storage.get_block_by_number(n).await {
                            Ok(Some(b)) => b,
                            Ok(None) => return Ok(false),
                            Err(_) => return Err(()),
                        };
                        if !block.body.transactions.is_empty() {
                            return match storage.get_receipts_for_block(&block.hash()).await {
                                Ok(rcs) => Ok(rcs.len() == block.body.transactions.len()),
                                Err(_) => Err(()),
                            };
                        }
                    }
                    Ok(true)
                };
                if start <= head_num {
                    match block_ready(start).await {
                        Ok(true) => {}
                        Err(()) => return,
                        Ok(false) => match block_ready(head_num).await {
                            Ok(true) => {
                                let (mut lo, mut hi) = (start + 1, head_num);
                                while lo < hi {
                                    let mid = lo + (hi - lo) / 2;
                                    match block_ready(mid).await {
                                        Ok(true) => hi = mid,
                                        Ok(false) => lo = mid + 1,
                                        Err(()) => return,
                                    }
                                }
                                start = lo;
                            }
                            Ok(false) | Err(()) => return,
                        },
                    }
                }
                if start != next_num {
                    self.engine.set_start_block_if_empty(start);
                    next_num = start;
                }
            }
            for n in next_num..=head_num {
                let Ok(Some(block)) = storage.get_block_by_number(n).await else {
                    break;
                };
                let bhash = block.hash();
                let receipts = if block.body.transactions.is_empty() {
                    Vec::new()
                } else {
                    let Ok(rcs) = storage.get_receipts_for_block(&bhash).await else {
                        warn!(block = n, "MIP-16 receipt lookup failed, deferring block");
                        break;
                    };
                    if rcs.len() != block.body.transactions.len() {
                        warn!(
                            block = n,
                            got = rcs.len(),
                            want = block.body.transactions.len(),
                            "MIP-16 incomplete receipts, deferring block"
                        );
                        break;
                    }
                    rcs
                };
                let mut traces_by_tx: Vec<Vec<CallTraceFrame>> = Vec::new();
                let mut traced_ok = block.body.transactions.is_empty();
                if !block.body.transactions.is_empty() {
                    match blockchain
                        .trace_block_calls(block.clone(), TRACE_REEXEC, TRACE_TIMEOUT, false, false)
                        .await
                    {
                        Ok(tr) => {
                            traces_by_tx = tr.into_iter().map(|(_, frames)| frames).collect();
                            traced_ok = traces_by_tx.len() == block.body.transactions.len()
                                && traces_by_tx.iter().all(|f| !f.is_empty());
                        }
                        Err(_) => {
                            // State pruned for older blocks on non-archive full nodes.
                        }
                    }
                }
                if storage.get_canonical_block_hash_sync(n).ok().flatten() != Some(bhash) {
                    break;
                }
                let ev = extract_block_postings(&block, bhash, traced_ok, &receipts, &traces_by_tx);
                let eng = Arc::clone(&self.engine);
                match tokio::task::spawn_blocking(move || eng.push_block(ev)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        warn!(block = n, "MIP-16 push_block failed: {e}");
                        break;
                    }
                    Err(e) => {
                        warn!(block = n, "MIP-16 push_block task failed: {e}");
                        break;
                    }
                }
                dirty = true;
            }
        }
        if dirty {
            self.mark_clean_async().await;
        }
    }
}

impl Drop for Mip16Indexer {
    fn drop(&mut self) {
        let _ = self.engine.mark_clean();
    }
}

fn extract_block_postings(
    block: &Block,
    block_hash: BlockHash,
    traced: bool,
    receipts: &[Receipt],
    traces_by_tx: &[Vec<CallTraceFrame>],
) -> BlockEvent {
    let txs = &block.body.transactions;
    let mut postings = Vec::<(u64, u32)>::new();
    for (i, tx) in txs.iter().enumerate() {
        let ti = i as u32;
        let from = tx.sender(&NativeCrypto).ok();
        if let Some(f) = from {
            postings.push((hash_tag_addr(TAG_TX_FROM, &f.0), ti));
        }
        let rc = receipts.get(i);
        let to_addr = match tx.to() {
            TxKind::Call(a) => {
                postings.push((hash_tag_addr(TAG_TX_TO, &a.0), ti));
                if tx.data().len() >= 4 {
                    let sel: [u8; 4] = tx.data()[0..4].try_into().unwrap();
                    postings.push((hash_tag_addr_sel(TAG_TX_TO_SEL, &a.0, &sel), ti));
                }
                Some(a)
            }
            TxKind::Create => from.map(|f| {
                let created = ethrex_common::evm::calculate_create_address(f, tx.nonce());
                postings.push((hash_tag_addr(TAG_TX_TO, &created.0), ti));
                created
            }),
        };
        if !tx.value().is_zero() && rc.is_none_or(|r| r.succeeded) {
            if let Some(f) = from {
                postings.push((hash_tag_addr(TAG_TX_ETH_OUT, &f.0), ti));
            }
            if let Some(t) = to_addr {
                postings.push((hash_tag_addr(TAG_TX_ETH_IN, &t.0), ti));
            }
        }
        if let Some(r) = rc {
            for lg in &r.logs {
                postings.push((hash_tag_addr(TAG_LOG_ADDR, &lg.address.0), ti));
                for (tp, topic) in lg.topics.iter().take(4).enumerate() {
                    postings.push((hash_tag_topic(tp, &topic.0), ti));
                }
                if !lg.topics.is_empty() {
                    postings.push((hash_tag_addr_t0(&lg.address.0, &lg.topics[0].0), ti));
                    if lg.topics.len() >= 2 {
                        postings.push((
                            hash_tag_t0_ti(TAG_LOG_T0_T1, &lg.topics[0].0, &lg.topics[1].0),
                            ti,
                        ));
                    }
                    if lg.topics.len() >= 3 {
                        postings.push((
                            hash_tag_t0_ti(TAG_LOG_T0_T2, &lg.topics[0].0, &lg.topics[2].0),
                            ti,
                        ));
                    }
                }
            }
        }
    }

    for (i, frames) in traces_by_tx.iter().enumerate() {
        let ti = i as u32;
        for root in frames {
            index_call_frame_rec(root, 0, ti, &mut postings);
        }
    }

    BlockEvent {
        block_num: block.header.number,
        block_hash: block_hash.0,
        parent_hash: block.header.parent_hash.0,
        miner: block.header.coinbase.0,
        timestamp: block.header.timestamp,
        traced,
        tx_count: txs.len() as u32,
        postings,
    }
}

fn index_call_frame_rec(
    f: &CallTraceFrame,
    depth: usize,
    ti: u32,
    postings: &mut Vec<(u64, u32)>,
) {
    postings.push((hash_tag_addr(TAG_TRACE_FROM, &f.from.0), ti));
    if let Some(to) = f.to {
        postings.push((hash_tag_addr(TAG_TRACE_TO, &to.0), ti));
        if f.input.len() >= 4 {
            let sel: [u8; 4] = f.input[0..4].try_into().unwrap();
            postings.push((hash_tag_addr_sel(TAG_TRACE_TO_SEL, &to.0, &sel), ti));
        }
    }
    let val = f.value.unwrap_or(U256::zero());
    if !val.is_zero() && !matches!(f.call_type, CallType::DELEGATECALL | CallType::CALLCODE) {
        postings.push((hash_tag_addr(TAG_ETH_OUT, &f.from.0), ti));
        if let Some(to) = f.to {
            postings.push((hash_tag_addr(TAG_ETH_IN, &to.0), ti));
        }
        if depth > 0 {
            postings.push((hash_tag_addr(TAG_INT_ETH_OUT, &f.from.0), ti));
            if let Some(to) = f.to {
                postings.push((hash_tag_addr(TAG_INT_ETH_IN, &to.0), ti));
            }
        }
    }
    for sub in &f.calls {
        index_call_frame_rec(sub, depth + 1, ti, postings);
    }
}

// --- Normative MIP-16 Request Parsing & Validation ---

#[derive(Clone, Copy)]
struct QueryKind {
    primary: &'static str,
    relations: &'static [&'static str],
    filters: &'static [&'static str],
}

const KIND_BLOCKS: QueryKind = QueryKind {
    primary: "blocks",
    relations: &[],
    filters: &["miner"],
};
const KIND_TRANSACTIONS: QueryKind = QueryKind {
    primary: "transactions",
    relations: &["blocks"],
    filters: &["from", "to", "selector"],
};
const KIND_LOGS: QueryKind = QueryKind {
    primary: "logs",
    relations: &["blocks", "transactions"],
    filters: &["address", "topics"],
};
const KIND_TRACES: QueryKind = QueryKind {
    primary: "traces",
    relations: &["blocks", "transactions"],
    filters: &["from", "to", "selector", "includeReverted"],
};
const KIND_TRANSFERS: QueryKind = QueryKind {
    primary: "transfers",
    relations: &["blocks", "transactions"],
    filters: &["from", "to", "includeReverted"],
};

fn is_allowed_field(typ: &str, name: &str) -> bool {
    match typ {
        "blocks" => matches!(
            name,
            "number"
                | "hash"
                | "parentHash"
                | "nonce"
                | "sha3Uncles"
                | "logsBloom"
                | "transactionsRoot"
                | "stateRoot"
                | "receiptsRoot"
                | "miner"
                | "difficulty"
                | "extraData"
                | "size"
                | "gasLimit"
                | "gasUsed"
                | "timestamp"
                | "mixHash"
                | "baseFeePerGas"
                | "withdrawalsRoot"
                | "blobGasUsed"
                | "excessBlobGas"
                | "parentBeaconBlockRoot"
                | "requestsHash"
        ),
        "transactions" => matches!(
            name,
            "hash"
                | "blockHash"
                | "blockNumber"
                | "blockTimestamp"
                | "transactionIndex"
                | "from"
                | "to"
                | "value"
                | "gas"
                | "gasPrice"
                | "maxFeePerGas"
                | "maxPriorityFeePerGas"
                | "maxFeePerBlobGas"
                | "input"
                | "nonce"
                | "type"
                | "accessList"
                | "chainId"
                | "blobVersionedHashes"
                | "authorizationList"
                | "v"
                | "r"
                | "s"
                | "yParity"
                | "status"
                | "cumulativeGasUsed"
                | "gasUsed"
                | "effectiveGasPrice"
                | "contractAddress"
                | "logsBloom"
                | "blobGasUsed"
                | "blobGasPrice"
        ),
        "logs" => matches!(
            name,
            "address"
                | "topics"
                | "data"
                | "blockNumber"
                | "blockHash"
                | "blockTimestamp"
                | "transactionHash"
                | "transactionIndex"
                | "logIndex"
                | "removed"
        ),
        "traces" | "transfers" => matches!(
            name,
            "type"
                | "from"
                | "to"
                | "value"
                | "gas"
                | "gasUsed"
                | "input"
                | "output"
                | "error"
                | "reverted"
                | "blockHash"
                | "blockNumber"
                | "transactionHash"
                | "transactionIndex"
                | "traceAddress"
        ),
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum BlockBound {
    Number(u64),
    Earliest,
    Latest,
    Safe,
    Finalized,
}

struct QueryRequest {
    from: Option<BlockBound>,
    to: Option<BlockBound>,
    desc: bool,
    target: Option<u64>,
    filter: Map<String, Value>,
    fields: HashMap<String, Option<HashSet<String>>>,
}

fn inv(msg: impl Into<String>) -> RpcErr {
    RpcErr::InvalidParams(msg.into())
}

fn unavail(msg: impl Into<String>) -> RpcErr {
    RpcErr::ResourceUnavailable(msg.into())
}

fn decode_hex_u64(s: &str) -> Result<u64, RpcErr> {
    let hex_part = s
        .strip_prefix("0x")
        .ok_or_else(|| inv(format!("invalid hex quantity {s:?}")))?;
    if hex_part.starts_with('+') || (hex_part.len() > 1 && hex_part.starts_with('0')) {
        return Err(inv(format!("invalid hex quantity {s:?}")));
    }
    u64::from_str_radix(hex_part, 16).map_err(|_| inv(format!("invalid hex quantity {s:?}")))
}

fn parse_bound(v: &Value, key: &str) -> Result<BlockBound, RpcErr> {
    let s = v.as_str().ok_or_else(|| inv(format!("invalid {key}")))?;
    match s {
        "earliest" => Ok(BlockBound::Earliest),
        "latest" => Ok(BlockBound::Latest),
        "safe" => Ok(BlockBound::Safe),
        "finalized" => Ok(BlockBound::Finalized),
        _ => Ok(BlockBound::Number(decode_hex_u64(s)?)),
    }
}

fn non_empty_filter_val(v: &Value) -> bool {
    if v.is_null() {
        return false;
    }
    if let Some(arr) = v.as_array() {
        return !arr.is_empty() && !arr.iter().any(Value::is_null);
    }
    true
}

fn parse_request(params: &Option<Vec<Box<RawValue>>>, k: QueryKind) -> Result<QueryRequest, RpcErr> {
    let list = params.as_ref().ok_or_else(|| inv("missing request param"))?;
    if list.len() != 1 {
        return Err(inv("expected exactly 1 parameter"));
    }
    let val: Value = serde_json::from_str(list[0].get()).map_err(|_| inv("invalid JSON"))?;
    let obj = val.as_object().ok_or_else(|| inv("request must be an object"))?;

    let mut req = QueryRequest {
        from: None,
        to: None,
        desc: false,
        target: None,
        filter: Map::new(),
        fields: HashMap::from([(k.primary.to_string(), None)]),
    };

    for (key, v) in obj {
        match key.as_str() {
            "fromBlock" => req.from = Some(parse_bound(v, "fromBlock")?),
            "toBlock" => req.to = Some(parse_bound(v, "toBlock")?),
            "target" => {
                let s = v.as_str().ok_or_else(|| inv("invalid target"))?;
                let n = decode_hex_u64(s)?;
                if n == 0 {
                    return Err(inv("target must be > 0"));
                }
                req.target = Some(n);
            }
            "order" => match v.as_str() {
                Some("asc") => req.desc = false,
                Some("desc") => req.desc = true,
                _ => return Err(inv("order must be asc or desc")),
            },
            "filter" => {
                let fm = v.as_object().ok_or_else(|| inv("filter must be an object"))?;
                for (fname, fval) in fm {
                    if !k.filters.contains(&fname.as_str()) {
                        return Err(inv(format!("unknown filter {fname:?}")));
                    }
                    if fname != "topics" && !non_empty_filter_val(fval) {
                        return Err(inv(format!(
                            "filter {fname:?} must be non-null value or non-empty array"
                        )));
                    }
                }
                req.filter = fm.clone();
            }
            "fields" => {
                let sm = v.as_object().ok_or_else(|| inv("fields must be an object"))?;
                if !sm.contains_key(k.primary) {
                    return Err(inv(format!("fields must select {}", k.primary)));
                }
                let mut fields = HashMap::new();
                for (typ, fval) in sm {
                    if typ != k.primary && !k.relations.contains(&typ.as_str()) {
                        return Err(inv(format!("unsupported relation {typ:?}")));
                    }
                    if fval.as_str() == Some("all") {
                        fields.insert(typ.clone(), None);
                    } else if let Some(arr) = fval.as_array() {
                        if arr.is_empty() {
                            return Err(inv(format!("fields.{typ} must be non-empty")));
                        }
                        let mut set = HashSet::with_capacity(arr.len());
                        for item in arr {
                            let fname = item
                                .as_str()
                                .ok_or_else(|| inv("field names must be strings"))?;
                            if !is_allowed_field(typ, fname) {
                                return Err(inv(format!("unsupported {typ} field {fname:?}")));
                            }
                            set.insert(fname.to_string());
                        }
                        fields.insert(typ.clone(), Some(set));
                    } else {
                        return Err(inv(format!(
                            "fields.{typ} must be \"all\" or a non-empty array"
                        )));
                    }
                }
                req.fields = fields;
            }
            _ => return Err(inv(format!("unknown request key {key:?}"))),
        }
    }
    Ok(req)
}

fn parse_addr_hex(s: &str) -> Result<Address, RpcErr> {
    let h = s.strip_prefix("0x").ok_or_else(|| inv("invalid address"))?;
    if h.len() != 40 {
        return Err(inv(format!("invalid address {s:?}")));
    }
    let bytes = hex::decode(h).map_err(|_| inv(format!("invalid address {s:?}")))?;
    Ok(Address::from_slice(&bytes))
}

fn parse_addresses(v: &Value) -> Result<Vec<Address>, RpcErr> {
    if let Some(s) = v.as_str() {
        return Ok(vec![parse_addr_hex(s)?]);
    }
    let arr = v.as_array().ok_or_else(|| inv("invalid address filter"))?;
    if arr.is_empty() {
        return Err(inv("empty address filter"));
    }
    arr.iter()
        .map(|item| {
            let s = item.as_str().ok_or_else(|| inv("invalid address"))?;
            parse_addr_hex(s)
        })
        .collect()
}

fn parse_sel_hex(s: &str) -> Result<[u8; 4], RpcErr> {
    let h = s.strip_prefix("0x").ok_or_else(|| inv("invalid selector"))?;
    if h.len() != 8 {
        return Err(inv(format!("invalid selector {s:?}")));
    }
    let bytes = hex::decode(h).map_err(|_| inv(format!("invalid selector {s:?}")))?;
    Ok(bytes.try_into().unwrap())
}

fn parse_selectors(v: &Value) -> Result<Vec<[u8; 4]>, RpcErr> {
    if let Some(s) = v.as_str() {
        return Ok(vec![parse_sel_hex(s)?]);
    }
    let arr = v.as_array().ok_or_else(|| inv("invalid selector filter"))?;
    if arr.is_empty() {
        return Err(inv("empty selector filter"));
    }
    arr.iter()
        .map(|item| {
            let s = item.as_str().ok_or_else(|| inv("invalid selector"))?;
            parse_sel_hex(s)
        })
        .collect()
}

fn parse_hash_hex(s: &str) -> Result<H256, RpcErr> {
    let h = s.strip_prefix("0x").ok_or_else(|| inv("invalid topic"))?;
    if h.len() != 64 {
        return Err(inv(format!("invalid topic {s:?}")));
    }
    let bytes = hex::decode(h).map_err(|_| inv(format!("invalid topic {s:?}")))?;
    Ok(H256::from_slice(&bytes))
}

fn parse_topics(v: &Value) -> Result<Vec<Option<Vec<H256>>>, RpcErr> {
    let arr = v
        .as_array()
        .ok_or_else(|| inv("topics must be an array of 1..4 entries"))?;
    if arr.is_empty() || arr.len() > 4 {
        return Err(inv("topics must have 1..4 entries"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        if entry.is_null() {
            out.push(None);
        } else if let Some(s) = entry.as_str() {
            out.push(Some(vec![parse_hash_hex(s)?]));
        } else if let Some(sub) = entry.as_array() {
            if sub.is_empty() {
                return Err(inv("topics entry array must be non-empty"));
            }
            let mut hs = Vec::with_capacity(sub.len());
            for item in sub {
                let s = item
                    .as_str()
                    .ok_or_else(|| inv("topics entry must contain only hashes"))?;
                hs.push(parse_hash_hex(s)?);
            }
            out.push(Some(hs));
        } else {
            return Err(inv("invalid topics entry"));
        }
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct BlockRef {
    number: u64,
    hash: BlockHash,
    parent_hash: BlockHash,
}

impl BlockRef {
    fn to_json(self) -> Value {
        json!({
            "number": hex_u64(self.number),
            "hash": format!("{:#x}", self.hash),
            "parentHash": format!("{:#x}", self.parent_hash),
        })
    }
}

fn load_block_ref(storage: &Store, n: u64) -> Result<BlockRef, RpcErr> {
    let h = storage
        .get_block_header(n)
        .map_err(|e| RpcErr::Internal(e.to_string()))?
        .ok_or_else(|| unavail(format!("header {n} unavailable")))?;
    Ok(BlockRef {
        number: n,
        hash: h.hash(),
        parent_hash: h.parent_hash,
    })
}

fn record_block_hash(
    touched: &mut HashMap<u64, BlockHash>,
    bn: u64,
    h: BlockHash,
) -> Result<(), RpcErr> {
    if let Some(&prev) = touched.get(&bn)
        && prev != h
    {
        return Err(unavail("query range changed during execution"));
    }
    touched.insert(bn, h);
    Ok(())
}

fn verify_canonical(
    storage: &Store,
    from_ref: BlockRef,
    to_ref: BlockRef,
    cur_ref: BlockRef,
    touched: &HashMap<u64, BlockHash>,
) -> Result<(), RpcErr> {
    let check = |bn: u64, want: BlockHash| -> Result<(), RpcErr> {
        let cur = storage
            .get_canonical_block_hash_sync(bn)
            .map_err(|e| RpcErr::Internal(e.to_string()))?;
        if cur != Some(want) {
            return Err(unavail("query range changed during execution"));
        }
        Ok(())
    };
    check(from_ref.number, from_ref.hash)?;
    if to_ref.number != from_ref.number {
        check(to_ref.number, to_ref.hash)?;
    } else if to_ref.hash != from_ref.hash {
        return Err(unavail("query range changed during execution"));
    }
    if cur_ref.number != from_ref.number && cur_ref.number != to_ref.number {
        check(cur_ref.number, cur_ref.hash)?;
    }
    for (&bn, &h) in touched {
        check(bn, h)?;
    }
    Ok(())
}

async fn resolve_range(storage: &Store, req: &QueryRequest) -> Result<(BlockRef, BlockRef), RpcErr> {
    let head = storage
        .get_latest_block_number()
        .map_err(|e| RpcErr::Internal(e.to_string()))?;
    let earliest = storage.get_earliest_block_number().await?;

    let resolve_one = |b: Option<BlockBound>, def: u64| async move {
        let n = match b {
            None => def,
            Some(BlockBound::Earliest) => earliest,
            Some(BlockBound::Latest) => head,
            Some(BlockBound::Safe) => storage
                .get_safe_block_number()
                .await
                .map_err(|e| RpcErr::Internal(e.to_string()))?
                .ok_or_else(|| unavail("safe block unavailable"))?,
            Some(BlockBound::Finalized) => storage
                .get_finalized_block_number()
                .await
                .map_err(|e| RpcErr::Internal(e.to_string()))?
                .ok_or_else(|| unavail("finalized block unavailable"))?,
            Some(BlockBound::Number(n)) => {
                if n > head {
                    return Err(unavail(format!("block {n} exceeds head {head}")));
                }
                n
            }
        };
        load_block_ref(storage, n)
    };

    let (def_from, def_to) = if req.desc { (head, earliest) } else { (earliest, head) };
    let from_ref = resolve_one(req.from, def_from).await?;
    let to_ref = resolve_one(req.to, def_to).await?;
    if (!req.desc && from_ref.number > to_ref.number) || (req.desc && from_ref.number < to_ref.number) {
        return Err(inv(format!(
            "inverted block range {}..{}",
            from_ref.number, to_ref.number
        )));
    }
    Ok((from_ref, to_ref))
}

async fn check_history_range(
    storage: &Store,
    lo: u64,
    hi: u64,
    need_body: bool,
    need_receipts: bool,
    need_state: bool,
) -> Result<(), RpcErr> {
    if hi == 0 || (!need_body && !need_receipts && !need_state) {
        return Ok(());
    }
    let probe_lo = lo.max(1);
    let earliest = storage.get_earliest_block_number().await?;
    if earliest > 1 && probe_lo < earliest {
        return Err(unavail(format!("history before block {earliest} unavailable")));
    }
    let probe = async |bn: u64| -> Result<(), RpcErr> {
        let blk = storage
            .get_block_by_number(bn)
            .await
            .map_err(|e| RpcErr::Internal(e.to_string()))?
            .ok_or_else(|| unavail(format!("block {bn} unavailable")))?;
        let bh = blk.hash();
        if need_receipts {
            if blk.body.transactions.is_empty() {
                // An empty low endpoint can precede pruned receipts; probe the first non-empty block.
                if bn == probe_lo {
                    for cur_bn in (bn + 1)..=hi {
                        let next_blk = storage
                            .get_block_by_number(cur_bn)
                            .await
                            .map_err(|e| RpcErr::Internal(e.to_string()))?
                            .ok_or_else(|| unavail(format!("block {cur_bn} unavailable")))?;
                        if !next_blk.body.transactions.is_empty() {
                            let nbh = next_blk.hash();
                            let _ = require_receipts(storage, &next_blk, nbh).await?;
                            break;
                        }
                    }
                }
            } else {
                let _ = require_receipts(storage, &blk, bh).await?;
            }
        }
        if need_state {
            let min_anc = (bn - 1).saturating_sub(TRACE_REEXEC as u64);
            let mut found = false;
            let mut cur = bn - 1;
            loop {
                let hdr = storage
                    .get_block_header(cur)
                    .map_err(|e| RpcErr::Internal(e.to_string()))?
                    .ok_or_else(|| unavail(format!("parent block {cur} unavailable")))?;
                match storage.state_trie(hdr.hash()) {
                    Ok(Some(_)) => {
                        found = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(e) if matches!(e, ethrex_storage::error::StoreError::StateUnavailable(_)) => {}
                    Err(e) => {
                        return Err(unavail(format!(
                            "historical state for block {bn} unavailable: {e}"
                        )));
                    }
                }
                if cur <= min_anc {
                    break;
                }
                cur -= 1;
            }
            if !found {
                return Err(unavail(format!("historical state for block {bn} unavailable")));
            }
        }
        Ok(())
    };
    probe(probe_lo).await?;
    if hi > probe_lo {
        probe(hi).await?;
    }
    Ok(())
}

fn hex_u64(n: u64) -> String {
    format!("0x{n:x}")
}

fn hex_u256(v: U256) -> String {
    format!("0x{v:x}")
}

fn hex_bytes(b: &[u8]) -> String {
    format!("0x{}", hex::encode(b))
}

fn project_obj(mut obj: Map<String, Value>, sel: Option<&HashSet<String>>) -> Value {
    if let Some(keep) = sel {
        obj.retain(|k, _| keep.contains(k));
    }
    Value::Object(obj)
}

async fn marshal_block(
    storage: &Store,
    n: u64,
    sel: Option<&HashSet<String>>,
) -> Result<(Value, BlockHash), RpcErr> {
    let need_body = sel.is_none_or(|s| s.contains("size"));
    let (header, body, hash) = if need_body {
        let block = storage
            .get_block_by_number(n)
            .await
            .map_err(|e| RpcErr::Internal(e.to_string()))?
            .ok_or_else(|| unavail(format!("block {n} unavailable")))?;
        let hash = block.hash();
        (block.header, block.body, hash)
    } else {
        let hdr = storage
            .get_block_header(n)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
            .ok_or_else(|| unavail(format!("header {n} unavailable")))?;
        let hash = hdr.hash();
        (hdr, BlockBody::default(), hash)
    };
    let rpc_blk = RpcBlock::build(header, body, hash, false)?;
    let mut obj = serde_json::to_value(&rpc_blk)
        .map_err(|e| RpcErr::Internal(e.to_string()))?
        .as_object()
        .cloned()
        .unwrap_or_default();
    if !need_body {
        obj.remove("size");
    }
    obj.remove("transactions");
    obj.remove("uncles");
    obj.remove("withdrawals");
    Ok((project_obj(obj, sel), hash))
}

fn receipt_blob_base_fee(header: &BlockHeader, storage: &Store) -> Option<U256> {
    let config = storage.get_chain_config();
    calculate_base_fee_per_blob_gas(
        header.excess_blob_gas.unwrap_or_default(),
        config
            .get_fork_blob_schedule(header.timestamp)
            .map(|schedule| schedule.base_fee_update_fraction)
            .unwrap_or_default(),
    )
}

fn marshal_merged_tx(
    storage: &Store,
    block: &Block,
    bhash: BlockHash,
    tx: &Transaction,
    rc: Option<&Receipt>,
    idx: usize,
    prev_cum_gas: u64,
    sel: Option<&HashSet<String>>,
) -> Result<Value, RpcErr> {
    let rpc_tx = RpcTransaction::build(tx.clone(), Some(block.header.number), Some(bhash), Some(idx))?;
    let mut obj = serde_json::to_value(&rpc_tx)
        .map_err(|e| RpcErr::Internal(e.to_string()))?
        .as_object()
        .cloned()
        .unwrap_or_default();
    if let Some(eff) = tx.effective_gas_price(block.header.base_fee_per_gas) {
        obj.insert("gasPrice".into(), Value::String(hex_u256(eff)));
    }
    obj.entry("blockTimestamp")
        .or_insert_with(|| Value::String(hex_u64(block.header.timestamp)));
    if let Some(r) = rc {
        let blob_base_fee = receipt_blob_base_fee(&block.header, storage);
        let blk_info = RpcReceiptBlockInfo::from_block_header(block.header.clone());
        let tx_info = RpcReceiptTxInfo::from_transaction(
            tx.clone(),
            idx as u64,
            r.cumulative_gas_used.saturating_sub(prev_cum_gas),
            blob_base_fee,
            block.header.base_fee_per_gas,
        )?;
        let rpc_rc = RpcReceipt::new(r.clone(), tx_info, blk_info, 0, block.header.timestamp);
        if let Value::Object(mut rm) =
            serde_json::to_value(&rpc_rc).map_err(|e| RpcErr::Internal(e.to_string()))?
        {
            rm.remove("logs");
            rm.remove("transactionHash");
            for (k, v) in rm {
                obj.entry(k).or_insert(v);
            }
        }
    }
    Ok(project_obj(obj, sel))
}

fn marshal_log(
    lg: &ethrex_common::types::Log,
    bnum: u64,
    bhash: BlockHash,
    block_timestamp: u64,
    tx_hash: H256,
    tx_idx: usize,
    log_idx: usize,
    sel: Option<&HashSet<String>>,
) -> Value {
    let topics: Vec<Value> = lg
        .topics
        .iter()
        .map(|t| Value::String(format!("{t:#x}")))
        .collect();
    let mut obj = Map::new();
    obj.insert("address".into(), Value::String(format!("{:#x}", lg.address)));
    obj.insert("topics".into(), Value::Array(topics));
    obj.insert("data".into(), Value::String(hex_bytes(&lg.data)));
    obj.insert("blockNumber".into(), Value::String(hex_u64(bnum)));
    obj.insert("blockTimestamp".into(), Value::String(hex_u64(block_timestamp)));
    obj.insert("transactionHash".into(), Value::String(format!("{tx_hash:#x}")));
    obj.insert("transactionIndex".into(), Value::String(hex_u64(tx_idx as u64)));
    obj.insert("blockHash".into(), Value::String(format!("{bhash:#x}")));
    obj.insert("logIndex".into(), Value::String(hex_u64(log_idx as u64)));
    obj.insert("removed".into(), Value::Bool(false));
    project_obj(obj, sel)
}

fn covered_prefix_hi(ctx: &RpcApiContext, lo: u64, hi: u64, need_traces: bool) -> Option<u64> {
    let idx = ctx.mip16.as_ref()?;
    idx.engine().covered_prefix_hi(lo, hi, need_traces, |n| {
        ctx.storage
            .get_canonical_block_hash_sync(n)
            .ok()
            .flatten()
            .map(|h| h.0)
    })
}

fn query_candidates_batch_plan_checked<P>(
    ctx: &RpcApiContext,
    plan: P,
    lo: u64,
    hi: u64,
    desc: bool,
    need_traces: bool,
    max_blocks: usize,
) -> Option<(Vec<BlockTx>, u64, bool)>
where
    P: FnMut(u32, bool) -> Option<Vec<Vec<u64>>>,
{
    let idx = ctx.mip16.as_ref()?;
    idx.engine().query_candidates_batch_plan_checked(
        plan,
        lo,
        hi,
        desc,
        need_traces,
        max_blocks,
        |n| {
            ctx.storage
                .get_canonical_block_hash_sync(n)
                .ok()
                .flatten()
                .map(|h| h.0)
        },
    )
}

fn limit_for(req: &QueryRequest) -> usize {
    req.target
        .map(|t| t.min(DEFAULT_MAX_OBJECTS as u64) as usize)
        .unwrap_or(DEFAULT_MAX_OBJECTS)
}

fn needs_receipt_fields(req: &QueryRequest) -> bool {
    let Some(sel) = req.fields.get("transactions") else {
        return false;
    };
    let Some(keep) = sel else {
        return true;
    };
    const RECEIPT_FIELDS: &[&str] = &[
        "status",
        "cumulativeGasUsed",
        "gasUsed",
        "effectiveGasPrice",
        "contractAddress",
        "logsBloom",
        "blobGasUsed",
        "blobGasPrice",
    ];
    RECEIPT_FIELDS.iter().any(|&f| keep.contains(f))
}

async fn require_receipts(
    storage: &Store,
    blk: &Block,
    bh: BlockHash,
) -> Result<Vec<Receipt>, RpcErr> {
    if blk.body.transactions.is_empty() {
        return Ok(Vec::new());
    }
    let rcs = storage
        .get_receipts_for_block(&bh)
        .await
        .map_err(|e| unavail(format!("receipts for block {} unavailable: {e}", blk.header.number)))?;
    if rcs.len() != blk.body.transactions.len() {
        return Err(unavail(format!(
            "incomplete receipts for block {}",
            blk.header.number
        )));
    }
    Ok(rcs)
}

#[allow(clippy::too_many_arguments)]
async fn finish_response(
    storage: &Store,
    primary: &str,
    items: Vec<Value>,
    req: &QueryRequest,
    from_ref: BlockRef,
    to_ref: BlockRef,
    cursor: u64,
    mut ref_blocks: Vec<u64>,
    mut ref_txs: Vec<BlockTx>,
    mut touched: HashMap<u64, BlockHash>,
) -> Result<Value, RpcErr> {
    let mut data = Map::new();
    data.insert(primary.to_string(), Value::Array(items));

    if primary != "blocks"
        && let Some(blk_sel) = req.fields.get("blocks")
    {
        ref_blocks.sort_unstable();
        ref_blocks.dedup();
        if req.desc {
            ref_blocks.reverse();
        }
        let mut blks = Vec::with_capacity(ref_blocks.len());
        for bn in ref_blocks {
            let (bm, bh) = marshal_block(storage, bn, blk_sel.as_ref()).await?;
            record_block_hash(&mut touched, bn, bh)?;
            blks.push(bm);
        }
        data.insert("blocks".to_string(), Value::Array(blks));
    }

    if primary != "transactions"
        && let Some(tx_sel) = req.fields.get("transactions")
    {
        ref_txs.sort_unstable();
        ref_txs.dedup();
        if req.desc {
            ref_txs.reverse();
        }
        let need_rc = needs_receipt_fields(req);
        let mut tx_objs = Vec::with_capacity(ref_txs.len());
        let mut cached: Option<(u64, Block, BlockHash, Vec<Receipt>)> = None;
        for bt in ref_txs {
            if cached.as_ref().is_none_or(|c| c.0 != bt.block_num) {
                let blk = storage
                    .get_block_by_number(bt.block_num)
                    .await
                    .map_err(|e| RpcErr::Internal(e.to_string()))?
                    .ok_or_else(|| unavail(format!("block {} unavailable", bt.block_num)))?;
                let bh = blk.hash();
                record_block_hash(&mut touched, bt.block_num, bh)?;
                let rcs = if need_rc {
                    require_receipts(storage, &blk, bh).await?
                } else {
                    Vec::new()
                };
                cached = Some((bt.block_num, blk, bh, rcs));
            }
            let (_, ref blk, bh, ref rcs) = *cached.as_ref().unwrap();
            let ti = bt.tx_index as usize;
            let Some(tx) = blk.body.transactions.get(ti) else {
                return Err(unavail("query range changed during execution"));
            };
            let prev_gas = if ti > 0 {
                rcs.get(ti - 1).map_or(0, |r| r.cumulative_gas_used)
            } else {
                0
            };
            tx_objs.push(marshal_merged_tx(
                storage,
                blk,
                bh,
                tx,
                rcs.get(ti),
                ti,
                prev_gas,
                tx_sel.as_ref(),
            )?);
        }
        data.insert("transactions".to_string(), Value::Array(tx_objs));
    }

    let cur_ref = if cursor == from_ref.number {
        from_ref
    } else if cursor == to_ref.number {
        to_ref
    } else {
        load_block_ref(storage, cursor)?
    };
    record_block_hash(&mut touched, cursor, cur_ref.hash)?;
    verify_canonical(storage, from_ref, to_ref, cur_ref, &touched)?;

    Ok(json!({
        "data": Value::Object(data),
        "fromBlock": from_ref.to_json(),
        "toBlock": to_ref.to_json(),
        "cursorBlock": cur_ref.to_json(),
    }))
}

// --- 5 Public MIP-16 RPC Dispatch Entrypoints ---

pub async fn query_blocks(
    params: &Option<Vec<Box<RawValue>>>,
    ctx: RpcApiContext,
) -> Result<Value, RpcErr> {
    let req = parse_request(params, KIND_BLOCKS)?;
    let miners = match req.filter.get("miner") {
        Some(v) => Some(parse_addresses(v)?),
        None => None,
    };
    let (from_ref, to_ref) = resolve_range(&ctx.storage, &req).await?;
    let (from, to) = (from_ref.number, to_ref.number);
    let (lo, hi) = if req.desc { (to, from) } else { (from, to) };
    let mut touched = HashMap::new();
    let limit = limit_for(&req);
    let sel = req.fields.get("blocks").and_then(Option::as_ref);
    if sel.is_none_or(|s| s.contains("size")) {
        check_history_range(&ctx.storage, lo, hi, true, false, false).await?;
    }
    let deadline = Instant::now() + PAGE_SCAN_BUDGET;
    let mut scanned = 0usize;
    let mut items = Vec::new();
    let mut cursor;
    let mut cur = from;
    loop {
        if scanned > 0 && scanned % YIELD_EVERY_BLOCKS == 0 {
            tokio::task::yield_now().await;
        }
        let hdr = ctx
            .storage
            .get_block_header(cur)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
            .ok_or_else(|| unavail(format!("header {cur} unavailable")))?;
        if miners.as_ref().is_none_or(|ms| ms.contains(&hdr.coinbase)) {
            let (bm, bh) = marshal_block(&ctx.storage, cur, sel).await?;
            record_block_hash(&mut touched, cur, bh)?;
            items.push(bm);
        }
        scanned += 1;
        cursor = cur;
        if items.len() >= limit
            || cur == to
            || scanned >= MAX_SCAN_BLOCKS_PER_PAGE
            || Instant::now() >= deadline
        {
            break;
        }
        cur = if req.desc { cur - 1 } else { cur + 1 };
    }
    finish_response(
        &ctx.storage,
        "blocks",
        items,
        &req,
        from_ref,
        to_ref,
        cursor,
        vec![],
        vec![],
        touched,
    )
    .await
}

pub async fn query_transactions(
    params: &Option<Vec<Box<RawValue>>>,
    ctx: RpcApiContext,
) -> Result<Value, RpcErr> {
    let req = parse_request(params, KIND_TRANSACTIONS)?;
    let froms = match req.filter.get("from") {
        Some(v) => Some(parse_addresses(v)?),
        None => None,
    };
    let tos = match req.filter.get("to") {
        Some(v) => Some(parse_addresses(v)?),
        None => None,
    };
    let sels = match req.filter.get("selector") {
        Some(v) => Some(parse_selectors(v)?),
        None => None,
    };
    let (from_ref, to_ref) = resolve_range(&ctx.storage, &req).await?;
    let (from, to) = (from_ref.number, to_ref.number);
    let mut touched = HashMap::new();
    let (lo, hi) = if req.desc { (to, from) } else { (from, to) };
    let limit = limit_for(&req);
    let sel = req.fields.get("transactions").and_then(Option::as_ref);
    let need_rc = needs_receipt_fields(&req);
    check_history_range(&ctx.storage, lo, hi, true, need_rc, false).await?;

    let from_raw: Option<Vec<[u8; 20]>> =
        froms.as_ref().map(|v| v.iter().map(|a| a.0).collect());
    let to_raw: Option<Vec<[u8; 20]>> =
        tos.as_ref().map(|v| v.iter().map(|a| a.0).collect());
    let plan = |flags: u32, all_traced: bool| {
        build_tx_clauses(flags, all_traced, from_raw.as_deref(), to_raw.as_deref(), sels.as_deref())
    };

    let match_tx = |tx: &Transaction| -> bool {
        let sender = tx.sender(&NativeCrypto).ok();
        if let Some(ref fs) = froms
            && sender.is_none_or(|f| !fs.contains(&f))
        {
            return false;
        }
        if let Some(ref ts) = tos {
            let TxKind::Call(t) = tx.to() else {
                return false;
            };
            if !ts.contains(&t) {
                return false;
            }
        }
        if let Some(ref ss) = sels {
            if tx.data().len() < 4 {
                return false;
            }
            let prefix: [u8; 4] = tx.data()[0..4].try_into().unwrap();
            if !ss.contains(&prefix) {
                return false;
            }
        }
        true
    };

    let deadline = Instant::now() + PAGE_SCAN_BUDGET;
    let mut scanned = 0usize;
    let mut items = Vec::new();
    let mut ref_blocks = Vec::new();
    let mut cursor = to;

    let scan_raw_range = async |range_from: u64,
                                    range_to: u64,
                                    items: &mut Vec<Value>,
                                    ref_blocks: &mut Vec<u64>,
                                    touched: &mut HashMap<u64, BlockHash>,
                                    scanned: &mut usize,
                                    cursor: &mut u64|
           -> Result<bool, RpcErr> {
        let mut cur = range_from;
        loop {
            if *scanned > 0 && *scanned % YIELD_EVERY_BLOCKS == 0 {
                tokio::task::yield_now().await;
            }
            let blk = ctx
                .storage
                .get_block_by_number(cur)
                .await
                .map_err(|e| RpcErr::Internal(e.to_string()))?
                .ok_or_else(|| unavail(format!("block {cur} unavailable")))?;
            let bh = blk.hash();
            if !blk.body.transactions.is_empty() {
                let rcs = if need_rc {
                    require_receipts(&ctx.storage, &blk, bh).await?
                } else {
                    Vec::new()
                };
                let indices: Vec<usize> = if req.desc {
                    (0..blk.body.transactions.len()).rev().collect()
                } else {
                    (0..blk.body.transactions.len()).collect()
                };
                let mut block_matched = false;
                for ti in indices {
                    let tx = &blk.body.transactions[ti];
                    if match_tx(tx) {
                        let prev_gas = if ti > 0 {
                            rcs.get(ti - 1).map_or(0, |r| r.cumulative_gas_used)
                        } else {
                            0
                        };
                        items.push(marshal_merged_tx(
                            &ctx.storage,
                            &blk,
                            bh,
                            tx,
                            rcs.get(ti),
                            ti,
                            prev_gas,
                            sel,
                        )?);
                        ref_blocks.push(cur);
                        block_matched = true;
                    }
                }
                if block_matched {
                    record_block_hash(touched, cur, bh)?;
                }
            }
            *scanned += 1;
            *cursor = cur;
            if items.len() >= limit
                || *scanned >= MAX_SCAN_BLOCKS_PER_PAGE
                || Instant::now() >= deadline
            {
                return Ok(true);
            }
            if cur == range_to {
                return Ok(false);
            }
            cur = if req.desc { cur - 1 } else { cur + 1 };
        }
    };

    let idx_setup = covered_prefix_hi(&ctx, lo, hi, false).and_then(|cov_hi| {
        query_candidates_batch_plan_checked(&ctx, plan, lo, cov_hi, req.desc, false, 64)
            .map(|first_batch| (cov_hi, first_batch))
    });

    if let Some((cov_hi, first_batch)) = idx_setup {
        let mut stopped = false;
        if req.desc && cov_hi < hi {
            stopped = scan_raw_range(
                hi,
                cov_hi + 1,
                &mut items,
                &mut ref_blocks,
                &mut touched,
                &mut scanned,
                &mut cursor,
            )
            .await?;
        }
        if !stopped {
            let (mut cands, mut last_blk, mut has_more) = first_batch;
            let (mut cur_lo, mut cur_hi) = (lo, cov_hi);
            let idx_end = if req.desc { lo } else { cov_hi };
            loop {
                let mut i = 0usize;
                while i < cands.len() {
                    let bn = cands[i].block_num;
                    let mut j = i;
                    while j < cands.len() && cands[j].block_num == bn {
                        j += 1;
                    }
                    let blk = ctx
                        .storage
                        .get_block_by_number(bn)
                        .await
                        .map_err(|e| RpcErr::Internal(e.to_string()))?
                        .ok_or_else(|| unavail(format!("block {bn} unavailable")))?;
                    let bh = blk.hash();
                    let rcs = if need_rc {
                        require_receipts(&ctx.storage, &blk, bh).await?
                    } else {
                        Vec::new()
                    };
                    let mut block_matched = false;
                    for cand in &cands[i..j] {
                        let ti = cand.tx_index as usize;
                        let Some(tx) = blk.body.transactions.get(ti) else {
                            return Err(unavail("query range changed during execution"));
                        };
                        if match_tx(tx) {
                            let prev_gas = if ti > 0 {
                                rcs.get(ti - 1).map_or(0, |r| r.cumulative_gas_used)
                            } else {
                                0
                            };
                            items.push(marshal_merged_tx(
                                &ctx.storage,
                                &blk,
                                bh,
                                tx,
                                rcs.get(ti),
                                ti,
                                prev_gas,
                                sel,
                            )?);
                            ref_blocks.push(bn);
                            block_matched = true;
                        }
                    }
                    if block_matched {
                        record_block_hash(&mut touched, bn, bh)?;
                    }
                    scanned += 1;
                    cursor = bn;
                    if items.len() >= limit
                        || scanned >= MAX_SCAN_BLOCKS_PER_PAGE
                        || Instant::now() >= deadline
                    {
                        stopped = true;
                        break;
                    }
                    i = j;
                }
                if stopped {
                    break;
                }
                if !has_more {
                    cursor = idx_end;
                    if Instant::now() >= deadline {
                        stopped = true;
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    cursor = last_blk;
                    stopped = true;
                    break;
                }
                if req.desc {
                    cur_hi = last_blk - 1;
                } else {
                    cur_lo = last_blk + 1;
                }
                let Some(next_batch) = query_candidates_batch_plan_checked(
                    &ctx, plan, cur_lo, cur_hi, req.desc, false, 64,
                ) else {
                    return Err(unavail("query range changed during execution"));
                };
                (cands, last_blk, has_more) = next_batch;
            }
        }
        if !stopped && !req.desc && cov_hi < hi {
            let _ = scan_raw_range(
                cov_hi + 1,
                hi,
                &mut items,
                &mut ref_blocks,
                &mut touched,
                &mut scanned,
                &mut cursor,
            )
            .await?;
        }
    } else {
        let _ = scan_raw_range(
            from,
            to,
            &mut items,
            &mut ref_blocks,
            &mut touched,
            &mut scanned,
            &mut cursor,
        )
        .await?;
    }

    finish_response(
        &ctx.storage,
        "transactions",
        items,
        &req,
        from_ref,
        to_ref,
        cursor,
        ref_blocks,
        vec![],
        touched,
    )
    .await
}

pub async fn query_logs(
    params: &Option<Vec<Box<RawValue>>>,
    ctx: RpcApiContext,
) -> Result<Value, RpcErr> {
    let req = parse_request(params, KIND_LOGS)?;
    let addrs = match req.filter.get("address") {
        Some(v) => Some(parse_addresses(v)?),
        None => None,
    };
    let topics = match req.filter.get("topics") {
        Some(v) => parse_topics(v)?,
        None => Vec::new(),
    };
    let (from_ref, to_ref) = resolve_range(&ctx.storage, &req).await?;
    let (from, to) = (from_ref.number, to_ref.number);
    let mut touched = HashMap::new();
    let (lo, hi) = if req.desc { (to, from) } else { (from, to) };
    let limit = limit_for(&req);
    let sel = req.fields.get("logs").and_then(Option::as_ref);
    check_history_range(&ctx.storage, lo, hi, true, true, false).await?;

    let addr_raw: Option<Vec<[u8; 20]>> =
        addrs.as_ref().map(|v| v.iter().map(|a| a.0).collect());
    let topics_raw: Vec<Option<Vec<[u8; 32]>>> = topics
        .iter()
        .map(|e| e.as_ref().map(|ts| ts.iter().map(|t| t.0).collect()))
        .collect();
    let plan = |flags: u32, _all_traced: bool| {
        build_log_clauses(flags, addr_raw.as_deref(), &topics_raw)
    };

    let match_log = |lg: &ethrex_common::types::Log| -> bool {
        if let Some(ref as_) = addrs
            && !as_.contains(&lg.address)
        {
            return false;
        }
        if lg.topics.len() < topics.len() {
            return false;
        }
        for (pos, want) in topics.iter().enumerate() {
            let Some(ws) = want else { continue };
            if !ws.contains(&lg.topics[pos]) {
                return false;
            }
        }
        true
    };

    let mut items = Vec::new();
    let mut ref_blocks = Vec::new();
    let mut ref_txs = Vec::new();
    let mut cursor = to;

    let scan_block = async |bn: u64, tx_subset: Option<&HashSet<u32>>| -> Result<(BlockHash, Vec<(Value, u32)>), RpcErr> {
        let blk = ctx
            .storage
            .get_block_by_number(bn)
            .await
            .map_err(|e| RpcErr::Internal(e.to_string()))?
            .ok_or_else(|| unavail(format!("block {bn} unavailable")))?;
        let bh = blk.hash();
        if tx_subset.is_some_and(|s| s.iter().any(|&ti| (ti as usize) >= blk.body.transactions.len())) {
            return Err(unavail("query range changed during execution"));
        }
        if blk.body.transactions.is_empty() {
            return Ok((bh, Vec::new()));
        }
        let rcs = require_receipts(&ctx.storage, &blk, bh).await?;
        if tx_subset.is_some_and(|s| s.iter().any(|&ti| (ti as usize) >= rcs.len())) {
            return Err(unavail("query range changed during execution"));
        }
        let mut out = Vec::new();
        let mut log_idx = 0usize;
        for (ti, r) in rcs.iter().enumerate() {
            let tx_ok = tx_subset.is_none_or(|s| s.contains(&(ti as u32)));
            let tx_hash = if tx_ok {
                blk.body.transactions[ti].hash(&NativeCrypto)
            } else {
                H256::zero()
            };
            for lg in &r.logs {
                if tx_ok && match_log(lg) {
                    out.push((
                        marshal_log(lg, bn, bh, blk.header.timestamp, tx_hash, ti, log_idx, sel),
                        ti as u32,
                    ));
                }
                log_idx += 1;
            }
        }
        if req.desc {
            out.reverse();
        }
        Ok((bh, out))
    };

    let deadline = Instant::now() + PAGE_SCAN_BUDGET;
    let mut scanned = 0usize;

    let scan_raw_range = async |range_from: u64,
                                    range_to: u64,
                                    items: &mut Vec<Value>,
                                    ref_blocks: &mut Vec<u64>,
                                    ref_txs: &mut Vec<BlockTx>,
                                    touched: &mut HashMap<u64, BlockHash>,
                                    scanned: &mut usize,
                                    cursor: &mut u64|
           -> Result<bool, RpcErr> {
        let mut cur = range_from;
        loop {
            if *scanned > 0 && *scanned % YIELD_EVERY_BLOCKS == 0 {
                tokio::task::yield_now().await;
            }
            let (bh, matched) = scan_block(cur, None).await?;
            if !matched.is_empty() {
                record_block_hash(touched, cur, bh)?;
            }
            for (v, ti) in matched {
                items.push(v);
                ref_blocks.push(cur);
                ref_txs.push(BlockTx {
                    block_num: cur,
                    tx_index: ti,
                });
            }
            *scanned += 1;
            *cursor = cur;
            if items.len() >= limit
                || *scanned >= MAX_SCAN_BLOCKS_PER_PAGE
                || Instant::now() >= deadline
            {
                return Ok(true);
            }
            if cur == range_to {
                return Ok(false);
            }
            cur = if req.desc { cur - 1 } else { cur + 1 };
        }
    };

    let idx_setup = covered_prefix_hi(&ctx, lo, hi, false).and_then(|cov_hi| {
        query_candidates_batch_plan_checked(&ctx, plan, lo, cov_hi, req.desc, false, 64)
            .map(|first_batch| (cov_hi, first_batch))
    });

    if let Some((cov_hi, first_batch)) = idx_setup {
        let mut stopped = false;
        if req.desc && cov_hi < hi {
            stopped = scan_raw_range(
                hi,
                cov_hi + 1,
                &mut items,
                &mut ref_blocks,
                &mut ref_txs,
                &mut touched,
                &mut scanned,
                &mut cursor,
            )
            .await?;
        }
        if !stopped {
            let (mut cands, mut last_blk, mut has_more) = first_batch;
            let (mut cur_lo, mut cur_hi) = (lo, cov_hi);
            let idx_end = if req.desc { lo } else { cov_hi };
            loop {
                let mut i = 0usize;
                while i < cands.len() {
                    let bn = cands[i].block_num;
                    let mut sub = HashSet::new();
                    while i < cands.len() && cands[i].block_num == bn {
                        sub.insert(cands[i].tx_index);
                        i += 1;
                    }
                    let (bh, matched) = scan_block(bn, Some(&sub)).await?;
                    if !matched.is_empty() {
                        record_block_hash(&mut touched, bn, bh)?;
                    }
                    for (v, ti) in matched {
                        items.push(v);
                        ref_blocks.push(bn);
                        ref_txs.push(BlockTx {
                            block_num: bn,
                            tx_index: ti,
                        });
                    }
                    scanned += 1;
                    cursor = bn;
                    if items.len() >= limit
                        || scanned >= MAX_SCAN_BLOCKS_PER_PAGE
                        || Instant::now() >= deadline
                    {
                        stopped = true;
                        break;
                    }
                }
                if stopped {
                    break;
                }
                if !has_more {
                    cursor = idx_end;
                    if Instant::now() >= deadline {
                        stopped = true;
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    cursor = last_blk;
                    stopped = true;
                    break;
                }
                if req.desc {
                    cur_hi = last_blk - 1;
                } else {
                    cur_lo = last_blk + 1;
                }
                let Some(next_batch) = query_candidates_batch_plan_checked(
                    &ctx, plan, cur_lo, cur_hi, req.desc, false, 64,
                ) else {
                    return Err(unavail("query range changed during execution"));
                };
                (cands, last_blk, has_more) = next_batch;
            }
        }
        if !stopped && !req.desc && cov_hi < hi {
            let _ = scan_raw_range(
                cov_hi + 1,
                hi,
                &mut items,
                &mut ref_blocks,
                &mut ref_txs,
                &mut touched,
                &mut scanned,
                &mut cursor,
            )
            .await?;
        }
    } else {
        let _ = scan_raw_range(
            from,
            to,
            &mut items,
            &mut ref_blocks,
            &mut ref_txs,
            &mut touched,
            &mut scanned,
            &mut cursor,
        )
        .await?;
    }

    finish_response(
        &ctx.storage,
        "logs",
        items,
        &req,
        from_ref,
        to_ref,
        cursor,
        ref_blocks,
        ref_txs,
        touched,
    )
    .await
}

struct FlatFrame {
    typ: &'static str,
    from: Address,
    to: Option<Address>,
    value: U256,
    gas: u64,
    gas_used: u64,
    input: Vec<u8>,
    output: Vec<u8>,
    error: Option<String>,
    reverted: bool,
    block_hash: BlockHash,
    block_number: u64,
    tx_hash: H256,
    tx_index: u64,
    trace_address: Vec<u64>,
}

impl FlatFrame {
    fn to_json(&self, sel: Option<&HashSet<String>>) -> Value {
        let mut obj = Map::new();
        obj.insert("type".into(), Value::String(self.typ.to_string()));
        obj.insert("from".into(), Value::String(format!("{:#x}", self.from)));
        obj.insert(
            "to".into(),
            match self.to {
                Some(a) => Value::String(format!("{a:#x}")),
                None => Value::Null,
            },
        );
        obj.insert("value".into(), Value::String(hex_u256(self.value)));
        obj.insert("gas".into(), Value::String(hex_u64(self.gas)));
        obj.insert("gasUsed".into(), Value::String(hex_u64(self.gas_used)));
        obj.insert("input".into(), Value::String(hex_bytes(&self.input)));
        obj.insert("output".into(), Value::String(hex_bytes(&self.output)));
        obj.insert(
            "error".into(),
            match &self.error {
                Some(e) => Value::String(e.clone()),
                None => Value::Null,
            },
        );
        obj.insert("reverted".into(), Value::Bool(self.reverted));
        obj.insert(
            "blockHash".into(),
            Value::String(format!("{:#x}", self.block_hash)),
        );
        obj.insert("blockNumber".into(), Value::String(hex_u64(self.block_number)));
        obj.insert(
            "transactionHash".into(),
            Value::String(format!("{:#x}", self.tx_hash)),
        );
        obj.insert("transactionIndex".into(), Value::String(hex_u64(self.tx_index)));
        obj.insert(
            "traceAddress".into(),
            Value::Array(self.trace_address.iter().map(|&n| Value::from(n)).collect()),
        );
        project_obj(obj, sel)
    }
}

fn call_type_str(ct: &CallType) -> &'static str {
    match ct {
        CallType::CALL => "CALL",
        CallType::CALLCODE => "CALLCODE",
        CallType::STATICCALL => "STATICCALL",
        CallType::DELEGATECALL => "DELEGATECALL",
        CallType::CREATE => "CREATE",
        CallType::CREATE2 => "CREATE2",
        CallType::SELFDESTRUCT => "SELFDESTRUCT",
    }
}

#[allow(clippy::too_many_arguments)]
fn flatten_call_frame(
    f: &CallTraceFrame,
    bhash: BlockHash,
    bnum: u64,
    tx_hash: H256,
    tx_idx: u64,
    path: &mut Vec<u64>,
    anc_reverted: bool,
    include_reverted: bool,
    out: &mut Vec<FlatFrame>,
) {
    let reverted = anc_reverted || f.error.is_some();
    if !reverted || include_reverted {
        out.push(FlatFrame {
            typ: call_type_str(&f.call_type),
            from: f.from,
            to: f.to,
            value: f.value.unwrap_or(U256::zero()),
            gas: f.gas,
            gas_used: f.gas_used,
            input: f.input.to_vec(),
            output: f.output.to_vec(),
            error: f.error.clone(),
            reverted,
            block_hash: bhash,
            block_number: bnum,
            tx_hash,
            tx_index: tx_idx,
            trace_address: path.clone(),
        });
    }
    for (ci, sub) in f.calls.iter().enumerate() {
        path.push(ci as u64);
        flatten_call_frame(
            sub,
            bhash,
            bnum,
            tx_hash,
            tx_idx,
            path,
            reverted,
            include_reverted,
            out,
        );
        path.pop();
    }
}

async fn query_frames(
    params: &Option<Vec<Box<RawValue>>>,
    ctx: RpcApiContext,
    k: QueryKind,
    transfers_only: bool,
) -> Result<Value, RpcErr> {
    let req = parse_request(params, k)?;
    let froms = match req.filter.get("from") {
        Some(v) => Some(parse_addresses(v)?),
        None => None,
    };
    let tos = match req.filter.get("to") {
        Some(v) => Some(parse_addresses(v)?),
        None => None,
    };
    let sels = match req.filter.get("selector") {
        Some(v) => Some(parse_selectors(v)?),
        None => None,
    };
    let include_reverted = match req.filter.get("includeReverted") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| inv("includeReverted must be boolean"))?,
        None => false,
    };
    let (from_ref, to_ref) = resolve_range(&ctx.storage, &req).await?;
    let (from, to) = (from_ref.number, to_ref.number);
    let mut touched = HashMap::new();
    let (lo, hi) = if req.desc { (to, from) } else { (from, to) };
    let limit = limit_for(&req);
    let sel = req.fields.get(k.primary).and_then(Option::as_ref);
    let need_rc = needs_receipt_fields(&req);
    check_history_range(&ctx.storage, lo, hi, true, need_rc, true).await?;

    let from_raw: Option<Vec<[u8; 20]>> =
        froms.as_ref().map(|v| v.iter().map(|a| a.0).collect());
    let to_raw: Option<Vec<[u8; 20]>> =
        tos.as_ref().map(|v| v.iter().map(|a| a.0).collect());
    let plan = |flags: u32, _all_traced: bool| {
        build_frame_clauses(flags, transfers_only, from_raw.as_deref(), to_raw.as_deref(), sels.as_deref())
    };

    let match_frame = |ff: &FlatFrame| -> bool {
        if transfers_only
            && (ff.value.is_zero() || ff.typ == "DELEGATECALL" || ff.typ == "CALLCODE")
        {
            return false;
        }
        if let Some(ref fs) = froms
            && !fs.contains(&ff.from)
        {
            return false;
        }
        if let Some(ref ts) = tos
            && ff.to.is_none_or(|t| !ts.contains(&t))
        {
            return false;
        }
        if let Some(ref ss) = sels {
            if ff.input.len() < 4 {
                return false;
            }
            let prefix: [u8; 4] = ff.input[0..4].try_into().unwrap();
            if !ss.contains(&prefix) {
                return false;
            }
        }
        true
    };

    let deadline = Instant::now() + TRACE_TIMEOUT;
    let mut scanned = 0usize;
    let mut items = Vec::new();
    let mut ref_blocks = Vec::new();
    let mut ref_txs = Vec::new();
    let mut cursor = to;

    let scan_block = async |bn: u64, tx_set: Option<&HashSet<u32>>| -> Result<(Option<BlockHash>, Vec<(Value, u32)>), RpcErr> {
        if bn == 0 {
            return Ok((None, Vec::new()));
        }
        let blk = ctx
            .storage
            .get_block_by_number(bn)
            .await
            .map_err(|e| RpcErr::Internal(e.to_string()))?
            .ok_or_else(|| unavail(format!("block {bn} unavailable")))?;
        let bh = blk.hash();
        if blk.body.transactions.is_empty() {
            return Ok((Some(bh), Vec::new()));
        }
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let rem = remaining();
        if rem.is_zero() {
            return Err(RpcErr::LimitExceeded(format!(
                "{TRACE_TIMEOUT_MSG} at block {bn}"
            )));
        }
        let permit = acquire_rpc_evm_permit(RpcEvmClass::Heavy, Some(rem), TRACE_TIMEOUT_MSG)
            .await
            .map_err(|e| match e {
                RpcErr::Internal(ref m) if m == TRACE_TIMEOUT_MSG => {
                    RpcErr::LimitExceeded(format!("{TRACE_TIMEOUT_MSG} at block {bn}"))
                }
                RpcErr::LimitExceeded(_) => e,
                other => other,
            })?;
        let rem = remaining();
        if rem.is_zero() {
            return Err(RpcErr::LimitExceeded(format!(
                "{TRACE_TIMEOUT_MSG} at block {bn}"
            )));
        }
        let parents = tokio::time::timeout(
            rem,
            ctx.blockchain
                .trace_parents(blk.header.parent_hash, TRACE_REEXEC),
        )
        .await
        .map_err(|_| RpcErr::LimitExceeded(format!("{TRACE_TIMEOUT_MSG} at block {bn}")))?
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("Parent Block not Found") || msg.contains("Exceeded max amount") {
                unavail(format!("historical state unavailable for block {bn}: {msg}"))
            } else {
                RpcErr::Internal(msg)
            }
        })?;
        let rem = remaining();
        if rem.is_zero() {
            return Err(RpcErr::LimitExceeded(format!(
                "{TRACE_TIMEOUT_MSG} at block {bn}"
            )));
        }
        let blockchain = ctx.blockchain.clone();
        let traced = spawn_rpc_evm_blocking_with_timeout(
            permit,
            rem,
            TRACE_TIMEOUT_MSG,
            move |cancelled| {
                for b in parents.blocks_to_replay().iter().chain(std::iter::once(&blk)) {
                    for tx in &b.body.transactions {
                        let _ = tx.sender(&NativeCrypto);
                    }
                }
                blockchain
                    .trace_block_calls_with_cancel(&blk, parents, false, false, &cancelled)
                    .map_err(|e| {
                        let msg = e.to_string();
                        let lower = msg.to_ascii_lowercase();
                        if lower.contains("timeout")
                            || lower.contains("timed out")
                            || lower.contains("cancel")
                        {
                            RpcErr::LimitExceeded(format!(
                                "{TRACE_TIMEOUT_MSG} at block {bn}: {msg}"
                            ))
                        } else if msg.contains("Parent Block not Found")
                            || msg.contains("Exceeded max amount")
                        {
                            unavail(format!("historical state unavailable for block {bn}: {msg}"))
                        } else {
                            RpcErr::Internal(msg)
                        }
                    })
            },
        )
        .await
        .map_err(|e| match e {
            RpcErr::Internal(ref m) if m == TRACE_TIMEOUT_MSG => {
                RpcErr::LimitExceeded(format!("{TRACE_TIMEOUT_MSG} at block {bn}"))
            }
            other => other,
        })?;

        let mut flat = Vec::new();
        let mut path = Vec::new();
        for (ti, (tx_hash, frames)) in traced.into_iter().enumerate() {
            if let Some(set) = tx_set
                && !set.contains(&(ti as u32))
            {
                continue;
            }
            for root in &frames {
                path.clear();
                flatten_call_frame(
                    root,
                    bh,
                    bn,
                    tx_hash,
                    ti as u64,
                    &mut path,
                    false,
                    include_reverted,
                    &mut flat,
                );
            }
        }
        let mut matched: Vec<(Value, u32)> = flat
            .into_iter()
            .filter(|ff| match_frame(ff))
            .map(|ff| {
                let ti = ff.tx_index as u32;
                (ff.to_json(sel), ti)
            })
            .collect();
        if req.desc {
            matched.reverse();
        }
        Ok((Some(bh), matched))
    };

    let mut completed_any = false;
    let mut last_done_blk = from;

    let scan_raw_range = async |range_from: u64,
                                    range_to: u64,
                                    items: &mut Vec<Value>,
                                    ref_blocks: &mut Vec<u64>,
                                    ref_txs: &mut Vec<BlockTx>,
                                    touched: &mut HashMap<u64, BlockHash>,
                                    scanned: &mut usize,
                                    completed_any: &mut bool,
                                    last_done_blk: &mut u64,
                                    cursor: &mut u64|
           -> Result<bool, RpcErr> {
        let mut cur = range_from;
        loop {
            if *scanned > 0 && *scanned % YIELD_EVERY_BLOCKS == 0 {
                tokio::task::yield_now().await;
            }
            let (bh, matched) = match scan_block(cur, None).await {
                Ok(v) => v,
                Err(RpcErr::LimitExceeded(_)) if *completed_any => {
                    *cursor = *last_done_blk;
                    return Ok(true);
                }
                Err(e) => return Err(e),
            };
            if let Some(h) = bh
                && !matched.is_empty()
            {
                record_block_hash(touched, cur, h)?;
            }
            for (v, ti) in matched {
                items.push(v);
                ref_blocks.push(cur);
                ref_txs.push(BlockTx {
                    block_num: cur,
                    tx_index: ti,
                });
            }
            *scanned += 1;
            *completed_any = true;
            *last_done_blk = cur;
            *cursor = cur;
            if items.len() >= limit
                || *scanned >= MAX_SCAN_BLOCKS_PER_PAGE
                || Instant::now() >= deadline
            {
                return Ok(true);
            }
            if cur == range_to {
                return Ok(false);
            }
            cur = if req.desc { cur - 1 } else { cur + 1 };
        }
    };

    let idx_setup = covered_prefix_hi(&ctx, lo, hi, true).and_then(|cov_hi| {
        query_candidates_batch_plan_checked(&ctx, plan, lo, cov_hi, req.desc, true, 64)
            .map(|first_batch| (cov_hi, first_batch))
    });

    if let Some((cov_hi, first_batch)) = idx_setup {
        let mut stopped = false;
        if req.desc && cov_hi < hi {
            stopped = scan_raw_range(
                hi,
                cov_hi + 1,
                &mut items,
                &mut ref_blocks,
                &mut ref_txs,
                &mut touched,
                &mut scanned,
                &mut completed_any,
                &mut last_done_blk,
                &mut cursor,
            )
            .await?;
        }
        if !stopped {
            let (mut cands, mut last_blk, mut has_more) = first_batch;
            let (mut cur_lo, mut cur_hi) = (lo, cov_hi);
            let idx_start = if req.desc { cov_hi } else { lo };
            let idx_end = if req.desc { lo } else { cov_hi };
            'idx_loop: loop {
                let mut i = 0usize;
                while i < cands.len() {
                    let bn = cands[i].block_num;
                    if bn != idx_start
                        && (!completed_any
                            || (req.desc && bn + 1 < last_done_blk)
                            || (!req.desc && bn > last_done_blk + 1))
                    {
                        completed_any = true;
                        last_done_blk = if req.desc { bn + 1 } else { bn - 1 };
                    }
                    let mut sub = HashSet::new();
                    while i < cands.len() && cands[i].block_num == bn {
                        sub.insert(cands[i].tx_index);
                        i += 1;
                    }
                    let (bh, matched) = match scan_block(bn, Some(&sub)).await {
                        Ok(v) => v,
                        Err(RpcErr::LimitExceeded(_)) if completed_any => {
                            cursor = last_done_blk;
                            stopped = true;
                            break 'idx_loop;
                        }
                        Err(e) => return Err(e),
                    };
                    if let Some(h) = bh
                        && !matched.is_empty()
                    {
                        record_block_hash(&mut touched, bn, h)?;
                    }
                    for (v, ti) in matched {
                        items.push(v);
                        ref_blocks.push(bn);
                        ref_txs.push(BlockTx {
                            block_num: bn,
                            tx_index: ti,
                        });
                    }
                    scanned += 1;
                    completed_any = true;
                    last_done_blk = bn;
                    cursor = bn;
                    if items.len() >= limit
                        || scanned >= MAX_SCAN_BLOCKS_PER_PAGE
                        || Instant::now() >= deadline
                    {
                        stopped = true;
                        break 'idx_loop;
                    }
                }
                if !has_more {
                    completed_any = true;
                    last_done_blk = idx_end;
                    cursor = idx_end;
                    if Instant::now() >= deadline {
                        stopped = true;
                    }
                    break;
                }
                completed_any = true;
                last_done_blk = last_blk;
                if Instant::now() >= deadline {
                    cursor = last_blk;
                    stopped = true;
                    break;
                }
                if req.desc {
                    cur_hi = last_blk - 1;
                } else {
                    cur_lo = last_blk + 1;
                }
                let Some(next_batch) = query_candidates_batch_plan_checked(
                    &ctx, plan, cur_lo, cur_hi, req.desc, true, 64,
                ) else {
                    return Err(unavail("query range changed during execution"));
                };
                (cands, last_blk, has_more) = next_batch;
            }
        }
        if !stopped && !req.desc && cov_hi < hi {
            let _ = scan_raw_range(
                cov_hi + 1,
                hi,
                &mut items,
                &mut ref_blocks,
                &mut ref_txs,
                &mut touched,
                &mut scanned,
                &mut completed_any,
                &mut last_done_blk,
                &mut cursor,
            )
            .await?;
        }
    } else {
        let _ = scan_raw_range(
            from,
            to,
            &mut items,
            &mut ref_blocks,
            &mut ref_txs,
            &mut touched,
            &mut scanned,
            &mut completed_any,
            &mut last_done_blk,
            &mut cursor,
        )
        .await?;
    }

    finish_response(
        &ctx.storage,
        k.primary,
        items,
        &req,
        from_ref,
        to_ref,
        cursor,
        ref_blocks,
        ref_txs,
        touched,
    )
    .await
}

pub async fn query_traces(
    params: &Option<Vec<Box<RawValue>>>,
    ctx: RpcApiContext,
) -> Result<Value, RpcErr> {
    query_frames(params, ctx, KIND_TRACES, false).await
}

pub async fn query_transfers(
    params: &Option<Vec<Box<RawValue>>>,
    ctx: RpcApiContext,
) -> Result<Value, RpcErr> {
    query_frames(params, ctx, KIND_TRANSFERS, true).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{BlockBody, EIP4844Transaction, Log, TxType};

    #[test]
    fn quantity_syntax_and_range() {
        for (raw, expected) in [("0x0", 0), ("0xaF", 175), ("0xffffffffffffffff", u64::MAX)] {
            assert_eq!(decode_hex_u64(raw).ok(), Some(expected));
        }
        for raw in ["0x+1", "0x01", "0x", "0x10000000000000000", "1"] {
            assert!(decode_hex_u64(raw).is_err(), "{raw}");
        }
    }

    #[tokio::test]
    async fn marshal_blob_tx_and_log_include_blob_gas_price_and_block_timestamp() {
        let storage = crate::test_utils::setup_store().await;
        let ts = 1_750_000_123u64;
        let excess = 10_000_000u64;
        let header = BlockHeader {
            number: 42,
            timestamp: ts,
            base_fee_per_gas: Some(1_000_000_000),
            excess_blob_gas: Some(excess),
            ..Default::default()
        };
        let bhash = header.hash();
        let tx = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id: storage.get_chain_config().chain_id,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            max_fee_per_gas: U256::from(2_000_000_000u64),
            gas: 21_000,
            to: Address::from_low_u64_be(0x1234),
            value: U256::zero(),
            data: Default::default(),
            access_list: Vec::new(),
            max_fee_per_blob_gas: U256::from(100_000_000_000u64),
            blob_versioned_hashes: vec![H256::from_low_u64_be(1)],
            signature_y_parity: U256::zero(),
            signature_r: U256::from(1u64),
            signature_s: U256::from(1u64),
            ..Default::default()
        });
        let rc = Receipt {
            tx_type: TxType::EIP4844,
            succeeded: true,
            cumulative_gas_used: 21_000,
            logs: Vec::new(),
            payer: None,
            frame_receipts: None,
        };
        let blk = Block {
            header: header.clone(),
            body: BlockBody {
                transactions: vec![tx.clone()],
                ..Default::default()
            },
        };
        let expected_blob_fee = receipt_blob_base_fee(&header, &storage).unwrap();
        assert!(
            expected_blob_fee > U256::from(1),
            "expected non-trivial blob fee, got {expected_blob_fee}"
        );

        let tx_json = marshal_merged_tx(&storage, &blk, bhash, &tx, Some(&rc), 0, 0, None).unwrap();
        assert_eq!(
            tx_json.get("blobGasPrice").and_then(Value::as_str),
            Some(format!("{expected_blob_fee:#x}").as_str())
        );
        assert_eq!(
            tx_json.get("blockTimestamp").and_then(Value::as_str),
            Some(hex_u64(ts).as_str())
        );

        let log = Log {
            address: Address::from_low_u64_be(0x5678),
            topics: vec![H256::from_low_u64_be(0xaa)],
            data: Default::default(),
        };
        let log_json = marshal_log(&log, 42, bhash, ts, H256::from_low_u64_be(0xbb), 0, 0, None);
        assert_eq!(
            log_json.get("blockTimestamp").and_then(Value::as_str),
            Some(hex_u64(ts).as_str())
        );
    }

    #[tokio::test]
    async fn rpc_fault_matrix_pruned_startup_earliest_and_indexed_availability() {
        use ethrex_common::types::{BlockBody, LegacyTransaction, Log, TxType};
        use std::sync::atomic::{AtomicU64, Ordering};

        static CNT: AtomicU64 = AtomicU64::new(0);
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
            "target/test_ethrex_mip16_rpc_fault_{}_{}",
            std::process::id(),
            CNT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let to_addr = Address::from_low_u64_be(0x22);
        let log_addr = Address::from_low_u64_be(0x33);
        let topic0 = H256::from_low_u64_be(0x44);

        let mk_tx = |nonce: u64| -> Transaction {
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce,
                gas_price: U256::from(1_000_000_000u64),
                gas: 21_000,
                to: TxKind::Call(to_addr),
                value: U256::from(100),
                data: vec![0xa9, 0x05, 0x9c, 0xbb, 0, 0, 0, 0].into(),
                v: U256::from(0x1b),
                r: U256::from(1u64),
                s: U256::from(1u64),
                ..Default::default()
            })
        };
        let mk_rc = || -> Receipt {
            Receipt {
                tx_type: TxType::Legacy,
                succeeded: true,
                cumulative_gas_used: 21_000,
                logs: vec![Log {
                    address: log_addr,
                    topics: vec![topic0],
                    data: vec![0xde, 0xad].into(),
                }],
                frame_receipts: None,
                payer: None,
            }
        };

        let build_store = async |prune_below: u64, omit_receipts_at: Option<u64>| -> Store {
            let store = crate::test_utils::setup_store().await;
            let gen_hdr = store.get_block_header(0).unwrap().unwrap();
            let mut prev_hash = gen_hdr.hash();
            let mut canon = Vec::new();
            for n in 1..=5u64 {
                let header = BlockHeader {
                    parent_hash: prev_hash,
                    number: n,
                    gas_limit: 30_000_000,
                    timestamp: 1_700_000_000 + n * 12,
                    ..Default::default()
                };
                let bh = header.hash();
                if n < prune_below {
                    store.add_block_header(bh, header).await.unwrap();
                    store.add_block_number(bh, n).await.unwrap();
                } else {
                    let blk = Block::new(
                        header,
                        BlockBody { transactions: vec![mk_tx(n)], ..Default::default() },
                    );
                    store.add_block(blk).await.unwrap();
                    if omit_receipts_at != Some(n) {
                        store.add_receipts(bh, vec![mk_rc()]).await.unwrap();
                    }
                }
                canon.push((n, bh));
                prev_hash = bh;
            }
            let (last_n, last_h) = canon.pop().unwrap();
            store.forkchoice_update(canon, last_n, last_h, None, None).await.unwrap();
            if prune_below > 0 {
                store.update_earliest_block_number(prune_below).await.unwrap();
            }
            store
        };

        let mk_params = |v: Value| -> Option<Vec<Box<RawValue>>> {
            Some(vec![RawValue::from_string(v.to_string()).unwrap()])
        };

        // 1. Pruned fresh startup: blocks 1..=2 lack bodies/receipts, earliest=3, 3..=5 present.
        let pruned_store = build_store(3, None).await;
        let idx = Arc::new(Mip16Indexer::open(&dir, &pruned_store).unwrap());
        let mut ctx_idx = crate::test_utils::context_without_p2p(pruned_store.clone()).into_detached();
        ctx_idx.mip16 = Some(Arc::clone(&idx));
        let ctx_raw = crate::test_utils::context_without_p2p(pruned_store.clone()).into_detached();

        idx.sync_to_head(&ctx_idx.storage, &ctx_idx.blockchain).await;
        assert_eq!(idx.engine().indexed_range(), Some((3, 5)));

        // 2. Omitted bound == explicit "earliest" on pruned node.
        let blk_omitted = query_blocks(
            &mk_params(json!({"fields": {"blocks": ["number"]}})),
            ctx_idx.clone(),
        )
        .await
        .unwrap();
        let blk_earliest = query_blocks(
            &mk_params(json!({"fromBlock": "earliest", "toBlock": "latest", "fields": {"blocks": ["number"]}})),
            ctx_idx.clone(),
        )
        .await
        .unwrap();
        assert_eq!(blk_omitted["fromBlock"]["number"], "0x3");
        assert_eq!(blk_omitted, blk_earliest);

        // 3. Indexed vs unindexed parity (ASC & DESC) on transactions and logs.
        for desc in [false, true] {
            let (fb, tb, ord) = if desc { ("0x5", "0x3", "desc") } else { ("0x3", "0x5", "asc") };
            let tx_p = mk_params(json!({
                "fromBlock": fb, "toBlock": tb, "order": ord,
                "filter": { "to": format!("{to_addr:#x}") }
            }));
            let want_tx = query_transactions(&tx_p, ctx_raw.clone()).await.unwrap();
            let got_tx = query_transactions(&tx_p, ctx_idx.clone()).await.unwrap();
            assert_eq!(got_tx["data"]["transactions"].as_array().unwrap().len(), 3);
            assert_eq!(got_tx, want_tx);

            let lg_p = mk_params(json!({
                "fromBlock": fb, "toBlock": tb, "order": ord,
                "filter": { "address": format!("{log_addr:#x}"), "topics": [format!("{topic0:#x}")] }
            }));
            let want_lg = query_logs(&lg_p, ctx_raw.clone()).await.unwrap();
            let got_lg = query_logs(&lg_p, ctx_idx.clone()).await.unwrap();
            assert_eq!(got_lg["data"]["logs"].as_array().unwrap().len(), 3);
            assert_eq!(got_lg, want_lg);
        }

        // 4. 0-hit indexed queries over pruned prefix (0x1..0x5) MUST return ResourceUnavailable (-32001).
        let miss = format!("{:#x}", Address::from_low_u64_be(0xdead));
        for res in [
            query_transactions(&mk_params(json!({"fromBlock": "0x1", "toBlock": "0x5", "filter": {"to": &miss}})), ctx_idx.clone()).await,
            query_logs(&mk_params(json!({"fromBlock": "0x1", "toBlock": "0x5", "filter": {"address": &miss}})), ctx_idx.clone()).await,
            query_traces(&mk_params(json!({"fromBlock": "0x1", "toBlock": "0x5", "filter": {"from": &miss}})), ctx_idx.clone()).await,
            query_transfers(&mk_params(json!({"fromBlock": "0x1", "toBlock": "0x5", "filter": {"from": &miss}})), ctx_idx.clone()).await,
        ] {
            assert!(matches!(res, Err(RpcErr::ResourceUnavailable(_))), "expected ResourceUnavailable, got {res:?}");
        }

        // 5. Missing receipts on block 3 while index covers 3..=5: logs & full txs fail with
        //    ResourceUnavailable, while hash-only txs succeed.
        let no_rc_store = build_store(3, Some(3)).await;
        let mut ctx_no_rc = crate::test_utils::context_without_p2p(no_rc_store).into_detached();
        ctx_no_rc.mip16 = Some(Arc::clone(&idx));
        assert!(matches!(
            query_logs(&mk_params(json!({"fromBlock": "0x3", "toBlock": "0x5", "filter": {"address": &miss}})), ctx_no_rc.clone()).await,
            Err(RpcErr::ResourceUnavailable(_))
        ));
        assert!(matches!(
            query_transactions(&mk_params(json!({"fromBlock": "0x3", "toBlock": "0x5", "filter": {"to": &miss}})), ctx_no_rc.clone()).await,
            Err(RpcErr::ResourceUnavailable(_))
        ));
        let ok_hash_only = query_transactions(
            &mk_params(json!({
                "fromBlock": "0x3", "toBlock": "0x5",
                "filter": {"to": &miss},
                "fields": {"transactions": ["hash"]}
            })),
            ctx_no_rc,
        )
        .await
        .unwrap();
        assert!(ok_hash_only["data"]["transactions"].as_array().unwrap().is_empty());

        // 6. Partial index coverage (index lags head by 1 block): covered prefix 3..=4 uses index
        //    and uncovered tail 5..=5 is scanned directly in both ASC and DESC order.
        idx.engine().rollback_to(4).unwrap();
        assert_eq!(idx.engine().indexed_range(), Some((3, 4)));
        assert_eq!(covered_prefix_hi(&ctx_idx, 3, 5, false), Some(4));
        for desc in [false, true] {
            let (fb, tb, ord) = if desc { ("0x5", "0x3", "desc") } else { ("0x3", "0x5", "asc") };
            let tx_p = mk_params(json!({
                "fromBlock": fb, "toBlock": tb, "order": ord,
                "filter": { "to": format!("{to_addr:#x}") }
            }));
            let want_tx = query_transactions(&tx_p, ctx_raw.clone()).await.unwrap();
            let got_tx = query_transactions(&tx_p, ctx_idx.clone()).await.unwrap();
            assert_eq!(got_tx["data"]["transactions"].as_array().unwrap().len(), 3);
            assert_eq!(got_tx, want_tx);

            let lg_p = mk_params(json!({
                "fromBlock": fb, "toBlock": tb, "order": ord,
                "filter": { "address": format!("{log_addr:#x}"), "topics": [format!("{topic0:#x}")] }
            }));
            let want_lg = query_logs(&lg_p, ctx_raw.clone()).await.unwrap();
            let got_lg = query_logs(&lg_p, ctx_idx.clone()).await.unwrap();
            assert_eq!(got_lg["data"]["logs"].as_array().unwrap().len(), 3);
            assert_eq!(got_lg, want_lg);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_unsupported_total_difficulty_and_root_fields() {
        let mk = |v: Value| Some(vec![RawValue::from_string(v.to_string()).unwrap()]);
        assert!(matches!(
            parse_request(
                &mk(json!({"fields": {"blocks": ["totalDifficulty"]}})),
                KIND_BLOCKS
            ),
            Err(RpcErr::InvalidParams(_))
        ));
        assert!(matches!(
            parse_request(
                &mk(json!({"fields": {"transactions": ["root"]}})),
                KIND_TRANSACTIONS
            ),
            Err(RpcErr::InvalidParams(_))
        ));
    }

    #[tokio::test]
    async fn normalizes_dynamic_fee_gas_price_with_base_fee() {
        let storage = crate::test_utils::setup_store().await;
        let header = BlockHeader {
            number: 10,
            timestamp: 1_750_000_000,
            base_fee_per_gas: Some(10),
            ..Default::default()
        };
        let bhash = header.hash();
        let tx = Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(2u64),
            max_fee_per_gas: U256::from(100u64),
            gas_limit: 21_000,
            to: TxKind::Call(Address::from_low_u64_be(0x1234)),
            value: U256::zero(),
            data: Default::default(),
            access_list: Vec::new(),
            signature_y_parity: U256::zero(),
            signature_r: U256::one(),
            signature_s: U256::one(),
            ..Default::default()
        });
        let rc = Receipt {
            tx_type: TxType::EIP1559,
            succeeded: true,
            cumulative_gas_used: 21_000,
            logs: Vec::new(),
            payer: None,
            frame_receipts: None,
        };
        let blk = Block {
            header,
            body: BlockBody {
                transactions: vec![tx.clone()],
                ..Default::default()
            },
        };

        // Without receipt (e.g. selecting only `gasPrice`): must still return effective gas price 12 (0xc).
        let only_gp: HashSet<String> = ["gasPrice".to_string()].into_iter().collect();
        let tx_no_rc =
            marshal_merged_tx(&storage, &blk, bhash, &tx, None, 0, 0, Some(&only_gp)).unwrap();
        assert_eq!(tx_no_rc.get("gasPrice").and_then(Value::as_str), Some("0xc"));

        // With receipt: `gasPrice` and `effectiveGasPrice` must agree (0xc), not maxFeePerGas (0x64).
        let tx_with_rc =
            marshal_merged_tx(&storage, &blk, bhash, &tx, Some(&rc), 0, 0, None).unwrap();
        assert_eq!(tx_with_rc.get("gasPrice").and_then(Value::as_str), Some("0xc"));
        assert_eq!(
            tx_with_rc.get("effectiveGasPrice").and_then(Value::as_str),
            Some("0xc")
        );
    }
}
