#![forbid(unsafe_code)]

//! Clean zero-overhead [`crate::backend::chain_history::ChainHistoryStore`] trait boundary
//! decoupling `EthrexDbHybridBackend`'s cold chain-history & metadata sidecar from RocksDB.
//!
//! Today `RocksDbChainHistory` (`RocksDBBackend`, enabled with `--features rocksdb`) remains the
//! default production implementation via static dispatch
//! (`EthrexDbHybridBackend<H: ChainHistoryStore = RocksDbChainHistory>`), adding zero vtable
//! indirection, zero extra boxing on the hot `newPayload` path, zero disk-format changes to the
//! RocksDB sidecar, and zero new `unsafe`. The shared generic `EthrexDbHybridBackend<H>` constructor
//! also records and validates `CodeSlab` durability-floor metadata when `CodeSlab` is enabled.
//!
//! Stage 2 of RocksDB removal replaces `H` with pure-Rust flat static files + compact
//! metadata store without touching EthrexDB's live state, inline Merkle, `CodeSlab`,
//! `.lidx`/`.sflt` accelerators, or Two-DB reconciliation invariants.

use std::path::Path;

use crate::api::StorageBackend;
use crate::api::tables::{
    ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BAD_BLOCKS,
    BLOCK_ACCESS_LISTS, BLOCK_NUMBERS, BODIES, CANONICAL_BLOCK_HASHES, CHAIN_DATA,
    EXECUTION_WITNESSES, FULLSYNC_HEADERS, HEADERS, INVALID_CHAINS, MISC_VALUES, PENDING_BLOCKS,
    RECEIPTS_V2, SNAP_STATE, STATE_HISTORY, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
    TRANSACTION_LOCATIONS,
};
#[cfg(feature = "rocksdb")]
use crate::backend::rocksdb::RocksDBBackend;
use crate::error::StoreError;

/// Category 1 — Cold chain history tables served by the [`ChainHistoryStore`] sidecar today
/// and targeted for pure-Rust flat static files (with per-table indexing/merge/pruning
/// contracts) in Stage 2.
pub const CHAIN_HISTORY_TABLES: [&str; 8] = [
    HEADERS,
    BODIES,
    RECEIPTS_V2,
    CANONICAL_BLOCK_HASHES,
    BLOCK_NUMBERS,
    TRANSACTION_LOCATIONS,
    BLOCK_ACCESS_LISTS,
    EXECUTION_WITNESSES,
];

/// Category 2 — Mutable consensus, sync, pending-block, and operational metadata tables stored
/// in the [`ChainHistoryStore`] sidecar today and targeted for a pure-Rust transactional
/// metadata/auxiliary store in Stage 2.
pub const SIDECAR_METADATA_TABLES: [&str; 7] = [
    CHAIN_DATA,
    MISC_VALUES,
    SNAP_STATE,
    FULLSYNC_HEADERS,
    PENDING_BLOCKS,
    INVALID_CHAINS,
    BAD_BLOCKS,
];

/// Native EthrexDB live state tables (intercepted 100% by EthrexDB v6; never read/written
/// in the sidecar during live execution, except for the startup `has_legacy_state_trie`
/// probe of `ACCOUNT_TRIE_NODES` when `ethrexdb.dat` is absent).
pub const ETHREXDB_STATE_TABLES: [&str; 4] = [
    ACCOUNT_FLATKEYVALUE,
    STORAGE_FLATKEYVALUE,
    ACCOUNT_TRIE_NODES,
    STORAGE_TRIE_NODES,
];

/// Bytecode tables handled natively by EthrexDB `CodeSlab` (`ethrexdb.code`) when enabled,
/// with sidecar primary storage when `CodeSlab` is disabled and legacy fallback reads to the
/// sidecar on `CodeSlab` miss for upgraded datadirs.
pub const CODE_TABLES_WITH_LEGACY_FALLBACK: [&str; 2] = [ACCOUNT_CODES, ACCOUNT_CODE_METADATA];

