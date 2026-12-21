#![forbid(unsafe_code)]

//! Immutable multi-segment chain history router (`HistorySegmentRouter`) and crash-atomic
//! generation management for `HistoryFileV1` + `CompactTxLocatorV2`.
//!
//! # Directory layout under `<datadir>/chain_history/`
//! ```text
//! chain_history/
//! ├── CURRENT                      # atomic text file naming active generation, e.g. "000001\n"
//! ├── generations/
//! │   └── 000001/
//! │       ├── history.json         # HistoryGenerationManifest
//! │       └── locator/             # optional CompactTxLocatorV2 (256 buckets + manifest)
//! └── objects/
//!     ├── <sha256>.bodies          # immutable HistoryFileV1 (Bodies)
//!     ├── <sha256>.receipts        # immutable HistoryFileV1 (Receipts)
//!     └── <sha256>.bals            # optional immutable HistoryFileV1 (Glamsterdam BALs)
//! ```
//!
//! # Soundness invariants
//! - Disjoint contiguous segment seams (`prev.last_block + 1 == next.first_block` and
//!   `prev.last_hash == next.parent_hash`).
//! - Safe single-component filenames under `objects/` (no traversal, no symlinks).
//! - Crash-atomic generation switching: new `generations/<gen>/history.json` is written,
//!   fsynced, and verified by reopening before `CURRENT` is atomically renamed into place.
//! - O(1) `unlink()` pruning: only objects unreferenced by the newly durable `CURRENT`
//!   generation are unlinked; genesis block `#0` is never pruned (`LOWEST_PRUNABLE_BLOCK = 1`);
//!   `dry_run = true` performs zero mutations.

use std::{
    collections::HashSet,
    fmt::Debug,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use ethrex_common::{
    H256,
    types::{BlockHash, BlockNumber},
};
use serde::{Deserialize, Serialize};

use crate::{
    error::StoreError,
    history_file::{HistoryComponent, HistoryFileReader},
    tx_locator_v2::{CompactTxLocatorV2, TxLocatorCandidate},
};

pub const CHAIN_HISTORY_DIR: &str = "chain_history";
pub const CHAIN_HISTORY_CURRENT_FILE: &str = "CURRENT";
pub const CHAIN_HISTORY_GENERATIONS_DIR: &str = "generations";
pub const CHAIN_HISTORY_OBJECTS_DIR: &str = "objects";
pub const HISTORY_GENERATION_MANIFEST_FILE: &str = "history.json";
pub const HISTORY_GENERATION_SCHEMA_VERSION: u32 = 1;

/// Lowest block height eligible for history pruning (matches `ethrex#6673`: genesis `#0` is
/// never pruned).
pub const LOWEST_PRUNABLE_BLOCK: BlockNumber = 1;

/// Coverage summary exposed by a [`MountedHistory`] generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountedHistoryCoverage {
    pub generation: u64,
    pub first_block: BlockNumber,
    pub last_block: BlockNumber,
    pub body_floor: BlockNumber,
    pub receipt_floor: BlockNumber,
    pub tx_index_floor: Option<BlockNumber>,
    pub verified_through: BlockNumber,
    pub has_bals: bool,
    pub segment_count: usize,
}

/// Sized wrapper around `Arc<dyn MountedHistory>` for lock-free storage in `ArcSwapOption`.
#[derive(Debug, Clone)]
pub struct MountedHistoryHandle(pub Arc<dyn MountedHistory>);

/// Read-only mounted immutable history boundary exposed on [`crate::api::StorageReadView`]
/// and [`crate::api::StorageBackend`].
pub trait MountedHistory: Debug + Send + Sync {
    /// Returns the RLP-encoded block body for canonical `(number, hash)` if covered and
    /// matching `hash`, `Ok(None)` if outside coverage or non-canonical sibling hash, or
    /// `Err(_)` on storage/integrity failure.
    fn body(&self, number: BlockNumber, hash: BlockHash) -> Result<Option<Vec<u8>>, StoreError>;

    /// Returns the storage-encoded block receipts (`RECEIPTS_V3` layout, empty `Vec` for a
    /// block with zero receipts) for canonical `(number, hash)` if covered and matching `hash`.
    fn receipts(&self, number: BlockNumber, hash: BlockHash)
    -> Result<Option<Vec<u8>>, StoreError>;

