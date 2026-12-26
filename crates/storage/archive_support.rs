//! Archive & full-sync history support types shared across `ethrex-storage`, `ethrex-archive`,
//! `ethrex-blockchain`, and `ethrex-p2p`.

use std::sync::{Arc, OnceLock, atomic::AtomicU64};

use ethrex_common::{
    Address, H256,
    constants::EMPTY_TRIE_HASH,
    types::{AccountState, AccountUpdate, BlockHash, BlockNumber, Code},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_trie::{Nibbles, Trie};
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::warn;

use crate::{
    api::{StorageBackend, StorageReadView, tables::MISC_VALUES},
    archive::HistoricalStateView,
    error::StoreError,
    store::{AccountUpdatesList, Store, hash_address_fixed, hash_key_fixed},
};

/// Layers past the commit depth that single-canonical-chain execution gathers before committing
/// them in one write when an archive is attached.
pub const ARCHIVE_COMMIT_BATCH_LAYERS: usize = 512;

/// Keys across the layers [`ARCHIVE_COMMIT_BATCH_LAYERS`] counts at which their batch commits
/// early.
pub const ARCHIVE_COMMIT_BATCH_MAX_KEYS: usize = 1_000_000;

/// Default Zstd compression level for bottommost RocksDB levels.
pub const DEFAULT_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL: i32 = 3;

const ROCKSDB_BOTTOMMOST_ZSTD_LEVELS: std::ops::RangeInclusive<i32> = -7..=19;

fn parse_rocksdb_bottommost_zstd_level(raw: Option<&str>) -> Result<i32, &str> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL);
    };
    let trimmed = raw.trim();
    match trimmed.parse::<i32>() {
        Ok(level) if ROCKSDB_BOTTOMMOST_ZSTD_LEVELS.contains(&level) => Ok(level),
        _ => Err(trimmed),
    }
}

/// Zstd compression level for bottommost RocksDB levels, configurable via
/// `ETHREX_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL`.
pub fn rocksdb_bottommost_zstd_level() -> i32 {
    static LEVEL: OnceLock<i32> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let raw = std::env::var("ETHREX_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL").ok();
        match parse_rocksdb_bottommost_zstd_level(raw.as_deref()) {
            Ok(level) => level,
            Err(bad) => {
                warn!(
                    value = bad,
                    default = DEFAULT_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL,
                    "Ignoring invalid ETHREX_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL (expected -7..=19)"
                );
                DEFAULT_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL
            }
        }
    })
}

/// Key in [`MISC_VALUES`] recording the block whose post-state the on-disk tries hold.
pub(crate) const DISK_EDGE_BLOCK_KEY: &[u8] = b"disk_edge_block";

/// Key in [`MISC_VALUES`] recording the hash of the block at [`DISK_EDGE_BLOCK_KEY`].
pub(crate) const DISK_EDGE_BLOCK_HASH_KEY: &[u8] = b"disk_edge_block_hash";

/// Key in [`MISC_VALUES`] present while the database belongs to an archive node: from the moment an
/// archive is attached to it, or anchored at its head, until the operator gives the archive up.
const ARCHIVE_ATTACHED_KEY: &[u8] = b"archive_attached";

/// Whether the database `read_view` reads from has an archive (see [`ARCHIVE_ATTACHED_KEY`]).
pub(crate) fn is_archive_attached(read_view: &dyn StorageReadView) -> Result<bool, StoreError> {
    Ok(read_view.get(MISC_VALUES, ARCHIVE_ATTACHED_KEY)?.is_some())
}

/// Durably records whether the database has an archive, unless it says so already.
pub(crate) fn record_archive_attached(
    backend: &dyn StorageBackend,
    attached: bool,
) -> Result<(), StoreError> {
    if is_archive_attached(backend.begin_read()?.as_ref())? == attached {
        return Ok(());
    }
    let mut tx = backend.begin_write()?;
    if attached {
        tx.put(MISC_VALUES, ARCHIVE_ATTACHED_KEY, &[1])?;
    } else {
        tx.delete(MISC_VALUES, ARCHIVE_ATTACHED_KEY)?;
    }
    tx.commit()?;
    backend.sync_wal()
}

/// What opening a database that has an archive does when the archive is not attached (see
/// [`crate::StoreConfig::missing_archive`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MissingArchive {
    /// Refuses with [`StoreError::ArchiveNotAttached`]: blocks executed without the archive would
    /// be missing from it for good.
    #[default]
    Refuse,
    /// Opens it, and leaves it an archive node's. Only for tools that execute no block.
    Allow,
    /// Opens it, and forgets the archive for good.
    Detach,
}

