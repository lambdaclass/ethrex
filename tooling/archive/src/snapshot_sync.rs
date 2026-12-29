//! Streaming Snapshot Sync engine: fork-aware manifest resolution, parallel HTTP Range streaming
//! with incremental SHA-256 verification, zero-double-copy Zstd/tar extraction, durable resume
//! journaling, and read-only RocksDB bootstrap sidecar export.
//!
//! [`SnapshotRestore`] is the whole restore: it refuses a destination that holds anything it did
//! not put there itself, makes every file durable before the journal counts on it, and lets only
//! a checked and anchored database look finished.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use ethrex_common::{
    H256,
    constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH},
    types::{
        BlockBody, BlockHeader, BlockNumber, ChainConfig, Receipt, compute_receipts_root,
        validate_historical_block_body,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    ArchiveBackend, DatadirLock, ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME,
    SNAPSHOT_SYNC_DIR, STORE_METADATA_FILENAME, Store,
    api::tables::{
        ACCOUNT_CODE_METADATA, ACCOUNT_CODES, BLOCK_NUMBERS, BODIES, BODIES_V2,
        CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS, MISC_VALUES, PACKED_CHUNK_BLOCKS, RECEIPTS_V3,
        RECEIPTS_V4,
    },
    error::StoreError,
    history_router::{CHAIN_HISTORY_DIR, objects_dir},
    is_ethrexdb_presence_filename,
    packed_history::decode_block_receipts,
    utils::ChainDataIndex,
};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use rocksdb::{ColumnFamilyDescriptor, DB, Options, ReadOptions, WriteBatch, WriteOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{
    era_parallel::write_durably,
    history_sync::{
        ResolvedHistoryPlan, verify_canonical_header_chain, verify_index_and_publish_history,
    },
    rollback,
    segments::{SEGMENTS_MANIFEST_VERSION, SegmentDescriptor, SegmentsManifest},
    store::{ArchiveMode, RocksDbArchiveStore, rocksdb_error},
};

/// Default HTTP Range chunk size (16 MiB) balancing parallelism and low per-request overhead.
pub const DEFAULT_RANGE_CHUNK_BYTES: u64 = 16 * 1024 * 1024;
/// Largest chunk requested at once, whatever is asked for.
pub const MAX_RANGE_CHUNK_BYTES: u64 = 32 * 1024 * 1024;
/// Default concurrent HTTP Range workers.
pub const DEFAULT_DOWNLOAD_CONCURRENCY: usize = 8;
/// Maximum HTTP Range retry attempts per chunk on transient errors (e.g., CDN cache-fill 200 OK).
const MAX_CHUNK_RETRIES: usize = 8;
/// Hard cap on remote manifest JSON size (64 MiB) to prevent unbounded allocation.
const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
/// Redirects one request may go through.
const MAX_REDIRECTS: usize = 5;
/// Tail window of full block bodies retained in the minimal bootstrap sidecar.
pub const BOOTSTRAP_BODY_TAIL_BLOCKS: u64 = 256;
/// Tail window of block receipts retained in the minimal bootstrap sidecar.
pub const BOOTSTRAP_RECEIPT_TAIL_BLOCKS: u64 = 64;
/// `MISC_VALUES` key mirroring `ethrex_storage::store::FLUSHED_UPTO_KEY`.
const FLUSHED_UPTO_KEY: &[u8] = b"bodies_flushed_upto";
/// `MISC_VALUES` key for persisted genesis storage slots on EthrexDB v6.
const GENESIS_STORAGE_SLOTS_KEY: &[u8] = b"v6_genesis_storage_slots_v1";

fn chain_data_key(index: ChainDataIndex) -> Vec<u8> {
    (index as u8).encode_to_vec()
}
/// Resume journal filename inside [`SNAPSHOT_SYNC_DIR`].
pub const SYNC_JOURNAL_FILE: &str = ethrex_storage::SNAPSHOT_SYNC_JOURNAL_FILE;
/// Longest wait for a connection to the snapshot server.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait for the next bytes of a response. A chunk that hits it is asked again.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Bytes any artifact may expand to, whatever its compressed size. A database of a small network
/// is mostly zeros and compresses about a hundred times.
pub const DEFAULT_EXPANSION_ALLOWANCE: u64 = 4 * 1024 * 1024 * 1024;
/// Times its compressed size an artifact may expand to on top of the allowance. Large ones hold
/// hashes and compress about two times.
const MAX_EXPANSION_RATIO: u64 = 20;
/// Buffer files are copied with.
const COPY_BUFFER_BYTES: usize = 1024 * 1024;
/// Index of the EthrexDB code slab, beside [`ETHREXDB_CODE_FILENAME`].
const CODE_INDEX_FILE: &str = "ethrexdb.code.cidx";
/// Bootstrap metadata filename written inside the exported bootstrap directory.
pub const BOOTSTRAP_META_FILE: &str = "bootstrap_meta.json";

/// Remote snapshot catalog (`mainnet/v1/manifest.json`) supporting state snapshots, bootstraps,
/// archive segments, and immutable chain-history segments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub schema_version: u32,
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genesis_hash: Option<H256>,
    #[serde(default)]
    pub updated_at: Option<String>,
    /// Optional logical fork name -> canonical first activation block mapping (e.g.
    /// `"cancun": 19426587`, `"pectra": 22431084`).
    #[serde(default)]
    pub forks: BTreeMap<String, BlockNumber>,
    #[serde(default)]
    pub archive_segments: Vec<SnapshotArchiveSegment>,
    #[serde(default)]
    pub state_snapshots: Vec<SnapshotFileEntry>,
    #[serde(default)]
    pub bootstraps: Vec<SnapshotBootstrapEntry>,
    #[serde(default)]
    pub checkpoints: Vec<SnapshotFileEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain_history_segments: Vec<crate::history_sync::SnapshotHistorySegment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_locator: Option<crate::history_sync::SnapshotTxLocatorSpec>,
}

/// The [`SnapshotManifest::schema_version`] this client reads.
pub const SNAPSHOT_MANIFEST_VERSION: u32 = 1;

impl SnapshotManifest {
    /// Fails unless this client reads catalogs of this version, and this one is for the chain
    /// `chain_id` that starts at the block `genesis_hash`. Every published catalog says which.
    pub fn check_chain(&self, chain_id: u64, genesis_hash: H256) -> Result<(), StoreError> {
        let refuse =
            |what: String| Err(StoreError::Custom(format!("the snapshot manifest {what}")));
        if self.schema_version != SNAPSHOT_MANIFEST_VERSION {
            return refuse(format!(
                "has schema version {}, and this binary reads version {SNAPSHOT_MANIFEST_VERSION}",
                self.schema_version
            ));
        }
        match self.chain_id {
            Some(found) if found == chain_id => {}
            Some(found) => {
                return refuse(format!(
                    "is for chain id {found} ({}), not {chain_id}",
                    self.network
                ));
            }
            None => return refuse("does not say which chain id it is for".to_string()),
        }
        match self.genesis_hash {
            Some(found) if found == genesis_hash => Ok(()),
            Some(found) => refuse(format!(
                "is for a chain with the genesis block {found:#x}, not {genesis_hash:#x}"
            )),
            None => refuse("does not say which genesis block its chain has".to_string()),
        }
    }
}

/// One immutable archive segment artifact published in [`SnapshotManifest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotArchiveSegment {
    pub key: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub from_block: BlockNumber,
    pub to_block: BlockNumber,
    #[serde(default)]
    pub start_hash: Option<H256>,
    #[serde(default)]
    pub start_state_root: Option<H256>,
    pub block_hash: H256,
    pub state_root: H256,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_stride")]
    pub trie_stride: u64,
    #[serde(default = "default_compression")]
    pub compression: String,
    #[serde(default)]
    pub published_at: Option<String>,
}

fn default_mode() -> String {
    "sparse".to_string()
}

fn default_stride() -> u64 {
    4096
}

fn default_compression() -> String {
    "zstd".to_string()
}

/// One state or code snapshot artifact in [`SnapshotManifest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotFileEntry {
    pub key: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub to_block: BlockNumber,
    pub block_hash: H256,
    pub state_root: H256,
    #[serde(default = "default_compression")]
    pub compression: String,
    #[serde(default)]
    pub published_at: Option<String>,
}

/// One RocksDB bootstrap + complete headers sidecar artifact in [`SnapshotManifest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotBootstrapEntry {
    pub key: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub from_block: BlockNumber,
    pub to_block: BlockNumber,
    pub block_hash: H256,
    pub state_root: H256,
    #[serde(default = "default_compression")]
    pub compression: String,
    #[serde(default)]
    pub published_at: Option<String>,
}

/// Metadata recorded inside an exported bootstrap RocksDB directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootstrapMeta {
    pub version: u32,
    pub network: String,
    pub chain_id: u64,
    pub from_block: BlockNumber,
    pub to_block: BlockNumber,
    pub genesis_hash: H256,
    pub block_hash: H256,
    pub state_root: H256,
    pub headers_exported: u64,
    pub bodies_exported: u64,
    pub receipts_exported: u64,
    pub legacy_codes_exported: u64,
}

/// Durable resume journal of a restore that is not done, in [`SNAPSHOT_SYNC_DIR`]. Written before
/// the restore puts anything in the datadir and deleted once it is complete, so a datadir with a
/// database and no journal is never the restore's to change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSyncJournal {
    pub manifest_url: String,
    pub target_block: BlockNumber,
    pub target_hash: H256,
    pub target_state_root: H256,
    pub archive_dir: PathBuf,
    /// SHA-256 of each artifact installed and durable, by its key.
    pub completed: BTreeMap<String, String>,
}

impl SnapshotSyncJournal {
    pub fn load_if_present(datadir: &Path) -> Result<Option<Self>, StoreError> {
        let path = datadir.join(SNAPSHOT_SYNC_DIR).join(SYNC_JOURNAL_FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error("read", &path, e)),
        };
        serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            StoreError::Custom(format!(
                "malformed snapshot sync journal {}: {e}",
                path.display()
            ))
        })
    }

    fn save_atomic(&self, datadir: &Path) -> Result<(), StoreError> {
        let dir = datadir.join(SNAPSHOT_SYNC_DIR);
        let target = dir.join(SYNC_JOURNAL_FILE);
        let tmp = dir.join(format!("{SYNC_JOURNAL_FILE}.tmp"));
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| StoreError::Custom(format!("failed to serialize sync journal: {e}")))?;
        write_synced(&mut json.as_slice(), &tmp)?;
        fs::rename(&tmp, &target).map_err(|e| io_error("replace", &target, e))?;
        sync_dir(&dir)
    }

    fn has(&self, key: &str, sha256: &str) -> bool {
        self.completed.get(key).is_some_and(|done| done == sha256)
    }
}

/// Where a restored database was found to stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoredTip {
    pub block_number: BlockNumber,
    pub block_hash: H256,
    pub state_root: H256,
    /// The first of the last blocks whose bodies were checked against their headers.
    pub bodies_from: BlockNumber,
    /// The first of the last blocks whose receipts were.
    pub receipts_from: BlockNumber,
    /// Whether the state root was computed again from the subtree commitments in the restored
    /// database. An archive without trie nodes has no use for them, and then the root is only
    /// what the database says it is, as the publisher's checksum covers it.
    pub state_root_recomputed: bool,
}

/// What the operator says the restored block has to be, whatever the manifest says.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExpectedTip {
    pub block_hash: Option<H256>,
    pub state_root: Option<H256>,
}

impl ExpectedTip {
    fn check(&self, block_hash: H256, state_root: H256, holder: &str) -> Result<(), StoreError> {
        for (name, expected, found) in [
            ("block hash", self.block_hash, block_hash),
            ("state root", self.state_root, state_root),
        ] {
            if let Some(expected) = expected
                && expected != found
            {
                return Err(StoreError::Custom(format!(
                    "{holder} has {name} {found:#x}, expected {expected:#x}"
                )));
            }
        }
        Ok(())
    }
}

/// A snapshot to restore, and where to.
pub struct SnapshotRestore<'a> {
    pub client: &'a reqwest::Client,
    pub manifest_url: &'a str,
    pub plan: &'a ResolvedSnapshotPlan,
    pub history: Option<&'a ResolvedHistoryPlan>,
    pub expected: ExpectedTip,
    pub download: DownloadConfig,
    pub datadir: &'a Path,
    pub archive_dir: &'a Path,
}

