//! Era1 history files: reading, checking and importing them.
//!
//! An era1 file holds up to [`BLOCKS_PER_FILE`] consecutive blocks with their receipts and
//! total difficulty, in the e2store container format:
//!
//! ```text
//! era1        := Version | block-tuple* | other-entries* | Accumulator | BlockIndex
//! block-tuple := CompressedHeader | CompressedBody | CompressedReceipts | TotalDifficulty
//! ```
//!
//! Every record starts with an 8-byte header: a 2-byte type and a 4-byte length, both
//! little-endian, then 2 reserved bytes that must be zero. `length` bytes of data follow.
//! Headers, bodies and receipts are RLP (receipts as a list of consensus-encoded receipts,
//! bloom included), compressed with snappy in its framed format. The total difficulty is a
//! little-endian 256-bit integer.
//!
//! The accumulator is the SSZ hash tree root of `List[HeaderRecord, 8192]` over the file's
//! blocks, where `HeaderRecord = {block_hash: Bytes32, total_difficulty: uint256}`. A list of
//! these roots, one per file, pins a whole proof-of-work history: a file whose accumulator
//! matches the trusted root of its epoch holds exactly the blocks that history holds.
//!
//! The block index closes the file: the first block's number, one offset per block from the
//! start of the index record to that block's header record (negative, as the headers come
//! first), and the block count, all 8-byte little-endian integers.
//!
//! Files are named `<network>-<epoch>-<short-root>.era1`. Epoch `e` starts at block
//! `e * 8192`; the short root is the first four bytes of the accumulator, in hex.
//!
//! [`import_era1_dir`] executes every block of a directory of era1 files in order, from the
//! store's head on, through the regular block pipeline: an attached archive records the
//! state of every one of them.

use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

use ethrex_blockchain::{BatchBlockProcessingFailure, Blockchain, error::ChainError};
use ethrex_common::{
    H256, U256,
    types::{
        Block, BlockBody, BlockHeader, BlockNumber, Receipt, ReceiptWithBloom,
        compute_receipts_root_and_logs_bloom, validate_block_body,
    },
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{Store, error::StoreError};
use libssz_merkle::{Sha2Hasher, hash_nodes, merkleize, mix_in_length};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::RocksDbArchiveStore;

/// Most blocks one era1 file holds, and the number of blocks in each epoch.
pub const BLOCKS_PER_FILE: u64 = 8192;

/// Record type of the version marker every e2store file starts with (`"e2"`).
pub const VERSION: u16 = 0x3265;
/// Record type of a snappy-framed RLP block header.
pub const COMPRESSED_HEADER: u16 = 0x0003;
/// Record type of a snappy-framed RLP block body.
pub const COMPRESSED_BODY: u16 = 0x0004;
/// Record type of a snappy-framed RLP list of a block's receipts.
pub const COMPRESSED_RECEIPTS: u16 = 0x0005;
/// Record type of a block's total difficulty (32 bytes, little-endian).
pub const TOTAL_DIFFICULTY: u16 = 0x0006;
/// Record type of the file's accumulator root (32 bytes).
pub const ACCUMULATOR: u16 = 0x0007;
/// Record type of the block index that ends the file.
pub const BLOCK_INDEX: u16 = 0x3266;

/// Size of the header every record starts with.
const RECORD_HEADER_SIZE: u64 = 8;
/// Size of the accumulator record, header included.
const ACCUMULATOR_RECORD_SIZE: u64 = RECORD_HEADER_SIZE + 32;
/// Largest record data accepted. Compressed blocks and receipts stay far below it; a larger
/// length means a corrupt file, and would otherwise drive a huge allocation.
const MAX_RECORD_LENGTH: u32 = 64 * 1024 * 1024;
/// Largest decompressed record accepted, for the same reason.
const MAX_DECOMPRESSED_LENGTH: u64 = 256 * 1024 * 1024;

/// Blocks an import hands the block pipeline at a time, unless `ETHREX_IMPORT_BATCH_SIZE`
/// sets another number (see [`import_batch_size`]): as many as a full sync batch holds, so
/// the windows of blocks merkleized once fill.
const DEFAULT_IMPORT_BATCH_SIZE: usize = 2048;
/// Fewest blocks `ETHREX_IMPORT_BATCH_SIZE` may set.
const MIN_IMPORT_BATCH_SIZE: usize = 64;
/// Most blocks `ETHREX_IMPORT_BATCH_SIZE` may set.
const MAX_IMPORT_BATCH_SIZE: usize = 4096;

/// How many blocks an import hands the block pipeline at a time (see
/// [`Import::execute_chunk`]): `ETHREX_IMPORT_BATCH_SIZE` when it holds a number, kept
/// between [`MIN_IMPORT_BATCH_SIZE`] and [`MAX_IMPORT_BATCH_SIZE`], else
/// [`DEFAULT_IMPORT_BATCH_SIZE`]. The variable is read once.
pub(crate) fn import_batch_size() -> usize {
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        import_batch_size_from(std::env::var("ETHREX_IMPORT_BATCH_SIZE").ok().as_deref())
    })
}

/// [`import_batch_size`] for `raw`, the variable's value.
fn import_batch_size_from(raw: Option<&str>) -> usize {
    raw.and_then(|raw| raw.trim().parse::<usize>().ok())
        .map_or(DEFAULT_IMPORT_BATCH_SIZE, |size| {
            size.clamp(MIN_IMPORT_BATCH_SIZE, MAX_IMPORT_BATCH_SIZE)
        })
}
/// How often the import logs its progress.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

/// What can go wrong reading or importing era1 files.
#[derive(Debug, thiserror::Error)]
pub enum Era1Error {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// The file breaks the format: framing, record order, sizes, encodings, accumulator.
    #[error("{0}")]
    Format(String),
    /// A block that does not match its own header, or the chain around it.
    #[error("block {number}: {reason}")]
    InvalidBlock { number: BlockNumber, reason: String },
    /// A block the pipeline rejected or could not execute.
    #[error("block {number} failed to import: {error}")]
    Execution {
        number: BlockNumber,
        error: ChainError,
    },
    /// The files do not continue the database's chain, or the directory lacks a file.
    #[error("{0}")]
    Import(String),
    #[error("database error: {0}")]
    Store(#[from] StoreError),
    /// An error inside one file. The message carries the inner error, which is therefore
    /// not exposed as a source as well (it would print twice).
    #[error("{}: {error}", path.display())]
    File {
        path: PathBuf,
        error: Box<Era1Error>,
    },
}

impl Era1Error {
    pub(crate) fn format(reason: impl Into<String>) -> Self {
        Self::Format(reason.into())
    }

    pub(crate) fn in_file(self, path: &Path) -> Self {
        Self::File {
            path: path.to_path_buf(),
            error: Box::new(self),
        }
    }
}

// ===========================================================================
// Records.
// ===========================================================================

/// The header every e2store record starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordHeader {
    kind: u16,
    length: u32,
}

impl RecordHeader {
    fn read(reader: &mut impl Read) -> Result<Self, Era1Error> {
        let mut bytes = [0u8; RECORD_HEADER_SIZE as usize];
        reader.read_exact(&mut bytes)?;
        let [k0, k1, l0, l1, l2, l3, r0, r1] = bytes;
        if [r0, r1] != [0, 0] {
            return Err(Era1Error::format(
                "a record header has non-zero reserved bytes",
            ));
        }
        let header = Self {
            kind: u16::from_le_bytes([k0, k1]),
            length: u32::from_le_bytes([l0, l1, l2, l3]),
        };
        if header.length > MAX_RECORD_LENGTH {
            return Err(Era1Error::format(format!(
                "a record of type {:#06x} claims {} bytes, more than the {MAX_RECORD_LENGTH} \
                 accepted",
                header.kind, header.length
            )));
        }
        Ok(header)
    }

    /// Fails unless the record is of type `kind`.
    fn expect(self, kind: u16, what: &str) -> Result<Self, Era1Error> {
        if self.kind != kind {
            return Err(Era1Error::format(format!(
                "expected a {what} record (type {kind:#06x}), found type {:#06x}",
                self.kind
            )));
        }
        Ok(self)
    }

    /// Size of the record, header included.
    fn size(self) -> u64 {
        RECORD_HEADER_SIZE + u64::from(self.length)
    }
}

/// Reads a record's data. Callers check first that the record lies within the block
/// records ([`Era1Reader::next_record`]), so its length is bounded by the file.
fn read_data(reader: &mut impl Read, header: RecordHeader) -> Result<Vec<u8>, Era1Error> {
    let mut data = vec![0u8; header.length as usize];
    reader.read_exact(&mut data)?;
    Ok(data)
}