/// Category 3 — Legacy state-journal table present in [`crate::api::tables::TABLES`] for
/// standalone RocksDB compatibility. Normal per-block journal writes, finality pruning,
/// Snap recovery invalidation, journal readers, `refresh_journal_length_metric`, and
/// integrity checks (`Store::check_integrity` and `integrity::check_view`) are all skipped
/// on `is_inline_merkle_v2()` (EthrexDB v6 uses its own unsealed rollback ring).
pub const LEGACY_JOURNAL_TABLES: [&str; 1] = [STATE_HISTORY];

/// Opaque staging session capability wrapping a private [`crate::store::PrivateStagingDir`]
/// passed into [`ChainHistoryStore::create_staged_checkpoint`] so implementations create empty,
/// verified subdirectories and register them for rollback cleanup immediately at creation time.
#[cfg(unix)]
pub struct CheckpointStagingSession<'a> {
    pub(crate) outer: &'a mut crate::store::PrivateStagingDir,
}

/// Opaque verified directory capability returned by [`ChainHistoryStore::create_staged_checkpoint`]
/// when staging a checkpoint directly inside an outer staging session.
///
/// Holds an exclusive directory-inode `flock(LOCK_EX | LOCK_NB)` on `ckpt_fd` for its entire
/// lifetime so no concurrent writer can open the staged checkpoint during metadata rebinding or
/// before atomic publication.
#[cfg(unix)]
pub struct StagedHistoryCheckpoint {
    pub(crate) ckpt_fd: rustix::fd::OwnedFd,
    pub(crate) ckpt_id: (u64, u64),
    pub(crate) nested_subdir: Option<(&'static str, rustix::fd::OwnedFd, (u64, u64))>,
    pub(crate) nested_files: Vec<crate::store::VerifiedPublishedFile>,
}

#[cfg(unix)]
impl Drop for StagedHistoryCheckpoint {
    fn drop(&mut self) {
        // Explicitly release the directory-inode `flock(LOCK_EX)` on `ckpt_fd` before closing so
        // a concurrently `fork()`ed child still before `execve()` never retains the shared OFD
        // lock after checkpoint publication completes.
        let _ = rustix::fs::flock(&self.ckpt_fd, rustix::fs::FlockOperation::Unlock);
    }
}

/// Persistence & lifecycle contract for the archival chain-history and metadata sidecar
/// paired with EthrexDB's live state store inside `EthrexDbHybridBackend`.
///
/// Inherits [`StorageBackend`] for standard table reads, snapshots, write batches, flushes,
/// `sync_wal`, and checkpoints, and adds 8 portable sidecar-specific lifecycle hooks (plus
/// 3 Unix-only descriptor-pinning hooks: `pinned_datadir_fd`, `create_staged_checkpoint`, and
/// `rebind_checkpoint_metadata_pinned`) required for exclusive datadir ownership, Two-DB
/// crash-recovery reconciliation, missing-half detection, default `CodeSlab` activation, and
/// descriptor-pinned self-contained checkpointing.
pub trait ChainHistoryStore: StorageBackend + 'static {
    /// Opens this archival sidecar bound exclusively to `dir`.
    ///
    /// # Exclusive Ownership Invariant
    /// Implementations MUST acquire and hold an exclusive process lock over `dir` before
    /// returning `Ok(Self)`. `EthrexDbHybridBackend` performs pivot crash recovery and staging
    /// cleanup on `dir` immediately after opening the sidecar, relying on this lock to prevent
    /// concurrent processes from racing on `ethrexdb.pivot_manifest`, `ethrexdb.dat.prev`, or
    /// staging files.
    fn open_archival_sidecar(dir: &Path, block_cache_size: usize) -> Result<Self, StoreError>
    where
        Self: Sized;

    /// Drops obsolete legacy column families (such as pre-v2 `receipts`) on startup.
    /// Pure-Rust implementations with no legacy column families use this default no-op.
    fn drop_obsolete_cfs(&self, _dir: &Path) {}

    /// Returns `true` iff this sidecar already contains legacy full-state trie data
    /// (`ACCOUNT_TRIE_NODES` empty root key), refusing fresh hybrid startup over an
    /// unmigrated legacy RocksDB state datadir when `ethrexdb.dat` is absent.
    fn has_legacy_state_trie(&self) -> Result<bool, StoreError> {
        Ok(self.begin_read()?.get(ACCOUNT_TRIE_NODES, &[])?.is_some())
    }

