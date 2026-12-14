//! Direct 16-shard sorted flat-state staging for EthrexDB Snap/1 sync.
//!
//! Replaces the throwaway RocksDB trie (`snap1_trie_scratch`) on the EthrexDB
//! (`is_inline_merkle_v2()`) path with append-only, sorted flat segment files
//! partitioned across 16 shards by the top nibble (`account_hash.0[0] >> 4`).
//!
//! Key properties:
//! - Zero RocksDB trie construction (~255 GiB Mainnet write-amp eliminated).
//! - 16 independent shard locks for lock-free cross-shard parallel writes.
//! - Crash-consistent generation manifest (`manifest.bin`) referencing the exact
//!   active segment set `(file_id, logical_seq)` per shard, synced in dependency
//!   order (segment `sync_data` + rename -> dir sync -> manifest `sync_data` +
//!   rename -> dir sync). Unreferenced/orphaned files are ignored on resume so
//!   failed unlinks can never resurrect tombstoned records.
//! - Size-tiered contiguous shard compaction keeping open FDs strictly bounded
//!   (`<= MAX_RUNS_PER_SHARD`) with O(log N) write amplification (no quadratic
//!   rewrite of accumulated shard data).
//! - Zero-seek monotonic `StagingSlotOpener` cursor for single-pass EthrexDB v6
//!   streaming bulk load (with `sparse_index` rewind for 2-pass >4,096-slot
//!   contracts).
//! - Parallel 16-shard streaming MPT hash index (`FlatAccountHashIndex` /
//!   `FlatStorageHashIndex`) with streaming dirty-subtree hashing (zero full
//!   state materialization) and streaming bounded-memory range deletions.

use std::cell::RefCell;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::Instant;

use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::AccountState;
use ethrex_common::{H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::Store;
use ethrex_storage::api::{BulkAccountIter, BulkSlotIter, FlatStateSlotOpener};
use ethrex_storage::error::StoreError;
use ethrex_trie::Nibbles;
use ethrex_trie::node::{BranchNode, ExtensionNode, LeafNode, Node};
use rayon::prelude::*;
use tracing::{debug, info, warn};

use crate::sync::SyncError;

/// Number of top-nibble shards (`0x0..=0xF`).
pub const SHARD_COUNT: usize = 16;

/// Subdirectory under `datadir` holding staged flat state for EthrexDB Snap/1.
pub const FLAT_STAGING_DIR_NAME: &str = "snap1_flat_staging";

/// Sparse index stride (one index entry every N records).
const SPARSE_INDEX_STRIDE: usize = 1024;

/// Maximum runs per shard before running size-tiered compaction so open file
/// descriptors stay strictly bounded.
const MAX_RUNS_PER_SHARD: usize = 32;

/// Minimum contiguous runs merged during a size-tiered compaction step.
const TIER_COMPACT_MIN_RUNS: usize = 4;

/// Flush in-memory healing overlay to a disk segment once it grows past this many entries.
const ACCOUNT_OVERLAY_FLUSH_LIMIT: usize = 200_000;
const STORAGE_OVERLAY_FLUSH_LIMIT: usize = 500_000;

/// Bounded chunk size for streaming range deletions so tombstones never spike RAM.
const DELETE_STREAM_BATCH_SIZE: usize = 4_096;

/// Default depth for the in-memory account MPT hash cache (depth 4 = at most 65,536 nodes ≈ 2 MiB).
pub const ACCOUNT_HASH_CACHE_DEPTH: usize = 4;

/// Default depth for per-contract storage MPT hash cache during storage healing.
pub const STORAGE_HASH_CACHE_DEPTH: usize = 4;

const ACCOUNT_SEG_MAGIC: &[u8; 8] = b"EXFLATAC";
const STORAGE_SEG_MAGIC: &[u8; 8] = b"EXFLATST";
const MANIFEST_MAGIC: &[u8; 8] = b"EXFLATM2";
const SEG_END_MAGIC: &[u8; 8] = b"EXFLATND";
const SEG_VERSION: u32 = 2;
const SEG_HEADER_LEN: u64 = 12;
const SEG_FOOTER_LEN: u64 = 16;

const IO_BUF_CAPACITY: usize = 64 * 1024;

/// Partition shard index (`0..16`) for an account hash, keyed by top nibble.
#[inline]
pub fn shard_for_account(account_hash: H256) -> usize {
    (account_hash.0[0] >> 4) as usize
}

/// Convert a nibble prefix (`len <= 64`) into the inclusive `[lo, hi]` `H256` key range.
pub fn nibble_prefix_range(prefix: &Nibbles) -> (H256, H256) {
    let mut lo = [0x00u8; 32];
    let mut hi = [0xffu8; 32];
    let raw = prefix.as_ref();
    let len = raw.len().min(64);
    for (i, &nibble) in raw.iter().take(len).enumerate() {
        let byte_idx = i / 2;
        if i % 2 == 0 {
            lo[byte_idx] = (lo[byte_idx] & 0x0f) | (nibble << 4);
            hi[byte_idx] = (hi[byte_idx] & 0x0f) | (nibble << 4);
        } else {
            lo[byte_idx] = (lo[byte_idx] & 0xf0) | (nibble & 0x0f);
            hi[byte_idx] = (hi[byte_idx] & 0xf0) | (nibble & 0x0f);
        }
    }
    (H256(lo), H256(hi))
}

/// Outcome of deadline-bounded per-contract storage hash index construction (P1-6).
pub enum StorageIndexBuildOutcome {
    Ready(H256, FlatStorageHashIndex),
    /// Per-wave preparation budget elapsed while indexing this contract; dispatch already-ready work!
    PrepBudgetExceeded,
    /// Pivot staleness deadline elapsed.
    Stale,
}

/// Persisted resumable progress restored from a verified `manifest.bin`.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct StagingProgress {
    pub genesis_hash: H256,
    pub accounts_complete: bool,
    pub pivot_number: u64,
    pub pivot_hash: H256,
    pub pivot_state_root: H256,
    /// Accounts whose full storage has been cryptographically verified for the recorded `storage_root`.
    pub verified_storage_roots: HashMap<H256, H256>,
}

struct LoadedManifest {
    progress: StagingProgress,
    account_runs: [Vec<(u64, u64)>; SHARD_COUNT],
    storage_runs: [Vec<(u64, u64)>; SHARD_COUNT],
}

enum ManifestLoadOutcome {
    Missing,
    Corrupt(String),
    Loaded(Box<LoadedManifest>),
}

#[derive(Debug, Clone)]
struct AccountRunMeta {
    /// Unique monotonic file identifier (`run_{file_id:06}.seg`).
    file_id: u64,
    /// Logical merge-priority sequence number (higher wins on duplicate keys).
    seq: u64,
    path: PathBuf,
    size_bytes: u64,
    min_key: H256,
    max_key: H256,
    sparse_index: Vec<(H256, u64)>,
}

#[derive(Debug, Clone)]
struct StorageRunMeta {
    file_id: u64,
    seq: u64,
    path: PathBuf,
    size_bytes: u64,
    min_account: H256,
    max_account: H256,
    sparse_index: Vec<(H256, H256, u64)>,
}

#[derive(Default)]
struct AccountShard {
    next_file_id: u64,
    next_seq: u64,
    runs: Vec<AccountRunMeta>,
    /// File IDs referenced by the last durably committed `manifest.bin` (P1-1).
    /// Compaction MUST NOT unlink any file in this set until a newer manifest is durable.
    committed_file_ids: HashSet<u64>,
    overlay: BTreeMap<H256, Option<AccountState>>,
}

#[derive(Default)]
struct StorageShard {
    next_file_id: u64,
    next_seq: u64,
    runs: Vec<StorageRunMeta>,
    /// File IDs referenced by the last durably committed `manifest.bin` (P1-1).
    /// Compaction MUST NOT unlink any file in this set until a newer manifest is durable.
    committed_file_ids: HashSet<u64>,
    overlay: BTreeMap<(H256, H256), Option<U256>>,
}

/// Thread-safe, 16-shard sorted flat-state staging store for EthrexDB Snap/1 sync.
pub struct SnapFlatStaging {
    root_dir: PathBuf,
    account_shards: [RwLock<AccountShard>; SHARD_COUNT],
    storage_shards: [RwLock<StorageShard>; SHARD_COUNT],
    account_io_locks: [Mutex<()>; SHARD_COUNT],
    storage_io_locks: [Mutex<()>; SHARD_COUNT],
    /// Paths of compacted segments that belonged to the previous committed manifest generation.
    /// Retained on disk until the replacement `manifest.bin` is durably fsynced & renamed (P1-1).
    retired_committed_files: Mutex<Vec<PathBuf>>,
}

fn io_err(msg: impl Into<String>) -> SyncError {
    SyncError::FileSystem(msg.into())
}

fn store_io_err(msg: impl Into<String>) -> StoreError {
    StoreError::Custom(msg.into())
}

/// Durably synchronize a directory's entries and propagate OS errors (P1-2).
fn sync_dir(dir: &Path) -> Result<(), SyncError> {
    let f = File::open(dir).map_err(|e| io_err(format!("open dir {}: {e}", dir.display())))?;
    f.sync_all()
        .map_err(|e| io_err(format!("fsync dir {}: {e}", dir.display())))?;
    Ok(())
}

/// Returns `true` when an `io::Error` indicates a transient/operational OS failure
/// rather than missing or structurally corrupt data (P1-4).
fn is_operational_io_error(err: &std::io::Error) -> bool {
    !matches!(
        err.kind(),
        ErrorKind::NotFound | ErrorKind::UnexpectedEof | ErrorKind::InvalidData
    )
}

impl SnapFlatStaging {
    /// Open or resume a staging directory under `root_dir`.
    ///
    /// - Missing manifest or genesis mismatch: wipes stale directory and starts fresh.
    /// - Structurally corrupt manifest or missing/corrupt committed segment: logs warning,
    ///   wipes corrupt staging, and starts fresh.
    /// - Transient/operational I/O error (`PermissionDenied`, `TooManyOpenFiles`, etc.):
    ///   returns `Err` WITHOUT deleting existing staging data (P1-4).
    pub fn open_or_resume(
        root_dir: PathBuf,
        genesis_hash: H256,
    ) -> Result<(Self, Option<StagingProgress>), SyncError> {
        let loaded = match load_manifest(&root_dir)? {
            ManifestLoadOutcome::Missing => None,
            ManifestLoadOutcome::Corrupt(reason) => {
                warn!(
                    path = %root_dir.display(),
                    reason,
                    "Flat staging manifest is structurally corrupt; starting fresh"
                );
                None
            }
            ManifestLoadOutcome::Loaded(manifest) => {
                if manifest.progress.genesis_hash == genesis_hash {
                    Some(manifest)
                } else {
                    warn!(
                        path = %root_dir.display(),
                        "Flat staging manifest belongs to a different genesis; starting fresh"
                    );
                    None
                }
            }
        };

        if let Some(manifest) = loaded {
            match Self::open_from_manifest(root_dir.clone(), &manifest)? {
                Some(staging) => {
                    info!(
                        accounts_complete = manifest.progress.accounts_complete,
                        verified_storage_accounts = manifest.progress.verified_storage_roots.len(),
                        pivot = manifest.progress.pivot_number,
                        "Resuming existing EthrexDB Snap/1 flat staging generation"
                    );
                    return Ok((staging, Some(manifest.progress)));
                }
                None => {
                    warn!(
                        path = %root_dir.display(),
                        "Committed flat staging segment missing or corrupt on resume; discarding staging"
                    );
                }
            }
        }

        if root_dir.exists() {
            fs::remove_dir_all(&root_dir)
                .map_err(|e| io_err(format!("failed to clear stale flat staging: {e}")))?;
        }
        let staging = Self::open_empty(root_dir)?;
        Ok((staging, None))
    }

    /// Open a guaranteed-fresh staging directory (removing any prior contents).
    pub fn open_fresh(root_dir: PathBuf) -> Result<Self, SyncError> {
        if root_dir.exists() {
            fs::remove_dir_all(&root_dir)
                .map_err(|e| io_err(format!("failed to clear flat staging: {e}")))?;
        }
        Self::open_empty(root_dir)
    }

    fn open_empty(root_dir: PathBuf) -> Result<Self, SyncError> {
        let mut account_shards = Vec::with_capacity(SHARD_COUNT);
        let mut storage_shards = Vec::with_capacity(SHARD_COUNT);

        for shard in 0..SHARD_COUNT {
            fs::create_dir_all(account_shard_dir(&root_dir, shard))
                .map_err(|e| io_err(format!("create account shard dir: {e}")))?;
            fs::create_dir_all(storage_shard_dir(&root_dir, shard))
                .map_err(|e| io_err(format!("create storage shard dir: {e}")))?;
            account_shards.push(RwLock::new(AccountShard::default()));
            storage_shards.push(RwLock::new(StorageShard::default()));
        }
        // P1-2 + P1-7: Durably sync newly created staging directories AND staging root's parent.
        sync_dir(&root_dir.join("accounts"))?;
        sync_dir(&root_dir.join("storage"))?;
        sync_dir(&root_dir)?;
        if let Some(parent) = root_dir.parent()
            && !parent.as_os_str().is_empty()
        {
            sync_dir(parent)?;
        }

        let account_shards: [RwLock<AccountShard>; SHARD_COUNT] = account_shards
            .try_into()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let storage_shards: [RwLock<StorageShard>; SHARD_COUNT] = storage_shards
            .try_into()
            .map_err(|_| SyncError::FlatStatePoisoned)?;

        Ok(Self {
            root_dir,
            account_shards,
            storage_shards,
            account_io_locks: std::array::from_fn(|_| Mutex::new(())),
            storage_io_locks: std::array::from_fn(|_| Mutex::new(())),
            retired_committed_files: Mutex::new(Vec::new()),
        })
    }

