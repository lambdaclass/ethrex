#![forbid(unsafe_code)]

//! The canonical headers of consecutive blocks, in one immutable file.
//!
//! It holds the rows of `HEADERS`, `BLOCK_NUMBERS` and `CANONICAL_BLOCK_HASHES` for these blocks,
//! which repeat each other's hashes and numbers, in about 60% of the space. In all three tables it
//! is the oldest run (see [`SstRun`](super::pure_rust_index::SstRun)), so newer rows and deletions
//! hide what it holds.
//!
//! ```text
//! by hash   per block, in the order of the hashes: 3 bytes of the hash after its bucket's bits,
//!           number - first u32
//! hashes    per block: 32 bytes
//! chunks    per 128 blocks: timestamp of the first u64, length of each row u16, rows (see `row`)
//! tables    see `Tables`, crc32c u32
//! footer    80 bytes, see `Footer`
//! ```
//!
//! A header has no checksum: whoever reads one compares its hash.

mod row;

use std::fs::File;
use std::io::{BufWriter, Write};

use ethrex_common::H256;
use ethrex_crypto::keccak::keccak_hash;
use rayon::prelude::*;

use super::pure_rust_history::{crc32c, pread_exact_at};
use super::pure_rust_index::{SstEntry, SstFileIdentity, SstKeyEntry, SstMeta, sst_filename};
use crate::error::StoreError;
use row::{Counter, Dictionary, Place};

const MAGIC: [u8; 4] = *b"EDBA";
const VERSION: u32 = 1;
const FOOTER_LEN: usize = 80;
/// Blocks per chunk. Their hashes fill 4 KiB, which has one checksum.
const CHUNK: usize = 128;
const HASH_ENTRY: usize = 7;
/// Blocks per bucket of hashes, at most twice that on average.
const BUCKET: usize = 256;
const MAX_BUCKET_BITS: u32 = 24;
/// Bounds what reading a bucket or a block of headers costs in a file that a stranger made. Hashes
/// do not come near it by chance.
const MAX_BUCKET: usize = 8 * BUCKET;
/// As many entries of a bucket can look the same, as a lookup reads the hash of each. They have the
/// first 24 bits in common, and those that chose the bucket, 40 on Mainnet.
const MAX_SAME: usize = 16;
/// Longest header in an archive, RLP. One of Mainnet has about 600 bytes.
pub(super) const MAX_HEADER: usize = 4096;
/// One of so many headers counts for the dictionary.
const SAMPLE: usize = 16;
/// Chunks encoded at once.
const BATCH: usize = 512;
/// First byte of the RLP of a hash.
const HASH_PREFIX: u8 = 0xa0;
/// The tables of an archive of `u32::MAX` blocks take less.
const MAX_TABLES_BYTES: u32 = 1 << 30;

/// A table whose rows an archive holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Table {
    /// RLP of the hash to the RLP of the header.
    Headers,
    /// RLP of the hash to the number, little endian.
    Numbers,
    /// Number, little endian, to the RLP of the hash.
    Hashes,
}

impl Table {
    pub(super) const ALL: [(Self, u8); 3] = [
        (Self::Headers, super::pure_rust_history::HEADERS_ID),
        (Self::Numbers, super::pure_rust_history::BLOCK_NUMBERS_ID),
        (
            Self::Hashes,
            super::pure_rust_history::CANONICAL_BLOCK_HASHES_ID,
        ),
    ];

    fn of(id: u8) -> Result<Self, StoreError> {
        let found = Self::ALL.iter().find(|(_, known)| *known == id);
        found
            .map(|(table, _)| *table)
            .ok_or_else(|| StoreError::Custom(format!("table {id} has no header archive")))
    }
}

/// The hash in a key of [`Table::Headers`] or [`Table::Numbers`].
pub(super) fn hash_of_key(key: &[u8]) -> Option<H256> {
    match key.split_first() {
        Some((&HASH_PREFIX, hash)) => <[u8; 32]>::try_from(hash).ok().map(H256),
        _ => None,
    }
}