    /// Returns `true` iff this sidecar already contains populated chain-history or consensus
    /// metadata (used when `ethrexdb.dat` is absent to refuse pairing existing history with a
    /// freshly initialized genesis state database).
    fn has_existing_chain_history(&self) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Whether fresh datadirs backed by this [`ChainHistoryStore`] should enable `CodeSlab`
    /// (`ethrexdb.code`) by default when `ETHREXDB_CODE_SLAB` is unset.
    ///
    /// `RocksDbChainHistory` preserves the existing `false` default so existing RocksDB hybrid
    /// datadirs keep `CodeSlab` opt-in; pure-Rust [`crate::backend::pure_rust_history::EthrexDbChainHistory`]
    /// overrides this to `true` so bytecodes live natively in `CodeSlab` on fresh datadirs.
    fn default_code_slab_enabled() -> bool {
        false
    }

    /// Whether `EthrexDbHybridBackend::create_checkpoint` must enforce a fresh/empty non-aliased
    /// destination root and exclusive (`create_new`) state/CodeSlab file creation (used by
    /// `EthrexDbChainHistory` so checkpoints can never overwrite existing database files or follow
    /// symlinks).
    fn requires_fresh_checkpoint_dir() -> bool {
        false
    }

    /// Reopens a newly created checkpoint directory and durably writes a single metadata entry
    /// `(table, key, value)` (e.g. binding `MISC_VALUES/ethrexdb_code_slab_path_v1` to
    /// `@checkpoint/code.slab` so reopening a self-contained checkpoint skips process-level
    /// `ETHREXDB_CODE_SLAB_PATH`).
    fn rebind_checkpoint_metadata(
        checkpoint_dir: &Path,
        table: &'static str,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), StoreError>;

    /// On Unix, creates this sidecar's checkpoint directly as `inner_name` inside the caller's
    /// private staging session and returns an opaque [`StagedHistoryCheckpoint`] capability
    /// holding an exclusive directory `flock` until publication.
    ///
    /// Pure-Rust implementations override this to create empty verified `inner_name` and
    /// `chain_history` subdirectories via `PrivateStagingDir` (registering them for rollback
    /// cleanup immediately before populating) and return those descriptors directly.
    #[cfg(unix)]
    fn create_staged_checkpoint(
        &self,
        session: &mut CheckpointStagingSession<'_>,
        inner_name: &str,
    ) -> Result<StagedHistoryCheckpoint, StoreError> {
        use rustix::fs::{FlockOperation, Mode, OFlags, flock, fstat, openat};
        let staging_parent_fd = session.outer.dir_fd()?;
        let staging_parent_path = session.outer.path().to_path_buf();
        let target = {
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                use std::os::unix::fs::MetadataExt;
                let parent_st = fstat(staging_parent_fd).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fstat staging parent dir {}: {e}",
                        staging_parent_path.display()
                    ))
                })?;
                let proc_parent = std::path::PathBuf::from(format!(
                    "/proc/self/fd/{}",
                    staging_parent_fd.as_raw_fd()
                ));
                if let Ok(pmeta) = std::fs::metadata(&proc_parent)
                    && (pmeta.dev(), pmeta.ino())
                        == crate::store::unix_file_id_from_stat(&parent_st)
                {
                    proc_parent.join(inner_name)
                } else {
                    staging_parent_path.join(inner_name)
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                staging_parent_path.join(inner_name)
            }
        };
        self.create_checkpoint(&target)?;
        let ckpt_fd = openat(
            staging_parent_fd,
            inner_name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed pinning staged checkpoint dir {}: {e}",
                target.display()
            ))
        })?;
        flock(&ckpt_fd, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
            StoreError::Custom(format!(
                "failed locking staged checkpoint dir {}: {e}",
                target.display()
            ))
        })?;
        let st = fstat(&ckpt_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat staged checkpoint dir {}: {e}",
                target.display()
            ))
        })?;
        session.outer.register_owned_subdir_fd(&ckpt_fd)?;
        session.outer.register_owned_files_in_dir_fd(&ckpt_fd)?;
        Ok(StagedHistoryCheckpoint {
            ckpt_fd,
            ckpt_id: crate::store::unix_file_id_from_stat(&st),
            nested_subdir: None,
            nested_files: Vec::new(),
        })
    }

    /// On Unix, rebinds a metadata entry directly against the pinned checkpoint descriptors from
    /// [`Self::create_staged_checkpoint`] without reopening an unverified staging pathname, calling
    /// `register_owned_file` immediately for every newly created staging file descriptor so error
    /// rollback never leaks intermediate rebind artifacts.
    #[cfg(unix)]
    fn rebind_checkpoint_metadata_pinned(
        staged: &mut StagedHistoryCheckpoint,
        checkpoint_dir: &Path,
        table: &'static str,
        key: &[u8],
        value: &[u8],
        register_owned_file: &mut dyn FnMut((u64, u64)),
    ) -> Result<(), StoreError> {
        let _ = register_owned_file;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            let proc_path =
                std::path::PathBuf::from(format!("/proc/self/fd/{}", staged.ckpt_fd.as_raw_fd()));
            if let Ok(meta) = std::fs::metadata(&proc_path)
                && (meta.dev(), meta.ino()) == staged.ckpt_id
            {
                return Self::rebind_checkpoint_metadata(&proc_path, table, key, value);
            }
        }
        use std::os::unix::fs::MetadataExt;
        let pre = std::fs::symlink_metadata(checkpoint_dir).map_err(|e| {
            StoreError::Custom(format!(
                "failed stating staged checkpoint dir {} before metadata rebind: {e}",
                checkpoint_dir.display()
            ))
        })?;
        if !pre.file_type().is_dir() || (pre.dev(), pre.ino()) != staged.ckpt_id {
            return Err(StoreError::Custom(format!(
                "staged checkpoint dir {} changed identity before metadata rebind",
                checkpoint_dir.display()
            )));
        }
        Self::rebind_checkpoint_metadata(checkpoint_dir, table, key, value)?;
        let post = std::fs::symlink_metadata(checkpoint_dir).map_err(|e| {
            StoreError::Custom(format!(
                "failed stating staged checkpoint dir {} after metadata rebind: {e}",
                checkpoint_dir.display()
            ))
        })?;
        if !post.file_type().is_dir() || (post.dev(), post.ino()) != staged.ckpt_id {
            return Err(StoreError::Custom(format!(
                "staged checkpoint dir {} changed identity during metadata rebind",
                checkpoint_dir.display()
            )));
        }
        Ok(())
    }

    /// On Unix, returns the kernel-pinned datadir descriptor owned by this sidecar's exclusive
    /// writer lock guard (when available), allowing `EthrexDbHybridBackend` to bind state,
    /// pivot recovery, cleanup, and managed `CodeSlab` initialization to the exact locked dir.
    #[cfg(unix)]
    fn pinned_datadir_fd(&self) -> Option<&rustix::fd::OwnedFd> {
        None
    }

    /// Best-effort read-only pre-open probe of a metadata key in `datadir` (used before open
    /// to discover external `CodeSlab` paths during datadir inspection/cleanup). Returns
    /// `Ok(None)` when no sidecar store is present in `datadir`; operational I/O errors and
    /// pure-Rust format/manifest corruption fail closed.
    fn read_metadata_value_readonly(
        datadir: &Path,
        table: &'static str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError>;

    /// Attaches a lifetime-scoped exclusive datadir lock guard to the underlying sidecar handle
    /// so escaping read views or transactions cannot release `.ethrex_datadir.lock` (`LOCK_EX`)
    /// before the sidecar fully closes.
    fn set_exclusive_datadir_lock(&self, _lock: std::sync::Arc<dyn std::any::Any + Send + Sync>) {}
}