impl SnapshotRestore<'_> {
    /// Records that the restore starts, or finds the journal of the one to go on with.
    ///
    /// Refuses, with nothing changed, a destination that holds a database, unless this same
    /// restore put it there and did not finish. `lock` is the lock on the datadir, which the
    /// caller must keep until [`Self::finish`]: a node that runs on it holds that lock.
    pub fn begin(&self, lock: &DatadirLock) -> Result<SnapshotSyncJournal, StoreError> {
        if lock.datadir() != self.datadir {
            return Err(StoreError::Custom(format!(
                "the lock held is on {}, not on {}",
                lock.datadir().display(),
                self.datadir.display()
            )));
        }
        let plan = self.plan;
        for key in self.artifact_keys() {
            resolve_artifact_url(self.manifest_url, key)?;
        }
        self.expected.check(
            plan.target_hash,
            plan.target_state_root,
            &format!("block {} in the manifest", plan.target_block),
        )?;
        let journal = SnapshotSyncJournal {
            manifest_url: self.manifest_url.to_string(),
            target_block: plan.target_block,
            target_hash: plan.target_hash,
            target_state_root: plan.target_state_root,
            archive_dir: self.archive_dir.to_path_buf(),
            completed: BTreeMap::new(),
        };
        let unfinished = SnapshotSyncJournal::load_if_present(self.datadir)?;
        if let Some(unfinished) = &unfinished
            && journal
                == (SnapshotSyncJournal {
                    completed: BTreeMap::new(),
                    ..unfinished.clone()
                })
        {
            return Ok(unfinished.clone());
        }
        if let Some(found) = find_database(self.datadir, self.archive_dir)? {
            return Err(StoreError::Custom(match unfinished {
                Some(other) => format!(
                    "{} holds an unfinished restore of block {} ({:#x}) from {}, with its archive \
                     in {}: finish that one with --target-block {}, or start over after `ethrex \
                     removedb` and deleting its archive",
                    self.datadir.display(),
                    other.target_block,
                    other.target_hash,
                    other.manifest_url,
                    other.archive_dir.display(),
                    other.target_block
                ),
                None => format!(
                    "refusing to restore a snapshot over an existing database: found {}",
                    found.display()
                ),
            }));
        }
        create_dir_all(&self.datadir.join(SNAPSHOT_SYNC_DIR))?;
        journal.save_atomic(self.datadir)?;
        sync_dir(self.datadir)?;
        Ok(journal)
    }

    /// The key of every artifact [`Self::download`] asks for.
    fn artifact_keys(&self) -> impl Iterator<Item = &str> {
        let plan = self.plan;
        let state = [&plan.bootstrap.key, &plan.state_dat.key, &plan.code_tar.key];
        let archive = plan.archive_segments.iter().map(|segment| &segment.key);
        let history = self
            .history
            .iter()
            .flat_map(|plan| &plan.segments)
            .flat_map(|segment| {
                [
                    Some(&segment.bodies),
                    Some(&segment.receipts),
                    segment.bals.as_ref(),
                ]
            })
            .flatten()
            .map(|object| &object.key);
        state
            .into_iter()
            .chain(archive)
            .chain(history)
            .map(String::as_str)
    }

    /// Downloads, checks and installs every artifact `journal` does not have yet.
    pub async fn download(&self, journal: &mut SnapshotSyncJournal) -> Result<(), StoreError> {
        let plan = self.plan;
        // Headers `0..=D`, canonical maps, tail bodies and metadata: the RocksDB database.
        self.install_files(
            journal,
            &plan.bootstrap.key,
            &plan.bootstrap.sha256,
            plan.bootstrap.size_bytes,
            TarContents::Bootstrap,
            "CURRENT",
        )
        .await?;
        let state = self.datadir.join(ETHREXDB_STATE_FILENAME);
        self.fetch(
            journal,
            &plan.state_dat.key,
            &plan.state_dat.sha256,
            plan.state_dat.size_bytes,
            ArtifactSink::ZstdSingleFile(state.clone()),
            state.is_file(),
        )
        .await?;
        self.install_files(
            journal,
            &plan.code_tar.key,
            &plan.code_tar.sha256,
            plan.code_tar.size_bytes,
            TarContents::CodeSlab,
            ETHREXDB_CODE_FILENAME,
        )
        .await?;

        // Immutable archive segments, newest first, each mounted as it is: nothing is merged.
        for segment in plan.archive_segments.iter().rev() {
            let dir = self
                .archive_dir
                .join(segment_path(segment.from_block, segment.to_block));
            let present = dir.join("CURRENT").is_file();
            self.fetch(
                journal,
                &segment.key,
                &segment.sha256,
                segment.size_bytes,
                ArtifactSink::TarZstdDir(dir, TarContents::Archive),
                present,
            )
            .await?;
        }

        // Immutable `HistoryFileV1` objects: bodies, receipts and optional access lists.
        let objects = objects_dir(self.datadir);
        for segment in self
            .history
            .iter()
            .flat_map(|plan| plan.segments.iter().rev())
        {
            let files = [
                Some(("bodies", &segment.bodies)),
                Some(("receipts", &segment.receipts)),
                segment.bals.as_ref().map(|bals| ("bals", bals)),
            ];
            for (extension, object) in files.into_iter().flatten() {
                let file = objects.join(format!(
                    "{}.{extension}",
                    object.sha256.to_ascii_lowercase()
                ));
                let present = file.is_file();
                self.fetch(
                    journal,
                    &object.key,
                    &object.sha256,
                    object.size_bytes,
                    ArtifactSink::RawFile(file),
                    present,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Checks the restored database in `store`, opened on the datadir, and makes it an archive
    /// that starts at the restored block, with `tip` as its writable part.
    ///
    /// The checks come first and `segments.json`, which is what makes the archive reach below the
    /// restored block, comes last: a restore that stops in between never looks finished, and is
    /// done again from here.
    pub async fn anchor(
        &self,
        store: &Store,
        tip: RocksDbArchiveStore,
        chain_id: u64,
        genesis_hash: H256,
    ) -> Result<RestoredTip, StoreError> {
        let plan = self.plan;
        let target = (plan.target_block, plan.target_hash, plan.target_state_root);
        // Every header from genesis to the restored block, by hash and by parent.
        verify_canonical_header_chain(store, genesis_hash, plan.target_block, plan.target_hash)?;
        let held = store.inline_merkle_v2_head_block().ok_or_else(|| {
            StoreError::Custom("the restored database holds no state".to_string())
        })?;
        if held != target {
            return Err(StoreError::Custom(format!(
                "the restored state is of block {} ({:#x}, state root {:#x}), the manifest says \
                 {} ({:#x}, state root {:#x})",
                held.0, held.1, held.2, target.0, target.1, target.2
            )));
        }
        check_restored_tail(store, plan.target_block).await?;
        let (block_number, block_hash, state_root) = store.anchor_archive_at_current_head(&tip)?;
        self.expected
            .check(block_hash, state_root, "the restored database")?;
        // Snapshots published before the genesis body was part of them.
        if store.get_block_body(0).await?.is_none() {
            let genesis = store
                .get_block_header(0)?
                .ok_or_else(|| StoreError::Custom("missing genesis header".to_string()))?;
            store
                .add_block_body(genesis_hash, empty_body_of(&genesis)?)
                .await?;
        }

        if let Some(history) = self.history {
            verify_index_and_publish_history(self.datadir, store, chain_id, genesis_hash, history)
                .await?;
        }
        if !plan.archive_segments.is_empty() {
            build_segments_manifest(
                plan,
                tip.mode(),
                tip.schema().version(),
                tip.trie_stride()
                    .unwrap_or(crate::DEFAULT_TRIE_CHECKPOINT_STRIDE),
            )
            .write_atomic(self.archive_dir)?;
        }
        Ok(RestoredTip {
            block_number,
            block_hash,
            state_root,
            bodies_from: tail_start(plan.target_block, BOOTSTRAP_BODY_TAIL_BLOCKS),
            receipts_from: tail_start(plan.target_block, BOOTSTRAP_RECEIPT_TAIL_BLOCKS),
            state_root_recomputed: tip.supports_proofs(),
        })
    }

    /// Ends the restore: from here on the datadir is an ordinary one, which no restore touches.
    pub fn finish(&self) -> Result<(), StoreError> {
        let dir = self.datadir.join(SNAPSHOT_SYNC_DIR);
        let journal = dir.join(SYNC_JOURNAL_FILE);
        fs::remove_file(&journal).map_err(|e| io_error("delete", &journal, e))?;
        sync_dir(&dir)?;
        fs::remove_dir_all(&dir).map_err(|e| io_error("delete", &dir, e))
    }

    /// Streams one artifact into `sink` and records it, unless `journal` has it and it is
    /// `present`.
    async fn fetch(
        &self,
        journal: &mut SnapshotSyncJournal,
        key: &str,
        sha256: &str,
        size_bytes: u64,
        sink: ArtifactSink,
        present: bool,
    ) -> Result<(), StoreError> {
        if present && journal.has(key, sha256) {
            info!(artifact = key, "already restored");
            return Ok(());
        }
        let url = resolve_artifact_url(self.manifest_url, key)?;
        let elapsed =
            stream_verified_artifact(self.client, &url, size_bytes, sha256, sink, self.download)
                .await?;
        self.record(journal, key, sha256)?;
        info!(artifact = key, ?elapsed, "restored");
        Ok(())
    }

    /// Like [`Self::fetch`] for a tar whose files, `main_file` among them, go into the datadir
    /// itself, beside what else is there.
    async fn install_files(
        &self,
        journal: &mut SnapshotSyncJournal,
        key: &str,
        sha256: &str,
        size_bytes: u64,
        contents: TarContents,
        main_file: &str,
    ) -> Result<(), StoreError> {
        if journal.has(key, sha256) && self.datadir.join(main_file).is_file() {
            info!(artifact = key, "already restored");
            return Ok(());
        }
        let url = resolve_artifact_url(self.manifest_url, key)?;
        let unpacked = self.datadir.join(SNAPSHOT_SYNC_DIR).join("unpacked");
        let sink = ArtifactSink::TarZstdDir(unpacked.clone(), contents);
        let elapsed =
            stream_verified_artifact(self.client, &url, size_bytes, sha256, sink, self.download)
                .await?;
        for entry in fs::read_dir(&unpacked).map_err(|e| io_error("list", &unpacked, e))? {
            let entry = entry.map_err(|e| io_error("list", &unpacked, e))?;
            let path = entry.path();
            let is_file = entry
                .file_type()
                .map_err(|e| io_error("stat", &path, e))?
                .is_file();
            if !is_file || !contents.allows(Path::new(&entry.file_name())) {
                return Err(StoreError::Custom(format!(
                    "refusing to install {} from {key}",
                    path.display()
                )));
            }
            let target = self.datadir.join(entry.file_name());
            fs::rename(&path, &target).map_err(|e| io_error("install", &target, e))?;
        }
        sync_dir(self.datadir)?;
        self.record(journal, key, sha256)?;
        info!(artifact = key, ?elapsed, "restored");
        Ok(())
    }

    fn record(
        &self,
        journal: &mut SnapshotSyncJournal,
        key: &str,
        sha256: &str,
    ) -> Result<(), StoreError> {
        journal
            .completed
            .insert(key.to_string(), sha256.to_string());
        journal.save_atomic(self.datadir)
    }
}

/// The first thing found in `datadir` or `archive_dir` that a restore would write over or mix
/// its files with. Files a new node is set up with, such as its keys, are not.
fn find_database(datadir: &Path, archive_dir: &Path) -> Result<Option<PathBuf>, StoreError> {
    let entries = |dir: &Path| match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| io_error("list", dir, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(io_error("list", dir, e)),
    };
    let is_database = |path: &PathBuf| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name == STORE_METADATA_FILENAME
                    || name == CHAIN_HISTORY_DIR
                    || is_ethrexdb_presence_filename(name)
                    || (is_rocksdb_filename(name) && !is_rocksdb_side_filename(name))
            })
    };
    Ok(entries(datadir)?
        .into_iter()
        .find(is_database)
        .or(entries(archive_dir)?.into_iter().next()))
}

/// Whether RocksDB gives a file of a database directory this name.
fn is_rocksdb_filename(name: &str) -> bool {
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    matches!(name, "CURRENT" | "IDENTITY")
        || is_rocksdb_side_filename(name)
        || ["MANIFEST-", "OPTIONS-"]
            .iter()
            .any(|prefix| name.strip_prefix(prefix).is_some_and(is_number))
        || [".sst", ".log", ".blob"]
            .iter()
            .any(|suffix| name.strip_suffix(suffix).is_some_and(is_number))
}

/// Whether this is one of the files RocksDB keeps beside its data: its lock and its logs.
fn is_rocksdb_side_filename(name: &str) -> bool {
    matches!(name, "LOCK" | "LOG")
        || name
            .strip_prefix("LOG.old.")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Where the archive segment of these blocks lies inside the archive directory.
fn segment_path(from_block: BlockNumber, to_block: BlockNumber) -> String {
    format!("segments/seg-{from_block:08}-{to_block:08}")
}

fn io_error(action: &str, path: &Path, error: io::Error) -> StoreError {
    StoreError::Custom(format!("failed to {action} {}: {error}", path.display()))
}

fn create_dir_all(dir: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(dir).map_err(|e| io_error("create", dir, e))
}

/// Makes the entries of `dir` durable.
pub(crate) fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| io_error("sync", dir, e))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Writes all of `source` to the file at `path` and makes it durable.
fn write_synced(source: &mut impl Read, path: &Path) -> Result<(), StoreError> {
    let mut file = File::create(path).map_err(|e| io_error("create", path, e))?;
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_error("fill", path, e)),
        };
        file.write_all(&buffer[..read])
            .map_err(|e| io_error("write", path, e))?;
    }
    file.sync_all().map_err(|e| io_error("sync", path, e))
}

/// Resolves a logical fork name (e.g. `genesis`, `merge`, `shanghai`, `cancun`, `pectra`, `osaka`)
/// to its canonical first execution block using `manifest.forks` first, then `ChainConfig` exact
/// pre-Merge block numbers, and well-known canonical Mainnet PoS fork activation heights.
pub fn resolve_from_fork(
    fork_name: &str,
    chain_config: &ChainConfig,
    manifest_forks: &BTreeMap<String, BlockNumber>,
) -> Result<BlockNumber, StoreError> {
    let key = fork_name.trim().to_ascii_lowercase();
    if let Some(&block) = manifest_forks.get(&key) {
        return Ok(block);
    }
    match key.as_str() {
        "genesis" | "frontier" => Ok(0),
        "homestead" => chain_config
            .homestead_block
            .ok_or_else(|| StoreError::Custom("chain config has no homestead_block".into())),
        "dao" => chain_config
            .dao_fork_block
            .ok_or_else(|| StoreError::Custom("chain config has no dao_fork_block".into())),
        "tangerine" | "eip150" => chain_config
            .eip150_block
            .ok_or_else(|| StoreError::Custom("chain config has no eip150_block".into())),
        "spurious" | "eip155" | "eip158" => chain_config
            .eip158_block
            .ok_or_else(|| StoreError::Custom("chain config has no eip158_block".into())),
        "byzantium" => chain_config
            .byzantium_block
            .ok_or_else(|| StoreError::Custom("chain config has no byzantium_block".into())),
        "constantinople" | "petersburg" => chain_config
            .petersburg_block
            .or(chain_config.constantinople_block)
            .ok_or_else(|| StoreError::Custom("chain config has no constantinople_block".into())),
        "istanbul" => chain_config
            .istanbul_block
            .ok_or_else(|| StoreError::Custom("chain config has no istanbul_block".into())),
        "muir_glacier" | "muir-glacier" => chain_config
            .muir_glacier_block
            .ok_or_else(|| StoreError::Custom("chain config has no muir_glacier_block".into())),
        "berlin" => chain_config
            .berlin_block
            .ok_or_else(|| StoreError::Custom("chain config has no berlin_block".into())),
        "london" => chain_config
            .london_block
            .ok_or_else(|| StoreError::Custom("chain config has no london_block".into())),
        "arrow_glacier" | "arrow-glacier" => chain_config
            .arrow_glacier_block
            .ok_or_else(|| StoreError::Custom("chain config has no arrow_glacier_block".into())),
        "gray_glacier" | "gray-glacier" => chain_config
            .gray_glacier_block
            .ok_or_else(|| StoreError::Custom("chain config has no gray_glacier_block".into())),
        // Canonical Mainnet PoS activation blocks (also overridable via manifest.forks).
        "merge" | "paris" if chain_config.chain_id == 1 => Ok(15_537_394),
        "shanghai" if chain_config.chain_id == 1 => Ok(17_034_870),
        "cancun" if chain_config.chain_id == 1 => Ok(19_426_587),
        "prague" | "pectra" if chain_config.chain_id == 1 => Ok(22_431_084),
        "osaka" | "fusaka" if chain_config.chain_id == 1 => Ok(23_935_694),
        other => Err(StoreError::Custom(format!(
            "unknown or unresolved fork {other:?}: specify it in manifest.forks or pass --from-block"
        ))),
    }
}

/// Resolved snapshot restore plan bound to one consistent durable checkpoint `(to_block, hash,
/// state_root)`.
#[derive(Debug, Clone)]
pub struct ResolvedSnapshotPlan {
    pub target_block: BlockNumber,
    pub target_hash: H256,
    pub target_state_root: H256,
    pub state_dat: SnapshotFileEntry,
    pub code_tar: SnapshotFileEntry,
    pub bootstrap: SnapshotBootstrapEntry,
    pub archive_segments: Vec<SnapshotArchiveSegment>,
}

/// Resolves a consistent restore plan from `manifest` for the target durable checkpoint (latest
/// complete state snapshot, or a specific `target_block`), selecting the contiguous suffix of
/// archive segments covering `from_block..=target_block`.
pub fn resolve_snapshot_plan(
    manifest: &SnapshotManifest,
    target_block: Option<BlockNumber>,
    from_block: BlockNumber,
    expected_mode: ArchiveMode,
    expected_stride: u64,
    include_archive: bool,
) -> Result<ResolvedSnapshotPlan, StoreError> {
    // Pair each state snapshot (`ethrexdb.dat`) with its matching code snapshot and bootstrap.
    let mut dat_candidates: Vec<&SnapshotFileEntry> = manifest
        .state_snapshots
        .iter()
        .filter(|e| e.key.contains("ethrexdb.dat"))
        .collect();
    dat_candidates.sort_by_key(|e| e.to_block);

    let state_dat = match target_block {
        Some(blk) => dat_candidates
            .into_iter()
            .find(|e| e.to_block == blk)
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "manifest contains no ethrexdb.dat state snapshot at block {blk}"
                ))
            })?,
        None => dat_candidates.into_iter().last().ok_or_else(|| {
            StoreError::Custom("manifest contains no ethrexdb.dat state snapshots".into())
        })?,
    }
    .clone();

    let target = state_dat.to_block;
    let code_tar = manifest
        .state_snapshots
        .iter()
        .find(|e| {
            e.to_block == target
                && e.key.contains("ethrexdb-code")
                && e.block_hash == state_dat.block_hash
                && e.state_root == state_dat.state_root
        })
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "manifest is missing matching ethrexdb-code snapshot at block {target}"
            ))
        })?
        .clone();

    let bootstrap = manifest
        .bootstraps
        .iter()
        .find(|b| {
            b.to_block == target
                && b.block_hash == state_dat.block_hash
                && b.state_root == state_dat.state_root
        })
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "manifest is missing matching bootstrap sidecar at block {target} ({:#x})",
                state_dat.block_hash
            ))
        })?
        .clone();

    let mut selected_segments = Vec::new();
    if include_archive {
        let mut all_segs: Vec<SnapshotArchiveSegment> = manifest
            .archive_segments
            .iter()
            .filter(|s| s.to_block <= target)
            .cloned()
            .collect();
        all_segs.sort_by_key(|s| (s.from_block, s.to_block));

        // Walk backward from `target` until we cover `from_block`, enforcing exact contiguity.
        let mut cursor = target;
        let mut suffix_rev: Vec<SnapshotArchiveSegment> = Vec::new();
        while cursor > from_block || (from_block == 0 && cursor == target && suffix_rev.is_empty())
        {
            let seg = all_segs
                .iter()
                .find(|s| s.to_block == cursor)
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "manifest archive segments have a gap ending at block {cursor} (needed down to {from_block})"
                    ))
                })?
                .clone();
            if seg.from_block >= seg.to_block {
                return Err(StoreError::Custom(format!(
                    "manifest archive segment {:?} has invalid range {}..={}",
                    seg.key, seg.from_block, seg.to_block
                )));
            }
            if seg.mode != expected_mode.to_string() {
                return Err(StoreError::Custom(format!(
                    "manifest archive segment {:?} has mode {:?}, expected {}",
                    seg.key, seg.mode, expected_mode
                )));
            }
            if expected_mode == ArchiveMode::Sparse && seg.trie_stride != expected_stride {
                return Err(StoreError::Custom(format!(
                    "manifest archive segment {:?} has trie_stride {}, expected {expected_stride}",
                    seg.key, seg.trie_stride
                )));
            }
            if let Some(prev_newer) = suffix_rev.last() {
                if let Some(sh) = prev_newer.start_hash
                    && sh != seg.block_hash
                {
                    return Err(StoreError::Custom(format!(
                        "manifest archive segment seam hash mismatch at block {}",
                        seg.to_block
                    )));
                }
                if let Some(sr) = prev_newer.start_state_root
                    && sr != seg.state_root
                {
                    return Err(StoreError::Custom(format!(
                        "manifest archive segment seam state_root mismatch at block {}",
                        seg.to_block
                    )));
                }
            } else if seg.block_hash != state_dat.block_hash
                || seg.state_root != state_dat.state_root
            {
                return Err(StoreError::Custom(format!(
                    "newest archive segment {:?} identity ({:#x}, {:#x}) does not match state snapshot ({:#x}, {:#x})",
                    seg.key,
                    seg.block_hash,
                    seg.state_root,
                    state_dat.block_hash,
                    state_dat.state_root
                )));
            }
            cursor = seg.from_block;
            suffix_rev.push(seg);
            if cursor <= from_block {
                break;
            }
        }
        suffix_rev.reverse();
        // Fill in seam hashes on segment descriptors where omitted in v1 manifests.
        for i in 1..suffix_rev.len() {
            let prev_hash = suffix_rev[i - 1].block_hash;
            let prev_root = suffix_rev[i - 1].state_root;
            if suffix_rev[i].start_hash.is_none() {
                suffix_rev[i].start_hash = Some(prev_hash);
            }
            if suffix_rev[i].start_state_root.is_none() {
                suffix_rev[i].start_state_root = Some(prev_root);
            }
        }
        selected_segments = suffix_rev;
    }

    Ok(ResolvedSnapshotPlan {
        target_block: target,
        target_hash: state_dat.block_hash,
        target_state_root: state_dat.state_root,
        state_dat,
        code_tar,
        bootstrap,
        archive_segments: selected_segments,
    })
}

