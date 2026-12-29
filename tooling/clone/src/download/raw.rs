//! Use the files of a signed snapshot as they are. The signature says who made them. Everything that
//! can be checked against the trusted block is checked here again, so that a publisher's mistake,
//! damage before signing or a stolen key does not go unnoticed. That includes the hashes that the
//! database keeps next to the accounts and slots.
use super::{
    Sidecar, Target,
    arrivals::{Arrivals, ArrivingPages},
    bad, check_history, check_logs,
};
use crate::{bundle, timed};
use anyhow::{Context, Result, anyhow};
use ethrex_common::H256;
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME,
    Store,
    merkle_audit::{audit_merkle_and_codes, is_wrong_data},
    offline_import::HistoryArchive,
    verify_pure_rust_history_readonly,
};
use ethrexdb::{Database, DbError, DiffError, PageStore, PosixFileStore};
use std::{
    collections::HashSet,
    fs::{self, File, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
};

/// The storage engine reports damage and a lack of memory or file handles alike. The files are what
/// the publisher signed, so do not blame them, and keep the download.
const UNSURE: &str = "the files are the ones that were signed, but checking them failed. If this happens again and is no local problem, start over with --discard-partial and name another snapshot with --manifest";

const WRONG_ROOT: &str = "the accounts and slots do not have the trusted state root";

/// Turn the downloaded files at `dir` into a checked datadir. `history_from` is the first block
/// whose body and receipts the publisher claims to have checked.
///
/// `early` is what [`check_early`] found for these files.
pub(super) fn adopt(
    dir: &Path,
    files: &[Sidecar],
    target: &Target<'_>,
    history_from: u64,
    deep: bool,
    early: Option<Early>,
) -> Result<()> {
    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    keep_only(dir, files)?;
    File::create_new(dir.join(DATADIR_LOCK_FILENAME))?;
    check_logs(files).map_err(bad)?;
    if let Some(Early { codes }) = early {
        let (store, anchor) = bundle::mount_checked(dir, &codes).context(UNSURE)?;
        return check_mounted(&store, anchor, dir, target, history_from);
    }
    // Different files, and both take minutes on Mainnet.
    let (state, history) = std::thread::scope(|scope| {
        let state = scope.spawn(|| {
            if deep {
                return check_state_deeply(dir, target);
            }
            let pages =
                PosixFileStore::open_read_only_shared_lock(dir.join(ETHREXDB_STATE_FILENAME))?;
            check_state(Arc::new(pages), target).map(drop)
        });
        let history = check_rest(dir, target, history_from);
        (state.join(), history)
    });
    state.map_err(|_| anyhow!("the state check crashed"))??;
    history
}

/// All checks of [`adopt`] that need no opened store have passed.
pub(super) struct Early {
    codes: HashSet<H256>,
}

/// Do the long checks of [`adopt`] while the files are still being downloaded. Everything is read back
/// from disk after its hash was found right, so this sees the same bytes as a check afterwards.
pub(super) fn check_early(
    dir: &Path,
    files: &[Sidecar],
    target: &Target<'_>,
    arrivals: &Arc<Arrivals>,
) -> Result<Early> {
    let state = files
        .iter()
        .find(|file| file.name == ETHREXDB_STATE_FILENAME);
    let bytes = state.context("the snapshot has no state")?.bytes;
    let crashed = |_| anyhow!("a check crashed");
    std::thread::scope(|scope| {
        let state = scope.spawn(|| {
            let path = dir.join(ETHREXDB_STATE_FILENAME);
            let pages = ArrivingPages::open(&path, bytes, arrivals.clone())?;
            check_state(Arc::new(pages), target)
        });
        arrivals.wait_for_others(ETHREXDB_STATE_FILENAME)?;
        let files = scope.spawn(|| {
            timed("checked history files", || {
                verify_pure_rust_history_readonly(dir).context(UNSURE)
            })
        });
        timed("checked canonical headers, bodies and code slab", || {
            let durable = (target.header.number, target.hash);
            let slab = dir.join(ETHREXDB_CODE_FILENAME);
            let history = HistoryArchive::open(dir).context(UNSURE)?;
            history.verify_snapshot(durable, &slab).context(UNSURE)
        })?;
        files.join().map_err(crashed)??;
        let codes = state.join().map_err(crashed)??;
        Ok(Early { codes })
    })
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

fn check_state_deeply(dir: &Path, target: &Target<'_>) -> Result<()> {
    let path = dir.join(ETHREXDB_STATE_FILENAME);
    let db = crate::open(&path).context(UNSURE)?;
    check_block(&db, target)?;
    // Includes the other branch.
    timed("checked state pages and root", || {
        db.scrub_all_pages().map_err(classify)
    })?;
    let pages = PosixFileStore::open_read_only_shared_lock(&path)?;
    check_root(&db, &pages, target).map(drop)
}

fn check_block(db: &Database, target: &Target<'_>) -> Result<()> {
    let head = db.durable_head().block;
    if (head.number, head.hash.0) != (target.header.number, target.hash.0) {
        return Err(bad("the state is of another block"));
    }
    if head.state_root.0 != target.header.state_root.0 {
        return Err(bad(WRONG_ROOT));
    }
    Ok(())
}

/// Returns the hashes of all bytecode that accounts have.
fn check_state(pages: Arc<dyn PageStore>, target: &Target<'_>) -> Result<HashSet<H256>> {
    let db = crate::open_pages(pages.clone()).context(UNSURE)?;
    check_block(&db, target)?;
    // Threads of their own, as they may wait for pages to arrive. The other checks go on meanwhile.
    let threads = rayon::ThreadPoolBuilder::new()
        .num_threads(rayon::current_num_threads())
        .thread_name(|index| format!("state-{index}"))
        .build()?;
    std::thread::scope(|scope| {
        let audit = scope.spawn(|| {
            timed("audited state pages", || {
                threads.install(|| db.audit_allocator()).context(UNSURE)
            })
        });
        let codes = threads.install(|| check_root(&db, pages.as_ref(), target));
        audit
            .join()
            .map_err(|_| anyhow!("the page audit crashed"))??;
        codes
    })
}

/// From accounts and slots alone, and then every hash that is stored next to them.
fn check_root(db: &Database, pages: &dyn PageStore, target: &Target<'_>) -> Result<HashSet<H256>> {
    let (_, codes) = timed("recomputed state root and stored hashes", || {
        audit_merkle_and_codes(db, pages, target.header.state_root).map_err(|err| {
            if is_wrong_data(&err) {
                bad(format!("{WRONG_ROOT}: {err}"))
            } else {
                anyhow::Error::from(err).context(UNSURE)
            }
        })
    })?;
    Ok(codes.into_iter().map(H256).collect())
}

/// History files, all headers back to genesis, stored bodies and receipts, and the bytecode of every
/// account.
fn check_rest(dir: &Path, target: &Target<'_>, history_from: u64) -> Result<()> {
    let (store, anchor, _) = bundle::mount(dir).context(UNSURE)?;
    check_mounted(&store, anchor, dir, target, history_from)
}

fn check_mounted(
    store: &Store,
    anchor: bundle::Anchor,
    dir: &Path,
    target: &Target<'_>,
    history_from: u64,
) -> Result<()> {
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
pub(super) fn keep_only(dir: &Path, files: &[Sidecar]) -> Result<()> {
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
