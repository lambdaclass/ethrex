//! Read-only immutable archive segment mounting (`SegmentRouter`).
//!
//! A segmented archive keeps N immutable, strictly read-only historical RocksDB segments under
//! `<archive_dir>/segments/` (registered atomically in `<archive_dir>/segments.json`) alongside
//! the writable tip RocksDB at `<archive_dir>/`. This enables zero-merge Snapshot Sync restore
//! with bounded shared block-cache memory and fail-closed seam verification on open.

use std::{
    fs::{self, File},
    io::Write,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use ethrex_common::{H256, types::BlockNumber};
use ethrex_storage::error::StoreError;
use rocksdb::{Cache, ColumnFamilyDescriptor, DB, Options};
use serde::{Deserialize, Serialize};

use crate::{
    index::{BlockHeaderRecord, HEADER_TAG, index_key},
    keys::HistorySchema,
    native_merkle::NATIVE_MERKLE_CFS,
    store::{
        ARCHIVE_META, ARCHIVE_MODE_KEY, ArchiveMode, ArchivePivotBase, BLOCK_REVERSE_INDEX,
        HIGHEST_BLOCK_KEY, HISTORY_COLUMN_FAMILIES, LOWEST_BLOCK_KEY, PENDING_REORG_KEY,
        PIVOT_BASE_KEY, SCHEMA_VERSION_KEY, TRIE_CHECKPOINT_STRIDE_KEY, column_family,
        column_family_options, decode_be8, rocksdb_error,
    },
};

/// File name of the atomic segment registry inside an archive directory.
pub const SEGMENTS_MANIFEST_FILE: &str = "segments.json";
/// Current schema version of [`SegmentsManifest`].
pub const SEGMENTS_MANIFEST_VERSION: u32 = 1;
/// Hard cap on simultaneously mounted immutable segments to bound file descriptors and lookup fanout.
pub const MAX_MOUNTED_SEGMENTS: usize = 64;
/// Per-segment `max_open_files` cap so mounted read-only segments stay within host FD limits.
const SEGMENT_MAX_OPEN_FILES: i32 = 4096;

/// On-disk JSON registry describing immutable historical archive segments mounted beneath a
/// writable tip archive directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentsManifest {
    pub version: u32,
    pub mode: String,
    pub schema_version: u64,
    pub trie_stride: u64,
    pub segments: Vec<SegmentDescriptor>,
}

/// One immutable historical archive segment in [`SegmentsManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentDescriptor {
    pub id: String,
    /// Relative path beneath the parent archive directory (e.g. `segments/seg-00000000-23928888`).
    pub path: String,
    pub start_block: BlockNumber,
    pub end_block: BlockNumber,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_hash: Option<H256>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_state_root: Option<H256>,
    pub end_hash: H256,
    pub end_state_root: H256,
}

/// A validated, open, strictly read-only immutable archive segment.
#[derive(Debug)]
pub struct MountedSegment {
    pub id: String,
    pub path: PathBuf,
    pub start_block: BlockNumber,
    pub end_block: BlockNumber,
    pub start_hash: Option<H256>,
    pub start_state_root: Option<H256>,
    pub end_hash: H256,
    pub end_state_root: H256,
    pub db: Arc<DB>,
}