/// Builds a [`SegmentsManifest`] referencing the extracted immutable archive segments under
/// `<archive_dir>/segments/`.
pub fn build_segments_manifest(
    plan: &ResolvedSnapshotPlan,
    mode: ArchiveMode,
    schema_version: u64,
    trie_stride: u64,
) -> SegmentsManifest {
    let segments = plan
        .archive_segments
        .iter()
        .map(|seg| {
            let path = segment_path(seg.from_block, seg.to_block);
            SegmentDescriptor {
                id: path.trim_start_matches("segments/").to_string(),
                path,
                start_block: seg.from_block,
                end_block: seg.to_block,
                start_hash: seg.start_hash,
                start_state_root: seg.start_state_root,
                end_hash: seg.block_hash,
                end_state_root: seg.state_root,
            }
        })
        .collect();
    SegmentsManifest {
        version: SEGMENTS_MANIFEST_VERSION,
        mode: mode.to_string(),
        schema_version,
        trie_stride,
        segments,
    }
}

/// Refuses an artifact key that could name anything but one object of the snapshot: an empty one,
/// or one with a `..`, also percent-encoded, a backslash or a control character.
pub(crate) fn check_artifact_key(key: &str) -> Result<(), StoreError> {
    let decoded = key.to_ascii_lowercase().replace("%2e", ".");
    if key.trim_start_matches('/').is_empty()
        || decoded.contains("..")
        || key.contains('\\')
        || key.chars().any(char::is_control)
    {
        return Err(StoreError::Custom(format!(
            "unsafe artifact key {key:?} in the snapshot manifest"
        )));
    }
    Ok(())
}

/// The URL of the artifact `object_key` of the manifest at `manifest_url`. A key is a path, of the
/// bucket or beside the manifest, or a whole URL.
///
/// The manifest does not get to send its reader elsewhere: the artifacts of a remote manifest are
/// on its own origin (scheme, host and port), and those of a local one in its directory.
pub fn resolve_artifact_url(manifest_url: &str, object_key: &str) -> Result<String, StoreError> {
    check_artifact_key(object_key)?;
    let url = if object_key.contains("://") {
        object_key.to_string()
    } else {
        join_artifact_key(manifest_url, object_key)?
    };
    let allowed = match manifest_url.strip_prefix("file://") {
        Some(manifest) => url
            .strip_prefix("file://")
            .zip(Path::new(manifest).parent())
            .is_some_and(|(artifact, dir)| Path::new(artifact).starts_with(dir)),
        None => is_same_http_origin(manifest_url, &url),
    };
    if !allowed {
        return Err(StoreError::Custom(format!(
            "refusing artifact {object_key:?}: it is not where the manifest {manifest_url} is"
        )));
    }
    Ok(url)
}

/// Whether both are `http://` or `https://` URLs with the same scheme, host and port.
fn is_same_http_origin(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(a), Ok(b)) => matches!(a.scheme(), "http" | "https") && a.origin() == b.origin(),
        _ => false,
    }
}

/// Joins a path to a manifest URL (stripping `<network>/v1/manifest.json` or `manifest.json`
/// cleanly so both `http://host:9002/mainnet/v1/manifest.json` with bucket-root keys
/// `mainnet/v1/...` and flat directories work seamlessly).
fn join_artifact_key(manifest_url: &str, object_key: &str) -> Result<String, StoreError> {
    let trimmed_key = object_key.trim_start_matches('/');
    // If manifest_url ends with `/<network>/v1/manifest.json` and key starts with `<network>/v1/`,
    // join against the bucket root.
    if let Some(base_prefix) = manifest_url.strip_suffix("/manifest.json") {
        // If `trimmed_key` is already bucket-root-relative (starts with the full manifest
        // prefix such as `mainnet/v2/...` OR shares the leading network root segment such as
        // `mainnet/v1/...` referenced from `mainnet/v2/manifest.json`), join against the origin.
        if let Some(scheme_idx) = base_prefix.find("://") {
            let after_scheme = &base_prefix[scheme_idx + 3..];
            if let Some(path_rel_idx) = after_scheme.find('/') {
                let origin = &base_prefix[..scheme_idx + 3 + path_rel_idx];
                let url_path = after_scheme[path_rel_idx + 1..].trim_matches('/');
                let root_segment = url_path.split('/').next().unwrap_or("");
                if !url_path.is_empty()
                    && (trimmed_key.starts_with(url_path)
                        || (!root_segment.is_empty()
                            && trimmed_key.starts_with(&format!("{root_segment}/"))))
                {
                    return Ok(format!("{origin}/{trimmed_key}"));
                }
            }
        }
        return Ok(format!("{base_prefix}/{trimmed_key}"));
    }
    if let Some((parent, _)) = manifest_url.rsplit_once('/') {
        Ok(format!("{parent}/{trimmed_key}"))
    } else {
        Err(StoreError::Custom(format!(
            "cannot resolve relative key {object_key:?} against manifest URL {manifest_url:?}"
        )))
    }
}

/// The HTTP client to restore a snapshot with. A server that stops answering fails a request
/// instead of holding it forever, and one that redirects it to another origin fails it too: what
/// [`resolve_artifact_url`] refuses, a redirect does not get to do.
pub fn snapshot_http_client(concurrency: usize) -> Result<reqwest::Client, StoreError> {
    http_client(concurrency, CONNECT_TIMEOUT, READ_TIMEOUT)
}

fn http_client(
    concurrency: usize,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<reqwest::Client, StoreError> {
    reqwest::Client::builder()
        .pool_max_idle_per_host(concurrency.clamp(2, 32))
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
        .redirect(same_origin_redirects())
        .build()
        .map_err(|e| StoreError::Custom(format!("failed to build HTTP client: {e}")))
}

/// Follows a few redirects, each only to the scheme, host and port the request was made to.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let target = attempt.url().as_str();
        let refusal = match attempt.previous() {
            [requested, ..] if !is_same_http_origin(requested.as_str(), target) => {
                format!("refusing the redirect of {requested} to another origin: {target}")
            }
            hops if hops.len() > MAX_REDIRECTS => format!("too many redirects, up to {target}"),
            _ => return attempt.follow(),
        };
        // The request's error says only that it was redirected.
        warn!("{refusal}");
        attempt.error(refusal)
    })
}

/// Fetches and parses a [`SnapshotManifest`] from `http://`, `https://`, or `file://`.
/// Convenience wrapper around [`fetch_manifest`] using a default HTTP client.
pub async fn fetch_manifest_default(manifest_url: &str) -> Result<SnapshotManifest, StoreError> {
    fetch_manifest(&snapshot_http_client(1)?, manifest_url, None).await
}

pub async fn fetch_manifest(
    client: &reqwest::Client,
    manifest_url: &str,
    expected_sha256: Option<&str>,
) -> Result<SnapshotManifest, StoreError> {
    let bytes = if let Some(path) = manifest_url.strip_prefix("file://") {
        fs::read(path)
            .map_err(|e| StoreError::Custom(format!("failed to read local manifest {path}: {e}")))?
    } else {
        let resp = client.get(manifest_url).send().await.map_err(|e| {
            StoreError::Custom(format!("failed to fetch manifest {manifest_url}: {e}"))
        })?;
        if !resp.status().is_success() {
            return Err(StoreError::Custom(format!(
                "manifest request {manifest_url} failed with HTTP {}",
                resp.status()
            )));
        }
        read_bounded_body(resp, MAX_MANIFEST_BYTES, manifest_url).await?
    };
    if let Some(expected) = expected_sha256 {
        let actual = hex::encode(Sha256::digest(&bytes));
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err(StoreError::Custom(format!(
                "manifest SHA-256 mismatch: expected {expected}, got {actual}"
            )));
        }
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| StoreError::Custom(format!("failed to parse snapshot manifest JSON: {e}")))
}

/// Output destination for [`stream_verified_artifact`].
pub enum ArtifactSink {
    /// Decompress single `.zst` stream directly to `dest_file` via atomic staging rename.
    ZstdSingleFile(PathBuf),
    /// Decompress `.tar.zst` stream directly into `dest_dir` via safe streaming tar extractor,
    /// which refuses any file the contents do not allow.
    TarZstdDir(PathBuf, TarContents),
    /// Write raw uncompressed bytes directly to `dest_file`.
    RawFile(PathBuf),
}

/// What a `.tar.zst` artifact is supposed to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TarContents {
    /// The RocksDB database of a node, with its metadata.
    Bootstrap,
    /// The code slab of EthrexDB and its index.
    CodeSlab,
    /// The RocksDB database of an archive segment.
    Archive,
}

impl TarContents {
    /// Whether a file at `path` belongs in such an artifact: one of the known names, at the top
    /// or in the one directory a packer may have wrapped everything in.
    fn allows(self, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        path.components().count() <= 2
            && match self {
                Self::Bootstrap => {
                    is_rocksdb_filename(name)
                        || name == STORE_METADATA_FILENAME
                        || name == BOOTSTRAP_META_FILE
                }
                Self::CodeSlab => name == ETHREXDB_CODE_FILENAME || name == CODE_INDEX_FILE,
                // The file that undoes the last commit is of no use in a segment, but it lies
                // beside the database that a segment is packed from.
                Self::Archive => {
                    is_rocksdb_filename(name) || name.starts_with(rollback::VERSIONED_PREFIX)
                }
            }
    }
}

/// Parameters controlling parallel HTTP Range streaming.
#[derive(Debug, Clone, Copy)]
pub struct DownloadConfig {
    pub concurrency: usize,
    pub chunk_bytes: u64,
    /// Bytes any artifact may expand to, on top of a multiple of its compressed size.
    pub expansion_allowance: u64,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            concurrency: DEFAULT_DOWNLOAD_CONCURRENCY,
            chunk_bytes: DEFAULT_RANGE_CHUNK_BYTES,
            expansion_allowance: DEFAULT_EXPANSION_ALLOWANCE,
        }
    }
}

/// Reads the chunks a channel gives as one stream.
struct ChunkReader {
    chunks: std::sync::mpsc::Receiver<Vec<u8>>,
    chunk: io::Cursor<Vec<u8>>,
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.chunk.read(buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            match self.chunks.recv() {
                Ok(chunk) => self.chunk = io::Cursor::new(chunk),
                Err(_) => return Ok(0),
            }
        }
    }
}

/// Fails once more than `cap` bytes are read, where a plain `take` would end the stream.
struct Capped<R> {
    inner: R,
    left: u64,
    cap: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.left = self.left.checked_sub(read as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expands to more than the {} bytes allowed", self.cap),
            )
        })?;
        Ok(read)
    }
}

/// Writes the artifact whose bytes `wire` gives to `staging`, expanded to at most `cap` bytes,
/// and makes it durable. Reads `wire` to its end.
fn unpack(
    wire: ChunkReader,
    sink: &ArtifactSink,
    staging: &Path,
    cap: u64,
) -> Result<(), StoreError> {
    let expand = |wire| {
        let inner = zstd::stream::read::Decoder::new(wire)
            .map_err(|e| StoreError::Custom(format!("failed to start zstd: {e}")))?;
        Ok::<_, StoreError>(Capped {
            inner,
            left: cap,
            cap,
        })
    };
    match sink {
        ArtifactSink::RawFile(_) => write_synced(&mut { wire }, staging),
        ArtifactSink::ZstdSingleFile(_) => write_synced(&mut expand(wire)?, staging),
        ArtifactSink::TarZstdDir(_, contents) => {
            let mut tar = BufReader::with_capacity(COPY_BUFFER_BYTES, expand(wire)?);
            let stats = extract_tar_stream_safe(&mut tar, staging, *contents)?;
            // The padding after the last entry is part of the bytes the checksum covers.
            io::copy(&mut tar, &mut io::sink())
                .map_err(|e| StoreError::Custom(format!("tar read error: {e}")))?;
            info!(
                files = stats.files_extracted,
                extracted_bytes = stats.bytes_extracted,
                "extracted tar.zst stream"
            );
            Ok(())
        }
    }
}

/// Streams a remote (`http://`/`https://` via parallel HTTP Range) or local (`file://`) artifact
/// directly into `sink` while computing SHA-256 on the exact wire byte stream. Fails closed on
/// byte-count mismatch, SHA-256 mismatch, Zstd error, more expanded bytes than allowed, or unsafe
/// tar entry. The destination is durable when this returns, and untouched when it fails.
///
/// Two streams into one destination at once are not supported.
pub async fn stream_verified_artifact(
    client: &reqwest::Client,
    url: &str,
    expected_size: u64,
    expected_sha256: &str,
    sink: ArtifactSink,
    cfg: DownloadConfig,
) -> Result<Duration, StoreError> {
    let started = Instant::now();
    let expected_sha = expected_sha256.trim().to_ascii_lowercase();
    if expected_sha.len() != 64 || !expected_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StoreError::Custom(format!(
            "invalid expected SHA-256 digest {expected_sha256:?}"
        )));
    }
    let (final_path, is_dir_sink) = match &sink {
        ArtifactSink::ZstdSingleFile(path) | ArtifactSink::RawFile(path) => (path.clone(), false),
        ArtifactSink::TarZstdDir(path, _) => (path.clone(), true),
    };
    let (Some(parent), Some(name)) = (final_path.parent(), final_path.file_name()) else {
        return Err(StoreError::Custom(format!(
            "cannot write an artifact to {}",
            final_path.display()
        )));
    };
    create_dir_all(parent)?;
    // The same name each time, so that one a crash left behind is replaced and not kept.
    let staging_path = parent.join(format!(".{}.staging", name.to_string_lossy()));
    remove_if_present(&staging_path)?;
    if is_dir_sink {
        create_dir_all(&staging_path)?;
    }

    let (chunk_tx, mut chunk_rx) =
        mpsc::channel::<Vec<u8>>(cfg.concurrency.clamp(1, 32).saturating_mul(2));
    let staging_for_thread = staging_path.clone();
    let expected_sha_for_thread = expected_sha.clone();
    let url_label = url.to_string();
    let expanded_cap = expected_size
        .saturating_mul(MAX_EXPANSION_RATIO)
        .saturating_add(cfg.expansion_allowance);

    // Hashes the bytes as they arrive, while another thread expands and writes them.
    let consumer = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let mut hasher = Sha256::new();
        let mut total_wire: u64 = 0;
        let mut last_log = Instant::now();
        let (forward, chunks) = std::sync::mpsc::sync_channel::<Vec<u8>>(2);
        let wire = ChunkReader {
            chunks,
            chunk: io::Cursor::default(),
        };
        std::thread::scope(|scope| {
            let unpacked = scope.spawn(|| unpack(wire, &sink, &staging_for_thread, expanded_cap));
            while let Some(chunk) = chunk_rx.blocking_recv() {
                hasher.update(&chunk);
                total_wire = total_wire.saturating_add(chunk.len() as u64);
                if forward.send(chunk).is_err() {
                    // It failed, and says why below.
                    break;
                }
                log_progress(
                    &url_label,
                    total_wire,
                    expected_size,
                    started,
                    &mut last_log,
                );
            }
            drop(forward);
            unpacked
                .join()
                .map_err(|_| StoreError::Custom("artifact writer thread panicked".into()))?
        })
        .map_err(|e| StoreError::Custom(format!("artifact {url_label}: {e}")))?;

        if total_wire != expected_size {
            return Err(StoreError::Custom(format!(
                "artifact {url_label} size mismatch: expected {expected_size} bytes, got {total_wire}"
            )));
        }
        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != expected_sha_for_thread {
            return Err(StoreError::Custom(format!(
                "artifact {url_label} SHA-256 mismatch: expected {expected_sha_for_thread}, got {actual_sha}"
            )));
        }
        Ok(())
    });

    // Producer: stream chunks in strict offset order into `chunk_tx`.
    let prod_res = if let Some(local_path) = url.strip_prefix("file://") {
        produce_local_file_chunks(local_path, expected_size, cfg.chunk_bytes, chunk_tx).await
    } else {
        produce_http_range_chunks(client, url, expected_size, cfg, chunk_tx).await
    };

    let cons_res = consumer
        .await
        .map_err(|e| StoreError::Custom(format!("consumer task join failed: {e}")))?;

    // When the producer failed, the consumer only saw a stream cut short.
    if let Err(err) = prod_res.and(cons_res) {
        let _ = remove_if_present(&staging_path);
        return Err(err);
    }

    // If a tar.zst RocksDB directory artifact was packed with a single wrapper directory
    // (e.g. `archive/CURRENT`, `archive/*.sst`), unwrap that single non-symlink wrapper atomically
    // so `final_path` always contains RocksDB's `CURRENT` directly.
    let publish_source = if is_dir_sink {
        resolve_unwrapped_rocksdb_dir(&staging_path)?
    } else {
        staging_path.clone()
    };

    // Atomic publication from verified staging path to final destination.
    if is_dir_sink {
        remove_if_present(&final_path)?;
    }
    fs::rename(&publish_source, &final_path).map_err(|e| io_error("publish", &final_path, e))?;
    if publish_source != staging_path {
        remove_if_present(&staging_path)?;
    }
    sync_dir(parent)?;
    Ok(started.elapsed())
}

