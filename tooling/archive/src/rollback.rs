//! The rollback file: the changed-keys records of the last commit whose blocks no deep reorg
//! can unwind, kept in one file beside the archive instead of in its block index.
//!
//! A block's changed-keys record only serves rolling the block back. Once the main database
//! has durably committed a block that no deep reorg can unwind, nothing rolls it back any
//! more, and its record is dropped. During bulk execution every block of a commit is such a
//! block, so written to the index its record would be dropped by the very next commit: one
//! write, one tombstone and their compactions for nothing. The records of such a commit are
//! therefore written here, durably and before the archive's own write, and this file replaces
//! the previous one, whose blocks the main database has committed by then. A crash between
//! the archive's write and the main commit finds them here and rolls the commit back.
//!
//! ## Format
//!
//! `MAGIC || VERSION`, then per block, ascending: `block_number (be8) || record_len (be4) ||
//! record` (the [`crate::index::encode_changes`] layout), then a trailer of `count (be8) ||
//! first_block (be8) || last_block (be8)`. The file is written to a temporary name, synced,
//! renamed into place and its directory synced, so it is either whole or absent; a file that
//! does not parse exactly is refused.

use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use ethrex_common::{H256, types::BlockNumber, utils::keccak};
use ethrex_storage::error::StoreError;
use sha3::{Digest, Keccak256};

/// Legacy name of the rollback file inside the archive's directory (still accepted on read for
/// pre-versioned archives).
const FILE_NAME: &str = "pending_rollback.bin";
/// Prefix and suffix for non-overwriting versioned rollback files:
/// `pending_rollback.<first>_<last>_<digest_hex64>.bin`.
pub(crate) const VERSIONED_PREFIX: &str = "pending_rollback.";
const VERSIONED_SUFFIX: &str = ".bin";
/// Legacy fixed temp name and unique exclusive temp prefix (`pending_rollback.bin.tmp.<pid>.<nonce>`).
const TEMP_NAME: &str = "pending_rollback.bin.tmp";
const TEMP_PREFIX: &str = "pending_rollback.bin.tmp.";
static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);
const MAGIC: [u8; 8] = *b"ETHREXRB";
const VERSION: u8 = 1;
const HEADER_LEN: usize = MAGIC.len() + 1;
const TRAILER_LEN: usize = 24;
const META_ENCODED_LEN: usize = 8 + 8 + 32;

/// Committed identity of a `pending_rollback.bin` file persisted in `ARCHIVE_META`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RollbackFileMeta {
    pub first: BlockNumber,
    pub last: BlockNumber,
    pub digest: [u8; 32],
}

impl RollbackFileMeta {
    pub(crate) fn range(&self) -> (BlockNumber, BlockNumber) {
        (self.first, self.last)
    }

    pub(crate) fn encode(&self) -> [u8; META_ENCODED_LEN] {
        let mut out = [0u8; META_ENCODED_LEN];
        out[..8].copy_from_slice(&self.first.to_be_bytes());
        out[8..16].copy_from_slice(&self.last.to_be_bytes());
        out[16..48].copy_from_slice(&self.digest);
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        if bytes.len() != META_ENCODED_LEN {
            return Err(StoreError::Custom(format!(
                "corrupt archive rollback metadata length: expected {META_ENCODED_LEN}, got {}",
                bytes.len()
            )));
        }
        let Some(first) = be8(&bytes[..8]) else {
            return Err(StoreError::Custom(
                "corrupt archive rollback metadata first block".to_string(),
            ));
        };
        let Some(last) = be8(&bytes[8..16]) else {
            return Err(StoreError::Custom(
                "corrupt archive rollback metadata last block".to_string(),
            ));
        };
        if first > last {
            return Err(StoreError::Custom(format!(
                "corrupt archive rollback metadata inverted range {first}..={last}"
            )));
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&bytes[16..48]);
        Ok(Self {
            first,
            last,
            digest,
        })
    }
}

fn io_error(path: &Path, error: std::io::Error) -> StoreError {
    StoreError::Custom(format!("archive rollback file {}: {error}", path.display()))
}

