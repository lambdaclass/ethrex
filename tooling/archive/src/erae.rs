//! EraE history files: reading and checking pre-Merge and post-Merge Ethereum execution blocks
//! stored in the e2store `.erae` format.
//!
//! Each `.erae` file holds up to 8,192 consecutive blocks in e2store records, grouped by
//! component type and closed by a `0x3267` multi-component index:
//!
//! ```text
//! erae := Version(0x3265)
//!       | CompressedHeader(0x0003)*
//!       | CompressedBody(0x0004)*
//!       | CompressedSlimReceipts(0x000a)*
//!       | [TotalDifficulty(0x0006)* | Accumulator(0x0007)]
//!       | ComponentIndex(0x3267)
//! ```
//!
//! The trailing `ComponentIndex` encodes:
//! `start_block: i64 | offsets[count * components_per_block]: i64 | components_per_block: i64 | count: i64`
//! where each offset is relative to the start of the `ComponentIndex` record, giving O(1)
//! random-access seeks to any block's header (component 0) and body (component 1).
//!
//! Because post-Merge `.erae` files carry no proof-of-work accumulator, callers must tie the
//! imported range to a trusted canonical chain via `--expected-end-hash` (checked by
//! [`crate::era_parallel::import_era_from_source`]) and full EVM execution.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use ethrex_common::{
    H256,
    types::{Block, BlockBody, BlockHeader, BlockNumber, validate_block_body},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_storage::error::StoreError;

use crate::{
    block_source::BlockSource,
    era1::{BLOCKS_PER_FILE, COMPRESSED_BODY, COMPRESSED_HEADER, VERSION},
};

/// Record type of the multi-component block index closing an `.erae` file.
pub const COMPONENT_INDEX: u16 = 0x3267;
/// Size of an e2store record header (`kind: u16, length: u32, reserved: u16`).
const RECORD_HEADER_SIZE: u64 = 8;
/// Maximum accepted compressed record length (64 MiB).
const MAX_RECORD_LENGTH: u32 = 64 * 1024 * 1024;
/// Maximum accepted decompressed payload length (256 MiB).
const MAX_DECOMPRESSED_LENGTH: u64 = 256 * 1024 * 1024;
/// Maximum components per block accepted in a `ComponentIndex`.
const MAX_COMPONENTS_PER_BLOCK: u64 = 16;

/// Parsed filename of an `.erae` file: `<network>-<epoch>-<short-id>.erae`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraEFileName {
    pub network: String,
    pub epoch: u64,
    pub short_id: String,
}

impl EraEFileName {
    pub fn parse(name: &str) -> Option<Self> {
        let stem = name.strip_suffix(".erae")?;
        let mut parts = stem.rsplitn(3, '-');
        let short_id = parts.next()?;
        let epoch_str = parts.next()?;
        let network = parts.next()?;
        if network.is_empty()
            || epoch_str.is_empty()
            || !epoch_str.bytes().all(|b| b.is_ascii_digit())
            || short_id.len() != 8
            || !short_id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let epoch = epoch_str.parse::<u64>().ok()?;
        Some(Self {
            network: network.to_string(),
            epoch,
            short_id: short_id.to_ascii_lowercase(),
        })
    }

    pub fn first_block(&self) -> Option<BlockNumber> {
        self.epoch.checked_mul(BLOCKS_PER_FILE)
    }
}

/// Discovers `.erae` files in `dir`, optionally filtered to `network`, sorted by epoch.
pub fn discover_erae_files(
    dir: &Path,
    network: Option<&str>,
) -> Result<Vec<(PathBuf, EraEFileName)>, StoreError> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| StoreError::Custom(format!("failed to read {}: {e}", dir.display())))?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|e| StoreError::Custom(format!("failed to list {}: {e}", dir.display())))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(parsed) = EraEFileName::parse(name) else {
            continue;
        };
        if let Some(expected_net) = network
            && parsed.network != expected_net
        {
            continue;
        }
        files.push((path, parsed));
    }
    files.sort_by_key(|(_, name)| name.epoch);
    for pair in files.windows(2) {
        if pair[0].1.epoch == pair[1].1.epoch {
            return Err(StoreError::Custom(format!(
                "duplicate .erae files for epoch {} in {}",
                pair[0].1.epoch,
                dir.display()
            )));
        }
    }
    Ok(files)
}

#[derive(Debug, Clone, Copy)]
struct RecordHeader {
    kind: u16,
    length: u32,
}

