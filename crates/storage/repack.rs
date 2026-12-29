//! Offline rewrite of an EthrexDB datadir into a new, smaller one.
//!
//! The state goes into a fresh file with denser pages, the bytecode into a compressed one, and the
//! chain history is copied. The source is only read. Nothing replaces it: the caller swaps the
//! directories after checking the result.
//!
//! Only the datadir of a node that stopped cleanly is accepted. Whatever a node would finish or
//! repair when it starts is refused, because the copy would lose the trace of it.

use std::ffi::OsStr;
#[cfg(unix)]
use std::fs::File;
use std::fs::{DirBuilder, OpenOptions};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ethrexdb::{BulkConfig, CodeSlab, Config, Database, PosixFileStore};
use tracing::info;

use crate::backend::ethrexdb_hybrid::{bind_repacked_code_slab, verify_code_slab_floor_readonly};
use crate::error::StoreError;
use crate::{CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, Store};

const STATE: &str = "ethrexdb.dat";
const CODE: &str = "ethrexdb.code";
/// Not copied: written anew here or by the node.
const REBUILT: [&str; 7] = [
    STATE,
    "ethrexdb.dat.lidx",
    "ethrexdb.dat.sflt",
    "ethrexdb.dat.hotpages",
    CODE,
    "ethrexdb.code.cidx",
    "ethrexdb.hotpages",
];
/// Left in a datadir, or its parent, while startup moves a database into its network's folder.
const MIGRATION_MARKER: &str = ".ethrex_migration_in_progress";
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

/// Write the datadir `src` to `dst`, which must not exist and not lie inside `src`.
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
    let src = &src.canonicalize()?;
    let dst = &resolve_new_dir(dst)?;
    if dst.starts_with(src) || src.starts_with(dst) {
        return refuse(format!("{} overlaps {}", dst.display(), src.display()));
    }

    // Holds shared locks on the datadir, its history, state and bytecode until the end, so that no
    // node starts on the source. It also refuses unfinished sync and an unknown schema.
    let mounted = Store::open_read_only(src)?;
    let entries = entries_to_copy(src)?;
    if mounted.pending_l2_rewind()?.is_some() {
        return refuse("an L2 rewind is unfinished; start the node once".into());
    }
    if let Some(path) = crate::configured_external_code_slab_paths(src)?.first() {
        return refuse(format!(
            "the bytecode is outside the datadir, in {}",
            path.display()
        ));
    }
    let floor_codes = verify_code_slab_floor_readonly(src, &src.join(CODE))?;
    let source_code = CodeSlab::open_read_only(&src.join(CODE), 0).map_err(custom)?;
    let codes = source_code.hashes_in_file_order();
    if (codes.len() as u64) < floor_codes {
        return refuse(format!(
            "the bytecode index has {} of {floor_codes} entries",
            codes.len()
        ));
    }
    let store = PosixFileStore::open_read_only_shared_lock(src.join(STATE)).map_err(custom)?;
    let source = Database::open_read_only(Arc::new(store), config()).map_err(custom)?;

    // Fails if it exists, so two runs never share one.
    create_private_dir(dst)?;
    info!("Copying the chain history");
    for name in entries {
        if name == CHAIN_HISTORY_SUBDIR {
            copy_history(&src.join(&name), &dst.join(&name))?;
        } else {
            copy_file(&src.join(&name), &dst.join(&name))?;
        }
    }
    sync_dir(dst)?;
    if let Some(parent) = dst.parent() {
        sync_dir(parent)?;
    }

    info!("Compressing the bytecode");
    let code_path = dst.join(CODE);
    let code = CodeSlab::open_or_create_compressed(&code_path, 0).map_err(custom)?;
    let stats = code
        .bulk_load(codes.iter().map(|&hash| {
            let code = source_code.get(hash)?;
            code.map(|code| (hash, code))
                .ok_or(ethrexdb::DbError::StateUnavailable)
        }))
        .map_err(custom)?;
    if stats.num_codes != codes.len() as u64 {
        return refuse(format!(
            "wrote {} of {} bytecodes",
            stats.num_codes,
            codes.len()
        ));
    }
    drop(code);
    bind_repacked_code_slab(dst, &code_path)?;

    info!("Rewriting the state");
    let state_path = dst.join(STATE);
    let state = source.migrate_to_v6(&state_path, bulk).map_err(custom)?;
    build_filter(&source, src, &state_path)?;
    let report = RepackReport {
        state: (state.source_bytes, state.target_bytes),
        code: (source_code.stats().data_bytes, stats.data_bytes),
    };
    info!(?report, "Wrote the new datadir");
    drop(mounted);
    Ok(report)
}

fn custom(error: impl std::fmt::Display) -> StoreError {
    StoreError::Custom(error.to_string())
}

fn refuse<T>(why: String) -> Result<T, StoreError> {
    Err(StoreError::Custom(format!("cannot repack: {why}")))
}

fn config() -> Config {
    Config::default()
        .cache_bytes(16 * 1024 * 1024)
        .async_checkpoint(false)
}

