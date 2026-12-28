//! Use the files of a signed snapshot as they are. The signature vouches for all of them, and the
//! publisher checked them before signing. What is checked here again is that they fit together and
//! that the accounts and slots have the state root of the trusted block.
use super::{Sidecar, Target, bad};
use crate::{bundle, timed};
use anyhow::{Result, ensure};
use ethrex_storage::{CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, ETHREXDB_STATE_FILENAME};
use std::{
    collections::HashSet,
    fs::{self, File, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
};

/// Turn the downloaded files at `dir` into a checked datadir. Return the first block with body and
/// receipts.
pub(super) fn adopt(dir: &Path, files: &[Sidecar], target: &Target<'_>) -> Result<u64> {
    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    keep_only(dir, files)?;
    File::create_new(dir.join(DATADIR_LOCK_FILENAME))?;
    let root = timed("recomputed state root", || {
        let db = crate::open(&dir.join(ETHREXDB_STATE_FILENAME)).map_err(bad)?;
        let head = db.durable_head().block;
        if (head.number, head.hash.0) != (target.header.number, target.hash.0) {
            return Err(bad("the state is of another block"));
        }
        db.verify_inline_merkle_v2().map_err(bad)
    })?;
    if root.0 != target.header.state_root.0 {
        return Err(bad(
            "the accounts and slots do not have the trusted state root",
        ));
    }
    let store = bundle::attach(dir).map_err(bad)?;
    ensure!(
        store.get_chain_config() == target.genesis.config,
        "the snapshot was made with another chain configuration. Without --trusted-key the database is built with your own"
    );
    Ok(store.get_earliest_block_number_sync()?)
}

/// Remove what an earlier attempt may have added. The storage engine would read stray history
/// files.
fn keep_only(dir: &Path, files: &[Sidecar]) -> Result<()> {
    let known: HashSet<_> = files.iter().map(|file| dir.join(&file.name)).collect();
    let history = dir.join(CHAIN_HISTORY_SUBDIR);
    for parent in [dir, &history] {
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let path = entry.path();
            if path == history || known.contains(&path) {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
    }
    Ok(())
}