impl MissingArchive {
    /// Whether the archive of the database `read_view` reads from has to be left able to go on,
    /// in an open that does not attach it.
    pub(crate) fn check(self, read_view: &dyn StorageReadView) -> Result<bool, StoreError> {
        match (is_archive_attached(read_view)?, self) {
            (false, _) | (true, Self::Detach) => Ok(false),
            (true, Self::Allow) => Ok(true),
            (true, Self::Refuse) => Err(StoreError::ArchiveNotAttached),
        }
    }
}

/// Reads the block hash at [`DISK_EDGE_BLOCK_HASH_KEY`] through `read_view`.
pub(crate) fn read_disk_edge_block_hash(
    read_view: &dyn StorageReadView,
) -> Result<Option<H256>, StoreError> {
    let Some(bytes) = read_view.get(MISC_VALUES, DISK_EDGE_BLOCK_HASH_KEY)? else {
        return Ok(None);
    };
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|_| StoreError::Custom("Invalid disk_edge_block_hash bytes".to_string()))?;
    Ok(Some(H256::from(array)))
}

/// Reads the block number at [`DISK_EDGE_BLOCK_KEY`] through `read_view`.
pub fn read_disk_edge_block(
    read_view: &dyn StorageReadView,
) -> Result<Option<BlockNumber>, StoreError> {
    let Some(bytes) = read_view.get(MISC_VALUES, DISK_EDGE_BLOCK_KEY)? else {
        return Ok(None);
    };
    let array: [u8; 8] = bytes
        .try_into()
        .map_err(|_| StoreError::Custom("Invalid disk_edge_block bytes".to_string()))?;
    Ok(Some(BlockNumber::from_be_bytes(array)))
}

/// The stretch of `FULLSYNC_HEADERS` full sync has verified as one chain.
///
/// Encoded in 112 bytes: `low_number` (8, LE), `low_hash` (32), `low_parent_hash` (32),
/// `high_number` (8, LE), `high_hash` (32).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullSyncHeadersCheckpoint {
    pub low_number: BlockNumber,
    pub low_hash: H256,
    pub low_parent_hash: H256,
    pub high_number: BlockNumber,
    pub high_hash: H256,
}

impl FullSyncHeadersCheckpoint {
    pub const ENCODED_LEN: usize = 112;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[..8].copy_from_slice(&self.low_number.to_le_bytes());
        out[8..40].copy_from_slice(self.low_hash.as_bytes());
        out[40..72].copy_from_slice(self.low_parent_hash.as_bytes());
        out[72..80].copy_from_slice(&self.high_number.to_le_bytes());
        out[80..].copy_from_slice(self.high_hash.as_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        let bytes = <&[u8; Self::ENCODED_LEN]>::try_from(bytes).map_err(|_| {
            StoreError::Custom(format!(
                "fullsync headers checkpoint has length {}, expected {}",
                bytes.len(),
                Self::ENCODED_LEN
            ))
        })?;
        let number = |range: std::ops::Range<usize>| {
            let mut le = [0u8; 8];
            le.copy_from_slice(&bytes[range]);
            BlockNumber::from_le_bytes(le)
        };
        let checkpoint = Self {
            low_number: number(0..8),
            low_hash: H256::from_slice(&bytes[8..40]),
            low_parent_hash: H256::from_slice(&bytes[40..72]),
            high_number: number(72..80),
            high_hash: H256::from_slice(&bytes[80..]),
        };
        if checkpoint.low_number > checkpoint.high_number {
            return Err(StoreError::Custom(format!(
                "fullsync headers checkpoint runs from block {} down to block {}",
                checkpoint.high_number, checkpoint.low_number
            )));
        }
        Ok(checkpoint)
    }
}

/// Counts installed by a verified state checkpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckpointCounts {
    pub accounts: u64,
    pub storage_slots: u64,
    pub codes: u64,
}

/// Keeps the persist worker from journaling the trie layers of blocks at or below a cutoff
/// while it lives (see [`Store::skip_state_history_upto`]).
#[must_use = "the skip ends as soon as the guard is dropped"]
#[derive(Debug)]
pub struct StateHistorySkipGuard {
    pub(crate) skip_upto: Arc<AtomicU64>,
}

