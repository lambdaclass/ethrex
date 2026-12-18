#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{
        AccountInfo, AccountState, AccountUpdate, Block, BlockHeader, ChainConfig, Code,
        CodeMetadata, Receipt, Transaction, block_access_list::BlockAccessList,
    },
};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_vm::{EvmError, VmDatabase};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};

use crate::backend::{
    ForkBaseState, parse_hex_address, parse_hex_bytes, parse_hex_h256, parse_hex_u256,
};
use crate::error::ForkError;

/// Sentinel storage root when in-memory overlay has unmaterialized storage writes (fast mode).
const UNMATERIALIZED_STORAGE_ROOT: H256 = H256([0xff; 32]);

/// Immutable delta layer in the O(1) copy-on-write state DAG.
///
/// Creating a snapshot (`evm_snapshot`) or named branch (`ethrex_createBranch`) simply clones an
/// `Arc<ForkStateLayer>` in ~10 nanoseconds with zero map copies!
#[derive(Clone)]
pub struct ForkStateLayer {
    pub parent: Option<Arc<ForkStateLayer>>,
    pub depth: u64,
    /// Per-address delta applied in this layer (cumulative with `parent` on lookup).
    pub updates: SeededHashMap<Address, AccountUpdate>,
    /// Bytecodes deployed or injected in this layer, indexed by code hash.
    pub codes: SeededHashMap<H256, Code>,
    /// Address -> code_hash index for fast `get_account_code` fallback on RPC backends.
    pub code_owners: SeededHashMap<H256, Address>,
    /// Optional real `ReadOnlyStateBranch` pinned at this layer (when backed by EthrexDB with
    /// real inline Merkle state roots enabled!) while retaining the shared datadir lock guard.
    #[cfg(feature = "ethrexdb")]
    pub ethrexdb_branch: Option<Arc<ethrex_storage::ReadOnlyStateBranch>>,
}

impl ForkStateLayer {
    pub fn empty(
        #[cfg(feature = "ethrexdb")] ethrexdb_branch: Option<
            Arc<ethrex_storage::ReadOnlyStateBranch>,
        >,
    ) -> Arc<Self> {
        Arc::new(Self {
            parent: None,
            depth: 0,
            updates: SeededHashMap::default(),
            codes: SeededHashMap::default(),
            code_owners: SeededHashMap::default(),
            #[cfg(feature = "ethrexdb")]
            ethrexdb_branch,
        })
    }

    /// Push a new immutable CoW child layer on top of `self` in O(delta) time.
    ///
    /// When the chain depth exceeds 64 layers, compacts into a flat single-layer node so reads
    /// stay strictly O(1) even after tens of thousands of mined blocks, while preserving any
    /// older snapshots via immutable `Arc` references!
    pub fn with_updates(
        self: &Arc<Self>,
        updates: Vec<AccountUpdate>,
        #[cfg(feature = "ethrexdb")] next_branch: Option<Arc<ethrex_storage::ReadOnlyStateBranch>>,
    ) -> Arc<Self> {
        if updates.is_empty() {
            #[cfg(feature = "ethrexdb")]
            if next_branch.is_some() {
                return Arc::new(Self {
                    parent: Some(Arc::clone(self)),
                    depth: self.depth + 1,
                    updates: SeededHashMap::default(),
                    codes: SeededHashMap::default(),
                    code_owners: SeededHashMap::default(),
                    ethrexdb_branch: next_branch,
                });
            }
            return Arc::clone(self);
        }

        // Periodically compact the active chain to bound read walk depth to <= 64 hops.
        if self.depth >= 64 {
            let (mut merged_updates, mut merged_codes, mut merged_owners) = self.flatten_all();
            for u in updates {
                if let Some(ref c) = u.code {
                    merged_codes.insert(c.hash, c.clone());
                    merged_owners.insert(c.hash, u.address);
                }
                let entry = merged_updates
                    .entry(u.address)
                    .or_insert_with(|| AccountUpdate::new(u.address));
                merge_account_update(entry, u);
            }
            return Arc::new(Self {
                parent: None,
                depth: 0,
                updates: merged_updates,
                codes: merged_codes,
                code_owners: merged_owners,
                #[cfg(feature = "ethrexdb")]
                ethrexdb_branch: next_branch.or_else(|| self.ethrexdb_branch.clone()),
            });
        }

        let mut layer_updates: SeededHashMap<Address, AccountUpdate> = SeededHashMap::default();
        let mut layer_codes: SeededHashMap<H256, Code> = SeededHashMap::default();
        let mut layer_owners: SeededHashMap<H256, Address> = SeededHashMap::default();

        for u in updates {
            if let Some(ref c) = u.code {
                layer_codes.insert(c.hash, c.clone());
                layer_owners.insert(c.hash, u.address);
            }
            let entry = layer_updates
                .entry(u.address)
                .or_insert_with(|| AccountUpdate::new(u.address));
            merge_account_update(entry, u);
        }

        Arc::new(Self {
            parent: Some(Arc::clone(self)),
            depth: self.depth + 1,
            updates: layer_updates,
            codes: layer_codes,
            code_owners: layer_owners,
            #[cfg(feature = "ethrexdb")]
            ethrexdb_branch: next_branch.or_else(|| self.ethrexdb_branch.clone()),
        })
    }