/// Writes one record and returns its size, header included.
pub fn write_record(writer: &mut impl Write, kind: u16, data: &[u8]) -> Result<u64, Era1Error> {
    let length = u32::try_from(data.len())
        .ok()
        .filter(|length| *length <= MAX_RECORD_LENGTH)
        .ok_or_else(|| {
            Era1Error::format(format!(
                "a record of {} bytes is larger than the format accepts",
                data.len()
            ))
        })?;
    let mut header = [0u8; RECORD_HEADER_SIZE as usize];
    header[..2].copy_from_slice(&kind.to_le_bytes());
    header[2..6].copy_from_slice(&length.to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(data)?;
    Ok(RECORD_HEADER_SIZE + u64::from(length))
}

/// Compresses `data` with snappy, in the framed format.
fn compress(data: &[u8]) -> Result<Vec<u8>, Era1Error> {
    let mut encoder = snap::write::FrameEncoder::new(Vec::new());
    encoder.write_all(data)?;
    encoder
        .into_inner()
        .map_err(|error| Era1Error::Io(error.into_error()))
}

/// Decompresses snappy-framed `data`.
fn decompress(data: &[u8], what: &str) -> Result<Vec<u8>, Era1Error> {
    let mut out = Vec::new();
    snap::read::FrameDecoder::new(data)
        .take(MAX_DECOMPRESSED_LENGTH + 1)
        .read_to_end(&mut out)
        .map_err(|error| Era1Error::format(format!("{what}: snappy decompression: {error}")))?;
    if out.len() as u64 > MAX_DECOMPRESSED_LENGTH {
        return Err(Era1Error::format(format!(
            "{what} decompresses to more than {MAX_DECOMPRESSED_LENGTH} bytes"
        )));
    }
    Ok(out)
}

fn decode<T: RLPDecode>(bytes: &[u8], what: &str) -> Result<T, Era1Error> {
    T::decode(bytes).map_err(|error| Era1Error::format(format!("{what}: {error}")))
}

fn read_u64(reader: &mut impl Read) -> Result<u64, Era1Error> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

// ===========================================================================
// Accumulator.
// ===========================================================================

/// The accumulator of a file whose blocks have these hashes and total difficulties, in
/// order: the SSZ hash tree root of `List[HeaderRecord, 8192]`.
pub fn accumulator_root(records: &[(H256, U256)]) -> Result<H256, Era1Error> {
    if records.len() as u64 > BLOCKS_PER_FILE {
        return Err(Era1Error::format(format!(
            "an accumulator covers at most {BLOCKS_PER_FILE} blocks, got {}",
            records.len()
        )));
    }
    let hasher = Sha2Hasher;
    // A two-field container of 32-byte fields hashes as its two chunks.
    let leaves: Vec<[u8; 32]> = records
        .iter()
        .map(|(block_hash, total_difficulty)| {
            hash_nodes(&hasher, &block_hash.0, &total_difficulty.to_little_endian())
        })
        .collect();
    let root = merkleize(&hasher, &leaves, Some(BLOCKS_PER_FILE as usize));
    Ok(H256(mix_in_length(&hasher, &root, records.len())))
}

/// Parses a list of trusted accumulator roots, one per epoch in order: one hex root per line
/// (`0x` optional); blank lines and lines starting with `#` are skipped.
pub fn parse_accumulator_list(text: &str) -> Result<Vec<H256>, Era1Error> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let digits = line.strip_prefix("0x").unwrap_or(line);
            if digits.len() != 64 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Era1Error::format(format!(
                    "not a 32-byte hex accumulator root: {line:?}"
                )));
            }
            let mut root = [0u8; 32];
            for (byte, pair) in root.iter_mut().zip(digits.as_bytes().chunks(2)) {
                let pair = std::str::from_utf8(pair)
                    .map_err(|_| Era1Error::format(format!("not hex: {line:?}")))?;
                *byte = u8::from_str_radix(pair, 16)
                    .map_err(|_| Era1Error::format(format!("not hex: {line:?}")))?;
            }
            Ok(H256(root))
        })
        .collect()
}

// ===========================================================================
// File names.
// ===========================================================================

/// What an era1 file's name says: `<network>-<epoch>-<short-root>.era1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Era1FileName {
    pub network: String,
    pub epoch: u64,
    /// The first four bytes of the file's accumulator.
    pub short_root: [u8; 4],
}

impl Era1FileName {
    /// Parses a file name; `None` when it is not an era1 name.
    pub fn parse(name: &str) -> Option<Self> {
        let stem = name.strip_suffix(".era1")?;
        let mut parts = stem.rsplitn(3, '-');
        let short_root = parts.next()?;
        let epoch = parts.next()?;
        let network = parts.next()?;
        if network.is_empty()
            || epoch.len() < 5
            || !epoch.bytes().all(|b| b.is_ascii_digit())
            || short_root.len() != 8
            || !short_root.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        Some(Self {
            network: network.to_string(),
            epoch: epoch.parse().ok()?,
            short_root: u32::from_str_radix(short_root, 16).ok()?.to_be_bytes(),
        })
    }

    /// The name of epoch `epoch`'s file of `network`, whose accumulator is `accumulator`.
    pub fn format(network: &str, epoch: u64, accumulator: H256) -> String {
        let [a, b, c, d, ..] = accumulator.0;
        format!("{network}-{epoch:05}-{a:02x}{b:02x}{c:02x}{d:02x}.era1")
    }

    /// The first block of the file's epoch.
    pub fn first_block(&self) -> Option<BlockNumber> {
        self.epoch.checked_mul(BLOCKS_PER_FILE)
    }
}

/// Lists the era1 files in `dir` by epoch. Every `.era1` file must carry an era1 name, all
/// of one network (`network`, when given), and no epoch may appear twice. Other files are
/// left out.
pub fn discover_era1_files(
    dir: &Path,
    network: Option<&str>,
) -> Result<Vec<(PathBuf, Era1FileName)>, Era1Error> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".era1") {
            continue;
        }
        let parsed = Era1FileName::parse(name).ok_or_else(|| {
            Era1Error::format(format!(
                "{name} is not named <network>-<epoch>-<short-root>.era1"
            ))
        })?;
        if !path.is_file() {
            return Err(Era1Error::format(format!("{name} is not a file")));
        }
        files.push((path, parsed));
    }
    files.sort_by_key(|(_, name)| name.epoch);
    if let Some((_, first)) = files.first() {
        let expected = network.unwrap_or(&first.network);
        if let Some((path, other)) = files.iter().find(|(_, name)| name.network != expected) {
            return Err(Era1Error::format(format!(
                "{} belongs to network {:?}, expected {expected:?}",
                path.display(),
                other.network
            )));
        }
    }
    for pair in files.windows(2) {
        if let [(first, a), (second, b)] = pair
            && a.epoch == b.epoch
        {
            return Err(Era1Error::format(format!(
                "{} and {} hold the same epoch {}",
                first.display(),
                second.display(),
                a.epoch
            )));
        }
    }
    Ok(files)
}

// ===========================================================================
// Reading.
// ===========================================================================

/// An era1 file open for reading. Opening reads its tail (block index and accumulator);
/// [`Self::scan`] then checks the blocks against them and [`Self::read_block`] reads each
/// block in full.
#[derive(Debug)]
pub struct Era1Reader {
    path: PathBuf,
    reader: BufReader<File>,
    starting_number: BlockNumber,
    /// Where each block's header record starts.
    header_offsets: Vec<u64>,
    /// Where the accumulator record starts; the block tuples and any other entries end there.
    accumulator_offset: u64,
    accumulator: H256,
}

/// What [`Era1Reader::scan`] read from a file: every block's header, hash and total
/// difficulty, all consistent with each other and with the file's accumulator.
#[derive(Debug, Clone)]
pub struct Era1Scan {
    pub headers: Vec<BlockHeader>,
    pub hashes: Vec<H256>,
    pub total_difficulties: Vec<U256>,
    /// Where each block's body record starts.
    body_offsets: Vec<u64>,
}

impl Era1Reader {
    /// Opens `path` and reads its block index and accumulator.
    pub fn open(path: &Path) -> Result<Self, Era1Error> {
        Self::open_file(path).map_err(|error| error.in_file(path))
    }

    fn open_file(path: &Path) -> Result<Self, Era1Error> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut reader = BufReader::new(file);

        let version = RecordHeader::read(&mut reader)?.expect(VERSION, "version")?;
        if version.length != 0 {
            return Err(Era1Error::format("the version record carries data"));
        }

        // The block count is the file's last 8 bytes; it gives the index record's size.
        let count_offset = file_len
            .checked_sub(8)
            .ok_or_else(|| Era1Error::format("the file is too short for a block index"))?;
        reader.seek(SeekFrom::Start(count_offset))?;
        let count = read_u64(&mut reader)?;
        if count == 0 || count > BLOCKS_PER_FILE {
            return Err(Era1Error::format(format!(
                "the block index counts {count} blocks, expected 1 to {BLOCKS_PER_FILE}"
            )));
        }
        let index_data_len = 16 + 8 * count;
        let index_offset = file_len
            .checked_sub(RECORD_HEADER_SIZE + index_data_len)
            .ok_or_else(|| Era1Error::format("the file is too short for its block index"))?;
        reader.seek(SeekFrom::Start(index_offset))?;
        let index = RecordHeader::read(&mut reader)?.expect(BLOCK_INDEX, "block index")?;
        if u64::from(index.length) != index_data_len {
            return Err(Era1Error::format(
                "the block index record's length does not match its count",
            ));
        }
        let starting_number = read_u64(&mut reader)?;
        starting_number
            .checked_add(count - 1)
            .ok_or_else(|| Era1Error::format("the block index overflows block numbers"))?;

