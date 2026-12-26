#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Core reverse state-diff data types, tip state reader abstraction, and canonical diff builder.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{AccountState, AccountUpdate, Code, compute_storage_root},
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_storage::Store;
use serde::{Deserialize, Serialize};

use crate::error::ArchiveLiteError;

/// Compression codec stored in segment headers and record frames.
///
/// The explicit 1-byte codec tag in every segment/record header allows adding future dictionary
/// codecs (e.g., zstd dictionary) cleanly without breaking existing segments on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum CompressionCodec {
    /// Uncompressed binary encoding.
    Raw = 0,
    /// Deflate compression (`flate2` / `miniz_oxide`, high ratio, zero C/unsafe dependencies).
    #[default]
    Deflate = 1,
    /// Snappy block compression (`snap`, ultra-fast decompression).
    Snappy = 2,
}

impl CompressionCodec {
    pub fn from_byte(b: u8) -> Result<Self, ArchiveLiteError> {
        match b {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Deflate),
            2 => Ok(Self::Snappy),
            other => Err(ArchiveLiteError::Corruption(format!(
                "unknown compression codec tag {other}"
            ))),
        }
    }
}

/// Configuration for [`crate::ArchiveLiteStore`].
#[derive(Clone, Debug)]
pub struct ArchiveLiteConfig {
    /// Compression codec for newly appended block diff records and bytecodes.
    pub codec: CompressionCodec,
    /// Maximum number of canonical blocks written to each immutable `diff-XXXXXXXX.alst` segment
    /// (and its paired `idx-XXXXXXXX.alix` sharded change index) before rotating to a new segment.
    pub blocks_per_segment: u64,
    /// Maximum number of decompressed [`ReverseBlockDiff`] records kept in the in-memory LRU cache.
    pub diff_cache_capacity: usize,
    /// If `true`, call `sync_all()` on segment files, sharded indexes, and `manifest.almn` on every
    /// append/rollback. Set `true` for crash-safe production durability.
    pub fsync_on_write: bool,
}

impl Default for ArchiveLiteConfig {
    fn default() -> Self {
        Self {
            codec: CompressionCodec::Deflate,
            blocks_per_segment: 1_024,
            diff_cache_capacity: 512,
            fsync_on_write: true,
        }
    }
}

/// Account state *immediately before* a canonical block executed, preserving exact historical
/// `storage_root` (required by `LEVM` for account existence and `CREATE`/`CREATE2` collision rules).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum PrevAccountState {
    /// Account did not exist (or was EIP-161 empty/absent) before the block executed.
    Absent,
    /// Account existed with the exact pre-block `(nonce, balance, storage_root, code_hash)`.
    Present(AccountState),
}

impl PrevAccountState {
    pub fn to_account_state(self) -> Option<AccountState> {
        match self {
            Self::Absent => None,
            Self::Present(state) => Some(state),
        }
    }
}

/// Minimal canonical reverse (pre-state) diff for one executed Ethereum block.
///
/// Storing the *pre-block* value of every account and storage slot mutated in block `B` lets a
/// historical query at any block `H < tip` recover exact state in **O(log changes)** by finding
/// the earliest block `B > H` that mutated the key, or falling back directly to the live tip
/// state if untouched since `H`.
#[derive(Clone, Debug, PartialEq)]
pub struct ReverseBlockDiff {
    pub block_number: u64,
    pub block_hash: H256,
    pub parent_hash: H256,
    /// Pre-block states of mutated accounts (including accounts whose `storage_root` changed),
    /// strictly sorted and deduplicated by [`Address`].
    pub account_diffs: Vec<(Address, PrevAccountState)>,
    /// Pre-block values of mutated or wiped (`SELFDESTRUCT` / `removed_storage`) storage slots
    /// keyed by raw 32-byte slot key, strictly sorted and deduplicated by `(Address, H256)`.
    pub storage_diffs: Vec<(Address, H256, U256)>,
    /// Immutable contract bytecodes (`keccak256(code) == code_hash`) referenced by pre-block
    /// or newly deployed accounts so historical execution never loses pruned bytecode.
    pub codes: Vec<(H256, Bytes)>,
}

