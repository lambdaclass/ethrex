//! Byte-shards whose staged storage is deleted before the sync ends, as the new state file has it.
//!
//! The staged storage of Mainnet and the state file that is built from it would not fit on a disk of 200 GB
//! together. So once a byte-shard is built, verified and durable in the state file, its staged slots
//! are deleted, and the built shard takes their place: it is the oldest layer below the runs that healing
//! writes later. Accounts stay staged.
//!
//! What was deleted cannot be read from anywhere else, so each step is durable before the next one:
//! 1. The pages of the shard are synced.
//! 2. A release record replaces the previous one of the byte-shard. It has all that is needed to find the
//!    shard in the state file after a restart. From here on the runs that existed do not count any more.
//! 3. The runs are deleted, and later builds may use the pages of the previous version of the shard.
//!
//! The manifest and the records are written at different times. The manifest names the record it knows of each
//! byte-shard. If there is another one, that is newer than the manifest: the runs that the manifest has
//! of the byte-shard are part of the built shard, which is also what tells which storage is complete.

use ethrex_storage::api::BuiltShard;

use super::*;

const RELEASED_DIR: &str = "released";
const RECORD_MAGIC: &[u8; 8] = b"EXRELSH1";

/// Staged storage up to this size is not worth another sync per byte-shard. It is deleted at the end.
pub(super) const KEEP_STAGED_STORAGE_BYTES: u64 = if cfg!(test) {
    0
} else {
    8 * 1024 * 1024 * 1024
};

pub(super) type RecordHash = [u8; 32];
pub(super) const NO_RECORD: RecordHash = [0; 32];

/// What a byte-shard was built from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BuiltFrom {
    /// Value of [`SnapFlatStaging::byte_shard_gen`].
    pub(super) mutation_gen: u64,
    /// Of the code hashes, see [`update_shard_code_commitment`].
    pub(super) codes: [u8; 32],
    /// Of all accounts.
    pub(super) accounts: [u8; 32],
}

/// Digests of the accounts of a byte-shard, in their order.
#[derive(Clone, Default)]
pub(super) struct AccountDigests {
    codes: Sha256,
    accounts: Sha256,
    record: Vec<u8>,
}

impl AccountDigests {
    pub(super) fn add(&mut self, hash: H256, account: &AccountState) {
        if account.code_hash != *EMPTY_KECCAK_HASH {
            update_shard_code_commitment(&mut self.codes, hash, account.code_hash);
        }
        encode_account_record(&mut self.record, hash, Some(account));
        self.accounts.update(&self.record);
    }

    pub(super) fn finish(self, mutation_gen: u64) -> BuiltFrom {
        BuiltFrom {
            mutation_gen,
            codes: self.codes.finalize().into(),
            accounts: self.accounts.finalize().into(),
        }
    }
}

/// The storage of a byte-shard whose runs were deleted.
pub(super) struct StorageBase {
    /// All older runs are part of it.
    seq: u64,
    record: RecordHash,
    /// Size of the runs that it replaced.
    staged_bytes: u64,
    /// `None` until the state file is open.
    shard: Option<Arc<dyn BuiltShard>>,
}

impl StorageBase {
    pub(super) fn staged_bytes(&self) -> u64 {
        self.staged_bytes
    }

    pub(super) fn record(&self) -> RecordHash {
        self.record
    }

    pub(super) fn seq(&self) -> u64 {
        self.seq
    }

    /// The base as the oldest run of its byte-shard.
    pub(super) fn as_run(&self, byte_shard: u8) -> Result<StorageRunMeta, SyncError> {
        let shard = self.shard.as_ref().ok_or_else(|| {
            io_err(format!(
                "the state file with byte-shard {byte_shard:#04x} is not open"
            ))
        })?;
        let (min_account, max_account) = byte_shard_key_range(byte_shard);
        Ok(StorageRunMeta {
            file_id: u64::MAX,
            seq: self.seq,
            path: PathBuf::new(),
            size_bytes: self.staged_bytes,
            compact_v3: true,
            min_account,
            max_account,
            sparse_index: Arc::new([]),
            account_bloom: None,
            content_sha256: self.record,
            pending_sync_file: None,
            built: Some(Arc::clone(shard)),
        })
    }
}

