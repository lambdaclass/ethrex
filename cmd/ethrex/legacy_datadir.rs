//! Recovery of data directories that this release cannot read.
//!
//! Releases up to v36.0.0-rc.2 kept the chain history, and before v35 also the state, in RocksDB.
//! This release has no RocksDB, so it cannot open or convert such a database. An unattended node
//! that gets the new image has to come back without help, so startup takes the old database out of
//! the way and syncs again:
//!
//! - It is moved into `<datadir>/ethrex_legacy_db.<unix time>/` if the disk also has room for a
//!   fresh sync. That is a rename on the same file system, and it can be undone.
//! - Otherwise it is deleted, since a node that fills its disk does not come back either. The data
//!   of a snap sync node can be downloaded again.
//! - A database that was created by, or is started with, `--syncmode full` is never deleted: its
//!   history may not be available from peers. It is moved also if the space is short.
//!
//! `ETHREX_LEGACY_DATADIR` overrides this: `move`, `delete`, or `refuse` to stop with an error. Turning
//! off `auto_reset_on_mismatch` also means `refuse`.
//!
//! Only names that ethrex itself gives to database files are touched ([`is_legacy_entry`]), never
//! the node key, the JWT secret, peers, logs or anything unknown. A journal is written first and
//! removed last, so a run that is killed halfway is finished by the next one with the same action.
//! L2 data directories, databases of another network and databases of a newer ethrex are left to the
//! checks that refuse them.

use crate::{
    config::SelfHealConfig,
    initializers::{MIGRATION_MARKER_FILENAME, is_network_datadir_suffix_name},
    labs_self_heal::{
        DatadirLock, ExpectedDbIdentity, TRANSITION_MARKER_FILENAME, atomic_write_json,
        detect_existing_datadir_state, env_flag_override, fsync_dir, has_l2_datadir_artifacts,
        is_wipeable_db_dir, is_wipeable_db_file, now_unix_secs, parse_hex_h256_strict,
        read_env_utf8_strict, read_storage_meta_checked, read_transition_marker_backends,
        validate_identity_symlinks_for_wipe,
    },
};
use ethrex_storage::{MigratingDbState, error::StoreError};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tracing::{info, warn};

pub const LEGACY_DATADIR_ENV: &str = "ETHREX_LEGACY_DATADIR";
/// Starts with `ethrex_`, which every reset of the datadir preserves.
pub const LEGACY_BACKUP_DIR_PREFIX: &str = "ethrex_legacy_db.";
const JOURNAL_FILENAME: &str = ".ethrex_legacy_recovery.json";

