//! Whether a state that came from elsewhere has been checked. See
//! `docs/l1/architecture/verification_gate.md`.
//!
//! Snap sync, a clone and Instant Boot all leave the same record next to the database, before the
//! state can be used. Until all checks have passed, the node follows the chain without vouching for
//! it. The record is a file of its own: it does not travel with a snapshot, so nobody inherits the
//! word of a publisher.
use crate::{api::Placement, error::StoreError, store::read_datadir_regular_file_safe};
use ethrex_common::{H256, types::BlockHeader};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const VERIFICATION_FILENAME: &str = "verification.json";
/// An operator has asked for the verification of the database, and there is no record yet.
pub const VERIFICATION_REQUEST_FILENAME: &str = "verification.request";
/// The next record, until it is complete.
pub const VERIFICATION_TEMPORARY_FILENAME: &str = "verification.json.tmp";
const VERSION: u8 = 1;

/// How the state came here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    SnapSync,
    Clone,
    InstantBoot,
    /// It was here before, and its operator asked for a check.
    Existing,
}

impl Method {
    /// Whether the data came from others and can be replaced. An operator's own database is never
    /// deleted because of a check.
    pub fn is_download(self) -> bool {
        self != Self::Existing
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// The block is on the chain that this node's consensus client calls final.
    Anchor,
    /// The state root follows from accounts and slots alone, and so does every stored hash.
    State,
    /// Pages, history records and headers.
    Structure,
    /// Blocks after it were executed with the right results.
    Execution,
}

impl Check {
    pub const ALL: [Self; 4] = [Self::Anchor, Self::State, Self::Structure, Self::Execution];
}

/// A check that passed, for the block it looked at: the first one, or one executed on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Passed {
    pub check: Check,
    pub block_number: u64,
    pub block_hash: H256,
    pub unix_seconds: u64,
    /// The program that checked.
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    version: u8,
    /// Which arrival of a state this is about. The same block can arrive twice.
    pub id: String,
    pub method: Method,
    /// The first block whose state is here.
    pub block_number: u64,
    pub block_hash: H256,
    pub state_root: H256,
    pub passed: Vec<Passed>,
    /// The first block whose body and receipts the publisher of a snapshot vouched for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_from: Option<u64>,
    /// Why the data must not be used.
    pub failed: Option<String>,
    /// After a failure: the data is gone.
    #[serde(default)]
    pub discarded: bool,
    /// Whether the state is in the database for good. Snap sync writes its record just before that.
    installed: bool,
    /// Until then: what is known of the state that it replaces.
    previous: Option<Box<Verification>>,
    /// How many reorgs this process has seen replace the block of an operator's own database.
    #[serde(skip)]
    reorgs: u64,
}

fn unix_time() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