/// A stored release record.
pub(super) struct ReleaseRecord {
    byte_shard: u8,
    seq: u64,
    staged_bytes: u64,
    codes: [u8; 32],
    accounts: [u8; 32],
    /// See [`ShardedBulkLoadSession::shard_record`].
    session_record: Vec<u8>,
    hash: RecordHash,
    /// The manifest does not know of it.
    pub(super) newer_than_manifest: bool,
}

impl ReleaseRecord {
    fn encode(
        byte_shard: u8,
        seq: u64,
        staged_bytes: u64,
        from: &BuiltFrom,
        session_record: &[u8],
    ) -> (Vec<u8>, RecordHash) {
        let mut out = Vec::new();
        out.extend_from_slice(RECORD_MAGIC);
        out.push(byte_shard);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&staged_bytes.to_le_bytes());
        out.extend_from_slice(&from.codes);
        out.extend_from_slice(&from.accounts);
        out.extend_from_slice(session_record);
        let hash: RecordHash = Sha256::digest(&out).into();
        out.extend_from_slice(&hash);
        (out, hash)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (body, hash) = bytes.split_last_chunk::<32>()?;
        if Sha256::digest(body).as_slice() != hash {
            return None;
        }
        let (magic, body) = body.split_first_chunk::<8>()?;
        let ([byte_shard], body) = body.split_first_chunk::<1>()?;
        let (seq, body) = body.split_first_chunk::<8>()?;
        let (staged_bytes, body) = body.split_first_chunk::<8>()?;
        let (codes, body) = body.split_first_chunk::<32>()?;
        let (accounts, session_record) = body.split_first_chunk::<32>()?;
        (magic == RECORD_MAGIC).then(|| Self {
            byte_shard: *byte_shard,
            seq: u64::from_le_bytes(*seq),
            staged_bytes: u64::from_le_bytes(*staged_bytes),
            codes: *codes,
            accounts: *accounts,
            session_record: session_record.to_vec(),
            hash: *hash,
            newer_than_manifest: false,
        })
    }

    pub(super) fn byte_shard(&self) -> u8 {
        self.byte_shard
    }

    pub(super) fn as_base(&self) -> StorageBase {
        StorageBase {
            seq: self.seq,
            record: self.hash,
            staged_bytes: self.staged_bytes,
            shard: None,
        }
    }
}

fn record_path(root: &Path, byte_shard: u8) -> PathBuf {
    root.join(RELEASED_DIR)
        .join(format!("{byte_shard:02x}.rec"))
}

/// Before anything can be released, so that a stored record never depends on another thread that has just
/// created the directory.
pub(super) fn create_released_dir(root: &Path) -> Result<(), SyncError> {
    fs::create_dir_all(root.join(RELEASED_DIR))
        .map_err(|e| io_err(format!("create directory of release records: {e}")))?;
    sync_dir(root)
}

/// Gives back what an interrupted build has left in the state file. It may have filled the disk, and all
/// that follows needs some space.
pub fn reclaim_unfinished_space(store: &Store, staging_dir: &Path) -> Result<(), SyncError> {
    if let Some(records) = load_records(staging_dir, &[])? {
        let records: Vec<Vec<u8>> = records.into_iter().map(|r| r.session_record).collect();
        store
            .reclaim_durable_bulk_space(&records)
            .map_err(SyncError::Store)?;
    }
    Ok(())
}

/// The release records that go with a manifest, which knows of the hashes `known`. `None` if one is damaged
/// or missing: nothing else tells what the staging area had then.
pub(super) fn load_records(
    root: &Path,
    known: &[RecordHash],
) -> Result<Option<Vec<ReleaseRecord>>, SyncError> {
    // The process may have ended between replacing a record and syncing that. Nothing may be done that relies
    // on the new record while a power cut could still bring back the old one.
    let dir = root.join(RELEASED_DIR);
    if dir
        .try_exists()
        .map_err(|e| io_err(format!("stat directory of release records: {e}")))?
    {
        sync_dir(&dir)?;
    }
    let mut records = Vec::new();
    for byte_shard in 0..=u8::MAX {
        let known = known.get(usize::from(byte_shard)).unwrap_or(&NO_RECORD);
        let bytes = match fs::read(record_path(root, byte_shard)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if *known != NO_RECORD {
                    return Ok(None);
                }
                continue;
            }
            Err(err) => return Err(io_err(format!("read release record: {err}"))),
        };
        let Some(mut record) =
            ReleaseRecord::decode(&bytes).filter(|record| record.byte_shard == byte_shard)
        else {
            return Ok(None);
        };
        record.newer_than_manifest = record.hash != *known;
        records.push(record);
    }
    Ok(Some(records))
}

