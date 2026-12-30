//! Runs the checks that a downloaded state still needs, while the node follows the chain, and gets
//! rid of a state that fails one. See `docs/l1/architecture/verification_gate.md`.
use crate::labs_self_heal::{DatadirLock, ExpectedDbIdentity, discard_unverified_state};
use ethrex_common::H256;
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{
    Store,
    api::Placement,
    error::StoreError,
    verification::{Check, Method, Verification},
};
use std::{
    collections::HashSet,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Blocks to execute on a downloaded state before it counts as good.
pub const MIN_BLOCKS: u64 = 64;
/// How often a check may fail without a clear reason before the data is given up.
const ATTEMPTS: u32 = 3;
const PAUSE: Duration = Duration::from_secs(2);
/// Checks that failed for a local reason wait longer each time, up to this.
const LONGEST_PAUSE: Duration = Duration::from_secs(300);

/// The failures of one check.
#[derive(Clone, Copy, Default)]
struct Tries {
    unclear: u32,
    pause: Duration,
    next: Option<Instant>,
}

impl Tries {
    /// Whether to give the data up. A full disk or a failed read says nothing about the data, so the
    /// check goes on for as long as that lasts, with a closed gate.
    fn give_up(&mut self, local: bool) -> bool {
        if local {
            self.pause = (self.pause * 2).clamp(PAUSE, LONGEST_PAUSE);
            self.next = Some(Instant::now() + self.pause);
        } else {
            self.unclear += 1;
        }
        self.unclear >= ATTEMPTS
    }

    fn is_waiting(&self) -> bool {
        self.next.is_some_and(|next| Instant::now() < next)
    }
}

/// The block that a check was about, if it passed. Nothing if it is too early for it.
type Outcome = Result<Option<(u64, H256)>, Failure>;

enum Failure {
    /// The data is wrong.
    Wrong(String),
    /// The check could not be done, or the reason is not clear.
    Unclear(StoreError),
}

impl From<StoreError> for Failure {
    fn from(err: StoreError) -> Self {
        Self::Unclear(err)
    }
}

/// Work until the gate is open or the data turns out to be wrong. The error is the reason.
pub async fn run(store: Store, cancel: CancellationToken) -> Result<(), String> {
    let gate = store.verification_gate().clone();
    let mut threads = None;
    let mut tries = (String::new(), [Tries::default(); Check::ALL.len()]);
    let mut reorg_tries = Tries::default();
    loop {
        let record = gate.record().filter(|_| gate.is_closed());
        let record = record.filter(|_| !store.is_snap_sync_active() && !store.needs_restart());
        if let Some(record) = record {
            if let Some(reason) = record.failed.clone() {
                return Err(reason);
            }
            match store.verify_after_reorg().await {
                Ok(false) => reorg_tries = Tries::default(),
                Ok(true) => {
                    reorg_tries = Tries::default();
                    info!(
                        "--verify-database: a reorg replaced the block, so the state after it is verified"
                    );
                    continue;
                }
                // The old record says nothing about the database then.
                Err(err) => {
                    warn!("Could not look for a reorg: {err}");
                    // Damage does not go away, and no check would ever begin. It counts whatever block is
                    // canonical now.
                    if reorg_tries.give_up(err.is_local_failure() || store.needs_restart()) {
                        let reason = format!("the canonical chain cannot be read: {err}");
                        // Nothing else counts from here on, as below. The record can have got another id.
                        while let Some(now) = gate.record().filter(|now| now.failed.is_none()) {
                            let Err(err) = gate.fail(&now.id, &reason) else {
                                continue;
                            };
                            warn!("{reason}. This could not be recorded, trying again: {err}");
                            tokio::select! {
                                _ = cancel.cancelled() => return Err(reason),
                                _ = tokio::time::sleep(PAUSE) => {}
                            }
                        }
                        return Err(reason);
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(reorg_tries.pause.max(PAUSE)) => {}
                    }
                    continue;
                }
            }
            if tries.0 != record.id {
                tries = (record.id.clone(), Default::default());
            }
            let pool = match &threads {
                Some(pool) => Arc::clone(pool),
                None => match pool() {
                    Ok(pool) => threads.insert(Arc::new(pool)).clone(),
                    Err(err) => {
                        warn!("No threads for the verification, trying again: {err}");
                        tokio::select! {
                            _ = cancel.cancelled() => return Ok(()),
                            _ = tokio::time::sleep(PAUSE) => {}
                        }
                        continue;
                    }
                },
            };
            let subject = if record.method.is_download() {
                "downloaded state"
            } else {
                "database"
            };
            let begin = |check, codes: Codes| {
                let (work, origin, pool) = (store.clone(), record.clone(), pool.clone());
                tokio::task::spawn_blocking(move || perform(&work, &origin, check, codes, &pool))
            };
            let is_due = |tries: &[Tries; Check::ALL.len()], check| {
                let index = Check::ALL.iter().position(|one| *one == check);
                !record.has_passed(check) && !index.is_some_and(|index| tries[index].is_waiting())
            };
            // These two read different things for minutes, and the first one finds what the second one needs
            // in the end.
            let mut structure = None;
            let mut found = None;
            if is_due(&tries.1, Check::State)
                && is_due(&tries.1, Check::Structure)
                && !cancel.is_cancelled()
            {
                let (send, receive) = mpsc::channel();
                found = Some(send);
                structure = Some(begin(
                    Check::Structure,
                    Codes::Wanted(receive, cancel.clone()),
                ));
            }
            for (index, check) in Check::ALL.into_iter().enumerate() {
                let is_running = check == Check::Structure && structure.is_some();
                if !is_running && !is_due(&tries.1, check) || cancel.is_cancelled() {
                    continue;
                }
                let tries = &mut tries.1[index];
                let task = match structure.take_if(|_| is_running) {
                    Some(task) => task,
                    None => begin(
                        check,
                        match found.take_if(|_| check == Check::State) {
                            Some(send) => Codes::Found(send),
                            None => Codes::None,
                        },
                    ),
                };
                let result = task.await.unwrap_or_else(|err| {
                    // Wrong data can do that. An operator's own database gets the benefit of the doubt: this
                    // text counts as local trouble.
                    let origin = if record.method.is_download() {
                        "the check crashed"
                    } else {
                        "task panicked"
                    };
                    Err(StoreError::Custom(format!("{origin}: {err}")).into())
                });
                let reason = match result {
                    Ok(None) => continue,
                    Ok(Some((number, hash))) => {
                        match store.note_check(&record, Ok((check, number, hash))).await {
                            Ok(None) => {
                                info!(
                                    ?check,
                                    "The block of this check was replaced, so its result does not count"
                                );
                                *tries = Tries::default();
                            }
                            Ok(Some(open)) => {
                                info!(?check, block = number, "The {subject} passed a check");
                                if open {
                                    info!(
                                        block = record.block_number,
                                        "The {subject} is verified. The node vouches for blocks now"
                                    );
                                }
                            }
                            // The check has to be repeated.
                            Err(err) => {
                                tries.give_up(true);
                                warn!(?check, "Could not record a check: {err}");
                            }
                        }
                        continue;
                    }
                    Err(Failure::Wrong(reason)) => reason,
                    Err(Failure::Unclear(err)) => {
                        let local = err.is_local_failure() || store.needs_restart();
                        let give_up = tries.give_up(local);
                        warn!(?check, local, "Check of the {subject} failed: {err}");
                        if !give_up {
                            continue;
                        }
                        err.to_string()
                    }
                };
                // Nothing else counts from here on: another check that passes would replace a note of which only
                // the last step has failed. A new snap sync may have replaced the state meanwhile.
                let reason = format!("{check:?} check: {reason}");
                loop {
                    let err = match store.note_check(&record, Err(&reason)).await {
                        Ok(Some(_)) => return Err(reason),
                        Ok(None) => {
                            info!(
                                ?check,
                                "The block of this check was replaced, so its failure does not count"
                            );
                            *tries = Tries::default();
                            break;
                        }
                        Err(err) => err,
                    };
                    // Without the note, the next start would not delete the data.
                    warn!("{reason}. This could not be recorded, trying again: {err}");
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(reason),
                        _ = tokio::time::sleep(PAUSE) => {}
                    }
                }
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = tokio::time::sleep(PAUSE) => {}
        }
    }
}

/// For the checks that take minutes. Blocks are executed at the same time.
fn pool() -> Result<rayon::ThreadPool, String> {
    let threads = std::thread::available_parallelism().map_or(1, |all| (all.get() / 2).max(1));
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("verify-{index}"))
        .build()
        .map_err(|err| err.to_string())
}

