#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Zero-trust Ethereum JSON-RPC client pinned to a cryptographically verified block header.
//!
//! Every state read (`balance`, `nonce`, `storage`, `code`, `block_hash`) is independently verified
//! against the trusted `state_root` / `block_hash` before being returned or memoized.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{AccountState, BlockHeader, ChainConfig, Code, GenericTransaction},
};
use ethrex_crypto::NativeCrypto;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::error::VerifiedRpcError;
use crate::evm::{VerifiedCallOutput, execute_verified_call};
use crate::verify::{
    MAX_MPT_PROOF_NODES, parse_hex_address, parse_hex_bytes, parse_hex_h256, parse_hex_slot_key,
    parse_hex_u64, parse_hex_u256, parse_rpc_block_header, verify_account_proof,
    verify_block_header_hash, verify_bytecode, verify_storage_proof,
};

/// Maximum upstream JSON-RPC HTTP response size accepted (8 MiB).
pub const MAX_RPC_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum verified contract bytecode length accepted (2 MiB, ~85x EIP-170).
pub const MAX_BYTECODE_BYTES: usize = 2 * 1024 * 1024;
/// Default upstream HTTP RPC request timeout.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum slots requested in a single `eth_getProof` call.
pub const MAX_BATCH_SLOTS: usize = 256;

const MAX_CACHE_ACCOUNTS: usize = 65_536;
const MAX_CACHE_SLOTS: usize = 262_144;
const MAX_CACHE_CODES: usize = 16_384;
const MAX_CACHE_BLOCK_HASHES: usize = 1_024;

/// Cryptographic verification statistics accumulated by a [`VerifiedRpcClient`] or a single
/// [`VerifiedRpcClient::verified_call`] execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProofSummary {
    pub accounts_verified: u64,
    pub slots_verified: u64,
    pub code_bytes_verified: u64,
    pub block_headers_verified: u64,
    pub cache_hits: u64,
    pub verify_time_us: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ProofCounters {
    pub accounts_verified: u64,
    pub slots_verified: u64,
    pub code_bytes_verified: u64,
    pub block_headers_verified: u64,
    pub cache_hits: u64,
    pub verify_time_ns: u64,
}

impl ProofCounters {
    pub(crate) fn to_summary(self) -> ProofSummary {
        ProofSummary {
            accounts_verified: self.accounts_verified,
            slots_verified: self.slots_verified,
            code_bytes_verified: self.code_bytes_verified,
            block_headers_verified: self.block_headers_verified,
            cache_hits: self.cache_hits,
            verify_time_us: self.verify_time_ns / 1_000,
        }
    }
}

struct VerifiedCache {
    accounts: HashMap<Address, Option<AccountState>>,
    storage: HashMap<(Address, H256), U256>,
    codes: HashMap<H256, Code>,
    /// Tracks verified contract addresses owning each `code_hash` so `VmDatabase::get_account_code`
    /// can fetch & verify bytecode by address when LEVM requests it by hash.
    code_owners: HashMap<H256, Address>,
    /// Verified ancestor block hashes `(block_number -> (block_hash, parent_hash))`.
    block_hashes: HashMap<u64, (H256, H256)>,
    counters: ProofCounters,
}

impl VerifiedCache {
    fn new(block_number: u64, block_hash: H256, parent_hash: H256) -> Self {
        let mut block_hashes = HashMap::new();
        block_hashes.insert(block_number, (block_hash, parent_hash));
        Self {
            accounts: HashMap::new(),
            storage: HashMap::new(),
            codes: HashMap::new(),
            code_owners: HashMap::new(),
            block_hashes,
            counters: ProofCounters::default(),
        }
    }

    fn insert_account(&mut self, address: Address, account: Option<AccountState>) {
        if self.accounts.len() >= MAX_CACHE_ACCOUNTS && !self.accounts.contains_key(&address) {
            // Keep `code_owners` coherent with `accounts` on bounded eviction.
            self.accounts.clear();
            self.code_owners.clear();
        }
        if let Some(acct) = account
            && acct.code_hash != *EMPTY_KECCAK_HASH
        {
            self.code_owners.insert(acct.code_hash, address);
        }
        self.accounts.insert(address, account);
    }

    fn insert_slot(&mut self, address: Address, slot: H256, value: U256) {
        if self.storage.len() >= MAX_CACHE_SLOTS && !self.storage.contains_key(&(address, slot)) {
            self.storage.clear();
        }
        self.storage.insert((address, slot), value);
    }

    fn insert_code(&mut self, code_hash: H256, code: Code) {
        if self.codes.len() >= MAX_CACHE_CODES && !self.codes.contains_key(&code_hash) {
            self.codes.clear();
        }
        self.codes.insert(code_hash, code);
    }

    fn insert_block_hash(&mut self, number: u64, hash: H256, parent_hash: H256) {
        if self.block_hashes.len() >= MAX_CACHE_BLOCK_HASHES
            && !self.block_hashes.contains_key(&number)
        {
            self.block_hashes.clear();
        }
        self.block_hashes.insert(number, (hash, parent_hash));
    }
}

/// Optional configuration for [`VerifiedRpcClient`].
#[derive(Clone, Debug)]
pub struct VerifiedRpcConfig {
    pub chain_config: ChainConfig,
    pub timeout: Duration,
}

impl Default for VerifiedRpcConfig {
    fn default() -> Self {
        Self {
            chain_config: mainnet_chain_config(),
            timeout: DEFAULT_RPC_TIMEOUT,
        }
    }
}