/// The state file under construction, while no [`StreamingV6BulkCoordinator`] works on it.
pub(super) struct ParkedSession {
    pub(super) session: Arc<Box<dyn ShardedBulkLoadSession>>,
    pub(super) built_from: BuiltShardGens,
}

impl StorageShard {
    pub(super) fn base(&self, byte_shard: u8) -> Option<&StorageBase> {
        self.bases.get(usize::from(byte_shard & 0x0f))?.as_ref()
    }

    pub(super) fn base_mut(&mut self, byte_shard: u8) -> Option<&mut Option<StorageBase>> {
        self.bases.get_mut(usize::from(byte_shard & 0x0f))
    }

    /// The bases that have accounts of `low..=high`, as runs.
    pub(super) fn bases_as_runs(
        &self,
        shard: usize,
        low: H256,
        high: H256,
    ) -> Result<Vec<StorageRunMeta>, SyncError> {
        let top = u8::try_from(shard << 4).unwrap_or(u8::MAX);
        (top..=top | 0x0f)
            .filter(|byte| (low.0[0]..=high.0[0]).contains(byte))
            .filter_map(|byte| self.base(byte).map(|base| base.as_run(byte)))
            .collect()
    }

    fn staged_bytes(&self) -> u64 {
        self.runs
            .iter()
            .fold(0, |sum, run| sum.saturating_add(run.size_bytes))
    }
}

/// Deletes the state file of a sync that is over or starts again.
pub async fn discard_unfinished_state_file(store: &Store) {
    let store = store.clone();
    let discard = move || store.discard_durable_bulk_session();
    match tokio::task::spawn_blocking(discard).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!(%err, "Could not delete the state file of a snap sync"),
        Err(err) => warn!(%err, "Could not delete the state file of a snap sync"),
    }
}

impl SnapFlatStaging {
    fn storage_base_exists(&self, byte_shard: u8) -> Result<bool, SyncError> {
        Ok(self
            .storage_shard(usize::from(byte_shard >> 4))?
            .read()
            .map_err(|_| SyncError::FlatStatePoisoned)?
            .base(byte_shard)
            .is_some())
    }

    /// Bytes of all staged slots.
    fn staged_storage_bytes(&self) -> u64 {
        self.storage_shards
            .iter()
            .filter_map(|shard| shard.read().ok().map(|shard| shard.staged_bytes()))
            .fold(0, u64::saturating_add)
    }

    /// Deletes the staged slots of a byte-shard that was just built, if that is worth it.
    ///
    /// Any error is final: it is unknown then what is durable.
    pub(super) fn after_build(
        &self,
        session: &dyn ShardedBulkLoadSession,
        byte_shard: u8,
        from: &BuiltFrom,
    ) -> Result<(), SyncError> {
        let has_base = self.storage_base_exists(byte_shard)?;
        // Without a new record the old version of the shard would have to stay as well.
        let keep = self.keep_staged_storage_bytes.load(Ordering::Relaxed);
        if has_base || self.staged_storage_bytes() > keep {
            self.release_staged_storage(session, byte_shard, from)?;
        } else {
            session.release_superseded(usize::from(byte_shard));
        }
        Ok(())
    }

