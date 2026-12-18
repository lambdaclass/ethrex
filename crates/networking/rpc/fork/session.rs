//! Isolated in-process local fork session (`ethrex fork` Stage 1).
//!
//! # Canonical Safety Invariants
//! - Runs strictly in-process on top of a read-only pinned snapshot (`Store::state_view_no_cache`)
//!   and, on `EthrexDB`, a private [`ForkStateBranch`] (`ethrexdb::StateBranch`).
//! - NEVER mutates canonical `Store`, `ethrexdb.dat`, `FlatStateCache`, `HeadStateReads`,
//!   the canonical mempool, or P2P gossip.
//! - `evm_snapshot` / `evm_revert` are `O(1)` (`Arc` handle clones/swaps on overlay, synthetic
//!   chain index, and `ForkStateBranch`).
//! - `BLOCKHASH` resolves synthetic fork blocks first and then falls back to `StoreVmDatabase`'s
//!   immutable parent-hash walk from the pinned fork block, so concurrent canonical reorgs never
//!   perturb fork execution.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainType,
    vm::{SimulationOverlay, synthetic_code},
};
use ethrex_common::{
    Address, H256, U256,
    constants::{
        DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH,
        GAS_PER_BLOB,
    },
    evm::calculate_create_address,
    types::{
        AccountInfo, AccountState, AccountUpdate, Block, BlockBody, BlockHash, BlockHeader,
        BlockNumber, ChainConfig, Code, CodeMetadata, EIP1559Transaction, EIP2930Transaction,
        EIP4844Transaction, EIP7702Transaction, ELASTICITY_MULTIPLIER, Fork, FrameReceipt,
        GenericTransaction, LegacyTransaction, Log, MAX_BLOB_TX_SIZE, Receipt, Transaction, TxKind,
        WrappedEIP4844Transaction, bloom_from_logs, calc_excess_blob_gas,
        calculate_base_fee_per_gas, compute_receipts_root, compute_transactions_root,
        compute_withdrawals_root, requests::compute_requests_hash, tx_fields::AuthorizationTuple,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{ForkStateBranch, StateView, Store, hash_address, hash_key};
use ethrex_trie::Trie;
use ethrex_vm::{
    EvmError, ExecutionResult, SimTxConfig, SimulationTxError, VmDatabase,
    backends::{ExecutionGasCap, compute_burned_fees, levm::get_max_allowed_gas_limit},
};

use crate::{
    eth::{
        logs::{LogQueryLimits, LogQueryWork, LogsFilter, matches_topics},
        transaction::{
            CALL_STIPEND, ESTIMATE_ERROR_RATIO, TRANSACTION_GAS, cap_simulation_gas,
            convert_state_overrides, recap_with_balance, simulate_tx_with_db, simulation_gas_limit,
        },
    },
    types::{
        block::{BlockBodyWrapper, FullBlockBody, OnlyHashesBlockBody, RpcBlock},
        block_identifier::{BlockIdentifier, BlockIdentifierOrHash, BlockTag},
        block_override::BlockOverrideSet,
        receipt::{RpcLog, RpcReceipt, RpcReceiptBlockInfo, RpcReceiptTxInfo},
        state_override::StateOverrideSet,
        transaction::{RpcTransaction, SendRawTransactionRequest},
    },
    utils::RpcErr,
};

/// Default timestamp increment (seconds) when mining a block with no explicit interval/offset.
pub const DEFAULT_BLOCK_TIME_SECS: u64 = 12;

/// Maximum live snapshots retained simultaneously in one fork session (DoS memory guard).
pub const MAX_FORK_SNAPSHOTS: usize = 1024;

/// Maximum simultaneously impersonated accounts per fork session (DoS memory guard).
pub const MAX_IMPERSONATED_ACCOUNTS: usize = 4096;

/// Maximum blocks mined in a single `evm_mine` / `anvil_mine` / `hardhat_mine` RPC call.
pub const MAX_MINE_BLOCKS: u64 = 10_000;

/// Authenticated per-account storage-root updates (`None` = account deleted).
type StorageRootUpdates = Vec<(Address, Option<H256>)>;

/// Staged result of [`ForkSession::compute_next_state_root`] before atomic commit.
struct StagedStateRoot {
    next_branch: Option<Box<dyn ForkStateBranch>>,
    state_root: H256,
    storage_roots: StorageRootUpdates,
    legacy_trie: Option<LegacyForkStateRoots>,
}

/// Default upper bound on estimated heap memory retained by one fork session (64 MiB).
/// Protects the hosting canonical node process from OOM under heavy mining or snapshot workloads.
pub const DEFAULT_MAX_SESSION_MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// Maximum ancestor `(block_number -> block_hash)` entries cached per fork session.
const MAX_CACHED_ANCESTORS: usize = 4096;

/// Stride for keeping sparse ancestor checkpoints once [`MAX_CACHED_ANCESTORS`] is reached.
const ANCESTOR_CHECKPOINT_STRIDE: u64 = 256;

/// Fallback block gas limit if the base block header carries a zero gas limit.
const FALLBACK_BLOCK_GAS_LIMIT: u64 = 30_000_000;

/// Default priority fee (1 gwei) used for auto-filled impersonated transactions and gas price hints.
const DEFAULT_PRIORITY_FEE_WEI: u64 = 1_000_000_000;

/// Configuration for creating a [`ForkSession`].
#[derive(Debug, Clone)]
pub struct ForkSessionConfig {
    /// Canonical block number to pin at startup (`None` = latest canonical head).
    pub fork_block_number: Option<BlockNumber>,
    /// Automatically impersonate all senders on `eth_sendTransaction`.
    pub auto_impersonate: bool,
    /// Gas cap applied to `eth_call` / `eth_estimateGas` (`0` = uncapped).
    pub rpc_gas_cap: u64,
    /// Log scan bounds enforced on `eth_getLogs`.
    pub log_query_limits: LogQueryLimits,
    /// Upper bound on estimated heap memory retained by this fork session (bytes).
    pub max_session_memory_bytes: usize,
    /// Client version string returned by `web3_clientVersion`.
    pub client_version: String,
}

impl Default for ForkSessionConfig {
    fn default() -> Self {
        Self {
            fork_block_number: None,
            auto_impersonate: false,
            rpc_gas_cap: crate::DEFAULT_RPC_GAS_CAP,
            log_query_limits: LogQueryLimits::default(),
            max_session_memory_bytes: DEFAULT_MAX_SESSION_MEMORY_BYTES,
            client_version: format!("ethrex/v{}-fork", env!("CARGO_PKG_VERSION")),
        }
    }
}

/// One synthetic block mined above the canonical fork point.
///
/// Stores strictly incremental deltas (`pre_block_updates` + `block_updates`) rather than a full
/// cumulative overlay snapshot so mining `N` blocks retains `O(N)` memory rather than `O(N^2)`.
#[derive(Clone)]
pub(crate) struct SyntheticBlock {
    pub(crate) block: Block,
    pub(crate) block_hash: BlockHash,
    pub(crate) receipts: Vec<Receipt>,
    pub(crate) senders: Vec<Address>,
    pub(crate) tx_hashes: Vec<H256>,
    /// Direct cheatcode (`anvil_set*`) updates applied between the previous block and this block.
    pub(crate) pre_block_updates: Vec<AccountUpdate>,
    /// Authenticated storage roots produced by `pre_block_updates`.
    pub(crate) pre_block_storage_roots: Vec<(Address, Option<H256>)>,
    /// Incremental state transitions produced by executing this block.
    pub(crate) block_updates: Vec<AccountUpdate>,
    /// Authenticated storage roots produced by `block_updates`.
    pub(crate) block_storage_roots: Vec<(Address, Option<H256>)>,
}

/// `O(1)`-cloneable mutable state of an active fork branch.
///
/// Every potentially large structure (`overlay`, `storage_roots`, `pending_direct_updates`,
/// `state_branch`, `synthetic_blocks`, `synthetic_by_hash`, `synthetic_tx_index`, `impersonated`)
/// is `Arc`-backed so `evm_snapshot` and `evm_revert` perform only constant-time handle clones and
/// pointer swaps.
struct ForkBranchState {
    overlay: Arc<SimulationOverlay>,
    overlay_bytes: usize,
    /// Authenticated storage roots for accounts whose storage was modified on the fork branch,
    /// preventing false non-empty storage roots after clearing the last non-zero slot.
    storage_roots: Arc<HashMap<Address, H256>>,
    /// Direct cheatcode updates applied since the last mined synthetic block (flushed into the
    /// next `SyntheticBlock::pre_block_updates` on mine so historical state replay stays exact).
    pending_direct_updates: Arc<Vec<AccountUpdate>>,
    pending_direct_storage_roots: Arc<Vec<(Address, Option<H256>)>>,
    pending_direct_bytes: usize,
    state_branch: Option<Box<dyn ForkStateBranch>>,
    current_state_root: H256,
    head_header: BlockHeader,
    synthetic_blocks: Arc<BTreeMap<BlockNumber, Arc<SyntheticBlock>>>,
    synthetic_bytes: usize,
    synthetic_by_hash: Arc<HashMap<BlockHash, BlockNumber>>,
    synthetic_tx_index: Arc<HashMap<H256, (BlockNumber, usize)>>,
    impersonated: Arc<HashSet<Address>>,
    auto_impersonate: bool,
    time_offset: u64,
    next_block_timestamp: Option<u64>,
}

impl Clone for ForkBranchState {
    fn clone(&self) -> Self {
        Self {
            overlay: Arc::clone(&self.overlay),
            overlay_bytes: self.overlay_bytes,
            storage_roots: Arc::clone(&self.storage_roots),
            pending_direct_updates: Arc::clone(&self.pending_direct_updates),
            pending_direct_storage_roots: Arc::clone(&self.pending_direct_storage_roots),
            pending_direct_bytes: self.pending_direct_bytes,
            state_branch: self.state_branch.as_ref().map(|b| b.fork_branch()),
            current_state_root: self.current_state_root,
            head_header: self.head_header.clone(),
            synthetic_blocks: Arc::clone(&self.synthetic_blocks),
            synthetic_bytes: self.synthetic_bytes,
            synthetic_by_hash: Arc::clone(&self.synthetic_by_hash),
            synthetic_tx_index: Arc::clone(&self.synthetic_tx_index),
            impersonated: Arc::clone(&self.impersonated),
            auto_impersonate: self.auto_impersonate,
            time_offset: self.time_offset,
            next_block_timestamp: self.next_block_timestamp,
        }
    }
}

/// Sentinel non-empty storage root used strictly inside [`ForkVmDatabase`] for accounts whose
/// fork overlay has unmaterialized non-zero slots (never committed or compared to a real root).
const FORK_UNMATERIALISED_STORAGE_ROOT: H256 = H256([0xff; 32]);

/// Fork-private immutable ancestor resolver anchored strictly at the pinned fork base block hash.
///
/// Resolves historical block heights `<= base_number` by walking immutable `parent_hash` links via
/// `Store::get_block_header_by_hash_no_cache`, NEVER reading the mutable live
/// `CANONICAL_BLOCK_HASHES` table or mutating process-wide caches. Retained ancestor entries are
/// strictly bounded to [`MAX_CACHED_ANCESTORS`].
struct ForkAncestorCache {
    base_number: BlockNumber,
    max_entries: usize,
    by_number: Mutex<BTreeMap<BlockNumber, BlockHash>>,
}

impl ForkAncestorCache {
    fn new(
        base_header: &BlockHeader,
        base_hash: BlockHash,
        max_session_memory_bytes: usize,
    ) -> Self {
        let mut by_number = BTreeMap::new();
        by_number.insert(base_header.number, base_hash);
        if base_header.number > 0 {
            by_number.insert(base_header.number - 1, base_header.parent_hash);
        }
        // Bound ancestor cache strictly within both `MAX_CACHED_ANCESTORS` and 1/8th of the
        // session memory budget (always keeping at least the 2 base entries).
        let max_entries = if max_session_memory_bytes == 0 {
            MAX_CACHED_ANCESTORS
        } else {
            (max_session_memory_bytes / 64 / 8).clamp(2, MAX_CACHED_ANCESTORS)
        };
        Self {
            base_number: base_header.number,
            max_entries,
            by_number: Mutex::new(by_number),
        }
    }

    fn insert_bounded(
        cache: &mut BTreeMap<BlockNumber, BlockHash>,
        base_number: BlockNumber,
        max_entries: usize,
        number: BlockNumber,
        hash: BlockHash,
        is_target: bool,
    ) {
        if !is_target
            && cache.len() >= max_entries
            && !number.is_multiple_of(ANCESTOR_CHECKPOINT_STRIDE)
        {
            return;
        }
        cache.insert(number, hash);
        if cache.len() > max_entries {
            // Evict the oldest non-base, non-checkpoint entry (falling back to oldest non-base).
            let evict_key = cache
                .keys()
                .copied()
                .find(|&k| {
                    k != base_number && k != number && !k.is_multiple_of(ANCESTOR_CHECKPOINT_STRIDE)
                })
                .or_else(|| {
                    cache
                        .keys()
                        .copied()
                        .find(|&k| k != base_number && k != number)
                });
            if let Some(k) = evict_key {
                cache.remove(&k);
            }
        }
    }

    fn resolve_hash(
        &self,
        storage: &Store,
        number: BlockNumber,
    ) -> Result<Option<BlockHash>, RpcErr> {
        if number > self.base_number {
            return Ok(None);
        }
        let mut cache = self
            .by_number
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&hash) = cache.get(&number) {
            return Ok(Some(hash));
        }
        // Walk immutable `parent_hash` links down from the closest cached ancestor above `number`.
        let Some((mut cur_num, mut cur_hash)) =
            cache.range((number + 1)..).next().map(|(&n, &h)| (n, h))
        else {
            return Ok(None);
        };
        while cur_num > number {
            let Some(header) = storage
                .get_block_header_by_hash_no_cache(cur_hash)
                .map_err(|e| RpcErr::Internal(e.to_string()))?
            else {
                return Ok(None);
            };
            if header.number != cur_num {
                return Ok(None);
            }
            if cur_num == 0 {
                return Ok(None);
            }
            cur_num -= 1;
            cur_hash = header.parent_hash;
            Self::insert_bounded(
                &mut cache,
                self.base_number,
                self.max_entries,
                cur_num,
                cur_hash,
                cur_num == number,
            );
        }
        Ok(Some(cur_hash))
    }

    fn is_pinned_ancestor(
        &self,
        storage: &Store,
        number: BlockNumber,
        hash: BlockHash,
    ) -> Result<bool, RpcErr> {
        if number > self.base_number {
            return Ok(false);
        }
        Ok(self.resolve_hash(storage, number)? == Some(hash))
    }
}

/// Strictly read-only, zero-write, zero-cache-fill [`VmDatabase`] adapter over the pinned base
/// snapshot.
///
/// Reads accounts and storage directly from the pinned [`StateView`] (with ZERO persistent
/// unbounded account read cache), calls `Store::get_account_code_no_cache` and
/// `Store::get_code_metadata_no_cache`, and resolves `BLOCKHASH` through the fork-local bounded
/// [`ForkAncestorCache`].
#[derive(Clone)]
struct ForkBaseVmDb {
    state_view: Arc<StateView>,
    storage: Store,
    chain_config: ChainConfig,
    ancestors: Arc<ForkAncestorCache>,
}

impl VmDatabase for ForkBaseVmDb {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        self.state_view
            .account_state(address)
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        self.state_view
            .storage_at(address, key)
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        self.ancestors
            .resolve_hash(&self.storage, block_number)
            .map_err(|e| EvmError::DB(e.to_string()))?
            .ok_or_else(|| {
                EvmError::DB(format!(
                    "Block hash not found for fork ancestor block {block_number}"
                ))
            })
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.chain_config)
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        self.storage
            .get_account_code_no_cache(code_hash)
            .map_err(|e| EvmError::DB(e.to_string()))?
            .ok_or_else(|| EvmError::DB(format!("Code not found for hash {code_hash:#x}")))
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(CodeMetadata { length: 0 });
        }
        self.storage
            .get_code_metadata_no_cache(code_hash)
            .map_err(|e| EvmError::DB(e.to_string()))?
            .ok_or_else(|| EvmError::DB(format!("Code metadata not found for hash {code_hash:#x}")))
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        0
    }
}

