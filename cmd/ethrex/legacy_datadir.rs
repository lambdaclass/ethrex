//! Recovery of data directories that this release cannot read.
//!
//! Releases up to v36.0.0-rc.2 kept the chain history, and before v35 also the state, in RocksDB.
//! This release has no RocksDB, so it cannot open or convert such a database. An unattended node
//! that gets the new image has to come back without help, so startup takes the old database out of
//! the way and syncs again:
//!
//! - It is moved into `<datadir>/ethrex_legacy_db.<unix time>/`. That is a rename on the same file
//!   system, and it can be undone.
//! - It is deleted instead if the disk has no room for it next to a new sync, since a node that fills
//!   its disk does not come back either. That takes proof that nothing irreplaceable is lost: the
//!   database records that it is from a snap sync of this network, and the node snap syncs again.
//!   Without the proof it is moved, whatever the space.
//!
//! `ETHREX_LEGACY_DATADIR` overrides this: `move`, `delete`, or `refuse` to stop with an error. Turning
//! off `auto_reset_on_mismatch` also means `refuse`, unless the variable says otherwise.
//!
//! Only names that ethrex itself gives to database files are touched ([`is_legacy_entry`]), never
//! the node key, the JWT secret, peers, logs or anything unknown. A journal is written first and
//! removed last, so a run that is killed halfway is finished by the next one with the same action.
//! L2 data directories, databases of another network and databases of a newer ethrex are left to the
//! checks that refuse them.
//!
//! A database from before datadirs had a subdirectory per network lies outside the directory that
//! this node opens and may be from another network, so it stays where it is ([`unread_base`]).

use crate::{
    config::SelfHealConfig,
    initializers::{MIGRATION_MARKER_FILENAME, is_network_datadir_suffix_name},
    labs_self_heal::{
        DatadirLock, ExpectedDbIdentity, TRANSITION_MARKER_FILENAME, atomic_write_json,
        detect_existing_datadir_state, env_flag_override, fsync_dir, has_l2_datadir_artifacts,
        is_wipeable_db_dir, is_wipeable_db_file, lock_managed_slabs_before_wipe, now_unix_secs,
        parse_hex_h256_strict, read_env_utf8_strict, read_storage_meta_checked,
        read_transition_marker_backends, read_transition_marker_identity,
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
const JOURNAL_VERSION: u32 = 1;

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
    /// The variable wins, as it is only about these databases. Without it, an operator who turned
    /// automatic resets off is respected.
    pub fn resolve(self_heal: &SelfHealConfig) -> Result<Self, StoreError> {
        let raw = read_env_utf8_strict(LEGACY_DATADIR_ENV)?;
        let mismatch_reset = env_flag_override("ETHREX_AUTO_RESET_ON_MISMATCH")?
            .or(self_heal.auto_reset_on_mismatch);
        Self::from_settings(raw.as_deref(), mismatch_reset)
    }

    fn from_settings(raw: Option<&str>, mismatch_reset: Option<bool>) -> Result<Self, StoreError> {
        match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") if mismatch_reset == Some(false) => Ok(Self::Refuse),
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

/// What an interrupted run had decided, and for which network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
    version: u32,
    chain_id: u64,
    genesis_hash: String,
    action: Action,
}

/// A legacy database, and what startup does with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyDatadir {
    dir: PathBuf,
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
            Action::Move(_) => {
                format!("move it to {LEGACY_BACKUP_DIR_PREFIX}<unix time> inside the datadir")
            }
            Action::Delete => "delete it".to_string(),
        };
        format!(
            "datadir {} has a database of an older ethrex that used RocksDB ({}), which this release cannot read; startup will {what} and sync again (override with {LEGACY_DATADIR_ENV}=move|delete|refuse)",
            self.dir.display(),
            gib(self.legacy_bytes)
        )
    }

    fn short_of_space(&self) -> bool {
        self.available_bytes
            .is_some_and(|bytes| bytes < self.reserve_bytes)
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

/// Whether `path` is a directory and not a link to one.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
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

fn read_journal(dir: &Path) -> Result<Option<Journal>, StoreError> {
    let path = dir.join(JOURNAL_FILENAME);
    let Some(raw) = ethrex_storage::read_datadir_regular_file_safe(dir, JOURNAL_FILENAME)? else {
        return Ok(None);
    };
    let journal: Journal = serde_json::from_slice(&raw)
        .map_err(|e| StoreError::Custom(format!("failed to parse {}: {e}", path.display())))?;
    let valid_action = match &journal.action {
        Action::Move(name) => name
            .strip_prefix(LEGACY_BACKUP_DIR_PREFIX)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())),
        Action::Delete => true,
    };
    if journal.version != JOURNAL_VERSION || !valid_action {
        return Err(StoreError::Custom(format!(
            "{} is not a journal of this release",
            path.display()
        )));
    }
    Ok(Some(journal))
}

