//! Use the files of a signed snapshot as they are. The signature says who made them. Everything that
//! can be checked against the trusted block is checked here again, so that a publisher's mistake,
//! damage before signing or a stolen key does not go unnoticed. That includes the hashes that the
//! database keeps next to the accounts and slots.
use super::{
    BadSnapshot, Sidecar, Target,
    arrivals::{Arrivals, ArrivingPages},
    bad, check_history_unless, check_logs,
    pool::Pool,
};
use crate::{
    bundle,
    hashes::{self, WrongState},
    timed,
};
use anyhow::{Context, Result, anyhow, ensure};
use ethrex_common::H256;
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME,
    Store,
    integrity::IntegrityOptions,
    merkle_audit::{audit_merkle_and_codes, check_page_count, is_wrong_data},
    offline_import::HistoryArchive,
    verify_pure_rust_history_unless,
};
use ethrexdb::{CodeSlab, Database, DbError, DiffError, PageStore, PosixFileStore};
use std::{
    collections::HashSet,
    fs::{self, File, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender},
    },
};

/// The storage engine reports damage and a lack of memory or file handles alike. The files are what
/// the publisher signed, so do not blame them, and keep the download.
const UNSURE: &str = "the files are the ones that were signed, but checking them failed. If this happens again and is no local problem, start over with --discard-partial and name another snapshot with --manifest";

const WRONG_ROOT: &str = "the accounts and slots do not have the trusted state root";

/// Blocks whose bodies and receipts are checked before a node starts, if the publisher claims them.
const RECENT: u64 = 63;

/// Turn the downloaded files at `dir` into a checked datadir. `history_from` is the first block
/// whose body and receipts the publisher claims to have checked.
pub(super) fn adopt(
    dir: &Path,
    files: &[Sidecar],
    target: &Target<'_>,
    history_from: u64,
    deep: bool,
) -> Result<()> {
    prepare(dir, files, false)?;
    // Different files, and both take minutes on Mainnet.
    let (state, history) = std::thread::scope(|scope| {
        let state = scope.spawn(|| {
            if deep {
                return check_state_deeply(dir, target);
            }
            let path = dir.join(ETHREXDB_STATE_FILENAME);
            let pages = PosixFileStore::open_read_only_shared_lock(path)?;
            let state = check_state(Arc::new(pages), target, None, &AtomicBool::new(false))?;
            state.pages.and(state.codes.map(drop))
        });
        let history = check_rest(dir, target, history_from);
        (state.join(), history)
    });
    state.map_err(|_| anyhow!("the check of the state crashed"))??;
    history
}

/// [`adopt`] without the checks that take long, for files that [`check_early`] is looking at. `has_index` says
/// that it has made an index of the bytecode.
pub(super) fn adopt_unchecked(
    dir: &Path,
    files: &[Sidecar],
    target: &Target<'_>,
    history_from: u64,
    has_index: bool,
) -> Result<Store> {
    prepare(dir, files, has_index)?;
    let (store, anchor) = bundle::mount_unchecked(dir).context(UNSURE)?;
    HistoryArchive::open(dir)
        .and_then(|history| {
            history.verify_start(dir)?;
            history.verify_replay_tail((target.header.number, target.hash))
        })
        .context(UNSURE)?;
    // The newest blocks, which clients need. The others can be many.
    let recent = target.header.number.saturating_sub(RECENT);
    check_mounted(&store, anchor, dir, target, history_from.max(recent))?;
    Ok(store)
}

fn prepare(dir: &Path, files: &[Sidecar], has_index: bool) -> Result<()> {
    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    keep_only(dir, files, has_index)?;
    File::create_new(dir.join(DATADIR_LOCK_FILENAME))?;
    check_logs(files).map_err(bad)
}

/// Make the index of the bytecode file, which a snapshot does not have. The file itself must stay as it was
/// signed. Opening it to save an index would cut off what a crash left at its end, so that is refused first.
fn index_code(dir: &Path) -> Result<()> {
    let path = dir.join(ETHREXDB_CODE_FILENAME);
    let len = match fs::symlink_metadata(&path) {
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if len == 0 {
        return Ok(());
    }
    let found = CodeSlab::open_read_only(&path, 0).context(UNSURE)?.stats();
    ensure!(
        found.truncated_tail_bytes == 0 && found.data_bytes == len,
        "the bytecode file does not end with a whole record. {UNSURE}"
    );
    let slab = CodeSlab::open_or_create(&path, 0).context(UNSURE)?;
    slab.sync_and_save_index().context(UNSURE)?;
    drop(slab);
    ensure!(
        fs::symlink_metadata(&path)?.len() == len,
        "making its index has changed the bytecode file"
    );
    Ok(())
}

/// What was checked completely. The same checks as those of a node, see `ethrex_storage::verification`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Checked {
    pub state: bool,
    pub structure: bool,
}

