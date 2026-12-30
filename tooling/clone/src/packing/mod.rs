//! Smaller objects for the chunks of a snapshot.
//!
//! A snapshot is still described by the SHA-256 of every 8 MiB chunk of every file. With a
//! [`Packing`] it also names, for each of these chunks, one object that holds the chunk in a
//! smaller form, and the SHA-256 of that object. A client checks the object before it decodes it, and
//! the chunk after that. Chunks do not depend on each other, only on the table of common slot
//! hashes, so they can be fetched, decoded and written in any order.
//!
//! The first byte of an object names its coding. Codings that know a file format fall back to
//! keeping what they do not recognize, and the publisher decodes every object before it is used. A
//! change of a file format therefore costs size, never correctness. A new coding gets a new number.
mod columns;
mod headers;
mod pages;
mod slots;
#[cfg(test)]
pub(crate) mod tests;

use crate::{CHUNK, bundle::Sidecar, digest, object, publish, read_object};
use anyhow::{Result, anyhow, ensure};
use ethrex_storage::{CHAIN_HISTORY_SUBDIR, ETHREXDB_STATE_FILENAME};
use ethrexdb::PAGE_SIZE;
pub(crate) use pages::{CanBeApart, Entry, kind, raw_value, seal, storage_root};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
pub(crate) use slots::{SlotHash, SlotIndex};
use std::{fs::File, os::unix::fs::FileExt, path::Path};

/// How `pack-dir` stores chunks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Format {
    /// As they are. The objects can be put together without this program.
    Raw,
    /// Each chunk with zstd. Needs little time and memory.
    Zstd,
    /// State pages and headers sorted by kind of content, with a table of common slot hashes. Makes
    /// the smallest objects. Needs 14 GB of memory for a Mainnet snapshot.
    #[default]
    Columns,
}

const VERSION: u8 = 1;

/// One object per chunk, in the order of the files in the directory manifest.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Packing {
    version: u8,
    /// Size and chunks of the table of common slot hashes, 32 bytes each.
    slots_bytes: u64,
    slots: Vec<String>,
    state: Vec<Packed>,
    files: Vec<Vec<Packed>>,
    /// For each object in `state`, the one with the Merkle hashes that it leaves out. A client gets them
    /// here or computes them from the accounts and slots. Empty if `state` has everything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    state_hashes: Vec<Packed>,
}

/// ID and size of an object.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Packed(pub(crate) String, pub(crate) u64);

/// Name of the table among the files of an unfinished download.
pub(crate) const SLOTS_FILENAME: &str = "slots";
/// Far more than useful, as clients hold the table in memory.
const MAX_SLOTS_BYTES: u64 = 4 << 30;

impl Packing {
    pub(crate) fn new(slots: Sidecar, state: PackedFile, files: Vec<Vec<Packed>>) -> Self {
        Self {
            version: VERSION,
            slots_bytes: slots.bytes,
            slots: slots.chunks,
            state: state.objects,
            files,
            state_hashes: state.hashes,
        }
    }

    /// Check that there is one sane object for each chunk of the state file and of `files`.
    pub(crate) fn check(&self, state_bytes: u64, files: &[Sidecar]) -> Result<()> {
        ensure!(self.version == VERSION, "unknown packing, update Clone");
        ensure!(
            self.slots_bytes <= MAX_SLOTS_BYTES
                && self
                    .slots_bytes
                    .is_multiple_of(size_of::<SlotHash>() as u64)
                && self.slots_bytes.div_ceil(CHUNK as u64) == self.slots.len() as u64,
            "invalid table of slot hashes"
        );
        ensure!(self.files.len() == files.len(), "files without objects");
        let sizes = std::iter::once(state_bytes).chain(files.iter().map(|file| file.bytes));
        let packed = std::iter::once(&self.state).chain(&self.files);
        for (bytes, packed) in sizes.zip(packed) {
            ensure!(
                bytes.div_ceil(CHUNK as u64) == packed.len() as u64,
                "wrong number of objects for a file"
            );
            for (index, Packed(id, size)) in packed.iter().enumerate() {
                object(Path::new(""), id)?;
                // At worst an object is the chunk and one byte.
                ensure!(
                    *size > 0 && *size <= chunk_len(bytes, index) as u64 + 1,
                    "invalid object size"
                );
            }
        }
        ensure!(
            self.state_hashes.is_empty() || self.state_hashes.len() == self.state.len(),
            "wrong number of objects with hashes"
        );
        for (index, Packed(id, size)) in self.state_hashes.iter().enumerate() {
            object(Path::new(""), id)?;
            ensure!(
                *size > 0 && *size <= hashes_limit(chunk_len(state_bytes, index)) as u64,
                "invalid object size"
            );
        }
        self.slots.iter().try_for_each(|id| {
            object(Path::new(""), id)?;
            Ok(())
        })
    }

