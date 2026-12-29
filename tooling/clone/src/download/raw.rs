//! Use the files of a signed snapshot as they are. The signature says who made them. Everything that
//! can be checked against the trusted block is checked here again, so that a publisher's mistake,
//! damage before signing or a stolen key does not go unnoticed. That includes the hashes that the
//! database keeps next to the accounts and slots.
use super::{Sidecar, Target, bad, check_history, check_logs};
use crate::{bundle, timed};
use anyhow::{Context, Result, anyhow};
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, ETHREXDB_STATE_FILENAME,
    merkle_audit::{audit_merkle, is_wrong_data},
};
use ethrexdb::{DbError, DiffError, PosixFileStore};
use std::{
    collections::HashSet,
    fs::{self, File, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
};

/// The storage engine reports damage and a lack of memory or file handles alike. The files are what
/// the publisher signed, so do not blame them, and keep the download.
const UNSURE: &str = "the files are the ones that were signed, but checking them failed. If this happens again and is no local problem, start over with --discard-partial and name another snapshot with --manifest";

const WRONG_ROOT: &str = "the accounts and slots do not have the trusted state root";

/// Turn the downloaded files at `dir` into a checked datadir. `history_from` is the first block
/// whose body and receipts the publisher claims to have checked.
pub(super) fn adopt(
    dir: &Path,
    files: &[Sidecar],
    target: &Target<'_>,
    history_from: u64,
    deep: bool,
) -> Result<()> {
    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    keep_only(dir, files)?;
    File::create_new(dir.join(DATADIR_LOCK_FILENAME))?;
    check_logs(files).map_err(bad)?;
    // Different files, and both take minutes on Mainnet.
    let (state, history) = std::thread::scope(|scope| {
        let state = scope.spawn(|| check_state(dir, target, deep));
        let history = check_rest(dir, target, history_from);
        (state.join(), history)
    });
    state.map_err(|_| anyhow!("the state check crashed"))??;
    history
}

/// Only a wrong root is surely not a local problem.
fn classify(err: DbError) -> anyhow::Error {
    match err {
        DbError::Diff(
            DiffError::StateRootMismatch { .. } | DiffError::StorageRootMismatch { .. },
        ) => bad(WRONG_ROOT),
        err => anyhow::Error::from(err).context(UNSURE),
    }
}

fn check_state(dir: &Path, target: &Target<'_>, deep: bool) -> Result<()> {
    let path = dir.join(ETHREXDB_STATE_FILENAME);
    let db = crate::open(&path).context(UNSURE)?;
    let head = db.durable_head().block;
    if (head.number, head.hash.0) != (target.header.number, target.hash.0) {
        return Err(bad("the state is of another block"));
    }
    let root = if deep {
        // Includes the other branch.
        timed("checked state pages and root", || {
            db.scrub_all_pages().map_err(classify)
        })?;
        head.state_root
    } else {
        timed("audited state pages", || {
            db.audit_allocator().context(UNSURE)
        })?;
        head.state_root
    };
    if root.0 != target.header.state_root.0 {
        return Err(bad(WRONG_ROOT));
    }
    // From accounts and slots alone, and then every hash that is stored next to them.
    timed("recomputed state root and stored hashes", || {
        let pages = PosixFileStore::open_read_only_shared_lock(&path)?;
        audit_merkle(&db, &pages, target.header.state_root).map_err(|err| {
            if is_wrong_data(&err) {
                bad(format!("{WRONG_ROOT}: {err}"))
            } else {
                anyhow::Error::from(err).context(UNSURE)
            }
        })
    })?;
    Ok(())
}

/// History files, all headers back to genesis, stored bodies and receipts, and the bytecode of every
/// account.
fn check_rest(dir: &Path, target: &Target<'_>, history_from: u64) -> Result<()> {
    let (store, anchor, _) = bundle::mount(dir).context(UNSURE)?;
    let expected = bundle::Anchor::new(
        target.genesis.config.chain_id,
        target.genesis.get_block().hash(),
        target.header,
        target.hash,
    );
    if anchor != expected || store.get_chain_config() != target.genesis.config {
        return Err(bad("the database is of another chain or block"));
    }
    let first = timed("checked recent history", || {
        check_history(dir, target.header, history_from).context(UNSURE)
    })?;
    if first > history_from {
        return Err(bad(format!(
            "the publisher claims history from block {history_from}, but it is good from {first} only"
        )));
    }
    Ok(())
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