impl SegmentsManifest {
    /// Writes the manifest atomically (`temp -> sync_data -> rename -> dir fsync`) to
    /// `<archive_dir>/segments.json`.
    pub fn write_atomic(&self, archive_dir: &Path) -> Result<(), StoreError> {
        if self.version != SEGMENTS_MANIFEST_VERSION {
            return Err(StoreError::Custom(format!(
                "unsupported segments manifest version {}",
                self.version
            )));
        }
        if self.segments.len() > MAX_MOUNTED_SEGMENTS {
            return Err(StoreError::Custom(format!(
                "segments manifest has {} segments (max {MAX_MOUNTED_SEGMENTS})",
                self.segments.len()
            )));
        }
        for seg in &self.segments {
            validate_relative_segment_path(&seg.path)?;
        }
        let target = archive_dir.join(SEGMENTS_MANIFEST_FILE);
        let tmp = archive_dir.join(format!(
            ".{SEGMENTS_MANIFEST_FILE}.tmp.{}",
            std::process::id()
        ));
        let json = serde_json::to_vec_pretty(self).map_err(|e| {
            StoreError::Custom(format!("failed to serialize segments manifest: {e}"))
        })?;
        let mut file = File::create(&tmp).map_err(|e| {
            StoreError::Custom(format!(
                "failed to create temp segments manifest {}: {e}",
                tmp.display()
            ))
        })?;
        file.write_all(&json).map_err(|e| {
            StoreError::Custom(format!(
                "failed to write temp segments manifest {}: {e}",
                tmp.display()
            ))
        })?;
        file.sync_data().map_err(|e| {
            StoreError::Custom(format!(
                "failed to fsync temp segments manifest {}: {e}",
                tmp.display()
            ))
        })?;
        drop(file);
        fs::rename(&tmp, &target).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            StoreError::Custom(format!(
                "failed to publish segments manifest {}: {e}",
                target.display()
            ))
        })?;
        if let Ok(dir) = File::open(archive_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Reads `<archive_dir>/segments.json` if it exists (rejecting symlinks).
    pub fn read_if_present(archive_dir: &Path) -> Result<Option<Self>, StoreError> {
        let path = archive_dir.join(SEGMENTS_MANIFEST_FILE);
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat segments manifest {}: {err}",
                    path.display()
                )));
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(StoreError::Custom(format!(
                        "refusing non-regular or symlinked segments manifest {}",
                        path.display()
                    )));
                }
            }
        }
        let bytes = fs::read(&path).map_err(|e| {
            StoreError::Custom(format!(
                "failed to read segments manifest {}: {e}",
                path.display()
            ))
        })?;
        let manifest: Self = serde_json::from_slice(&bytes).map_err(|e| {
            StoreError::Custom(format!(
                "malformed segments manifest {}: {e}",
                path.display()
            ))
        })?;
        Ok(Some(manifest))
    }
}