/// The hashes of all bytecode that accounts have go from the check of the state to the one of the
/// structure. If that fails or finds nothing, the other one reads the accounts itself.
enum Codes {
    None,
    Found(mpsc::Sender<HashSet<H256>>),
    Wanted(mpsc::Receiver<HashSet<H256>>, CancellationToken),
}

fn perform(
    store: &Store,
    record: &Verification,
    check: Check,
    codes: Codes,
    pool: &rayon::ThreadPool,
) -> Outcome {
    let (number, hash) = (record.block_number, record.block_hash);
    if store.get_canonical_block_hash_sync(number)? != Some(hash) {
        // Until snap sync has published the block there is nothing to check. After that, another block
        // took its place, and that may be final.
        return match check {
            // An operator's own database follows a reorg, see `Store::verify_after_reorg`.
            Check::Anchor if record.is_installed() && record.method.is_download() => {
                anchor(store, record).map(|_| None)
            }
            _ => Ok(None),
        };
    }
    match check {
        Check::Anchor => anchor(store, record),
        Check::Execution => execution(store, number),
        Check::State => {
            // Only a publisher has to answer for where entries are. A mistake in that rule must not cost a
            // node the state that it has made itself.
            let placement = match record.method {
                Method::Clone => Placement::Required,
                _ => Placement::Reported,
            };
            pool.install(|| state(store, number, placement, codes))
        }
        Check::Structure => {
            pool.install(|| {
                // The other methods made the history themselves.
                if record.method == Method::Clone {
                    store.check_history_to(number, hash, record.history_from)?;
                }
                store.check_records()
            })?;
            // Never wait in the pool: the check of the state needs its threads.
            let codes = match codes {
                Codes::Wanted(codes, cancel) => {
                    let codes = codes.recv().ok();
                    if codes.is_none() && cancel.is_cancelled() {
                        return Ok(None);
                    }
                    codes
                }
                _ => None,
            };
            pool.install(|| store.check_account_codes(codes))?;
            Ok(Some((number, hash)))
        }
    }
}