/// Fork-private overlay [`VmDatabase`] layered over [`ForkBaseVmDb`], keeping fork-specific
/// storage-existence and synthetic `BLOCKHASH` semantics completely isolated from
/// `eth_simulateV1`'s `SimulationVmDatabase`.
#[derive(Clone)]
struct ForkVmDatabase {
    inner: ForkBaseVmDb,
    overlay: Arc<SimulationOverlay>,
    storage_roots: Arc<HashMap<Address, H256>>,
    synthetic_blocks: Arc<BTreeMap<BlockNumber, Arc<SyntheticBlock>>>,
    cutoff_block_number: BlockNumber,
}

impl ForkVmDatabase {
    fn new(
        inner: ForkBaseVmDb,
        overlay: Arc<SimulationOverlay>,
        storage_roots: Arc<HashMap<Address, H256>>,
        synthetic_blocks: Arc<BTreeMap<BlockNumber, Arc<SyntheticBlock>>>,
        cutoff_block_number: BlockNumber,
    ) -> Self {
        Self {
            inner,
            overlay,
            storage_roots,
            synthetic_blocks,
            cutoff_block_number,
        }
    }
}

impl VmDatabase for ForkVmDatabase {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let Some(update) = self.overlay.get_update(&address) else {
            return self.inner.get_account_state(address);
        };
        if update.removed {
            return Ok(None);
        }
        let base = self.inner.get_account_state(address)?;
        let storage_root = |base_root: H256| {
            if let Some(&auth_root) = self.storage_roots.get(&address) {
                return auth_root;
            }
            let root_after_wipe = if update.removed_storage {
                *EMPTY_TRIE_HASH
            } else {
                base_root
            };
            if root_after_wipe != *EMPTY_TRIE_HASH {
                root_after_wipe
            } else if update.added_storage.values().any(|v| !v.is_zero()) {
                FORK_UNMATERIALISED_STORAGE_ROOT
            } else {
                *EMPTY_TRIE_HASH
            }
        };
        let Some(info) = &update.info else {
            return Ok(base.map(|mut state| {
                state.storage_root = storage_root(state.storage_root);
                state
            }));
        };
        let mut state = base.unwrap_or_default();
        state.balance = info.balance;
        state.nonce = info.nonce;
        state.code_hash = info.code_hash;
        state.storage_root = storage_root(state.storage_root);
        Ok(Some(state))
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let Some(update) = self.overlay.get_update(&address) else {
            return self.inner.get_storage_slot(address, key);
        };
        if update.removed {
            return Ok(Some(U256::zero()));
        }
        if let Some(value) = update.added_storage.get(&key) {
            return Ok(Some(*value));
        }
        if update.removed_storage {
            return Ok(Some(U256::zero()));
        }
        self.inner.get_storage_slot(address, key)
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        if block_number > self.cutoff_block_number {
            return Ok(H256::zero());
        }
        if block_number > self.overlay.base_block_number() {
            return Ok(self
                .synthetic_blocks
                .get(&block_number)
                .map_or(H256::zero(), |sb| sb.block_hash));
        }
        self.inner.get_block_hash(block_number)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.inner.get_chain_config()
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if let Some(code) = self.overlay.get_code(&code_hash) {
            return Ok(code.clone());
        }
        self.inner.get_account_code(code_hash)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(CodeMetadata { length: 0 });
        }
        if let Some(code) = self.overlay.get_code(&code_hash) {
            return Ok(CodeMetadata {
                length: code.len() as u64,
            });
        }
        self.inner.get_code_metadata(code_hash)
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        0
    }
}

/// Normalizes an [`AccountUpdate`] emitted by LEVM before merging into the fork overlay so
/// terminal account deletions (`removed = true` accompanied by `info = Some(default)`) stay
/// strictly terminal across `SimulationOverlay`, `EthrexDB::StateBranch`, and
/// `LegacyForkStateRoots`.
pub(crate) fn normalize_fork_update(mut update: AccountUpdate) -> AccountUpdate {
    if update.removed {
        update.info = None;
        update.code = None;
        update.removed_storage = false;
        update.added_storage.clear();
    }
    update
}

/// In-memory working trie cache used on non-`EthrexDB` backends (RocksDB / InMemory) to compute
/// authenticated Yellow Paper state roots incrementally without writing to canonical storage.
///
/// Invalidated lazily on `evm_revert` / `reset` so snapshot & revert stay `O(1)` on all backends.
struct LegacyForkStateRoots {
    base: Arc<StateView>,
    state_trie: Trie,
    storage_tries: HashMap<Address, (Trie, H256)>,
    cached_bytes: usize,
}

impl LegacyForkStateRoots {
    fn from_overlay(base: Arc<StateView>, overlay: &SimulationOverlay) -> Result<Self, RpcErr> {
        let state_trie = base.open_working_state_trie().map_err(|e| {
            RpcErr::Internal(format!("failed to open fork working state trie: {e}"))
        })?;
        let mut roots = Self {
            base,
            state_trie,
            storage_tries: HashMap::new(),
            cached_bytes: 0,
        };
        let cumulative = overlay.updates_vec();
        if !cumulative.is_empty() {
            let addrs: Vec<Address> = cumulative.iter().map(|u| u.address).collect();
            roots.apply_addresses(overlay, &addrs)?;
        }
        Ok(roots)
    }

    /// Estimates heap bytes retained by the working state trie and cached storage tries, stopping
    /// early and returning `None` if total retained bytes exceed `budget`.
    fn estimated_memory_bytes_bounded(&self, budget: usize) -> Option<usize> {
        let mut total = std::mem::size_of::<Self>()
            .saturating_add(self.storage_tries.capacity().saturating_mul(128));
        if total > budget {
            return None;
        }
        let state_bytes = self
            .state_trie
            .root
            .estimated_in_memory_bytes_bounded(budget - total)?;
        total = total.checked_add(state_bytes)?;
        if total > budget {
            return None;
        }
        for (trie, _) in self.storage_tries.values() {
            let trie_bytes = trie
                .root
                .estimated_in_memory_bytes_bounded(budget - total)?;
            total = total.checked_add(trie_bytes)?;
            if total > budget {
                return None;
            }
        }
        Some(total)
    }

    fn apply_addresses(
        &mut self,
        overlay: &SimulationOverlay,
        touched: &[Address],
    ) -> Result<(H256, StorageRootUpdates), RpcErr> {
        let mut seen = HashSet::with_capacity(touched.len());
        let mut storage_roots_out = Vec::with_capacity(touched.len());
        for &address in touched {
            if !seen.insert(address) {
                continue;
            }
            let Some(change) = overlay.get_update(&address) else {
                continue;
            };
            let hashed_address = hash_address(&address);
            if change.removed {
                self.state_trie
                    .remove_untracked(&hashed_address)
                    .map_err(|e| RpcErr::Internal(e.to_string()))?;
                self.storage_tries.remove(&address);
                storage_roots_out.push((address, None));
                continue;
            }
            let mut account = self
                .base
                .account_state(address)
                .map_err(|e| RpcErr::Internal(e.to_string()))?
                .unwrap_or_default();
            if change.removed_storage {
                account.storage_root = *EMPTY_TRIE_HASH;
                self.storage_tries.remove(&address);
            }
            if let Some(info) = &change.info {
                account.nonce = info.nonce;
                account.balance = info.balance;
                account.code_hash = info.code_hash;
            }
            if !change.added_storage.is_empty() {
                let storage_root = match self.storage_tries.entry(address) {
                    std::collections::hash_map::Entry::Occupied(entry) => {
                        let (trie, root) = entry.into_mut();
                        for (key, value) in &change.added_storage {
                            write_slot(trie, key, *value)?;
                        }
                        *root = trie.hash_no_commit_sequential(&NativeCrypto);
                        *root
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let mut trie = self
                            .base
                            .open_working_storage_trie(
                                H256::from_slice(&hashed_address),
                                account.storage_root,
                            )
                            .map_err(|e| RpcErr::Internal(e.to_string()))?;
                        for (key, value) in &change.added_storage {
                            write_slot(&mut trie, key, *value)?;
                        }
                        let root = trie.hash_no_commit_sequential(&NativeCrypto);
                        entry.insert((trie, root));
                        root
                    }
                };
                account.storage_root = storage_root;
            } else if let Some((_, existing_root)) = self.storage_tries.get(&address) {
                account.storage_root = *existing_root;
            }
            storage_roots_out.push((address, Some(account.storage_root)));
            self.state_trie
                .insert_untracked(hashed_address, account.encode_to_vec())
                .map_err(|e| RpcErr::Internal(e.to_string()))?;
        }
        Ok((
            self.state_trie.hash_no_commit_sequential(&NativeCrypto),
            storage_roots_out,
        ))
    }
}

fn write_slot(trie: &mut Trie, key: &H256, value: U256) -> Result<(), RpcErr> {
    if value.is_zero() {
        trie.remove_untracked(&hash_key(key))
            .map_err(|e| RpcErr::Internal(e.to_string()))?;
    } else {
        trie.insert_untracked(hash_key(key), value.encode_to_vec())
            .map_err(|e| RpcErr::Internal(e.to_string()))?;
    }
    Ok(())
}

/// Pinned canonical base of a [`ForkSession`].
struct PinnedForkBase {
    header: BlockHeader,
    hash: BlockHash,
    state_view: Arc<StateView>,
    ancestors: Arc<ForkAncestorCache>,
    vm_db: ForkBaseVmDb,
}

/// Resolved target block for read/simulation RPCs against a fork session.
enum ResolvedForkBlock {
    /// At or above the fork point: reads go through [`ForkVmDatabase`].
    Fork {
        header: BlockHeader,
        overlay: Arc<SimulationOverlay>,
        storage_roots: Arc<HashMap<Address, H256>>,
        cutoff_block_number: BlockNumber,
    },
    /// Strictly below the fork point: reads go through historical canonical `Store` state
    /// anchored to the pinned ancestor chain (`hash`).
    HistoricalCanonical {
        header: BlockHeader,
        hash: BlockHash,
    },
}

/// One transaction queued for execution inside [`ForkSession::mine_single_block`].
struct ForkTx<'a> {
    tx: &'a Transaction,
    sender: Address,
    impersonated: bool,
}

fn estimate_account_update_bytes(upd: &AccountUpdate) -> usize {
    let base = std::mem::size_of::<AccountUpdate>();
    let storage = upd.added_storage.len().saturating_mul(96);
    let code = upd.code.as_ref().map_or(0, |c| c.code().len());
    base.saturating_add(storage).saturating_add(code)
}

fn estimate_account_updates_bytes(updates: &[AccountUpdate]) -> usize {
    updates
        .iter()
        .map(estimate_account_update_bytes)
        .fold(0usize, usize::saturating_add)
}

fn estimate_overlay_bytes(overlay: &SimulationOverlay) -> usize {
    overlay.estimated_bytes()
}

fn estimate_logs_bytes(logs: &[Log]) -> usize {
    logs.iter()
        .map(|l| {
            std::mem::size_of::<Log>()
                .saturating_add(l.topics.len().saturating_mul(32))
                .saturating_add(l.data.len())
        })
        .fold(0usize, usize::saturating_add)
}

fn estimate_synthetic_block_bytes(
    block: &Block,
    receipts: &[Receipt],
    pre_block_updates: &[AccountUpdate],
    pre_block_storage_roots: &[(Address, Option<H256>)],
    block_updates: &[AccountUpdate],
    block_storage_roots: &[(Address, Option<H256>)],
) -> usize {
    let header_and_fixed = std::mem::size_of::<SyntheticBlock>()
        .saturating_add(block.header.extra_data.len())
        .saturating_add(256); // BTreeMap/HashMap index node overhead per block
    let txs_bytes: usize = block
        .body
        .transactions
        .iter()
        .map(|tx| {
            let access_list_bytes: usize = tx
                .access_list()
                .iter()
                .map(|(_, keys)| 32usize.saturating_add(keys.len().saturating_mul(32)))
                .fold(0usize, usize::saturating_add);
            let auth_list_bytes = tx
                .authorization_list()
                .map_or(0usize, |auths| auths.len().saturating_mul(128));
            let frame_bytes = match tx {
                Transaction::FrameTransaction(ft) => {
                    let frames: usize = ft
                        .frames
                        .iter()
                        .map(|f| 64usize.saturating_add(f.data.len()))
                        .fold(0usize, usize::saturating_add);
                    let sigs: usize = ft
                        .signatures
                        .iter()
                        .map(|s| {
                            64usize
                                .saturating_add(s.msg.len())
                                .saturating_add(s.signature.len())
                        })
                        .fold(0usize, usize::saturating_add);
                    frames.saturating_add(sigs)
                }
                _ => 0,
            };
            let payload_bytes = tx
                .data()
                .len()
                .saturating_add(access_list_bytes)
                .saturating_add(auth_list_bytes)
                .saturating_add(frame_bytes)
                .saturating_add(tx.blob_versioned_hashes().len().saturating_mul(32));
            // Account for both the decoded transaction fields AND any lazily populated
            // `cached_canonical` RLP encoding buffer retained inside typed transactions.
            std::mem::size_of::<Transaction>()
                .saturating_add(payload_bytes.saturating_mul(2))
                .saturating_add(256) // cached_canonical header + sender + hash + tx_index entry
        })
        .fold(0usize, usize::saturating_add);
    let receipts_bytes: usize = receipts
        .iter()
        .map(|r| {
            let logs_bytes = estimate_logs_bytes(&r.logs);
            let frame_receipts_bytes = r.frame_receipts.as_ref().map_or(0usize, |frs| {
                frs.iter()
                    .map(|fr| {
                        std::mem::size_of::<FrameReceipt>()
                            .saturating_add(estimate_logs_bytes(&fr.logs))
                    })
                    .fold(0usize, usize::saturating_add)
            });
            std::mem::size_of::<Receipt>()
                .saturating_add(logs_bytes)
                .saturating_add(frame_receipts_bytes)
        })
        .fold(0usize, usize::saturating_add);
    let updates_bytes = estimate_account_updates_bytes(pre_block_updates)
        .saturating_add(estimate_account_updates_bytes(block_updates))
        .saturating_add(
            pre_block_storage_roots
                .len()
                .saturating_add(block_storage_roots.len())
                .saturating_mul(64),
        );
    header_and_fixed
        .saturating_add(txs_bytes)
        .saturating_add(receipts_bytes)
        .saturating_add(updates_bytes)
}

fn apply_storage_root_updates(
    map: &mut HashMap<Address, H256>,
    updates: &[(Address, Option<H256>)],
) {
    for &(addr, root_opt) in updates {
        match root_opt {
            Some(root) => {
                map.insert(addr, root);
            }
            None => {
                map.remove(&addr);
            }
        }
    }
}

fn validate_raw_blob_sidecar(
    wrapped: &WrappedEIP4844Transaction,
    raw_len: usize,
    fork: Fork,
) -> Result<(), RpcErr> {
    if raw_len > MAX_BLOB_TX_SIZE {
        return Err(RpcErr::InvalidParams(format!(
            "blob transaction size {raw_len} exceeds max {MAX_BLOB_TX_SIZE}"
        )));
    }
    #[cfg(feature = "c-kzg")]
    {
        wrapped
            .blobs_bundle
            .validate(&wrapped.tx, fork)
            .map_err(|e| RpcErr::InvalidParams(format!("invalid blob sidecar: {e}")))?;
        Ok(())
    }
    #[cfg(not(feature = "c-kzg"))]
    {
        let _ = (wrapped, fork);
        Err(RpcErr::InvalidParams(
            "blob transaction sidecar verification requires the c-kzg feature".to_string(),
        ))
    }
}

/// Isolated in-process local fork session pinned to a canonical block snapshot.
pub struct ForkSession {
    storage: Store,
    blockchain: Arc<Blockchain>,
    chain_config: ChainConfig,
    is_l1: bool,
    config: ForkSessionConfig,
    base: PinnedForkBase,
    branch: ForkBranchState,
    legacy_trie: Option<LegacyForkStateRoots>,
    next_snapshot_id: u64,
    snapshots: BTreeMap<U256, ForkBranchState>,
}