    /// Reload ONLY the exact committed segment set referenced by `manifest` (P1-1 + P1-3).
    /// Returns `Ok(None)` if any committed segment is missing or structurally corrupt,
    /// and `Err(...)` on transient operational I/O errors (preserving staging on disk).
    fn open_from_manifest(
        root_dir: PathBuf,
        manifest: &LoadedManifest,
    ) -> Result<Option<Self>, SyncError> {
        let mut account_shards = Vec::with_capacity(SHARD_COUNT);
        let mut storage_shards = Vec::with_capacity(SHARD_COUNT);

        for shard in 0..SHARD_COUNT {
            let acct_dir = account_shard_dir(&root_dir, shard);
            let stor_dir = storage_shard_dir(&root_dir, shard);
            fs::create_dir_all(&acct_dir)
                .map_err(|e| io_err(format!("create account shard dir: {e}")))?;
            fs::create_dir_all(&stor_dir)
                .map_err(|e| io_err(format!("create storage shard dir: {e}")))?;

            let mut acct_shard = AccountShard::default();
            let mut active_acct_files = HashSet::new();
            for &(file_id, seq) in &manifest.account_runs[shard] {
                let path = seg_path(&acct_dir, file_id);
                match index_account_run_file(&path, file_id, seq)? {
                    Some(meta) => {
                        active_acct_files.insert(file_id);
                        acct_shard.next_file_id = acct_shard.next_file_id.max(file_id + 1);
                        acct_shard.next_seq = acct_shard.next_seq.max(seq + 1);
                        acct_shard.runs.push(meta);
                    }
                    None => return Ok(None),
                }
            }
            acct_shard.runs.sort_by_key(|r| r.seq);

            let mut stor_shard = StorageShard::default();
            let mut active_stor_files = HashSet::new();
            for &(file_id, seq) in &manifest.storage_runs[shard] {
                let path = seg_path(&stor_dir, file_id);
                match index_storage_run_file(&path, file_id, seq)? {
                    Some(meta) => {
                        active_stor_files.insert(file_id);
                        stor_shard.next_file_id = stor_shard.next_file_id.max(file_id + 1);
                        stor_shard.next_seq = stor_shard.next_seq.max(seq + 1);
                        stor_shard.runs.push(meta);
                    }
                    None => return Ok(None),
                }
            }
            stor_shard.runs.sort_by_key(|r| r.seq);

            // Garbage-collect any unreferenced `.seg` or `.tmp` files outside the committed manifest
            // (so failed unlinks from prior compactions or crashed writes can never resurrect keys).
            cleanup_unreferenced_files(&acct_dir, &active_acct_files)?;
            cleanup_unreferenced_files(&stor_dir, &active_stor_files)?;

            acct_shard.committed_file_ids = active_acct_files;
            stor_shard.committed_file_ids = active_stor_files;

            account_shards.push(RwLock::new(acct_shard));
            storage_shards.push(RwLock::new(stor_shard));
        }

        let account_shards: [RwLock<AccountShard>; SHARD_COUNT] = account_shards
            .try_into()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let storage_shards: [RwLock<StorageShard>; SHARD_COUNT] = storage_shards
            .try_into()
            .map_err(|_| SyncError::FlatStatePoisoned)?;

        Ok(Some(Self {
            root_dir,
            account_shards,
            storage_shards,
            account_io_locks: std::array::from_fn(|_| Mutex::new(())),
            storage_io_locks: std::array::from_fn(|_| Mutex::new(())),
            retired_committed_files: Mutex::new(Vec::new()),
        }))
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Commit a crash-consistent generation manifest (`manifest.bin`) referencing the exact
    /// current durable segment set and `verified_storage_roots` (P1-1 + P1-2 + P1-3 + P1-12).
    ///
    /// Flushes storage overlays BEFORE account overlays and syncs directories before renaming
    /// the manifest so a crash never observes verified roots pointing at unsynced segments.
    pub fn commit_manifest(
        &self,
        genesis_hash: H256,
        accounts_complete: bool,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        verified_storage_roots: &HashMap<H256, H256>,
    ) -> Result<(), SyncError> {
        // Flush storage overlays first, then account overlays (prevents P1-2 stale-slot skew).
        self.flush_all_overlays()?;

        let mut acct_refs: [Vec<(u64, u64)>; SHARD_COUNT] = Default::default();
        let mut stor_refs: [Vec<(u64, u64)>; SHARD_COUNT] = Default::default();
        for shard in 0..SHARD_COUNT {
            sync_dir(&account_shard_dir(&self.root_dir, shard))?;
            sync_dir(&storage_shard_dir(&self.root_dir, shard))?;
            {
                let guard = self.account_shards[shard]
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                acct_refs[shard] = guard.runs.iter().map(|r| (r.file_id, r.seq)).collect();
            }
            {
                let guard = self.storage_shards[shard]
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                stor_refs[shard] = guard.runs.iter().map(|r| (r.file_id, r.seq)).collect();
            }
        }
        sync_dir(&self.root_dir.join("accounts"))?;
        sync_dir(&self.root_dir.join("storage"))?;

        let tmp = self.root_dir.join("manifest.bin.tmp");
        let dst = self.root_dir.join("manifest.bin");
        let mut f = File::create(&tmp).map_err(|e| io_err(format!("create manifest tmp: {e}")))?;
        let mut w = BufWriter::with_capacity(IO_BUF_CAPACITY, &mut f);

        w.write_all(MANIFEST_MAGIC)
            .map_err(|e| io_err(format!("write manifest magic: {e}")))?;
        w.write_all(&SEG_VERSION.to_le_bytes())
            .map_err(|e| io_err(format!("write manifest ver: {e}")))?;
        w.write_all(&genesis_hash.0)
            .map_err(|e| io_err(format!("write manifest genesis: {e}")))?;
        w.write_all(&[u8::from(accounts_complete)])
            .map_err(|e| io_err(format!("write manifest flag: {e}")))?;
        w.write_all(&pivot_number.to_le_bytes())
            .map_err(|e| io_err(format!("write manifest pivot num: {e}")))?;
        w.write_all(&pivot_hash.0)
            .map_err(|e| io_err(format!("write manifest pivot hash: {e}")))?;
        w.write_all(&pivot_state_root.0)
            .map_err(|e| io_err(format!("write manifest pivot root: {e}")))?;

        for runs in &acct_refs {
            w.write_all(&(runs.len() as u32).to_le_bytes())
                .map_err(|e| io_err(format!("write manifest acct run count: {e}")))?;
            for &(file_id, seq) in runs {
                w.write_all(&file_id.to_le_bytes())
                    .map_err(|e| io_err(format!("write manifest acct file_id: {e}")))?;
                w.write_all(&seq.to_le_bytes())
                    .map_err(|e| io_err(format!("write manifest acct seq: {e}")))?;
            }
        }
        for runs in &stor_refs {
            w.write_all(&(runs.len() as u32).to_le_bytes())
                .map_err(|e| io_err(format!("write manifest stor run count: {e}")))?;
            for &(file_id, seq) in runs {
                w.write_all(&file_id.to_le_bytes())
                    .map_err(|e| io_err(format!("write manifest stor file_id: {e}")))?;
                w.write_all(&seq.to_le_bytes())
                    .map_err(|e| io_err(format!("write manifest stor seq: {e}")))?;
            }
        }

        // Stream verified_storage_roots directly without cloning into a temporary Vec (P1-12).
        w.write_all(&(verified_storage_roots.len() as u64).to_le_bytes())
            .map_err(|e| io_err(format!("write manifest verified count: {e}")))?;
        for (acct, root) in verified_storage_roots {
            w.write_all(&acct.0)
                .map_err(|e| io_err(format!("write manifest verified acct: {e}")))?;
            w.write_all(&root.0)
                .map_err(|e| io_err(format!("write manifest verified root: {e}")))?;
        }

        w.write_all(SEG_END_MAGIC)
            .map_err(|e| io_err(format!("write manifest end: {e}")))?;
        w.flush()
            .map_err(|e| io_err(format!("flush manifest tmp: {e}")))?;
        drop(w);
        f.sync_data()
            .map_err(|e| io_err(format!("fsync manifest tmp: {e}")))?;
        fs::rename(&tmp, &dst).map_err(|e| io_err(format!("rename manifest: {e}")))?;
        sync_dir(&self.root_dir)?;

        // P1-1: Replacement manifest is now durable on disk. Update each shard's committed
        // generation set and garbage-collect any compacted files retired from earlier generations.
        for shard in 0..SHARD_COUNT {
            {
                let mut guard = self.account_shards[shard]
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard.committed_file_ids = acct_refs[shard].iter().map(|(id, _)| *id).collect();
            }
            {
                let mut guard = self.storage_shards[shard]
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard.committed_file_ids = stor_refs[shard].iter().map(|(id, _)| *id).collect();
            }
        }
        let to_gc: Vec<PathBuf> = {
            let mut guard = self
                .retired_committed_files
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            std::mem::take(&mut *guard)
        };
        for path in to_gc {
            let _ = fs::remove_file(path);
        }
        Ok(())
    }

    /// Write a batch of verified accounts belonging to `shard` as one sorted segment.
    pub fn write_account_batch(
        &self,
        shard: usize,
        mut entries: Vec<(H256, AccountState)>,
    ) -> Result<(), SyncError> {
        if entries.is_empty() {
            return Ok(());
        }
        let _io_guard = self.account_io_locks[shard]
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        entries.sort_by_key(|a| a.0);
        dedup_keep_last(&mut entries, |a, b| a.0 == b.0);

        let (file_id, seq) = {
            let mut guard = self.account_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let file_id = guard.next_file_id;
            let seq = guard.next_seq;
            guard.next_file_id += 1;
            guard.next_seq += 1;
            (file_id, seq)
        };

        let dir = account_shard_dir(&self.root_dir, shard);
        let meta = write_account_run_file(
            &dir,
            file_id,
            seq,
            entries.into_iter().map(|(k, v)| (k, Some(v))),
        )?;

        let should_compact = {
            let mut guard = self.account_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.runs.push(meta);
            guard.runs.sort_by_key(|r| r.seq);
            guard.runs.len() > MAX_RUNS_PER_SHARD
        };
        if should_compact {
            self.compact_account_shard_locked(shard)?;
        }
        Ok(())
    }

    /// Write a batch of verified storage slots belonging to `shard` as one sorted segment.
    pub fn write_storage_batch(
        &self,
        shard: usize,
        mut entries: Vec<(H256, H256, U256)>,
    ) -> Result<(), SyncError> {
        if entries.is_empty() {
            return Ok(());
        }
        let _io_guard = self.storage_io_locks[shard]
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        dedup_keep_last(&mut entries, |a, b| a.0 == b.0 && a.1 == b.1);

        let (file_id, seq) = {
            let mut guard = self.storage_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let file_id = guard.next_file_id;
            let seq = guard.next_seq;
            guard.next_file_id += 1;
            guard.next_seq += 1;
            (file_id, seq)
        };

        let dir = storage_shard_dir(&self.root_dir, shard);
        let meta = write_storage_run_file(
            &dir,
            file_id,
            seq,
            entries.into_iter().map(|(a, s, v)| (a, s, Some(v))),
        )?;

        let should_compact = {
            let mut guard = self.storage_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.runs.push(meta);
            guard.runs.sort_by_key(|r| r.seq);
            guard.runs.len() > MAX_RUNS_PER_SHARD
        };
        if should_compact {
            self.compact_storage_shard_locked(shard)?;
        }
        Ok(())
    }

    /// Point lookup of a live account across overlay and on-disk runs.
    pub fn get_account(&self, account_hash: H256) -> Result<Option<AccountState>, SyncError> {
        let shard = shard_for_account(account_hash);
        let guard = self.account_shards[shard]
            .read()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        if let Some(entry) = guard.overlay.get(&account_hash) {
            return Ok(*entry);
        }
        for run in guard.runs.iter().rev() {
            if account_hash < run.min_key || account_hash > run.max_key {
                continue;
            }
            if let Some(found) = lookup_account_in_run(run, account_hash)? {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// Returns `true` if `account_hash` currently has at least one staged storage slot.
    pub fn has_any_staged_slots(&self, account_hash: H256) -> Result<bool, SyncError> {
        let shard = shard_for_account(account_hash);
        let mut iter = self.open_storage_account_range(
            shard,
            account_hash,
            H256::zero(),
            H256::repeat_byte(0xff),
        )?;
        match iter.next() {
            Some(Ok(_)) => Ok(true),
            Some(Err(e)) => Err(e),
            None => Ok(false),
        }
    }

    /// Upsert a healed account into the shard overlay (flushing to disk if oversized).
    pub fn upsert_account(&self, account_hash: H256, state: AccountState) -> Result<(), SyncError> {
        let shard = shard_for_account(account_hash);
        let needs_flush = {
            let mut guard = self.account_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.overlay.insert(account_hash, Some(state));
            guard.overlay.len() >= ACCOUNT_OVERLAY_FLUSH_LIMIT
        };
        if needs_flush {
            self.flush_account_overlay(shard)?;
        }
        Ok(())
    }

    /// Stream-delete every live account in inclusive `[lo, hi]` except optional `keep`
    /// in bounded memory chunks (P1-8), invoking `on_deleted` per chunk so even a 100M-account
    /// deletion stays O(1) RAM.
    pub fn delete_account_range(
        &self,
        lo: H256,
        hi: H256,
        keep: Option<H256>,
        mut on_deleted: impl FnMut(H256) -> Result<(), SyncError>,
    ) -> Result<u64, SyncError> {
        if lo > hi {
            return Ok(0);
        }
        let first_shard = shard_for_account(lo);
        let last_shard = shard_for_account(hi);
        let mut total_deleted = 0u64;
        for shard in first_shard..=last_shard {
            let iter = self.open_account_shard_range(shard, lo, hi)?;
            let mut chunk = Vec::with_capacity(DELETE_STREAM_BATCH_SIZE);
            for item in iter {
                let (acct, _) = item?;
                if keep == Some(acct) {
                    continue;
                }
                chunk.push(acct);
                if chunk.len() >= DELETE_STREAM_BATCH_SIZE {
                    let batch = std::mem::take(&mut chunk);
                    self.tombstone_account_chunk(shard, &batch)?;
                    for del in batch {
                        on_deleted(del)?;
                        total_deleted += 1;
                    }
                }
            }
            if !chunk.is_empty() {
                self.tombstone_account_chunk(shard, &chunk)?;
                for del in chunk {
                    on_deleted(del)?;
                    total_deleted += 1;
                }
            }
        }
        Ok(total_deleted)
    }

    fn tombstone_account_chunk(&self, shard: usize, keys: &[H256]) -> Result<(), SyncError> {
        let needs_flush = {
            let mut guard = self.account_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            for &key in keys {
                guard.overlay.insert(key, None);
            }
            guard.overlay.len() >= ACCOUNT_OVERLAY_FLUSH_LIMIT
        };
        if needs_flush {
            self.flush_account_overlay(shard)?;
        }
        Ok(())
    }

    /// Upsert a healed storage slot into the shard overlay.
    pub fn upsert_slot(
        &self,
        account_hash: H256,
        slot_hash: H256,
        value: U256,
    ) -> Result<(), SyncError> {
        let shard = shard_for_account(account_hash);
        let entry = if value.is_zero() { None } else { Some(value) };
        let needs_flush = {
            let mut guard = self.storage_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.overlay.insert((account_hash, slot_hash), entry);
            guard.overlay.len() >= STORAGE_OVERLAY_FLUSH_LIMIT
        };
        if needs_flush {
            self.flush_storage_overlay(shard)?;
        }
        Ok(())
    }

    /// Stream-delete every live storage slot for `account_hash` in inclusive `[slot_lo, slot_hi]`
    /// except optional `keep`, flushing in bounded chunks so large deletions stay O(1) RAM (P1-9).
    pub fn delete_slot_range(
        &self,
        account_hash: H256,
        slot_lo: H256,
        slot_hi: H256,
        keep: Option<H256>,
    ) -> Result<(), SyncError> {
        if slot_lo > slot_hi {
            return Ok(());
        }
        let shard = shard_for_account(account_hash);
        let iter = self.open_storage_account_range(shard, account_hash, slot_lo, slot_hi)?;
        let mut chunk = Vec::with_capacity(DELETE_STREAM_BATCH_SIZE);
        for item in iter {
            let (slot, _) = item?;
            if keep == Some(slot) {
                continue;
            }
            chunk.push(slot);
            if chunk.len() >= DELETE_STREAM_BATCH_SIZE {
                self.tombstone_storage_chunk(shard, account_hash, std::mem::take(&mut chunk))?;
            }
        }
        if !chunk.is_empty() {
            self.tombstone_storage_chunk(shard, account_hash, chunk)?;
        }
        Ok(())
    }

    fn tombstone_storage_chunk(
        &self,
        shard: usize,
        account_hash: H256,
        slots: Vec<H256>,
    ) -> Result<(), SyncError> {
        let needs_flush = {
            let mut guard = self.storage_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            for slot in slots {
                guard.overlay.insert((account_hash, slot), None);
            }
            guard.overlay.len() >= STORAGE_OVERLAY_FLUSH_LIMIT
        };
        if needs_flush {
            self.flush_storage_overlay(shard)?;
        }
        Ok(())
    }

    /// Delete all staged storage slots for `account_hash`.
    pub fn clear_account_storage(&self, account_hash: H256) -> Result<(), SyncError> {
        self.delete_slot_range(account_hash, H256::zero(), H256::repeat_byte(0xff), None)
    }

    /// Clear any previously staged storage slots for `account_hash` and flush the shard's
    /// tombstone overlay so a subsequent complete storage-range write (`write_storage_batch`)
    /// cleanly replaces the account without stale slots surviving or overlay tombstones
    /// masking the newly written slots (P1-2).
    pub fn clear_account_storage_for_replacement(
        &self,
        account_hash: H256,
    ) -> Result<(), SyncError> {
        if !self.has_any_staged_slots(account_hash)? {
            return Ok(());
        }
        let shard = shard_for_account(account_hash);
        self.clear_account_storage(account_hash)?;
        self.flush_storage_overlay(shard)?;
        Ok(())
    }

    /// Scan all live storage slots for `account_hash` in inclusive `[slot_lo, slot_hi]`
    /// in strictly ascending `slot_hash` order.
    #[cfg(test)]
    pub fn scan_slots_range(
        &self,
        account_hash: H256,
        slot_lo: H256,
        slot_hi: H256,
    ) -> Result<Vec<(H256, U256)>, SyncError> {
        if slot_lo > slot_hi {
            return Ok(Vec::new());
        }
        let shard = shard_for_account(account_hash);
        let iter = self.open_storage_account_range(shard, account_hash, slot_lo, slot_hi)?;
        let mut out = Vec::new();
        for item in iter {
            out.push(item?);
        }
        Ok(out)
    }

    /// Flush all in-memory overlays to sorted segments (storage overlays BEFORE account overlays
    /// so storage tombstones are always durable before updated account roots — P1-2).
    pub fn flush_all_overlays(&self) -> Result<(), SyncError> {
        for shard in 0..SHARD_COUNT {
            self.flush_storage_overlay(shard)?;
        }
        for shard in 0..SHARD_COUNT {
            self.flush_account_overlay(shard)?;
        }
        Ok(())
    }

    fn flush_account_overlay(&self, shard: usize) -> Result<(), SyncError> {
        let _io_guard = self.account_io_locks[shard]
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let (overlay, file_id, seq) = {
            let mut guard = self.account_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if guard.overlay.is_empty() {
                return Ok(());
            }
            let overlay = std::mem::take(&mut guard.overlay);
            let file_id = guard.next_file_id;
            let seq = guard.next_seq;
            guard.next_file_id += 1;
            guard.next_seq += 1;
            (overlay, file_id, seq)
        };
        let dir = account_shard_dir(&self.root_dir, shard);
        let meta = write_account_run_file(&dir, file_id, seq, overlay.into_iter())?;
        let should_compact = {
            let mut guard = self.account_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.runs.push(meta);
            guard.runs.sort_by_key(|r| r.seq);
            guard.runs.len() > MAX_RUNS_PER_SHARD
        };
        if should_compact {
            self.compact_account_shard_locked(shard)?;
        }
        Ok(())
    }

    fn flush_storage_overlay(&self, shard: usize) -> Result<(), SyncError> {
        let _io_guard = self.storage_io_locks[shard]
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let (overlay, file_id, seq) = {
            let mut guard = self.storage_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if guard.overlay.is_empty() {
                return Ok(());
            }
            let overlay = std::mem::take(&mut guard.overlay);
            let file_id = guard.next_file_id;
            let seq = guard.next_seq;
            guard.next_file_id += 1;
            guard.next_seq += 1;
            (overlay, file_id, seq)
        };
        let dir = storage_shard_dir(&self.root_dir, shard);
        let meta = write_storage_run_file(
            &dir,
            file_id,
            seq,
            overlay.into_iter().map(|((a, s), v)| (a, s, v)),
        )?;
        let should_compact = {
            let mut guard = self.storage_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.runs.push(meta);
            guard.runs.sort_by_key(|r| r.seq);
            guard.runs.len() > MAX_RUNS_PER_SHARD
        };
        if should_compact {
            self.compact_storage_shard_locked(shard)?;
        }
        Ok(())
    }

    /// Size-tiered contiguous compaction for an account shard (P1-10 + P1-3).
    ///
    /// Selects a contiguous window `[start..=end]` of same-tier (or smallest-bytes) runs
    /// so accumulated multi-GB runs are NOT rewritten on every flush, assigns `logical_seq =
    /// runs[end].seq`, and preserves tombstones whenever older runs (`start > 0`) remain.
    fn compact_account_shard_locked(&self, shard: usize) -> Result<(), SyncError> {
        loop {
            let (window, start_idx, new_file_id) = {
                let mut guard = self.account_shards[shard]
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                if guard.runs.len() <= MAX_RUNS_PER_SHARD {
                    return Ok(());
                }
                let sizes: Vec<u64> = guard.runs.iter().map(|r| r.size_bytes).collect();
                let (s, e) = pick_tiered_compaction_window(&sizes);
                let file_id = guard.next_file_id;
                guard.next_file_id += 1;
                (guard.runs[s..=e].to_vec(), s, file_id)
            };

            let keep_tombstones = start_idx > 0;
            let logical_seq = window.last().map_or(0, |r| r.seq);
            let mut merged = AccountMergeIter::from_runs(
                &window,
                None,
                H256::zero(),
                H256::repeat_byte(0xff),
                keep_tombstones,
            )?;

            let old_file_ids: HashSet<u64> = window.iter().map(|r| r.file_id).collect();
            let old_entries: Vec<(u64, PathBuf)> =
                window.into_iter().map(|r| (r.file_id, r.path)).collect();
            let dir = account_shard_dir(&self.root_dir, shard);
            let new_meta =
                write_account_run_file_fallible_opt(&dir, new_file_id, logical_seq, &mut merged)?;

            let mut defer_unlink = Vec::new();
            let mut immediate_unlink = Vec::new();
            {
                let mut guard = self.account_shards[shard]
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard.runs.retain(|r| !old_file_ids.contains(&r.file_id));
                if let Some(meta) = new_meta {
                    guard.runs.push(meta);
                    guard.runs.sort_by_key(|r| r.seq);
                }
                for (fid, path) in old_entries {
                    if guard.committed_file_ids.contains(&fid) {
                        defer_unlink.push(path);
                    } else {
                        immediate_unlink.push(path);
                    }
                }
            }
            if !defer_unlink.is_empty() {
                self.retired_committed_files
                    .lock()
                    .map_err(|_| SyncError::FlatStatePoisoned)?
                    .extend(defer_unlink);
            }
            for p in immediate_unlink {
                let _ = fs::remove_file(p);
            }
        }
    }

    /// Size-tiered contiguous compaction for a storage shard (P1-10 + P1-3).
    fn compact_storage_shard_locked(&self, shard: usize) -> Result<(), SyncError> {
        loop {
            let (window, start_idx, new_file_id) = {
                let mut guard = self.storage_shards[shard]
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                if guard.runs.len() <= MAX_RUNS_PER_SHARD {
                    return Ok(());
                }
                let sizes: Vec<u64> = guard.runs.iter().map(|r| r.size_bytes).collect();
                let (s, e) = pick_tiered_compaction_window(&sizes);
                let file_id = guard.next_file_id;
                guard.next_file_id += 1;
                (guard.runs[s..=e].to_vec(), s, file_id)
            };

            let keep_tombstones = start_idx > 0;
            let logical_seq = window.last().map_or(0, |r| r.seq);
            let mut merged = StorageMergeIter::from_runs(
                &window,
                None,
                (H256::zero(), H256::zero()),
                (H256::repeat_byte(0xff), H256::repeat_byte(0xff)),
                keep_tombstones,
            )?;

            let old_file_ids: HashSet<u64> = window.iter().map(|r| r.file_id).collect();
            let old_entries: Vec<(u64, PathBuf)> =
                window.into_iter().map(|r| (r.file_id, r.path)).collect();
            let dir = storage_shard_dir(&self.root_dir, shard);
            let new_meta =
                write_storage_run_file_fallible_opt(&dir, new_file_id, logical_seq, &mut merged)?;

            let mut defer_unlink = Vec::new();
            let mut immediate_unlink = Vec::new();
            {
                let mut guard = self.storage_shards[shard]
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard.runs.retain(|r| !old_file_ids.contains(&r.file_id));
                if let Some(meta) = new_meta {
                    guard.runs.push(meta);
                    guard.runs.sort_by_key(|r| r.seq);
                }
                for (fid, path) in old_entries {
                    if guard.committed_file_ids.contains(&fid) {
                        defer_unlink.push(path);
                    } else {
                        immediate_unlink.push(path);
                    }
                }
            }
            if !defer_unlink.is_empty() {
                self.retired_committed_files
                    .lock()
                    .map_err(|_| SyncError::FlatStatePoisoned)?
                    .extend(defer_unlink);
            }
            for p in immediate_unlink {
                let _ = fs::remove_file(p);
            }
        }
    }

    fn open_account_shard_range(
        &self,
        shard: usize,
        lo: H256,
        hi: H256,
    ) -> Result<LiveAccountIter, SyncError> {
        let guard = self.account_shards[shard]
            .read()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let overlay_slice: Vec<(H256, Option<AccountState>)> = guard
            .overlay
            .range(lo..=hi)
            .map(|(k, v)| (*k, *v))
            .collect();
        let inner = AccountMergeIter::from_runs(&guard.runs, Some(overlay_slice), lo, hi, false)?;
        Ok(LiveAccountIter { inner })
    }

    fn open_storage_account_range(
        &self,
        shard: usize,
        account_hash: H256,
        slot_lo: H256,
        slot_hi: H256,
    ) -> Result<AccountSlotMergeIter, SyncError> {
        let guard = self.storage_shards[shard]
            .read()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let lo = (account_hash, slot_lo);
        let hi = (account_hash, slot_hi);
        let overlay_slice: Vec<(H256, H256, Option<U256>)> = guard
            .overlay
            .range(lo..=hi)
            .map(|((a, s), v)| (*a, *s, *v))
            .collect();
        let inner = StorageMergeIter::from_runs(&guard.runs, Some(overlay_slice), lo, hi, false)?;
        Ok(AccountSlotMergeIter { inner })
    }

    /// Build a parallel 16-shard streaming MPT hash index over all staged accounts.
    pub fn build_account_hash_index(
        &self,
        max_cache_depth: usize,
    ) -> Result<(H256, FlatAccountHashIndex), SyncError> {
        let shard_results: Vec<SubtrieHashResult> = (0..SHARD_COUNT)
            .into_par_iter()
            .map(|shard| {
                let base = Nibbles::from_hex(vec![shard as u8]);
                let iter =
                    self.open_account_shard_range(shard, H256::zero(), H256::repeat_byte(0xff))?;
                let mut rlp_iter = iter.map(|res| {
                    res.map(|(k, acct)| {
                        let nib = Nibbles::from_bytes(&k.0).slice(1, 65);
                        (nib, acct.encode_to_vec())
                    })
                });
                hash_sorted_subtrie_stream(&mut rlp_iter, &base, max_cache_depth)
            })
            .collect();

        let mut non_empty: Vec<(u8, Node)> = Vec::new();
        let mut cached: HashMap<Nibbles, H256> = HashMap::new();
        for (shard, res) in shard_results.into_iter().enumerate() {
            if let Some((node, shard_map)) = res? {
                cached.extend(shard_map);
                non_empty.push((shard as u8, node));
            }
        }

        let root_hash = match non_empty.len() {
            0 => *EMPTY_TRIE_HASH,
            1 => {
                let Some((shard_nib, mut node)) = non_empty.pop() else {
                    return Ok((
                        *EMPTY_TRIE_HASH,
                        FlatAccountHashIndex::empty(max_cache_depth),
                    ));
                };
                let shard_path = Nibbles::from_hex(vec![shard_nib]);
                let mut buf = Vec::with_capacity(512);
                match &mut node {
                    Node::Branch(branch) => {
                        let child_hash = branch.compute_hash_no_alloc(&mut buf, &NativeCrypto);
                        if max_cache_depth >= 1 {
                            cached.insert(shard_path, child_hash.finalize(&NativeCrypto));
                        }
                        let ext = ExtensionNode {
                            prefix: Nibbles::from_hex(vec![shard_nib]),
                            child: child_hash.into(),
                        };
                        let root = ext
                            .compute_hash_no_alloc(&mut buf, &NativeCrypto)
                            .finalize(&NativeCrypto);
                        cached.insert(Nibbles::default(), root);
                        root
                    }
                    Node::Extension(ext) => {
                        cached.remove(&shard_path);
                        ext.prefix.prepend(shard_nib);
                        let root = ext
                            .compute_hash_no_alloc(&mut buf, &NativeCrypto)
                            .finalize(&NativeCrypto);
                        cached.insert(Nibbles::default(), root);
                        root
                    }
                    Node::Leaf(leaf) => {
                        cached.remove(&shard_path);
                        leaf.partial.prepend(shard_nib);
                        let root = leaf
                            .compute_hash_no_alloc(&mut buf, &NativeCrypto)
                            .finalize(&NativeCrypto);
                        cached.insert(Nibbles::default(), root);
                        root
                    }
                }
            }
            _ => {
                let mut root_branch = BranchNode {
                    choices: BranchNode::EMPTY_CHOICES,
                    value: vec![],
                };
                let mut buf = Vec::with_capacity(512);
                for (shard_nib, node) in non_empty {
                    let child_hash = node.compute_hash_no_alloc(&mut buf, &NativeCrypto);
                    if max_cache_depth >= 1 {
                        cached.insert(
                            Nibbles::from_hex(vec![shard_nib]),
                            child_hash.finalize(&NativeCrypto),
                        );
                    }
                    root_branch.choices[shard_nib as usize] = child_hash.into();
                }
                let root = root_branch
                    .compute_hash_no_alloc(&mut buf, &NativeCrypto)
                    .finalize(&NativeCrypto);
                cached.insert(Nibbles::default(), root);
                root
            }
        };

        Ok((
            root_hash,
            FlatAccountHashIndex {
                max_depth: max_cache_depth,
                cached,
                dirty_prefixes: HashSet::new(),
            },
        ))
    }

    /// Build a per-contract storage MPT hash index in one streaming sequential pass.
    #[cfg(test)]
    pub fn build_storage_hash_index(
        &self,
        account_hash: H256,
        max_cache_depth: usize,
    ) -> Result<(H256, FlatStorageHashIndex), SyncError> {
        match self.build_storage_hash_index_until(account_hash, max_cache_depth, u64::MAX, None)? {
            StorageIndexBuildOutcome::Ready(root, idx) => Ok((root, idx)),
            _ => Err(io_err("unbounded storage hash index build interrupted")),
        }
    }

    /// Build a per-contract storage MPT hash index, checking both `staleness_timestamp` and
    /// optional `prep_deadline` every 4,096 raw merge steps (including tombstones and shadowed
    /// duplicates) so indexing a massive or heavily-deleted contract cannot overrun either the
    /// pivot window or the wave preparation budget (P1-3 / P1-6 / P1-9).
    pub fn build_storage_hash_index_until(
        &self,
        account_hash: H256,
        max_cache_depth: usize,
        staleness_timestamp: u64,
        prep_deadline: Option<Instant>,
    ) -> Result<StorageIndexBuildOutcome, SyncError> {
        let shard = shard_for_account(account_hash);
        let mut iter = self.open_storage_account_range(
            shard,
            account_hash,
            H256::zero(),
            H256::repeat_byte(0xff),
        )?;
        let mut ops = 0usize;
        let mut hit_stale = false;
        let mut hit_prep_budget = false;
        let mut rlp_iter = std::iter::from_fn(|| {
            match iter.next_until(staleness_timestamp, prep_deadline, &mut ops)? {
                Ok(StorageStep::Item(slot_hash, val)) => {
                    let nib = Nibbles::from_bytes(&slot_hash.0);
                    Some(Ok((nib, val.encode_to_vec())))
                }
                Ok(StorageStep::Stale) => {
                    hit_stale = true;
                    None
                }
                Ok(StorageStep::PrepBudgetExceeded) => {
                    hit_prep_budget = true;
                    None
                }
                Err(e) => Some(Err(e)),
            }
        });
        let base = Nibbles::default();
        let built = hash_sorted_subtrie_stream(&mut rlp_iter, &base, max_cache_depth)?;
        if hit_stale {
            return Ok(StorageIndexBuildOutcome::Stale);
        }
        if hit_prep_budget {
            return Ok(StorageIndexBuildOutcome::PrepBudgetExceeded);
        }
        let Some((node, mut cached)) = built else {
            return Ok(StorageIndexBuildOutcome::Ready(
                *EMPTY_TRIE_HASH,
                FlatStorageHashIndex {
                    max_depth: max_cache_depth,
                    cached: HashMap::new(),
                    dirty_prefixes: HashSet::new(),
                },
            ));
        };
        let mut buf = Vec::with_capacity(512);
        let root = node
            .compute_hash_no_alloc(&mut buf, &NativeCrypto)
            .finalize(&NativeCrypto);
        cached.insert(Nibbles::default(), root);
        Ok(StorageIndexBuildOutcome::Ready(
            root,
            FlatStorageHashIndex {
                max_depth: max_cache_depth,
                cached,
                dirty_prefixes: HashSet::new(),
            },
        ))
    }

    /// Stream-compute the exact MPT hash of the account subtrie rooted at `path` in O(1) RAM (P1-8).
    pub fn compute_account_subtrie_hash(&self, path: &Nibbles) -> Result<Option<H256>, SyncError> {
        let (lo, hi) = nibble_prefix_range(path);
        let prefix_len = path.len();
        let mut rlp_iter = self.iter_accounts_range(lo, hi).map(move |res| {
            res.map(|(k, acct)| {
                let suffix = Nibbles::from_bytes(&k.0).slice(prefix_len, 65);
                (suffix, acct.encode_to_vec())
            })
        });
        let Some((node, _)) = hash_sorted_subtrie_stream(&mut rlp_iter, path, 0)? else {
            return Ok(None);
        };
        let mut buf = Vec::with_capacity(512);
        Ok(Some(
            node.compute_hash_no_alloc(&mut buf, &NativeCrypto)
                .finalize(&NativeCrypto),
        ))
    }

    /// Stream-compute the exact MPT hash of `account_hash`'s storage subtrie rooted at
    /// `storage_path` in O(1) RAM (P1-8).
    pub fn compute_storage_subtrie_hash(
        &self,
        account_hash: H256,
        storage_path: &Nibbles,
    ) -> Result<Option<H256>, SyncError> {
        let (lo, hi) = nibble_prefix_range(storage_path);
        let shard = shard_for_account(account_hash);
        let prefix_len = storage_path.len();
        let iter = self.open_storage_account_range(shard, account_hash, lo, hi)?;
        let mut rlp_iter = iter.map(move |res| {
            res.map(|(s, val)| {
                let suffix = Nibbles::from_bytes(&s.0).slice(prefix_len, 65);
                (suffix, val.encode_to_vec())
            })
        });
        let Some((node, _)) = hash_sorted_subtrie_stream(&mut rlp_iter, storage_path, 0)? else {
            return Ok(None);
        };
        let mut buf = Vec::with_capacity(512);
        Ok(Some(
            node.compute_hash_no_alloc(&mut buf, &NativeCrypto)
                .finalize(&NativeCrypto),
        ))
    }

    /// Iterate all staged live accounts in strictly ascending `H256` order across all 16 shards,
    /// keeping only one shard's run handles open at a time.
    pub fn iter_all_accounts(&self) -> AllAccountsIter<'_> {
        self.iter_accounts_range(H256::zero(), H256::repeat_byte(0xff))
    }

    /// Iterate staged live accounts in inclusive `[lo, hi]` in strictly ascending order,
    /// opening one shard at a time (O(1) RAM).
    pub fn iter_accounts_range(&self, lo: H256, hi: H256) -> AllAccountsIter<'_> {
        if lo > hi {
            return AllAccountsIter {
                staging: self,
                lo,
                hi,
                next_shard: SHARD_COUNT,
                end_shard: SHARD_COUNT,
                current: None,
            };
        }
        AllAccountsIter {
            staging: self,
            lo,
            hi,
            next_shard: shard_for_account(lo),
            end_shard: shard_for_account(hi) + 1,
            current: None,
        }
    }

    /// Stream staged flat state directly into `target_store`'s EthrexDB Format v6 bulk builder
    /// (`bulk_load_inline_merkle_v2_staged_pivot`) in a single bounded-memory pass, enforcing
    /// release-mode bytecode completeness before activating `ethrexdb.dat`.
    pub fn ingest_into_ethrexdb_v6(
        &self,
        target_store: &Store,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
    ) -> Result<H256, SyncError> {
        self.flush_all_overlays()?;
        for shard in 0..SHARD_COUNT {
            {
                let _io = self.account_io_locks[shard]
                    .lock()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                self.compact_account_shard_locked(shard)?;
            }
            {
                let _io = self.storage_io_locks[shard]
                    .lock()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                self.compact_storage_shard_locked(shard)?;
            }
        }

        let opener = StagingSlotOpener::new(self);
        let accounts: BulkAccountIter<'_> = Box::new(self.iter_all_accounts().map(|res| {
            let (acct_hash, account) = res.map_err(|e| store_io_err(e.to_string()))?;
            if account.code_hash != *EMPTY_KECCAK_HASH
                && !target_store.has_account_code(account.code_hash)?
            {
                return Err(StoreError::Custom(format!(
                    "missing bytecode {:x} for account {:x} before pivot activation",
                    account.code_hash, acct_hash
                )));
            }
            Ok((acct_hash, account))
        }));