impl ReverseBlockDiff {
    /// Validate canonical invariants (valid block range, strictly sorted & unique keys, every
    /// storage mutation paired with its account pre-state, valid code hashes).
    pub fn validate(&self) -> Result<(), ArchiveLiteError> {
        if self.block_number == u64::MAX {
            return Err(ArchiveLiteError::InvalidInput(
                "block_number u64::MAX is not supported".into(),
            ));
        }
        for pair in self.account_diffs.windows(2) {
            if pair[0].0 >= pair[1].0 {
                return Err(ArchiveLiteError::InvalidInput(format!(
                    "block #{}: account_diffs not strictly sorted/unique around {:#x}",
                    self.block_number, pair[1].0
                )));
            }
        }
        for pair in self.storage_diffs.windows(2) {
            if (pair[0].0, pair[0].1) >= (pair[1].0, pair[1].1) {
                return Err(ArchiveLiteError::InvalidInput(format!(
                    "block #{}: storage_diffs not strictly sorted/unique around ({:#x}, {:#x})",
                    self.block_number, pair[1].0, pair[1].1
                )));
            }
        }
        for (addr, slot, prev_val) in &self.storage_diffs {
            let Ok(idx) = self.account_diffs.binary_search_by_key(addr, |(a, _)| *a) else {
                return Err(ArchiveLiteError::InvalidInput(format!(
                    "block #{}: storage_diffs mutates {addr:#x} without a corresponding account_diffs pre-state entry",
                    self.block_number
                )));
            };
            if !prev_val.is_zero() {
                match self.account_diffs[idx].1 {
                    PrevAccountState::Absent => {
                        return Err(ArchiveLiteError::InvalidInput(format!(
                            "block #{}: absent account {addr:#x} cannot have non-zero pre-block storage slot {slot:#x}",
                            self.block_number
                        )));
                    }
                    PrevAccountState::Present(st) if st.storage_root == *EMPTY_TRIE_HASH => {
                        return Err(ArchiveLiteError::InvalidInput(format!(
                            "block #{}: account {addr:#x} has EMPTY_TRIE_HASH storage_root but non-zero pre-block storage slot {slot:#x}",
                            self.block_number
                        )));
                    }
                    PrevAccountState::Present(_) => {}
                }
            }
        }
        for (expected_hash, code) in &self.codes {
            if *expected_hash == *EMPTY_KECCAK_HASH {
                if !code.is_empty() {
                    return Err(ArchiveLiteError::BytecodeIntegrity(format!(
                        "block #{}: non-empty bytecode attached for EMPTY_KECCAK_HASH",
                        self.block_number
                    )));
                }
                continue;
            }
            let actual = H256(keccak_hash(code));
            if actual != *expected_hash {
                return Err(ArchiveLiteError::BytecodeIntegrity(format!(
                    "block #{}: bytecode keccak256 mismatch: expected {expected_hash:#x}, got {actual:#x}",
                    self.block_number
                )));
            }
        }
        Ok(())
    }

    /// Sort and deduplicate accounts, storage slots, and codes into canonical order.
    /// Returns an error if duplicate entries exist for the same account or slot.
    pub fn canonicalize(mut self) -> Result<Self, ArchiveLiteError> {
        self.account_diffs.sort_by_key(|(addr, _)| *addr);
        for pair in self.account_diffs.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(ArchiveLiteError::InvalidInput(format!(
                    "block #{}: duplicate account_diffs entry for {:#x}",
                    self.block_number, pair[0].0
                )));
            }
        }
        self.storage_diffs
            .sort_by_key(|(addr, slot, _)| (*addr, *slot));
        for pair in self.storage_diffs.windows(2) {
            if pair[0].0 == pair[1].0 && pair[0].1 == pair[1].1 {
                return Err(ArchiveLiteError::InvalidInput(format!(
                    "block #{}: duplicate storage_diffs entry for ({:#x}, {:#x})",
                    self.block_number, pair[0].0, pair[0].1
                )));
            }
        }
        self.codes.sort_by_key(|(h, _)| *h);
        self.codes.dedup_by_key(|(h, _)| *h);
        self.validate()?;
        Ok(self)
    }

    /// Binary search for an account's pre-block state in this diff.
    pub fn lookup_account(&self, address: Address) -> Option<PrevAccountState> {
        self.account_diffs
            .binary_search_by_key(&address, |(a, _)| *a)
            .ok()
            .and_then(|idx| self.account_diffs.get(idx).map(|(_, st)| *st))
    }

    /// Binary search for a storage slot's pre-block value in this diff.
    pub fn lookup_storage(&self, address: Address, slot: H256) -> Option<U256> {
        self.storage_diffs
            .binary_search_by_key(&(address, slot), |(a, s, _)| (*a, *s))
            .ok()
            .and_then(|idx| self.storage_diffs.get(idx).map(|(_, _, v)| *v))
    }
}