    /// Returns the RLP-encoded Glamsterdam `BlockAccessList` for canonical `(number, hash)`
    /// if a BAL component is mounted and covers `number`.
    fn block_access_list(
        &self,
        number: BlockNumber,
        hash: BlockHash,
    ) -> Result<Option<Vec<u8>>, StoreError>;

    /// Returns candidate `(block_number, tx_index)` pairs for `tx_hash` from the mounted
    /// `CompactTxLocatorV2`, if mounted. Callers MUST verify the full 32-byte `tx_hash`
    /// against the canonical block body.
    fn transaction_candidates(&self, tx_hash: H256) -> Result<Vec<TxLocatorCandidate>, StoreError>;

    /// Returns the verified coverage metadata for this mounted generation.
    fn coverage(&self) -> MountedHistoryCoverage;
}

/// Descriptor of one immutable segment inside a [`HistoryGenerationManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountedHistorySegmentDescriptor {
    pub id: String,
    pub first_block: BlockNumber,
    pub last_block: BlockNumber,
    pub parent_hash: H256,
    pub first_hash: H256,
    pub last_hash: H256,
    pub bodies_object: String,
    pub bodies_sha256: String,
    pub receipts_object: String,
    pub receipts_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bals_object: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bals_sha256: Option<String>,
}

/// Persisted manifest for one immutable generation under `chain_history/generations/<gen>/history.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryGenerationManifest {
    pub schema_version: u32,
    pub generation: u64,
    pub chain_id: u64,
    pub genesis_hash: H256,
    pub first_block: BlockNumber,
    pub last_block: BlockNumber,
    pub body_floor: BlockNumber,
    pub receipt_floor: BlockNumber,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_index_floor: Option<BlockNumber>,
    pub verified_through: BlockNumber,
    pub segments: Vec<MountedHistorySegmentDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator_dir: Option<String>,
}

/// Dry-run or executed report for O(1) `unlink()` segment pruning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPruneReport {
    pub dry_run: bool,
    pub barrier_block: BlockNumber,
    pub previous_generation: u64,
    pub new_generation: Option<u64>,
    pub pruned_segments: Vec<String>,
    pub reclaimed_bytes: u64,
    pub retained_first_block: Option<BlockNumber>,
}

fn validate_safe_filename(name: &str, label: &str) -> Result<(), StoreError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(StoreError::Custom(format!(
            "unsafe {label} filename '{name}'"
        )));
    }
    Ok(())
}

pub fn generation_dir_name(generation: u64) -> String {
    format!("{generation:06}")
}

pub fn chain_history_root(datadir: &Path) -> PathBuf {
    datadir.join(CHAIN_HISTORY_DIR)
}

pub fn generation_dir(datadir: &Path, generation: u64) -> PathBuf {
    chain_history_root(datadir)
        .join(CHAIN_HISTORY_GENERATIONS_DIR)
        .join(generation_dir_name(generation))
}

pub fn objects_dir(datadir: &Path) -> PathBuf {
    chain_history_root(datadir).join(CHAIN_HISTORY_OBJECTS_DIR)
}

struct MountedSegment {
    descriptor: MountedHistorySegmentDescriptor,
    bodies: HistoryFileReader,
    receipts: HistoryFileReader,
    bals: Option<HistoryFileReader>,
}

/// Immutable multi-segment router over verified [`HistoryFileReader`]s and an optional
/// [`CompactTxLocatorV2`].
pub struct HistorySegmentRouter {
    manifest: HistoryGenerationManifest,
    segments: Vec<MountedSegment>,
    locator: Option<CompactTxLocatorV2>,
    has_bals: bool,
}

impl Debug for HistorySegmentRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistorySegmentRouter")
            .field("generation", &self.manifest.generation)
            .field("first_block", &self.manifest.first_block)
            .field("last_block", &self.manifest.last_block)
            .field("segments", &self.segments.len())
            .field("has_locator", &self.locator.is_some())
            .field("has_bals", &self.has_bals)
            .finish()
    }
}

