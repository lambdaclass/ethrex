use crate::peer_handler::{DumpError, PeerHandler};
use crate::snap::telemetry::SNAP_TELEMETRY;
use crate::snap::{
    async_fs,
    constants::{BYTECODE_CHUNK_SIZE, CODE_HASH_WRITE_BUFFER_SIZE},
    request_bytecodes,
};
use crate::sync::SyncError;
use crate::utils::{dump_to_file, get_code_hashes_snapshot_file};
use ethrex_common::{H256, types::Code};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::Store;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;
use tokio::task::JoinSet;
use tracing::error;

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
            self.flush_buffer(buffer);
        }
        Ok(())
    }

    /// Drain known hashes. Healing can register more code after this pass.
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
                if self.seen.insert(hash) {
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

    /// Flushes the given buffer to a file
    fn flush_buffer(&mut self, buffer: HashSet<H256>) {
        let file_name = get_code_hashes_snapshot_file(&self.snapshots_dir, self.file_index);
        let encoded = buffer.into_iter().collect::<Vec<_>>().encode_to_vec();
        self.disk_tasks.spawn_blocking(move || {
            let write_start = Instant::now();
            let res = dump_to_file(&file_name, encoded);
            SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
            res
        });
        self.file_index += 1;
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