/// Summary statistics for disk footprint, compression ratio, and index cardinality.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveLiteStats {
    pub base_block: Option<u64>,
    pub tip_block: Option<u64>,
    pub blocks_stored: u64,
    pub segment_files: usize,
    pub account_mutations: u64,
    pub storage_mutations: u64,
    pub unique_indexed_accounts: usize,
    pub unique_indexed_slots: usize,
    pub archived_codes: usize,
    pub uncompressed_diff_bytes: u64,
    pub compressed_segment_bytes: u64,
    pub index_file_bytes: u64,
    pub code_archive_bytes: u64,
    pub manifest_bytes: u64,
}

impl ArchiveLiteStats {
    pub fn total_mutations(&self) -> u64 {
        self.account_mutations
            .saturating_add(self.storage_mutations)
    }

    pub fn total_disk_bytes(&self) -> u64 {
        self.compressed_segment_bytes
            .saturating_add(self.index_file_bytes)
            .saturating_add(self.code_archive_bytes)
            .saturating_add(self.manifest_bytes)
    }

    /// Compression ratio (`uncompressed_diff_bytes / compressed_segment_bytes`).
    pub fn compression_ratio(&self) -> f64 {
        if self.compressed_segment_bytes == 0 {
            0.0
        } else {
            self.uncompressed_diff_bytes as f64 / self.compressed_segment_bytes as f64
        }
    }

    /// Average total disk bytes per recorded mutation (including segment headers, indexes, and codes).
    pub fn bytes_per_mutation(&self) -> f64 {
        let total = self.total_mutations();
        if total == 0 {
            0.0
        } else {
            self.total_disk_bytes() as f64 / total as f64
        }
    }
}

/// Read-only view of the live canonical tip state (e.g., `EthrexDB v6` / `Store`) that
/// [`crate::HistoricalStateView`] falls back to for keys untouched since the queried block.
pub trait TipStateReader: Send + Sync {
    /// Current canonical tip block number.
    fn tip_block_number(&self) -> Result<u64, ArchiveLiteError>;

    /// Current canonical tip block hash.
    fn tip_block_hash(&self) -> Result<H256, ArchiveLiteError>;

    /// Read live account state at the tip.
    fn get_account_state(&self, address: Address)
    -> Result<Option<AccountState>, ArchiveLiteError>;

    /// Read live storage slot value at the tip (`U256::zero()` when absent) by raw 32-byte slot key.
    fn get_storage_slot(&self, address: Address, slot: H256) -> Result<U256, ArchiveLiteError>;

    /// Read contract bytecode by `code_hash` from the live tip store if present.
    fn get_account_code(&self, code_hash: H256) -> Result<Option<Code>, ArchiveLiteError>;

    /// Optional ancestor block hash lookup for blocks older than `archive.base_block()`.
    fn get_canonical_block_hash(
        &self,
        _block_number: u64,
    ) -> Result<Option<H256>, ArchiveLiteError> {
        Ok(None)
    }

    /// Optional bounded ancestor block hash lookup walking backward from a known authenticated
    /// `(anchor_block, anchor_hash)` (e.g., `archive.base_block()`, requiring at most 256 header
    /// lookups for `BLOCKHASH` regardless of total chain height).
    fn get_ancestor_block_hash(
        &self,
        block_number: u64,
        _anchor_block: u64,
        _anchor_hash: H256,
    ) -> Result<Option<H256>, ArchiveLiteError> {
        self.get_canonical_block_hash(block_number)
    }
}

/// [`TipStateReader`] adapter directly over Ethrex's live [`Store`] (`EthrexDB v6` or `RocksDB`),
/// atomically pinned to one consistent `(tip_block_number, tip_block_hash, tip_state_root)` snapshot.
#[derive(Clone)]
pub struct EthrexStoreTipReader {
    store: Store,
    tip_block_number: u64,
    tip_block_hash: H256,
    tip_state_root: H256,
    tip_parent_hash: Option<H256>,
}

