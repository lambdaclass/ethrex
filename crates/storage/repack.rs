//! Offline rewrite of an EthrexDB datadir into a new, smaller one.
//!
//! The state goes into a fresh file with denser pages, the bytecode into a compressed one, and the
//! chain history is copied. The source is only read. Nothing replaces it: the caller swaps the
//! directories after checking the result. A node cannot be running on the source, whose files are
//! locked meanwhile.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ethrexdb::{BulkConfig, CodeSlab, Config, Database, PosixFileStore};
use tracing::info;

use crate::backend::ethrexdb_hybrid::record_code_slab_floor;
use crate::error::StoreError;

const STATE: &str = "ethrexdb.dat";
const CODE: &str = "ethrexdb.code";
/// The node's `l3hot64m` empty-slot filter.
const FILTER_BYTES: usize = 64 * 1024 * 1024;
const FILTER_FINGERPRINT_BITS: u8 = 7;

/// How full to make the pages of the new state file, from 0 to 1.
#[derive(Clone, Copy, Debug)]
pub struct PageFill {
    /// Leaves with free space take new rows without splitting, but cost space and reads.
    pub leaf: f64,
    pub branch: f64,
}

impl Default for PageFill {
    /// Room for about four new rows in a leaf.
    fn default() -> Self {
        Self {
            leaf: 0.95,
            branch: 0.97,
        }
    }
}

/// Bytes of the state and bytecode files before and after.
#[derive(Clone, Copy, Debug)]
pub struct RepackReport {
    pub state: (u64, u64),
    pub code: (u64, u64),
}

/// Write the datadir `src` to `dst`, which must not exist or be empty.
///
/// The state file appears last, once its root matched the source's. A directory without one is
/// what a failed run left, and no node opens it.
pub fn repack_datadir(src: &Path, dst: &Path, fill: PageFill) -> Result<RepackReport, StoreError> {
    let bulk = BulkConfig {
        target_leaf_fill: fill.leaf,
        target_branch_fill: fill.branch,
        ..BulkConfig::default()
    };
    bulk.validate().map_err(custom)?;
    std::fs::create_dir_all(dst)?;
    if std::fs::read_dir(dst)?.next().is_some() {
        return Err(StoreError::Custom(format!(
            "{} is not empty",
            dst.display()
        )));
    }
    // Opened first, and kept open, so that no node can write to the source from here on.
    let store = PosixFileStore::open_read_only_shared_lock(src.join(STATE)).map_err(custom)?;
    let source = Database::open_read_only(Arc::new(store), config()).map_err(custom)?;
    let source_code = CodeSlab::open_read_only(&src.join(CODE), 0).map_err(custom)?;

    info!("Copying the chain history");
    copy_other_files(src, dst)?;

    info!("Compressing the bytecode");
    let code_path = dst.join(CODE);
    let code = CodeSlab::open_or_create_compressed(&code_path, 0).map_err(custom)?;
    let codes = source_code.hashes_in_file_order();
    let stats = code
        .bulk_load(codes.iter().map(|&hash| {
            let code = source_code.get(hash)?;
            code.map(|code| (hash, code))
                .ok_or(ethrexdb::DbError::StateUnavailable)
        }))
        .map_err(custom)?;
    if stats.num_codes != codes.len() as u64 {
        return Err(StoreError::Custom(format!(
            "wrote {} of {} bytecodes",
            stats.num_codes,
            codes.len()
        )));
    }
    drop(code);
    record_code_slab_floor(dst, &code_path)?;

    info!("Rewriting the state");
    let state_path = dst.join(STATE);
    let state = source.migrate_to_v6(&state_path, bulk).map_err(custom)?;
    build_filter(&state_path)?;
    let report = RepackReport {
        state: (state.source_bytes, state.target_bytes),
        code: (source_code.stats().data_bytes, stats.data_bytes),
    };
    info!(?report, "Wrote the new datadir");
    Ok(report)
}

fn custom(error: impl std::fmt::Display) -> StoreError {
    StoreError::Custom(error.to_string())
}

fn config() -> Config {
    Config::default()
        .cache_bytes(16 * 1024 * 1024)
        .async_checkpoint(false)
}

/// Everything but the state and bytecode files and their sidecars, which are rebuilt.
fn copy_other_files(src: &Path, dst: &Path) -> Result<(), StoreError> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let (name, kind) = (entry.file_name(), entry.file_type()?);
        if name.to_string_lossy().starts_with("ethrexdb.") {
            continue;
        }
        let target = dst.join(&name);
        if kind.is_dir() {
            std::fs::create_dir(&target)?;
            copy_other_files(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
            let copy = std::fs::OpenOptions::new().read(true).open(&target)?;
            copy.sync_all()?;
        } else {
            return Err(StoreError::Custom(format!(
                "{} is neither a file nor a directory",
                entry.path().display()
            )));
        }
    }
    std::fs::File::open(dst)?.sync_all()?;
    Ok(())
}

fn build_filter(state_path: &Path) -> Result<(), StoreError> {
    let store = PosixFileStore::open(state_path).map_err(custom)?;
    let db = Database::open(Arc::new(store), config()).map_err(custom)?;
    db.build_storage_filter_l3_hot(FILTER_BYTES, FILTER_FINGERPRINT_BITS)
        .map_err(custom)?;
    let mut sidecar = state_path.as_os_str().to_owned();
    sidecar.push(".sflt");
    db.save_storage_filter(&PathBuf::from(sidecar))
        .map_err(custom)?;
    db.shutdown().map_err(custom)
}