    /// See the description of this module.
    fn release_staged_storage(
        &self,
        session: &dyn ShardedBulkLoadSession,
        byte_shard: u8,
        from: &BuiltFrom,
    ) -> Result<(), SyncError> {
        let not_durable = |err: StoreError| io_err(format!("release staged storage: {err}"));
        let shard_idx = usize::from(byte_shard);
        session.sync().map_err(not_durable)?;
        let session_record = session.shard_record(shard_idx).map_err(not_durable)?;
        let (Some(session_record), Some(built)) = (session_record, session.built_shard(shard_idx))
        else {
            return Err(io_err(format!("byte-shard {byte_shard:#04x} is not built")));
        };
        crate::sync::crash_point("before_release_record");

        let top_shard = shard_idx >> 4;
        let _io_guard = self
            .storage_io_lock(top_shard)?
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        // Changes since are in runs or overlays, which cannot be told from those that were built.
        if self.byte_shard_gen(byte_shard) != from.mutation_gen
            || self.byte_shard_has_pending_overlay(byte_shard)
        {
            return Ok(());
        }
        let (seq, staged_bytes) = {
            let mut guard = self
                .storage_shard(top_shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let staged = guard.runs.iter().filter(|r| r.byte_shard() == byte_shard);
            let staged = staged.fold(0, |sum: u64, run| sum.saturating_add(run.size_bytes));
            let before = guard.base(byte_shard).map_or(0, StorageBase::staged_bytes);
            (guard.next_run_ids().1, before.max(staged))
        };
        let (record, hash) =
            ReleaseRecord::encode(byte_shard, seq, staged_bytes, from, &session_record);
        self.store_record(byte_shard, &record)?;
        crate::sync::crash_point("after_release_record");

        let deleted: Vec<StorageRunMeta> = {
            let mut guard = self
                .storage_shard(top_shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let deleted = guard
                .runs
                .extract_if(.., |run| run.byte_shard() == byte_shard)
                .collect();
            if let Some(base) = guard.base_mut(byte_shard) {
                *base = Some(StorageBase {
                    seq,
                    record: hash,
                    staged_bytes,
                    shard: Some(built),
                });
            }
            guard.runs_epoch = guard.runs_epoch.wrapping_add(1);
            deleted
        };
        for run in &deleted {
            fs::remove_file(&run.path)
                .or_else(|err| match err.kind() {
                    ErrorKind::NotFound => Ok(()),
                    _ => Err(err),
                })
                .map_err(|err| io_err(format!("delete staged storage: {err}")))?;
        }
        crate::sync::crash_point("after_release");
        session.release_superseded(shard_idx);
        Ok(())
    }

    fn store_record(&self, byte_shard: u8, record: &[u8]) -> Result<(), SyncError> {
        let path = record_path(&self.root_dir, byte_shard);
        let tmp = path.with_extension("tmp");
        let dir = self.root_dir.join(RELEASED_DIR);
        let write = || -> std::io::Result<()> {
            let mut file = File::create(&tmp)?;
            file.write_all(record)?;
            file.sync_data()?;
            fs::rename(&tmp, &path)?;
            File::open(&dir)?.sync_all()
        };
        write().map_err(|err| io_err(format!("store release record: {err}")))
    }

    /// Opens the state file that has the storage of the released byte-shards, after a restart.
    ///
    /// `verified` are the storage roots that the manifest has. They are corrected for what was released
    /// after it. Returns `false` if the state file does not have what the records say.
    pub fn open_released_storage(
        &self,
        store: &Store,
        verified: &mut VerifiedStorageRoots,
    ) -> Result<bool, SyncError> {
        let records = std::mem::take(
            &mut *self
                .release_records
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?,
        );
        if records.is_empty() {
            // Nothing refers to what an earlier sync may have left.
            store
                .discard_durable_bulk_session()
                .map_err(SyncError::Store)?;
            return Ok(true);
        }
        let started = Instant::now();
        let session_records: Vec<Vec<u8>> =
            records.iter().map(|r| r.session_record.clone()).collect();
        let session = match store
            .open_durable_sharded_bulk_session(&shard_ranges_256(), &session_records)
        {
            Ok(Some(session)) => session,
            Ok(None) => {
                error!(
                    "The state file does not have the storage that was deleted from the staging area"
                );
                return Ok(false);
            }
            // It may be there, so the records have to stay.
            Err(err) => return Err(SyncError::Store(err)),
        };
        drop(session_records);
        for record in &records {
            let built = session.built_shard(usize::from(record.byte_shard));
            let mut guard = self
                .storage_shard(usize::from(record.byte_shard >> 4))?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if let Some(Some(base)) = guard.base_mut(record.byte_shard) {
                base.shard = built;
            }
            guard.runs_epoch = guard.runs_epoch.wrapping_add(1);
        }
        let mut built_from: Box<[Option<BuiltFrom>]> = vec![None; V6_SHARD_COUNT].into();
        let threads = own_threads("released-storage", rayon::current_num_threads().min(8));
        for records in records.chunks(8) {
            let scan = || -> Result<Vec<_>, SyncError> {
                records
                    .par_iter()
                    .map(|record| self.compare_with_built(record))
                    .collect()
            };
            let compared = match &threads {
                Some(threads) => threads.install(scan)?,
                None => scan()?,
            };
            for (record, (from, roots)) in records.iter().zip(compared) {
                if let Some(slot) = built_from.get_mut(usize::from(record.byte_shard)) {
                    *slot = from;
                }
                for (account, root) in roots {
                    match root {
                        Some(root) => verified.try_insert_no_prev(account, root),
                        None => verified.try_remove(&account).map(|_| ()),
                    }
                    .map_err(|err| io_err(format!("verified storage roots: {err}")))?;
                }
            }
        }
        crate::sync::crash_point("released_storage_opened");
        info!(
            byte_shards = records.len(),
            newer_than_manifest = records.iter().filter(|r| r.newer_than_manifest).count(),
            unchanged = built_from.iter().flatten().count(),
            elapsed_ms = started.elapsed().as_millis(),
            "Opened the state file with the storage that is not staged any more"
        );
        *self
            .parked_session
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)? = Some(ParkedSession {
            session: Arc::new(session),
            built_from: Arc::new(Mutex::new(built_from)),
        });
        Ok(true)
    }

    /// What the byte-shard was built from, if nothing has changed since. Also, if the record is newer than
    /// the manifest, for each staged account the root of the storage that the built shard has of it.
    #[allow(clippy::type_complexity)]
    fn compare_with_built(
        &self,
        record: &ReleaseRecord,
    ) -> Result<(Option<BuiltFrom>, Vec<(H256, Option<H256>)>), SyncError> {
        let (low, high) = byte_shard_key_range(record.byte_shard);
        let mutation_gen = self.byte_shard_gen(record.byte_shard);
        let has_runs = {
            let guard = self
                .storage_shard(usize::from(record.byte_shard >> 4))?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard
                .runs
                .iter()
                .any(|r| r.byte_shard() == record.byte_shard)
        };
        let mut digests = AccountDigests::default();
        let mut roots = Vec::new();
        for entry in self.iter_accounts_range(low, high) {
            let (hash, account) = entry?;
            digests.add(hash, &account);
            if record.newer_than_manifest && account.storage_root != *EMPTY_TRIE_HASH {
                roots.push((hash, Some(account.storage_root)));
            }
        }
        let from = digests.finish(mutation_gen);
        let same_accounts = from.codes == record.codes && from.accounts == record.accounts;
        if record.newer_than_manifest && !same_accounts {
            // Healing had changed accounts that the manifest has in an older version.
            let built = {
                let guard = self
                    .storage_shard(usize::from(record.byte_shard >> 4))?
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                let base = guard.base(record.byte_shard);
                base.and_then(|base| base.shard.clone())
            }
            .ok_or(SyncError::FlatStatePoisoned)?;
            let mut built = built.accounts().peekable();
            for (hash, root) in &mut roots {
                while built
                    .next_if(|entry| entry.as_ref().is_ok_and(|(other, _)| other < hash))
                    .is_some()
                {}
                *root = match built.peek() {
                    Some(Err(err)) => return Err(io_err(format!("read a built account: {err}"))),
                    Some(Ok((other, account)))
                        if other == hash && account.storage_root != *EMPTY_TRIE_HASH =>
                    {
                        Some(account.storage_root)
                    }
                    _ => None,
                };
            }
        }
        Ok(((same_accounts && !has_runs).then_some(from), roots))
    }

    pub(super) fn park_session(&self, parked: ParkedSession) {
        if let Ok(mut slot) = self.parked_session.lock() {
            *slot = Some(parked);
        }
    }

    pub(super) fn take_parked_session(&self) -> Result<Option<ParkedSession>, SyncError> {
        Ok(self
            .parked_session
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?
            .take())
    }

    /// Lets the next coordinator start with an empty state file.
    #[cfg(test)]
    pub(crate) fn forget_parked_session(&self) {
        assert!(!self.has_released_storage());
        self.take_parked_session().unwrap();
    }

    pub(super) fn has_released_storage(&self) -> bool {
        self.storage_shards.iter().any(|shard| {
            shard
                .read()
                .is_ok_and(|shard| shard.bases.iter().any(Option::is_some))
        })
    }

    /// Closes the state file, which can only be opened as a database when nothing reads it any more. What
    /// was released cannot be read afterwards, so this is for when nothing is left to do but that.
    pub(super) fn close_released_storage(&self) -> Result<(), SyncError> {
        for shard in &self.storage_shards {
            let mut guard = shard.write().map_err(|_| SyncError::FlatStatePoisoned)?;
            for base in guard.bases.iter_mut().flatten() {
                base.shard = None;
            }
            guard.runs_epoch = guard.runs_epoch.wrapping_add(1);
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "ethrexdb"))]
mod tests {
    use super::*;
    use ethrex_common::utils::keccak;
    use ethrex_storage::EngineType;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    type Slots = BTreeMap<H256, U256>;