/// An error after the stop says nothing, unless it is about the data.
fn finished<T>(result: Result<T>, stopped: impl Fn() -> bool) -> Result<Option<T>> {
    match result {
        Ok(done) => Ok(Some(done)),
        Err(err) if err.downcast_ref::<BadSnapshot>().is_none() && stopped() => Ok(None),
        Err(err) => Err(err),
    }
}

/// What connects [`check_early`] with the download beside it.
pub(super) struct Beside<'a> {
    pub(super) arrivals: &'a Arc<Arrivals>,
    pub(super) pool: Option<&'a Arc<Pool>>,
    /// Hears when the bytecode has its index.
    pub(super) indexed: Sender<()>,
    /// Gives the store on the complete files.
    pub(super) mounted: Receiver<Store>,
}

/// Do the long checks while the files are still being downloaded. Everything is read back from disk
/// after its hash was found right, so this sees the same bytes as a check afterwards.
///
/// The last ones need `mounted`, the store on the complete files, which [`adopt_unchecked`] returns.
/// [`Arrivals::stop`] ends this soon. What was not done then is left out of the result.
pub(super) fn check_early(
    dir: &Path,
    files: &[Sidecar],
    target: &Target<'_>,
    history_from: u64,
    Beside {
        arrivals,
        pool,
        indexed,
        mounted,
    }: Beside<'_>,
) -> Result<Checked> {
    // This thread and all that it starts give way to the download, which the start waits for. On Linux a
    // priority belongs to a thread. Without permission it stays as it is.
    #[cfg(target_os = "linux")]
    let _ = rustix::process::setpriority_process(None, 10);
    let state = files
        .iter()
        .find(|file| file.name == ETHREXDB_STATE_FILENAME);
    let bytes = state.context("the snapshot has no state")?.bytes;
    let stopped = || arrivals.stopped().load(Ordering::Acquire);
    std::thread::scope(|scope| {
        let state = scope.spawn(|| {
            let path = dir.join(ETHREXDB_STATE_FILENAME);
            let pages = ArrivingPages::open(&path, bytes, arrivals.clone(), pool.cloned())?;
            let pool = pool.map(Arc::as_ref);
            check_state(Arc::new(pages), target, pool, arrivals.stopped())
        });
        let history = scope.spawn(|| {
            arrivals.wait_for_others(ETHREXDB_STATE_FILENAME)?;
            // Without its index, everyone who opens the bytecode reads all of it first.
            timed("indexed bytecode", || index_code(dir))?;
            // Whoever waits for this may have given up.
            let _ = indexed.send(());
            std::thread::scope(|scope| {
                let files = scope.spawn(|| {
                    timed("checked history files", || {
                        verify_pure_rust_history_unless(dir, arrivals.stopped()).context(UNSURE)
                    })
                });
                let blocks = timed("checked canonical headers, bodies and code slab", || {
                    let durable = (target.header.number, target.hash);
                    let slab = dir.join(ETHREXDB_CODE_FILENAME);
                    let history = HistoryArchive::open(dir).context(UNSURE)?;
                    let tip = history.verify_snapshot(durable, &slab, arrivals.stopped());
                    tip.context(UNSURE)
                });
                files.join().map_err(|_| anyhow!("a check crashed"))??;
                blocks?;
                check_claim(dir, target, history_from, arrivals.stopped())
            })
        });
        let state = state.join().map_err(|_| anyhow!("a check crashed"))?;
        let history = history.join().map_err(|_| anyhow!("a check crashed"))?;
        let (pages, codes) = match finished(state, stopped)? {
            Some(state) => (
                finished(state.pages, stopped)?,
                finished(state.codes, stopped)?,
            ),
            None => (None, None),
        };
        let mut checked = Checked {
            state: codes.is_some(),
            structure: false,
        };
        let history = finished(history, stopped)?;
        if let (Some(()), Some(codes), Some(())) = (pages, codes, history)
            && let Ok(store) = mounted.recv()
            && !arrivals.stopped().load(Ordering::Acquire)
        {
            let options = IntegrityOptions {
                trie: false,
                flat: false,
                stop: Some(arrivals.stopped().clone()),
                ..Default::default()
            };
            let last = bundle::check_codes(&store, &codes, arrivals.stopped()).and_then(|()| {
                timed("checked pointers and links", || {
                    let report = store.check_integrity(&options)?;
                    ensure!(report.is_consistent(), "{report}");
                    Ok(())
                })
            });
            checked.structure = finished(last.context(UNSURE), stopped)?.is_some();
        }
        Ok(checked)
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

/// The two checks of the state file.
struct State {
    /// Every page is used once or free.
    pages: Result<()>,
    /// The state root and all stored hashes are right. The hashes of all bytecode that accounts have.
    codes: Result<HashSet<H256>>,
}

/// With a `pool`, this also computes the hashes that its chunks lack.
fn check_state(
    pages: Arc<dyn PageStore>,
    target: &Target<'_>,
    pool: Option<&Pool>,
    stop: &AtomicBool,
) -> Result<State> {
    let db = crate::open_pages(pages.clone()).context(UNSURE)?;
    check_block(&db, target)?;
    // Threads of their own, as they may wait for pages to arrive. The other checks go on meanwhile.
    let threads = rayon::ThreadPoolBuilder::new()
        .num_threads(rayon::current_num_threads())
        .thread_name(|index| format!("state-{index}"))
        .build()?;
    std::thread::scope(|scope| {
        let audit = scope.spawn(|| {
            // With a pool, the walk through the state does this too.
            if pool.is_some() {
                return Ok(());
            }
            timed("audited state pages", || {
                let audit = threads.install(|| db.audit_allocator()).context(UNSURE)?;
                check_page_count(&audit).context(UNSURE)
            })
        });
        let codes = threads.install(|| match pool {
            Some(pool) => compute_hashes(&db, pool, target, stop),
            None => check_root(&db, pages.as_ref(), target),
        });
        let pages = audit
            .join()
            .map_err(|_| anyhow!("the page audit crashed"))?;
        Ok(State { pages, codes })
    })
}

/// Like [`check_root`], from pages that may still lack hashes, which get them here.
fn compute_hashes(
    db: &Database,
    pool: &Pool,
    target: &Target<'_>,
    stop: &AtomicBool,
) -> Result<HashSet<H256>> {
    let walked = timed("computed state root and all Merkle hashes", || {
        let roots = hashes::Roots::of(db, pool).context(UNSURE)?;
        let root = ethrexdb::H256(target.header.state_root.0);
        hashes::walk(pool, roots, root, stop).map_err(|err| {
            match err.downcast_ref::<WrongState>() {
                Some(why) => bad(format!("{WRONG_ROOT}: {why}")),
                None => err.context(UNSURE),
            }
        })
    })?;
    eprintln!(
        "clone: {} accounts, {} slots and {} anchors",
        walked.accounts, walked.slots, walked.anchors
    );
    Ok(walked.codes.into_iter().map(H256).collect())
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
    HistoryArchive::open(dir)
        .and_then(|history| history.verify_start(dir))
        .context(UNSURE)?;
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
    check_claim(dir, target, history_from, &Default::default())
}

/// Bodies and receipts from the first block on that the publisher claims to have checked.
fn check_claim(
    dir: &Path,
    target: &Target<'_>,
    history_from: u64,
    stop: &AtomicBool,
) -> Result<()> {
    let first = timed("checked recent history", || {
        check_history_unless(dir, target.header, history_from, stop).context(UNSURE)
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
pub(super) fn keep_only(dir: &Path, files: &[Sidecar], has_index: bool) -> Result<()> {
    let mut known: HashSet<_> = files.iter().map(|file| dir.join(&file.name)).collect();
    if has_index {
        known.insert(CodeSlab::index_path_for(&dir.join(ETHREXDB_CODE_FILENAME)));
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes that were signed are the ones that the node gets.
    #[test]
    fn an_index_does_not_change_the_bytecode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(ETHREXDB_CODE_FILENAME);
        let index = CodeSlab::index_path_for(&path);
        index_code(dir.path())?;
        fs::write(&path, b"")?;
        index_code(dir.path())?;
        assert!(fs::read(&path)?.is_empty() && !index.exists());
        fs::remove_file(&path)?;

        let codes = [vec![1; 100], vec![2; 5_000]];
        let slab = CodeSlab::open_or_create(&path, 0)?;
        slab.bulk_load(
            codes
                .iter()
                .map(|code| Ok::<_, DbError>((ethrexdb::keccak256(code), code.clone()))),
        )?;
        drop(slab);
        fs::remove_file(&index)?;
        let whole = fs::read(&path)?;
        index_code(dir.path())?;
        assert!(index.exists() && fs::read(&path)? == whole);

        // A record that was cut off.
        fs::remove_file(&index)?;
        let torn = &whole[..whole.len() - 10];
        fs::write(&path, torn)?;
        assert!(index_code(dir.path()).is_err());
        assert!(!index.exists() && fs::read(&path)? == torn);
        Ok(())
    }
}