/// Cryptographically verified Ethereum JSON-RPC client pinned to one trusted block header.
///
/// Cloning is cheap (`Arc`-backed) and shares the verified state cache and proof counters.
#[derive(Clone)]
pub struct VerifiedRpcClient {
    inner: Arc<VerifiedRpcInner>,
    /// Optional per-call telemetry sink so overlapping `verified_call` invocations report exact,
    /// race-free per-call [`ProofSummary`] metrics.
    call_counters: Option<Arc<Mutex<ProofCounters>>>,
}

struct VerifiedRpcInner {
    rpc_url: String,
    redacted_url: String,
    http: reqwest::blocking::Client,
    header: BlockHeader,
    block_hash: H256,
    block_hash_hex: String,
    /// True iff `header` itself was authenticated (caller-trusted header or verified against a
    /// trusted `block_hash`). State-root-only clients leave execution-environment header fields
    /// unauthenticated and are strictly limited to verified state reads (`balance`, `nonce`,
    /// `storage`, `code`).
    header_authenticated: bool,
    chain_config: ChainConfig,
    next_req_id: AtomicU64,
    cache: Mutex<VerifiedCache>,
}

impl std::fmt::Debug for VerifiedRpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedRpcClient")
            .field("rpc_url", &self.inner.redacted_url)
            .field("block_number", &self.inner.header.number)
            .field("block_hash", &self.inner.block_hash)
            .field("state_root", &self.inner.header.state_root)
            .field("chain_id", &self.inner.chain_config.chain_id)
            .finish()
    }
}

impl VerifiedRpcClient {
    /// Construct a client pinned directly to a caller-trusted [`BlockHeader`].
    pub fn from_trusted_header(
        rpc_url: &str,
        header: BlockHeader,
        config: VerifiedRpcConfig,
    ) -> Result<Self, VerifiedRpcError> {
        let (validated_url, redacted_url) = validate_http_url(rpc_url)?;
        let http = build_http_client(config.timeout)?;
        let block_hash = header.compute_block_hash(&NativeCrypto);
        let block_hash_hex = format!("{block_hash:#x}");
        let cache = VerifiedCache::new(header.number, block_hash, header.parent_hash);
        Ok(Self {
            inner: Arc::new(VerifiedRpcInner {
                rpc_url: validated_url,
                redacted_url,
                http,
                header,
                block_hash,
                block_hash_hex,
                header_authenticated: true,
                chain_config: config.chain_config,
                next_req_id: AtomicU64::new(1),
                cache: Mutex::new(cache),
            }),
            call_counters: None,
        })
    }

    /// Fetch `eth_getBlockByHash(trusted_block_hash, false)` from the untrusted RPC, verify
    /// `keccak256(rlp(header)) == trusted_block_hash`, and return a pinned [`VerifiedRpcClient`].
    pub fn from_trusted_block_hash(
        rpc_url: &str,
        trusted_block_hash: H256,
        config: VerifiedRpcConfig,
    ) -> Result<Self, VerifiedRpcError> {
        let (validated_url, redacted_url) = validate_http_url(rpc_url)?;
        let http = build_http_client(config.timeout)?;
        let req_id = AtomicU64::new(1);

        let result = raw_rpc_call(
            &http,
            &validated_url,
            &redacted_url,
            &req_id,
            "eth_getBlockByHash",
            json!([format!("{trusted_block_hash:#x}"), false]),
        )?;
        if result.is_null() {
            return Err(VerifiedRpcError::HeaderMismatch(format!(
                "upstream RPC returned null for trusted block hash {trusted_block_hash:#x}"
            )));
        }

        let start = Instant::now();
        let header = parse_rpc_block_header(&result)?;
        verify_block_header_hash(&header, trusted_block_hash)?;
        // Also cross-check optional JSON "hash" field if provided by the upstream RPC.
        if let Some(json_hash_str) = result.get("hash").and_then(|v| v.as_str()) {
            let json_hash = parse_hex_h256(json_hash_str)?;
            if json_hash != trusted_block_hash {
                return Err(VerifiedRpcError::HeaderMismatch(format!(
                    "block JSON hash {json_hash:#x} != trusted block hash {trusted_block_hash:#x}"
                )));
            }
        }
        let elapsed_ns = start.elapsed().as_nanos() as u64;

        let mut cache = VerifiedCache::new(header.number, trusted_block_hash, header.parent_hash);
        cache.counters.block_headers_verified = 1;
        cache.counters.verify_time_ns = elapsed_ns;

        Ok(Self {
            inner: Arc::new(VerifiedRpcInner {
                rpc_url: validated_url,
                redacted_url,
                http,
                header,
                block_hash: trusted_block_hash,
                block_hash_hex: format!("{trusted_block_hash:#x}"),
                header_authenticated: true,
                chain_config: config.chain_config,
                next_req_id: req_id,
                cache: Mutex::new(cache),
            }),
            call_counters: None,
        })
    }

