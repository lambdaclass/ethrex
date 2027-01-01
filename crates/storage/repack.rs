//! Offline rewrite of an EthrexDB datadir into a new, smaller one.
//!
//! The state goes into a fresh file with denser pages, the bytecode into a compressed one, and the
//! chain history is copied, with the headers of old blocks in a compact file. The source is only read. Nothing replaces it: the caller swaps the
//! directories after checking the result.
//!
//! Only the datadir of a node that stopped cleanly is accepted. Whatever a node would finish or
//! repair when it starts is refused, because the copy would lose the trace of it.

use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ethrexdb::code_slab::Encoding;
use ethrexdb::page::{AlignedPage, RootPage};
use ethrexdb::{AnchorDensity, BulkConfig, CodeSlab, Config, Database, PosixFileStore};
use tracing::info;

use crate::api::{StorageBackend, tables::CHAIN_DATA};
use crate::backend::ethrexdb_hybrid::{
    STATE_PAGE_FILL, bind_repacked_code_slab, state_bulk_config, verify_code_slab_floor_readonly,
};
use crate::backend::pure_rust_history::{
    ArchiveOptions, EthrexDbChainHistory, open_read_only_with_archived_end,
};
use crate::error::StoreError;
use crate::migrations::write_metadata_version_in;
use crate::store::{
    HEADERS_PER_ARCHIVE, RECENT_HEADERS, chain_data_key, decode_block_number,
    read_store_schema_version,
};
use crate::utils::ChainDataIndex;
use crate::{
    CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, ETHREXDB_FIRST_SCHEMA_VERSION,
    ETHREXDB_STORE_SCHEMA_VERSION, STORE_METADATA_FILENAME, Store, StoreConfig,
};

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
/// Empty files, created anew: closing a copy's source would release the lock held on it.
const LOCKS: [&str; 2] = [HISTORY_LOCK, DATADIR_LOCK_FILENAME];
const HISTORY_LOCK: &str = "LOCK";
/// Left in a datadir, or its parent, while startup moves a database into its network's folder.
const MIGRATION_MARKER: &str = ".ethrex_migration_in_progress";
/// The node's `l3hot64m` empty-slot filter.
const FILTER_BYTES: usize = 64 * 1024 * 1024;
const FILTER_FINGERPRINT_BITS: u8 = 7;

/// The version of an output until it is finished. No release opens it, so a run that stopped early leaves
/// nothing that a node would take for its own or for a new datadir.
const UNFINISHED_VERSION: u64 = u64::MAX;

/// How full to make the pages of the new state file, from 0 to 1.
#[derive(Clone, Copy, Debug)]
pub struct PageFill {
    /// Leaves with free space take new rows without splitting, but cost space and reads.
    pub leaf: f64,
    pub branch: f64,
}