        let computed = match target_store.bulk_load_inline_merkle_v2_staged_pivot(
            pivot_number,
            pivot_hash,
            Some(pivot_state_root),
            true,
            accounts,
            &opener,
        ) {
            Ok(root) => root,
            Err(StoreError::StateRootMismatch(roots)) => {
                return Err(SyncError::StateRootMismatch(roots.0, roots.1));
            }
            Err(err) => return Err(SyncError::Store(err)),
        };
        if computed != pivot_state_root {
            return Err(SyncError::StateRootMismatch(pivot_state_root, computed));
        }
        Ok(computed)
    }

    /// Remove the entire staging directory from disk under the persistent cycle barrier so
    /// external future cancellation can never detach directory deletion into the next cycle (P1-1).
    pub async fn destroy(self) -> Result<(), SyncError> {
        let dir = self.root_dir.clone();
        let barrier = crate::sync::snap_cycle_barrier(dir.parent().unwrap_or(&dir));
        let destroy_guard = barrier.read_owned().await;
        drop(self);
        tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
            let _guard = destroy_guard;
            if dir.exists() {
                fs::remove_dir_all(&dir)
                    .map_err(|e| io_err(format!("remove flat staging dir: {e}")))?;
            }
            Ok(())
        })
        .await??;
        Ok(())
    }

    /// Total number of on-disk bytes currently occupied by the staging directory.
    pub fn disk_usage_bytes(&self) -> u64 {
        dir_size_bytes(&self.root_dir)
    }
}