    /// Fetch `eth_getBlockByNumber(block_number, false)` from the untrusted RPC, verify that
    /// `header.number == block_number`, `header.state_root == trusted_state_root`, and
    /// `keccak256(rlp(header)) == json.hash` (if present), and return a pinned [`VerifiedRpcClient`].
    pub fn from_trusted_block_number_and_state_root(
        rpc_url: &str,
        block_number: u64,
        trusted_state_root: H256,
        config: VerifiedRpcConfig,
    ) -> Result<Self, VerifiedRpcError> {
        let (validated_url, redacted_url) = validate_http_url(rpc_url)?;
        let http = build_http_client(config.timeout)?;
        let req_id = AtomicU64::new(1);

        let result = raw_rpc_call(
            &http,
            &validated_url,
            &redacted_url,
            &req_id,
            "eth_getBlockByNumber",
            json!([format!("0x{block_number:x}"), false]),
        )?;
        if result.is_null() {
            return Err(VerifiedRpcError::HeaderMismatch(format!(
                "upstream RPC returned null for block #{block_number}"
            )));
        }

        let start = Instant::now();
        let header = parse_rpc_block_header(&result)?;
        if header.number != block_number {
            return Err(VerifiedRpcError::HeaderMismatch(format!(
                "upstream RPC returned block #{} for requested block #{block_number}",
                header.number
            )));
        }
        if header.state_root != trusted_state_root {
            return Err(VerifiedRpcError::HeaderMismatch(format!(
                "block #{block_number} state_root mismatch: expected {trusted_state_root:#x}, got {:#x}",
                header.state_root
            )));
        }
        let block_hash = header.compute_block_hash(&NativeCrypto);
        if let Some(json_hash_str) = result.get("hash").and_then(|v| v.as_str()) {
            let json_hash = parse_hex_h256(json_hash_str)?;
            if json_hash != block_hash {
                return Err(VerifiedRpcError::HeaderMismatch(format!(
                    "block #{block_number} JSON hash {json_hash:#x} != computed RLP hash {block_hash:#x}"
                )));
            }
        }
        let elapsed_ns = start.elapsed().as_nanos() as u64;

        let mut cache = VerifiedCache::new(header.number, block_hash, header.parent_hash);
        cache.counters.verify_time_ns = elapsed_ns;

        Ok(Self {
            inner: Arc::new(VerifiedRpcInner {
                rpc_url: validated_url,
                redacted_url,
                http,
                header,
                block_hash,
                block_hash_hex: format!("{block_hash:#x}"),
                header_authenticated: false,
                chain_config: config.chain_config,
                next_req_id: req_id,
                cache: Mutex::new(cache),
            }),
            call_counters: None,
        })
    }

    pub fn header(&self) -> &BlockHeader {
        &self.inner.header
    }

    pub fn block_hash(&self) -> H256 {
        self.inner.block_hash
    }

    pub fn block_number(&self) -> u64 {
        self.inner.header.number
    }

    pub fn state_root(&self) -> H256 {
        self.inner.header.state_root
    }

    pub fn chain_config(&self) -> ChainConfig {
        self.inner.chain_config
    }

    pub fn is_header_authenticated(&self) -> bool {
        self.inner.header_authenticated
    }

    pub fn redacted_rpc_url(&self) -> &str {
        &self.inner.redacted_url
    }

    /// Return cumulative cryptographic verification statistics for this client.
    pub fn proof_summary(&self) -> ProofSummary {
        self.inner
            .cache
            .lock()
            .map(|c| c.counters)
            .unwrap_or_default()
            .to_summary()
    }