/// Deletes the file or directory at `path`, if there is one.
fn remove_if_present(path: &Path) -> Result<(), StoreError> {
    let removed = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    };
    removed.map_err(|e| io_error("delete", path, e))
}

fn resolve_unwrapped_rocksdb_dir(staging_dir: &Path) -> Result<PathBuf, StoreError> {
    if staging_dir.join("CURRENT").is_file() {
        return Ok(staging_dir.to_path_buf());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(staging_dir).map_err(|e| {
        StoreError::Custom(format!(
            "failed to inspect staging directory {}: {e}",
            staging_dir.display()
        ))
    })? {
        let entry = entry.map_err(|e| {
            StoreError::Custom(format!(
                "failed to read staging directory entry in {}: {e}",
                staging_dir.display()
            ))
        })?;
        entries.push(entry.path());
    }
    if entries.len() == 1 {
        let only = &entries[0];
        let meta = fs::symlink_metadata(only)
            .map_err(|e| StoreError::Custom(format!("failed to stat {}: {e}", only.display())))?;
        if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            let cur = only.join("CURRENT");
            if let Ok(cur_meta) = fs::symlink_metadata(&cur)
                && cur_meta.file_type().is_file()
                && !cur_meta.file_type().is_symlink()
            {
                return Ok(only.clone());
            }
        }
    }
    Ok(staging_dir.to_path_buf())
}

fn log_progress(url: &str, done: u64, total: u64, started: Instant, last_log: &mut Instant) {
    if last_log.elapsed() >= Duration::from_secs(5) || done == total {
        let elapsed = started.elapsed().as_secs_f64().max(0.001);
        let mb_s = (done as f64) / 1_000_000.0 / elapsed;
        let pct = if total > 0 {
            (done as f64 / total as f64) * 100.0
        } else {
            100.0
        };
        info!(
            artifact = %url,
            pct = format_args!("{pct:.1}%"),
            done_mib = done / (1024 * 1024),
            total_mib = total / (1024 * 1024),
            mb_s = format_args!("{mb_s:.1}"),
            "snapshot download progress"
        );
        *last_log = Instant::now();
    }
}