    /// Flatten all ancestor layers into cumulative `(updates, codes, owners)` maps (oldest -> newest).
    pub fn flatten_all(
        self: &Arc<Self>,
    ) -> (
        SeededHashMap<Address, AccountUpdate>,
        SeededHashMap<H256, Code>,
        SeededHashMap<H256, Address>,
    ) {
        let mut chain = Vec::new();
        let mut cur = Some(Arc::clone(self));
        while let Some(node) = cur {
            cur = node.parent.clone();
            chain.push(node);
        }
        chain.reverse(); // oldest first

        let mut updates: SeededHashMap<Address, AccountUpdate> = SeededHashMap::default();
        let mut codes: SeededHashMap<H256, Code> = SeededHashMap::default();
        let mut owners: SeededHashMap<H256, Address> = SeededHashMap::default();

        for node in chain {
            for (h, c) in &node.codes {
                codes.insert(*h, c.clone());
            }
            for (h, a) in &node.code_owners {
                owners.insert(*h, *a);
            }
            for (addr, u) in &node.updates {
                let entry = updates
                    .entry(*addr)
                    .or_insert_with(|| AccountUpdate::new(*addr));
                merge_account_update(entry, u.clone());
            }
        }
        (updates, codes, owners)
    }

    /// Resolve the effective `AccountState` of `address` by walking newest -> oldest over `base`.
    pub fn resolve_account(
        self: &Arc<Self>,
        base: &dyn ForkBaseState,
        address: Address,
    ) -> Result<Option<AccountState>, ForkError> {
        // Walk newest -> oldest collecting updates touching `address` until we hit `removed` or root.
        let mut chain_updates: Vec<&AccountUpdate> = Vec::new();
        let mut cur: Option<&ForkStateLayer> = Some(self.as_ref());
        let mut hit_removed = false;
        while let Some(node) = cur {
            if let Some(u) = node.updates.get(&address) {
                chain_updates.push(u);
                if u.removed {
                    hit_removed = true;
                    break;
                }
            }
            cur = node.parent.as_deref();
        }

        if chain_updates.is_empty() {
            return base.get_account_state(address);
        }

        let mut state = if hit_removed {
            None
        } else {
            base.get_account_state(address)?
        };

        // Replay oldest -> newest
        for u in chain_updates.into_iter().rev() {
            if u.removed {
                state = None;
                continue;
            }
            let mut cur_state = state.unwrap_or(AccountState {
                nonce: 0,
                balance: U256::zero(),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: *EMPTY_KECCAK_HASH,
            });
            if let Some(ref info) = u.info {
                cur_state.nonce = info.nonce;
                cur_state.balance = info.balance;
                cur_state.code_hash = info.code_hash;
            }
            if u.removed_storage {
                cur_state.storage_root = if u.added_storage.values().any(|v| !v.is_zero()) {
                    UNMATERIALIZED_STORAGE_ROOT
                } else {
                    *EMPTY_TRIE_HASH
                };
            } else if u.added_storage.values().any(|v| !v.is_zero()) {
                cur_state.storage_root = UNMATERIALIZED_STORAGE_ROOT;
            }
            state = Some(cur_state);
        }

        // EIP-161 empty-account pruning consistency: return None if account is completely empty.
        if let Some(s) = state
            && s.nonce == 0
            && s.balance.is_zero()
            && s.code_hash == *EMPTY_KECCAK_HASH
            && s.storage_root == *EMPTY_TRIE_HASH
        {
            return Ok(None);
        }
        Ok(state)
    }

