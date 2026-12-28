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
//! - O(1) `unlink()` pruning: the retention floors are raised and the new generation is live,
//!   both durably, before any object only older generations list is unlinked; genesis block `#0`
//!   is never pruned (`LOWEST_PRUNABLE_BLOCK = 1`); `dry_run = true` performs zero mutations.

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
    history_file::{HistoryComponent, HistoryFileReader, HistoryFrameCache},
    tx_locator_v2::{CompactTxLocatorV2, TxLocatorCandidate},
};

pub const CHAIN_HISTORY_DIR: &str = "chain_history";
pub const CHAIN_HISTORY_CURRENT_FILE: &str = "CURRENT";
pub const CHAIN_HISTORY_GENERATIONS_DIR: &str = "generations";
pub const CHAIN_HISTORY_OBJECTS_DIR: &str = "objects";
pub const HISTORY_GENERATION_MANIFEST_FILE: &str = "history.json";
pub const HISTORY_GENERATION_SCHEMA_VERSION: u32 = 1;

/// Lowest block height eligible for history pruning (genesis `#0` is never pruned).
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
    /// The range `segments` covers. `last_block` is the block before `first_block` when every
    /// segment has been pruned.
    pub first_block: BlockNumber,
    pub last_block: BlockNumber,
    pub body_floor: BlockNumber,
    pub receipt_floor: BlockNumber,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_index_floor: Option<BlockNumber>,
    pub verified_through: BlockNumber,
    /// The segment of the genesis block, once pruning removed the ones right above it and it no
    /// longer joins `segments`. Only the genesis block is read from it: the rest of its blocks
    /// are below the retention floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genesis_segment: Option<MountedHistorySegmentDescriptor>,
    /// Contiguous, ascending.
    pub segments: Vec<MountedHistorySegmentDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator_dir: Option<String>,
}