impl HistorySegmentRouter {
    /// Auto-discovers and opens the active `CURRENT` generation under `<datadir>/chain_history/`
    /// if present. Returns `Ok(None)` cleanly when no `CURRENT` file exists, and fails closed
    /// on any corruption or manifest inconsistency when `CURRENT` does exist.
    pub fn open_active(
        datadir: &Path,
        expected_chain_id: Option<u64>,
        expected_genesis_hash: Option<H256>,
    ) -> Result<Option<Arc<Self>>, StoreError> {
        let current_path = chain_history_root(datadir).join(CHAIN_HISTORY_CURRENT_FILE);
        let exists = current_path.try_exists().map_err(|e| {
            StoreError::Custom(format!("failed to stat {}: {e}", current_path.display()))
        })?;
        if !exists {
            return Ok(None);
        }
        let meta = fs::symlink_metadata(&current_path).map_err(|e| {
            StoreError::Custom(format!("symlink_metadata {}: {e}", current_path.display()))
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing symlinked or non-file {}",
                current_path.display()
            )));
        }
        let text = fs::read_to_string(&current_path).map_err(|e| {
            StoreError::Custom(format!("failed to read {}: {e}", current_path.display()))
        })?;
        let trimmed = text.trim();
        let generation = trimmed.parse::<u64>().map_err(|e| {
            StoreError::Custom(format!(
                "malformed generation id '{trimmed}' in {}: {e}",
                current_path.display()
            ))
        })?;
        let router = Self::open_generation(
            datadir,
            generation,
            expected_chain_id,
            expected_genesis_hash,
            false,
        )?;
        Ok(Some(Arc::new(router)))
    }

    /// Opens and validates a specific generation under `<datadir>/chain_history/generations/<gen>/`.
    pub fn open_generation(
        datadir: &Path,
        generation: u64,
        expected_chain_id: Option<u64>,
        expected_genesis_hash: Option<H256>,
        verify_full_locator_sha256: bool,
    ) -> Result<Self, StoreError> {
        let gen_dir = generation_dir(datadir, generation);
        let manifest_path = gen_dir.join(HISTORY_GENERATION_MANIFEST_FILE);
        let meta = fs::symlink_metadata(&manifest_path)
            .map_err(|e| StoreError::Custom(format!("stat {}: {e}", manifest_path.display())))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing symlinked or non-file {}",
                manifest_path.display()
            )));
        }
        let raw = fs::read(&manifest_path)
            .map_err(|e| StoreError::Custom(format!("read {}: {e}", manifest_path.display())))?;
        let manifest: HistoryGenerationManifest = serde_json::from_slice(&raw).map_err(|e| {
            StoreError::Custom(format!("malformed {}: {e}", manifest_path.display()))
        })?;
        validate_generation_manifest(
            &manifest,
            generation,
            expected_chain_id,
            expected_genesis_hash,
        )?;

        let objs = objects_dir(datadir);
        let mut segments = Vec::with_capacity(manifest.segments.len());
        let mut all_have_bals = !manifest.segments.is_empty();
        for desc in &manifest.segments {
            validate_safe_filename(&desc.bodies_object, "bodies_object")?;
            validate_safe_filename(&desc.receipts_object, "receipts_object")?;
            let bodies_path = objs.join(&desc.bodies_object);
            let receipts_path = objs.join(&desc.receipts_object);

            let bodies = HistoryFileReader::open(&bodies_path)?;
            verify_reader_matches_descriptor(&bodies, HistoryComponent::Bodies, &manifest, desc)?;

            let receipts = HistoryFileReader::open(&receipts_path)?;
            verify_reader_matches_descriptor(
                &receipts,
                HistoryComponent::Receipts,
                &manifest,
                desc,
            )?;

            let bals = match &desc.bals_object {
                Some(bals_name) => {
                    validate_safe_filename(bals_name, "bals_object")?;
                    let bals_reader = HistoryFileReader::open(&objs.join(bals_name))?;
                    verify_reader_matches_descriptor(
                        &bals_reader,
                        HistoryComponent::BlockAccessLists,
                        &manifest,
                        desc,
                    )?;
                    Some(bals_reader)
                }
                None => {
                    all_have_bals = false;
                    None
                }
            };

            segments.push(MountedSegment {
                descriptor: desc.clone(),
                bodies,
                receipts,
                bals,
            });
        }

        let locator = match &manifest.locator_dir {
            Some(rel_dir) => {
                validate_safe_filename(rel_dir, "locator_dir")?;
                let loc =
                    CompactTxLocatorV2::open(&gen_dir.join(rel_dir), verify_full_locator_sha256)?;
                if let Some(floor) = manifest.tx_index_floor {
                    if loc.first_block() > floor || loc.last_block() < manifest.verified_through {
                        return Err(StoreError::Custom(format!(
                            "mounted CompactTxLocatorV2 range {}..={} does not cover advertised tx_index_floor..=verified_through {}..={}",
                            loc.first_block(),
                            loc.last_block(),
                            floor,
                            manifest.verified_through
                        )));
                    }
                }
                Some(loc)
            }
            None => {
                if manifest.tx_index_floor.is_some() {
                    return Err(StoreError::Custom(
                        "history generation advertises tx_index_floor without a mounted locator_dir"
                            .into(),
                    ));
                }
                None
            }
        };

        Ok(Self {
            manifest,
            segments,
            locator,
            has_bals: all_have_bals,
        })
    }

    pub fn manifest(&self) -> &HistoryGenerationManifest {
        &self.manifest
    }

    fn locate_segment(&self, number: BlockNumber) -> Option<&MountedSegment> {
        if self.segments.is_empty()
            || number < self.manifest.first_block
            || number > self.manifest.last_block
        {
            return None;
        }
        let idx = self
            .segments
            .partition_point(|s| s.descriptor.first_block <= number)
            .checked_sub(1)?;
        let seg = self.segments.get(idx)?;
        if number >= seg.descriptor.first_block && number <= seg.descriptor.last_block {
            Some(seg)
        } else {
            None
        }
    }
}