    /// Resolve a storage slot by walking newest -> oldest over `base`.
    pub fn resolve_storage(
        self: &Arc<Self>,
        base: &dyn ForkBaseState,
        address: Address,
        slot: H256,
    ) -> Result<U256, ForkError> {
        let mut cur: Option<&ForkStateLayer> = Some(self.as_ref());
        while let Some(node) = cur {
            if let Some(u) = node.updates.get(&address) {
                if u.removed {
                    return Ok(U256::zero());
                }
                if let Some(&val) = u.added_storage.get(&slot) {
                    return Ok(val);
                }
                if u.removed_storage {
                    return Ok(U256::zero());
                }
            }
            cur = node.parent.as_deref();
        }
        base.get_storage_slot(address, slot)
    }

    /// Resolve contract bytecode by `code_hash` (with optional owner address for RPC fallback).
    pub fn resolve_code(
        self: &Arc<Self>,
        base: &dyn ForkBaseState,
        code_hash: H256,
        owner_hint: Option<Address>,
    ) -> Result<Code, ForkError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        let mut cur: Option<&ForkStateLayer> = Some(self.as_ref());
        while let Some(node) = cur {
            if let Some(code) = node.codes.get(&code_hash) {
                return Ok(code.clone());
            }
            cur = node.parent.as_deref();
        }
        if let Some(code) = base.get_code_by_hash(code_hash)? {
            return Ok(code);
        }
        if let Some(owner) = owner_hint {
            return base.get_account_code(owner, code_hash);
        }
        Ok(Code::default())
    }
}

/// Merge `next` account update on top of cumulative `existing` update.
pub fn merge_account_update(existing: &mut AccountUpdate, next: AccountUpdate) {
    if next.removed {
        existing.removed = true;
        existing.info = None;
        existing.code = None;
        existing.added_storage.clear();
        existing.removed_storage = true;
        return;
    }
    if existing.removed {
        // Account was deleted earlier and recreated here.
        existing.removed = false;
        existing.removed_storage = true;
        existing.added_storage.clear();
    }
    if next.removed_storage {
        existing.removed_storage = true;
        existing.added_storage.clear();
    }
    if let Some(info) = next.info {
        existing.info = Some(info);
    }
    if let Some(code) = next.code {
        existing.code = Some(code);
    }
    for (slot, val) in next.added_storage {
        existing.added_storage.insert(slot, val);
    }
}

/// A mined or synthesized block stored in a fork branch.
#[derive(Clone)]
pub struct ForkBlockRecord {
    pub block: Block,
    pub block_hash: H256,
    pub receipts: Vec<Receipt>,
    pub senders: Vec<Address>,
    pub tx_hashes: Vec<H256>,
    /// Pre-block immutable state layer (exact state immediately before block execution,
    /// including any pre-block cheatcodes, for 100% accurate `debug_traceTransaction` / `debug_traceBlock`).
    pub pre_state: Arc<ForkStateLayer>,
    /// Post-block immutable state layer (enables historical `eth_call` / `debug_traceCall` at any
    /// mined fork block in O(1)!).
    pub post_state: Arc<ForkStateLayer>,
    /// Optional EIP-7928 Block Access List recorded during execution.
    pub block_access_list: Option<BlockAccessList>,
}

/// Location of a mined transaction inside the fork's block history.
#[derive(Clone, Debug)]
pub struct ForkTxLocation {
    pub block_number: u64,
    pub block_hash: H256,
    pub tx_index: usize,
    pub tx: Transaction,
    pub sender: Address,
    pub receipt: Receipt,
}