/// The newest state on disk, which has to be the one of block `first` or of a later one.
fn state(store: &Store, first: u64, placement: Placement, codes: Codes) -> Outcome {
    // This takes minutes, so look first whether the state on disk can count.
    let on_disk = store.inline_merkle_v2_durable_head_block();
    if !on_disk.is_some_and(|(on_disk, ..)| on_disk >= first) {
        return Ok(None);
    }
    let checked = match store.check_state(placement) {
        Ok(checked) => checked,
        Err(err) if ethrex_storage::merkle_audit::is_wrong_data(&err) => {
            return Err(Failure::Wrong(err.to_string()));
        }
        Err(err) => return Err(err.into()),
    };
    // After a reorg, look again.
    let (number, hash) = (checked.block_number, checked.block_hash);
    if store.get_canonical_block_hash_sync(number)? != Some(hash) || number < first {
        return Ok(None);
    }
    if let Codes::Found(found) = codes {
        // Nobody may want them any more.
        let _ = found.send(checked.codes);
    }
    Ok(Some((number, hash)))
}

/// The executed blocks of the canonical chain after the first one. Each had the state root,
/// receipts and gas that its header names, or it would not be there.
fn execution(store: &Store, first: u64) -> Outcome {
    let Some((head, hash, _)) = store.inline_merkle_v2_head_block() else {
        return Ok(None);
    };
    let last = first + MIN_BLOCKS;
    if head < last || store.get_canonical_block_hash_sync(head)? != Some(hash) {
        return Ok(None);
    }
    Ok(store
        .get_canonical_block_hash_sync(last)?
        .map(|hash| (last, hash)))
}