        let accumulator_offset = index_offset
            .checked_sub(ACCUMULATOR_RECORD_SIZE)
            .filter(|offset| *offset >= RECORD_HEADER_SIZE)
            .ok_or_else(|| Era1Error::format("the file is too short for its accumulator"))?;
        let mut header_offsets = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let relative = i64::from_le_bytes(read_u64(&mut reader)?.to_le_bytes());
            let offset = i64::try_from(index_offset)
                .ok()
                .and_then(|base| base.checked_add(relative))
                .and_then(|offset| u64::try_from(offset).ok())
                .filter(|offset| (RECORD_HEADER_SIZE..accumulator_offset).contains(offset))
                .ok_or_else(|| {
                    Era1Error::format(format!(
                        "the block index points outside the block records: {relative}"
                    ))
                })?;
            header_offsets.push(offset);
        }
        if read_u64(&mut reader)? != count {
            return Err(Era1Error::format("the block index's two counts differ"));
        }

        reader.seek(SeekFrom::Start(accumulator_offset))?;
        let record = RecordHeader::read(&mut reader)?.expect(ACCUMULATOR, "accumulator")?;
        if record.length != 32 {
            return Err(Era1Error::format("the accumulator record is not 32 bytes"));
        }
        let mut accumulator = [0u8; 32];
        reader.read_exact(&mut accumulator)?;

        Ok(Self {
            path: path.to_path_buf(),
            reader,
            starting_number,
            header_offsets,
            accumulator_offset,
            accumulator: H256(accumulator),
        })
    }

    /// The first block's number.
    pub fn starting_number(&self) -> BlockNumber {
        self.starting_number
    }

    /// The last block's number.
    pub fn last_number(&self) -> BlockNumber {
        // `open` checked that this does not overflow, and that there is a block.
        self.starting_number + self.header_offsets.len() as u64 - 1
    }

    /// How many blocks the file holds.
    pub fn block_count(&self) -> usize {
        self.header_offsets.len()
    }

    /// The accumulator the file records.
    pub fn accumulator(&self) -> H256 {
        self.accumulator
    }

    /// Reads the header of the record at `position`, where the reader stands, and returns
    /// it with the offset where the record ends. The whole record must end at or before the
    /// accumulator record: that is checked before anything is allocated for its data or
    /// skipped over, so a length a corrupt file claims cannot drive either.
    fn next_record(&mut self, position: u64) -> Result<(RecordHeader, u64), Era1Error> {
        let record = RecordHeader::read(&mut self.reader)?;
        let end = position
            .checked_add(record.size())
            .filter(|end| *end <= self.accumulator_offset)
            .ok_or_else(|| {
                Era1Error::format(format!(
                    "the record of type {:#06x} at offset {position} runs past the block \
                     records",
                    record.kind
                ))
            })?;
        Ok((record, end))
    }

    /// Reads every block's header and total difficulty, in order, and checks the file: the
    /// records come in the format's order, the index points at each block's header, the
    /// blocks are numbered consecutively and each names the previous one as its parent, each
    /// total difficulty adds the block's difficulty to the previous one (and equals it for
    /// block 0), and the accumulator the blocks hash to is the one the file records. Bodies
    /// and receipts are skipped over: [`Self::read_block`] checks them.
    pub fn scan(&mut self) -> Result<Era1Scan, Era1Error> {
        let path = self.path.clone();
        self.scan_file().map_err(|error| error.in_file(&path))
    }

    fn scan_file(&mut self) -> Result<Era1Scan, Era1Error> {
        let count = self.header_offsets.len();
        let mut scan = Era1Scan {
            headers: Vec::with_capacity(count),
            hashes: Vec::with_capacity(count),
            total_difficulties: Vec::with_capacity(count),
            body_offsets: Vec::with_capacity(count),
        };
        // The block tuples follow the version record directly.
        let mut position = RECORD_HEADER_SIZE;
        self.reader.seek(SeekFrom::Start(position))?;
        // A copy (8 bytes a block): the loop reads records through `self`.
        let header_offsets = self.header_offsets.clone();
        for (index, expected_offset) in header_offsets.into_iter().enumerate() {
            let number = self.starting_number + index as u64;
            if position != expected_offset {
                return Err(Era1Error::format(format!(
                    "the block index does not point at block {number}'s header record"
                )));
            }
            let (record, end) = self.next_record(position)?;
            let record = record.expect(COMPRESSED_HEADER, "header")?;
            let encoded = read_data(&mut self.reader, record)?;
            let header: BlockHeader = decode(&decompress(&encoded, "header")?, "header")?;
            position = end;
            if header.number != number {
                return Err(Era1Error::format(format!(
                    "block {number}'s header carries number {}",
                    header.number
                )));
            }

            scan.body_offsets.push(position);
            for (kind, what) in [(COMPRESSED_BODY, "body"), (COMPRESSED_RECEIPTS, "receipts")] {
                let (record, end) = self.next_record(position)?;
                let record = record.expect(kind, what)?;
                self.reader.seek_relative(i64::from(record.length))?;
                position = end;
            }

            let (record, end) = self.next_record(position)?;
            let record = record.expect(TOTAL_DIFFICULTY, "total difficulty")?;
            if record.length != 32 {
                return Err(Era1Error::format(format!(
                    "block {number}'s total difficulty is not 32 bytes"
                )));
            }
            let total_difficulty = U256::from_little_endian(&read_data(&mut self.reader, record)?);
            position = end;

            let expected_total_difficulty = match scan.total_difficulties.last() {
                Some(previous) => {
                    Some(previous.checked_add(header.difficulty).ok_or_else(|| {
                        Era1Error::format(format!("block {number}'s total difficulty overflows"))
                    })?)
                }
                None if number == 0 => Some(header.difficulty),
                // The difficulty before the file is not known here; the caller checks the
                // link between files.
                None => None,
            };
            if expected_total_difficulty.is_some_and(|expected| expected != total_difficulty) {
                return Err(Era1Error::InvalidBlock {
                    number,
                    reason: format!(
                        "total difficulty {total_difficulty} is not the previous total plus the \
                         block's difficulty"
                    ),
                });
            }
            let hash = header.hash();
            if let Some(parent) = scan.hashes.last()
                && header.parent_hash != *parent
            {
                return Err(Era1Error::InvalidBlock {
                    number,
                    reason: format!(
                        "parent hash {:#x} is not block {}'s hash {parent:#x}",
                        header.parent_hash,
                        number - 1
                    ),
                });
            }
            scan.headers.push(header);
            scan.hashes.push(hash);
            scan.total_difficulties.push(total_difficulty);
        }

        // Entries the format allows between the blocks and the accumulator; none is used.
        while position < self.accumulator_offset {
            let (record, end) = self.next_record(position)?;
            self.reader.seek_relative(i64::from(record.length))?;
            position = end;
        }

        let records: Vec<(H256, U256)> = scan
            .hashes
            .iter()
            .copied()
            .zip(scan.total_difficulties.iter().copied())
            .collect();
        let computed = accumulator_root(&records)?;
        if computed != self.accumulator {
            return Err(Era1Error::format(format!(
                "the blocks hash to accumulator {computed:#x}, the file records {:#x}",
                self.accumulator
            )));
        }
        Ok(scan)
    }

    /// Reads the block at position `index` in the file, with its receipts, and checks them
    /// against the header `scan` read for it: the transactions, ommers and withdrawals roots,
    /// the ommer rules of a proof-of-work block, one receipt per transaction, and the
    /// receipts root and logs bloom.
    pub fn read_block(
        &mut self,
        scan: &Era1Scan,
        index: usize,
    ) -> Result<(Block, Vec<Receipt>), Era1Error> {
        let path = self.path.clone();
        self.read_block_in_file(scan, index)
            .map_err(|error| error.in_file(&path))
    }

    fn read_block_in_file(
        &mut self,
        scan: &Era1Scan,
        index: usize,
    ) -> Result<(Block, Vec<Receipt>), Era1Error> {
        let (Some(header), Some(body_offset)) =
            (scan.headers.get(index), scan.body_offsets.get(index))
        else {
            return Err(Era1Error::format(format!(
                "the file holds no block at position {index}"
            )));
        };
        let number = header.number;
        self.reader.seek(SeekFrom::Start(*body_offset))?;
        let what = format!("block {number}'s body");
        let (record, receipts_offset) = self.next_record(*body_offset)?;
        let record = record.expect(COMPRESSED_BODY, &what)?;
        let body: BlockBody = decode(
            &decompress(&read_data(&mut self.reader, record)?, &what)?,
            &what,
        )?;
        let what = format!("block {number}'s receipts");
        let (record, _) = self.next_record(receipts_offset)?;
        let record = record.expect(COMPRESSED_RECEIPTS, &what)?;
        let receipts: Vec<ReceiptWithBloom> = decode(
            &decompress(&read_data(&mut self.reader, record)?, &what)?,
            &what,
        )?;
        let receipts: Vec<Receipt> = receipts.iter().map(Receipt::from).collect();
        check_block(header, &body, &receipts)?;
        Ok((Block::new(header.clone(), body), receipts))
    }
}