pub(super) fn hash_key(hash: &H256) -> Box<[u8]> {
    let mut key = [HASH_PREFIX; 33];
    key[1..].copy_from_slice(&hash.0);
    key.into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Footer {
    id: u64,
    first: u64,
    count: u32,
    tables_at: u64,
    tables_len: u32,
}

impl Footer {
    fn encode(&self) -> [u8; FOOTER_LEN] {
        let mut out = [0; FOOTER_LEN];
        let fields = [
            &MAGIC[..],
            &VERSION.to_le_bytes(),
            &self.id.to_le_bytes(),
            &self.first.to_le_bytes(),
            &self.count.to_le_bytes(),
            &self.tables_at.to_le_bytes(),
            &self.tables_len.to_le_bytes(),
        ]
        .concat();
        out[..fields.len()].copy_from_slice(&fields);
        let crc = crc32c(&out[..FOOTER_LEN - 4]);
        out[FOOTER_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8; FOOTER_LEN], file_len: u64) -> Option<Self> {
        let mut input = Input(bytes);
        let (magic, version) = (input.take(4)?, input.u32()?);
        let footer = Self {
            id: input.u64()?,
            first: input.u64()?,
            count: input.u32()?,
            tables_at: input.u64()?,
            tables_len: input.u32()?,
        };
        let end = footer.tables_at.checked_add(footer.tables_len.into())?;
        let valid = magic == MAGIC
            && version == VERSION
            && footer.encode() == *bytes
            && footer.count > 0
            && footer.first.checked_add(footer.count.into()).is_some()
            && (4..=MAX_TABLES_BYTES).contains(&footer.tables_len)
            && end.checked_add(FOOTER_LEN as u64)? == file_len;
        valid.then_some(footer)
    }

    fn crc(bytes: &[u8; FOOTER_LEN]) -> u32 {
        let [.., a, b, c, d] = *bytes;
        u32::from_le_bytes([a, b, c, d])
    }
}

/// What a reader keeps in memory, about 14 bytes per chunk and 8 per bucket.
#[derive(Debug, Default, PartialEq, Eq)]
struct Tables {
    /// Hash of the block before the first one.
    first_parent: H256,
    dictionary: Dictionary,
    bucket_bits: u32,
    /// Where each bucket ends, in entries, and its checksum.
    buckets: Vec<(u32, u32)>,
    /// Checksum of each chunk's hashes.
    hashes: Vec<u32>,
    /// Where each chunk ends in the file.
    chunks: Vec<u64>,
}

impl Tables {
    fn encode(&self) -> Result<Vec<u8>, StoreError> {
        let mut out = self.first_parent.0.to_vec();
        out.push(self.bucket_bits as u8);
        out.push(self.dictionary.coinbases.len() as u8);
        out.extend(self.dictionary.coinbases.iter().flatten());
        out.push(self.dictionary.extra.len() as u8);
        for extra in &self.dictionary.extra {
            let len = u16::try_from(extra.len()).map_err(|_| broken("extra data is too long"))?;
            out.extend(len.to_le_bytes());
            out.extend(extra);
        }
        for (end, crc) in &self.buckets {
            out.extend(end.to_le_bytes());
            out.extend(crc.to_le_bytes());
        }
        out.extend(self.hashes.iter().flat_map(|crc| crc.to_le_bytes()));
        out.extend(self.chunks.iter().flat_map(|end| end.to_le_bytes()));
        out.extend(crc32c(&out).to_le_bytes());
        Ok(out)
    }

    fn decode(bytes: &[u8], footer: &Footer) -> Option<Self> {
        let (body, crc) = bytes.split_last_chunk::<4>()?;
        if u32::from_le_bytes(*crc) != crc32c(body) {
            return None;
        }
        let mut input = Input(body);
        let first_parent = H256(*input.array()?);
        let bucket_bits = u32::from(input.byte()?);
        if bucket_bits > MAX_BUCKET_BITS {
            return None;
        }
        let mut dictionary = Dictionary::default();
        for _ in 0..input.byte()? {
            dictionary.coinbases.push(*input.array()?);
        }
        for _ in 0..input.byte()? {
            let len = u16::from_le_bytes(*input.array()?);
            dictionary.extra.push(input.take(len.into())?.to_vec());
        }
        let chunks = (footer.count as usize).div_ceil(CHUNK);
        if input.0.len() != (1 << bucket_bits) * 8 + chunks * 12 {
            return None;
        }
        let mut tables = Self {
            first_parent,
            dictionary,
            bucket_bits,
            ..Self::default()
        };
        for _ in 0..1 << bucket_bits {
            tables.buckets.push((input.u32()?, input.u32()?));
        }
        for _ in 0..chunks {
            tables.hashes.push(input.u32()?);
        }
        for _ in 0..chunks {
            tables.chunks.push(input.u64()?);
        }
        let starts = std::iter::once(0).chain(tables.buckets.iter().map(|(end, _)| *end));
        let bounded = starts.zip(&tables.buckets).all(|(start, (end, _))| {
            end.checked_sub(start)
                .is_some_and(|len| len as usize <= MAX_BUCKET)
        });
        let valid = bounded
            && tables.buckets.last()?.0 == footer.count
            && *tables.chunks.first()? >= chunks_at(footer.count)
            && tables.chunks.is_sorted()
            && *tables.chunks.last()? == footer.tables_at;
        valid.then_some(tables)
    }
}

fn hashes_at(count: u32) -> u64 {
    u64::from(count) * HASH_ENTRY as u64
}

fn chunks_at(count: u32) -> u64 {
    hashes_at(count) + u64::from(count) * 32
}

/// The bucket of a hash and what its entry there has of it.
fn bucket(hash: &H256, bits: u32) -> (usize, u32) {
    let [a, b, c, d, e, f, g, h, ..] = hash.0;
    let start = u64::from_be_bytes([a, b, c, d, e, f, g, h]);
    let rest = (start << bits) >> 40;
    ((start >> 32 >> (32 - bits)) as usize, rest as u32)
}

/// What an entry has of its hash.
fn entry_rest(entry: &[u8; HASH_ENTRY]) -> u32 {
    u32::from_be_bytes([0, entry[0], entry[1], entry[2]])
}

/// Whether a bucket whose entries have these parts of their hashes is in order and quick to search.
/// The writer makes no other, and no reader takes one.
fn is_searchable(rests: impl Iterator<Item = u32>) -> bool {
    let (mut last, mut same) = (0, 0);
    for rest in rests {
        same = if rest == last { same + 1 } else { 1 };
        if rest < last || same > MAX_SAME {
            return false;
        }
        last = rest;
    }
    true
}

fn broken(what: impl std::fmt::Display) -> StoreError {
    StoreError::Custom(format!("header archive: {what}"))
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn array<const N: usize>(&mut self) -> Option<&'a [u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn byte(&mut self) -> Option<u8> {
        Some(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(|bytes| u32::from_le_bytes(*bytes))
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(|bytes| u64::from_le_bytes(*bytes))
    }
}

fn read_footer(file: &File, meta: &SstMeta) -> Result<Footer, StoreError> {
    let len = file.metadata()?.len();
    let mut bytes = [0; FOOTER_LEN];
    if len == meta.file_len && len >= FOOTER_LEN as u64 {
        pread_exact_at(file, len - FOOTER_LEN as u64, &mut bytes)?;
        if let Some(footer) = Footer::decode(&bytes, len)
            && footer.id == meta.sst_id
            && u64::from(footer.count) == meta.entry_count
            && Footer::crc(&bytes) == meta.footer_crc32c
        {
            return Ok(footer);
        }
    }
    Err(broken(format!(
        "{} is not the file in the manifest",
        sst_filename(meta.sst_id)
    )))
}

/// Check that `file` is the one that `meta` describes, by its length and footer.
pub(super) fn verify_footer(file: &File, meta: &SstMeta) -> Result<(), StoreError> {
    Table::of(meta.table_id)?;
    read_footer(file, meta).map(drop)
}

/// An open archive. Reads go to the file, and only [`Tables`] stay in memory.
#[derive(Debug)]
pub(super) struct HeaderArchive {
    file: File,
    footer: Footer,
    tables: Tables,
}

impl HeaderArchive {
    pub(super) fn open(file: File, meta: &SstMeta) -> Result<Self, StoreError> {
        let footer = read_footer(&file, meta)?;
        let mut bytes = vec![0; footer.tables_len as usize];
        pread_exact_at(&file, footer.tables_at, &mut bytes)?;
        let tables = Tables::decode(&bytes, &footer)
            .ok_or_else(|| broken(format!("damaged tables in {}", sst_filename(footer.id))))?;
        Ok(Self {
            file,
            footer,
            tables,
        })
    }

    fn damaged(&self, what: &str, at: u64) -> StoreError {
        broken(format!(
            "damaged {what} {at} in {}",
            sst_filename(self.footer.id)
        ))
    }

    fn read(&self, at: u64, len: usize) -> Result<Vec<u8>, StoreError> {
        let mut bytes = vec![0; len];
        pread_exact_at(&self.file, at, &mut bytes)?;
        Ok(bytes)
    }

    fn number(&self, at: u32) -> u64 {
        self.footer.first + u64::from(at)
    }

    /// The number of the first block.
    pub(super) fn first(&self) -> u64 {
        self.footer.first
    }

    /// The hash of a block, if it is here.
    pub(super) fn hash_of(&self, number: u64) -> Result<Option<H256>, StoreError> {
        self.position(number).map(|at| self.hash(at)).transpose()
    }

    /// The RLP of a block's header, if it is here.
    pub(super) fn header_of(&self, number: u64) -> Result<Option<Vec<u8>>, StoreError> {
        let at = self.position(number);
        at.map(|at| self.header(at, &self.hash(at)?)).transpose()
    }

    /// The number after the one of the last block.
    pub(super) fn end(&self) -> u64 {
        self.number(self.footer.count)
    }

    /// Position of a block, if the archive has it.
    fn position(&self, number: u64) -> Option<u32> {
        let at = u32::try_from(number.checked_sub(self.footer.first)?).ok()?;
        (at < self.footer.count).then_some(at)
    }

    /// The hashes of a chunk, one after the other.
    fn hashes(&self, chunk: usize) -> Result<Vec<u8>, StoreError> {
        let rows = CHUNK.min(self.footer.count as usize - chunk * CHUNK);
        let at = hashes_at(self.footer.count) + (chunk * CHUNK * 32) as u64;
        let bytes = self.read(at, rows * 32)?;
        if crc32c(&bytes) != self.tables.hashes[chunk] {
            return Err(self.damaged("hashes of chunk", chunk as u64));
        }
        Ok(bytes)
    }

    fn hash(&self, at: u32) -> Result<H256, StoreError> {
        let at = at as usize;
        Ok(H256::from_slice(
            &self.hashes(at / CHUNK)?[at % CHUNK * 32..][..32],
        ))
    }

    /// The entries of a bucket: what they have of the hash, and the position of the block.
    fn bucket(&self, bucket: usize) -> Result<Vec<(u32, u32)>, StoreError> {
        let start = bucket
            .checked_sub(1)
            .map_or(0, |b| self.tables.buckets[b].0);
        let (end, crc) = self.tables.buckets[bucket];
        let bytes = self.read(
            u64::from(start) * HASH_ENTRY as u64,
            (end - start) as usize * HASH_ENTRY,
        )?;
        if crc32c(&bytes) != crc {
            return Err(self.damaged("bucket", bucket as u64));
        }
        let entries = bytes.as_chunks::<HASH_ENTRY>().0.iter().map(|entry| {
            let position = u32::from_le_bytes([entry[3], entry[4], entry[5], entry[6]]);
            (entry_rest(entry), position)
        });
        let entries: Vec<(u32, u32)> = entries.collect();
        let known = entries.iter().all(|(_, at)| *at < self.footer.count);
        if !known || !is_searchable(entries.iter().map(|(rest, _)| *rest)) {
            return Err(self.damaged("bucket", bucket as u64));
        }
        Ok(entries)
    }

    /// Position of the block with this hash.
    fn find(&self, hash: &H256) -> Result<Option<u32>, StoreError> {
        let (bucket, rest) = bucket(hash, self.tables.bucket_bits);
        let entries = self.bucket(bucket)?;
        let from = entries.partition_point(|(other, _)| *other < rest);
        let same = entries[from..].partition_point(|(other, _)| *other == rest);
        for (_, at) in &entries[from..from + same] {
            if self.hash(*at)? == *hash {
                return Ok(Some(*at));
            }
        }
        Ok(None)
    }

    /// Where a chunk's rows are, and its timestamp.
    fn chunk(&self, chunk: usize) -> Result<(u64, Vec<u16>, u64), StoreError> {
        let start = chunk
            .checked_sub(1)
            .map_or(chunks_at(self.footer.count), |c| self.tables.chunks[c]);
        let rows = CHUNK.min(self.footer.count as usize - chunk * CHUNK);
        let head = self.read(start, 8 + rows * 2)?;
        let mut input = Input(&head);
        let damaged = || self.damaged("chunk", chunk as u64);
        let timestamp = input.u64().ok_or_else(damaged)?;
        let lengths: Vec<u16> = input
            .0
            .as_chunks::<2>()
            .0
            .iter()
            .map(|l| u16::from_le_bytes([l[0], l[1]]))
            .collect();
        let rows_at = start + head.len() as u64;
        let len: u64 = lengths.iter().map(|len| u64::from(*len)).sum();
        // A row can be a byte longer than its header.
        let too_long = lengths.iter().any(|len| usize::from(*len) > MAX_HEADER + 1);
        if too_long || rows_at + len != self.tables.chunks[chunk] {
            return Err(damaged());
        }
        Ok((rows_at, lengths, timestamp))
    }

    fn decode(
        &self,
        row: &[u8],
        at: u32,
        parent_hash: H256,
        base_timestamp: u64,
        hash: &H256,
    ) -> Result<Vec<u8>, StoreError> {
        let place = Place {
            number: self.number(at),
            parent_hash,
            base_timestamp,
        };
        row::decode(row, place, &self.tables.dictionary)
            .filter(|rlp| rlp.len() <= MAX_HEADER && keccak_hash(rlp) == hash.0)
            .ok_or_else(|| self.damaged("header of block", self.number(at)))
    }

    fn header(&self, at: u32, hash: &H256) -> Result<Vec<u8>, StoreError> {
        let parent = match at.checked_sub(1) {
            Some(before) => self.hash(before)?,
            None => self.tables.first_parent,
        };
        let (rows_at, lengths, timestamp) = self.chunk(at as usize / CHUNK)?;
        let (before, from) = lengths.split_at(at as usize % CHUNK);
        let start = rows_at + before.iter().map(|len| u64::from(*len)).sum::<u64>();
        let row = self.read(start, from[0].into())?;
        self.decode(&row, at, parent, timestamp, hash)
    }

    pub(super) fn get(&self, table: u8, key: &[u8]) -> Result<Option<SstEntry>, StoreError> {
        let value = match Table::of(table)? {
            Table::Hashes => {
                let number = <[u8; 8]>::try_from(key).ok().map(u64::from_le_bytes);
                let Some(at) = number.and_then(|number| self.position(number)) else {
                    return Ok(None);
                };
                hash_key(&self.hash(at)?)
            }
            table => {
                let Some(hash) = hash_of_key(key) else {
                    return Ok(None);
                };
                let Some(at) = self.find(&hash)? else {
                    return Ok(None);
                };
                match table {
                    Table::Headers => self.header(at, &hash)?.into(),
                    _ => self.number(at).to_le_bytes().into(),
                }
            }
        };
        Ok(Some(SstEntry::Inline(value)))
    }

    /// Blocks of rows that iterators go through. Numbers are ordered by their bytes, little endian,
    /// so a block of these has the numbers with the same two lowest ones.
    pub(super) fn block_count(&self, table: u8) -> Result<usize, StoreError> {
        Ok(match Table::of(table)? {
            Table::Hashes => 1 << 16,
            _ => self.tables.buckets.len(),
        })
    }

    /// The block that holds `key` or where it would be.
    pub(super) fn block_of(&self, table: u8, key: &[u8]) -> Result<usize, StoreError> {
        let mut start = [0; 33];
        let len = key.len().min(33);
        start[..len].copy_from_slice(&key[..len]);
        Ok(match Table::of(table)? {
            Table::Hashes => u16::from_be_bytes([start[0], start[1]]).into(),
            _ if start[0] < HASH_PREFIX => 0,
            _ if start[0] > HASH_PREFIX => self.tables.buckets.len() - 1,
            _ => bucket(&H256::from_slice(&start[1..]), self.tables.bucket_bits).0,
        })
    }

    /// The rows of a block, in the order of their keys. An error if they take more than `max_bytes`, or if
    /// a hash is not where it belongs, so that no row comes twice.
    pub(super) fn block(
        &self,
        table: u8,
        block: usize,
        max_bytes: usize,
    ) -> Result<Vec<SstKeyEntry>, StoreError> {
        let table = Table::of(table)?;
        let mut left = max_bytes;
        let mut take = |row: &SstKeyEntry| {
            let value = match &row.1 {
                SstEntry::Inline(value) => value.len(),
                _ => 0,
            };
            left = left
                .checked_sub(row.0.len() + value)
                .ok_or_else(|| self.damaged("too many rows in block", block as u64))?;
            Ok::<_, StoreError>(())
        };
        if table == Table::Hashes {
            let low = u64::from((block as u16).swap_bytes());
            let behind = low.wrapping_sub(self.footer.first) & 0xffff;
            let mut numbers: Vec<u64> = (behind..self.footer.count.into())
                .step_by(1 << 16)
                .map(|at| self.footer.first + at)
                .collect();
            numbers.sort_unstable_by_key(|number| number.swap_bytes());
            let rows = numbers.into_iter().filter_map(|number| {
                let hash = self.hash(self.position(number)?);
                Some(hash.and_then(|hash| {
                    let key: Box<[u8]> = number.to_le_bytes().into();
                    let row = (key, SstEntry::Inline(hash_key(&hash)));
                    take(&row)?;
                    Ok(row)
                }))
            });
            return rows.collect();
        }
        let mut last = None;
        let rows = self.bucket(block)?.into_iter().map(|(rest, at)| {
            let hash = self.hash(at)?;
            if bucket(&hash, self.tables.bucket_bits) != (block, rest) || last >= Some(hash) {
                return Err(self.damaged("bucket", block as u64));
            }
            last = Some(hash);
            let value: Box<[u8]> = match table {
                Table::Headers => self.header(at, &hash)?.into(),
                _ => self.number(at).to_le_bytes().into(),
            };
            let row = (hash_key(&hash), SstEntry::Inline(value));
            take(&row)?;
            Ok(row)
        });
        rows.collect()
    }

    /// Read everything: each header has its hash, and each hash leads to its block.
    pub(super) fn verify(&self) -> Result<(), StoreError> {
        // There are as many entries as blocks. If their hashes ascend, no two are of one block.
        let buckets = (0..self.tables.buckets.len()).into_par_iter();
        buckets.try_for_each(|at| {
            let mut last = None;
            for (rest, position) in self.bucket(at)? {
                let hash = self.hash(position)?;
                if bucket(&hash, self.tables.bucket_bits) != (at, rest) || last >= Some(hash) {
                    return Err(self.damaged("bucket", at as u64));
                }
                last = Some(hash);
            }
            Ok(())
        })?;
        (0..self.tables.chunks.len())
            .into_par_iter()
            .try_for_each(|chunk| {
                let hashes = self.hashes(chunk)?;
                let first = (chunk * CHUNK) as u32;
                let mut parent = match first.checked_sub(1) {
                    Some(before) => self.hash(before)?,
                    None => self.tables.first_parent,
                };
                let (rows_at, lengths, timestamp) = self.chunk(chunk)?;
                let rows = self.read(rows_at, lengths.iter().map(|len| usize::from(*len)).sum())?;
                let mut input = Input(&rows);
                for ((at, hash), len) in (first..).zip(hashes.as_chunks::<32>().0).zip(lengths) {
                    let hash = H256(*hash);
                    let row = input.take(len.into()).unwrap_or_default();
                    self.decode(row, at, parent, timestamp, &hash)?;
                    parent = hash;
                }
                Ok(())
            })
    }
}

/// Write the headers of the blocks from `first` on, whose hashes are `hashes`, to `file`, which is
/// new and gets the number `id`. No header is longer than [`MAX_HEADER`].
/// `read` gives the RLP of the header at a position. Returns the file's entry for each table.
///
/// Takes 5 bytes of memory per block besides the hashes. The caller removes the file on an error.
pub(super) fn write(
    file: File,
    id: u64,
    first: u64,
    hashes: &[H256],
    read: impl Fn(usize) -> Result<Vec<u8>, StoreError> + Sync,
) -> Result<([SstMeta; 3], SstFileIdentity), StoreError> {
    let count = u32::try_from(hashes.len())
        .ok()
        .filter(|count| *count > 0 && first.checked_add((*count).into()).is_some())
        .ok_or_else(|| broken("wrong number of blocks"))?;
    let read = |at: usize| {
        let rlp = read(at)?;
        if rlp.len() > MAX_HEADER || keccak_hash(&rlp) != hashes[at].0 {
            let number = first + at as u64;
            return Err(broken(format!(
                "the header of block {number} is not what its hash says"
            )));
        }
        Ok(rlp)
    };
    let mut out = BufWriter::with_capacity(1 << 20, file);

    let mut by_hash: Vec<u32> = (0..count).collect();
    by_hash.par_sort_unstable_by_key(|at| hashes[*at as usize]);
    let bucket_bits = (hashes.len() / BUCKET)
        .checked_ilog2()
        .unwrap_or(0)
        .min(MAX_BUCKET_BITS);
    let mut tables = Tables {
        bucket_bits,
        ..Tables::default()
    };
    let mut left = by_hash.as_slice();
    let mut end = 0;
    for bucket_id in 0..1 << bucket_bits {
        let place = |at: &u32| bucket(&hashes[*at as usize], bucket_bits);
        let (here, after) = left.split_at(left.partition_point(|at| place(at).0 == bucket_id));
        let entry = |at: &u32| {
            let [_, a, b, c] = place(at).1.to_be_bytes();
            let [d, e, f, g] = at.to_le_bytes();
            [a, b, c, d, e, f, g]
        };
        if here.len() > MAX_BUCKET || !is_searchable(here.iter().map(|at| place(at).1)) {
            return Err(broken("too many hashes with the same start"));
        }
        let bytes: Vec<u8> = here.iter().flat_map(entry).collect();
        out.write_all(&bytes)?;
        end += here.len() as u32;
        tables.buckets.push((end, crc32c(&bytes)));
        left = after;
    }
    let [min, max] = [by_hash.first(), by_hash.last()]
        .map(|at| at.map_or_else(Box::default, |at| hash_key(&hashes[*at as usize])));
    drop(by_hash);

    for chunk in hashes.chunks(CHUNK) {
        let bytes: Vec<u8> = chunk.iter().flat_map(|hash| hash.0).collect();
        out.write_all(&bytes)?;
        tables.hashes.push(crc32c(&bytes));
    }

    let counted = (0..hashes.len()).into_par_iter().step_by(SAMPLE);
    let counted = counted.try_fold(Counter::default, |mut counter, at| {
        counter.add(&read(at)?);
        Ok::<_, StoreError>(counter)
    });
    let merged = counted.try_reduce(Counter::default, |mut left, right| {
        left.merge(right);
        Ok(left)
    });
    tables.dictionary = merged?.into_dictionary();
    tables.first_parent = row::parent_hash(&read(0)?).unwrap_or_default();

    let mut offset = chunks_at(count);
    let chunks: Vec<usize> = (0..hashes.len()).step_by(CHUNK).collect();
    for batch in chunks.chunks(BATCH) {
        let encoded: Vec<Vec<u8>> = batch
            .par_iter()
            .map(|&from| {
                let rlps = (from..hashes.len().min(from + CHUNK)).map(&read);
                let rlps = rlps.collect::<Result<Vec<_>, _>>()?;
                let timestamp = row::timestamp(&rlps[0]).unwrap_or(0);
                let mut lengths = timestamp.to_le_bytes().to_vec();
                let mut rows = Vec::with_capacity(rlps.len() * 512);
                for (at, rlp) in (from..).zip(&rlps) {
                    let place = Place {
                        number: first + at as u64,
                        parent_hash: at
                            .checked_sub(1)
                            .map_or(tables.first_parent, |at| hashes[at]),
                        base_timestamp: timestamp,
                    };
                    let row = row::encode(rlp, place, &tables.dictionary);
                    let len =
                        u16::try_from(row.len()).map_err(|_| broken("a header is too long"))?;
                    lengths.extend(len.to_le_bytes());
                    rows.extend(row);
                }
                lengths.append(&mut rows);
                Ok::<_, StoreError>(lengths)
            })
            .collect::<Result<_, _>>()?;
        for chunk in encoded {
            out.write_all(&chunk)?;
            offset += chunk.len() as u64;
            tables.chunks.push(offset);
        }
    }

    let encoded = tables.encode()?;
    out.write_all(&encoded)?;
    let footer = Footer {
        id,
        first,
        count,
        tables_at: offset,
        tables_len: u32::try_from(encoded.len())
            .ok()
            .filter(|len| *len <= MAX_TABLES_BYTES)
            .ok_or_else(|| broken("too many blocks"))?,
    };
    let footer_bytes = footer.encode();
    out.write_all(&footer_bytes)?;
    let file = out.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    let written = file.metadata()?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        Some((written.dev(), written.ino()))
    };
    #[cfg(not(unix))]
    let identity = None;

    // The lowest and highest number by their bytes, little endian.
    let numbers = first..first + u64::from(count);
    let lowest = numbers.clone().min_by_key(|number| number.swap_bytes());
    let highest = numbers.max_by_key(|number| number.swap_bytes());
    let number_key = |number: Option<u64>| number.unwrap_or(first).to_le_bytes().into();
    let metas = Table::ALL.map(|(table, table_id)| {
        let (min_key, max_key) = match table {
            Table::Hashes => (number_key(lowest), number_key(highest)),
            _ => (min.clone(), max.clone()),
        };
        SstMeta {
            sst_id: id,
            table_id,
            file_len: written.len(),
            footer_crc32c: Footer::crc(&footer_bytes),
            entry_count: count.into(),
            has_tombstones: false,
            is_archive: true,
            min_key,
            max_key,
        }
    });
    let archive = HeaderArchive::open(file, &metas[0])?;
    if archive.footer != footer || archive.tables != tables {
        return Err(broken("the file has not what was written"));
    }
    Ok((metas, identity))
}

#[cfg(all(test, feature = "ethrexdb"))]
#[allow(clippy::unwrap_used)]
mod tests;
