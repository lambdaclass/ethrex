//! Streaming Snapshot Sync engine: fork-aware manifest resolution, parallel HTTP Range streaming
//! with incremental SHA-256 verification, zero-double-copy Zstd/tar extraction, durable resume
//! journaling, and read-only RocksDB bootstrap sidecar export.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use ethrex_common::{
    H256,
    types::{BlockHeader, BlockNumber, ChainConfig},
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    api::tables::{
        ACCOUNT_CODE_METADATA, ACCOUNT_CODES, BLOCK_NUMBERS, BODIES, BODIES_V2,
        CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS, MISC_VALUES, PACKED_CHUNK_BLOCKS, RECEIPTS_V3,
        RECEIPTS_V4,
    },
    error::StoreError,
    utils::ChainDataIndex,
};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use rocksdb::{ColumnFamilyDescriptor, DB, Options, ReadOptions, WriteBatch, WriteOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{
    segments::{SEGMENTS_MANIFEST_VERSION, SegmentDescriptor, SegmentsManifest},
    store::{ArchiveMode, rocksdb_error},
};

/// Default HTTP Range chunk size (16 MiB) balancing parallelism and low per-request overhead.
pub const DEFAULT_RANGE_CHUNK_BYTES: u64 = 16 * 1024 * 1024;
/// Default concurrent HTTP Range workers.
pub const DEFAULT_DOWNLOAD_CONCURRENCY: usize = 8;
/// Maximum HTTP Range retry attempts per chunk on transient errors (e.g., CDN cache-fill 200 OK).
const MAX_CHUNK_RETRIES: usize = 8;
/// Hard cap on remote manifest JSON size (64 MiB) to prevent unbounded allocation.
const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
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
/// Resume journal filename written inside the target datadir.
pub const SYNC_JOURNAL_FILE: &str = ".snapshot_sync_state.json";
/// Bootstrap metadata filename written inside the exported bootstrap directory.
pub const BOOTSTRAP_META_FILE: &str = "bootstrap_meta.json";

/// Remote snapshot catalog (`mainnet/v1/manifest.json` and `mainnet/v2/manifest.json`)
/// supporting state snapshots, bootstraps, archive segments, and v2 immutable chain-history
/// segments.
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

/// Durable resume journal written atomically inside `<datadir>/.snapshot_sync_state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSyncJournal {
    pub manifest_url: String,
    pub target_block: BlockNumber,
    pub target_hash: H256,
    pub target_state_root: H256,
    pub completed: BTreeMap<String, String>,
}

impl SnapshotSyncJournal {
    pub fn load_if_present(datadir: &Path) -> Result<Option<Self>, StoreError> {
        let path = datadir.join(SYNC_JOURNAL_FILE);
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(&path).map_err(|e| {
            StoreError::Custom(format!(
                "failed to read snapshot sync journal {}: {e}",
                path.display()
            ))
        })?;
        let journal: Self = serde_json::from_slice(&bytes).map_err(|e| {
            StoreError::Custom(format!(
                "malformed snapshot sync journal {}: {e}",
                path.display()
            ))
        })?;
        Ok(Some(journal))
    }

    pub fn save_atomic(&self, datadir: &Path) -> Result<(), StoreError> {
        let target = datadir.join(SYNC_JOURNAL_FILE);
        let tmp = datadir.join(format!(".{SYNC_JOURNAL_FILE}.tmp.{}", std::process::id()));
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| StoreError::Custom(format!("failed to serialize sync journal: {e}")))?;
        let mut f = File::create(&tmp).map_err(|e| {
            StoreError::Custom(format!(
                "failed to create temp sync journal {}: {e}",
                tmp.display()
            ))
        })?;
        f.write_all(&json).map_err(|e| {
            StoreError::Custom(format!(
                "failed to write temp sync journal {}: {e}",
                tmp.display()
            ))
        })?;
        f.sync_data().map_err(|e| {
            StoreError::Custom(format!(
                "failed to fsync temp sync journal {}: {e}",
                tmp.display()
            ))
        })?;
        drop(f);
        fs::rename(&tmp, &target).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            StoreError::Custom(format!(
                "failed to publish sync journal {}: {e}",
                target.display()
            ))
        })?;
        Ok(())
    }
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
            let id = format!("seg-{:08}-{:08}", seg.from_block, seg.to_block);
            SegmentDescriptor {
                path: format!("segments/{id}"),
                id,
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

/// Resolves an object URL relative to a manifest URL (stripping `<network>/v1/manifest.json` or
/// `manifest.json` cleanly so both `http://host:9002/mainnet/v1/manifest.json` with bucket-root
/// keys `mainnet/v1/...` and flat directories work seamlessly).
pub fn resolve_artifact_url(manifest_url: &str, object_key: &str) -> Result<String, StoreError> {
    if object_key.starts_with("http://")
        || object_key.starts_with("https://")
        || object_key.starts_with("file://")
    {
        return Ok(object_key.to_string());
    }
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

/// Fetches and parses a [`SnapshotManifest`] from `http://`, `https://`, or `file://`.
/// Convenience wrapper around [`fetch_manifest`] using a default HTTP client.
pub async fn fetch_manifest_default(manifest_url: &str) -> Result<SnapshotManifest, StoreError> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| StoreError::Custom(format!("failed to build HTTP client: {e}")))?;
    fetch_manifest(&client, manifest_url, None).await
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
    /// Decompress `.tar.zst` stream directly into `dest_dir` via safe streaming tar extractor.
    TarZstdDir(PathBuf),
    /// Write raw uncompressed bytes directly to `dest_file`.
    RawFile(PathBuf),
}