impl MountedHistory for HistorySegmentRouter {
    fn body(&self, number: BlockNumber, hash: BlockHash) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(seg) = self.locate_segment(number) else {
            return Ok(None);
        };
        seg.bodies.get_payload(number, hash)
    }

    fn receipts(
        &self,
        number: BlockNumber,
        hash: BlockHash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(seg) = self.locate_segment(number) else {
            return Ok(None);
        };
        seg.receipts.get_payload(number, hash)
    }

    fn block_access_list(
        &self,
        number: BlockNumber,
        hash: BlockHash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(seg) = self.locate_segment(number) else {
            return Ok(None);
        };
        match &seg.bals {
            Some(reader) => reader.get_payload(number, hash),
            None => Ok(None),
        }
    }

    fn transaction_candidates(&self, tx_hash: H256) -> Result<Vec<TxLocatorCandidate>, StoreError> {
        match &self.locator {
            Some(loc) => loc.lookup_candidates(tx_hash),
            None => Ok(Vec::new()),
        }
    }

    fn coverage(&self) -> MountedHistoryCoverage {
        MountedHistoryCoverage {
            generation: self.manifest.generation,
            first_block: self.manifest.first_block,
            last_block: self.manifest.last_block,
            body_floor: self.manifest.body_floor,
            receipt_floor: self.manifest.receipt_floor,
            tx_index_floor: self.manifest.tx_index_floor,
            verified_through: self.manifest.verified_through,
            has_bals: self.has_bals,
            segment_count: self.segments.len(),
        }
    }
}