fn malformed(path: &Path, what: &str) -> StoreError {
    StoreError::Custom(format!(
        "archive rollback file {} is malformed: {what}",
        path.display()
    ))
}

fn be8(bytes: &[u8]) -> Option<u64> {
    <[u8; 8]>::try_from(bytes).ok().map(u64::from_be_bytes)
}

/// The changed-keys records a rollback file holds, per block, ascending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RollbackRecords {
    pub blocks: Vec<(BlockNumber, Vec<u8>)>,
}

/// The legacy path of the rollback file of the archive at `archive_dir`.
pub(crate) fn path(archive_dir: &Path) -> PathBuf {
    archive_dir.join(FILE_NAME)
}

/// Exact immutable filename for a versioned rollback file identified by `meta` (full 256-bit
/// Keccak-256 digest hex so distinct payloads never collide).
pub(crate) fn file_name_for(meta: &RollbackFileMeta) -> String {
    let mut hex = String::with_capacity(64);
    for byte in meta.digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!(
        "{VERSIONED_PREFIX}{}_{}_{hex}{VERSIONED_SUFFIX}",
        meta.first, meta.last
    )
}

/// Exact immutable path for a versioned rollback file identified by `meta`.
pub(crate) fn path_for(archive_dir: &Path, meta: &RollbackFileMeta) -> PathBuf {
    archive_dir.join(file_name_for(meta))
}

