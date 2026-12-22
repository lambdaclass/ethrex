//! Where an era's blocks come from (see [`crate::era_parallel::import_era_from_source`]).
//!
//! A [`BlockSource`] hands an era the blocks it runs, in order, and the ancestors a checkpoint
//! start needs. It vouches for nothing but the blocks' order: the era checks every block it is
//! given continues the one before it (number and parent hash, from its start block's hash), and
//! ties its last block to a known chain when given that block's hash. Sources:
//! - [`Era1BlockSource`]: era1 history files, each checked whole (framing, numbering, parent
//!   links, total difficulties, accumulator, trusted roots) before any of its blocks is given,
//!   and each block's body and receipts checked against its header as it is read;
//! - [`RlpBlockFileSource`]: files of RLP-encoded blocks back to back, as `ethrex export`
//!   writes them, read one block at a time;
//! - [`StoreBlockSource`]: the canonical blocks of another node's database;
//! - [`CompositeBlockSource`]: one source up to a block and another after it, such as era1
//!   files up to the last block before the Merge and exported blocks after it.
//!
//! [`Era1BlockSource`] is also the [`HistoricalBlockSource`] full sync executes history from
//! (`--history.era-dir`): it reaches as far as its files hold every block without a gap. Full
//! sync knows its source only by that trait, so a reader of post-Merge history files plugs in
//! there: it must check each body against its header, the withdrawals root included, and, as
//! those files have no accumulator of total difficulties, authenticate the blocks its own way
//! before it hands them out.

use std::{
    fs::File,
    io::{BufReader, ErrorKind, Read},
    path::{Path, PathBuf},
};

use ethrex_blockchain::history::{HistoricalBlockSource, HistoryError, VerifiedHistoricalBatch};
use ethrex_common::{
    H256,
    types::{Block, BlockBody, BlockHeader, BlockNumber},
};
use ethrex_rlp::decode::{RLPDecode, get_item_with_prefix};
use ethrex_storage::{Store, error::StoreError};

use crate::era1::{
    BLOCKS_PER_FILE, Era1Error, Era1FileName, Era1ImportOptions, Era1Reader, Era1Scan,
    check_file_identity, discover_era1_files,
};

/// Consecutive headers, in ascending order, and the bodies of the last of them, by block hash.
pub type Ancestors = (Vec<BlockHeader>, Vec<(H256, BlockBody)>);

/// Blocks for an era, read in order.
pub trait BlockSource: Send {
    /// The headers of blocks `first_header..=last_header`, in ascending order, and the bodies,
    /// by block hash, of blocks `first_body..=last_header`: what an era started from a
    /// checkpoint stores of the blocks before it (up to 256 headers and a few bodies).
    fn read_ancestors(
        &mut self,
        first_header: BlockNumber,
        last_header: BlockNumber,
        first_body: BlockNumber,
    ) -> Result<Ancestors, StoreError>;

    /// Up to `max_blocks` consecutive blocks from `next_block` on, none past `last_block`;
    /// none when `next_block` is past `last_block`. Fewer than asked for only where the
    /// source ends.
    fn read_batch(
        &mut self,
        next_block: BlockNumber,
        last_block: BlockNumber,
        max_blocks: usize,
    ) -> Result<Vec<Block>, StoreError>;

    /// Whether every block's body was checked against its header as it was read, so that
    /// executing it need not check it again.
    fn bodies_checked(&self) -> bool {
        false
    }
}

// ===========================================================================
// Era1 files.
// ===========================================================================

/// The blocks of the era1 files in a directory (see [`crate::era1`]). Each file is checked
/// whole as it is opened: its name against its first block and accumulator, the accumulator
/// against the trusted root of its epoch when the options carry them, every block's header,
/// hash and total difficulty against the accumulator and each other, and, when the file read
/// last ends right before it, its first block against that file's last one (parent hash and
/// total difficulty). Each block's body and receipts are checked against its header as it is
/// read.
pub struct Era1BlockSource {
    dir: PathBuf,
    options: Era1ImportOptions,
    files: Vec<(PathBuf, Era1FileName)>,
    open: Option<OpenEra1File>,
}

/// An era1 file open and checked whole.
struct OpenEra1File {
    first: BlockNumber,
    reader: Era1Reader,
    scan: Era1Scan,
}

impl OpenEra1File {
    fn last(&self) -> BlockNumber {
        self.reader.last_number()
    }

    /// The position of block `number` in the file.
    fn position(&self, number: BlockNumber) -> usize {
        usize::try_from(number - self.first).unwrap_or(usize::MAX)
    }
}