async fn produce_local_file_chunks(
    path: &str,
    expected_size: u64,
    chunk_bytes: u64,
    tx: mpsc::Sender<Vec<u8>>,
) -> Result<(), StoreError> {
    let path = path.to_string();
    let chunk_size = usize::try_from(chunk_bytes.clamp(64 * 1024, MAX_RANGE_CHUNK_BYTES))
        .unwrap_or(16 * 1024 * 1024);
    tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let meta = fs::metadata(&path)
            .map_err(|e| StoreError::Custom(format!("failed to stat {path}: {e}")))?;
        if meta.len() != expected_size {
            return Err(StoreError::Custom(format!(
                "local artifact {path} size {} != expected {expected_size}",
                meta.len()
            )));
        }
        let mut f = File::open(&path)
            .map_err(|e| StoreError::Custom(format!("failed to open {path}: {e}")))?;
        loop {
            let mut buf = vec![0u8; chunk_size];
            let mut filled = 0usize;
            while filled < buf.len() {
                let n = f
                    .read(&mut buf[filled..])
                    .map_err(|e| StoreError::Custom(format!("read error on {path}: {e}")))?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            buf.truncate(filled);
            if tx.blocking_send(buf).is_err() {
                // The consumer failed, and its error is the one to report.
                return Ok(());
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| StoreError::Custom(format!("local reader join error: {e}")))?
}

/// The size of the requests of a download whose configuration asks for `chunk_bytes`. Several are
/// held in memory at once.
fn range_chunk_bytes(chunk_bytes: u64) -> u64 {
    chunk_bytes.clamp(1024 * 1024, MAX_RANGE_CHUNK_BYTES)
}

async fn produce_http_range_chunks(
    client: &reqwest::Client,
    url: &str,
    expected_size: u64,
    cfg: DownloadConfig,
    tx: mpsc::Sender<Vec<u8>>,
) -> Result<(), StoreError> {
    // Verify remote size via HEAD before launching Range workers.
    let head = client
        .head(url)
        .send()
        .await
        .map_err(|e| StoreError::Custom(format!("HEAD {url} failed: {e}")))?;
    if !head.status().is_success() {
        return Err(StoreError::Custom(format!(
            "HEAD {url} returned HTTP {}",
            head.status()
        )));
    }
    if let Some(len_hdr) = head.headers().get(CONTENT_LENGTH)
        && let Ok(len_str) = len_hdr.to_str()
        && let Ok(remote_len) = len_str.parse::<u64>()
        && remote_len != expected_size
    {
        return Err(StoreError::Custom(format!(
            "remote Content-Length {remote_len} != manifest size {expected_size} for {url}"
        )));
    }

    if expected_size == 0 {
        return Ok(());
    }

    let chunk_size = range_chunk_bytes(cfg.chunk_bytes);
    let total_chunks = expected_size.div_ceil(chunk_size);
    let concurrency = cfg.concurrency.clamp(1, 32);
    // Hard cap on chunks simultaneously in-flight + buffered in `reorder` so a lagging
    // `next_idx` (e.g. retrying a transient CDN response) can never grow RAM unboundedly.
    let max_window_chunks = (concurrency * 4).max(concurrency + 2);

    let (done_tx, mut done_rx) = mpsc::channel::<
        Result<(u64, Vec<u8>, tokio::sync::OwnedSemaphorePermit), StoreError>,
    >(concurrency * 2);
    let net_sem = Arc::new(tokio::sync::Semaphore::new(concurrency));
    let window_sem = Arc::new(tokio::sync::Semaphore::new(max_window_chunks));
    let client_arc = Arc::new(client.clone());
    let url_arc = Arc::new(url.to_string());

    let scheduler = tokio::spawn(async move {
        for idx in 0..total_chunks {
            // Acquire window permit in strict ascending `idx` order BEFORE acquiring a network
            // permit so `next_idx` always holds a window slot (deadlock-free) while bounding
            // total buffered chunks to `<= max_window_chunks`.
            let Ok(window_permit) = window_sem.clone().acquire_owned().await else {
                break;
            };
            let Ok(net_permit) = net_sem.clone().acquire_owned().await else {
                break;
            };
            let start = idx * chunk_size;
            let end = ((idx + 1) * chunk_size).min(expected_size) - 1;
            let expected_len = (end - start + 1) as usize;
            let c = Arc::clone(&client_arc);
            let u = Arc::clone(&url_arc);
            let dtx = done_tx.clone();
            tokio::spawn(async move {
                let res =
                    fetch_range_with_retry(&c, &u, start, end, expected_len, expected_size).await;
                // Release network slot immediately after HTTP completes; keep `window_permit`
                // alive until `next_idx` drains this chunk from `reorder` into `tx`.
                drop(net_permit);
                let _ = dtx.send(res.map(|b| (idx, b, window_permit))).await;
            });
        }
    });

    let mut next_idx: u64 = 0;
    let mut reorder: HashMap<u64, (Vec<u8>, tokio::sync::OwnedSemaphorePermit)> = HashMap::new();
    while next_idx < total_chunks {
        let Some(item) = done_rx.recv().await else {
            scheduler.abort();
            return Err(StoreError::Custom(format!(
                "download of {url} terminated early at chunk {next_idx}/{total_chunks}"
            )));
        };
        let (idx, bytes, window_permit) = match item {
            Ok(triple) => triple,
            Err(err) => {
                scheduler.abort();
                return Err(err);
            }
        };
        reorder.insert(idx, (bytes, window_permit));
        while let Some((ready, permit)) = reorder.remove(&next_idx) {
            if tx.send(ready).await.is_err() {
                // The consumer failed, and its error is the one to report.
                drop(permit);
                scheduler.abort();
                return Ok(());
            }
            drop(permit);
            next_idx += 1;
        }
    }
    let _ = scheduler.await;
    Ok(())
}

/// Streams an HTTP response body into a `Vec<u8>` with a strict `max_bytes` ceiling.
///
/// Rejects before allocating if `Content-Length > max_bytes`, and aborts streaming immediately
/// if the server delivers more than `max_bytes` bytes (preventing OOM on misbehaving servers
/// or CDNs ignoring `Range` headers).
async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, StoreError> {
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        return Err(StoreError::Custom(format!(
            "{label}: Content-Length {cl} exceeds hard cap {max_bytes}"
        )));
    }
    let initial_cap = resp
        .content_length()
        .map(|cl| (cl as usize).min(max_bytes))
        .unwrap_or_else(|| max_bytes.min(64 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(part) = resp
        .chunk()
        .await
        .map_err(|e| StoreError::Custom(format!("{label}: body read error: {e}")))?
    {
        if buf.len().saturating_add(part.len()) > max_bytes {
            return Err(StoreError::Custom(format!(
                "{label}: response body exceeded hard cap {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&part);
    }
    Ok(buf)
}

async fn fetch_range_with_retry(
    client: &reqwest::Client,
    url: &str,
    start: u64,
    end: u64,
    expected_len: usize,
    total_size: u64,
) -> Result<Vec<u8>, StoreError> {
    let range_val = format!("bytes={start}-{end}");
    let expected_cr_prefix = format!("bytes {start}-{end}/");
    let single_chunk_object = start == 0 && (expected_len as u64) == total_size;
    let mut last_err = String::new();
    for attempt in 1..=MAX_CHUNK_RETRIES {
        match client.get(url).header(RANGE, &range_val).send().await {
            Ok(resp) => {
                let status = resp.status();
                let status_ok = if status == reqwest::StatusCode::PARTIAL_CONTENT {
                    // Fail-closed if a proxy sends a mismatched Content-Range slice.
                    if let Some(cr) = resp.headers().get(CONTENT_RANGE) {
                        match cr.to_str() {
                            Ok(s) if s.starts_with(&expected_cr_prefix) => true,
                            Ok(s) => {
                                last_err =
                                    format!("Content-Range mismatch for {range_val}: got {s:?}");
                                false
                            }
                            Err(_) => {
                                last_err = format!("non-ASCII Content-Range for {range_val}");
                                false
                            }
                        }
                    } else {
                        true
                    }
                } else if status == reqwest::StatusCode::OK && single_chunk_object {
                    true
                } else {
                    last_err = format!("HTTP {status} for {range_val}");
                    false
                };
                if status_ok {
                    // Pre-check Content-Length before streaming any bytes.
                    if let Some(cl) = resp.content_length()
                        && cl != expected_len as u64
                    {
                        last_err = format!(
                            "range {range_val} Content-Length {cl} != expected {expected_len}"
                        );
                    } else {
                        match read_bounded_body(resp, expected_len, &range_val).await {
                            Ok(bytes) if bytes.len() == expected_len => return Ok(bytes),
                            Ok(bytes) => {
                                last_err = format!(
                                    "range {range_val} returned {} bytes (expected {expected_len})",
                                    bytes.len()
                                );
                            }
                            Err(e) => last_err = format!("{e}"),
                        }
                    }
                }
            }
            Err(e) => last_err = format!("request error on {range_val}: {e}"),
        }
        warn!(attempt, url, range = %range_val, err = %last_err, "retrying HTTP Range chunk");
        let backoff_ms = (250u64.saturating_mul(1u64 << (attempt - 1).min(4))).min(3_000);
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
    }
    Err(StoreError::Custom(format!(
        "exhausted retries fetching {url} ({range_val}): {last_err}"
    )))
}

/// Statistics returned by [`extract_tar_stream_safe`].
#[derive(Debug, Clone, Copy, Default)]
pub struct TarExtractStats {
    pub files_extracted: u64,
    pub bytes_extracted: u64,
}

/// Most files an artifact may hold: 64 TiB of data at RocksDB's 64 MiB a file. Empty files compress
/// to almost nothing, so a cap on the bytes alone would let a small artifact create billions.
const MAX_TAR_FILES: u64 = 1 << 20;

/// Pure-Rust, fail-closed streaming POSIX ustar / GNU-longname / PAX tar extractor.
///
/// Rejects path traversal (`..`, absolute paths, prefixes, backslashes, NULs), symlinks,
/// hardlinks, device nodes, FIFOs, sparse files, truncated archives, any file `contents` does not
/// allow, files that are not all in one directory, and more than [`MAX_TAR_FILES`] of them. Every
/// file written, and every directory with one, is durable when this returns.
pub fn extract_tar_stream_safe<R: Read>(
    reader: R,
    dest_dir: &Path,
    contents: TarContents,
) -> Result<TarExtractStats, StoreError> {
    extract_tar_files(reader, dest_dir, contents, MAX_TAR_FILES)
}

fn extract_tar_files<R: Read>(
    mut reader: R,
    dest_dir: &Path,
    contents: TarContents,
    max_files: u64,
) -> Result<TarExtractStats, StoreError> {
    let mut header = [0u8; 512];
    let mut zero_blocks = 0u8;
    let mut pending_long_name: Option<String> = None;
    let mut pending_pax_path: Option<String> = None;
    let mut pending_pax_size: Option<u64> = None;
    let mut stats = TarExtractStats::default();
    let mut files_dir: Option<PathBuf> = None;

    loop {
        if !read_exact_or_eof(&mut reader, &mut header)? {
            if zero_blocks == 0 {
                return Err(StoreError::Custom(
                    "truncated tar stream (missing EOF zero blocks)".into(),
                ));
            }
            break;
        }
        if header.iter().all(|&b| b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;

        verify_tar_checksum(&header)?;
        let typeflag = header[156];
        let header_size = parse_tar_size(&header[124..136])?;
        // The size in a PAX header is the one of the file it comes before, not of another header
        // in between.
        let size = match typeflag {
            b'0' | 0 => pending_pax_size.take().unwrap_or(header_size),
            _ => header_size,
        };

        // Handle GNU LongName ('L') and POSIX PAX extended headers ('x', 'g').
        if typeflag == b'L' {
            if size > 64 * 1024 {
                return Err(StoreError::Custom("oversized GNU tar longname".into()));
            }
            let mut data = vec![0u8; size as usize];
            reader
                .read_exact(&mut data)
                .map_err(|e| StoreError::Custom(format!("truncated GNU longname: {e}")))?;
            skip_tar_padding(&mut reader, size)?;
            while data.last() == Some(&0) {
                data.pop();
            }
            pending_long_name = Some(
                String::from_utf8(data)
                    .map_err(|e| StoreError::Custom(format!("non-UTF8 tar longname: {e}")))?,
            );
            continue;
        }
        if typeflag == b'x' || typeflag == b'g' {
            if size > 1024 * 1024 {
                return Err(StoreError::Custom("oversized PAX header".into()));
            }
            let mut data = vec![0u8; size as usize];
            reader
                .read_exact(&mut data)
                .map_err(|e| StoreError::Custom(format!("truncated PAX header: {e}")))?;
            skip_tar_padding(&mut reader, size)?;
            if typeflag == b'x' {
                parse_pax_records(&data, &mut pending_pax_path, &mut pending_pax_size)?;
            } else {
                // A global header holds for every file after it.
                let (mut path, mut size) = (None, None);
                parse_pax_records(&data, &mut path, &mut size)?;
                if path.is_some() || size.is_some() {
                    return Err(StoreError::Custom(
                        "refusing a global PAX path or size".into(),
                    ));
                }
            }
            continue;
        }

        let raw_name = if let Some(p) = pending_pax_path.take() {
            pending_long_name = None;
            p
        } else if let Some(l) = pending_long_name.take() {
            l
        } else {
            extract_ustar_name(&header)?
        };

        match typeflag {
            b'5' => {
                // Directory. Made once a file goes in it.
                sanitize_tar_entry_path(&raw_name, true)?;
                pending_pax_size = None;
                skip_tar_bytes(&mut reader, size)?;
                skip_tar_padding(&mut reader, size)?;
            }
            b'0' | 0 => {
                // Regular file.
                let rel = sanitize_tar_entry_path(&raw_name, false)?.ok_or_else(|| {
                    StoreError::Custom(format!("tar regular file has empty path {raw_name:?}"))
                })?;
                if !contents.allows(&rel) {
                    return Err(StoreError::Custom(format!(
                        "refusing tar entry {raw_name:?}, which does not belong in a {contents:?} \
                         artifact"
                    )));
                }
                if stats.files_extracted >= max_files {
                    return Err(StoreError::Custom(format!(
                        "refusing tar with more than {max_files} files"
                    )));
                }
                let out_path = dest_dir.join(&rel);
                let parent = out_path.parent().unwrap_or(dest_dir);
                match &files_dir {
                    None => {
                        create_dir_all(parent)?;
                        files_dir = Some(parent.to_path_buf());
                    }
                    Some(files_dir) if files_dir != parent => {
                        return Err(StoreError::Custom(format!(
                            "refusing tar entry {raw_name:?}, which is not beside the others"
                        )));
                    }
                    Some(_) => {}
                }
                let mut entry = (&mut reader).take(size);
                write_synced(&mut entry, &out_path)?;
                if entry.limit() > 0 {
                    return Err(StoreError::Custom(format!(
                        "truncated tar entry {raw_name:?}: {} bytes missing",
                        entry.limit()
                    )));
                }
                skip_tar_padding(&mut reader, size)?;
                stats.files_extracted += 1;
                stats.bytes_extracted = stats.bytes_extracted.saturating_add(size);
            }
            other => {
                return Err(StoreError::Custom(format!(
                    "refusing unsupported or unsafe tar entry type '{}' (0x{:02x}) for {raw_name:?}",
                    other as char, other
                )));
            }
        }
    }

    if let Some(files_dir) = &files_dir {
        sync_dir(files_dir)?;
    }
    sync_dir(dest_dir)?;
    Ok(stats)
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<bool, StoreError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = reader
            .read(&mut buf[filled..])
            .map_err(|e| StoreError::Custom(format!("tar read error: {e}")))?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(StoreError::Custom("truncated 512-byte tar header".into()));
        }
        filled += n;
    }
    Ok(true)
}

fn verify_tar_checksum(header: &[u8; 512]) -> Result<(), StoreError> {
    let stored = parse_tar_octal(&header[148..156])?;
    let mut sum: u64 = 0;
    for (i, &b) in header.iter().enumerate() {
        sum += if (148..156).contains(&i) {
            u64::from(b' ')
        } else {
            u64::from(b)
        };
    }
    if sum != stored {
        return Err(StoreError::Custom(format!(
            "tar header checksum mismatch: stored {stored}, computed {sum}"
        )));
    }
    Ok(())
}

fn parse_tar_octal(field: &[u8]) -> Result<u64, StoreError> {
    let s = std::str::from_utf8(field)
        .map_err(|_| StoreError::Custom("non-UTF8 tar octal field".into()))?
        .trim_matches(|c: char| c == '\0' || c == ' ');
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8)
        .map_err(|e| StoreError::Custom(format!("invalid tar octal {s:?}: {e}")))
}

fn parse_tar_size(field: &[u8]) -> Result<u64, StoreError> {
    // Support GNU base-256 high-bit encoding for >8 GiB files as well as standard octal.
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        let mut val: u64 = 0;
        for (i, &b) in field.iter().enumerate() {
            let byte = if i == 0 { b & 0x7f } else { b };
            val = val
                .checked_mul(256)
                .ok_or_else(|| StoreError::Custom("tar base-256 size overflow".into()))?
                | u64::from(byte);
        }
        return Ok(val);
    }
    parse_tar_octal(field)
}

fn extract_ustar_name(header: &[u8; 512]) -> Result<String, StoreError> {
    let name_bytes = &header[0..100];
    let name_end = name_bytes.iter().position(|&b| b == 0).unwrap_or(100);
    let name = std::str::from_utf8(&name_bytes[..name_end])
        .map_err(|e| StoreError::Custom(format!("non-UTF8 tar name: {e}")))?;
    let prefix_bytes = &header[345..500];
    let prefix_end = prefix_bytes.iter().position(|&b| b == 0).unwrap_or(155);
    let prefix = std::str::from_utf8(&prefix_bytes[..prefix_end])
        .map_err(|e| StoreError::Custom(format!("non-UTF8 tar prefix: {e}")))?;
    if prefix.is_empty() {
        Ok(name.to_string())
    } else {
        Ok(format!("{prefix}/{name}"))
    }
}

fn parse_pax_records(
    data: &[u8],
    path_out: &mut Option<String>,
    size_out: &mut Option<u64>,
) -> Result<(), StoreError> {
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(sp) = data[pos..].iter().position(|&b| b == b' ') else {
            break;
        };
        let len_str = std::str::from_utf8(&data[pos..pos + sp])
            .map_err(|_| StoreError::Custom("invalid PAX length".into()))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| StoreError::Custom(format!("invalid PAX length {len_str:?}")))?;
        // The length counts its own digits and the space after them.
        let body = pos
            .checked_add(rec_len)
            .and_then(|end| data.get(pos + sp + 1..end))
            .filter(|body| !body.is_empty())
            .ok_or_else(|| StoreError::Custom("malformed PAX record length".into()))?;
        let body = body.strip_suffix(b"\n").unwrap_or(body);
        if let Some(eq) = body.iter().position(|&b| b == b'=') {
            let k = &body[..eq];
            let v = &body[eq + 1..];
            if k == b"path" {
                *path_out = Some(
                    String::from_utf8(v.to_vec())
                        .map_err(|_| StoreError::Custom("non-UTF8 PAX path".into()))?,
                );
            } else if k == b"size" {
                let s = std::str::from_utf8(v)
                    .map_err(|_| StoreError::Custom("non-UTF8 PAX size".into()))?;
                *size_out = Some(
                    s.parse::<u64>()
                        .map_err(|_| StoreError::Custom(format!("invalid PAX size {s:?}")))?,
                );
            } else if k.starts_with(b"GNU.sparse.") {
                // Such a file has the type of a regular one, and its data lacks the holes.
                return Err(StoreError::Custom("refusing sparse PAX tar entry".into()));
            }
        }
        pos += rec_len;
    }
    Ok(())
}

fn sanitize_tar_entry_path(raw: &str, is_dir: bool) -> Result<Option<PathBuf>, StoreError> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err(StoreError::Custom(format!(
            "refusing unsafe tar entry path {raw:?}"
        )));
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return if is_dir {
            Ok(None)
        } else {
            Err(StoreError::Custom(format!(
                "refusing empty tar file path {raw:?}"
            )))
        };
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err(StoreError::Custom(format!(
            "refusing absolute tar path {raw:?}"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => clean.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(StoreError::Custom(format!(
                    "refusing path-traversal tar entry {raw:?}"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return if is_dir {
            Ok(None)
        } else {
            Err(StoreError::Custom(format!(
                "refusing empty normalized tar file path {raw:?}"
            )))
        };
    }
    Ok(Some(clean))
}

fn skip_tar_bytes<R: Read>(reader: &mut R, mut n: u64) -> Result<(), StoreError> {
    let mut discard = [0u8; 4096];
    while n > 0 {
        let want = (n as usize).min(discard.len());
        reader
            .read_exact(&mut discard[..want])
            .map_err(|e| StoreError::Custom(format!("truncated tar payload: {e}")))?;
        n -= want as u64;
    }
    Ok(())
}

fn skip_tar_padding<R: Read>(reader: &mut R, size: u64) -> Result<(), StoreError> {
    let rem = size % 512;
    if rem != 0 {
        skip_tar_bytes(reader, 512 - rem)?;
    }
    Ok(())
}

/// Exports a compact, consistent RocksDB bootstrap sidecar (`HEADERS` `0..=target_block`,
/// `CANONICAL_BLOCK_HASHES`, `BLOCK_NUMBERS`, genesis and tail `BODIES`, tail `RECEIPTS_V3`,
/// legacy `ACCOUNT_CODES`, and exact `CHAIN_DATA`/`MISC_VALUES`) from `source_datadir` (opened strictly read-only) into
/// `output_dir`.
///
/// Verifies:
/// 1. Block `0` header exists and matches `expected_genesis_hash`.
/// 2. Target block `target_block` header exists and matches `expected_block_hash` and
///    `expected_state_root` (if provided).
/// 3. Every canonical block `0..=target_block` has its header, with the hash and the number it is
///    stored under (zero gaps).
/// 4. Each of them has the one before it as its parent.
/// 5. Every block of the tail windows has its body and its receipts.
/// 6. All of that is in the files of `output_dir`, before the metadata that makes it a bootstrap.
#[allow(clippy::too_many_arguments)]
pub fn export_bootstrap_sidecar(
    source_datadir: &Path,
    output_dir: &Path,
    network: &str,
    chain_config: &ChainConfig,
    expected_genesis_hash: H256,
    target_block: BlockNumber,
    expected_block_hash: Option<H256>,
    expected_state_root: Option<H256>,
) -> Result<BootstrapMeta, StoreError> {
    if output_dir.exists()
        && fs::read_dir(output_dir)
            .map_err(|e| {
                StoreError::Custom(format!("failed to inspect {}: {e}", output_dir.display()))
            })?
            .next()
            .is_some()
    {
        return Err(StoreError::Custom(format!(
            "refusing to export bootstrap into non-empty directory {}",
            output_dir.display()
        )));
    }
    fs::create_dir_all(output_dir).map_err(|e| {
        StoreError::Custom(format!("failed to create {}: {e}", output_dir.display()))
    })?;

    // Open source main RocksDB strictly read-only (safe even while a live node runs!).
    let existing_cfs = DB::list_cf(&Options::default(), source_datadir).map_err(rocksdb_error)?;
    let ro_descriptors = existing_cfs
        .iter()
        .map(|name| ColumnFamilyDescriptor::new(name, Options::default()));
    let src = DB::open_cf_descriptors_read_only(
        &Options::default(),
        source_datadir,
        ro_descriptors,
        false,
    )
    .map_err(rocksdb_error)?;

    let src_cf = |name: &str| {
        src.cf_handle(name)
            .ok_or_else(|| StoreError::Custom(format!("source DB missing column family {name}")))
    };

    // Create clean destination RocksDB with all standard Ethrex tables so `Store::open` works
    // identically to a fresh node.
    let mut dst_opts = Options::default();
    dst_opts.create_if_missing(true);
    dst_opts.create_missing_column_families(true);
    dst_opts.set_compression_type(rocksdb::DBCompressionType::Zstd);
    dst_opts.set_max_background_jobs(4);
    let dst_cf_names: Vec<&str> = existing_cfs
        .iter()
        .map(String::as_str)
        .filter(|n| *n != "default")
        .collect();
    let mut dst_descriptors = vec![ColumnFamilyDescriptor::new("default", Options::default())];
    for &name in &dst_cf_names {
        let mut cf_opts = Options::default();
        cf_opts.set_compression_type(rocksdb::DBCompressionType::Zstd);
        dst_descriptors.push(ColumnFamilyDescriptor::new(name, cf_opts));
    }
    let dst =
        DB::open_cf_descriptors(&dst_opts, output_dir, dst_descriptors).map_err(rocksdb_error)?;
    let dst_cf = |name: &str| {
        dst.cf_handle(name)
            .ok_or_else(|| StoreError::Custom(format!("bootstrap DB missing column family {name}")))
    };

    let src_canon = src_cf(CANONICAL_BLOCK_HASHES)?;
    let src_headers = src_cf(HEADERS)?;
    let dst_canon = dst_cf(CANONICAL_BLOCK_HASHES)?;
    let dst_numbers = dst_cf(BLOCK_NUMBERS)?;
    let dst_headers = dst_cf(HEADERS)?;

    let body_tail_start = tail_start(target_block, BOOTSTRAP_BODY_TAIL_BLOCKS);
    let receipt_tail_start = tail_start(target_block, BOOTSTRAP_RECEIPT_TAIL_BLOCKS);

    let mut batch = WriteBatch::default();
    let mut headers_exported = 0u64;
    let mut tail_headers: Vec<BlockHeader> =
        Vec::with_capacity(usize::try_from(BOOTSTRAP_BODY_TAIL_BLOCKS).unwrap_or(256));
    let mut target_header_verified: Option<(H256, H256)> = None;
    let mut parent_hash = H256::zero();
    let mut started = Instant::now();

    let mut write_opts = WriteOptions::default();
    write_opts.disable_wal(true);

    for block_num in 0..=target_block {
        let num_key = block_num.to_le_bytes();
        let hash_rlp = src
            .get_cf(src_canon, num_key)
            .map_err(rocksdb_error)?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "source DB missing CANONICAL_BLOCK_HASHES entry at block {block_num}"
                ))
            })?;
        let header_rlp = src
            .get_cf(src_headers, &hash_rlp)
            .map_err(rocksdb_error)?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "source DB missing HEADERS entry for canonical block {block_num}"
                ))
            })?;

        let hdr = BlockHeader::decode(&header_rlp)?;
        let hash = H256::decode(&hash_rlp)?;
        if hdr.hash() != hash || hdr.number != block_num {
            return Err(StoreError::Custom(format!(
                "source DB has header {:#x} of block {} for canonical block {block_num} ({hash:#x})",
                hdr.hash(),
                hdr.number
            )));
        }
        if block_num > 0 && hdr.parent_hash != parent_hash {
            return Err(StoreError::Custom(format!(
                "broken canonical parent chain between blocks {} and {block_num}",
                block_num - 1
            )));
        }
        parent_hash = hash;

        if block_num == 0 {
            if hash != expected_genesis_hash {
                return Err(StoreError::Custom(format!(
                    "source genesis hash {hash:#x} != expected {expected_genesis_hash:#x}"
                )));
            }
            // The genesis block is served whatever else is pruned.
            let body = match read_body_from_source(&src, 0, expected_genesis_hash, &hash_rlp)? {
                Some(body) => body,
                None => empty_body_of(&hdr)?.encode_to_vec(),
            };
            check_body(&hdr, &BlockBody::decode(&body)?)?;
            batch.put_cf(dst_cf(BODIES)?, &hash_rlp, &body);
        }
        if block_num >= body_tail_start {
            if block_num == target_block {
                if let Some(exp_h) = expected_block_hash
                    && hash != exp_h
                {
                    return Err(StoreError::Custom(format!(
                        "source block {target_block} hash {hash:#x} != expected {exp_h:#x}"
                    )));
                }
                if let Some(exp_r) = expected_state_root
                    && hdr.state_root != exp_r
                {
                    return Err(StoreError::Custom(format!(
                        "source block {target_block} state_root {:#x} != expected {exp_r:#x}",
                        hdr.state_root
                    )));
                }
                target_header_verified = Some((hash, hdr.state_root));
            }
            tail_headers.push(hdr);
        }

        batch.put_cf(dst_canon, num_key, &hash_rlp);
        batch.put_cf(dst_numbers, &hash_rlp, num_key);
        batch.put_cf(dst_headers, &hash_rlp, &header_rlp);
        headers_exported += 1;

        if headers_exported.is_multiple_of(50_000) {
            dst.write_opt(std::mem::take(&mut batch), &write_opts)
                .map_err(rocksdb_error)?;
            if started.elapsed() >= Duration::from_secs(5) {
                info!(
                    block = block_num,
                    target = target_block,
                    pct = format_args!(
                        "{:.1}%",
                        (block_num as f64 / target_block.max(1) as f64) * 100.0
                    ),
                    "bootstrap header export progress"
                );
                started = Instant::now();
            }
        }
    }
    if !batch.is_empty() {
        dst.write_opt(std::mem::take(&mut batch), &write_opts)
            .map_err(rocksdb_error)?;
    }

    let (block_hash, state_root) = target_header_verified
        .ok_or_else(|| StoreError::Custom("failed to verify target header".into()))?;

    // Export tail bodies (`body_tail_start..=target_block`), supporting both `BODIES` and packed `BODIES_V2`.
    let dst_bodies = dst_cf(BODIES)?;
    let mut bodies_exported = 0u64;
    for hdr in &tail_headers {
        let h = hdr.hash();
        let h_rlp = h.encode_to_vec();
        // The sidecar claims every body from its floor on, so a missing one fails the export. The
        // header alone gives the body of a block that holds nothing.
        let body_bytes = match read_body_from_source(&src, hdr.number, h, &h_rlp)? {
            Some(body) => body,
            None => empty_body_of(hdr)?.encode_to_vec(),
        };
        check_body(hdr, &BlockBody::decode(&body_bytes)?)?;
        batch.put_cf(dst_bodies, &h_rlp, &body_bytes);
        bodies_exported += 1;
    }

    // Export tail receipts (`receipt_tail_start..=target_block`), supporting `RECEIPTS_V3` and `RECEIPTS_V4`.
    let dst_r3 = dst_cf(RECEIPTS_V3)?;
    let mut receipts_exported = 0u64;
    for hdr in tail_headers
        .iter()
        .filter(|h| h.number >= receipt_tail_start)
    {
        let h = hdr.hash();
        match read_receipts_v3_from_source(&src, hdr.number, h)? {
            Some(r3_bytes) => {
                check_receipts(hdr, &decode_block_receipts(&r3_bytes)?)?;
                batch.put_cf(dst_r3, h.as_bytes(), &r3_bytes);
                receipts_exported += 1;
            }
            // No row is written for a block without receipts.
            None if hdr.receipts_root == *EMPTY_TRIE_HASH => {}
            None => {
                return Err(StoreError::Custom(format!(
                    "source DB has no receipts for block {}, which has some",
                    hdr.number
                )));
            }
        }
    }
    if !batch.is_empty() {
        dst.write_opt(std::mem::take(&mut batch), &write_opts)
            .map_err(rocksdb_error)?;
    }

    // Copy any legacy RocksDB `ACCOUNT_CODES` + `ACCOUNT_CODE_METADATA` so zero contract code is missing.
    let mut legacy_codes_exported = 0u64;
    if let (Some(src_codes), Ok(dst_codes)) = (src.cf_handle(ACCOUNT_CODES), dst_cf(ACCOUNT_CODES))
    {
        let mut ro = ReadOptions::default();
        ro.fill_cache(false);
        let mut it = src.raw_iterator_cf_opt(src_codes, ro);
        it.seek_to_first();
        while it.valid() {
            if let (Some(k), Some(v)) = (it.key(), it.value()) {
                batch.put_cf(dst_codes, k, v);
                legacy_codes_exported += 1;
                if legacy_codes_exported.is_multiple_of(10_000) {
                    dst.write_opt(std::mem::take(&mut batch), &write_opts)
                        .map_err(rocksdb_error)?;
                }
            }
            it.next();
        }
        it.status().map_err(rocksdb_error)?;
        if !batch.is_empty() {
            dst.write_opt(std::mem::take(&mut batch), &write_opts)
                .map_err(rocksdb_error)?;
        }
    }
    if let (Some(src_meta), Ok(dst_meta)) = (
        src.cf_handle(ACCOUNT_CODE_METADATA),
        dst_cf(ACCOUNT_CODE_METADATA),
    ) {
        let mut ro = ReadOptions::default();
        ro.fill_cache(false);
        let mut it = src.raw_iterator_cf_opt(src_meta, ro);
        it.seek_to_first();
        let mut n = 0u64;
        while it.valid() {
            if let (Some(k), Some(v)) = (it.key(), it.value()) {
                batch.put_cf(dst_meta, k, v);
                n += 1;
                if n.is_multiple_of(50_000) {
                    dst.write_opt(std::mem::take(&mut batch), &write_opts)
                        .map_err(rocksdb_error)?;
                }
            }
            it.next();
        }
        it.status().map_err(rocksdb_error)?;
        if !batch.is_empty() {
            dst.write_opt(std::mem::take(&mut batch), &write_opts)
                .map_err(rocksdb_error)?;
        }
    }

    // Write exact consistent `CHAIN_DATA` & `MISC_VALUES` bound to `target_block`.
    let dst_chain = dst_cf(CHAIN_DATA)?;
    let dst_misc = dst_cf(MISC_VALUES)?;
    let chain_cfg_json = serde_json::to_vec(chain_config)
        .map_err(|e| StoreError::Custom(format!("failed to serialize chain config: {e}")))?;
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::ChainConfig),
        chain_cfg_json,
    );
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::EarliestBlockNumber),
        body_tail_start.to_le_bytes(),
    );
    // The receipts start higher than the bodies, and readers have to know.
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::BodyFloor),
        body_tail_start.to_le_bytes(),
    );
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::ReceiptFloor),
        receipt_tail_start.to_le_bytes(),
    );
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::FinalizedBlockNumber),
        target_block.to_le_bytes(),
    );
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::SafeBlockNumber),
        target_block.to_le_bytes(),
    );
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::LatestBlockNumber),
        target_block.to_le_bytes(),
    );
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::TxIndexFloor),
        target_block.saturating_add(1).to_le_bytes(),
    );
    batch.put_cf(
        dst_chain,
        chain_data_key(ChainDataIndex::HistoryBoundsReconciled),
        1u64.to_le_bytes(),
    );
    batch.put_cf(dst_misc, FLUSHED_UPTO_KEY, target_block.to_le_bytes());

    if let Some(src_misc) = src.cf_handle(MISC_VALUES)
        && let Some(genesis_slots) = src
            .get_cf(src_misc, GENESIS_STORAGE_SLOTS_KEY)
            .map_err(rocksdb_error)?
    {
        batch.put_cf(dst_misc, GENESIS_STORAGE_SLOTS_KEY, genesis_slots);
    }

    let mut sync_opts = WriteOptions::default();
    sync_opts.set_sync(true);
    dst.write_opt(batch, &sync_opts).map_err(rocksdb_error)?;
    let meta = BootstrapMeta {
        version: 1,
        network: network.to_string(),
        chain_id: chain_config.chain_id,
        from_block: 0,
        to_block: target_block,
        genesis_hash: expected_genesis_hash,
        block_hash,
        state_root,
        headers_exported,
        bodies_exported,
        receipts_exported,
        legacy_codes_exported,
    };
    finish_bootstrap(
        dst,
        &dst_cf_names,
        output_dir,
        source_datadir,
        &tail_headers,
        receipt_tail_start,
        &meta,
    )?;
    Ok(meta)
}