    pub(crate) fn slots_file(&self) -> Sidecar {
        Sidecar {
            name: SLOTS_FILENAME.into(),
            bytes: self.slots_bytes,
            chunks: self.slots.clone(),
        }
    }

    pub(crate) fn state(&self) -> &[Packed] {
        &self.state
    }

    /// The objects with the hashes that those of the state leave out, if they do.
    pub(crate) fn state_hashes(&self) -> &[Packed] {
        &self.state_hashes
    }

    pub(crate) fn files(&self) -> &[Vec<Packed>] {
        &self.files
    }

    /// Every object with its size.
    pub(crate) fn objects(&self) -> impl Iterator<Item = (&str, u64)> {
        let slots = self
            .slots
            .iter()
            .enumerate()
            .map(|(index, id)| (id.as_str(), chunk_len(self.slots_bytes, index) as u64));
        let state = self.state.iter().chain(&self.state_hashes);
        let packed = state.chain(self.files.iter().flatten());
        slots.chain(packed.map(|Packed(id, size)| (id.as_str(), *size)))
    }
}

/// Length of a chunk of a file with `bytes` bytes.
pub(crate) fn chunk_len(bytes: u64, index: usize) -> usize {
    bytes
        .saturating_sub(index as u64 * CHUNK as u64)
        .min(CHUNK as u64) as usize
}

/// An entry of the table of common slot hashes.
pub(crate) fn slot_at(table: &[u8], place: usize) -> Option<SlotHash> {
    table.as_chunks().0.get(place).copied()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DecodeError {
    /// From a newer version of this program.
    UnknownCoding(u8),
    Invalid,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownCoding(coding) => {
                write!(f, "coding {coding} is not known here, update ethrex")
            }
            Self::Invalid => f.write_str("the contents are damaged"),
        }
    }
}

const STORED: u8 = 0;
const ZSTD: u8 = 1;
const PAGES: u8 = 2;
const HEADERS: u8 = 3;
const PAGES_WITHOUT_HASHES: u8 = 4;
/// Only for the object with the hashes.
const PAGE_HASHES: u8 = 5;

/// Level of [`Format::Zstd`].
const FAST: i32 = 3;
/// Level of [`Format::Columns`]. Level 19 saves another 1.5% and takes four times as long.
const SMALL: i32 = 9;

/// Columns of a chunk take at most this. More would mean that something is wrong with them.
const fn columns_limit(len: usize) -> usize {
    2 * len + PAGE_SIZE
}

/// An object with hashes is at most the lengths of its columns and what they hold.
const fn hashes_limit(len: usize) -> usize {
    len + 1 + pages::HASH_COLUMNS * 8
}

fn zip(data: &[u8], level: i32) -> Result<Vec<u8>> {
    Ok(zstd::bulk::compress(data, level)?)
}

fn unzip(data: &[u8], len: usize) -> Option<Vec<u8>> {
    let out = zstd::bulk::decompress(data, len).ok()?;
    (out.len() == len).then_some(out)
}

fn simple(chunk: &[u8], level: i32) -> Result<Vec<u8>> {
    let packed = zip(chunk, level)?;
    let (coding, body) = match packed.len() < chunk.len() {
        true => (ZSTD, packed.as_slice()),
        false => (STORED, chunk),
    };
    Ok([&[coding], body].concat())
}

/// What an object gives back.
pub(crate) struct Decoded {
    pub(crate) chunk: Vec<u8>,
    /// Entries of leaf pages that lack their Merkle hashes. They are zero in the chunk.
    pub(crate) missing: Vec<Entry>,
}

