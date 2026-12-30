use crate::peer_handler::{DumpError, PeerHandler};
use crate::snap::telemetry::SNAP_TELEMETRY;
use crate::snap::{
    async_fs,
    constants::{BYTECODE_CHUNK_SIZE, BYTECODES_PER_REQUEST, CODE_HASH_WRITE_BUFFER_SIZE},
    request_bytecodes_speculative_streaming, request_bytecodes_streaming,
};
use crate::sync::SyncError;
use crate::sync::flat_staging::VerifiedCodeSet;
use crate::utils::{dump_to_file, get_code_hashes_snapshot_file};
use ethrex_common::H256;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::Store;
use rustc_hash::FxHashSet;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

/// Bounded channel capacity for speculative background bytecode hints.
const BG_CODE_CHANNEL_CAPACITY: usize = 64;

/// Maximum consecutive empty/failed retries per chunk in speculative background mode.
/// Prevents obsolete/abandoned-fork bytecode hashes from stalling sync.
const SPECULATIVE_BYTECODE_MAX_RETRIES: u8 = 3;

/// Batches of pending code hashes buffered between the spill-file reader and the bytecode
/// downloader, so reading the spill files never runs far ahead of the network.
const PENDING_CODE_CHANNEL_CAPACITY: usize = 4;

/// Cap the in-memory dedup set inside the background producer so memory remains strictly bounded.
const BG_SEEN_CAP: usize = 512_000;

/// Number of candidate hashes checked per off-runtime `spawn_blocking` `store.has_account_code`
/// batch before slicing into 100-hash wire chunks.
const BG_FILTER_BATCH_SIZE: usize = 1_024;

/// Bounded channel between the streaming producer and network workers (32 requests).
const BG_STREAM_CHUNK_CHANNEL_CAP: usize = 32;