impl EthrexStoreTipReader {
    /// Construct a tip reader atomically pinned to canonical block `tip_block_number` in `store`.
    ///
    /// Resolves `tip_block_hash` first and loads the header *by that exact hash* so a concurrent
    /// reorg can never pair a header from one fork with a block hash from another fork.
    pub fn at_block(store: Store, tip_block_number: u64) -> Result<Self, ArchiveLiteError> {
        let tip_block_hash = store
            .get_canonical_block_hash_sync(tip_block_number)
            .map_err(|e| ArchiveLiteError::TipStore(e.to_string()))?
            .ok_or_else(|| {
                ArchiveLiteError::TipStore(format!(
                    "canonical block hash #{tip_block_number} not found in Ethrex store"
                ))
            })?;
        let header = store
            .get_block_header_by_hash(tip_block_hash)
            .map_err(|e| ArchiveLiteError::TipStore(e.to_string()))?
            .ok_or_else(|| {
                ArchiveLiteError::TipStore(format!(
                    "block header for canonical hash {tip_block_hash:#x} (#{tip_block_number}) not found in Ethrex store"
                ))
            })?;
        if header.number != tip_block_number {
            return Err(ArchiveLiteError::TipStore(format!(
                "block header for {tip_block_hash:#x} has number #{}, expected #{tip_block_number}",
                header.number
            )));
        }
        let actual_hash = header.compute_block_hash(&NativeCrypto);
        if actual_hash != tip_block_hash {
            return Err(ArchiveLiteError::Corruption(format!(
                "block header hash mismatch: expected {tip_block_hash:#x}, computed {actual_hash:#x}"
            )));
        }
        Ok(Self {
            store,
            tip_block_number,
            tip_block_hash,
            tip_state_root: header.state_root,
            tip_parent_hash: Some(header.parent_hash),
        })
    }

    /// Construct a tip reader pinned directly to explicit `(block_number, block_hash, state_root)`.
    ///
    /// Validates the supplied identity against the persisted header when present in `store`, and
    /// preserves parent-hash availability as `Option<H256>` rather than fabricating `H256::zero()`
    /// if the header is unavailable.
    pub fn at_state_root(
        store: Store,
        tip_block_number: u64,
        tip_block_hash: H256,
        tip_state_root: H256,
    ) -> Result<Self, ArchiveLiteError> {
        let tip_parent_hash = match store
            .get_block_header_by_hash(tip_block_hash)
            .map_err(|e| ArchiveLiteError::TipStore(e.to_string()))?
        {
            Some(header) => {
                if header.number != tip_block_number {
                    return Err(ArchiveLiteError::TipMismatch(format!(
                        "header for {tip_block_hash:#x} has number #{}, expected #{tip_block_number}",
                        header.number
                    )));
                }
                if header.state_root != tip_state_root {
                    return Err(ArchiveLiteError::TipMismatch(format!(
                        "header for {tip_block_hash:#x} has state_root {:#x}, expected {tip_state_root:#x}",
                        header.state_root
                    )));
                }
                let actual_hash = header.compute_block_hash(&NativeCrypto);
                if actual_hash != tip_block_hash {
                    return Err(ArchiveLiteError::Corruption(format!(
                        "header hash mismatch: expected {tip_block_hash:#x}, computed {actual_hash:#x}"
                    )));
                }
                Some(header.parent_hash)
            }
            None => None,
        };
        Ok(Self {
            store,
            tip_block_number,
            tip_block_hash,
            tip_state_root,
            tip_parent_hash,
        })
    }

    pub fn tip_state_root(&self) -> H256 {
        self.tip_state_root
    }