/// Get the chunk of `len` bytes at `offset` of its file back from an object, and the one with its
/// hashes if there is one and it was fetched. The objects may come from anyone.
pub(crate) fn decode(
    object: &[u8],
    hashes: Option<&[u8]>,
    offset: u64,
    len: usize,
    slots: &dyn Fn(usize) -> Option<SlotHash>,
) -> Result<Decoded, DecodeError> {
    let (coding, body) = object.split_first().ok_or(DecodeError::Invalid)?;
    let columns = |count| columns::split(body, count, columns_limit(len));
    let complete = |chunk| Decoded {
        chunk,
        missing: Vec::new(),
    };
    let first = offset / PAGE_SIZE as u64;
    let decoded = match *coding {
        STORED => (body.len() == len).then(|| complete(body.to_vec())),
        ZSTD => unzip(body, len).map(complete),
        PAGES => columns(pages::COLUMNS)
            .and_then(|columns| pages::join(&columns, None, first, len, slots))
            .map(|(chunk, _)| complete(chunk)),
        HEADERS => columns(headers::COLUMNS)
            .and_then(|columns| headers::join(&columns, len))
            .map(complete),
        PAGES_WITHOUT_HASHES => {
            let hashes = match hashes {
                None => None,
                Some([PAGE_HASHES, body @ ..]) => {
                    let columns = columns::split(body, pages::HASH_COLUMNS, columns_limit(len));
                    Some(columns.ok_or(DecodeError::Invalid)?)
                }
                Some([coding, ..]) => return Err(DecodeError::UnknownCoding(*coding)),
                Some([]) => return Err(DecodeError::Invalid),
            };
            columns(pages::COLUMNS_WITHOUT_HASHES)
                .and_then(|columns| pages::join(&columns, hashes.as_deref(), first, len, slots))
                .map(|(chunk, missing)| Decoded { chunk, missing })
        }
        unknown => return Err(DecodeError::UnknownCoding(unknown)),
    };
    decoded.ok_or(DecodeError::Invalid)
}

/// A chunk of a state file as a client has it that did not fetch any hashes.
#[cfg(test)]
pub(crate) fn without_hashes(chunk: &[u8], offset: u64) -> Result<(Vec<u8>, Vec<Entry>)> {
    let slots = SlotIndex::empty();
    let first = offset / PAGE_SIZE as u64;
    let (columns, _) = pages::split(chunk, first, &slots, Some(&|_, _| true));
    pages::join(&columns, None, first, chunk.len(), &|_| None)
        .ok_or_else(|| anyhow!("a chunk cannot be put together"))
}

/// Hashes of the chunks of a file, and the objects for them.
#[derive(Default)]
pub(crate) struct PackedFile {
    pub(crate) chunks: Vec<String>,
    pub(crate) objects: Vec<Packed>,
    /// The objects with the Merkle hashes that the others leave out.
    pub(crate) hashes: Vec<Packed>,
}

/// Packs the files of one snapshot into `objects`.
pub(crate) struct Packer<'a> {
    objects: &'a Path,
    format: Format,
    slots: SlotIndex,
}

impl<'a> Packer<'a> {
    /// Reads the whole state file once if the format needs a table.
    pub(crate) fn new(objects: &'a Path, format: Format, state: &File) -> Result<Self> {
        let slots = match format {
            Format::Columns => SlotIndex::build(state)?,
            _ => SlotIndex::empty(),
        };
        Ok(Self {
            objects,
            format,
            slots,
        })
    }

    /// Pack a file. The Merkle hashes of entries of the state that `can_be_apart` names get objects
    /// of their own.
    pub(crate) fn file(
        &self,
        name: &str,
        file: &File,
        can_be_apart: Option<CanBeApart<'_>>,
    ) -> Result<PackedFile> {
        let bytes = file.metadata()?.len();
        let count = bytes.div_ceil(CHUNK as u64) as usize;
        let segments = format!("{CHAIN_HISTORY_SUBDIR}/seg-");
        let done: Vec<_> = if self.format == Format::Columns && name.starts_with(&segments) {
            // Records cross chunks, so where one starts is known only after the chunk before.
            let mut skip = 0;
            (0..count)
                .map(|index| {
                    let chunk = read_chunk(file, bytes, index)?;
                    let (columns, next) = headers::split(&chunk, skip);
                    skip = next;
                    self.add(&chunk, index, Some((HEADERS, columns)), None)
                })
                .collect::<Result<_>>()?
        } else {
            let is_state = self.format == Format::Columns && name == ETHREXDB_STATE_FILENAME;
            (0..count)
                .into_par_iter()
                .with_max_len(1)
                .map(|index| {
                    let chunk = read_chunk(file, bytes, index)?;
                    if !is_state {
                        return self.add(&chunk, index, None, None);
                    }
                    let first = (index * (CHUNK / PAGE_SIZE)) as u64;
                    let (columns, hashes) = pages::split(&chunk, first, &self.slots, can_be_apart);
                    match can_be_apart {
                        None => self.add(&chunk, index, Some((PAGES, columns)), None),
                        Some(_) => {
                            let columns = Some((PAGES_WITHOUT_HASHES, columns));
                            self.add(&chunk, index, columns, Some(hashes))
                        }
                    }
                })
                .collect::<Result<_>>()?
        };
        let mut packed = PackedFile::default();
        for (chunk, object, hashes) in done {
            packed.chunks.push(chunk);
            packed.objects.push(object);
            packed.hashes.extend(hashes);
        }
        Ok(packed)
    }