fn validate_generation_manifest(
    manifest: &HistoryGenerationManifest,
    expected_generation: u64,
    expected_chain_id: Option<u64>,
    expected_genesis_hash: Option<H256>,
) -> Result<(), StoreError> {
    if manifest.schema_version != HISTORY_GENERATION_SCHEMA_VERSION {
        return Err(StoreError::Custom(format!(
            "unsupported history generation schema_version {}",
            manifest.schema_version
        )));
    }
    if manifest.generation != expected_generation {
        return Err(StoreError::Custom(format!(
            "history generation mismatch: manifest claims {}, dir is {expected_generation}",
            manifest.generation
        )));
    }
    if let Some(cid) = expected_chain_id
        && manifest.chain_id != cid
    {
        return Err(StoreError::Custom(format!(
            "history generation chain_id {} != expected {cid}",
            manifest.chain_id
        )));
    }
    if let Some(gen_hash) = expected_genesis_hash
        && manifest.genesis_hash != gen_hash
    {
        return Err(StoreError::Custom(format!(
            "history generation genesis_hash {:#x} != expected {gen_hash:#x}",
            manifest.genesis_hash
        )));
    }
    if manifest.segments.is_empty() {
        return Ok(());
    }
    if manifest.last_block < manifest.first_block {
        return Err(StoreError::Custom(format!(
            "history generation last_block {} < first_block {}",
            manifest.last_block, manifest.first_block
        )));
    }
    if manifest.body_floor < manifest.first_block || manifest.receipt_floor < manifest.first_block {
        return Err(StoreError::Custom(
            "history generation floors fall below first_block".into(),
        ));
    }
    if manifest.verified_through > manifest.last_block {
        return Err(StoreError::Custom(format!(
            "history generation verified_through {} > last_block {}",
            manifest.verified_through, manifest.last_block
        )));
    }
    let first_seg = &manifest.segments[0];
    if first_seg.first_block != manifest.first_block {
        return Err(StoreError::Custom(format!(
            "first history segment starts at {}, manifest claims {}",
            first_seg.first_block, manifest.first_block
        )));
    }
    for (idx, seg) in manifest.segments.iter().enumerate() {
        if seg.last_block < seg.first_block {
            return Err(StoreError::Custom(format!(
                "history segment '{}' has last_block {} < first_block {}",
                seg.id, seg.last_block, seg.first_block
            )));
        }
        if idx > 0 {
            let prev = &manifest.segments[idx - 1];
            let expected_next = prev.last_block.checked_add(1).ok_or_else(|| {
                StoreError::Custom("history segment block number overflow".into())
            })?;
            if seg.first_block != expected_next {
                return Err(StoreError::Custom(format!(
                    "disjoint seam break between '{}' (..={}) and '{}' ({}..): expected {expected_next}",
                    prev.id, prev.last_block, seg.id, seg.first_block
                )));
            }
            if seg.parent_hash != prev.last_hash {
                return Err(StoreError::Custom(format!(
                    "hash seam break between '{}' (last={:#x}) and '{}' (parent={:#x})",
                    prev.id, prev.last_hash, seg.id, seg.parent_hash
                )));
            }
        }
    }
    let last_seg = &manifest.segments[manifest.segments.len() - 1];
    if last_seg.last_block != manifest.last_block {
        return Err(StoreError::Custom(format!(
            "last history segment ends at {}, manifest claims {}",
            last_seg.last_block, manifest.last_block
        )));
    }
    Ok(())
}

fn verify_reader_matches_descriptor(
    reader: &HistoryFileReader,
    component: HistoryComponent,
    manifest: &HistoryGenerationManifest,
    desc: &MountedHistorySegmentDescriptor,
) -> Result<(), StoreError> {
    let hdr = reader.header();
    if hdr.component != component {
        return Err(StoreError::Custom(format!(
            "segment '{}' object {} has component {:?}, expected {:?}",
            desc.id,
            reader.path().display(),
            hdr.component,
            component
        )));
    }
    if hdr.chain_id != manifest.chain_id || hdr.genesis_hash != manifest.genesis_hash {
        return Err(StoreError::Custom(format!(
            "segment '{}' object {} chain identity mismatch",
            desc.id,
            reader.path().display()
        )));
    }
    if hdr.first_block != desc.first_block || hdr.last_block != desc.last_block {
        return Err(StoreError::Custom(format!(
            "segment '{}' object {} range {}..={} != descriptor {}..={}",
            desc.id,
            reader.path().display(),
            hdr.first_block,
            hdr.last_block,
            desc.first_block,
            desc.last_block
        )));
    }
    Ok(())
}

