use crate::peer_handler::{DumpError, PeerHandler};
use crate::snap::telemetry::SNAP_TELEMETRY;
use crate::snap::{
    async_fs,
    constants::{BYTECODE_CHUNK_SIZE, CODE_HASH_WRITE_BUFFER_SIZE},
    request_bytecodes, request_bytecodes_speculative, request_bytecodes_streaming,
};
use crate::sync::SyncError;
use crate::sync::flat_staging::VerifiedCodeSet;
use crate::utils::{dump_to_file, get_code_hashes_snapshot_file};
use ethrex_common::{H256, types::Code};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::Store;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

/// Bounded channel capacity for speculative background bytecode hints.
const BG_CODE_CHANNEL_CAPACITY: usize = 64;

/// Maximum consecutive empty/failed retries per chunk in speculative background mode.
/// Prevents obsolete/abandoned-fork bytecode hashes from stalling sync.
const SPECULATIVE_BYTECODE_MAX_RETRIES: u8 = 3;

/// Cap the in-memory dedup set inside the background worker so memory remains strictly bounded.
const BG_SEEN_CAP: usize = 256_000;

/// Flush speculative background bytecodes to storage every 4,096 hashes (instead of waiting
/// for a full 50,000-hash batch) so cancellation at the end of healing preserves almost all
/// downloaded codes and minimizes final bytecode reconciliation work.
const SPECULATIVE_BYTECODE_BATCH_SIZE: usize = 4_096;

/// Manages code hash collection and async file writing
pub struct CodeHashCollector {
    // Buffer to store code hashes
    buffer: HashSet<H256>,
    // Deduplicate across snapshot files and subsequent healing rounds.
    seen: HashSet<H256>,
    // Directory to store code hashes
    snapshots_dir: PathBuf,
    // Index of the current code hash file
    file_index: u64,
    // JoinSet to manage async disk writes
    disk_tasks: JoinSet<Result<(), DumpError>>,
}

impl CodeHashCollector {
    /// Creates a new code collector
    pub fn new(snapshots_dir: PathBuf) -> Self {
        Self {
            buffer: HashSet::new(),
            seen: HashSet::new(),
            snapshots_dir,
            file_index: 0,
            disk_tasks: JoinSet::new(),
        }
    }

    /// Adds a code hash to the buffer
    pub fn add(&mut self, hash: H256) {
        self.buffer.insert(hash);
    }

    /// Flushes the buffer to a file if the buffer is larger than [`CODE_HASH_WRITE_BUFFER_SIZE`]
    pub async fn flush_if_needed(&mut self) -> Result<(), SyncError> {
        if self.buffer.len() >= CODE_HASH_WRITE_BUFFER_SIZE {
            self.check_previous_task().await?;

            let buffer = std::mem::take(&mut self.buffer);
            self.flush_buffer(buffer).await;
        }
        Ok(())
    }

    /// Drain known hashes, skipping any bytecode already persisted in `store`.
    /// Healing can register more code after this pass.
    pub async fn download_pending(
        &mut self,
        peers: &mut PeerHandler,
        store: &Store,
    ) -> Result<(), SyncError> {
        while !self.disk_tasks.is_empty() {
            self.check_previous_task().await?;
        }
        let files = async_fs::read_dir_paths(&self.snapshots_dir).await?;
        // The last partial buffer is already in memory. Drain it before
        // reading the spill files, keeping one network batch across files.
        let mut pending = std::mem::take(&mut self.buffer)
            .into_iter()
            .collect::<Vec<_>>();
        let mut paths = files.iter();
        let mut batch = Vec::with_capacity(BYTECODE_CHUNK_SIZE);
        loop {
            for hash in pending {
                if self.seen.insert(hash) && !store.has_account_code(hash)? {
                    batch.push(hash);
                    if batch.len() == BYTECODE_CHUNK_SIZE {
                        download_batch(peers, store, &mut batch).await?;
                    }
                }
            }
            let Some(path) = paths.next() else { break };
            let contents = async_fs::read_file(path).await?;
            pending = RLPDecode::decode(&contents)
                .map_err(|_| SyncError::CodeHashesSnapshotDecodeError(path.clone()))?;
        }
        if !batch.is_empty() {
            download_batch(peers, store, &mut batch).await?;
        }
        for path in files {
            async_fs::remove_file(&path).await?;
        }
        Ok(())
    }