/// Cached upper-depth MPT hashes for flat account healing.
#[derive(Debug, Default)]
pub struct FlatAccountHashIndex {
    max_depth: usize,
    cached: HashMap<Nibbles, H256>,
    dirty_prefixes: HashSet<Nibbles>,
}

impl FlatAccountHashIndex {
    pub fn empty(max_depth: usize) -> Self {
        Self {
            max_depth,
            cached: HashMap::new(),
            dirty_prefixes: HashSet::new(),
        }
    }

    pub fn invalidate_prefix(&mut self, path: &Nibbles) {
        let cap = path.len().min(self.max_depth);
        for d in 0..=cap {
            self.dirty_prefixes.insert(path.slice(0, d));
        }
    }

    pub fn invalidate_key(&mut self, key: H256) {
        let nib = Nibbles::from_bytes(&key.0);
        self.invalidate_prefix(&nib);
    }

    /// Returns `true` iff the local flat account subtrie at `path` hashes to `expected_hash`.
    ///
    /// For dirty shallow prefixes (`len < 3`), returns `Ok(false)` immediately so healing
    /// fetches the single authenticated node and descends rather than rescanning millions of
    /// accounts (P1-8). Deeper dirty prefixes stream directly in O(1) RAM.
    pub fn matches_subtree(
        &self,
        staging: &SnapFlatStaging,
        path: &Nibbles,
        expected_hash: H256,
    ) -> Result<bool, SyncError> {
        if path.len() <= self.max_depth {
            if self.dirty_prefixes.contains(path) {
                if path.len() < 3 {
                    return Ok(false);
                }
            } else {
                if let Some(&h) = self.cached.get(path) {
                    return Ok(h == expected_hash);
                }
                if path.len() < 3 {
                    return Ok(false);
                }
            }
        }
        Ok(staging.compute_account_subtrie_hash(path)? == Some(expected_hash))
    }
}

/// Cached upper-depth MPT hashes for a single contract's flat storage healing.
#[derive(Debug, Default)]
pub struct FlatStorageHashIndex {
    max_depth: usize,
    cached: HashMap<Nibbles, H256>,
    dirty_prefixes: HashSet<Nibbles>,
}

impl FlatStorageHashIndex {
    pub fn invalidate_prefix(&mut self, path: &Nibbles) {
        let cap = path.len().min(self.max_depth);
        for d in 0..=cap {
            self.dirty_prefixes.insert(path.slice(0, d));
        }
    }

    pub fn invalidate_key(&mut self, slot_hash: H256) {
        let nib = Nibbles::from_bytes(&slot_hash.0);
        self.invalidate_prefix(&nib);
    }

    pub fn matches_subtree(
        &self,
        staging: &SnapFlatStaging,
        account_hash: H256,
        storage_path: &Nibbles,
        expected_hash: H256,
    ) -> Result<bool, SyncError> {
        if storage_path.len() <= self.max_depth {
            if self.dirty_prefixes.contains(storage_path) {
                if storage_path.len() < 2 {
                    return Ok(false);
                }
            } else {
                if let Some(&h) = self.cached.get(storage_path) {
                    return Ok(h == expected_hash);
                }
                if storage_path.len() < 2 {
                    return Ok(false);
                }
            }
        }
        Ok(
            staging.compute_storage_subtrie_hash(account_hash, storage_path)?
                == Some(expected_hash),
        )
    }
}

/// Streaming iterator across staged account shards in strictly ascending `H256` order.
pub struct AllAccountsIter<'a> {
    staging: &'a SnapFlatStaging,
    lo: H256,
    hi: H256,
    next_shard: usize,
    end_shard: usize,
    current: Option<LiveAccountIter>,
}

impl Iterator for AllAccountsIter<'_> {
    type Item = Result<(H256, AccountState), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(iter) = self.current.as_mut() {
                if let Some(item) = iter.next() {
                    return Some(item);
                }
                self.current = None;
            }
            if self.next_shard >= self.end_shard {
                return None;
            }
            let shard = self.next_shard;
            self.next_shard += 1;
            match self
                .staging
                .open_account_shard_range(shard, self.lo, self.hi)
            {
                Ok(iter) => self.current = Some(iter),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

struct OpenStorageRun {
    meta: StorageRunMeta,
    reader: BufReader<File>,
    pos: u64,
    data_end: u64,
    /// Currently buffered head record `(account_hash, slot_hash, value_opt)` at or ahead of cursor.
    peeked: Option<(H256, H256, Option<U256>)>,
    /// Last `target` passed to `position_at` (used to distinguish monotonic advances from rewinds).
    last_target: Option<H256>,
}

impl OpenStorageRun {
    fn open(meta: StorageRunMeta) -> Result<Self, StoreError> {
        let mut file = File::open(&meta.path)
            .map_err(|e| store_io_err(format!("open storage run {}: {e}", meta.path.display())))?;
        let data_end = file
            .metadata()
            .map_err(|e| store_io_err(format!("stat storage run: {e}")))?
            .len()
            .saturating_sub(SEG_FOOTER_LEN);
        file.seek(SeekFrom::Start(SEG_HEADER_LEN))
            .map_err(|e| store_io_err(format!("seek storage run start: {e}")))?;
        let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
        let mut pos = SEG_HEADER_LEN;
        let peeked = read_storage_record(&mut reader, &mut pos, data_end)
            .map_err(|e| store_io_err(e.to_string()))?;
        Ok(Self {
            meta,
            reader,
            pos,
            data_end,
            peeked,
            last_target: None,
        })
    }

    fn advance(&mut self) -> Result<Option<(H256, H256, Option<U256>)>, StoreError> {
        let out = self.peeked.take();
        if out.is_some() {
            self.peeked = read_storage_record(&mut self.reader, &mut self.pos, self.data_end)
                .map_err(|e| store_io_err(e.to_string()))?;
        }
        Ok(out)
    }

    /// Position this open reader at the first record with `account_hash >= target` (P1-11).
    ///
    /// On strictly ascending `target`:
    /// - If `self.peeked` is already `> target` (or `None` at EOF), immediately returns `Ok(false)`
    ///   with ZERO seeks (because `target` has no entries in this run!).
    /// - Otherwise advances sequentially through the buffered reader with zero `open`/`seek` calls.
    ///
    /// Only rewinds via `sparse_index` when `target <= last_target` (pass 2 of a >4,096-slot
    /// contract or an out-of-order lookup).
    fn position_at(&mut self, target: H256) -> Result<bool, StoreError> {
        if target < self.meta.min_account || target > self.meta.max_account {
            return Ok(false);
        }
        let is_rewind = self.last_target.is_some_and(|prev| target <= prev);
        self.last_target = Some(target);

        if is_rewind {
            let offset = seek_offset_for_storage(&self.meta.sparse_index, (target, H256::zero()));
            self.reader
                .seek(SeekFrom::Start(offset))
                .map_err(|e| store_io_err(format!("rewind storage run: {e}")))?;
            self.pos = offset;
            self.peeked = read_storage_record(&mut self.reader, &mut self.pos, self.data_end)
                .map_err(|e| store_io_err(e.to_string()))?;
        } else {
            match self.peeked {
                None => return Ok(false),
                Some((acct, _, _)) if acct > target => return Ok(false),
                _ => {}
            }
        }

        while let Some((acct, _, _)) = self.peeked {
            if acct < target {
                self.peeked = read_storage_record(&mut self.reader, &mut self.pos, self.data_end)
                    .map_err(|e| store_io_err(e.to_string()))?;
            } else {
                break;
            }
        }
        Ok(self.peeked.is_some_and(|(acct, _, _)| acct == target))
    }
}

struct ActiveShardCursor {
    shard: usize,
    runs: Vec<OpenStorageRun>,
}

impl ActiveShardCursor {
    fn open(staging: &SnapFlatStaging, shard: usize) -> Result<Self, StoreError> {
        let metas = {
            let guard = staging.storage_shards[shard]
                .read()
                .map_err(|_| store_io_err("storage shard lock poisoned"))?;
            guard.runs.clone()
        };
        let mut runs = Vec::with_capacity(metas.len());
        for meta in metas {
            runs.push(OpenStorageRun::open(meta)?);
        }
        Ok(Self { shard, runs })
    }
}

/// Streaming `FlatStateSlotOpener` over `SnapFlatStaging`.
///
/// Keeps one shard's `BufReader<File>` handles open across all contracts in that shard
/// with zero backwards seeks for absent accounts (P1-11), closes shard `s` immediately
/// when `account_hash` advances to `s + 1`, and supports 2-pass rewinds on large
/// (>4,096-slot) contracts via `sparse_index`.
pub struct StagingSlotOpener<'a> {
    staging: &'a SnapFlatStaging,
    active_shard: RefCell<Option<ActiveShardCursor>>,
}