impl ForkSession {
    /// Open a new isolated fork session pinned to `config.fork_block_number` (or the current
    /// canonical head when `None`).
    pub fn new(
        storage: Store,
        blockchain: Arc<Blockchain>,
        config: ForkSessionConfig,
    ) -> Result<Self, RpcErr> {
        let chain_config = storage.get_chain_config();
        let is_l1 = matches!(blockchain.options.r#type, BlockchainType::L1);
        let (base, branch) = Self::pin_canonical_base(
            &storage,
            config.fork_block_number,
            config.auto_impersonate,
            config.max_session_memory_bytes,
        )?;
        Ok(Self {
            storage,
            blockchain,
            chain_config,
            is_l1,
            config,
            base,
            branch,
            legacy_trie: None,
            next_snapshot_id: 1,
            snapshots: BTreeMap::new(),
        })
    }

    fn pin_canonical_base(
        storage: &Store,
        target_block_number: Option<BlockNumber>,
        auto_impersonate: bool,
        max_session_memory_bytes: usize,
    ) -> Result<(PinnedForkBase, ForkBranchState), RpcErr> {
        let block_number = match target_block_number {
            Some(n) => n,
            None => storage
                .get_latest_block_number()
                .map_err(|e| RpcErr::Internal(format!("failed to read canonical head: {e}")))?,
        };
        let header = storage
            .get_block_header_no_cache(block_number)
            .map_err(|e| {
                RpcErr::Internal(format!("failed to read block header {block_number}: {e}"))
            })?
            .ok_or_else(|| {
                RpcErr::InvalidParams(format!(
                    "cannot fork at block {block_number}: block header not found"
                ))
            })?;
        let block_hash = header.hash();
        let state_view = storage
            .state_view_no_cache(header.state_root)
            .map_err(|e| {
                RpcErr::Internal(format!(
                    "failed to pin state snapshot at block {block_number}: {e}"
                ))
            })?
            .ok_or_else(|| {
                RpcErr::InvalidParams(format!(
                    "cannot fork at block {block_number}: state root {:#x} is not available locally",
                    header.state_root
                ))
            })?;
        let state_view = Arc::new(state_view);
        let ancestors = Arc::new(ForkAncestorCache::new(
            &header,
            block_hash,
            max_session_memory_bytes,
        ));
        let vm_db = ForkBaseVmDb {
            state_view: Arc::clone(&state_view),
            storage: storage.clone(),
            chain_config: storage.get_chain_config(),
            ancestors: Arc::clone(&ancestors),
        };
        let state_branch = storage
            .open_fork_state_branch(header.number, block_hash, header.state_root)
            .map_err(|e| {
                RpcErr::Internal(format!(
                    "failed to open EthrexDB fork StateBranch at block {block_number}: {e}"
                ))
            })?;
        // Fail closed on inline-Merkle v2 storage (`EthrexDB`) if the native branch could not be
        // pinned (e.g., canonical head rotated out of the ring between `state_view_no_cache` and
        // `open_fork_state_branch`): legacy MPT working tries are incompatible with Format v2/v6.
        if storage.is_inline_merkle_v2() && state_branch.is_none() {
            return Err(RpcErr::InvalidParams(format!(
                "cannot fork at block {block_number}: native EthrexDB state branch is unavailable for state root {:#x}",
                header.state_root
            )));
        }

        let overlay = Arc::new(SimulationOverlay::new(header.number));
        let current_state_root = header.state_root;
        let head_header = header.clone();
        let base = PinnedForkBase {
            header,
            hash: block_hash,
            state_view,
            ancestors,
            vm_db,
        };
        let branch = ForkBranchState {
            overlay,
            overlay_bytes: 0,
            storage_roots: Arc::new(HashMap::new()),
            pending_direct_updates: Arc::new(Vec::new()),
            pending_direct_storage_roots: Arc::new(Vec::new()),
            pending_direct_bytes: 0,
            state_branch,
            current_state_root,
            head_header,
            synthetic_blocks: Arc::new(BTreeMap::new()),
            synthetic_bytes: 0,
            synthetic_by_hash: Arc::new(HashMap::new()),
            synthetic_tx_index: Arc::new(HashMap::new()),
            impersonated: Arc::new(HashSet::new()),
            auto_impersonate,
            time_offset: 0,
            next_block_timestamp: None,
        };
        Ok((base, branch))
    }

    /// Estimated heap memory currently retained by this fork session (bytes), deduplicating
    /// `Arc`-shared overlays, storage-root maps, and synthetic block payloads across snapshots.
    pub fn estimated_memory_bytes(&self) -> usize {
        // Because `evm_revert(id)` discards every snapshot taken after `id`, every live
        // snapshot's `synthetic_blocks` is always a subset of `self.branch.synthetic_blocks`,
        // so `self.branch.synthetic_bytes` accounts for all unique `SyntheticBlock` payloads.
        let mut total = self.branch.synthetic_bytes;
        let mut seen_overlays = HashSet::with_capacity(self.snapshots.len() + 1);
        let mut seen_pending = HashSet::with_capacity(self.snapshots.len() + 1);
        let mut seen_storage_roots = HashSet::with_capacity(self.snapshots.len() + 1);
        let mut seen_block_maps = HashSet::with_capacity(self.snapshots.len() + 1);
        let mut seen_hash_maps = HashSet::with_capacity(self.snapshots.len() + 1);
        let mut seen_tx_indexes = HashSet::with_capacity(self.snapshots.len() + 1);
        let mut seen_impersonated = HashSet::with_capacity(self.snapshots.len() + 1);
        let mut seen_native_branches = HashSet::with_capacity(self.snapshots.len() + 1);

        for b in std::iter::once(&self.branch).chain(self.snapshots.values()) {
            if seen_overlays.insert(Arc::as_ptr(&b.overlay) as usize) {
                total = total.saturating_add(b.overlay_bytes);
            }
            if seen_pending.insert(Arc::as_ptr(&b.pending_direct_updates) as usize) {
                total = total.saturating_add(b.pending_direct_bytes);
            }
            if seen_storage_roots.insert(Arc::as_ptr(&b.storage_roots) as usize) {
                total = total.saturating_add(b.storage_roots.len().saturating_mul(64));
            }
            if seen_block_maps.insert(Arc::as_ptr(&b.synthetic_blocks) as usize) {
                total = total.saturating_add(b.synthetic_blocks.len().saturating_mul(48));
            }
            if seen_hash_maps.insert(Arc::as_ptr(&b.synthetic_by_hash) as usize) {
                total = total.saturating_add(b.synthetic_by_hash.len().saturating_mul(64));
            }
            if seen_tx_indexes.insert(Arc::as_ptr(&b.synthetic_tx_index) as usize) {
                total = total.saturating_add(b.synthetic_tx_index.len().saturating_mul(80));
            }
            if seen_impersonated.insert(Arc::as_ptr(&b.impersonated) as usize) {
                total = total.saturating_add(
                    b.impersonated
                        .capacity()
                        .max(b.impersonated.len())
                        .saturating_mul(32),
                );
            }
            if let Some(nb) = &b.state_branch
                && seen_native_branches.insert(nb.identity_ptr())
            {
                total = total.saturating_add(nb.estimated_memory_bytes());
            }
        }
        if let Some(lt) = &self.legacy_trie {
            total = total.saturating_add(lt.cached_bytes);
        }
        let ancestor_entries = self
            .base
            .ancestors
            .by_number
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        total.saturating_add(ancestor_entries.saturating_mul(64))
    }

    /// Retains `staged_trie` in `self.legacy_trie` ONLY if its bounded in-memory size fits
    /// within the remaining session memory budget; otherwise drops it cleanly so the optional
    /// working trie cache can never push the session over `max_session_memory_bytes`.
    fn retain_legacy_trie_within_budget(&mut self, staged_trie: Option<LegacyForkStateRoots>) {
        self.legacy_trie = None;
        let Some(mut lt) = staged_trie else {
            return;
        };
        let limit = self.config.max_session_memory_bytes;
        let remaining = if limit == 0 {
            usize::MAX
        } else {
            limit.saturating_sub(self.estimated_memory_bytes())
        };
        if let Some(bytes) = lt.estimated_memory_bytes_bounded(remaining) {
            lt.cached_bytes = bytes;
            self.legacy_trie = Some(lt);
        }
    }

    fn check_memory_budget(&self, additional_bytes: usize) -> Result<(), RpcErr> {
        let limit = self.config.max_session_memory_bytes;
        if limit == 0 {
            return Ok(());
        }
        let projected = self
            .estimated_memory_bytes()
            .saturating_add(additional_bytes);
        if projected > limit {
            return Err(RpcErr::LimitExceeded(format!(
                "fork session memory budget exceeded ({projected} > {limit} bytes); call evm_revert or anvil_reset"
            )));
        }
        Ok(())
    }

    /// The canonical block number this fork session is currently pinned to.
    pub fn fork_base_number(&self) -> BlockNumber {
        self.base.header.number
    }

    /// The canonical block hash this fork session is currently pinned to.
    pub fn fork_base_hash(&self) -> BlockHash {
        self.base.hash
    }

    /// Returns `true` when backed by a native `EthrexDB::StateBranch`.
    pub fn uses_native_state_branch(&self) -> bool {
        self.branch.state_branch.is_some()
    }

    /// Current chain ID.
    pub fn chain_id(&self) -> u64 {
        self.chain_config.chain_id
    }

    /// Client version string for `web3_clientVersion`.
    pub fn client_version(&self) -> &str {
        &self.config.client_version
    }

    /// Current fork head block number (`eth_blockNumber`).
    pub fn block_number(&self) -> BlockNumber {
        self.branch.head_header.number
    }

    /// Current fork tip state root.
    pub fn current_state_root(&self) -> H256 {
        self.branch.current_state_root
    }

    /// Current fork head header.
    pub fn head_header(&self) -> &BlockHeader {
        &self.branch.head_header
    }

    /// Current gas price suggestion (`eth_gasPrice`).
    pub fn gas_price(&self) -> u64 {
        let base_fee = self.branch.head_header.base_fee_per_gas.unwrap_or(0);
        base_fee.saturating_add(DEFAULT_PRIORITY_FEE_WEI)
    }

    /// Suggested max priority fee (`eth_maxPriorityFeePerGas`).
    pub fn max_priority_fee_per_gas(&self) -> u64 {
        DEFAULT_PRIORITY_FEE_WEI
    }

    // -------------------------------------------------------------------------
    // Cheatcodes: Snapshots, Time, Impersonation, State Overrides, Reset, Mine
    // -------------------------------------------------------------------------

    /// `evm_snapshot`: capture an `O(1)` snapshot of the current fork branch state.
    pub fn snapshot(&mut self) -> Result<U256, RpcErr> {
        if self.snapshots.len() >= MAX_FORK_SNAPSHOTS {
            return Err(RpcErr::LimitExceeded(format!(
                "fork snapshot limit reached ({MAX_FORK_SNAPSHOTS}); revert or reset older snapshots"
            )));
        }
        let id = U256::from(self.next_snapshot_id);
        self.next_snapshot_id = self
            .next_snapshot_id
            .checked_add(1)
            .ok_or_else(|| RpcErr::Internal("fork snapshot id overflow".to_string()))?;
        self.snapshots.insert(id, self.branch.clone());
        Ok(id)
    }

    /// `evm_revert`: restore a previously captured snapshot in `O(1)` time.
    ///
    /// Matches Anvil/Hardhat/Ganache semantics: returns `false` if `id` is unknown, and consumes
    /// `id` plus all snapshots taken after `id` on success.
    pub fn revert(&mut self, id: U256) -> bool {
        let Some(restored) = self.snapshots.remove(&id) else {
            return false;
        };
        // Invalidate any newer nested snapshots taken after `id`.
        let _ = self.snapshots.split_off(&id);
        self.branch = restored;
        // Lazily rebuild legacy in-memory trie on next write (O(1) revert on all backends).
        self.legacy_trie = None;
        true
    }

    /// `anvil_reset` / `hardhat_reset`: atomically re-pin the fork session to the latest
    /// canonical head (or `block_number` if specified), discarding all synthetic blocks,
    /// overlays, and snapshots. If pinning fails, the active fork session is left untouched.
    pub fn reset(&mut self, block_number: Option<BlockNumber>) -> Result<(), RpcErr> {
        let (base, branch) = Self::pin_canonical_base(
            &self.storage,
            block_number,
            self.config.auto_impersonate,
            self.config.max_session_memory_bytes,
        )?;
        self.base = base;
        self.branch = branch;
        self.legacy_trie = None;
        self.snapshots.clear();
        self.next_snapshot_id = 1;
        Ok(())
    }

    /// `evm_increaseTime`: advance the next mined block's timestamp offset by `seconds`.
    pub fn increase_time(&mut self, seconds: u64) -> Result<u64, RpcErr> {
        self.branch.time_offset = self
            .branch
            .time_offset
            .checked_add(seconds)
            .ok_or_else(|| RpcErr::InvalidParams("time offset overflow".to_string()))?;
        Ok(self.branch.time_offset)
    }

    /// `evm_setNextBlockTimestamp`: set the exact timestamp for the next mined block.
    pub fn set_next_block_timestamp(&mut self, timestamp: u64) -> Result<(), RpcErr> {
        let prev = self.branch.head_header.timestamp;
        if timestamp <= prev {
            return Err(RpcErr::InvalidParams(format!(
                "timestamp {timestamp} must be greater than previous block timestamp {prev}"
            )));
        }
        self.branch.next_block_timestamp = Some(timestamp);
        Ok(())
    }

    /// `anvil_impersonateAccount` / `hardhat_impersonateAccount`.
    pub fn impersonate_account(&mut self, address: Address) -> Result<(), RpcErr> {
        if self.branch.impersonated.contains(&address) {
            return Ok(());
        }
        if self.branch.impersonated.len() >= MAX_IMPERSONATED_ACCOUNTS {
            return Err(RpcErr::LimitExceeded(format!(
                "impersonated account limit reached ({MAX_IMPERSONATED_ACCOUNTS})"
            )));
        }
        let cur_len = self.branch.impersonated.len();
        let cur_cap = self.branch.impersonated.capacity().max(cur_len);
        let shared = Arc::strong_count(&self.branch.impersonated) > 1;
        if shared || cur_len >= cur_cap {
            // Stage in a freshly allocated set whenever insertion could allocate/resize (including
            // tombstone-shrunk hashbrown tables) or CoW-duplicate a snapshot-shared set, then check
            // the EXACT resulting capacity against the session memory budget before committing.
            let mut next = HashSet::with_capacity(cur_len + 1);
            next.extend(self.branch.impersonated.iter().copied());
            next.insert(address);
            let next_bytes = next.capacity().max(next.len()).saturating_mul(32);
            let additional = if shared {
                next_bytes
            } else {
                let cur_bytes = cur_cap.saturating_mul(32);
                next_bytes.saturating_sub(cur_bytes)
            };
            self.check_memory_budget(additional)?;
            self.branch.impersonated = Arc::new(next);
            return Ok(());
        }
        // Strictly `strong_count == 1` and `cur_len < cur_cap`: guaranteed zero reallocation.
        Arc::make_mut(&mut self.branch.impersonated).insert(address);
        Ok(())
    }

    /// `anvil_stopImpersonatingAccount` / `hardhat_stopImpersonatingAccount`.
    pub fn stop_impersonating_account(&mut self, address: Address) -> Result<(), RpcErr> {
        if !self.branch.impersonated.contains(&address) {
            return Ok(());
        }
        if Arc::strong_count(&self.branch.impersonated) > 1 {
            // Build a freshly compacted set omitting `address` rather than cloning a potentially
            // over-allocated hash table, and charge its exact allocated capacity before commit.
            let target_len = self.branch.impersonated.len().saturating_sub(1);
            let mut next = HashSet::with_capacity(target_len);
            for &a in self.branch.impersonated.iter() {
                if a != address {
                    next.insert(a);
                }
            }
            let new_bytes = next.capacity().max(next.len()).saturating_mul(32);
            self.check_memory_budget(new_bytes)?;
            self.branch.impersonated = Arc::new(next);
            return Ok(());
        }
        let set = Arc::make_mut(&mut self.branch.impersonated);
        set.remove(&address);
        if set.capacity() > 64 && set.len().saturating_mul(4) <= set.capacity() {
            set.shrink_to_fit();
        }
        Ok(())
    }

    /// `anvil_autoImpersonateAccount`.
    pub fn set_auto_impersonate(&mut self, enabled: bool) {
        self.branch.auto_impersonate = enabled;
    }

    /// `anvil_setBalance` / `hardhat_setBalance`.
    pub fn set_balance(&mut self, address: Address, balance: U256) -> Result<(), RpcErr> {
        let current = self.tip_account_state(address)?.unwrap_or_default();
        let mut update = AccountUpdate::new(address);
        update.info = Some(AccountInfo {
            balance,
            nonce: current.nonce,
            code_hash: current.code_hash,
        });
        self.apply_direct_state_update(update)
    }

    /// `anvil_setNonce` / `hardhat_setNonce`.
    pub fn set_nonce(&mut self, address: Address, nonce: u64) -> Result<(), RpcErr> {
        let current = self.tip_account_state(address)?.unwrap_or_default();
        let mut update = AccountUpdate::new(address);
        update.info = Some(AccountInfo {
            balance: current.balance,
            nonce,
            code_hash: current.code_hash,
        });
        self.apply_direct_state_update(update)
    }

    /// `anvil_setCode` / `hardhat_setCode`.
    pub fn set_code(&mut self, address: Address, bytecode: Bytes) -> Result<(), RpcErr> {
        let current = self.tip_account_state(address)?.unwrap_or_default();
        let mut update = AccountUpdate::new(address);
        if bytecode.is_empty() {
            update.info = Some(AccountInfo {
                balance: current.balance,
                nonce: current.nonce,
                code_hash: *EMPTY_KECCAK_HASH,
            });
        } else {
            let (code_hash, code) = synthetic_code(bytecode);
            update.info = Some(AccountInfo {
                balance: current.balance,
                nonce: current.nonce,
                code_hash,
            });
            update.code = Some(code);
        }
        self.apply_direct_state_update(update)
    }

    /// `anvil_setStorageAt` / `hardhat_setStorageAt`.
    pub fn set_storage_at(
        &mut self,
        address: Address,
        slot: H256,
        value: U256,
    ) -> Result<(), RpcErr> {
        let current = self.tip_account_state(address)?.unwrap_or_default();
        let mut update = AccountUpdate::new(address);
        update.info = Some(AccountInfo {
            balance: current.balance,
            nonce: current.nonce,
            code_hash: current.code_hash,
        });
        update.added_storage.insert(slot, value);
        self.apply_direct_state_update(update)
    }

    fn tip_vm_db(&self) -> ForkVmDatabase {
        ForkVmDatabase::new(
            self.base.vm_db.clone(),
            Arc::clone(&self.branch.overlay),
            Arc::clone(&self.branch.storage_roots),
            Arc::clone(&self.branch.synthetic_blocks),
            self.branch.head_header.number,
        )
    }

    fn tip_account_state(&self, address: Address) -> Result<Option<AccountState>, RpcErr> {
        self.tip_vm_db()
            .get_account_state(address)
            .map_err(|e| RpcErr::Internal(format!("fork account read failed: {e}")))
    }

    fn native_branch_growth_bytes(&self, next_branch: Option<&dyn ForkStateBranch>) -> usize {
        let Some(next) = next_branch else {
            return 0;
        };
        let next_ptr = next.identity_ptr();
        let cur_ptr = self.branch.state_branch.as_ref().map(|b| b.identity_ptr());
        if cur_ptr == Some(next_ptr) {
            return 0;
        }
        let next_bytes = next.estimated_memory_bytes();
        let cur_retained_by_snapshot = cur_ptr.is_some_and(|ptr| {
            self.snapshots
                .values()
                .any(|s| s.state_branch.as_ref().map(|b| b.identity_ptr()) == Some(ptr))
        });
        if cur_retained_by_snapshot {
            next_bytes
        } else {
            let cur_bytes = self
                .branch
                .state_branch
                .as_ref()
                .map_or(0, |b| b.estimated_memory_bytes());
            next_bytes.saturating_sub(cur_bytes)
        }
    }

    fn apply_direct_state_update(&mut self, update: AccountUpdate) -> Result<(), RpcErr> {
        let update = normalize_fork_update(update);
        let delta_bytes = estimate_account_update_bytes(&update);
        let delta = [update.clone()];
        let touched = [update.address];
        let mut next_overlay = (*self.branch.overlay).clone();
        next_overlay.merge_update(update.clone());
        let next_overlay_bytes = estimate_overlay_bytes(&next_overlay);
        let staged = self.compute_next_state_root(&delta, &touched, &next_overlay)?;

        // Compute exact projected memory growth across overlay, pending deltas, storage roots,
        // and native EthrexDB StateBranch BEFORE committing; on failure `staged` (including any
        // staged `legacy_trie`) is dropped cleanly without mutating `self.branch`.
        let overlay_growth = if Arc::strong_count(&self.branch.overlay) > 1 {
            next_overlay_bytes
        } else {
            next_overlay_bytes.saturating_sub(self.branch.overlay_bytes)
        };
        let new_sroot_entries = staged
            .storage_roots
            .iter()
            .filter(|(addr, root)| root.is_some() && !self.branch.storage_roots.contains_key(addr))
            .count();
        let mut cow_bytes = overlay_growth
            .saturating_add(delta_bytes)
            .saturating_add(staged.storage_roots.len().saturating_mul(64))
            .saturating_add(new_sroot_entries.saturating_mul(64))
            .saturating_add(self.native_branch_growth_bytes(staged.next_branch.as_deref()));
        if Arc::strong_count(&self.branch.pending_direct_updates) > 1 {
            cow_bytes = cow_bytes.saturating_add(self.branch.pending_direct_bytes);
        }
        if Arc::strong_count(&self.branch.storage_roots) > 1 {
            cow_bytes =
                cow_bytes.saturating_add(self.branch.storage_roots.len().saturating_mul(64));
        }
        self.check_memory_budget(cow_bytes)?;

        self.branch.overlay = Arc::new(next_overlay);
        self.branch.overlay_bytes = next_overlay_bytes;
        apply_storage_root_updates(
            Arc::make_mut(&mut self.branch.storage_roots),
            &staged.storage_roots,
        );
        Arc::make_mut(&mut self.branch.pending_direct_updates).push(update);
        Arc::make_mut(&mut self.branch.pending_direct_storage_roots)
            .extend_from_slice(&staged.storage_roots);
        self.branch.pending_direct_bytes = self
            .branch
            .pending_direct_bytes
            .saturating_add(delta_bytes)
            .saturating_add(staged.storage_roots.len().saturating_mul(64));
        self.branch.state_branch = staged.next_branch;
        self.branch.current_state_root = staged.state_root;
        self.retain_legacy_trie_within_budget(staged.legacy_trie);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn has_cached_legacy_trie(&self) -> bool {
        self.legacy_trie.is_some()
    }

    #[cfg(test)]
    pub(crate) fn storage_root_for_test(&self, address: Address) -> Result<Option<H256>, RpcErr> {
        Ok(self.tip_account_state(address)?.map(|s| s.storage_root))
    }

    #[cfg(test)]
    pub(crate) fn apply_test_update_batch(
        &mut self,
        updates: &[AccountUpdate],
    ) -> Result<(), RpcErr> {
        let normalized: Vec<AccountUpdate> =
            updates.iter().cloned().map(normalize_fork_update).collect();
        let delta_bytes = estimate_account_updates_bytes(&normalized);
        let touched: Vec<Address> = normalized.iter().map(|u| u.address).collect();
        let mut next_overlay = (*self.branch.overlay).clone();
        for upd in &normalized {
            next_overlay.merge_update(upd.clone());
        }
        let next_overlay_bytes = estimate_overlay_bytes(&next_overlay);
        let staged = self.compute_next_state_root(&normalized, &touched, &next_overlay)?;
        self.branch.overlay = Arc::new(next_overlay);
        self.branch.overlay_bytes = next_overlay_bytes;
        apply_storage_root_updates(
            Arc::make_mut(&mut self.branch.storage_roots),
            &staged.storage_roots,
        );
        Arc::make_mut(&mut self.branch.pending_direct_updates).extend(normalized);
        Arc::make_mut(&mut self.branch.pending_direct_storage_roots)
            .extend_from_slice(&staged.storage_roots);
        self.branch.pending_direct_bytes = self
            .branch
            .pending_direct_bytes
            .saturating_add(delta_bytes)
            .saturating_add(staged.storage_roots.len().saturating_mul(64));
        self.branch.state_branch = staged.next_branch;
        self.branch.current_state_root = staged.state_root;
        self.retain_legacy_trie_within_budget(staged.legacy_trie);
        Ok(())
    }

    /// Computes the next authenticated state root and updated per-account storage roots from
    /// `delta` and the resulting `next_overlay` without committing `self.branch` or
    /// `self.legacy_trie`. The caller MUST assign `self.legacy_trie = staged.legacy_trie` only at
    /// the atomic commit point so any subsequent failure (e.g. memory budget exceeded) drops the
    /// staged working trie cleanly instead of poisoning future roots.
    fn compute_next_state_root(
        &mut self,
        delta: &[AccountUpdate],
        touched: &[Address],
        next_overlay: &SimulationOverlay,
    ) -> Result<StagedStateRoot, RpcErr> {
        if let Some(branch) = &self.branch.state_branch {
            if delta.is_empty() {
                return Ok(StagedStateRoot {
                    next_branch: Some(branch.fork_branch()),
                    state_root: branch.state_root(),
                    storage_roots: Vec::new(),
                    legacy_trie: None,
                });
            }
            let child = branch
                .apply_updates_or_rebase(delta, &|| next_overlay.updates_vec())
                .map_err(|e| {
                    RpcErr::Internal(format!("fork state root computation failed: {e}"))
                })?;
            let root = child.state_root();
            let mut seen = HashSet::with_capacity(touched.len());
            let mut storage_roots = Vec::with_capacity(touched.len());
            for &addr in touched {
                if !seen.insert(addr) {
                    continue;
                }
                let sroot = child.account_storage_root(addr).map_err(|e| {
                    RpcErr::Internal(format!("fork storage root lookup failed: {e}"))
                })?;
                storage_roots.push((addr, sroot));
            }
            return Ok(StagedStateRoot {
                next_branch: Some(child),
                state_root: root,
                storage_roots,
                legacy_trie: None,
            });
        }

        if delta.is_empty() {
            return Ok(StagedStateRoot {
                next_branch: None,
                state_root: self.branch.current_state_root,
                storage_roots: Vec::new(),
                legacy_trie: self.legacy_trie.take(),
            });
        }

        // Legacy RocksDB / InMemory backend: take ownership of the cached working trie BEFORE
        // applying and return it inside `StagedStateRoot` so any error before commit drops the
        // partially/uncommitted trie and leaves `self.legacy_trie == None` (rebuilt cleanly from
        // the last committed overlay on the next call).
        let mut roots = match self.legacy_trie.take() {
            Some(existing) => existing,
            None => LegacyForkStateRoots::from_overlay(
                Arc::clone(&self.base.state_view),
                &self.branch.overlay,
            )?,
        };
        let (root, storage_roots) = roots.apply_addresses(next_overlay, touched)?;
        Ok(StagedStateRoot {
            next_branch: None,
            state_root: root,
            storage_roots,
            legacy_trie: Some(roots),
        })
    }

    /// `evm_mine` / `anvil_mine` / `hardhat_mine`: mine `blocks` synthetic blocks with optional
    /// spacing `interval` (default 12s) or a single block at `explicit_timestamp`.
    ///
    /// Atomic across the entire multi-block request: if any block fails, restores the pre-call
    /// branch state cleanly.
    pub fn mine_blocks(
        &mut self,
        blocks: u64,
        interval: Option<u64>,
        explicit_timestamp: Option<u64>,
    ) -> Result<(), RpcErr> {
        if blocks == 0 {
            return Ok(());
        }
        if blocks > MAX_MINE_BLOCKS {
            return Err(RpcErr::InvalidParams(format!(
                "cannot mine {blocks} blocks in one call (max {MAX_MINE_BLOCKS})"
            )));
        }
        if explicit_timestamp.is_some() && blocks > 1 {
            return Err(RpcErr::InvalidParams(
                "explicit timestamp cannot be combined with mining multiple blocks".to_string(),
            ));
        }
        if let Some(iv) = interval
            && iv == 0
        {
            return Err(RpcErr::InvalidParams(
                "block interval must be >= 1 second".to_string(),
            ));
        }
        if blocks == 1 {
            self.mine_single_block(&[], interval, explicit_timestamp)?;
            return Ok(());
        }
        let saved_branch = self.branch.clone();
        for _ in 0..blocks {
            if let Err(err) = self.mine_single_block(&[], interval, explicit_timestamp) {
                self.branch = saved_branch;
                self.legacy_trie = None;
                return Err(err);
            }
        }
        Ok(())
    }

    fn resolve_next_timestamp(
        &self,
        interval: Option<u64>,
        explicit_timestamp: Option<u64>,
    ) -> Result<u64, RpcErr> {
        let prev = self.branch.head_header.timestamp;
        if let Some(ts) = explicit_timestamp {
            if ts <= prev {
                return Err(RpcErr::InvalidParams(format!(
                    "timestamp {ts} must be greater than previous block timestamp {prev}"
                )));
            }
            return Ok(ts);
        }
        if let Some(ts) = self.branch.next_block_timestamp {
            if ts <= prev {
                return Err(RpcErr::InvalidParams(format!(
                    "next block timestamp {ts} must be greater than previous block timestamp {prev}"
                )));
            }
            return Ok(ts);
        }
        let step = if self.branch.time_offset > 0 {
            self.branch.time_offset
        } else {
            interval.unwrap_or(DEFAULT_BLOCK_TIME_SECS)
        };
        prev.checked_add(step.max(1))
            .ok_or_else(|| RpcErr::InvalidParams("block timestamp overflow".to_string()))
    }

    fn build_next_header(&self, timestamp: u64) -> Result<BlockHeader, RpcErr> {
        let parent = &self.branch.head_header;
        let number = parent
            .number
            .checked_add(1)
            .ok_or_else(|| RpcErr::InvalidParams("block number overflow".to_string()))?;
        let fork = self.chain_config.fork(timestamp);
        let gas_limit = if parent.gas_limit == 0 {
            FALLBACK_BLOCK_GAS_LIMIT
        } else {
            parent.gas_limit
        };

        let base_fee_per_gas = parent.base_fee_per_gas.map(|parent_base_fee| {
            calculate_base_fee_per_gas(
                gas_limit,
                gas_limit,
                parent.gas_used,
                parent_base_fee,
                ELASTICITY_MULTIPLIER,
            )
            .unwrap_or(parent_base_fee)
        });

        let excess_blob_gas = if self.chain_config.is_cancun_activated(timestamp) {
            Some(if parent.excess_blob_gas.is_some() {
                self.chain_config
                    .get_fork_blob_schedule(timestamp)
                    .map(|schedule| calc_excess_blob_gas(parent, schedule, fork))
                    .unwrap_or_default()
            } else {
                0
            })
        } else {
            None
        };

        Ok(BlockHeader {
            parent_hash: parent.hash(),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            coinbase: parent.coinbase,
            state_root: self.branch.current_state_root,
            transactions_root: *EMPTY_TRIE_HASH,
            receipts_root: *EMPTY_TRIE_HASH,
            difficulty: U256::zero(),
            number,
            gas_limit,
            gas_used: 0,
            timestamp,
            prev_randao: H256::zero(),
            nonce: 0,
            base_fee_per_gas,
            withdrawals_root: self
                .chain_config
                .is_shanghai_activated(timestamp)
                .then(|| compute_withdrawals_root(&[], &NativeCrypto)),
            blob_gas_used: self
                .chain_config
                .is_cancun_activated(timestamp)
                .then_some(0),
            excess_blob_gas,
            parent_beacon_block_root: self
                .chain_config
                .is_cancun_activated(timestamp)
                .then_some(H256::zero()),
            requests_hash: self
                .chain_config
                .is_prague_activated(timestamp)
                .then_some(*DEFAULT_REQUESTS_HASH),
            slot_number: self
                .chain_config
                .is_amsterdam_activated(timestamp)
                .then(|| parent.slot_number.map_or(1, |slot| slot.saturating_add(1))),
            ..Default::default()
        })
    }

    /// Execute `txs` in a fresh synthetic block on top of `self.branch`, committing atomically
    /// only if validation, execution, memory-budget, and state-root computation all succeed.
    fn mine_single_block(
        &mut self,
        txs: &[ForkTx<'_>],
        interval: Option<u64>,
        explicit_timestamp: Option<u64>,
    ) -> Result<Arc<SyntheticBlock>, RpcErr> {
        let timestamp = self.resolve_next_timestamp(interval, explicit_timestamp)?;
        let mut header = self.build_next_header(timestamp)?;
        let fork = self.chain_config.fork(header.timestamp);

        let sim_db = self.tip_vm_db();
        let mut evm = self
            .blockchain
            .new_evm(sim_db)
            .map_err(|e| RpcErr::Vm(e.to_string()))?;

        let records_bal = self.is_l1 && fork >= Fork::Amsterdam;
        if records_bal {
            evm.enable_bal_recording();
            evm.set_bal_index(0);
        }
        if self.is_l1 {
            evm.apply_system_calls(&header)
                .map_err(|e| RpcErr::Vm(e.to_string()))?;
        }

        let sim_config = SimTxConfig {
            validate: true,
            trace_transfers: false,
        };
        let mut transactions = Vec::with_capacity(txs.len());
        let mut senders = Vec::with_capacity(txs.len());
        let mut tx_hashes = Vec::with_capacity(txs.len());
        let mut receipts = Vec::with_capacity(txs.len());
        let mut block_logs: Vec<Log> = Vec::new();
        let mut cumulative_gas_spent: u64 = 0;
        let mut regular_gas_used: u64 = 0;
        let mut state_gas_used: u64 = 0;
        let mut total_gas_used: u64 = 0;
        let mut blob_gas_used: u64 = 0;

        for (idx, fork_tx) in txs.iter().enumerate() {
            let tx = fork_tx.tx;
            let sender = fork_tx.sender;
            if records_bal {
                evm.set_bal_index(u32::try_from(idx + 1).unwrap_or(u32::MAX));
            }
            if total_gas_used.saturating_add(tx.gas_limit()) > header.gas_limit {
                return Err(RpcErr::InvalidParams(format!(
                    "transaction gas limit {} exceeds remaining block gas limit {}",
                    tx.gas_limit(),
                    header.gas_limit.saturating_sub(total_gas_used)
                )));
            }
            let (receipt, report) = if fork_tx.impersonated {
                let mut report = match evm.execute_tx_simulate(
                    tx,
                    &header,
                    &mut cumulative_gas_spent,
                    sender,
                    &sim_config,
                ) {
                    Ok(report) => report,
                    Err(SimulationTxError::Validation(err)) => {
                        return Err(RpcErr::InvalidParams(format!("invalid transaction: {err}")));
                    }
                    Err(SimulationTxError::Evm(err)) => return Err(RpcErr::Vm(err.to_string())),
                };
                let mut receipt = Receipt::new(
                    tx.tx_type(),
                    report.is_success(),
                    cumulative_gas_spent,
                    report.logs.clone(),
                );
                if matches!(tx, Transaction::FrameTransaction(_)) {
                    receipt.payer = report.payer_address;
                    receipt.frame_receipts = report.frame_results.take().map(|results| {
                        results
                            .into_iter()
                            .map(|(status, gas_used, logs)| FrameReceipt {
                                status,
                                gas_used,
                                logs,
                            })
                            .collect()
                    });
                }
                (receipt, report)
            } else {
                // Signed raw transactions run through full consensus validation (including
                // EIP-3607 sender-is-EOA enforcement) and build complete Hegota frame receipts.
                match evm.execute_tx(tx, &header, &mut cumulative_gas_spent, sender) {
                    Ok(pair) => pair,
                    Err(EvmError::Transaction(err)) => {
                        return Err(RpcErr::InvalidParams(format!("invalid transaction: {err}")));
                    }
                    Err(err) => return Err(RpcErr::Vm(err.to_string())),
                }
            };

            let tx_blob_count = tx.blob_versioned_hashes().len() as u64;
            if tx_blob_count > 0 {
                let max_blob_gas = self
                    .chain_config
                    .get_fork_blob_schedule(header.timestamp)
                    .map(|s| u64::from(s.max).saturating_mul(u64::from(GAS_PER_BLOB)))
                    .unwrap_or(0);
                let tx_blob_gas = tx_blob_count.saturating_mul(u64::from(GAS_PER_BLOB));
                if max_blob_gas == 0 || blob_gas_used.saturating_add(tx_blob_gas) > max_blob_gas {
                    return Err(RpcErr::InvalidParams(format!(
                        "transaction blob gas {tx_blob_gas} exceeds remaining block blob gas limit {}",
                        max_blob_gas.saturating_sub(blob_gas_used)
                    )));
                }
            }
            total_gas_used = total_gas_used.saturating_add(report.gas_used);
            state_gas_used = state_gas_used.saturating_add(report.state_gas_used);
            regular_gas_used = regular_gas_used
                .saturating_add(report.gas_used.saturating_sub(report.state_gas_used));
            blob_gas_used =
                blob_gas_used.saturating_add(tx_blob_count.saturating_mul(u64::from(GAS_PER_BLOB)));

            // Aggregate receipt logs directly (matches canonical payload construction, including
            // partially successful Hegota frame transactions that retain frame logs).
            block_logs.extend(receipt.logs.iter().cloned());
            tx_hashes.push(tx.hash(&NativeCrypto));
            transactions.push(tx.clone());
            senders.push(sender);
            receipts.push(receipt);
        }

        header.gas_used = if fork >= Fork::Amsterdam {
            regular_gas_used.max(state_gas_used)
        } else {
            total_gas_used
        };
        if header.blob_gas_used.is_some() {
            header.blob_gas_used = Some(blob_gas_used);
        }
        if self.chain_config.is_lstar_activated(header.timestamp) {
            let base_fee_per_gas = header.base_fee_per_gas.unwrap_or(0);
            let gas_spent = receipts.last().map(|r| r.cumulative_gas_used).unwrap_or(0);
            let blob_base_fee = blob_gas_price_for_header(&header, &self.chain_config);
            header.burned_fees = Some(compute_burned_fees(
                base_fee_per_gas,
                gas_spent,
                blob_base_fee,
                blob_gas_used,
            ));
        }

        if records_bal {
            evm.set_bal_index(u32::try_from(txs.len() + 1).unwrap_or(u32::MAX));
        }
        if self.is_l1 && self.chain_config.is_prague_activated(header.timestamp) {
            let requests = evm
                .extract_requests(&receipts, &header)
                .map_err(|e| RpcErr::Vm(e.to_string()))?;
            let encoded: Vec<_> = requests.iter().map(|r| r.encode()).collect();
            header.requests_hash = Some(compute_requests_hash(&encoded));
        }
        header.block_access_list_hash = evm.take_bal().map(|bal| bal.compute_hash(&NativeCrypto));

        let updates: Vec<AccountUpdate> = evm
            .get_state_transitions()
            .map_err(|e| RpcErr::Vm(e.to_string()))?
            .into_iter()
            .map(normalize_fork_update)
            .collect();
        drop(evm);

        let touched: Vec<Address> = updates.iter().map(|u| u.address).collect();
        let (next_overlay_arc, next_overlay_bytes, staged) = if updates.is_empty() {
            let staged = StagedStateRoot {
                next_branch: self.branch.state_branch.as_ref().map(|b| b.fork_branch()),
                state_root: self.branch.current_state_root,
                storage_roots: Vec::new(),
                legacy_trie: self.legacy_trie.take(),
            };
            (
                Arc::clone(&self.branch.overlay),
                self.branch.overlay_bytes,
                staged,
            )
        } else {
            let mut next_overlay = (*self.branch.overlay).clone();
            for update in &updates {
                next_overlay.merge_update(update.clone());
            }
            let next_bytes = estimate_overlay_bytes(&next_overlay);
            let staged = self.compute_next_state_root(&updates, &touched, &next_overlay)?;
            (Arc::new(next_overlay), next_bytes, staged)
        };

        header.state_root = staged.state_root;
        header.transactions_root = if transactions.is_empty() {
            *EMPTY_TRIE_HASH
        } else {
            compute_transactions_root(&transactions, &NativeCrypto)
        };
        header.receipts_root = if receipts.is_empty() {
            *EMPTY_TRIE_HASH
        } else {
            compute_receipts_root(&receipts, &NativeCrypto)
        };
        header.logs_bloom = if block_logs.is_empty() {
            Default::default()
        } else {
            bloom_from_logs(&block_logs, &NativeCrypto)
        };

        let body = BlockBody {
            transactions,
            ommers: Vec::new(),
            withdrawals: self
                .chain_config
                .is_shanghai_activated(header.timestamp)
                .then(Vec::new),
        };
        let block = Block::new(header, body);
        let block_hash = block.header.hash();
        let block_number = block.header.number;

        let pre_block_updates = (*self.branch.pending_direct_updates).clone();
        let pre_block_storage_roots = (*self.branch.pending_direct_storage_roots).clone();
        let block_estimated_bytes = estimate_synthetic_block_bytes(
            &block,
            &receipts,
            &pre_block_updates,
            &pre_block_storage_roots,
            &updates,
            &staged.storage_roots,
        );
        let overlay_growth = if Arc::ptr_eq(&next_overlay_arc, &self.branch.overlay) {
            0
        } else if Arc::strong_count(&self.branch.overlay) > 1 {
            // Snapshot retains the previous overlay, so the new overlay is net additional memory.
            next_overlay_bytes
        } else {
            next_overlay_bytes.saturating_sub(self.branch.overlay_bytes)
        };
        // Account for both CoW duplication of shared index maps AND the newly inserted entries
        // that `estimated_memory_bytes()` will count post-commit.
        let new_sroot_entries = staged
            .storage_roots
            .iter()
            .filter(|(addr, root)| root.is_some() && !self.branch.storage_roots.contains_key(addr))
            .count();
        let mut index_growth_bytes =
            48usize // new synthetic_blocks entry
                .saturating_add(64) // new synthetic_by_hash entry
                .saturating_add(tx_hashes.len().saturating_mul(80)) // new synthetic_tx_index entries
                .saturating_add(new_sroot_entries.saturating_mul(64)); // new storage_roots entries
        if Arc::strong_count(&self.branch.synthetic_blocks) > 1 {
            index_growth_bytes = index_growth_bytes
                .saturating_add(self.branch.synthetic_blocks.len().saturating_mul(48));
        }
        if Arc::strong_count(&self.branch.synthetic_by_hash) > 1 {
            index_growth_bytes = index_growth_bytes
                .saturating_add(self.branch.synthetic_by_hash.len().saturating_mul(64));
        }
        if !tx_hashes.is_empty() && Arc::strong_count(&self.branch.synthetic_tx_index) > 1 {
            index_growth_bytes = index_growth_bytes
                .saturating_add(self.branch.synthetic_tx_index.len().saturating_mul(80));
        }
        if !staged.storage_roots.is_empty() && Arc::strong_count(&self.branch.storage_roots) > 1 {
            index_growth_bytes = index_growth_bytes
                .saturating_add(self.branch.storage_roots.len().saturating_mul(64));
        }
        // Only subtract `pending_direct_bytes` if dropping `self.branch`'s pending Vecs will
        // actually release them (i.e. no snapshot shares them).
        let released_pending_bytes = if Arc::strong_count(&self.branch.pending_direct_updates) == 1
            && Arc::strong_count(&self.branch.pending_direct_storage_roots) == 1
        {
            self.branch.pending_direct_bytes
        } else {
            0
        };
        let native_branch_growth = self.native_branch_growth_bytes(staged.next_branch.as_deref());
        let net_block_growth = block_estimated_bytes
            .saturating_sub(released_pending_bytes)
            .saturating_add(overlay_growth)
            .saturating_add(index_growth_bytes)
            .saturating_add(native_branch_growth);
        self.check_memory_budget(net_block_growth)?;

        let synthetic = Arc::new(SyntheticBlock {
            block,
            block_hash,
            receipts,
            senders,
            tx_hashes,
            pre_block_updates,
            pre_block_storage_roots,
            block_updates: updates,
            block_storage_roots: staged.storage_roots.clone(),
        });

        // Commit atomically to `self.branch` (never touching canonical storage).
        self.branch.overlay = next_overlay_arc;
        self.branch.overlay_bytes = next_overlay_bytes;
        if !staged.storage_roots.is_empty() {
            apply_storage_root_updates(
                Arc::make_mut(&mut self.branch.storage_roots),
                &staged.storage_roots,
            );
        }
        if !self.branch.pending_direct_updates.is_empty() {
            self.branch.pending_direct_updates = Arc::new(Vec::new());
            self.branch.pending_direct_storage_roots = Arc::new(Vec::new());
            self.branch.pending_direct_bytes = 0;
        }
        self.branch.state_branch = staged.next_branch;
        self.branch.current_state_root = staged.state_root;
        self.branch.head_header = synthetic.block.header.clone();
        self.branch.next_block_timestamp = None;
        self.branch.time_offset = 0;
        self.branch.synthetic_bytes = self
            .branch
            .synthetic_bytes
            .saturating_add(block_estimated_bytes);

        Arc::make_mut(&mut self.branch.synthetic_blocks)
            .insert(block_number, Arc::clone(&synthetic));
        Arc::make_mut(&mut self.branch.synthetic_by_hash).insert(block_hash, block_number);
        if !synthetic.tx_hashes.is_empty() {
            let tx_index = Arc::make_mut(&mut self.branch.synthetic_tx_index);
            for (i, &tx_hash) in synthetic.tx_hashes.iter().enumerate() {
                tx_index.insert(tx_hash, (block_number, i));
            }
        }
        self.retain_legacy_trie_within_budget(staged.legacy_trie);

        Ok(synthetic)
    }

    // -------------------------------------------------------------------------
    // Transactions: eth_sendTransaction (impersonated) & eth_sendRawTransaction
    // -------------------------------------------------------------------------

    /// `eth_sendTransaction`: execute and auto-mine a transaction from an impersonated sender on
    /// the fork branch. Never touches canonical mempool or P2P gossip.
    pub fn send_transaction(&mut self, mut req: GenericTransaction) -> Result<H256, RpcErr> {
        let sender = req.from;
        if !self.branch.auto_impersonate && !self.branch.impersonated.contains(&sender) {
            return Err(RpcErr::InvalidParams(format!(
                "sender {sender:#x} is not impersonated; call anvil_impersonateAccount first"
            )));
        }
        if let Some(req_chain_id) = req.chain_id
            && req_chain_id != self.chain_config.chain_id
        {
            return Err(RpcErr::InvalidParams(format!(
                "invalid chain id: got {req_chain_id}, expected {}",
                self.chain_config.chain_id
            )));
        }
        if !req.gas_price.is_zero()
            && (req.max_fee_per_gas.is_some() || req.max_priority_fee_per_gas.is_some())
        {
            return Err(RpcErr::InvalidParams(
                "both gasPrice and (maxFeePerGas or maxPriorityFeePerGas) specified".to_string(),
            ));
        }

        let next_ts = self.resolve_next_timestamp(None, None)?;
        let next_header = self.build_next_header(next_ts)?;
        let fork = self.chain_config.fork(next_header.timestamp);

        let sender_state = self.tip_account_state(sender)?.unwrap_or_default();
        let nonce = req.nonce.unwrap_or(sender_state.nonce);
        req.nonce = Some(nonce);

        // Auto-fill fee fields when omitted so unsigned impersonated calls work seamlessly.
        let next_base_fee = next_header.base_fee_per_gas.unwrap_or(0);
        if req.gas_price.is_zero() && req.max_fee_per_gas.is_none() {
            let priority = req
                .max_priority_fee_per_gas
                .unwrap_or(if next_base_fee > 0 {
                    DEFAULT_PRIORITY_FEE_WEI
                } else {
                    0
                });
            let max_fee = next_base_fee.saturating_add(priority);
            req.max_priority_fee_per_gas = Some(priority);
            req.max_fee_per_gas = Some(max_fee);
        }

        // Auto-estimate gas when omitted, adding 20% headroom capped strictly by both
        // `max_allowed` and what the sender can actually afford so tight-balance transfers never
        // fail due to automatic headroom.
        let max_allowed = get_max_allowed_gas_limit(next_header.gas_limit, fork);
        let fee_cap = req.max_fee_per_gas.map(U256::from).unwrap_or(req.gas_price);
        let gas_limit = match req.gas {
            Some(gas) => gas,
            None => {
                let affordable = recap_with_balance(
                    max_allowed,
                    &req,
                    fee_cap,
                    || Ok(sender_state.balance),
                    None,
                )?;
                req.gas = Some(max_allowed);
                match self.estimate_gas_against_db(&req, &next_header, None, self.tip_vm_db(), None)
                {
                    Ok(est) => {
                        let with_headroom = est.saturating_add(est / 5).min(max_allowed);
                        let cap = affordable.max(est).min(max_allowed);
                        with_headroom.min(cap).max(TRANSACTION_GAS.min(cap))
                    }
                    Err(_) => {
                        // Reverting or unestimable call: fall back to the maximum gas the sender
                        // can afford so reverting txs can still be mined on-chain when requested.
                        affordable.max(TRANSACTION_GAS).min(max_allowed)
                    }
                }
            }
        };

        let tx = build_impersonated_transaction(
            &req,
            sender,
            nonce,
            gas_limit,
            self.chain_config.chain_id,
        )?;
        let expected_hash = tx.hash(&NativeCrypto);
        let block = self.mine_single_block(
            &[ForkTx {
                tx: &tx,
                sender,
                impersonated: true,
            }],
            None,
            None,
        )?;
        Ok(block.tx_hashes.first().copied().unwrap_or(expected_hash))
    }

    /// `eth_sendRawTransaction`: decode a signed raw transaction, verify L1 transaction-type
    /// eligibility, blob sidecar proofs (when EIP-4844), sender signature, and full consensus
    /// transaction validation (including EIP-3607), and auto-mine it on the fork branch. Never
    /// touches canonical mempool or P2P gossip.
    pub fn send_raw_transaction(&mut self, raw_bytes: &[u8]) -> Result<H256, RpcErr> {
        let decoded = SendRawTransactionRequest::decode_canonical(raw_bytes)
            .map_err(|e| RpcErr::BadParams(format!("failed to decode raw transaction: {e}")))?;
        let tx = decoded.to_transaction();
        if self.is_l1 && tx.tx_type().is_l2_only() {
            return Err(RpcErr::InvalidParams(format!(
                "L2-only transaction type {:?} is not supported on an L1 fork",
                tx.tx_type()
            )));
        }
        if let SendRawTransactionRequest::EIP4844(ref wrapped) = decoded {
            let next_ts = self.resolve_next_timestamp(None, None)?;
            let next_fork = self.chain_config.fork(next_ts);
            validate_raw_blob_sidecar(wrapped, raw_bytes.len(), next_fork)?;
        } else if !tx.blob_versioned_hashes().is_empty() {
            // Canonical L1 admission rejects blob-carrying non-EIP4844 transactions (such as
            // Hegota FrameTransactions carrying blob_versioned_hashes) because RPC blob sidecar
            // transport is unsupported for those envelopes.
            return Err(RpcErr::InvalidParams(
                "blob-carrying non-EIP4844 transactions are not supported without blob sidecar transport"
                    .to_string(),
            ));
        }
        if let Some(tx_chain_id) = tx.chain_id()
            && tx_chain_id != self.chain_config.chain_id
        {
            return Err(RpcErr::InvalidParams(format!(
                "invalid chain id: got {tx_chain_id}, expected {}",
                self.chain_config.chain_id
            )));
        }
        let sender = tx
            .sender(&NativeCrypto)
            .map_err(|e| RpcErr::InvalidParams(format!("invalid transaction signature: {e}")))?;
        let expected_hash = tx.hash(&NativeCrypto);
        let block = self.mine_single_block(
            &[ForkTx {
                tx: &tx,
                sender,
                impersonated: false,
            }],
            None,
            None,
        )?;
        Ok(block.tx_hashes.first().copied().unwrap_or(expected_hash))
    }

    // -------------------------------------------------------------------------
    // Standard Read & Simulation RPCs Routed Through the Active Fork Branch
    // -------------------------------------------------------------------------

    fn resolve_block(
        &self,
        block: &BlockIdentifierOrHash,
    ) -> Result<Option<ResolvedForkBlock>, RpcErr> {
        match block {
            BlockIdentifierOrHash::Identifier(id) => self.resolve_block_identifier(id),
            BlockIdentifierOrHash::Hash(hash) => self.resolve_block_hash(*hash),
        }
    }

    fn reconstruct_synthetic_state(
        &self,
        target: BlockNumber,
    ) -> (Arc<SimulationOverlay>, Arc<HashMap<Address, H256>>) {
        let mut overlay = SimulationOverlay::new(self.base.header.number);
        let mut storage_roots = HashMap::new();
        for (_, sb) in self
            .branch
            .synthetic_blocks
            .range((self.base.header.number + 1)..=target)
        {
            for upd in &sb.pre_block_updates {
                overlay.merge_update(upd.clone());
            }
            apply_storage_root_updates(&mut storage_roots, &sb.pre_block_storage_roots);
            for upd in &sb.block_updates {
                overlay.merge_update(upd.clone());
            }
            apply_storage_root_updates(&mut storage_roots, &sb.block_storage_roots);
        }
        (Arc::new(overlay), Arc::new(storage_roots))
    }

    fn resolve_block_identifier(
        &self,
        id: &BlockIdentifier,
    ) -> Result<Option<ResolvedForkBlock>, RpcErr> {
        match id {
            BlockIdentifier::Tag(
                BlockTag::Latest | BlockTag::Pending | BlockTag::Safe | BlockTag::Finalized,
            ) => Ok(Some(ResolvedForkBlock::Fork {
                header: self.branch.head_header.clone(),
                overlay: Arc::clone(&self.branch.overlay),
                storage_roots: Arc::clone(&self.branch.storage_roots),
                cutoff_block_number: self.branch.head_header.number,
            })),
            BlockIdentifier::Tag(BlockTag::Earliest) => self.resolve_block_number(0),
            BlockIdentifier::Number(n) => self.resolve_block_number(*n),
        }
    }

    fn resolve_block_number(
        &self,
        number: BlockNumber,
    ) -> Result<Option<ResolvedForkBlock>, RpcErr> {
        if number > self.branch.head_header.number {
            return Ok(None);
        }
        if number == self.branch.head_header.number {
            return Ok(Some(ResolvedForkBlock::Fork {
                header: self.branch.head_header.clone(),
                overlay: Arc::clone(&self.branch.overlay),
                storage_roots: Arc::clone(&self.branch.storage_roots),
                cutoff_block_number: number,
            }));
        }
        if number > self.base.header.number {
            if let Some(sb) = self.branch.synthetic_blocks.get(&number) {
                let (overlay, storage_roots) = self.reconstruct_synthetic_state(number);
                return Ok(Some(ResolvedForkBlock::Fork {
                    header: sb.block.header.clone(),
                    overlay,
                    storage_roots,
                    cutoff_block_number: number,
                }));
            }
            return Ok(None);
        }
        if number == self.base.header.number {
            return Ok(Some(ResolvedForkBlock::Fork {
                header: self.base.header.clone(),
                overlay: Arc::new(SimulationOverlay::new(self.base.header.number)),
                storage_roots: Arc::new(HashMap::new()),
                cutoff_block_number: number,
            }));
        }
        // Historical canonical block strictly below the fork point: resolve via immutable
        // parent-hash ancestry anchored at `self.base.hash` (immune to live canonical reorgs).
        let Some(hash) = self.base.ancestors.resolve_hash(&self.storage, number)? else {
            return Ok(None);
        };
        let Some(header) = self
            .storage
            .get_block_header_by_hash_no_cache(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Ok(None);
        };
        Ok(Some(ResolvedForkBlock::HistoricalCanonical {
            header,
            hash,
        }))
    }

    fn resolve_block_hash(&self, hash: BlockHash) -> Result<Option<ResolvedForkBlock>, RpcErr> {
        if let Some(&num) = self.branch.synthetic_by_hash.get(&hash) {
            return self.resolve_block_number(num);
        }
        if hash == self.base.hash {
            return self.resolve_block_number(self.base.header.number);
        }
        let Some(header) = self
            .storage
            .get_block_header_by_hash_no_cache(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Ok(None);
        };
        if !self
            .base
            .ancestors
            .is_pinned_ancestor(&self.storage, header.number, hash)?
        {
            return Ok(None);
        }
        Ok(Some(ResolvedForkBlock::HistoricalCanonical {
            header,
            hash,
        }))
    }

    /// `eth_getBalance`
    pub fn get_balance(
        &self,
        address: Address,
        block: &BlockIdentifierOrHash,
    ) -> Result<U256, RpcErr> {
        let Some(resolved) = self.resolve_block(block)? else {
            return Err(block.not_found());
        };
        let state = self.account_state_at(&resolved, address)?;
        Ok(state.map(|s| s.balance).unwrap_or_default())
    }

    /// `eth_getTransactionCount`
    pub fn get_transaction_count(
        &self,
        address: Address,
        block: &BlockIdentifierOrHash,
    ) -> Result<u64, RpcErr> {
        let Some(resolved) = self.resolve_block(block)? else {
            return Err(block.not_found());
        };
        let state = self.account_state_at(&resolved, address)?;
        Ok(state.map(|s| s.nonce).unwrap_or_default())
    }

    /// `eth_getStorageAt`
    pub fn get_storage_at(
        &self,
        address: Address,
        slot: H256,
        block: &BlockIdentifierOrHash,
    ) -> Result<H256, RpcErr> {
        let Some(resolved) = self.resolve_block(block)? else {
            return Err(block.not_found());
        };
        let value = match resolved {
            ResolvedForkBlock::Fork {
                overlay,
                storage_roots,
                cutoff_block_number,
                ..
            } => {
                let db = ForkVmDatabase::new(
                    self.base.vm_db.clone(),
                    overlay,
                    storage_roots,
                    Arc::clone(&self.branch.synthetic_blocks),
                    cutoff_block_number,
                );
                db.get_storage_slot(address, slot)
                    .map_err(|e| RpcErr::Internal(e.to_string()))?
                    .unwrap_or_default()
            }
            ResolvedForkBlock::HistoricalCanonical { header, .. } => {
                let db = self.historical_vm_db(header)?;
                db.get_storage_slot(address, slot)
                    .map_err(|e| RpcErr::Internal(e.to_string()))?
                    .unwrap_or_default()
            }
        };
        Ok(H256::from(value.to_big_endian()))
    }

    /// `eth_getCode`
    pub fn get_code(
        &self,
        address: Address,
        block: &BlockIdentifierOrHash,
    ) -> Result<Bytes, RpcErr> {
        let Some(resolved) = self.resolve_block(block)? else {
            return Err(block.not_found());
        };
        let Some(state) = self.account_state_at(&resolved, address)? else {
            return Ok(Bytes::new());
        };
        if state.code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Bytes::new());
        }
        match resolved {
            ResolvedForkBlock::Fork {
                overlay,
                storage_roots,
                cutoff_block_number,
                ..
            } => {
                let db = ForkVmDatabase::new(
                    self.base.vm_db.clone(),
                    overlay,
                    storage_roots,
                    Arc::clone(&self.branch.synthetic_blocks),
                    cutoff_block_number,
                );
                let code = db
                    .get_account_code(state.code_hash)
                    .map_err(|e| RpcErr::Internal(e.to_string()))?;
                Ok(Bytes::copy_from_slice(code.code()))
            }
            ResolvedForkBlock::HistoricalCanonical { .. } => {
                let code = self
                    .storage
                    .get_account_code_no_cache(state.code_hash)
                    .map_err(|e| RpcErr::Internal(e.to_string()))?;
                Ok(code
                    .map(|c| Bytes::copy_from_slice(c.code()))
                    .unwrap_or_default())
            }
        }
    }

    fn historical_vm_db(&self, header: BlockHeader) -> Result<ForkBaseVmDb, RpcErr> {
        let state_view = self
            .storage
            .state_view_no_cache(header.state_root)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
            .ok_or_else(|| {
                RpcErr::PrunedHistoryUnavailable(format!(
                    "historical state root {:#x} at block {} is unavailable",
                    header.state_root, header.number
                ))
            })?;
        Ok(ForkBaseVmDb {
            state_view: Arc::new(state_view),
            storage: self.storage.clone(),
            chain_config: self.chain_config,
            ancestors: Arc::clone(&self.base.ancestors),
        })
    }

    fn account_state_at(
        &self,
        resolved: &ResolvedForkBlock,
        address: Address,
    ) -> Result<Option<AccountState>, RpcErr> {
        match resolved {
            ResolvedForkBlock::Fork {
                overlay,
                storage_roots,
                cutoff_block_number,
                ..
            } => {
                let db = ForkVmDatabase::new(
                    self.base.vm_db.clone(),
                    Arc::clone(overlay),
                    Arc::clone(storage_roots),
                    Arc::clone(&self.branch.synthetic_blocks),
                    *cutoff_block_number,
                );
                db.get_account_state(address)
                    .map_err(|e| RpcErr::Internal(e.to_string()))
            }
            ResolvedForkBlock::HistoricalCanonical { header, .. } => {
                let db = self.historical_vm_db(header.clone())?;
                db.get_account_state(address)
                    .map_err(|e| RpcErr::Internal(e.to_string()))
            }
        }
    }

    /// `eth_call`
    pub fn call(
        &self,
        mut transaction: GenericTransaction,
        block: &BlockIdentifierOrHash,
        state_overrides: Option<StateOverrideSet>,
        block_overrides: Option<BlockOverrideSet>,
    ) -> Result<Bytes, RpcErr> {
        let Some(resolved) = self.resolve_block(block)? else {
            return Err(block.not_found());
        };
        match resolved {
            ResolvedForkBlock::Fork {
                header,
                overlay,
                storage_roots,
                cutoff_block_number,
            } => {
                let effective_header = match block_overrides.as_ref().filter(|b| !b.is_empty()) {
                    Some(bo) => Some(bo.apply_to(header.clone(), &self.chain_config)?),
                    None => None,
                };
                let env_header = effective_header.as_ref().unwrap_or(&header);
                let overrides = convert_state_overrides(
                    state_overrides,
                    &self.blockchain,
                    &self.chain_config,
                    env_header,
                )?;
                transaction.gas = Some(simulation_gas_limit(
                    transaction.gas,
                    env_header,
                    self.chain_config.fork(env_header.timestamp),
                    self.config.rpc_gas_cap,
                ));
                let db = ForkVmDatabase::new(
                    self.base.vm_db.clone(),
                    overlay,
                    storage_roots,
                    Arc::clone(&self.branch.synthetic_blocks),
                    cutoff_block_number,
                );
                let res = simulate_tx_with_db(
                    &transaction,
                    &header,
                    effective_header.as_ref(),
                    db,
                    &self.blockchain,
                    overrides.as_ref(),
                    ExecutionGasCap::Lifted,
                )?;
                Ok(res.output())
            }
            ResolvedForkBlock::HistoricalCanonical { header, .. } => {
                let effective_header = match block_overrides.as_ref().filter(|b| !b.is_empty()) {
                    Some(bo) => Some(bo.apply_to(header.clone(), &self.chain_config)?),
                    None => None,
                };
                let env_header = effective_header.as_ref().unwrap_or(&header);
                let overrides = convert_state_overrides(
                    state_overrides,
                    &self.blockchain,
                    &self.chain_config,
                    env_header,
                )?;
                transaction.gas = Some(simulation_gas_limit(
                    transaction.gas,
                    env_header,
                    self.chain_config.fork(env_header.timestamp),
                    self.config.rpc_gas_cap,
                ));
                let db = self.historical_vm_db(header.clone())?;
                let res = simulate_tx_with_db(
                    &transaction,
                    &header,
                    effective_header.as_ref(),
                    db,
                    &self.blockchain,
                    overrides.as_ref(),
                    ExecutionGasCap::Lifted,
                )?;
                Ok(res.output())
            }
        }
    }

    /// `eth_estimateGas`
    pub fn estimate_gas(
        &self,
        transaction: GenericTransaction,
        block: &BlockIdentifierOrHash,
        state_overrides: Option<StateOverrideSet>,
        block_overrides: Option<BlockOverrideSet>,
    ) -> Result<u64, RpcErr> {
        let Some(resolved) = self.resolve_block(block)? else {
            return Err(block.not_found());
        };
        match resolved {
            ResolvedForkBlock::Fork {
                header,
                overlay,
                storage_roots,
                cutoff_block_number,
            } => {
                let effective_header = match block_overrides.as_ref().filter(|b| !b.is_empty()) {
                    Some(bo) => Some(bo.apply_to(header.clone(), &self.chain_config)?),
                    None => None,
                };
                let env_header = effective_header.as_ref().unwrap_or(&header);
                let overrides = convert_state_overrides(
                    state_overrides,
                    &self.blockchain,
                    &self.chain_config,
                    env_header,
                )?;
                let db = ForkVmDatabase::new(
                    self.base.vm_db.clone(),
                    overlay,
                    storage_roots,
                    Arc::clone(&self.branch.synthetic_blocks),
                    cutoff_block_number,
                );
                self.estimate_gas_against_db(
                    &transaction,
                    &header,
                    effective_header.as_ref(),
                    db,
                    overrides.as_ref(),
                )
            }
            ResolvedForkBlock::HistoricalCanonical { header, .. } => {
                let effective_header = match block_overrides.as_ref().filter(|b| !b.is_empty()) {
                    Some(bo) => Some(bo.apply_to(header.clone(), &self.chain_config)?),
                    None => None,
                };
                let env_header = effective_header.as_ref().unwrap_or(&header);
                let overrides = convert_state_overrides(
                    state_overrides,
                    &self.blockchain,
                    &self.chain_config,
                    env_header,
                )?;
                let db = self.historical_vm_db(header.clone())?;
                self.estimate_gas_against_db(
                    &transaction,
                    &header,
                    effective_header.as_ref(),
                    db,
                    overrides.as_ref(),
                )
            }
        }
    }

    fn estimate_gas_against_db<D: VmDatabase + Clone + 'static>(
        &self,
        transaction: &GenericTransaction,
        real_header: &BlockHeader,
        effective_header: Option<&BlockHeader>,
        db: D,
        state_overrides: Option<&Arc<BTreeMap<Address, ethrex_blockchain::vm::StateOverride>>>,
    ) -> Result<u64, RpcErr> {
        let env_header = effective_header.unwrap_or(real_header);
        let fork = self.chain_config.fork(env_header.timestamp);
        let has_overrides = state_overrides.is_some() || effective_header.is_some();

        let simulate = |tx: &GenericTransaction| {
            simulate_tx_with_db(
                tx,
                real_header,
                effective_header,
                db.clone(),
                &self.blockchain,
                state_overrides,
                ExecutionGasCap::Enforced,
            )
        };

        let mut tx = transaction.clone();
        if tx.nonce.is_none() {
            tx.nonce = db
                .get_account_state(tx.from)
                .map_err(|e| RpcErr::Internal(e.to_string()))?
                .map(|s| s.nonce);
        }

        let allowance = get_max_allowed_gas_limit(env_header.gas_limit, fork);
        let mut highest_gas_limit = cap_simulation_gas(
            tx.gas.map_or(allowance, |g| g.min(allowance)),
            self.config.rpc_gas_cap,
        );
        let fee_cap = tx.max_fee_per_gas.map(U256::from).unwrap_or(tx.gas_price);
        highest_gas_limit = recap_with_balance(
            highest_gas_limit,
            &tx,
            fee_cap,
            || {
                db.get_account_state(tx.from)
                    .map_err(|e| RpcErr::Internal(e.to_string()))
                    .map(|s| s.map(|a| a.balance).unwrap_or_default())
            },
            state_overrides,
        )?;

        if !has_overrides
            && TRANSACTION_GAS <= highest_gas_limit
            && let TxKind::Call(address) = tx.to
            && tx.input.is_empty()
            && db
                .get_account_state(address)
                .map_err(|e| RpcErr::Internal(e.to_string()))?
                .is_none_or(|state| state.code_hash == *EMPTY_KECCAK_HASH)
        {
            let requested = tx.gas.replace(TRANSACTION_GAS);
            if let Ok(ExecutionResult::Success { .. }) = simulate(&tx) {
                return Ok(TRANSACTION_GAS);
            }
            tx.gas = requested;
        }

        tx.gas = Some(highest_gas_limit);
        let result = simulate(&tx)?;
        let gas_used = result.gas_used();
        let gas_refunded = result.gas_refunded();

        tx.gas = Some(gas_used);
        if let Ok(ExecutionResult::Success { .. }) = simulate(&tx) {
            return Ok(gas_used);
        }

        let optimistic_limit = gas_used
            .saturating_add(gas_refunded)
            .saturating_add(CALL_STIPEND)
            .saturating_mul(64)
            / 63;
        let mut lowest_gas_limit = gas_used.saturating_sub(1);
        let mut middle_gas_limit = lowest_gas_limit
            .saturating_add(optimistic_limit.saturating_sub(lowest_gas_limit) / 2)
            .min(highest_gas_limit);

        while lowest_gas_limit + 1 < highest_gas_limit {
            if (highest_gas_limit - lowest_gas_limit) as f64 / (highest_gas_limit as f64)
                < ESTIMATE_ERROR_RATIO
            {
                break;
            }
            if middle_gas_limit > lowest_gas_limit.saturating_mul(2) {
                middle_gas_limit = lowest_gas_limit.saturating_mul(2);
            }
            tx.gas = Some(middle_gas_limit);
            if let Ok(ExecutionResult::Success { .. }) = simulate(&tx) {
                highest_gas_limit = middle_gas_limit;
            } else {
                lowest_gas_limit = middle_gas_limit;
            }
            middle_gas_limit = lowest_gas_limit
                .saturating_add(highest_gas_limit.saturating_sub(lowest_gas_limit) / 2);
        }
        Ok(highest_gas_limit)
    }