/// Puts `tables` of the exported database `dst` on disk, checks what its files hold, and only then writes the
/// metadata next to it: `meta`, and that of the database it was exported from.
fn finish_bootstrap(
    dst: DB,
    tables: &[&str],
    output_dir: &Path,
    source_datadir: &Path,
    tail_headers: &[BlockHeader],
    receipt_tail_start: BlockNumber,
    meta: &BootstrapMeta,
) -> Result<(), StoreError> {
    dst.flush_wal(true).map_err(rocksdb_error)?;
    // Most rows were written without the log: until they are flushed, they are only in memory.
    for name in tables {
        let cf = dst
            .cf_handle(name)
            .ok_or_else(|| StoreError::Custom(format!("bootstrap DB missing table {name}")))?;
        dst.flush_cf(cf).map_err(|error| {
            StoreError::Custom(format!("failed to flush bootstrap table {name}: {error}"))
        })?;
    }
    drop(dst);
    check_bootstrap_files(output_dir, tail_headers, receipt_tail_start, meta)?;

    // Copy `metadata.json` (`STORE_SCHEMA_VERSION`) from source so `Store::open` recognizes the
    // exact schema version without treating the bootstrap as an unversioned legacy database.
    let src_meta_file = source_datadir.join("metadata.json");
    if !src_meta_file.is_file() {
        return Err(StoreError::Custom(format!(
            "source datadir {} is missing metadata.json",
            source_datadir.display()
        )));
    }
    let store_meta = fs::read(&src_meta_file).map_err(|e| io_error("read", &src_meta_file, e))?;
    write_durably(output_dir, "metadata.json", &store_meta)?;

    let meta_json = serde_json::to_vec_pretty(meta)
        .map_err(|e| StoreError::Custom(format!("failed to serialize bootstrap meta: {e}")))?;
    write_durably(output_dir, BOOTSTRAP_META_FILE, &meta_json)
}

/// Reads the exported database in `dir` back from its files, and fails unless it holds the first
/// and the last block of `meta`, and the body and the receipts of every block that must have them.
fn check_bootstrap_files(
    dir: &Path,
    tail_headers: &[BlockHeader],
    receipt_tail_start: BlockNumber,
    meta: &BootstrapMeta,
) -> Result<(), StoreError> {
    let tables = DB::list_cf(&Options::default(), dir).map_err(rocksdb_error)?;
    let db = DB::open_cf_for_read_only(&Options::default(), dir, &tables, false)
        .map_err(rocksdb_error)?;
    let read = |table: &str, key: &[u8], what: &str, number: BlockNumber| {
        let cf = db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("bootstrap DB missing table {table}")))?;
        db.get_cf(cf, key)
            .map_err(rocksdb_error)?
            .filter(|row| !row.is_empty())
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "the exported bootstrap lacks the {what} of block {number}"
                ))
            })
    };
    for (number, hash) in [(0, meta.genesis_hash), (meta.to_block, meta.block_hash)] {
        let key = hash.encode_to_vec();
        let canonical = read(
            CANONICAL_BLOCK_HASHES,
            &number.to_le_bytes(),
            "canonical hash",
            number,
        )?;
        let header = BlockHeader::decode(&read(HEADERS, &key, "header", number)?)?;
        if canonical != key || header.number != number || header.hash() != hash {
            return Err(StoreError::Custom(format!(
                "the exported bootstrap has another block {number} than {hash:#x}"
            )));
        }
        read(BODIES, &key, "body", number)?;
    }
    for header in tail_headers {
        let (number, hash) = (header.number, header.hash());
        let body = read(BODIES, &hash.encode_to_vec(), "body", number)?;
        let body = BlockBody::decode(&body)?;
        if body.transactions.is_empty() && header.transactions_root != *EMPTY_TRIE_HASH {
            return Err(StoreError::Custom(format!(
                "the exported bootstrap lacks the transactions of block {number}"
            )));
        }
        if number >= receipt_tail_start && header.receipts_root != *EMPTY_TRIE_HASH {
            read(RECEIPTS_V3, hash.as_bytes(), "receipts", number)?;
        }
    }
    Ok(())
}

/// The first of the last `blocks` blocks up to `target_block`.
fn tail_start(target_block: BlockNumber, blocks: u64) -> BlockNumber {
    target_block.saturating_sub(blocks - 1)
}

/// Fails unless `header` commits to `body`: its transactions, its ommers and its withdrawals.
fn check_body(header: &BlockHeader, body: &BlockBody) -> Result<(), StoreError> {
    validate_historical_block_body(header, body, &NativeCrypto).map_err(|error| {
        StoreError::Custom(format!(
            "the body of block {} is not the one of its header: {error}",
            header.number
        ))
    })
}

/// Fails unless `header` commits to `receipts`.
fn check_receipts(header: &BlockHeader, receipts: &[Receipt]) -> Result<(), StoreError> {
    let root = compute_receipts_root(receipts, &NativeCrypto);
    if root != header.receipts_root {
        return Err(StoreError::Custom(format!(
            "the receipts of block {} are not those of its header: their root is {root:#x}, not \
             {:#x}",
            header.number, header.receipts_root
        )));
    }
    Ok(())
}

/// Checks the bodies and the receipts that a bootstrap brings, those of its last blocks and the
/// genesis body, against the headers in `store`, which the caller has checked.
///
/// Its last blocks are counted from `target_block`, not from the floors in `store`: a restore that is
/// resumed may have lowered those to the start of its chain history, which has a check of its own.
async fn check_restored_tail(store: &Store, target_block: BlockNumber) -> Result<(), StoreError> {
    let lacks = |what: &str, number: BlockNumber| {
        StoreError::Custom(format!(
            "the restored database lacks the {what} of block {number}"
        ))
    };
    let bodies_from = tail_start(target_block, BOOTSTRAP_BODY_TAIL_BLOCKS);
    let receipts_from = tail_start(target_block, BOOTSTRAP_RECEIPT_TAIL_BLOCKS);
    for number in std::iter::once(0).chain(bodies_from.max(1)..=target_block) {
        let header = store
            .get_block_header(number)?
            .ok_or_else(|| lacks("header", number))?;
        match store.get_block_body(number).await? {
            Some(body) => check_body(&header, &body)?,
            // Snapshots published before the genesis body was part of them.
            None if number == 0 => {}
            None => return Err(lacks("body", number)),
        }
        if number >= receipts_from {
            check_receipts(
                &header,
                &store.get_receipts_for_block(&header.hash()).await?,
            )?;
        }
    }
    Ok(())
}

/// The body of a block whose header says that it holds nothing, as a genesis block does.
fn empty_body_of(header: &BlockHeader) -> Result<BlockBody, StoreError> {
    if header.transactions_root != *EMPTY_TRIE_HASH
        || header.ommers_hash != *DEFAULT_OMMERS_HASH
        || header
            .withdrawals_root
            .is_some_and(|root| root != *EMPTY_TRIE_HASH)
    {
        return Err(StoreError::Custom(format!(
            "source DB has no body for block {}, which is not empty",
            header.number
        )));
    }
    Ok(BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        withdrawals: header.withdrawals_root.map(|_| Vec::new()),
    })
}

fn read_body_from_source(
    src: &DB,
    block_number: BlockNumber,
    block_hash: H256,
    hash_rlp: &[u8],
) -> Result<Option<Vec<u8>>, StoreError> {
    if let Some(cf) = src.cf_handle(BODIES_V2) {
        let chunk_key = (block_number / PACKED_CHUNK_BLOCKS).to_be_bytes();
        if let Some(packed) = src.get_cf(cf, chunk_key).map_err(rocksdb_error)?
            && let Some(payload) = unpack_chunk_entry(&packed, block_hash)?
        {
            return Ok(Some(payload));
        }
    }
    if let Some(cf) = src.cf_handle(BODIES)
        && let Some(raw) = src.get_cf(cf, hash_rlp).map_err(rocksdb_error)?
    {
        return Ok(Some(raw));
    }
    Ok(None)
}

fn read_receipts_v3_from_source(
    src: &DB,
    block_number: BlockNumber,
    block_hash: H256,
) -> Result<Option<Vec<u8>>, StoreError> {
    if let Some(cf) = src.cf_handle(RECEIPTS_V4) {
        let chunk_key = (block_number / PACKED_CHUNK_BLOCKS).to_be_bytes();
        if let Some(packed) = src.get_cf(cf, chunk_key).map_err(rocksdb_error)?
            && let Some(payload) = unpack_chunk_entry(&packed, block_hash)?
        {
            return Ok(if payload.is_empty() {
                None
            } else {
                Some(payload)
            });
        }
    }
    if let Some(cf) = src.cf_handle(RECEIPTS_V3)
        && let Some(raw) = src
            .get_cf(cf, block_hash.as_bytes())
            .map_err(rocksdb_error)?
    {
        return Ok(Some(raw));
    }
    Ok(None)
}