impl Era1BlockSource {
    /// The era1 files in `dir`, of the network `options` names, if any. Only
    /// `options.network` and `options.expected_accumulators` apply: the era chooses which
    /// blocks it reads.
    pub fn new(dir: &Path, options: Era1ImportOptions) -> Result<Self, StoreError> {
        let files = discover_era1_files(dir, options.network.as_deref()).map_err(era1_error)?;
        if files.is_empty() {
            return Err(StoreError::Custom(format!(
                "no .era1 files in {}",
                dir.display()
            )));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            options,
            files,
            open: None,
        })
    }

    /// The last block the files hold: the last block of the newest file, checked as any file
    /// read is.
    pub fn last_block(&mut self) -> Result<BlockNumber, StoreError> {
        let Some((_, name)) = self.files.last() else {
            return Err(StoreError::Custom(format!(
                "no .era1 files in {}",
                self.dir.display()
            )));
        };
        let first = name
            .first_block()
            .ok_or_else(|| epoch_overflow(&self.dir))?;
        Ok(self.file_holding(first)?.last())
    }

    /// The open file holding block `number`, opened and checked if it is not the one open.
    fn file_holding(&mut self, number: BlockNumber) -> Result<&mut OpenEra1File, StoreError> {
        let holds = |file: &OpenEra1File| file.first <= number && number <= file.last();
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
                        "no era1 file in {} holds block {number}",
                        self.dir.display()
                    ))
                })?;
            let first = name.first_block().ok_or_else(|| epoch_overflow(path))?;
            let mut reader = Era1Reader::open(path).map_err(era1_error)?;
            check_file_identity(&reader, name, &self.options)
                .map_err(|error| era1_error(error.in_file(path)))?;
            if reader.last_number() < number {
                return Err(StoreError::Custom(format!(
                    "{} ends at block {}, before block {number}",
                    path.display(),
                    reader.last_number()
                )));
            }
            let scan = reader.scan().map_err(era1_error)?;
            // A file whose first block comes right after the last one of the file read before
            // it continues that file's chain. Files with blocks missing between them, such as
            // those of epochs 0 and 2, have nothing to compare.
            let previous = self.open.as_ref();
            if let Some(previous) =
                previous.filter(|open| open.last().checked_add(1) == Some(first))
            {
                check_continues(previous, &scan, first)
                    .map_err(|error| era1_error(error.in_file(path)))?;
            }
            self.open = Some(OpenEra1File {
                first,
                reader,
                scan,
            });
        }
        self.open
            .as_mut()
            .ok_or_else(|| StoreError::Custom("no era1 file is open".to_string()))
    }
}

/// Checks that `scan`, a file starting at block `first`, the one after `previous`'s last, is
/// the same chain: its first block is the child of `previous`'s last by parent hash, and its
/// total difficulty that one's plus its own difficulty.
fn check_continues(
    previous: &OpenEra1File,
    scan: &Era1Scan,
    first: BlockNumber,
) -> Result<(), Era1Error> {
    let (Some(first_header), Some(first_total_difficulty)) =
        (scan.headers.first(), scan.total_difficulties.first())
    else {
        return Err(Era1Error::format("the file holds no block"));
    };
    let (Some(last_hash), Some(last_total_difficulty)) = (
        previous.scan.hashes.last(),
        previous.scan.total_difficulties.last(),
    ) else {
        return Err(Era1Error::format("the file before it holds no block"));
    };
    let last = previous.last();
    if last.checked_add(1) != Some(first) || first_header.parent_hash != *last_hash {
        return Err(Era1Error::InvalidBlock {
            number: first,
            reason: format!("does not continue block {last} of the previous file"),
        });
    }
    if last_total_difficulty.checked_add(first_header.difficulty) != Some(*first_total_difficulty) {
        return Err(Era1Error::InvalidBlock {
            number: first,
            reason: "its total difficulty does not continue the previous file's".to_string(),
        });
    }
    Ok(())
}

impl BlockSource for Era1BlockSource {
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
            let position = file.position(number);
            let header =
                file.scan.headers.get(position).cloned().ok_or_else(|| {
                    StoreError::Custom(format!("the era1 files lack block {number}"))
                })?;
            if number >= first_body {
                let (block, _) = file
                    .reader
                    .read_block(&file.scan, position)
                    .map_err(era1_error)?;
                bodies.push((block.hash(), block.body));
            }
            headers.push(header);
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
            let position = file.position(number);
            let (block, _) = file
                .reader
                .read_block(&file.scan, position)
                .map_err(era1_error)?;
            blocks.push(block);
            let Some(next) = number.checked_add(1) else {
                break;
            };
            number = next;
        }
        Ok(blocks)
    }

    fn bodies_checked(&self) -> bool {
        true
    }
}

impl Era1BlockSource {
    /// The last block, with its hash, of the files that hold block `from` and every block
    /// after it without a gap: the file holding `from`, then each file of the next epoch for
    /// as long as the file before it holds its whole epoch. Every file of that run has its
    /// name, first block and accumulator checked (against its epoch's trusted root when the
    /// options carry them), and the last one is checked whole. `None` when no file holds
    /// block `from`. With `max_block`, the run ends at the file of its epoch at the latest:
    /// the files after it are not opened.
    fn reach(
        &mut self,
        from: BlockNumber,
        max_block: Option<BlockNumber>,
    ) -> Result<Option<(BlockNumber, H256)>, StoreError> {
        let Some(start) = self.files.iter().position(|(_, name)| {
            name.first_block()
                .is_some_and(|first| first <= from && from < first.saturating_add(BLOCKS_PER_FILE))
        }) else {
            return Ok(None);
        };
        let mut last_index = start;
        loop {
            let (path, name) = &self.files[last_index];
            let reader = Era1Reader::open(path).map_err(era1_error)?;
            check_file_identity(&reader, name, &self.options)
                .map_err(|error| era1_error(error.in_file(path)))?;
            if reader.last_number() < from {
                // The file of `from`'s epoch ends before it.
                return Ok(None);
            }
            let whole_epoch = reader.block_count() as u64 == BLOCKS_PER_FILE;
            let next_epoch_follows = self
                .files
                .get(last_index + 1)
                .is_some_and(|(_, next)| name.epoch.checked_add(1) == Some(next.epoch));
            let holds_max_block = max_block.is_some_and(|max| max <= reader.last_number());
            if holds_max_block || !(whole_epoch && next_epoch_follows) {
                break;
            }
            last_index += 1;
        }
        let (path, name) = &self.files[last_index];
        let first = name.first_block().ok_or_else(|| epoch_overflow(path))?;
        let file = self.file_holding(first)?;
        let hash = file
            .scan
            .hashes
            .last()
            .copied()
            .ok_or_else(|| StoreError::Custom(format!("the era1 files lack block {first}")))?;
        Ok(Some((file.last(), hash)))
    }
}