    /// Locate `tx_hash` strictly along the pinned ancestor chain anchored at `self.base.hash`
    /// (never filtering by the mutable live canonical head, so concurrent canonical reorgs
    /// removing or reincluding the transaction on a competing chain never hide or divert it).
    fn find_pinned_tx_location(
        &self,
        tx_hash: H256,
    ) -> Result<Option<(BlockNumber, BlockHash, usize)>, RpcErr> {
        let locations = self
            .storage
            .get_transaction_locations_all_sync(tx_hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?;
        for (block_num, block_hash, tx_idx_u64) in locations {
            if self
                .base
                .ancestors
                .is_pinned_ancestor(&self.storage, block_num, block_hash)?
            {
                let Ok(tx_idx) = usize::try_from(tx_idx_u64) else {
                    continue;
                };
                return Ok(Some((block_num, block_hash, tx_idx)));
            }
        }
        Ok(None)
    }

    /// `eth_getTransactionReceipt`
    pub fn get_transaction_receipt(&self, tx_hash: H256) -> Result<Option<RpcReceipt>, RpcErr> {
        if let Some(&(block_num, tx_idx)) = self.branch.synthetic_tx_index.get(&tx_hash) {
            let Some(sb) = self.branch.synthetic_blocks.get(&block_num) else {
                return Ok(None);
            };
            return Ok(Some(build_synthetic_receipt(
                sb,
                tx_idx,
                &self.chain_config,
            )?));
        }

        let Some((_block_num, block_hash, tx_idx)) = self.find_pinned_tx_location(tx_hash)? else {
            return Ok(None);
        };
        let Some(header) = self
            .storage
            .get_block_header_by_hash_no_cache(block_hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Ok(None);
        };
        let Some(body) = self
            .storage
            .get_block_body_by_hash_sync(block_hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Ok(None);
        };
        let receipts = self
            .storage
            .get_receipts_for_block_sync(&block_hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?;
        let (Some(tx), Some(receipt)) = (body.transactions.get(tx_idx), receipts.get(tx_idx))
        else {
            return Ok(None);
        };
        let prev_cum = if tx_idx == 0 {
            0
        } else {
            receipts
                .get(tx_idx - 1)
                .map(|r| r.cumulative_gas_used)
                .unwrap_or(0)
        };
        let init_log_index: u64 = receipts[..tx_idx].iter().map(|r| r.logs.len() as u64).sum();
        let gas_used = receipt.cumulative_gas_used.saturating_sub(prev_cum);
        let blob_gas_price = blob_gas_price_for_header(&header, &self.chain_config);
        let tx_info = RpcReceiptTxInfo::from_transaction(
            tx.clone(),
            tx_idx as u64,
            gas_used,
            blob_gas_price,
            header.base_fee_per_gas,
        )?;
        let block_info = RpcReceiptBlockInfo {
            block_hash,
            block_number: header.number,
        };
        Ok(Some(RpcReceipt::new(
            receipt.clone(),
            tx_info,
            block_info,
            init_log_index,
            header.timestamp,
        )))
    }

    /// `eth_getTransactionByHash`
    pub fn get_transaction_by_hash(&self, tx_hash: H256) -> Result<Option<RpcTransaction>, RpcErr> {
        if let Some(&(block_num, tx_idx)) = self.branch.synthetic_tx_index.get(&tx_hash) {
            let Some(sb) = self.branch.synthetic_blocks.get(&block_num) else {
                return Ok(None);
            };
            let (Some(tx), Some(&sender)) = (
                sb.block.body.transactions.get(tx_idx),
                sb.senders.get(tx_idx),
            ) else {
                return Ok(None);
            };
            return Ok(Some(RpcTransaction::build_with_sender_and_hash(
                tx.clone(),
                Some(sb.block.header.number),
                Some(sb.block_hash),
                Some(tx_idx),
                sender,
                tx_hash,
            )));
        }

        let Some((block_num, block_hash, tx_idx)) = self.find_pinned_tx_location(tx_hash)? else {
            return Ok(None);
        };
        let Some(body) = self
            .storage
            .get_block_body_by_hash_sync(block_hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Ok(None);
        };
        let Some(tx) = body.transactions.get(tx_idx) else {
            return Ok(None);
        };
        Ok(Some(RpcTransaction::build(
            tx.clone(),
            Some(block_num),
            Some(block_hash),
            Some(tx_idx),
        )?))
    }

    /// `eth_getBlockByNumber`
    pub fn get_block_by_number(
        &self,
        id: &BlockIdentifier,
        hydrated: bool,
    ) -> Result<Option<RpcBlock>, RpcErr> {
        let Some(resolved) = self.resolve_block_identifier(id)? else {
            return Ok(None);
        };
        match resolved {
            ResolvedForkBlock::Fork { header, .. } => {
                self.build_rpc_block_by_number(header.number, hydrated)
            }
            ResolvedForkBlock::HistoricalCanonical { header, hash } => {
                let Some(body) = self
                    .storage
                    .get_block_body_by_hash_sync(hash)
                    .map_err(|e| RpcErr::Internal(e.to_string()))?
                else {
                    return Err(RpcErr::PrunedHistoryUnavailable(format!(
                        "block body for pinned ancestor {hash:#x} (block {}) is unavailable",
                        header.number
                    )));
                };
                Ok(Some(RpcBlock::build(header, body, hash, hydrated)?))
            }
        }
    }

    /// `eth_getBlockByHash`
    pub fn get_block_by_hash(
        &self,
        hash: BlockHash,
        hydrated: bool,
    ) -> Result<Option<RpcBlock>, RpcErr> {
        if let Some(&num) = self.branch.synthetic_by_hash.get(&hash) {
            return self.build_rpc_block_by_number(num, hydrated);
        }
        if hash == self.base.hash {
            return self.build_rpc_block_by_number(self.base.header.number, hydrated);
        }
        let Some(header) = self
            .storage
            .get_block_header_by_hash_no_cache(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Ok(None);
        };
        if !self
            .base
            .ancestors
            .is_pinned_ancestor(&self.storage, header.number, hash)?
        {
            return Ok(None);
        }
        let Some(body) = self
            .storage
            .get_block_body_by_hash_sync(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "block body for pinned ancestor {hash:#x} (block {}) is unavailable",
                header.number
            )));
        };
        Ok(Some(RpcBlock::build(header, body, hash, hydrated)?))
    }

    fn build_rpc_block_by_number(
        &self,
        number: BlockNumber,
        hydrated: bool,
    ) -> Result<Option<RpcBlock>, RpcErr> {
        if number > self.branch.head_header.number {
            return Ok(None);
        }
        if number > self.base.header.number {
            let Some(sb) = self.branch.synthetic_blocks.get(&number) else {
                return Ok(None);
            };
            return Ok(Some(build_synthetic_rpc_block(sb, hydrated)));
        }
        if number == self.base.header.number {
            let Some(body) = self
                .storage
                .get_block_body_by_hash_sync(self.base.hash)
                .map_err(|e| RpcErr::Internal(e.to_string()))?
            else {
                return Ok(None);
            };
            return Ok(Some(RpcBlock::build(
                self.base.header.clone(),
                body,
                self.base.hash,
                hydrated,
            )?));
        }
        let Some(hash) = self.base.ancestors.resolve_hash(&self.storage, number)? else {
            return Ok(None);
        };
        let Some(header) = self
            .storage
            .get_block_header_by_hash_no_cache(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Ok(None);
        };
        let Some(body) = self
            .storage
            .get_block_body_by_hash_sync(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "block body for pinned ancestor {hash:#x} (block {number}) is unavailable"
            )));
        };
        Ok(Some(RpcBlock::build(header, body, hash, hydrated)?))
    }

    /// `eth_getBlockReceipts`
    pub fn get_block_receipts(
        &self,
        block: &BlockIdentifierOrHash,
    ) -> Result<Option<Vec<RpcReceipt>>, RpcErr> {
        let Some(resolved) = self.resolve_block(block)? else {
            return Ok(None);
        };
        let (header, hash) = match resolved {
            ResolvedForkBlock::Fork { header, .. } if header.number > self.base.header.number => {
                let Some(sb) = self.branch.synthetic_blocks.get(&header.number) else {
                    return Ok(None);
                };
                let mut out = Vec::with_capacity(sb.receipts.len());
                for i in 0..sb.receipts.len() {
                    out.push(build_synthetic_receipt(sb, i, &self.chain_config)?);
                }
                return Ok(Some(out));
            }
            ResolvedForkBlock::Fork { header, .. } => (header, self.base.hash),
            ResolvedForkBlock::HistoricalCanonical { header, hash } => (header, hash),
        };
        let Some(body) = self
            .storage
            .get_block_body_by_hash_sync(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "block body for pinned ancestor {hash:#x} (block {}) is unavailable",
                header.number
            )));
        };
        let receipts = self
            .storage
            .get_receipts_for_block_sync(&hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?;
        if receipts.len() != body.transactions.len() {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "receipts for pinned ancestor {hash:#x} (block {}) are unavailable",
                header.number
            )));
        }
        let blob_gas_price = blob_gas_price_for_header(&header, &self.chain_config);
        let block_info = RpcReceiptBlockInfo {
            block_hash: hash,
            block_number: header.number,
        };
        let mut out = Vec::with_capacity(receipts.len());
        let mut init_log_index = 0u64;
        let mut prev_cum = 0u64;
        for (idx, (tx, receipt)) in body.transactions.iter().zip(receipts).enumerate() {
            let gas_used = receipt.cumulative_gas_used.saturating_sub(prev_cum);
            prev_cum = receipt.cumulative_gas_used;
            let num_logs = receipt.logs.len() as u64;
            let tx_info = RpcReceiptTxInfo::from_transaction(
                tx.clone(),
                idx as u64,
                gas_used,
                blob_gas_price,
                header.base_fee_per_gas,
            )?;
            out.push(RpcReceipt::new(
                receipt,
                tx_info,
                block_info.clone(),
                init_log_index,
                header.timestamp,
            ));
            init_log_index += num_logs;
        }
        Ok(Some(out))
    }

    /// `eth_getLogs`
    pub fn get_logs(&self, filter: &LogsFilter) -> Result<Vec<RpcLog>, RpcErr> {
        let max_logs = self.config.log_query_limits.max_logs_per_response();
        let mut matched = Vec::new();

        if let Some(block_hash) = filter.block_hash {
            self.config.log_query_limits.check_filter(filter)?;
            let address_filter = filter.address_set();
            let work = LogQueryWork::new(1, &address_filter, &filter.topics);
            let _permit = self.config.log_query_limits.reserve(&work)?;
            let Some(resolved) = self.resolve_block_hash(block_hash)? else {
                return Err(RpcErr::ResourceNotFound(format!(
                    "block {block_hash:#x} not found"
                )));
            };
            // Single-block queries are exempt from the multi-block log cap, matching ethrex RPC.
            match resolved {
                ResolvedForkBlock::Fork { header, .. }
                    if header.number > self.base.header.number =>
                {
                    self.collect_synthetic_logs(header.number, filter, None, &mut matched)?;
                }
                ResolvedForkBlock::Fork { header, .. } => {
                    self.collect_historical_logs(
                        &header,
                        self.base.hash,
                        filter,
                        None,
                        &mut matched,
                    )?;
                }
                ResolvedForkBlock::HistoricalCanonical { header, hash } => {
                    self.collect_historical_logs(&header, hash, filter, None, &mut matched)?;
                }
            }
            return Ok(matched);
        }

        let head_number = self.branch.head_header.number;
        let from = self.resolve_log_bound_unclamped(&filter.from_block);
        let to = self.resolve_log_bound_unclamped(&filter.to_block);
        if from > to {
            return Err(RpcErr::InvalidParams(format!(
                "invalid block range params: fromBlock ({from}) > toBlock ({to})"
            )));
        }
        // A wholly future range (`from > head`) contains no mined blocks yet; never clamp `from`
        // down to the current head (which would falsely return current-head logs).
        if from > head_number {
            return Ok(Vec::new());
        }
        let effective_to = to.min(head_number);
        self.config
            .log_query_limits
            .check_block_range(from, effective_to)?;
        let address_filter = filter.address_set();
        let work = LogQueryWork::new(
            effective_to.saturating_sub(from).saturating_add(1),
            &address_filter,
            &filter.topics,
        );
        self.config.log_query_limits.check_work(&work)?;
        let _permit = self.config.log_query_limits.reserve(&work)?;

        let effective_max_logs = if from == effective_to { None } else { max_logs };
        for block_num in from..=effective_to {
            self.collect_logs_for_block(block_num, filter, effective_max_logs, &mut matched)?;
        }
        Ok(matched)
    }

    fn resolve_log_bound_unclamped(&self, id: &BlockIdentifier) -> BlockNumber {
        match id {
            BlockIdentifier::Tag(
                BlockTag::Latest | BlockTag::Pending | BlockTag::Safe | BlockTag::Finalized,
            ) => self.branch.head_header.number,
            BlockIdentifier::Tag(BlockTag::Earliest) => 0,
            BlockIdentifier::Number(n) => *n,
        }
    }

    fn collect_logs_for_block(
        &self,
        block_num: BlockNumber,
        filter: &LogsFilter,
        max_logs: Option<usize>,
        out: &mut Vec<RpcLog>,
    ) -> Result<(), RpcErr> {
        if block_num > self.branch.head_header.number {
            return Ok(());
        }
        if block_num > self.base.header.number {
            return self.collect_synthetic_logs(block_num, filter, max_logs, out);
        }

        // Canonical ancestor block <= fork base (resolved strictly via pinned ancestry).
        let hash = if block_num == self.base.header.number {
            self.base.hash
        } else {
            let Some(hash) = self.base.ancestors.resolve_hash(&self.storage, block_num)? else {
                return Err(RpcErr::PrunedHistoryUnavailable(format!(
                    "pinned ancestor header for block {block_num} is unavailable"
                )));
            };
            hash
        };
        let Some(header) = self
            .storage
            .get_block_header_by_hash_no_cache(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "pinned ancestor header {hash:#x} (block {block_num}) is unavailable"
            )));
        };
        self.collect_historical_logs(&header, hash, filter, max_logs, out)
    }

    fn collect_synthetic_logs(
        &self,
        block_num: BlockNumber,
        filter: &LogsFilter,
        max_logs: Option<usize>,
        out: &mut Vec<RpcLog>,
    ) -> Result<(), RpcErr> {
        let Some(sb) = self.branch.synthetic_blocks.get(&block_num) else {
            return Ok(());
        };
        let block_info = RpcReceiptBlockInfo {
            block_hash: sb.block_hash,
            block_number: sb.block.header.number,
        };
        let mut log_index = 0u64;
        for (tx_idx, receipt) in sb.receipts.iter().enumerate() {
            let tx_hash = sb.tx_hashes.get(tx_idx).copied().unwrap_or_default();
            for log in &receipt.logs {
                if log_matches_filter(log, filter) {
                    if let Some(limit) = max_logs
                        && out.len() >= limit
                    {
                        return Err(RpcErr::LimitExceeded(format!(
                            "query returned more than {limit} results"
                        )));
                    }
                    out.push(RpcLog {
                        log: log.clone().into(),
                        log_index,
                        removed: false,
                        transaction_hash: tx_hash,
                        transaction_index: tx_idx as u64,
                        block_hash: block_info.block_hash,
                        block_number: block_info.block_number,
                        block_timestamp: sb.block.header.timestamp,
                    });
                }
                log_index += 1;
            }
        }
        Ok(())
    }

    fn collect_historical_logs(
        &self,
        header: &BlockHeader,
        hash: BlockHash,
        filter: &LogsFilter,
        max_logs: Option<usize>,
        out: &mut Vec<RpcLog>,
    ) -> Result<(), RpcErr> {
        let Some(body) = self
            .storage
            .get_block_body_by_hash_sync(hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?
        else {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "block body for pinned ancestor {hash:#x} (block {}) is unavailable",
                header.number
            )));
        };
        let receipts = self
            .storage
            .get_receipts_for_block_sync(&hash)
            .map_err(|e| RpcErr::Internal(e.to_string()))?;
        if receipts.len() != body.transactions.len() {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "receipts for pinned ancestor {hash:#x} (block {}) are unavailable",
                header.number
            )));
        }
        let mut log_index = 0u64;
        for (tx_idx, (tx, receipt)) in body.transactions.iter().zip(receipts.iter()).enumerate() {
            let tx_hash = tx.hash(&NativeCrypto);
            for log in &receipt.logs {
                if log_matches_filter(log, filter) {
                    if let Some(limit) = max_logs
                        && out.len() >= limit
                    {
                        return Err(RpcErr::LimitExceeded(format!(
                            "query returned more than {limit} results"
                        )));
                    }
                    out.push(RpcLog {
                        log: log.clone().into(),
                        log_index,
                        removed: false,
                        transaction_hash: tx_hash,
                        transaction_index: tx_idx as u64,
                        block_hash: hash,
                        block_number: header.number,
                        block_timestamp: header.timestamp,
                    });
                }
                log_index += 1;
            }
        }
        Ok(())
    }
}