/// Crash-atomically writes `manifest` into `chain_history/generations/<gen>/history.json`,
/// verifies it by opening a full [`HistorySegmentRouter`], and atomically promotes
/// `chain_history/CURRENT` to `<gen>`.
pub fn publish_history_generation(
    datadir: &Path,
    manifest: &HistoryGenerationManifest,
    verify_full_locator_sha256: bool,
) -> Result<Arc<HistorySegmentRouter>, StoreError> {
    let root = chain_history_root(datadir);
    let gen_dir = generation_dir(datadir, manifest.generation);
    fs::create_dir_all(&gen_dir)
        .map_err(|e| StoreError::Custom(format!("create {}: {e}", gen_dir.display())))?;
    fs::create_dir_all(objects_dir(datadir))
        .map_err(|e| StoreError::Custom(format!("create objects dir: {e}")))?;

    let json = serde_json::to_vec_pretty(manifest)
        .map_err(|e| StoreError::Custom(format!("serialize history generation manifest: {e}")))?;
    let manifest_path = gen_dir.join(HISTORY_GENERATION_MANIFEST_FILE);
    let tmp_manifest = gen_dir.join(format!(
        ".{HISTORY_GENERATION_MANIFEST_FILE}.tmp.{}",
        std::process::id()
    ));
    let mut f = File::create(&tmp_manifest)
        .map_err(|e| StoreError::Custom(format!("create {}: {e}", tmp_manifest.display())))?;
    f.write_all(&json)
        .map_err(|e| StoreError::Custom(format!("write {}: {e}", tmp_manifest.display())))?;
    f.sync_data()
        .map_err(|e| StoreError::Custom(format!("fsync {}: {e}", tmp_manifest.display())))?;
    drop(f);
    fs::rename(&tmp_manifest, &manifest_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_manifest);
        StoreError::Custom(format!("rename {}: {e}", manifest_path.display()))
    })?;
    if let Ok(d) = File::open(&gen_dir) {
        let _ = d.sync_all();
    }

    // Reopen and validate BEFORE flipping CURRENT so an invalid generation can NEVER go live.
    let router = HistorySegmentRouter::open_generation(
        datadir,
        manifest.generation,
        Some(manifest.chain_id),
        Some(manifest.genesis_hash),
        verify_full_locator_sha256,
    )?;

    let current_path = root.join(CHAIN_HISTORY_CURRENT_FILE);
    let tmp_current = root.join(format!(
        ".{CHAIN_HISTORY_CURRENT_FILE}.tmp.{}",
        std::process::id()
    ));
    let mut cf = File::create(&tmp_current)
        .map_err(|e| StoreError::Custom(format!("create {}: {e}", tmp_current.display())))?;
    writeln!(cf, "{}", generation_dir_name(manifest.generation))
        .map_err(|e| StoreError::Custom(format!("write {}: {e}", tmp_current.display())))?;
    cf.sync_data()
        .map_err(|e| StoreError::Custom(format!("fsync {}: {e}", tmp_current.display())))?;
    drop(cf);
    fs::rename(&tmp_current, &current_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_current);
        StoreError::Custom(format!("publish {}: {e}", current_path.display()))
    })?;
    if let Ok(d) = File::open(&root) {
        let _ = d.sync_all();
    }

    Ok(Arc::new(router))
}