/// Parameters controlling parallel HTTP Range streaming.
#[derive(Debug, Clone, Copy)]
pub struct DownloadConfig {
    pub concurrency: usize,
    pub chunk_bytes: u64,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            concurrency: DEFAULT_DOWNLOAD_CONCURRENCY,
            chunk_bytes: DEFAULT_RANGE_CHUNK_BYTES,
        }
    }
}

/// Streams a remote (`http://`/`https://` via parallel HTTP Range) or local (`file://`) artifact
/// directly into `sink` while computing SHA-256 on the exact wire byte stream. Fails closed on
/// byte-count mismatch, SHA-256 mismatch, Zstd error, or unsafe tar entry.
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

    // Prepare staging paths and spawn consumer thread (sync I/O + optional zstd + tar).
    let (staging_path, final_path, is_dir_sink) = match &sink {
        ArtifactSink::ZstdSingleFile(p) | ArtifactSink::RawFile(p) => {
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    StoreError::Custom(format!("failed to create {}: {e}", parent.display()))
                })?;
            }
            let staging = p.with_extension(format!("staging.{}", std::process::id()));
            let _ = fs::remove_file(&staging);
            (staging, p.clone(), false)
        }
        ArtifactSink::TarZstdDir(d) => {
            if let Some(parent) = d.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    StoreError::Custom(format!("failed to create {}: {e}", parent.display()))
                })?;
            }
            let name = d.file_name().and_then(|s| s.to_str()).unwrap_or("snapshot");
            let staging = d.with_file_name(format!(".{name}.staging.{}", std::process::id()));
            if staging.exists() {
                let _ = fs::remove_dir_all(&staging);
            }
            fs::create_dir_all(&staging).map_err(|e| {
                StoreError::Custom(format!("failed to create {}: {e}", staging.display()))
            })?;
            (staging, d.clone(), true)
        }
    };

    let (chunk_tx, mut chunk_rx) =
        mpsc::channel::<Vec<u8>>(cfg.concurrency.clamp(1, 32).saturating_mul(2));

    let sink_mode = match sink {
        ArtifactSink::ZstdSingleFile(_) => 0u8,
        ArtifactSink::TarZstdDir(_) => 1u8,
        ArtifactSink::RawFile(_) => 2u8,
    };
    let staging_for_thread = staging_path.clone();
    let expected_sha_for_thread = expected_sha.clone();
    let url_label = url.to_string();

    let consumer = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let mut hasher = Sha256::new();
        let mut total_wire: u64 = 0;
        let mut last_log = Instant::now();

        match sink_mode {
            2 => {
                // Raw uncompressed file.
                let file = File::create(&staging_for_thread).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed to create {}: {e}",
                        staging_for_thread.display()
                    ))
                })?;
                let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);
                while let Some(chunk) = chunk_rx.blocking_recv() {
                    hasher.update(&chunk);
                    total_wire = total_wire.saturating_add(chunk.len() as u64);
                    writer.write_all(&chunk).map_err(|e| {
                        StoreError::Custom(format!(
                            "write failed on {}: {e}",
                            staging_for_thread.display()
                        ))
                    })?;
                    log_progress(
                        &url_label,
                        total_wire,
                        expected_size,
                        started,
                        &mut last_log,
                    );
                }
                writer
                    .flush()
                    .map_err(|e| StoreError::Custom(format!("flush failed: {e}")))?;
                writer
                    .get_ref()
                    .sync_data()
                    .map_err(|e| StoreError::Custom(format!("fsync failed: {e}")))?;
            }
            0 => {
                // Single-file Zstd streaming decode via system `zstd -T0 -dc`.
                let out_file = File::create(&staging_for_thread).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed to create {}: {e}",
                        staging_for_thread.display()
                    ))
                })?;
                let mut child = Command::new("zstd")
                    .args(["-T0", "-dc"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::from(out_file))
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| {
                        StoreError::Custom(format!("failed to spawn `zstd -T0 -dc`: {e}"))
                    })?;
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| StoreError::Custom("zstd stdin unavailable".into()))?;
                let mut write_err: Option<io::Error> = None;
                while let Some(chunk) = chunk_rx.blocking_recv() {
                    hasher.update(&chunk);
                    total_wire = total_wire.saturating_add(chunk.len() as u64);
                    if write_err.is_none()
                        && let Err(e) = stdin.write_all(&chunk)
                    {
                        write_err = Some(e);
                    }
                    log_progress(
                        &url_label,
                        total_wire,
                        expected_size,
                        started,
                        &mut last_log,
                    );
                }
                drop(stdin);
                let output = child.wait_with_output().map_err(|e| {
                    StoreError::Custom(format!("failed waiting on zstd process: {e}"))
                })?;
                if let Some(e) = write_err {
                    return Err(StoreError::Custom(format!(
                        "zstd pipe write error: {e} (stderr: {})",
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
                if !output.status.success() {
                    return Err(StoreError::Custom(format!(
                        "zstd decompression failed ({}): {}",
                        output.status,
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
                if let Ok(f) = OpenOptions::new().read(true).open(&staging_for_thread) {
                    let _ = f.sync_data();
                }
            }
            1 => {
                // `.tar.zst` -> `zstd -T0 -dc` -> pure-Rust safe streaming tar extractor.
                let mut child = Command::new("zstd")
                    .args(["-T0", "-dc"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| {
                        StoreError::Custom(format!("failed to spawn `zstd -T0 -dc`: {e}"))
                    })?;
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| StoreError::Custom("zstd stdin unavailable".into()))?;
                let stdout = child
                    .stdout
                    .take()
                    .ok_or_else(|| StoreError::Custom("zstd stdout unavailable".into()))?;
                let extract_dir = staging_for_thread.clone();
                let tar_handle = std::thread::spawn(move || {
                    extract_tar_stream_safe(
                        BufReader::with_capacity(4 * 1024 * 1024, stdout),
                        &extract_dir,
                    )
                });

                let mut write_err: Option<io::Error> = None;
                while let Some(chunk) = chunk_rx.blocking_recv() {
                    hasher.update(&chunk);
                    total_wire = total_wire.saturating_add(chunk.len() as u64);
                    if write_err.is_none()
                        && let Err(e) = stdin.write_all(&chunk)
                    {
                        write_err = Some(e);
                    }
                    log_progress(
                        &url_label,
                        total_wire,
                        expected_size,
                        started,
                        &mut last_log,
                    );
                }
                drop(stdin);

                let tar_res = tar_handle
                    .join()
                    .map_err(|_| StoreError::Custom("tar extractor thread panicked".into()))?;
                let output = child.wait_with_output().map_err(|e| {
                    StoreError::Custom(format!("failed waiting on zstd process: {e}"))
                })?;
                if let Some(e) = write_err {
                    return Err(StoreError::Custom(format!(
                        "zstd pipe write error: {e} (stderr: {})",
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
                if !output.status.success() {
                    return Err(StoreError::Custom(format!(
                        "zstd decompression failed ({}): {}",
                        output.status,
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
                let stats = tar_res?;
                info!(
                    url = %url_label,
                    files = stats.files_extracted,
                    extracted_bytes = stats.bytes_extracted,
                    "extracted verified tar.zst stream"
                );
            }
            _ => unreachable!(),
        }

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

    if let Err(err) = prod_res.and(cons_res) {
        if is_dir_sink {
            let _ = fs::remove_dir_all(&staging_path);
        } else {
            let _ = fs::remove_file(&staging_path);
        }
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
        if final_path.exists() {
            fs::remove_dir_all(&final_path).map_err(|e| {
                StoreError::Custom(format!(
                    "failed to clear previous destination {}: {e}",
                    final_path.display()
                ))
            })?;
        }
    } else if final_path.exists() {
        fs::remove_file(&final_path).map_err(|e| {
            StoreError::Custom(format!(
                "failed to replace destination {}: {e}",
                final_path.display()
            ))
        })?;
    }
    fs::rename(&publish_source, &final_path).map_err(|e| {
        StoreError::Custom(format!(
            "failed to atomically publish {} -> {}: {e}",
            publish_source.display(),
            final_path.display()
        ))
    })?;
    if publish_source != staging_path {
        let _ = fs::remove_dir_all(&staging_path);
    }
    if let Some(parent) = final_path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(started.elapsed())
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
    let chunk_size =
        usize::try_from(chunk_bytes.clamp(64 * 1024, 32 * 1024 * 1024)).unwrap_or(16 * 1024 * 1024);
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
                return Err(StoreError::Custom(
                    "snapshot consumer channel closed early".into(),
                ));
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| StoreError::Custom(format!("local reader join error: {e}")))?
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

    let chunk_size = cfg.chunk_bytes.max(1024 * 1024);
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
                drop(permit);
                scheduler.abort();
                return Err(StoreError::Custom(
                    "snapshot consumer stopped before stream finished".into(),
                ));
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

/// Pure-Rust, fail-closed streaming POSIX ustar / GNU-longname / PAX tar extractor.
///
/// Rejects path traversal (`..`, absolute paths, prefixes, backslashes, NULs), symlinks,
/// hardlinks, device nodes, FIFOs, and truncated archives.
pub fn extract_tar_stream_safe<R: Read>(
    mut reader: R,
    dest_dir: &Path,
) -> Result<TarExtractStats, StoreError> {
    let mut header = [0u8; 512];
    let mut zero_blocks = 0u8;
    let mut pending_long_name: Option<String> = None;
    let mut pending_pax_path: Option<String> = None;
    let mut pending_pax_size: Option<u64> = None;
    let mut stats = TarExtractStats::default();
    let mut copy_buf = vec![0u8; 256 * 1024];

    loop {
        match read_exact_or_eof(&mut reader, &mut header)? {
            false => {
                if zero_blocks == 0 {
                    return Err(StoreError::Custom(
                        "truncated tar stream (missing EOF zero blocks)".into(),
                    ));
                }
                break;
            }
            true => {}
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
        let size = pending_pax_size.take().unwrap_or(header_size);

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
                // Directory.
                if let Some(rel) = sanitize_tar_entry_path(&raw_name, true)? {
                    fs::create_dir_all(dest_dir.join(rel)).map_err(|e| {
                        StoreError::Custom(format!("failed to create tar dir {raw_name:?}: {e}"))
                    })?;
                }
                skip_tar_bytes(&mut reader, size)?;
                skip_tar_padding(&mut reader, size)?;
            }
            b'0' | 0 => {
                // Regular file.
                let rel = sanitize_tar_entry_path(&raw_name, false)?.ok_or_else(|| {
                    StoreError::Custom(format!("tar regular file has empty path {raw_name:?}"))
                })?;
                let out_path = dest_dir.join(&rel);
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        StoreError::Custom(format!(
                            "failed to create parent dir {}: {e}",
                            parent.display()
                        ))
                    })?;
                }
                let mut file = File::create(&out_path).map_err(|e| {
                    StoreError::Custom(format!("failed to create {}: {e}", out_path.display()))
                })?;
                let mut remaining = size;
                while remaining > 0 {
                    let want = (remaining as usize).min(copy_buf.len());
                    reader.read_exact(&mut copy_buf[..want]).map_err(|e| {
                        StoreError::Custom(format!("truncated tar entry {raw_name:?}: {e}"))
                    })?;
                    file.write_all(&copy_buf[..want]).map_err(|e| {
                        StoreError::Custom(format!("write error on {}: {e}", out_path.display()))
                    })?;
                    remaining -= want as u64;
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
                .checked_shl(8)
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
        if rec_len == 0 || pos + rec_len > data.len() {
            return Err(StoreError::Custom("malformed PAX record length".into()));
        }
        let body = &data[pos + sp + 1..pos + rec_len];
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
/// `CANONICAL_BLOCK_HASHES`, `BLOCK_NUMBERS`, tail `BODIES`/`RECEIPTS_V3`, legacy `ACCOUNT_CODES`,
/// and exact `CHAIN_DATA`/`MISC_VALUES`) from `source_datadir` (opened strictly read-only) into
/// `output_dir`.
///
/// Verifies:
/// 1. Block `0` header exists and matches `expected_genesis_hash`.
/// 2. Target block `target_block` header exists and matches `expected_block_hash` and
///    `expected_state_root` (if provided).
/// 3. Every canonical block `0..=target_block` has its header present (zero gaps).
/// 4. Strict parent-hash chain continuity across the tail 256-block window.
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

    let body_tail_start = target_block.saturating_sub(BOOTSTRAP_BODY_TAIL_BLOCKS - 1);
    let receipt_tail_start = target_block.saturating_sub(BOOTSTRAP_RECEIPT_TAIL_BLOCKS - 1);

    let mut batch = WriteBatch::default();
    let mut headers_exported = 0u64;
    let mut tail_headers: Vec<BlockHeader> =
        Vec::with_capacity(usize::try_from(BOOTSTRAP_BODY_TAIL_BLOCKS).unwrap_or(256));
    let mut target_header_verified: Option<(H256, H256)> = None;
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

        if block_num == 0 {
            let gen_hdr = BlockHeader::decode(&header_rlp)?;
            if gen_hdr.hash() != expected_genesis_hash {
                return Err(StoreError::Custom(format!(
                    "source genesis hash {:#x} != expected {expected_genesis_hash:#x}",
                    gen_hdr.hash()
                )));
            }
        }
        if block_num >= body_tail_start {
            let hdr = BlockHeader::decode(&header_rlp)?;
            if block_num == target_block {
                let h = hdr.hash();
                if let Some(exp_h) = expected_block_hash
                    && h != exp_h
                {
                    return Err(StoreError::Custom(format!(
                        "source block {target_block} hash {h:#x} != expected {exp_h:#x}"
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
                target_header_verified = Some((h, hdr.state_root));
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

    // Verify strict parent-hash chain continuity across the tail window.
    for pair in tail_headers.windows(2) {
        if pair[1].parent_hash != pair[0].hash() || pair[1].number != pair[0].number + 1 {
            return Err(StoreError::Custom(format!(
                "broken canonical parent chain between blocks {} and {}",
                pair[0].number, pair[1].number
            )));
        }
    }
    let (block_hash, state_root) = target_header_verified
        .ok_or_else(|| StoreError::Custom("failed to verify target header".into()))?;

    // Export tail bodies (`body_tail_start..=target_block`), supporting both `BODIES` and packed `BODIES_V2`.
    let dst_bodies = dst_cf(BODIES)?;
    let mut bodies_exported = 0u64;
    for hdr in &tail_headers {
        let h = hdr.hash();
        let h_rlp = h.encode_to_vec();
        let raw_body = read_body_from_source(&src, hdr.number, h, &h_rlp)?;
        if let Some(body_bytes) = raw_body {
            batch.put_cf(dst_bodies, &h_rlp, &body_bytes);
            bodies_exported += 1;
        }
    }

    // Export tail receipts (`receipt_tail_start..=target_block`), supporting `RECEIPTS_V3` and `RECEIPTS_V4`.
    let mut receipts_exported = 0u64;
    if let Ok(dst_r3) = dst_cf(RECEIPTS_V3) {
        for hdr in tail_headers
            .iter()
            .filter(|h| h.number >= receipt_tail_start)
        {
            let h = hdr.hash();
            if let Some(r3_bytes) = read_receipts_v3_from_source(&src, hdr.number, h)? {
                batch.put_cf(dst_r3, h.as_bytes(), &r3_bytes);
                receipts_exported += 1;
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
    dst.flush_wal(true).map_err(rocksdb_error)?;
    for &name in &dst_cf_names {
        if let Some(cf) = dst.cf_handle(name) {
            let _ = dst.flush_cf(cf);
        }
    }
    drop(dst);

    // Copy `metadata.json` (`STORE_SCHEMA_VERSION`) from source so `Store::open` recognizes the
    // exact schema version without treating the bootstrap as an unversioned legacy database.
    let src_meta_file = source_datadir.join("metadata.json");
    if !src_meta_file.is_file() {
        return Err(StoreError::Custom(format!(
            "source datadir {} is missing metadata.json",
            source_datadir.display()
        )));
    }
    fs::copy(&src_meta_file, output_dir.join("metadata.json")).map_err(|e| {
        StoreError::Custom(format!(
            "failed to copy metadata.json into {}: {e}",
            output_dir.display()
        ))
    })?;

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
    let meta_path = output_dir.join(BOOTSTRAP_META_FILE);
    let meta_json = serde_json::to_vec_pretty(&meta)
        .map_err(|e| StoreError::Custom(format!("failed to serialize bootstrap meta: {e}")))?;
    fs::write(&meta_path, meta_json)
        .map_err(|e| StoreError::Custom(format!("failed to write {}: {e}", meta_path.display())))?;
    Ok(meta)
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