impl Verification {
    fn new_id() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        format!(
            "{}-{}-{}",
            unix_time().as_nanos(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    pub fn new(method: Method, header: &BlockHeader, hash: H256) -> Self {
        Self {
            version: VERSION,
            id: Self::new_id(),
            method,
            block_number: header.number,
            block_hash: hash,
            state_root: header.state_root,
            passed: Vec::new(),
            history_from: None,
            failed: None,
            discarded: false,
            installed: method != Method::SnapSync,
            previous: None,
            reorgs: 0,
        }
    }

    /// Whether this is about the same block as `earlier`, and no reorg was seen in between.
    pub(crate) fn continues(&self, earlier: &Self) -> bool {
        (self.block_hash, self.reorgs) == (earlier.block_hash, earlier.reorgs)
    }

    /// What a wrong place of a stored hash says about the state. A signed snapshot is used as its publisher made it, and
    /// the publisher has to answer for that. Every other state was made by this node, also one from an unsigned
    /// snapshot, whose accounts and slots it has written into a new database. A mistake in such a rule must not
    /// cost it that.
    pub fn placement(&self) -> Placement {
        match self.method == Method::Clone && self.history_from.is_some() {
            true => Placement::Required,
            false => Placement::Reported,
        }
    }

    pub fn has_passed(&self, check: Check) -> bool {
        self.passed.iter().any(|passed| passed.check == check)
    }

    /// Whether the state is in the database for good.
    pub fn is_installed(&self) -> bool {
        self.installed
    }

    pub fn is_verified(&self) -> bool {
        self.failed.is_none() && Check::ALL.iter().all(|check| self.has_passed(*check))
    }

    /// The data that failed a check has been deleted, and so has everything before it.
    pub fn discard(&mut self) {
        (self.discarded, self.installed, self.previous) = (true, true, None);
    }

    /// Whether the database may be used without further checks. After its data was deleted it holds only
    /// what this node has executed from genesis, until a snap sync writes a new record.
    pub fn is_good(&self) -> bool {
        self.discarded || self.is_verified()
    }

    pub fn pass(&mut self, check: Check, block_number: u64, block_hash: H256) {
        if !self.has_passed(check) {
            self.passed.push(Passed {
                check,
                block_number,
                block_hash,
                unix_seconds: unix_time().as_secs(),
                version: env!("CARGO_PKG_VERSION").into(),
            });
        }
    }

    /// The record in a datadir. One that cannot be read is an error, never a missing one.
    pub fn read(datadir: &Path) -> Result<Option<Self>, StoreError> {
        let Some(raw) = read_datadir_regular_file_safe(datadir, VERIFICATION_FILENAME)? else {
            return Ok(None);
        };
        let unreadable = |why: String| {
            StoreError::Custom(format!(
                "cannot tell whether the database in {} was verified, {VERIFICATION_FILENAME}: {why}",
                datadir.display()
            ))
        };
        let record: Self =
            serde_json::from_slice(&raw).map_err(|err| unreadable(err.to_string()))?;
        if record.version != VERSION {
            return Err(unreadable(format!("unknown version {}", record.version)));
        }
        Ok(Some(record))
    }

    /// Whether this is a download that failed a check.
    pub fn is_failed_download(&self) -> bool {
        self.failed.is_some() && self.method.is_download()
    }

    /// Whether an operator asked to verify their own database, and that is not done. Nothing may delete
    /// it by itself then: a start that fails can have to do with the check.
    pub fn protects(datadir: &Path) -> Result<bool, StoreError> {
        Ok(Self::is_requested(datadir)?
            || Self::read(datadir)?.is_some_and(|record| record.is_protected()))
    }

    /// Whether a database, of whatever origin, still has to be verified or failed that.
    pub fn is_unverified(datadir: &Path) -> Result<bool, StoreError> {
        Ok(Self::is_requested(datadir)?
            || Self::read(datadir)?.is_some_and(|record| !record.is_verified()))
    }

    /// Note that the verification of the database was asked for. Opening it can change what it holds, and
    /// only then the block for the record is known. Returns whether that was not noted before.
    pub fn request(datadir: &Path) -> std::io::Result<bool> {
        // An existing file may be a link to something else, so it is never opened.
        if Self::is_requested(datadir)? {
            // The start that made it may not have come as far as this.
            File::open(datadir)?.sync_all()?;
            return Ok(false);
        }
        File::create_new(datadir.join(VERIFICATION_REQUEST_FILENAME))?.sync_all()?;
        File::open(datadir)?.sync_all()?;
        Ok(true)
    }

    pub fn is_requested(datadir: &Path) -> std::io::Result<bool> {
        match std::fs::symlink_metadata(datadir.join(VERIFICATION_REQUEST_FILENAME)) {
            // It never has contents. One with them is someone's, and would be deleted in the end.
            Ok(file) if file.is_file() && file.len() == 0 => Ok(true),
            Ok(_) => Err(std::io::Error::other(format!(
                "{VERIFICATION_REQUEST_FILENAME} in {} is not a file of ethrex",
                datadir.display()
            ))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// The record is there, or there is nothing to verify.
    pub fn clear_request(datadir: &Path) -> std::io::Result<()> {
        remove(datadir, VERIFICATION_REQUEST_FILENAME)
    }

    fn is_protected(&self) -> bool {
        !self.method.is_download() && !self.is_verified()
    }

    /// Delete the record of a database that is deleted, unless the reason was a failed check.
    pub fn forget(datadir: &Path) -> std::io::Result<()> {
        if Self::read(datadir).is_ok_and(|r| r.is_some_and(|r| r.is_failed_download())) {
            return Ok(());
        }
        Self::clear_request(datadir)?;
        remove(datadir, VERIFICATION_FILENAME)
    }

    /// Replace the record. After a crash there is the old or the new one.
    pub fn write(&self, datadir: &Path) -> Result<(), StoreError> {
        let io = |err: std::io::Error| {
            StoreError::Custom(format!(
                "cannot write {VERIFICATION_FILENAME} in {}: {err}",
                datadir.display()
            ))
        };
        let text = serde_json::to_vec_pretty(self)
            .map_err(|err| StoreError::Custom(format!("{VERIFICATION_FILENAME}: {err}")))?;
        let temporary = datadir.join(VERIFICATION_TEMPORARY_FILENAME);
        match std::fs::remove_file(&temporary) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(io(err)),
            _ => {}
        }
        let mut file = File::create_new(&temporary).map_err(io)?;
        file.write_all(&text).map_err(io)?;
        file.sync_all().map_err(io)?;
        std::fs::rename(&temporary, datadir.join(VERIFICATION_FILENAME)).map_err(io)?;
        File::open(datadir)
            .and_then(|dir| dir.sync_all())
            .map_err(io)
    }
}

fn remove(datadir: &Path, name: &str) -> std::io::Result<()> {
    match std::fs::remove_file(datadir.join(name)) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
        Ok(()) => File::open(datadir)?.sync_all(),
    }
}

/// The record of an open database. It is closed while a check is missing.
#[derive(Debug, Default)]
pub struct Gate {
    /// Databases in memory have none, and nothing is recorded for them.
    datadir: Option<PathBuf>,
    record: Mutex<Option<Verification>>,
    closed: AtomicBool,
    /// Whether this process reads a state that is still being downloaded. No check opens that.
    follower: bool,
    finalized: Mutex<Option<H256>>,
    /// Whether a reorg has replaced the block of an operator's own database, and the record knows.
    replaced: AtomicBool,
}

impl Gate {
    /// The gate of an Instant Boot follower, which stays closed for as long as it runs.
    pub(crate) fn of_follower() -> Self {
        Self {
            closed: AtomicBool::new(true),
            follower: true,
            ..Default::default()
        }
    }

    /// `arrived` tells whether the database holds the state of a record. After a crash it may not.
    pub(crate) fn open(
        datadir: Option<&Path>,
        read_only: bool,
        arrived: impl Fn(&Verification) -> Result<bool, StoreError>,
    ) -> Result<Self, StoreError> {
        let written = datadir.map(Verification::read).transpose()?.flatten();
        let mut record = Self::in_use(written.clone(), &arrived)?;
        if let Some(datadir) = datadir
            && record != written
            && !read_only
        {
            Self::store(datadir, record.as_ref())?;
        }
        // A crash can have hidden a reorg, and blocks that were not final are executed again. So the
        // verification of an operator's own database begins again.
        if let Some(record) = record.as_mut().filter(|record| record.is_protected()) {
            record.passed.clear();
        }
        Ok(Self {
            datadir: datadir.map(Path::to_owned),
            closed: AtomicBool::new(record.as_ref().is_some_and(|r| !r.is_good())),
            record: Mutex::new(record),
            follower: false,
            finalized: Mutex::new(None),
            replaced: AtomicBool::new(false),
        })
    }

    /// The newest block that the consensus client of this node calls final.
    pub fn set_finalized(&self, hash: H256) {
        if !hash.is_zero() {
            *self.finalized.lock().unwrap_or_else(|err| err.into_inner()) = Some(hash);
        }
    }

    pub fn finalized(&self) -> Option<H256> {
        *self.finalized.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Whether no other data may take the place of the database: see [`Verification::protects`].
    pub fn protects_database(&self) -> bool {
        self.lock().as_ref().is_some_and(Verification::is_protected)
    }

    /// Fail if [`Gate::protects_database`].
    pub(crate) fn check_replaceable(&self) -> Result<(), StoreError> {
        if self.protects_database() {
            return Err(StoreError::Custom(
                "snap sync would replace this database, whose operator asked for its verification. Let the verification end, or delete the database with `ethrex removedb`".into(),
            ));
        }
        Ok(())
    }

    /// The block of an operator's own database, while its verification goes on.
    pub(crate) fn own_block(&self) -> Option<(u64, H256)> {
        let current = self.lock();
        let record = current.as_ref().filter(|record| record.is_protected());
        record
            .filter(|record| record.failed.is_none())
            .map(|record| (record.block_number, record.block_hash))
    }

    /// Tell whether [`Gate::own_block`] is canonical, before that can change, or nothing if that cannot be
    /// read. Unless it surely is, no check counts that passed until then, also if it becomes canonical
    /// again. A check that failed still counts if no reorg was seen. This is not written, as a start does
    /// not count what passed before it either.
    pub(crate) fn saw_own_block(&self, is_canonical: Option<bool>) {
        let is_new_reorg = match is_canonical {
            Some(is_canonical) => {
                !self.replaced.swap(!is_canonical, Ordering::AcqRel) && !is_canonical
            }
            None => false,
        };
        if is_canonical.is_some() && !is_new_reorg {
            return;
        }
        if let Some(record) = self.lock().as_mut() {
            (record.id, record.passed) = (Verification::new_id(), Vec::new());
            record.reorgs += u64::from(is_new_reorg);
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn record(&self) -> Option<Verification> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<Verification>> {
        self.record.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// The newest of these records whose state is in the database. Those before it are kept until it
    /// is there for good, as a loss of power may still undo that.
    fn in_use(
        mut record: Option<Verification>,
        arrived: &dyn Fn(&Verification) -> Result<bool, StoreError>,
    ) -> Result<Option<Verification>, StoreError> {
        while let Some(waiting) = record.take_if(|record| !record.installed) {
            if arrived(&waiting)? {
                return Ok(Some(waiting));
            }
            record = waiting.previous.map(|previous| *previous);
        }
        Ok(record)
    }

    fn store(datadir: &Path, record: Option<&Verification>) -> Result<(), StoreError> {
        match record {
            Some(record) => record.write(datadir),
            None => Ok(remove(datadir, VERIFICATION_FILENAME)?),
        }
    }

    /// After an attempt to replace the state failed: go back to the record of the state in use.
    pub(crate) fn reconsider(
        &self,
        arrived: impl Fn(&Verification) -> Result<bool, StoreError>,
    ) -> Result<(), StoreError> {
        let mut current = self.lock();
        let Some(datadir) = &self.datadir else {
            return Ok(());
        };
        let record = Self::in_use(current.clone(), &arrived)?;
        if record != *current {
            Self::store(datadir, record.as_ref())?;
            let closed = record.as_ref().is_some_and(|r| !r.is_good());
            *current = record;
            self.closed.store(closed, Ordering::Release);
        }
        Ok(())
    }

    /// The state that begins at this block is in the database for good.
    pub(crate) fn installed(&self, block_hash: H256) -> Result<(), StoreError> {
        let mut current = self.lock();
        let (Some(datadir), Some(waiting)) = (&self.datadir, current.as_mut()) else {
            return Ok(());
        };
        if waiting.block_hash == block_hash && !waiting.installed {
            let mut record = waiting.clone();
            (record.installed, record.previous) = (true, None);
            record.write(datadir)?;
            *waiting = record;
        }
        Ok(())
    }

    /// Close the gate for a state that is about to become usable. What was checked before does not
    /// count for it.
    pub(crate) fn close(
        &self,
        mut record: Verification,
        arrived: impl Fn(&Verification) -> Result<bool, StoreError>,
    ) -> Result<(), StoreError> {
        if self.follower {
            return Err(StoreError::Custom(
                "an Instant Boot follower cannot replace its state".into(),
            ));
        }
        let Some(datadir) = &self.datadir else {
            return Ok(());
        };
        // Only its own verification can begin again.
        if record.method.is_download() {
            self.check_replaceable()?;
        }
        let mut current = self.lock();
        if !record.installed {
            record.previous = Self::in_use(current.clone(), &arrived)?.map(Box::new);
        }
        self.closed.store(true, Ordering::Release);
        // If this fails, the state does not become usable, and the old record stays true.
        if let Err(err) = record.write(datadir) {
            let closed = current.as_ref().is_some_and(|r| !r.is_good());
            self.closed.store(closed, Ordering::Release);
            return Err(err);
        }
        if let Some(old) = current.as_ref().filter(|_| !record.method.is_download()) {
            record.reorgs = old.reorgs + 1;
        }
        *current = Some(record);
        Ok(())
    }

    /// Record a check of the state whose record has this `id`. The last one opens the gate. Returns
    /// whether it is open, and false for a state that has been replaced.
    pub fn pass(
        &self,
        id: &str,
        check: Check,
        block_number: u64,
        block_hash: H256,
    ) -> Result<bool, StoreError> {
        self.change(id, |record| record.pass(check, block_number, block_hash))
    }

    /// Record that this state is wrong. The gate stays closed for good.
    pub fn fail(&self, id: &str, reason: &str) -> Result<(), StoreError> {
        self.change(id, |record| {
            record.failed.get_or_insert_with(|| reason.to_owned());
        })
        .map(drop)
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut Verification)) -> Result<bool, StoreError> {
        let mut current = self.lock();
        let (Some(datadir), Some(record)) = (&self.datadir, current.as_mut()) else {
            return Ok(false);
        };
        if record.id != id {
            return Ok(false);
        }
        let mut next = record.clone();
        change(&mut next);
        if next.is_verified() {
            // Finality is far beyond it.
            (next.installed, next.previous) = (true, None);
        }
        if next != *record {
            next.write(datadir)?;
            *record = next;
        }
        let good = record.is_good();
        self.closed.store(!good, Ordering::Release);
        Ok(good)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(number: u64) -> (Verification, String, H256) {
        let header = BlockHeader {
            number,
            state_root: H256::from_low_u64_be(number + 100),
            ..Default::default()
        };
        let hash = H256::from_low_u64_be(number);
        let record = Verification::new(Method::Clone, &header, hash);
        let id = record.id.clone();
        (record, id, hash)
    }

    fn open(datadir: &Path) -> Result<Gate, StoreError> {
        Gate::open(Some(datadir), false, never)
    }

    fn never(_: &Verification) -> Result<bool, StoreError> {
        Ok(false)
    }

    #[test]
    fn a_request_overwrites_nothing() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        assert!(!Verification::is_requested(tmp.path())?);
        assert!(Verification::request(tmp.path())?);
        assert!(!Verification::request(tmp.path())?);
        assert!(Verification::protects(tmp.path())?);
        Verification::clear_request(tmp.path())?;
        assert!(!Verification::protects(tmp.path())?);
        // Someone else's.
        let data = tmp.path().join("data");
        std::fs::write(&data, "data")?;
        std::os::unix::fs::symlink(&data, tmp.path().join(VERIFICATION_REQUEST_FILENAME))?;
        assert!(Verification::request(tmp.path()).is_err());
        assert!(Verification::protects(tmp.path()).is_err());
        assert_eq!(std::fs::read(&data)?, b"data");
        Ok(())
    }

    /// Snap sync writes the record before it replaces the database, and that can fail or be interrupted.
    #[test]
    fn a_state_that_never_arrived_changes_nothing() -> Result<(), StoreError> {
        let pivot = |number| {
            let (mut record, id, hash) = block(number);
            (record.method, record.installed) = (Method::SnapSync, false);
            (record, id, hash)
        };
        // Before that: nothing, something verified, and something with a check missing.
        for passed in [None, Some(4), Some(1)] {
            let tmp = tempfile::tempdir()?;
            let gate = open(tmp.path())?;
            if let Some(passed) = passed {
                let (record, id, hash) = block(7);
                gate.close(record, never)?;
                for check in &Check::ALL[..passed] {
                    gate.pass(&id, *check, 7, hash)?;
                }
            }
            let (before, closed) = (gate.record(), gate.is_closed());
            let same = |gate: &Gate| {
                assert_eq!((gate.record(), gate.is_closed()), (before.clone(), closed));
            };
            let restart = |arrived: &dyn Fn(&Verification) -> Result<bool, StoreError>| {
                Gate::open(Some(tmp.path()), true, arrived)
            };
            // The first try fails, and nothing could be cleaned up. The second one too.
            gate.close(pivot(8).0, never)?;
            gate.close(pivot(9).0, never)?;
            assert!(gate.is_closed());
            same(&restart(&never)?);
            gate.reconsider(never)?;
            same(&gate);
            same(&open(tmp.path())?);

            // One arrives, but it is not sure to stay. Another one fails after it.
            let (first, id, hash) = pivot(9);
            let has_first = |record: &Verification| Ok(record.id == id);
            gate.close(first, never)?;
            gate.reconsider(has_first)?;
            gate.close(pivot(10).0, has_first)?;
            assert!(restart(&has_first)?.is_closed());
            gate.reconsider(has_first)?;
            for gate in [&gate, &restart(&has_first)?] {
                assert!(gate.is_closed());
                assert!(gate.record().is_some_and(|record| record.id == id));
            }
            // A loss of power undoes the first one as well.
            same(&restart(&never)?);
            // From here on it is there for good.
            gate.installed(H256::zero())?;
            same(&restart(&never)?);
            gate.installed(hash)?;
            assert!(gate.is_closed());
            assert_eq!(restart(&never)?.record(), gate.record());
        }
        Ok(())
    }

    /// Only once it is verified, it is a database like any other.
    #[test]
    fn snap_sync_does_not_replace_a_database_under_verification() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let gate = open(tmp.path())?;
        let (mut record, id, hash) = block(7);
        record.method = Method::Existing;
        gate.close(record, never)?;
        for reason in [None, Some("wrong root")] {
            if let Some(reason) = reason {
                gate.fail(&id, reason)?;
            }
            let before = gate.record();
            assert!(gate.check_replaceable().is_err());
            assert!(gate.close(block(9).0, never).is_err());
            assert_eq!((gate.record(), gate.is_closed()), (before, true));
        }
        let tmp = tempfile::tempdir()?;
        let gate = open(tmp.path())?;
        let (mut record, id, _) = block(7);
        record.method = Method::Existing;
        gate.close(record, never)?;
        for check in Check::ALL {
            gate.pass(&id, check, 7, hash)?;
        }
        gate.check_replaceable()?;
        gate.close(block(9).0, never)
    }

    #[test]
    fn a_deleted_database_takes_its_record_along() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let (mut record, ..) = block(7);
        record.write(tmp.path())?;
        Verification::forget(tmp.path())?;
        Verification::forget(tmp.path())?;
        assert_eq!(Verification::read(tmp.path())?, None);
        // But not the reason to use no snapshot again.
        record.failed = Some("wrong root".into());
        record.write(tmp.path())?;
        Verification::forget(tmp.path())?;
        assert_eq!(Verification::read(tmp.path())?, Some(record));
        Ok(())
    }

    #[test]
    fn only_all_checks_open_it() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let gate = open(tmp.path())?;
        assert!(!gate.is_closed(), "a database without a record is used");
        let (record, id, _) = block(7);
        gate.close(record, never)?;
        for (index, check) in Check::ALL.into_iter().enumerate() {
            assert!(gate.is_closed());
            // A restart at any point changes nothing.
            let again = open(tmp.path())?;
            assert!(again.is_closed());
            assert_eq!(again.record(), gate.record());
            // Twice is not two checks.
            for _ in 0..2 {
                let open = gate.pass(&id, check, 9, H256::from_low_u64_be(9))?;
                assert_eq!(open, index == 3);
            }
        }
        assert!(!gate.is_closed());
        assert!(!open(tmp.path())?.is_closed());
        Ok(())
    }

    #[test]
    fn a_failure_is_for_good() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let gate = open(tmp.path())?;
        let (record, id, hash) = block(7);
        gate.close(record, never)?;
        gate.fail(&id, "wrong root")?;
        gate.fail(&id, "something later")?;
        for check in Check::ALL {
            assert!(!gate.pass(&id, check, 7, hash)?);
        }
        let again = open(tmp.path())?;
        assert!(gate.is_closed() && again.is_closed());
        let failed = again.record().and_then(|record| record.failed);
        assert_eq!(failed.as_deref(), Some("wrong root"));
        // Without the data, the database is a new one, until other data arrives.
        let mut record = again.record().expect("a record");
        (record.installed, record.previous) = (false, Some(Box::new(block(6).0)));
        record.discard();
        record.write(tmp.path())?;
        let empty = open(tmp.path())?;
        assert!(!empty.is_closed());
        assert_eq!(empty.record(), Some(record));
        empty.close(block(8).0, never)?;
        assert!(empty.is_closed());
        Ok(())
    }

    /// A check that ends after another snap sync says nothing about the new state.
    #[test]
    fn checks_of_a_replaced_state_do_not_count() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let gate = open(tmp.path())?;
        // Even the same block.
        let ((old, old_id, hash), (new, new_id, _)) = (block(7), block(7));
        gate.close(old, never)?;
        for check in Check::ALL {
            gate.pass(&old_id, check, 7, hash)?;
        }
        assert!(!gate.is_closed());
        gate.close(new.clone(), never)?;
        for check in Check::ALL {
            assert!(!gate.pass(&old_id, check, 7, hash)?);
        }
        gate.fail(&old_id, "wrong root")?;
        assert!(gate.is_closed());
        assert_eq!(gate.record(), Some(new));
        assert!(gate.pass(&new_id, Check::State, 7, hash).is_ok());
        Ok(())
    }

    #[test]
    fn an_unreadable_record_is_not_a_missing_one() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join(VERIFICATION_FILENAME);
        let (record, ..) = block(7);
        record.write(tmp.path())?;
        let text = std::fs::read_to_string(&path)?;
        for bad in ["", "{}", &text.replace("\"version\": 1", "\"version\": 2")] {
            std::fs::write(&path, bad)?;
            assert!(open(tmp.path()).is_err(), "{bad}");
        }
        // What a crash during a change leaves does not matter.
        std::fs::write(&path, &text)?;
        std::fs::write(tmp.path().join("verification.json.tmp"), "half")?;
        assert_eq!(Verification::read(tmp.path())?, Some(record.clone()));
        record.write(tmp.path())
    }

    #[test]
    fn a_record_that_cannot_be_written_changes_nothing() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir()?;
        let gate = open(tmp.path())?;
        // Something that cannot be replaced by a file.
        std::fs::create_dir(tmp.path().join("verification.json.tmp"))?;
        assert!(gate.close(block(7).0, never).is_err());
        assert!(!gate.is_closed());
        assert_eq!(gate.record(), None);
        Ok(())
    }
}