/// `path` with everything that exists of it resolved. `path` itself must not exist.
fn resolve_new_dir(path: &Path) -> Result<PathBuf, StoreError> {
    let path = std::path::absolute(path)?;
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(_) => return refuse(format!("{} exists", path.display())),
    }
    let mut existing = path.as_path();
    let mut missing = Vec::new();
    let resolved = loop {
        match existing.symlink_metadata() {
            Ok(_) => break existing.canonicalize()?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let (Some(parent), Some(Component::Normal(name))) =
            (existing.parent(), existing.components().next_back())
        else {
            return refuse(format!("{} is not a plain path", path.display()));
        };
        missing.push(name.to_owned());
        existing = parent;
    };
    Ok(missing
        .iter()
        .rev()
        .fold(resolved, |dir, name| dir.join(name)))
}

/// Names in `src` to copy. Refuses whatever says that a node has something left to do, and every
/// file of the database or of L2 that this module does not know how to carry over.
fn entries_to_copy(src: &Path) -> Result<Vec<std::ffi::OsString>, StoreError> {
    if let Some(base) = src.parent()
        && base.join(MIGRATION_MARKER).symlink_metadata().is_ok()
    {
        return refuse(format!(
            "a datadir migration in {} is unfinished",
            base.display()
        ));
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let (name, kind) = (entry.file_name(), entry.file_type()?);
        let text = name.to_string_lossy();
        let is_rebuilt = REBUILT.contains(&text.as_ref());
        let is_unknown = ["ethrexdb.", ".ethrex_", "rollup_store", "checkpoint_batch_"]
            .iter()
            .any(|prefix| text.starts_with(prefix))
            && !is_rebuilt
            && text != DATADIR_LOCK_FILENAME;
        if is_unknown {
            return refuse(format!(
                "{text} is unfinished or unsupported; start the node and stop it cleanly, L2 nodes \
                 are not supported"
            ));
        }
        let expected = if text == CHAIN_HISTORY_SUBDIR {
            kind.is_dir()
        } else {
            kind.is_file()
        };
        if !expected {
            return refuse(format!(
                "{text} is not a regular file; move it out of the datadir"
            ));
        }
        if !is_rebuilt {
            found.push(name);
        }
    }
    if !found.iter().any(|name| name == CHAIN_HISTORY_SUBDIR) {
        return refuse("there is no chain history".into());
    }
    Ok(found)
}

fn copy_history(src: &Path, dst: &Path) -> Result<(), StoreError> {
    create_private_dir(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        // The history lost writes after a disk error.
        if !entry.file_type()?.is_file() || is_taint(&name) {
            return refuse(format!("unexpected {}", entry.path().display()));
        }
        copy_file(&entry.path(), &dst.join(&name))?;
    }
    sync_dir(dst)
}

fn is_taint(name: &OsStr) -> bool {
    name.to_string_lossy().contains("taint")
}

/// Copy a file for the owner only, as `node.key` may be among them. The sync goes through the
/// descriptor that wrote, which is the one that learns of a failed write.
fn copy_file(src: &Path, dst: &Path) -> Result<(), StoreError> {
    let (mut read, mut write) = (OpenOptions::new(), OpenOptions::new());
    read.read(true);
    write.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        read.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        write.mode(0o600);
    }
    let mut out = write.open(dst)?;
    std::io::copy(&mut read.open(src)?, &mut out)?;
    out.sync_all()?;
    Ok(())
}

/// Create `dir`, which must not exist, for the owner only. Its parents get the usual mode.
fn create_private_dir(dir: &Path) -> Result<(), StoreError> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    Ok(())
}

fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// The `.sflt` next to a state file.
fn filter_path(state_path: &Path) -> PathBuf {
    let mut path = state_path.as_os_str().to_owned();
    path.push(".sflt");
    path.into()
}

/// Give the new state file a filter for the same contracts as the source's. A node learns from the
/// blocks it executes which contracts those are, and keeps the filter it finds. So without one to
/// go by there is none, and the node makes its own.
fn build_filter(source: &Database, src: &Path, state_path: &Path) -> Result<(), StoreError> {
    let found = source
        .load_storage_filter(&filter_path(&src.join(STATE)))
        .map_err(custom)?;
    if found.is_none() {
        info!("The source has no current empty-slot filter, the node will build one");
        return Ok(());
    }
    // All storage fits into the filter if it does not name contracts.
    let contracts = source.storage_filter_contracts().unwrap_or_default();
    let store = PosixFileStore::open(state_path).map_err(custom)?;
    let db = Database::open(Arc::new(store), config()).map_err(custom)?;
    let built = db
        .build_storage_filter_l3_hot_for(FILTER_BYTES, FILTER_FINGERPRINT_BITS, &contracts)
        .map_err(custom)?;
    info!(?found, ?built, "Built the empty-slot filter");
    if !db
        .save_storage_filter(&filter_path(state_path))
        .map_err(custom)?
    {
        return refuse("the empty-slot filter was not saved".into());
    }
    db.shutdown().map_err(custom)
}