impl Drop for StateHistorySkipGuard {
    fn drop(&mut self) {
        self.skip_upto
            .store(0, std::sync::atomic::Ordering::Release);
    }
}

/// Pinned state tries (live or archived) for one block.
pub struct StateTries {
    pub(crate) store: Store,
    pub(crate) state_root: H256,
    pub(crate) archived: Option<Arc<dyn HistoricalStateView>>,
}

impl StateTries {
    pub fn state_trie(&self) -> Result<Option<Trie>, StoreError> {
        if let Some(ref view) = self.archived {
            return Ok(view
                .account_trie_db()
                .map(|db| Trie::open(db, self.state_root)));
        }
        self.store.open_state_trie(self.state_root).map(Some)
    }

    pub fn storage_trie(
        &self,
        hashed_address: H256,
        storage_root: H256,
    ) -> Result<Option<Trie>, StoreError> {
        if let Some(ref view) = self.archived {
            return Ok(view
                .storage_trie_db(hashed_address)
                .map(|db| Trie::open(db, storage_root)));
        }
        self.store
            .open_storage_trie(hashed_address, self.state_root, storage_root)
            .map(Some)
    }

    pub fn is_historical(&self) -> bool {
        self.archived.is_some()
    }
}

/// Default private continuation depth budget for incremental pre-Byzantium receipt roots.
/// Covers every pre-Byzantium block (at 8M gas / 21k intrinsic = max 380 txs) with headroom
/// while falling back cleanly to a cumulative isolated preview if an outlier block exceeds it.
const INTERMEDIATE_ROOT_BRANCH_MAX_DEPTH: usize = 1024;

/// The state root after each transaction of a pre-Byzantium block (whose receipts carry the
/// intermediate post-transaction state root).
///
/// Works on both legacy RocksDB (incremental working MPT over [`StateTries`]) and inline-Merkle
/// v2 (`ethrexdb`, incremental private `StateBranch` continuation with cumulative fallback).
pub struct IntermediateStateRoots {
    inner: IntermediateStateRootsInner,
}

enum IntermediateStateRootsInner {
    LegacyTrie(Box<LegacyIntermediateStateRoots>),
    InlineMerkleV2 {
        session: Box<dyn crate::api::IntermediateRootSession>,
        current_root: H256,
    },
}

#[allow(dead_code)]
struct LegacyIntermediateStateRoots {
    store: Store,
    parent_state_root: H256,
    tries: StateTries,
    state_trie: Trie,
    storage_tries: FxHashMap<H256, Trie>,
    accounts: FxHashMap<H256, Option<AccountState>>,
    parent_storage_roots: FxHashMap<H256, H256>,
    wiped: FxHashSet<H256>,
    state_nodes: FxHashMap<Nibbles, Vec<u8>>,
    storage_nodes: FxHashMap<H256, FxHashMap<Nibbles, Vec<u8>>>,
    prefetched: bool,
}

impl IntermediateStateRoots {
    /// Starts from the state of block `block_number`, whose state root is `state_root`.
    /// Returns `None` when that state is not held.
    pub fn new(
        store: &Store,
        block_number: BlockNumber,
        state_root: H256,
    ) -> Result<Option<Self>, StoreError> {
        if store.is_inline_merkle_v2() {
            let Some(parent_hash) = store.get_canonical_block_hash_sync(block_number)? else {
                return Ok(None);
            };
            return Self::new_for_parent_hash(store, block_number, parent_hash, state_root);
        }
        let Some(tries) = store.tries_at(block_number, state_root)? else {
            return Ok(None);
        };
        let Some(state_trie) = tries.state_trie()? else {
            return Ok(None);
        };
        Ok(Some(Self {
            inner: IntermediateStateRootsInner::LegacyTrie(Box::new(
                LegacyIntermediateStateRoots {
                    store: store.clone(),
                    parent_state_root: state_root,
                    tries,
                    state_trie,
                    storage_tries: FxHashMap::default(),
                    accounts: FxHashMap::default(),
                    parent_storage_roots: FxHashMap::default(),
                    wiped: FxHashSet::default(),
                    state_nodes: FxHashMap::default(),
                    storage_nodes: FxHashMap::default(),
                    prefetched: false,
                },
            )),
        }))
    }