    fn walk_parent_hashes_from(
        &self,
        target_block: u64,
        anchor_block: u64,
        anchor_hash: H256,
        anchor_parent_hash: Option<H256>,
    ) -> Result<Option<H256>, ArchiveLiteError> {
        if target_block == anchor_block {
            return Ok(Some(anchor_hash));
        }
        if target_block > anchor_block {
            return Ok(None);
        }
        let mut cur_num = anchor_block;
        let mut next_parent = match anchor_parent_hash {
            Some(p) => p,
            None => {
                let Some(hdr) = self
                    .store
                    .get_block_header_by_hash(anchor_hash)
                    .map_err(|e| ArchiveLiteError::TipStore(e.to_string()))?
                else {
                    return Ok(None);
                };
                if hdr.number != anchor_block
                    || hdr.compute_block_hash(&NativeCrypto) != anchor_hash
                {
                    return Err(ArchiveLiteError::Corruption(format!(
                        "anchor header {anchor_hash:#x} failed number/hash verification"
                    )));
                }
                hdr.parent_hash
            }
        };
        while cur_num > target_block {
            let target_num = cur_num - 1;
            let cur_hash = next_parent;
            if target_num == target_block {
                return Ok(Some(cur_hash));
            }
            let Some(hdr) = self
                .store
                .get_block_header_by_hash(cur_hash)
                .map_err(|e| ArchiveLiteError::TipStore(e.to_string()))?
            else {
                return Ok(None);
            };
            if hdr.number != target_num || hdr.compute_block_hash(&NativeCrypto) != cur_hash {
                return Err(ArchiveLiteError::Corruption(format!(
                    "ancestor header {cur_hash:#x} failed number/hash verification"
                )));
            }
            cur_num = target_num;
            next_parent = hdr.parent_hash;
        }
        Ok(None)
    }
}

impl TipStateReader for EthrexStoreTipReader {
    fn tip_block_number(&self) -> Result<u64, ArchiveLiteError> {
        Ok(self.tip_block_number)
    }

    fn tip_block_hash(&self) -> Result<H256, ArchiveLiteError> {
        Ok(self.tip_block_hash)
    }

    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<Option<AccountState>, ArchiveLiteError> {
        self.store
            .get_account_state_by_root(self.tip_state_root, address)
            .map_err(|e| ArchiveLiteError::TipStore(e.to_string()))
    }

    fn get_storage_slot(&self, address: Address, slot: H256) -> Result<U256, ArchiveLiteError> {
        self.store
            .get_storage_at_root(self.tip_state_root, address, slot)
            .map(|opt| opt.unwrap_or_default())
            .map_err(|e| ArchiveLiteError::TipStore(e.to_string()))
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Option<Code>, ArchiveLiteError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Some(Code::default()));
        }
        self.store
            .get_account_code(code_hash)
            .map_err(|e| ArchiveLiteError::TipStore(e.to_string()))
    }

    /// Walk immutable `parent_hash` links backward from the pinned `tip_block_hash` (never
    /// consulting mutable canonical-number mappings that could shift during a reorg!).
    fn get_canonical_block_hash(
        &self,
        block_number: u64,
    ) -> Result<Option<H256>, ArchiveLiteError> {
        if block_number == self.tip_block_number {
            return Ok(Some(self.tip_block_hash));
        }
        if block_number > self.tip_block_number {
            return Ok(None);
        }
        let Some(parent) = self.tip_parent_hash else {
            return Ok(None);
        };
        self.walk_parent_hashes_from(
            block_number,
            self.tip_block_number,
            self.tip_block_hash,
            Some(parent),
        )
    }

    fn get_ancestor_block_hash(
        &self,
        block_number: u64,
        anchor_block: u64,
        anchor_hash: H256,
    ) -> Result<Option<H256>, ArchiveLiteError> {
        if block_number > anchor_block {
            return Ok(None);
        }
        if anchor_block.saturating_sub(block_number) > 256 {
            return Err(ArchiveLiteError::BlockOutOfRange(format!(
                "ancestor walk distance {} (#{anchor_block} -> #{block_number}) exceeds 256-block BLOCKHASH bound",
                anchor_block.saturating_sub(block_number)
            )));
        }
        let anchor_parent =
            if anchor_block == self.tip_block_number && anchor_hash == self.tip_block_hash {
                self.tip_parent_hash
            } else {
                None
            };
        self.walk_parent_hashes_from(block_number, anchor_block, anchor_hash, anchor_parent)
    }
}

/// Minimal in-memory [`TipStateReader`] useful for standalone tests and simulations.
#[derive(Clone, Debug, Default)]
pub struct InMemoryTipState {
    pub tip_block_number: u64,
    pub tip_block_hash: H256,
    pub accounts: HashMap<Address, AccountState>,
    pub storage: HashMap<(Address, H256), U256>,
    pub codes: HashMap<H256, Code>,
    pub block_hashes: BTreeMap<u64, H256>,
}