/// Minimum eligible snap peer slots reserved for primary sync traffic (`BulkStorage` / `AccountRange`)
/// so continuous background bytecode downloads never starve storage or account ranges.
const BG_BYTECODE_STORAGE_RESERVE: usize = 24;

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

    /// Download every collected code hash, skipping any bytecode already persisted in
    /// `store`.
    ///
    /// Every hash collected here is required, so the download runs until each is stored. It
    /// is the bounded streaming downloader that does it: a code hash no peer serves fails the
    /// call once the download stops making progress, instead of being re-requested forever.
    ///
    /// This takes the collector: the hashes leave its buffer and dedup set as they are
    /// handed to the downloader, before they are stored, so a collector that saw the
    /// download fail could not retry it without skipping them. The spill files stay on
    /// failure, and a later sync collects again.
    pub async fn download_pending(
        self,
        peers: &mut PeerHandler,
        store: &Store,
    ) -> Result<(), SyncError> {
        self.download_pending_via(|first_batch, rx| {
            download_required_codes_stream(peers, store, first_batch, rx, true)
        })
        .await
    }

    /// [`Self::download_pending`] with the downloader injected. It is handed the hashes not
    /// seen before, in batches, and is expected to skip those already in the store.
    async fn download_pending_via<F, Fut>(mut self, download: F) -> Result<(), SyncError>
    where
        F: FnOnce(Vec<H256>, mpsc::Receiver<Vec<H256>>) -> Fut,
        Fut: std::future::Future<Output = Result<u64, SyncError>>,
    {
        while !self.disk_tasks.is_empty() {
            self.check_previous_task().await?;
        }
        let files = async_fs::read_dir_paths(&self.snapshots_dir).await?;
        // The last partial buffer is already in memory. It goes first, then the spill files
        // one at a time, so at most one file is decoded in memory at once.
        let buffered: Vec<H256> = std::mem::take(&mut self.buffer).into_iter().collect();
        let (tx, rx) = mpsc::channel::<Vec<H256>>(PENDING_CODE_CHANNEL_CAPACITY);
        let seen = &mut self.seen;
        let paths = &files;
        let feed = async move {
            let mut pending = buffered;
            let mut paths = paths.iter();
            loop {
                let unseen: Vec<H256> = pending
                    .into_iter()
                    .filter(|hash| seen.insert(*hash))
                    .collect();
                for batch in unseen.chunks(BYTECODE_CHUNK_SIZE) {
                    // A closed receiver means the download already ended; its result says why.
                    if tx.send(batch.to_vec()).await.is_err() {
                        return Ok::<(), SyncError>(());
                    }
                }
                let Some(path) = paths.next() else {
                    return Ok::<(), SyncError>(());
                };
                let contents = async_fs::read_file(path).await?;
                pending = RLPDecode::decode(&contents)
                    .map_err(|_| SyncError::CodeHashesSnapshotDecodeError(path.clone()))?;
            }
        };
        tokio::try_join!(feed, download(Vec::new(), rx))?;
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
        stats: Arc<SpeculativeCodeStats>,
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
        Ok(BackgroundCodeDownloader::spawn(
            peers,
            store,
            initial_buf,
            spill_files,
            delete_spilled_after_read,
            stats,
        ))
    }

    /// Flushes the given buffer to a file
    async fn flush_buffer(&mut self, buffer: HashSet<H256>) {
        let file_name = get_code_hashes_snapshot_file(&self.snapshots_dir, self.file_index);
        let encoded = buffer.into_iter().collect::<Vec<_>>().encode_to_vec();
        let write_guard = crate::sync::snap_cycle_read(
            self.snapshots_dir.parent().unwrap_or(&self.snapshots_dir),
        )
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

/// Abort-on-drop guard ensuring an externally aborted `BackgroundCodeDownloader` also aborts
/// its inner producer task immediately.
struct AbortProducerOnDrop {
    handle: Option<JoinHandle<Result<(), SyncError>>>,
}

impl AbortProducerOnDrop {
    fn new(handle: JoinHandle<Result<(), SyncError>>) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    async fn join(&mut self) -> Option<Result<Result<(), SyncError>, tokio::task::JoinError>> {
        let handle = self.handle.as_mut()?;
        let res = handle.await;
        self.handle = None;
        Some(res)
    }
}

impl Drop for AbortProducerOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

async fn flush_bg_candidate_batch(
    store: &Store,
    candidates: &mut Vec<H256>,
    chunk_tx: &mpsc::Sender<Vec<H256>>,
    stats: &SpeculativeCodeStats,
    cancel: &CancellationToken,
) -> Result<bool, SyncError> {
    if candidates.is_empty() || cancel.is_cancelled() {
        candidates.clear();
        return Ok(false);
    }
    if !stats
        .wait_for_budget(PRE_ANCHOR_CODE_BUDGET_BYTES, cancel)
        .await
    {
        return Ok(false);
    }
    let to_check = std::mem::take(candidates);
    let store_bg = store.clone();
    let missing = tokio::task::spawn_blocking(
        move || -> Result<Vec<H256>, ethrex_storage::error::StoreError> {
            let mut missing = Vec::with_capacity(to_check.len());
            for hash in to_check {
                if !store_bg.has_account_code(hash)? {
                    missing.push(hash);
                }
            }
            Ok(missing)
        },
    )
    .await?
    .map_err(SyncError::Store)?;

    for chunk in missing.chunks(BYTECODES_PER_REQUEST) {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        let sent = tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            res = chunk_tx.send(chunk.to_vec()) => res.is_ok(),
        };
        if !sent {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Bytes of bytecode one sync cycle stores before the header chain has reached the consensus anchor.
/// All of Mainnet's bytecode is 18 GB, so this only stops a sync that goes wrong: stored bytecodes
/// are never deleted.
const PRE_ANCHOR_CODE_BUDGET_BYTES: u64 = 32 << 30;

/// What the background bytecode download of one sync cycle costs, in bytes of bytecode.
///
/// Stored bytecodes are never deleted, so those a failed cycle persisted stay behind unless a later
/// one needs them.
#[derive(Debug, Default)]
pub struct SpeculativeCodeStats {
    persisted: AtomicU64,
    /// [`Self::persisted`] when the header chain reached the consensus anchor, plus one.
    persisted_at_anchor: AtomicU64,
    buffered: AtomicU64,
    peak_buffered: AtomicU64,
    held: AtomicBool,
}

impl SpeculativeCodeStats {
    /// The header chain reached the consensus anchor. Only the first call counts.
    pub(crate) fn mark_anchored(&self) {
        let persisted = self.persisted_bytes().saturating_add(1);
        let _ = self.persisted_at_anchor.compare_exchange(
            0,
            persisted,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// Verified bytecodes wait in memory to be written.
    pub(crate) fn record_buffered(&self, bytes: u64) {
        let buffered = self
            .buffered
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        self.peak_buffered.fetch_max(buffered, Ordering::Relaxed);
    }

    /// Buffered bytecodes were written.
    pub(crate) fn record_persisted(&self, bytes: u64) {
        self.buffered.fetch_sub(bytes, Ordering::Relaxed);
        self.persisted.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Whether to leave the other bytecodes to the end of the sync. The last shards of the state are
    /// built then, which takes a minute, and there is nothing else to download.
    pub(crate) fn hold(&self, held: bool) {
        self.held.store(held, Ordering::Relaxed);
    }

    /// Waits while the download is held, or while more than `budget` bytes were written before the
    /// anchor was reached. Returns `false` if cancelled.
    async fn wait_for_budget(&self, budget: u64, cancel: &CancellationToken) -> bool {
        while self.held.load(Ordering::Relaxed)
            || (self.persisted_at_anchor.load(Ordering::Relaxed) == 0
                && self.persisted_bytes() >= budget)
        {
            tokio::select! {
                () = cancel.cancelled() => return false,
                () = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            }
        }
        true
    }

    pub fn persisted_bytes(&self) -> u64 {
        self.persisted.load(Ordering::Relaxed)
    }

    pub fn persisted_before_anchor_bytes(&self) -> u64 {
        self.persisted_at_anchor
            .load(Ordering::Relaxed)
            .checked_sub(1)
            .unwrap_or_else(|| self.persisted_bytes())
    }

    pub fn peak_buffered_bytes(&self) -> u64 {
        self.peak_buffered.load(Ordering::Relaxed)
    }
}

/// Bounded, cancellable, speculative background bytecode downloader that runs concurrently
/// across pivot refreshes, storage range downloads, and healing without ever stalling
/// pivot rotation or blocking final activation on obsolete/abandoned-fork code hashes.
pub struct BackgroundCodeDownloader {
    tx: Option<mpsc::Sender<Vec<H256>>>,
    cancel: CancellationToken,
    verified_codes: Arc<VerifiedCodeSet>,
    stats: Arc<SpeculativeCodeStats>,
    handle: Option<JoinHandle<Result<u64, SyncError>>>,
    /// See [`Self::accompany`].
    companion: Option<JoinHandle<Result<(), SyncError>>>,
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
    fn spawn(
        mut peers: PeerHandler,
        store: Store,
        initial_buf: Vec<H256>,
        spill_files: Vec<PathBuf>,
        delete_spilled_after_read: bool,
        stats: Arc<SpeculativeCodeStats>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<Vec<H256>>(BG_CODE_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let verified_codes = Arc::new(VerifiedCodeSet::new());
        let worker_verified = Arc::clone(&verified_codes);
        let worker_stats = Arc::clone(&stats);

        let handle = tokio::spawn(async move {
            if worker_cancel.is_cancelled() {
                return Ok(0);
            }

            let (chunk_tx, chunk_rx) = mpsc::channel::<Vec<H256>>(BG_STREAM_CHUNK_CHANNEL_CAP);
            let producer_store = store.clone();
            let producer_cancel = worker_cancel.clone();
            let producer_verified = Arc::clone(&worker_verified);
            let producer_stats = Arc::clone(&worker_stats);
            let mut producer_guard = AbortProducerOnDrop::new(tokio::spawn(async move {
                let mut seen: FxHashSet<H256> = FxHashSet::default();
                let mut candidates: Vec<H256> = Vec::with_capacity(BG_FILTER_BATCH_SIZE);

                let push_candidate =
                    |hash: H256, seen: &mut FxHashSet<H256>, candidates: &mut Vec<H256>| -> bool {
                        if producer_verified.contains(&hash) {
                            return false;
                        }
                        if seen.len() >= BG_SEEN_CAP {
                            seen.clear();
                        }
                        if seen.insert(hash) {
                            candidates.push(hash);
                            return candidates.len() >= BG_FILTER_BATCH_SIZE;
                        }
                        false
                    };

                // 1. Stream initial in-memory buffer.
                for hash in initial_buf {
                    if producer_cancel.is_cancelled() {
                        return Ok(());
                    }
                    if push_candidate(hash, &mut seen, &mut candidates)
                        && !flush_bg_candidate_batch(
                            &producer_store,
                            &mut candidates,
                            &chunk_tx,
                            &producer_stats,
                            &producer_cancel,
                        )
                        .await?
                    {
                        return Ok(());
                    }
                }

                // 2. Stream spill files incrementally one by one (bounded memory).
                for path in spill_files {
                    if producer_cancel.is_cancelled() {
                        return Ok(());
                    }
                    let Ok(contents) = async_fs::read_file(&path).await else {
                        continue;
                    };
                    let Ok(hashes) = Vec::<H256>::decode(&contents) else {
                        continue;
                    };
                    for hash in hashes {
                        if producer_cancel.is_cancelled() {
                            return Ok(());
                        }
                        if push_candidate(hash, &mut seen, &mut candidates)
                            && !flush_bg_candidate_batch(
                                &producer_store,
                                &mut candidates,
                                &chunk_tx,
                                &producer_stats,
                                &producer_cancel,
                            )
                            .await?
                        {
                            return Ok(());
                        }
                    }
                    if delete_spilled_after_read {
                        let _ = async_fs::remove_file(&path).await;
                    }
                }

                if !candidates.is_empty()
                    && !flush_bg_candidate_batch(
                        &producer_store,
                        &mut candidates,
                        &chunk_tx,
                        &producer_stats,
                        &producer_cancel,
                    )
                    .await?
                {
                    return Ok(());
                }

                // 3. Process bounded live hints from healing until cancelled or channel closed.
                loop {
                    let maybe_more = tokio::select! {
                        biased;
                        _ = producer_cancel.cancelled() => break,
                        msg = rx.recv() => msg,
                    };
                    let Some(more) = maybe_more else {
                        break;
                    };
                    for hash in more {
                        if producer_cancel.is_cancelled() {
                            return Ok(());
                        }
                        if push_candidate(hash, &mut seen, &mut candidates)
                            && !flush_bg_candidate_batch(
                                &producer_store,
                                &mut candidates,
                                &chunk_tx,
                                &producer_stats,
                                &producer_cancel,
                            )
                            .await?
                        {
                            return Ok(());
                        }
                    }
                    while let Ok(more2) = rx.try_recv() {
                        for hash in more2 {
                            if producer_cancel.is_cancelled() {
                                return Ok(());
                            }
                            if push_candidate(hash, &mut seen, &mut candidates)
                                && !flush_bg_candidate_batch(
                                    &producer_store,
                                    &mut candidates,
                                    &chunk_tx,
                                    &producer_stats,
                                    &producer_cancel,
                                )
                                .await?
                            {
                                return Ok(());
                            }
                        }
                    }
                    if !candidates.is_empty()
                        && !flush_bg_candidate_batch(
                            &producer_store,
                            &mut candidates,
                            &chunk_tx,
                            &producer_stats,
                            &producer_cancel,
                        )
                        .await?
                    {
                        return Ok(());
                    }
                }
                Ok(())
            }));

            let stream_res = request_bytecodes_speculative_streaming(
                &mut peers,
                &store,
                chunk_rx,
                SPECULATIVE_BYTECODE_MAX_RETRIES,
                BG_BYTECODE_STORAGE_RESERVE,
                &worker_cancel,
                &worker_verified,
                &worker_stats,
            )
            .await;

            // Cancel & join producer while retaining `producer_guard` ownership across the `.await`
            // so external cancellation still aborts the producer task immediately.
            worker_cancel.cancel();
            let producer_res = match producer_guard.join().await {
                Some(Ok(res)) => res,
                Some(Err(join_err)) => Err(SyncError::from(join_err)),
                None => Ok(()),
            };

            let total_downloaded = stream_res?;
            producer_res?;
            Ok(total_downloaded)
        });

        Self {
            tx: Some(tx),
            cancel,
            verified_codes,
            stats,
            handle: Some(handle),
            companion: None,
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
    /// Keeps `self.handle` in place across the `.await` so external cancellation still triggers
    /// `Drop::drop` and aborts the background task immediately.
    pub async fn cancel_and_drain(mut self) -> Result<u64, SyncError> {
        self.cancel.cancel();
        let _ = self.tx.take();
        let codes = if let Some(handle) = self.handle.as_mut() {
            let res = handle.await;
            self.handle = None;
            res.map_err(SyncError::from).flatten()
        } else {
            Ok(0)
        };
        match (codes, self.join_companion().await) {
            (Ok(count), Ok(())) => Ok(count),
            (Err(err), Ok(())) | (Ok(_), Err(err)) => Err(err),
            (Err(codes), Err(companion)) => {
                error!(%codes, %companion, "The bytecode download and the work beside it failed");
                Err(SyncError::more_severe(codes, companion))
            }
        }
    }

    /// Ties `task` to the sync cycle: whichever way the cycle ends, it waits for the task and
    /// reports its failure, see [`Self::cancel_and_drain`] and [`Self::fail_with`].
    pub(crate) fn accompany(&mut self, task: JoinHandle<Result<(), SyncError>>) {
        debug_assert!(self.companion.is_none());
        self.companion = Some(task);
    }

    /// Waits for the task given to [`Self::accompany`], if it was not waited for yet.
    pub(crate) async fn join_companion(&mut self) -> Result<(), SyncError> {
        match self.companion.take() {
            Some(task) => task.await?,
            None => Ok(()),
        }
    }

    /// Stops the download of a sync cycle that fails with `error`, and returns the error to report.
    ///
    /// Bytecodes are persisted from before the header chain is anchored, so a full or broken disk
    /// may show here first while the cycle fails with an error of its peers or its target. The local
    /// failure is the one to report then, since no other peer or target can fix it.
    pub async fn fail_with(self, error: SyncError) -> SyncError {
        let stats = Arc::clone(&self.stats);
        let result = self.cancel_and_drain().await;
        info!(
            abandoned_bytes = stats.persisted_bytes(),
            persisted_before_anchor_bytes = stats.persisted_before_anchor_bytes(),
            peak_buffered_bytes = stats.peak_buffered_bytes(),
            "Stopped the background bytecode download of a failed sync cycle"
        );
        let Err(persist_error) = result else {
            return error;
        };
        error!(%persist_error, cycle_error = %error, "Background bytecode download failed");
        SyncError::more_severe(error, persist_error)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn bytecodes_wait_for_the_anchor_once_the_budget_is_used_up() {
        let stats = Arc::new(SpeculativeCodeStats::default());
        let cancel = CancellationToken::new();
        assert!(stats.wait_for_budget(10, &cancel).await);
        stats.record_buffered(10);
        stats.record_persisted(10);
        let waiting = |stats: &Arc<SpeculativeCodeStats>, cancel: &CancellationToken| {
            let (stats, cancel) = (stats.clone(), cancel.clone());
            tokio::spawn(async move { stats.wait_for_budget(10, &cancel).await })
        };
        let cancelled = waiting(&stats, &cancel);
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        assert!(!cancelled.is_finished());
        cancel.cancel();
        assert!(!cancelled.await.unwrap());

        let anchored = waiting(&stats, &CancellationToken::new());
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        assert!(!anchored.is_finished());
        stats.mark_anchored();
        assert!(anchored.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn held_bytecodes_wait_until_they_are_released_or_cancelled() {
        let stats = Arc::new(SpeculativeCodeStats::default());
        stats.mark_anchored();
        stats.hold(true);
        for cancelled in [false, true] {
            let cancel = CancellationToken::new();
            let (waiting_stats, waiting_cancel) = (stats.clone(), cancel.clone());
            let waiting =
                tokio::spawn(
                    async move { waiting_stats.wait_for_budget(10, &waiting_cancel).await },
                );
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            assert!(!waiting.is_finished());
            if cancelled {
                cancel.cancel();
            } else {
                stats.hold(false);
            }
            assert_eq!(waiting.await.unwrap(), !cancelled);
            stats.hold(true);
        }
    }

    use crate::peer_table::PeerTableServer;
    use crate::snap::client::request_bytecodes_streaming_with_limits;
    use bytes::Bytes;
    use ethrex_common::types::Code;
    use ethrex_storage::EngineType;
    use std::time::Duration;

    #[tokio::test]
    async fn streaming_background_code_downloader_dedups_and_clean_cancel() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let existing_code = Code::from_bytecode(
            bytes::Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]),
            &ethrex_crypto::NativeCrypto,
        );
        let existing_hash = existing_code.hash;
        store
            .write_account_code_batch(vec![(existing_hash, existing_code)])
            .await
            .expect("seed existing code");

        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = crate::types::Node::new(
            std::net::Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        );
        let table = PeerTableServer::spawn(node.node_id(), 16, store.clone());
        let blockchain = Arc::new(ethrex_blockchain::Blockchain::default_with_store(
            store.clone(),
        ));
        let ctx = crate::network::P2PContext::new(
            node.clone(),
            crate::types::NetworkConfig::from_node(&node),
            tokio_util::task::TaskTracker::new(),
            signer,
            table.clone(),
            store.clone(),
            blockchain,
            "ethrex/bg-code-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = crate::rlpx::initiator::RLPxInitiator::spawn(ctx);
        let peers = PeerHandler::new(table, initiator);

        // Downloader with already-stored hashes filters them out off-runtime without
        // requiring any peers and exits cleanly on `cancel_and_drain()`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let spill_path = tmp.path().join("spill_0");
        let spill_bytes = vec![existing_hash, existing_hash].encode_to_vec();
        std::fs::write(&spill_path, spill_bytes).expect("write spill");

        let bg = BackgroundCodeDownloader::spawn(
            peers,
            store,
            vec![existing_hash, existing_hash],
            vec![spill_path.clone()],
            true,
            Default::default(),
        );
        bg.try_push(vec![existing_hash]);
        // Poll deterministically until the producer removes the processed spill file.
        for _ in 0..200 {
            if !spill_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !spill_path.exists(),
            "spill file must be removed when delete_spilled_after_read == true"
        );
        assert_eq!(bg.cancel_and_drain().await.expect("clean drain"), 0);
    }

    /// A peer handler whose peer table never gains a peer.
    pub(crate) fn peerless_handler(store: &Store) -> PeerHandler {
        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = crate::types::Node::new(
            std::net::Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        );
        let peer_table = crate::peer_table::PeerTableServer::spawn(
            node.node_id(),
            crate::peer_table::TARGET_PEERS,
            store.clone(),
        );
        let blockchain = Arc::new(ethrex_blockchain::Blockchain::default_with_store(
            store.clone(),
        ));
        let ctx = crate::network::P2PContext::new(
            node.clone(),
            crate::types::NetworkConfig::from_node(&node),
            tokio_util::task::TaskTracker::new(),
            signer,
            peer_table.clone(),
            store.clone(),
            blockchain,
            "ethrex/pending-code-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = crate::rlpx::initiator::RLPxInitiator::spawn(ctx);
        PeerHandler::new(peer_table, initiator)
    }

    async fn stored_code(store: &Store) -> H256 {
        let code = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]);
        let code_hash = ethrex_common::utils::keccak(&code);
        store
            .write_account_code_batch(vec![(
                code_hash,
                Code::from_bytecode_unchecked(code, code_hash),
            )])
            .await
            .expect("seed code");
        code_hash
    }

    /// A required code hash that no peer can serve SHALL end the download with a
    /// recoverable error once it stops making progress, instead of being re-requested
    /// forever. The spill files stay, since their hashes were not all stored.
    fn finished_download(result: Result<u64, SyncError>) -> BackgroundCodeDownloader {
        BackgroundCodeDownloader {
            tx: None,
            cancel: CancellationToken::new(),
            verified_codes: Arc::new(VerifiedCodeSet::new()),
            stats: Default::default(),
            handle: Some(tokio::spawn(async { result })),
            companion: None,
        }
    }

    #[tokio::test]
    async fn full_disk_is_reported_instead_of_the_peer_error_it_coincides_with() {
        let full_disk = || {
            SyncError::Store(ethrex_storage::error::StoreError::Custom(
                "No space left on device".into(),
            ))
        };
        for remote in [SyncError::NoBlockHeaders, SyncError::TargetSuperseded] {
            let reported = finished_download(Err(full_disk())).fail_with(remote).await;
            assert!(matches!(reported, SyncError::Store(_)), "{reported}");
        }
        let reported = finished_download(Err(full_disk()))
            .fail_with(SyncError::NoLatestCanonical)
            .await;
        // It ends the sync, and a database error must not turn that into a retry.
        assert!(
            matches!(reported, SyncError::NoLatestCanonical),
            "{reported}"
        );
        let reported = finished_download(Ok(3))
            .fail_with(SyncError::NoBlockHeaders)
            .await;
        assert!(matches!(reported, SyncError::NoBlockHeaders), "{reported}");
    }

    #[tokio::test]
    async fn a_failed_companion_is_reported_however_the_cycle_ends() {
        let with_companion = |codes, companion: Result<(), SyncError>| {
            let mut download = finished_download(codes);
            download.accompany(tokio::spawn(async {
                tokio::task::yield_now().await;
                companion
            }));
            download
        };
        let poisoned = || Err(SyncError::FlatStatePoisoned);
        let ended = with_companion(Ok(3), poisoned()).cancel_and_drain().await;
        assert!(matches!(ended, Err(SyncError::FlatStatePoisoned)));
        for codes in [Ok(3), Err(SyncError::NoBlockHeaders)] {
            let reported = with_companion(codes, poisoned())
                .fail_with(SyncError::TargetSuperseded)
                .await;
            assert!(
                matches!(reported, SyncError::FlatStatePoisoned),
                "{reported}"
            );
        }
        let mut download = with_companion(Ok(3), poisoned());
        assert!(download.join_companion().await.is_err());
        assert_eq!(download.cancel_and_drain().await.unwrap(), 3);
        let ended = with_companion(Ok(3), Ok(())).cancel_and_drain().await;
        assert_eq!(ended.unwrap(), 3);
    }

    #[test]
    fn speculative_code_stats_split_at_the_anchor_and_keep_the_peak() {
        let stats = SpeculativeCodeStats::default();
        stats.record_buffered(70);
        stats.record_buffered(30);
        stats.record_persisted(70);
        assert_eq!(stats.persisted_before_anchor_bytes(), 70);
        stats.mark_anchored();
        stats.record_persisted(30);
        stats.mark_anchored();
        assert_eq!(stats.persisted_before_anchor_bytes(), 70);
        assert_eq!(stats.persisted_bytes(), 100);
        assert_eq!(stats.peak_buffered_bytes(), 100);
    }

    #[tokio::test]
    async fn unavailable_code_ends_the_download_instead_of_retrying_forever() {
        let store = Store::new("", EngineType::InMemory).expect("store");
        let present = stored_code(&store).await;
        let missing = H256::repeat_byte(0x42);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut collector = CodeHashCollector::new(dir.path().to_path_buf());
        collector.add(present);
        collector.add(missing);
        let spilled = std::mem::take(&mut collector.buffer);
        collector.flush_buffer(spilled).await;
        collector.add(missing);
        let mut peers = peerless_handler(&store);

        let err = tokio::time::timeout(
            Duration::from_secs(30),
            collector.download_pending_via(|first_batch, rx| {
                request_bytecodes_streaming_with_limits(
                    &mut peers,
                    &store,
                    first_batch,
                    rx,
                    true,
                    4,
                    Duration::from_millis(50),
                )
            }),
        )
        .await
        .expect("the download must give up instead of retrying forever")
        .expect_err("a code hash no peer serves cannot complete the download");
        assert!(err.is_recoverable(), "{err:?}");
        assert!(
            !async_fs::read_dir_paths(dir.path())
                .await
                .expect("read dir")
                .is_empty(),
            "spill files are kept when the download fails"
        );
    }

    /// Hashes whose code is already stored need no peer: the download completes and
    /// removes the spill files.
    #[tokio::test]
    async fn stored_codes_complete_without_peers() {
        let store = Store::new("", EngineType::InMemory).expect("store");
        let present = stored_code(&store).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut collector = CodeHashCollector::new(dir.path().to_path_buf());
        collector.add(present);
        let spilled = std::mem::take(&mut collector.buffer);
        collector.flush_buffer(spilled).await;
        collector.add(present);
        let mut peers = peerless_handler(&store);

        tokio::time::timeout(
            Duration::from_secs(30),
            collector.download_pending(&mut peers, &store),
        )
        .await
        .expect("stored codes need no peer")
        .expect("download completes");
        assert!(
            async_fs::read_dir_paths(dir.path())
                .await
                .expect("read dir")
                .is_empty(),
            "spill files are removed once every hash is stored"
        );
    }

    /// A hash both in the buffer and in a spill file is handed to the downloader once.
    #[tokio::test]
    async fn a_hash_buffered_and_spilled_is_requested_once() {
        let hash = H256::repeat_byte(0x42);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut collector = CodeHashCollector::new(dir.path().to_path_buf());
        collector.add(hash);
        let spilled = std::mem::take(&mut collector.buffer);
        collector.flush_buffer(spilled).await;
        collector.add(hash);

        let handed = std::sync::Mutex::new(Vec::new());
        collector
            .download_pending_via(|first_batch, mut rx| {
                let handed = &handed;
                async move {
                    handed.lock().expect("handed").extend(first_batch);
                    while let Some(batch) = rx.recv().await {
                        handed.lock().expect("handed").extend(batch);
                    }
                    Ok(0)
                }
            })
            .await
            .expect("download completes");
        assert_eq!(handed.into_inner().expect("handed"), vec![hash]);
    }
}
