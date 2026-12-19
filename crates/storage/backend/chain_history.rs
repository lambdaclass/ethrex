#![forbid(unsafe_code)]

//! Clean zero-overhead [`crate::backend::chain_history::ChainHistoryStore`] trait boundary
//! decoupling `EthrexDbHybridBackend`'s cold chain-history & metadata sidecar from RocksDB.
//!
//! Today `RocksDbChainHistory` (`RocksDBBackend`, enabled with `--features rocksdb`) is the
//! default implementation via static dispatch
//! (`EthrexDbHybridBackend<H: ChainHistoryStore = RocksDbChainHistory>`), adding zero vtable
//! indirection, zero extra boxing on the hot `newPayload` path, zero disk-format changes, and
//! zero new `unsafe`.
//!
//! Stage 2 of RocksDB removal replaces `H` with pure-Rust flat static files + compact
//! metadata store without touching EthrexDB's live state, inline Merkle, `CodeSlab`,
//! `.lidx`/`.sflt` accelerators, or Two-DB reconciliation invariants.

use std::path::Path;

use crate::api::StorageBackend;
use crate::api::tables::{
    ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BAD_BLOCKS,
    BLOCK_ACCESS_LISTS, BLOCK_NUMBERS, BODIES, BODIES_V2, CANONICAL_BLOCK_HASHES, CHAIN_DATA,
    EXECUTION_WITNESSES, FULLSYNC_HEADERS, FULLSYNC_REPLAY, HEADERS, INVALID_CHAINS, MISC_VALUES,
    PENDING_BLOCKS, RECEIPTS_V2, RECEIPTS_V3, RECEIPTS_V4, SNAP_STATE, STATE_HISTORY,
    STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES, TRANSACTION_LOCATIONS,
};
#[cfg(feature = "rocksdb")]
use crate::backend::rocksdb::RocksDBBackend;
use crate::error::StoreError;

/// Category 1 — Cold chain history tables served by the [`ChainHistoryStore`] sidecar today
/// and targeted for pure-Rust flat static files (with per-table indexing/merge/pruning
/// contracts) in Stage 2.
pub const CHAIN_HISTORY_TABLES: [&str; 11] = [
    HEADERS,
    BODIES,
    BODIES_V2,
    RECEIPTS_V2,
    RECEIPTS_V3,
    RECEIPTS_V4,
    CANONICAL_BLOCK_HASHES,
    BLOCK_NUMBERS,
    TRANSACTION_LOCATIONS,
    BLOCK_ACCESS_LISTS,
    EXECUTION_WITNESSES,
];

/// Category 2 — Mutable consensus, sync, pending-block, and operational metadata tables stored
/// in the [`ChainHistoryStore`] sidecar today and targeted for a pure-Rust transactional
/// metadata/auxiliary store in Stage 2.
pub const SIDECAR_METADATA_TABLES: [&str; 8] = [
    CHAIN_DATA,
    MISC_VALUES,
    SNAP_STATE,
    FULLSYNC_HEADERS,
    FULLSYNC_REPLAY,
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

/// Persistence & lifecycle contract for the archival chain-history and metadata sidecar
/// paired with EthrexDB's live state store inside `EthrexDbHybridBackend`.
///
/// Inherits [`StorageBackend`] for standard table reads, snapshots, write batches, flushes,
/// and checkpoints, and adds the 6 minimal sidecar-specific lifecycle hooks required for
/// exclusive datadir ownership, Two-DB crash-recovery reconciliation, and self-contained
/// checkpoint rebinding.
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

    /// Reopens a newly created checkpoint directory and durably writes a single metadata entry
    /// `(table, key, value)` (e.g. binding `MISC_VALUES/ethrexdb_code_slab_path_v1` to
    /// `@checkpoint/code.slab` so reopening a self-contained checkpoint ignores process-level
    /// `ETHREXDB_CODE_SLAB_PATH`).
    fn rebind_checkpoint_metadata(
        checkpoint_dir: &Path,
        table: &'static str,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), StoreError>;

    /// Best-effort read-only pre-open probe of a metadata key in `datadir` (used before open
    /// to discover external `CodeSlab` paths during datadir inspection/cleanup). Operational
    /// I/O errors fail closed; structural remnant/missing-manifest errors return `Ok(None)`.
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

    fn drop_obsolete_cfs(&self, dir: &Path) {
        RocksDBBackend::drop_obsolete_cfs(self, dir);
    }

    fn set_exclusive_datadir_lock(&self, lock: std::sync::Arc<dyn std::any::Any + Send + Sync>) {
        RocksDBBackend::set_exclusive_datadir_lock(self, lock);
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