    /// A staging area with all that is around it in a sync, and what should be in it.
    struct Model {
        dir: tempfile::TempDir,
        store: Option<Store>,
        staging: Option<Arc<SnapFlatStaging>>,
        coordinator: Option<StreamingV6BulkCoordinator>,
        accounts: BTreeMap<H256, (u64, Slots)>,
        released: usize,
    }

    const BYTES: [u8; 5] = [0x10, 0x11, 0x1f, 0x20, 0xff];
    const GENESIS: H256 = H256::repeat_byte(7);

    fn root(slots: &Slots) -> H256 {
        let mut trie = ethrex_trie::Trie::new_temp();
        for (slot, value) in slots {
            trie.insert(slot.0.to_vec(), value.encode_to_vec()).unwrap();
        }
        trie.hash_no_commit(&NativeCrypto)
    }

    fn state((nonce, slots): &(u64, Slots)) -> AccountState {
        AccountState {
            nonce: *nonce,
            balance: U256::from(*nonce * 1000),
            storage_root: root(slots),
            code_hash: *EMPTY_KECCAK_HASH,
        }
    }

    impl Model {
        fn staging(&self) -> &Arc<SnapFlatStaging> {
            self.staging.as_ref().unwrap()
        }

        async fn open(&mut self) -> VerifiedStorageRoots {
            let store = Store::new(self.dir.path().join("db"), EngineType::EthrexDbHybrid).unwrap();
            let path = self.dir.path().join("staging");
            reclaim_unfinished_space(&store, &path).unwrap();
            let (staging, progress) = SnapFlatStaging::open_or_resume(path, GENESIS).unwrap();
            let mut verified = progress.unwrap_or_default().verified_storage_roots;
            assert!(
                staging
                    .open_released_storage(&store, &mut verified)
                    .unwrap()
            );
            self.staging = Some(Arc::new(staging));
            self.store = Some(store);
            verified
        }