/// Mutable-via-CoW environment overrides that travel with every `evm_snapshot` / branch!
#[derive(Clone, Debug)]
pub struct ForkEnvState {
    pub chain_id: u64,
    pub next_block_timestamp: Option<u64>,
    pub timestamp_offset_secs: i64,
    pub block_timestamp_interval: Option<u64>,
    pub next_block_base_fee: Option<u64>,
    pub block_gas_limit: u64,
    pub coinbase: Address,
    pub prev_randao: H256,
    pub impersonated_accounts: HashSet<Address>,
    pub auto_impersonate: bool,
    pub automine: bool,
}

/// Complete immutable-snapshottable world state of a fork branch.
///
/// Cloning `ForkWorldState` for `evm_snapshot` or `ethrex_createBranch` is O(1) for the state
/// trie/overlay (`Arc<ForkStateLayer>`) and block records (`Arc<ForkBlockRecord>`).
#[derive(Clone)]
pub struct ForkWorldState {
    pub state: Arc<ForkStateLayer>,
    pub head_header: BlockHeader,
    pub head_hash: H256,
    /// Blocks mined above `base_block_number`, wrapped in `Arc` for O(1) CoW snapshots.
    pub blocks_by_number: Arc<BTreeMap<u64, Arc<ForkBlockRecord>>>,
    /// Block hashes mined above `base_block_number`, wrapped in `Arc` for O(1) `eth_call` reads.
    pub mined_block_hashes: Arc<BTreeMap<u64, H256>>,
    pub block_number_by_hash: Arc<SeededHashMap<H256, u64>>,
    pub tx_index: Arc<SeededHashMap<H256, Arc<ForkTxLocation>>>,
    pub env: ForkEnvState,
}

impl ForkWorldState {
    pub fn initial(base: &Arc<dyn ForkBaseState>, chain_id: u64, coinbase: Address) -> Self {
        let head_header = base.base_header();
        let head_hash = head_header.hash();

        #[cfg(feature = "ethrexdb")]
        let initial_branch = base.read_only_ethrexdb().and_then(|db| {
            let limits = ethrex_storage::ethrexdb::BranchLimits {
                max_depth: 1024,
                max_overlay_bytes: 512 * 1024 * 1024,
            };
            db.begin_branch(ethrex_storage::ethrexdb::At::Head, limits)
                .ok()
                .map(Arc::new)
        });

        let state = ForkStateLayer::empty(
            #[cfg(feature = "ethrexdb")]
            initial_branch,
        );

        Self {
            state,
            head_hash,
            env: ForkEnvState {
                chain_id,
                next_block_timestamp: None,
                timestamp_offset_secs: 0,
                block_timestamp_interval: None,
                next_block_base_fee: None,
                block_gas_limit: head_header.gas_limit.max(30_000_000),
                coinbase,
                prev_randao: head_header.prev_randao,
                impersonated_accounts: HashSet::new(),
                auto_impersonate: false,
                automine: true,
            },
            head_header,
            blocks_by_number: Arc::new(BTreeMap::new()),
            mined_block_hashes: Arc::new(BTreeMap::new()),
            block_number_by_hash: Arc::new(SeededHashMap::default()),
            tx_index: Arc::new(SeededHashMap::default()),
        }
    }

    pub fn block_hash_at(
        &self,
        base: &dyn ForkBaseState,
        block_number: u64,
    ) -> Result<H256, ForkError> {
        if let Some(rec) = self.blocks_by_number.get(&block_number) {
            return Ok(rec.block_hash);
        }
        Ok(base.get_block_hash(block_number)?.unwrap_or_default())
    }