    /// Discard all buffered and spilled speculative code hashes (used once exact required
    /// code hashes have been derived from the final healed flat state).
    pub async fn clear_spilled(&mut self) -> Result<(), SyncError> {
        while !self.disk_tasks.is_empty() {
            self.check_previous_task().await?;
        }
        self.buffer.clear();
        self.seen.clear();
        let files = async_fs::read_dir_paths(&self.snapshots_dir).await?;
        for path in files {
            async_fs::remove_file(&path).await?;
        }
        Ok(())
    }

    /// Drain only the in-memory buffer as speculative hints for an active
    /// [`BackgroundCodeDownloader`] without marking hashes permanently as seen.
    pub fn drain_buffer_hints(&mut self) -> Vec<H256> {
        std::mem::take(&mut self.buffer).into_iter().collect()
    }

    /// Spawn a bounded, cancellable, speculative background bytecode downloader that streams
    /// the current buffer and existing spill files without loading everything into memory.
    ///
    /// - Spill files are read without deletion when `delete_spilled_after_read == false` so a
    ///   subsequent synchronous `download_pending` pass still reconciles anything missed.
    /// - When `delete_spilled_after_read == true` (EthrexDB direct path, which derives exact
    ///   required bytecodes from final healed flat accounts before activation), spill files
    ///   are removed after streaming to keep disk clean.
    pub async fn spawn_background_download(
        &mut self,
        peers: PeerHandler,
        store: Store,
        delete_spilled_after_read: bool,
    ) -> Result<BackgroundCodeDownloader, SyncError> {
        self.spawn_background_download_gated(peers, store, delete_spilled_after_read, None)
            .await
    }

    /// Same as [`Self::spawn_background_download`], optionally waiting on `start_gate` before
    /// reading from or writing to `store` (used during overlapped cold sync so zero bytecodes are
    /// persisted to `store` before `anchored_history` reaches the consensus anchor hash, while
    /// still starting immediately once headers finish during Bulk Storage).
    pub async fn spawn_background_download_gated(
        &mut self,
        peers: PeerHandler,
        store: Store,
        delete_spilled_after_read: bool,
        start_gate: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<BackgroundCodeDownloader, SyncError> {
        while !self.disk_tasks.is_empty() {
            self.check_previous_task().await?;
        }
        let initial_buf: Vec<H256> = if delete_spilled_after_read {
            std::mem::take(&mut self.buffer).into_iter().collect()
        } else {
            self.buffer.iter().copied().collect()
        };
        let spill_files = async_fs::read_dir_paths(&self.snapshots_dir).await?;
        Ok(BackgroundCodeDownloader::spawn_gated(
            peers,
            store,
            initial_buf,
            spill_files,
            delete_spilled_after_read,
            start_gate,
        ))
    }

    /// Flushes the given buffer to a file
    async fn flush_buffer(&mut self, buffer: HashSet<H256>) {
        let file_name = get_code_hashes_snapshot_file(&self.snapshots_dir, self.file_index);
        let encoded = buffer.into_iter().collect::<Vec<_>>().encode_to_vec();
        let write_guard = crate::sync::snap_cycle_barrier(
            self.snapshots_dir.parent().unwrap_or(&self.snapshots_dir),
        )
        .read_owned()
        .await;
        self.disk_tasks.spawn_blocking(move || {
            let _guard = write_guard;
            let write_start = Instant::now();
            let res = dump_to_file(&file_name, encoded);
            SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
            res
        });
        self.file_index = self.file_index.saturating_add(1);
    }

    /// Check possible errors from the previous task
    async fn check_previous_task(&mut self) -> Result<(), SyncError> {
        if let Some(task) = self.disk_tasks.join_next().await {
            task?
                .inspect_err(|err| error!("Error when dumping code hashes to file: {err:?}"))
                .map_err(|_| SyncError::BytecodeFileError)?;
        }
        Ok(())
    }
}

/// Download a stream of required contract code hashes concurrently across all healthy snap
/// peers with incremental bounded writes and zero per-batch tail barriers.
/// Pass `check_store_presence = false` when the upstream scanner already filtered out
/// hashes present in `store`, avoiding redundant blocking DB reads on the consumer path.
pub(crate) async fn download_required_codes_stream(
    peers: &mut PeerHandler,
    store: &Store,
    first_batch: Vec<H256>,
    rx: mpsc::Receiver<Vec<H256>>,
    check_store_presence: bool,
) -> Result<u64, SyncError> {
    request_bytecodes_streaming(peers, store, first_batch, rx, check_store_presence).await
}

async fn download_batch(
    peers: &mut PeerHandler,
    store: &Store,
    hashes: &mut Vec<H256>,
) -> Result<(), SyncError> {
    let bytecodes = request_bytecodes(peers, hashes)
        .await?
        .ok_or(SyncError::BytecodesNotFound)?;
    let write_start = Instant::now();
    store
        .write_account_code_batch(
            hashes
                .drain(..)
                .zip(bytecodes)
                // The download worker verified each hash.
                .map(|(hash, code)| (hash, Code::from_bytecode_unchecked(code, hash)))
                .collect(),
        )
        .await?;
    SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
    Ok(())
}

async fn download_speculative_batch(
    peers: &mut PeerHandler,
    store: &Store,
    hashes: &mut Vec<H256>,
    cancel: &CancellationToken,
    verified_codes: &VerifiedCodeSet,
) -> Result<u64, SyncError> {
    if hashes.is_empty() || cancel.is_cancelled() {
        hashes.clear();
        return Ok(0);
    }
    let verified = match request_bytecodes_speculative(
        peers,
        hashes,
        SPECULATIVE_BYTECODE_MAX_RETRIES,
        cancel,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            debug!(error = %err, "Speculative bytecode batch failed; will reconcile after healing");
            hashes.clear();
            return Ok(0);
        }
    };
    hashes.clear();
    if verified.is_empty() {
        return Ok(0);
    }
    // Construct each `Code` with full inline `keccak256` verification + fresh `JUMPDEST` bitmap
    // so once `write_account_code_batch` succeeds, every persisted hash can be recorded directly
    // in `verified_codes` without re-reading and re-hashing 3M+ bytecodes during final reconciliation!
    let mut batch_to_write = Vec::with_capacity(verified.len());
    let mut written_hashes = Vec::with_capacity(verified.len());
    for (hash, raw) in verified {
        let code = Code::from_bytecode(raw, &ethrex_crypto::NativeCrypto);
        if code.hash == hash {
            written_hashes.push(hash);
            batch_to_write.push((hash, code));
        }
    }
    if batch_to_write.is_empty() {
        return Ok(0);
    }
    let count = u64::try_from(batch_to_write.len()).unwrap_or(u64::MAX);
    let write_start = Instant::now();
    store.write_account_code_batch(batch_to_write).await?;
    for hash in written_hashes {
        verified_codes.insert(hash);
    }
    SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
    Ok(count)
}