impl Default for PageFill {
    /// The one of a node that syncs.
    fn default() -> Self {
        let (leaf, branch) = STATE_PAGE_FILL;
        Self { leaf, branch }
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
/// It is made in a directory `.NAME.repacking` next to `dst` and moves to `dst` once it is complete and the
/// state's root matched the source's. What a failed run leaves there no node opens, and it has to be
/// removed by hand before the next run.
///
/// Every path starts at an open directory. So it does not matter if a directory further up is renamed
/// meanwhile, and another one gets its path. If `src` itself is renamed or changed, the run fails.
pub fn repack_datadir(src: &Path, dst: &Path, fill: PageFill) -> Result<RepackReport, StoreError> {
    let bulk = BulkConfig {
        target_leaf_fill: fill.leaf,
        target_branch_fill: fill.branch,
        ..state_bulk_config()
    };
    bulk.validate().map_err(custom)?;
    let src = &src.canonicalize()?;
    let dst = &resolve_new_dir(dst)?;
    if dst.starts_with(src) || src.starts_with(dst) {
        return refuse(format!("{} overlaps {}", dst.display(), src.display()));
    }

    let (Some(parent), Some(name)) = (src.parent(), src.file_name()) else {
        return refuse(format!("{} has no name", src.display()));
    };
    let source_parent = open_dir(parent)?;
    let shown = src;
    let src = &path_of(&source_parent)?.join(name);
    let source_dir = open_dir(src)?;
    let files = &path_of(&source_dir)?;
    let changed = dir_change_time(&source_dir)?;
    // Shared locks on the datadir, its state and bytecode, so that no node starts on the source. The
    // mount also refuses unfinished sync and an unknown schema, and writes nothing.
    let (mounted, _) = Store::open_read_only_strict_with_config(src, StoreConfig::default(), None)?;
    let version = read_store_schema_version(files)?;
    if !version.is_some_and(|version| {
        (ETHREXDB_FIRST_SCHEMA_VERSION..=ETHREXDB_STORE_SCHEMA_VERSION).contains(&version)
    }) {
        return refuse(format!(
            "{} has no supported schema version; start the node once if it is from a release candidate \
             of v35",
            shown.display()
        ));
    }
    // The mount reads the history without a lock of its own. This is the one its writers take, and
    // taking it would make the file.
    if !src.join(HISTORY_LOCK).try_exists()? {
        return refuse(format!(
            "{} has no {HISTORY_LOCK} file, as a fresh clone; start and stop the node once",
            shown.display()
        ));
    }
    let _history = crate::acquire_history_lock_guard(src)?;
    let entries = entries_to_copy(src, files)?;
    if mounted.pending_l2_rewind()?.is_some() {
        return refuse("an L2 rewind is unfinished; start the node once".into());
    }
    if let Some(path) = crate::configured_external_code_slab_paths(src)?.first() {
        return refuse(format!(
            "the bytecode is outside the datadir, in {}",
            path.display()
        ));
    }
    // Nothing of what the history calls durable is missing in the file, and nothing of what is in the
    // file is missing in the index, which says what to copy.
    verify_code_slab_floor_readonly(src, &files.join(CODE))?;
    let source_code = CodeSlab::open_read_only(&files.join(CODE), 0).map_err(custom)?;
    source_code.scrub_all().map_err(custom)?;
    let codes = source_code.hashes_in_file_order();
    let store = PosixFileStore::open_read_only_shared_lock(files.join(STATE)).map_err(custom)?;
    let source = Database::open_read_only(Arc::new(store), config()).map_err(custom)?;

    let out = Output::new(dst)?;
    info!("Copying the chain history");
    for name in entries {
        // The output has its own version since `Output::new`.
        if name == STORE_METADATA_FILENAME {
            continue;
        }
        if LOCKS.iter().any(|lock| name == *lock) {
            create_file(&out.files.join(&name))?.sync_all()?;
        } else if name == CHAIN_HISTORY_SUBDIR {
            copy_history(&files.join(&name), &out.files.join(&name))?;
        } else {
            copy_file(&files.join(&name), &out.files.join(&name))?;
        }
    }
    sync_dir(&out.files)?;

    info!("Compressing the bytecode");
    let code_path = out.files.join(CODE);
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
    bind_repacked_code_slab(&out.history()?, &code_path)?;

    info!("Compacting the headers");
    let headers = archive_headers(&out.history()?)?;
    info!(headers, "Compacted the headers");

    info!("Rewriting the state");
    let state_path = out.files.join(STATE);
    let state = source.migrate_to_v6(&state_path, bulk).map_err(custom)?;
    let source_filter = filter_path(&files.join(STATE));
    build_filter(&source, &source_filter, &state_path, FILTER_BYTES)?;
    // A rename changes the time as well. So the locks and checks above, which go by the name in the
    // parent, were those of this directory, also if it was moved away and back.
    if !is_same_dir(src, &source_dir)? || dir_change_time(&source_dir)? != changed {
        return refuse(format!(
            "{} was moved or changed meanwhile",
            shown.display()
        ));
    }
    out.finish()?;
    let report = RepackReport {
        state: (state.source_bytes, state.target_bytes),
        code: (source_code.stats().data_bytes, stats.data_bytes),
    };
    info!(?report, "Wrote the new datadir");
    drop(mounted);
    Ok(report)
}

/// What in a datadir has not the compact format that [`repack_datadir`] writes, for messages. Empty if
/// everything has.
///
/// Only reads. No node may run on the datadir. It looks at the formats, not at how full the state's
/// pages are or whether they are in the order of their keys, which blocks change over time.
pub fn what_is_not_compact(datadir: &Path) -> Result<Vec<&'static str>, StoreError> {
    let mut found = Vec::new();
    if read_store_schema_version(datadir)? != Some(ETHREXDB_STORE_SCHEMA_VERSION) {
        found.push("old schema version");
    }

    let mut state = File::open(datadir.join(STATE))?;
    let mut densities = Vec::new();
    for slot in 0..2 {
        let mut page = AlignedPage::zeroed();
        state.read_exact(&mut page.0)?;
        if RootPage::decode_with_major(&page, slot).is_ok() {
            densities.push(RootPage::anchor_density(&page));
        }
    }
    match densities.as_slice() {
        [] => return Err(custom("the state file has no valid root page")),
        all if all.contains(&AnchorDensity::Dense) => found.push("dense Merkle anchors"),
        _ => {}
    }

    let mut header = [0; 12];
    File::open(datadir.join(CODE))?.read_exact(&mut header)?;
    let [.., a, b, c, d] = header;
    let version = u32::from_le_bytes([a, b, c, d]);
    match Encoding::from_version(version) {
        Some(Encoding::Tagged) => {}
        Some(Encoding::Raw) => found.push("uncompressed bytecode"),
        None => {
            return Err(custom(format!(
                "unknown version {version} of the bytecode file"
            )));
        }
    }

    let (history, archived) = open_read_only_with_archived_end(datadir)?
        .ok_or_else(|| custom("the datadir has no chain history"))?;
    let head = chain_data_key(ChainDataIndex::LatestBlockNumber);
    let head = history.get(CHAIN_DATA, &head)?.map(decode_block_number);
    // A node moves headers once enough of them are old and final, so some are always left.
    let left = head.transpose()?.unwrap_or(0).saturating_sub(archived);
    if left >= 2 * RECENT_HEADERS + HEADERS_PER_ARCHIVE {
        found.push("old headers outside of compact files");
    }
    Ok(found)
}

/// The new datadir while it is made. It is the directory `db` in one of its own, which is open and where nobody
/// else has anything to do. So it does not matter if that one is renamed, and another gets its path.
///
/// One gap is left: EthrexDB saves the index of the bytecode by the path that it found when it made the file.
/// If another `.NAME.repacking` with a `db` in it takes the place of this one while the bytecode is written,
/// it gets an `ethrexdb.code.cidx`. The run fails if its own index is then missing or old.
struct Output {
    /// Of the new datadir.
    parent: File,
    name: OsString,
    /// `.NAME.repacking` in `parent`.
    outer: File,
    dir: File,
    /// `dir`, by the descriptor of `outer`.
    files: PathBuf,
    shown: PathBuf,
}

impl Output {
    /// Fails if another run is making `dst`, or left something.
    fn new(dst: &Path) -> Result<Self, StoreError> {
        let (Some(parent), Some(name)) = (dst.parent(), dst.file_name()) else {
            return refuse(format!("{} has no name", dst.display()));
        };
        crate::store::create_dir_all_and_fsync_ancestors(parent)?;
        let (shown, parent) = (dst.to_owned(), open_dir(parent)?);
        let outer_path = path_of(&parent)?.join(outer_name(name));
        create_private_dir(&outer_path).map_err(|error| match error {
            StoreError::IoError(e) if e.kind() == ErrorKind::AlreadyExists => custom(format!(
                "cannot repack: {} is what another run is writing or left; remove it if none runs",
                shown.with_file_name(outer_name(name)).display()
            )),
            error => error,
        })?;
        let outer = open_dir(&outer_path)?;
        let files = path_of(&outer)?.join(UNFINISHED_DIR);
        create_private_dir(&files)?;
        let dir = open_dir(&files)?;
        write_metadata_version_in(&dir, UNFINISHED_VERSION)?;
        outer.sync_all()?;
        let name = name.to_owned();
        Ok(Self {
            parent,
            name,
            outer,
            dir,
            files,
            shown,
        })
    }