/// Checks a block's body and receipts against its header. See [`Era1Reader::read_block`].
fn check_block(
    header: &BlockHeader,
    body: &BlockBody,
    receipts: &[Receipt],
) -> Result<(), Era1Error> {
    let invalid = |reason: String| Era1Error::InvalidBlock {
        number: header.number,
        reason,
    };
    validate_block_body(header, body, &NativeCrypto).map_err(|error| invalid(error.to_string()))?;
    // A proof-of-stake body must hold no ommers, which leaves its ommers hash to the header
    // checks; compare it here as well, for every block.
    let ommers_hash = H256(NativeCrypto.keccak256(&body.ommers.encode_to_vec()));
    if ommers_hash != header.ommers_hash {
        return Err(invalid(format!(
            "ommers hash {ommers_hash:#x} differs from the header's {:#x}",
            header.ommers_hash
        )));
    }
    if receipts.len() != body.transactions.len() {
        return Err(invalid(format!(
            "{} receipts for {} transactions",
            receipts.len(),
            body.transactions.len()
        )));
    }
    let (receipts_root, logs_bloom) = compute_receipts_root_and_logs_bloom(receipts, &NativeCrypto);
    if receipts_root != header.receipts_root {
        return Err(invalid(format!(
            "receipts root {receipts_root:#x} differs from the header's {:#x}",
            header.receipts_root
        )));
    }
    if logs_bloom != header.logs_bloom {
        return Err(invalid(
            "the receipts' logs bloom differs from the header's".to_string(),
        ));
    }
    Ok(())
}

// ===========================================================================
// Writing.
// ===========================================================================

/// Writes an era1 file: [`Self::add_block`] for each block in order, then [`Self::finish`].
#[derive(Debug)]
pub struct Era1Writer<W: Write> {
    writer: W,
    written: u64,
    starting_number: Option<BlockNumber>,
    header_offsets: Vec<u64>,
    records: Vec<(H256, U256)>,
}

impl<W: Write> Era1Writer<W> {
    /// Starts a file on `writer`.
    pub fn new(mut writer: W) -> Result<Self, Era1Error> {
        let written = write_record(&mut writer, VERSION, &[])?;
        Ok(Self {
            writer,
            written,
            starting_number: None,
            header_offsets: Vec::new(),
            records: Vec::new(),
        })
    }

    /// Appends `block`, with its receipts and its total difficulty: the sum of the
    /// difficulties of every block up to it, genesis included. Blocks must be consecutive.
    pub fn add_block(
        &mut self,
        block: &Block,
        receipts: &[Receipt],
        total_difficulty: U256,
    ) -> Result<(), Era1Error> {
        let number = block.header.number;
        let expected = match self.starting_number {
            None => number,
            Some(start) => start
                .checked_add(self.records.len() as u64)
                .ok_or_else(|| Era1Error::format("block numbers overflow"))?,
        };
        if number != expected {
            return Err(Era1Error::format(format!(
                "expected block {expected}, got block {number}"
            )));
        }
        if self.records.len() as u64 >= BLOCKS_PER_FILE {
            return Err(Era1Error::format(format!(
                "an era1 file holds at most {BLOCKS_PER_FILE} blocks"
            )));
        }
        let receipts: Vec<ReceiptWithBloom> = receipts.iter().map(ReceiptWithBloom::from).collect();
        let offset = self.written;
        for (kind, encoded) in [
            (COMPRESSED_HEADER, block.header.encode_to_vec()),
            (COMPRESSED_BODY, block.body.encode_to_vec()),
            (COMPRESSED_RECEIPTS, receipts.encode_to_vec()),
        ] {
            self.written += write_record(&mut self.writer, kind, &compress(&encoded)?)?;
        }
        self.written += write_record(
            &mut self.writer,
            TOTAL_DIFFICULTY,
            &total_difficulty.to_little_endian(),
        )?;
        self.starting_number.get_or_insert(number);
        self.header_offsets.push(offset);
        self.records.push((block.hash(), total_difficulty));
        Ok(())
    }

    /// Writes the accumulator and the block index, and returns the writer and the
    /// accumulator (which names the file: see [`Era1FileName::format`]).
    pub fn finish(mut self) -> Result<(W, H256), Era1Error> {
        let starting_number = self
            .starting_number
            .ok_or_else(|| Era1Error::format("an era1 file needs at least one block"))?;
        let accumulator = accumulator_root(&self.records)?;
        self.written += write_record(&mut self.writer, ACCUMULATOR, accumulator.as_bytes())?;
        let index_offset = i64::try_from(self.written)
            .map_err(|_| Era1Error::format("the file is too large for its block index"))?;
        let mut index = Vec::with_capacity(16 + 8 * self.header_offsets.len());
        index.extend_from_slice(&starting_number.to_le_bytes());
        for offset in &self.header_offsets {
            let offset = i64::try_from(*offset)
                .map_err(|_| Era1Error::format("the file is too large for its block index"))?;
            index.extend_from_slice(&(offset - index_offset).to_le_bytes());
        }
        index.extend_from_slice(&(self.header_offsets.len() as u64).to_le_bytes());
        write_record(&mut self.writer, BLOCK_INDEX, &index)?;
        self.writer.flush()?;
        Ok((self.writer, accumulator))
    }
}

// ===========================================================================
// Import.
// ===========================================================================

/// Options of [`import_era1_dir`].
#[derive(Debug, Clone, Default)]
pub struct Era1ImportOptions {
    /// The network the file names must carry (`mainnet` in `mainnet-00000-5ec1ffb8.era1`);
    /// any single one when `None`.
    pub network: Option<String>,
    /// The last block to import; every block the files hold when `None`.
    pub max_block: Option<BlockNumber>,
    /// Trusted accumulator roots, by epoch. When given, each file's accumulator must be its
    /// epoch's, which ties the blocks to a known history before any of them executes.
    pub expected_accumulators: Option<Vec<H256>>,
}

/// What [`import_era1_dir`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Era1ImportSummary {
    /// Files whose blocks were checked against their accumulator.
    pub files_checked: usize,
    pub blocks_imported: u64,
    pub gas_used: u64,
    /// The canonical head once the import stopped.
    pub head: BlockNumber,
    /// Whether `cancel` stopped the import before its end.
    pub interrupted: bool,
}