fn log_matches_filter(log: &Log, filter: &LogsFilter) -> bool {
    if let Some(addr_filter) = &filter.address_filters
        && !addr_filter.as_ref().is_empty()
        && !addr_filter.as_ref().contains(&log.address)
    {
        return false;
    }
    matches_topics(&log.topics, &filter.topics)
}

fn blob_gas_price_for_header(header: &BlockHeader, chain_config: &ChainConfig) -> u64 {
    let Some(excess) = header.excess_blob_gas else {
        return 0;
    };
    let Some(schedule) = chain_config.get_fork_blob_schedule(header.timestamp) else {
        return 0;
    };
    ethrex_common::types::fake_exponential(
        U256::one(),
        U256::from(excess),
        schedule.base_fee_update_fraction,
    )
    .ok()
    .map(|v| u64::try_from(v).unwrap_or(u64::MAX))
    .unwrap_or(0)
}

/// Builds a synthetic [`Transaction`] for an impersonated `eth_sendTransaction` call.
///
/// Embeds a deterministic sender-derived `signature_r` so two distinct impersonated senders
/// submitting identical `(nonce, to, value, data)` payloads always receive distinct transaction
/// hashes. Actual execution and RPC hydration always carry the authoritative `sender` out-of-band.
fn build_impersonated_transaction(
    call: &GenericTransaction,
    sender: Address,
    nonce: u64,
    gas_limit: u64,
    chain_id: u64,
) -> Result<Transaction, RpcErr> {
    let mut r_bytes = [0u8; 32];
    r_bytes[0] = 0x01; // non-zero domain tag for synthetic impersonated signatures
    r_bytes[12..32].copy_from_slice(sender.as_bytes());
    let sig_r = U256::from_big_endian(&r_bytes);
    let sig_s = U256::one();

    let access_list: Vec<(Address, Vec<H256>)> = call
        .access_list
        .iter()
        .map(|entry| (entry.address, entry.storage_keys.clone()))
        .collect();

    let require_to = |what: &str| match call.to {
        TxKind::Call(to) => Ok(to),
        TxKind::Create => Err(RpcErr::InvalidParams(format!(
            "{what} transactions cannot create contracts"
        ))),
    };

    let tx = if let Some(authorization_list) = &call.authorization_list {
        Transaction::EIP7702Transaction(EIP7702Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: call.max_priority_fee_per_gas.unwrap_or_default(),
            max_fee_per_gas: call.max_fee_per_gas.unwrap_or_default(),
            gas_limit,
            to: require_to("EIP-7702")?,
            value: call.value,
            data: call.input.clone(),
            access_list,
            authorization_list: authorization_list
                .iter()
                .map(|auth| Into::<AuthorizationTuple>::into(auth.clone()))
                .collect(),
            signature_y_parity: U256::zero(),
            signature_r: sig_r,
            signature_s: sig_s,
            ..Default::default()
        })
    } else if !call.blob_versioned_hashes.is_empty() || call.max_fee_per_blob_gas.is_some() {
        Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: call.max_priority_fee_per_gas.unwrap_or_default(),
            max_fee_per_gas: call.max_fee_per_gas.unwrap_or_default(),
            gas: gas_limit,
            to: require_to("blob")?,
            value: call.value,
            data: call.input.clone(),
            access_list,
            max_fee_per_blob_gas: call.max_fee_per_blob_gas.unwrap_or_default(),
            blob_versioned_hashes: call.blob_versioned_hashes.clone(),
            signature_y_parity: U256::zero(),
            signature_r: sig_r,
            signature_s: sig_s,
            ..Default::default()
        })
    } else if !call.gas_price.is_zero() {
        if call.access_list.is_empty() {
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce,
                gas_price: call.gas_price,
                gas: gas_limit,
                to: call.to.clone(),
                value: call.value,
                data: call.input.clone(),
                v: U256::from(27),
                r: sig_r,
                s: sig_s,
                ..Default::default()
            })
        } else {
            Transaction::EIP2930Transaction(EIP2930Transaction {
                chain_id,
                nonce,
                gas_price: call.gas_price,
                gas_limit,
                to: call.to.clone(),
                value: call.value,
                data: call.input.clone(),
                access_list,
                signature_y_parity: U256::zero(),
                signature_r: sig_r,
                signature_s: sig_s,
                ..Default::default()
            })
        }
    } else {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: call.max_priority_fee_per_gas.unwrap_or_default(),
            max_fee_per_gas: call.max_fee_per_gas.unwrap_or_default(),
            gas_limit,
            to: call.to.clone(),
            value: call.value,
            data: call.input.clone(),
            access_list,
            signature_y_parity: U256::zero(),
            signature_r: sig_r,
            signature_s: sig_s,
            ..Default::default()
        })
    };

    Ok(tx)
}