    pub(crate) fn with_call_counters(&self, sink: Arc<Mutex<ProofCounters>>) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            call_counters: Some(sink),
        }
    }

    fn record_counters(&self, cache: &mut VerifiedCache, f: impl Fn(&mut ProofCounters)) {
        f(&mut cache.counters);
        if let Some(ref sink) = self.call_counters
            && let Ok(mut local) = sink.lock()
        {
            f(&mut local);
        }
    }

    /// Fetch and cryptographically verify `AccountState` for `address` against `header.state_root`.
    pub fn verified_get_account(
        &self,
        address: Address,
    ) -> Result<Option<AccountState>, VerifiedRpcError> {
        {
            let mut cache = self.lock_cache()?;
            if let Some(acct) = cache.accounts.get(&address).copied() {
                if let Some(a) = acct
                    && a.code_hash != *EMPTY_KECCAK_HASH
                {
                    cache.code_owners.insert(a.code_hash, address);
                }
                self.record_counters(&mut cache, |c| {
                    c.cache_hits = c.cache_hits.saturating_add(1);
                });
                return Ok(acct);
            }
        }

        let (acct, _) = self.fetch_and_verify_proof(address, &[])?;
        Ok(acct)
    }

    /// Cryptographically verified `eth_getBalance`.
    pub fn verified_get_balance(&self, address: Address) -> Result<U256, VerifiedRpcError> {
        Ok(self
            .verified_get_account(address)?
            .map(|a| a.balance)
            .unwrap_or_default())
    }

    /// Cryptographically verified `eth_getTransactionCount` (nonce).
    pub fn verified_get_nonce(&self, address: Address) -> Result<u64, VerifiedRpcError> {
        Ok(self
            .verified_get_account(address)?
            .map(|a| a.nonce)
            .unwrap_or(0))
    }

    /// Cryptographically verified `eth_getStorageAt`.
    pub fn verified_get_storage_at(
        &self,
        address: Address,
        slot: H256,
    ) -> Result<U256, VerifiedRpcError> {
        {
            let mut cache = self.lock_cache()?;
            if let Some(&val) = cache.storage.get(&(address, slot)) {
                self.record_counters(&mut cache, |c| {
                    c.cache_hits = c.cache_hits.saturating_add(1);
                });
                return Ok(val);
            }
            // Fast path: if account is already proven absent or has EMPTY_TRIE_HASH, every slot is 0.
            if let Some(acct_opt) = cache.accounts.get(&address).copied() {
                let is_empty_storage = match acct_opt {
                    None => true,
                    Some(a) => a.storage_root == *EMPTY_TRIE_HASH,
                };
                if is_empty_storage {
                    self.record_counters(&mut cache, |c| {
                        c.cache_hits = c.cache_hits.saturating_add(1);
                    });
                    cache.insert_slot(address, slot, U256::zero());
                    return Ok(U256::zero());
                }
            }
        }

        let (_, values) = self.fetch_and_verify_proof(address, &[slot])?;
        values.first().copied().ok_or_else(|| {
            VerifiedRpcError::ProofIntegrity("missing verified storage slot result".into())
        })
    }

    /// Fetch and cryptographically verify multiple storage slots for `address` in a single
    /// `eth_getProof` RPC round-trip.
    pub fn verified_get_storage_batch(
        &self,
        address: Address,
        slots: &[H256],
    ) -> Result<Vec<U256>, VerifiedRpcError> {
        if slots.len() > MAX_BATCH_SLOTS {
            return Err(VerifiedRpcError::InvalidInput(format!(
                "requested {} storage slots exceeds batch limit {MAX_BATCH_SLOTS}",
                slots.len()
            )));
        }
        if slots.is_empty() {
            return Ok(Vec::new());
        }
        let (_, values) = self.fetch_and_verify_proof(address, slots)?;
        Ok(values)
    }

    /// Cryptographically verified `eth_getCode`: verifies the account's `code_hash` via MPT proof
    /// and verifies `keccak256(code) == account.code_hash`.
    pub fn verified_get_code(&self, address: Address) -> Result<Bytes, VerifiedRpcError> {
        let Some(acct) = self.verified_get_account(address)? else {
            return Ok(Bytes::new());
        };
        if acct.code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Bytes::new());
        }
        let code = self.verified_get_code_for_hash(address, acct.code_hash)?;
        Ok(code.code_bytes())
    }

    /// Resolve verified [`Code`] for a `code_hash` previously observed via [`Self::verified_get_account`],
    /// optionally using a per-execution `owner_hint` address so cache eviction cannot break an active call.
    pub(crate) fn verified_get_code_by_hash_with_hint(
        &self,
        code_hash: H256,
        owner_hint: Option<Address>,
    ) -> Result<Code, VerifiedRpcError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        let owner = {
            let mut cache = self.lock_cache()?;
            if let Some(code) = cache.codes.get(&code_hash).cloned() {
                self.record_counters(&mut cache, |c| {
                    c.cache_hits = c.cache_hits.saturating_add(1);
                });
                return Ok(code);
            }
            cache.code_owners.get(&code_hash).copied().or(owner_hint)
        };
        let Some(address) = owner else {
            return Err(VerifiedRpcError::BytecodeMismatch(format!(
                "cannot fetch bytecode for unknown code_hash {code_hash:#x} without verified owning account"
            )));
        };
        self.verified_get_code_for_hash(address, code_hash)
    }

    fn verified_get_code_for_hash(
        &self,
        address: Address,
        expected_code_hash: H256,
    ) -> Result<Code, VerifiedRpcError> {
        if expected_code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        {
            let mut cache = self.lock_cache()?;
            if let Some(code) = cache.codes.get(&expected_code_hash).cloned() {
                self.record_counters(&mut cache, |c| {
                    c.cache_hits = c.cache_hits.saturating_add(1);
                });
                return Ok(code);
            }
        }

        let result = self.rpc_call(
            "eth_getCode",
            json!([format!("{address:#x}"), self.inner.block_hash_hex]),
        )?;
        let code_hex = result.as_str().ok_or_else(|| {
            VerifiedRpcError::RpcResponse(format!(
                "eth_getCode for {address:#x} expected hex string, got {result}"
            ))
        })?;
        // Fast length guard before allocating decoded bytes (2 hex chars per byte + "0x").
        if code_hex.len() > MAX_BYTECODE_BYTES.saturating_mul(2).saturating_add(2) {
            return Err(VerifiedRpcError::BytecodeMismatch(format!(
                "eth_getCode response for {address:#x} exceeds {MAX_BYTECODE_BYTES} byte limit"
            )));
        }
        let bytecode = parse_hex_bytes(code_hex)?;
        if bytecode.len() > MAX_BYTECODE_BYTES {
            return Err(VerifiedRpcError::BytecodeMismatch(format!(
                "bytecode for {address:#x} ({} bytes) exceeds {MAX_BYTECODE_BYTES} byte limit",
                bytecode.len()
            )));
        }

        let start = Instant::now();
        verify_bytecode(expected_code_hash, &bytecode)?;
        let elapsed_ns = start.elapsed().as_nanos() as u64;

        let code_len = bytecode.len() as u64;
        let code = Code::from_bytecode_unchecked(bytecode, expected_code_hash);
        {
            let mut cache = self.lock_cache()?;
            self.record_counters(&mut cache, |c| {
                c.code_bytes_verified = c.code_bytes_verified.saturating_add(code_len);
                c.verify_time_ns = c.verify_time_ns.saturating_add(elapsed_ns);
            });
            cache.insert_code(expected_code_hash, code.clone());
        }
        Ok(code)
    }

    /// Cryptographically verify the block hash of `block_number` for the EVM `BLOCKHASH` opcode
    /// by walking the verified `parent_hash` chain backward from `self.header()`.
    ///
    /// Requires an authenticated block header (`from_trusted_header` or `from_trusted_block_hash`);
    /// state-root-only clients fail closed because `parent_hash` is not authenticated by `state_root`.
    ///
    /// Per the Ethereum Yellow Paper, `BLOCKHASH` returns `0x00..00` for any block outside
    /// `[head - 256, head - 1]`.
    pub fn verified_get_block_hash(&self, block_number: u64) -> Result<H256, VerifiedRpcError> {
        if !self.inner.header_authenticated {
            return Err(VerifiedRpcError::HeaderMismatch(
                "verified_get_block_hash requires an authenticated block header (--block-hash); state-root-only clients cannot authenticate parent_hash chains".into(),
            ));
        }
        let head_num = self.inner.header.number;
        if block_number >= head_num || head_num.saturating_sub(block_number) > 256 {
            return Ok(H256::zero());
        }
        if block_number == head_num.saturating_sub(1) {
            return Ok(self.inner.header.parent_hash);
        }

        {
            let mut cache = self.lock_cache()?;
            if let Some(&(hash, _)) = cache.block_hashes.get(&block_number) {
                self.record_counters(&mut cache, |c| {
                    c.cache_hits = c.cache_hits.saturating_add(1);
                });
                return Ok(hash);
            }
        }

        // Find the closest already-verified ancestor above `block_number`.
        let (mut cur_num, mut next_parent_hash) = {
            let cache = self.lock_cache()?;
            let mut best_num = head_num;
            let mut best_parent = self.inner.header.parent_hash;
            for (&num, &(_hash, parent)) in &cache.block_hashes {
                if num > block_number && num < best_num {
                    best_num = num;
                    best_parent = parent;
                }
            }
            (best_num, best_parent)
        };

        while cur_num > block_number {
            let target_num = cur_num - 1;
            let expected_hash = next_parent_hash;
            let result = self.rpc_call(
                "eth_getBlockByHash",
                json!([format!("{expected_hash:#x}"), false]),
            )?;
            if result.is_null() {
                return Err(VerifiedRpcError::HeaderMismatch(format!(
                    "upstream RPC returned null for ancestor block #{target_num} ({expected_hash:#x})"
                )));
            }
            let start = Instant::now();
            let hdr = parse_rpc_block_header(&result)?;
            verify_block_header_hash(&hdr, expected_hash)?;
            if hdr.number != target_num {
                return Err(VerifiedRpcError::HeaderMismatch(format!(
                    "ancestor block hash {expected_hash:#x} has number #{}, expected #{target_num}",
                    hdr.number
                )));
            }
            let elapsed_ns = start.elapsed().as_nanos() as u64;

            {
                let mut cache = self.lock_cache()?;
                self.record_counters(&mut cache, |c| {
                    c.block_headers_verified = c.block_headers_verified.saturating_add(1);
                    c.verify_time_ns = c.verify_time_ns.saturating_add(elapsed_ns);
                });
                cache.insert_block_hash(target_num, expected_hash, hdr.parent_hash);
            }

            if target_num == block_number {
                return Ok(expected_hash);
            }
            cur_num = target_num;
            next_parent_hash = hdr.parent_hash;
        }

        Ok(H256::zero())
    }

    /// Execute an `eth_call` transaction locally inside pure-Rust LEVM, demand-fetching and
    /// cryptographically verifying every touched account, storage slot, bytecode, and `BLOCKHASH`
    /// ancestor against `self.header()`.
    pub fn verified_call(
        &self,
        tx: GenericTransaction,
    ) -> Result<VerifiedCallOutput, VerifiedRpcError> {
        execute_verified_call(self.clone(), tx)
    }

    pub(crate) fn peek_cached_code(&self, code_hash: H256) -> Option<Code> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Some(Code::default());
        }
        self.inner
            .cache
            .lock()
            .ok()
            .and_then(|c| c.codes.get(&code_hash).cloned())
    }

    fn fetch_and_verify_proof(
        &self,
        address: Address,
        slots: &[H256],
    ) -> Result<(Option<AccountState>, Vec<U256>), VerifiedRpcError> {
        let slot_params: Vec<String> = slots.iter().map(|s| format!("{s:#x}")).collect();
        let result = self.rpc_call(
            "eth_getProof",
            json!([
                format!("{address:#x}"),
                slot_params,
                self.inner.block_hash_hex
            ]),
        )?;
        let obj = result.as_object().ok_or_else(|| {
            VerifiedRpcError::RpcResponse(format!(
                "eth_getProof for {address:#x} expected JSON object, got {result}"
            ))
        })?;

        // 1. Parse and verify accountProof against trusted state_root.
        let acct_nodes = parse_proof_node_array(obj.get("accountProof"), "accountProof")?;
        let start = Instant::now();
        let proven_acct = verify_account_proof(self.inner.header.state_root, address, &acct_nodes)?;

        // 2. Cross-check EVERY returned top-level JSON field against the MPT-proven account.
        cross_check_account_json(obj, address, proven_acct)?;

        // 3. Parse and verify every requested storageProof against proven storage_root.
        let storage_root = proven_acct
            .map(|a| a.storage_root)
            .unwrap_or(*EMPTY_TRIE_HASH);
        let storage_proofs_val = obj
            .get("storageProof")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                VerifiedRpcError::RpcResponse("eth_getProof missing 'storageProof' array".into())
            })?;
        if storage_proofs_val.len() != slots.len() {
            return Err(VerifiedRpcError::ProofIntegrity(format!(
                "eth_getProof returned {} storageProof entries for {} requested slots on {address:#x}",
                storage_proofs_val.len(),
                slots.len()
            )));
        }

        let mut proven_values = Vec::with_capacity(slots.len());
        for (expected_slot, entry) in slots.iter().zip(storage_proofs_val.iter()) {
            let entry_obj = entry.as_object().ok_or_else(|| {
                VerifiedRpcError::RpcResponse("storageProof entry must be JSON object".into())
            })?;
            let key_str = entry_obj
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    VerifiedRpcError::RpcResponse("storageProof entry missing 'key'".into())
                })?;
            let returned_slot = parse_hex_slot_key(key_str)?;
            if returned_slot != *expected_slot {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "storageProof key mismatch on {address:#x}: expected {expected_slot:#x}, got {returned_slot:#x}"
                )));
            }
            let val_str = entry_obj
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    VerifiedRpcError::RpcResponse("storageProof entry missing 'value'".into())
                })?;
            let json_val = parse_hex_u256(val_str)?;
            let slot_nodes = parse_proof_node_array(entry_obj.get("proof"), "storageProof.proof")?;

            let proven_val = verify_storage_proof(storage_root, *expected_slot, &slot_nodes)?;
            if json_val != proven_val {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "storageProof JSON value {json_val:#x} != MPT-proven value {proven_val:#x} for {address:#x} slot {expected_slot:#x}"
                )));
            }
            proven_values.push(proven_val);
        }

        let elapsed_ns = start.elapsed().as_nanos() as u64;
        {
            let mut cache = self.lock_cache()?;
            let slots_len = slots.len() as u64;
            self.record_counters(&mut cache, |c| {
                c.accounts_verified = c.accounts_verified.saturating_add(1);
                c.slots_verified = c.slots_verified.saturating_add(slots_len);
                c.verify_time_ns = c.verify_time_ns.saturating_add(elapsed_ns);
            });
            cache.insert_account(address, proven_acct);
            for (slot, val) in slots.iter().zip(proven_values.iter()) {
                cache.insert_slot(address, *slot, *val);
            }
        }

        Ok((proven_acct, proven_values))
    }

    fn rpc_call(&self, method: &str, params: Value) -> Result<Value, VerifiedRpcError> {
        raw_rpc_call(
            &self.inner.http,
            &self.inner.rpc_url,
            &self.inner.redacted_url,
            &self.inner.next_req_id,
            method,
            params,
        )
    }

    fn lock_cache(&self) -> Result<std::sync::MutexGuard<'_, VerifiedCache>, VerifiedRpcError> {
        self.inner
            .cache
            .lock()
            .map_err(|_| VerifiedRpcError::Transport("verified RPC cache lock poisoned".into()))
    }
}