/// Imports the era1 files in `dir`: every block above the store's head, in order, up to
/// `options.max_block`, each one executed and validated by the block pipeline (state root,
/// receipts root, gas, header rules), so an attached archive records every block's state.
///
/// Each file is checked whole before any of its blocks executes: framing, numbering, parent
/// links, total difficulties, its accumulator, and the expected root for its epoch when the
/// options carry them. The first file imported must continue the database's chain at its
/// head, and every file the one before it. Each block's body and receipts are then checked
/// against its header as it is read.
///
/// The blocks run in batches of [`import_batch_size`] through one window pipeline, kept open
/// from batch to batch and from file to file (see
/// `Blockchain::add_blocks_in_batch_streaming`). After each batch the head moves to the
/// newest block the pipeline stored; the blocks of its last window stay pending until a later
/// batch, or the end of the import, stores them. An import that stops at its end, on
/// `cancel`, or on an error first stores and makes canonical every block it ran that it can,
/// and on an execution error the head ends at the last block stored before the one that
/// failed. Every move of the head commits the state up to
/// [`DB_COMMIT_THRESHOLD`](ethrex_storage::DB_COMMIT_THRESHOLD) blocks below it, or, where
/// blocks run in windows merkleized once (a plain or sparse archive), up to the last window
/// that ends at or below that block. An import that ends, or stops on `cancel`, waits for the
/// last such commit, so the next start re-executes only the blocks above it. A crash can
/// leave the state on disk above the head, a batch committing by depth before it ends: the
/// next start adopts the committed blocks as the head (see `regenerate_head_state`), and the
/// blocks after them run again.
///
/// Requires the store's head state at hand (the caller regenerates it after a restart), and,
/// with an archive attached, flat key-value generation complete. The import's commits leave
/// `STATE_HISTORY` without entries (see `Store::skip_state_history_upto`).
pub async fn import_era1_dir(
    store: &Store,
    blockchain: &Blockchain,
    dir: &Path,
    options: &Era1ImportOptions,
    archive: Option<&RocksDbArchiveStore>,
    cancel: &CancellationToken,
) -> Result<Era1ImportSummary, Era1Error> {
    let files = discover_era1_files(dir, options.network.as_deref())?;
    if files.is_empty() {
        return Err(Era1Error::Import(format!(
            "no .era1 files in {}",
            dir.display()
        )));
    }
    if store.has_archive() && !store.flatkeyvalue_fully_generated()? {
        return Err(Era1Error::Import(
            "flat key-value generation must complete before blocks are archived".to_string(),
        ));
    }
    let head_number = store.get_latest_block_number()?;
    let head = store
        .get_block_header(head_number)?
        .ok_or_else(|| Era1Error::Import(format!("the database lacks its head {head_number}")))?;
    if !store.has_state_root(head.state_root)? {
        return Err(Era1Error::Import(format!(
            "the state of the head block {head_number} is not at hand: regenerate it first"
        )));
    }
    // History far below any chain head: no reorg unwinds it, so its commits write no
    // `STATE_HISTORY` entries, which would otherwise pile up for the whole import. The
    // archive still records every block. Kept until the import returns, after its last
    // commit.
    let _journal_skip = store.skip_state_history_upto(BlockNumber::MAX);

    // Each block's body is checked against its header as its file is read.
    let mut import = Import::new(store, blockchain, archive, (head_number, head.hash()), true);
    let last_wanted = options.max_block.unwrap_or(BlockNumber::MAX);
    let batch_size = import_batch_size() as u64;
    // Whatever stops the run, the blocks it ran are stored and made canonical first.
    let ran = async {
        // The last block of the previous file imported in this run: number, hash, total
        // difficulty.
        let mut previous: Option<(BlockNumber, H256, U256)> = None;
        for (path, name) in files {
            // The window pipeline stays open across files: the next block is the one after
            // the last one run, stored or not.
            let next = import.next_block();
            if next > last_wanted {
                break;
            }
            let first = name
                .first_block()
                .ok_or_else(|| Era1Error::format(format!("{}: epoch overflows", path.display())))?;
            // Wholly at or below the head (an epoch holds at most `BLOCKS_PER_FILE` blocks).
            if first.saturating_add(BLOCKS_PER_FILE) <= next {
                continue;
            }
            if first > next {
                return Err(Era1Error::Import(format!(
                    "no era1 file holds block {next}: the next file, {}, starts at block {first}",
                    path.display()
                )));
            }
            let mut reader = Era1Reader::open(&path)?;
            check_file_identity(&reader, &name, options).map_err(|error| error.in_file(&path))?;
            if reader.last_number() < next {
                // A short last epoch, already imported.
                continue;
            }
            let scan = reader.scan()?;
            import
                .check_link(&scan, first, previous)
                .await
                .map_err(|error| error.in_file(&path))?;
            import.summary.files_checked += 1;

            let last = reader.last_number().min(last_wanted);
            let mut number = next;
            while number <= last {
                if cancel.is_cancelled() {
                    import.summary.interrupted = true;
                    break;
                }
                let chunk_last = last.min(number.saturating_add(batch_size - 1));
                let mut chunk = Vec::with_capacity((chunk_last - number + 1) as usize);
                for block_number in number..=chunk_last {
                    let index = (block_number - first) as usize;
                    let (block, _) = reader.read_block(&scan, index)?;
                    chunk.push(block);
                }
                import.execute_chunk(chunk).await?;
                number = chunk_last + 1;
                tokio::task::yield_now().await;
            }
            if import.summary.interrupted {
                break;
            }
            previous = match (scan.hashes.last(), scan.total_difficulties.last()) {
                (Some(hash), Some(total_difficulty)) => {
                    Some((reader.last_number(), *hash, *total_difficulty))
                }
                _ => None,
            };
        }
        Ok::<(), Era1Error>(())
    }
    .await;
    let finished = import.finish().await;
    ran?;
    finished?;
    store.wait_for_persistence_idle().await?;
    info!(
        head = import.summary.head,
        blocks = import.summary.blocks_imported,
        files = import.summary.files_checked,
        seconds = format!("{:.1}", import.progress.started.elapsed().as_secs_f64()),
        interrupted = import.summary.interrupted,
        "Era1 import stopped"
    );
    Ok(import.summary)
}

/// Checks that a file is the one its name and the options say it is: its first block starts
/// its epoch, its accumulator begins with the name's short root, and it is the trusted root
/// of its epoch when the options carry them.
pub(crate) fn check_file_identity(
    reader: &Era1Reader,
    name: &Era1FileName,
    options: &Era1ImportOptions,
) -> Result<(), Era1Error> {
    if name.first_block() != Some(reader.starting_number()) {
        return Err(Era1Error::format(format!(
            "the name says epoch {}, but the first block is {}",
            name.epoch,
            reader.starting_number()
        )));
    }
    let accumulator = reader.accumulator();
    if accumulator.0[..4] != name.short_root {
        return Err(Era1Error::format(format!(
            "the accumulator {accumulator:#x} does not start with the name's short root"
        )));
    }
    if let Some(expected) = &options.expected_accumulators {
        let epoch = usize::try_from(name.epoch).ok();
        match epoch.and_then(|epoch| expected.get(epoch)) {
            Some(root) if *root == accumulator => {}
            Some(root) => {
                return Err(Era1Error::format(format!(
                    "the accumulator {accumulator:#x} is not epoch {}'s trusted root {root:#x}",
                    name.epoch
                )));
            }
            None => {
                return Err(Era1Error::format(format!(
                    "the trusted accumulator list has no root for epoch {}",
                    name.epoch
                )));
            }
        }
    }
    Ok(())
}

/// The state of a running import.
pub(crate) struct Import<'a> {
    store: &'a Store,
    blockchain: &'a Blockchain,
    archive: Option<&'a RocksDbArchiveStore>,
    /// The canonical head: number and hash.
    head: (BlockNumber, H256),
    /// The blocks run and not made canonical yet, oldest first: number, hash and gas used.
    uncanonicalized: Vec<(BlockNumber, H256, u64)>,
    /// The block after the last one run, stored or not.
    next_block: BlockNumber,
    pub(crate) summary: Era1ImportSummary,
    progress: Progress,
    /// Whether the blocks' bodies were checked against their headers as they were read, so
    /// execution need not check them again.
    bodies_checked: bool,
}

/// Computes `(needs_checkpoint, max_subchunk)` for an inline-Merkle v2 rollback ring.
///
/// When `unsealed_depth >= rollback_window`, an explicit checkpoint through the current canonical
/// head is required before executing more blocks, after which `rollback_window` slots are free
/// (capped at `rollback_window.saturating_sub(fcu_lag).max(1)` so steady-state sub-chunks stay
/// aligned with the FCU checkpoint lag).
pub(crate) fn plan_v2_subchunk(
    rollback_window: usize,
    fcu_lag: usize,
    unsealed_depth: usize,
) -> (bool, usize) {
    let window = rollback_window.max(1);
    let chunk_cap = window.saturating_sub(fcu_lag).max(1);
    let available = window.saturating_sub(unsealed_depth);
    if available == 0 {
        (true, chunk_cap)
    } else {
        (false, available.min(chunk_cap).max(1))
    }
}

/// Computes the safe sub-chunk capacity for executing a batch of blocks on `store`.
///
/// Legacy trie-layered stores accept arbitrarily large batches (`usize::MAX`). Format v2
/// inline-Merkle stores (`EthrexDB`) hold at most `inline_merkle_v2_rollback_window()` unsealed
/// blocks in their ring buffer, so large offline `.era1` / era-parallel batches must sub-chunk
/// within the remaining unsealed headroom and canonicalize between sub-chunks so FCU checkpoints
/// drain the ring before it fills.
pub(crate) fn execution_subchunk_capacity(
    store: &Store,
    head_hash: H256,
) -> Result<usize, StoreError> {
    if !store.is_inline_merkle_v2() {
        return Ok(usize::MAX);
    }
    let rollback_window = store.inline_merkle_v2_rollback_window().max(1);
    let fcu_lag = usize::try_from(store.inline_merkle_v2_fcu_checkpoint_lag()).unwrap_or(16);
    let (needs_checkpoint, _) = plan_v2_subchunk(
        rollback_window,
        fcu_lag,
        store.inline_merkle_v2_unsealed_depth(),
    );
    if needs_checkpoint {
        store.checkpoint_inline_merkle_v2_through(head_hash)?;
    }
    let (still_needs_checkpoint, cap) = plan_v2_subchunk(
        rollback_window,
        fcu_lag,
        store.inline_merkle_v2_unsealed_depth(),
    );
    if still_needs_checkpoint {
        return Err(StoreError::Custom(format!(
            "EthrexDB rollback window remains full after checkpointing through {head_hash:#x} (unsealed_depth={}, rollback_window={rollback_window})",
            store.inline_merkle_v2_unsealed_depth()
        )));
    }
    Ok(cap)
}

impl<'a> Import<'a> {
    /// An import onto `store`, whose canonical head is `head` (number and hash).
    pub(crate) fn new(
        store: &'a Store,
        blockchain: &'a Blockchain,
        archive: Option<&'a RocksDbArchiveStore>,
        head: (BlockNumber, H256),
        bodies_checked: bool,
    ) -> Self {
        Self {
            store,
            blockchain,
            archive,
            head,
            uncanonicalized: Vec::new(),
            next_block: head.0.saturating_add(1),
            summary: Era1ImportSummary {
                head: head.0,
                ..Default::default()
            },
            progress: Progress::new(),
            bodies_checked,
        }
    }

    /// The block after the last one run, stored or not: the next one to run.
    pub(crate) fn next_block(&self) -> BlockNumber {
        self.next_block
    }