/// Whether `dir` has a database that only older releases can read.
pub fn is_legacy(dir: &Path) -> Result<bool, StoreError> {
    if !is_real_dir(dir) || has_l2_datadir_artifacts(dir)? {
        return Ok(false);
    }
    // What the database says about itself comes first. This release writes its record before
    // anything else, so a damaged or half-created database of this release never counts.
    let meta = read_storage_meta_checked(dir)?;
    let recorded = meta.as_ref().map(|meta| meta.backend.as_str());
    let is_l2 = meta.as_ref().and_then(|meta| meta.sync_mode.as_deref()) == Some("l2");
    if recorded == Some("ethrexdb-pure") || is_l2 {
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
    if recorded.is_some() || read_journal(dir)?.is_some() || layout.has_substantive_rocksdb_files {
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
    // which has to be kept. What is left are remnants without any data.
    let (detected, _, _) = detect_existing_datadir_state(dir)?;
    Ok(!layout.has_ethrexdb_files
        && (layout.has_rocksdb_files || detected.as_deref() == Some("rocksdb")))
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

fn refusal(dir: &Path) -> StoreError {
    StoreError::Custom(format!(
        "datadir {} has a RocksDB database of an older ethrex, which this release cannot read, and {LEGACY_DATADIR_ENV}=refuse or auto_reset_on_mismatch=false (ETHREX_AUTO_RESET_ON_MISMATCH=0) is set. Nothing was changed by this start. Set {LEGACY_DATADIR_ENV}=auto to sync again, use an empty --datadir, or go back to the older release",
        dir.display()
    ))
}

/// Decides what to do with the legacy database in `dir`. `available` overrides the free space, for
/// tests.
fn plan_dir(
    dir: &Path,
    expected: &ExpectedDbIdentity,
    policy: LegacyDatadirPolicy,
    available: Option<u64>,
) -> Result<LegacyDatadir, StoreError> {
    if policy == LegacyDatadirPolicy::Refuse {
        return Err(refusal(dir));
    }

    // Everything that names a network has to name this one.
    let meta = read_storage_meta_checked(dir)?;
    let journal = read_journal(dir)?;
    let mut identities = Vec::new();
    if let Some(meta) = &meta {
        identities.push((meta.chain_id, meta.genesis_hash.clone()));
    }
    if let Some(journal) = &journal {
        identities.push((Some(journal.chain_id), Some(journal.genesis_hash.clone())));
    }
    if dir.join(TRANSITION_MARKER_FILENAME).exists() {
        identities.push(read_transition_marker_identity(dir)?);
    }
    for (chain_id, genesis_hash) in &identities {
        let other_genesis = match genesis_hash {
            Some(raw) => parse_hex_h256_strict(raw)? != expected.genesis_hash,
            None => false,
        };
        if other_genesis || chain_id.is_some_and(|id| id != expected.chain_id) {
            return Err(StoreError::IncompatibleChainConfig);
        }
    }

    let mut legacy_bytes = 0;
    for (path, _) in legacy_entries(dir).map_err(|e| io_error("list", dir, e))? {
        legacy_bytes += allocated_bytes(&path).map_err(|e| io_error("measure", &path, e))?;
    }
    let available_bytes = match available {
        Some(bytes) => Some(bytes),
        None => ethrex_storage::probe_directory_readonly(dir)?.available_bytes,
    };
    let mut plan = LegacyDatadir {
        dir: dir.to_path_buf(),
        action: Action::Delete,
        resumed: journal.is_some(),
        legacy_bytes,
        available_bytes,
        reserve_bytes: sync_reserve(expected.chain_id, legacy_bytes),
    };
    // Releases before v35 recorded nothing, so their databases may have the history of a full sync.
    let replaceable = expected.sync_mode == "snap"
        && meta.is_some_and(|meta| {
            meta.sync_mode.as_deref() == Some("snap")
                && meta.chain_id.is_some()
                && meta.genesis_hash.is_some()
        });
    let delete = match policy {
        LegacyDatadirPolicy::Delete => true,
        LegacyDatadirPolicy::Auto => replaceable && plan.short_of_space(),
        LegacyDatadirPolicy::Move | LegacyDatadirPolicy::Refuse => false,
    };
    if let Some(journal) = journal {
        plan.action = journal.action;
    } else if !delete {
        let mut id = now_unix_secs();
        while fs::symlink_metadata(dir.join(format!("{LEGACY_BACKUP_DIR_PREFIX}{id}"))).is_ok() {
            id += 1;
        }
        plan.action = Action::Move(format!("{LEGACY_BACKUP_DIR_PREFIX}{id}"));
    }
    Ok(plan)
}

/// What startup does with a legacy database in `datadir`, if there is one. Changes nothing.
pub fn plan(
    datadir: &Path,
    expected: &ExpectedDbIdentity,
    policy: LegacyDatadirPolicy,
) -> Result<Option<LegacyDatadir>, StoreError> {
    if !is_legacy(datadir)? {
        return Ok(None);
    }
    plan_dir(datadir, expected, policy, None).map(Some)
}

/// Takes the legacy database in `lock.datadir()` out of the way. Decides again under the locks, so
/// what happened since [`plan`] counts.
pub fn recover(
    lock: &DatadirLock,
    expected: &ExpectedDbIdentity,
    policy: LegacyDatadirPolicy,
) -> Result<(), StoreError> {
    recover_with_space(lock, expected, policy, None)
}

fn recover_with_space(
    lock: &DatadirLock,
    expected: &ExpectedDbIdentity,
    policy: LegacyDatadirPolicy,
    available: Option<u64>,
) -> Result<(), StoreError> {
    let dir = lock.datadir();
    // Older releases only hold `LOCK`, so this also fails if one of them still runs.
    let native_lock = ethrex_storage::acquire_history_lock_guard(dir)?;
    native_lock.verify_datadir_identity(dir)?;
    validate_identity_symlinks_for_wipe(dir)
        .map_err(|e| io_error("take the legacy database out of", dir, e))?;
    if !is_legacy(dir)? {
        return Ok(());
    }
    let plan = plan_dir(dir, expected, policy, available)?;
    // Another database may use the bytecode file of this one, which then has to stay.
    let _slabs = lock_managed_slabs_before_wipe(dir, &native_lock)?;

    info!("{}", plan.describe_plan());
    let journal = dir.join(JOURNAL_FILENAME);
    if !plan.resumed {
        let content = Journal {
            version: JOURNAL_VERSION,
            chain_id: expected.chain_id,
            genesis_hash: format!("{:#x}", expected.genesis_hash),
            action: plan.action.clone(),
        };
        atomic_write_json(&journal, &content).map_err(|e| io_error("write", &journal, e))?;
    }
    let entries = legacy_entries(dir).map_err(|e| io_error("list", dir, e))?;
    match &plan.action {
        Action::Move(name) => {
            let backup = dir.join(name);
            // An interrupted run may have created it already.
            if !(plan.resumed && is_real_dir(&backup)) {
                fs::create_dir(&backup).map_err(|e| io_error("create", &backup, e))?;
            }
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

    let done = match &plan.action {
        Action::Move(name) => {
            format!(
                "it was moved to {}, which can be deleted to free the space{}",
                dir.join(name).display(),
                if plan.short_of_space() {
                    ". THE DISK MAY FILL UP during the new sync: free some space"
                } else {
                    ""
                }
            )
        }
        Action::Delete if plan.resumed => {
            "it was deleted, which an interrupted start had begun".to_string()
        }
        Action::Delete if policy == LegacyDatadirPolicy::Delete => {
            format!("it was deleted, as {LEGACY_DATADIR_ENV}=delete is set")
        }
        Action::Delete => {
            "it was deleted, as the disk has no room for it next to a new sync".to_string()
        }
    };
    warn!(
        datadir = %dir.display(),
        "This ethrex release no longer uses RocksDB and cannot read the existing database ({}), so {done}. \
         The node key and the JWT secret were kept. The node now syncs from scratch \
         (free space before: {}, wanted for a new sync: {})",
        gib(plan.legacy_bytes),
        plan.available_bytes.map_or("unknown".to_string(), gib),
        gib(plan.reserve_bytes)
    );
    Ok(())
}

/// Whether `base` has a legacy database that an older release would have migrated into its new
/// subdirectory `datadir`. This release cannot tell its network and leaves it where it is.
pub fn unread_base(
    base: &Path,
    datadir: &Path,
    policy: LegacyDatadirPolicy,
) -> Result<bool, StoreError> {
    if base == datadir || !is_real_dir(base) || base.join(MIGRATION_MARKER_FILENAME).exists() {
        return Ok(false);
    }
    // The node already uses its subdirectory.
    if is_legacy(datadir)?
        || is_real_dir(datadir)
            && matches!(
                ethrex_storage::inspect_migrating_db_state(datadir)?,
                MigratingDbState::ValidDb | MigratingDbState::InterruptedTransition
            )
    {
        return Ok(false);
    }
    // The database is of another node if there is a subdirectory of another network.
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
    let found = is_legacy(base)?;
    if found && policy == LegacyDatadirPolicy::Refuse {
        return Err(refusal(base));
    }
    Ok(found)
}

/// Gives the node its key when it starts in the new subdirectory next to an [`unread_base`]. Copied,
/// since something else may refer to the originals.
pub fn adopt_base_identity(base: &Path, lock: &DatadirLock) -> Result<(), StoreError> {
    let datadir = lock.datadir();
    for name in IDENTITY_FILES {
        let (source, target) = (base.join(name), datadir.join(name));
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        // Only a file that is not there may be skipped, or the node would make a new key: a link
        // whose target is unavailable for now is an error.
        match fs::symlink_metadata(&source) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_error("read", &source, e)),
            Ok(_) => {}
        }
        let content = fs::read(&source).map_err(|e| io_error("read", &source, e))?;
        if name == "node.key" {
            secp256k1::SecretKey::from_slice(&content).map_err(|e| {
                StoreError::Custom(format!("invalid node key {}: {e}", source.display()))
            })?;
        }
        let partial = datadir.join(format!(".{name}.partial"));
        write_private(&content, &partial, &target).map_err(|e| io_error("copy to", &target, e))?;
    }
    fsync_dir(datadir).map_err(|e| io_error("sync", datadir, e))?;
    warn!(
        "This ethrex release no longer uses RocksDB and cannot read the existing database in {}, so the node syncs \
         from scratch in {}. The old database was left where it is; delete its files to free the space. \
         The node key was copied, the JWT secret was not touched",
        base.display(),
        datadir.display()
    );
    Ok(())
}

/// Writes `target` by way of `partial`. Never replaces `target` or follows a link.
fn write_private(content: &[u8], partial: &Path, target: &Path) -> io::Result<()> {
    // Left by an interrupted run. This removes a link, not what it points to.
    match fs::remove_file(partial) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(partial)?;
    io::Write::write_all(&mut file, content)?;
    file.sync_all()?;
    // Unlike a rename, this fails if the target exists.
    match fs::hard_link(partial, target) {
        Ok(()) => fs::remove_file(partial),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        // Some file systems have no hard links.
        Err(_) => fs::rename(partial, target),
    }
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
        fs::write(tmp.path().join("node.key"), [7; 32]).unwrap();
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

    const AUTO: LegacyDatadirPolicy = LegacyDatadirPolicy::Auto;

    /// Recovers `dir` with `free` bytes on the disk and returns the directory it was moved to.
    fn run(dir: &Path, mode: &'static str, free: u64) -> Option<PathBuf> {
        assert!(is_legacy(dir).unwrap());
        let lock = DatadirLock::try_acquire(dir).unwrap();
        recover_with_space(&lock, &identity(1, mode), AUTO, Some(free)).unwrap();
        assert!(!is_legacy(dir).unwrap());
        let mut backups = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains(LEGACY_BACKUP_DIR_PREFIX));
        let backup = backups.next();
        assert_eq!(backups.next(), None);
        backup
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
            let backup = run(dir, "snap", MAINNET_SYNC_RESERVE).unwrap();
            let moved = files(&backup);
            for name in HYBRID.iter().map(PathBuf::from) {
                assert_eq!(moved.get(&name), before.get(&name), "{name:?}");
            }
            fs::remove_dir_all(backup).unwrap();
            assert_only_kept(dir);
        }
    }

    #[test]
    fn a_legacy_database_is_deleted_if_the_disk_is_too_small_for_both() {
        for names in [HYBRID, &["CURRENT"], &["ethrexdb.dat"], &[]] {
            let tmp = fixture(names, Some("snap"));
            let before = files(tmp.path());
            assert_eq!(run(tmp.path(), "snap", MAINNET_SYNC_RESERVE - 1), None);
            assert_only_kept(tmp.path());
            for (name, content) in files(tmp.path()) {
                assert_eq!(before.get(&name), Some(&content));
            }
        }
    }

    #[test]
    fn a_database_that_is_not_known_to_be_from_a_snap_sync_is_never_deleted() {
        for (recorded, started) in [
            (Some("full"), "snap"),
            (Some("snap"), "full"),
            (None, "full"),
            (None, "snap"),
            (Some("dev"), "snap"),
        ] {
            let tmp = fixture(HYBRID, recorded);
            assert!(
                run(tmp.path(), started, 0).is_some(),
                "{recorded:?} {started}"
            );
        }
    }

    #[test]
    fn an_interrupted_recovery_is_finished_with_the_same_action() {
        let created = "ethrex_legacy_db.5";
        for action in [Action::Delete, Action::Move("ethrex_legacy_db.5".into())] {
            for cut in 0..=HYBRID.len() + 1 {
                let tmp = fixture(HYBRID, Some("snap"));
                let dir = tmp.path();
                let journal = Journal {
                    version: JOURNAL_VERSION,
                    chain_id: 1,
                    genesis_hash: format!("{:#x}", identity(1, "snap").genesis_hash),
                    action: action.clone(),
                };
                atomic_write_json(&dir.join(JOURNAL_FILENAME), &journal).unwrap();
                // Neither another network nor a refusal may finish it.
                let refuse = LegacyDatadirPolicy::Refuse;
                assert!(plan_dir(dir, &identity(5, "snap"), AUTO, None).is_err());
                assert!(plan_dir(dir, &identity(1, "snap"), refuse, None).is_err());
                if cut > 0 && action != Action::Delete {
                    fs::create_dir(dir.join(created)).unwrap();
                }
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
                run(dir, "snap", free);
                if action == Action::Delete {
                    assert!(!dir.join(created).exists());
                } else {
                    assert_eq!(
                        files(&dir.join(created)).len(),
                        HYBRID.len() + 1,
                        "cut {cut}"
                    );
                    fs::remove_dir_all(dir.join(created)).unwrap();
                }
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
        // It lost its history: damaged, but not legacy, also next to a file named like a log of
        // RocksDB, or if it says what it is next to more of them.
        fs::remove_dir(tmp.path().join("chain_history")).unwrap();
        assert!(!is_legacy(tmp.path()).unwrap());
        write(tmp.path(), &["LOG"]);
        assert!(!is_legacy(tmp.path()).unwrap());
        write(tmp.path(), &["CURRENT"]);
        assert!(is_legacy(tmp.path()).unwrap());
        for (backend, mode) in [("ethrexdb-pure", "snap"), ("rocksdb", "l2")] {
            let meta = StorageDatadirMeta::with_identity(backend, None, Some(&identity(1, mode)));
            write_storage_meta(tmp.path(), &meta).unwrap();
            assert!(!is_legacy(tmp.path()).unwrap(), "{backend} {mode}");
        }
        let tmp = fixture(HYBRID, None);
        write(tmp.path(), &["rollup_store"]);
        assert!(!is_legacy(tmp.path()).unwrap());
        let tmp = fixture(HYBRID, None);
        let newer = ethrex_storage::ETHREXDB_STORE_SCHEMA_VERSION + 1;
        let metadata = format!(r#"{{"schema_version":{newer}}}"#);
        fs::write(tmp.path().join("metadata.json"), metadata).unwrap();
        assert!(!is_legacy(tmp.path()).unwrap());
        // An empty datadir, also one with only the files of the operator.
        assert!(!is_legacy(fixture(&[], None).path()).unwrap());

        // Another network, and a refusal that the operator asked for.
        let tmp = fixture(HYBRID, Some("snap"));
        let before = files(tmp.path());
        assert!(plan_dir(tmp.path(), &identity(5, "snap"), AUTO, None).is_err());
        let refuse = LegacyDatadirPolicy::Refuse;
        assert!(plan_dir(tmp.path(), &identity(1, "snap"), refuse, None).is_err());
        assert_eq!(files(tmp.path()), before);
    }

    #[test]
    fn an_older_release_that_uses_the_database_is_not_disturbed() {
        let tmp = fixture(HYBRID, None);
        let lock = DatadirLock::try_acquire(tmp.path()).unwrap();
        let _running = ethrex_storage::acquire_history_lock_guard(tmp.path()).unwrap();
        let before = files(tmp.path());
        assert!(recover_with_space(&lock, &identity(1, "snap"), AUTO, Some(0)).is_err());
        assert_eq!(files(tmp.path()), before);
    }

    #[cfg(unix)]
    #[test]
    fn a_bytecode_file_that_another_database_uses_stays() {
        let tmp = fixture(HYBRID, Some("snap"));
        let before = files(tmp.path());
        let slab = fs::File::open(tmp.path().join("ethrexdb.code")).unwrap();
        let lock = DatadirLock::try_acquire(tmp.path()).unwrap();
        let recover = || recover_with_space(&lock, &identity(1, "snap"), AUTO, Some(0));
        slab.try_lock().unwrap();
        assert!(recover().is_err());
        assert_eq!(files(tmp.path()), before);
        slab.unlock().unwrap();
        recover().unwrap();
        assert_only_kept(tmp.path());
    }

    #[test]
    fn a_database_from_before_network_subdirectories_is_left_alone() {
        let tmp = fixture(HYBRID, None);
        let (base, datadir) = (tmp.path(), tmp.path().join("mainnet"));
        let before = files(base);
        assert!(unread_base(base, &datadir, AUTO).unwrap());
        fs::create_dir(&datadir).unwrap();
        assert!(unread_base(base, &datadir, AUTO).unwrap());
        // A leftover of an interrupted copy must not be followed if it is a link.
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("jwt.hex"), datadir.join(".node.key.partial"))
            .unwrap();
        let lock = DatadirLock::try_acquire(&datadir).unwrap();
        adopt_base_identity(base, &lock).unwrap();
        let mut after = files(base);
        for name in IDENTITY_FILES {
            let copy = after.remove(&Path::new("mainnet").join(name));
            assert_eq!(copy.as_ref(), before.get(Path::new(name)), "{name}");
        }
        assert_eq!(after, before);
        // Neither a refusal nor a key that cannot be read leads to a node with a new key.
        assert!(unread_base(base, &datadir, LegacyDatadirPolicy::Refuse).is_err());
        fs::remove_file(datadir.join("node.key")).unwrap();
        for broken in [true, false] {
            fs::remove_file(base.join("node.key")).unwrap();
            if broken {
                fs::write(base.join("node.key"), "short").unwrap();
            } else {
                #[cfg(unix)]
                std::os::unix::fs::symlink("/nonexistent/key", base.join("node.key")).unwrap();
            }
            assert!(adopt_base_identity(base, &lock).is_err());
            assert!(!datadir.join("node.key").exists());
        }
        // A key that is there stays.
        fs::write(datadir.join("node.key"), "own key").unwrap();
        adopt_base_identity(base, &lock).unwrap();
        assert_eq!(fs::read(datadir.join("node.key")).unwrap(), b"own key");
        assert!(!datadir.join(".node.key.partial").exists());

        // It does not matter if the node already has a database in the subdirectory, and belongs to
        // another node if there is a datadir of another network.
        write(&datadir, &["CURRENT"]);
        assert!(!unread_base(base, &datadir, AUTO).unwrap());
        let tmp = fixture(HYBRID, None);
        fs::create_dir(tmp.path().join("sepolia")).unwrap();
        assert!(!unread_base(tmp.path(), &tmp.path().join("mainnet"), AUTO).unwrap());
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
            let policy = |reset| LegacyDatadirPolicy::from_settings(raw, reset).ok();
            assert_eq!(policy(None), expected, "{raw:?}");
            // Only a value of its own overrules that resets are turned off.
            let unset = raw.is_none_or(str::is_empty);
            let refused = Some(LegacyDatadirPolicy::Refuse);
            assert_eq!(policy(Some(false)), if unset { refused } else { expected });
        }
        assert_eq!(sync_reserve(1, 0), 320 * GIB);
        assert_eq!(sync_reserve(5, 50 * GIB), 120 * GIB);
        assert_eq!(sync_reserve(5, u64::MAX), 320 * GIB);
    }
}