fn parse_versioned_range(name: &str) -> Option<(BlockNumber, BlockNumber)> {
    let body = name
        .strip_prefix(VERSIONED_PREFIX)?
        .strip_suffix(VERSIONED_SUFFIX)?;
    let mut parts = body.split('_');
    let (Some(first_s), Some(last_s), Some(hex_s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if hex_s.len() != 64 || !hex_s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let first: BlockNumber = first_s.parse().ok()?;
    let last: BlockNumber = last_s.parse().ok()?;
    (first <= last).then_some((first, last))
}

fn is_temp_filename(name: &str) -> bool {
    if name == TEMP_NAME {
        return true;
    }
    let Some(rest) = name.strip_prefix(TEMP_PREFIX) else {
        return false;
    };
    let mut parts = rest.split('.');
    let (Some(p1), Some(p2), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !p1.is_empty()
        && !p2.is_empty()
        && p1.bytes().all(|b| b.is_ascii_digit())
        && p2.bytes().all(|b| b.is_ascii_digit())
}

fn hash_file_streaming(path: &Path) -> Result<[u8; 32], StoreError> {
    let mut file = File::open(path).map_err(|error| io_error(path, error))?;
    let mut hasher = Keccak256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|error| io_error(path, error))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn find_unverified_rollback_path(archive_dir: &Path) -> Result<Option<PathBuf>, StoreError> {
    let legacy = path(archive_dir);
    if legacy
        .try_exists()
        .map_err(|error| io_error(&legacy, error))?
    {
        return Ok(Some(legacy));
    }
    let mut best: Option<((BlockNumber, BlockNumber), PathBuf)> = None;
    let entries = match fs::read_dir(archive_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(archive_dir, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| io_error(archive_dir, error))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if let Some((first, last)) = parse_versioned_range(name) {
            let key = (last, first);
            if best.as_ref().is_none_or(|(prev, _)| key > *prev) {
                best = Some((key, entry.path()));
            }
        }
    }
    Ok(best.map(|(_, p)| p))
}

/// The first and last block of the rollback file at `archive_dir`, read from its trailer;
/// `None` when there is none.
pub(crate) fn read_range(
    archive_dir: &Path,
) -> Result<Option<(BlockNumber, BlockNumber)>, StoreError> {
    let Some(path) = find_unverified_rollback_path(archive_dir)? else {
        return Ok(None);
    };
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(&path, error)),
    };
    let len = file
        .metadata()
        .map_err(|error| io_error(&path, error))?
        .len();
    let trailer_len = TRAILER_LEN as u64;
    if len < (HEADER_LEN as u64).saturating_add(trailer_len) {
        return Err(malformed(&path, "too short"));
    }
    file.seek(SeekFrom::Start(len - trailer_len))
        .map_err(|error| io_error(&path, error))?;
    let mut trailer = [0u8; TRAILER_LEN];
    file.read_exact(&mut trailer)
        .map_err(|error| io_error(&path, error))?;
    let (Some(count), Some(first), Some(last)) = (
        be8(&trailer[..8]),
        be8(&trailer[8..16]),
        be8(&trailer[16..]),
    ) else {
        return Err(malformed(&path, "unreadable trailer"));
    };
    if count == 0 || first > last {
        return Err(malformed(&path, "empty or inverted block range"));
    }
    Ok(Some((first, last)))
}

/// Reads the whole rollback file at `archive_dir`; `None` when there is none.
pub(crate) fn read(archive_dir: &Path) -> Result<Option<RollbackRecords>, StoreError> {
    read_verified(archive_dir, None)
}

/// Reads the rollback file at `archive_dir`, enforcing exact presence, block range, and full
/// payload Keccak-256 digest equality whenever `expected` metadata is committed in `ARCHIVE_META`.
pub(crate) fn read_verified(
    archive_dir: &Path,
    expected: Option<&RollbackFileMeta>,
) -> Result<Option<RollbackRecords>, StoreError> {
    let (path, bytes) = if let Some(meta) = expected {
        let versioned = path_for(archive_dir, meta);
        match fs::read(&versioned) {
            Ok(bytes) => (versioned, bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let legacy = path(archive_dir);
                match fs::read(&legacy) {
                    Ok(bytes) => (legacy, bytes),
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        return Err(StoreError::Custom(format!(
                            "required archive rollback file {} is missing for blocks {}..={}",
                            versioned.display(),
                            meta.first,
                            meta.last
                        )));
                    }
                    Err(err) => return Err(io_error(&legacy, err)),
                }
            }
            Err(error) => return Err(io_error(&versioned, error)),
        }
    } else {
        let Some(p) = find_unverified_rollback_path(archive_dir)? else {
            return Ok(None);
        };
        match fs::read(&p) {
            Ok(bytes) => (p, bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(&p, error)),
        }
    };
    if let Some(meta) = expected {
        let actual_digest = keccak(&bytes).0;
        if actual_digest != meta.digest {
            return Err(StoreError::Custom(format!(
                "archive rollback file {} digest mismatch for blocks {}..={}: expected {:#x}, got {:#x}",
                path.display(),
                meta.first,
                meta.last,
                H256::from(meta.digest),
                H256::from(actual_digest),
            )));
        }
    }
    let records = decode(&path, &bytes)?;
    if let Some(meta) = expected {
        let actual_first = records.blocks.first().map(|(b, _)| *b);
        let actual_last = records.blocks.last().map(|(b, _)| *b);
        if actual_first != Some(meta.first) || actual_last != Some(meta.last) {
            return Err(StoreError::Custom(format!(
                "archive rollback file {} block range mismatch: expected {}..={}, got {:?}..={:?}",
                path.display(),
                meta.first,
                meta.last,
                actual_first,
                actual_last,
            )));
        }
    }
    Ok(Some(records))
}

fn decode(path: &Path, bytes: &[u8]) -> Result<RollbackRecords, StoreError> {
    if bytes.len() < HEADER_LEN + TRAILER_LEN {
        return Err(malformed(path, "too short"));
    }
    let (header, rest) = bytes.split_at(HEADER_LEN);
    if header.get(..MAGIC.len()) != Some(&MAGIC[..]) || header.get(MAGIC.len()) != Some(&VERSION) {
        return Err(malformed(path, "unknown magic or version"));
    }
    let (mut entries, trailer) = rest.split_at(rest.len() - TRAILER_LEN);
    let (Some(count), Some(first), Some(last)) = (
        be8(&trailer[..8]),
        be8(&trailer[8..16]),
        be8(&trailer[16..]),
    ) else {
        return Err(malformed(path, "unreadable trailer"));
    };
    let mut blocks: Vec<(BlockNumber, Vec<u8>)> = Vec::new();
    while !entries.is_empty() {
        if entries.len() < 12 {
            return Err(malformed(path, "truncated entry"));
        }
        let (head, tail) = entries.split_at(12);
        let (Some(block_number), Ok(len)) = (
            be8(&head[..8]),
            <[u8; 4]>::try_from(&head[8..]).map(u32::from_be_bytes),
        ) else {
            return Err(malformed(path, "unreadable entry header"));
        };
        let len = len as usize;
        if tail.len() < len {
            return Err(malformed(path, "entry overruns the file"));
        }
        let (record, remaining) = tail.split_at(len);
        if blocks
            .last()
            .is_some_and(|(previous, _)| *previous >= block_number)
        {
            return Err(malformed(path, "blocks out of order"));
        }
        blocks.push((block_number, record.to_vec()));
        entries = remaining;
    }
    let range_matches = blocks.first().map(|(block, _)| *block) == Some(first)
        && blocks.last().map(|(block, _)| *block) == Some(last);
    if u64::try_from(blocks.len()).ok() != Some(count) || !range_matches {
        return Err(malformed(path, "trailer does not match its entries"));
    }
    Ok(RollbackRecords { blocks })
}