fn parse_proof_node_array(
    val: Option<&Value>,
    field_name: &str,
) -> Result<Vec<Bytes>, VerifiedRpcError> {
    let arr = val.and_then(|v| v.as_array()).ok_or_else(|| {
        VerifiedRpcError::RpcResponse(format!("eth_getProof missing '{field_name}' array"))
    })?;
    if arr.len() > MAX_MPT_PROOF_NODES {
        return Err(VerifiedRpcError::ProofIntegrity(format!(
            "'{field_name}' length {} exceeds maximum {MAX_MPT_PROOF_NODES}",
            arr.len()
        )));
    }
    let mut nodes = Vec::with_capacity(arr.len());
    for item in arr {
        let hex_str = item.as_str().ok_or_else(|| {
            VerifiedRpcError::RpcResponse(format!("'{field_name}' entry must be hex string"))
        })?;
        nodes.push(parse_hex_bytes(hex_str)?);
    }
    Ok(nodes)
}

fn cross_check_account_json(
    obj: &serde_json::Map<String, Value>,
    expected_address: Address,
    proven: Option<AccountState>,
) -> Result<(), VerifiedRpcError> {
    let req_str = |name: &str| -> Result<&str, VerifiedRpcError> {
        obj.get(name).and_then(|v| v.as_str()).ok_or_else(|| {
            VerifiedRpcError::RpcResponse(format!("eth_getProof missing '{name}' string"))
        })
    };

    let json_addr = parse_hex_address(req_str("address")?)?;
    if json_addr != expected_address {
        return Err(VerifiedRpcError::ProofIntegrity(format!(
            "eth_getProof address mismatch: expected {expected_address:#x}, got {json_addr:#x}"
        )));
    }

    let json_balance = parse_hex_u256(req_str("balance")?)?;
    let json_nonce = parse_hex_u64(req_str("nonce")?)?;
    let json_storage_hash = parse_hex_h256(req_str("storageHash")?)?;
    let json_code_hash = parse_hex_h256(req_str("codeHash")?)?;

    match proven {
        Some(acct) => {
            if json_balance != acct.balance {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "eth_getProof balance {json_balance:#x} != MPT-proven balance {:#x} for {expected_address:#x}",
                    acct.balance
                )));
            }
            if json_nonce != acct.nonce {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "eth_getProof nonce {json_nonce} != MPT-proven nonce {} for {expected_address:#x}",
                    acct.nonce
                )));
            }
            if json_storage_hash != acct.storage_root {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "eth_getProof storageHash {json_storage_hash:#x} != MPT-proven storageRoot {:#x} for {expected_address:#x}",
                    acct.storage_root
                )));
            }
            if json_code_hash != acct.code_hash {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "eth_getProof codeHash {json_code_hash:#x} != MPT-proven codeHash {:#x} for {expected_address:#x}",
                    acct.code_hash
                )));
            }
        }
        None => {
            if !json_balance.is_zero() {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "eth_getProof claims non-zero balance {json_balance:#x} for MPT-proven absent account {expected_address:#x}"
                )));
            }
            if json_nonce != 0 {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "eth_getProof claims non-zero nonce {json_nonce} for MPT-proven absent account {expected_address:#x}"
                )));
            }
            if json_storage_hash != H256::zero() && json_storage_hash != *EMPTY_TRIE_HASH {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "eth_getProof claims unexpected storageHash {json_storage_hash:#x} for MPT-proven absent account {expected_address:#x}"
                )));
            }
            if json_code_hash != H256::zero() && json_code_hash != *EMPTY_KECCAK_HASH {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "eth_getProof claims unexpected codeHash {json_code_hash:#x} for MPT-proven absent account {expected_address:#x}"
                )));
            }
        }
    }
    Ok(())
}