/// Follow the parents of the block that our consensus client calls final down to the first one.
fn anchor(store: &Store, record: &Verification) -> Outcome {
    let Some(finalized) = store.verification_gate().finalized() else {
        return Ok(None);
    };
    let mut hash = finalized;
    let mut above = None;
    loop {
        // It may not have been downloaded yet.
        let Some(header) = store.get_block_header_by_hash(hash)? else {
            return Ok(None);
        };
        // The database names a header by its hash. It came from elsewhere, so do not believe it.
        if header.compute_block_hash(&NativeCrypto) != hash
            || above.is_some_and(|above| header.number.checked_add(1) != Some(above))
        {
            return Err(Failure::Wrong(format!(
                "the header of {hash:#x} is not its own"
            )));
        }
        above = Some(header.number);
        if header.number < record.block_number {
            // Not final yet, or it was replaced by blocks without it.
            return Ok(None);
        }
        if header.number == record.block_number {
            if hash != record.block_hash && !record.method.is_download() {
                // It was not final when its verification began. The forkchoice that names the final block may
                // not be applied yet, and after that `Store::verify_after_reorg` begins again.
                return Ok(None);
            }
            if hash != record.block_hash {
                return Err(Failure::Wrong(format!(
                    "the consensus client's finalized chain has block {hash:#x} at height {}, and not {:#x}",
                    record.block_number, record.block_hash
                )));
            }
            let number = store
                .get_block_header_by_hash(finalized)?
                .map_or(header.number, |header| header.number);
            return Ok(Some((number, finalized)));
        }
        hash = header.parent_hash;
    }
}

/// The start of this process failed because of a snapshot, which is noted. Another start will do without.
static FAILED_START: AtomicBool = AtomicBool::new(false);

pub fn start_failed_on_a_snapshot() -> bool {
    FAILED_START.load(Ordering::Relaxed)
}

/// A start failed. If its database is a snapshot whose files were not all checked yet, look whether they
/// are the reason, as no start would get to the checks then. A setting or this machine can be the reason as
/// well, so the data is only given up for what is wrong in it. This takes minutes on Mainnet. If the start
/// got as far as opening the `store`, its state is checked too.
pub fn blame_snapshot(datadir: &Path, store: Option<&Store>, error: &str) {
    let Ok(Some(mut record)) = Verification::read(datadir) else {
        return;
    };
    if record.method != Method::Clone
        || record.failed.is_some()
        || (record.has_passed(Check::Structure) && record.has_passed(Check::State))
        || ethrex_storage::mentions_local_failure(error)
    {
        return;
    }
    warn!("The start failed. Checking the files of the snapshot that it used");
    let checked = check_files(datadir).and_then(|()| {
        match store.map(|store| store.check_state(Placement::Reported)) {
            Some(Err(err)) => Err(err),
            _ => Ok(()),
        }
    });
    let wrong = match checked {
        Ok(()) => {
            warn!(
                "The files of the snapshot are fine, so it is kept. The reason is something else, such as a setting. If you want to give it up anyway, delete it with `ethrex removedb`"
            );
            return;
        }
        Err(err) if err.is_local_failure() || store.is_some_and(Store::needs_restart) => {
            warn!("Could not check the files of the snapshot: {err}");
            return;
        }
        Err(err) => err,
    };
    record.failed = Some(format!("the node could not start with it: {wrong}"));
    match record.write(datadir) {
        Ok(()) => FAILED_START.store(true, Ordering::Relaxed),
        Err(err) => warn!("Could not note that the snapshot is wrong: {err}"),
    }
}