impl HistoricalBlockSource for Era1BlockSource {
    /// With trusted roots, every file's accumulator is its epoch's, and it commits to the hash
    /// of every block of the file.
    fn is_authenticated(&self) -> bool {
        self.options.expected_accumulators.is_some()
    }

    fn reach_from(
        &mut self,
        from: BlockNumber,
        max_block: Option<BlockNumber>,
    ) -> Result<Option<(BlockNumber, H256)>, HistoryError> {
        self.reach(from, max_block).map_err(history_error)
    }

    /// Taken from what the check of the whole file read when it was opened; only the file that
    /// holds the block stays open.
    fn header(&mut self, number: BlockNumber) -> Result<BlockHeader, HistoryError> {
        let file = self.file_holding(number).map_err(history_error)?;
        let position = file.position(number);
        file.scan.headers.get(position).cloned().ok_or_else(|| {
            HistoryError::Source(format!("the era1 files do not hold block {number}"))
        })
    }

    fn header_links(
        &mut self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<(H256, H256), HistoryError> {
        let missing = || {
            HistoryError::Source(format!(
                "the era1 files do not hold blocks {first} to {last}"
            ))
        };
        let mut parent_hash = None;
        let mut number = first;
        // Every file is checked whole as it is opened, its first block against the file read
        // before it included.
        while number <= last {
            let file = self.file_holding(number).map_err(history_error)?;
            let header = file.scan.headers.get(file.position(number));
            let parent_hash = *parent_hash.get_or_insert(header.ok_or_else(missing)?.parent_hash);
            if last <= file.last() {
                let last_hash = file.scan.hashes.get(file.position(last));
                return Ok((parent_hash, *last_hash.ok_or_else(missing)?));
            }
            number = file.last().checked_add(1).ok_or_else(missing)?;
        }
        Err(missing())
    }

    fn read_verified(
        &mut self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<VerifiedHistoricalBatch, HistoryError> {
        let count = last
            .checked_sub(first)
            .and_then(|span| span.checked_add(1))
            .and_then(|count| usize::try_from(count).ok())
            .ok_or_else(|| {
                HistoryError::Source(format!("no history batch from block {first} to {last}"))
            })?;
        let blocks = self.read_batch(first, last, count).map_err(history_error)?;
        if blocks.len() != count || blocks.first().map(|block| block.header.number) != Some(first) {
            return Err(HistoryError::Source(format!(
                "the era1 files do not hold blocks {first} to {last}"
            )));
        }
        VerifiedHistoricalBatch::new(blocks)
    }
}

fn history_error(error: StoreError) -> HistoryError {
    HistoryError::Source(error.to_string())
}

fn era1_error(error: Era1Error) -> StoreError {
    StoreError::Custom(format!("era1 files: {error}"))
}

fn epoch_overflow(path: &Path) -> StoreError {
    StoreError::Custom(format!("{}: epoch overflows", path.display()))
}

// ===========================================================================
// RLP block files.
// ===========================================================================

/// Largest block encoding [`RlpBlockFileSource`] reads: a length past it is taken for a
/// corrupt file rather than allocated.
const MAX_BLOCK_ENCODING: usize = 512 * 1024 * 1024;

/// The blocks of files of RLP-encoded blocks back to back, as `ethrex export` writes them: one
/// file, or every `.rlp` file of a directory in the order of their names. Read one block at a
/// time, so memory does not grow with the files; a block below the one asked for is passed
/// over with only its header decoded. Each block must be the one after the block before it in
/// the files, wherever the files start; asking for a block before the last one read reads the
/// files again from their start. An era from a checkpoint reads the ancestors of its start
/// from the files as well, so they must start up to 255 blocks before it (or at genesis).
pub struct RlpBlockFileSource {
    files: Vec<PathBuf>,
    /// The file being read, by its place in `files`, and its reader.
    reader: Option<(usize, BufReader<File>)>,
    /// The number of the last block read from the files.
    last_read: Option<BlockNumber>,
    /// A block read past what a batch asked for, given to the next one.
    pending: Option<Block>,
    /// The encoding of the block being read.
    item: Vec<u8>,
}

impl RlpBlockFileSource {
    /// The blocks of `path`: a file of RLP-encoded blocks, or a directory of them, read in the
    /// order of their names.
    pub fn new(path: &Path) -> Result<Self, StoreError> {
        let files = if path.is_dir() {
            let mut files = Vec::new();
            for entry in std::fs::read_dir(path).map_err(|error| io_error(path, error))? {
                let file = entry.map_err(|error| io_error(path, error))?.path();
                let is_rlp = file.extension().is_some_and(|extension| extension == "rlp");
                let hidden = file
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.'));
                if is_rlp && !hidden && file.is_file() {
                    files.push(file);
                }
            }
            files.sort();
            if files.is_empty() {
                return Err(StoreError::Custom(format!(
                    "no .rlp files in {}",
                    path.display()
                )));
            }
            files
        } else {
            vec![path.to_path_buf()]
        };
        Ok(Self {
            files,
            reader: None,
            last_read: None,
            pending: None,
            item: Vec::new(),
        })
    }

    /// Starts over from the first file.
    fn rewind(&mut self) {
        self.reader = None;
        self.last_read = None;
        self.pending = None;
    }

    /// The number of the next block the files give, when known: the one after the last read.
    fn next_position(&self) -> Option<BlockNumber> {
        match &self.pending {
            Some(block) => Some(block.header.number),
            None => self.last_read.and_then(|last| last.checked_add(1)),
        }
    }

    /// Reads the next block's encoding into `item`; `false` once every file is read.
    fn read_item(&mut self) -> Result<bool, StoreError> {
        loop {
            if self.reader.is_none() {
                let Some(path) = self.files.first() else {
                    return Ok(false);
                };
                let file = File::open(path).map_err(|error| io_error(path, error))?;
                self.reader = Some((0, BufReader::new(file)));
            }
            let Some((index, reader)) = self.reader.as_mut() else {
                return Ok(false);
            };
            let index = *index;
            let path = self.files.get(index).cloned().unwrap_or_default();
            let mut prefix = [0u8; 1];
            match reader.read(&mut prefix) {
                Ok(0) => {
                    // This file is done: on to the next, if any.
                    let next = index + 1;
                    let Some(next_path) = self.files.get(next) else {
                        return Ok(false);
                    };
                    let file = File::open(next_path).map_err(|error| io_error(next_path, error))?;
                    self.reader = Some((next, BufReader::new(file)));
                    continue;
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(io_error(&path, error)),
            }
            let first = prefix[0];
            let (length_bytes, payload) = match first {
                0xc0..=0xf7 => (0, usize::from(first - 0xc0)),
                0xf8..=0xff => {
                    let count = usize::from(first - 0xf7);
                    let mut length = [0u8; 8];
                    let start = length.len() - count;
                    reader
                        .read_exact(&mut length[start..])
                        .map_err(|error| truncated(&path, error))?;
                    let payload = usize::try_from(u64::from_be_bytes(length))
                        .ok()
                        .filter(|payload| *payload <= MAX_BLOCK_ENCODING)
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "{} holds an item longer than any block",
                                path.display()
                            ))
                        })?;
                    self.item.clear();
                    self.item.push(first);
                    self.item.extend_from_slice(&length[start..]);
                    (count, payload)
                }
                _ => {
                    return Err(StoreError::Custom(format!(
                        "{} holds an item that is not an RLP list, so not a block",
                        path.display()
                    )));
                }
            };
            if length_bytes == 0 {
                self.item.clear();
                self.item.push(first);
            }
            let header_len = self.item.len();
            self.item.resize(header_len + payload, 0);
            reader
                .read_exact(&mut self.item[header_len..])
                .map_err(|error| truncated(&path, error))?;
            return Ok(true);
        }
    }

    /// The number of the block in `item`, from its header alone.
    fn item_number(&self) -> Result<BlockNumber, StoreError> {
        let (_, payload, _) = ethrex_rlp::decode::decode_rlp_item(&self.item)?;
        let (header, _) = get_item_with_prefix(payload)?;
        Ok(BlockHeader::decode(header)?.number)
    }

    /// The next block of the files, checked to follow the last one read; `None` once every
    /// file is read. Blocks below `skip_below` are passed over, only their headers decoded,
    /// and given as `Skipped`.
    fn next_block(&mut self, skip_below: BlockNumber) -> Result<Option<Next>, StoreError> {
        if let Some(block) = self.pending.take() {
            if block.header.number < skip_below {
                return Ok(Some(Next::Skipped));
            }
            return Ok(Some(Next::Block(Box::new(block))));
        }
        if !self.read_item()? {
            return Ok(None);
        }
        let number = self.item_number()?;
        if let Some(last) = self.last_read
            && last.checked_add(1) != Some(number)
        {
            return Err(StoreError::Custom(format!(
                "the block files hold block {number} after block {last}: they must hold \
                 consecutive blocks in order"
            )));
        }
        self.last_read = Some(number);
        if number < skip_below {
            return Ok(Some(Next::Skipped));
        }
        let block = Block::decode(&self.item)?;
        Ok(Some(Next::Block(Box::new(block))))
    }

    /// Positions the files so that the next block read is `number` or one before it.
    fn seek(&mut self, number: BlockNumber) {
        if self.next_position().is_some_and(|next| next > number) {
            self.rewind();
        }
    }
}