/// Removes all rollback files (legacy, versioned, and temporary) at `archive_dir`.
/// Not synced: only called after the RocksDB batch retiring `ROLLBACK_META_KEY` has landed.
pub(crate) fn remove(archive_dir: &Path) -> Result<(), StoreError> {
    for name in [FILE_NAME, TEMP_NAME] {
        let path = archive_dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&path, error)),
        }
    }
    let entries = match fs::read_dir(archive_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(archive_dir, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| io_error(archive_dir, error))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if parse_versioned_range(name).is_some() || is_temp_filename(name) {
            let p = entry.path();
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(&p, error)),
            }
        }
    }
    Ok(())
}

/// Removes temporary and superseded versioned rollback files while preserving the file referenced
/// by `keep` (and preserving legacy `pending_rollback.bin` when `keep` is `None` or when the
/// versioned file for `keep` is absent).
pub(crate) fn prune_except(
    archive_dir: &Path,
    keep: Option<&RollbackFileMeta>,
) -> Result<(), StoreError> {
    remove_temporary(archive_dir)?;
    let keep_name = keep.map(file_name_for);
    let versioned_keep_exists = keep
        .map(|m| path_for(archive_dir, m))
        .map(|p| p.try_exists().map_err(|error| io_error(&p, error)))
        .transpose()?
        .unwrap_or(false);
    let entries = match fs::read_dir(archive_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(archive_dir, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| io_error(archive_dir, error))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let should_remove = if parse_versioned_range(name).is_some() {
            keep_name.as_deref() != Some(name)
        } else if name == FILE_NAME {
            versioned_keep_exists
        } else {
            false
        };
        if should_remove {
            let p = entry.path();
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(&p, error)),
            }
        }
    }
    Ok(())
}

/// Removes any temporary rollback files a cut-short write left behind.
pub(crate) fn remove_temporary(archive_dir: &Path) -> Result<(), StoreError> {
    let entries = match fs::read_dir(archive_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(archive_dir, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| io_error(archive_dir, error))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if is_temp_filename(name) {
            let p = entry.path();
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(&p, error)),
            }
        }
    }
    Ok(())
}

/// Writes a rollback file block by block using constant streaming memory (`BufWriter<File>` +
/// incremental `Keccak256`), then puts it in place durably with [`Self::finish`]. Until then
/// the file in place, if any, is untouched.
pub(crate) struct RollbackWriter {
    file: BufWriter<File>,
    hasher: Keccak256,
    dir: PathBuf,
    temp: PathBuf,
    count: u64,
    first: Option<BlockNumber>,
    last: Option<BlockNumber>,
}

