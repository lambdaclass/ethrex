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
}

/// ID and size of an object.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Packed(pub(crate) String, pub(crate) u64);

/// Name of the table among the files of an unfinished download.
pub(crate) const SLOTS_FILENAME: &str = "slots";
/// Far more than useful, as clients hold the table in memory.
const MAX_SLOTS_BYTES: u64 = 4 << 30;

impl Packing {
    pub(crate) fn new(slots: Sidecar, state: Vec<Packed>, files: Vec<Vec<Packed>>) -> Self {
        Self {
            version: VERSION,
            slots_bytes: slots.bytes,
            slots: slots.chunks,
            state,
            files,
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
        let packed = self.state.iter().chain(self.files.iter().flatten());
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

/// Level of [`Format::Zstd`].
const FAST: i32 = 3;
/// Level of [`Format::Columns`]. Level 19 saves another 1.5% and takes four times as long.
const SMALL: i32 = 9;

/// Columns of a chunk take at most this. More would mean that something is wrong with them.
const fn columns_limit(len: usize) -> usize {
    2 * len + PAGE_SIZE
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

/// Get the chunk of `len` bytes at `offset` of its file back from an object. The object may come
/// from anyone.
pub(crate) fn decode(
    object: &[u8],
    offset: u64,
    len: usize,
    slots: &dyn Fn(usize) -> Option<SlotHash>,
) -> Result<Vec<u8>, DecodeError> {
    let (coding, body) = object.split_first().ok_or(DecodeError::Invalid)?;
    let columns = |count| columns::split(body, count, columns_limit(len));
    let chunk = match *coding {
        STORED => (body.len() == len).then(|| body.to_vec()),
        ZSTD => unzip(body, len),
        PAGES => columns(pages::COLUMNS)
            .and_then(|columns| pages::join(&columns, offset / PAGE_SIZE as u64, len, slots)),
        HEADERS => columns(headers::COLUMNS).and_then(|columns| headers::join(&columns, len)),
        unknown => return Err(DecodeError::UnknownCoding(unknown)),
    };
    chunk.ok_or(DecodeError::Invalid)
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

    /// Pack a file. Returns the hash of each chunk and the object for it.
    pub(crate) fn file(&self, name: &str, file: &File) -> Result<(Vec<String>, Vec<Packed>)> {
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
                    self.add(&chunk, index, Some((HEADERS, columns)))
                })
                .collect::<Result<_>>()?
        } else {
            let is_state = self.format == Format::Columns && name == ETHREXDB_STATE_FILENAME;
            (0..count)
                .into_par_iter()
                .with_max_len(1)
                .map(|index| {
                    let chunk = read_chunk(file, bytes, index)?;
                    let first = (index * (CHUNK / PAGE_SIZE)) as u64;
                    let columns =
                        is_state.then(|| (PAGES, pages::split(&chunk, first, &self.slots)));
                    self.add(&chunk, index, columns)
                })
                .collect::<Result<_>>()?
        };
        Ok(done.into_iter().unzip())
    }

    fn add(
        &self,
        chunk: &[u8],
        index: usize,
        columns: Option<(u8, Vec<Vec<u8>>)>,
    ) -> Result<(String, Packed)> {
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
                    PAGES => pages::level(column, level),
                    _ => headers::level(column, level),
                })?;
                match object.len() <= chunk.len() {
                    true => object,
                    false => simple(chunk, level)?,
                }
            }
            None => simple(chunk, level)?,
        };
        // A mistake must not reach clients.
        let offset = index as u64 * CHUNK as u64;
        let decoded = decode(&object, offset, chunk.len(), &|place| self.slots.get(place));
        ensure!(
            decoded.is_ok_and(|decoded| decoded == chunk),
            "an object does not give back its chunk"
        );
        let packed = Packed(publish(self.objects, &object)?, object.len() as u64);
        Ok((digest(chunk), packed))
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

    /// The chunk with hash `id` from the object `packed`.
    pub(crate) fn chunk(
        &self,
        packed: &Packed,
        id: &str,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        let Packed(object, size) = packed;
        let data = read_object(self.objects, object, *size)?;
        ensure!(
            data.len() as u64 == *size,
            "object {object} has a wrong size"
        );
        let chunk = decode(&data, offset, len, &|place| slot_at(&self.slots, place))
            .map_err(|err| anyhow!("object {object}: {err}"))?;
        ensure!(
            digest(&chunk) == id,
            "object {object} does not hold its chunk"
        );
        Ok(chunk)
    }
}