/// What a start reads before the checks can run. Their own files, whatever the settings
/// say.
fn check_files(datadir: &Path) -> Result<(), StoreError> {
    use ethrex_storage::{
        ETHREXDB_CODE_FILENAME, EthrexDbStateIntegrity, offline_import::HistoryArchive,
    };
    ethrex_storage::verify_pure_rust_history_readonly(datadir)?;
    let history = HistoryArchive::open(datadir)?;
    history.verify_pointers()?;
    match ethrex_storage::validate_ethrexdb_state_file_readonly(datadir) {
        EthrexDbStateIntegrity::Ok { .. } => {}
        EthrexDbStateIntegrity::CorruptResettable { reason } => {
            return Err(StoreError::Custom(reason));
        }
        // Such as missing permissions. What it says about the data was looked at before the first start.
        EthrexDbStateIntegrity::HardError { reason } => {
            warn!("Could not check the state file: {reason}");
            return Err(StoreError::ReadError);
        }
    }
    history.verify_code(&datadir.join(ETHREXDB_CODE_FILENAME))
}

/// Whether the node has to use snap sync, because the state that it had downloaded was wrong. This
/// holds until a snap sync has replaced it.
pub fn needs_snap_sync(datadir: &Path) -> Result<bool, StoreError> {
    let record = Verification::read(datadir)?;
    refuse_failed_record(record.as_ref(), datadir)?;
    Ok(record.is_some_and(|record| record.is_failed_download()))
}

/// An operator's own database that failed a check is neither used nor deleted.
pub fn refuse_failed(datadir: &Path) -> Result<(), StoreError> {
    refuse_failed_record(Verification::read(datadir)?.as_ref(), datadir)
}

fn refuse_failed_record(record: Option<&Verification>, datadir: &Path) -> Result<(), StoreError> {
    let failed = record.filter(|record| !record.method.is_download());
    match failed.and_then(|record| record.failed.as_ref()) {
        Some(reason) => Err(StoreError::Custom(format!(
            "the database in {} failed the check that --verify-database asked for: {reason}. It was not changed, and the node does not use it. Restore a backup, or delete it with `ethrex removedb` and sync again",
            datadir.display()
        ))),
        None => Ok(()),
    }
}

/// Whether the database in a datadir has blocks after genesis. To be asked before it is opened, which can
/// remove those that cannot be executed again. A history that a crash left behind may only be readable
/// after that. Then there is something to verify.
fn has_blocks(datadir: &Path) -> bool {
    let latest =
        || ethrex_storage::offline_import::HistoryArchive::open(datadir)?.latest_block_number();
    // An earlier start has asked this already, and may have removed them.
    if Verification::is_requested(datadir).unwrap_or(true) {
        return true;
    }
    let history = datadir.join(ethrex_storage::CHAIN_HISTORY_SUBDIR);
    history.try_exists().unwrap_or(true)
        && match latest() {
            Ok(Some(1..)) => true,
            // A new one, unless there is the state of a later block: the head can be behind it.
            Ok(None | Some(0)) => !matches!(
                ethrex_storage::validate_ethrexdb_state_file_readonly(datadir),
                ethrex_storage::EthrexDbStateIntegrity::Ok {
                    head: None | Some((_, 0, ..))
                }
            ),
            Err(err) => {
                info!("--verify-database: the history has to be repaired first: {err}");
                true
            }
        }
}

/// [`request_if_needed`] for a datadir that is not locked yet. Creates none.
pub fn request_with_lock(datadir: &Path) -> Result<(), StoreError> {
    if has_blocks(datadir) {
        let _lock = DatadirLock::try_acquire(datadir)?;
        request_if_needed(datadir)?;
    }
    Ok(())
}