impl TipStateReader for InMemoryTipState {
    fn tip_block_number(&self) -> Result<u64, ArchiveLiteError> {
        Ok(self.tip_block_number)
    }

    fn tip_block_hash(&self) -> Result<H256, ArchiveLiteError> {
        Ok(self.tip_block_hash)
    }

    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<Option<AccountState>, ArchiveLiteError> {
        Ok(self.accounts.get(&address).copied())
    }

    fn get_storage_slot(&self, address: Address, slot: H256) -> Result<U256, ArchiveLiteError> {
        Ok(self
            .storage
            .get(&(address, slot))
            .copied()
            .unwrap_or_default())
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Option<Code>, ArchiveLiteError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Some(Code::default()));
        }
        Ok(self.codes.get(&code_hash).cloned())
    }

    fn get_canonical_block_hash(
        &self,
        block_number: u64,
    ) -> Result<Option<H256>, ArchiveLiteError> {
        Ok(self.block_hashes.get(&block_number).copied())
    }
}

/// Build a minimal, canonical [`ReverseBlockDiff`] from a pre-block state reader and a block's
/// [`AccountUpdate`] list.
///
/// ### Strict Safety Contracts
/// - `pre_state` MUST be pinned to `(block_number - 1, parent_hash)` (verified fail-closed).
/// - `wiped_account_slots` MUST provide **raw 32-byte storage slot keys** (matching EVM `SLOAD` /
///   `SSTORE` keys and `AccountUpdate::added_storage`, NOT keccak-hashed trie paths!) for every
///   account with `update.removed || update.removed_storage` whose pre-block `storage_root` is not
///   `EMPTY_TRIE_HASH`. Missing or empty wipe entries for such accounts fail closed with
///   [`ArchiveLiteError::InvalidInput`].
/// - Any pre-block account with non-empty `code_hash` whose bytecode is missing from `pre_state`
///   fails closed with [`ArchiveLiteError::BytecodeIntegrity`].
/// - Whenever an account's fields OR any of its storage slots change, its exact pre-block
///   [`AccountState`] (including `storage_root`) is recorded so historical `storage_root` stays
///   exact across all blocks.
pub fn build_reverse_block_diff(
    block_number: u64,
    block_hash: H256,
    parent_hash: H256,
    pre_state: &dyn TipStateReader,
    updates: &[AccountUpdate],
    wiped_account_slots: &BTreeMap<Address, Vec<(H256, U256)>>,
) -> Result<ReverseBlockDiff, ArchiveLiteError> {
    if block_number == 0 || block_number == u64::MAX {
        return Err(ArchiveLiteError::InvalidInput(
            "reverse block diffs require 1 <= block_number < u64::MAX".into(),
        ));
    }
    let pre_num = pre_state.tip_block_number()?;
    let pre_hash = pre_state.tip_block_hash()?;
    if pre_num != block_number - 1 || pre_hash != parent_hash {
        return Err(ArchiveLiteError::TipMismatch(format!(
            "pre_state reader is at (#{pre_num}, {pre_hash:#x}), expected parent (#{}, {parent_hash:#x}) for block #{block_number}",
            block_number - 1
        )));
    }

    let mut account_map: BTreeMap<Address, PrevAccountState> = BTreeMap::new();
    let mut storage_map: BTreeMap<(Address, H256), U256> = BTreeMap::new();
    let mut codes_map: BTreeMap<H256, Bytes> = BTreeMap::new();

    for update in updates {
        let addr = update.address;
        let pre_acct_opt = pre_state.get_account_state(addr)?;
        let pre_acct = match pre_acct_opt {
            None => PrevAccountState::Absent,
            Some(st) => PrevAccountState::Present(st),
        };

        // Cryptographically validate wiped storage slots against the exact pre-block `storage_root`
        // so omitted, spoofed, zero-padded, duplicate, or pre-hashed slot keys can never slip through!
        let mut storage_changed_for_addr = false;
        let mut wiped_slots_seen: BTreeSet<H256> = BTreeSet::new();
        if update.removed || update.removed_storage {
            let pre_storage_root = pre_acct_opt
                .map(|st| st.storage_root)
                .unwrap_or(*EMPTY_TRIE_HASH);
            match wiped_account_slots.get(&addr) {
                Some(prev_slots) => {
                    let mut root_input: BTreeMap<U256, U256> = BTreeMap::new();
                    for &(slot, prev_val) in prev_slots {
                        if prev_val.is_zero() {
                            return Err(ArchiveLiteError::InvalidInput(format!(
                                "block #{block_number}: wiped_account_slots for {addr:#x} contains zero-valued slot {slot:#x}"
                            )));
                        }
                        if !wiped_slots_seen.insert(slot) {
                            return Err(ArchiveLiteError::InvalidInput(format!(
                                "block #{block_number}: duplicate wiped storage slot {slot:#x} for {addr:#x}"
                            )));
                        }
                        root_input.insert(U256::from_big_endian(slot.as_bytes()), prev_val);
                    }
                    let computed_root = compute_storage_root(&root_input, &NativeCrypto);
                    if computed_root != pre_storage_root {
                        return Err(ArchiveLiteError::InvalidInput(format!(
                            "block #{block_number}: wiped_account_slots for {addr:#x} failed pre-block storage_root verification: expected {pre_storage_root:#x}, computed {computed_root:#x}"
                        )));
                    }
                    for &(slot, prev_val) in prev_slots {
                        let post_val = if update.removed {
                            U256::zero()
                        } else {
                            update.added_storage.get(&slot).copied().unwrap_or_default()
                        };
                        if prev_val != post_val {
                            storage_map.insert((addr, slot), prev_val);
                            storage_changed_for_addr = true;
                        }
                    }
                }
                None if pre_storage_root != *EMPTY_TRIE_HASH => {
                    return Err(ArchiveLiteError::InvalidInput(format!(
                        "block #{block_number}: account {addr:#x} had non-empty storage_root {pre_storage_root:#x} before wipe/SELFDESTRUCT, but wiped_account_slots is missing this address"
                    )));
                }
                None => {}
            }
        }

        // Record every directly modified storage slot whose value actually changed.
        for (&slot, &post_val) in &update.added_storage {
            if wiped_slots_seen.contains(&slot) {
                continue;
            }
            let pre_val = pre_state.get_storage_slot(addr, slot)?;
            if pre_val != post_val {
                storage_map.insert((addr, slot), pre_val);
                storage_changed_for_addr = true;
            }
        }

        // Determine if account-level fields OR its storage_root changed.
        // Note: ANY non-removal update targeting a previously absent account (including explicit
        // zero-valued `Some(info)` OR an empty `info: None` recreation after removal) can
        // materialize that account in the backing store, so we ALWAYS preserve `Absent`!
        let account_changed = if update.removed {
            !matches!(pre_acct, PrevAccountState::Absent) || storage_changed_for_addr
        } else if storage_changed_for_addr || matches!(pre_acct, PrevAccountState::Absent) {
            true
        } else if let Some(ref post_info) = update.info {
            match pre_acct {
                PrevAccountState::Absent => true,
                PrevAccountState::Present(pre_st) => {
                    pre_st.nonce != post_info.nonce
                        || pre_st.balance != post_info.balance
                        || pre_st.code_hash != post_info.code_hash
                }
            }
        } else {
            false
        };

        if account_changed {
            // Preserve pre-block bytecode fail-closed if the account had non-empty code.
            if let PrevAccountState::Present(pre_st) = pre_acct
                && pre_st.code_hash != *EMPTY_KECCAK_HASH
            {
                let code = pre_state
                    .get_account_code(pre_st.code_hash)?
                    .ok_or_else(|| {
                        ArchiveLiteError::BytecodeIntegrity(format!(
                            "block #{block_number}: pre-block bytecode missing for {addr:#x} (code_hash={:#x})",
                            pre_st.code_hash
                        ))
                    })?;
                codes_map.insert(pre_st.code_hash, code.code_bytes());
            }
            account_map.insert(addr, pre_acct);
        }

        // Also archive newly deployed bytecode so it remains available even if later destroyed.
        if let Some(ref code) = update.code
            && code.hash != *EMPTY_KECCAK_HASH
        {
            codes_map.insert(code.hash, code.code_bytes());
        }
    }

    let diff = ReverseBlockDiff {
        block_number,
        block_hash,
        parent_hash,
        account_diffs: account_map.into_iter().collect(),
        storage_diffs: storage_map
            .into_iter()
            .map(|((a, s), v)| (a, s, v))
            .collect(),
        codes: codes_map.into_iter().collect(),
    };
    diff.validate()?;
    Ok(diff)
}