impl RecordHeader {
    fn read(reader: &mut impl Read) -> Result<Self, StoreError> {
        let mut buf = [0u8; RECORD_HEADER_SIZE as usize];
        reader
            .read_exact(&mut buf)
            .map_err(|e| StoreError::Custom(format!("erae record header read error: {e}")))?;
        let [k0, k1, l0, l1, l2, l3, r0, r1] = buf;
        if [r0, r1] != [0, 0] {
            return Err(StoreError::Custom(
                "erae record header has non-zero reserved bytes".to_string(),
            ));
        }
        let kind = u16::from_le_bytes([k0, k1]);
        let length = u32::from_le_bytes([l0, l1, l2, l3]);
        if length > MAX_RECORD_LENGTH {
            return Err(StoreError::Custom(format!(
                "erae record type {kind:#06x} length {length} exceeds maximum {MAX_RECORD_LENGTH}"
            )));
        }
        Ok(Self { kind, length })
    }
}

fn decompress_snappy(data: &[u8], what: &str) -> Result<Vec<u8>, StoreError> {
    let mut out = Vec::new();
    snap::read::FrameDecoder::new(data)
        .take(MAX_DECOMPRESSED_LENGTH + 1)
        .read_to_end(&mut out)
        .map_err(|e| StoreError::Custom(format!("erae {what} snappy decompression error: {e}")))?;
    if out.len() as u64 > MAX_DECOMPRESSED_LENGTH {
        return Err(StoreError::Custom(format!(
            "erae {what} decompressed size exceeds {MAX_DECOMPRESSED_LENGTH} bytes"
        )));
    }
    Ok(out)
}

/// An opened, index-validated `.erae` file with O(1) block lookup.
struct OpenEraEFile {
    path: PathBuf,
    file: File,
    first: BlockNumber,
    count: usize,
    components_per_block: usize,
    index_offset: u64,
    offsets: Vec<i64>,
    last_hash: Option<H256>,
}