    /// Export cumulative mutated state as gzip-compressed JSON (`anvil_dumpState`).
    pub fn dump_state_gz(&self) -> Result<Bytes, ForkError> {
        let (updates, codes, _) = self.state.flatten_all();
        let mut dump = DumpStatePayload {
            version: 1,
            head_number: self.head_header.number,
            head_timestamp: self.head_header.timestamp,
            accounts: BTreeMap::new(),
        };
        for (addr, u) in updates {
            let mut storage = BTreeMap::new();
            for (slot, val) in u.added_storage {
                storage.insert(format!("{slot:#x}"), format!("{val:#x}"));
            }
            let code_hex = u
                .code
                .as_ref()
                .or_else(|| u.info.as_ref().and_then(|i| codes.get(&i.code_hash)))
                .map(|c| format!("0x{}", hex::encode(c.code())));
            dump.accounts.insert(
                format!("{addr:#x}"),
                DumpAccount {
                    nonce: u.info.as_ref().map(|i| i.nonce).unwrap_or(0),
                    balance: format!(
                        "{:#x}",
                        u.info.as_ref().map(|i| i.balance).unwrap_or_default()
                    ),
                    code: code_hex,
                    storage,
                    removed: u.removed,
                    removed_storage: u.removed_storage,
                },
            );
        }
        let json_bytes = serde_json::to_vec(&dump)
            .map_err(|e| ForkError::Internal(format!("serialize dumpState: {e}")))?;
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&json_bytes)
            .map_err(|e| ForkError::Internal(format!("gzip dumpState: {e}")))?;
        let gz = enc
            .finish()
            .map_err(|e| ForkError::Internal(format!("finish gzip dumpState: {e}")))?;
        Ok(Bytes::from(gz))
    }

    /// Import a gzip-compressed or raw JSON state dump (`anvil_loadState`).
    ///
    /// Hardened against gzip decompression bombs (64 MiB decompressed cap) and table exhaustion.
    pub fn load_state_gz(&mut self, data: &[u8]) -> Result<usize, ForkError> {
        const MAX_LOAD_STATE_BYTES: usize = 64 * 1024 * 1024;
        const MAX_LOAD_STATE_ACCOUNTS: usize = 100_000;
        const MAX_LOAD_STATE_SLOTS: usize = 500_000;

        let json_bytes = if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
            let mut out = Vec::new();
            GzDecoder::new(data)
                .take((MAX_LOAD_STATE_BYTES + 1) as u64)
                .read_to_end(&mut out)
                .map_err(|e| ForkError::InvalidParams(format!("ungzip loadState: {e}")))?;
            if out.len() > MAX_LOAD_STATE_BYTES {
                return Err(ForkError::ResourceLimit(format!(
                    "anvil_loadState decompressed payload exceeds {MAX_LOAD_STATE_BYTES} byte limit"
                )));
            }
            out
        } else {
            if data.len() > MAX_LOAD_STATE_BYTES {
                return Err(ForkError::ResourceLimit(format!(
                    "anvil_loadState payload exceeds {MAX_LOAD_STATE_BYTES} byte limit"
                )));
            }
            data.to_vec()
        };
        let dump: DumpStatePayload = serde_json::from_slice(&json_bytes)
            .map_err(|e| ForkError::InvalidParams(format!("parse loadState JSON: {e}")))?;

        if dump.accounts.len() > MAX_LOAD_STATE_ACCOUNTS {
            return Err(ForkError::ResourceLimit(format!(
                "anvil_loadState account count {} exceeds limit {MAX_LOAD_STATE_ACCOUNTS}",
                dump.accounts.len()
            )));
        }
        let mut total_slots: usize = 0;
        let mut updates = Vec::with_capacity(dump.accounts.len());
        for (addr_s, da) in dump.accounts {
            total_slots = total_slots.saturating_add(da.storage.len());
            if total_slots > MAX_LOAD_STATE_SLOTS {
                return Err(ForkError::ResourceLimit(format!(
                    "anvil_loadState total storage slots exceeds limit {MAX_LOAD_STATE_SLOTS}"
                )));
            }
            let address = parse_hex_address(&addr_s)?;
            let balance = parse_hex_u256(&da.balance)?;
            let code_opt = match da.code {
                Some(ref c_s) => {
                    let raw = parse_hex_bytes(c_s)?;
                    if raw.is_empty() {
                        None
                    } else {
                        let hash = H256(keccak_hash(&raw));
                        Some(Code::from_bytecode_unchecked(raw, hash))
                    }
                }
                None => None,
            };
            let code_hash = code_opt
                .as_ref()
                .map(|c| c.hash)
                .unwrap_or(*EMPTY_KECCAK_HASH);
            let mut added_storage = SeededHashMap::default();
            for (slot_s, val_s) in da.storage {
                added_storage.insert(parse_hex_h256(&slot_s)?, parse_hex_u256(&val_s)?);
            }
            updates.push(AccountUpdate {
                address,
                removed: da.removed,
                info: if da.removed {
                    None
                } else {
                    Some(AccountInfo {
                        code_hash,
                        balance,
                        nonce: da.nonce,
                    })
                },
                code: code_opt,
                added_storage,
                removed_storage: da.removed_storage,
            });
        }
        let count = updates.len();
        self.state = self.state.with_updates(
            updates,
            #[cfg(feature = "ethrexdb")]
            None,
        );
        Ok(count)
    }
}