    /// Like [`Self::new`], supplying `parent_block_hash` explicitly (handles non-canonical parent
    /// blocks on inline-Merkle v2).
    pub fn new_for_parent_hash(
        store: &Store,
        block_number: BlockNumber,
        parent_block_hash: BlockHash,
        state_root: H256,
    ) -> Result<Option<Self>, StoreError> {
        if store.is_inline_merkle_v2() {
            if let Some(session) = store.begin_intermediate_root_session(
                block_number,
                parent_block_hash,
                state_root,
                INTERMEDIATE_ROOT_BRANCH_MAX_DEPTH,
            )? {
                return Ok(Some(Self {
                    inner: IntermediateStateRootsInner::InlineMerkleV2 {
                        session,
                        current_root: state_root,
                    },
                }));
            }
            // Fall through to an archived historical trie when the parent is outside EthrexDB's
            // live window (returns `None` in plain mode, opens historical tries in sparse mode).
            let Some(tries) = store.tries_at(block_number, state_root)? else {
                return Ok(None);
            };
            let Some(state_trie) = tries.state_trie()? else {
                return Ok(None);
            };
            return Ok(Some(Self {
                inner: IntermediateStateRootsInner::LegacyTrie(Box::new(
                    LegacyIntermediateStateRoots {
                        store: store.clone(),
                        parent_state_root: state_root,
                        tries,
                        state_trie,
                        storage_tries: FxHashMap::default(),
                        accounts: FxHashMap::default(),
                        parent_storage_roots: FxHashMap::default(),
                        wiped: FxHashSet::default(),
                        state_nodes: FxHashMap::default(),
                        storage_nodes: FxHashMap::default(),
                        prefetched: false,
                    },
                )),
            }));
        }
        Self::new(store, block_number, state_root)
    }

    /// Brings the paths of `addresses`' accounts into memory in one pass over the trie (no-op on
    /// inline-Merkle v2).
    pub fn prefetch_accounts(
        &mut self,
        addresses: impl IntoIterator<Item = Address>,
    ) -> Result<(), StoreError> {
        if let IntermediateStateRootsInner::LegacyTrie(legacy) = &mut self.inner {
            let mut paths: Vec<Nibbles> = addresses
                .into_iter()
                .map(|address| Nibbles::from_bytes(hash_address_fixed(&address).as_bytes()))
                .collect();
            paths.sort_unstable();
            paths.dedup();
            legacy.state_trie.prefetch_sorted(&paths)?;
            legacy.prefetched = true;
        }
        Ok(())
    }

    /// Applies one transaction's changes and returns the post-transaction state root.
    pub fn apply(&mut self, updates: &[AccountUpdate]) -> Result<H256, StoreError> {
        match &mut self.inner {
            IntermediateStateRootsInner::LegacyTrie(legacy) => legacy.apply(updates),
            IntermediateStateRootsInner::InlineMerkleV2 {
                session,
                current_root,
            } => {
                if updates.is_empty() {
                    return Ok(*current_root);
                }
                let root = session.apply(updates)?;
                *current_root = root;
                Ok(root)
            }
        }
    }

    /// Finishes the working roots into an [`AccountUpdatesList`].
    pub fn finish(self, code_updates: Vec<(H256, Code)>) -> Result<AccountUpdatesList, StoreError> {
        match self.inner {
            IntermediateStateRootsInner::LegacyTrie(legacy) => legacy.finish(code_updates),
            IntermediateStateRootsInner::InlineMerkleV2 { current_root, .. } => {
                Ok(AccountUpdatesList {
                    state_trie_hash: current_root,
                    state_updates: Vec::new(),
                    storage_updates: Vec::new(),
                    code_updates,
                    wiped_storages: Vec::new(),
                })
            }
        }
    }
}

impl LegacyIntermediateStateRoots {
    fn account(&mut self, hashed_address: H256) -> Result<Option<AccountState>, StoreError> {
        if let Some(state) = self.accounts.get(&hashed_address) {
            return Ok(*state);
        }
        let encoded = self.state_trie.get(hashed_address.as_bytes())?;
        let state = encoded
            .map(|encoded| AccountState::decode(&encoded))
            .transpose()?;
        self.parent_storage_roots.insert(
            hashed_address,
            state.map_or(*EMPTY_TRIE_HASH, |state| state.storage_root),
        );
        self.accounts.insert(hashed_address, state);
        Ok(state)
    }