        fn commit(&self) {
            let mut verified = VerifiedStorageRoots::new();
            for (hash, account) in &self.accounts {
                verified.insert(*hash, root(&account.1));
            }
            self.staging()
                .commit_manifest(GENESIS, true, 1, GENESIS, GENESIS, &verified)
                .unwrap();
        }

        fn mutate(&mut self, rng: &mut StdRng) {
            let staging = Arc::clone(self.staging());
            let new = self.accounts.len() < 30 && rng.gen_bool(0.3);
            let hash = if new || self.accounts.is_empty() {
                let mut hash = H256(rng.r#gen());
                hash.0[0] = BYTES[rng.gen_range(0..BYTES.len())];
                hash
            } else {
                *self
                    .accounts
                    .keys()
                    .nth(rng.gen_range(0..self.accounts.len()))
                    .unwrap()
            };
            let shard = shard_for_account(hash);
            let (nonce, slots) = self.accounts.entry(hash).or_default();
            *nonce += 1;
            if rng.gen_bool(0.2) {
                staging
                    .clear_accounts_storage_for_replacement_batch(shard, &[hash])
                    .unwrap();
                slots.clear();
            }
            let count = [0, 1, 5, 400][rng.gen_range(0..4)];
            let mut batch = Vec::new();
            for _ in 0..count {
                let known = slots
                    .keys()
                    .nth(rng.gen_range(0..slots.len().max(1)))
                    .copied();
                let slot = known
                    .filter(|_| rng.gen_bool(0.4))
                    .unwrap_or_else(|| H256(rng.r#gen()));
                let value = U256::from(rng.gen_range(1..u64::MAX));
                batch.push((hash, slot, value));
                slots.insert(slot, value);
            }
            staging.write_storage_batch(shard, batch).unwrap();
            for _ in 0..rng.gen_range(0..4) {
                if let Some(slot) = slots
                    .keys()
                    .nth(rng.gen_range(0..slots.len().max(1)))
                    .copied()
                {
                    slots.remove(&slot);
                    staging.upsert_slot(hash, slot, U256::zero()).unwrap();
                }
            }
            let state = state(&self.accounts[&hash]);
            staging.upsert_account(hash, state).unwrap();
        }

        /// Through every way in which a sync reads staged slots.
        fn read(&self, hash: H256, rng: &mut StdRng) -> Slots {
            let staging = self.staging();
            let (first, last) = (H256::zero(), H256::repeat_byte(0xff));
            let slots: Slots = staging
                .scan_slots_range(hash, first, last)
                .unwrap()
                .into_iter()
                .collect();
            staging.flush_all_overlays().unwrap();
            let (low, high) = byte_shard_key_range(hash.0[0]);
            let opener = StagingSlotOpener::new_read_only_for_range(staging, low, high);
            for _ in 0..3 {
                let opened = opener.open_slots_owned(hash).unwrap();
                assert_eq!(opened.collect::<Result<Slots, _>>().unwrap(), slots);
            }
            let mut cache = StorageShardReaderCache::new();
            for _ in 0..3 {
                let from = H256(rng.r#gen());
                let limit = rng.gen_range(1..50);
                let (part, _) = staging
                    .collect_live_slots_chunk_cached(
                        &mut cache,
                        shard_for_account(hash),
                        hash,
                        from,
                        last,
                        None,
                        limit,
                    )
                    .unwrap();
                let expected: Vec<H256> =
                    slots.range(from..).map(|(s, _)| *s).take(limit).collect();
                assert_eq!(part, expected);
            }
            assert_eq!(
                staging.build_storage_hash_index(hash, 2).unwrap().0,
                root(&slots)
            );
            slots
        }

        fn check(&self, rng: &mut StdRng) {
            for (hash, account) in &self.accounts {
                assert_eq!(self.read(*hash, rng), account.1, "{hash:x}");
                assert_eq!(
                    self.staging().get_account(*hash).unwrap(),
                    Some(state(account))
                );
            }
            let opener = StagingSlotOpener::new_read_only(self.staging());
            for (hash, account) in &self.accounts {
                let opened = opener.open_slots_owned(*hash).unwrap();
                assert_eq!(opened.collect::<Result<Slots, _>>().unwrap(), account.1);
            }
        }

        async fn build(&mut self, rng: &mut StdRng) {
            let mut coordinator = match self.coordinator.take() {
                Some(coordinator) => coordinator,
                None => {
                    let guard = crate::sync::snap_cycle_barrier(self.dir.path());
                    StreamingV6BulkCoordinator::try_open(
                        self.store.clone().unwrap(),
                        Arc::clone(self.staging()),
                        H256(rng.r#gen()),
                        Arc::new(guard.read_owned().await),
                    )
                    .unwrap()
                    .unwrap()
                }
            };
            for top in [0x1, 0x2, 0xf] {
                let bytes = BYTES
                    .into_iter()
                    .filter(|b| b >> 4 == top && rng.gen_bool(0.7));
                coordinator.submit_quiescent_byte_shards(usize::from(top), bytes.collect());
            }
            // Until all are built, or only what is in progress.
            if rng.gen_bool(0.7) {
                while {
                    let queue = coordinator.work.0.lock().unwrap();
                    let left = queue.pending_top_shards.len() + queue.ready_byte_shards.len();
                    left + queue.preparing > 0
                } {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            coordinator.pause_bg_workers_async().await.unwrap();
            // As a pivot change does.
            coordinator.abort_async().await.unwrap();
            self.released += self
                .staging()
                .storage_shards
                .iter()
                .map(|s| s.read().unwrap().bases.iter().flatten().count())
                .sum::<usize>();
        }

        /// All that is claimed to be complete has to be, whatever was stored last.
        async fn restart(&mut self, rng: &mut StdRng) {
            let before = std::mem::take(&mut self.accounts);
            self.staging = None;
            self.store = None;
            let verified = self.open().await;
            let resumed = !self
                .staging()
                .iter_all_accounts()
                .collect::<Vec<_>>()
                .is_empty();
            for entry in self.staging().iter_all_accounts().collect::<Vec<_>>() {
                let (hash, account) = entry.unwrap();
                let slots = self.read(hash, rng);
                if account.storage_root != *EMPTY_TRIE_HASH
                    && verified.try_get(&hash).unwrap() == Some(account.storage_root)
                {
                    assert_eq!(root(&slots), account.storage_root, "{hash:x}");
                }
                self.accounts.insert(hash, (account.nonce, slots));
            }
            // Go on from what is there, like healing does.
            for (hash, account) in &self.accounts {
                self.staging()
                    .upsert_account(*hash, state(account))
                    .unwrap();
            }
            if !resumed {
                self.accounts = before;
                self.accounts.clear();
            }
        }
    }

    /// Released storage reads like it was still staged, through changes, pivots and restarts, and ends up
    /// in the database.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn released_storage_is_like_staged_storage() {
        let seeds = std::env::var("SEEDS").map_or(6, |seeds| seeds.parse().unwrap());
        for seed in 0..seeds {
            let rng = &mut StdRng::seed_from_u64(seed);
            let mut model = Model {
                dir: tempfile::tempdir().unwrap(),
                store: None,
                staging: None,
                coordinator: None,
                accounts: BTreeMap::new(),
                released: 0,
            };
            model.open().await;
            let mut restarts = 0;
            for _ in 0..80 {
                match rng.gen_range(0..10) {
                    0..5 => model.mutate(rng),
                    5..7 => model.build(rng).await,
                    7 => model.commit(),
                    8 => model.check(rng),
                    _ => {
                        restarts += 1;
                        if rng.gen_bool(0.3) {
                            let accounts = model.accounts.clone();
                            model.commit();
                            model.restart(rng).await;
                            assert_eq!(model.accounts, accounts);
                        } else {
                            model.restart(rng).await;
                        }
                    }
                }
            }
            model.check(rng);
            let staging = Arc::clone(model.staging());
            let (state_root, _) = staging
                .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
                .unwrap();
            drop(staging);
            let store = model.store.clone().unwrap();
            let coordinator = StreamingV6BulkCoordinator::open_burst_only(
                store.clone(),
                model.staging.take().unwrap(),
                state_root,
            )
            .unwrap();
            // Fails unless every slot is there, as it computes all roots again.
            let staged = tokio::task::spawn_blocking(move || {
                coordinator.finish(1, keccak(b"pivot"), state_root, None)
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(staged.computed_root(), state_root);
            eprintln!(
                "seed {seed}: {restarts} restarts, {} releases seen",
                model.released
            );
            assert!(model.released > 5);
        }
    }

    #[test]
    fn release_records_have_one_encoding() {
        let from = BuiltFrom {
            mutation_gen: 3,
            codes: [1; 32],
            accounts: [2; 32],
        };
        let (bytes, hash) = ReleaseRecord::encode(0xab, 77, 99, &from, b"session");
        let record = ReleaseRecord::decode(&bytes).unwrap();
        assert_eq!(
            (record.byte_shard, record.seq, record.staged_bytes),
            (0xab, 77, 99)
        );
        assert_eq!(
            (record.codes, record.accounts, record.hash),
            ([1; 32], [2; 32], hash)
        );
        assert_eq!(record.session_record, b"session");
        for bit in 0..bytes.len() * 8 {
            let mut damaged = bytes.clone();
            damaged[bit / 8] ^= 1 << (bit % 8);
            assert!(ReleaseRecord::decode(&damaged).is_none());
        }
        for len in 0..bytes.len() {
            assert!(ReleaseRecord::decode(&bytes[..len]).is_none());
        }
    }
}