#[derive(Serialize, Deserialize)]
struct DumpStatePayload {
    version: u32,
    head_number: u64,
    head_timestamp: u64,
    accounts: BTreeMap<String, DumpAccount>,
}

#[derive(Serialize, Deserialize)]
struct DumpAccount {
    nonce: u64,
    balance: String,
    code: Option<String>,
    storage: BTreeMap<String, String>,
    #[serde(default)]
    removed: bool,
    #[serde(default)]
    removed_storage: bool,
}

/// `ethrex_vm::VmDatabase` implementation backed by an immutable [`ForkStateLayer`] + [`ForkBaseState`].
#[derive(Clone)]
pub struct ForkVmDb {
    base: Arc<dyn ForkBaseState>,
    state: Arc<ForkStateLayer>,
    chain_config: ChainConfig,
    /// Historical block hashes mined in this fork up to the executing block.
    mined_block_hashes: Arc<BTreeMap<u64, H256>>,
    /// Address cache mapping `code_hash -> address` (only allocated for remote RPC forks; `None`
    /// for Genesis & Local EthrexDB/RocksDB so `get_account_state` is 100% lock-free!).
    observed_code_owners: Option<Arc<Mutex<SeededHashMap<H256, Address>>>>,
}

impl ForkVmDb {
    pub fn new(
        base: Arc<dyn ForkBaseState>,
        state: Arc<ForkStateLayer>,
        chain_config: ChainConfig,
        mined_block_hashes: Arc<BTreeMap<u64, H256>>,
    ) -> Self {
        let observed_code_owners = base
            .fork_url()
            .is_some()
            .then(|| Arc::new(Mutex::new(SeededHashMap::default())));
        Self {
            base,
            state,
            chain_config,
            mined_block_hashes,
            observed_code_owners,
        }
    }
}

impl VmDatabase for ForkVmDb {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let acct = self
            .state
            .resolve_account(self.base.as_ref(), address)
            .map_err(|e| EvmError::DB(e.to_string()))?;
        if let Some(ref owners_lock) = self.observed_code_owners
            && let Some(a) = acct
            && a.code_hash != *EMPTY_KECCAK_HASH
            && let Ok(mut owners) = owners_lock.lock()
        {
            owners.insert(a.code_hash, address);
        }
        Ok(acct)
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let val = self
            .state
            .resolve_storage(self.base.as_ref(), address, key)
            .map_err(|e| EvmError::DB(e.to_string()))?;
        Ok(Some(val))
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        if let Some(&h) = self.mined_block_hashes.get(&block_number) {
            return Ok(h);
        }
        let h = self
            .base
            .get_block_hash(block_number)
            .map_err(|e| EvmError::DB(e.to_string()))?;
        Ok(h.unwrap_or_default())
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.chain_config)
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        let owner_hint = self
            .observed_code_owners
            .as_ref()
            .and_then(|lock| lock.lock().ok())
            .and_then(|m| m.get(&code_hash).copied());
        self.state
            .resolve_code(self.base.as_ref(), code_hash, owner_hint)
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        let code = self.get_account_code(code_hash)?;
        Ok(CodeMetadata {
            length: code.len() as u64,
        })
    }
}