    fn wipe_storage(&mut self, hashed_address: H256) {
        self.storage_tries.remove(&hashed_address);
        self.storage_nodes.remove(&hashed_address);
        self.wiped.insert(hashed_address);
    }

    fn apply(&mut self, updates: &[AccountUpdate]) -> Result<H256, StoreError> {
        for update in updates {
            let hashed_address = hash_address_fixed(&update.address);
            if update.removed {
                self.account(hashed_address)?;
                self.state_trie.remove(hashed_address.as_bytes())?;
                self.accounts.insert(hashed_address, None);
                self.wipe_storage(hashed_address);
                continue;
            }
            let mut account_state = self.account(hashed_address)?.unwrap_or_default();
            if update.removed_storage {
                account_state.storage_root = *EMPTY_TRIE_HASH;
                self.wipe_storage(hashed_address);
            }
            if let Some(info) = &update.info {
                account_state.nonce = info.nonce;
                account_state.balance = info.balance;
                account_state.code_hash = info.code_hash;
            }
            if !update.added_storage.is_empty() {
                let storage_trie = match self.storage_tries.entry(hashed_address) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let trie = if account_state.storage_root == *EMPTY_TRIE_HASH {
                            Trie::new_temp()
                        } else {
                            self.tries
                                .storage_trie(hashed_address, account_state.storage_root)?
                                .ok_or_else(|| {
                                    StoreError::Custom(format!(
                                        "storage of account {:#x} not held",
                                        update.address
                                    ))
                                })?
                        };
                        entry.insert(trie)
                    }
                };
                for (key, value) in &update.added_storage {
                    let hashed_key = hash_key_fixed(key);
                    if value.is_zero() {
                        storage_trie.remove(&hashed_key)?;
                    } else {
                        storage_trie.insert(hashed_key.to_vec(), value.encode_to_vec())?;
                    }
                }
                let (storage_root, nodes) =
                    storage_trie.collect_changes_since_last_hash(&NativeCrypto);
                account_state.storage_root = storage_root;
                self.storage_nodes
                    .entry(hashed_address)
                    .or_default()
                    .extend(nodes);
            }
            self.state_trie.insert(
                hashed_address.as_bytes().to_vec(),
                account_state.encode_to_vec(),
            )?;
            self.accounts.insert(hashed_address, Some(account_state));
        }
        let (state_root, nodes) = self
            .state_trie
            .collect_changes_since_last_hash(&NativeCrypto);
        self.state_nodes.extend(nodes);
        Ok(state_root)
    }

    fn finish(mut self, code_updates: Vec<(H256, Code)>) -> Result<AccountUpdatesList, StoreError> {
        let state_trie_hash = self.state_trie.hash_no_commit(&NativeCrypto);
        let state_updates =
            live_trie_nodes(&self.state_trie, std::mem::take(&mut self.state_nodes));
        let mut accounts: Vec<H256> = self
            .wiped
            .iter()
            .chain(self.storage_nodes.keys())
            .copied()
            .collect();
        accounts.sort_unstable();
        accounts.dedup();
        let mut storage_updates = Vec::with_capacity(accounts.len());
        let mut wiped_storages = Vec::new();
        for hashed_address in accounts {
            let mut nodes = Vec::new();
            if self.wiped.contains(&hashed_address) {
                let parent_storage_root = self
                    .parent_storage_roots
                    .get(&hashed_address)
                    .copied()
                    .unwrap_or(*EMPTY_TRIE_HASH);
                if parent_storage_root != *EMPTY_TRIE_HASH {
                    wiped_storages.push(hashed_address);
                }
            }
            if let (Some(written), Some(storage_trie)) = (
                self.storage_nodes.remove(&hashed_address),
                self.storage_tries.get(&hashed_address),
            ) {
                nodes.extend(live_trie_nodes(storage_trie, written));
            }
            if !nodes.is_empty() {
                storage_updates.push((hashed_address, nodes));
            }
        }
        Ok(AccountUpdatesList {
            state_trie_hash,
            state_updates,
            storage_updates,
            code_updates,
            wiped_storages,
        })
    }
}

fn live_trie_nodes(trie: &Trie, written: FxHashMap<Nibbles, Vec<u8>>) -> Vec<(Nibbles, Vec<u8>)> {
    written
        .into_iter()
        .filter(|(path, _)| {
            path.as_ref().last() == Some(&16)
                || trie.holds_node_at(path.as_ref())
                || (path.is_empty() && !trie.root.is_valid())
        })
        .collect()
}