fn build_synthetic_rpc_block(sb: &SyntheticBlock, hydrated: bool) -> RpcBlock {
    let size = sb.block.length() as u64;
    let withdrawals = sb.block.body.withdrawals.clone().unwrap_or_default();
    let body = if hydrated {
        let transactions = sb
            .block
            .body
            .transactions
            .iter()
            .zip(sb.senders.iter())
            .zip(sb.tx_hashes.iter())
            .enumerate()
            .map(|(i, ((tx, &sender), &tx_hash))| {
                RpcTransaction::build_with_sender_and_hash(
                    tx.clone(),
                    Some(sb.block.header.number),
                    Some(sb.block_hash),
                    Some(i),
                    sender,
                    tx_hash,
                )
            })
            .collect();
        BlockBodyWrapper::Full(FullBlockBody {
            transactions,
            uncles: Vec::new(),
            withdrawals,
        })
    } else {
        BlockBodyWrapper::OnlyHashes(OnlyHashesBlockBody {
            transactions: sb.tx_hashes.clone(),
            uncles: Vec::new(),
            withdrawals,
        })
    };
    RpcBlock {
        hash: sb.block_hash,
        size,
        header: sb.block.header.clone(),
        body,
    }
}

fn build_synthetic_receipt(
    sb: &SyntheticBlock,
    tx_idx: usize,
    chain_config: &ChainConfig,
) -> Result<RpcReceipt, RpcErr> {
    let (Some(tx), Some(receipt), Some(&sender), Some(&tx_hash)) = (
        sb.block.body.transactions.get(tx_idx),
        sb.receipts.get(tx_idx),
        sb.senders.get(tx_idx),
        sb.tx_hashes.get(tx_idx),
    ) else {
        return Err(RpcErr::Internal(format!(
            "missing synthetic receipt index {tx_idx} in block {}",
            sb.block.header.number
        )));
    };
    let prev_cum = if tx_idx == 0 {
        0
    } else {
        sb.receipts
            .get(tx_idx - 1)
            .map(|r| r.cumulative_gas_used)
            .unwrap_or(0)
    };
    let gas_used = receipt.cumulative_gas_used.saturating_sub(prev_cum);
    let init_log_index: u64 = sb.receipts[..tx_idx]
        .iter()
        .map(|r| r.logs.len() as u64)
        .sum();
    let (to, contract_address) = match tx.to() {
        TxKind::Call(addr) => (Some(addr), None),
        TxKind::Create => (None, Some(calculate_create_address(sender, tx.nonce()))),
    };
    let effective_gas_price = u64::try_from(
        tx.effective_gas_price(sb.block.header.base_fee_per_gas)
            .unwrap_or_else(|| tx.gas_price()),
    )
    .unwrap_or(u64::MAX);
    let (blob_gas_used, blob_gas_price) = if !tx.blob_versioned_hashes().is_empty() {
        let used =
            (tx.blob_versioned_hashes().len() as u64).saturating_mul(u64::from(GAS_PER_BLOB));
        let price = blob_gas_price_for_header(&sb.block.header, chain_config);
        (Some(used), Some(price))
    } else {
        (None, None)
    };
    let tx_info = RpcReceiptTxInfo {
        transaction_hash: tx_hash,
        transaction_index: tx_idx as u64,
        from: sender,
        to,
        contract_address,
        gas_used,
        effective_gas_price,
        blob_gas_price,
        blob_gas_used,
    };
    let block_info = RpcReceiptBlockInfo {
        block_hash: sb.block_hash,
        block_number: sb.block.header.number,
    };
    Ok(RpcReceipt::new(
        receipt.clone(),
        tx_info,
        block_info,
        init_log_index,
        sb.block.header.timestamp,
    ))
}