/// What [`RlpBlockFileSource::next_block`] read.
enum Next {
    Block(Box<Block>),
    Skipped,
}

impl BlockSource for RlpBlockFileSource {
    fn read_ancestors(
        &mut self,
        first_header: BlockNumber,
        last_header: BlockNumber,
        first_body: BlockNumber,
    ) -> Result<(Vec<BlockHeader>, Vec<(H256, BlockBody)>), StoreError> {
        let mut headers = Vec::new();
        let mut bodies = Vec::new();
        let mut expected = first_header;
        let blocks = self.read_batch(
            first_header,
            last_header,
            usize::try_from(last_header.saturating_sub(first_header).saturating_add(1))
                .unwrap_or(usize::MAX),
        )?;
        for block in blocks {
            if block.header.number != expected {
                break;
            }
            if block.header.number >= first_body {
                bodies.push((block.hash(), block.body));
            }
            headers.push(block.header);
            expected = expected.saturating_add(1);
        }
        if headers.last().map(|header| header.number) != Some(last_header) {
            return Err(StoreError::Custom(format!(
                "the block files do not hold blocks {first_header} to {last_header}"
            )));
        }
        Ok((headers, bodies))
    }

    fn read_batch(
        &mut self,
        next_block: BlockNumber,
        last_block: BlockNumber,
        max_blocks: usize,
    ) -> Result<Vec<Block>, StoreError> {
        let mut blocks: Vec<Block> = Vec::new();
        if next_block > last_block || max_blocks == 0 {
            return Ok(blocks);
        }
        self.seek(next_block);
        while blocks.len() < max_blocks {
            let block = match self.next_block(next_block)? {
                None => break,
                Some(Next::Skipped) => continue,
                Some(Next::Block(block)) => *block,
            };
            let number = block.header.number;
            if number > last_block {
                self.pending = Some(block);
                break;
            }
            if blocks.is_empty() && number != next_block {
                return Err(StoreError::Custom(format!(
                    "the block files hold block {number} where block {next_block} was asked for"
                )));
            }
            blocks.push(block);
        }
        Ok(blocks)
    }
}