impl OpenEraEFile {
    fn open(path: &Path, expected_first: BlockNumber) -> Result<Self, StoreError> {
        let mut file = File::open(path)
            .map_err(|e| StoreError::Custom(format!("open {}: {e}", path.display())))?;
        let file_len = file
            .metadata()
            .map_err(|e| StoreError::Custom(format!("stat {}: {e}", path.display())))?
            .len();
        if file_len < RECORD_HEADER_SIZE + RECORD_HEADER_SIZE + 24 {
            return Err(StoreError::Custom(format!(
                "{} is too small ({file_len} bytes) to be a valid .erae file",
                path.display()
            )));
        }

        // Verify Version record at offset 0.
        let version = RecordHeader::read(&mut file)?;
        if version.kind != VERSION || version.length != 0 {
            return Err(StoreError::Custom(format!(
                "{} does not start with an empty e2store version record (0x3265)",
                path.display()
            )));
        }

        // Read trailing (components_per_block, count) from the last 16 bytes.
        file.seek(SeekFrom::End(-16))
            .map_err(|e| StoreError::Custom(format!("seek {}: {e}", path.display())))?;
        let mut trailer = [0u8; 16];
        file.read_exact(&mut trailer)
            .map_err(|e| StoreError::Custom(format!("read trailer {}: {e}", path.display())))?;
        let components_i64 = i64::from_le_bytes(trailer[0..8].try_into().expect("8 bytes"));
        let count_i64 = i64::from_le_bytes(trailer[8..16].try_into().expect("8 bytes"));
        if components_i64 < 2 || components_i64 as u64 > MAX_COMPONENTS_PER_BLOCK {
            return Err(StoreError::Custom(format!(
                "{} has invalid components_per_block {components_i64}",
                path.display()
            )));
        }
        if count_i64 <= 0 || count_i64 as u64 > BLOCKS_PER_FILE {
            return Err(StoreError::Custom(format!(
                "{} has invalid block count {count_i64}",
                path.display()
            )));
        }
        let components = components_i64 as u64;
        let count_u64 = count_i64 as u64;
        let offsets_count = count_u64.checked_mul(components).ok_or_else(|| {
            StoreError::Custom(format!("{} component index count overflow", path.display()))
        })?;
        let index_payload_len = offsets_count
            .checked_mul(8)
            .and_then(|n| n.checked_add(24))
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "{} component index length overflow",
                    path.display()
                ))
            })?;
        let index_record_len = index_payload_len
            .checked_add(RECORD_HEADER_SIZE)
            .ok_or_else(|| {
                StoreError::Custom(format!("{} component index size overflow", path.display()))
            })?;
        let index_offset = file_len.checked_sub(index_record_len).ok_or_else(|| {
            StoreError::Custom(format!(
                "{} component index exceeds file size",
                path.display()
            ))
        })?;
        if index_offset < RECORD_HEADER_SIZE {
            return Err(StoreError::Custom(format!(
                "{} component index overlaps version header",
                path.display()
            )));
        }

        file.seek(SeekFrom::Start(index_offset))
            .map_err(|e| StoreError::Custom(format!("seek index {}: {e}", path.display())))?;
        let idx_hdr = RecordHeader::read(&mut file)?;
        if idx_hdr.kind != COMPONENT_INDEX || u64::from(idx_hdr.length) != index_payload_len {
            return Err(StoreError::Custom(format!(
                "{} trailing record is not a valid 0x3267 ComponentIndex (kind={:#06x}, len={}, expected={index_payload_len})",
                path.display(),
                idx_hdr.kind,
                idx_hdr.length
            )));
        }
        let mut payload = vec![0u8; index_payload_len as usize];
        file.read_exact(&mut payload)
            .map_err(|e| StoreError::Custom(format!("read index {}: {e}", path.display())))?;
        let start_i64 = i64::from_le_bytes(payload[0..8].try_into().expect("8 bytes"));
        if start_i64 < 0 || start_i64 as u64 != expected_first {
            return Err(StoreError::Custom(format!(
                "{} index start_block {start_i64} != expected {expected_first}",
                path.display()
            )));
        }
        let mut offsets = Vec::with_capacity(offsets_count as usize);
        for i in 0..(offsets_count as usize) {
            let start = 8 + i * 8;
            let rel = i64::from_le_bytes(payload[start..start + 8].try_into().expect("8 bytes"));
            offsets.push(rel);
        }

        Ok(Self {
            path: path.to_path_buf(),
            file,
            first: expected_first,
            count: count_u64 as usize,
            components_per_block: components as usize,
            index_offset,
            offsets,
            last_hash: None,
        })
    }

    fn last(&self) -> BlockNumber {
        self.first + (self.count as u64).saturating_sub(1)
    }

    fn component_offset(&self, pos: usize, component: usize) -> Result<u64, StoreError> {
        let idx = pos
            .checked_mul(self.components_per_block)
            .and_then(|i| i.checked_add(component))
            .ok_or_else(|| StoreError::Custom("erae component index overflow".to_string()))?;
        let rel = *self.offsets.get(idx).ok_or_else(|| {
            StoreError::Custom(format!(
                "{} lacks component {component} at position {pos}",
                self.path.display()
            ))
        })?;
        let abs = (self.index_offset as i128) + (rel as i128);
        if abs < RECORD_HEADER_SIZE as i128 || abs >= self.index_offset as i128 {
            return Err(StoreError::Custom(format!(
                "{} component {component} at pos {pos} points outside record bounds ({abs})",
                self.path.display()
            )));
        }
        Ok(abs as u64)
    }

    fn read_compressed_record(
        &mut self,
        offset: u64,
        expected_kind: u16,
        what: &str,
    ) -> Result<Vec<u8>, StoreError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| StoreError::Custom(format!("seek {}: {e}", self.path.display())))?;
        let hdr = RecordHeader::read(&mut self.file)?;
        if hdr.kind != expected_kind {
            return Err(StoreError::Custom(format!(
                "{}: expected {what} ({expected_kind:#06x}) at offset {offset}, found {:#06x}",
                self.path.display(),
                hdr.kind
            )));
        }
        let end = offset
            .checked_add(RECORD_HEADER_SIZE)
            .and_then(|o| o.checked_add(u64::from(hdr.length)))
            .ok_or_else(|| StoreError::Custom("erae record end overflow".to_string()))?;
        if end > self.index_offset {
            return Err(StoreError::Custom(format!(
                "{}: {what} record at offset {offset} overlaps index",
                self.path.display()
            )));
        }
        let mut compressed = vec![0u8; hdr.length as usize];
        self.file
            .read_exact(&mut compressed)
            .map_err(|e| StoreError::Custom(format!("read {}: {e}", self.path.display())))?;
        decompress_snappy(&compressed, what)
    }

    fn read_header(&mut self, number: BlockNumber) -> Result<BlockHeader, StoreError> {
        let pos = usize::try_from(number.checked_sub(self.first).ok_or_else(|| {
            StoreError::Custom(format!("block {number} below file start {}", self.first))
        })?)
        .map_err(|_| StoreError::Custom("erae block position overflow".to_string()))?;
        let off = self.component_offset(pos, 0)?;
        let rlp = self.read_compressed_record(off, COMPRESSED_HEADER, "header")?;
        let header = BlockHeader::decode(&rlp).map_err(|e| {
            StoreError::Custom(format!(
                "{}: failed to decode header {number}: {e}",
                self.path.display()
            ))
        })?;
        if header.number != number {
            return Err(StoreError::Custom(format!(
                "{}: header at pos {pos} claims block {}, expected {number}",
                self.path.display(),
                header.number
            )));
        }
        Ok(header)
    }

    fn read_block(&mut self, number: BlockNumber) -> Result<Block, StoreError> {
        let header = self.read_header(number)?;
        let pos = (number - self.first) as usize;
        let off = self.component_offset(pos, 1)?;
        let rlp = self.read_compressed_record(off, COMPRESSED_BODY, "body")?;
        let body = BlockBody::decode(&rlp).map_err(|e| {
            StoreError::Custom(format!(
                "{}: failed to decode body {number}: {e}",
                self.path.display()
            ))
        })?;
        validate_block_body(&header, &body, &NativeCrypto).map_err(|e| {
            StoreError::Custom(format!(
                "{}: block {number} body failed header commitment check: {e}",
                self.path.display()
            ))
        })?;
        Ok(Block::new(header, body))
    }
}