impl MountedHistorySegmentDescriptor {
    /// File names under `objects/` this segment is made of.
    fn objects(&self) -> impl Iterator<Item = &str> {
        [
            Some(self.bodies_object.as_str()),
            Some(self.receipts_object.as_str()),
            self.bals_object.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
}

impl HistoryGenerationManifest {
    /// File names under `objects/` this generation needs.
    fn objects(&self) -> impl Iterator<Item = &str> {
        self.genesis_segment
            .iter()
            .chain(&self.segments)
            .flat_map(MountedHistorySegmentDescriptor::objects)
    }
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
    /// The lowest block whose history is kept, the genesis block aside.
    pub retained_first_block: BlockNumber,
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

impl MountedSegment {
    fn open(
        objects: &Path,
        manifest: &HistoryGenerationManifest,
        descriptor: &MountedHistorySegmentDescriptor,
        frame_cache: &Arc<HistoryFrameCache>,
    ) -> Result<Self, StoreError> {
        let open = |object: &str, component: HistoryComponent| {
            validate_safe_filename(object, "history object")?;
            let reader =
                HistoryFileReader::open_with_cache(&objects.join(object), Arc::clone(frame_cache))?;
            verify_reader_matches_descriptor(&reader, component, manifest, descriptor)?;
            Ok::<_, StoreError>(reader)
        };
        Ok(Self {
            bodies: open(&descriptor.bodies_object, HistoryComponent::Bodies)?,
            receipts: open(&descriptor.receipts_object, HistoryComponent::Receipts)?,
            bals: descriptor
                .bals_object
                .as_deref()
                .map(|object| open(object, HistoryComponent::BlockAccessLists))
                .transpose()?,
            descriptor: descriptor.clone(),
        })
    }
}

/// Immutable multi-segment router over verified [`HistoryFileReader`]s and an optional
/// [`CompactTxLocatorV2`].
pub struct HistorySegmentRouter {
    manifest: HistoryGenerationManifest,
    genesis_segment: Option<MountedSegment>,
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
        let manifest = read_generation_manifest(&gen_dir)?;
        if manifest.generation != generation {
            return Err(StoreError::Custom(format!(
                "history generation mismatch: manifest claims {}, dir is {generation}",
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
        Self::open(
            datadir,
            manifest,
            &gen_dir,
            verify_full_locator_sha256,
            &HistoryFrameCache::shared(),
        )
    }

    /// Checks `manifest` and opens every file it lists, with its locator read from
    /// `locator_parent`. Every segment keeps the frames read from it in `frame_cache`.
    fn open(
        datadir: &Path,
        manifest: HistoryGenerationManifest,
        locator_parent: &Path,
        verify_full_locator_sha256: bool,
        frame_cache: &Arc<HistoryFrameCache>,
    ) -> Result<Self, StoreError> {
        validate_generation_manifest(&manifest)?;
        let objects = objects_dir(datadir);
        let open_segment =
            |descriptor| MountedSegment::open(&objects, &manifest, descriptor, frame_cache);
        let genesis_segment = manifest
            .genesis_segment
            .as_ref()
            .map(open_segment)
            .transpose()?;
        let segments = manifest
            .segments
            .iter()
            .map(open_segment)
            .collect::<Result<Vec<_>, _>>()?;
        let has_bals = !segments.is_empty() && segments.iter().all(|seg| seg.bals.is_some());

        let locator = match &manifest.locator_dir {
            Some(rel_dir) => {
                validate_safe_filename(rel_dir, "locator_dir")?;
                let loc = CompactTxLocatorV2::open(
                    &locator_parent.join(rel_dir),
                    verify_full_locator_sha256,
                )?;
                if let Some(floor) = manifest.tx_index_floor
                    && (loc.first_block() > floor || loc.last_block() < manifest.verified_through)
                {
                    return Err(StoreError::Custom(format!(
                        "mounted CompactTxLocatorV2 range {}..={} does not cover advertised tx_index_floor..=verified_through {}..={}",
                        loc.first_block(),
                        loc.last_block(),
                        floor,
                        manifest.verified_through
                    )));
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
            genesis_segment,
            segments,
            locator,
            has_bals,
        })
    }

    pub fn manifest(&self) -> &HistoryGenerationManifest {
        &self.manifest
    }

    fn locate_segment(&self, number: BlockNumber) -> Option<&MountedSegment> {
        if number == 0 && self.genesis_segment.is_some() {
            return self.genesis_segment.as_ref();
        }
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
        let Some(locator) = &self.locator else {
            return Ok(Vec::new());
        };
        // The locator still names the transactions of the segments pruned since it was built.
        let mut candidates = locator.lookup_candidates(tx_hash)?;
        candidates.retain(|candidate| self.locate_segment(candidate.block_number).is_some());
        Ok(candidates)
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

fn read_generation_manifest(gen_dir: &Path) -> Result<HistoryGenerationManifest, StoreError> {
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
    serde_json::from_slice(&raw)
        .map_err(|e| StoreError::Custom(format!("malformed {}: {e}", manifest_path.display())))
}

fn validate_generation_manifest(manifest: &HistoryGenerationManifest) -> Result<(), StoreError> {
    if manifest.schema_version != HISTORY_GENERATION_SCHEMA_VERSION {
        return Err(StoreError::Custom(format!(
            "unsupported history generation schema_version {}",
            manifest.schema_version
        )));
    }
    if let Some(seg) = &manifest.genesis_segment
        && (seg.first_block != 0
            || seg.first_hash != manifest.genesis_hash
            || seg.last_block >= manifest.first_block)
    {
        return Err(StoreError::Custom(format!(
            "genesis history segment '{}' ({}..={}, first hash {:#x}) does not start at the \
             genesis block or reaches the retained blocks from {}",
            seg.id, seg.first_block, seg.last_block, seg.first_hash, manifest.first_block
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
    // Opened BEFORE flipping CURRENT so an invalid generation can NEVER go live.
    let router = stage_history_generation(datadir, manifest, verify_full_locator_sha256)?;
    activate_history_generation(datadir, manifest.generation)?;
    Ok(Arc::new(router))
}

/// Durably writes the manifest of a generation that is not live, and opens it.
fn stage_history_generation(
    datadir: &Path,
    manifest: &HistoryGenerationManifest,
    verify_full_locator_sha256: bool,
) -> Result<HistorySegmentRouter, StoreError> {
    let gen_dir = generation_dir(datadir, manifest.generation);
    create_dir_all(&gen_dir)?;
    create_dir_all(&objects_dir(datadir))?;
    let json = serde_json::to_vec_pretty(manifest)
        .map_err(|e| StoreError::Custom(format!("serialize history generation manifest: {e}")))?;
    write_file_atomic(&gen_dir, HISTORY_GENERATION_MANIFEST_FILE, &json)?;
    let root = chain_history_root(datadir);
    for dir in [&root.join(CHAIN_HISTORY_GENERATIONS_DIR), &root, datadir] {
        sync_dir(dir)?;
    }
    HistorySegmentRouter::open_generation(
        datadir,
        manifest.generation,
        Some(manifest.chain_id),
        Some(manifest.genesis_hash),
        verify_full_locator_sha256,
    )
}

/// Durably makes `generation` the one [`HistorySegmentRouter::open_active`] opens.
fn activate_history_generation(datadir: &Path, generation: u64) -> Result<(), StoreError> {
    write_file_atomic(
        &chain_history_root(datadir),
        CHAIN_HISTORY_CURRENT_FILE,
        format!("{}\n", generation_dir_name(generation)).as_bytes(),
    )
}

fn create_dir_all(dir: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(dir)
        .map_err(|e| StoreError::Custom(format!("create {}: {e}", dir.display())))
}

/// Replaces `dir/name` with `contents`: once this returns, a crash leaves the new file, and
/// before, the old one.
fn write_file_atomic(dir: &Path, name: &str, contents: &[u8]) -> Result<(), StoreError> {
    let path = dir.join(name);
    let tmp = dir.join(format!(".{name}.tmp.{}", std::process::id()));
    let written = File::create(&tmp).and_then(|mut file| {
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp, &path)
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(StoreError::Custom(format!("write {}: {e}", path.display())));
    }
    sync_dir(dir)
}

/// Makes the entries of `dir` durable.
pub(crate) fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| StoreError::Custom(format!("fsync {}: {e}", dir.display())))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// The generations written under `datadir`, live or not.
fn generation_numbers(datadir: &Path) -> Result<Vec<u64>, StoreError> {
    let dir = chain_history_root(datadir).join(CHAIN_HISTORY_GENERATIONS_DIR);
    let failed = |e: std::io::Error| StoreError::Custom(format!("list {}: {e}", dir.display()));
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(failed(e)),
    };
    let mut generations = Vec::new();
    for entry in entries {
        let name = entry.map_err(failed)?.file_name();
        if let Some(generation) = name.to_str().and_then(|name| name.parse().ok()) {
            generations.push(generation);
        }
    }
    Ok(generations)
}

/// A number no generation under `datadir` has, so that writing it changes none of them.
pub fn next_history_generation(datadir: &Path) -> Result<u64, StoreError> {
    generation_numbers(datadir)?
        .into_iter()
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| StoreError::Custom("history generation counter overflow".into()))
}

/// Deletes every generation other than `live`, which must be the durable `CURRENT` one, along
/// with the objects that only they list. Also finishes the work of a run that stopped midway.
pub fn retire_superseded_generations(
    datadir: &Path,
    live: &HistoryGenerationManifest,
) -> Result<(), StoreError> {
    let in_use: HashSet<&str> = live.objects().collect();
    let objects = objects_dir(datadir);
    for generation in generation_numbers(datadir)? {
        if generation == live.generation {
            continue;
        }
        let gen_dir = generation_dir(datadir, generation);
        // A generation that stopped before its manifest was written lists nothing.
        if gen_dir.join(HISTORY_GENERATION_MANIFEST_FILE).exists() {
            for object in read_generation_manifest(&gen_dir)?.objects() {
                validate_safe_filename(object, "history object")?;
                if in_use.contains(object) {
                    continue;
                }
                let path = objects.join(object);
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(StoreError::Custom(format!(
                            "delete {}: {e}",
                            path.display()
                        )));
                    }
                }
            }
            // The manifest goes last: it is what names the objects still to delete.
            sync_dir(&objects)?;
        }
        fs::remove_dir_all(&gen_dir)
            .map_err(|e| StoreError::Custom(format!("delete {}: {e}", gen_dir.display())))?;
    }
    Ok(())
}

/// Makes the files of `from`, which are never written again, appear in the new directory `to`.
fn link_files(from: &Path, to: &Path) -> Result<(), StoreError> {
    create_dir_all(to)?;
    let failed = |e: std::io::Error| {
        StoreError::Custom(format!(
            "link {} into {}: {e}",
            from.display(),
            to.display()
        ))
    };
    for entry in fs::read_dir(from).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let target = to.join(entry.file_name());
        // Not every filesystem has hard links.
        if fs::hard_link(entry.path(), &target).is_err() {
            fs::copy(entry.path(), &target).map_err(failed)?;
            File::open(&target)
                .and_then(|file| file.sync_all())
                .map_err(failed)?;
        }
    }
    sync_dir(to)
}

/// Computes and optionally executes O(1) `unlink()` pruning of mounted immutable segments whose
/// entire block range lies strictly below `barrier_block`.
///
/// `raise_floors` is given the lowest block kept, the genesis block aside, and must durably
/// record that no history below it is served.
///
/// # Safety invariants (EIP-4444 retention parity)
/// - Genesis block `#0` is NEVER pruned (`LOWEST_PRUNABLE_BLOCK = 1`): any segment holding
///   block `0` is preserved intact.
/// - The resulting generation is opened in full first, so `dry_run == true`, which performs ZERO
///   filesystem writes or unlinks, fails wherever the real run would.
/// - Otherwise the floors are raised BEFORE the new generation goes live, and both are durable
///   BEFORE any object is unlinked. A crash at any point leaves a valid generation, and no block
///   that is gone but still advertised; running this again finishes the job.
pub fn prune_mounted_segments_below(
    datadir: &Path,
    barrier_block: BlockNumber,
    dry_run: bool,
    raise_floors: impl FnOnce(BlockNumber) -> Result<(), StoreError>,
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

    let mut report = HistoryPruneReport {
        dry_run,
        barrier_block: effective_barrier,
        previous_generation: manifest.generation,
        new_generation: None,
        pruned_segments: pruned.iter().map(|seg| seg.id.clone()).collect(),
        reclaimed_bytes: 0,
        retained_first_block: manifest.first_block,
    };
    let Some(last_pruned) = pruned.last() else {
        if !dry_run {
            retire_superseded_generations(datadir, manifest)?;
        }
        return Ok(Some(report));
    };
    let floor = last_pruned
        .last_block
        .checked_add(1)
        .ok_or_else(|| StoreError::Custom("history retention floor overflow".into()))?;
    report.retained_first_block = floor;

    // What is pruned cuts the genesis segment off from the rest.
    let genesis_segment = if retained.first().is_some_and(|seg| seg.first_block == 0) {
        Some(retained.remove(0))
    } else {
        manifest.genesis_segment.clone()
    };
    let has_locator = !retained.is_empty() && manifest.locator_dir.is_some();
    let next_manifest = HistoryGenerationManifest {
        schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
        generation: next_history_generation(datadir)?,
        chain_id: manifest.chain_id,
        genesis_hash: manifest.genesis_hash,
        first_block: floor,
        last_block: manifest.last_block,
        body_floor: manifest.body_floor.max(floor),
        receipt_floor: manifest.receipt_floor.max(floor),
        tx_index_floor: manifest
            .tx_index_floor
            .filter(|_| has_locator)
            .map(|tx_floor| tx_floor.max(floor)),
        verified_through: manifest.verified_through,
        genesis_segment,
        segments: retained,
        locator_dir: manifest.locator_dir.clone().filter(|_| has_locator),
    };
    let previous_dir = generation_dir(datadir, manifest.generation);
    HistorySegmentRouter::open(
        datadir,
        next_manifest.clone(),
        &previous_dir,
        false,
        &HistoryFrameCache::shared(),
    )?;

    let kept: HashSet<&str> = next_manifest.objects().collect();
    let objects = objects_dir(datadir);
    report.reclaimed_bytes = pruned
        .iter()
        .flat_map(MountedHistorySegmentDescriptor::objects)
        .filter(|object| !kept.contains(object))
        .filter_map(|object| fs::symlink_metadata(objects.join(object)).ok())
        .fold(0, |total, meta| total.saturating_add(meta.len()));
    if dry_run {
        return Ok(Some(report));
    }

    if let Some(locator) = &next_manifest.locator_dir {
        link_files(
            &previous_dir.join(locator),
            &generation_dir(datadir, next_manifest.generation).join(locator),
        )?;
    }
    stage_history_generation(datadir, &next_manifest, false)?;
    raise_floors(floor)?;
    activate_history_generation(datadir, next_manifest.generation)?;
    retire_superseded_generations(datadir, &next_manifest)?;

    report.new_generation = Some(next_manifest.generation);
    Ok(Some(report))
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
            genesis_segment: None,
            segments: vec![seg0, seg1.clone(), seg2],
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
        let dry = prune_mounted_segments_below(dir.path(), 20, true, |_| Ok(()))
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
            genesis_segment: None,
            segments: vec![s1.clone(), s2.clone()],
            locator_dir: None,
        };
        publish_history_generation(dir2.path(), &m2, false).expect("pub2");
        let real = prune_mounted_segments_below(dir2.path(), 20, false, |_| Ok(()))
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

    /// Publishes a first generation of contiguous segments of ten blocks each, from `first` on.
    fn publish_segments(datadir: &Path, first: u64, count: u64) -> HistoryGenerationManifest {
        let segments: Vec<_> = (0..count)
            .map(|i| {
                let start = first + 10 * i;
                write_segment(datadir, &format!("seg-{start}"), start, start + 9)
            })
            .collect();
        let manifest = HistoryGenerationManifest {
            schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
            generation: 1,
            chain_id: 1,
            genesis_hash: hash_of(0),
            first_block: first,
            last_block: first + 10 * count - 1,
            body_floor: first,
            receipt_floor: first,
            tx_index_floor: None,
            verified_through: first + 10 * count - 1,
            genesis_segment: None,
            segments,
            locator_dir: None,
        };
        publish_history_generation(datadir, &manifest, false).expect("publish");
        manifest
    }

    fn open(datadir: &Path) -> Arc<HistorySegmentRouter> {
        HistorySegmentRouter::open_active(datadir, Some(1), Some(hash_of(0)))
            .expect("open")
            .expect("active")
    }

    /// The blocks up to `last` that `router` gives the body and receipts of.
    fn served(router: &HistorySegmentRouter, last: u64) -> Vec<u64> {
        (0..=last)
            .filter(|&block| {
                let body = router.body(block, hash_of(block)).expect("body");
                let receipts = router.receipts(block, hash_of(block)).expect("receipts");
                assert_eq!(body.is_some(), receipts.is_some(), "block {block}");
                body.is_some()
            })
            .collect()
    }

    fn files(datadir: &Path) -> Vec<PathBuf> {
        fn walk(dir: &Path, into: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).expect("read dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    walk(&path, into);
                }
                into.push(path);
            }
        }
        let mut files = Vec::new();
        walk(datadir, &mut files);
        files.sort();
        files
    }

    #[test]
    fn pruning_the_middle_keeps_the_genesis_block_apart_from_the_retained_range() {
        let dir = tempfile::tempdir().expect("tempdir");
        publish_segments(dir.path(), 0, 4);

        let mut raised = Vec::new();
        let report = prune_mounted_segments_below(dir.path(), 25, false, |floor| {
            raised.push(floor);
            Ok(())
        })
        .expect("prune")
        .expect("report");

        assert_eq!(report.pruned_segments, ["seg-10"]);
        assert_eq!(report.retained_first_block, 20);
        assert_eq!(raised, [20]);
        let router = open(dir.path());
        let coverage = router.coverage();
        assert_eq!((coverage.first_block, coverage.last_block), (20, 39));
        assert_eq!((coverage.body_floor, coverage.receipt_floor), (20, 20));
        // Blocks 1 to 9 share the genesis segment, but they are below the floor.
        let expected: Vec<u64> = std::iter::once(0).chain(20..=39).collect();
        assert_eq!(served(&router, 45), expected);

        // Pruning goes on from there.
        let report = prune_mounted_segments_below(dir.path(), 30, false, |_| Ok(()))
            .expect("prune again")
            .expect("report");
        assert_eq!(report.pruned_segments, ["seg-20"]);
        let expected: Vec<u64> = std::iter::once(0).chain(30..=39).collect();
        assert_eq!(served(&open(dir.path()), 45), expected);
    }

    #[test]
    fn pruning_all_but_the_genesis_segment_raises_the_floor_above_what_is_gone() {
        for barrier in [20, 1_000] {
            let dir = tempfile::tempdir().expect("tempdir");
            publish_segments(dir.path(), 0, 2);

            let mut raised = Vec::new();
            let report = prune_mounted_segments_below(dir.path(), barrier, false, |floor| {
                raised.push(floor);
                Ok(())
            })
            .expect("prune")
            .expect("report");

            // Block 20 is the first one the files never held: pruning takes nothing from there on,
            // however high the barrier is.
            assert_eq!(report.retained_first_block, 20);
            assert_eq!(raised, [20]);
            let router = open(dir.path());
            assert_eq!(router.coverage().body_floor, 20);
            assert_eq!(router.coverage().receipt_floor, 20);
            assert_eq!(router.coverage().segment_count, 0);
            assert_eq!(served(&router, 25), [0]);
        }
    }

    #[test]
    fn nothing_is_unlinked_before_the_floors_are_raised() {
        let dir = tempfile::tempdir().expect("tempdir");
        publish_segments(dir.path(), 0, 3);
        let objects = objects_dir(dir.path());

        // As if the process stopped, or the write failed, right there.
        let error = prune_mounted_segments_below(dir.path(), 20, false, |_| {
            assert!(objects.join("seg-10.bodies").exists());
            assert!(objects.join("seg-10.receipts").exists());
            assert_eq!(open(dir.path()).coverage().generation, 1, "live too early");
            Err(StoreError::Custom("floors not raised".into()))
        })
        .expect_err("the failure is reported");

        assert!(error.to_string().contains("floors not raised"));
        assert_eq!(open(dir.path()).coverage().generation, 1);
        assert_eq!(served(&open(dir.path()), 29), (0..=29).collect::<Vec<_>>());

        // Running it again completes it, and leaves nothing of the first attempt.
        prune_mounted_segments_below(dir.path(), 20, false, |_| Ok(())).expect("second run");
        let live = open(dir.path()).coverage().generation;
        assert_eq!(generation_numbers(dir.path()).expect("list"), [live]);
        assert!(!objects.join("seg-10.bodies").exists());
    }

    #[test]
    fn a_prune_stopped_before_unlinking_is_finished_by_the_next_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = publish_segments(dir.path(), 10, 2);
        let next = HistoryGenerationManifest {
            generation: 2,
            first_block: 20,
            body_floor: 20,
            receipt_floor: 20,
            segments: first.segments[1..].to_vec(),
            ..first
        };
        publish_history_generation(dir.path(), &next, false).expect("publish");
        let left = objects_dir(dir.path()).join("seg-10.bodies");

        prune_mounted_segments_below(dir.path(), 20, true, |_| Ok(())).expect("dry run");
        assert!(left.exists(), "a dry run deleted a file");
        let report = prune_mounted_segments_below(dir.path(), 20, false, |_| Ok(()))
            .expect("prune")
            .expect("report");

        assert_eq!(report.new_generation, None);
        assert!(!left.exists());
        assert_eq!(served(&open(dir.path()), 29), (20..=29).collect::<Vec<_>>());
        assert_eq!(generation_numbers(dir.path()).expect("list"), [2]);
    }

    #[test]
    fn a_dry_run_writes_nothing_and_announces_what_the_real_one_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        publish_segments(dir.path(), 0, 3);
        let before = files(dir.path());

        let dry_run = prune_mounted_segments_below(dir.path(), 20, true, |_| {
            panic!("a dry run raised the floors")
        })
        .expect("dry run")
        .expect("report");
        assert_eq!(files(dir.path()), before);

        let real = prune_mounted_segments_below(dir.path(), 20, false, |_| Ok(()))
            .expect("prune")
            .expect("report");
        assert_eq!(
            HistoryPruneReport {
                dry_run: false,
                new_generation: Some(2),
                ..dry_run
            },
            real
        );
    }

    #[test]
    fn every_segment_keeps_its_frames_in_the_cache_of_the_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        let manifest = publish_segments(dir.path(), 0, 12);
        // One block of the 24 files takes far more than this.
        let cache = Arc::new(HistoryFrameCache::new(1_024));
        let router = HistorySegmentRouter::open(
            dir.path(),
            manifest,
            &generation_dir(dir.path(), 1),
            false,
            &cache,
        )
        .expect("open");
        for block in 0..120 {
            assert!(router.body(block, hash_of(block)).expect("body").is_some());
            assert!(
                router
                    .receipts(block, hash_of(block))
                    .expect("receipts")
                    .is_some()
            );
            assert!(cache.cached_bytes() > 0, "read past the cache");
            assert!(cache.cached_bytes() <= 1_024);
        }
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
            genesis_segment: None,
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