/// Note durably that a database from before the gate is to be verified, if there is one with blocks in this
/// datadir. Returns whether there is.
pub fn request_if_needed(datadir: &Path) -> Result<bool, StoreError> {
    let needed = Verification::read(datadir)?.is_none() && has_blocks(datadir);
    if needed && !Verification::is_requested(datadir)? {
        // An L1 does not use one of these, and an L2 none that waits for its verification.
        if crate::labs_self_heal::has_l2_datadir_artifacts(datadir)? {
            return Err(StoreError::Custom(format!(
                "{} belongs to an L2, and --verify-database is for L1 nodes",
                datadir.display()
            )));
        }
        // Before anything changes. If a crash left the history so that it has to be repaired first, opening the
        // database finds out.
        // Without a record or a request there has been no write of one that a crash could have interrupted.
        let temporary = datadir.join(ethrex_storage::verification::VERIFICATION_TEMPORARY_FILENAME);
        match temporary.symlink_metadata() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
            Ok(_) => {
                return Err(StoreError::Custom(format!(
                    "{} is in the way of --verify-database, which would replace it. Move or delete it first",
                    temporary.display()
                )));
            }
        }
        let history = ethrex_storage::offline_import::HistoryArchive::open(datadir);
        match history.and_then(|history| history.is_snap_recovery_in_progress()) {
            Ok(false) => {}
            Ok(true) => return Err(StoreError::Custom(ethrex_storage::REPLACEMENT_BEGUN.into())),
            Err(err) if err.is_local_failure() => return Err(err),
            Err(_) => {}
        }
    }
    if needed {
        Verification::request(datadir)?;
    }
    Ok(needed)
}

/// What `--verify-database` does: mark a database from before the gate as not verified, once.
pub async fn verify_existing(
    store: &Store,
    datadir: &Path,
    had_blocks: bool,
) -> Result<(), StoreError> {
    let started = store.verify_existing(had_blocks).await?;
    Verification::clear_request(datadir)?;
    match started {
        Some(block) => warn!(
            block,
            "--verify-database: the node answers SYNCING until its database is verified. This takes until the next blocks are final, and longer on a slow machine"
        ),
        None => match store.verification_gate().record() {
            Some(record) if record.is_verified() => {
                info!("--verify-database: the database is verified already")
            }
            Some(_) => info!("--verify-database: the verification goes on"),
            None => info!("--verify-database: the database is new, there is nothing to verify"),
        },
    }
    Ok(())
}