    fn add(
        &self,
        chunk: &[u8],
        index: usize,
        columns: Option<(u8, Vec<Vec<u8>>)>,
        hashes: Option<Vec<Vec<u8>>>,
    ) -> Result<(String, Packed, Option<Packed>)> {
        let level = match self.format {
            Format::Columns => SMALL,
            _ => FAST,
        };
        let limit = columns_limit(chunk.len());
        let columns =
            columns.filter(|(_, columns)| columns.iter().map(Vec::len).sum::<usize>() <= limit);
        let object = match columns {
            Some((coding, columns)) => {
                let mut object = vec![coding];
                columns::join(&mut object, &columns, |column| match coding {
                    HEADERS => headers::level(column, level),
                    _ => pages::level(column, level),
                })?;
                match object.len() <= chunk.len() {
                    true => object,
                    false => simple(chunk, level)?,
                }
            }
            None => simple(chunk, level)?,
        };
        let hashes = match hashes {
            None => None,
            Some(columns) => {
                let mut hashes = vec![PAGE_HASHES];
                columns::join(&mut hashes, &columns, |_| level)?;
                Some(hashes)
            }
        };
        // A mistake must not reach clients.
        let offset = index as u64 * CHUNK as u64;
        let slot = |place: usize| self.slots.get(place);
        let decoded = decode(&object, hashes.as_deref(), offset, chunk.len(), &slot);
        ensure!(
            decoded.is_ok_and(|decoded| decoded.chunk == chunk && decoded.missing.is_empty()),
            "an object does not give back its chunk"
        );
        let store = |object: &[u8]| {
            let id = publish(self.objects, object)?;
            anyhow::Ok(Packed(id, object.len() as u64))
        };
        let hashes = hashes.as_deref().map(store).transpose()?;
        Ok((digest(chunk), store(&object)?, hashes))
    }

    /// Add the table of slot hashes, after all files.
    pub(crate) fn finish(self) -> Result<Sidecar> {
        let table = self.slots.into_table();
        let chunks = table
            .par_chunks(CHUNK)
            .map(|chunk| publish(self.objects, chunk))
            .collect::<Result<_>>()?;
        Ok(Sidecar {
            name: SLOTS_FILENAME.into(),
            bytes: table.len() as u64,
            chunks,
        })
    }
}

fn read_chunk(file: &File, bytes: u64, index: usize) -> Result<Vec<u8>> {
    let mut chunk = vec![0; chunk_len(bytes, index)];
    file.read_exact_at(&mut chunk, index as u64 * CHUNK as u64)?;
    Ok(chunk)
}

/// Reads the chunks of a packed snapshot from a local object directory.
pub(crate) struct Unpacker<'a> {
    objects: &'a Path,
    slots: Vec<u8>,
}

impl<'a> Unpacker<'a> {
    pub(crate) fn new(objects: &'a Path, packing: &Packing) -> Result<Self> {
        let mut table = Vec::with_capacity(packing.slots_bytes as usize);
        for (index, id) in packing.slots.iter().enumerate() {
            let len = chunk_len(packing.slots_bytes, index);
            table.extend(read_object(objects, id, len as u64)?);
        }
        ensure!(table.len() as u64 == packing.slots_bytes, "short table");
        Ok(Self {
            objects,
            slots: table,
        })
    }

    /// The chunk with hash `id` from the object `packed` and the one with its hashes.
    pub(crate) fn chunk(
        &self,
        packed: &Packed,
        hashes: Option<&Packed>,
        id: &str,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        let read = |Packed(object, size): &Packed| {
            let data = read_object(self.objects, object, *size)?;
            ensure!(
                data.len() as u64 == *size,
                "object {object} has a wrong size"
            );
            Ok(data)
        };
        let (object, hashes) = (&packed.0, hashes.map(read).transpose()?);
        let slot = |place: usize| slot_at(&self.slots, place);
        let decoded = decode(&read(packed)?, hashes.as_deref(), offset, len, &slot)
            .map_err(|err| anyhow!("object {object}: {err}"))?;
        ensure!(
            digest(&decoded.chunk) == id,
            "object {object} does not hold its chunk"
        );
        Ok(decoded.chunk)
    }
}