    /// Checks that a file continues the chain: the previous file's last block when this run
    /// imported one, the database's head otherwise.
    async fn check_link(
        &self,
        scan: &Era1Scan,
        first: BlockNumber,
        previous: Option<(BlockNumber, H256, U256)>,
    ) -> Result<(), Era1Error> {
        let (Some(first_header), Some(first_total_difficulty)) =
            (scan.headers.first(), scan.total_difficulties.first())
        else {
            return Err(Era1Error::format("the file holds no block"));
        };
        if let Some((number, hash, total_difficulty)) = previous {
            if number.checked_add(1) != Some(first) || first_header.parent_hash != hash {
                return Err(Era1Error::InvalidBlock {
                    number: first,
                    reason: format!("does not continue block {number} of the previous file"),
                });
            }
            if total_difficulty.checked_add(first_header.difficulty)
                != Some(*first_total_difficulty)
            {
                return Err(Era1Error::InvalidBlock {
                    number: first,
                    reason: "its total difficulty does not continue the previous file's"
                        .to_string(),
                });
            }
            return Ok(());
        }
        let (head_number, head_hash) = self.head;
        let file_hash = match head_number.checked_sub(first) {
            // The head is in this file: the file must hold the same block there.
            Some(index) => scan.hashes.get(index as usize).copied(),
            // The file starts right above the head.
            None => Some(first_header.parent_hash),
        };
        if file_hash != Some(head_hash) {
            return Err(Era1Error::Import(format!(
                "the files do not continue the database's chain: block {head_number} is \
                 {head_hash:#x} in the database, {} in the files",
                file_hash.map_or_else(|| "absent".to_string(), |hash| format!("{hash:#x}"))
            )));
        }
        Ok(())
    }

    /// Runs `blocks`, consecutive and following the last block run, as one batch through the
    /// window pipeline the import keeps open: their senders recovered together and the state
    /// they touch warmed ahead of execution (see `Blockchain::add_blocks_in_batch_streaming`).
    /// The blocks it stored, of this batch or of a window an earlier one left pending, become
    /// canonical, the newest one the head; those of its last window stay pending. The batch
    /// is never cancelled midway (the import stops between batches). When a block fails, the
    /// blocks stored before it become canonical, and the error names it.
    pub(crate) async fn execute_chunk(&mut self, blocks: Vec<Block>) -> Result<(), Era1Error> {
        if blocks.is_empty() {
            return Ok(());
        }
        let mut pending: std::collections::VecDeque<Block> = blocks.into();
        let mut budget_cap: Option<usize> = None;
        let mut single_block_ckpt_retried = false;
        while !pending.is_empty() {
            let cap = execution_subchunk_capacity(self.store, self.head.1)?;
            let effective_cap = budget_cap.map_or(cap, |b| b.min(cap)).max(1);
            let take = pending.len().min(effective_cap);
            let sub_blocks: Vec<Block> = pending.iter().take(take).cloned().collect();
            let Some((last_number, last_hash)) = sub_blocks
                .last()
                .map(|block| (block.header.number, block.hash()))
            else {
                break;
            };
            let uncanon_before = self.uncanonicalized.len();
            self.uncanonicalized.extend(
                sub_blocks
                    .iter()
                    .map(|block| (block.header.number, block.hash(), block.header.gas_used)),
            );
            self.next_block = last_number.saturating_add(1);
            // Bodies checked against their headers when they were read are not checked again.
            let outcome = if self.bodies_checked {
                self.blockchain
                    .add_blocks_in_batch_verified(sub_blocks, &[], CancellationToken::new())
                    .await
            } else {
                self.blockchain
                    .add_blocks_in_batch(sub_blocks, &[], CancellationToken::new())
                    .await
            };
            match outcome {
                Ok(()) => {
                    self.canonicalize_through((last_number, last_hash)).await?;
                    pending.drain(..take);
                    single_block_ckpt_retried = false;
                    if let Some(prev) = budget_cap {
                        let grown = prev.saturating_mul(2);
                        budget_cap = if grown >= cap { None } else { Some(grown) };
                    }
                }
                Err((error, failure))
                    if self.store.is_inline_merkle_v2()
                        && matches!(
                            &error,
                            ChainError::StoreError(err) if err.is_unsealed_capacity_exhausted()
                        ) =>
                {
                    // Commit any validated prefix before the capacity boundary, then
                    // checkpoint and retry the remaining suffix with a smaller sub-chunk.
                    let stored = failure.as_ref().and_then(|f| {
                        self.uncanonicalized
                            .iter()
                            .enumerate()
                            .find(|(_, (_, hash, _))| *hash == f.last_valid_hash)
                            .map(|(idx, (number, hash, _))| (idx, *number, *hash))
                    });
                    if let Some((idx, stored_number, stored_hash)) = stored
                        && self.store.get_block_header_by_hash(stored_hash)?.is_some()
                    {
                        let advanced = if idx >= uncanon_before {
                            idx - uncanon_before + 1
                        } else {
                            0
                        };
                        self.canonicalize_through((stored_number, stored_hash))
                            .await?;
                        self.uncanonicalized.clear();
                        self.next_block = self.head.0.saturating_add(1);
                        if advanced > 0 {
                            pending.drain(..advanced.min(take));
                        }
                        self.store
                            .checkpoint_inline_merkle_v2_through(self.head.1)?;
                        budget_cap = Some((take / 2).max(1));
                        single_block_ckpt_retried = false;
                        continue;
                    }
                    self.uncanonicalized.truncate(uncanon_before);
                    self.next_block = self.head.0.saturating_add(1);
                    if take > 1 {
                        budget_cap = Some((take / 2).max(1));
                        single_block_ckpt_retried = false;
                        continue;
                    }
                    if !single_block_ckpt_retried
                        && self.store.inline_merkle_v2_unsealed_depth() > 0
                    {
                        let depth_before = self.store.inline_merkle_v2_unsealed_depth();
                        self.store
                            .checkpoint_inline_merkle_v2_through(self.head.1)?;
                        if self.store.inline_merkle_v2_unsealed_depth() < depth_before {
                            single_block_ckpt_retried = true;
                            continue;
                        }
                    }
                    return self.fail(error, failure).await;
                }
                Err((error, failure)) => return self.fail(error, failure).await,
            }
        }
        Ok(())
    }

    /// Completes any pending canonicalization at the end of an import.
    pub(crate) async fn finish(&mut self) -> Result<(), Era1Error> {
        if let Some(&(last_number, last_hash, _)) = self.uncanonicalized.last() {
            return self.canonicalize_through((last_number, last_hash)).await;
        }
        Ok(())
    }

    /// Makes canonical the blocks run up to `last` (number and hash), which the pipeline
    /// stored, as are all those run before it, the last one the head (also safe and
    /// finalized: history files hold final blocks). A block stored that this import did not
    /// run is an error.
    async fn canonicalize_through(&mut self, last: (BlockNumber, H256)) -> Result<(), Era1Error> {
        let (last_number, last_hash) = last;
        let Some(position) = self
            .uncanonicalized
            .iter()
            .position(|(number, hash, _)| *number == last_number && *hash == last_hash)
        else {
            return Err(Era1Error::Import(format!(
                "the pipeline stored block {last_number} ({last_hash:#x}), which the import did \
                 not run"
            )));
        };
        let mut canonical: Vec<(BlockNumber, H256)> = Vec::with_capacity(position + 1);
        let mut gas_used = 0u64;
        for (number, hash, gas) in self.uncanonicalized.drain(..=position) {
            canonical.push((number, hash));
            gas_used = gas_used.saturating_add(gas);
        }
        let blocks = canonical.len() as u64;
        // The head goes on its own.
        canonical.pop();
        self.store
            .forkchoice_update(
                canonical,
                last_number,
                last_hash,
                Some(last_number),
                Some(last_number),
            )
            .await?;
        self.head = last;
        self.summary.head = last_number;
        self.summary.blocks_imported += blocks;
        self.summary.gas_used += gas_used;
        self.progress
            .record(last_number, blocks, gas_used, self.archive);
        Ok(())
    }

    /// Ends a batch or drain that failed with `error`: the blocks stored before the failure,
    /// up to the one `failure` names as the last valid, become canonical, and the error names
    /// the block that failed. The blocks after them are dropped from the import, which runs
    /// them again from the head the next time.
    async fn fail(
        &mut self,
        error: ChainError,
        failure: Option<BatchBlockProcessingFailure>,
    ) -> Result<(), Era1Error> {
        // The block that failed, found before the blocks stored ahead of it leave the list.
        let number = failure
            .as_ref()
            .and_then(|failure| {
                self.uncanonicalized
                    .iter()
                    .find(|(_, hash, _)| *hash == failure.failed_block_hash)
            })
            .or_else(|| self.uncanonicalized.first())
            .map_or(self.next_block, |(number, _, _)| *number);
        // The last valid block is the head itself when nothing was stored since, and is not
        // in the list then.
        let stored = failure.as_ref().and_then(|failure| {
            self.uncanonicalized
                .iter()
                .find(|(_, hash, _)| *hash == failure.last_valid_hash)
                .map(|(number, hash, _)| (*number, *hash))
        });
        if let Some((stored_number, stored_hash)) = stored
            && self.store.get_block_header_by_hash(stored_hash)?.is_some()
        {
            self.canonicalize_through((stored_number, stored_hash))
                .await?;
        }
        self.uncanonicalized.clear();
        self.next_block = self.head.0.saturating_add(1);
        Err(Era1Error::Execution { number, error })
    }
}

/// Progress logging of an import.
struct Progress {
    started: Instant,
    last_report: Instant,
    blocks: u64,
    gas: u64,
}