/// Validates that a segment path is strictly relative, clean (no `..`, root, prefix, or trailing
/// separator), and cannot escape the parent archive directory.
pub fn validate_relative_segment_path(rel: &str) -> Result<PathBuf, StoreError> {
    if rel.is_empty() || rel.ends_with('/') || rel.ends_with('\\') {
        return Err(StoreError::Custom(format!(
            "invalid archive segment path {rel:?}: must be non-empty without trailing separator"
        )));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(StoreError::Custom(format!(
            "invalid archive segment path {rel:?}: absolute paths are forbidden"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(StoreError::Custom(format!(
                    "invalid archive segment path {rel:?}: path traversal components are forbidden"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(StoreError::Custom(format!(
            "invalid archive segment path {rel:?}: empty after normalization"
        )));
    }
    Ok(clean)
}

/// Checks that no path component from `base` down through `rel` is a symlink, and returns the
/// resolved directory path.
fn verify_no_symlink_dir(base: &Path, rel: &Path) -> Result<PathBuf, StoreError> {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        let meta = fs::symlink_metadata(&cur).map_err(|e| {
            StoreError::Custom(format!(
                "archive segment path {} is inaccessible: {e}",
                cur.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(StoreError::Custom(format!(
                "refusing symlinked or non-directory archive segment path {}",
                cur.display()
            )));
        }
    }
    Ok(cur)
}

/// Opens and fail-closed validates all immutable segments declared in `<archive_dir>/segments.json`
/// against the writable tip archive's `mode`, `schema`, `stride`, `tip_lowest`, and `tip_pivot`.
#[allow(clippy::too_many_arguments)]
pub fn open_mounted_segments(
    archive_dir: &Path,
    expected_mode: ArchiveMode,
    expected_schema: HistorySchema,
    expected_stride: u64,
    tip_lowest: Option<BlockNumber>,
    tip_highest: Option<BlockNumber>,
    tip_pivot: Option<ArchivePivotBase>,
    shared_cache: &Cache,
) -> Result<Vec<MountedSegment>, StoreError> {
    let Some(manifest) = SegmentsManifest::read_if_present(archive_dir)? else {
        return Ok(Vec::new());
    };
    if manifest.version != SEGMENTS_MANIFEST_VERSION {
        return Err(StoreError::Custom(format!(
            "unsupported segments manifest version {} (expected {SEGMENTS_MANIFEST_VERSION})",
            manifest.version
        )));
    }
    if manifest.mode != expected_mode.to_string() {
        return Err(StoreError::Custom(format!(
            "segments manifest mode {:?} does not match archive mode {}",
            manifest.mode, expected_mode
        )));
    }
    if manifest.schema_version != expected_schema.version() {
        return Err(StoreError::Custom(format!(
            "segments manifest schema version {} does not match archive schema {}",
            manifest.schema_version,
            expected_schema.version()
        )));
    }
    if expected_mode == ArchiveMode::Sparse && manifest.trie_stride != expected_stride {
        return Err(StoreError::Custom(format!(
            "segments manifest trie_stride {} does not match archive stride {}",
            manifest.trie_stride, expected_stride
        )));
    }
    if manifest.segments.is_empty() {
        return Ok(Vec::new());
    }
    if manifest.segments.len() > MAX_MOUNTED_SEGMENTS {
        return Err(StoreError::Custom(format!(
            "segments manifest declares {} segments, exceeding limit {MAX_MOUNTED_SEGMENTS}",
            manifest.segments.len()
        )));
    }

    let mut mounted = Vec::with_capacity(manifest.segments.len());
    for (idx, desc) in manifest.segments.iter().enumerate() {
        if desc.start_block >= desc.end_block {
            return Err(StoreError::Custom(format!(
                "archive segment {:?} has invalid block range {}..={}",
                desc.id, desc.start_block, desc.end_block
            )));
        }
        if idx > 0 {
            let prev = &manifest.segments[idx - 1];
            if prev.end_block != desc.start_block {
                return Err(StoreError::Custom(format!(
                    "non-contiguous archive segments: {:?} ends at {} but {:?} starts at {}",
                    prev.id, prev.end_block, desc.id, desc.start_block
                )));
            }
            if desc.start_hash != Some(prev.end_hash) {
                return Err(StoreError::Custom(format!(
                    "archive segment seam hash mismatch at block {} between {:?} ({:#x}) and {:?} ({:?})",
                    desc.start_block, prev.id, prev.end_hash, desc.id, desc.start_hash
                )));
            }
            if desc.start_state_root != Some(prev.end_state_root) {
                return Err(StoreError::Custom(format!(
                    "archive segment seam state_root mismatch at block {} between {:?} ({:#x}) and {:?} ({:?})",
                    desc.start_block, prev.id, prev.end_state_root, desc.id, desc.start_state_root
                )));
            }
        }

        let rel = validate_relative_segment_path(&desc.path)?;
        let seg_path = verify_no_symlink_dir(archive_dir, &rel)?;
        if !seg_path.join("CURRENT").is_file() {
            return Err(StoreError::Custom(format!(
                "archive segment {:?} at {} is missing RocksDB CURRENT file",
                desc.id,
                seg_path.display()
            )));
        }

        let existing_cfs = DB::list_cf(&Options::default(), &seg_path).map_err(rocksdb_error)?;
        let mut cf_names: Vec<&str> = HISTORY_COLUMN_FAMILIES
            .iter()
            .copied()
            .chain([BLOCK_REVERSE_INDEX, ARCHIVE_META])
            .collect();
        for name in NATIVE_MERKLE_CFS {
            if existing_cfs.iter().any(|existing| existing == name) {
                cf_names.push(name);
            }
        }

        let mut ro_opts = Options::default();
        ro_opts.set_max_open_files(SEGMENT_MAX_OPEN_FILES);
        let descriptors = cf_names.into_iter().map(|name| {
            ColumnFamilyDescriptor::new(
                name,
                column_family_options(shared_cache, name, expected_schema),
            )
        });
        let db = DB::open_cf_descriptors_read_only(&ro_opts, &seg_path, descriptors, false)
            .map_err(rocksdb_error)?;

        // Fail-closed metadata verification against descriptor and tip archive parameters.
        let meta = column_family(&db, ARCHIVE_META)?;
        if db
            .get_cf(meta, PENDING_REORG_KEY)
            .map_err(rocksdb_error)?
            .is_some()
        {
            return Err(StoreError::Custom(format!(
                "immutable archive segment {:?} contains an unapplied staged reorg",
                desc.id
            )));
        }
        let seg_schema = db
            .get_cf(meta, SCHEMA_VERSION_KEY)
            .map_err(rocksdb_error)?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "archive segment {:?} is missing schema version metadata",
                    desc.id
                ))
            })?;
        if decode_be8(&seg_schema, "segment schema version")? != expected_schema.version() {
            return Err(StoreError::Custom(format!(
                "archive segment {:?} schema version mismatch",
                desc.id
            )));
        }
        let seg_mode = db
            .get_cf(meta, ARCHIVE_MODE_KEY)
            .map_err(rocksdb_error)?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "archive segment {:?} is missing mode metadata",
                    desc.id
                ))
            })?;
        let seg_mode = match seg_mode.as_slice() {
            [b] => ArchiveMode::from_byte(*b)?,
            _ => {
                return Err(StoreError::Custom(format!(
                    "archive segment {:?} has malformed mode metadata",
                    desc.id
                )));
            }
        };
        if seg_mode != expected_mode {
            return Err(StoreError::Custom(format!(
                "archive segment {:?} has mode {seg_mode}, expected {expected_mode}",
                desc.id
            )));
        }
        if expected_mode == ArchiveMode::Sparse {
            let seg_stride = db
                .get_cf(meta, TRIE_CHECKPOINT_STRIDE_KEY)
                .map_err(rocksdb_error)?
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "sparse archive segment {:?} is missing trie_stride metadata",
                        desc.id
                    ))
                })?;
            let seg_stride = decode_be8(&seg_stride, "segment trie stride")?;
            if seg_stride != expected_stride {
                return Err(StoreError::Custom(format!(
                    "sparse archive segment {:?} has stride {seg_stride}, expected {expected_stride}",
                    desc.id
                )));
            }
        }

        let seg_lowest = db
            .get_cf(meta, LOWEST_BLOCK_KEY)
            .map_err(rocksdb_error)?
            .map(|b| decode_be8(&b, "segment lowest block"))
            .transpose()?;
        let seg_highest = db
            .get_cf(meta, HIGHEST_BLOCK_KEY)
            .map_err(rocksdb_error)?
            .map(|b| decode_be8(&b, "segment highest block"))
            .transpose()?;
        if seg_lowest != Some(desc.start_block) || seg_highest != Some(desc.end_block) {
            return Err(StoreError::Custom(format!(
                "archive segment {:?} bounds mismatch: DB holds {:?}..={:?}, manifest declares {}..={}",
                desc.id, seg_lowest, seg_highest, desc.start_block, desc.end_block
            )));
        }

        if desc.start_block > 0 {
            let pivot_bytes = db
                .get_cf(meta, PIVOT_BASE_KEY)
                .map_err(rocksdb_error)?
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "non-genesis archive segment {:?} starting at {} is missing PIVOT_BASE_KEY",
                        desc.id, desc.start_block
                    ))
                })?;
            let pivot = ArchivePivotBase::decode(&pivot_bytes)?;
            if pivot.block_number != desc.start_block
                || Some(pivot.block_hash) != desc.start_hash
                || Some(pivot.state_root) != desc.start_state_root
            {
                return Err(StoreError::Custom(format!(
                    "archive segment {:?} pivot mismatch at block {}: DB holds ({:#x}, {:#x}), manifest declares ({:?}, {:?})",
                    desc.id,
                    desc.start_block,
                    pivot.block_hash,
                    pivot.state_root,
                    desc.start_hash,
                    desc.start_state_root
                )));
            }
        }

        let rev_cf = column_family(&db, BLOCK_REVERSE_INDEX)?;
        let end_hdr_bytes = db
            .get_cf(rev_cf, index_key(desc.end_block, HEADER_TAG))
            .map_err(rocksdb_error)?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "archive segment {:?} is missing end block {} header record",
                    desc.id, desc.end_block
                ))
            })?;
        let end_hdr = BlockHeaderRecord::decode(&end_hdr_bytes)?;
        if end_hdr.block_hash != desc.end_hash {
            return Err(StoreError::Custom(format!(
                "archive segment {:?} end block {} hash mismatch: DB has {:#x}, manifest declares {:#x}",
                desc.id, desc.end_block, end_hdr.block_hash, desc.end_hash
            )));
        }

        mounted.push(MountedSegment {
            id: desc.id.clone(),
            path: seg_path,
            start_block: desc.start_block,
            end_block: desc.end_block,
            start_hash: desc.start_hash,
            start_state_root: desc.start_state_root,
            end_hash: desc.end_hash,
            end_state_root: desc.end_state_root,
            db: Arc::new(db),
        });
    }

    // Bind the last immutable segment strictly to the writable tip archive's lower bound & pivot.
    if let Some(last) = mounted.last() {
        if tip_lowest != Some(last.end_block) {
            return Err(StoreError::Custom(format!(
                "writable tip archive lowest block ({tip_lowest:?}) does not match last immutable segment {:?} end block {}",
                last.id, last.end_block
            )));
        }
        if let Some(h) = tip_highest
            && h < last.end_block
        {
            return Err(StoreError::Custom(format!(
                "writable tip archive highest block ({h}) is below last immutable segment {:?} end block {}",
                last.id, last.end_block
            )));
        }
        let Some(pivot) = tip_pivot else {
            return Err(StoreError::Custom(format!(
                "writable tip archive with mounted segments must carry a verified pivot at block {}",
                last.end_block
            )));
        };
        if pivot.block_number != last.end_block
            || pivot.block_hash != last.end_hash
            || pivot.state_root != last.end_state_root
        {
            return Err(StoreError::Custom(format!(
                "writable tip archive pivot ({}, {:#x}, {:#x}) does not match last immutable segment {:?} end ({}, {:#x}, {:#x})",
                pivot.block_number,
                pivot.block_hash,
                pivot.state_root,
                last.id,
                last.end_block,
                last.end_hash,
                last.end_state_root
            )));
        }
    }

    Ok(mounted)
}