impl RollbackWriter {
    pub(crate) fn create(archive_dir: &Path) -> Result<Self, StoreError> {
        let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let temp = archive_dir.join(format!("{TEMP_PREFIX}{}.{nonce}", std::process::id()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|error| io_error(&temp, error))?;
        let mut writer = Self {
            file: BufWriter::with_capacity(1024 * 1024, file),
            hasher: Keccak256::new(),
            dir: archive_dir.to_path_buf(),
            temp,
            count: 0,
            first: None,
            last: None,
        };
        writer.write(&MAGIC)?;
        writer.write(&[VERSION])?;
        Ok(writer)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
        self.hasher.update(bytes);
        self.file
            .write_all(bytes)
            .map_err(|error| io_error(&self.temp, error))
    }

    /// Appends block `block_number`'s changed-keys record. Blocks come in ascending order.
    pub(crate) fn push(
        &mut self,
        block_number: BlockNumber,
        record: &[u8],
    ) -> Result<(), StoreError> {
        if self.last.is_some_and(|last| last >= block_number) {
            return Err(StoreError::Custom(format!(
                "archive rollback file: block {block_number} comes after a later one"
            )));
        }
        let len = u32::try_from(record.len()).map_err(|_| {
            StoreError::Custom(format!(
                "archive rollback file: block {block_number}'s record of {} bytes is too long",
                record.len()
            ))
        })?;
        self.write(&block_number.to_be_bytes())?;
        self.write(&len.to_be_bytes())?;
        self.write(record)?;
        self.count = self.count.saturating_add(1);
        self.first.get_or_insert(block_number);
        self.last = Some(block_number);
        Ok(())
    }

    /// Writes the trailer, finalizes the streaming Keccak-256 digest, syncs the file, publishes
    /// it with no-replace `hard_link`, and syncs the directory so the new file is durable before
    /// anything that relies on it is written. Returns its range and committed payload digest.
    pub(crate) fn finish(mut self) -> Result<RollbackFileMeta, StoreError> {
        let remove_temp = |temp: &Path| -> Result<(), StoreError> {
            match fs::remove_file(temp) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(io_error(temp, error)),
            }
        };
        let (Some(first), Some(last)) = (self.first, self.last) else {
            let temp = self.temp.clone();
            drop(self.file);
            if let Err(cleanup_err) = remove_temp(&temp) {
                return Err(StoreError::Custom(format!(
                    "archive rollback file: no block to record (and failed removing temporary file: {cleanup_err})"
                )));
            }
            return Err(StoreError::Custom(
                "archive rollback file: no block to record".to_string(),
            ));
        };
        let count = self.count;
        self.write(&count.to_be_bytes())?;
        self.write(&first.to_be_bytes())?;
        self.write(&last.to_be_bytes())?;
        let digest: [u8; 32] = self.hasher.finalize().into();
        let temp = self.temp.clone();
        let file = self
            .file
            .into_inner()
            .map_err(|error| io_error(&temp, error.into_error()))?;
        file.sync_all().map_err(|error| io_error(&temp, error))?;
        drop(file);
        let meta = RollbackFileMeta {
            first,
            last,
            digest,
        };
        let path = path_for(&self.dir, &meta);
        // Publish with kernel-atomic no-replace `hard_link` so an existing file at `path` can
        // never be silently overwritten. If an identical digest file already exists (idempotent
        // retry), verify its full Keccak-256 digest before reusing it.
        match fs::hard_link(&temp, &path) {
            Ok(()) => {
                File::open(&self.dir)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|error| io_error(&self.dir, error))?;
                remove_temp(&temp)?;
                File::open(&self.dir)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|error| io_error(&self.dir, error))?;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let digest_res = hash_file_streaming(&path);
                let cleanup_res = remove_temp(&temp);
                let actual_digest = match (digest_res, cleanup_res) {
                    (Ok(d), Ok(())) => d,
                    (Err(read_err), Ok(())) => return Err(read_err),
                    (Ok(_), Err(cleanup_err)) => return Err(cleanup_err),
                    (Err(read_err), Err(cleanup_err)) => {
                        return Err(StoreError::Custom(format!(
                            "{read_err} (and failed removing temporary file: {cleanup_err})"
                        )));
                    }
                };
                if actual_digest != meta.digest {
                    return Err(StoreError::Custom(format!(
                        "archive rollback destination {} already exists with mismatched digest",
                        path.display()
                    )));
                }
                File::open(&self.dir)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|err| io_error(&self.dir, err))?;
            }
            Err(error) => {
                let link_err = io_error(&path, error);
                if let Err(cleanup_err) = remove_temp(&temp) {
                    return Err(StoreError::Custom(format!(
                        "{link_err} (and failed removing temporary file: {cleanup_err})"
                    )));
                }
                return Err(link_err);
            }
        }
        Ok(meta)
    }
}