fn build_http_client(timeout: Duration) -> Result<reqwest::blocking::Client, VerifiedRpcError> {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| VerifiedRpcError::Transport(format!("build HTTP client: {e}")))
}

fn raw_rpc_call(
    http: &reqwest::blocking::Client,
    rpc_url: &str,
    redacted_url: &str,
    next_req_id: &AtomicU64,
    method: &str,
    params: Value,
) -> Result<Value, VerifiedRpcError> {
    let id = next_req_id.fetch_add(1, Ordering::Relaxed);
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });

    let resp = http.post(rpc_url).json(&body).send().map_err(|e| {
        VerifiedRpcError::Transport(format!(
            "RPC {method} to {redacted_url} failed: {}",
            e.without_url()
        ))
    })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(VerifiedRpcError::Transport(format!(
            "RPC {method} to {redacted_url} returned HTTP {status}"
        )));
    }

    let mut raw = Vec::new();
    resp.take((MAX_RPC_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|e| {
            VerifiedRpcError::Transport(format!(
                "read RPC {method} response from {redacted_url}: {e}"
            ))
        })?;
    if raw.len() > MAX_RPC_RESPONSE_BYTES {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "RPC {method} response from {redacted_url} exceeded {MAX_RPC_RESPONSE_BYTES} byte limit"
        )));
    }

    let parsed: Value = serde_json::from_slice(&raw).map_err(|e| {
        VerifiedRpcError::RpcResponse(format!(
            "invalid JSON in RPC {method} response from {redacted_url}: {e}"
        ))
    })?;

    let obj = parsed.as_object().ok_or_else(|| {
        VerifiedRpcError::RpcResponse(format!("RPC {method} response must be JSON object"))
    })?;
    if obj.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "RPC {method} response missing jsonrpc \"2.0\""
        )));
    }
    if obj.get("id").and_then(|v| v.as_u64()) != Some(id) {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "RPC {method} response id mismatch (expected {id})"
        )));
    }
    if let Some(err) = obj.get("error").filter(|v| !v.is_null()) {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "upstream RPC {method} error: {err}"
        )));
    }
    obj.get("result").cloned().ok_or_else(|| {
        VerifiedRpcError::RpcResponse(format!("RPC {method} response missing 'result' field"))
    })
}