/// Bounded, cancellable, speculative background bytecode downloader that runs concurrently
/// across pivot refreshes, storage range downloads, and healing without ever stalling
/// pivot rotation or blocking final activation on obsolete/abandoned-fork code hashes.
pub struct BackgroundCodeDownloader {
    tx: Option<mpsc::Sender<Vec<H256>>>,
    cancel: CancellationToken,
    verified_codes: Arc<VerifiedCodeSet>,
    handle: Option<JoinHandle<Result<u64, SyncError>>>,
}

impl Drop for BackgroundCodeDownloader {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl BackgroundCodeDownloader {
    pub fn spawn_gated(
        mut peers: PeerHandler,
        store: Store,
        initial_buf: Vec<H256>,
        spill_files: Vec<PathBuf>,
        delete_spilled_after_read: bool,
        start_gate: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<Vec<H256>>(BG_CODE_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let verified_codes = Arc::new(VerifiedCodeSet::new());
        let worker_verified = Arc::clone(&verified_codes);

        let handle = tokio::spawn(async move {
            if let Some(gate) = start_gate {
                tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => return Ok(0),
                    res = gate => {
                        if res.is_err() {
                            return Ok(0);
                        }
                    }
                }
            }
            let mut total_downloaded = 0u64;
            let mut batch = Vec::with_capacity(SPECULATIVE_BYTECODE_BATCH_SIZE);
            let mut seen = HashSet::new();

            let push_hash = |hash: H256,
                             seen: &mut HashSet<H256>,
                             batch: &mut Vec<H256>|
             -> Result<bool, SyncError> {
                if seen.len() >= BG_SEEN_CAP {
                    seen.clear();
                }
                if seen.insert(hash) && !store.has_account_code(hash)? {
                    batch.push(hash);
                    return Ok(batch.len() >= SPECULATIVE_BYTECODE_BATCH_SIZE);
                }
                Ok(false)
            };

            // 1. Stream initial in-memory buffer.
            for hash in initial_buf {
                if worker_cancel.is_cancelled() {
                    return Ok(total_downloaded);
                }
                if push_hash(hash, &mut seen, &mut batch)? {
                    total_downloaded = total_downloaded.saturating_add(
                        download_speculative_batch(
                            &mut peers,
                            &store,
                            &mut batch,
                            &worker_cancel,
                            &worker_verified,
                        )
                        .await?,
                    );
                }
            }

            // 2. Stream spill files incrementally one by one (bounded memory).
            for path in spill_files {
                if worker_cancel.is_cancelled() {
                    return Ok(total_downloaded);
                }
                let Ok(contents) = async_fs::read_file(&path).await else {
                    continue;
                };
                let Ok(hashes) = Vec::<H256>::decode(&contents) else {
                    continue;
                };
                for hash in hashes {
                    if worker_cancel.is_cancelled() {
                        return Ok(total_downloaded);
                    }
                    if push_hash(hash, &mut seen, &mut batch)? {
                        total_downloaded = total_downloaded.saturating_add(
                            download_speculative_batch(
                                &mut peers,
                                &store,
                                &mut batch,
                                &worker_cancel,
                                &worker_verified,
                            )
                            .await?,
                        );
                    }
                }
                if delete_spilled_after_read {
                    let _ = async_fs::remove_file(&path).await;
                }
            }

            if !batch.is_empty() && !worker_cancel.is_cancelled() {
                total_downloaded = total_downloaded.saturating_add(
                    download_speculative_batch(
                        &mut peers,
                        &store,
                        &mut batch,
                        &worker_cancel,
                        &worker_verified,
                    )
                    .await?,
                );
            }

            // 3. Process bounded live hints from healing until cancelled or channel closed.
            loop {
                let maybe_more = tokio::select! {
                    _ = worker_cancel.cancelled() => break,
                    msg = rx.recv() => msg,
                };
                let Some(more) = maybe_more else {
                    break;
                };
                for hash in more {
                    if worker_cancel.is_cancelled() {
                        return Ok(total_downloaded);
                    }
                    if push_hash(hash, &mut seen, &mut batch)? {
                        total_downloaded = total_downloaded.saturating_add(
                            download_speculative_batch(
                                &mut peers,
                                &store,
                                &mut batch,
                                &worker_cancel,
                                &worker_verified,
                            )
                            .await?,
                        );
                    }
                }
                while let Ok(more2) = rx.try_recv() {
                    for hash in more2 {
                        if worker_cancel.is_cancelled() {
                            return Ok(total_downloaded);
                        }
                        if push_hash(hash, &mut seen, &mut batch)? {
                            total_downloaded = total_downloaded.saturating_add(
                                download_speculative_batch(
                                    &mut peers,
                                    &store,
                                    &mut batch,
                                    &worker_cancel,
                                    &worker_verified,
                                )
                                .await?,
                            );
                        }
                    }
                }
                if !batch.is_empty() && !worker_cancel.is_cancelled() {
                    total_downloaded = total_downloaded.saturating_add(
                        download_speculative_batch(
                            &mut peers,
                            &store,
                            &mut batch,
                            &worker_cancel,
                            &worker_verified,
                        )
                        .await?,
                    );
                }
            }

            Ok(total_downloaded)
        });

        Self {
            tx: Some(tx),
            cancel,
            verified_codes,
            handle: Some(handle),
        }
    }

    /// Return the shared set of code hashes freshly verified (`keccak256` + `JUMPDEST`) and
    /// written to `store` by this background downloader (flushed to disk by
    /// `prepare_pivot_body_and_flush` before pivot activation).
    pub fn verified_codes(&self) -> Arc<VerifiedCodeSet> {
        Arc::clone(&self.verified_codes)
    }

    /// Best-effort non-blocking hint push (never blocks callers or grows unboundedly).
    pub fn try_push(&self, hashes: Vec<H256>) {
        if !hashes.is_empty()
            && !self.cancel.is_cancelled()
            && let Some(tx) = &self.tx
        {
            let _ = tx.try_send(hashes);
        }
    }

    /// Cancel any in-flight speculative bytecode fetches (including obsolete/abandoned-fork
    /// hashes) and wait cleanly for the worker to exit so no store writes outlive it.
    pub async fn cancel_and_drain(mut self) -> Result<u64, SyncError> {
        self.cancel.cancel();
        let _ = self.tx.take();
        match self.handle.take() {
            Some(handle) => handle.await?,
            None => Ok(0),
        }
    }

    /// Cancel and abort immediately on unrecoverable sync failure.
    pub fn abort(mut self) {
        self.cancel.cancel();
        let _ = self.tx.take();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}