/// Decodes a `BODIES_V2` / `RECEIPTS_V4` packed chunk (`0x01 || count:u16 || (hash:32B || len:u32)* || payloads`)
/// returning the raw entry bytes for `target_hash` if present.
fn unpack_chunk_entry(packed: &[u8], target_hash: H256) -> Result<Option<Vec<u8>>, StoreError> {
    if packed.len() < 3 || packed[0] != 0x01 {
        return Err(StoreError::Custom("malformed packed chunk header".into()));
    }
    let count = usize::from(u16::from_be_bytes([packed[1], packed[2]]));
    let table_end = 3usize
        .checked_add(
            count
                .checked_mul(36)
                .ok_or_else(|| StoreError::Custom("packed chunk index overflow".into()))?,
        )
        .ok_or_else(|| StoreError::Custom("packed chunk table overflow".into()))?;
    if table_end > packed.len() {
        return Err(StoreError::Custom(
            "truncated packed chunk entry table".into(),
        ));
    }
    let mut payload_offset = table_end;
    for i in 0..count {
        let entry_off = 3 + i * 36;
        let hash = H256::from_slice(&packed[entry_off..entry_off + 32]);
        let len = u32::from_be_bytes(
            packed[entry_off + 32..entry_off + 36]
                .try_into()
                .expect("4 bytes"),
        ) as usize;
        let payload_end = payload_offset
            .checked_add(len)
            .ok_or_else(|| StoreError::Custom("packed chunk payload overflow".into()))?;
        if payload_end > packed.len() {
            return Err(StoreError::Custom("truncated packed chunk payload".into()));
        }
        if hash == target_hash {
            return Ok(Some(packed[payload_offset..payload_end].to_vec()));
        }
        payload_offset = payload_end;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn sanitize_tar_entry_path_rejects_traversal_and_absolute() {
        assert!(sanitize_tar_entry_path("/etc/passwd", false).is_err());
        assert!(sanitize_tar_entry_path("../escape.sst", false).is_err());
        assert!(sanitize_tar_entry_path("a/../../escape", false).is_err());
        assert!(sanitize_tar_entry_path("a\\b", false).is_err());
        assert!(sanitize_tar_entry_path("a\0b", false).is_err());
        assert_eq!(
            sanitize_tar_entry_path("./000001.sst", false).expect("valid"),
            Some(PathBuf::from("000001.sst"))
        );
        assert_eq!(sanitize_tar_entry_path("./", true).expect("root dir"), None);
    }

    /// A record whose length does not reach past its own digits, or past any address, SHALL be
    /// refused, wherever in the header it comes.
    #[test]
    fn a_tar_of_too_many_files_is_refused() {
        let files: Vec<_> = (1..=3).map(|n| format!("archive/{n:06}.sst")).collect();
        let files: Vec<(&str, &[u8])> = files.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let tar = tar_of(&files);
        let extract = |max_files| {
            let dir = tempfile::tempdir().expect("tempdir");
            let contents = TarContents::Archive;
            let stats = extract_tar_files(&tar[..], dir.path(), contents, max_files)?;
            let written = fs::read_dir(dir.path().join("archive"))
                .expect("files")
                .count();
            Ok::<_, StoreError>((stats.files_extracted, written))
        };
        assert_eq!(extract(3).expect("as many as allowed"), (3, 3));
        let error = extract(2).expect_err("one more than allowed").to_string();
        assert!(error.contains("more than 2 files"), "{error}");
    }

    /// Every version of the PAX sparse format gives a file the type of a regular one.
    #[test]
    fn sparse_pax_records_are_refused() {
        let parse = |records: &[u8]| parse_pax_records(records, &mut None, &mut None);
        parse(b"20 mtime=1700000000\n").expect("another record");
        for record in [
            &b"24 GNU.sparse.realsize=9\n"[..],
            b"22 GNU.sparse.major=1\n",
        ] {
            let error = parse(record).expect_err("a sparse file").to_string();
            assert!(error.contains("sparse"), "{error}");
        }
    }

    #[test]
    fn pax_records_of_impossible_lengths_are_refused() {
        let parse = |data: &[u8]| {
            let (mut path, mut size) = (None, None);
            parse_pax_records(data, &mut path, &mut size).map(|()| (path, size))
        };
        let valid = b"10 path=a\n12 size=512\n";
        assert_eq!(
            parse(valid).expect("valid records"),
            (Some("a".to_string()), Some(512))
        );
        for bad in [
            "1 ",
            "2 ",
            "0 path=a\n",
            "18446744073709551615 path=a\n",
            "18446744073709551616 path=a\n",
            "99 path=a\n",
        ] {
            assert!(parse(bad.as_bytes()).is_err(), "{bad:?} alone");
            let after_a_valid_one = [valid.as_slice(), bad.as_bytes()].concat();
            assert!(parse(&after_a_valid_one).is_err(), "{bad:?} after another");
        }
    }

    /// The size in a PAX header SHALL be the one of the next file, whatever other headers come
    /// between them, and never the one of a header, a directory or a later file.
    #[test]
    fn a_pax_size_belongs_to_the_next_file() {
        let long_name = format!("archive/{}.sst", "0".repeat(120));
        let extract = |entries: &[(u8, &str, &[u8], usize)]| {
            let dir = tempfile::tempdir().expect("tempdir");
            let tar = tar_of_entries(entries);
            extract_tar_files(&tar[..], dir.path(), TarContents::Archive, 10)?;
            let read = |name: &str| fs::read(dir.path().join(name)).ok();
            Ok::<_, StoreError>((read(&long_name), read("archive/000001.sst")))
        };
        let file = ("archive/000001.sst", &b"seven b"[..]);
        let name = long_name.as_bytes();
        // Files too large for the field of the header have zero there.
        for between in [
            &[][..],
            &[(b'L', "././@LongLink", name, name.len())],
            &[(b'g', "global", b"13 comment=x\n", 13)],
        ] {
            let mut entries = vec![(b'x', "pax", &b"10 size=7\n"[..], 10)];
            entries.extend_from_slice(between);
            entries.push((b'0', file.0, file.1, 0));
            entries.push((b'0', "archive/CURRENT", b"MANIFEST", 8));
            let (long, short) = extract(&entries).expect("extract");
            let written = if between.first().is_some_and(|e| e.0 == b'L') {
                long
            } else {
                short
            };
            assert_eq!(written.as_deref(), Some(file.1), "{}", between.len());
        }
        // One that comes before a directory says nothing of the file in it.
        let entries = [
            (b'x', "pax", &b"10 size=3\n"[..], 10),
            (b'5', "archive/", b"", 0),
            (b'0', file.0, file.1, 7),
        ];
        assert_eq!(
            extract(&entries).expect("extract").1.as_deref(),
            Some(file.1)
        );
    }

    /// What a global PAX header says holds for every file, so one that says they are sparse, or
    /// gives them all a name or a size, SHALL be refused.
    #[test]
    fn a_global_pax_header_cannot_change_the_files() {
        let extract = |records: &str| {
            let dir = tempfile::tempdir().expect("tempdir");
            let tar = tar_of_entries(&[
                (b'g', "global", records.as_bytes(), records.len()),
                (b'0', "archive/000001.sst", b"table", 5),
            ]);
            extract_tar_files(&tar[..], dir.path(), TarContents::Archive, 10)
        };
        assert_eq!(
            extract("13 comment=x\n").expect("extract").files_extracted,
            1
        );
        for (records, reason) in [
            ("22 GNU.sparse.major=1\n", "sparse"),
            ("10 size=1\n", "global PAX"),
            ("10 path=a\n", "global PAX"),
            ("99 path=a\n", "PAX record length"),
        ] {
            let error = extract(records).expect_err(records).to_string();
            assert!(error.contains(reason), "{records}: {error}");
        }
    }

    #[test]
    fn the_size_of_a_range_request_is_bounded() {
        const MIB: u64 = 1024 * 1024;
        for (asked, given) in [
            (0, MIB),
            (MIB, MIB),
            (16 * MIB, 16 * MIB),
            (32 * MIB, 32 * MIB),
            (33 * MIB, 32 * MIB),
            (u64::MAX, 32 * MIB),
        ] {
            assert_eq!(range_chunk_bytes(asked), given);
        }
    }

    /// A tar of these files, whose name may be anything.
    fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let entries: Vec<_> = files
            .iter()
            .map(|(name, content)| (b'0', *name, *content, content.len()))
            .collect();
        tar_of_entries(&entries)
    }

    /// A tar of entries of any type, each with the size that its header gives.
    fn tar_of_entries(entries: &[(u8, &str, &[u8], usize)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (kind, name, content, size) in entries {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..108].copy_from_slice(b"0000644\0");
            header[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
            header[148..156].fill(b' ');
            header[156] = *kind;
            let sum: u64 = header.iter().map(|b| u64::from(*b)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            tar.extend_from_slice(&header);
            tar.extend_from_slice(content);
            tar.resize(tar.len().next_multiple_of(512), 0);
        }
        // Two blocks of zeros end it, and packers pad further.
        tar.resize((tar.len() + 1024).next_multiple_of(10 * 1024), 0);
        tar
    }

    /// Streams `raw`, compressed, into `sink` as a published artifact is.
    async fn stream(
        dir: &Path,
        raw: &[u8],
        sink: ArtifactSink,
        expansion_allowance: u64,
    ) -> Result<Duration, StoreError> {
        let packed = zstd::bulk::compress(raw, 3).expect("compress");
        let artifact = dir.join("artifact.zst");
        fs::write(&artifact, &packed).expect("write");
        stream_verified_artifact(
            &reqwest::Client::new(),
            &format!("file://{}", artifact.display()),
            packed.len() as u64,
            &hex::encode(Sha256::digest(&packed)),
            sink,
            DownloadConfig {
                expansion_allowance,
                ..Default::default()
            },
        )
        .await
    }

    /// The names under `dir`, hidden ones too.
    fn names(dir: &Path) -> BTreeSet<String> {
        fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("name")
            })
            .collect()
    }

    #[tokio::test]
    async fn a_tar_with_a_file_that_does_not_belong_in_it_is_refused() {
        let database: [(&str, &[u8]); 3] = [
            ("CURRENT", b"MANIFEST-000005\n"),
            ("MANIFEST-000005", b"manifest"),
            ("000012.sst", b"table"),
        ];
        let foreign = [
            "node.key",
            "jwt.hex",
            "node_config.json",
            "chain_history/CURRENT",
            "db/chain_history/CURRENT",
            "ethrexdb.dat",
            ".ethrex_datadir.lock",
            "peers.json",
            "notes.sst",
            "../CURRENT",
            "/etc/CURRENT",
        ];
        let everywhere = [
            TarContents::Bootstrap,
            TarContents::CodeSlab,
            TarContents::Archive,
        ];
        for contents in everywhere {
            for name in foreign {
                let dir = tempfile::tempdir().expect("tempdir");
                let target = dir.path().join("unpacked");
                let mut files = match contents {
                    TarContents::CodeSlab => vec![("ethrexdb.code", b"code".as_slice())],
                    _ => database.to_vec(),
                };
                files.push((name, b"planted"));
                let sink = ArtifactSink::TarZstdDir(target.clone(), contents);
                let error = stream(dir.path(), &tar_of(&files), sink, 1 << 20)
                    .await
                    .expect_err("accepted");
                assert!(error.to_string().contains("refusing"), "{name}: {error}");
                assert_eq!(
                    names(dir.path()),
                    BTreeSet::from(["artifact.zst".to_string()]),
                    "{contents:?} with {name} left files"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_tar_of_a_database_is_unpacked_wherever_the_packer_put_it() {
        let files: [(&str, &[u8]); 5] = [
            ("CURRENT", b"MANIFEST-000005\n"),
            ("MANIFEST-000005", b"manifest"),
            ("OPTIONS-000007", b"options"),
            ("000012.sst", b"table"),
            ("000013.log", b""),
        ];
        for prefix in ["", "./", "archive/", "./archive/"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let target = dir.path().join("segment");
            let named: Vec<(String, &[u8])> = files
                .iter()
                .map(|(name, content)| (format!("{prefix}{name}"), *content))
                .collect();
            let named: Vec<(&str, &[u8])> = named.iter().map(|(n, c)| (n.as_str(), *c)).collect();
            let sink = ArtifactSink::TarZstdDir(target.clone(), TarContents::Archive);
            stream(dir.path(), &tar_of(&named), sink, 1 << 20)
                .await
                .unwrap_or_else(|error| panic!("{prefix:?}: {error}"));
            assert_eq!(names(&target).len(), files.len(), "{prefix:?}");
            for (name, content) in files {
                assert_eq!(
                    fs::read(target.join(name)).expect("read"),
                    content,
                    "{name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_artifact_that_expands_too_much_is_refused() {
        let zeros = vec![0u8; 8 << 20];
        let bomb_tar = tar_of(&[("000012.sst", zeros.as_slice())]);
        type MakeSink = fn(PathBuf) -> ArtifactSink;
        let sinks: [(&[u8], MakeSink); 2] = [
            (&zeros, ArtifactSink::ZstdSingleFile),
            (&bomb_tar, |path| {
                ArtifactSink::TarZstdDir(path, TarContents::Archive)
            }),
        ];
        for (raw, sink) in sinks {
            let dir = tempfile::tempdir().expect("tempdir");
            let target = dir.path().join("target");
            let error = stream(dir.path(), raw, sink(target.clone()), 1 << 20)
                .await
                .expect_err("accepted");
            assert!(
                error.to_string().contains("expands to more than"),
                "{error}"
            );
            assert_eq!(
                names(dir.path()),
                BTreeSet::from(["artifact.zst".to_string()]),
                "left files"
            );
            // The very same bytes are fine for one that may be this large.
            stream(dir.path(), raw, sink(target.clone()), 16 << 20)
                .await
                .expect("allowed");
            assert!(target.exists());
        }
    }

    #[tokio::test]
    async fn a_replaced_file_is_whole_and_a_wrong_one_replaces_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("ethrexdb.dat");
        // What a run that was killed left behind.
        fs::write(dir.path().join(".ethrexdb.dat.staging"), b"partial").expect("write");
        let content: Vec<u8> = (0..3_000_000u32).flat_map(u32::to_le_bytes).collect();
        let sink = || ArtifactSink::ZstdSingleFile(target.clone());
        stream(dir.path(), &content, sink(), 1 << 30)
            .await
            .expect("stream");
        assert!(fs::read(&target).expect("read") == content);

        let artifact = dir.path().join("artifact.zst");
        let packed = fs::read(&artifact).expect("read");
        let error = stream_verified_artifact(
            &reqwest::Client::new(),
            &format!("file://{}", artifact.display()),
            packed.len() as u64,
            &"0".repeat(64),
            sink(),
            DownloadConfig::default(),
        )
        .await
        .expect_err("wrong digest");
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
        assert!(fs::read(&target).expect("read") == content);
        assert_eq!(
            names(dir.path()),
            BTreeSet::from(["artifact.zst".to_string(), "ethrexdb.dat".to_string()])
        );
    }

    /// A server that takes the connection and never answers, or stops midway, SHALL fail the
    /// request rather than hold it.
    #[tokio::test]
    async fn a_server_that_stops_answering_fails_the_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let replies: [&[u8]; 2] = [
            b"",
            b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{\"schema",
        ];
        for reply in replies {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let url = format!(
                "http://{}/manifest.json",
                listener.local_addr().expect("addr")
            );
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(reply).await;
                // Keeps the connection open for as long as the test runs.
                std::future::pending::<()>().await;
            });
            let patience = Duration::from_millis(200);
            let client = http_client(1, patience, patience).expect("client");
            tokio::time::timeout(Duration::from_secs(20), fetch_manifest(&client, &url, None))
                .await
                .expect("held forever")
                .expect_err("no manifest");
            server.abort();
        }
    }

    /// Serves `body` at `/file` and answers `/moved/<url>` with a redirect to `<url>`, counting the
    /// requests. Returns the origin.
    async fn redirecting_server(
        body: &'static [u8],
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0u8];
                    if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                        break;
                    }
                    request.extend(byte);
                }
                let request = String::from_utf8(request).expect("ASCII");
                let path = request.split(' ').nth(1).unwrap_or_default();
                let head = match path.strip_prefix("/moved/") {
                    Some(target) => {
                        format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0")
                    }
                    None => format!("HTTP/1.1 200 OK\r\nContent-Length: {}", body.len()),
                };
                let mut reply = format!("{head}\r\nConnection: close\r\n\r\n").into_bytes();
                if !path.starts_with("/moved/") && !request.starts_with("HEAD") {
                    reply.extend(body);
                }
                let _ = socket.write_all(&reply).await;
            }
        });
        (origin, requests)
    }

    /// A redirect SHALL be followed only to the scheme, host and port the request was made to,
    /// for the manifest and for artifacts alike, and no other server SHALL see a request.
    #[tokio::test]
    async fn a_redirect_does_not_lead_to_another_origin() {
        use std::sync::atomic::Ordering;

        const MANIFEST: &[u8] =
            br#"{"schema_version":1,"network":"mainnet","updated_at":"2026-01-01T00:00:00Z"}"#;
        let (origin, requests) = redirecting_server(MANIFEST).await;
        let (elsewhere, reached) = redirecting_server(MANIFEST).await;
        let client = snapshot_http_client(1).expect("client");
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("artifact");
        let digest = hex::encode(Sha256::digest(MANIFEST));
        let fetch = async |url: &str| {
            let _ = fs::remove_file(&file);
            let manifest = fetch_manifest(&client, url, Some(&digest)).await;
            let artifact = stream_verified_artifact(
                &client,
                url,
                MANIFEST.len() as u64,
                &digest,
                ArtifactSink::RawFile(file.clone()),
                DownloadConfig::default(),
            )
            .await;
            assert_eq!(artifact.is_ok(), file.is_file());
            (
                manifest.map(|_| ()).map_err(|error| error.to_string()),
                artifact.map(|_| ()).map_err(|error| error.to_string()),
            )
        };

        let direct = format!("{origin}/file");
        assert_eq!(fetch(&direct).await, (Ok(()), Ok(())));
        for followed in [
            format!("{origin}/moved//file"),
            format!("{origin}/moved/{origin}/file"),
            format!("{origin}{}/file", "/moved/".repeat(MAX_REDIRECTS)),
        ] {
            assert_eq!(fetch(&followed).await, (Ok(()), Ok(())), "{followed}");
        }

        let port = origin.rsplit(':').next().expect("a port");
        for refused in [
            format!("{origin}/moved/{elsewhere}/file"),
            // By way of the same origin, and back to it.
            format!("{origin}/moved//moved/{elsewhere}/file"),
            format!("{origin}/moved/{elsewhere}/moved/{origin}/file"),
            // Another host and another scheme, on the same port.
            format!("{origin}/moved/http://localhost:{port}/file"),
            format!("{origin}/moved/https://127.0.0.1:{port}/file"),
            format!("{origin}{}/file", "/moved/".repeat(MAX_REDIRECTS + 1)),
        ] {
            let before = requests.load(Ordering::SeqCst);
            let (manifest, artifact) = fetch(&refused).await;
            for error in [manifest, artifact] {
                let error = error.expect_err(&refused);
                assert!(error.contains("redirect"), "{refused}: {error}");
            }
            assert_ne!(requests.load(Ordering::SeqCst), before);
        }
        assert_eq!(
            reached.load(Ordering::SeqCst),
            0,
            "another origin was asked"
        );
        // A downgrade, as no test here serves TLS.
        assert!(!is_same_http_origin(
            "https://host/file",
            "http://host/file"
        ));
    }

    const TABLES: [&str; 4] = [CANONICAL_BLOCK_HASHES, HEADERS, BODIES, RECEIPTS_V3];

    /// The database of a bootstrap of blocks 0 to 2, the last with a transaction, and what
    /// [`finish_bootstrap`] is told of it. The rows are only in memory yet.
    fn bootstrap_database(dir: &Path) -> (DB, Vec<BlockHeader>, BootstrapMeta) {
        let mut options = Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        let db = DB::open_cf(&options, dir, TABLES).expect("create");
        let mut headers: Vec<BlockHeader> = Vec::new();
        for number in 0..3 {
            headers.push(BlockHeader {
                number,
                parent_hash: headers.last().map(BlockHeader::hash).unwrap_or_default(),
                transactions_root: *EMPTY_TRIE_HASH,
                receipts_root: *EMPTY_TRIE_HASH,
                ..Default::default()
            });
        }
        headers[2].transactions_root = H256::repeat_byte(1);
        headers[2].receipts_root = H256::repeat_byte(2);
        let mut unlogged = WriteOptions::default();
        unlogged.disable_wal(true);
        let put = |table: &str, key: &[u8], value: &[u8]| {
            let cf = db.cf_handle(table).expect("table");
            db.put_cf_opt(cf, key, value, &unlogged).expect("put");
        };
        for header in &headers {
            let hash = header.hash();
            let key = hash.encode_to_vec();
            put(CANONICAL_BLOCK_HASHES, &header.number.to_le_bytes(), &key);
            put(HEADERS, &key, &header.encode_to_vec());
            let transactions = if header.number == 2 {
                vec![ethrex_common::types::Transaction::LegacyTransaction(
                    Default::default(),
                )]
            } else {
                Vec::new()
            };
            let body = BlockBody {
                transactions,
                ommers: Vec::new(),
                withdrawals: None,
            };
            put(BODIES, &key, &body.encode_to_vec());
        }
        put(RECEIPTS_V3, headers[2].hash().as_bytes(), b"receipts");
        let meta = BootstrapMeta {
            version: 1,
            network: "test".to_string(),
            chain_id: 1,
            from_block: 0,
            to_block: 2,
            genesis_hash: headers[0].hash(),
            block_hash: headers[2].hash(),
            state_root: headers[2].state_root,
            headers_exported: 3,
            bodies_exported: 3,
            receipts_exported: 1,
            legacy_codes_exported: 0,
        };
        (db, headers, meta)
    }

    /// An exported bootstrap SHALL be given its metadata only once its files hold every row it
    /// must have. One that was not flushed, or lacks a row, SHALL fail the export.
    #[test]
    fn a_bootstrap_whose_files_lack_a_row_gets_no_metadata() {
        let source = tempfile::tempdir().expect("tempdir");
        fs::write(source.path().join(STORE_METADATA_FILENAME), b"{}").expect("write");
        let finish = |spoil: &dyn Fn(&DB, &[BlockHeader], &Path) -> PathBuf| {
            let parent = tempfile::tempdir().expect("tempdir");
            let dir = parent.path().join("bootstrap");
            let (db, headers, meta) = bootstrap_database(&dir);
            let left_in = spoil(&db, &headers, &dir);
            let result = finish_bootstrap(db, &TABLES, &dir, source.path(), &headers, 0, &meta);
            let written = [&dir, &left_in]
                .iter()
                .any(|dir| dir.join(BOOTSTRAP_META_FILE).exists());
            assert_eq!(result.is_ok(), written);
            result.map_err(|error| error.to_string())
        };
        assert_eq!(finish(&|_, _, dir| dir.to_path_buf()), Ok(()));

        // Nowhere to write the files to.
        let error = finish(&|_, _, dir| {
            let moved = dir.with_extension("moved");
            fs::rename(dir, &moved).expect("move");
            moved
        })
        .expect_err("nothing was flushed");
        assert!(error.contains("failed to flush"), "{error}");

        let rows: [(&str, usize, &str); 7] = [
            (CANONICAL_BLOCK_HASHES, 0, "the canonical hash of block 0"),
            (CANONICAL_BLOCK_HASHES, 2, "the canonical hash of block 2"),
            (HEADERS, 0, "the header of block 0"),
            (HEADERS, 2, "the header of block 2"),
            (BODIES, 0, "the body of block 0"),
            (BODIES, 1, "the body of block 1"),
            (RECEIPTS_V3, 2, "the receipts of block 2"),
        ];
        for (table, number, missing) in rows {
            let error = finish(&|db, headers, dir| {
                let hash = headers[number].hash();
                let key = match table {
                    CANONICAL_BLOCK_HASHES => headers[number].number.to_le_bytes().to_vec(),
                    RECEIPTS_V3 => hash.as_bytes().to_vec(),
                    _ => hash.encode_to_vec(),
                };
                db.delete_cf(db.cf_handle(table).expect("table"), key)
                    .expect("delete");
                dir.to_path_buf()
            })
            .expect_err(missing);
            assert!(error.contains(missing), "{missing}: {error}");
        }
        // A body that says the block is empty, when its header says that it is not.
        let error = finish(&|db, headers, dir| {
            let empty = BlockBody::default().encode_to_vec();
            let cf = db.cf_handle(BODIES).expect("table");
            db.put_cf(cf, headers[2].hash().encode_to_vec(), empty)
                .expect("put");
            dir.to_path_buf()
        })
        .expect_err("an empty body");
        assert!(error.contains("the transactions of block 2"), "{error}");
    }

    /// The metadata of a bootstrap SHALL replace what an earlier export left whole, so that no
    /// interruption leaves part of a file: one opened before still reads as it was.
    #[test]
    fn bootstrap_metadata_replaces_its_files_whole() {
        let source = tempfile::tempdir().expect("tempdir");
        fs::write(source.path().join(STORE_METADATA_FILENAME), b"{}").expect("write");
        let parent = tempfile::tempdir().expect("tempdir");
        let dir = parent.path().join("bootstrap");
        let (db, headers, meta) = bootstrap_database(&dir);
        let names = [STORE_METADATA_FILENAME, BOOTSTRAP_META_FILE];
        let before = names.map(|name| {
            fs::write(dir.join(name), b"an earlier export").expect("write");
            File::open(dir.join(name)).expect("open")
        });

        finish_bootstrap(db, &TABLES, &dir, source.path(), &headers, 0, &meta).expect("finish");
        for mut file in before {
            let mut contents = String::new();
            file.read_to_string(&mut contents).expect("read");
            assert_eq!(contents, "an earlier export");
        }
        let written = names.map(|name| fs::read(dir.join(name)).expect("read"));
        assert_eq!(written[0], b"{}");
        let meta: serde_json::Value = serde_json::from_slice(&written[1]).expect("JSON");
        assert_eq!(meta["to_block"], 2);
        for name in names {
            assert!(!dir.join(format!("{name}.tmp")).exists());
        }
    }

    #[test]
    fn resolve_artifact_url_handles_bucket_root_overlap() {
        let url = resolve_artifact_url(
            "http://127.0.0.1:9002/mainnet/v1/manifest.json",
            "mainnet/v1/archive-segments/seg.tar.zst",
        )
        .expect("url");
        assert_eq!(
            url,
            "http://127.0.0.1:9002/mainnet/v1/archive-segments/seg.tar.zst"
        );
        // Cross-version bucket-root-relative key: v2 manifest referencing shared v1 state objects.
        let v1_from_v2 = resolve_artifact_url(
            "https://snapshots.ethrex.xyz/mainnet/v2/manifest.json",
            "mainnet/v1/archive-segments/seg.tar.zst",
        )
        .expect("v1 from v2 url");
        assert_eq!(
            v1_from_v2,
            "https://snapshots.ethrex.xyz/mainnet/v1/archive-segments/seg.tar.zst"
        );
        let v2_from_v2 = resolve_artifact_url(
            "https://snapshots.ethrex.xyz/mainnet/v2/manifest.json",
            "mainnet/v2/history/objects/abc.bodies",
        )
        .expect("v2 from v2 url");
        assert_eq!(
            v2_from_v2,
            "https://snapshots.ethrex.xyz/mainnet/v2/history/objects/abc.bodies"
        );
    }

    /// A manifest SHALL only name artifacts that are where it is: on its own origin, or in its
    /// directory when it is a local file.
    #[test]
    fn artifacts_stay_where_their_manifest_is() {
        let remote = "https://snapshots.ethrex.xyz/mainnet/v1/manifest.json";
        for (key, url) in [
            ("a.zst", "https://snapshots.ethrex.xyz/mainnet/v1/a.zst"),
            (
                "mainnet/v1/a.zst",
                "https://snapshots.ethrex.xyz/mainnet/v1/a.zst",
            ),
            (
                "https://snapshots.ethrex.xyz/other/a.zst",
                "https://snapshots.ethrex.xyz/other/a.zst",
            ),
            (
                "https://snapshots.ethrex.xyz:443/a.zst",
                "https://snapshots.ethrex.xyz:443/a.zst",
            ),
        ] {
            assert_eq!(resolve_artifact_url(remote, key).expect(key), url);
        }
        for key in [
            "file:///etc/passwd",
            "http://127.0.0.1:8545/x",
            "http://snapshots.ethrex.xyz/x",
            "https://evil.example/x",
            "https://snapshots.ethrex.xyz:8443/x",
            "https://snapshots.ethrex.xyz.evil.example/x",
            "https://snapshots.ethrex.xyz@evil.example/x",
            "ftp://snapshots.ethrex.xyz/x",
            "../escape",
            "a/%2e%2E/escape",
            "https://snapshots.ethrex.xyz/../x",
            "a\\b",
            "a\0b",
            "a\nb",
            "",
            "/",
        ] {
            assert!(resolve_artifact_url(remote, key).is_err(), "{key:?}");
        }

        let local = "file:///srv/mirror/manifest.json";
        for (key, url) in [
            ("a.zst", "file:///srv/mirror/a.zst"),
            ("objects/a.zst", "file:///srv/mirror/objects/a.zst"),
            ("srv/mirror/a.zst", "file:///srv/mirror/a.zst"),
            (
                "file:///srv/mirror/sub/a.zst",
                "file:///srv/mirror/sub/a.zst",
            ),
        ] {
            assert_eq!(resolve_artifact_url(local, key).expect(key), url);
        }
        for key in [
            "file:///etc/passwd",
            "file:///srv/mirror-other/a.zst",
            "srv/other/a.zst",
            "https://evil.example/x",
            "../escape",
        ] {
            assert!(resolve_artifact_url(local, key).is_err(), "{key:?}");
        }
    }

    /// One bad key anywhere in the plan SHALL stop the restore before it touches the datadir.
    #[test]
    fn a_restore_checks_every_artifact_key_before_it_starts() {
        let entry = |key: &str| SnapshotFileEntry {
            key: key.to_string(),
            sha256: "0".repeat(64),
            size_bytes: 1,
            to_block: 1,
            block_hash: H256::zero(),
            state_root: H256::zero(),
            compression: "zstd".to_string(),
            published_at: None,
        };
        let object = |key: &str| crate::history_sync::SnapshotHistoryObject {
            key: key.to_string(),
            sha256: "0".repeat(64),
            size_bytes: 1,
            codec: "zstd".to_string(),
        };
        let client = reqwest::Client::new();
        // Each key in turn is the bad one; none is, last.
        for bad in 0..=7 {
            let key = |n: usize| {
                if n == bad {
                    "http://127.0.0.1:8545/x".to_string()
                } else {
                    format!("artifact-{n}")
                }
            };
            let plan = ResolvedSnapshotPlan {
                target_block: 1,
                target_hash: H256::zero(),
                target_state_root: H256::zero(),
                state_dat: entry(&key(0)),
                code_tar: entry(&key(1)),
                bootstrap: SnapshotBootstrapEntry {
                    key: key(2),
                    sha256: "0".repeat(64),
                    size_bytes: 1,
                    from_block: 0,
                    to_block: 1,
                    block_hash: H256::zero(),
                    state_root: H256::zero(),
                    compression: "zstd".to_string(),
                    published_at: None,
                },
                archive_segments: vec![SnapshotArchiveSegment {
                    key: key(3),
                    sha256: "0".repeat(64),
                    size_bytes: 1,
                    from_block: 0,
                    to_block: 1,
                    start_hash: None,
                    start_state_root: None,
                    block_hash: H256::zero(),
                    state_root: H256::zero(),
                    mode: "sparse".to_string(),
                    trie_stride: 4,
                    compression: "zstd".to_string(),
                    published_at: None,
                }],
            };
            let history = ResolvedHistoryPlan {
                requested_floor: 0,
                actual_first_block: 0,
                target_block: 1,
                target_hash: H256::zero(),
                segments: vec![crate::history_sync::SnapshotHistorySegment {
                    id: "segment".to_string(),
                    fork: "osaka".to_string(),
                    from_block: 0,
                    to_block: 1,
                    parent_hash: H256::zero(),
                    first_hash: H256::zero(),
                    block_hash: H256::zero(),
                    block_count: 2,
                    transaction_count: 0,
                    format: crate::history_sync::HISTORY_SEGMENT_FORMAT_V1.to_string(),
                    chunk_blocks: 1,
                    bodies: object(&key(4)),
                    receipts: object(&key(5)),
                    bals: Some(object(&key(6))),
                }],
                total_download_bytes: 2,
                total_transactions: 0,
            };
            let dir = tempfile::tempdir().expect("tempdir");
            let datadir = dir.path().join("db");
            let lock = DatadirLock::try_acquire(&datadir).expect("lock");
            let before = names(&datadir);
            let begun = SnapshotRestore {
                client: &client,
                manifest_url: "https://snapshots.ethrex.xyz/mainnet/v1/manifest.json",
                plan: &plan,
                history: Some(&history),
                expected: ExpectedTip::default(),
                download: DownloadConfig::default(),
                datadir: &datadir,
                archive_dir: &dir.path().join("archive"),
            }
            .begin(&lock);
            if bad == 7 {
                begun.expect("every key is fine");
            } else {
                let error = begun.expect_err("a key on another origin");
                assert!(error.to_string().contains("refusing artifact"), "{error}");
                assert_eq!(names(&datadir), before, "key {bad}");
            }
        }
    }

    #[test]
    fn resolve_from_fork_prefers_manifest_and_supports_mainnet_forks() {
        let cfg = ChainConfig {
            chain_id: 1,
            london_block: Some(12_965_000),
            ..Default::default()
        };
        let mut forks = BTreeMap::new();
        forks.insert("osaka".to_string(), 23_920_000);
        assert_eq!(resolve_from_fork("genesis", &cfg, &forks).expect("g"), 0);
        assert_eq!(
            resolve_from_fork("london", &cfg, &forks).expect("l"),
            12_965_000
        );
        assert_eq!(
            resolve_from_fork("merge", &cfg, &forks).expect("m"),
            15_537_394
        );
        assert_eq!(
            resolve_from_fork("cancun", &cfg, &forks).expect("c"),
            19_426_587
        );
        assert_eq!(
            resolve_from_fork("osaka", &cfg, &forks).expect("o"),
            23_920_000
        );
        assert!(resolve_from_fork("nonexistent", &cfg, &forks).is_err());
    }

    #[tokio::test]
    async fn fetch_range_rejects_multi_chunk_http_200_on_chunk_zero_without_buffering() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);
        let expected_payload = vec![0xABu8; 64];
        let payload_srv = expected_payload.clone();

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let n = attempts_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Simulate CDN cache-miss returning full-object HTTP 200 OK (100 GiB) for chunk 0.
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 107374182400\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                } else {
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-63/1024\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_srv.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&payload_srv).await;
                    let _ = sock.shutdown().await;
                }
            }
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/state.zst");
        let got = fetch_range_with_retry(&client, &url, 0, 63, 64, 1024)
            .await
            .expect("retry after multi-chunk 200 OK must succeed on 206");
        assert_eq!(got, expected_payload);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        srv.await.expect("server join");
    }

    #[tokio::test]
    async fn read_bounded_body_aborts_oversized_chunked_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            // Chunked 206 delivering 128 bytes when cap is 64 bytes (no Content-Length).
            let mut resp = b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n80\r\n".to_vec();
            resp.extend_from_slice(&[0x55u8; 128]);
            resp.extend_from_slice(b"\r\n0\r\n\r\n");
            let _ = sock.write_all(&resp).await;
            let _ = sock.shutdown().await;
        });

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/chunk"))
            .send()
            .await
            .expect("send");
        let err = read_bounded_body(resp, 64, "test-chunk")
            .await
            .expect_err("oversized chunked body must fail closed");
        assert!(
            err.to_string().contains("exceeded hard cap 64"),
            "unexpected error: {err}"
        );
        srv.await.expect("server join");
    }
}