/// Default production [`ChainHistoryStore`] implementation backed by `RocksDBBackend`
/// (opened via `RocksDBBackend::open_archival_sidecar`).
#[cfg(feature = "rocksdb")]
pub type RocksDbChainHistory = RocksDBBackend;

#[cfg(feature = "rocksdb")]
impl ChainHistoryStore for RocksDBBackend {
    fn open_archival_sidecar(dir: &Path, block_cache_size: usize) -> Result<Self, StoreError> {
        RocksDBBackend::open_archival_sidecar(dir, block_cache_size)
    }

    #[cfg(unix)]
    fn pinned_datadir_fd(&self) -> Option<&rustix::fd::OwnedFd> {
        RocksDBBackend::pinned_datadir_fd(self)
    }

    fn drop_obsolete_cfs(&self, dir: &Path) {
        RocksDBBackend::drop_obsolete_cfs(self, dir);
    }

    fn set_exclusive_datadir_lock(&self, lock: std::sync::Arc<dyn std::any::Any + Send + Sync>) {
        RocksDBBackend::set_exclusive_datadir_lock(self, lock);
    }

    fn has_existing_chain_history(&self) -> Result<bool, StoreError> {
        let view = self.begin_read()?;
        for table in CHAIN_HISTORY_TABLES
            .iter()
            .chain(SIDECAR_METADATA_TABLES.iter())
            .chain(CODE_TABLES_WITH_LEGACY_FALLBACK.iter())
        {
            if view.first_key(table)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn rebind_checkpoint_metadata(
        checkpoint_dir: &Path,
        table: &'static str,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), StoreError> {
        let ckpt_rocks = RocksDBBackend::open(checkpoint_dir, 8 * 1024 * 1024)?;
        let mut tx = ckpt_rocks.begin_write()?;
        tx.put(table, key, value)?;
        tx.commit()?;
        ckpt_rocks.flush()?;
        Ok(())
    }

    fn read_metadata_value_readonly(
        datadir: &Path,
        table: &'static str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let has_current = datadir.join("CURRENT").try_exists().map_err(|e| {
            StoreError::Custom(format!(
                "failed to stat {}/CURRENT while checking persisted CodeSlab path: {e}",
                datadir.display()
            ))
        })?;
        if !has_current {
            return Ok(None);
        }
        match RocksDBBackend::open_read_only(datadir) {
            Ok(rocks) => {
                let view = rocks.begin_snapshot_read()?;
                match view.get(table, key) {
                    Ok(val) => Ok(val),
                    Err(e) => {
                        if crate::is_rocksdb_structural_remnant_error(&e) {
                            Ok(None)
                        } else {
                            Err(e)
                        }
                    }
                }
            }
            Err(e) => {
                if crate::is_rocksdb_structural_remnant_error(&e) {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::api::tables::TABLES;

    #[test]
    fn chain_history_table_partition_accounts_for_every_storage_table_without_overlap() {
        let mut seen: HashSet<&'static str> = HashSet::new();
        let groups: &[(&str, &[&'static str])] = &[
            ("ETHREXDB_STATE_TABLES", &ETHREXDB_STATE_TABLES),
            (
                "CODE_TABLES_WITH_LEGACY_FALLBACK",
                &CODE_TABLES_WITH_LEGACY_FALLBACK,
            ),
            ("CHAIN_HISTORY_TABLES", &CHAIN_HISTORY_TABLES),
            ("SIDECAR_METADATA_TABLES", &SIDECAR_METADATA_TABLES),
            ("LEGACY_JOURNAL_TABLES", &LEGACY_JOURNAL_TABLES),
        ];

        for &(group_name, list) in groups {
            for &table in list {
                assert!(
                    seen.insert(table),
                    "table '{table}' appears in multiple partition groups (duplicate in {group_name})"
                );
            }
        }

        let all_tables: HashSet<&'static str> = TABLES.into_iter().collect();
        assert_eq!(
            seen.len(),
            all_tables.len(),
            "partition count ({}) must equal TABLES.len() ({})",
            seen.len(),
            all_tables.len()
        );
        for table in all_tables {
            assert!(
                seen.contains(table),
                "table '{table}' in TABLES is missing from ChainHistoryStore partition inventory!"
            );
        }
    }
}
