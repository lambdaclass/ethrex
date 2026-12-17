use crate::peer_handler::{DumpError, PeerHandler};
use crate::snap::telemetry::SNAP_TELEMETRY;
use crate::snap::{
    async_fs,
    constants::{BYTECODE_CHUNK_SIZE, CODE_HASH_WRITE_BUFFER_SIZE},
    request_bytecodes, request_bytecodes_speculative_streaming, request_bytecodes_streaming,
};
use crate::sync::SyncError;
use crate::sync::flat_staging::VerifiedCodeSet;
use crate::utils::{dump_to_file, get_code_hashes_snapshot_file};
use ethrex_common::{H256, types::Code};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::Store;
use rustc_hash::FxHashSet;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::error;

/// Bounded channel capacity for speculative background bytecode hints.
const BG_CODE_CHANNEL_CAPACITY: usize = 64;

/// Maximum consecutive empty/failed retries per chunk in speculative background mode.
/// Prevents obsolete/abandoned-fork bytecode hashes from stalling sync.
const SPECULATIVE_BYTECODE_MAX_RETRIES: u8 = 3;

/// Cap the in-memory dedup set inside the background producer so memory remains strictly bounded.
const BG_SEEN_CAP: usize = 512_000;

/// Number of candidate hashes checked per off-runtime `spawn_blocking` `store.has_account_code`
/// batch before slicing into 100-hash wire chunks.
const BG_FILTER_BATCH_SIZE: usize = 1_024;

/// Wire request chunk size for continuous speculative `GetByteCodes` requests.
const BG_WIRE_CHUNK_SIZE: usize = 100;

/// Bounded channel between the streaming producer and network workers (`32 × 100 = 3,200` hashes).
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
    cancel: &CancellationToken,
) -> Result<bool, SyncError> {
    if candidates.is_empty() || cancel.is_cancelled() {
        candidates.clear();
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

    for chunk in missing.chunks(BG_WIRE_CHUNK_SIZE) {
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
            if worker_cancel.is_cancelled() {
                return Ok(0);
            }

            let (chunk_tx, chunk_rx) = mpsc::channel::<Vec<H256>>(BG_STREAM_CHUNK_CHANNEL_CAP);
            let producer_store = store.clone();
            let producer_cancel = worker_cancel.clone();
            let producer_verified = Arc::clone(&worker_verified);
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
    /// Keeps `self.handle` in place across the `.await` so external cancellation still triggers
    /// `Drop::drop` and aborts the background task immediately.
    pub async fn cancel_and_drain(mut self) -> Result<u64, SyncError> {
        self.cancel.cancel();
        let _ = self.tx.take();
        if let Some(handle) = self.handle.as_mut() {
            let res = handle.await;
            self.handle = None;
            res?
        } else {
            Ok(0)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_table::PeerTableServer;
    use ethrex_storage::EngineType;

    #[tokio::test]
    async fn streaming_background_code_downloader_respects_gate_dedup_and_clean_cancel() {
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

        // 1. Gated downloader stays dormant until gate fires and exits cleanly on cancel.
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
        let gated = BackgroundCodeDownloader::spawn_gated(
            peers.clone(),
            store.clone(),
            vec![existing_hash, H256::from_low_u64_be(99)],
            Vec::new(),
            true,
            Some(gate_rx),
        );
        assert_eq!(
            gated.cancel_and_drain().await.expect("cancel while gated"),
            0
        );
        drop(gate_tx);

        // 2. Ungated downloader with already-stored hashes filters them out off-runtime without
        //    requiring any peers and exits cleanly on `cancel_and_drain()`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let spill_path = tmp.path().join("spill_0");
        let spill_bytes = vec![existing_hash, existing_hash].encode_to_vec();
        std::fs::write(&spill_path, spill_bytes).expect("write spill");

        let bg = BackgroundCodeDownloader::spawn_gated(
            peers,
            store,
            vec![existing_hash, existing_hash],
            vec![spill_path.clone()],
            true,
            None,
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
}