/// [`BlockSource`] backed by a directory of `.erae` files (both pre-Merge and post-Merge).
pub struct EraEBlockSource {
    dir: PathBuf,
    files: Vec<(PathBuf, EraEFileName)>,
    open: Option<OpenEraEFile>,
}

impl EraEBlockSource {
    /// Opens all `.erae` files in `dir`, optionally filtering by `network` name.
    pub fn new(dir: &Path, network: Option<&str>) -> Result<Self, StoreError> {
        let files = discover_erae_files(dir, network)?;
        if files.is_empty() {
            return Err(StoreError::Custom(format!(
                "no .erae files in {}",
                dir.display()
            )));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            files,
            open: None,
        })
    }

    /// Returns the last block number held by the newest `.erae` file in the directory.
    pub fn last_block(&mut self) -> Result<BlockNumber, StoreError> {
        let Some((_, name)) = self.files.last() else {
            return Err(StoreError::Custom(format!(
                "no .erae files in {}",
                self.dir.display()
            )));
        };
        let first = name
            .first_block()
            .ok_or_else(|| StoreError::Custom("erae epoch overflow".to_string()))?;
        Ok(self.file_holding(first)?.last())
    }

    fn file_holding(&mut self, number: BlockNumber) -> Result<&mut OpenEraEFile, StoreError> {
        let holds = |f: &OpenEraEFile| f.first <= number && number <= f.last();
        if !self.open.as_ref().is_some_and(holds) {
            let (path, name) = self
                .files
                .iter()
                .find(|(_, name)| {
                    name.first_block().is_some_and(|first| {
                        first <= number && number < first.saturating_add(BLOCKS_PER_FILE)
                    })
                })
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "no .erae file in {} holds block {number}",
                        self.dir.display()
                    ))
                })?;
            let first = name
                .first_block()
                .ok_or_else(|| StoreError::Custom("erae epoch overflow".to_string()))?;
            let mut opened = OpenEraEFile::open(path, first)?;
            if opened.last() < number {
                return Err(StoreError::Custom(format!(
                    "{} ends at block {}, before block {number}",
                    path.display(),
                    opened.last()
                )));
            }
            // If consecutive with the previously open file, check boundary parent-hash continuity.
            if let Some(prev) = self.open.as_mut()
                && prev.last().checked_add(1) == Some(first)
            {
                let prev_last_hash = match prev.last_hash {
                    Some(h) => h,
                    None => {
                        let h = prev.read_header(prev.last())?.hash();
                        prev.last_hash = Some(h);
                        h
                    }
                };
                let next_first_hdr = opened.read_header(first)?;
                if next_first_hdr.parent_hash != prev_last_hash {
                    return Err(StoreError::Custom(format!(
                        "{}: first block {first} parent {:#x} does not continue previous file end {prev_last_hash:#x}",
                        path.display(),
                        next_first_hdr.parent_hash
                    )));
                }
            }
            self.open = Some(opened);
        }
        self.open
            .as_mut()
            .ok_or_else(|| StoreError::Custom("no .erae file is open".to_string()))
    }
}