impl<'a> StagingSlotOpener<'a> {
    pub fn new(staging: &'a SnapFlatStaging) -> Self {
        Self {
            staging,
            active_shard: RefCell::new(None),
        }
    }
}

struct ActiveAccountSlotIter<'a> {
    opener: &'a StagingSlotOpener<'a>,
    cursor: Option<ActiveShardCursor>,
    account_hash: H256,
    overlay: std::vec::IntoIter<(H256, Option<U256>)>,
    heap: BinaryHeap<SlotMergeEntry>,
    failed: bool,
}

struct SlotMergeEntry {
    slot: H256,
    seq: u64,
    source_idx: usize,
    value: Option<U256>,
}

impl PartialEq for SlotMergeEntry {
    fn eq(&self, other: &Self) -> bool {
        self.slot == other.slot && self.seq == other.seq
    }
}

impl Eq for SlotMergeEntry {}

impl PartialOrd for SlotMergeEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SlotMergeEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .slot
            .cmp(&self.slot)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl Drop for ActiveAccountSlotIter<'_> {
    fn drop(&mut self) {
        if let Some(cursor) = self.cursor.take() {
            let mut slot = self.opener.active_shard.borrow_mut();
            if slot.is_none() {
                *slot = Some(cursor);
            }
        }
    }
}

impl ActiveAccountSlotIter<'_> {
    fn refill(&mut self, source_idx: usize) -> Result<(), StoreError> {
        if source_idx == usize::MAX {
            if let Some((slot, val)) = self.overlay.next() {
                self.heap.push(SlotMergeEntry {
                    slot,
                    seq: u64::MAX,
                    source_idx: usize::MAX,
                    value: val,
                });
            }
            return Ok(());
        }
        if let Some(cursor) = self.cursor.as_mut() {
            let run = &mut cursor.runs[source_idx];
            if run.peeked.is_some_and(|(a, _, _)| a == self.account_hash)
                && let Some((_, slot, val)) = run.advance()?
            {
                self.heap.push(SlotMergeEntry {
                    slot,
                    seq: run.meta.seq,
                    source_idx,
                    value: val,
                });
            }
        }
        Ok(())
    }
}

impl Iterator for ActiveAccountSlotIter<'_> {
    type Item = Result<(H256, U256), StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.slot == winner.slot) {
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if let Some(val) = winner.value {
                return Some(Ok((winner.slot, val)));
            }
        }
    }
}

impl FlatStateSlotOpener for StagingSlotOpener<'_> {
    fn open_slots<'a>(&'a self, account_hash: H256) -> Result<BulkSlotIter<'a>, StoreError> {
        let shard = shard_for_account(account_hash);
        let mut cursor = {
            let existing = self.active_shard.borrow_mut().take();
            match existing {
                Some(c) if c.shard == shard => c,
                _ => ActiveShardCursor::open(self.staging, shard)?,
            }
        };

        let mut heap = BinaryHeap::new();
        for (idx, run) in cursor.runs.iter_mut().enumerate() {
            if run.position_at(account_hash)?
                && let Some((_, slot, val)) = run.advance()?
            {
                heap.push(SlotMergeEntry {
                    slot,
                    seq: run.meta.seq,
                    source_idx: idx,
                    value: val,
                });
            }
        }

        let lo = (account_hash, H256::zero());
        let hi = (account_hash, H256::repeat_byte(0xff));
        let overlay_vec: Vec<(H256, Option<U256>)> = {
            let guard = self.staging.storage_shards[shard]
                .read()
                .map_err(|_| store_io_err("storage shard lock poisoned"))?;
            if guard.overlay.is_empty() {
                Vec::new()
            } else {
                guard
                    .overlay
                    .range(lo..=hi)
                    .map(|((_, s), v)| (*s, *v))
                    .collect()
            }
        };
        let mut overlay = overlay_vec.into_iter();
        if let Some((slot, val)) = overlay.next() {
            heap.push(SlotMergeEntry {
                slot,
                seq: u64::MAX,
                source_idx: usize::MAX,
                value: val,
            });
        }

        Ok(Box::new(ActiveAccountSlotIter {
            opener: self,
            cursor: Some(cursor),
            account_hash,
            overlay,
            heap,
            failed: false,
        }))
    }
}

// =============================================================================
// SIZE-TIERED COMPACTION WINDOW SELECTION (P1-10)
// =============================================================================

fn size_tier(size_bytes: u64) -> u8 {
    if size_bytes < 16 * 1024 * 1024 {
        0
    } else if size_bytes < 64 * 1024 * 1024 {
        1
    } else if size_bytes < 256 * 1024 * 1024 {
        2
    } else if size_bytes < 1024 * 1024 * 1024 {
        3
    } else if size_bytes < 4 * 1024 * 1024 * 1024 {
        4
    } else {
        5
    }
}

/// Pick a contiguous window `(start, end)` (inclusive) of at least `TIER_COMPACT_MIN_RUNS`
/// runs to merge without rewriting large already-compacted lower-index runs.
fn pick_tiered_compaction_window(sizes: &[u64]) -> (usize, usize) {
    let n = sizes.len();
    if n <= TIER_COMPACT_MIN_RUNS {
        return (0, n.saturating_sub(1));
    }
    // Prefer the lowest size tier that has a contiguous run of >= TIER_COMPACT_MIN_RUNS segments.
    for target_tier in 0..=5u8 {
        let mut i = 0;
        while i < n {
            if size_tier(sizes[i]) <= target_tier {
                let start = i;
                while i < n && size_tier(sizes[i]) <= target_tier {
                    i += 1;
                }
                if i - start >= TIER_COMPACT_MIN_RUNS {
                    return (start, i - 1);
                }
            } else {
                i += 1;
            }
        }
    }
    // Fallback: pick the minimum-byte contiguous window of size TIER_COMPACT_MIN_RUNS.
    let mut best = (0usize, TIER_COMPACT_MIN_RUNS - 1);
    let mut cur_sum: u64 = sizes[..TIER_COMPACT_MIN_RUNS].iter().sum();
    let mut best_sum = cur_sum;
    for start in 1..=(n - TIER_COMPACT_MIN_RUNS) {
        cur_sum = cur_sum - sizes[start - 1] + sizes[start + TIER_COMPACT_MIN_RUNS - 1];
        if cur_sum < best_sum {
            best_sum = cur_sum;
            best = (start, start + TIER_COMPACT_MIN_RUNS - 1);
        }
    }
    best
}

// =============================================================================
// STREAMING BOTTOM-UP SORTED MPT HASHER (ZERO DISK WRITES)
// =============================================================================

#[derive(Debug, Default)]
struct HashStackFrame {
    path: Nibbles,
    branch: BranchNode,
}

type SubtrieHashResult = Result<Option<(Node, HashMap<Nibbles, H256>)>, SyncError>;

#[allow(clippy::large_enum_variant)]
enum HashCenterElem {
    Branch(BranchNode),
    Leaf(Vec<u8>),
}

struct HashCenter {
    path: Nibbles,
    elem: HashCenterElem,
}

fn hash_is_child(key: &Nibbles, parent: &HashStackFrame) -> bool {
    key.count_prefix(&parent.path) == parent.path.len()
}

fn hash_create_parent(current: &HashCenter, next_path: &Nibbles) -> HashStackFrame {
    let prefix = current.path.slice(0, current.path.count_prefix(next_path));
    HashStackFrame {
        path: prefix,
        branch: BranchNode {
            choices: BranchNode::EMPTY_CHOICES,
            value: vec![],
        },
    }
}

fn attach_to_parent(
    current: HashCenter,
    parent: &mut HashStackFrame,
    base_path: &Nibbles,
    max_cache_depth: usize,
    cached: &mut HashMap<Nibbles, H256>,
    buf: &mut Vec<u8>,
) -> Result<(Nibbles, Node), SyncError> {
    let mut rel = current.path.clone();
    rel.skip_prefix(&parent.path);
    let Some(index) = rel.next() else {
        return Err(SyncError::FileSystem(
            "duplicate or unsorted key in flat staging hash builder".into(),
        ));
    };
    let top_rel_path = parent.path.append_new(index);
    let node: Node = match current.elem {
        HashCenterElem::Branch(branch) => {
            if rel.is_empty() {
                branch.into()
            } else {
                let child_hash = branch.compute_hash_no_alloc(buf, &NativeCrypto);
                let branch_full = base_path.concat(&current.path);
                if branch_full.len() <= max_cache_depth {
                    cached.insert(branch_full, child_hash.finalize(&NativeCrypto));
                }
                ExtensionNode {
                    prefix: rel,
                    child: child_hash.into(),
                }
                .into()
            }
        }
        HashCenterElem::Leaf(value) => LeafNode {
            partial: rel,
            value,
        }
        .into(),
    };
    let node_hash = node.compute_hash_no_alloc(buf, &NativeCrypto);
    let full_top = base_path.concat(&top_rel_path);
    if full_top.len() <= max_cache_depth {
        cached.insert(full_top, node_hash.finalize(&NativeCrypto));
    }
    parent.branch.choices[index as usize] = node_hash.into();
    Ok((top_rel_path, node))
}

fn hash_sorted_subtrie_stream<I>(
    iter: &mut I,
    base_path: &Nibbles,
    max_cache_depth: usize,
) -> SubtrieHashResult
where
    I: Iterator<Item = Result<(Nibbles, Vec<u8>), SyncError>>,
{
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    let (first_path, first_val) = first?;
    let mut cached = HashMap::new();
    let mut buf = Vec::with_capacity(512);

    if first_path.is_empty() || first_path.as_ref() == [16] {
        let leaf: Node = LeafNode {
            partial: first_path,
            value: first_val,
        }
        .into();
        if base_path.len() <= max_cache_depth {
            let h = leaf
                .compute_hash_no_alloc(&mut buf, &NativeCrypto)
                .finalize(&NativeCrypto);
            cached.insert(base_path.clone(), h);
        }
        return Ok(Some((leaf, cached)));
    }

    let mut stack: Vec<HashStackFrame> = Vec::with_capacity(64);
    let mut current_parent = HashStackFrame::default();
    let mut current_node = HashCenter {
        path: first_path,
        elem: HashCenterElem::Leaf(first_val),
    };

    for next_res in iter {
        let (next_path, next_val) = next_res?;

        while !hash_is_child(&next_path, &current_parent) {
            let _ = attach_to_parent(
                current_node,
                &mut current_parent,
                base_path,
                max_cache_depth,
                &mut cached,
                &mut buf,
            )?;
            let completed = HashCenter {
                path: current_parent.path,
                elem: HashCenterElem::Branch(current_parent.branch),
            };
            current_parent = stack.pop().ok_or_else(|| {
                SyncError::FileSystem("flat staging hash builder stack underflow".into())
            })?;
            current_node = completed;
        }

        if current_node.path.count_prefix(&current_parent.path)
            == current_node.path.count_prefix(&next_path)
        {
            let _ = attach_to_parent(
                current_node,
                &mut current_parent,
                base_path,
                max_cache_depth,
                &mut cached,
                &mut buf,
            )?;
        } else {
            let mut new_parent = hash_create_parent(&current_node, &next_path);
            let _ = attach_to_parent(
                current_node,
                &mut new_parent,
                base_path,
                max_cache_depth,
                &mut cached,
                &mut buf,
            )?;
            stack.push(current_parent);
            current_parent = new_parent;
        }

        current_node = HashCenter {
            path: next_path,
            elem: HashCenterElem::Leaf(next_val),
        };
    }

    let mut last_attached = attach_to_parent(
        current_node,
        &mut current_parent,
        base_path,
        max_cache_depth,
        &mut cached,
        &mut buf,
    )?;
    while let Some(mut parent_node) = stack.pop() {
        last_attached = attach_to_parent(
            HashCenter {
                path: current_parent.path,
                elem: HashCenterElem::Branch(current_parent.branch),
            },
            &mut parent_node,
            base_path,
            max_cache_depth,
            &mut cached,
            &mut buf,
        )?;
        current_parent = parent_node;
    }

    let valid_count = current_parent
        .branch
        .choices
        .iter()
        .filter(|c| c.is_valid())
        .count();

    let root_node: Node = if valid_count == 1 {
        let Some((index, child)) = current_parent
            .branch
            .choices
            .into_iter()
            .enumerate()
            .find(|(_, c)| c.is_valid())
        else {
            return Err(SyncError::FileSystem(
                "missing single valid child in hash builder".into(),
            ));
        };
        let (last_rel_path, mut last_node) = last_attached;
        let last_full = base_path.concat(&last_rel_path);
        match &mut last_node {
            Node::Branch(_) => ExtensionNode {
                prefix: Nibbles::from_hex(vec![index as u8]),
                child,
            }
            .into(),
            Node::Extension(ext) => {
                cached.remove(&last_full);
                ext.prefix.prepend(index as u8);
                last_node
            }
            Node::Leaf(leaf) => {
                cached.remove(&last_full);
                leaf.partial.prepend(index as u8);
                last_node
            }
        }
    } else {
        current_parent.branch.into()
    };

    if base_path.len() <= max_cache_depth {
        let h = root_node
            .compute_hash_no_alloc(&mut buf, &NativeCrypto)
            .finalize(&NativeCrypto);
        cached.insert(base_path.clone(), h);
    }

    Ok(Some((root_node, cached)))
}

// =============================================================================
// MANIFEST & SEGMENT FILE I/O + K-WAY MERGE ITERATORS
// =============================================================================

fn account_shard_dir(root: &Path, shard: usize) -> PathBuf {
    root.join("accounts").join(format!("shard_{shard:02x}"))
}

fn storage_shard_dir(root: &Path, shard: usize) -> PathBuf {
    root.join("storage").join(format!("shard_{shard:02x}"))
}

fn seg_path(dir: &Path, file_id: u64) -> PathBuf {
    dir.join(format!("run_{file_id:06}.seg"))
}

fn parse_file_id(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("run_")?.strip_suffix(".seg")?;
    stem.parse().ok()
}

fn cleanup_unreferenced_files(dir: &Path, active: &HashSet<u64>) -> Result<(), SyncError> {
    let entries = fs::read_dir(dir).map_err(|e| io_err(format!("read shard dir: {e}")))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| io_err(format!("read shard dir entry: {e}")))?;
        let p = entry.path();
        if p.extension().is_some_and(|ext| ext == "tmp") {
            let _ = fs::remove_file(&p);
            continue;
        }
        if let Some(fid) = parse_file_id(&p)
            && !active.contains(&fid)
        {
            let _ = fs::remove_file(&p);
        }
    }
    Ok(())
}