fn io_error(path: &Path, error: std::io::Error) -> StoreError {
    StoreError::Custom(format!("{}: {error}", path.display()))
}

fn truncated(path: &Path, error: std::io::Error) -> StoreError {
    StoreError::Custom(format!("{} ends inside a block: {error}", path.display()))
}

// ===========================================================================
// Another node's database.
// ===========================================================================

/// The canonical blocks of another node's database, read through `store`. The database must
/// not be open in a running node: its files are locked while one is. Open it as `ethrex export`
/// does (loading its head), so its canonical chain reads as it was stored.
pub struct StoreBlockSource {
    store: Store,
}

impl StoreBlockSource {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Canonical block `number`, its header checked to be the one the canonical hash names.
    fn block(&self, number: BlockNumber) -> Result<Block, StoreError> {
        let missing =
            |what: &str| StoreError::Custom(format!("the source database lacks {what} {number}"));
        let hash = self
            .store
            .get_canonical_block_hash_sync(number)?
            .ok_or_else(|| missing("the canonical hash of block"))?;
        let header = self
            .store
            .get_block_header_by_hash(hash)?
            .ok_or_else(|| missing("the header of block"))?;
        if header.number != number || header.hash() != hash {
            return Err(StoreError::Custom(format!(
                "the source database's canonical block {number} is not the header it holds \
                 under its hash {hash:#x}"
            )));
        }
        let body = self
            .store
            .get_block_body_by_hash_blocking(hash)?
            .ok_or_else(|| missing("the body of block"))?;
        Ok(Block::new(header, body))
    }
}

impl BlockSource for StoreBlockSource {
    fn read_ancestors(
        &mut self,
        first_header: BlockNumber,
        last_header: BlockNumber,
        first_body: BlockNumber,
    ) -> Result<(Vec<BlockHeader>, Vec<(H256, BlockBody)>), StoreError> {
        let mut headers = Vec::new();
        let mut bodies = Vec::new();
        for number in first_header..=last_header {
            let block = self.block(number)?;
            if number >= first_body {
                bodies.push((block.hash(), block.body));
            }
            headers.push(block.header);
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
            blocks.push(self.block(number)?);
            let Some(next) = number.checked_add(1) else {
                break;
            };
            number = next;
        }
        Ok(blocks)
    }
}

// ===========================================================================
// Two sources, one after the other.
// ===========================================================================

/// `first`'s blocks up to `split`, its last block, and `second`'s from `split + 1` on: an era
/// across two sources, such as era1 files up to the last block before the Merge and exported
/// blocks after it. The era checks `second`'s first block continues `first`'s last as it checks
/// every other block.
pub struct CompositeBlockSource {
    first: Box<dyn BlockSource>,
    split: BlockNumber,
    second: Box<dyn BlockSource>,
}

impl CompositeBlockSource {
    pub fn new(
        first: Box<dyn BlockSource>,
        split: BlockNumber,
        second: Box<dyn BlockSource>,
    ) -> Self {
        Self {
            first,
            split,
            second,
        }
    }
}

impl BlockSource for CompositeBlockSource {
    fn read_ancestors(
        &mut self,
        first_header: BlockNumber,
        last_header: BlockNumber,
        first_body: BlockNumber,
    ) -> Result<(Vec<BlockHeader>, Vec<(H256, BlockBody)>), StoreError> {
        if last_header <= self.split {
            return self
                .first
                .read_ancestors(first_header, last_header, first_body);
        }
        if first_header > self.split {
            return self
                .second
                .read_ancestors(first_header, last_header, first_body);
        }
        let after_split = self.split.saturating_add(1);
        let (mut headers, mut bodies) =
            self.first
                .read_ancestors(first_header, self.split, first_body.min(after_split))?;
        let (later_headers, later_bodies) =
            self.second
                .read_ancestors(after_split, last_header, first_body.max(after_split))?;
        headers.extend(later_headers);
        bodies.extend(later_bodies);
        Ok((headers, bodies))
    }