impl BlockSource for EraEBlockSource {
    fn read_ancestors(
        &mut self,
        first_header: BlockNumber,
        last_header: BlockNumber,
        first_body: BlockNumber,
    ) -> Result<(Vec<BlockHeader>, Vec<(H256, BlockBody)>), StoreError> {
        let mut headers = Vec::new();
        let mut bodies = Vec::new();
        for number in first_header..=last_header {
            let file = self.file_holding(number)?;
            if number >= first_body {
                let block = file.read_block(number)?;
                let hash = block.hash();
                headers.push(block.header);
                bodies.push((hash, block.body));
            } else {
                headers.push(file.read_header(number)?);
            }
        }
        Ok((headers, bodies))
    }

    fn read_batch(
        &mut self,
        next_block: BlockNumber,
        last_block: BlockNumber,
        max_blocks: usize,
    ) -> Result<Vec<Block>, StoreError> {
        let mut blocks = Vec::new();
        let mut number = next_block;
        while number <= last_block && blocks.len() < max_blocks {
            let file = self.file_holding(number)?;
            let block = file.read_block(number)?;
            if number == file.last() {
                file.last_hash = Some(block.hash());
            }
            blocks.push(block);
            let Some(next) = number.checked_add(1) else {
                break;
            };
            number = next;
        }
        Ok(blocks)
    }

    fn bodies_checked(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use ethrex_rlp::encode::RLPEncode;

    use super::*;
    use crate::era1::write_record;

    fn compress(data: &[u8]) -> Vec<u8> {
        let mut enc = snap::write::FrameEncoder::new(Vec::new());
        enc.write_all(data).unwrap();
        enc.into_inner().unwrap()
    }

    fn write_test_erae(path: &Path, start: u64, blocks: &[Block]) {
        let mut f = File::create(path).unwrap();
        let mut pos = write_record(&mut f, VERSION, &[]).unwrap();
        let mut hdr_offsets = Vec::with_capacity(blocks.len());
        let mut body_offsets = Vec::with_capacity(blocks.len());
        let mut rcpt_offsets = Vec::with_capacity(blocks.len());
        for b in blocks {
            hdr_offsets.push(pos);
            pos += write_record(
                &mut f,
                COMPRESSED_HEADER,
                &compress(&b.header.encode_to_vec()),
            )
            .unwrap();
        }
        for b in blocks {
            body_offsets.push(pos);
            pos +=
                write_record(&mut f, COMPRESSED_BODY, &compress(&b.body.encode_to_vec())).unwrap();
        }
        for _ in blocks {
            rcpt_offsets.push(pos);
            // Slim receipts placeholder record (0x000a)
            pos += write_record(&mut f, 0x000a, &compress(&[0xc0])).unwrap();
        }
        let idx_offset = pos as i64;
        let mut payload = Vec::new();
        payload.extend_from_slice(&(start as i64).to_le_bytes());
        for i in 0..blocks.len() {
            payload.extend_from_slice(&(hdr_offsets[i] as i64 - idx_offset).to_le_bytes());
            payload.extend_from_slice(&(body_offsets[i] as i64 - idx_offset).to_le_bytes());
            payload.extend_from_slice(&(rcpt_offsets[i] as i64 - idx_offset).to_le_bytes());
        }
        payload.extend_from_slice(&3i64.to_le_bytes());
        payload.extend_from_slice(&(blocks.len() as i64).to_le_bytes());
        write_record(&mut f, COMPONENT_INDEX, &payload).unwrap();
    }

    #[test]
    fn erae_roundtrip_and_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let mut blocks = Vec::new();
        let mut parent_hash = H256::zero();
        for n in 0..5u64 {
            let body = BlockBody::default();
            let mut h = BlockHeader::default();
            h.number = n;
            h.parent_hash = parent_hash;
            h.transactions_root =
                ethrex_common::types::compute_transactions_root(&body.transactions, &NativeCrypto);
            h.ommers_hash = ethrex_common::utils::keccak(body.ommers.encode_to_vec());
            let blk = Block::new(h, body);
            parent_hash = blk.hash();
            blocks.push(blk);
        }
        let path = dir.path().join("sepolia-00000-deadbeef.erae");
        write_test_erae(&path, 0, &blocks);

        let mut src = EraEBlockSource::new(dir.path(), Some("sepolia")).unwrap();
        assert_eq!(src.last_block().unwrap(), 4);
        let (hdrs, bodies) = src.read_ancestors(0, 3, 2).unwrap();
        assert_eq!(hdrs.len(), 4);
        assert_eq!(bodies.len(), 2);
        let batch = src.read_batch(1, 4, 2).unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].header.number, 1);
        assert_eq!(batch[1].header.number, 2);
        let rest = src.read_batch(3, 4, 10).unwrap();
        assert_eq!(rest.len(), 2);
        assert_eq!(rest[1].hash(), blocks[4].hash());
    }
}