/// Computes and optionally executes O(1) `unlink()` pruning of mounted immutable segments whose
/// entire block range lies strictly below `barrier_block`.
///
/// # Safety invariants (`ethrex#6673` parity)
/// - Genesis block `#0` is NEVER pruned (`LOWEST_PRUNABLE_BLOCK = 1`): any segment holding
///   block `0` is preserved intact.
/// - When `dry_run == true`, performs ZERO filesystem writes or unlinks.
/// - When `dry_run == false`, publishes generation `current + 1` and durably swaps `CURRENT`
///   BEFORE unlinking any obsolete object files, so a crash at any point leaves a valid generation.
pub fn prune_mounted_segments_below(
    datadir: &Path,
    barrier_block: BlockNumber,
    dry_run: bool,
) -> Result<Option<HistoryPruneReport>, StoreError> {
    let Some(active) = HistorySegmentRouter::open_active(datadir, None, None)? else {
        return Ok(None);
    };
    let manifest = active.manifest();
    let effective_barrier = barrier_block.max(LOWEST_PRUNABLE_BLOCK);

    let mut retained = Vec::new();
    let mut pruned = Vec::new();
    for seg in &manifest.segments {
        // Never prune a segment containing genesis block #0, nor any segment overlapping the barrier.
        if seg.first_block >= LOWEST_PRUNABLE_BLOCK && seg.last_block < effective_barrier {
            pruned.push(seg.clone());
        } else {
            retained.push(seg.clone());
        }
    }

    if pruned.is_empty() {
        return Ok(Some(HistoryPruneReport {
            dry_run,
            barrier_block: effective_barrier,
            previous_generation: manifest.generation,
            new_generation: None,
            pruned_segments: Vec::new(),
            reclaimed_bytes: 0,
            retained_first_block: retained.first().map(|s| s.first_block),
        }));
    }

    let retained_objects: HashSet<&str> = retained
        .iter()
        .flat_map(|s| {
            [
                Some(s.bodies_object.as_str()),
                Some(s.receipts_object.as_str()),
                s.bals_object.as_deref(),
            ]
            .into_iter()
            .flatten()
        })
        .collect();

    let objs = objects_dir(datadir);
    let mut unreferenced_files = Vec::new();
    let mut reclaimed_bytes = 0u64;
    for seg in &pruned {
        for obj in [
            Some(seg.bodies_object.as_str()),
            Some(seg.receipts_object.as_str()),
            seg.bals_object.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !retained_objects.contains(obj) {
                let p = objs.join(obj);
                if let Ok(m) = fs::symlink_metadata(&p) {
                    reclaimed_bytes = reclaimed_bytes.saturating_add(m.len());
                }
                unreferenced_files.push(p);
            }
        }
    }

    let pruned_ids: Vec<String> = pruned.iter().map(|s| s.id.clone()).collect();
    let retained_first_block = retained.first().map(|s| s.first_block);

    if dry_run {
        return Ok(Some(HistoryPruneReport {
            dry_run: true,
            barrier_block: effective_barrier,
            previous_generation: manifest.generation,
            new_generation: None,
            pruned_segments: pruned_ids,
            reclaimed_bytes,
            retained_first_block,
        }));
    }

    let next_gen = manifest
        .generation
        .checked_add(1)
        .ok_or_else(|| StoreError::Custom("history generation counter overflow".into()))?;
    let (new_first, new_last, new_body_floor, new_receipt_floor) =
        match (retained.first(), retained.last()) {
            (Some(f), Some(l)) => (
                f.first_block,
                l.last_block,
                manifest.body_floor.max(f.first_block),
                manifest.receipt_floor.max(f.first_block),
            ),
            _ => (0, 0, effective_barrier, effective_barrier),
        };
    let next_manifest = HistoryGenerationManifest {
        schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
        generation: next_gen,
        chain_id: manifest.chain_id,
        genesis_hash: manifest.genesis_hash,
        first_block: new_first,
        last_block: new_last,
        body_floor: new_body_floor,
        receipt_floor: new_receipt_floor,
        // Existing locator remains outside new generation unless explicitly rebuilt/linked.
        tx_index_floor: None,
        verified_through: manifest.verified_through.min(new_last),
        segments: retained,
        locator_dir: None,
    };

    // Publish and durably swap CURRENT BEFORE unlinking obsolete objects!
    let _ = publish_history_generation(datadir, &next_manifest, false)?;

    for path in unreferenced_files {
        let _ = fs::remove_file(&path);
    }
    if let Ok(d) = File::open(&objs) {
        let _ = d.sync_all();
    }

    Ok(Some(HistoryPruneReport {
        dry_run: false,
        barrier_block: effective_barrier,
        previous_generation: manifest.generation,
        new_generation: Some(next_gen),
        pruned_segments: pruned_ids,
        reclaimed_bytes,
        retained_first_block,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history_file::HistoryFileWriter;

    fn hash_of(n: u64) -> H256 {
        let mut b = [0u8; 32];
        b[24..32].copy_from_slice(&n.to_be_bytes());
        H256::from(b)
    }

    fn write_segment(
        datadir: &Path,
        id: &str,
        first: u64,
        last: u64,
    ) -> MountedHistorySegmentDescriptor {
        let objs = objects_dir(datadir);
        fs::create_dir_all(&objs).expect("mkdir objects");
        let b_name = format!("{id}.bodies");
        let r_name = format!("{id}.receipts");
        let mut bw = HistoryFileWriter::create(
            &objs.join(&b_name),
            HistoryComponent::Bodies,
            1,
            hash_of(0),
            16,
            3,
        )
        .expect("bw");
        let mut rw = HistoryFileWriter::create(
            &objs.join(&r_name),
            HistoryComponent::Receipts,
            1,
            hash_of(0),
            16,
            3,
        )
        .expect("rw");
        for blk in first..=last {
            bw.push_block(blk, hash_of(blk), format!("body-{blk}").into_bytes())
                .expect("push b");
            rw.push_block(blk, hash_of(blk), format!("rcpt-{blk}").into_bytes())
                .expect("push r");
        }
        let bs = bw.finish().expect("finish b");
        let rs = rw.finish().expect("finish r");
        MountedHistorySegmentDescriptor {
            id: id.to_string(),
            first_block: first,
            last_block: last,
            parent_hash: if first == 0 {
                H256::zero()
            } else {
                hash_of(first - 1)
            },
            first_hash: hash_of(first),
            last_hash: hash_of(last),
            bodies_object: b_name,
            bodies_sha256: hex::encode(bs.file_sha256),
            receipts_object: r_name,
            receipts_sha256: hex::encode(rs.file_sha256),
            bals_object: None,
            bals_sha256: None,
        }
    }

    #[test]
    fn router_mounts_disjoint_segments_and_prunes_with_o1_unlink_preserving_genesis() {
        let dir = tempfile::tempdir().expect("tempdir");
        let seg0 = write_segment(dir.path(), "seg0", 0, 9);
        let seg1 = write_segment(dir.path(), "seg1", 10, 19);
        let seg2 = write_segment(dir.path(), "seg2", 20, 29);

        let manifest = HistoryGenerationManifest {
            schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
            generation: 1,
            chain_id: 1,
            genesis_hash: hash_of(0),
            first_block: 0,
            last_block: 29,
            body_floor: 0,
            receipt_floor: 0,
            tx_index_floor: None,
            verified_through: 29,
            segments: vec![seg0.clone(), seg1.clone(), seg2.clone()],
            locator_dir: None,
        };
        let router = publish_history_generation(dir.path(), &manifest, false).expect("publish");
        assert_eq!(
            router.body(0, hash_of(0)).expect("b0"),
            Some(b"body-0".to_vec())
        );
        assert_eq!(
            router.body(15, hash_of(15)).expect("b15"),
            Some(b"body-15".to_vec())
        );
        assert_eq!(
            router.receipts(29, hash_of(29)).expect("r29"),
            Some(b"rcpt-29".to_vec())
        );
        // Wrong hash at covered height returns None.
        assert_eq!(router.body(15, hash_of(999)).expect("wrong hash"), None);

        // Dry run below barrier 20 must propose pruning seg1 ONLY (preserving genesis seg0!) and
        // leave disk untouched.
        let dry = prune_mounted_segments_below(dir.path(), 20, true)
            .expect("dry")
            .expect("some");
        assert!(dry.dry_run);
        assert_eq!(dry.pruned_segments, vec!["seg1".to_string()]);
        assert!(dry.reclaimed_bytes > 0);
        assert!(objects_dir(dir.path()).join(&seg1.bodies_object).exists());

        // Real prune on a non-genesis chain (seg1 + seg2): seg1 is unlinked in O(1) after CURRENT flips!
        let dir2 = tempfile::tempdir().expect("tempdir2");
        let s1 = write_segment(dir2.path(), "s1", 10, 19);
        let s2 = write_segment(dir2.path(), "s2", 20, 29);
        let m2 = HistoryGenerationManifest {
            schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
            generation: 1,
            chain_id: 1,
            genesis_hash: hash_of(0),
            first_block: 10,
            last_block: 29,
            body_floor: 10,
            receipt_floor: 10,
            tx_index_floor: None,
            verified_through: 29,
            segments: vec![s1.clone(), s2.clone()],
            locator_dir: None,
        };
        publish_history_generation(dir2.path(), &m2, false).expect("pub2");
        let real = prune_mounted_segments_below(dir2.path(), 20, false)
            .expect("prune")
            .expect("some");
        assert!(!real.dry_run);
        assert_eq!(real.new_generation, Some(2));
        assert_eq!(real.pruned_segments, vec!["s1".to_string()]);
        assert!(!objects_dir(dir2.path()).join(&s1.bodies_object).exists());
        assert!(objects_dir(dir2.path()).join(&s2.bodies_object).exists());

        let reopened = HistorySegmentRouter::open_active(dir2.path(), Some(1), Some(hash_of(0)))
            .expect("reopen")
            .expect("active");
        assert_eq!(reopened.coverage().generation, 2);
        assert_eq!(reopened.coverage().first_block, 20);
        assert_eq!(reopened.body(15, hash_of(15)).expect("pruned"), None);
        assert_eq!(
            reopened.body(25, hash_of(25)).expect("kept"),
            Some(b"body-25".to_vec())
        );
    }

    #[test]
    fn router_rejects_swapped_or_gapped_segments_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s1 = write_segment(dir.path(), "s1", 10, 19);
        let mut s2 = write_segment(dir.path(), "s2", 20, 29);
        s2.parent_hash = hash_of(999); // Break parent_hash seam!

        let broken = HistoryGenerationManifest {
            schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
            generation: 1,
            chain_id: 1,
            genesis_hash: hash_of(0),
            first_block: 10,
            last_block: 29,
            body_floor: 10,
            receipt_floor: 10,
            tx_index_floor: None,
            verified_through: 29,
            segments: vec![s1, s2],
            locator_dir: None,
        };
        assert!(publish_history_generation(dir.path(), &broken, false).is_err());
        // CURRENT must NOT have been created on failure.
        assert!(
            !chain_history_root(dir.path())
                .join(CHAIN_HISTORY_CURRENT_FILE)
                .exists()
        );
    }
}