/// Validate an upstream HTTP(S) RPC URL and return `(validated_url, redacted_url)` with credentials,
/// path segments (which frequently embed RPC provider API keys), queries, and fragments stripped
/// from `redacted_url` so secrets never leak into error messages or logs.
pub fn validate_http_url(raw: &str) -> Result<(String, String), VerifiedRpcError> {
    let parsed = Url::parse(raw)
        .map_err(|e| VerifiedRpcError::InvalidInput(format!("invalid RPC URL: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(VerifiedRpcError::InvalidInput(format!(
                "unsupported RPC URL scheme '{scheme}'; expected http or https"
            )));
        }
    }
    if parsed.host_str().is_none() {
        return Err(VerifiedRpcError::InvalidInput(
            "RPC URL missing host".into(),
        ));
    }
    let mut redacted = parsed.clone();
    let _ = redacted.set_username("");
    let _ = redacted.set_password(None);
    if !redacted.path().is_empty() && redacted.path() != "/" {
        redacted.set_path("/REDACTED");
    }
    redacted.set_query(None);
    redacted.set_fragment(None);
    Ok((parsed.to_string(), redacted.to_string()))
}

/// Official Ethereum Mainnet [`ChainConfig`] matching `cmd/ethrex/networks/mainnet/genesis.json`
/// (including historical fork block numbers, post-Merge timestamps, BPO1/BPO2 schedules, and
/// deposit contract address).
pub fn mainnet_chain_config() -> ChainConfig {
    ChainConfig {
        chain_id: 1,
        homestead_block: Some(1_150_000),
        dao_fork_block: Some(1_920_000),
        dao_fork_support: true,
        eip150_block: Some(2_463_000),
        eip155_block: Some(2_675_000),
        eip158_block: Some(2_675_000),
        byzantium_block: Some(4_370_000),
        constantinople_block: Some(7_280_000),
        petersburg_block: Some(7_280_000),
        istanbul_block: Some(9_069_000),
        muir_glacier_block: Some(9_200_000),
        berlin_block: Some(12_244_000),
        london_block: Some(12_965_000),
        arrow_glacier_block: Some(13_773_000),
        gray_glacier_block: Some(15_050_000),
        merge_netsplit_block: None,
        shanghai_time: Some(1_681_338_455),
        cancun_time: Some(1_710_338_135),
        prague_time: Some(1_746_612_311),
        osaka_time: Some(1_764_798_551),
        bpo1_time: Some(1_765_290_071),
        bpo2_time: Some(1_767_747_671),
        terminal_total_difficulty: Some(U256::from(58_750_000_000_000_000_000_000_u128)),
        terminal_total_difficulty_passed: true,
        blob_schedule: ethrex_common::types::BlobSchedule::default(),
        deposit_contract_address: Address::from([
            0x00, 0x00, 0x00, 0x00, 0x21, 0x9a, 0xb5, 0x40, 0x35, 0x6c, 0xbb, 0x83, 0x9c, 0xbe,
            0x05, 0x30, 0x3d, 0x77, 0x05, 0xfa,
        ]),
        ..Default::default()
    }
}