const GIB: u64 = 1 << 30;
/// Free space that a fresh Mainnet snap sync needs: it peaks at about 300 GiB.
const MAINNET_SYNC_RESERVE: u64 = 320 * GIB;
/// Node files that move along when the datadir gets a subdirectory for its network.
const IDENTITY_FILES: [&str; 2] = ["node.key", "node_config.json"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyDatadirPolicy {
    Auto,
    Move,
    Delete,
    Refuse,
}

impl LegacyDatadirPolicy {
    /// The variable wins. Without it, an operator who turned automatic resets off is respected.
    pub fn resolve(self_heal: &SelfHealConfig) -> Result<Self, StoreError> {
        let raw = read_env_utf8_strict(LEGACY_DATADIR_ENV)?;
        if raw.as_deref().is_none_or(|v| v.trim().is_empty())
            && env_flag_override("ETHREX_AUTO_RESET_ON_MISMATCH")?
                .or(self_heal.auto_reset_on_mismatch)
                == Some(false)
        {
            return Ok(Self::Refuse);
        }
        Self::parse(raw.as_deref())
    }

    fn parse(raw: Option<&str>) -> Result<Self, StoreError> {
        match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("" | "auto") => Ok(Self::Auto),
            Some("move") => Ok(Self::Move),
            Some("delete") => Ok(Self::Delete),
            Some("refuse") => Ok(Self::Refuse),
            Some(other) => Err(StoreError::Custom(format!(
                "invalid {LEGACY_DATADIR_ENV} value '{other}'; expected auto, move, delete or refuse"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    /// Into this directory, a name inside the datadir.
    Move(String),
    Delete,
}

/// A legacy database, and what startup does with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyDatadir {
    pub dir: PathBuf,
    action: Action,
    /// An earlier run was interrupted.
    resumed: bool,
    legacy_bytes: u64,
    available_bytes: Option<u64>,
    reserve_bytes: u64,
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

impl LegacyDatadir {
    pub fn describe_plan(&self) -> String {
        let what = match &self.action {
            Action::Move(name) => format!("move it to {}", self.dir.join(name).display()),
            Action::Delete => "delete it".to_string(),
        };
        format!(
            "datadir {} has a database of an older ethrex that used RocksDB ({}), which this release cannot read; startup will {what} and sync again (override with {LEGACY_DATADIR_ENV}=move|delete|refuse)",
            self.dir.display(),
            gib(self.legacy_bytes)
        )
    }
}

/// Whether `name` is part of a database of an older release. The chain history of this release is
/// not, and neither is `LOCK`, which stays held.
fn is_legacy_entry(name: &str, is_dir: bool) -> bool {
    if is_dir {
        is_wipeable_db_dir(name)
            && name != ethrex_storage::CHAIN_HISTORY_SUBDIR
            && name != ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR
            && !ethrex_storage::is_pure_rust_history_init_dirname(name)
    } else {
        is_wipeable_db_file(name) || name == TRANSITION_MARKER_FILENAME
    }
}

fn io_error(what: &str, path: &Path, err: io::Error) -> StoreError {
    StoreError::Custom(format!("failed to {what} {}: {err}", path.display()))
}

/// Paths of the legacy database in `dir`, and whether each is a directory.
fn legacy_entries(dir: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let is_dir = entry.file_type()?.is_dir();
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| is_legacy_entry(name, is_dir))
        {
            entries.push((entry.path(), is_dir));
        }
    }
    entries.sort();
    Ok(entries)
}

/// Disk space that `path` and everything below it take. Follows no symlinks.
fn allocated_bytes(path: &Path) -> io::Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    let mut total = std::os::unix::fs::MetadataExt::blocks(&meta) * 512;
    #[cfg(not(unix))]
    let mut total = meta.len();
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            total += allocated_bytes(&entry?.path())?;
        }
    }
    Ok(total)
}

fn read_journal(dir: &Path) -> Result<Option<Action>, StoreError> {
    let path = dir.join(JOURNAL_FILENAME);
    let Some(raw) = ethrex_storage::read_datadir_regular_file_safe(dir, JOURNAL_FILENAME)? else {
        return Ok(None);
    };
    let action: Action = serde_json::from_slice(&raw)
        .map_err(|e| StoreError::Custom(format!("failed to parse {}: {e}", path.display())))?;
    if let Action::Move(name) = &action
        && !name
            .strip_prefix(LEGACY_BACKUP_DIR_PREFIX)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(StoreError::Custom(format!(
            "{} names an unexpected directory '{name}'",
            path.display()
        )));
    }
    Ok(Some(action))
}

/// Whether `dir` has a database that only older releases can read.
fn is_legacy(dir: &Path) -> Result<bool, StoreError> {
    // Startup refuses a symlinked datadir.
    let is_real_dir = fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir());
    if !is_real_dir || has_l2_datadir_artifacts(dir)? {
        return Ok(false);
    }
    let layout = ethrex_storage::inspect_datadir_layout(dir)?;
    if layout.has_any_pure_rust() {
        return Ok(false);
    }
    // Written by a newer ethrex, which is not a legacy database.
    if ethrex_storage::store::read_store_schema_version(dir)?
        .is_some_and(|found| found > ethrex_storage::ETHREXDB_STORE_SCHEMA_VERSION)
    {
        return Ok(false);
    }
    if read_journal(dir)?.is_some() || layout.has_rocksdb_files {
        return Ok(true);
    }
    // An older release was killed while it reset the database for one of its own backends.
    if dir.join(TRANSITION_MARKER_FILENAME).exists() {
        let (source, target) = read_transition_marker_backends(dir)?;
        return Ok(
            target != "ethrexdb-pure" || source.is_some_and(|source| source != "ethrexdb-pure")
        );
    }
    // An `ethrexdb.dat` that nothing ties to an older release may be a damaged database of this one,
    // which has to be kept.
    let recorded = read_storage_meta_checked(dir)?.map(|meta| meta.backend);
    let (detected, _, _) = detect_existing_datadir_state(dir)?;
    Ok(match recorded.as_deref() {
        Some(backend) => backend != "ethrexdb-pure",
        None => detected.as_deref() == Some("rocksdb"),
    })
}