/// Delete a downloaded database that failed a check, once. The record stays, so that nothing uses a snapshot
/// again or takes an unfinished snap sync for a good database.
pub fn discard_failed(
    lock: &DatadirLock,
    backend: &str,
    epoch: Option<&str>,
    identity: &ExpectedDbIdentity,
) -> Result<(), StoreError> {
    let datadir = lock.datadir();
    let Some(mut record) = Verification::read(datadir)? else {
        return Ok(());
    };
    // Here as well, as the record can have come with a migration, and this is what deletes.
    refuse_failed_record(Some(&record), datadir)?;
    let Some(reason) = record.failed.clone().filter(|_| !record.discarded) else {
        return Ok(());
    };
    error!(
        block = record.block_number,
        method = ?record.method,
        %reason,
        "Deleting the downloaded state, which failed a check. Snap sync starts over"
    );
    discard_unverified_state(lock, backend, epoch, identity, &reason)?;
    record.discard();
    record.write(datadir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::BlockHeader;
    use ethrex_storage::EngineType;

    fn header(number: u64, parent_hash: H256) -> (H256, BlockHeader) {
        let header = BlockHeader {
            number,
            parent_hash,
            ..Default::default()
        };
        (header.compute_block_hash(&NativeCrypto), header)
    }

    /// Whatever way a start takes to the deletion.
    #[test]
    fn an_operators_database_is_never_deleted() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("ethrexdb.dat");
        std::fs::write(&state, "state")?;
        let (hash, block) = header(5, H256::zero());
        let mut record = Verification::new(Method::Existing, &block, hash);
        record.failed = Some("wrong root".into());
        record.write(tmp.path())?;
        assert!(needs_snap_sync(tmp.path()).is_err());
        let lock = DatadirLock::try_acquire(tmp.path())?;
        let identity = ExpectedDbIdentity {
            chain_id: 1,
            genesis_hash: hash,
            sync_mode: "snap",
        };
        let result = discard_failed(&lock, "ethrexdb-pure", None, &identity);
        assert!(result.is_err_and(|err| err.to_string().contains("It was not changed")));
        assert_eq!(std::fs::read(&state)?, b"state");
        assert_eq!(Verification::read(tmp.path())?, Some(record));
        Ok(())
    }

    #[test]
    fn local_trouble_never_costs_the_data() {
        let error = |text: &str| StoreError::Custom(text.into()).is_local_failure();
        for text in [
            "cannot read the state: Input/output error (os error 5)",
            "failed reading block: No space left on device",
            "cannot write verification.json: Too many open files",
            "failed to open /data/node/history: Permission denied (os error 13)",
        ] {
            assert!(error(text), "{text}");
        }
        assert!(StoreError::LockError.is_local_failure());
        for text in [
            "inconsistent database: 1 problem",
            "segment record payload CRC32C mismatch in seg-000001.dat",
            "failed to open format.id: No such file or directory (os error 2)",
            "CRC32C mismatch in /srv/enospc/out/of/memory/format.id",
        ] {
            assert!(!error(text), "{text}");
        }
        let mut tries = Tries::default();
        assert!((0..100).all(|_| !tries.give_up(true)));
        assert!(tries.is_waiting() && tries.pause == LONGEST_PAUSE);
        // It does not make other failures count less.
        assert!(!tries.give_up(false) && !tries.give_up(false) && tries.give_up(false));
    }

    /// With a state on disk that is older than the record, nothing is computed.
    #[tokio::test]
    async fn an_older_state_on_disk_is_not_checked() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::new(tmp.path(), EngineType::EthrexDbPureRust)?;
        store.add_initial_state(Default::default()).await?;
        assert!(matches!(
            state(&store, 0, Placement::Required, Codes::None),
            Ok(Some((0, _)))
        ));
        assert!(matches!(
            state(&store, 1, Placement::Required, Codes::None),
            Ok(None)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn finality_has_to_lead_to_the_block() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let store = Store::new(tmp.path(), EngineType::EthrexDbPureRust)?;
        let (first, origin) = header(5, H256::zero());
        let (next, child) = header(6, first);
        let (last, grandchild) = header(7, next);
        let (other, stranger) = header(5, H256::repeat_byte(1));
        let (fork, fork_child) = header(6, other);
        let record = Verification::new(Method::Clone, &origin, first);
        let gate = store.verification_gate();
        let anchor = |finalized| {
            gate.set_finalized(finalized);
            anchor(&store, &record)
        };
        // Nothing is known of it yet.
        assert!(matches!(anchor(last), Ok(None)));
        store.add_block_header(last, grandchild).await?;
        assert!(matches!(anchor(last), Ok(None)));
        store.add_block_header(next, child).await?;
        store.add_block_header(first, origin.clone()).await?;
        assert!(matches!(anchor(last), Ok(Some((7, hash))) if hash == last));
        assert!(matches!(anchor(first), Ok(Some((5, hash))) if hash == first));
        // Another chain.
        store.add_block_header(other, stranger).await?;
        store.add_block_header(fork, fork_child).await?;
        assert!(matches!(anchor(fork), Err(Failure::Wrong(_))));
        // None of these blocks is canonical, and that does not hide it.
        let pool = pool().unwrap();
        let perform = || perform(&store, &record, Check::Anchor, Codes::None, &pool);
        assert!(matches!(perform(), Err(Failure::Wrong(_))));
        gate.set_finalized(last);
        assert!(matches!(perform(), Ok(None)));
        // An operator's own database can have had a block that was not final, and follows the reorg.
        let own = Verification::new(Method::Existing, &origin, first);
        gate.set_finalized(fork);
        assert!(matches!(super::anchor(&store, &own), Ok(None)));
        // A block that the database calls by that hash, with a parent that fits.
        let (_, forged) = header(6, first);
        let claimed = H256::repeat_byte(9);
        store.add_block_header(claimed, forged).await?;
        assert!(matches!(anchor(claimed), Err(Failure::Wrong(_))));
        // One that leaves out heights.
        let (jump, forged) = header(9, next);
        store.add_block_header(jump, forged).await?;
        assert!(matches!(anchor(jump), Err(Failure::Wrong(_))));
        Ok(())
    }
}