/// Construct a post-Merge [`ChainConfig`] for `chain_id` and hardfork/network name.
///
/// - `"mainnet"` returns [`mainnet_chain_config`] (with real Mainnet fork timestamps & BPO1/BPO2)
///   when `chain_id == 1`.
/// - Named post-Merge forks (`paris`, `shanghai`, `cancun`, `prague`, `osaka`, `amsterdam`,
///   `latest`) activate the selected fork from genesis timestamp 0 (ideal for devnets / local forks).
/// - Pre-Merge forks (such as `"london"`) are rejected because LEVM's post-Merge fork selector
///   starts at Paris.
pub fn chain_config_for_hardfork(
    chain_id: u64,
    hardfork: &str,
) -> Result<ChainConfig, VerifiedRpcError> {
    if hardfork.eq_ignore_ascii_case("mainnet") {
        if chain_id != 1 {
            return Err(VerifiedRpcError::InvalidInput(format!(
                "hardfork 'mainnet' requires chain_id 1 (got {chain_id})"
            )));
        }
        return Ok(mainnet_chain_config());
    }

    let mut cfg = ChainConfig {
        chain_id,
        homestead_block: Some(0),
        dao_fork_block: Some(0),
        dao_fork_support: true,
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        muir_glacier_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        arrow_glacier_block: Some(0),
        gray_glacier_block: Some(0),
        merge_netsplit_block: Some(0),
        terminal_total_difficulty: Some(U256::zero()),
        terminal_total_difficulty_passed: true,
        ..Default::default()
    };

    match hardfork.to_ascii_lowercase().as_str() {
        "paris" | "merge" => {}
        "shanghai" => {
            cfg.shanghai_time = Some(0);
        }
        "cancun" => {
            cfg.shanghai_time = Some(0);
            cfg.cancun_time = Some(0);
        }
        "prague" | "pectra" => {
            cfg.shanghai_time = Some(0);
            cfg.cancun_time = Some(0);
            cfg.prague_time = Some(0);
        }
        "osaka" | "fusaka" | "latest" => {
            cfg.shanghai_time = Some(0);
            cfg.cancun_time = Some(0);
            cfg.prague_time = Some(0);
            cfg.osaka_time = Some(0);
        }
        "amsterdam" | "glamsterdam" => {
            cfg.shanghai_time = Some(0);
            cfg.cancun_time = Some(0);
            cfg.prague_time = Some(0);
            cfg.osaka_time = Some(0);
            cfg.amsterdam_time = Some(0);
        }
        other => {
            return Err(VerifiedRpcError::InvalidInput(format!(
                "unsupported hardfork '{other}'; expected one of: mainnet, paris, shanghai, cancun, prague, osaka, amsterdam, latest"
            )));
        }
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_userinfo_path_api_keys_and_query_strings() {
        let (_, redacted) = validate_http_url(
            "https://user:secret@eth-mainnet.g.alchemy.com/v2/SUPER_SECRET_KEY?apiKey=123#frag",
        )
        .expect("valid https url");
        assert_eq!(redacted, "https://eth-mainnet.g.alchemy.com/REDACTED");
        assert!(!redacted.contains("SUPER_SECRET_KEY"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("apiKey"));

        let (_, root_redacted) =
            validate_http_url("http://127.0.0.1:8545/").expect("valid local url");
        assert_eq!(root_redacted, "http://127.0.0.1:8545/");
    }

    #[test]
    fn mainnet_chain_config_resolves_historical_forks_and_bpo_schedules() {
        let cfg = mainnet_chain_config();
        assert_eq!(cfg.chain_id, 1);
        assert_eq!(
            cfg.get_fork(1_681_338_454),
            ethrex_common::types::Fork::Paris
        );
        assert_eq!(
            cfg.get_fork(1_681_338_455),
            ethrex_common::types::Fork::Shanghai
        );
        assert_eq!(
            cfg.get_fork(1_710_338_135),
            ethrex_common::types::Fork::Cancun
        );
        assert_eq!(
            cfg.get_fork(1_746_612_311),
            ethrex_common::types::Fork::Prague
        );
        assert_eq!(
            cfg.get_fork(1_764_798_551),
            ethrex_common::types::Fork::Osaka
        );
        assert_eq!(
            cfg.get_fork(1_765_290_071),
            ethrex_common::types::Fork::BPO1
        );
        assert_eq!(
            cfg.get_fork(1_767_747_671),
            ethrex_common::types::Fork::BPO2
        );
        assert!(chain_config_for_hardfork(1, "london").is_err());
    }
}