    /// Makes it a datadir that a node opens, and moves it to where it belongs.
    fn finish(&self) -> Result<(), StoreError> {
        write_metadata_version_in(&self.dir, ETHREXDB_STORE_SCHEMA_VERSION)?;
        if !is_same_dir(&self.files, &self.dir)? {
            return refuse(format!("the output for {} was moved", self.shown.display()));
        }
        let parent = path_of(&self.parent)?;
        rename_new(&self.files, &parent.join(&self.name)).map_err(|error| {
            custom(format!(
                "the copy is complete, but cannot move from {}/{UNFINISHED_DIR} to {}: {error}",
                self.shown.with_file_name(outer_name(&self.name)).display(),
                self.shown.display()
            ))
        })?;
        self.parent.sync_all()?;
        self.outer.sync_all()?;
        // Empty now. If not, it is not what this run made.
        if let Err(error) = std::fs::remove_dir(parent.join(outer_name(&self.name))) {
            tracing::warn!(%error, "Could not remove the directory of the unfinished copy");
        }
        Ok(())
    }

    fn history(&self) -> Result<EthrexDbChainHistory, StoreError> {
        EthrexDbChainHistory::open(&self.files, 0)
    }
}

/// The new datadir in the directory of the run.
const UNFINISHED_DIR: &str = "db";

fn outer_name(name: &OsStr) -> OsString {
    let mut outer = OsString::from(".");
    outer.push(name);
    outer.push(".repacking");
    outer
}

/// Opens a directory, and no symlink to one.
fn open_dir(path: &Path) -> Result<File, StoreError> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = openat(CWD, path, flags, Mode::empty()).map_err(std::io::Error::from)?;
    Ok(dir.into())
}