/// Free space to keep for the new sync. Other networks are smaller than Mainnet, so the old
/// database tells: the staging area and the new database take less than twice its size.
fn sync_reserve(chain_id: u64, legacy_bytes: u64) -> u64 {
    if chain_id == 1 {
        MAINNET_SYNC_RESERVE
    } else {
        legacy_bytes
            .saturating_mul(2)
            .saturating_add(20 * GIB)
            .min(MAINNET_SYNC_RESERVE)
    }
}

/// Decides what to do with a legacy database. `available` overrides the free space, for tests.
fn plan_dir(
    dir: &Path,
    expected: &ExpectedDbIdentity,
    policy: LegacyDatadirPolicy,
    available: Option<u64>,
) -> Result<LegacyDatadir, StoreError> {
    let meta = read_storage_meta_checked(dir)?;
    let mut legacy_bytes = 0;
    for (path, _) in legacy_entries(dir).map_err(|e| io_error("list", dir, e))? {
        legacy_bytes += allocated_bytes(&path).map_err(|e| io_error("measure", &path, e))?;
    }
    let available_bytes = match available {
        Some(bytes) => Some(bytes),
        None => ethrex_storage::probe_directory_readonly(dir)?.available_bytes,
    };
    let reserve_bytes = sync_reserve(expected.chain_id, legacy_bytes);
    let journal = read_journal(dir)?;
    let resumed = journal.is_some();
    let action = match journal {
        Some(action) => action,
        None => {
            if let Some(meta) = &meta {
                let other_chain = meta.chain_id.is_some_and(|id| id != expected.chain_id);
                let other_genesis = match meta.genesis_hash.as_deref() {
                    Some(raw) => parse_hex_h256_strict(raw)? != expected.genesis_hash,
                    None => false,
                };
                if other_chain || other_genesis {
                    return Err(StoreError::IncompatibleChainConfig);
                }
            }
            // Releases before v35 did not record the mode. The same command line runs again, so its
            // mode counts then.
            let snap_only = expected.sync_mode == "snap"
                && meta
                    .and_then(|m| m.sync_mode)
                    .is_none_or(|mode| mode == "snap");
            let fits = available_bytes.is_none_or(|free| free >= reserve_bytes);
            let delete = match policy {
                LegacyDatadirPolicy::Auto => snap_only && !fits,
                LegacyDatadirPolicy::Move => false,
                LegacyDatadirPolicy::Delete => true,
                LegacyDatadirPolicy::Refuse => {
                    return Err(StoreError::Custom(format!(
                        "datadir {} has a RocksDB database of an older ethrex, which this release cannot read, and {LEGACY_DATADIR_ENV}=refuse or auto_reset_on_mismatch=false (ETHREX_AUTO_RESET_ON_MISMATCH=0) is set. Nothing was changed. Set {LEGACY_DATADIR_ENV}=auto to sync again, use an empty --datadir, or go back to the older release",
                        dir.display()
                    )));
                }
            };
            if delete {
                Action::Delete
            } else {
                Action::Move(format!("{LEGACY_BACKUP_DIR_PREFIX}{}", now_unix_secs()))
            }
        }
    };
    Ok(LegacyDatadir {
        dir: dir.to_path_buf(),
        action,
        resumed,
        legacy_bytes,
        available_bytes,
        reserve_bytes,
    })
}