    fn read_batch(
        &mut self,
        next_block: BlockNumber,
        last_block: BlockNumber,
        max_blocks: usize,
    ) -> Result<Vec<Block>, StoreError> {
        if next_block <= self.split {
            self.first
                .read_batch(next_block, last_block.min(self.split), max_blocks)
        } else {
            self.second.read_batch(next_block, last_block, max_blocks)
        }
    }

    fn bodies_checked(&self) -> bool {
        self.first.bodies_checked() && self.second.bodies_checked()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ethrex_rlp::encode::RLPEncode;

    /// A chain of `count` empty blocks from block `first`, each the child of the one before.
    fn chain(first: BlockNumber, count: u64) -> Vec<Block> {
        let mut blocks: Vec<Block> = Vec::new();
        for number in first..first + count {
            let parent_hash = blocks
                .last()
                .map_or(H256::repeat_byte(0x11), |block| block.hash());
            blocks.push(Block::new(
                BlockHeader {
                    number,
                    parent_hash,
                    gas_limit: 30_000_000,
                    ..Default::default()
                },
                BlockBody::default(),
            ));
        }
        blocks
    }

    fn write_blocks(path: &Path, blocks: &[Block]) {
        let mut bytes = Vec::new();
        for block in blocks {
            block.encode(&mut bytes);
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn numbers(blocks: &[Block]) -> Vec<BlockNumber> {
        blocks.iter().map(|block| block.header.number).collect()
    }

    /// A file of blocks SHALL give them in batches from any block it holds, passing over those
    /// before it, again from an earlier block once a later one was read, and nothing past the
    /// last block asked for; its ancestors SHALL be the headers asked for, with the bodies
    /// from the first body asked for.
    #[test]
    fn a_block_file_gives_its_blocks_in_batches_from_any_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocks.rlp");
        let blocks = chain(5, 20);
        write_blocks(&path, &blocks);
        let mut source = RlpBlockFileSource::new(&path).unwrap();

        assert_eq!(
            numbers(&source.read_batch(8, 30, 4).unwrap()),
            [8, 9, 10, 11]
        );
        assert_eq!(numbers(&source.read_batch(12, 13, 10).unwrap()), [12, 13]);
        // The block read past the last one asked for is given next.
        assert_eq!(
            numbers(&source.read_batch(14, 30, 3).unwrap()),
            [14, 15, 16]
        );
        // An earlier block reads the file again.
        let again = source.read_batch(6, 30, 2).unwrap();
        assert_eq!(numbers(&again), [6, 7]);
        assert_eq!(again[1], blocks[2]);
        // The file ends at block 24.
        assert_eq!(
            numbers(&source.read_batch(22, 30, 10).unwrap()),
            [22, 23, 24]
        );
        assert!(source.read_batch(25, 30, 10).unwrap().is_empty());
        assert!(source.read_batch(9, 8, 10).unwrap().is_empty());

        let (headers, bodies) = source.read_ancestors(10, 15, 13).unwrap();
        assert_eq!(
            headers
                .iter()
                .map(|header| header.number)
                .collect::<Vec<_>>(),
            (10..=15).collect::<Vec<_>>()
        );
        assert_eq!(
            bodies.iter().map(|(hash, _)| *hash).collect::<Vec<_>>(),
            blocks[8..=10].iter().map(Block::hash).collect::<Vec<_>>()
        );
        assert!(source.read_ancestors(20, 30, 30).is_err());
    }

    /// The `.rlp` files of a directory SHALL read as one file in the order of their names,
    /// other files left out; files whose blocks skip one, or go back, SHALL be refused, as
    /// SHALL a file cut inside a block and one holding no list.
    #[test]
    fn block_files_of_a_directory_read_in_name_order_and_must_hold_consecutive_blocks() {
        let blocks = chain(1, 12);
        let dir = tempfile::tempdir().unwrap();
        write_blocks(&dir.path().join("b.rlp"), &blocks[4..8]);
        write_blocks(&dir.path().join("a.rlp"), &blocks[..4]);
        write_blocks(&dir.path().join("c.rlp"), &blocks[8..]);
        std::fs::write(dir.path().join("notes.txt"), b"not blocks").unwrap();
        let mut source = RlpBlockFileSource::new(dir.path()).unwrap();
        let read = source.read_batch(1, 12, 100).unwrap();
        assert_eq!(numbers(&read), (1..=12).collect::<Vec<_>>());
        assert_eq!(read, blocks);

        // A gap between files.
        let gap = tempfile::tempdir().unwrap();
        write_blocks(&gap.path().join("a.rlp"), &blocks[..4]);
        write_blocks(&gap.path().join("b.rlp"), &blocks[5..]);
        let mut source = RlpBlockFileSource::new(gap.path()).unwrap();
        assert!(source.read_batch(1, 12, 100).is_err());

        // Blocks out of order.
        let swapped = tempfile::tempdir().unwrap();
        let path = swapped.path().join("blocks.rlp");
        let mut out_of_order = blocks[..4].to_vec();
        out_of_order.swap(1, 2);
        write_blocks(&path, &out_of_order);
        assert!(
            RlpBlockFileSource::new(&path)
                .unwrap()
                .read_batch(1, 4, 10)
                .is_err()
        );

        // A file cut inside its last block.
        let cut = tempfile::tempdir().unwrap();
        let path = cut.path().join("blocks.rlp");
        let mut bytes = Vec::new();
        for block in &blocks[..3] {
            block.encode(&mut bytes);
        }
        bytes.truncate(bytes.len() - 3);
        std::fs::write(&path, bytes).unwrap();
        assert!(
            RlpBlockFileSource::new(&path)
                .unwrap()
                .read_batch(1, 3, 10)
                .is_err()
        );

        // Not a list.
        let string = cut.path().join("string.rlp");
        std::fs::write(&string, [0x83, 1, 2, 3]).unwrap();
        assert!(
            RlpBlockFileSource::new(&string)
                .unwrap()
                .read_batch(1, 3, 10)
                .is_err()
        );

        // A directory without block files.
        let empty = tempfile::tempdir().unwrap();
        assert!(RlpBlockFileSource::new(empty.path()).is_err());
    }

    /// A chain of `count` blocks from block 0 with empty bodies and receipts, each committing
    /// to them, tagged `tag`, with its total difficulties.
    fn era1_chain(count: u64, tag: u8) -> Vec<(Block, ethrex_common::U256)> {
        use ethrex_common::constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH};
        let mut blocks: Vec<(Block, ethrex_common::U256)> = Vec::new();
        for number in 0..count {
            let parent_hash = blocks
                .last()
                .map_or(H256::zero(), |(block, _)| block.hash());
            let header = BlockHeader {
                number,
                parent_hash,
                difficulty: ethrex_common::U256::one(),
                ommers_hash: *DEFAULT_OMMERS_HASH,
                transactions_root: *EMPTY_TRIE_HASH,
                receipts_root: *EMPTY_TRIE_HASH,
                extra_data: vec![tag].into(),
                ..Default::default()
            };
            blocks.push((
                Block::new(header, BlockBody::default()),
                ethrex_common::U256::from(number + 1),
            ));
        }
        blocks
    }

    /// Writes `blocks` as era1 epoch `epoch`'s file of network `net` in `dir`, and returns its
    /// accumulator.
    fn write_epoch(dir: &Path, epoch: u64, blocks: &[(Block, ethrex_common::U256)]) -> H256 {
        let mut writer = crate::era1::Era1Writer::new(Vec::new()).unwrap();
        for (block, total_difficulty) in blocks {
            writer.add_block(block, &[], *total_difficulty).unwrap();
        }
        let (bytes, accumulator) = writer.finish().unwrap();
        std::fs::write(
            dir.join(Era1FileName::format("net", epoch, accumulator)),
            bytes,
        )
        .unwrap();
        accumulator
    }

    fn history_source(dir: &Path, trusted: Option<Vec<H256>>) -> Era1BlockSource {
        Era1BlockSource::new(
            dir,
            Era1ImportOptions {
                network: Some("net".to_string()),
                max_block: None,
                expected_accumulators: trusted,
            },
        )
        .unwrap()
    }

    /// Era1 files SHALL reach, from any block they hold, to the last block of the run of files
    /// that follow each other without a gap, and give batches across a file boundary as one
    /// chain; a gap between epochs, or a file that does not hold its whole epoch, SHALL end
    /// the run, and a block no file holds SHALL reach nowhere. A bound SHALL end the run at the
    /// file that holds it.
    #[test]
    fn era1_history_reaches_to_the_end_of_files_without_a_gap() {
        let per_file = BLOCKS_PER_FILE as usize;
        let chain = era1_chain(BLOCKS_PER_FILE + 8, 1);
        let hash = |number: usize| chain[number].0.hash();

        let dir = tempfile::tempdir().unwrap();
        write_epoch(dir.path(), 0, &chain[..per_file]);
        write_epoch(dir.path(), 1, &chain[per_file..]);
        let mut source = history_source(dir.path(), None);
        let end = Some((BLOCKS_PER_FILE + 7, hash(per_file + 7)));
        assert_eq!(source.reach_from(5, None).unwrap(), end);
        assert_eq!(source.reach_from(BLOCKS_PER_FILE, None).unwrap(), end);
        assert_eq!(source.reach_from(BLOCKS_PER_FILE + 8, None).unwrap(), None);
        let first_file = Some((BLOCKS_PER_FILE - 1, hash(per_file - 1)));
        for (max_block, reached) in [
            (2, first_file),
            (BLOCKS_PER_FILE - 1, first_file),
            (BLOCKS_PER_FILE, end),
            (BLOCKS_PER_FILE + 100, end),
        ] {
            assert_eq!(
                source.reach_from(5, Some(max_block)).unwrap(),
                reached,
                "up to block {max_block}"
            );
        }
        let across = HistoricalBlockSource::read_verified(
            &mut source,
            BLOCKS_PER_FILE - 2,
            BLOCKS_PER_FILE + 1,
        )
        .unwrap();
        assert_eq!(
            (across.first_block, across.last_block),
            (BLOCKS_PER_FILE - 2, BLOCKS_PER_FILE + 1)
        );
        assert!(across.builds_on(BLOCKS_PER_FILE - 3, hash(per_file - 3)));
        assert_eq!(across.last_hash, hash(per_file + 1));
        assert_eq!(
            source
                .header_links(BLOCKS_PER_FILE - 2, BLOCKS_PER_FILE + 1)
                .unwrap(),
            (across.parent_hash, across.last_hash)
        );
        assert!(
            source
                .header_links(BLOCKS_PER_FILE, BLOCKS_PER_FILE + 8)
                .is_err()
        );

        // No epoch 1: the run ends with epoch 0, and epoch 2 starts a run of its own.
        let long = era1_chain(2 * BLOCKS_PER_FILE + 4, 1);
        let gap = tempfile::tempdir().unwrap();
        write_epoch(gap.path(), 0, &long[..per_file]);
        write_epoch(gap.path(), 2, &long[2 * per_file..]);
        let mut source = history_source(gap.path(), None);
        assert_eq!(
            source.reach_from(5, None).unwrap(),
            Some((BLOCKS_PER_FILE - 1, hash(per_file - 1)))
        );
        assert_eq!(source.reach_from(BLOCKS_PER_FILE + 5, None).unwrap(), None);
        assert_eq!(
            source.reach_from(2 * BLOCKS_PER_FILE, None).unwrap(),
            Some((2 * BLOCKS_PER_FILE + 3, long[2 * per_file + 3].0.hash()))
        );

        // Epoch 0's file holds only its first 100 blocks: nothing past them is reached.
        let short = tempfile::tempdir().unwrap();
        write_epoch(short.path(), 0, &chain[..100]);
        write_epoch(short.path(), 1, &chain[per_file..]);
        let mut source = history_source(short.path(), None);
        assert_eq!(source.reach_from(5, None).unwrap(), Some((99, hash(99))));
        assert_eq!(source.reach_from(150, None).unwrap(), None);
        assert_eq!(source.reach_from(BLOCKS_PER_FILE, None).unwrap(), end);
    }

    /// A file whose accumulator is not its epoch's trusted root SHALL be refused before any of
    /// its blocks is read, and a file that does not continue the one before it SHALL fail a
    /// batch that crosses into it.
    #[test]
    fn era1_history_refuses_an_untrusted_file_and_a_broken_link() {
        let per_file = BLOCKS_PER_FILE as usize;
        let chain = era1_chain(BLOCKS_PER_FILE + 8, 1);
        let dir = tempfile::tempdir().unwrap();
        let first = write_epoch(dir.path(), 0, &chain[..per_file]);
        let second = write_epoch(dir.path(), 1, &chain[per_file..]);
        let mut trusted = history_source(dir.path(), Some(vec![first, second]));
        assert!(trusted.is_authenticated());
        assert!(trusted.reach_from(5, None).unwrap().is_some());
        let mut untrusted = history_source(dir.path(), Some(vec![first, H256::repeat_byte(7)]));
        assert!(matches!(
            untrusted.reach_from(5, None),
            Err(HistoryError::Source(error)) if error.contains("trusted root")
        ));

        // Epoch 1 comes from another chain: valid on its own, not a continuation.
        let other = era1_chain(BLOCKS_PER_FILE + 8, 2);
        let broken = tempfile::tempdir().unwrap();
        write_epoch(broken.path(), 0, &chain[..per_file]);
        write_epoch(broken.path(), 1, &other[per_file..]);
        let mut source = history_source(broken.path(), None);
        assert!(!source.is_authenticated());
        assert!(source.reach_from(5, None).unwrap().is_some());
        assert!(source.header_links(0, BLOCKS_PER_FILE - 1).is_ok());
        assert!(matches!(
            source.header_links(BLOCKS_PER_FILE - 1, BLOCKS_PER_FILE),
            Err(HistoryError::Source(error)) if error.contains("does not continue")
        ));
        assert!(
            HistoricalBlockSource::read_verified(&mut source, 0, BLOCKS_PER_FILE - 1).is_ok(),
            "epoch 0 is intact"
        );
        assert!(matches!(
            HistoricalBlockSource::read_verified(&mut source, BLOCKS_PER_FILE - 1, BLOCKS_PER_FILE),
            Err(HistoryError::Source(error)) if error.contains("does not continue")
        ));
    }

    /// Two sources joined at a block SHALL give the first's blocks up to it and the second's
    /// after it, in batches that never cross it, and ancestors across it from both.
    #[test]
    fn a_composite_source_switches_sources_after_its_split() {
        let blocks = chain(1, 20);
        let dir = tempfile::tempdir().unwrap();
        let before = dir.path().join("before.rlp");
        let after = dir.path().join("after.rlp");
        write_blocks(&before, &blocks[..10]);
        write_blocks(&after, &blocks[10..]);
        let mut source = CompositeBlockSource::new(
            Box::new(RlpBlockFileSource::new(&before).unwrap()),
            10,
            Box::new(RlpBlockFileSource::new(&after).unwrap()),
        );
        assert_eq!(
            numbers(&source.read_batch(7, 20, 8).unwrap()),
            [7, 8, 9, 10]
        );
        assert_eq!(
            numbers(&source.read_batch(11, 20, 3).unwrap()),
            [11, 12, 13]
        );
        let (headers, bodies) = source.read_ancestors(8, 13, 10).unwrap();
        assert_eq!(
            headers
                .iter()
                .map(|header| header.number)
                .collect::<Vec<_>>(),
            (8..=13).collect::<Vec<_>>()
        );
        assert_eq!(
            bodies.iter().map(|(hash, _)| *hash).collect::<Vec<_>>(),
            blocks[9..13].iter().map(Block::hash).collect::<Vec<_>>()
        );
        assert!(!source.bodies_checked());
    }
}