impl Progress {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_report: now,
            blocks: 0,
            gas: 0,
        }
    }

    /// Records `blocks` blocks up to block `number`, which used `gas_used` together.
    fn record(
        &mut self,
        number: BlockNumber,
        blocks: u64,
        gas_used: u64,
        archive: Option<&RocksDbArchiveStore>,
    ) {
        self.blocks += blocks;
        self.gas += gas_used;
        let elapsed = self.last_report.elapsed();
        if elapsed < PROGRESS_INTERVAL {
            return;
        }
        let seconds = elapsed.as_secs_f64();
        let archive_mib = archive
            .and_then(|archive| archive.disk_size().ok())
            .map(|bytes| bytes / (1024 * 1024));
        info!(
            block = number,
            blocks_per_second = format!("{:.1}", self.blocks as f64 / seconds),
            mgas_per_second = format!("{:.2}", self.gas as f64 / 1e6 / seconds),
            archive_mib,
            "Era1 import progress"
        );
        self.last_report = Instant::now();
        self.blocks = 0;
        self.gas = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::constants::DEFAULT_OMMERS_HASH;
    use ethrex_common::types::{
        LegacyTransaction, Log, Transaction, TxType, compute_transactions_root,
    };

    fn sha256(data: &[u8]) -> [u8; 32] {
        use libssz_merkle::Sha256Hasher;
        Sha2Hasher.hash(data)
    }

    /// The accumulator computed the long way: a full binary tree of 8192 leaves, empty ones
    /// zero, then the length mixed in.
    fn naive_accumulator(records: &[(H256, U256)]) -> H256 {
        let mut level: Vec<[u8; 32]> = (0..BLOCKS_PER_FILE as usize)
            .map(|i| match records.get(i) {
                Some((hash, td)) => {
                    sha256(&[hash.0.as_slice(), td.to_little_endian().as_slice()].concat())
                }
                None => [0u8; 32],
            })
            .collect();
        while level.len() > 1 {
            level = level.chunks(2).map(|pair| sha256(&pair.concat())).collect();
        }
        let mut length = [0u8; 32];
        length[..8].copy_from_slice(&(records.len() as u64).to_le_bytes());
        H256(sha256(&[level[0], length].concat()))
    }

    #[test]
    fn accumulator_matches_the_full_tree() {
        for count in [0usize, 1, 2, 3, 5, 100, 8192] {
            let records: Vec<(H256, U256)> = (0..count)
                .map(|i| (H256::from_low_u64_be(i as u64 + 1), U256::from(17 * i + 3)))
                .collect();
            assert_eq!(
                accumulator_root(&records).expect("root"),
                naive_accumulator(&records),
                "{count} records"
            );
        }
        let too_many = vec![(H256::zero(), U256::zero()); BLOCKS_PER_FILE as usize + 1];
        assert!(accumulator_root(&too_many).is_err());
    }

    #[test]
    fn accumulator_list_parses_roots_and_rejects_garbage() {
        let a = format!("0x{}", "ab".repeat(32));
        let b = "cd".repeat(32);
        let text = format!("# epochs\n{a}\n\n  {b}  \n");
        assert_eq!(
            parse_accumulator_list(&text).expect("parse"),
            vec![H256([0xab; 32]), H256([0xcd; 32])]
        );
        assert!(parse_accumulator_list("0x1234").is_err());
        assert!(parse_accumulator_list(&"zz".repeat(32)).is_err());
        assert!(parse_accumulator_list(&format!("+{}", "1".repeat(63))).is_err());
    }

    #[test]
    fn file_names_parse_and_format() {
        let name = Era1FileName::parse("mainnet-00000-5ec1ffb8.era1").expect("parse");
        assert_eq!(
            name,
            Era1FileName {
                network: "mainnet".to_string(),
                epoch: 0,
                short_root: [0x5e, 0xc1, 0xff, 0xb8],
            }
        );
        assert_eq!(
            Era1FileName::parse("my-net-01896-0123abcd.era1").map(|n| (n.network, n.epoch)),
            Some(("my-net".to_string(), 1896))
        );
        for bad in [
            "mainnet-00000-5ec1ffb8.era",
            "mainnet-0000-5ec1ffb8.era1",
            "mainnet-00000-5ec1ffb.era1",
            "mainnet-00000-5ec1ffbz.era1",
            "-00000-5ec1ffb8.era1",
            "00000-5ec1ffb8.era1",
            "mainnet-0000a-5ec1ffb8.era1",
            "mainnet-00000-+ec1ffb8.era1",
        ] {
            assert_eq!(Era1FileName::parse(bad), None, "{bad}");
        }
        let mut root = [0u8; 32];
        root[..4].copy_from_slice(&[0x5e, 0xc1, 0xff, 0xb8]);
        assert_eq!(
            Era1FileName::format("mainnet", 7, H256(root)),
            "mainnet-00007-5ec1ffb8.era1"
        );
    }

    #[test]
    fn discovery_sorts_by_epoch_and_rejects_mixed_or_duplicate_files() {
        let dir = tempfile::tempdir().expect("dir");
        let touch = |name: &str| std::fs::write(dir.path().join(name), b"").expect("write");
        touch("net-00002-00000000.era1");
        touch("net-00010-00000000.era1");
        touch("net-00001-00000000.era1");
        touch("checksums.txt");
        touch(".hidden.era1");
        let epochs: Vec<u64> = discover_era1_files(dir.path(), None)
            .expect("discover")
            .into_iter()
            .map(|(_, name)| name.epoch)
            .collect();
        assert_eq!(epochs, vec![1, 2, 10]);
        assert!(discover_era1_files(dir.path(), Some("mainnet")).is_err());
        assert!(discover_era1_files(dir.path(), Some("net")).is_ok());

        touch("net-00002-11111111.era1");
        assert!(
            discover_era1_files(dir.path(), None).is_err(),
            "epoch twice"
        );
        std::fs::remove_file(dir.path().join("net-00002-11111111.era1")).expect("rm");
        touch("other-00003-00000000.era1");
        assert!(
            discover_era1_files(dir.path(), None).is_err(),
            "two networks"
        );
        std::fs::remove_file(dir.path().join("other-00003-00000000.era1")).expect("rm");
        touch("not-an-era1-name.era1");
        assert!(discover_era1_files(dir.path(), None).is_err(), "bad name");
    }

    /// A short chain of blocks with one legacy transaction each, valid as far as the file
    /// checks go (they do not execute anything), with consistent roots and receipts.
    fn chain(start: BlockNumber, count: u64) -> Vec<(Block, Vec<Receipt>, U256)> {
        let mut parent_hash = H256::repeat_byte(0x11);
        let mut total_difficulty = U256::from(1000);
        (start..start + count)
            .map(|number| {
                let tx = Transaction::LegacyTransaction(LegacyTransaction {
                    nonce: number,
                    gas: 21_000,
                    ..Default::default()
                });
                let mut receipt = Receipt::new(
                    TxType::Legacy,
                    true,
                    21_000,
                    vec![Log {
                        address: Default::default(),
                        topics: vec![H256::from_low_u64_be(number)],
                        data: Default::default(),
                    }],
                );
                // Before Byzantium the first field is a state root.
                receipt.post_state_root = (number % 2 == 0).then(|| H256::from_low_u64_be(number));
                let (receipts_root, logs_bloom) = compute_receipts_root_and_logs_bloom(
                    std::slice::from_ref(&receipt),
                    &NativeCrypto,
                );
                let difficulty = U256::from(10 + number);
                if number == 0 {
                    total_difficulty = difficulty;
                } else {
                    total_difficulty += difficulty;
                }
                let body = BlockBody {
                    transactions: vec![tx],
                    ommers: Vec::new(),
                    withdrawals: None,
                };
                let header = BlockHeader {
                    parent_hash,
                    number,
                    difficulty,
                    ommers_hash: *DEFAULT_OMMERS_HASH,
                    gas_limit: 1_000_000,
                    gas_used: 21_000,
                    transactions_root: compute_transactions_root(&body.transactions, &NativeCrypto),
                    receipts_root,
                    logs_bloom,
                    ..Default::default()
                };
                let block = Block::new(header, body);
                parent_hash = block.hash();
                (block, vec![receipt], total_difficulty)
            })
            .collect()
    }

    fn write_file(blocks: &[(Block, Vec<Receipt>, U256)]) -> (Vec<u8>, H256) {
        let mut writer = Era1Writer::new(Vec::new()).expect("writer");
        for (block, receipts, total_difficulty) in blocks {
            writer
                .add_block(block, receipts, *total_difficulty)
                .expect("add block");
        }
        writer.finish().expect("finish")
    }

    fn open_bytes(bytes: &[u8]) -> Result<(Era1Reader, tempfile::TempDir), Era1Error> {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("test.era1");
        std::fs::write(&path, bytes).expect("write");
        Era1Reader::open(&path).map(|reader| (reader, dir))
    }

    #[test]
    fn written_file_reads_back_block_by_block() {
        let blocks = chain(0, 5);
        let (bytes, accumulator) = write_file(&blocks);
        let (mut reader, _dir) = open_bytes(&bytes).expect("open");
        assert_eq!(reader.starting_number(), 0);
        assert_eq!(reader.last_number(), 4);
        assert_eq!(reader.accumulator(), accumulator);
        let scan = reader.scan().expect("scan");
        let records: Vec<(H256, U256)> = blocks
            .iter()
            .map(|(block, _, td)| (block.hash(), *td))
            .collect();
        assert_eq!(accumulator, naive_accumulator(&records));
        // Out of order on purpose: every block is found through the scan's offsets.
        for index in [3usize, 0, 4, 1, 2] {
            let (block, receipts) = reader.read_block(&scan, index).expect("read");
            assert_eq!(block, blocks[index].0);
            assert_eq!(receipts, blocks[index].1);
            assert_eq!(scan.total_difficulties[index], blocks[index].2);
        }
        assert!(reader.read_block(&scan, 5).is_err());
    }

    #[test]
    fn a_later_epoch_starts_at_any_total_difficulty() {
        let blocks = chain(BLOCKS_PER_FILE, 3);
        let (bytes, _) = write_file(&blocks);
        let (mut reader, _dir) = open_bytes(&bytes).expect("open");
        assert_eq!(reader.starting_number(), BLOCKS_PER_FILE);
        reader.scan().expect("scan");
    }

    /// Byte offset of block `index`'s record of type `kind` in a file `write_file` wrote.
    fn record_offset(bytes: &[u8], index: usize, kind: u16) -> usize {
        let mut position = RECORD_HEADER_SIZE as usize;
        let mut seen = 0;
        loop {
            let header = RecordHeader::read(&mut &bytes[position..]).expect("header");
            if header.kind == kind {
                if seen == index {
                    return position;
                }
                seen += 1;
            }
            position += header.size() as usize;
        }
    }

    #[test]
    fn corrupt_files_are_rejected() {
        let blocks = chain(0, 4);
        let (bytes, _) = write_file(&blocks);

        // Reserved bytes of a record header.
        let mut bad = bytes.clone();
        bad[6] = 1;
        assert!(open_bytes(&bad).is_err());

        // A different accumulator than the blocks hash to.
        let mut bad = bytes.clone();
        let accumulator = record_offset(&bytes, 0, ACCUMULATOR) + RECORD_HEADER_SIZE as usize;
        bad[accumulator] ^= 1;
        let (mut reader, _dir) = open_bytes(&bad).expect("open");
        assert!(reader.scan().is_err());

        // A total difficulty that does not add up.
        let mut bad = bytes.clone();
        let td = record_offset(&bytes, 2, TOTAL_DIFFICULTY) + RECORD_HEADER_SIZE as usize;
        bad[td] ^= 1;
        let (mut reader, _dir) = open_bytes(&bad).expect("open");
        assert!(matches!(
            reader.scan(),
            Err(Era1Error::File { error, .. })
                if matches!(*error, Era1Error::InvalidBlock { number: 2, .. })
        ));

        // A block index pointing elsewhere.
        let mut bad = bytes.clone();
        let index_entry = bytes.len() - 8 - 8 * 4;
        bad[index_entry] ^= 8;
        assert!(
            open_bytes(&bad)
                .and_then(|(mut reader, dir)| { reader.scan().map(|_| dir) })
                .is_err()
        );

        // A count that does not fit the file.
        let mut bad = bytes.clone();
        let count = bytes.len() - 8;
        bad[count] = 0;
        assert!(open_bytes(&bad).is_err());

        // A truncated file.
        assert!(open_bytes(&bytes[..bytes.len() / 2]).is_err());
        assert!(open_bytes(&[]).is_err());

        // A body record whose snappy frame is damaged.
        let mut bad = bytes.clone();
        let body = record_offset(&bytes, 1, COMPRESSED_BODY) + RECORD_HEADER_SIZE as usize;
        bad[body + 12] ^= 0xff;
        let (mut reader, _dir) = open_bytes(&bad).expect("open");
        let scan = reader.scan().expect("bodies are not read by the scan");
        assert!(reader.read_block(&scan, 1).is_err());
        assert!(reader.read_block(&scan, 0).is_ok());
    }

    /// A record whose length reaches past the block records is refused from its header,
    /// before its data is allocated or skipped: a small file cannot claim tens of MiB.
    #[test]
    fn a_record_longer_than_the_file_is_refused_before_it_is_read() {
        let blocks = chain(0, 3);
        let (bytes, _) = write_file(&blocks);
        let claim = 60u32 * 1024 * 1024;
        assert!(claim <= MAX_RECORD_LENGTH && u64::from(claim) > bytes.len() as u64);
        for kind in [COMPRESSED_HEADER, COMPRESSED_BODY, TOTAL_DIFFICULTY] {
            let mut bad = bytes.clone();
            let length = record_offset(&bytes, 1, kind) + 2;
            bad[length..length + 4].copy_from_slice(&claim.to_le_bytes());
            let (mut reader, _dir) = open_bytes(&bad).expect("open");
            let error = reader.scan().expect_err("oversized record").to_string();
            assert!(
                error.contains("runs past the block records"),
                "type {kind:#06x}: {error}"
            );
        }
    }

    #[test]
    fn a_receipt_that_does_not_match_its_header_is_rejected() {
        let mut blocks = chain(0, 2);
        blocks[1].1[0].cumulative_gas_used += 1;
        let (bytes, _) = write_file(&blocks);
        let (mut reader, _dir) = open_bytes(&bytes).expect("open");
        let scan = reader.scan().expect("scan");
        reader.read_block(&scan, 0).expect("block 0 is intact");
        assert!(matches!(
            reader.read_block(&scan, 1),
            Err(Era1Error::File { error, .. })
                if matches!(*error, Era1Error::InvalidBlock { number: 1, .. })
        ));
    }

    #[test]
    fn writer_refuses_gaps_and_empty_files() {
        let blocks = chain(0, 3);
        let mut writer = Era1Writer::new(Vec::new()).expect("writer");
        writer
            .add_block(&blocks[0].0, &blocks[0].1, blocks[0].2)
            .expect("block 0");
        assert!(
            writer
                .add_block(&blocks[2].0, &blocks[2].1, blocks[2].2)
                .is_err()
        );
        assert!(
            Era1Writer::new(Vec::new())
                .expect("writer")
                .finish()
                .is_err()
        );
    }

    /// `ETHREX_IMPORT_BATCH_SIZE` SHALL set how many blocks an import hands the pipeline at a
    /// time, kept between 64 and 4096; absent or not a number, it SHALL leave 2048.
    #[test]
    fn import_batch_size_defaults_to_a_full_sync_batch_and_is_clamped() {
        assert_eq!(import_batch_size_from(None), 2048);
        assert_eq!(import_batch_size_from(Some("lots")), 2048);
        assert_eq!(import_batch_size_from(Some("-1")), 2048);
        assert_eq!(import_batch_size_from(Some(" 512 ")), 512);
        assert_eq!(import_batch_size_from(Some("1")), 64);
        assert_eq!(import_batch_size_from(Some("0")), 64);
        assert_eq!(import_batch_size_from(Some("100000")), 4096);
        assert_eq!(import_batch_size_from(Some("4096")), 4096);
    }

    #[test]
    fn plan_v2_subchunk_respects_ring_window_boundaries() {
        const WINDOW: usize = 255;
        const FCU_LAG: usize = 16;

        // Direct boundary checks around 255-slot ring window.
        assert_eq!(plan_v2_subchunk(WINDOW, FCU_LAG, 0), (false, 239));
        assert_eq!(plan_v2_subchunk(WINDOW, FCU_LAG, 16), (false, 239));
        assert_eq!(plan_v2_subchunk(WINDOW, FCU_LAG, 254), (false, 1));
        assert_eq!(plan_v2_subchunk(WINDOW, FCU_LAG, 255), (true, 239));
        assert_eq!(plan_v2_subchunk(WINDOW, FCU_LAG, 256), (true, 239));
        // Degenerate window <= lag still makes progress without zero-length sub-chunks.
        assert_eq!(plan_v2_subchunk(16, 16, 0), (false, 1));
        assert_eq!(plan_v2_subchunk(16, 16, 16), (true, 1));

        // Simulate executing batches of size 254, 255, 256, 257, 2048, 4096 with FCU draining
        // to `FCU_LAG` after every sub-chunk: unsealed depth must NEVER exceed `WINDOW`.
        for total in [254usize, 255, 256, 257, 2048, 4096] {
            let mut remaining = total;
            let mut unsealed = 0usize;
            let mut subchunks = 0usize;
            while remaining > 0 {
                let (needs_cp, cap) = plan_v2_subchunk(WINDOW, FCU_LAG, unsealed);
                if needs_cp {
                    unsealed = 0;
                }
                let take = remaining.min(cap);
                assert!(take >= 1, "zero-sized subchunk on total={total}");
                unsealed += take;
                assert!(
                    unsealed <= WINDOW,
                    "ring overflow: total={total} unsealed={unsealed} > {WINDOW}"
                );
                // FCU checkpoints through `head - FCU_LAG`.
                unsealed = unsealed.min(FCU_LAG);
                remaining -= take;
                subchunks += 1;
            }
            assert!(subchunks >= 2, "total={total} must split into sub-chunks");
        }
    }
}