fn load_manifest(root: &Path) -> Result<ManifestLoadOutcome, SyncError> {
    let path = root.join("manifest.bin");
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ManifestLoadOutcome::Missing),
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("open flat staging manifest: {e}")));
        }
        Err(e) => return Ok(ManifestLoadOutcome::Corrupt(e.to_string())),
    };

    let mut r = BufReader::with_capacity(IO_BUF_CAPACITY, file);
    let mut read_bytes = |buf: &mut [u8]| -> Result<Option<()>, SyncError> {
        match r.read_exact(buf) {
            Ok(()) => Ok(Some(())),
            Err(e) if is_operational_io_error(&e) => {
                Err(io_err(format!("read flat staging manifest: {e}")))
            }
            Err(_) => Ok(None),
        }
    };

    let mut hdr = [0u8; 117];
    if read_bytes(&mut hdr)?.is_none() {
        return Ok(ManifestLoadOutcome::Corrupt("truncated header".into()));
    }
    if &hdr[..8] != MANIFEST_MAGIC {
        return Ok(ManifestLoadOutcome::Corrupt("magic mismatch".into()));
    }
    let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if ver != SEG_VERSION {
        return Ok(ManifestLoadOutcome::Corrupt(format!(
            "unsupported manifest version {ver}"
        )));
    }
    let genesis_hash = H256::from_slice(&hdr[12..44]);
    let accounts_complete = hdr[44] != 0;
    let pivot_number = u64::from_le_bytes([
        hdr[45], hdr[46], hdr[47], hdr[48], hdr[49], hdr[50], hdr[51], hdr[52],
    ]);
    let pivot_hash = H256::from_slice(&hdr[53..85]);
    let pivot_state_root = H256::from_slice(&hdr[85..117]);

    let mut account_runs: [Vec<(u64, u64)>; SHARD_COUNT] = Default::default();
    let mut storage_runs: [Vec<(u64, u64)>; SHARD_COUNT] = Default::default();
    let mut u32_buf = [0u8; 4];
    let mut pair16 = [0u8; 16];

    for runs in &mut account_runs {
        if read_bytes(&mut u32_buf)?.is_none() {
            return Ok(ManifestLoadOutcome::Corrupt("truncated acct count".into()));
        }
        let n = u32::from_le_bytes(u32_buf) as usize;
        if n > 10_000 {
            return Ok(ManifestLoadOutcome::Corrupt("excessive acct runs".into()));
        }
        runs.reserve(n);
        for _ in 0..n {
            if read_bytes(&mut pair16)?.is_none() {
                return Ok(ManifestLoadOutcome::Corrupt("truncated acct entry".into()));
            }
            let fid = u64::from_le_bytes(pair16[0..8].try_into().unwrap_or([0; 8]));
            let seq = u64::from_le_bytes(pair16[8..16].try_into().unwrap_or([0; 8]));
            runs.push((fid, seq));
        }
    }
    for runs in &mut storage_runs {
        if read_bytes(&mut u32_buf)?.is_none() {
            return Ok(ManifestLoadOutcome::Corrupt("truncated stor count".into()));
        }
        let n = u32::from_le_bytes(u32_buf) as usize;
        if n > 10_000 {
            return Ok(ManifestLoadOutcome::Corrupt("excessive stor runs".into()));
        }
        runs.reserve(n);
        for _ in 0..n {
            if read_bytes(&mut pair16)?.is_none() {
                return Ok(ManifestLoadOutcome::Corrupt("truncated stor entry".into()));
            }
            let fid = u64::from_le_bytes(pair16[0..8].try_into().unwrap_or([0; 8]));
            let seq = u64::from_le_bytes(pair16[8..16].try_into().unwrap_or([0; 8]));
            runs.push((fid, seq));
        }
    }

    let mut u64_buf = [0u8; 8];
    if read_bytes(&mut u64_buf)?.is_none() {
        return Ok(ManifestLoadOutcome::Corrupt(
            "truncated verified count".into(),
        ));
    }
    let verified_count = u64::from_le_bytes(u64_buf) as usize;
    let mut verified_storage_roots = HashMap::with_capacity(verified_count.min(1_048_576));
    let mut pair64 = [0u8; 64];
    for _ in 0..verified_count {
        if read_bytes(&mut pair64)?.is_none() {
            return Ok(ManifestLoadOutcome::Corrupt(
                "truncated verified entry".into(),
            ));
        }
        verified_storage_roots.insert(
            H256::from_slice(&pair64[..32]),
            H256::from_slice(&pair64[32..64]),
        );
    }

    let mut end = [0u8; 8];
    if read_bytes(&mut end)?.is_none() || &end != SEG_END_MAGIC {
        return Ok(ManifestLoadOutcome::Corrupt("footer magic mismatch".into()));
    }

    Ok(ManifestLoadOutcome::Loaded(Box::new(LoadedManifest {
        progress: StagingProgress {
            genesis_hash,
            accounts_complete,
            pivot_number,
            pivot_hash,
            pivot_state_root,
            verified_storage_roots,
        },
        account_runs,
        storage_runs,
    })))
}

fn dedup_keep_last<T>(items: &mut Vec<T>, same_key: impl Fn(&T, &T) -> bool) {
    let len = items.len();
    if len <= 1 {
        return;
    }
    let mut write_idx = 0usize;
    for read_idx in 0..len {
        if read_idx + 1 < len && same_key(&items[read_idx], &items[read_idx + 1]) {
            continue;
        }
        if write_idx != read_idx {
            items.swap(write_idx, read_idx);
        }
        write_idx += 1;
    }
    items.truncate(write_idx);
}

fn write_seg_header(w: &mut BufWriter<File>, magic: &[u8; 8]) -> Result<(), SyncError> {
    w.write_all(magic)
        .map_err(|e| io_err(format!("write segment magic: {e}")))?;
    w.write_all(&SEG_VERSION.to_le_bytes())
        .map_err(|e| io_err(format!("write segment version: {e}")))?;
    Ok(())
}

fn write_seg_footer(w: &mut BufWriter<File>, count: u64) -> Result<(), SyncError> {
    w.write_all(&count.to_le_bytes())
        .map_err(|e| io_err(format!("write segment count: {e}")))?;
    w.write_all(SEG_END_MAGIC)
        .map_err(|e| io_err(format!("write segment end magic: {e}")))?;
    w.flush()
        .map_err(|e| io_err(format!("flush segment file: {e}")))?;
    Ok(())
}

/// Validates framing of an existing segment. Returns `Ok(None)` if structurally corrupt,
/// or `Err` on operational I/O failure (P1-4).
fn validate_seg_framing(
    file: &mut File,
    expected_magic: &[u8; 8],
) -> Result<Option<(u64, u64, u64)>, SyncError> {
    let file_len = file
        .metadata()
        .map_err(|e| io_err(format!("stat segment: {e}")))?
        .len();
    if file_len < SEG_HEADER_LEN + SEG_FOOTER_LEN {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| io_err(format!("seek header: {e}")))?;
    let mut hdr = [0u8; 12];
    match file.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read header: {e}")));
        }
        Err(_) => return Ok(None),
    }
    if &hdr[..8] != expected_magic {
        return Ok(None);
    }
    let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if ver != SEG_VERSION {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-(SEG_FOOTER_LEN as i64)))
        .map_err(|e| io_err(format!("seek footer: {e}")))?;
    let mut ftr = [0u8; 16];
    match file.read_exact(&mut ftr) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read footer: {e}")));
        }
        Err(_) => return Ok(None),
    }
    if &ftr[8..16] != SEG_END_MAGIC {
        return Ok(None);
    }
    let count = u64::from_le_bytes([
        ftr[0], ftr[1], ftr[2], ftr[3], ftr[4], ftr[5], ftr[6], ftr[7],
    ]);
    let data_end = file_len - SEG_FOOTER_LEN;
    Ok(Some((count, data_end, file_len)))
}

fn write_account_run_file(
    dir: &Path,
    file_id: u64,
    seq: u64,
    entries: impl Iterator<Item = (H256, Option<AccountState>)>,
) -> Result<AccountRunMeta, SyncError> {
    let mut wrapped = entries.map(Ok);
    write_account_run_file_fallible_opt(dir, file_id, seq, &mut wrapped)?
        .ok_or_else(|| io_err("attempted to write empty account run"))
}

fn write_account_run_file_fallible_opt(
    dir: &Path,
    file_id: u64,
    seq: u64,
    entries: &mut dyn Iterator<Item = Result<(H256, Option<AccountState>), SyncError>>,
) -> Result<Option<AccountRunMeta>, SyncError> {
    let tmp_path = dir.join(format!("run_{file_id:06}.seg.tmp"));
    let final_path = seg_path(dir, file_id);
    let file = File::create(&tmp_path).map_err(|e| io_err(format!("create account seg: {e}")))?;
    let mut w = BufWriter::with_capacity(IO_BUF_CAPACITY, file);
    write_seg_header(&mut w, ACCOUNT_SEG_MAGIC)?;

    let mut offset: u64 = SEG_HEADER_LEN;
    let mut count: u64 = 0;
    let mut min_key = H256::repeat_byte(0xff);
    let mut max_key = H256::zero();
    let mut sparse_index = Vec::new();
    let mut rec_buf = [0u8; 137];

    for item in entries {
        let (key, state_opt) = item?;
        if count == 0 {
            min_key = key;
        }
        max_key = key;
        if (count as usize).is_multiple_of(SPARSE_INDEX_STRIDE) {
            sparse_index.push((key, offset));
        }
        match state_opt {
            Some(st) => {
                rec_buf[0] = 1;
                rec_buf[1..33].copy_from_slice(&key.0);
                rec_buf[33..41].copy_from_slice(&st.nonce.to_be_bytes());
                rec_buf[41..73].copy_from_slice(&st.balance.to_big_endian());
                rec_buf[73..105].copy_from_slice(&st.storage_root.0);
                rec_buf[105..137].copy_from_slice(&st.code_hash.0);
                w.write_all(&rec_buf)
                    .map_err(|e| io_err(format!("write account rec: {e}")))?;
                offset += 137;
            }
            None => {
                rec_buf[0] = 0;
                rec_buf[1..33].copy_from_slice(&key.0);
                w.write_all(&rec_buf[..33])
                    .map_err(|e| io_err(format!("write account tombstone: {e}")))?;
                offset += 33;
            }
        }
        count += 1;
    }

    if count == 0 {
        drop(w);
        let _ = fs::remove_file(&tmp_path);
        return Ok(None);
    }

    write_seg_footer(&mut w, count)?;
    let file = w
        .into_inner()
        .map_err(|e| io_err(format!("flush account seg: {}", e.error())))?;
    file.sync_data()
        .map_err(|e| io_err(format!("fsync account seg: {e}")))?;
    drop(file);
    fs::rename(&tmp_path, &final_path).map_err(|e| io_err(format!("rename account seg: {e}")))?;
    sync_dir(dir)?;
    let size_bytes = offset + SEG_FOOTER_LEN;

    Ok(Some(AccountRunMeta {
        file_id,
        seq,
        path: final_path,
        size_bytes,
        min_key,
        max_key,
        sparse_index,
    }))
}

/// Distinguishes structural segment corruption from operational OS I/O errors (P1-3).
enum SegReadError {
    Corrupt(String),
    Io(std::io::Error),
}

impl From<SegReadError> for SyncError {
    fn from(err: SegReadError) -> Self {
        match err {
            SegReadError::Corrupt(msg) => io_err(msg),
            SegReadError::Io(e) => io_err(format!("segment I/O error: {e}")),
        }
    }
}

fn read_account_record_checked(
    reader: &mut BufReader<File>,
    pos: &mut u64,
    data_end: u64,
) -> Result<Option<(H256, Option<AccountState>)>, SegReadError> {
    if *pos >= data_end {
        return Ok(None);
    }
    if data_end - *pos < 33 {
        return Err(SegReadError::Corrupt(
            "truncated account record header".into(),
        ));
    }
    let mut head = [0u8; 33];
    reader.read_exact(&mut head).map_err(|e| {
        if is_operational_io_error(&e) {
            SegReadError::Io(e)
        } else {
            SegReadError::Corrupt(format!("account header read: {e}"))
        }
    })?;
    *pos += 33;
    let key = H256::from_slice(&head[1..33]);
    match head[0] {
        0 => Ok(Some((key, None))),
        1 => {
            if data_end - *pos < 104 {
                return Err(SegReadError::Corrupt(
                    "truncated account record body".into(),
                ));
            }
            let mut body = [0u8; 104];
            reader.read_exact(&mut body).map_err(|e| {
                if is_operational_io_error(&e) {
                    SegReadError::Io(e)
                } else {
                    SegReadError::Corrupt(format!("account body read: {e}"))
                }
            })?;
            *pos += 104;
            let nonce = u64::from_be_bytes([
                body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
            ]);
            let balance = U256::from_big_endian(&body[8..40]);
            let storage_root = H256::from_slice(&body[40..72]);
            let code_hash = H256::from_slice(&body[72..104]);
            Ok(Some((
                key,
                Some(AccountState {
                    nonce,
                    balance,
                    storage_root,
                    code_hash,
                }),
            )))
        }
        tag => Err(SegReadError::Corrupt(format!(
            "invalid account record tag {tag}"
        ))),
    }
}

fn read_account_record(
    reader: &mut BufReader<File>,
    pos: &mut u64,
    data_end: u64,
) -> Result<Option<(H256, Option<AccountState>)>, SyncError> {
    read_account_record_checked(reader, pos, data_end).map_err(SyncError::from)
}

fn index_account_run_file(
    path: &Path,
    file_id: u64,
    seq: u64,
) -> Result<Option<AccountRunMeta>, SyncError> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("open account seg: {e}")));
        }
        Err(_) => return Ok(None),
    };
    let Some((expected_count, data_end, size_bytes)) =
        validate_seg_framing(&mut file, ACCOUNT_SEG_MAGIC)?
    else {
        return Ok(None);
    };
    if expected_count == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(SEG_HEADER_LEN))
        .map_err(|e| io_err(format!("seek account data: {e}")))?;
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
    let mut pos = SEG_HEADER_LEN;
    let mut count = 0u64;
    let mut min_key = H256::repeat_byte(0xff);
    let mut max_key = H256::zero();
    let mut prev_key: Option<H256> = None;
    let mut sparse_index = Vec::new();

    while pos < data_end {
        let rec_offset = pos;
        let rec = match read_account_record_checked(&mut reader, &mut pos, data_end) {
            Ok(r) => r,
            Err(SegReadError::Corrupt(_)) => return Ok(None),
            Err(SegReadError::Io(e)) => return Err(io_err(format!("read account seg: {e}"))),
        };
        let Some((key, _)) = rec else {
            break;
        };
        // P2-2: Reject non-strictly-increasing keys so corrupt checkpoints rebuild cleanly.
        if prev_key.is_some_and(|prev| key <= prev) {
            return Ok(None);
        }
        prev_key = Some(key);
        if count == 0 {
            min_key = key;
        }
        max_key = key;
        if (count as usize).is_multiple_of(SPARSE_INDEX_STRIDE) {
            sparse_index.push((key, rec_offset));
        }
        count += 1;
    }
    if count != expected_count || pos != data_end {
        return Ok(None);
    }
    Ok(Some(AccountRunMeta {
        file_id,
        seq,
        path: path.to_path_buf(),
        size_bytes,
        min_key,
        max_key,
        sparse_index,
    }))
}

fn lookup_account_in_run(
    run: &AccountRunMeta,
    target: H256,
) -> Result<Option<Option<AccountState>>, SyncError> {
    let mut file = File::open(&run.path).map_err(|e| io_err(format!("open account run: {e}")))?;
    let data_end = file
        .metadata()
        .map_err(|e| io_err(format!("stat account run: {e}")))?
        .len()
        .saturating_sub(SEG_FOOTER_LEN);
    let start_offset = seek_offset_for_account(&run.sparse_index, target);
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|e| io_err(format!("seek account run: {e}")))?;
    let mut reader = BufReader::with_capacity(16 * 1024, file);
    let mut pos = start_offset;
    while let Some((key, val)) = read_account_record(&mut reader, &mut pos, data_end)? {
        if key == target {
            return Ok(Some(val));
        }
        if key > target {
            break;
        }
    }
    Ok(None)
}

fn seek_offset_for_account(index: &[(H256, u64)], target: H256) -> u64 {
    if index.is_empty() {
        return SEG_HEADER_LEN;
    }
    let idx = index.partition_point(|(k, _)| *k <= target);
    if idx == 0 {
        index[0].1
    } else {
        index[idx - 1].1
    }
}

#[inline]
fn encode_u256_minimal_be(val: U256, out: &mut [u8; 32]) -> usize {
    if val.is_zero() {
        return 0;
    }
    let full = val.to_big_endian();
    let first_nz = full.iter().position(|&b| b != 0).unwrap_or(32);
    let len = 32 - first_nz;
    out[..len].copy_from_slice(&full[first_nz..]);
    len
}