/// `VmDatabase` decorator that records every `(address, slot)` read during execution — powers
/// automatic `anvil_dealERC20` slot discovery and cold-storage X-ray profiling!
#[derive(Clone)]
pub struct RecordingVmDb<Inner> {
    inner: Inner,
    pub reads: Arc<Mutex<Vec<(Address, H256, U256)>>>,
    pub account_reads: Arc<Mutex<Vec<Address>>>,
}

impl<Inner> RecordingVmDb<Inner> {
    pub fn new(inner: Inner) -> Self {
        Self {
            inner,
            reads: Arc::new(Mutex::new(Vec::new())),
            account_reads: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl<Inner: VmDatabase + Clone> VmDatabase for RecordingVmDb<Inner> {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        if let Ok(mut guard) = self.account_reads.lock() {
            guard.push(address);
        }
        self.inner.get_account_state(address)
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let res = self.inner.get_storage_slot(address, key)?;
        if let Ok(mut guard) = self.reads.lock() {
            guard.push((address, key, res.unwrap_or_default()));
        }
        Ok(res)
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        self.inner.get_block_hash(block_number)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.inner.get_chain_config()
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        self.inner.get_account_code(code_hash)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        self.inner.get_code_metadata(code_hash)
    }
}

/// Apply `AccountUpdate`s to a `ReadOnlyStateBranch` to obtain a real inline Merkle `state_root`
/// and a new immutable `Arc<ReadOnlyStateBranch>` in microseconds while preserving the shared
/// datadir lock guard!
#[cfg(feature = "ethrexdb")]
pub fn apply_updates_to_ethrexdb_branch(
    branch: &ethrex_storage::ReadOnlyStateBranch,
    next_height: u64,
    candidate_label: H256,
    updates: &[AccountUpdate],
) -> Result<Arc<ethrex_storage::ReadOnlyStateBranch>, ForkError> {
    use ethrex_storage::ethrexdb::{
        AccountState as DbAcct, EMPTY_TRIE_HASH as DB_EMPTY_TRIE, EthrexAccountUpdate,
        H256 as DbH256, U256 as DbU256, build_flat_block_update_from_account_updates,
    };

    let db_updates: Vec<EthrexAccountUpdate> = updates
        .iter()
        .map(|u| {
            let info = u.info.as_ref().map(|i| {
                let bal_be = i.balance.to_big_endian();
                DbAcct {
                    nonce: i.nonce,
                    balance: DbU256::from_be_bytes(bal_be),
                    storage_root: DB_EMPTY_TRIE,
                    code_hash: DbH256(i.code_hash.0),
                }
            });
            let added_storage = u
                .added_storage
                .iter()
                .map(|(k, v)| {
                    let v_be = v.to_big_endian();
                    (DbH256(k.0), DbU256::from_be_bytes(v_be))
                })
                .collect();
            EthrexAccountUpdate {
                address: u.address.0,
                removed: u.removed,
                info,
                removed_storage: u.removed_storage,
                added_storage,
            }
        })
        .collect();

    let delta = build_flat_block_update_from_account_updates(
        branch.block(),
        next_height,
        DbH256(candidate_label.0),
        &db_updates,
    );
    let next = branch
        .fork()
        .apply(&delta)
        .map_err(|e| ForkError::Storage(format!("ethrexdb StateBranch::apply failed: {e}")))?;
    Ok(Arc::new(next))
}

/// Account-level diff entry returned by `ethrex_diffBranch`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountBranchDiff {
    pub address: String,
    pub balance_a: String,
    pub balance_b: String,
    pub nonce_a: u64,
    pub nonce_b: u64,
    pub code_changed: bool,
    pub storage_diffs: BTreeMap<String, (String, String)>,
}

impl ForkStateLayer {
    /// Compute the exact account & storage diff between two immutable fork state layers (`self` vs `other`).
    pub fn diff_against(
        self: &Arc<Self>,
        other: &Arc<Self>,
        base: &dyn ForkBaseState,
    ) -> Result<Vec<AccountBranchDiff>, ForkError> {
        let (u_a, _, _) = self.flatten_all();
        let (u_b, _, _) = other.flatten_all();
        let mut touched_addrs: std::collections::BTreeSet<Address> =
            std::collections::BTreeSet::new();
        touched_addrs.extend(u_a.keys().copied());
        touched_addrs.extend(u_b.keys().copied());

        let mut diffs = Vec::new();
        for addr in touched_addrs {
            let acct_a = self.resolve_account(base, addr)?.unwrap_or_default();
            let acct_b = other.resolve_account(base, addr)?.unwrap_or_default();

            let mut touched_slots: std::collections::BTreeSet<H256> =
                std::collections::BTreeSet::new();
            if let Some(ua) = u_a.get(&addr) {
                touched_slots.extend(ua.added_storage.keys().copied());
            }
            if let Some(ub) = u_b.get(&addr) {
                touched_slots.extend(ub.added_storage.keys().copied());
            }

            let mut storage_diffs = BTreeMap::new();
            for slot in touched_slots {
                let va = self.resolve_storage(base, addr, slot)?;
                let vb = other.resolve_storage(base, addr, slot)?;
                if va != vb {
                    storage_diffs.insert(
                        format!("{slot:#x}"),
                        (format!("{va:#x}"), format!("{vb:#x}")),
                    );
                }
            }

            let code_changed = acct_a.code_hash != acct_b.code_hash;
            if acct_a.balance != acct_b.balance
                || acct_a.nonce != acct_b.nonce
                || code_changed
                || !storage_diffs.is_empty()
            {
                diffs.push(AccountBranchDiff {
                    address: format!("{addr:#x}"),
                    balance_a: format!("{:#x}", acct_a.balance),
                    balance_b: format!("{:#x}", acct_b.balance),
                    nonce_a: acct_a.nonce,
                    nonce_b: acct_b.nonce,
                    code_changed,
                    storage_diffs,
                });
            }
        }
        Ok(diffs)
    }
}

/// Captures every pre-state account, storage slot, and bytecode read during block execution so
/// `debug_executionWitness` can emit a self-contained execution witness for forked blocks!
#[derive(Clone)]
pub struct RecordingWitnessVmDb<Inner> {
    inner: Inner,
    pub accounts: Arc<Mutex<BTreeMap<Address, Option<AccountState>>>>,
    pub slots: Arc<Mutex<BTreeMap<(Address, H256), U256>>>,
    pub codes: Arc<Mutex<BTreeMap<H256, Bytes>>>,
    pub block_hashes: Arc<Mutex<BTreeMap<u64, H256>>>,
}

impl<Inner> RecordingWitnessVmDb<Inner> {
    pub fn new(inner: Inner) -> Self {
        Self {
            inner,
            accounts: Arc::new(Mutex::new(BTreeMap::new())),
            slots: Arc::new(Mutex::new(BTreeMap::new())),
            codes: Arc::new(Mutex::new(BTreeMap::new())),
            block_hashes: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }
}

impl<Inner: VmDatabase + Clone> VmDatabase for RecordingWitnessVmDb<Inner> {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let res = self.inner.get_account_state(address)?;
        if let Ok(mut g) = self.accounts.lock() {
            g.entry(address).or_insert(res);
        }
        Ok(res)
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let res = self.inner.get_storage_slot(address, key)?;
        if let Ok(mut g) = self.slots.lock() {
            g.entry((address, key)).or_insert(res.unwrap_or_default());
        }
        Ok(res)
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        let res = self.inner.get_block_hash(block_number)?;
        if let Ok(mut g) = self.block_hashes.lock() {
            g.entry(block_number).or_insert(res);
        }
        Ok(res)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.inner.get_chain_config()
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        let res = self.inner.get_account_code(code_hash)?;
        if code_hash != *EMPTY_KECCAK_HASH
            && let Ok(mut g) = self.codes.lock()
        {
            g.entry(code_hash).or_insert_with(|| res.code_bytes());
        }
        Ok(res)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        self.inner.get_code_metadata(code_hash)
    }
}