/// A path to what is in `dir` that does not depend on where `dir` is.
fn path_of(dir: &File) -> Result<PathBuf, StoreError> {
    let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    // The path itself is a symlink to `dir`.
    match std::fs::metadata(&path) {
        Ok(found) if id(&found) == id(&dir.metadata()?) => Ok(path),
        _ => refuse("it needs /proc".into()),
    }
}

/// When `dir` was last renamed, or an entry of it made, renamed or removed.
fn dir_change_time(dir: &File) -> Result<(i64, i64), StoreError> {
    let metadata = dir.metadata()?;
    Ok((metadata.ctime(), metadata.ctime_nsec()))
}

/// Renames the directory `from` to `to`, which must not exist.
fn rename_new(from: &Path, to: &Path) -> Result<(), StoreError> {
    use rustix::{fs, io::Errno};
    match fs::renameat_with(fs::CWD, from, fs::CWD, to, fs::RenameFlags::NOREPLACE) {
        // Not every file system has it. The plain one replaces nothing but an empty directory.
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {}
        result => return Ok(result.map_err(std::io::Error::from)?),
    }
    if to.symlink_metadata().is_ok() {
        return refuse(format!("{} exists", to.display()));
    }
    Ok(std::fs::rename(from, to)?)
}

fn id(metadata: &std::fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// Whether `path` is still the directory that is open as `dir`, and not a symlink to it.
fn is_same_dir(path: &Path, dir: &File) -> Result<bool, StoreError> {
    Ok(id(&path.symlink_metadata()?) == id(&dir.metadata()?))
}

/// Moves the headers of the canonical blocks of `history` to a compact file, except the newest ones.
fn archive_headers(history: &EthrexDbChainHistory) -> Result<usize, StoreError> {
    let head = chain_data_key(ChainDataIndex::LatestBlockNumber);
    let Some(head) = history.begin_read()?.get(CHAIN_DATA, &head)? else {
        return Ok(0);
    };
    let end = decode_block_number(head)?.saturating_sub(RECENT_HEADERS - 1);
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let options = ArchiveOptions {
        threads,
        ..ArchiveOptions::default()
    };
    history.archive_headers_with(end, options, &Default::default())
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

/// Names in `src` to copy. `files` leads to the same directory. Refuses whatever says that a node has
/// something left to do, and every file of the database or of L2 that this module does not know how to
/// carry over.
fn entries_to_copy(src: &Path, files: &Path) -> Result<Vec<std::ffi::OsString>, StoreError> {
    if let Some(base) = src.parent()
        && base.join(MIGRATION_MARKER).symlink_metadata().is_ok()
    {
        return refuse(format!(
            "a datadir migration in {} is unfinished",
            base.display()
        ));
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(files)? {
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

/// Create a file for the owner only, as `node.key` may be among them.
fn create_file(path: &Path) -> Result<std::fs::File, StoreError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    Ok(options.open(path)?)
}

/// The sync goes through the descriptor that wrote, which is the one that learns of a failed write.
fn copy_file(src: &Path, dst: &Path) -> Result<(), StoreError> {
    let mut options = OpenOptions::new();
    options.read(true);
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        rustix::fs::OFlags::NOFOLLOW.bits() as i32,
    );
    let mut out = create_file(dst)?;
    std::io::copy(&mut options.open(src)?, &mut out)?;
    out.sync_all()?;
    Ok(())
}

/// Create `dir`, which must not exist, for the owner only.
fn create_private_dir(dir: &Path) -> Result<(), StoreError> {
    let mut builder = DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    Ok(())
}

fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    Ok(File::open(dir)?.sync_all()?)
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
fn build_filter(
    source: &Database,
    source_filter: &Path,
    state_path: &Path,
    max_bytes: usize,
) -> Result<(), StoreError> {
    let found = source.load_storage_filter(source_filter).map_err(custom)?;
    if found.is_none() {
        info!("The source has no current empty-slot filter, the node will build one");
        return Ok(());
    }
    // All storage fits into the filter if it does not name contracts.
    let contracts = source.storage_filter_contracts().unwrap_or_default();
    let store = PosixFileStore::open(state_path).map_err(custom)?;
    let db = Database::open(Arc::new(store), config()).map_err(custom)?;
    let built = db
        .build_storage_filter_l3_hot_for(max_bytes, FILTER_FINGERPRINT_BITS, &contracts)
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ethrexdb::key::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH, SlotHash, U256, keccak256};
    use ethrexdb::{AccountHash, AccountState, At, BulkError, EthrexStateStore};

    const SMALL: usize = 8 * 1024;

    fn account(i: u64) -> AccountHash {
        AccountHash(keccak256(&i.to_be_bytes()))
    }

    fn slot(i: u64, s: u64) -> SlotHash {
        SlotHash(keccak256(&[i.to_be_bytes(), s.to_be_bytes()].concat()))
    }

    /// A small filter holds one of the contracts 0 and 41. 1 to 40 have a few slots each.
    fn write_state(path: &Path) {
        let mut rows: Vec<_> = (0..42u64)
            .map(|i| {
                let slots = match i {
                    0 => 4_000,
                    41 => 3_800,
                    _ => 30,
                };
                let mut storage: Vec<_> = (0..slots)
                    .map(|s| (slot(i, s), U256::from_u64(s + 1)))
                    .collect();
                storage.sort_by_key(|(slot, _)| *slot);
                let state = AccountState {
                    nonce: 1,
                    balance: U256::from_u64(i),
                    storage_root: EMPTY_TRIE_HASH,
                    code_hash: EMPTY_KECCAK_HASH,
                };
                (account(i), state, storage)
            })
            .collect();
        rows.sort_by_key(|(account, ..)| *account);
        let (store, ..) = EthrexStateStore::bulk_load_v6_streaming_path(
            path,
            config(),
            1,
            keccak256(b"block"),
            BulkConfig::default(),
            rows.into_iter().map(Ok::<_, BulkError>),
        )
        .unwrap();
        store.shutdown().unwrap();
    }

    fn open(path: &Path) -> Database {
        Database::open(Arc::new(PosixFileStore::open(path).unwrap()), config()).unwrap()
    }

    /// The copy covers the contracts the source had chosen, not the largest one. A filter that does
    /// not belong to the source's state is not used at all.
    #[test]
    fn a_filter_keeps_the_contracts_of_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let [src, dst, other] = ["src.dat", "dst.dat", "other.dat"].map(|n| dir.path().join(n));
        for path in [&src, &dst, &other] {
            write_state(path);
        }
        let chosen: Vec<_> = (1..41).map(account).collect();
        let source = open(&src);
        source
            .build_storage_filter_l3_hot_for(SMALL, 7, &chosen)
            .unwrap();
        assert!(source.save_storage_filter(&filter_path(&src)).unwrap());

        build_filter(&source, &filter_path(&src), &dst, SMALL).unwrap();
        let copy = open(&dst);
        assert!(
            copy.load_storage_filter(&filter_path(&dst))
                .unwrap()
                .is_some()
        );
        let covered = copy.storage_filter_contracts().unwrap();
        assert!(chosen.iter().all(|contract| covered.contains(contract)));
        let snapshot = copy.begin_read(At::Head).unwrap();
        for i in 0..42 {
            for s in 0..30 {
                let value = snapshot.storage(account(i), slot(i, s)).unwrap();
                assert_eq!(value, Some(U256::from_u64(s + 1)));
            }
            assert_eq!(snapshot.storage(account(i), slot(i, 9_999)).unwrap(), None);
        }

        // `other` has another identity than `src`.
        std::fs::copy(filter_path(&src), dir.path().join("foreign.sflt")).unwrap();
        let foreign = open(&other);
        std::fs::remove_file(filter_path(&dst)).unwrap();
        build_filter(&foreign, &dir.path().join("foreign.sflt"), &dst, SMALL).unwrap();
        assert!(!filter_path(&dst).exists());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod output_tests {
    use super::*;

    fn version(dir: &Path) -> Option<u64> {
        read_store_schema_version(dir).unwrap()
    }

    fn opens(dir: &Path) -> bool {
        Store::new(dir, crate::EngineType::EthrexDbPureRust).is_ok()
    }

    /// Everything goes to the directory that the run made, and no node opens that before the end.
    #[test]
    fn the_output_is_the_directory_that_was_made() {
        let base = tempfile::tempdir().unwrap();
        let (up, moved) = (base.path().join("a/b"), base.path().join("moved"));
        let dst = up.join("new");
        let out = Output::new(&dst).unwrap();
        let outer = up.join(".new.repacking");
        assert!(Output::new(&dst).is_err(), "another run");
        assert!(!opens(&outer.join("db")) && !dst.exists());

        // Another directory has the path of the run's own, and then of the one above it.
        for (path, db) in [(&outer, "db"), (&up, ".new.repacking/db")] {
            std::fs::rename(path, &moved).unwrap();
            std::fs::create_dir_all(path.join(db)).unwrap();
            drop(out.history().unwrap());
            let name = format!("{}.txt", db.len());
            create_file(&out.files.join(&name)).unwrap();
            assert!(moved.join(db).join(&name).exists());
            assert_eq!(std::fs::read_dir(path.join(db)).unwrap().count(), 0);
            assert_eq!(version(&moved.join(db)), Some(UNFINISHED_VERSION));
            std::fs::remove_dir_all(path).unwrap();
            std::fs::rename(&moved, path).unwrap();
        }

        // Not a symlink to it either.
        let db = outer.join("db");
        std::fs::rename(&db, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &db).unwrap();
        assert!(out.finish().is_err() && dst.symlink_metadata().is_err());
        std::fs::remove_file(&db).unwrap();
        std::fs::rename(&moved, &db).unwrap();

        create_private_dir(&dst).unwrap();
        assert!(out.finish().is_err(), "someone made it meanwhile");
        std::fs::remove_dir(&dst).unwrap();
        out.finish().unwrap();
        assert_eq!(version(&dst), Some(ETHREXDB_STORE_SCHEMA_VERSION));
        assert!(!outer.exists());
    }

    /// It does not matter if a directory above the source leads elsewhere during the run.
    #[test]
    fn the_source_is_locked_and_read_where_it_was_opened() {
        let base = tempfile::tempdir().unwrap();
        let (up, moved) = (base.path().join("up"), base.path().join("moved"));
        std::fs::create_dir_all(up.join("src")).unwrap();
        let parent = File::open(&up).unwrap();
        let src = path_of(&parent).unwrap().join("src");
        std::fs::rename(&up, &moved).unwrap();
        std::fs::create_dir_all(up.join("src")).unwrap();
        create_file(&src.join(HISTORY_LOCK)).unwrap();
        let held = crate::acquire_history_lock_guard(&src).unwrap();
        assert!(crate::acquire_history_lock_guard(&moved.join("src")).is_err());
        assert!(!up.join("src").join(HISTORY_LOCK).exists());
        drop(held);
    }

    /// The index of the bytecode is saved by path. A run whose index went elsewhere fails, also if the
    /// directory is back in its place.
    #[test]
    fn an_index_that_went_elsewhere_is_noticed() {
        let base = tempfile::tempdir().unwrap();
        let out = Output::new(&base.path().join("new")).unwrap();
        let outer = base.path().join(".new.repacking");
        let away = base.path().join("away");
        let code_path = out.files.join(CODE);
        let code = CodeSlab::open_or_create_compressed(&code_path, 0).unwrap();
        std::fs::rename(&outer, &away).unwrap();
        std::fs::create_dir_all(outer.join("db")).unwrap();
        let bytes = vec![7; 1000];
        let hash = ethrexdb::key::keccak256(&bytes);
        code.bulk_load([Ok::<_, ethrexdb::DbError>((hash, bytes))])
            .unwrap();
        drop(code);
        std::fs::remove_dir_all(&outer).unwrap();
        std::fs::rename(&away, &outer).unwrap();
        let history = out.history().unwrap();
        assert!(bind_repacked_code_slab(&history, &code_path).is_err());
        // With its index it is accepted.
        drop(CodeSlab::open_or_create_compressed(&code_path, 0).unwrap());
        bind_repacked_code_slab(&history, &code_path).unwrap();
    }

    /// A move of the source is seen, also if it is back, and does not change what is read.
    #[test]
    fn the_source_is_the_directory_that_was_opened() {
        let base = tempfile::tempdir().unwrap();
        let (src, away) = (base.path().join("src"), base.path().join("away"));
        create_private_dir(&src).unwrap();
        std::fs::write(src.join(CODE), b"ours").unwrap();
        let dir = File::open(&src).unwrap();
        let (files, changed) = (path_of(&dir).unwrap(), dir_change_time(&dir).unwrap());
        // The time of a file system moves on in steps of some milliseconds.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::read(files.join(CODE)).unwrap();
        assert_eq!(dir_change_time(&dir).unwrap(), changed);

        std::fs::rename(&src, &away).unwrap();
        create_private_dir(&src).unwrap();
        std::fs::write(src.join(CODE), b"other").unwrap();
        assert_eq!(std::fs::read(files.join(CODE)).unwrap(), b"ours");
        std::fs::remove_dir_all(&src).unwrap();
        std::fs::rename(&away, &src).unwrap();
        assert!(is_same_dir(&src, &dir).unwrap());
        assert_ne!(dir_change_time(&dir).unwrap(), changed);

        // A symlink could lead to another one for a while without a change of ours.
        std::fs::rename(&src, &away).unwrap();
        std::os::unix::fs::symlink(&away, &src).unwrap();
        assert!(!is_same_dir(&src, &dir).unwrap());
        assert!(open_dir(&src).is_err());
    }
}