fn write_storage_run_file(
    dir: &Path,
    file_id: u64,
    seq: u64,
    entries: impl Iterator<Item = (H256, H256, Option<U256>)>,
) -> Result<StorageRunMeta, SyncError> {
    let mut wrapped = entries.map(Ok);
    write_storage_run_file_fallible_opt(dir, file_id, seq, &mut wrapped)?
        .ok_or_else(|| io_err("attempted to write empty storage run"))
}

fn write_storage_run_file_fallible_opt(
    dir: &Path,
    file_id: u64,
    seq: u64,
    entries: &mut dyn Iterator<Item = Result<(H256, H256, Option<U256>), SyncError>>,
) -> Result<Option<StorageRunMeta>, SyncError> {
    let tmp_path = dir.join(format!("run_{file_id:06}.seg.tmp"));
    let final_path = seg_path(dir, file_id);
    let file = File::create(&tmp_path).map_err(|e| io_err(format!("create storage seg: {e}")))?;
    let mut w = BufWriter::with_capacity(IO_BUF_CAPACITY, file);
    write_seg_header(&mut w, STORAGE_SEG_MAGIC)?;

    let mut offset: u64 = SEG_HEADER_LEN;
    let mut count: u64 = 0;
    let mut min_account = H256::repeat_byte(0xff);
    let mut max_account = H256::zero();
    let mut sparse_index = Vec::new();
    let mut val_buf = [0u8; 32];
    let mut rec_head = [0u8; 65];

    for item in entries {
        let (acct, slot, val_opt) = item?;
        if count == 0 {
            min_account = acct;
        }
        max_account = acct;
        if (count as usize).is_multiple_of(SPARSE_INDEX_STRIDE) {
            sparse_index.push((acct, slot, offset));
        }
        rec_head[..32].copy_from_slice(&acct.0);
        rec_head[32..64].copy_from_slice(&slot.0);
        let vlen = match val_opt {
            Some(v) => encode_u256_minimal_be(v, &mut val_buf),
            None => 0,
        };
        rec_head[64] = vlen as u8;
        w.write_all(&rec_head)
            .map_err(|e| io_err(format!("write storage rec head: {e}")))?;
        if vlen > 0 {
            w.write_all(&val_buf[..vlen])
                .map_err(|e| io_err(format!("write storage rec val: {e}")))?;
        }
        offset += 65 + vlen as u64;
        count += 1;
    }

    if count == 0 {
        drop(w);
        let _ = fs::remove_file(&tmp_path);
        return Ok(None);
    }

    write_seg_footer(&mut w, count)?;
    let file = w
        .into_inner()
        .map_err(|e| io_err(format!("flush storage seg: {}", e.error())))?;
    file.sync_data()
        .map_err(|e| io_err(format!("fsync storage seg: {e}")))?;
    drop(file);
    fs::rename(&tmp_path, &final_path).map_err(|e| io_err(format!("rename storage seg: {e}")))?;
    sync_dir(dir)?;
    let size_bytes = offset + SEG_FOOTER_LEN;

    Ok(Some(StorageRunMeta {
        file_id,
        seq,
        path: final_path,
        size_bytes,
        min_account,
        max_account,
        sparse_index,
    }))
}

fn read_storage_record_checked(
    reader: &mut BufReader<File>,
    pos: &mut u64,
    data_end: u64,
) -> Result<Option<(H256, H256, Option<U256>)>, SegReadError> {
    if *pos >= data_end {
        return Ok(None);
    }
    if data_end - *pos < 65 {
        return Err(SegReadError::Corrupt(
            "truncated storage record header".into(),
        ));
    }
    let mut head = [0u8; 65];
    reader.read_exact(&mut head).map_err(|e| {
        if is_operational_io_error(&e) {
            SegReadError::Io(e)
        } else {
            SegReadError::Corrupt(format!("storage rec head read: {e}"))
        }
    })?;
    *pos += 65;
    let acct = H256::from_slice(&head[..32]);
    let slot = H256::from_slice(&head[32..64]);
    let vlen = head[64] as usize;
    if vlen > 32 {
        return Err(SegReadError::Corrupt(format!(
            "invalid storage value length {vlen}"
        )));
    }
    if vlen == 0 {
        return Ok(Some((acct, slot, None)));
    }
    if data_end - *pos < vlen as u64 {
        return Err(SegReadError::Corrupt(
            "truncated storage record value".into(),
        ));
    }
    let mut vbuf = [0u8; 32];
    reader.read_exact(&mut vbuf[..vlen]).map_err(|e| {
        if is_operational_io_error(&e) {
            SegReadError::Io(e)
        } else {
            SegReadError::Corrupt(format!("storage rec val read: {e}"))
        }
    })?;
    *pos += vlen as u64;
    Ok(Some((
        acct,
        slot,
        Some(U256::from_big_endian(&vbuf[..vlen])),
    )))
}

fn read_storage_record(
    reader: &mut BufReader<File>,
    pos: &mut u64,
    data_end: u64,
) -> Result<Option<(H256, H256, Option<U256>)>, SyncError> {
    read_storage_record_checked(reader, pos, data_end).map_err(SyncError::from)
}

fn index_storage_run_file(
    path: &Path,
    file_id: u64,
    seq: u64,
) -> Result<Option<StorageRunMeta>, SyncError> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("open storage seg: {e}")));
        }
        Err(_) => return Ok(None),
    };
    let Some((expected_count, data_end, size_bytes)) =
        validate_seg_framing(&mut file, STORAGE_SEG_MAGIC)?
    else {
        return Ok(None);
    };
    if expected_count == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(SEG_HEADER_LEN))
        .map_err(|e| io_err(format!("seek storage data: {e}")))?;
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
    let mut pos = SEG_HEADER_LEN;
    let mut count = 0u64;
    let mut min_account = H256::repeat_byte(0xff);
    let mut max_account = H256::zero();
    let mut prev_key: Option<(H256, H256)> = None;
    let mut sparse_index = Vec::new();

    while pos < data_end {
        let rec_offset = pos;
        let rec = match read_storage_record_checked(&mut reader, &mut pos, data_end) {
            Ok(r) => r,
            Err(SegReadError::Corrupt(_)) => return Ok(None),
            Err(SegReadError::Io(e)) => return Err(io_err(format!("read storage seg: {e}"))),
        };
        let Some((acct, slot, _)) = rec else {
            break;
        };
        // P2-2: Reject non-strictly-increasing `(account, slot)` keys so malformed checkpoints
        // cannot survive resume and repeatedly fail EthrexDB ingestion.
        if prev_key.is_some_and(|prev| (acct, slot) <= prev) {
            return Ok(None);
        }
        prev_key = Some((acct, slot));
        if count == 0 {
            min_account = acct;
        }
        max_account = acct;
        if (count as usize).is_multiple_of(SPARSE_INDEX_STRIDE) {
            sparse_index.push((acct, slot, rec_offset));
        }
        count += 1;
    }
    if count != expected_count || pos != data_end {
        return Ok(None);
    }
    Ok(Some(StorageRunMeta {
        file_id,
        seq,
        path: path.to_path_buf(),
        size_bytes,
        min_account,
        max_account,
        sparse_index,
    }))
}

fn seek_offset_for_storage(index: &[(H256, H256, u64)], target: (H256, H256)) -> u64 {
    if index.is_empty() {
        return SEG_HEADER_LEN;
    }
    let idx = index.partition_point(|(a, s, _)| (*a, *s) <= target);
    if idx == 0 {
        index[0].2
    } else {
        index[idx - 1].2
    }
}

// -----------------------------------------------------------------------------
// Account K-Way Merge Iterator
// -----------------------------------------------------------------------------

enum AccountSource {
    File {
        reader: BufReader<File>,
        pos: u64,
        data_end: u64,
    },
    Overlay {
        iter: std::vec::IntoIter<(H256, Option<AccountState>)>,
    },
}

impl AccountSource {
    fn next_entry(&mut self) -> Result<Option<(H256, Option<AccountState>)>, SyncError> {
        match self {
            Self::File {
                reader,
                pos,
                data_end,
            } => read_account_record(reader, pos, *data_end),
            Self::Overlay { iter } => Ok(iter.next()),
        }
    }
}

struct AccountHeapItem {
    key: H256,
    seq: u64,
    source_idx: usize,
    value: Option<AccountState>,
}

impl PartialEq for AccountHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.seq == other.seq
    }
}

impl Eq for AccountHeapItem {}

impl PartialOrd for AccountHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AccountHeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .key
            .cmp(&self.key)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct AccountMergeIter {
    sources: Vec<(u64, AccountSource)>,
    heap: BinaryHeap<AccountHeapItem>,
    hi: H256,
    keep_tombstones: bool,
    failed: bool,
}

impl AccountMergeIter {
    fn from_runs(
        runs: &[AccountRunMeta],
        overlay: Option<Vec<(H256, Option<AccountState>)>>,
        lo: H256,
        hi: H256,
        keep_tombstones: bool,
    ) -> Result<Self, SyncError> {
        let mut sources = Vec::new();
        let mut heap = BinaryHeap::new();

        for run in runs {
            if run.max_key < lo || run.min_key > hi {
                continue;
            }
            let mut file = File::open(&run.path)
                .map_err(|e| io_err(format!("open account merge run: {e}")))?;
            let data_end = file
                .metadata()
                .map_err(|e| io_err(format!("stat account merge run: {e}")))?
                .len()
                .saturating_sub(SEG_FOOTER_LEN);
            let start_offset = seek_offset_for_account(&run.sparse_index, lo);
            file.seek(SeekFrom::Start(start_offset))
                .map_err(|e| io_err(format!("seek account merge run: {e}")))?;
            let mut src = AccountSource::File {
                reader: BufReader::with_capacity(IO_BUF_CAPACITY, file),
                pos: start_offset,
                data_end,
            };
            while let Some((k, v)) = src.next_entry()? {
                if k < lo {
                    continue;
                }
                if k <= hi {
                    let source_idx = sources.len();
                    sources.push((run.seq, src));
                    heap.push(AccountHeapItem {
                        key: k,
                        seq: run.seq,
                        source_idx,
                        value: v,
                    });
                }
                break;
            }
        }

        if let Some(ov) = overlay
            && !ov.is_empty()
        {
            let mut src = AccountSource::Overlay {
                iter: ov.into_iter(),
            };
            if let Some((k, v)) = src.next_entry()?
                && k <= hi
            {
                let source_idx = sources.len();
                sources.push((u64::MAX, src));
                heap.push(AccountHeapItem {
                    key: k,
                    seq: u64::MAX,
                    source_idx,
                    value: v,
                });
            }
        }

        Ok(Self {
            sources,
            heap,
            hi,
            keep_tombstones,
            failed: false,
        })
    }

    fn refill(&mut self, source_idx: usize) -> Result<(), SyncError> {
        let (seq, src) = &mut self.sources[source_idx];
        if let Some((k, v)) = src.next_entry()?
            && k <= self.hi
        {
            self.heap.push(AccountHeapItem {
                key: k,
                seq: *seq,
                source_idx,
                value: v,
            });
        }
        Ok(())
    }
}

impl Iterator for AccountMergeIter {
    type Item = Result<(H256, Option<AccountState>), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if winner.value.is_some() || self.keep_tombstones {
                return Some(Ok((winner.key, winner.value)));
            }
        }
    }
}

struct LiveAccountIter {
    inner: AccountMergeIter,
}

impl Iterator for LiveAccountIter {
    type Item = Result<(H256, AccountState), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.inner.next()? {
                Ok((k, Some(v))) => return Some(Ok((k, v))),
                Ok((_, None)) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Storage K-Way Merge Iterator
// -----------------------------------------------------------------------------

enum StorageSource {
    File {
        reader: BufReader<File>,
        pos: u64,
        data_end: u64,
    },
    Overlay {
        iter: std::vec::IntoIter<(H256, H256, Option<U256>)>,
    },
}

impl StorageSource {
    fn next_entry(&mut self) -> Result<Option<(H256, H256, Option<U256>)>, SyncError> {
        match self {
            Self::File {
                reader,
                pos,
                data_end,
            } => read_storage_record(reader, pos, *data_end),
            Self::Overlay { iter } => Ok(iter.next()),
        }
    }
}

struct StorageHeapItem {
    key: (H256, H256),
    seq: u64,
    source_idx: usize,
    value: Option<U256>,
}

impl PartialEq for StorageHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.seq == other.seq
    }
}

impl Eq for StorageHeapItem {}

impl PartialOrd for StorageHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StorageHeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .key
            .cmp(&self.key)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct StorageMergeIter {
    sources: Vec<(u64, StorageSource)>,
    heap: BinaryHeap<StorageHeapItem>,
    hi: (H256, H256),
    keep_tombstones: bool,
    failed: bool,
}

impl StorageMergeIter {
    fn from_runs(
        runs: &[StorageRunMeta],
        overlay: Option<Vec<(H256, H256, Option<U256>)>>,
        lo: (H256, H256),
        hi: (H256, H256),
        keep_tombstones: bool,
    ) -> Result<Self, SyncError> {
        let mut sources = Vec::new();
        let mut heap = BinaryHeap::new();

        for run in runs {
            if run.max_account < lo.0 || run.min_account > hi.0 {
                continue;
            }
            let mut file = File::open(&run.path)
                .map_err(|e| io_err(format!("open storage merge run: {e}")))?;
            let data_end = file
                .metadata()
                .map_err(|e| io_err(format!("stat storage merge run: {e}")))?
                .len()
                .saturating_sub(SEG_FOOTER_LEN);
            let start_offset = seek_offset_for_storage(&run.sparse_index, lo);
            file.seek(SeekFrom::Start(start_offset))
                .map_err(|e| io_err(format!("seek storage merge run: {e}")))?;
            let mut src = StorageSource::File {
                reader: BufReader::with_capacity(IO_BUF_CAPACITY, file),
                pos: start_offset,
                data_end,
            };
            while let Some((a, s, v)) = src.next_entry()? {
                if (a, s) < lo {
                    continue;
                }
                if (a, s) <= hi {
                    let source_idx = sources.len();
                    sources.push((run.seq, src));
                    heap.push(StorageHeapItem {
                        key: (a, s),
                        seq: run.seq,
                        source_idx,
                        value: v,
                    });
                }
                break;
            }
        }

        if let Some(ov) = overlay
            && !ov.is_empty()
        {
            let mut src = StorageSource::Overlay {
                iter: ov.into_iter(),
            };
            if let Some((a, s, v)) = src.next_entry()?
                && (a, s) <= hi
            {
                let source_idx = sources.len();
                sources.push((u64::MAX, src));
                heap.push(StorageHeapItem {
                    key: (a, s),
                    seq: u64::MAX,
                    source_idx,
                    value: v,
                });
            }
        }

        Ok(Self {
            sources,
            heap,
            hi,
            keep_tombstones,
            failed: false,
        })
    }

    fn refill(&mut self, source_idx: usize) -> Result<(), SyncError> {
        let (seq, src) = &mut self.sources[source_idx];
        if let Some((a, s, v)) = src.next_entry()?
            && (a, s) <= self.hi
        {
            self.heap.push(StorageHeapItem {
                key: (a, s),
                seq: *seq,
                source_idx,
                value: v,
            });
        }
        Ok(())
    }
}

impl Iterator for StorageMergeIter {
    type Item = Result<(H256, H256, Option<U256>), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if winner.value.is_some() || self.keep_tombstones {
                return Some(Ok((winner.key.0, winner.key.1, winner.value)));
            }
        }
    }
}

enum StorageStep {
    Item(H256, U256),
    Stale,
    PrepBudgetExceeded,
}