/// Whether the database in `base`, from before datadirs had a subdirectory per network, would be
/// the one of this node. Mirrors when startup migrates such a database into `datadir`.
fn base_is_ours(base: &Path, datadir: &Path) -> Result<bool, StoreError> {
    if base == datadir || !base.is_dir() || base.join(MIGRATION_MARKER_FILENAME).exists() {
        return Ok(false);
    }
    if datadir.is_dir()
        && !is_legacy(datadir)?
        && matches!(
            ethrex_storage::inspect_migrating_db_state(datadir)?,
            MigratingDbState::ValidDb | MigratingDbState::InterruptedTransition
        )
    {
        return Ok(false);
    }
    for entry in fs::read_dir(base).map_err(|e| io_error("list", base, e))? {
        let entry = entry.map_err(|e| io_error("list", base, e))?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(is_network_datadir_suffix_name)
            && entry.path() != datadir
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Legacy databases that startup would take out of the way. Changes nothing.
pub fn plan(
    base: &Path,
    datadir: &Path,
    expected: &ExpectedDbIdentity,
    no_migrate: bool,
    policy: LegacyDatadirPolicy,
) -> Result<Vec<LegacyDatadir>, StoreError> {
    let mut found = Vec::new();
    if is_legacy(datadir)? {
        found.push(plan_dir(datadir, expected, policy, None)?);
    }
    if !no_migrate && base_is_ours(base, datadir)? && is_legacy(base)? {
        match plan_dir(base, expected, policy, None) {
            Ok(plan) => found.push(plan),
            // The database of another network stays where it is.
            Err(StoreError::IncompatibleChainConfig) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(found)
}

/// Takes the databases of `plans` out of the way. `datadir` is the one that the node will open.
pub fn recover(plans: &[LegacyDatadir], datadir: &Path) -> Result<(), StoreError> {
    for plan in plans {
        let lock = DatadirLock::try_acquire(&plan.dir)?;
        if plan.dir != datadir {
            copy_identity(&plan.dir, datadir)?;
        }
        execute(&lock, plan)?;
    }
    Ok(())
}

/// The node keeps its identity if its files move to the subdirectory of the network. Copied, since
/// something else may refer to the originals.
fn copy_identity(from: &Path, to: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(to).map_err(|e| io_error("create", to, e))?;
    for name in IDENTITY_FILES {
        let (source, target) = (from.join(name), to.join(name));
        if !source.is_file() || fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        // A copy that was cut short must not become the key. `fs::copy` keeps the permissions.
        let partial = to.join(format!(".{name}.partial"));
        fs::copy(&source, &partial)
            .and_then(|_| fs::File::open(&partial)?.sync_all())
            .and_then(|()| fs::rename(&partial, &target))
            .map_err(|e| io_error("copy to", &target, e))?;
    }
    fsync_dir(to).map_err(|e| io_error("sync", to, e))
}

fn execute(lock: &DatadirLock, plan: &LegacyDatadir) -> Result<(), StoreError> {
    let dir = lock.datadir();
    // Older releases only hold `LOCK`, so this also fails if one of them still runs.
    let native_lock = ethrex_storage::acquire_history_lock_guard(dir)?;
    native_lock.verify_datadir_identity(dir)?;
    validate_identity_symlinks_for_wipe(dir)
        .map_err(|e| io_error("take the legacy database out of", dir, e))?;
    // Another process may have done it since the plan was made.
    if !is_legacy(dir)? {
        return Ok(());
    }
    if read_journal(dir)?.is_some_and(|action| action != plan.action) {
        return Err(StoreError::Custom(format!(
            "another process started to take the legacy database out of {}; start again",
            dir.display()
        )));
    }

    info!("{}", plan.describe_plan());
    let journal = dir.join(JOURNAL_FILENAME);
    if !plan.resumed {
        atomic_write_json(&journal, &plan.action).map_err(|e| io_error("write", &journal, e))?;
    }
    let entries = legacy_entries(dir).map_err(|e| io_error("list", dir, e))?;
    match &plan.action {
        Action::Move(name) => {
            let backup = dir.join(name);
            fs::create_dir_all(&backup).map_err(|e| io_error("create", &backup, e))?;
            for (path, _) in &entries {
                let target = backup.join(path.file_name().unwrap_or_default());
                if fs::symlink_metadata(&target).is_ok() {
                    return Err(StoreError::Custom(format!(
                        "{} already exists; not overwriting it with {}",
                        target.display(),
                        path.display()
                    )));
                }
                fs::rename(path, &target).map_err(|e| io_error("move", path, e))?;
            }
            fsync_dir(&backup).map_err(|e| io_error("sync", &backup, e))?;
        }
        Action::Delete => {
            for (path, is_dir) in &entries {
                if *is_dir {
                    fs::remove_dir_all(path)
                } else {
                    fs::remove_file(path)
                }
                .map_err(|e| io_error("delete", path, e))?;
            }
        }
    }
    fsync_dir(dir).map_err(|e| io_error("sync", dir, e))?;
    fs::remove_file(&journal).map_err(|e| io_error("remove", &journal, e))?;
    fsync_dir(dir).map_err(|e| io_error("sync", dir, e))?;

    let free = plan.available_bytes.map_or("unknown".to_string(), gib);
    let reserve = gib(plan.reserve_bytes);
    let short = plan
        .available_bytes
        .is_some_and(|bytes| bytes < plan.reserve_bytes);
    let done = match &plan.action {
        Action::Move(name) => {
            format!(
                "it was moved to {}, which can be deleted to free the space{}",
                dir.join(name).display(),
                if short {
                    ". THE DISK MAY FILL UP during the new sync: free some space"
                } else {
                    ""
                }
            )
        }
        Action::Delete if short => {
            "it was deleted, as the disk has no room for it next to a new sync".to_string()
        }
        Action::Delete => format!("it was deleted, as {LEGACY_DATADIR_ENV}=delete is set"),
    };
    warn!(
        datadir = %dir.display(),
        "This ethrex release no longer uses RocksDB and cannot read the existing database ({}), so {done}. \
         The node key and the JWT secret were kept. The node now syncs from scratch \
         (free space before: {free}, wanted for a new sync: {reserve})",
        gib(plan.legacy_bytes)
    );
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::labs_self_heal::{StorageDatadirMeta, write_storage_meta};
    use std::collections::BTreeMap;

    const HYBRID: &[&str] = &[
        "ethrexdb.dat",
        "ethrexdb.dat.lidx",
        "ethrexdb.code",
        "metadata.json",
        "CURRENT",
        "IDENTITY",
        "LOG",
        "LOG.old.1767000000",
        "MANIFEST-000005",
        "OPTIONS-000007",
        "000012.sst",
        "000013.log",
        "000014.blob",
        "snap1_flat_staging/shard-000",
    ];
    /// Nothing may ever happen to these.
    const KEPT: &[&str] = &[
        "node.key",
        "jwt.hex",
        "node_config.json",
        "peers.json",
        "ethrex_node.log",
        "LOG.old.backup",
        "notes.txt",
        "backup/000001.sst",
    ];

    fn identity(chain_id: u64, sync_mode: &'static str) -> ExpectedDbIdentity {
        ExpectedDbIdentity {
            chain_id,
            genesis_hash: ethrex_common::H256::repeat_byte(7),
            sync_mode,
        }
    }

    fn write(dir: &Path, names: &[&str]) {
        for name in names {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let content = match *name {
                "metadata.json" => r#"{"schema_version":5}"#.to_string(),
                name => format!("content of {name}"),
            };
            fs::write(path, content).unwrap();
        }
    }

    fn fixture(names: &[&str], sync_mode: Option<&'static str>) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), names);
        write(tmp.path(), KEPT);
        if let Some(mode) = sync_mode {
            let meta =
                StorageDatadirMeta::with_identity("ethrexdb", None, Some(&identity(1, mode)));
            write_storage_meta(tmp.path(), &meta).unwrap();
        }
        tmp
    }

    fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else if !path.ends_with("LOCK") && !path.ends_with(".ethrex_datadir.lock") {
                    let name = path.strip_prefix(root).unwrap().to_path_buf();
                    out.insert(name, fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    fn run(dir: &Path, mode: &'static str, free: u64) -> LegacyDatadir {
        assert!(is_legacy(dir).unwrap());
        let plan = plan_dir(
            dir,
            &identity(1, mode),
            LegacyDatadirPolicy::Auto,
            Some(free),
        )
        .unwrap();
        recover(std::slice::from_ref(&plan), dir).unwrap();
        assert!(!is_legacy(dir).unwrap());
        plan
    }

    fn assert_only_kept(dir: &Path) {
        let left: Vec<_> = files(dir).into_keys().collect();
        let mut kept: Vec<_> = KEPT.iter().map(PathBuf::from).collect();
        kept.sort();
        assert_eq!(left, kept);
    }

    #[test]
    fn a_legacy_database_is_moved_if_a_new_sync_also_fits() {
        for mode in [None, Some("snap")] {
            let tmp = fixture(HYBRID, mode);
            let dir = tmp.path();
            let before = files(dir);
            let plan = run(dir, "snap", MAINNET_SYNC_RESERVE);
            let Action::Move(backup) = &plan.action else {
                panic!("{plan:?}");
            };
            let moved = files(&dir.join(backup));
            for name in HYBRID.iter().map(PathBuf::from) {
                assert_eq!(moved.get(&name), before.get(&name), "{name:?}");
            }
            fs::remove_dir_all(dir.join(backup)).unwrap();
            assert_only_kept(dir);
        }
    }

    #[test]
    fn a_legacy_database_is_deleted_if_the_disk_is_too_small_for_both() {
        for names in [HYBRID, &["CURRENT"], &["LOG"], &["metadata.json"]] {
            let tmp = fixture(names, None);
            let before = files(tmp.path());
            let plan = run(tmp.path(), "snap", MAINNET_SYNC_RESERVE - 1);
            assert_eq!(plan.action, Action::Delete);
            assert_only_kept(tmp.path());
            for (name, content) in files(tmp.path()) {
                assert_eq!(before.get(&name), Some(&content));
            }
        }
    }

    #[test]
    fn a_full_sync_database_is_never_deleted() {
        for (recorded, started) in [
            (Some("full"), "snap"),
            (Some("snap"), "full"),
            (None, "full"),
            (Some("dev"), "snap"),
        ] {
            let tmp = fixture(HYBRID, recorded);
            let plan = run(tmp.path(), started, 0);
            assert!(matches!(plan.action, Action::Move(_)), "{plan:?}");
        }
    }

    #[test]
    fn an_interrupted_recovery_is_finished_with_the_same_action() {
        for action in [Action::Delete, Action::Move("ethrex_legacy_db.5".into())] {
            for cut in 0..=HYBRID.len() + 1 {
                let tmp = fixture(HYBRID, Some("snap"));
                let dir = tmp.path();
                atomic_write_json(&dir.join(JOURNAL_FILENAME), &action).unwrap();
                fs::create_dir_all(dir.join("ethrex_legacy_db.5")).unwrap();
                for (path, is_dir) in legacy_entries(dir).unwrap().into_iter().take(cut) {
                    match &action {
                        Action::Move(name) => {
                            fs::rename(&path, dir.join(name).join(path.file_name().unwrap()))
                                .unwrap()
                        }
                        Action::Delete if is_dir => fs::remove_dir_all(&path).unwrap(),
                        Action::Delete => fs::remove_file(&path).unwrap(),
                    }
                }
                // The free space would now lead to the other action.
                let free = if action == Action::Delete {
                    u64::MAX
                } else {
                    0
                };
                let plan = run(dir, "snap", free);
                assert_eq!(plan.action, action);
                let moved = files(&dir.join("ethrex_legacy_db.5")).len();
                let expected = if action == Action::Delete {
                    0
                } else {
                    HYBRID.len() + 1
                };
                assert_eq!(moved, expected, "cut {cut}");
                fs::remove_dir_all(dir.join("ethrex_legacy_db.5")).unwrap();
                assert_only_kept(dir);
            }
        }
    }

    #[test]
    fn other_databases_are_left_alone() {
        // This release's own database, an L2 one, and one of a newer ethrex.
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("chain_history")).unwrap();
        write(tmp.path(), &["ethrexdb.dat", "metadata.json"]);
        assert!(!is_legacy(tmp.path()).unwrap());
        // It lost its history: damaged, but not legacy.
        fs::remove_dir(tmp.path().join("chain_history")).unwrap();
        assert!(!is_legacy(tmp.path()).unwrap());
        let tmp = fixture(HYBRID, None);
        write(tmp.path(), &["rollup_store"]);
        assert!(!is_legacy(tmp.path()).unwrap());
        let tmp = fixture(HYBRID, None);
        fs::write(tmp.path().join("metadata.json"), r#"{"schema_version":6}"#).unwrap();
        assert!(!is_legacy(tmp.path()).unwrap());
        // An empty datadir, also one with only the files of the operator.
        assert!(!is_legacy(fixture(&[], None).path()).unwrap());

        // Another network, and a refusal that the operator asked for.
        let tmp = fixture(HYBRID, Some("snap"));
        let before = files(tmp.path());
        let auto = LegacyDatadirPolicy::Auto;
        assert!(plan_dir(tmp.path(), &identity(5, "snap"), auto, None).is_err());
        let refuse = LegacyDatadirPolicy::Refuse;
        assert!(plan_dir(tmp.path(), &identity(1, "snap"), refuse, None).is_err());
        assert_eq!(files(tmp.path()), before);
    }

    #[test]
    fn an_older_release_that_uses_the_database_is_not_disturbed() {
        let tmp = fixture(HYBRID, None);
        let auto = LegacyDatadirPolicy::Auto;
        let plan = plan_dir(tmp.path(), &identity(1, "snap"), auto, Some(0)).unwrap();
        let _running = ethrex_storage::acquire_history_lock_guard(tmp.path()).unwrap();
        let before = files(tmp.path());
        assert!(recover(&[plan], tmp.path()).is_err());
        assert_eq!(files(tmp.path()), before);
    }

    #[test]
    fn a_database_from_before_network_subdirectories_keeps_the_node_key() {
        let auto = LegacyDatadirPolicy::Auto;
        let tmp = fixture(HYBRID, None);
        let (base, datadir) = (tmp.path(), tmp.path().join("mainnet"));
        let id = identity(1, "snap");
        assert!(plan(base, &datadir, &id, true, auto).unwrap().is_empty());
        let plans = plan(base, &datadir, &id, false, auto).unwrap();
        assert_eq!(plans.len(), 1);
        recover(&plans, &datadir).unwrap();
        assert!(plan(base, &datadir, &id, false, auto).unwrap().is_empty());
        for name in KEPT {
            assert!(base.join(name).is_file(), "{name}");
        }
        assert_eq!(
            fs::read(datadir.join("node.key")).unwrap(),
            fs::read(base.join("node.key")).unwrap()
        );
        assert!(!datadir.join("jwt.hex").exists());

        // It belongs to another node if there is a datadir of another network.
        let tmp = fixture(HYBRID, None);
        fs::create_dir(tmp.path().join("sepolia")).unwrap();
        let datadir = tmp.path().join("mainnet");
        assert!(
            plan(tmp.path(), &datadir, &id, false, auto)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_interrupted_reset_of_an_older_release_is_legacy() {
        let marker = |source: &str, target: &str| {
            let tmp = tempfile::tempdir().unwrap();
            let json = format!(
                r#"{{"version":1,"reset_kind":"mismatch","source_backend":"{source}","target_backend":"{target}","reason":"r","started_unix":1}}"#
            );
            fs::write(tmp.path().join(TRANSITION_MARKER_FILENAME), json).unwrap();
            is_legacy(tmp.path()).unwrap()
        };
        assert!(marker("rocksdb", "ethrexdb"));
        assert!(marker("rocksdb", "ethrexdb-pure"));
        assert!(!marker("ethrexdb-pure", "ethrexdb-pure"));
    }

    #[test]
    fn policy_values() {
        for (raw, expected) in [
            (None, Some(LegacyDatadirPolicy::Auto)),
            (Some(""), Some(LegacyDatadirPolicy::Auto)),
            (Some(" Move "), Some(LegacyDatadirPolicy::Move)),
            (Some("delete"), Some(LegacyDatadirPolicy::Delete)),
            (Some("refuse"), Some(LegacyDatadirPolicy::Refuse)),
            (Some("yes"), None),
        ] {
            assert_eq!(LegacyDatadirPolicy::parse(raw).ok(), expected, "{raw:?}");
        }
        assert_eq!(sync_reserve(1, 0), 320 * GIB);
        assert_eq!(sync_reserve(5, 50 * GIB), 120 * GIB);
        assert_eq!(sync_reserve(5, u64::MAX), 320 * GIB);
    }
}