impl StorageMergeIter {
    fn next_until(
        &mut self,
        staleness_timestamp: u64,
        prep_deadline: Option<Instant>,
        ops: &mut usize,
    ) -> Option<Result<StorageStep, SyncError>> {
        if self.failed {
            return None;
        }
        loop {
            if (*ops).is_multiple_of(4096) {
                if staleness_timestamp != u64::MAX
                    && crate::utils::current_unix_time() > staleness_timestamp
                {
                    return Some(Ok(StorageStep::Stale));
                }
                if prep_deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Some(Ok(StorageStep::PrepBudgetExceeded));
                }
            }
            *ops = ops.wrapping_add(1);
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if (*ops).is_multiple_of(4096) {
                    if staleness_timestamp != u64::MAX
                        && crate::utils::current_unix_time() > staleness_timestamp
                    {
                        return Some(Ok(StorageStep::Stale));
                    }
                    if prep_deadline.is_some_and(|dl| Instant::now() >= dl) {
                        return Some(Ok(StorageStep::PrepBudgetExceeded));
                    }
                }
                *ops = ops.wrapping_add(1);
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if let Some(val) = winner.value {
                return Some(Ok(StorageStep::Item(winner.key.1, val)));
            }
        }
    }
}

struct AccountSlotMergeIter {
    inner: StorageMergeIter,
}

impl AccountSlotMergeIter {
    fn next_until(
        &mut self,
        staleness_timestamp: u64,
        prep_deadline: Option<Instant>,
        ops: &mut usize,
    ) -> Option<Result<StorageStep, SyncError>> {
        self.inner
            .next_until(staleness_timestamp, prep_deadline, ops)
    }
}

impl Iterator for AccountSlotMergeIter {
    type Item = Result<(H256, U256), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.inner.next()? {
                Ok((_, s, Some(v))) => return Some(Ok((s, v))),
                Ok((_, _, None)) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_size_bytes(&p);
        } else if let Ok(meta) = entry.metadata() {
            total += meta.len();
        }
    }
    total
}

/// Partition an account batch across all 16 shards in one pass.
#[cfg(test)]
pub fn partition_accounts_by_shard(
    accounts: impl IntoIterator<Item = (H256, AccountState)>,
) -> [Vec<(H256, AccountState)>; SHARD_COUNT] {
    let mut buckets: [Vec<(H256, AccountState)>; SHARD_COUNT] = Default::default();
    for (hash, state) in accounts {
        buckets[shard_for_account(hash)].push((hash, state));
    }
    buckets
}

#[inline]
pub fn log_staging_summary(staging: &SnapFlatStaging) {
    let bytes = staging.disk_usage_bytes();
    debug!(
        staging_dir = %staging.root_dir().display(),
        staging_mib = bytes / (1024 * 1024),
        "EthrexDB flat staging disk usage"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::utils::keccak;
    use ethrex_trie::Trie;

    fn make_account(nonce: u64, balance: u64) -> AccountState {
        AccountState {
            nonce,
            balance: U256::from(balance),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        }
    }

    #[test]
    fn nibble_prefix_range_covers_exact_bounds() {
        assert_eq!(
            nibble_prefix_range(&Nibbles::default()),
            (H256::zero(), H256::repeat_byte(0xff))
        );
        let (lo, hi) = nibble_prefix_range(&Nibbles::from_hex(vec![0xa, 0x3, 0x5]));
        assert_eq!(lo.0[0], 0xa3);
        assert_eq!(lo.0[1], 0x50);
        assert_eq!(lo.0[2..], [0x00; 30]);
        assert_eq!(hi.0[0], 0xa3);
        assert_eq!(hi.0[1], 0x5f);
        assert_eq!(hi.0[2..], [0xff; 30]);
    }

    #[test]
    fn tiered_compaction_leaves_large_runs_untouched() {
        // 1 huge 512 MiB run followed by 8 small 4 MiB runs -> must compact ONLY [1..=8]!
        let sizes = vec![
            512 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
        ];
        assert_eq!(pick_tiered_compaction_window(&sizes), (1, 8));
    }

    #[test]
    fn account_hash_index_matches_trie_across_edge_cases() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Case 0: empty trie
        let staging = SnapFlatStaging::open_fresh(dir.path().join("empty")).expect("open");
        let (root, _idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("hash");
        assert_eq!(root, *EMPTY_TRIE_HASH);

        // Case 1: single account
        let staging = SnapFlatStaging::open_fresh(dir.path().join("single")).expect("open");
        let k1 = keccak(b"only-account");
        let a1 = make_account(1, 100);
        staging
            .write_account_batch(shard_for_account(k1), vec![(k1, a1)])
            .expect("write");
        let mut ref_trie = Trie::empty_in_memory();
        ref_trie
            .insert(k1.0.to_vec(), a1.encode_to_vec())
            .expect("insert");
        let expected = ref_trie.hash_no_commit(&NativeCrypto);
        let (root, idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("hash");
        assert_eq!(root, expected);
        assert!(
            idx.matches_subtree(&staging, &Nibbles::default(), expected)
                .expect("match root")
        );

        // Case 2: two accounts in the SAME shard sharing a 4-nibble prefix
        let staging = SnapFlatStaging::open_fresh(dir.path().join("same_shard")).expect("open");
        let mut k2a = H256::zero();
        k2a.0[0] = 0x5a;
        k2a.0[1] = 0xbc;
        k2a.0[2] = 0x10;
        let mut k2b = H256::zero();
        k2b.0[0] = 0x5a;
        k2b.0[1] = 0xbc;
        k2b.0[2] = 0x20;
        let a2a = make_account(2, 200);
        let a2b = make_account(3, 300);
        staging
            .write_account_batch(shard_for_account(k2a), vec![(k2b, a2b), (k2a, a2a)])
            .expect("write");
        let mut ref_trie = Trie::empty_in_memory();
        ref_trie
            .insert(k2a.0.to_vec(), a2a.encode_to_vec())
            .expect("insert");
        ref_trie
            .insert(k2b.0.to_vec(), a2b.encode_to_vec())
            .expect("insert");
        let expected = ref_trie.hash_no_commit(&NativeCrypto);
        let (root, idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("hash");
        assert_eq!(root, expected);
        assert!(
            idx.matches_subtree(&staging, &Nibbles::default(), expected)
                .expect("match root")
        );

        // Case 3: 500 accounts across all 16 shards + mutations + range deletion
        let staging = SnapFlatStaging::open_fresh(dir.path().join("many")).expect("open");
        let mut ref_map: BTreeMap<H256, AccountState> = BTreeMap::new();
        let mut batch = Vec::new();
        for i in 0u64..500 {
            let k = keccak(i.to_be_bytes());
            let a = make_account(i, i * 10 + 1);
            ref_map.insert(k, a);
            batch.push((k, a));
        }
        for (shard, entries) in partition_accounts_by_shard(batch).into_iter().enumerate() {
            staging.write_account_batch(shard, entries).expect("write");
        }
        for i in 0u64..10 {
            let k = keccak(i.to_be_bytes());
            let updated = make_account(i + 99, i * 777);
            ref_map.insert(k, updated);
            staging.upsert_account(k, updated).expect("upsert");
        }
        let (lo, hi) = nibble_prefix_range(&Nibbles::from_hex(vec![0x3]));
        let deleted = staging
            .delete_account_range(lo, hi, None, |d| {
                ref_map.remove(&d);
                Ok(())
            })
            .expect("del");
        assert!(deleted > 0);

        let mut ref_trie = Trie::empty_in_memory();
        for (k, a) in &ref_map {
            ref_trie
                .insert(k.0.to_vec(), a.encode_to_vec())
                .expect("insert");
        }
        let expected = ref_trie.hash_no_commit(&NativeCrypto);
        let (root, idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("hash");
        assert_eq!(root, expected);
        assert!(
            idx.matches_subtree(&staging, &Nibbles::default(), expected)
                .expect("root match")
        );
    }

    #[test]
    fn storage_staging_preserves_order_overwrites_tombstones_and_resumes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging_path = dir.path().join("stage");
        let genesis = H256::repeat_byte(0x11);
        let acct = keccak(b"contract-1");
        let shard = shard_for_account(acct);

        {
            let (staging, resumed) =
                SnapFlatStaging::open_or_resume(staging_path.clone(), genesis).expect("open");
            assert!(resumed.is_none());

            let s1 = keccak(1u64.to_be_bytes());
            let s2 = keccak(2u64.to_be_bytes());
            let s3 = keccak(3u64.to_be_bytes());
            staging
                .write_storage_batch(
                    shard,
                    vec![
                        (acct, s2, U256::from(20)),
                        (acct, s1, U256::from(10)),
                        (acct, s1, U256::from(11)),
                        (acct, s3, U256::from(30)),
                    ],
                )
                .expect("write 1");

            staging.upsert_slot(acct, s2, U256::from(22)).expect("upd");
            staging.upsert_slot(acct, s3, U256::zero()).expect("del");

            // Stray unreferenced .seg AND .tmp files simulating crashed write / failed unlink (P1-3).
            fs::write(
                storage_shard_dir(&staging_path, shard).join("run_999999.seg.tmp"),
                b"partial garbage",
            )
            .expect("write tmp");
            // Even a valid-looking unreferenced old segment with a resurrection of s3 must be ignored!
            let _ = write_storage_run_file(
                &storage_shard_dir(&staging_path, shard),
                888_888,
                999_999,
                std::iter::once((acct, s3, Some(U256::from(999)))),
            )
            .expect("write orphan seg");

            let mut verified = HashMap::new();
            verified.insert(acct, H256::repeat_byte(0x44));
            staging
                .commit_manifest(
                    genesis,
                    true,
                    42,
                    H256::repeat_byte(0x22),
                    H256::repeat_byte(0x33),
                    &verified,
                )
                .expect("commit manifest");
        }

        // Reopen and verify unreferenced orphan segment was ignored/GC'd (P1-3) + resume works!
        let (staging, resumed) =
            SnapFlatStaging::open_or_resume(staging_path.clone(), genesis).expect("resume");
        let progress = resumed.expect("progress restored");
        assert!(progress.accounts_complete);
        assert_eq!(progress.verified_storage_roots.len(), 1);
        assert!(
            !storage_shard_dir(&staging_path, shard)
                .join("run_888888.seg")
                .exists(),
            "orphan segment must be cleaned up on manifest resume"
        );

        let slots = staging
            .scan_slots_range(acct, H256::zero(), H256::repeat_byte(0xff))
            .expect("scan");
        let mut expected = vec![
            (keccak(1u64.to_be_bytes()), U256::from(11)),
            (keccak(2u64.to_be_bytes()), U256::from(22)),
        ];
        expected.sort_by_key(|(k, _)| *k);
        assert_eq!(slots, expected);

        let mut ref_trie = Trie::empty_in_memory();
        for (k, v) in &expected {
            ref_trie
                .insert(k.0.to_vec(), v.encode_to_vec())
                .expect("insert");
        }
        let expected_root = ref_trie.hash_no_commit(&NativeCrypto);
        let (computed_root, _) = staging
            .build_storage_hash_index(acct, STORAGE_HASH_CACHE_DEPTH)
            .expect("storage hash");
        assert_eq!(computed_root, expected_root);

        // Two consecutive calls + ascending absent-account call (P1-11 monotonic zero-seek).
        let opener = StagingSlotOpener::new(&staging);
        let pass1: Vec<_> = opener
            .open_slots(acct)
            .expect("open 1")
            .collect::<Result<_, _>>()
            .expect("collect 1");
        let pass2: Vec<_> = opener
            .open_slots(acct)
            .expect("open 2")
            .collect::<Result<_, _>>()
            .expect("collect 2");
        assert_eq!(pass1, expected);
        assert_eq!(pass2, expected);

        // Missing committed segment invalidates resume cleanly (P1-1)!
        drop(opener);
        drop(staging);
        fs::remove_file(storage_shard_dir(&staging_path, shard).join("run_000000.seg"))
            .expect("remove committed seg");
        let (_fresh, resumed_after_loss) =
            SnapFlatStaging::open_or_resume(staging_path, genesis).expect("recover");
        assert!(
            resumed_after_loss.is_none(),
            "missing committed segment must invalidate manifest instead of restoring stale verified roots"
        );
    }

    /// P1-1 + P1-3 regression test:
    /// 1. Commit manifest M0, trigger compaction of M0's segments, and simulate a crash BEFORE
    ///    manifest M1 is written -> reopening M0 MUST succeed with 100% of M0's committed slots!
    /// 2. Corrupt an internal record byte (`vlen = 255`) inside a committed segment while keeping
    ///    valid header/footer framing -> reopening MUST recover cleanly (`None`) instead of crashing!
    #[test]
    fn compaction_retains_committed_generation_until_manifest_and_corrupt_record_recovers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging_path = dir.path().join("stage");
        let genesis = H256::repeat_byte(0x77);
        let acct = H256::repeat_byte(0x2a);
        let shard = shard_for_account(acct);

        // 1. Write 4 runs and commit manifest M0.
        {
            let staging = SnapFlatStaging::open_fresh(staging_path.clone()).expect("fresh");
            for i in 0u64..4 {
                staging
                    .write_storage_batch(
                        shard,
                        vec![(acct, keccak(i.to_be_bytes()), U256::from(i + 1))],
                    )
                    .expect("write m0");
            }
            let mut verified = HashMap::new();
            verified.insert(acct, H256::repeat_byte(0x99));
            staging
                .commit_manifest(
                    genesis,
                    true,
                    10,
                    H256::repeat_byte(0x10),
                    H256::repeat_byte(0x20),
                    &verified,
                )
                .expect("commit M0");

            // 2. Write 35 more runs (total 39 > MAX_RUNS_PER_SHARD = 32) so compaction ACTUALLY
            //    compacts M0's committed segments WITHOUT committing M1 (P2-1).
            for i in 4u64..39 {
                staging
                    .write_storage_batch(
                        shard,
                        vec![(acct, keccak(i.to_be_bytes()), U256::from(i + 1))],
                    )
                    .expect("write post-m0");
            }
            let retired_count = staging.retired_committed_files.lock().expect("lock").len();
            assert!(
                retired_count > 0,
                "compaction MUST have compacted M0 committed files and retained them in retired_committed_files"
            );
            assert!(
                staging.storage_shards[shard].read().expect("r").runs.len() <= MAX_RUNS_PER_SHARD,
                "shard must have compacted down to <= MAX_RUNS_PER_SHARD"
            );
        }

        // Reopen: M0 MUST still open cleanly with all 4 M0 slots intact!
        let (resumed_staging, resumed_prog) =
            SnapFlatStaging::open_or_resume(staging_path.clone(), genesis).expect("resume M0");
        assert!(
            resumed_prog.is_some(),
            "crash between compaction and M1 commit MUST preserve committed M0 generation (P1-1)"
        );
        let slots = resumed_staging
            .scan_slots_range(acct, H256::zero(), H256::repeat_byte(0xff))
            .expect("scan M0");
        assert_eq!(slots.len(), 4);
        drop(resumed_staging);

        // 3. Corrupt the value-length byte inside a committed storage segment (valid header/footer,
        //    invalid internal record vlen = 0xff) -> open_or_resume must recover cleanly (P1-3).
        let seg0 = storage_shard_dir(&staging_path, shard).join("run_000000.seg");
        let mut raw = fs::read(&seg0).expect("read seg0");
        raw[(SEG_HEADER_LEN as usize) + 64] = 0xff;
        fs::write(&seg0, raw).expect("write corrupt seg0");

        let (_fresh, after_corrupt) = SnapFlatStaging::open_or_resume(staging_path, genesis)
            .expect("recover from corrupt rec");
        assert!(
            after_corrupt.is_none(),
            "structurally corrupt internal record must invalidate checkpoint cleanly instead of fatal startup error (P1-3)"
        );
    }
}
