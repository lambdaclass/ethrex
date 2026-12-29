//! [`RocksDbArchiveStore`]: the archive backend, in its own RocksDB instance.

use std::{
    fmt,
    path::Path,
    str::FromStr,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ethrex_common::{H256, types::BlockNumber};
use ethrex_storage::{
    api::{NativeSubtreeSummary, StorageReadView},
    archive::{
        ArchiveBackend, ArchiveCommitLayer, ArchiveCommitLayerRef, HistoricalStateView,
        NativeMerkleBlockRootInput, NativeMerkleCommitBatch, NativeMerkleSnapshotInput,
    },
    error::StoreError,
};
use rocksdb::{
    BlockBasedIndexType, BlockBasedOptions, Cache, ColumnFamily, ColumnFamilyDescriptor, DB,
    DBCompressionType, Options, ReadOptions, SliceTransform, WriteBatch, WriteOptions,
};
use tracing::{info, warn};

use crate::{
    bulk::{
        self, BULK_INGEST_MIN_ENTRIES, BatchSink, BulkHistorySink, BulkWrite, HistoryArena,
        LayerSink,
    },
    index::{
        BlockHeaderRecord, CHANGES_TAG, ChangesWriter, FLAT_CHANGES_TAG, FlatChanges, HEADER_TAG,
        HistoryCf, VERSIONED_FLAT_CHANGES_ESCAPE, decode_changes, decode_flat_changes,
        decode_index_key, encode_change, encode_flat_changes, flat_changes_chunk_size,
        flat_changes_chunks_coalesced_per_commit, index_key,
    },
    keys::{
        HistorySchema, MAX_HISTORY_KEY_LEN, decode_history_value_for, validate_history_value_for,
        write_history_value_for,
    },
    lookup::{HistoryReader, live_state_root},
    metrics::{self, ArchiveSample, ArchiveWrite, ColumnFamilySample, history_index},
    native_merkle::{
        DirtyBucketSet, HistoricalRootSummary, HistoricalSubtree, MERKLE_BLOCK_ROOT,
        MERKLE_CHECKPOINTS, MERKLE_DIRTY_PREFIXES, MERKLE_STATE_HISTORY, MERKLE_STORAGE_HISTORY,
        MerkleCheckpointManifest, NATIVE_ANCHOR_DEPTH, NATIVE_BUCKETS_PER_SHARD,
        NATIVE_LEVEL3_BUCKETS, NATIVE_MERKLE_CFS, NATIVE_STATE_SHARDS, NativeMerkleReadCache,
        NativeSparseTries, bucket_index_3, combine_all_level3_to_root, encode_state_shard,
        state_shard_key,
    },
    pending::PendingReorg,
    rollback::{self, RollbackFileMeta, RollbackWriter},
    snapshot::ArchiveSnapshot,
    sparse::{
        self, DEFAULT_TRIE_CHECKPOINT_STRIDE, FirstTouch, FirstTouchPart, MergedFlatChanges,
        OverlayCache, SparseTries,
    },
    view::{ArchiveStateView, Tries, account_leaf_key, hashed_storage_leaf_key},
};

/// Flat account values before each block that changed them.
pub const ACCOUNT_FLAT_HISTORY: &str = "account_flat_history";
/// Flat storage values before each block that changed them.
pub const STORAGE_FLAT_HISTORY: &str = "storage_flat_history";
/// Account trie nodes before each block that changed them ([`ArchiveMode::Full`]), or before
/// the first block of each checkpoint interval that changed them ([`ArchiveMode::Sparse`]).
pub const ACCOUNT_TRIE_HISTORY: &str = "account_trie_history";
/// Storage trie nodes, kept like [`ACCOUNT_TRIE_HISTORY`].
pub const STORAGE_TRIE_HISTORY: &str = "storage_trie_history";
/// Per-block header and changed-key records (see [`crate::index`]).
pub const BLOCK_REVERSE_INDEX: &str = "block_reverse_index";
/// Archive-wide metadata.
pub const ARCHIVE_META: &str = "archive_meta";

pub(crate) const HISTORY_COLUMN_FAMILIES: [&str; 4] = [
    ACCOUNT_FLAT_HISTORY,
    STORAGE_FLAT_HISTORY,
    ACCOUNT_TRIE_HISTORY,
    STORAGE_TRIE_HISTORY,
];

/// Lowest block whose state the archive can serve, as `be8`.
pub(crate) const LOWEST_BLOCK_KEY: &[u8] = b"lowest_block";
/// Highest archived block, as `be8`.
pub(crate) const HIGHEST_BLOCK_KEY: &[u8] = b"highest_block";
/// The [`ArchiveMode`] the archive was created with, as one byte.
pub(crate) const ARCHIVE_MODE_KEY: &[u8] = b"archive_mode";
/// The archive's schema version, as `be8`: the [`HistorySchema`] its history keys are laid
/// out in (see [`ARCHIVE_SCHEMA_VERSION`]).
pub(crate) const SCHEMA_VERSION_KEY: &[u8] = b"schema_version";
/// A deep reorg staged by `on_before_commit` and not applied yet (see [`PendingReorg`]).
pub(crate) const PENDING_REORG_KEY: &[u8] = b"pending_reorg";
/// Highest block whose changed-keys record was dropped, as `be8`; absent while none was.
const CHANGES_PRUNED_UPTO_KEY: &[u8] = b"changes_pruned_upto";
/// Last block of the last flat-changes chunk whose records were merged into one, as `be8`;
/// absent while none was (see `RocksDbArchiveStore::stage_flat_changes_coalesce`).
const FLAT_CHANGES_COALESCED_UPTO_KEY: &[u8] = b"flat_changes_coalesced_upto";
/// Blocks between two checkpoints of an [`ArchiveMode::Sparse`] archive, as `be8`, fixed when
/// it is created.
pub(crate) const TRIE_CHECKPOINT_STRIDE_KEY: &[u8] = b"trie_checkpoint_stride";
/// First block of a bulk write that ingested files and has not finished, as `be8` (see
/// [`crate::bulk`]).
const PENDING_BULK_INGEST_KEY: &[u8] = b"pending_bulk_ingest";
/// Required rollback file identity `(first: be8 || last: be8 || keccak256: 32B)` committed
/// atomically alongside archive bounds whenever `pending_rollback.bin` holds changed-keys records.
const ROLLBACK_META_KEY: &[u8] = b"pending_rollback_meta";
/// Verified SnapSync pivot identity `(block_number: be8 || block_hash: 32B || state_root: 32B)`
/// recorded when a fresh archive starts above genesis awaiting verified historical backfill.
pub(crate) const PIVOT_BASE_KEY: &[u8] = b"pivot_base";
const PENDING_BACKFILL_KEY: &[u8] = b"pending_backfill";
const PENDING_EARLIEST_FLOOR_KEY: &[u8] = b"pending_earliest_floor";

/// Durable marker recorded in `ARCHIVE_META` once `prepend_verified_backfill` has committed
/// genesis-to-pivot archive records and cleared `PIVOT_BASE_KEY`, awaiting publication of
/// `earliest_block_number = 0` and `tx_index_floor = 0` in the main database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingEarliestFloor {
    /// Identity-bound marker recording the exact joined pivot `(block_number, block_hash, state_root)`.
    Bound(ArchivePivotBase),
    /// Legacy 1-byte (`[1u8]`) marker from an earlier build; callers must independently verify the
    /// joined history before lowering main-store floors.
    Legacy,
}

/// Identity of a verified SnapSync pivot where an archive began recording live blocks while
/// pre-pivot history (`0..pivot.block_number`) awaits backfill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchivePivotBase {
    pub block_number: BlockNumber,
    pub block_hash: H256,
    pub state_root: H256,
}

impl ArchivePivotBase {
    fn encode(&self) -> [u8; 72] {
        let mut out = [0u8; 72];
        out[..8].copy_from_slice(&self.block_number.to_be_bytes());
        out[8..40].copy_from_slice(self.block_hash.as_bytes());
        out[40..72].copy_from_slice(self.state_root.as_bytes());
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        if bytes.len() != 72 {
            return Err(StoreError::Custom(format!(
                "malformed archive pivot_base metadata ({} bytes, expected 72)",
                bytes.len()
            )));
        }
        Ok(Self {
            block_number: BlockNumber::from_be_bytes(bytes[..8].try_into().expect("8 bytes")),
            block_hash: H256::from_slice(&bytes[8..40]),
            state_root: H256::from_slice(&bytes[40..72]),
        })
    }
}

/// Most changed-keys records one commit drops. An archive that starts dropping them with
/// millions of blocks behind it catches up over many commits instead of in one huge write.
const MAX_CHANGES_PRUNE_PER_COMMIT: u64 = 8_192;

/// Version of the on-disk layout new archives are created with ([`HistorySchema::CURRENT`]).
/// An archive keeps the version it was created with: one of version 1 is read and written
/// in its own layout (see [`HistorySchema`]). Archives of a version this binary does not
/// know are refused rather than misread.
pub const ARCHIVE_SCHEMA_VERSION: u64 = HistorySchema::CURRENT.version();

/// Default size of the archive's block cache, separate from the main database's: the size
/// on a host with less than 24 GiB of memory, or whose memory is unknown (see
/// [`archive_block_cache_size_for`]).
pub const DEFAULT_ARCHIVE_BLOCK_CACHE_SIZE: usize = 256 * 1024 * 1024;

const GIB: usize = 1024 * 1024 * 1024;

/// The archive's block cache on a host that lets this process use `memory_bytes`: 1 GiB from
/// 40 GiB of memory on, 512 MiB from 24 GiB, and [`DEFAULT_ARCHIVE_BLOCK_CACHE_SIZE`] below
/// that or when the memory is unknown. Historical reads and sparse rebuilds seek history
/// keys all over the archive, so a host with memory to spare keeps more of its index,
/// filter and data blocks cached; from 40 GiB on, which a container a little short of
/// 48 GiB still has, it can spare a whole GiB.
pub fn archive_block_cache_size_for(memory_bytes: Option<usize>) -> usize {
    match memory_bytes {
        Some(bytes) if bytes >= 40 * GIB => GIB,
        Some(bytes) if bytes >= 24 * GIB => GIB / 2,
        _ => DEFAULT_ARCHIVE_BLOCK_CACHE_SIZE,
    }
}

/// [`archive_block_cache_size_for`] the memory this process may use.
pub fn archive_block_cache_size() -> usize {
    archive_block_cache_size_for(
        ethrex_storage::memory_limit_bytes().and_then(|bytes| usize::try_from(bytes).ok()),
    )
}

/// Data block size: history is read by seeks, so larger blocks mean fewer index entries for
/// the same cache, and compress better.
const BLOCK_SIZE: usize = 16 * 1024;
/// Data block size of the trie history column families: twice [`BLOCK_SIZE`] halves their
/// index entries, so more of their index stays cached, and their blocks compress better.
const TRIE_HISTORY_BLOCK_SIZE: usize = 32 * 1024;
/// Target SST file size.
const TARGET_FILE_SIZE: u64 = 256 * 1024 * 1024;
/// Target SST file size of the trie history column families: twice [`TARGET_FILE_SIZE`], as
/// their levels are twice as large (see [`TRIE_HISTORY_MAX_BYTES_FOR_LEVEL_BASE`]), so a
/// compaction between them writes, and the database opens, half as many files.
const TRIE_HISTORY_TARGET_FILE_SIZE: u64 = 512 * 1024 * 1024;
/// Base level size of the trie history column families, which grow to tens of gigabytes each
/// from large ingested files. With dynamic level sizing, level 0 compacts into the highest
/// level whose target, the bottommost level's size divided by ten for each level above it,
/// is at most this base, and no level's target is below it. At 8 GiB, bottommost levels of
/// up to 80 GiB kept level 0 compacting into the level right above them, which held about
/// 8 GiB that every level-0 compaction rewrote whole, as the ingested files span the key
/// space. At 2 GiB, level 0 compacted into the level two above the bottommost once that
/// passed 20 GiB, but a level-0 compaction of 64 files often overflowed that level's target
/// of at most 2 GiB at once and cascaded on into the level below. At 4 GiB, level 0 compacts
/// that far up once the bottommost passes 40 GiB, into a level with twice the room, so fewer
/// level-0 compactions overflow it into the level below at once.
const TRIE_HISTORY_MAX_BYTES_FOR_LEVEL_BASE: u64 = 4 * 1024 * 1024 * 1024;
/// Base level size of the flat history column families. Their ingested files are a tenth of
/// the trie histories' size, and against a base as large a level-0 compaction rewrites the
/// whole bottommost level for a few hundred megabytes of new data; a smaller base lets
/// dynamic level sizing open the level above it sooner, which takes those compactions.
const FLAT_HISTORY_MAX_BYTES_FOR_LEVEL_BASE: u64 = 2 * 1024 * 1024 * 1024;
/// Base level size of the block index, likewise.
const INDEX_MAX_BYTES_FOR_LEVEL_BASE: u64 = 4 * 1024 * 1024 * 1024;

/// Levels of every archive column family: RocksDB's default, which the archive keeps.
const NUM_LEVELS: usize = 7;

/// Memtable size of each history column family, where nearly every write goes.
const HISTORY_WRITE_BUFFER_SIZE: usize = 128 * 1024 * 1024;
/// Memtable size of the block index, which also takes the header and flat-changes records of
/// bulk writes whose changed-keys records go to the rollback file.
const INDEX_WRITE_BUFFER_SIZE: usize = 128 * 1024 * 1024;
/// Memtable size of the metadata column family, which holds a handful of keys.
const META_WRITE_BUFFER_SIZE: usize = 4 * 1024 * 1024;
/// Memtable size of `merkle_block_root`, which receives one ~176-byte root summary per block
/// (~4.6 GB over 26M blocks). Sizing at 64 MiB avoids flushing 100+ tiny 4 MiB SST files.
const MERKLE_BLOCK_ROOT_WRITE_BUFFER_SIZE: usize = 64 * 1024 * 1024;
/// Memtable size of `merkle_dirty_prefixes` and `merkle_state_history` native sparse CFs.
const MERKLE_SPARSE_HISTORY_WRITE_BUFFER_SIZE: usize = 32 * 1024 * 1024;
/// Level-0 file trigger for the append-only native Merkle CFs.
const MERKLE_NATIVE_LEVEL0_COMPACTION_TRIGGER: i32 = 8;
/// Bound on the memtables of every column family together: room for every history column
/// family's memtables while some wait on a flush, so the block index never waits for one.
const DB_WRITE_BUFFER_SIZE: usize = 768 * 1024 * 1024;
/// How often RocksDB asks the OS to write SST and WAL data out in the background, so a sync
/// never has a large backlog to flush at once.
const BYTES_PER_SYNC: u64 = 32 * 1024 * 1024;
/// Read-ahead of compaction inputs, which also lets direct-I/O compactions read in large
/// chunks.
const COMPACTION_READAHEAD_SIZE: usize = 4 * 1024 * 1024;
/// Memtables each column family may hold, the one being written included. Their total is
/// bounded by [`DB_WRITE_BUFFER_SIZE`] whatever this allows.
const MAX_WRITE_BUFFER_NUMBER: i32 = 4;
/// Level-0 files at which the block index and the metadata compact them. Bulk writes ingest
/// files that span most of the key space, so they land in level 0; RocksDB's default of 4
/// would compact after every few commits.
const LEVEL0_COMPACTION_TRIGGER: i32 = 16;
/// Level-0 files at which the flat history column families compact them: their ingested
/// files are small, so more of them make each compaction's input worth the level it rewrites,
/// and few enough that a compaction merges a bounded number of overlapping files and its
/// output fits in the base level instead of cascading below it.
const FLAT_HISTORY_LEVEL0_COMPACTION_TRIGGER: i32 = 24;
/// Level-0 files at which the trie history column families compact them: enough that each
/// compaction takes gigabytes of new history into a base level of a few (see
/// [`TRIE_HISTORY_MAX_BYTES_FOR_LEVEL_BASE`]), few enough that the merge across all of them
/// stays cheap and its output does not overflow that level into the ones below.
const TRIE_HISTORY_LEVEL0_COMPACTION_TRIGGER: i32 = 32;
/// Level-0 files at which RocksDB slows writes down (default 20) and stops them (default 36):
/// raised well past every compaction trigger, so a burst of ingested files is compacted in
/// the background instead of stalling the commits behind it.
const LEVEL0_SLOWDOWN_WRITES_TRIGGER: i32 = 128;
const LEVEL0_STOP_WRITES_TRIGGER: i32 = 256;
/// Threads one compaction may split into: a level-0 compaction over files spanning the whole
/// key space is otherwise one thread's work, however many cores sit idle. RocksDB takes a
/// compaction's extra threads only from those its background job limit leaves free, so
/// compactions never run on more threads together than that limit.
const MAX_SUBCOMPACTIONS: u32 = 4;
/// Compaction debt at which RocksDB slows writes down (default 64 GiB) and stops them
/// (default 256 GiB), for the history column families and the block index. With history
/// arriving as fast as a full sync executes, the estimated debt of the trie history passed
/// 200 GiB while compactions kept up (on an 8 GiB level base), and the defaults then held
/// every commit's write for tens of seconds. Raised so the debt is worked off in the
/// background; the space it takes until then is the disk headroom this asks for.
const SOFT_PENDING_COMPACTION_BYTES_LIMIT: usize = 512 * 1024 * 1024 * 1024;
const HARD_PENDING_COMPACTION_BYTES_LIMIT: usize = 1024 * 1024 * 1024 * 1024;

/// Environment variable sizing the Zstd dictionary the bottommost level of the archive's
/// largest history column families trains (see [`archive_zstd_dict_kb`]).
const ARCHIVE_ZSTD_DICT_KB_ENV: &str = "ETHREX_ARCHIVE_ZSTD_DICT_KB";

/// Largest Zstd dictionary, in KiB, `ETHREX_ARCHIVE_ZSTD_DICT_KB` may ask for.
const MAX_ARCHIVE_ZSTD_DICT_KB: u32 = 64;

/// Bytes of samples a Zstd dictionary trains on, per byte of dictionary.
const ZSTD_TRAIN_BYTES_PER_DICT_BYTE: i32 = 16;

/// The dictionary size, in KiB, that `raw`, a value of `ETHREX_ARCHIVE_ZSTD_DICT_KB`, names: 0,
/// no dictionary, without a value, and the integer it holds, surrounding blanks aside, when
/// that is from 0 to 64. Anything else, an integer out of that range included, is an error
/// carrying the trimmed value, so a mistyped size is reported rather than silently clamped.
fn parse_archive_zstd_dict_kb(raw: Option<&str>) -> Result<u32, &str> {
    let Some(raw) = raw else {
        return Ok(0);
    };
    let raw = raw.trim();
    raw.parse::<u32>()
        .ok()
        .filter(|kb| *kb <= MAX_ARCHIVE_ZSTD_DICT_KB)
        .ok_or(raw)
}

/// The size, in KiB, of the Zstd dictionary the bottommost level of the account flat history
/// and the two trie histories trains (see [`bottommost_zstd_dictionary`]), 0 for none:
/// `ETHREX_ARCHIVE_ZSTD_DICT_KB` when it holds an integer from 0 to 64, else 0, with a warning
/// for a value it ignores. Read once a process. Off unless asked for: to sample its blocks, a
/// bottommost compaction holds each output file's blocks uncompressed in memory up to the file's
/// target size (512 MiB on the trie histories, 256 MiB on the account flat history) before
/// training, then trains, and each open file keeps its dictionary in memory. Files written with
/// and without one stay readable alike: each SST file carries its own dictionary.
fn archive_zstd_dict_kb() -> u32 {
    static DICT_KB: OnceLock<u32> = OnceLock::new();
    *DICT_KB.get_or_init(|| {
        let raw = match std::env::var(ARCHIVE_ZSTD_DICT_KB_ENV) {
            Ok(raw) => raw,
            Err(std::env::VarError::NotPresent) => return 0,
            Err(std::env::VarError::NotUnicode(raw)) => {
                warn!(
                    value = ?raw,
                    "Ignoring ETHREX_ARCHIVE_ZSTD_DICT_KB that is not valid Unicode; expected an integer from 0 to 64"
                );
                return 0;
            }
        };
        parse_archive_zstd_dict_kb(Some(&raw)).unwrap_or_else(|value| {
            warn!(
                value,
                "Ignoring invalid ETHREX_ARCHIVE_ZSTD_DICT_KB; expected an integer from 0 to 64"
            );
            0
        })
    })
}

/// The Zstd dictionary a bottommost level trains: its size and the samples it trains on, in
/// bytes, both zero for none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZstdDictionary {
    max_dict_bytes: i32,
    max_train_bytes: i32,
}

impl ZstdDictionary {
    const NONE: Self = Self {
        max_dict_bytes: 0,
        max_train_bytes: 0,
    };
}

/// The dictionary the bottommost level of column family `name` trains when `dict_kb` KiB are
/// asked for (see [`archive_zstd_dict_kb`]): that many KiB, from sixteen times as many bytes
/// of samples, for the account flat history and the two trie histories, whose values repeat
/// the same shapes across a file (account fields, trie nodes); none for the storage flat
/// history, the block index and the metadata, nor for any with `dict_kb` 0. At most
/// [`MAX_ARCHIVE_ZSTD_DICT_KB`] KiB.
fn bottommost_zstd_dictionary(name: &str, dict_kb: u32) -> ZstdDictionary {
    let dict_kb = dict_kb.min(MAX_ARCHIVE_ZSTD_DICT_KB) as i32;
    match name {
        ACCOUNT_FLAT_HISTORY | ACCOUNT_TRIE_HISTORY | STORAGE_TRIE_HISTORY if dict_kb > 0 => {
            let max_dict_bytes = dict_kb * 1024;
            ZstdDictionary {
                max_dict_bytes,
                max_train_bytes: max_dict_bytes * ZSTD_TRAIN_BYTES_PER_DICT_BYTE,
            }
        }
        _ => ZstdDictionary::NONE,
    }
}

/// Sets the compression options of the bottommost level of `options`: Zstd's window (LZ4
/// ignores it), `level` (LZ4 takes a negative one as its acceleration) and `dictionary`. They
/// stay enabled even without a dictionary: RocksDB keeps one switch for all of them, and an
/// SST file writer given disabled ones compresses at the upper levels' level instead.
fn apply_bottommost_compression_options(
    options: &mut Options,
    level: i32,
    dictionary: ZstdDictionary,
) {
    options.set_bottommost_compression_options(-14, level, 0, dictionary.max_dict_bytes, true);
    options.set_bottommost_zstd_max_train_bytes(dictionary.max_train_bytes, true);
}

/// What the archive keeps for every block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ArchiveMode {
    /// Flat account and storage values plus trie nodes: historical reads, Merkle proofs and
    /// execution witnesses.
    #[default]
    Full,
    /// Flat account and storage values only: historical reads, without proofs.
    Plain,
    /// Flat account and storage values for every block, and trie nodes as of every
    /// checkpoint block (one every `stride` blocks) only: historical reads, and Merkle proofs
    /// and execution witnesses at every block, whose tries are rebuilt from the nearest
    /// checkpoint when read (see [`crate::sparse`]).
    Sparse,
}

impl ArchiveMode {
    fn to_byte(self) -> u8 {
        match self {
            ArchiveMode::Full => 0,
            ArchiveMode::Plain => 1,
            ArchiveMode::Sparse => 2,
        }
    }

    pub(crate) fn from_byte(byte: u8) -> Result<Self, StoreError> {
        match byte {
            0 => Ok(ArchiveMode::Full),
            1 => Ok(ArchiveMode::Plain),
            2 => Ok(ArchiveMode::Sparse),
            other => Err(StoreError::Custom(format!(
                "archive metadata names unknown archive mode {other}"
            ))),
        }
    }
}

impl FromStr for ArchiveMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "full" => Ok(ArchiveMode::Full),
            "plain" => Ok(ArchiveMode::Plain),
            "sparse" => Ok(ArchiveMode::Sparse),
            other => Err(format!(
                "unknown archive mode {other:?}: expected \"full\", \"plain\" or \"sparse\""
            )),
        }
    }
}

impl fmt::Display for ArchiveMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveMode::Full => write!(f, "full"),
            ArchiveMode::Plain => write!(f, "plain"),
            ArchiveMode::Sparse => write!(f, "sparse"),
        }
    }
}

/// The archive's extent, mirrored in memory from [`ARCHIVE_META`] for writers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Bounds {
    lowest: Option<BlockNumber>,
    highest: Option<BlockNumber>,
    /// Every archived block up to this one has had its changed-keys record dropped, so it
    /// can no longer be rolled back. Never above `highest`.
    changes_pruned_upto: Option<BlockNumber>,
    /// Every flat-changes chunk ending at or below this block holds at most one record: its
    /// records were merged (see `RocksDbArchiveStore::stage_flat_changes_coalesce`). The last
    /// block of a chunk, never above `changes_pruned_upto`; `None` while no chunk was merged.
    flat_changes_coalesced_upto: Option<BlockNumber>,
}

/// The size of one column family; see [`RocksDbArchiveStore::column_family_sizes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnFamilySize {
    pub name: &'static str,
    pub sst_bytes: u64,
    pub memtable_bytes: u64,
    pub estimated_keys: u64,
}

pub(crate) fn rocksdb_error(error: rocksdb::Error) -> StoreError {
    StoreError::Custom(format!("archive database error: {error}"))
}

fn lock_error<T>(_: T) -> StoreError {
    StoreError::Custom("archive lock poisoned".to_string())
}

pub(crate) fn column_family<'a>(db: &'a DB, name: &str) -> Result<&'a ColumnFamily, StoreError> {
    db.cf_handle(name)
        .ok_or_else(|| StoreError::Custom(format!("archive column family {name} is missing")))
}

pub(crate) fn history_cf_name(cf: HistoryCf) -> &'static str {
    match cf {
        HistoryCf::AccountFlat => ACCOUNT_FLAT_HISTORY,
        HistoryCf::StorageFlat => STORAGE_FLAT_HISTORY,
        HistoryCf::AccountTrie => ACCOUNT_TRIE_HISTORY,
        HistoryCf::StorageTrie => STORAGE_TRIE_HISTORY,
    }
}

/// The history column family named `name`, if it is one.
pub(crate) fn history_cf_of(name: &str) -> Option<HistoryCf> {
    match name {
        ACCOUNT_FLAT_HISTORY => Some(HistoryCf::AccountFlat),
        STORAGE_FLAT_HISTORY => Some(HistoryCf::StorageFlat),
        ACCOUNT_TRIE_HISTORY => Some(HistoryCf::AccountTrie),
        STORAGE_TRIE_HISTORY => Some(HistoryCf::StorageTrie),
        _ => None,
    }
}

/// Stages `changes` as the flat changes record at `block_number`, unless it names nothing.
/// Adds to `records` the index record of `changes`, the flat changes keyed at block
/// `block_number`, unless it holds none.
fn push_flat_changes(
    records: &mut Vec<([u8; 9], Vec<u8>)>,
    block_number: BlockNumber,
    changes: &FlatChanges,
) {
    if changes.accounts.is_empty() && changes.storage.is_empty() {
        return;
    }
    records.push((
        index_key(block_number, FLAT_CHANGES_TAG),
        encode_flat_changes(changes),
    ));
}

/// A flat-changes index record: its key and its value.
type FlatChangesRecord = ([u8; 9], Vec<u8>);

/// A sparse archive's flat-changes index records for `layers`, in block order: one per block,
/// except that the blocks at or below `chunk_upto` share one record per aligned chunk of
/// `chunk_size` blocks (see [`flat_changes_chunk_size`]), keyed at the last of them (see
/// `RocksDbArchiveStore::stage_layers`). Records that would be empty are left out. Reads only
/// `layers`, so it can run beside the rest of the staging.
fn sparse_flat_changes_records(
    layers: &[ArchiveCommitLayerRef<'_>],
    chunk_upto: Option<BlockNumber>,
    chunk_size: u64,
) -> Result<Vec<FlatChangesRecord>, StoreError> {
    let chunk_size = chunk_size.max(1);
    let mut records = Vec::new();
    // The flat changes being merged, and the chunk and last block they belong to.
    let mut merged = MergedFlatChanges::default();
    let mut merged_chunk: Option<(u64, BlockNumber)> = None;
    for layer in layers {
        let block_number = layer.block_number;
        let chunk = chunk_upto
            .filter(|upto| block_number <= *upto)
            .map(|_| block_number / chunk_size);
        if let Some((open_chunk, last)) = merged_chunk
            && chunk != Some(open_chunk)
        {
            push_flat_changes(&mut records, last, &merged.take());
            merged_chunk = None;
        }
        let accounts = layer
            .account_flat_diff
            .iter()
            .map(|(key, _)| key.as_slice());
        let storage = layer
            .storage_flat_diff
            .iter()
            .map(|(key, _)| key.as_slice());
        match chunk {
            // Merged into the chunk's record directly, without a record of its own.
            Some(chunk) => {
                merged.add_raw(block_number, accounts, storage)?;
                merged_chunk = Some((chunk, block_number));
            }
            None => push_flat_changes(
                &mut records,
                block_number,
                &sparse::flat_changes(block_number, accounts, storage)?,
            ),
        }
    }
    if let Some((_, last)) = merged_chunk {
        push_flat_changes(&mut records, last, &merged.take());
    }
    Ok(records)
}

pub(crate) fn decode_be8(bytes: &[u8], what: &str) -> Result<u64, StoreError> {
    <[u8; 8]>::try_from(bytes)
        .map(u64::from_be_bytes)
        .map_err(|_| StoreError::Custom(format!("archive {what} has length {}", bytes.len())))
}

/// The options of the archive's column family `name` in an archive whose history keys are
/// laid out in `schema`: LZ4 on the upper levels, Zstd on the bottommost one (where most
/// history settles) at [`ethrex_storage::rocksdb_bottommost_zstd_level`], with the dictionary
/// [`archive_zstd_dict_kb`] asks for where [`bottommost_zstd_dictionary`] puts one, and the
/// shared block cache.
pub(crate) fn column_family_options(cache: &Cache, name: &str, schema: HistorySchema) -> Options {
    column_family_options_with(cache, name, schema, archive_zstd_dict_kb())
}

/// [`column_family_options`] with a dictionary of `dict_kb` KiB asked for.
fn column_family_options_with(
    cache: &Cache,
    name: &str,
    schema: HistorySchema,
    dict_kb: u32,
) -> Options {
    let history_cf = history_cf_of(name);
    let history = history_cf.is_some();
    let mut table = BlockBasedOptions::default();
    table.set_block_cache(cache);
    table.set_block_size(match name {
        ACCOUNT_TRIE_HISTORY | STORAGE_TRIE_HISTORY => TRIE_HISTORY_BLOCK_SIZE,
        _ => BLOCK_SIZE,
    });
    table.set_cache_index_and_filter_blocks(true);
    table.set_pin_l0_filter_and_index_blocks_in_cache(true);
    let mut options = Options::default();
    // The block index and the metadata are iterated in total order (rollback, root checks):
    // no prefix extractor.
    if let Some(cf) = history_cf {
        // History is only ever read by seeking within one key's entries, so a Bloom filter
        // over the part of a key naming its on-disk key answers "did this key ever change"
        // before any data block is read, and whole-key filters would never be consulted. The
        // extractor is the archive's layout's: it is fixed for the archive's life, and the
        // files it builds record its name.
        table.set_bloom_filter(10.0, false);
        table.set_whole_key_filtering(false);
        // Index and filter split into partitions behind a small top-level index each, pinned
        // with its file: a seek loads only the partitions covering its key, a few KiB, not a
        // whole file's index and filter, megabytes each in files of hundreds of MiB, which
        // seeks across many files would keep evicting from the cache and reading again.
        // Partitions are cached with high priority, RocksDB's default; the top-level blocks
        // of every open file (all of them, see `open_inner`) stay pinned in the cache, a share
        // of it that the partition size (`set_metadata_block_size`) trades against the
        // partitions' own. Each file records its own layout, so files written before keep
        // being read as they are.
        table.set_index_type(BlockBasedIndexType::TwoLevelIndexSearch);
        table.set_partition_filters(true);
        table.set_pin_top_level_index_and_filter(true);
        let (extractor, transform, in_domain) = schema.prefix_extractor(cf);
        options.set_prefix_extractor(SliceTransform::create(
            extractor,
            transform,
            Some(in_domain),
        ));
        // A seek checks the memtables before any file; a Bloom filter over their prefixes
        // skips them for keys they never saw.
        options.set_memtable_prefix_bloom_ratio(0.02);
        options.set_max_bytes_for_level_base(match name {
            ACCOUNT_TRIE_HISTORY | STORAGE_TRIE_HISTORY => TRIE_HISTORY_MAX_BYTES_FOR_LEVEL_BASE,
            _ => FLAT_HISTORY_MAX_BYTES_FOR_LEVEL_BASE,
        });
    } else if name == BLOCK_REVERSE_INDEX {
        options.set_max_bytes_for_level_base(INDEX_MAX_BYTES_FOR_LEVEL_BASE);
    }
    if history || name == BLOCK_REVERSE_INDEX {
        options.set_soft_pending_compaction_bytes_limit(SOFT_PENDING_COMPACTION_BYTES_LIMIT);
        options.set_hard_pending_compaction_bytes_limit(HARD_PENDING_COMPACTION_BYTES_LIMIT);
    }
    options.set_block_based_table_factory(&table);
    options.set_compression_type(DBCompressionType::Lz4);
    // LZ4 at acceleration 4 (RocksDB takes a negative level as LZ4's acceleration): less
    // CPU for the compactions between the upper levels, which rewrite most bytes, for
    // slightly larger files there. The bottommost level keeps its own options below.
    options.set_compression_options(-14, -4, 0, 0);
    options.set_bottommost_compression_type(DBCompressionType::Zstd);
    // The level the main database's bottommost level takes too, 1 unless
    // `ETHREX_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL` says otherwise: the standard Zstd format, packing
    // the append-only history most of the archive holds tighter than the negative levels.
    apply_bottommost_compression_options(
        &mut options,
        ethrex_storage::rocksdb_bottommost_zstd_level(),
        bottommost_zstd_dictionary(name, dict_kb),
    );
    options.set_write_buffer_size(match name {
        _ if history => HISTORY_WRITE_BUFFER_SIZE,
        BLOCK_REVERSE_INDEX => INDEX_WRITE_BUFFER_SIZE,
        MERKLE_BLOCK_ROOT => MERKLE_BLOCK_ROOT_WRITE_BUFFER_SIZE,
        MERKLE_DIRTY_PREFIXES | MERKLE_STATE_HISTORY => MERKLE_SPARSE_HISTORY_WRITE_BUFFER_SIZE,
        _ => META_WRITE_BUFFER_SIZE,
    });
    options.set_max_write_buffer_number(MAX_WRITE_BUFFER_NUMBER);
    options.set_level_zero_file_num_compaction_trigger(match name {
        ACCOUNT_FLAT_HISTORY | STORAGE_FLAT_HISTORY => FLAT_HISTORY_LEVEL0_COMPACTION_TRIGGER,
        ACCOUNT_TRIE_HISTORY | STORAGE_TRIE_HISTORY => TRIE_HISTORY_LEVEL0_COMPACTION_TRIGGER,
        MERKLE_BLOCK_ROOT | MERKLE_DIRTY_PREFIXES | MERKLE_STATE_HISTORY => {
            MERKLE_NATIVE_LEVEL0_COMPACTION_TRIGGER
        }
        _ => LEVEL0_COMPACTION_TRIGGER,
    });
    options.set_level_zero_slowdown_writes_trigger(LEVEL0_SLOWDOWN_WRITES_TRIGGER);
    options.set_level_zero_stop_writes_trigger(LEVEL0_STOP_WRITES_TRIGGER);
    options.set_target_file_size_base(match name {
        ACCOUNT_TRIE_HISTORY | STORAGE_TRIE_HISTORY => TRIE_HISTORY_TARGET_FILE_SIZE,
        _ => TARGET_FILE_SIZE,
    });
    options.set_level_compaction_dynamic_level_bytes(true);
    options
}

/// The options an SST file writer builds column family `name`'s files with outside a flush or
/// a compaction, for a bulk write or an era merge: the column family's own
/// ([`column_family_options_with`] `dict_kb`), never training a Zstd dictionary. Such a writer
/// has no target file size, so one training a dictionary would hold the whole file's blocks
/// in memory until it finishes, and its `file_size` would not grow meanwhile, so the files it
/// writes would never be cut at their size. A compaction rewriting the files at the bottommost
/// level trains one if the column family does.
fn external_file_options(
    cache: &Cache,
    name: &str,
    schema: HistorySchema,
    dict_kb: u32,
) -> Options {
    let mut options = column_family_options_with(cache, name, schema, dict_kb);
    apply_bottommost_compression_options(
        &mut options,
        ethrex_storage::rocksdb_bottommost_zstd_level(),
        ZstdDictionary::NONE,
    );
    options
}

/// The options a bulk write builds column family `name`'s SST files with: the external file
/// options ([`external_file_options`]), compressed with LZ4 throughout for a history column
/// family. An SST file writer compresses with the bottommost level's compression (Zstd), but
/// history files land in level 0, where compactions soon rewrite them, so the slower codec
/// only delays the commit. The writer also takes the bottommost level's compression options,
/// so a history file's LZ4 gets the upper levels' acceleration of 4 there. The block index's
/// files, whose block-ordered keys ingest below everything before them and stay where they
/// land, keep the bottommost level's Zstd. Every block records its compression, so files of
/// every codec are read alike.
fn bulk_file_options(cache: &Cache, name: &str, schema: HistorySchema, dict_kb: u32) -> Options {
    let mut options = external_file_options(cache, name, schema, dict_kb);
    if HISTORY_COLUMN_FAMILIES.contains(&name) {
        options.set_compression_type(DBCompressionType::Lz4);
        options.set_bottommost_compression_type(DBCompressionType::Lz4);
        apply_bottommost_compression_options(&mut options, -4, ZstdDictionary::NONE);
    } else {
        options.set_compression_type(DBCompressionType::Zstd);
        options.set_bottommost_compression_type(DBCompressionType::Zstd);
    }
    options
}

/// Whether the archive's flushes and compactions bypass the OS page cache, so rewriting
/// gigabytes of history does not evict the state the node reads. Follows the main
/// database's switch, `ETHREX_ROCKSDB_DIRECT_COMPACTION` (`1`/`true`/`yes`/`on` or
/// `0`/`false`/`no`/`off`; the main database warns about any other value), so one setting
/// covers both databases; unset, they bypass it where the filesystem supports it (not on
/// `tmpfs`, for one). The probe writes a file into `path`, so an archive that may not be
/// created is probed only when its directory exists.
fn direct_compaction(path: &Path, may_create: bool) -> bool {
    let configured = std::env::var("ETHREX_ROCKSDB_DIRECT_COMPACTION")
        .ok()
        .and_then(|raw| match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        });
    match configured {
        Some(direct) => direct,
        None => (may_create || path.is_dir()) && ethrex_common::utils::supports_direct_io(path),
    }
}

/// Where one bulk archive write spent its time, logged once it lands: everything before
/// staging (catching up, the first-touch sets, the rollback file), staging, making the
/// rollback file durable, sorting and writing the SST files, the durable pending marker,
/// ingesting, and the durable write that ends it.
#[derive(Default)]
struct BulkWriteTimes {
    prepare: Duration,
    stage: Duration,
    rollback_sync: Duration,
    sort_sst: Duration,
    marker_sync: Duration,
    ingest: Duration,
    meta_sync: Duration,
}

/// One history column family's share of staging a bulk write: the column family, its arena,
/// and, for a sparse archive's trie column families, its own set of the first-touch sets.
struct HistoryJob<'a> {
    cf: HistoryCf,
    arena: HistoryArena<'a>,
    touched: Option<FirstTouchPart<'a>>,
}

/// What staging one history column family kept: every block's changed keys of it, encoded as
/// a changed-keys record holds them, and per block where its keys end and how many there are.
#[derive(Debug, Default)]
struct KeptKeys {
    changes: Vec<u8>,
    blocks: Vec<(usize, u64)>,
    written: u64,
    skipped: u64,
}

/// The changed-keys records of a bulk write's blocks, from what each history column family
/// the archive keeps kept, in [`history_index`] order.
#[derive(Debug)]
struct KeptChanges {
    blocks: Vec<BlockNumber>,
    per_cf: Vec<KeptKeys>,
}

impl KeptChanges {
    /// Hands `record` each block's changed-keys record, in block order: byte for byte the
    /// one [`RocksDbArchiveStore::stage_layers`] builds, its keys column family by column
    /// family.
    fn for_each_record(
        &self,
        mut record: impl FnMut(BlockNumber, &[u8]) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let mut changes = ChangesWriter::default();
        let mut starts = vec![0usize; self.per_cf.len()];
        for (position, block_number) in self.blocks.iter().enumerate() {
            changes.clear();
            for (kept, start) in self.per_cf.iter().zip(starts.iter_mut()) {
                let Some(&(end, count)) = kept.blocks.get(position) else {
                    return Err(StoreError::Custom(format!(
                        "a bulk archive write staged no changed keys for block {block_number}"
                    )));
                };
                changes.push_encoded(count, kept.changes.get(*start..end).unwrap_or_default());
                *start = end;
            }
            record(*block_number, changes.finish())?;
        }
        Ok(())
    }
}

/// Stages the entries `layers` give `job`'s column family into its arena, as
/// [`RocksDbArchiveStore::stage_layers`] stages them, a sparse archive's trie keys only at
/// their first change in their checkpoint interval (`stride`), and returns what it kept.
fn stage_history_cf(
    job: HistoryJob<'_>,
    layers: &[ArchiveCommitLayerRef<'_>],
    stride: u64,
    schema: HistorySchema,
) -> Result<KeptKeys, StoreError> {
    let HistoryJob {
        cf,
        mut arena,
        mut touched,
    } = job;
    let mut key_buffer = [0u8; MAX_HISTORY_KEY_LEN];
    let mut value_buffer = Vec::new();
    let mut kept = KeptKeys {
        blocks: Vec::with_capacity(layers.len()),
        ..KeptKeys::default()
    };
    // Without first-touch sets every change is kept, so its room is known up front: each key
    // with its column family and length, sized as `encode_changes` sizes them. A sparse
    // archive's trie keeps only some of its changes, and grows as it goes.
    if touched.is_none() {
        let changes_len = layers
            .iter()
            .flat_map(|layer| history_diff(cf, layer))
            .map(|(on_disk_key, _)| on_disk_key.len() + 3)
            .fold(0usize, usize::saturating_add);
        kept.changes.reserve_exact(changes_len);
    }
    for layer in layers {
        let block_number = layer.block_number;
        if let Some(touched) = touched.as_mut() {
            touched.enter(block_number, stride);
        }
        let diff = history_diff(cf, layer);
        let mut count = 0u64;
        for (on_disk_key, previous) in diff {
            if let Some(touched) = touched.as_mut()
                && !touched.first(on_disk_key)
            {
                kept.skipped = kept.skipped.saturating_add(1);
                continue;
            }
            // Straight from the on-disk key into the key buffer, packed in a layout 2
            // archive: no other copy of the key is made.
            let key_len = schema.write_key(cf, &mut key_buffer, on_disk_key, block_number)?;
            write_history_value_for(cf, &mut value_buffer, previous.as_deref());
            arena.put(&key_buffer[..key_len], &value_buffer)?;
            encode_change(&mut kept.changes, cf, on_disk_key);
            count = count.saturating_add(1);
        }
        kept.written = kept.written.saturating_add(count);
        kept.blocks.push((kept.changes.len(), count));
    }
    Ok(kept)
}

/// The changes `layer` gives history column family `cf`: each on-disk key with its value
/// before the block.
fn history_diff<'a>(
    cf: HistoryCf,
    layer: &ArchiveCommitLayerRef<'a>,
) -> &'a [(Vec<u8>, Option<Vec<u8>>)] {
    match cf {
        HistoryCf::AccountFlat => layer.account_flat_diff,
        HistoryCf::StorageFlat => layer.storage_flat_diff,
        HistoryCf::AccountTrie => layer.account_trie_diff,
        HistoryCf::StorageTrie => layer.storage_trie_diff,
    }
}

/// Runs `jobs` at once, each on a thread of its own and one on this one (all on this one when
/// no thread can be started), and returns what each kept, in job order.
fn run_history_jobs(
    jobs: Vec<HistoryJob<'_>>,
    layers: &[ArchiveCommitLayerRef<'_>],
    stride: u64,
    schema: HistorySchema,
) -> Result<Vec<KeptKeys>, StoreError> {
    let count = jobs.len();
    let queue = Mutex::new(jobs.into_iter().enumerate().collect::<Vec<_>>());
    let results: Vec<Mutex<Option<Result<KeptKeys, StoreError>>>> =
        (0..count).map(|_| Mutex::new(None)).collect();
    let work = || {
        loop {
            let next = queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop();
            let Some((position, job)) = next else {
                break;
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                stage_history_cf(job, layers, stride, schema)
            }))
            .unwrap_or_else(|_| {
                Err(StoreError::Custom(
                    "staging a bulk archive write's history panicked".to_string(),
                ))
            });
            if let Some(slot) = results.get(position) {
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
            }
        }
    };
    std::thread::scope(|scope| {
        for index in 1..count {
            if let Err(error) = std::thread::Builder::new()
                .name(format!("archive-stage-{index}"))
                .spawn_scoped(scope, work)
            {
                warn!(
                    %error,
                    "could not start a thread to stage a bulk archive write, staging on fewer"
                );
                break;
            }
        }
        work();
    });
    results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .unwrap_or_else(|| {
                    Err(StoreError::Custom(
                        "a bulk archive write's history was not staged".to_string(),
                    ))
                })
        })
        .collect()
}

/// Archive backend kept in a dedicated RocksDB instance, so its writes, compactions and
/// cache never compete with the main database's, and its layout is versioned on its own.
pub struct RocksDbArchiveStore {
    db: Arc<DB>,
    /// Immutable read-only historical archive segments mounted beneath `db` (empty for a
    /// monolithic archive). Ordered ascending by block range and validated fail-closed on open.
    segments: Vec<crate::segments::MountedSegment>,
    mode: ArchiveMode,
    /// How the archive's history keys are laid out, as its metadata records.
    schema: HistorySchema,
    bounds: RwLock<Bounds>,
    /// Serializes writers; readers pin snapshots and never take it.
    writer: Mutex<()>,
    /// Whether writes wait for the WAL to reach disk.
    sync_writes: AtomicBool,
    /// Set by `on_after_commit` for a staged reorg whose main commit has landed, until the
    /// reorg is applied: if applying it failed, the next write applies it first.
    reorg_committed: AtomicBool,
    /// Most changed-keys records one commit drops ([`MAX_CHANGES_PRUNE_PER_COMMIT`]).
    changes_prune_limit: u64,
    /// The block cache every column family shares, kept to build the options bulk writes
    /// make their files with.
    cache: Cache,
    /// Blocks between two checkpoints ([`ArchiveMode::Sparse`]; unused otherwise).
    stride: u64,
    /// The trie keys the checkpoint interval being written has recorded
    /// ([`ArchiveMode::Sparse`]); `None` when they must be rebuilt from the archive first.
    first_touch: Mutex<Option<FirstTouch>>,
    /// The account tries a sparse archive rebuilt lately, shared by its views.
    overlay_cache: Arc<OverlayCache>,
    /// Bounded cross-request read cache for native sparse Merkle shards, buckets, and storage
    /// tries on EthrexDB v6.
    native_merkle_cache: Arc<NativeMerkleReadCache>,
    /// Whether large commits are written as ingested SST files ([`crate::bulk`]).
    bulk_ingest: AtomicBool,
    /// The first and last block of the rollback file ([`crate::rollback`]), mirrored from
    /// its trailer; `None` while there is none.
    rollback_range: Mutex<Option<(BlockNumber, BlockNumber)>>,
}

impl fmt::Debug for RocksDbArchiveStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RocksDbArchiveStore")
            .field("path", &self.db.path())
            .field("mode", &self.mode)
            .field("schema", &self.schema)
            .field("bounds", &self.bounds.read().ok().map(|bounds| *bounds))
            .finish_non_exhaustive()
    }
}

impl RocksDbArchiveStore {
    /// Opens (or creates) an archive at `path` with a block cache sized to the host's
    /// memory ([`archive_block_cache_size`]).
    pub fn open(path: impl AsRef<Path>, mode: ArchiveMode) -> Result<Self, StoreError> {
        Self::open_with_cache(path, mode, archive_block_cache_size())
    }

    /// Opens (or creates) an archive at `path`, with a block cache of `block_cache_size`
    /// bytes. An existing archive must have been created with the same `mode` and layout
    /// version.
    pub fn open_with_cache(
        path: impl AsRef<Path>,
        mode: ArchiveMode,
        block_cache_size: usize,
    ) -> Result<Self, StoreError> {
        Self::open_inner(path.as_ref(), Some(mode), block_cache_size, None, None)
    }

    /// Like [`Self::open_with_cache`], with the checkpoint stride of an
    /// [`ArchiveMode::Sparse`] archive: the one a new archive is created with
    /// ([`DEFAULT_TRIE_CHECKPOINT_STRIDE`] when `None`), and the one an existing archive must
    /// have been created with when set. Refused for the other modes, and when zero.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        mode: ArchiveMode,
        block_cache_size: usize,
        trie_stride: Option<u64>,
    ) -> Result<Self, StoreError> {
        Self::open_inner(
            path.as_ref(),
            Some(mode),
            block_cache_size,
            trie_stride,
            None,
        )
    }

    /// Like [`Self::open_with_options`], in the history key layout `schema`: a new archive
    /// is created in it, and an existing one must have been. New archives otherwise take
    /// [`HistorySchema::CURRENT`]; this is for tooling and tests that build an archive in an
    /// older layout, such as one an era of older archives merges into.
    pub fn open_with_schema(
        path: impl AsRef<Path>,
        mode: ArchiveMode,
        block_cache_size: usize,
        trie_stride: Option<u64>,
        schema: HistorySchema,
    ) -> Result<Self, StoreError> {
        Self::open_inner(
            path.as_ref(),
            Some(mode),
            block_cache_size,
            trie_stride,
            Some(schema),
        )
    }

    /// Opens the archive that already exists at `path`, in the mode it was created in, for
    /// tooling that inspects an archive without knowing its mode. Creates nothing: fails when
    /// `path` holds no archive.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_inner(path.as_ref(), None, archive_block_cache_size(), None, None)
    }

    /// The history key layout recorded in the archive at `path`, read before the archive is
    /// opened for writing, whose history column families' prefix extractors depend on it:
    /// the stored one for an existing archive, `None` for a directory that holds none yet.
    /// Opens the metadata column family alone, read-only, and closes it before returning.
    fn stored_schema(path: &Path) -> Result<Option<HistorySchema>, StoreError> {
        if !path.join("CURRENT").is_file() {
            return Ok(None);
        }
        let options = Options::default();
        let column_families = DB::list_cf(&options, path).map_err(rocksdb_error)?;
        if !column_families.iter().any(|name| name == ARCHIVE_META) {
            return Ok(None);
        }
        let db = DB::open_cf_for_read_only(&options, path, [ARCHIVE_META], false)
            .map_err(rocksdb_error)?;
        let meta = column_family(&db, ARCHIVE_META)?;
        let Some(bytes) = db.get_cf(meta, SCHEMA_VERSION_KEY).map_err(rocksdb_error)? else {
            return Ok(None);
        };
        let version = decode_be8(&bytes, "schema version")?;
        HistorySchema::from_version(version)
            .map(Some)
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "the archive at {} has layout version {version}, this binary reads versions \
                 {} and {}",
                    path.display(),
                    HistorySchema::V1.version(),
                    HistorySchema::V2.version()
                ))
            })
    }

    /// Opens the archive at `path`. With `requested` set, creates it when missing and
    /// requires an existing one to be in that mode; without, requires an existing archive.
    /// `requested_stride` is the sparse checkpoint stride (see [`Self::open_with_options`]),
    /// `requested_schema` the history key layout (see [`Self::open_with_schema`]).
    ///
    /// The layout is settled before the column families are opened, since their prefix
    /// extractors are its own: an existing archive's is read from its metadata first (see
    /// [`Self::stored_schema`]), and a new archive takes the requested one, or
    /// [`HistorySchema::CURRENT`].
    fn open_inner(
        path: &Path,
        requested: Option<ArchiveMode>,
        block_cache_size: usize,
        requested_stride: Option<u64>,
        requested_schema: Option<HistorySchema>,
    ) -> Result<Self, StoreError> {
        if requested_stride == Some(0) {
            return Err(StoreError::Custom(
                "the archive's trie checkpoint stride must be at least 1".to_string(),
            ));
        }
        if requested_stride.is_some() && requested != Some(ArchiveMode::Sparse) {
            return Err(StoreError::Custom(
                "a trie checkpoint stride applies to sparse archives only".to_string(),
            ));
        }
        let schema = match (Self::stored_schema(path)?, requested_schema) {
            (Some(stored), Some(requested)) if stored != requested => {
                return Err(StoreError::Custom(format!(
                    "the archive at {} has layout version {}, not the requested {}",
                    path.display(),
                    stored.version(),
                    requested.version()
                )));
            }
            (Some(stored), _) => stored,
            (None, requested) => requested.unwrap_or(HistorySchema::CURRENT),
        };
        // A clock cache takes concurrent reads without the LRU cache's shard locks, which the
        // readers of history and their compactions would otherwise contend on.
        let cache = Cache::new_hyper_clock_cache(block_cache_size, 0);
        let mut db_options = Options::default();
        db_options.create_if_missing(requested.is_some());
        db_options.create_missing_column_families(requested.is_some());
        let cpus = ethrex_common::utils::effective_fast_cpus();
        // Cap archive background jobs so compactions do not contend with execution, warmers,
        // and the main database's own compaction pool (at most 4 jobs) on the shared L3
        // cache: at most 8 between the two databases, 4 here on 16 fast cores. The lower
        // level-0 triggers and a fast bottommost Zstd level keep the history column families'
        // compaction debt in check with fewer threads.
        db_options.set_max_background_jobs((cpus / 4).clamp(2, 4) as i32);
        db_options.set_max_subcompactions(MAX_SUBCOMPACTIONS);
        // Every file stays open: index and filter blocks live in the block cache
        // (`column_family_options`), so open files do not pin memory of their own.
        db_options.set_max_open_files(-1);
        db_options.set_db_write_buffer_size(DB_WRITE_BUFFER_SIZE);
        db_options.set_allow_concurrent_memtable_write(true);
        db_options.set_enable_pipelined_write(true);
        db_options.set_bytes_per_sync(BYTES_PER_SYNC);
        db_options.set_wal_bytes_per_sync(BYTES_PER_SYNC);
        db_options.set_compaction_readahead_size(COMPACTION_READAHEAD_SIZE);
        db_options.set_use_direct_io_for_flush_and_compaction(direct_compaction(
            path,
            requested.is_some(),
        ));

        let existing_cfs = if path.join("CURRENT").is_file() {
            DB::list_cf(&Options::default(), path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut cf_names: Vec<&str> = HISTORY_COLUMN_FAMILIES
            .iter()
            .copied()
            .chain([BLOCK_REVERSE_INDEX, ARCHIVE_META])
            .collect();
        for name in NATIVE_MERKLE_CFS {
            if requested.is_some() || existing_cfs.iter().any(|existing| existing == name) {
                cf_names.push(name);
            }
        }
        let descriptors = cf_names.into_iter().map(|name| {
            ColumnFamilyDescriptor::new(name, column_family_options(&cache, name, schema))
        });
        let db = DB::open_cf_descriptors(&db_options, path, descriptors).map_err(rocksdb_error)?;

        let meta = column_family(&db, ARCHIVE_META)?;
        let stored_version = db.get_cf(meta, SCHEMA_VERSION_KEY).map_err(rocksdb_error)?;
        let stored_mode = db.get_cf(meta, ARCHIVE_MODE_KEY).map_err(rocksdb_error)?;
        let stored_stride = db
            .get_cf(meta, TRIE_CHECKPOINT_STRIDE_KEY)
            .map_err(rocksdb_error)?;
        let (mode, stride) = match (stored_version, stored_mode) {
            (None, None) => {
                let Some(mode) = requested else {
                    return Err(StoreError::Custom(format!(
                        "{} holds no archive",
                        path.display()
                    )));
                };
                // A new archive: its markers land together, durably.
                let stride = requested_stride.unwrap_or(DEFAULT_TRIE_CHECKPOINT_STRIDE);
                let mut batch = WriteBatch::default();
                batch.put_cf(meta, SCHEMA_VERSION_KEY, schema.version().to_be_bytes());
                batch.put_cf(meta, ARCHIVE_MODE_KEY, [mode.to_byte()]);
                if mode == ArchiveMode::Sparse {
                    batch.put_cf(meta, TRIE_CHECKPOINT_STRIDE_KEY, stride.to_be_bytes());
                }
                let mut options = WriteOptions::default();
                options.set_sync(true);
                db.write_opt(batch, &options).map_err(rocksdb_error)?;
                (mode, stride)
            }
            (Some(version), Some(stored_mode)) => {
                // The layout the column families were opened in is the one read before; a
                // version that changed since means another process wrote the metadata.
                let version = decode_be8(&version, "schema version")?;
                if version != schema.version() {
                    return Err(StoreError::Custom(format!(
                        "the archive at {} has layout version {version}, opened as version {}",
                        path.display(),
                        schema.version()
                    )));
                }
                let stored = match stored_mode.as_slice() {
                    [byte] => ArchiveMode::from_byte(*byte)?,
                    _ => {
                        return Err(StoreError::Custom(
                            "archive mode metadata is malformed".to_string(),
                        ));
                    }
                };
                // Switching modes would leave a stretch of blocks without the trie history
                // the other mode expects.
                if let Some(mode) = requested
                    && stored != mode
                {
                    return Err(StoreError::Custom(format!(
                        "the archive at {} was created in {stored} mode and cannot be opened \
                         in {mode} mode",
                        path.display()
                    )));
                }
                // Checkpoints are where trie history is complete: another stride would look
                // for checkpoints the archive never kept.
                let stride = match (stored, stored_stride) {
                    (ArchiveMode::Sparse, Some(bytes)) => {
                        let stride = decode_be8(&bytes, "trie checkpoint stride")?;
                        if stride == 0 {
                            return Err(StoreError::Custom(
                                "the archive's trie checkpoint stride is zero".to_string(),
                            ));
                        }
                        if let Some(requested) = requested_stride
                            && requested != stride
                        {
                            return Err(StoreError::Custom(format!(
                                "the archive at {} was created with a trie checkpoint stride \
                                 of {stride} blocks and cannot be opened with {requested}",
                                path.display()
                            )));
                        }
                        stride
                    }
                    (ArchiveMode::Sparse, None) => {
                        return Err(StoreError::Custom(format!(
                            "the sparse archive at {} has no trie checkpoint stride recorded",
                            path.display()
                        )));
                    }
                    _ => DEFAULT_TRIE_CHECKPOINT_STRIDE,
                };
                (stored, stride)
            }
            _ => {
                return Err(StoreError::Custom(format!(
                    "the archive at {} has incomplete metadata",
                    path.display()
                )));
            }
        };

        let read_block = |key: &[u8], what: &str| -> Result<Option<BlockNumber>, StoreError> {
            db.get_cf(meta, key)
                .map_err(rocksdb_error)?
                .map(|bytes| decode_be8(&bytes, what))
                .transpose()
        };
        let bounds = Bounds {
            lowest: read_block(LOWEST_BLOCK_KEY, "lowest block")?,
            highest: read_block(HIGHEST_BLOCK_KEY, "highest block")?,
            changes_pruned_upto: read_block(CHANGES_PRUNED_UPTO_KEY, "changes pruned upto")?,
            flat_changes_coalesced_upto: read_block(
                FLAT_CHANGES_COALESCED_UPTO_KEY,
                "flat changes coalesced upto",
            )?,
        };
        let pivot_base = db
            .get_cf(meta, PIVOT_BASE_KEY)
            .map_err(rocksdb_error)?
            .map(|bytes| ArchivePivotBase::decode(&bytes))
            .transpose()?;
        let segments = crate::segments::open_mounted_segments(
            path,
            mode,
            schema,
            stride,
            bounds.lowest,
            bounds.highest,
            pivot_base,
            &cache,
        )?;
        let effective_lowest = segments.first().map(|s| s.start_block).or(bounds.lowest);
        info!(
            path = %path.display(),
            %mode,
            layout_version = schema.version(),
            trie_stride = ?(mode == ArchiveMode::Sparse).then_some(stride),
            lowest = ?effective_lowest,
            tip_lowest = ?bounds.lowest,
            highest = ?bounds.highest,
            mounted_segments = segments.len(),
            changes_pruned_upto = ?bounds.changes_pruned_upto,
            flat_changes_coalesced_upto = ?bounds.flat_changes_coalesced_upto,
            "opened archive"
        );
        // A rollback file whose write was cut short never replaced the one in place.
        rollback::remove_temporary(path)?;
        let store = Self {
            db: Arc::new(db),
            segments,
            mode,
            schema,
            bounds: RwLock::new(bounds),
            writer: Mutex::new(()),
            sync_writes: AtomicBool::new(true),
            reorg_committed: AtomicBool::new(false),
            changes_prune_limit: MAX_CHANGES_PRUNE_PER_COMMIT,
            cache,
            stride,
            first_touch: Mutex::new(None),
            overlay_cache: Arc::new(OverlayCache::default()),
            native_merkle_cache: Arc::new(NativeMerkleReadCache::default()),
            bulk_ingest: AtomicBool::new(false),
            rollback_range: Mutex::new(None),
        };
        let committed_rollback = store.read_rollback_meta()?;
        rollback::prune_except(path, committed_rollback.as_ref())?;
        *store.rollback_range.lock().map_err(lock_error)? = match committed_rollback {
            Some(meta) => Some(meta.range()),
            None => rollback::read_range(path)?,
        };
        // A bulk write cut short by a crash goes first, and so do the files it left.
        store.recover_bulk_ingest()?;
        bulk::remove_dir(&bulk::ingest_dir(path))?;
        Ok(store)
    }

    /// The mode the archive keeps history in.
    pub fn mode(&self) -> ArchiveMode {
        self.mode
    }

    /// How the archive's history keys are laid out, fixed when it was created.
    pub fn schema(&self) -> HistorySchema {
        self.schema
    }

    /// The blocks between two checkpoints of an [`ArchiveMode::Sparse`] archive; `None` for
    /// the other modes.
    pub fn trie_stride(&self) -> Option<u64> {
        (self.mode == ArchiveMode::Sparse).then_some(self.stride)
    }

    /// Whether commits of at least [`BULK_INGEST_MIN_ENTRIES`] entries that roll nothing
    /// back are written as SST files and ingested, instead of through the WAL (see
    /// [`crate::bulk`]). Off by default; bulk imports turn it on.
    pub fn set_bulk_ingest(&self, enabled: bool) {
        self.bulk_ingest.store(enabled, Ordering::Release);
    }

    /// The highest block whose changed-keys record the archive has dropped, along with
    /// every one below it, or `None` while it has dropped none. The record lists the history
    /// entries a block wrote and is read only to roll the block back, which no deep reorg
    /// and no restart can ask for once the block is at or below both the disk edge and the
    /// last block no deep reorg can unwind; so blocks up to this one still serve every read
    /// but can no longer be rolled back.
    pub fn changes_pruned_upto(&self) -> Result<Option<BlockNumber>, StoreError> {
        Ok(self.bounds()?.changes_pruned_upto)
    }

    /// Whether every write waits for the archive's WAL to reach disk (the default). A bulk
    /// import that checkpoints on its own may turn it off and sync per checkpoint; a crash
    /// can then lose the latest unsynced blocks, which the next start rolls the main
    /// database's view back over only if the main database lost them too.
    pub fn set_sync_writes(&self, sync: bool) {
        self.sync_writes.store(sync, Ordering::Release);
    }

    /// Flushes every column family's memtable and compacts all of it down to the bottommost
    /// level. A maintenance operation, for tests and tooling.
    pub fn flush_and_compact(&self) -> Result<(), StoreError> {
        for name in HISTORY_COLUMN_FAMILIES
            .iter()
            .chain([BLOCK_REVERSE_INDEX, ARCHIVE_META].iter())
            .chain(NATIVE_MERKLE_CFS.iter())
        {
            let Ok(cf) = self.cf(name) else {
                continue;
            };
            self.db.flush_cf(cf).map_err(rocksdb_error)?;
            self.db.compact_range_cf(cf, None::<&[u8]>, None::<&[u8]>);
        }
        Ok(())
    }

    /// Mounted read-only historical archive segments beneath the writable tip DB.
    pub fn mounted_segments(&self) -> &[crate::segments::MountedSegment] {
        &self.segments
    }

    /// Fails if segments are mounted. They are read-only and meet the blocks of the writable
    /// database at its lowest one, so blocks put below that one would leave an archive that does
    /// not open again, and copying that database alone would lose theirs.
    pub fn require_no_segments(&self) -> Result<(), StoreError> {
        let (Some(first), Some(last)) = (self.segments.first(), self.segments.last()) else {
            return Ok(());
        };
        Err(StoreError::Custom(format!(
            "the archive at {} has {} mounted read-only segments with blocks {}..={}; only archives without segments can be joined or merged",
            self.db.path().display(),
            self.segments.len(),
            first.start_block,
            last.end_block
        )))
    }

    /// Pins a consistent snapshot across mounted historical segments and the writable tip DB.
    pub(crate) fn pinned_snapshot(&self) -> ArchiveSnapshot {
        let tip_lowest = self.bounds().ok().and_then(|b| b.lowest);
        ArchiveSnapshot::with_segments(&self.db, &self.segments, tip_lowest)
    }

    /// Size of each column family: bytes in SST files on disk, bytes in memtables not yet
    /// flushed, and RocksDB's estimate of its key count (summed across mounted segments + tip).
    pub fn column_family_sizes(&self) -> Result<Vec<ColumnFamilySize>, StoreError> {
        let property = |db: &DB, cf: &ColumnFamily, name: &str| -> Result<u64, StoreError> {
            Ok(db
                .property_int_value_cf(cf, name)
                .map_err(rocksdb_error)?
                .unwrap_or_default())
        };
        let mut sizes = Vec::new();
        for name in HISTORY_COLUMN_FAMILIES
            .iter()
            .chain([BLOCK_REVERSE_INDEX, ARCHIVE_META].iter())
            .chain(NATIVE_MERKLE_CFS.iter())
        {
            let Ok(cf) = self.cf(name) else {
                continue;
            };
            let mut sst_bytes = property(&self.db, cf, "rocksdb.total-sst-files-size")?;
            let mut memtable_bytes = property(&self.db, cf, "rocksdb.cur-size-all-mem-tables")?;
            let mut estimated_keys = property(&self.db, cf, "rocksdb.estimate-num-keys")?;
            for seg in &self.segments {
                if let Ok(seg_cf) = column_family(&seg.db, name) {
                    sst_bytes = sst_bytes.saturating_add(property(
                        &seg.db,
                        seg_cf,
                        "rocksdb.total-sst-files-size",
                    )?);
                    memtable_bytes = memtable_bytes.saturating_add(property(
                        &seg.db,
                        seg_cf,
                        "rocksdb.cur-size-all-mem-tables",
                    )?);
                    estimated_keys = estimated_keys.saturating_add(property(
                        &seg.db,
                        seg_cf,
                        "rocksdb.estimate-num-keys",
                    )?);
                }
            }
            sizes.push(ColumnFamilySize {
                name,
                sst_bytes,
                memtable_bytes,
                estimated_keys,
            });
        }
        Ok(sizes)
    }

    /// Bytes the archive holds on disk and in memtables, over every column family.
    pub fn disk_size(&self) -> Result<u64, StoreError> {
        Ok(self
            .column_family_sizes()?
            .iter()
            .map(|size| size.sst_bytes + size.memtable_bytes)
            .sum())
    }

    /// Samples the blocks the archive covers and its RocksDB properties into its Prometheus
    /// gauges (see [`crate::metrics`]): cheap metadata reads, which the node repeats every
    /// few seconds while metrics are on. The properties are those the main database's
    /// metrics read. The block cache ones are read through an archive column family: they
    /// report the cache of the column family asked, every archive one shares the cache
    /// `open_inner` creates, and the default column family has a cache of its own.
    pub fn record_db_metrics(&self) -> Result<(), StoreError> {
        let property = |db: &DB, cf: &ColumnFamily, name: &str| -> Result<u64, StoreError> {
            Ok(db
                .property_int_value_cf(cf, name)
                .map_err(rocksdb_error)?
                .unwrap_or_default())
        };
        let mut column_families = Vec::new();
        for name in HISTORY_COLUMN_FAMILIES
            .iter()
            .chain([BLOCK_REVERSE_INDEX, ARCHIVE_META].iter())
            .chain(NATIVE_MERKLE_CFS.iter())
        {
            let Ok(cf) = self.cf(name) else {
                continue;
            };
            let mut num_files = 0u64;
            for level in 0..NUM_LEVELS {
                num_files = num_files.saturating_add(property(
                    &self.db,
                    cf,
                    &format!("rocksdb.num-files-at-level{level}"),
                )?);
            }
            let mut live_sst_bytes = property(&self.db, cf, "rocksdb.live-sst-files-size")?;
            let mut total_sst_bytes = property(&self.db, cf, "rocksdb.total-sst-files-size")?;
            let mut live_data_bytes = property(&self.db, cf, "rocksdb.estimate-live-data-size")?;
            let mut num_keys = property(&self.db, cf, "rocksdb.estimate-num-keys")?;
            let pending_compaction_bytes =
                property(&self.db, cf, "rocksdb.estimate-pending-compaction-bytes")?;
            let memtable_bytes = property(&self.db, cf, "rocksdb.size-all-mem-tables")?;
            for seg in &self.segments {
                if let Ok(seg_cf) = column_family(&seg.db, name) {
                    live_sst_bytes = live_sst_bytes.saturating_add(property(
                        &seg.db,
                        seg_cf,
                        "rocksdb.live-sst-files-size",
                    )?);
                    total_sst_bytes = total_sst_bytes.saturating_add(property(
                        &seg.db,
                        seg_cf,
                        "rocksdb.total-sst-files-size",
                    )?);
                    live_data_bytes = live_data_bytes.saturating_add(property(
                        &seg.db,
                        seg_cf,
                        "rocksdb.estimate-live-data-size",
                    )?);
                    num_keys = num_keys.saturating_add(property(
                        &seg.db,
                        seg_cf,
                        "rocksdb.estimate-num-keys",
                    )?);
                    for level in 0..NUM_LEVELS {
                        num_files = num_files.saturating_add(property(
                            &seg.db,
                            seg_cf,
                            &format!("rocksdb.num-files-at-level{level}"),
                        )?);
                    }
                }
            }
            column_families.push(ColumnFamilySample {
                name,
                live_sst_bytes,
                total_sst_bytes,
                live_data_bytes,
                num_keys,
                num_files,
                pending_compaction_bytes,
                memtable_bytes,
            });
        }
        let shared_cache = self.cf(ACCOUNT_FLAT_HISTORY)?;
        let bounds = self.bounds()?;
        let effective_lowest = self
            .segments
            .first()
            .map(|s| s.start_block)
            .or(bounds.lowest);
        let pivot_block = if self.segments.first().is_some_and(|s| s.start_block == 0) {
            None
        } else {
            self.pivot_base()?.map(|pivot| pivot.block_number)
        };
        metrics::record_sample(&ArchiveSample {
            mode: self.mode,
            lowest_block: effective_lowest,
            highest_block: bounds.highest,
            pivot_block,
            column_families,
            block_cache_usage_bytes: property(&self.db, shared_cache, "rocksdb.block-cache-usage")?,
            block_cache_capacity_bytes: property(
                &self.db,
                shared_cache,
                "rocksdb.block-cache-capacity",
            )?,
            block_cache_pinned_bytes: property(
                &self.db,
                shared_cache,
                "rocksdb.block-cache-pinned-usage",
            )?,
            running_compactions: self
                .db
                .property_int_value("rocksdb.num-running-compactions")
                .map_err(rocksdb_error)?
                .unwrap_or_default(),
        });
        Ok(())
    }

    /// Returns `(shard_hits, bucket_hits, storage_hits)` served from the shared native sparse
    /// Merkle read cache.
    pub fn native_merkle_cache_hits(&self) -> (u64, u64, u64) {
        self.native_merkle_cache.hits()
    }

    fn bounds(&self) -> Result<Bounds, StoreError> {
        Ok(*self.bounds.read().map_err(lock_error)?)
    }

    fn cf(&self, name: &str) -> Result<&ColumnFamily, StoreError> {
        column_family(&self.db, name)
    }

    fn read_rollback_meta(&self) -> Result<Option<RollbackFileMeta>, StoreError> {
        self.db
            .get_cf(self.cf(ARCHIVE_META)?, ROLLBACK_META_KEY)
            .map_err(rocksdb_error)?
            .map(|bytes| RollbackFileMeta::decode(&bytes))
            .transpose()
    }

    fn read_pending(&self) -> Result<Option<PendingReorg>, StoreError> {
        self.db
            .get_cf(self.cf(ARCHIVE_META)?, PENDING_REORG_KEY)
            .map_err(rocksdb_error)?
            .map(|bytes| PendingReorg::decode(&bytes))
            .transpose()
    }

    /// Stages the removal of every archived block at or above `from` (its history entries
    /// and index records) and moves `bounds` down to the highest archived block left below
    /// `from`. Refuses when a block at or above `from` had its changed-keys record dropped:
    /// its history entries could no longer be found.
    fn stage_rollback_from(
        &self,
        batch: &mut WriteBatch,
        bounds: &mut Bounds,
        from: BlockNumber,
        write: &mut ArchiveWrite,
    ) -> Result<(), StoreError> {
        if let Some(pivot) = self.pivot_base()?
            && from <= pivot.block_number
        {
            return Err(StoreError::Custom(format!(
                "the archive cannot roll back to block {from}: active verified SnapSync pivot base \
                 is anchored at block {} ({:#x})",
                pivot.block_number, pivot.block_hash
            )));
        }
        if let Some(pruned) = bounds.changes_pruned_upto
            && from <= pruned
        {
            return Err(StoreError::Custom(format!(
                "the archive cannot roll back to block {from}: the changed-keys records of \
                 the blocks up to {pruned} were dropped as irreversible, so the history they \
                 wrote can no longer be found"
            )));
        }
        // The blocks of a commit no deep reorg can unwind have their changed-keys records in
        // the rollback file. When `ARCHIVE_META` commits `ROLLBACK_META_KEY` covering `>= from`,
        // verify exact file presence, block range, and full Keccak-256 digest before rolling back
        // so a missing or bit-flipped rollback file fails closed instead of leaving stale rows.
        let committed_meta = self.read_rollback_meta()?;
        let records_opt = if let Some(meta) = committed_meta {
            if meta.last >= from {
                rollback::read_verified(self.db.path(), Some(&meta))?
            } else {
                None
            }
        } else if self.rollback_range()?.is_some_and(|(_, last)| last >= from) {
            rollback::read(self.db.path())?
        } else {
            None
        };
        if let Some(records) = records_opt {
            for (block_number, record) in records.blocks.iter().filter(|(n, _)| *n >= from) {
                for change in decode_changes(record)? {
                    let (cf, on_disk_key) = change?;
                    batch.delete_cf(
                        self.cf(history_cf_name(cf))?,
                        self.schema.encode_key(cf, on_disk_key, *block_number)?,
                    );
                }
                write.truncates = true;
            }
        }
        if committed_meta.is_some_and(|meta| meta.first >= from) {
            batch.delete_cf(self.cf(ARCHIVE_META)?, ROLLBACK_META_KEY);
        }
        let index = self.cf(BLOCK_REVERSE_INDEX)?;
        let mut iterator = self.db.raw_iterator_cf(index);
        iterator.seek(index_key(from, HEADER_TAG));
        while iterator.valid() {
            let (Some(key), Some(value)) = (iterator.key(), iterator.value()) else {
                break;
            };
            let (block_number, tag) = decode_index_key(key)?;
            if tag == CHANGES_TAG {
                for change in decode_changes(value)? {
                    let (cf, on_disk_key) = change?;
                    batch.delete_cf(
                        self.cf(history_cf_name(cf))?,
                        self.schema.encode_key(cf, on_disk_key, block_number)?,
                    );
                }
            }
            batch.delete_cf(index, key);
            write.truncates = true;
            iterator.next();
        }
        iterator.status().map_err(rocksdb_error)?;

        // Roll back any native sparse Merkle commitments at or above `from` atomically in the
        // same WriteBatch. Every native commitment CF is keyed by big-endian block number first.
        self.stage_native_merkle_rollback(batch, from, write)?;

        // The last record at or below `below`'s last possible one, the flat changes record:
        // whichever records of that block are left name the same block.
        let remaining = match from.checked_sub(1) {
            None => None,
            Some(below) => {
                let mut iterator = self.db.raw_iterator_cf(index);
                iterator.seek_for_prev(index_key(below, FLAT_CHANGES_TAG));
                let remaining = match iterator.key() {
                    Some(key) if iterator.valid() => Some(decode_index_key(key)?.0),
                    _ => None,
                };
                iterator.status().map_err(rocksdb_error)?;
                remaining
            }
        };
        bounds.highest = remaining;
        // Below `from` already; this only keeps it from passing the blocks left.
        bounds.changes_pruned_upto = bounds
            .changes_pruned_upto
            .and_then(|pruned| remaining.map(|highest| pruned.min(highest)));
        // Below `changes_pruned_upto`, so below `from`, as the refusal above keeps it. Were a
        // rollback to reach a merged chunk, the chunk is merged again once the blocks archived
        // there again are past the lines: the cursor goes back to the end of the chunk before
        // the one holding `from`.
        let chunk_size = flat_changes_chunk_size(self.stride).max(1);
        bounds.flat_changes_coalesced_upto = bounds.flat_changes_coalesced_upto.and_then(|done| {
            if done < from {
                Some(done)
            } else {
                (from / chunk_size)
                    .checked_mul(chunk_size)
                    .and_then(|start| start.checked_sub(1))
            }
        });
        Ok(())
    }

    /// The most entries staging `layers` writes: every flat diff entry, every trie diff
    /// entry this mode keeps (a sparse archive skips some), and up to three index records per
    /// block.
    fn staged_entries(&self, layers: &[ArchiveCommitLayerRef<'_>]) -> usize {
        let keeps_tries = self.mode != ArchiveMode::Plain;
        layers
            .iter()
            .map(|layer| {
                let tries = if keeps_tries {
                    layer
                        .account_trie_diff
                        .len()
                        .saturating_add(layer.storage_trie_diff.len())
                } else {
                    0
                };
                layer
                    .account_flat_diff
                    .len()
                    .saturating_add(layer.storage_flat_diff.len())
                    .saturating_add(tries)
                    .saturating_add(3)
            })
            .fold(0usize, usize::saturating_add)
    }

    /// Room a bulk write of `layers` needs per history column family, in [`history_index`]
    /// order: every diff entry this mode keeps, and the bytes of its history key and value. A
    /// sparse archive skips some trie entries, so it may get a little more room than it uses.
    fn bulk_capacities(&self, layers: &[ArchiveCommitLayerRef<'_>]) -> ([usize; 4], [usize; 4]) {
        // Plain mode keeps the flat sections only, as `stage_layers` does.
        let kept_sections = match self.mode {
            ArchiveMode::Full | ArchiveMode::Sparse => 4,
            ArchiveMode::Plain => 2,
        };
        let mut entries = [0usize; 4];
        let mut bytes = [0usize; 4];
        for layer in layers {
            let sections = [
                (HistoryCf::AccountFlat, layer.account_flat_diff),
                (HistoryCf::StorageFlat, layer.storage_flat_diff),
                (HistoryCf::AccountTrie, layer.account_trie_diff),
                (HistoryCf::StorageTrie, layer.storage_trie_diff),
            ];
            for (cf, diff) in sections.into_iter().take(kept_sections) {
                let section_bytes = diff
                    .iter()
                    .map(|(key, previous)| {
                        self.schema
                            .max_key_len(cf, key.len())
                            .saturating_add(previous.as_ref().map_or(1, |value| value.len() + 1))
                    })
                    .fold(0usize, usize::saturating_add);
                if let (Some(entries), Some(bytes)) = (
                    entries.get_mut(history_index(cf)),
                    bytes.get_mut(history_index(cf)),
                ) {
                    *entries = entries.saturating_add(diff.len());
                    *bytes = bytes.saturating_add(section_bytes);
                }
            }
        }
        (entries, bytes)
    }

    /// A sink staging into `batch`.
    fn batch_sink<'a>(&'a self, batch: &'a mut WriteBatch) -> Result<BatchSink<'a>, StoreError> {
        Ok(BatchSink {
            batch,
            history: [
                self.cf(ACCOUNT_FLAT_HISTORY)?,
                self.cf(STORAGE_FLAT_HISTORY)?,
                self.cf(ACCOUNT_TRIE_HISTORY)?,
                self.cf(STORAGE_TRIE_HISTORY)?,
            ],
            index: self.cf(BLOCK_REVERSE_INDEX)?,
        })
    }

    /// Stages `layers` (history entries and index records) into `sink` and moves `bounds`
    /// over them.
    ///
    /// A sparse archive stages a trie node only when `touched` says the checkpoint interval
    /// has not recorded it yet, and records it there; without `touched` it stages every one,
    /// which costs space only (see [`FirstTouch`]). With `stage_flat_changes` it also stages
    /// the blocks' flat changes, after everything else (see [`sparse_flat_changes_records`]):
    /// one record per block, except that the blocks at or below `chunk_upto` share one record
    /// per chunk of [`flat_changes_chunk_size`] blocks, keyed at the last of them. Those blocks
    /// must be ones no deep reorg can unwind: a rollback only ever removes them together with
    /// every other block of this commit, so it never splits a merged record. A caller that
    /// builds them beside the staging passes `false` and stages them itself.
    ///
    /// The blocks' changed-keys records go to `rollback` when given (see [`crate::rollback`]),
    /// to the index otherwise.
    #[allow(clippy::too_many_arguments)]
    fn stage_layers(
        &self,
        sink: &mut dyn LayerSink,
        bounds: &mut Bounds,
        layers: &[ArchiveCommitLayerRef<'_>],
        write: &mut ArchiveWrite,
        mut touched: Option<&mut FirstTouch>,
        chunk_upto: Option<BlockNumber>,
        mut rollback: Option<&mut RollbackWriter>,
        stage_flat_changes: bool,
    ) -> Result<(), StoreError> {
        // Plain mode keeps the flat sections only.
        let kept_sections = match self.mode {
            ArchiveMode::Full | ArchiveMode::Sparse => 4,
            ArchiveMode::Plain => 2,
        };
        // Every entry's key and value, and every block's changed-keys record, is built in
        // one of these, reused: the batch copies what it is handed.
        let mut key_buffer = [0u8; MAX_HISTORY_KEY_LEN];
        let mut value_buffer = Vec::new();
        let mut changes = ChangesWriter::default();
        for layer in layers {
            let block_number = layer.block_number;
            if let Some(touched) = touched.as_deref_mut() {
                touched.enter(block_number, self.stride);
            }
            let sections = [
                (HistoryCf::AccountFlat, layer.account_flat_diff),
                (HistoryCf::StorageFlat, layer.storage_flat_diff),
                (HistoryCf::AccountTrie, layer.account_trie_diff),
                (HistoryCf::StorageTrie, layer.storage_trie_diff),
            ];
            changes.clear();
            for (cf, diff) in sections.into_iter().take(kept_sections) {
                let first_touch_only =
                    matches!(cf, HistoryCf::AccountTrie | HistoryCf::StorageTrie);
                let mut written = 0u64;
                for (on_disk_key, previous) in diff {
                    if first_touch_only
                        && let Some(touched) = touched.as_deref_mut()
                        && !touched.first(cf, on_disk_key)
                    {
                        write.trie_entries_skipped = write.trie_entries_skipped.saturating_add(1);
                        continue;
                    }
                    // Refuses an on-disk key the layout cannot hold, as it refuses one
                    // holding layout 1's separator.
                    let key_len =
                        self.schema
                            .write_key(cf, &mut key_buffer, on_disk_key, block_number)?;
                    write_history_value_for(cf, &mut value_buffer, previous.as_deref());
                    sink.put_history(cf, &key_buffer[..key_len], &value_buffer)?;
                    changes.push(cf, on_disk_key);
                    written = written.saturating_add(1);
                }
                let entries = &mut write.entries[history_index(cf)];
                *entries = entries.saturating_add(written);
            }
            let header = BlockHeaderRecord {
                block_hash: layer.block_hash,
                parent_state_root: layer.parent_state_root,
            };
            sink.put_index(&index_key(block_number, HEADER_TAG), &header.encode())?;
            match rollback.as_deref_mut() {
                Some(rollback) => rollback.push(block_number, changes.finish())?,
                None => sink.put_index(&index_key(block_number, CHANGES_TAG), changes.finish())?,
            }
            bounds.highest = Some(block_number);
            write.layers = write.layers.saturating_add(1);
        }
        if stage_flat_changes && self.mode == ArchiveMode::Sparse {
            let chunk_size = flat_changes_chunk_size(self.stride);
            for (key, value) in sparse_flat_changes_records(layers, chunk_upto, chunk_size)? {
                sink.put_index(&key, &value)?;
            }
        }
        Ok(())
    }

    /// [`Self::stage_layers`]'s history entries for a bulk write: each history column family
    /// the archive keeps staged into its own arena of `staged`, on a thread of its own, a
    /// sparse archive's two trie column families each against its own set of `touched`.
    /// Returns the blocks' changed-keys records, built from what each kept; the index records
    /// are the caller's to stage.
    fn stage_history_bulk(
        &self,
        staged: &mut BulkWrite,
        layers: &[ArchiveCommitLayerRef<'_>],
        write: &mut ArchiveWrite,
        mut touched: Option<&mut FirstTouch>,
    ) -> Result<KeptChanges, StoreError> {
        // Plain mode keeps the flat sections only.
        let kept_sections = match self.mode {
            ArchiveMode::Full | ArchiveMode::Sparse => 4,
            ArchiveMode::Plain => 2,
        };
        let per_cf = {
            let [account_flat, storage_flat, account_trie, storage_trie] = staged.history_arenas();
            let (account_touched, storage_touched) = match touched.as_deref_mut() {
                Some(touched) => {
                    let (account, storage) = touched.parts();
                    (Some(account), Some(storage))
                }
                None => (None, None),
            };
            let jobs: Vec<HistoryJob<'_>> = [
                HistoryJob {
                    cf: HistoryCf::AccountFlat,
                    arena: account_flat,
                    touched: None,
                },
                HistoryJob {
                    cf: HistoryCf::StorageFlat,
                    arena: storage_flat,
                    touched: None,
                },
                HistoryJob {
                    cf: HistoryCf::AccountTrie,
                    arena: account_trie,
                    touched: account_touched,
                },
                HistoryJob {
                    cf: HistoryCf::StorageTrie,
                    arena: storage_trie,
                    touched: storage_touched,
                },
            ]
            .into_iter()
            .take(kept_sections)
            .collect();
            run_history_jobs(jobs, layers, self.stride, self.schema)?
        };
        // Both sets went through every block: theirs is the last block's interval.
        if let (Some(touched), Some(last)) = (touched, layers.last()) {
            touched.set_interval_of(last.block_number, self.stride);
        }
        // The jobs ran in `history_index` order, which `per_cf` keeps.
        for (position, kept) in per_cf.iter().enumerate() {
            if let Some(entries) = write.entries.get_mut(position) {
                *entries = entries.saturating_add(kept.written);
            }
            write.trie_entries_skipped = write.trie_entries_skipped.saturating_add(kept.skipped);
        }
        Ok(KeptChanges {
            blocks: layers.iter().map(|layer| layer.block_number).collect(),
            per_cf,
        })
    }

    /// Stages applying `pending`: the abandoned chain's blocks from `t` up go, the new
    /// chain's layers come in, and the staged record is cleared.
    fn stage_reorg(
        &self,
        batch: &mut WriteBatch,
        bounds: &mut Bounds,
        pending: &PendingReorg,
        write: &mut ArchiveWrite,
        touched: Option<&mut FirstTouch>,
    ) -> Result<(), StoreError> {
        if bounds.highest.is_some_and(|highest| highest >= pending.t) {
            self.stage_rollback_from(batch, bounds, pending.t, write)?;
        }
        // The first new-chain layer records every key the two chains changed above the
        // pivot with its value at the pivot, so the state from the pivot on is served even
        // when nothing older is archived.
        let pivot = pending.t.saturating_sub(1);
        bounds.lowest = Some(bounds.lowest.map_or(pivot, |lowest| lowest.min(pivot)));
        let layers: Vec<ArchiveCommitLayerRef<'_>> = pending
            .layers
            .iter()
            .map(ArchiveCommitLayerRef::from)
            .collect();
        self.stage_layers(
            &mut self.batch_sink(batch)?,
            bounds,
            &layers,
            write,
            touched,
            None,
            None,
            true,
        )?;
        batch.delete_cf(self.cf(ARCHIVE_META)?, PENDING_REORG_KEY);
        Ok(())
    }

    /// Stages dropping the changed-keys records of the archived blocks at or below `upto`,
    /// at most `changes_prune_limit` blocks past the ones already dropped, and moves
    /// `bounds.changes_pruned_upto` over them. Header records and history entries stay:
    /// reads never use a changed-keys record, only rolling its block back does.
    ///
    /// Each record is deleted by its key, with no read: blocks that changed nothing have
    /// none, and deleting a missing key costs a tombstone. The space comes back as
    /// compactions reach the files holding them.
    ///
    /// The blocks of `skip`, whose records went to the rollback file and never to the index,
    /// get no delete.
    fn stage_changes_prune(
        &self,
        batch: &mut WriteBatch,
        bounds: &mut Bounds,
        upto: BlockNumber,
        skip: Option<(BlockNumber, BlockNumber)>,
    ) -> Result<(), StoreError> {
        // The block at `lowest` itself is never archived: its state is the one the first
        // archived block's pre-images rebuild.
        let Some(start) = bounds
            .changes_pruned_upto
            .or(bounds.lowest)
            .and_then(|done| done.checked_add(1))
        else {
            return Ok(());
        };
        let Some(last_allowed) = self
            .changes_prune_limit
            .checked_sub(1)
            .map(|span| start.saturating_add(span))
        else {
            return Ok(());
        };
        let end = upto.min(last_allowed);
        if start > end {
            return Ok(());
        }
        let index = self.cf(BLOCK_REVERSE_INDEX)?;
        for block_number in start..=end {
            if skip.is_some_and(|(first, last)| (first..=last).contains(&block_number)) {
                continue;
            }
            batch.delete_cf(index, index_key(block_number, CHANGES_TAG));
        }
        bounds.changes_pruned_upto = Some(end);
        Ok(())
    }

    /// Stages merging the [`FLAT_CHANGES_TAG`] records of whole chunks of
    /// [`flat_changes_chunk_size`] blocks into one record per chunk, keyed at the last of
    /// them, and moves `bounds.flat_changes_coalesced_upto` over those chunks: the chunks
    /// from the one holding the block after it, or the one holding `bounds.lowest` while it is
    /// unset, as many as [`flat_changes_chunks_coalesced_per_commit`] allows for the chunk's
    /// size, each ending at or below both `prune_line` and `bounds.changes_pruned_upto`. A
    /// sparse archive's only; a chunk with one record or none is passed over as it is.
    ///
    /// The cursor ends a chunk when it was moved in chunks of this size, and the chunk after
    /// it comes next. An archive whose chunks grew with a wider stride's (see
    /// [`flat_changes_chunk_size`]) may hold it inside one, its smaller chunks merged up to
    /// there: that chunk is merged whole again, the records merged before included, so none of
    /// its blocks is left out.
    ///
    /// Each commit writes a record of its own for its blocks of a chunk (see
    /// [`sparse_flat_changes_records`]), so a chunk several commits wrote holds several,
    /// each naming the hot accounts and slots again. Merged, they name each once.
    ///
    /// Only chunks past both lines are merged. At or below `prune_line` their blocks are on
    /// the main database's disk and irreversible, so no restart rolls them back and no commit
    /// writes there again; at or below `changes_pruned_upto`, rolling them back is refused
    /// (see [`Self::stage_rollback_from`]), so the merged record, which holds the changes of
    /// every block of its chunk, is never dropped with the blocks above some of them. Keyed at
    /// the chunk's last record, it is read by every read that read one of the records it
    /// replaces (see [`sparse::read_change_set`]): a read takes the records keyed up to the
    /// end of the chunk holding its last block, and the blocks past those it needs only add
    /// accounts and slots a rebuild sets to the value they already have.
    fn stage_flat_changes_coalesce(
        &self,
        batch: &mut WriteBatch,
        bounds: &mut Bounds,
        prune_line: BlockNumber,
    ) -> Result<(), StoreError> {
        if self.mode != ArchiveMode::Sparse {
            return Ok(());
        }
        let chunk_size = flat_changes_chunk_size(self.stride);
        if chunk_size <= 1 {
            return Ok(());
        }
        let Some(line) = bounds
            .changes_pruned_upto
            .map(|pruned| pruned.min(prune_line))
        else {
            return Ok(());
        };
        let mut next_start = match (bounds.flat_changes_coalesced_upto, bounds.lowest) {
            (Some(done), _) => {
                let Some(next) = done.checked_add(1) else {
                    return Ok(());
                };
                next / chunk_size * chunk_size
            }
            (None, Some(lowest)) => lowest / chunk_size * chunk_size,
            (None, None) => return Ok(()),
        };
        let index = self.cf(BLOCK_REVERSE_INDEX)?;
        for _ in 0..flat_changes_chunks_coalesced_per_commit(chunk_size) {
            let Some(chunk_end) = next_start.checked_add(chunk_size - 1) else {
                break;
            };
            if chunk_end > line {
                break;
            }
            let records = self.flat_changes_records_in(next_start, chunk_end)?;
            if let [earlier @ .., (last, _)] = records.as_slice()
                && !earlier.is_empty()
            {
                let mut merged = MergedFlatChanges::default();
                for (_, record) in &records {
                    merged.add_flat_changes(decode_flat_changes(record)?);
                }
                batch.put_cf(
                    index,
                    index_key(*last, FLAT_CHANGES_TAG),
                    encode_flat_changes(&merged.take()),
                );
                for (block_number, _) in earlier {
                    batch.delete_cf(index, index_key(*block_number, FLAT_CHANGES_TAG));
                }
            }
            bounds.flat_changes_coalesced_upto = Some(chunk_end);
            let Some(next) = chunk_end.checked_add(1) else {
                break;
            };
            next_start = next;
        }
        Ok(())
    }

    /// The [`FLAT_CHANGES_TAG`] records the index holds for blocks `first` to `last`, in block
    /// order.
    fn flat_changes_records_in(
        &self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<Vec<(BlockNumber, Vec<u8>)>, StoreError> {
        let index = self.cf(BLOCK_REVERSE_INDEX)?;
        let mut iterator = self.db.raw_iterator_cf(index);
        iterator.seek(index_key(first, HEADER_TAG));
        let mut records = Vec::new();
        while iterator.valid() {
            let (Some(key), Some(value)) = (iterator.key(), iterator.value()) else {
                break;
            };
            let (block_number, tag) = decode_index_key(key)?;
            if block_number > last {
                break;
            }
            if tag == FLAT_CHANGES_TAG {
                records.push((block_number, value.to_vec()));
            }
            iterator.next();
        }
        iterator.status().map_err(rocksdb_error)?;
        Ok(records)
    }

    /// Stages `bounds` into the metadata column family.
    fn stage_bounds(&self, batch: &mut WriteBatch, bounds: &Bounds) -> Result<(), StoreError> {
        let meta = self.cf(ARCHIVE_META)?;
        for (key, value) in [
            (LOWEST_BLOCK_KEY, bounds.lowest),
            (HIGHEST_BLOCK_KEY, bounds.highest),
            (CHANGES_PRUNED_UPTO_KEY, bounds.changes_pruned_upto),
            (
                FLAT_CHANGES_COALESCED_UPTO_KEY,
                bounds.flat_changes_coalesced_upto,
            ),
        ] {
            match value {
                Some(block_number) => batch.put_cf(meta, key, block_number.to_be_bytes()),
                None => batch.delete_cf(meta, key),
            }
        }
        Ok(())
    }

    /// Writes `batch` (with `bounds` staged into it), then publishes `bounds` and records
    /// what `write` says the batch archived and removed.
    fn commit(
        &self,
        batch: WriteBatch,
        bounds: Bounds,
        write: ArchiveWrite,
    ) -> Result<(), StoreError> {
        let sync = self.sync_writes.load(Ordering::Acquire);
        self.commit_with_sync(batch, bounds, write, sync)
    }

    /// [`Self::commit`], waiting for the WAL to reach disk when `sync` is set.
    fn commit_with_sync(
        &self,
        mut batch: WriteBatch,
        bounds: Bounds,
        write: ArchiveWrite,
        sync: bool,
    ) -> Result<(), StoreError> {
        self.stage_bounds(&mut batch, &bounds)?;
        let mut options = WriteOptions::default();
        options.set_sync(sync);
        self.db.write_opt(batch, &options).map_err(rocksdb_error)?;
        *self.bounds.write().map_err(lock_error)? = bounds;
        if write.truncates {
            // Overlays are keyed by state roots and stay right, but the blocks they served
            // may be gone: no reason to keep them.
            self.overlay_cache.clear();
            self.native_merkle_cache.invalidate();
        }
        metrics::record_write(&write);
        metrics::record_bounds(bounds.lowest, bounds.highest);
        Ok(())
    }

    /// Takes the sparse first-touch sets for a write whose first block is `next`: the ones
    /// the last write left, or rebuilt from the archive when it left none or this write
    /// rolls blocks back first (`rolls_back`). `None` for the other modes. Handed back with
    /// [`Self::keep_first_touch`] once the write has landed; a write that fails leaves none,
    /// so the next one rebuilds them.
    fn take_first_touch(
        &self,
        next: BlockNumber,
        rolls_back: bool,
    ) -> Result<Option<FirstTouch>, StoreError> {
        if self.mode != ArchiveMode::Sparse {
            return Ok(None);
        }
        let kept = self.first_touch.lock().map_err(lock_error)?.take();
        match kept {
            Some(kept) if !rolls_back => Ok(Some(kept)),
            _ => self.rebuild_first_touch(next).map(Some),
        }
    }

    /// Keeps the first-touch sets of a write that landed for the next write.
    fn keep_first_touch(&self, touched: Option<FirstTouch>) -> Result<(), StoreError> {
        if touched.is_some() {
            *self.first_touch.lock().map_err(lock_error)? = touched;
        }
        Ok(())
    }

    /// Drops the first-touch sets, so the next write rebuilds them.
    fn forget_first_touch(&self) -> Result<(), StoreError> {
        *self.first_touch.lock().map_err(lock_error)? = None;
        Ok(())
    }

    /// The trie keys the archived blocks of `next`'s checkpoint interval below `next` wrote,
    /// from their changed-keys records. A record dropped as irreversible leaves its keys out,
    /// which only makes them recorded again (see [`FirstTouch`]).
    fn rebuild_first_touch(&self, next: BlockNumber) -> Result<FirstTouch, StoreError> {
        let mut touched = FirstTouch::default();
        touched.enter(next, self.stride);
        let start = sparse::checkpoint_before(next, self.stride).saturating_add(1);
        if start >= next {
            return Ok(touched);
        }
        let index = self.cf(BLOCK_REVERSE_INDEX)?;
        let mut options = ReadOptions::default();
        options.set_iterate_upper_bound(index_key(next, HEADER_TAG));
        let mut iterator = self.db.raw_iterator_cf_opt(index, options);
        iterator.seek(index_key(start, HEADER_TAG));
        while iterator.valid() {
            let (Some(key), Some(value)) = (iterator.key(), iterator.value()) else {
                break;
            };
            if decode_index_key(key)?.1 == CHANGES_TAG {
                for change in decode_changes(value)? {
                    let (cf, on_disk_key) = change?;
                    if matches!(cf, HistoryCf::AccountTrie | HistoryCf::StorageTrie) {
                        touched.first(cf, on_disk_key);
                    }
                }
            }
            iterator.next();
        }
        iterator.status().map_err(rocksdb_error)?;
        drop(iterator);
        // Recent irreversible blocks have their records in the rollback file instead.
        // Verify against committed `ROLLBACK_META_KEY` whenever present so a corrupt rollback
        // file cannot silently poison sparse first-touch sets.
        let committed_meta = self.read_rollback_meta()?;
        let rb_records = if let Some(meta) = committed_meta {
            if meta.first < next && meta.last >= start {
                rollback::read_verified(self.db.path(), Some(&meta))?
            } else {
                None
            }
        } else if self
            .rollback_range()?
            .is_some_and(|(first, last)| first < next && last >= start)
        {
            rollback::read(self.db.path())?
        } else {
            None
        };
        if let Some(records) = rb_records {
            for (_, record) in records
                .blocks
                .iter()
                .filter(|(block_number, _)| (start..next).contains(block_number))
            {
                for change in decode_changes(record)? {
                    let (cf, on_disk_key) = change?;
                    if matches!(cf, HistoryCf::AccountTrie | HistoryCf::StorageTrie) {
                        touched.first(cf, on_disk_key);
                    }
                }
            }
        }
        Ok(touched)
    }

    /// Rolls back a bulk write that ingested files and never finished: every entry and
    /// record from the block its pending marker names up goes, and the marker with them, in
    /// one durable write; then the files it left go. Its blocks never reached the main
    /// database, which commits only after the archive's write returns.
    fn recover_bulk_ingest(&self) -> Result<(), StoreError> {
        let meta = self.cf(ARCHIVE_META)?;
        let Some(bytes) = self
            .db
            .get_cf(meta, PENDING_BULK_INGEST_KEY)
            .map_err(rocksdb_error)?
        else {
            return Ok(());
        };
        let from = decode_be8(&bytes, "pending bulk ingest")?;
        warn!(
            from,
            "rolling back a bulk archive write that never finished"
        );
        let mut bounds = self.bounds()?;
        let mut batch = WriteBatch::default();
        let mut write = ArchiveWrite::default();
        self.stage_rollback_from(&mut batch, &mut bounds, from, &mut write)?;
        batch.delete_cf(meta, PENDING_BULK_INGEST_KEY);
        self.commit_with_sync(batch, bounds, write, true)?;
        self.forget_first_touch()?;
        self.drop_rollback_file_from(from);
        bulk::remove_dir(&bulk::ingest_dir(self.db.path()))
    }

    /// The first and last block of the rollback file, if there is one.
    fn rollback_range(&self) -> Result<Option<(BlockNumber, BlockNumber)>, StoreError> {
        Ok(*self.rollback_range.lock().map_err(lock_error)?)
    }

    /// Removes the rollback file.
    fn drop_rollback_file(&self) -> Result<(), StoreError> {
        rollback::remove(self.db.path())?;
        *self.rollback_range.lock().map_err(lock_error)? = None;
        Ok(())
    }

    /// Removes the rollback file after a write that landed made it unnecessary. A file left
    /// behind is only ever read for blocks a rollback removes anyway, and the next write
    /// tries again, so a failure is reported and not returned: the write has landed.
    fn drop_rollback_file_best_effort(&self) {
        if let Err(error) = self.drop_rollback_file() {
            warn!(%error, "could not remove the archive's rollback file");
        }
    }

    /// Removes the rollback file once a landed rollback from `from` removed all its blocks.
    fn drop_rollback_file_from(&self, from: BlockNumber) {
        if self
            .rollback_range()
            .is_ok_and(|range| range.is_some_and(|(first, _)| first >= from))
        {
            self.drop_rollback_file_best_effort();
        }
    }

    /// Stages into `batch` the changed-keys records the rollback file holds for archived
    /// blocks above `above` and below `below`, so the index has them again and the file can
    /// go once `batch` lands. For a commit that cannot replace the file: one whose blocks are
    /// not all irreversible, while the main database may still lose the file's blocks.
    fn stage_rollback_file_into_index(
        &self,
        batch: &mut WriteBatch,
        above: Option<BlockNumber>,
        below: BlockNumber,
        highest: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        let committed_meta = self.read_rollback_meta()?;
        // Only the committed `changes_pruned_upto` (`above`) is a proven durable prune boundary:
        // an advisory `disk_edge_block` when `irreversible_upto == None` can still move backward
        // after power loss on unsynced main-DB WALs, so every record above `above` MUST be folded
        // back into `BLOCK_REVERSE_INDEX` before retiring `pending_rollback.bin`.
        let records_opt = if let Some(meta) = committed_meta {
            let needs_file = above.is_none_or(|a| meta.last > a)
                && meta.first < below
                && highest.is_some_and(|h| meta.first <= h);
            if needs_file {
                rollback::read_verified(self.db.path(), Some(&meta))?
            } else {
                None
            }
        } else {
            rollback::read(self.db.path())?
        };
        if let Some(records) = records_opt {
            let index = self.cf(BLOCK_REVERSE_INDEX)?;
            for (block_number, record) in &records.blocks {
                let kept = above.is_none_or(|above| *block_number > above)
                    && *block_number < below
                    && highest.is_some_and(|highest| *block_number <= highest);
                if kept {
                    batch.put_cf(index, index_key(*block_number, CHANGES_TAG), record);
                }
            }
        }
        if committed_meta.is_some() {
            batch.delete_cf(self.cf(ARCHIVE_META)?, ROLLBACK_META_KEY);
        }
        Ok(())
    }

    /// The options a bulk write builds column family `name`'s SST files with (see
    /// [`bulk_file_options`]).
    fn bulk_file_options_of(&self, name: &str) -> Options {
        bulk_file_options(&self.cache, name, self.schema, archive_zstd_dict_kb())
    }

    /// The options an era merge builds column family `name`'s SST files with: the column
    /// family's own, as [`Self::open_inner`] opened it, without a Zstd dictionary (see
    /// [`external_file_options`]).
    fn merge_file_options_of(&self, name: &str) -> Options {
        external_file_options(&self.cache, name, self.schema, archive_zstd_dict_kb())
    }

    /// Writes `staged` as SST files and ingests them, block index first, after durably
    /// marking a bulk write from block `first_block` as under way (see [`crate::bulk`]).
    fn ingest(
        &self,
        staged: BulkWrite,
        first_block: BlockNumber,
        write: &mut ArchiveWrite,
        times: &mut BulkWriteTimes,
        rollback: Option<(RollbackWriter, KeptChanges)>,
    ) -> Result<(), StoreError> {
        let dir = bulk::ingest_dir(self.db.path());
        bulk::reset_dir(&dir)?;
        let columns = [
            ACCOUNT_FLAT_HISTORY,
            STORAGE_FLAT_HISTORY,
            ACCOUNT_TRIE_HISTORY,
            STORAGE_TRIE_HISTORY,
            BLOCK_REVERSE_INDEX,
        ]
        .map(|name| (name, self.bulk_file_options_of(name)));
        // The rollback file, the only way to roll this write back, is written and made durable
        // on a thread of its own while the SST files are: it only has to be durable before
        // the marker, which waits for both. Writing the SST files changes nothing the archive
        // reads. With no thread started, it is written here after them.
        let has_rollback = rollback.is_some();
        let rollback = Mutex::new(rollback);
        let write_rollback_file = || {
            let (mut writer, kept) = rollback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()?;
            let started = Instant::now();
            let range = kept
                .for_each_record(|block_number, record| writer.push(block_number, record))
                .and_then(|()| writer.finish());
            Some((range, started.elapsed()))
        };
        let started = Instant::now();
        let (files, rolled) = std::thread::scope(|scope| {
            let rolling = has_rollback
                .then(|| {
                    std::thread::Builder::new()
                        .name("archive-rollback-file".to_string())
                        .spawn_scoped(scope, write_rollback_file)
                        .inspect_err(|error| {
                            warn!(
                                %error,
                                "could not start a thread to write the rollback file, writing it \
                                 after the SST files"
                            )
                        })
                        .ok()
                })
                .flatten();
            let files = staged.write_files(&dir, first_block, columns);
            times.sort_sst = started.elapsed();
            let rolled = rolling.and_then(|rolling| {
                rolling.join().unwrap_or_else(|_| {
                    Some((
                        Err(StoreError::Custom(
                            "writing the rollback file panicked".to_string(),
                        )),
                        Duration::ZERO,
                    ))
                })
            });
            (files, rolled.or_else(write_rollback_file))
        });
        let rolled_meta: Result<Option<RollbackFileMeta>, StoreError> = match rolled {
            Some((meta_res, elapsed)) => {
                times.rollback_sync = elapsed;
                meta_res.map(Some)
            }
            None => Ok(None),
        };
        let (rollback_meta, files) = match (rolled_meta, files) {
            (Ok(meta), Ok(files)) => (meta, files),
            (Err(error), _) | (_, Err(error)) => {
                if let Err(cleanup) = bulk::remove_dir(&dir) {
                    warn!(%cleanup, "could not remove a failed bulk archive write's directory");
                }
                return Err(error);
            }
        };

        let started = Instant::now();
        let mut marker_batch = WriteBatch::default();
        let meta_cf = self.cf(ARCHIVE_META)?;
        marker_batch.put_cf(meta_cf, PENDING_BULK_INGEST_KEY, first_block.to_be_bytes());
        if let Some(meta) = rollback_meta {
            marker_batch.put_cf(meta_cf, ROLLBACK_META_KEY, meta.encode());
        }
        let mut options = WriteOptions::default();
        options.set_sync(true);
        self.db
            .write_opt(marker_batch, &options)
            .map_err(rocksdb_error)?;
        if let Some(meta) = rollback_meta {
            *self
                .rollback_range
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(meta.range());
            if let Err(error) = rollback::prune_except(self.db.path(), Some(&meta)) {
                warn!(%error, "could not prune superseded archive rollback files");
            }
        }
        times.marker_sync = started.elapsed();
        let started = Instant::now();
        let ingest_options = bulk::ingest_options();
        for staged_files in files {
            let count = u64::try_from(staged_files.paths.len()).unwrap_or(u64::MAX);
            self.db
                .ingest_external_file_cf_opts(
                    self.cf(staged_files.name)?,
                    &ingest_options,
                    staged_files.paths,
                )
                .map_err(rocksdb_error)?;
            write.ingested_files = write.ingested_files.saturating_add(count);
            write.ingested_bytes = write.ingested_bytes.saturating_add(staged_files.bytes);
        }
        times.ingest = started.elapsed();
        Ok(())
    }

    /// Applies a staged reorg whose main commit has landed, if there is one.
    fn apply_committed_reorg(&self) -> Result<(), StoreError> {
        if !self.reorg_committed.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(pending) = self.read_pending()? {
            let mut bounds = self.bounds()?;
            let mut batch = WriteBatch::default();
            let mut write = ArchiveWrite::default();
            let mut touched = self.take_first_touch(pending.t, true)?;
            self.stage_reorg(
                &mut batch,
                &mut bounds,
                &pending,
                &mut write,
                touched.as_mut(),
            )?;
            self.commit(batch, bounds, write)?;
            self.keep_first_touch(touched)?;
        }
        self.reorg_committed.store(false, Ordering::Release);
        Ok(())
    }

    /// The header record of the first archived block above `block_number`, up to
    /// `disk_edge_block`, in `snapshot`.
    pub(crate) fn first_header_above(
        snapshot: &ArchiveSnapshot,
        block_number: BlockNumber,
        disk_edge_block: BlockNumber,
    ) -> Result<Option<BlockHeaderRecord>, StoreError> {
        if block_number >= disk_edge_block {
            return Ok(None);
        }
        let mut found: Option<BlockHeaderRecord> = None;
        let seek_key = index_key(block_number.saturating_add(1), HEADER_TAG);
        let upper_bound = index_key(disk_edge_block, CHANGES_TAG);
        snapshot.for_each_db_after(block_number, disk_edge_block, |db| {
            let mut options = ReadOptions::default();
            // Exclusive: stops before the edge's changes record, past its header record.
            options.set_iterate_upper_bound(upper_bound);
            let hit = db.with_iterator(BLOCK_REVERSE_INDEX, options, |iterator| {
                iterator.seek(seek_key);
                while iterator.valid() {
                    let (Some(key), Some(value)) = (iterator.key(), iterator.value()) else {
                        break;
                    };
                    if decode_index_key(key)?.1 == HEADER_TAG {
                        return Ok(Some(BlockHeaderRecord::decode(value)?));
                    }
                    iterator.next();
                }
                Ok(None)
            })?;
            if let Some(header) = hit {
                found = Some(header);
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(found)
    }

    /// Whether the version `snapshot` pinned can serve block `block_number` with state root
    /// `state_root`, paired with a main-database snapshot (`live_snapshot`) holding block
    /// `disk_edge_block`, whose hash is `disk_edge_hash` when recorded.
    ///
    /// A block's post-state root is the pre-state root of the next block that changed the
    /// state. So if an archived block above `block_number` exists (up to the disk edge), the
    /// first one's `parent_state_root` is `block_number`'s state root; blocks in between
    /// changed nothing. If none exists, `block_number`'s state is still the state on disk.
    ///
    /// Two versions are refused, since either may pair the history of one chain with the disk
    /// of another: one with a staged reorg in it (the window between the main commit and the
    /// reorg being applied), and one that did not archive the disk-edge block itself (a reorg
    /// applied after the main-database snapshot was taken). The latter is told by the edge
    /// block's hash; before the first commit the edge is genesis, which has no hash recorded
    /// and needs no check.
    fn version_holds(
        snapshot: &ArchiveSnapshot,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: &dyn StorageReadView,
    ) -> Result<bool, StoreError> {
        if snapshot.get_tip(ARCHIVE_META, PENDING_REORG_KEY)?.is_some() {
            return Ok(false);
        }
        if let Some(edge_hash) = disk_edge_hash {
            let archived_edge = snapshot
                .get_tip(BLOCK_REVERSE_INDEX, &index_key(disk_edge_block, HEADER_TAG))?
                .map(|bytes| BlockHeaderRecord::decode(&bytes))
                .transpose()?
                .map(|header| header.block_hash);
            let pivot_edge = if archived_edge.is_none() {
                snapshot
                    .get_tip(ARCHIVE_META, PIVOT_BASE_KEY)?
                    .map(|bytes| ArchivePivotBase::decode(&bytes))
                    .transpose()?
                    .filter(|pivot| pivot.block_number == disk_edge_block)
                    .map(|pivot| pivot.block_hash)
            } else {
                None
            };
            let matched_hash = archived_edge.or(pivot_edge);
            if matched_hash != Some(edge_hash) {
                return Ok(false);
            }
        }
        let Some(lowest) = snapshot.effective_lowest_block()? else {
            return Ok(false);
        };
        if block_number < lowest || block_number > disk_edge_block {
            return Ok(false);
        }
        let actual_root = match Self::first_header_above(snapshot, block_number, disk_edge_block)? {
            Some(header) => header.parent_state_root,
            None => live_state_root(live_snapshot)?,
        };
        Ok(actual_root == state_root)
    }

    /// The checkpoint a sparse archive rebuilds the tries of `reader`'s block from, or `None`
    /// when the block is a checkpoint itself (see [`sparse::nearest_checkpoint`]).
    fn sparse_checkpoint(&self, reader: &HistoryReader) -> Result<Option<BlockNumber>, StoreError> {
        let lowest = reader.archive.effective_lowest_block()?.ok_or_else(|| {
            StoreError::Custom("the archive serves blocks but has no lowest block".to_string())
        })?;
        Ok(sparse::nearest_checkpoint(
            reader.target_block,
            lowest,
            reader.disk_edge_block,
            self.stride,
        ))
    }

    /// Pins a version of the archive and returns a reader of block `block_number` on it, if
    /// that version holds the block with state root `state_root` (see [`Self::version_holds`]).
    pub(crate) fn open_reader(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: Arc<dyn StorageReadView>,
    ) -> Result<Option<HistoryReader>, StoreError> {
        let snapshot = self.pinned_snapshot();
        if !Self::version_holds(
            &snapshot,
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot.as_ref(),
        )? {
            return Ok(None);
        }
        Ok(Some(HistoryReader {
            archive: Arc::new(snapshot),
            schema: self.schema,
            target_block: block_number,
            disk_edge_block,
            live_snapshot,
        }))
    }
}

/// Accounts and storage slots [`RocksDbArchiveStore::sample_history_keys`] draws from the
/// archive's flat history, by hashed address and hashed slot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistorySample {
    /// Hashed addresses of accounts whose value the history records a change of.
    pub accounts: Vec<H256>,
    /// Hashed addresses and hashed slots of storage slots whose value the history records a
    /// change of.
    pub slots: Vec<(H256, H256)>,
}

/// The 32 bytes whose 64 nibbles, high one first, start `nibbles`; `None` when it holds fewer
/// or one of them is not a nibble.
fn hash_of_nibbles(nibbles: &[u8]) -> Option<H256> {
    let nibbles = nibbles.get(..64)?;
    let mut bytes = [0u8; 32];
    for (byte, pair) in bytes.iter_mut().zip(nibbles.as_chunks::<2>().0) {
        let [high, low] = *pair;
        if high > 0x0f || low > 0x0f {
            return None;
        }
        *byte = (high << 4) | low;
    }
    Some(H256(bytes))
}

impl RocksDbArchiveStore {
    /// Up to `accounts` accounts and `slots` storage slots whose flat values the archive's
    /// history records a change of, read from where `seed` falls among each history's keys
    /// on, wrapping around to the first key once: a spread over every account and slot it saw
    /// change, the same for one seed, drawn without any block body. A history that holds
    /// fewer gives them all.
    pub fn sample_history_keys(
        &self,
        seed: H256,
        accounts: usize,
        slots: usize,
    ) -> Result<HistorySample, StoreError> {
        let accounts = self
            .sample_history_cf(HistoryCf::AccountFlat, &account_leaf_key(seed), accounts)?
            .iter()
            .filter_map(|on_disk_key| hash_of_nibbles(on_disk_key))
            .collect();
        // A storage flat key is the account's 64 nibbles and leaf flag, a separator, then the
        // slot's 64 nibbles and leaf flag.
        let slots = self
            .sample_history_cf(
                HistoryCf::StorageFlat,
                &hashed_storage_leaf_key(seed, seed),
                slots,
            )?
            .iter()
            .filter_map(|on_disk_key| {
                Some((
                    hash_of_nibbles(on_disk_key)?,
                    hash_of_nibbles(on_disk_key.get(66..)?)?,
                ))
            })
            .collect();
        Ok(HistorySample { accounts, slots })
    }

    /// Up to `limit` distinct on-disk keys whose history `cf` holds, from the first at or
    /// after on-disk key `start` on, then from the column family's first key up to there.
    fn sample_history_cf(
        &self,
        cf: HistoryCf,
        start: &[u8],
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut keys: Vec<Vec<u8>> = Vec::new();
        if limit == 0 {
            return Ok(keys);
        }
        let seek = self.schema.encode_key(cf, start, 0)?;
        let mut options = ReadOptions::default();
        // The history column families have prefix filters: a scan across keys of many
        // prefixes must not let them skip files.
        options.set_total_order_seek(true);
        options.fill_cache(false);
        let mut iterator = self
            .db
            .raw_iterator_cf_opt(self.cf(history_cf_name(cf))?, options);
        iterator.seek(&seek);
        let mut wrapped = false;
        let mut last_identity: Option<Vec<u8>> = None;
        while keys.len() < limit {
            let Some(key) = iterator.key() else {
                iterator.status().map_err(rocksdb_error)?;
                if wrapped {
                    break;
                }
                wrapped = true;
                iterator.seek_to_first();
                continue;
            };
            if wrapped && key >= seek.as_slice() {
                break;
            }
            if let Some((identity, _)) = self.schema.split_key(cf, key)
                && last_identity.as_deref() != Some(identity)
            {
                last_identity = Some(identity.to_vec());
                if let Some((on_disk_key, _)) = self.schema.decode_key(cf, key) {
                    keys.push(on_disk_key);
                }
            }
            iterator.next();
        }
        Ok(keys)
    }

    /// Atomically stages deletion of all native sparse Merkle commitment records at or above
    /// `from` into `batch`. Every native commitment CF is ordered by big-endian block number first.
    fn stage_native_merkle_rollback(
        &self,
        batch: &mut WriteBatch,
        from: BlockNumber,
        write: &mut ArchiveWrite,
    ) -> Result<(), StoreError> {
        let from_be = from.to_be_bytes();
        for cf_name in NATIVE_MERKLE_CFS {
            let Ok(cf) = self.cf(cf_name) else {
                continue;
            };
            let mut it = self.db.raw_iterator_cf(cf);
            it.seek(from_be);
            while it.valid() {
                let Some(key) = it.key() else { break };
                batch.delete_cf(cf, key);
                write.truncates = true;
                it.next();
            }
            it.status().map_err(rocksdb_error)?;
        }
        Ok(())
    }

    fn compute_and_verify_native_snapshot(
        snap: &NativeMerkleSnapshotInput,
    ) -> Result<(Vec<HistoricalSubtree>, HistoricalRootSummary), StoreError> {
        if snap.level3.len() != NATIVE_LEVEL3_BUCKETS {
            return Err(StoreError::Custom(format!(
                "native Merkle snapshot for block {} has {} depth-3 buckets (expected {})",
                snap.block_number,
                snap.level3.len(),
                NATIVE_LEVEL3_BUCKETS
            )));
        }
        let mut singletons: ethrex_common::seeded_hash::SeededHashMap<H256, Vec<u8>> =
            snap.singleton_values.iter().cloned().collect();
        let mut l3 = Vec::with_capacity(NATIVE_LEVEL3_BUCKETS);
        for s in &snap.level3 {
            if let NativeSubtreeSummary::SingleLeaf { key, value_rlp } = s {
                singletons.entry(*key).or_insert_with(|| value_rlp.clone());
            }
            l3.push(HistoricalSubtree::from(s));
        }
        let mut scratch_nodes = Vec::new();
        let (computed_root, root_summary) = combine_all_level3_to_root(
            &l3,
            &mut |k| {
                singletons.get(&k).cloned().ok_or_else(|| {
                    StoreError::Custom(format!(
                        "missing singleton account RLP for {k:#x} at block {}",
                        snap.block_number
                    ))
                })
            },
            &mut scratch_nodes,
        )?;
        if computed_root != snap.state_root {
            return Err(StoreError::Custom(format!(
                "native Merkle commitment root mismatch at block {}: computed {computed_root:#x} != header {:#x}",
                snap.block_number, snap.state_root
            )));
        }
        let _ = bucket_index_3;
        Ok((l3, root_summary))
    }

    /// Stages native sparse Merkle commitments (`MERKLE_DIRTY_PREFIXES`, `MERKLE_CHECKPOINTS`,
    /// `MERKLE_STATE_HISTORY`, `MERKLE_BLOCK_ROOT`) into `batch`, verifying every checkpoint and
    /// block root commitment against its canonical `state_root` before writing.
    fn stage_native_merkle_batch(
        &self,
        batch: &mut WriteBatch,
        layers: &[ArchiveCommitLayerRef<'_>],
        native_merkle: &NativeMerkleCommitBatch,
    ) -> Result<(), StoreError> {
        let dirty_cf = self.cf(MERKLE_DIRTY_PREFIXES)?;
        let ckpt_cf = self.cf(MERKLE_CHECKPOINTS)?;
        let state_cf = self.cf(MERKLE_STATE_HISTORY)?;
        let root_cf = self.cf(MERKLE_BLOCK_ROOT)?;

        // 1. Record per-block depth-3 dirty bucket sets directly from `account_flat_diff`.
        for layer in layers {
            let mut dirty = Vec::with_capacity(layer.account_flat_diff.len());
            for (on_disk_key, _) in layer.account_flat_diff {
                if on_disk_key.len() == 65 && on_disk_key[64] == 16 {
                    let b3 = (u16::from(on_disk_key[0]) << 8)
                        | (u16::from(on_disk_key[1]) << 4)
                        | u16::from(on_disk_key[2]);
                    dirty.push(b3);
                } else {
                    return Err(StoreError::Custom(format!(
                        "block {} writes unexpected account flat key len {} during native Merkle staging",
                        layer.block_number,
                        on_disk_key.len()
                    )));
                }
            }
            let set = DirtyBucketSet::from_buckets(dirty);
            batch.put_cf(dirty_cf, layer.block_number.to_be_bytes(), set.encode());
        }

        // 2. Stage full depth-3 stride checkpoints (+ their root summaries).
        for ckpt in &native_merkle.checkpoints {
            let (l3, root_summary) = Self::compute_and_verify_native_snapshot(ckpt)?;
            for shard in 0..NATIVE_STATE_SHARDS {
                let slice =
                    &l3[shard * NATIVE_BUCKETS_PER_SHARD..(shard + 1) * NATIVE_BUCKETS_PER_SHARD];
                let encoded = encode_state_shard(slice)?;
                batch.put_cf(
                    state_cf,
                    state_shard_key(ckpt.block_number, shard as u8),
                    encoded,
                );
            }
            let manifest = MerkleCheckpointManifest {
                block_number: ckpt.block_number,
                block_hash: ckpt.block_hash,
                state_root: ckpt.state_root,
                anchor_depth: NATIVE_ANCHOR_DEPTH as u8,
            };
            batch.put_cf(ckpt_cf, ckpt.block_number.to_be_bytes(), manifest.encode());
            batch.put_cf(
                root_cf,
                ckpt.block_number.to_be_bytes(),
                root_summary.encode(),
            );
        }

        // 3. Stage per-block depth-1 root summaries for non-checkpoint blocks.
        for br in &native_merkle.block_roots {
            match br {
                NativeMerkleBlockRootInput::SameAsParent { block_number } => {
                    batch.put_cf(
                        root_cf,
                        block_number.to_be_bytes(),
                        HistoricalRootSummary::SameAsParent.encode(),
                    );
                }
                NativeMerkleBlockRootInput::Snapshot(snap) => {
                    let (_l3, root_summary) = Self::compute_and_verify_native_snapshot(snap)?;
                    batch.put_cf(
                        root_cf,
                        snap.block_number.to_be_bytes(),
                        root_summary.encode(),
                    );
                }
                NativeMerkleBlockRootInput::PreEncodedSummary {
                    block_number,
                    encoded,
                } => {
                    // Validate structure before writing so callers cannot inject malformed bytes.
                    let _ = HistoricalRootSummary::decode(encoded)?;
                    batch.put_cf(root_cf, block_number.to_be_bytes(), encoded);
                }
            }
        }
        Ok(())
    }

    fn commit_layers_inner(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayerRef<'_>],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
        native_merkle: Option<&NativeMerkleCommitBatch>,
    ) -> Result<(), StoreError> {
        let Some(first) = layers.first() else {
            return Ok(());
        };
        let started = Instant::now();
        let _writer = self.writer.lock().map_err(lock_error)?;
        // A bulk write that failed part way goes first, then a reorg whose main commit
        // landed but whose application failed.
        self.recover_bulk_ingest()?;
        self.apply_committed_reorg()?;

        let mut bounds = self.bounds()?;
        let mut batch = WriteBatch::default();
        // A reorg still staged here never reached the main database (its main commit
        // failed, or the reorg was abandoned): the disk still holds the chain archived.
        if self.read_pending()?.is_some() {
            batch.delete_cf(self.cf(ARCHIVE_META)?, PENDING_REORG_KEY);
        }

        if let Some((t, d)) = reorg_heights {
            if native_merkle.is_some() {
                return Err(StoreError::Custom(
                    "staged two-phase PendingReorg is not supported with native sparse Merkle batches"
                        .to_string(),
                ));
            }
            // Refused here, where the error stops the main commit, rather than when the reorg
            // is applied after it: rolling back a block whose changed-keys record was dropped
            // would leave its history entries behind.
            if let Some(pivot) = self.pivot_base()?
                && t <= pivot.block_number
            {
                return Err(StoreError::Custom(format!(
                    "a deep reorg from block {t} would roll back across active verified SnapSync \
                     pivot base at block {} ({:#x})",
                    pivot.block_number, pivot.block_hash
                )));
            }
            if let Some(pruned) = bounds.changes_pruned_upto
                && t <= pruned
            {
                return Err(StoreError::Custom(format!(
                    "a deep reorg from block {t} would roll back archived blocks up to \
                     {pruned}, whose changed-keys records were dropped as irreversible"
                )));
            }
            // Stage only. The abandoned chain's blocks stay archived until the main database
            // has committed the new chain: a crash before that must find them intact.
            let pending = PendingReorg {
                t,
                d,
                layers: layers.iter().map(ArchiveCommitLayerRef::to_layer).collect(),
            };
            batch.put_cf(self.cf(ARCHIVE_META)?, PENDING_REORG_KEY, pending.encode());
            self.commit_with_sync(batch, bounds, ArchiveWrite::default(), true)?;
            metrics::record_commit(started.elapsed());
            return Ok(());
        }

        // Drop whatever is archived at or above the first block this commit writes: this
        // same commit's blocks when an earlier attempt archived them and its main commit then
        // failed.
        let mut write = ArchiveWrite::default();
        let rolls_back = bounds
            .highest
            .is_some_and(|highest| highest >= first.block_number);
        if rolls_back {
            self.stage_rollback_from(&mut batch, &mut bounds, first.block_number, &mut write)?;
        }
        // The first archived block's pre-images reconstruct the state it was built on, which
        // is the state the disk holds before this commit; blocks between that one and this
        // commit changed nothing, so it serves them all.
        if bounds.lowest.is_none() {
            bounds.lowest =
                Some(disk_edge_block.unwrap_or_else(|| first.block_number.saturating_sub(1)));
        }
        let archived_upto = bounds.highest;
        let mut touched = self.take_first_touch(first.block_number, rolls_back)?;
        // A block's changed-keys record only serves rolling it back. A restart rolls back
        // only blocks above the disk edge (made durable before `irreversible_upto` is
        // passed), and a deep reorg only blocks the journal has entries for, so blocks at or
        // below both the disk edge before this commit and `irreversible_upto` never will be.
        // This commit's own blocks are above that edge, so their records stay.
        let prune_line = match (disk_edge_block, irreversible_upto) {
            (Some(edge), Some(irreversible)) => Some(edge.min(irreversible)),
            _ => None,
        };
        // A commit whose blocks are all irreversible writes their records to the rollback
        // file instead of the index (see `crate::rollback`), replacing the file in place. That
        // file may go once none of its blocks can roll back any more: they are all at or below
        // the line, or none of them was archived (a write that failed before it landed).
        let existing = self.rollback_range()?;
        let existing_replaceable = existing.is_none_or(|(first_block, last_block)| {
            prune_line.is_some_and(|line| last_block <= line)
                || archived_upto.is_none_or(|highest| first_block > highest)
        });
        let all_irreversible = irreversible_upto
            .is_some_and(|upto| layers.last().is_some_and(|last| last.block_number <= upto));
        let mut rollback_writer = (!rolls_back && all_irreversible && existing_replaceable)
            .then(|| RollbackWriter::create(self.db.path()))
            .transpose()?;
        let writes_rollback_file = rollback_writer.is_some();
        // A bulk write's rollback file, written beside its SST files (see `Self::ingest`).
        let mut rollback_job: Option<(RollbackWriter, KeptChanges)> = None;
        // Ingested files land before the batch does, so a commit that rolls blocks back
        // (whose deletes are in the batch) always goes through the batch.
        let staged_entries = (!rolls_back && self.bulk_ingest.load(Ordering::Acquire))
            .then(|| self.staged_entries(layers));
        let bulk = staged_entries.is_some_and(|entries| entries >= BULK_INGEST_MIN_ENTRIES);
        let mut times = BulkWriteTimes {
            prepare: started.elapsed(),
            ..BulkWriteTimes::default()
        };
        let staged = if bulk {
            let stage_started = Instant::now();
            let (history_entries, history_bytes) = self.bulk_capacities(layers);
            // With the changed-keys records in the rollback file, the block index gets only a
            // header and at most a flat-changes record per block. They go in the batch that
            // ends the bulk write, with the bounds that publish them, instead of adding small
            // files to the index every commit.
            let index_in_batch = rollback_writer.is_some();
            let index_entries = if index_in_batch {
                0
            } else {
                layers.len().saturating_mul(3)
            };
            let mut staged =
                BulkWrite::with_capacities(history_entries, history_bytes, index_entries);
            // Every history column family is staged on a thread of its own, into its own
            // arena, and a sparse archive's flat-changes records, which read only the layers,
            // are built beside them. What lands is what `stage_layers` stages: an arena's
            // entries go in in the same order, and the index's records are sorted (or go in a
            // batch of distinct keys) whatever order they are staged in.
            let chunk_size = flat_changes_chunk_size(self.stride);
            let write_legacy_flat_changes =
                self.mode == ArchiveMode::Sparse && native_merkle.is_none();
            let (kept, flat_changes) = std::thread::scope(|scope| {
                let building = write_legacy_flat_changes
                    .then(|| {
                        std::thread::Builder::new()
                            .name("archive-flat-changes".to_string())
                            .spawn_scoped(scope, || {
                                sparse_flat_changes_records(layers, irreversible_upto, chunk_size)
                            })
                            .inspect_err(|error| {
                                warn!(
                                    %error,
                                    "could not start a thread to build a sparse archive's flat \
                                     changes, building them inline"
                                )
                            })
                            .ok()
                    })
                    .flatten();
                let kept =
                    self.stage_history_bulk(&mut staged, layers, &mut write, touched.as_mut());
                let built = match building {
                    Some(building) => building.join().unwrap_or_else(|_| {
                        Err(StoreError::Custom(
                            "building a sparse archive's flat changes panicked".to_string(),
                        ))
                    }),
                    None if write_legacy_flat_changes => {
                        sparse_flat_changes_records(layers, irreversible_upto, chunk_size)
                    }
                    None => Ok(Vec::new()),
                };
                (kept, built)
            });
            let (kept, flat_changes) = (kept?, flat_changes?);
            let mut history_sink;
            let sink: &mut dyn LayerSink = if index_in_batch {
                history_sink = BulkHistorySink {
                    bulk: &mut staged,
                    batch: &mut batch,
                    index: self.cf(BLOCK_REVERSE_INDEX)?,
                };
                &mut history_sink
            } else {
                &mut staged
            };
            for layer in layers {
                let header = BlockHeaderRecord {
                    block_hash: layer.block_hash,
                    parent_state_root: layer.parent_state_root,
                };
                sink.put_index(&index_key(layer.block_number, HEADER_TAG), &header.encode())?;
                bounds.highest = Some(layer.block_number);
                write.layers = write.layers.saturating_add(1);
            }
            // The changed-keys records go to the rollback file, written beside the SST files,
            // or into the index now.
            match rollback_writer.take() {
                Some(rollback_writer) => rollback_job = Some((rollback_writer, kept)),
                None => kept.for_each_record(|block_number, record| {
                    sink.put_index(&index_key(block_number, CHANGES_TAG), record)
                })?,
            }
            for (key, value) in flat_changes {
                sink.put_index(&key, &value)?;
            }
            times.stage = stage_started.elapsed();
            Some(staged)
        } else {
            self.stage_layers(
                &mut self.batch_sink(&mut batch)?,
                &mut bounds,
                layers,
                &mut write,
                touched.as_mut(),
                irreversible_upto,
                rollback_writer.as_mut(),
                native_merkle.is_none(),
            )?;
            None
        };
        if let Some(native) = native_merkle {
            self.stage_native_merkle_batch(&mut batch, layers, native)?;
        }
        if let Some(line) = prune_line {
            self.stage_changes_prune(&mut batch, &mut bounds, line, existing)?;
            // After the prune, whose line it does not pass, and before the bounds go into the
            // same batch: the merged records land with the cursor that says they were merged.
            self.stage_flat_changes_coalesce(&mut batch, &mut bounds, line)?;
        }
        // A commit that keeps its records in the index while a rollback file exists puts the
        // file's records the line has not passed back into the index (a rollback here keeps
        // only those below its first block), and removes the file once it lands.
        let folds_rollback_file =
            !writes_rollback_file && (existing.is_some() || self.read_rollback_meta()?.is_some());
        if folds_rollback_file {
            let below = if rolls_back {
                first.block_number
            } else {
                BlockNumber::MAX
            };
            self.stage_rollback_file_into_index(
                &mut batch,
                bounds.changes_pruned_upto,
                below,
                archived_upto,
            )?;
        }
        // Durable before the archive's write, which it is the only way to roll back. A bulk
        // write's is made durable beside its SST files instead, before its marker. Versioned
        // filenames ensure the prior committed rollback file stays intact until the RocksDB batch
        // updating `ROLLBACK_META_KEY` lands durably.
        let mut written_rollback_meta: Option<RollbackFileMeta> = None;
        if let Some(rollback_writer) = rollback_writer.take() {
            let rollback_started = Instant::now();
            let meta = rollback_writer.finish()?;
            batch.put_cf(self.cf(ARCHIVE_META)?, ROLLBACK_META_KEY, meta.encode());
            written_rollback_meta = Some(meta);
            times.rollback_sync = rollback_started.elapsed();
        }
        match staged {
            Some(staged) => {
                self.ingest(
                    staged,
                    first.block_number,
                    &mut write,
                    &mut times,
                    rollback_job.take(),
                )?;
                // Moves the bounds over the ingested blocks and ends the bulk write, durably.
                let meta_started = Instant::now();
                batch.delete_cf(self.cf(ARCHIVE_META)?, PENDING_BULK_INGEST_KEY);
                self.commit_with_sync(batch, bounds, write, true)?;
                times.meta_sync = meta_started.elapsed();
                if let Err(error) = bulk::remove_dir(&bulk::ingest_dir(self.db.path())) {
                    warn!(%error, "could not remove a finished bulk archive write's directory");
                }
                let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
                info!(
                    "[ARCHIVE_XRAY] layers={} entries={} prepare={:.0}ms stage={:.0}ms rollback_sync={:.0}ms sort_sst={:.0}ms marker_sync={:.0}ms ingest={:.0}ms meta_sync={:.0}ms total={:.0}ms",
                    layers.len(),
                    staged_entries.unwrap_or_default(),
                    ms(times.prepare),
                    ms(times.stage),
                    ms(times.rollback_sync),
                    ms(times.sort_sst),
                    ms(times.marker_sync),
                    ms(times.ingest),
                    ms(times.meta_sync),
                    ms(started.elapsed()),
                );
            }
            None => {
                // Enforce synchronous WAL commit whenever 3-DB durability ordering or
                // rollback-file creation/retirement depends on this batch landing before the
                // main state database advances or the rollback file is unlinked.
                let must_sync = self.sync_writes.load(Ordering::Acquire)
                    || writes_rollback_file
                    || folds_rollback_file
                    || native_merkle.is_some()
                    || disk_edge_block.is_some();
                self.commit_with_sync(batch, bounds, write, must_sync)?;
                if let Some(meta) = written_rollback_meta {
                    *self.rollback_range.lock().map_err(lock_error)? = Some(meta.range());
                    if let Err(error) = rollback::prune_except(self.db.path(), Some(&meta)) {
                        warn!(%error, "could not prune superseded archive rollback files");
                    }
                }
            }
        }
        if folds_rollback_file {
            self.drop_rollback_file_best_effort();
        }
        self.keep_first_touch(touched)?;
        metrics::record_commit(started.elapsed());
        Ok(())
    }
}

impl ArchiveBackend for RocksDbArchiveStore {
    fn is_bulk_ingest(&self) -> bool {
        self.bulk_ingest.load(Ordering::Acquire)
    }
    fn on_before_commit(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayer],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        let layers: Vec<ArchiveCommitLayerRef<'_>> =
            layers.iter().map(ArchiveCommitLayerRef::from).collect();
        self.on_before_commit_borrowed(reorg_heights, &layers, disk_edge_block, irreversible_upto)
    }

    fn on_before_commit_borrowed(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayerRef<'_>],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        self.commit_layers_inner(
            reorg_heights,
            layers,
            disk_edge_block,
            irreversible_upto,
            None,
        )
    }

    fn on_before_commit_with_native_merkle(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayerRef<'_>],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
        native_merkle: Option<&NativeMerkleCommitBatch>,
    ) -> Result<(), StoreError> {
        self.commit_layers_inner(
            reorg_heights,
            layers,
            disk_edge_block,
            irreversible_upto,
            native_merkle,
        )
    }

    fn encode_native_block_root_summary_from_level1(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        level1: &[NativeSubtreeSummary; 16],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if self.mode != ArchiveMode::Sparse {
            return Ok(None);
        }
        let mut singletons: ethrex_common::seeded_hash::SeededHashMap<H256, Vec<u8>> =
            ethrex_common::seeded_hash::SeededHashMap::default();
        let l1: [HistoricalSubtree; 16] = std::array::from_fn(|i| {
            let s = &level1[i];
            if let NativeSubtreeSummary::SingleLeaf { key, value_rlp } = s {
                singletons.entry(*key).or_insert_with(|| value_rlp.clone());
            }
            HistoricalSubtree::from(s)
        });
        let mut scratch_nodes = Vec::new();
        let (computed_root, root_summary) = crate::native_merkle::combine_level1_to_root(
            &l1,
            &mut |k| {
                singletons.get(&k).cloned().ok_or_else(|| {
                    StoreError::Custom(format!(
                        "missing depth-1 singleton account RLP for {k:#x} at block {block_number}"
                    ))
                })
            },
            &mut scratch_nodes,
        )?;
        if computed_root != state_root {
            return Err(StoreError::Custom(format!(
                "native Merkle depth-1 commitment root mismatch at block {block_number}: computed {computed_root:#x} != header {state_root:#x}"
            )));
        }
        Ok(Some(root_summary.encode()))
    }

    fn encode_native_block_root_summary(
        &self,
        snapshot: &NativeMerkleSnapshotInput,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if self.mode != ArchiveMode::Sparse {
            return Ok(None);
        }
        let (_l3, root_summary) = Self::compute_and_verify_native_snapshot(snapshot)?;
        Ok(Some(root_summary.encode()))
    }

    /// Moves a key only when the next commit stages its layers against the first-touch sets
    /// kept now, unchanged: no committed reorg waits to be applied (which rebuilds them), no
    /// block at or above `first_block` is archived (a commit that rolls blocks back rebuilds
    /// them, and the kept sets may hold that very commit's keys from an attempt whose main
    /// commit failed), and `first_block` and `block_number` are both in the interval the
    /// sets are of, so staging never leaves it before the layer of `block_number`.
    fn retain_untouched_sparse_trie_keys<'k>(
        &self,
        first_block: BlockNumber,
        block_number: BlockNumber,
        is_storage: bool,
        keys: &mut Vec<&'k [u8]>,
        touched: &mut Vec<&'k [u8]>,
    ) {
        if self.mode != ArchiveMode::Sparse || self.reorg_committed.load(Ordering::Acquire) {
            return;
        }
        // Held so no write moves the bounds or the sets between the reads below.
        let Ok(_writer) = self.writer.lock() else {
            return;
        };
        let Ok(bounds) = self.bounds() else {
            return;
        };
        if bounds.highest.is_none_or(|highest| highest >= first_block) {
            return;
        }
        let Ok(kept) = self.first_touch.lock() else {
            return;
        };
        let Some(sets) = kept.as_ref() else {
            return;
        };
        if !sets.holds_interval_of(first_block, self.stride)
            || !sets.holds_interval_of(block_number, self.stride)
        {
            return;
        }
        let cf = if is_storage {
            HistoryCf::StorageTrie
        } else {
            HistoryCf::AccountTrie
        };
        keys.retain(|key| {
            let recorded = sets.contains(cf, key);
            if recorded {
                touched.push(*key);
            }
            !recorded
        });
    }

    fn on_after_commit(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
    ) -> Result<(), StoreError> {
        if reorg_heights.is_none() {
            return Ok(());
        }
        let _writer = self.writer.lock().map_err(lock_error)?;
        // From here on the staged reorg is committed in the main database: if applying it
        // fails now, the next write applies it before anything else.
        self.reorg_committed.store(true, Ordering::Release);
        self.apply_committed_reorg()
    }

    fn reconcile_to(
        &self,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
    ) -> Result<(), StoreError> {
        let _writer = self.writer.lock().map_err(lock_error)?;
        // Rebuilt from what the archive holds once this reconcile is done.
        self.forget_first_touch()?;
        self.recover_bulk_ingest()?;

        // A staged reorg left by a crash: apply it if the disk reached its top block (the
        // crash came after the main commit), discard it otherwise (the disk still holds the
        // chain archived, intact). Reached means same number and same hash: the two chains
        // can meet at one height, and a database with no edge hash recorded never committed
        // the reorg, since every commit records one.
        if let Some(pending) = self.read_pending()? {
            let reached = pending.top().is_some_and(|top| {
                top.block_number == disk_edge_block && disk_edge_hash == Some(top.block_hash)
            });
            let mut bounds = self.bounds()?;
            if !reached {
                if let Some(last_seg) = self.segments.last()
                    && disk_edge_block < last_seg.end_block
                {
                    return Err(StoreError::Custom(format!(
                        "refusing to reconcile archive to disk edge {disk_edge_block} below \
                         immutable mounted segment {:?} end block {}",
                        last_seg.id, last_seg.end_block
                    )));
                }
                match bounds.highest {
                    Some(highest) if highest < disk_edge_block => {
                        return Err(StoreError::Custom(format!(
                            "the archive ends at block {highest} but the database has committed \
                             state up to block {disk_edge_block}: refusing to discard pending \
                             reorg while archive is behind the database"
                        )));
                    }
                    None if disk_edge_block > 0 => {
                        return Err(StoreError::Custom(format!(
                            "the archive has no recorded blocks but the database has committed \
                             state up to block {disk_edge_block}: refusing to discard pending \
                             reorg while archive is behind the database"
                        )));
                    }
                    _ => {}
                }
            }
            if !reached
                && let Some(expected_hash) = disk_edge_hash
                && disk_edge_block > 0
                && bounds
                    .highest
                    .is_some_and(|highest| highest >= disk_edge_block)
            {
                let archived_hash = self
                    .db
                    .get_cf(
                        self.cf(BLOCK_REVERSE_INDEX)?,
                        index_key(disk_edge_block, HEADER_TAG),
                    )
                    .map_err(|e| StoreError::Custom(e.to_string()))?
                    .map(|bytes| BlockHeaderRecord::decode(&bytes))
                    .transpose()?
                    .map(|header| header.block_hash);
                if archived_hash != Some(expected_hash) {
                    return Err(StoreError::Custom(format!(
                        "archive block identity mismatch at disk edge block {disk_edge_block}: \
                         database has {expected_hash:#x}, archive holds {archived_hash:?}; \
                         refusing to discard pending reorg on a foreign-fork archive"
                    )));
                }
            }
            let mut batch = WriteBatch::default();
            let mut write = ArchiveWrite::default();
            if reached {
                info!(
                    pivot = pending.t.saturating_sub(1),
                    disk_edge_block, "applying a deep reorg committed before the last stop"
                );
                self.stage_reorg(&mut batch, &mut bounds, &pending, &mut write, None)?;
            } else {
                warn!(
                    disk_edge_block,
                    "discarding a deep reorg that was staged but never committed"
                );
                batch.delete_cf(self.cf(ARCHIVE_META)?, PENDING_REORG_KEY);
            }
            self.commit_with_sync(batch, bounds, write, true)?;
        }

        let mut bounds = self.bounds()?;
        // Verify retained block identity BEFORE accepting or mutating/truncating the archive so
        // a foreign-fork archive at the same or higher height is rejected cleanly without losing
        // any of its data.
        if let Some(expected_hash) = disk_edge_hash
            && disk_edge_block > 0
            && bounds
                .highest
                .is_some_and(|highest| highest >= disk_edge_block)
        {
            let archived_hash = self
                .db
                .get_cf(
                    self.cf(BLOCK_REVERSE_INDEX)?,
                    index_key(disk_edge_block, HEADER_TAG),
                )
                .map_err(|e| StoreError::Custom(e.to_string()))?
                .map(|bytes| BlockHeaderRecord::decode(&bytes))
                .transpose()?
                .map(|header| header.block_hash)
                .or_else(|| {
                    self.pivot_base()
                        .ok()
                        .flatten()
                        .filter(|pivot| pivot.block_number == disk_edge_block)
                        .map(|pivot| pivot.block_hash)
                });
            if archived_hash != Some(expected_hash) {
                return Err(StoreError::Custom(format!(
                    "archive block identity mismatch at disk edge block {disk_edge_block}: \
                     database has {expected_hash:#x}, archive holds {archived_hash:?}; \
                     refusing to accept or truncate a foreign-fork archive"
                )));
            }
        }
        if let Some(last_seg) = self.segments.last()
            && disk_edge_block < last_seg.end_block
        {
            return Err(StoreError::Custom(format!(
                "refusing to reconcile archive to disk edge {disk_edge_block} below immutable \
                 mounted segment {:?} end block {}",
                last_seg.id, last_seg.end_block
            )));
        }
        match bounds.highest {
            Some(highest) if highest > disk_edge_block => {
                // Archived ahead of a main commit that never landed.
                warn!(
                    highest,
                    disk_edge_block, "rolling the archive back to the database's committed state"
                );
                let mut batch = WriteBatch::default();
                let mut write = ArchiveWrite::default();
                let from = disk_edge_block.saturating_add(1);
                self.stage_rollback_from(&mut batch, &mut bounds, from, &mut write)?;
                self.commit_with_sync(batch, bounds, write, true)?;
                self.drop_rollback_file_from(from);
                Ok(())
            }
            Some(highest) if highest < disk_edge_block => Err(StoreError::Custom(format!(
                "the archive ends at block {highest} but the database has committed state up \
                 to block {disk_edge_block}: the blocks in between were committed without the \
                 archive attached and their history is lost. Start with a fresh archive \
                 directory and a fresh database to rebuild it"
            ))),
            Some(_) => Ok(()),
            None => match bounds.lowest {
                // A new archive serves from the state the disk holds, which must be genesis:
                // history before any later state was never recorded.
                None if disk_edge_block == 0 => {
                    bounds.lowest = Some(0);
                    self.commit_with_sync(
                        WriteBatch::default(),
                        bounds,
                        ArchiveWrite::default(),
                        true,
                    )
                }
                None => Err(StoreError::Custom(format!(
                    "a new archive can only be attached at genesis, but the database has \
                     committed state up to block {disk_edge_block}: the history before it \
                     cannot be recovered. Start with a fresh database to build an archive"
                ))),
                Some(lowest) if lowest == disk_edge_block => {
                    if let Some(pivot) = self.pivot_base()?
                        && let Some(expected_hash) = disk_edge_hash
                        && pivot.block_hash != expected_hash
                    {
                        return Err(StoreError::Custom(format!(
                            "archive pivot identity mismatch at block {disk_edge_block}: database \
                             has {expected_hash:#x}, archive pivot holds {:#x}",
                            pivot.block_hash
                        )));
                    }
                    Ok(())
                }
                Some(lowest) => Err(StoreError::Custom(format!(
                    "the archive holds no block but starts at block {lowest}, while the \
                     database has committed state up to block {disk_edge_block}: the blocks \
                     in between were committed without the archive attached"
                ))),
            },
        }
    }

    fn initialize_at_verified_pivot(
        &self,
        pivot_number: BlockNumber,
        pivot_hash: H256,
        pivot_state_root: H256,
        pivot_snapshot: Option<&NativeMerkleSnapshotInput>,
    ) -> Result<(), StoreError> {
        let _writer = self.writer.lock().map_err(lock_error)?;
        let mut bounds = self.bounds()?;
        let target_pivot = ArchivePivotBase {
            block_number: pivot_number,
            block_hash: pivot_hash,
            state_root: pivot_state_root,
        };
        if bounds.highest.is_some() {
            return Err(StoreError::Custom(format!(
                "cannot initialize archive at SnapSync pivot {pivot_number}: archive already holds \
                 blocks up to {:?}",
                bounds.highest
            )));
        }
        if let Some(existing) = self.pivot_base()? {
            if existing == target_pivot && bounds.lowest == Some(pivot_number) {
                if self.mode == ArchiveMode::Sparse {
                    let manifest_bytes = self
                        .db
                        .get_cf(self.cf(MERKLE_CHECKPOINTS)?, pivot_number.to_be_bytes())
                        .map_err(rocksdb_error)?
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "existing sparse archive pivot {pivot_number} is missing MERKLE_CHECKPOINTS manifest"
                            ))
                        })?;
                    let manifest = MerkleCheckpointManifest::decode(&manifest_bytes)?;
                    if manifest.block_number != pivot_number
                        || manifest.block_hash != pivot_hash
                        || manifest.state_root != pivot_state_root
                    {
                        return Err(StoreError::Custom(format!(
                            "existing sparse archive pivot manifest at {pivot_number} does not match target pivot"
                        )));
                    }
                    let snap = ArchiveSnapshot::new(&self.db);
                    let persisted_root = crate::native_merkle::load_block_root_summary(
                        &snap,
                        pivot_number,
                        pivot_number,
                    )?
                    .ok_or_else(|| {
                        StoreError::Custom(format!(
                            "existing sparse archive pivot {pivot_number} is missing MERKLE_BLOCK_ROOT"
                        ))
                    })?;
                    let mut persisted_l3 = Vec::with_capacity(NATIVE_LEVEL3_BUCKETS);
                    for shard in 0..NATIVE_STATE_SHARDS {
                        let buckets = crate::native_merkle::load_checkpoint_state_shard(
                            &snap,
                            pivot_number,
                            shard as u8,
                        )?
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "existing sparse archive pivot {pivot_number} is missing MERKLE_STATE_HISTORY shard {shard:#x}"
                            ))
                        })?;
                        persisted_l3.extend(buckets);
                    }
                    if let Some(ps) = pivot_snapshot {
                        let mut singletons: ethrex_common::seeded_hash::SeededHashMap<
                            H256,
                            Vec<u8>,
                        > = ps.singleton_values.iter().cloned().collect();
                        for s in &ps.level3 {
                            if let NativeSubtreeSummary::SingleLeaf { key, value_rlp } = s {
                                singletons.entry(*key).or_insert_with(|| value_rlp.clone());
                            }
                        }
                        let mut scratch = Vec::new();
                        let (computed_root, computed_summary) = combine_all_level3_to_root(
                            &persisted_l3,
                            &mut |k| {
                                singletons.get(&k).cloned().ok_or_else(|| {
                                    StoreError::Custom(format!(
                                        "missing singleton account RLP for {k:#x} during idempotent pivot {pivot_number} verification"
                                    ))
                                })
                            },
                            &mut scratch,
                        )?;
                        if computed_root != pivot_state_root {
                            return Err(StoreError::Custom(format!(
                                "existing sparse archive pivot {pivot_number} reconstructed state_root \
                                 {computed_root:#x} != expected {pivot_state_root:#x}"
                            )));
                        }
                        if computed_summary != persisted_root {
                            return Err(StoreError::Custom(format!(
                                "existing sparse archive pivot {pivot_number} persisted MERKLE_BLOCK_ROOT \
                                 disagrees with reconstructed shards"
                            )));
                        }
                    }
                }
                return Ok(());
            }
            return Err(StoreError::Custom(format!(
                "archive already initialized at pivot {} ({:#x}), refusing to re-initialize at \
                 pivot {pivot_number} ({pivot_hash:#x})",
                existing.block_number, existing.block_hash
            )));
        }
        if let Some(lowest) = bounds.lowest
            && lowest != 0
            && lowest != pivot_number
        {
            return Err(StoreError::Custom(format!(
                "archive already anchored at block {lowest}, refusing pivot {pivot_number}"
            )));
        }

        let mut batch = WriteBatch::default();
        if self.mode == ArchiveMode::Sparse {
            let Some(snap) = pivot_snapshot else {
                return Err(StoreError::Custom(format!(
                    "sparse archive requires a verified native Merkle snapshot at pivot {pivot_number}"
                )));
            };
            if snap.block_number != pivot_number
                || snap.block_hash != pivot_hash
                || snap.state_root != pivot_state_root
            {
                return Err(StoreError::Custom(format!(
                    "pivot snapshot identity ({}, {:#x}, {:#x}) does not match target pivot \
                     ({pivot_number}, {pivot_hash:#x}, {pivot_state_root:#x})",
                    snap.block_number, snap.block_hash, snap.state_root
                )));
            }
            let native_batch = NativeMerkleCommitBatch {
                checkpoints: vec![snap.clone()],
                block_roots: Vec::new(),
            };
            self.stage_native_merkle_batch(&mut batch, &[], &native_batch)?;
        }
        bounds.lowest = Some(pivot_number);
        batch.put_cf(
            self.cf(ARCHIVE_META)?,
            PIVOT_BASE_KEY,
            target_pivot.encode(),
        );
        self.commit_with_sync(batch, bounds, ArchiveWrite::default(), true)?;
        info!(
            pivot_number,
            pivot_hash = %pivot_hash,
            pivot_state_root = %pivot_state_root,
            mode = %self.mode,
            "Initialized archive at verified SnapSync pivot (live blocks archived immediately; pre-pivot history ready for verified backfill)"
        );
        Ok(())
    }

    fn oldest_archived_block(&self) -> Result<Option<BlockNumber>, StoreError> {
        if let Some(first) = self.segments.first() {
            return Ok(Some(first.start_block));
        }
        Ok(self.bounds()?.lowest)
    }

    fn highest_archived_block(&self) -> Result<Option<BlockNumber>, StoreError> {
        Ok(self
            .bounds()?
            .highest
            .or_else(|| self.segments.last().map(|s| s.end_block)))
    }

    fn supports_proofs(&self) -> bool {
        matches!(self.mode, ArchiveMode::Full | ArchiveMode::Sparse)
    }

    fn needs_trie_diffs(&self) -> bool {
        matches!(self.mode, ArchiveMode::Full | ArchiveMode::Sparse)
    }

    /// Plain archives keep no trie history; sparse ones keep it only at checkpoints, which a
    /// window ends at, and rebuild an uncomputed storage root from flat history (see
    /// `crate::sparse`). Full archives need every block's trie nodes.
    fn deferred_merkle_stride(&self) -> Option<u64> {
        match self.mode {
            ArchiveMode::Full => None,
            ArchiveMode::Plain => Some(0),
            ArchiveMode::Sparse => Some(self.stride),
        }
    }

    fn known_storage_slot_hashes(&self, hashed_address: H256) -> Result<Vec<H256>, StoreError> {
        let mut slots: Vec<H256> = Vec::new();
        let scan_db = |db: &DB, slots: &mut Vec<H256>| -> Result<(), StoreError> {
            let cf = column_family(db, STORAGE_FLAT_HISTORY)?;
            let mut opts = ReadOptions::default();
            opts.set_total_order_seek(true);
            let mut last_slot: Option<H256> = None;

            match self.schema {
                HistorySchema::V2 => {
                    let prefix = hashed_address.as_bytes();
                    let iter = db.iterator_cf_opt(
                        cf,
                        opts,
                        rocksdb::IteratorMode::From(prefix, rocksdb::Direction::Forward),
                    );
                    for item in iter {
                        let (key, _) = item.map_err(|e| StoreError::Custom(e.to_string()))?;
                        if !key.starts_with(prefix) {
                            break;
                        }
                        if key.len() != 68 {
                            continue;
                        }
                        let slot = H256::from_slice(&key[32..64]);
                        if last_slot != Some(slot) {
                            last_slot = Some(slot);
                            slots.push(slot);
                        }
                    }
                }
                HistorySchema::V1 => {
                    let acct_nibbles = account_leaf_key(hashed_address);
                    let mut prefix = [0u8; 66];
                    prefix[..65].copy_from_slice(&acct_nibbles);
                    prefix[65] = 0x11;
                    let iter = db.iterator_cf_opt(
                        cf,
                        opts,
                        rocksdb::IteratorMode::From(&prefix, rocksdb::Direction::Forward),
                    );
                    for item in iter {
                        let (key, _) = item.map_err(|e| StoreError::Custom(e.to_string()))?;
                        if !key.starts_with(&prefix) {
                            break;
                        }
                        if key.len() < 131 {
                            continue;
                        }
                        let mut raw = [0u8; 32];
                        for (i, byte) in raw.iter_mut().enumerate() {
                            *byte = (key[66 + i * 2] << 4) | (key[66 + i * 2 + 1] & 0x0f);
                        }
                        let slot = H256::from(raw);
                        if last_slot != Some(slot) {
                            last_slot = Some(slot);
                            slots.push(slot);
                        }
                    }
                }
            }
            Ok(())
        };
        for seg in &self.segments {
            scan_db(&seg.db, &mut slots)?;
        }
        scan_db(&self.db, &mut slots)?;
        if !self.segments.is_empty() {
            slots.sort_unstable();
            slots.dedup();
        }
        Ok(slots)
    }

    fn has_historical_state(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: &dyn StorageReadView,
    ) -> Result<bool, StoreError> {
        Self::version_holds(
            &self.pinned_snapshot(),
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot,
        )
    }

    fn state_view(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: Arc<dyn StorageReadView>,
    ) -> Result<Option<Box<dyn HistoricalStateView>>, StoreError> {
        let cache_epoch = self.native_merkle_cache.current_epoch();
        let Some(reader) = self.open_reader(
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot,
        )?
        else {
            return Ok(None);
        };
        let lowest_block = reader.archive.effective_lowest_block()?.unwrap_or(0);
        let tries = match self.mode {
            ArchiveMode::Plain => Tries::None,
            ArchiveMode::Full => Tries::Direct,
            ArchiveMode::Sparse if reader.live_snapshot.state_root().is_some() => {
                Tries::NativeSparse(Arc::new(NativeSparseTries::with_cache_and_bounds(
                    reader.clone(),
                    state_root,
                    lowest_block,
                    Arc::clone(&self.native_merkle_cache),
                    cache_epoch,
                )))
            }
            ArchiveMode::Sparse => match self.sparse_checkpoint(&reader)? {
                None => Tries::Direct,
                Some(checkpoint) => Tries::Sparse(Arc::new(SparseTries::new(
                    reader.clone(),
                    checkpoint,
                    state_root,
                    self.overlay_cache.clone(),
                    flat_changes_chunk_size(self.stride),
                ))),
            },
        };
        Ok(Some(Box::new(ArchiveStateView::new(reader, tries))))
    }
}

/// The directory [`RocksDbArchiveStore::merge_eras_from`] writes its files in, inside the
/// archive's own.
const MERGE_DIR: &str = "merge";

impl RocksDbArchiveStore {
    /// Returns the verified SnapSync pivot identity recorded when this archive started above
    /// genesis awaiting historical backfill, or `None` if it started at genesis or backfill has
    /// already been joined.
    pub fn pivot_base(&self) -> Result<Option<ArchivePivotBase>, StoreError> {
        self.db
            .get_cf(self.cf(ARCHIVE_META)?, PIVOT_BASE_KEY)
            .map_err(rocksdb_error)?
            .map(|bytes| ArchivePivotBase::decode(&bytes))
            .transpose()
    }

    /// Atomically verifies and prepends a completed historical backfill archive (`[0..=P]`) onto
    /// a live SnapSynced archive (`[P..=T]`), expanding servable coverage from `[P..=T]` to
    /// `[0..=T]` with zero re-sync of post-pivot blocks.
    ///
    /// Verification gates enforced BEFORE writing a single record:
    /// 1. Matching `mode`, `schema`, and (for `Sparse`) `stride`.
    /// 2. Exact contiguous genesis-through-pivot join (`backfill.lowest == 0`,
    ///    `backfill.highest == self.lowest == P`) with a matching `PIVOT_BASE_KEY` on `self`.
    /// 3. `backfill_end_state_root == expected_pivot_state_root`, matching `self.pivot_base()`.
    /// 4. `backfill`'s `HEADER_TAG` at block `P` has `block_hash == expected_pivot_hash`.
    /// 5. In `Sparse` mode: `backfill`'s resolved `MERKLE_BLOCK_ROOT[P]` matches `self`'s.
    /// 6. Every streamed key in every CF is decoded and verified to have `block <= P` BEFORE any
    ///    write is staged so a corrupt backfill can never leak stray post-pivot records into live
    ///    post-pivot reads.
    ///
    /// Crash safety: `bounds.lowest` remains `P` until the final synced metadata write, so
    /// concurrent readers never observe partial pre-pivot history and retries are idempotent.
    /// Returns `true` if this archive holds any rows in legacy RocksDB trie history CFs
    /// (`account_trie_history` or `storage_trie_history`). EthrexDB v6 archives keep these empty.
    pub fn has_legacy_trie_history(&self) -> Result<bool, StoreError> {
        for name in [ACCOUNT_TRIE_HISTORY, STORAGE_TRIE_HISTORY] {
            let Ok(cf) = self.cf(name) else {
                continue;
            };
            let mut opts = ReadOptions::default();
            opts.fill_cache(false);
            let mut it = self.db.raw_iterator_cf_opt(cf, opts);
            it.seek_to_first();
            it.status().map_err(rocksdb_error)?;
            if it.valid() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns `true` if this archive holds any native EthrexDB v6 Merkle commitments
    /// (`merkle_checkpoints`, `merkle_state_history`, `merkle_block_root`, or `merkle_dirty_prefixes`).
    pub fn has_native_merkle_data(&self) -> Result<bool, StoreError> {
        for name in [
            MERKLE_CHECKPOINTS,
            MERKLE_STATE_HISTORY,
            MERKLE_BLOCK_ROOT,
            MERKLE_DIRTY_PREFIXES,
        ] {
            let Ok(cf) = self.cf(name) else {
                continue;
            };
            let mut opts = ReadOptions::default();
            opts.fill_cache(false);
            let mut it = self.db.raw_iterator_cf_opt(cf, opts);
            it.seek_to_first();
            it.status().map_err(rocksdb_error)?;
            if it.valid() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Verifies that a complete native Merkle anchor exists at `block_number` matching
    /// `(block_hash, state_root)`: manifest in `MERKLE_CHECKPOINTS`, root summary in
    /// `MERKLE_BLOCK_ROOT`, and all 16 decodable shards in `MERKLE_STATE_HISTORY`.
    pub fn verify_native_anchor(
        &self,
        block_number: BlockNumber,
        block_hash: H256,
        state_root: H256,
    ) -> Result<(), StoreError> {
        let snap = self.pinned_snapshot();
        let manifest_bytes = snap
            .get_for_block(MERKLE_CHECKPOINTS, block_number, &block_number.to_be_bytes())?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "sparse archive is missing MERKLE_CHECKPOINTS manifest at anchor block {block_number}"
                ))
            })?;
        let manifest = MerkleCheckpointManifest::decode(&manifest_bytes)?;
        if manifest.block_number != block_number
            || manifest.block_hash != block_hash
            || manifest.state_root != state_root
        {
            return Err(StoreError::Custom(format!(
                "sparse archive anchor manifest at block {block_number} has ({}, {:#x}, {:#x}), \
                 expected ({block_number}, {block_hash:#x}, {state_root:#x})",
                manifest.block_number, manifest.block_hash, manifest.state_root
            )));
        }
        let root_summary =
            crate::native_merkle::load_block_root_summary(&snap, block_number, block_number)?
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "sparse archive is missing MERKLE_BLOCK_ROOT at anchor block {block_number}"
                    ))
                })?;
        let _ = root_summary;
        for shard in 0..NATIVE_STATE_SHARDS {
            let Some(_) = crate::native_merkle::load_checkpoint_state_shard(
                &snap,
                block_number,
                shard as u8,
            )?
            else {
                return Err(StoreError::Custom(format!(
                    "sparse archive is missing MERKLE_STATE_HISTORY shard {shard:#x} at anchor block {block_number}"
                )));
            };
        }
        Ok(())
    }

    /// Verifies complete, strictly bounded native sparse Merkle coverage for `[start_block..=end_block]`:
    /// - All four active native CFs (`MERKLE_CHECKPOINTS`, `MERKLE_STATE_HISTORY`,
    ///   `MERKLE_BLOCK_ROOT`, `MERKLE_DIRTY_PREFIXES`) must exist.
    /// - Every stride-aligned block in `[start_block..=end_block]` (plus `start_block` itself when
    ///   it is a non-genesis pivot) must have a valid `MERKLE_CHECKPOINTS` manifest and all 16
    ///   `MERKLE_STATE_HISTORY` shards; no out-of-range checkpoints or shards may exist.
    /// - Every block in `[start_block..=end_block]` must have a decodable `MERKLE_BLOCK_ROOT` row
    ///   with no gaps or out-of-range keys.
    /// - Every executed transition block in `(start_block..=end_block]` must have a decodable
    ///   `MERKLE_DIRTY_PREFIXES` row, and `start_block` itself must NOT carry a dirty-prefix row
    ///   (neither genesis nor a checkpoint pivot executes a transition into `start_block`).
    ///
    /// Verifies complete native sparse Merkle coverage across `[start_block..=end_block]` and
    /// cryptographically authenticates checkpoint shard commitments against `MERKLE_BLOCK_ROOT`.
    pub fn verify_native_sparse_coverage(
        &self,
        start_block: BlockNumber,
        end_block: BlockNumber,
    ) -> Result<(), StoreError> {
        self.verify_native_sparse_coverage_with_headers(start_block, end_block, None, None)
    }

    /// Like [`Self::verify_native_sparse_coverage`], additionally resolving singleton leaves via
    /// `live_disk` (`(disk_view, disk_edge)`) so 100% of checkpoint shards are authenticated
    /// against `MERKLE_BLOCK_ROOT` and `MERKLE_CHECKPOINTS`.
    pub fn verify_native_sparse_coverage_with_disk(
        &self,
        start_block: BlockNumber,
        end_block: BlockNumber,
        live_disk: Option<(Arc<dyn StorageReadView>, BlockNumber)>,
    ) -> Result<(), StoreError> {
        self.verify_native_sparse_coverage_with_headers(start_block, end_block, live_disk, None)
    }

    /// Full cryptographic verification of native sparse Merkle coverage across
    /// `start_block..=end_block`, authenticating `MERKLE_CHECKPOINTS` manifests against canonical
    /// store headers (when supplied) and recombining all 16 `MERKLE_STATE_HISTORY` shards into the
    /// complete state root checked against `MERKLE_CHECKPOINTS.state_root` and `MERKLE_BLOCK_ROOT`.
    #[allow(clippy::type_complexity)]
    pub fn verify_native_sparse_coverage_with_headers(
        &self,
        start_block: BlockNumber,
        end_block: BlockNumber,
        live_disk: Option<(Arc<dyn StorageReadView>, BlockNumber)>,
        canonical_header: Option<&dyn Fn(BlockNumber) -> Result<(H256, H256), StoreError>>,
    ) -> Result<(), StoreError> {
        if self.mode != ArchiveMode::Sparse {
            return Ok(());
        }
        let Some(stride) = self.trie_stride() else {
            return Err(StoreError::Custom(
                "sparse archive is missing trie checkpoint stride".to_string(),
            ));
        };
        if stride == 0 {
            return Err(StoreError::Custom(
                "sparse archive has zero trie checkpoint stride".to_string(),
            ));
        }
        if start_block > end_block {
            return Err(StoreError::Custom(format!(
                "invalid native sparse coverage range {start_block}..={end_block}"
            )));
        }
        for name in [
            MERKLE_CHECKPOINTS,
            MERKLE_STATE_HISTORY,
            MERKLE_BLOCK_ROOT,
            MERKLE_DIRTY_PREFIXES,
        ] {
            let _ = self.cf(name)?;
        }

        let scan_opts = || {
            let mut opts = ReadOptions::default();
            opts.fill_cache(false);
            opts.set_total_order_seek(true);
            opts
        };

        // 1. Checkpoints: every stride multiple in [start_block, end_block] (and start_block itself).
        let mut expected_ckpts = Vec::new();
        if start_block == 0 || start_block.is_multiple_of(stride) {
            let mut b = start_block;
            while b <= end_block {
                expected_ckpts.push(b);
                let Some(next) = b.checked_add(stride) else {
                    break;
                };
                b = next;
            }
        } else {
            expected_ckpts.push(start_block);
            let next_mult = start_block.saturating_add(stride - (start_block % stride));
            let mut b = next_mult;
            while b <= end_block {
                expected_ckpts.push(b);
                let Some(next) = b.checked_add(stride) else {
                    break;
                };
                b = next;
            }
        }
        let ckpt_set: std::collections::HashSet<u64> = expected_ckpts.iter().copied().collect();

        let mut seen_ckpts = Vec::with_capacity(expected_ckpts.len());
        let mut ckpt_manifests: std::collections::HashMap<u64, MerkleCheckpointManifest> =
            std::collections::HashMap::with_capacity(expected_ckpts.len());
        {
            let mut it = self
                .db
                .raw_iterator_cf_opt(self.cf(MERKLE_CHECKPOINTS)?, scan_opts());
            it.seek_to_first();
            while it.valid() {
                let k = it.key().ok_or_else(|| {
                    StoreError::Custom("MERKLE_CHECKPOINTS iterator missing key".to_string())
                })?;
                let v = it.value().ok_or_else(|| {
                    StoreError::Custom("MERKLE_CHECKPOINTS iterator missing value".to_string())
                })?;
                if k.len() != 8 {
                    return Err(StoreError::Custom(format!(
                        "malformed MERKLE_CHECKPOINTS key length {}",
                        k.len()
                    )));
                }
                let blk = u64::from_be_bytes(k.try_into().expect("8 bytes"));
                let manifest = MerkleCheckpointManifest::decode(v)?;
                if manifest.block_number != blk {
                    return Err(StoreError::Custom(format!(
                        "MERKLE_CHECKPOINTS key {blk} disagrees with manifest block {}",
                        manifest.block_number
                    )));
                }
                if usize::from(manifest.anchor_depth) != NATIVE_ANCHOR_DEPTH {
                    return Err(StoreError::Custom(format!(
                        "MERKLE_CHECKPOINTS at block {blk} has unsupported anchor_depth {} (expected {NATIVE_ANCHOR_DEPTH})",
                        manifest.anchor_depth
                    )));
                }
                if let Some(lookup_hdr) = canonical_header {
                    let (hdr_hash, hdr_root) = lookup_hdr(blk)?;
                    if manifest.block_hash != hdr_hash || manifest.state_root != hdr_root {
                        return Err(StoreError::Custom(format!(
                            "MERKLE_CHECKPOINTS at block {blk} ({:#x}, root {:#x}) mismatches canonical header ({hdr_hash:#x}, root {hdr_root:#x})",
                            manifest.block_hash, manifest.state_root
                        )));
                    }
                }
                seen_ckpts.push(blk);
                ckpt_manifests.insert(blk, manifest);
                it.next();
            }
            it.status().map_err(rocksdb_error)?;
        }
        if seen_ckpts != expected_ckpts {
            return Err(StoreError::Custom(format!(
                "MERKLE_CHECKPOINTS coverage mismatch for {start_block}..={end_block}: found {} \
                 anchors, expected {}",
                seen_ckpts.len(),
                expected_ckpts.len()
            )));
        }

        // 2. Per-block root summaries: contiguous [start_block..=end_block], no gaps or extras.
        //    Capture the resolved `HistoricalRootSummary` at every checkpoint block so step 3 can
        //    cryptographically authenticate every interior `MERKLE_STATE_HISTORY` shard against it.
        let mut ckpt_root_summaries: std::collections::HashMap<u64, HistoricalRootSummary> =
            std::collections::HashMap::with_capacity(expected_ckpts.len());
        {
            let mut it = self
                .db
                .raw_iterator_cf_opt(self.cf(MERKLE_BLOCK_ROOT)?, scan_opts());
            it.seek_to_first();
            let mut expected_blk = start_block;
            let mut count = 0u64;
            let mut last_resolved: Option<HistoricalRootSummary> = None;
            while it.valid() {
                let k = it.key().ok_or_else(|| {
                    StoreError::Custom("MERKLE_BLOCK_ROOT iterator missing key".to_string())
                })?;
                let v = it.value().ok_or_else(|| {
                    StoreError::Custom("MERKLE_BLOCK_ROOT iterator missing value".to_string())
                })?;
                if k.len() != 8 {
                    return Err(StoreError::Custom(format!(
                        "malformed MERKLE_BLOCK_ROOT key length {}",
                        k.len()
                    )));
                }
                let blk = u64::from_be_bytes(k.try_into().expect("8 bytes"));
                if blk != expected_blk || blk > end_block {
                    return Err(StoreError::Custom(format!(
                        "MERKLE_BLOCK_ROOT coverage mismatch in {start_block}..={end_block}: \
                         found block {blk}, expected {expected_blk}"
                    )));
                }
                let decoded = HistoricalRootSummary::decode(v)?;
                let resolved = match decoded {
                    HistoricalRootSummary::SameAsParent => last_resolved.clone().ok_or_else(|| {
                        StoreError::Custom(format!(
                            "MERKLE_BLOCK_ROOT at {blk} is SameAsParent without a preceding resolved root"
                        ))
                    })?,
                    other => {
                        last_resolved = Some(other.clone());
                        other
                    }
                };
                if ckpt_set.contains(&blk) {
                    ckpt_root_summaries.insert(blk, resolved);
                }
                count += 1;
                expected_blk = expected_blk.saturating_add(1);
                it.next();
            }
            it.status().map_err(rocksdb_error)?;
            let expected_count = end_block.saturating_sub(start_block).saturating_add(1);
            if count != expected_count {
                return Err(StoreError::Custom(format!(
                    "incomplete MERKLE_BLOCK_ROOT coverage in {start_block}..={end_block}: \
                     found {count}, expected {expected_count}"
                )));
            }
        }

        // 3. State-history shards: exactly 16 decodable shards per checkpoint, each authenticated
        //    against its checkpoint block's resolved `MERKLE_BLOCK_ROOT` summary.
        {
            let archive_snap = live_disk
                .as_ref()
                .map(|_| Arc::new(ArchiveSnapshot::new(&self.db)));
            let mut it = self
                .db
                .raw_iterator_cf_opt(self.cf(MERKLE_STATE_HISTORY)?, scan_opts());
            it.seek_to_first();
            let mut expected_iter = expected_ckpts
                .iter()
                .flat_map(|&blk| (0..NATIVE_STATE_SHARDS as u8).map(move |shard| (blk, shard)));
            let mut current_blk: Option<u64> = None;
            let mut single_non_empty_seen = false;
            let mut blk_skipped_singleton = false;
            let mut blk_level1: [HistoricalSubtree; 16] =
                std::array::from_fn(|_| HistoricalSubtree::Empty);

            let finalize_blk = |blk: u64,
                                single_non_empty_seen: bool,
                                blk_skipped_singleton: bool,
                                blk_level1: &[HistoricalSubtree; 16]|
             -> Result<(), StoreError> {
                if !blk_skipped_singleton {
                    if let Some(root_summary) = ckpt_root_summaries.get(&blk)
                        && matches!(root_summary, HistoricalRootSummary::Single(_))
                        && !single_non_empty_seen
                    {
                        return Err(StoreError::Custom(format!(
                            "corrupt MERKLE_STATE_HISTORY commitment at block {blk}: all 16 shards are empty under Single root"
                        )));
                    }
                    let has_l1_singleton = blk_level1
                        .iter()
                        .any(|s| matches!(s, HistoricalSubtree::Singleton { .. }));
                    if !has_l1_singleton || live_disk.is_some() {
                        let (recomputed_root, recomputed_summary) = if let (
                            Some((disk_view, disk_edge)),
                            Some(snap),
                        ) =
                            (live_disk.as_ref(), archive_snap.as_ref())
                        {
                            let reader = HistoryReader {
                                archive: Arc::clone(snap),
                                schema: self.schema,
                                target_block: blk,
                                disk_edge_block: *disk_edge,
                                live_snapshot: Arc::clone(disk_view),
                            };
                            crate::native_merkle::combine_level1_to_root(
                                blk_level1,
                                &mut |acct_hash| {
                                    let acct_key = crate::view::account_leaf_key(acct_hash);
                                    reader
                                            .lookup(HistoryCf::AccountFlat, &acct_key)?
                                            .ok_or_else(|| {
                                                StoreError::Custom(format!(
                                                    "missing singleton account {acct_hash:#x} at checkpoint block {blk}"
                                                ))
                                            })
                                },
                                &mut Vec::new(),
                            )?
                        } else {
                            crate::native_merkle::combine_level1_to_root(
                                blk_level1,
                                &mut |k| {
                                    Err(StoreError::Custom(format!(
                                        "unexpected singleton lookup {k:#x} at block {blk} without live disk"
                                    )))
                                },
                                &mut Vec::new(),
                            )?
                        };
                        if let Some(expected_summary) = ckpt_root_summaries.get(&blk)
                            && &recomputed_summary != expected_summary
                        {
                            return Err(StoreError::Custom(format!(
                                "corrupt MERKLE_STATE_HISTORY root summary at block {blk}: reconstructed level-1 summary mismatches MERKLE_BLOCK_ROOT"
                            )));
                        }
                        if let Some(manifest) = ckpt_manifests.get(&blk)
                            && recomputed_root != manifest.state_root
                        {
                            return Err(StoreError::Custom(format!(
                                "corrupt MERKLE_STATE_HISTORY root at block {blk}: reconstructed state_root {recomputed_root:#x} mismatches checkpoint manifest {:#x}",
                                manifest.state_root
                            )));
                        }
                    }
                }
                Ok(())
            };

            while it.valid() {
                let k = it.key().ok_or_else(|| {
                    StoreError::Custom("MERKLE_STATE_HISTORY iterator missing key".to_string())
                })?;
                let v = it.value().ok_or_else(|| {
                    StoreError::Custom("MERKLE_STATE_HISTORY iterator missing value".to_string())
                })?;
                if k.len() != 9 {
                    return Err(StoreError::Custom(format!(
                        "malformed MERKLE_STATE_HISTORY key length {}",
                        k.len()
                    )));
                }
                let blk = u64::from_be_bytes(k[..8].try_into().expect("8 bytes"));
                let shard = k[8];
                let Some((exp_blk, exp_shard)) = expected_iter.next() else {
                    return Err(StoreError::Custom(format!(
                        "unexpected extra MERKLE_STATE_HISTORY entry ({blk}, shard {shard:#x}) \
                         outside {start_block}..={end_block}"
                    )));
                };
                if (blk, shard) != (exp_blk, exp_shard) {
                    return Err(StoreError::Custom(format!(
                        "MERKLE_STATE_HISTORY mismatch: found ({blk}, shard {shard:#x}), \
                         expected ({exp_blk}, shard {exp_shard:#x})"
                    )));
                }
                if current_blk != Some(blk) {
                    if let Some(prev_blk) = current_blk {
                        finalize_blk(
                            prev_blk,
                            single_non_empty_seen,
                            blk_skipped_singleton,
                            &blk_level1,
                        )?;
                    }
                    current_blk = Some(blk);
                    single_non_empty_seen = false;
                    blk_skipped_singleton = false;
                    blk_level1 = std::array::from_fn(|_| HistoricalSubtree::Empty);
                }
                let shard_l3 = crate::native_merkle::decode_state_shard(v).map_err(|err| {
                    StoreError::Custom(format!(
                        "corrupt MERKLE_STATE_HISTORY payload at ({blk}, shard {shard:#x}): {err}"
                    ))
                })?;
                // Validate that every non-empty bucket's key / branch_path actually belongs to its
                // exact 3-nibble `(shard, n1, n2)` bucket prefix before combining, preventing a
                // misplaced singleton or branch from hashing to the right root while failing later
                // prefix-routed proof lookups.
                for (b_idx, subtree) in shard_l3.iter().enumerate() {
                    let n1 = (b_idx >> 4) as u8;
                    let n2 = (b_idx & 0x0f) as u8;
                    let expected_b0 = (shard << 4) | n1;
                    match subtree {
                        HistoricalSubtree::Empty => {}
                        HistoricalSubtree::Singleton { key } => {
                            if key.0[0] != expected_b0 || (key.0[1] >> 4) != n2 {
                                return Err(StoreError::Custom(format!(
                                    "misplaced MERKLE_STATE_HISTORY singleton {key:#x} at ({blk}, shard {shard:#x}, bucket {b_idx:#04x})"
                                )));
                            }
                        }
                        HistoricalSubtree::Branch { branch_path, .. } => {
                            if branch_path.len() < 3
                                || branch_path[0] != shard
                                || branch_path[1] != n1
                                || branch_path[2] != n2
                            {
                                return Err(StoreError::Custom(format!(
                                    "misplaced MERKLE_STATE_HISTORY branch path {branch_path:?} at ({blk}, shard {shard:#x}, bucket {b_idx:#04x})"
                                )));
                            }
                        }
                    }
                }
                let has_singleton = shard_l3
                    .iter()
                    .any(|s| matches!(s, HistoricalSubtree::Singleton { .. }));
                let can_combine = !has_singleton || live_disk.is_some();
                if !can_combine {
                    blk_skipped_singleton = true;
                } else {
                    let computed = if let (Some((disk_view, disk_edge)), Some(snap)) =
                        (live_disk.as_ref(), archive_snap.as_ref())
                    {
                        let reader = HistoryReader {
                            archive: Arc::clone(snap),
                            schema: self.schema,
                            target_block: blk,
                            disk_edge_block: *disk_edge,
                            live_snapshot: Arc::clone(disk_view),
                        };
                        crate::native_merkle::combine_shard_level3(
                            shard,
                            &shard_l3,
                            &mut |acct_hash| {
                                let acct_key = crate::view::account_leaf_key(acct_hash);
                                reader
                                    .lookup(HistoryCf::AccountFlat, &acct_key)?
                                    .ok_or_else(|| {
                                        StoreError::Custom(format!(
                                            "missing singleton account {acct_hash:#x} at checkpoint block {blk} shard {shard:#x}"
                                        ))
                                    })
                            },
                            &mut Vec::new(),
                        )?
                    } else {
                        crate::native_merkle::combine_shard_level3(
                            shard,
                            &shard_l3,
                            &mut |k| {
                                Err(StoreError::Custom(format!(
                                    "unexpected singleton lookup {k:#x} without live disk"
                                )))
                            },
                            &mut Vec::new(),
                        )?
                    };
                    if let Some(root_summary) = ckpt_root_summaries.get(&blk) {
                        match root_summary {
                            HistoricalRootSummary::Empty => {
                                if !computed.is_empty() {
                                    return Err(StoreError::Custom(format!(
                                        "corrupt MERKLE_STATE_HISTORY commitment at ({blk}, shard {shard:#x}): non-empty shard under Empty root"
                                    )));
                                }
                            }
                            HistoricalRootSummary::Branch16(expected_shards) => {
                                if computed != expected_shards[usize::from(shard)] {
                                    return Err(StoreError::Custom(format!(
                                        "corrupt MERKLE_STATE_HISTORY commitment at ({blk}, shard {shard:#x}): shard summary mismatches MERKLE_BLOCK_ROOT"
                                    )));
                                }
                            }
                            HistoricalRootSummary::Single(expected_single) => {
                                if !computed.is_empty() {
                                    if single_non_empty_seen || &computed != expected_single {
                                        return Err(StoreError::Custom(format!(
                                            "corrupt MERKLE_STATE_HISTORY commitment at ({blk}, shard {shard:#x}): shard summary mismatches Single root"
                                        )));
                                    }
                                    single_non_empty_seen = true;
                                }
                            }
                            HistoricalRootSummary::SameAsParent => unreachable!(),
                        }
                    }
                    blk_level1[usize::from(shard)] = computed;
                }
                it.next();
            }
            it.status().map_err(rocksdb_error)?;
            if let Some((missing_blk, missing_shard)) = expected_iter.next() {
                return Err(StoreError::Custom(format!(
                    "missing MERKLE_STATE_HISTORY entry ({missing_blk}, shard {missing_shard:#x}) \
                     in {start_block}..={end_block}"
                )));
            }
            if let Some(last_blk) = current_blk {
                finalize_blk(
                    last_blk,
                    single_non_empty_seen,
                    blk_skipped_singleton,
                    &blk_level1,
                )?;
            }
        }

        // 4. Dirty-prefix records: strictly (start_block..=end_block] (never at start_block).
        {
            let mut it = self
                .db
                .raw_iterator_cf_opt(self.cf(MERKLE_DIRTY_PREFIXES)?, scan_opts());
            it.seek_to_first();
            let mut expected_blk = start_block.saturating_add(1);
            let mut count = 0u64;
            while it.valid() {
                let k = it.key().ok_or_else(|| {
                    StoreError::Custom("MERKLE_DIRTY_PREFIXES iterator missing key".to_string())
                })?;
                let v = it.value().ok_or_else(|| {
                    StoreError::Custom("MERKLE_DIRTY_PREFIXES iterator missing value".to_string())
                })?;
                if k.len() != 8 {
                    return Err(StoreError::Custom(format!(
                        "malformed MERKLE_DIRTY_PREFIXES key length {}",
                        k.len()
                    )));
                }
                let blk = u64::from_be_bytes(k.try_into().expect("8 bytes"));
                if blk == start_block {
                    return Err(StoreError::Custom(format!(
                        "unexpected MERKLE_DIRTY_PREFIXES record at era start/pivot block {start_block}"
                    )));
                }
                if blk != expected_blk || blk > end_block {
                    return Err(StoreError::Custom(format!(
                        "MERKLE_DIRTY_PREFIXES coverage mismatch in ({start_block}..={end_block}]: \
                         found block {blk}, expected {expected_blk}"
                    )));
                }
                let _ = crate::native_merkle::DirtyBucketSet::decode(v)?;
                count += 1;
                expected_blk = expected_blk.saturating_add(1);
                it.next();
            }
            it.status().map_err(rocksdb_error)?;
            let expected_count = end_block.saturating_sub(start_block);
            if count != expected_count {
                return Err(StoreError::Custom(format!(
                    "incomplete MERKLE_DIRTY_PREFIXES coverage in ({start_block}..={end_block}]: \
                     found {count}, expected {expected_count}"
                )));
            }
        }

        Ok(())
    }

    pub fn prepend_verified_backfill(
        &self,
        backfill: &RocksDbArchiveStore,
        backfill_end_state_root: H256,
        expected_pivot_hash: H256,
        expected_pivot_state_root: H256,
    ) -> Result<u64, StoreError> {
        self.prepend_verified_era(
            backfill,
            backfill_end_state_root,
            expected_pivot_hash,
            expected_pivot_state_root,
            None,
        )
    }

    /// Atomically verifies and prepends a completed historical era archive (`[A..=P]`) onto a
    /// live/target archive anchored at `P` (`[P..=T]`), expanding servable coverage to `[A..=T]`.
    /// When `new_pivot` is `None`, `A` must be `0` (genesis), `PIVOT_BASE_KEY` is cleared, and
    /// `PENDING_EARLIEST_FLOOR_KEY` is staged. When `new_pivot` is `Some(next_pivot)`, `A` must
    /// equal `next_pivot.block_number > 0` and `PIVOT_BASE_KEY` advances downward to `next_pivot`.
    pub fn prepend_verified_era(
        &self,
        backfill: &RocksDbArchiveStore,
        backfill_end_state_root: H256,
        expected_pivot_hash: H256,
        expected_pivot_state_root: H256,
        new_pivot: Option<ArchivePivotBase>,
    ) -> Result<u64, StoreError> {
        self.require_no_segments()?;
        backfill.require_no_segments()?;
        let _writer = self.writer.lock().map_err(lock_error)?;
        if self.read_pending()?.is_some() {
            return Err(StoreError::Custom(
                "cannot prepend backfill while live archive has a pending reorg".to_string(),
            ));
        }
        if backfill.schema != self.schema {
            return Err(StoreError::Custom(format!(
                "backfill archive layout version {} does not match live archive layout version {}",
                backfill.schema.version(),
                self.schema.version()
            )));
        }
        if backfill.mode != self.mode
            || (self.mode == ArchiveMode::Sparse && backfill.stride != self.stride)
        {
            return Err(StoreError::Custom(format!(
                "backfill archive mode/stride ({}/{}) does not match live archive ({}/{})",
                backfill.mode, backfill.stride, self.mode, self.stride
            )));
        }
        let mut own_bounds = self.bounds()?;
        let Some(pivot_num) = own_bounds.lowest else {
            return Err(StoreError::Custom(
                "live archive has no lowest block recorded; cannot prepend backfill".to_string(),
            ));
        };
        let Some(pivot) = self.pivot_base()? else {
            return Err(StoreError::Custom(format!(
                "live archive at lowest block {pivot_num} has no verified SnapSync pivot_base recorded"
            )));
        };
        if pivot.block_number != pivot_num
            || pivot.block_hash != expected_pivot_hash
            || pivot.state_root != expected_pivot_state_root
        {
            return Err(StoreError::Custom(format!(
                "backfill pivot ({pivot_num}, {expected_pivot_hash:#x}, {expected_pivot_state_root:#x}) \
                 does not match live archive pivot_base ({}, {:#x}, {:#x})",
                pivot.block_number, pivot.block_hash, pivot.state_root
            )));
        }
        if backfill_end_state_root != expected_pivot_state_root {
            return Err(StoreError::Custom(format!(
                "backfill end state root {backfill_end_state_root:#x} does not match expected \
                 pivot state root {expected_pivot_state_root:#x}"
            )));
        }

        // Pin ONE consistent snapshot of `backfill` for ALL metadata checks and CF streaming.
        let bf_snap = ArchiveSnapshot::new(&backfill.db);
        if bf_snap.get(ARCHIVE_META, PENDING_REORG_KEY)?.is_some() {
            return Err(StoreError::Custom(
                "cannot prepend a backfill archive that has a pending reorg".to_string(),
            ));
        }
        let bf_lowest = bf_snap
            .get(ARCHIVE_META, LOWEST_BLOCK_KEY)?
            .map(|b| decode_be8(&b, "backfill lowest block"))
            .transpose()?;
        let bf_highest = bf_snap
            .get(ARCHIVE_META, HIGHEST_BLOCK_KEY)?
            .map(|b| decode_be8(&b, "backfill highest block"))
            .transpose()?;
        let expected_new_lowest = new_pivot.as_ref().map_or(0, |p| p.block_number);
        if let Some(ref np) = new_pivot
            && (np.block_number == 0 || np.block_number >= pivot_num)
        {
            return Err(StoreError::Custom(format!(
                "invalid intermediate new_pivot {} for target pivot {pivot_num}",
                np.block_number
            )));
        }
        if bf_lowest != Some(expected_new_lowest) {
            return Err(StoreError::Custom(format!(
                "backfill archive must start at block {expected_new_lowest}, found lowest {:?}",
                bf_lowest
            )));
        }
        if bf_highest != Some(pivot_num) {
            return Err(StoreError::Custom(format!(
                "backfill archive ends at {:?}, which does not meet live archive pivot {pivot_num}",
                bf_highest
            )));
        }
        if pivot_num == 0 {
            return Err(StoreError::Custom(
                "live archive already starts at genesis (block 0)".to_string(),
            ));
        }

        // Verify backfill's canonical block hash at `pivot_num` from the pinned snapshot.
        let bf_hdr_bytes = bf_snap
            .get(BLOCK_REVERSE_INDEX, &index_key(pivot_num, HEADER_TAG))?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "backfill archive is missing HEADER_TAG for pivot block {pivot_num}"
                ))
            })?;
        let bf_hdr = BlockHeaderRecord::decode(&bf_hdr_bytes)?;
        if bf_hdr.block_hash != expected_pivot_hash {
            return Err(StoreError::Custom(format!(
                "backfill archive block {pivot_num} hash {:#x} != expected pivot hash {expected_pivot_hash:#x}",
                bf_hdr.block_hash
            )));
        }

        // In sparse mode, verify native Merkle root summary continuity at `pivot_num`
        // (resolving `SameAsParent` in case `pivot_num` was an empty block), plus full native
        // sparse coverage on `backfill` when native Merkle CFs are in use.
        if self.mode == ArchiveMode::Sparse {
            let bf_root = crate::native_merkle::load_block_root_summary(
                &bf_snap,
                pivot_num,
                expected_new_lowest,
            )?;
            let own_root = crate::native_merkle::load_block_root_summary(
                &ArchiveSnapshot::new(&self.db),
                pivot_num,
                pivot_num,
            )?;
            if bf_root.is_none() || own_root.is_none() || bf_root != own_root {
                return Err(StoreError::Custom(format!(
                    "sparse backfill MERKLE_BLOCK_ROOT mismatch at pivot block {pivot_num}"
                )));
            }
            if self.has_native_merkle_data()? || backfill.has_native_merkle_data()? {
                backfill.verify_native_sparse_coverage(expected_new_lowest, pivot_num)?;
                if let Some(ref np) = new_pivot {
                    backfill.verify_native_anchor(np.block_number, np.block_hash, np.state_root)?;
                }
            }
        }

        // Helper to decode and range-check the block height encoded in every backfill key so
        // stray post-pivot keys can never contaminate live post-pivot reads.
        let schema = self.schema;
        let decode_cf_block =
            |cf_name: &'static str, key: &[u8]| -> Result<BlockNumber, StoreError> {
                if cf_name == BLOCK_REVERSE_INDEX || NATIVE_MERKLE_CFS.contains(&cf_name) {
                    if key.len() < 8 {
                        return Err(StoreError::Custom(format!(
                            "malformed {cf_name} key length {} in backfill archive",
                            key.len()
                        )));
                    }
                    return Ok(u64::from_be_bytes(key[..8].try_into().expect("8 bytes")));
                }
                let hist_cf = match cf_name {
                    ACCOUNT_FLAT_HISTORY => HistoryCf::AccountFlat,
                    STORAGE_FLAT_HISTORY => HistoryCf::StorageFlat,
                    ACCOUNT_TRIE_HISTORY => HistoryCf::AccountTrie,
                    STORAGE_TRIE_HISTORY => HistoryCf::StorageTrie,
                    _ => {
                        return Err(StoreError::Custom(format!(
                            "unexpected backfill column family {cf_name}"
                        )));
                    }
                };
                let (_, block) = schema.decode_key(hist_cf, key).ok_or_else(|| {
                    StoreError::Custom(format!(
                        "malformed {cf_name} history key in backfill archive"
                    ))
                })?;
                Ok(block)
            };

        // Stream all backfill column families from the single pinned snapshot into `self` in
        // bounded WriteBatches while keeping `bounds.lowest == Some(pivot_num)` so concurrent
        // readers remain strictly isolated.
        let mut cf_names: Vec<&'static str> = HISTORY_COLUMN_FAMILIES
            .iter()
            .copied()
            .chain([BLOCK_REVERSE_INDEX])
            .collect();
        for name in NATIVE_MERKLE_CFS {
            if self.cf(name).is_ok() && backfill.cf(name).is_ok() {
                cf_names.push(name);
            }
        }

        // Quick O(1) pre-flight check on block-indexed CFs for any stray keys > `pivot_num`.
        if let Some(after_pivot) = pivot_num.checked_add(1) {
            let after_be = after_pivot.to_be_bytes();
            for &name in &cf_names {
                if name == BLOCK_REVERSE_INDEX || NATIVE_MERKLE_CFS.contains(&name) {
                    let mut ro = ReadOptions::default();
                    ro.set_total_order_seek(true);
                    bf_snap.with_iterator(name, ro, |it| {
                        it.seek(after_be);
                        if it.valid() {
                            return Err(StoreError::Custom(format!(
                                "backfill archive contains stray record above pivot {pivot_num} in {name}"
                            )));
                        }
                        Ok(())
                    })?;
                }
            }
        }

        const BATCH_FLUSH_RECORDS: usize = 16_384;
        let write_opts = WriteOptions::default();

        // If an earlier backfill join was interrupted before publishing `LOWEST_BLOCK_KEY = 0`,
        // purge any uncommitted backfill rows so a retry against a replacement source can never
        // leave stale keys behind. Live blocks start strictly above `pivot_num`, so only the
        // live pivot's own sparse checkpoint (`MERKLE_CHECKPOINTS`, `MERKLE_STATE_HISTORY`,
        // `MERKLE_BLOCK_ROOT` at `pivot_num`) must be preserved; all other CFs can safely delete
        // `key_block <= pivot_num`.
        let meta_cf = self.cf(ARCHIVE_META)?;
        if self
            .db
            .get_cf(meta_cf, PENDING_BACKFILL_KEY)
            .map_err(rocksdb_error)?
            .is_some()
        {
            let mut del_batch = WriteBatch::default();
            let mut del_count = 0usize;
            for &name in &cf_names {
                let preserve_pivot_height = matches!(
                    name,
                    MERKLE_CHECKPOINTS | MERKLE_STATE_HISTORY | MERKLE_BLOCK_ROOT
                );
                let dst_cf = self.cf(name)?;
                let mut ro = ReadOptions::default();
                ro.set_total_order_seek(true);
                let mut it = self.db.raw_iterator_cf_opt(dst_cf, ro);
                it.seek_to_first();
                while it.valid() {
                    let Some(k) = it.key() else { break };
                    let key_block = decode_cf_block(name, k)?;
                    let should_delete = if preserve_pivot_height {
                        key_block < pivot_num
                    } else {
                        key_block <= pivot_num
                    };
                    if should_delete {
                        del_batch.delete_cf(dst_cf, k);
                        del_count += 1;
                        if del_count >= BATCH_FLUSH_RECORDS {
                            self.db
                                .write_opt(std::mem::take(&mut del_batch), &write_opts)
                                .map_err(rocksdb_error)?;
                            del_count = 0;
                        }
                    } else if name == BLOCK_REVERSE_INDEX || NATIVE_MERKLE_CFS.contains(&name) {
                        break;
                    }
                    it.next();
                }
                it.status().map_err(rocksdb_error)?;
            }
            if del_count > 0 {
                self.db
                    .write_opt(del_batch, &write_opts)
                    .map_err(rocksdb_error)?;
            }
        }

        // Durably record that a pre-pivot backfill copy is in progress BEFORE streaming any rows.
        let mut start_opts = WriteOptions::default();
        start_opts.set_sync(true);
        self.db
            .put_cf_opt(
                meta_cf,
                PENDING_BACKFILL_KEY,
                pivot_num.to_be_bytes(),
                &start_opts,
            )
            .map_err(rocksdb_error)?;

        let mut total_records = 0u64;
        let mut batch = WriteBatch::default();
        let mut batch_count = 0usize;

        for name in cf_names {
            let dst_cf = self.cf(name)?;
            let mut ro = ReadOptions::default();
            ro.set_total_order_seek(true);
            bf_snap.with_iterator(name, ro, |it| {
                it.seek_to_first();
                while it.valid() {
                    let (Some(k), Some(v)) = (it.key(), it.value()) else {
                        break;
                    };
                    let key_block = decode_cf_block(name, k)?;
                    if key_block > pivot_num {
                        return Err(StoreError::Custom(format!(
                            "backfill archive contains out-of-range record at block {key_block} > pivot {pivot_num} in {name}"
                        )));
                    }
                    // Check destination conflicts at the exact pivot boundary (`key_block == pivot_num`),
                    // preserving the live archive's verified full `MERKLE_BLOCK_ROOT[P]` when
                    // backfill stored `SameAsParent`.
                    if key_block == pivot_num
                        && let Some(existing) = self.db.get_cf(dst_cf, k).map_err(rocksdb_error)?
                    {
                        if name == MERKLE_BLOCK_ROOT && k == pivot_num.to_be_bytes() {
                            it.next();
                            continue;
                        }
                        if existing.as_slice() != v {
                            return Err(StoreError::Custom(format!(
                                "conflicting record in column family {name} during backfill join at pivot {pivot_num}"
                            )));
                        }
                    }
                    batch.put_cf(dst_cf, k, v);
                    batch_count += 1;
                    total_records = total_records.saturating_add(1);
                    if batch_count >= BATCH_FLUSH_RECORDS {
                        self.db
                            .write_opt(std::mem::take(&mut batch), &write_opts)
                            .map_err(rocksdb_error)?;
                        batch_count = 0;
                    }
                    it.next();
                }
                Ok(())
            })?;
        }
        if batch_count > 0 {
            self.db
                .write_opt(batch, &write_opts)
                .map_err(rocksdb_error)?;
        }

        // Atomically publish expanded coverage `[expected_new_lowest..=highest]`, mark pre-pivot
        // blocks `<= pivot_num` irreversible (so rollbacks can never cross into joined history),
        // and either clear `PIVOT_BASE_KEY` (when reaching genesis) or advance it downward to
        // `new_pivot` (during multi-era consuming merges).
        own_bounds.lowest = Some(expected_new_lowest);
        if own_bounds.highest.is_none() {
            own_bounds.highest = Some(pivot_num);
        }
        own_bounds.changes_pruned_upto =
            Some(own_bounds.changes_pruned_upto.unwrap_or(0).max(pivot_num));
        let mut meta_batch = WriteBatch::default();
        meta_batch.delete_cf(self.cf(ARCHIVE_META)?, PENDING_BACKFILL_KEY);
        if let Some(ref np) = new_pivot {
            meta_batch.put_cf(self.cf(ARCHIVE_META)?, PIVOT_BASE_KEY, np.encode());
        } else {
            meta_batch.delete_cf(self.cf(ARCHIVE_META)?, PIVOT_BASE_KEY);
            let joined_pivot = ArchivePivotBase {
                block_number: pivot_num,
                block_hash: expected_pivot_hash,
                state_root: expected_pivot_state_root,
            };
            meta_batch.put_cf(
                self.cf(ARCHIVE_META)?,
                PENDING_EARLIEST_FLOOR_KEY,
                joined_pivot.encode(),
            );
        }
        self.commit_with_sync(meta_batch, own_bounds, ArchiveWrite::default(), true)?;
        self.native_merkle_cache.invalidate();
        self.forget_first_touch()?;
        info!(
            new_lowest = expected_new_lowest,
            pivot_num,
            highest = ?own_bounds.highest,
            records = total_records,
            "Joined verified historical era/backfill into target archive"
        );
        Ok(total_records)
    }

    /// Returns `true` if a completed [`Self::prepend_verified_backfill`] recorded that the main
    /// database's `earliest_block_number` still awaits lowering to `0`.
    pub fn has_pending_earliest_floor(&self) -> Result<bool, StoreError> {
        Ok(self
            .db
            .get_cf(self.cf(ARCHIVE_META)?, PENDING_EARLIEST_FLOOR_KEY)
            .map_err(rocksdb_error)?
            .is_some())
    }

    /// Returns `true` when `ARCHIVE_META` carries an uncommitted staged reorg marker.
    pub fn has_pending_reorg(&self) -> Result<bool, StoreError> {
        Ok(self
            .db
            .get_cf(self.cf(ARCHIVE_META)?, PENDING_REORG_KEY)
            .map_err(rocksdb_error)?
            .is_some())
    }

    /// Returns `true` when `ARCHIVE_META` carries an interrupted backfill-prepend marker.
    pub fn has_pending_backfill(&self) -> Result<bool, StoreError> {
        Ok(self
            .db
            .get_cf(self.cf(ARCHIVE_META)?, PENDING_BACKFILL_KEY)
            .map_err(rocksdb_error)?
            .is_some())
    }

    /// Returns the state bound to [`PENDING_EARLIEST_FLOOR_KEY`] if a completed
    /// [`Self::prepend_verified_backfill`] recorded that the main database's `earliest_block_number`
    /// still awaits lowering to `0` (supporting both identity-bound 72-byte markers and legacy
    /// 1-byte `[1u8]` markers). Fails closed on malformed payloads.
    pub fn pending_earliest_floor_state(&self) -> Result<Option<PendingEarliestFloor>, StoreError> {
        let Some(raw) = self
            .db
            .get_cf(self.cf(ARCHIVE_META)?, PENDING_EARLIEST_FLOOR_KEY)
            .map_err(rocksdb_error)?
        else {
            return Ok(None);
        };
        if raw.as_slice() == [1u8] {
            return Ok(Some(PendingEarliestFloor::Legacy));
        }
        ArchivePivotBase::decode(&raw).map(|id| Some(PendingEarliestFloor::Bound(id)))
    }

    /// Verifies that this archive's recorded header identity at `block_number` (in
    /// `BLOCK_REVERSE_INDEX[HEADER_TAG]`, or `pivot_base` when the archive only holds the pivot
    /// boundary itself) matches `expected_hash`.
    pub fn verify_block_header_hash(
        &self,
        block_number: BlockNumber,
        expected_hash: H256,
    ) -> Result<(), StoreError> {
        let archived_hash = self
            .db
            .get_cf(
                self.cf(BLOCK_REVERSE_INDEX)?,
                index_key(block_number, HEADER_TAG),
            )
            .map_err(rocksdb_error)?
            .map(|bytes| BlockHeaderRecord::decode(&bytes))
            .transpose()?
            .map(|header| header.block_hash)
            .or_else(|| {
                self.pivot_base()
                    .ok()
                    .flatten()
                    .filter(|pivot| pivot.block_number == block_number)
                    .map(|pivot| pivot.block_hash)
            });
        if archived_hash != Some(expected_hash) {
            return Err(StoreError::Custom(format!(
                "archive header identity mismatch at block {block_number}: expected {expected_hash:#x}, archive holds {archived_hash:?}"
            )));
        }
        Ok(())
    }

    /// Clears the durable [`PENDING_EARLIEST_FLOOR_KEY`] marker once the main database has
    /// durably lowered its `earliest_block_number` to `0`.
    pub fn clear_pending_earliest_floor(&self) -> Result<(), StoreError> {
        let mut opts = WriteOptions::default();
        opts.set_sync(true);
        self.db
            .delete_cf_opt(self.cf(ARCHIVE_META)?, PENDING_EARLIEST_FLOOR_KEY, &opts)
            .map_err(rocksdb_error)
    }

    /// Fills this archive, which must hold nothing yet, with every record of `eras`: archives
    /// of consecutive eras of one chain, oldest first, in this archive's mode and stride, each
    /// starting at the block the one before it ends at. The merged archive serves from the
    /// first era's lowest block to the last era's highest, as one that archived every block
    /// itself would.
    ///
    /// Every record is keyed by the block it belongs to, and each era holds its own blocks
    /// only, so the records of every column family but the metadata are merged in key order,
    /// with one iterator per era open at a time. A key two eras hold must hold the same value
    /// in both, or, for history, the same value in any layout (see `crate::keys`). The merged
    /// records are written as SST files with the column family's own options, without a Zstd
    /// dictionary, and ingested: the archive is empty, so they land in its bottommost level.
    /// Returns how many records it ingested. The directory the files are written in is removed
    /// whether the merge succeeds or fails.
    ///
    /// `era_disks` are the main databases of every era but the last, oldest first, each as
    /// its era ended. A trie node the tries stop reaching stays on a node's disk until a
    /// block writes its path again, and that write records the node as the path's value
    /// before it. An era started from a checkpoint held only the nodes its first state
    /// reaches, so its first record of a trie path saying the path held nothing may miss a
    /// node an earlier era left there. That record takes the node the newest of the earlier
    /// eras' disks holds at the path, if one does: the value a node that ran every block
    /// would have recorded.
    pub fn merge_eras_from(
        &self,
        eras: &[&RocksDbArchiveStore],
        era_disks: &[Arc<dyn StorageReadView>],
    ) -> Result<u64, StoreError> {
        self.merge_eras_from_with_policy(eras, era_disks, false)
    }

    /// Like [`Self::merge_eras_from`], additionally requiring all mandatory native Merkle CFs and
    /// complete native sparse coverage whenever `require_native_merkle` is `true` (so an EthrexDB
    /// v6 sparse merge fails closed even if every native Merkle CF is empty).
    pub fn merge_eras_from_with_policy(
        &self,
        eras: &[&RocksDbArchiveStore],
        era_disks: &[Arc<dyn StorageReadView>],
        require_native_merkle: bool,
    ) -> Result<u64, StoreError> {
        use rayon::prelude::*;

        for archive in eras.iter().copied().chain([self]) {
            archive.require_no_segments()?;
        }
        let _writer = self.writer.lock().map_err(lock_error)?;
        let any_legacy_trie = eras.iter().try_fold(false, |acc, era| {
            Ok::<bool, StoreError>(acc || era.has_legacy_trie_history()?)
        })?;
        let disks_valid = era_disks.len().checked_add(1) == Some(eras.len())
            || (era_disks.is_empty() && !any_legacy_trie);
        if !disks_valid {
            return Err(StoreError::Custom(format!(
                "{} era archives merge with the disks of the {} eras before the last, not {}",
                eras.len(),
                eras.len().saturating_sub(1),
                era_disks.len()
            )));
        }
        let own = self.bounds()?;
        if own.lowest.is_some() || own.highest.is_some() {
            return Err(StoreError::Custom(
                "eras merge into an archive that holds nothing yet".to_string(),
            ));
        }
        let mut era_bounds = Vec::with_capacity(eras.len());
        let mut any_native_merkle = false;
        for era in eras {
            // Records are copied byte for byte: their keys must be in this archive's layout.
            if era.schema != self.schema {
                return Err(StoreError::Custom(format!(
                    "an era archive of layout version {} does not merge into one of layout \
                     version {}",
                    era.schema.version(),
                    self.schema.version()
                )));
            }
            if era.mode != self.mode
                || (self.mode == ArchiveMode::Sparse && era.stride != self.stride)
            {
                return Err(StoreError::Custom(format!(
                    "an era archive in {} mode does not merge into one in {} mode",
                    era.mode, self.mode
                )));
            }
            if era.has_native_merkle_data()? {
                any_native_merkle = true;
            }
            era_bounds.push(era.bounds()?);
        }
        for pair in era_bounds.windows(2) {
            if pair[0].highest.is_none() || pair[0].highest != pair[1].lowest {
                return Err(StoreError::Custom(format!(
                    "era archives do not meet: one ends at {:?}, the next starts at {:?}",
                    pair[0].highest, pair[1].lowest
                )));
            }
        }
        let (Some(first), Some(last)) = (era_bounds.first(), era_bounds.last()) else {
            return Err(StoreError::Custom("no era archive to merge".to_string()));
        };

        // On native sparse (EthrexDB v6) archives, require every active native Merkle CF on
        // every source era and validate complete, strictly bounded native coverage BEFORE writing.
        let enforce_native_merkle =
            self.mode == ArchiveMode::Sparse && (require_native_merkle || any_native_merkle);
        if enforce_native_merkle {
            for (idx, (era, b)) in eras.iter().zip(&era_bounds).enumerate() {
                let (Some(lo), Some(hi)) = (b.lowest, b.highest) else {
                    return Err(StoreError::Custom(
                        "sparse native era archive is missing lowest/highest bounds".to_string(),
                    ));
                };
                let disk_view = era_disks.get(idx).map(|d| (Arc::clone(d), hi));
                era.verify_native_sparse_coverage_with_disk(lo, hi, disk_view)?;
            }
        }

        let dir = self.db.path().join(MERGE_DIR);
        bulk::reset_dir(&dir)?;
        let mut column_families: Vec<&'static str> = HISTORY_COLUMN_FAMILIES
            .iter()
            .copied()
            .chain([BLOCK_REVERSE_INDEX])
            .collect();
        const REQUIRED_NATIVE_CFS: [&str; 4] = [
            MERKLE_CHECKPOINTS,
            MERKLE_STATE_HISTORY,
            MERKLE_BLOCK_ROOT,
            MERKLE_DIRTY_PREFIXES,
        ];
        if enforce_native_merkle {
            for name in REQUIRED_NATIVE_CFS {
                let _ = self.cf(name)?;
                for era in eras {
                    let _ = era.cf(name)?;
                }
                column_families.push(name);
            }
            if self.cf(MERKLE_STORAGE_HISTORY).is_ok()
                && eras
                    .iter()
                    .all(|era| era.cf(MERKLE_STORAGE_HISTORY).is_ok())
            {
                column_families.push(MERKLE_STORAGE_HISTORY);
            }
        } else {
            for name in NATIVE_MERKLE_CFS {
                if self.cf(name).is_ok() && eras.iter().all(|era| era.cf(name).is_ok()) {
                    column_families.push(name);
                }
            }
        }
        // Where every era after the first starts: the block index splits its shards there.
        let era_starts: Vec<BlockNumber> = era_bounds
            .iter()
            .skip(1)
            .filter_map(|bounds| bounds.lowest)
            .collect();
        let merge_and_ingest = || -> Result<u64, StoreError> {
            let merged = column_families
                .par_iter()
                .map(|name| self.merge_column_family(eras, era_disks, name, &dir, &era_starts))
                .collect::<Result<Vec<_>, StoreError>>()?;
            let ingest = bulk::ingest_options();
            let mut records = 0u64;
            for (name, paths, count) in merged {
                records = records.saturating_add(count);
                if paths.is_empty() {
                    continue;
                }
                self.db
                    .ingest_external_file_cf_opts(self.cf(name)?, &ingest, paths)
                    .map_err(rocksdb_error)?;
            }
            Ok(records)
        };
        let records = match merge_and_ingest() {
            Ok(records) => records,
            Err(error) => {
                if let Err(cleanup) = bulk::remove_dir(&dir) {
                    warn!(%cleanup, "could not remove a failed era merge's directory");
                }
                return Err(error);
            }
        };
        bulk::remove_dir(&dir)?;

        // Verify complete native sparse coverage on the merged archive BEFORE publishing bounds.
        if self.mode == ArchiveMode::Sparse && any_native_merkle {
            let (Some(lo), Some(hi)) = (first.lowest, last.highest) else {
                return Err(StoreError::Custom(
                    "merged native sparse archive lacks lowest/highest bounds".to_string(),
                ));
            };
            self.verify_native_sparse_coverage(lo, hi)?;
        }

        // A block whose changed-keys record an era dropped stays dropped: the merged archive
        // has dropped them up to the highest such block of any era.
        let bounds = Bounds {
            lowest: first.lowest,
            highest: last.highest,
            changes_pruned_upto: era_bounds
                .iter()
                .filter_map(|bounds| bounds.changes_pruned_upto)
                .max(),
            // A chunk an era boundary splits holds records of both eras, whatever each era
            // merged: merging starts over from the lowest block, passing over the chunks the
            // eras merged already.
            flat_changes_coalesced_upto: None,
        };
        let mut batch = WriteBatch::default();
        self.stage_bounds(&mut batch, &bounds)?;
        let mut options = WriteOptions::default();
        options.set_sync(true);
        self.db.write_opt(batch, &options).map_err(rocksdb_error)?;
        *self.bounds.write().map_err(lock_error)? = bounds;
        self.native_merkle_cache.invalidate();
        self.forget_first_touch()?;
        Ok(records)
    }

    /// Merges column family `name` of `eras` in key order into SST files in `dir`, made with
    /// the column family's options without a Zstd dictionary (see [`external_file_options`])
    /// and holding at most a bulk write's file size each. The keys are split into shards of
    /// disjoint key ranges (see [`merge_shard_boundaries`]), merged in parallel, each keeping
    /// one key per era in memory. Returns the files, in key order, and how many records they
    /// hold.
    ///
    /// In a trie history column family, an era's first record of a path that says the path
    /// held nothing takes the node the newest of the earlier eras' disks (`era_disks`) holds
    /// there, if one does (see [`Self::merge_eras_from`]).
    fn merge_column_family(
        &self,
        eras: &[&RocksDbArchiveStore],
        era_disks: &[Arc<dyn StorageReadView>],
        name: &'static str,
        dir: &Path,
        era_starts: &[BlockNumber],
    ) -> Result<(&'static str, Vec<std::path::PathBuf>, u64), StoreError> {
        use rayon::prelude::*;

        let boundaries = merge_shard_boundaries(name, self.schema, era_starts);
        let merged = (0..=boundaries.len())
            .into_par_iter()
            .map(|shard| {
                let lower = shard
                    .checked_sub(1)
                    .and_then(|before| boundaries.get(before))
                    .map(Vec::as_slice);
                let upper = boundaries.get(shard).map(Vec::as_slice);
                self.merge_shard(eras, era_disks, name, dir, shard, lower, upper)
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let mut paths = Vec::new();
        let mut records = 0u64;
        for (shard_paths, shard_records) in merged {
            paths.extend(shard_paths);
            records = records.saturating_add(shard_records);
        }
        Ok((name, paths, records))
    }

    /// Merges the keys of column family `name` of `eras` from `lower` (from the first key when
    /// `None`) up to, not including, `upper` (to the last key when `None`) in key order into
    /// SST files in `dir`, named after the shard `shard`. Returns the files, in key order, and
    /// how many records they hold.
    ///
    /// A shard's bounds are boundaries no on-disk key's records straddle (see
    /// [`merge_shard_boundaries`]), so it sees every record of each on-disk key it holds, and
    /// every copy of a key two eras hold: what the merge carries from one record to the next
    /// (the path an era's last record named, the record before) starts afresh at a shard's
    /// first key exactly as it does at any new on-disk key.
    ///
    /// The eras are read past the block cache, with a large readahead: the merge reads every
    /// record once, in order. The node an era's first record of a trie path that says the
    /// path held nothing takes from the earlier eras' disks is looked up for a run of records
    /// at a time (see [`resolve_created_records`]), and the run is then written in key order.
    #[allow(clippy::too_many_arguments)]
    fn merge_shard(
        &self,
        eras: &[&RocksDbArchiveStore],
        era_disks: &[Arc<dyn StorageReadView>],
        name: &'static str,
        dir: &Path,
        shard: usize,
        lower: Option<&[u8]>,
        upper: Option<&[u8]>,
    ) -> Result<(Vec<std::path::PathBuf>, u64), StoreError> {
        use std::{cmp::Reverse, collections::BinaryHeap};

        // The trie history column family `name` is, if it is one, and the main database's
        // table it records.
        let trie = match name {
            ACCOUNT_TRIE_HISTORY => Some(HistoryCf::AccountTrie),
            STORAGE_TRIE_HISTORY => Some(HistoryCf::StorageTrie),
            _ => None,
        }
        .map(|cf| (cf, crate::lookup::live_table(cf)));
        let created = crate::keys::encode_history_value(None);
        // The part naming the on-disk key of the last record taken from each era (see
        // `HistorySchema::split_key`).
        let mut last_paths: Vec<Option<Vec<u8>>> = vec![None; eras.len()];

        let options = self.merge_file_options_of(name);
        // Every era's iterator reads ahead its share of the shard's budget, at most the full
        // readahead, so many eras merged in many shards at once stay within bounds.
        let readahead = (MERGE_SHARD_READAHEAD_BUDGET / eras.len().max(1))
            .clamp(MIN_MERGE_READAHEAD_SIZE, MERGE_READAHEAD_SIZE);
        let mut iterators = Vec::with_capacity(eras.len());
        for era in eras {
            let mut read_options = ReadOptions::default();
            read_options.fill_cache(false);
            read_options.set_readahead_size(readahead);
            // In key order across every prefix, whatever the column family's prefix extractor.
            read_options.set_total_order_seek(true);
            if let Some(lower) = lower {
                read_options.set_iterate_lower_bound(lower.to_vec());
            }
            if let Some(upper) = upper {
                read_options.set_iterate_upper_bound(upper.to_vec());
            }
            let mut iterator = era.db.raw_iterator_cf_opt(era.cf(name)?, read_options);
            match lower {
                Some(lower) => iterator.seek(lower),
                None => iterator.seek_to_first(),
            }
            iterators.push(iterator);
        }
        // The smallest key each era has left, and the era.
        let mut heads: BinaryHeap<Reverse<(Vec<u8>, usize)>> = BinaryHeap::new();
        for (era, iterator) in iterators.iter().enumerate() {
            iterator.status().map_err(rocksdb_error)?;
            if let Some(key) = iterator.key() {
                heads.push(Reverse((key.to_vec(), era)));
            }
        }

        let mut output = MergeOutput {
            name,
            history: history_cf_of(name),
            dir,
            shard,
            options: &options,
            writer: None,
            paths: Vec::new(),
            records: 0,
            previous: None,
        };
        // Records taken from the eras, not written yet, and how many of them wait for a node
        // from an earlier era's disk.
        let mut run: Vec<MergedRecord> = Vec::new();
        let mut lookups = 0usize;
        while let Some(Reverse((key, era))) = heads.pop() {
            let iterator = iterators
                .get_mut(era)
                .ok_or_else(|| StoreError::Custom("an era iterator went missing".to_string()))?;
            let value = iterator
                .value()
                .ok_or_else(|| StoreError::Custom(format!("a {name} record has no value")))?
                .to_vec();
            iterator.next();
            iterator.status().map_err(rocksdb_error)?;
            if let Some(next) = iterator.key() {
                heads.push(Reverse((next.to_vec(), era)));
            }
            let mut lookup = None;
            if let Some((cf, _)) = trie {
                let malformed =
                    || StoreError::Custom(format!("a {name} record has a malformed key"));
                let (identity, _) = self.schema.split_key(cf, &key).ok_or_else(malformed)?;
                let last_path = last_paths.get_mut(era).ok_or_else(|| {
                    StoreError::Custom("an era iterator went missing".to_string())
                })?;
                // An era's records of one path are consecutive, ordered by block.
                let first_of_path = last_path.as_deref() != Some(identity);
                if first_of_path && era > 0 && value == created {
                    let (path, _) = self.schema.decode_key(cf, &key).ok_or_else(malformed)?;
                    lookup = Some((path, era));
                    lookups += 1;
                }
                if first_of_path {
                    *last_path = Some(identity.to_vec());
                }
            }
            run.push(MergedRecord { key, value, lookup });
            if run.len() >= MERGE_RUN_RECORDS || lookups >= MERGE_RUN_LOOKUPS {
                if let Some((_, table)) = trie {
                    resolve_created_records(&mut run, era_disks, table)?;
                }
                for record in run.drain(..) {
                    output.push(record.key, record.value)?;
                }
                lookups = 0;
            }
        }
        if let Some((_, table)) = trie {
            resolve_created_records(&mut run, era_disks, table)?;
        }
        for record in run.drain(..) {
            output.push(record.key, record.value)?;
        }
        output.finish()
    }
}

/// Readahead of the iterators an era merge reads the eras with: each reads its column family
/// once, from start to end.
const MERGE_READAHEAD_SIZE: usize = 4 * 1024 * 1024;

/// Readahead one shard of an era merge's iterators take together: up to eight eras read
/// ahead [`MERGE_READAHEAD_SIZE`] each, more eras a share of this, at least
/// [`MIN_MERGE_READAHEAD_SIZE`].
const MERGE_SHARD_READAHEAD_BUDGET: usize = 32 * 1024 * 1024;

/// Least readahead an era's iterator in an era merge takes.
const MIN_MERGE_READAHEAD_SIZE: usize = 256 * 1024;

/// Most records a shard of an era merge takes from the eras before writing them.
const MERGE_RUN_RECORDS: usize = 1024;

/// Most records waiting for a node from an earlier era's disk a shard of an era merge takes
/// before looking their nodes up together.
const MERGE_RUN_LOOKUPS: usize = 256;

/// A record an era merge took from an era, with, when it is an era's first record of a trie
/// path saying the path held nothing, the path and the era, whose earlier eras' disks may
/// hold the node it should record instead (see [`RocksDbArchiveStore::merge_eras_from`]).
struct MergedRecord {
    key: Vec<u8>,
    value: Vec<u8>,
    lookup: Option<(Vec<u8>, usize)>,
}

/// Gives each record of `run` waiting for a node the node the newest of its era's earlier
/// disks (`era_disks`, oldest first) holds at its path in `table`, if one does, as the value
/// the path held: what looking the path up in those disks one at a time, newest first, finds.
/// The disks are read newest first, each for the records it is the next disk of that are still
/// unresolved, in one batched read.
fn resolve_created_records(
    run: &mut [MergedRecord],
    era_disks: &[Arc<dyn StorageReadView>],
    table: &'static str,
) -> Result<(), StoreError> {
    let newest = run
        .iter()
        .filter_map(|record| record.lookup.as_ref().map(|(_, era)| *era))
        .max();
    let Some(newest) = newest else {
        return Ok(());
    };
    for disk_era in (0..newest).rev() {
        let Some(disk) = era_disks.get(disk_era) else {
            continue;
        };
        // Records of a later era, still unresolved: this is their newest disk not read yet.
        let waiting: Vec<usize> = run
            .iter()
            .enumerate()
            .filter(|(_, record)| {
                record
                    .lookup
                    .as_ref()
                    .is_some_and(|(_, era)| *era > disk_era)
            })
            .map(|(index, _)| index)
            .collect();
        if waiting.is_empty() {
            continue;
        }
        let nodes = {
            let paths: Vec<&[u8]> = waiting
                .iter()
                .filter_map(|&index| run.get(index))
                .filter_map(|record| record.lookup.as_ref().map(|(path, _)| path.as_slice()))
                .collect();
            disk.multi_get(table, &paths)
        };
        if nodes.len() != waiting.len() {
            return Err(StoreError::Custom(
                "a batched read of an era's disk answered another number of keys".to_string(),
            ));
        }
        for (index, node) in waiting.into_iter().zip(nodes) {
            if let Some(node) = node?.filter(|node| !node.is_empty())
                && let Some(record) = run.get_mut(index)
            {
                record.value = crate::keys::encode_history_value(Some(node.as_slice()));
                record.lookup = None;
            }
        }
    }
    // What no earlier disk holds stays a record that the path held nothing.
    for record in run.iter_mut() {
        record.lookup = None;
    }
    Ok(())
}

/// The SST files one shard of an era merge writes its records to, in key order.
struct MergeOutput<'a> {
    name: &'static str,
    /// The history column family `name` is, if it is one.
    history: Option<HistoryCf>,
    dir: &'a Path,
    shard: usize,
    options: &'a Options,
    writer: Option<rocksdb::SstFileWriter<'a>>,
    paths: Vec<std::path::PathBuf>,
    records: u64,
    /// The record written last, whose key a copy from another era may repeat only holding the
    /// same thing (see [`MergeOutput::same_record`]).
    previous: Option<(Vec<u8>, Vec<u8>)>,
}

impl MergeOutput<'_> {
    /// Writes the record `key` holding `value`, the records coming in key order; a copy of
    /// the record before, from another era, is skipped, and one holding something else
    /// refused (see [`Self::same_record`]). The copy written is the first era's. A history
    /// value, or a [`FLAT_CHANGES_TAG`] record in a versioned layout, is refused unless it
    /// reads as one, so no malformed one reaches the merged archive.
    fn push(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), StoreError> {
        if let Some((previous_key, previous_value)) = &self.previous
            && *previous_key == key
        {
            // The copy written was checked when it was: a copy in the same bytes needs nothing
            // more.
            if *previous_value != value && !self.same_record(&key, previous_value, &value)? {
                return Err(StoreError::Custom(format!(
                    "two eras hold different {} records under one key",
                    self.name
                )));
            }
            return Ok(());
        }
        if let Some(cf) = self.history {
            validate_history_value_for(cf, &value)?;
        }
        if self.name == BLOCK_REVERSE_INDEX
            && key.last() == Some(&FLAT_CHANGES_TAG)
            && value.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE)
        {
            decode_flat_changes(&value)?;
        }
        if self.writer.is_none() {
            let path = self.dir.join(format!(
                "{}_shard{}_{}.sst",
                self.name,
                self.shard,
                self.paths.len()
            ));
            let new_writer = rocksdb::SstFileWriter::create(self.options);
            new_writer.open(&path).map_err(rocksdb_error)?;
            self.paths.push(path);
            self.writer = Some(new_writer);
        }
        if let Some(current) = self.writer.as_mut() {
            current.put(&key, &value).map_err(rocksdb_error)?;
            self.records += 1;
            if current.file_size() >= bulk::MAX_SST_FILE_SIZE {
                current.finish().map_err(rocksdb_error)?;
                self.writer = None;
            }
        }
        self.previous = Some((key, value));
        Ok(())
    }

    /// Whether two copies of the record `key` from two eras, `first` and `second`, in different
    /// bytes, hold the same thing, refusing either when it does not read. Eras written by
    /// different versions may hold one thing in different bytes:
    /// - a history value is compared as decoded, since one account may be held in either of
    ///   two layouts (see `crate::keys`);
    /// - a [`FLAT_CHANGES_TAG`] record is compared as the set of accounts and slots it names,
    ///   which is what readers take it as, since it may be held in either of two layouts, or
    ///   name its accounts and slots in another order or more than once (see
    ///   [`encode_flat_changes`]).
    ///
    /// Any other record holds the same thing only in the same bytes.
    fn same_record(&self, key: &[u8], first: &[u8], second: &[u8]) -> Result<bool, StoreError> {
        if let Some(cf) = self.history {
            return Ok(
                decode_history_value_for(cf, first)? == decode_history_value_for(cf, second)?
            );
        }
        if self.name == BLOCK_REVERSE_INDEX && decode_index_key(key)?.1 == FLAT_CHANGES_TAG {
            let named_set = |record: &[u8]| -> Result<FlatChanges, StoreError> {
                let mut merged = MergedFlatChanges::default();
                merged.add_flat_changes(decode_flat_changes(record)?);
                Ok(merged.take())
            };
            return Ok(named_set(first)? == named_set(second)?);
        }
        Ok(false)
    }

    /// Finishes the file being written, and returns the files and how many records they hold.
    fn finish(mut self) -> Result<(Vec<std::path::PathBuf>, u64), StoreError> {
        if let Some(mut current) = self.writer.take() {
            current.finish().map_err(rocksdb_error)?;
        }
        Ok((self.paths, self.records))
    }
}

/// Heads of the layout 2 account trie paths most records sit at, by nibble count: a block
/// rewrites one node per depth of every account it changes, and the depths below these are
/// shared by most of them. Each is a shard of its own in an era merge, cut in four by its
/// first packed byte.
const HOT_ACCOUNT_TRIE_HEADS: std::ops::RangeInclusive<u8> = 0x04..=0x09;

/// Where an era merge of column family `name`, in history key layout `schema`, splits its
/// keys into shards merged in parallel, in increasing order: shard `s` holds the keys from
/// boundary `s - 1` (from the first key for the first shard) up to, not including, boundary
/// `s` (to the last key for the last shard), so the shards cover every key once.
///
/// No boundary is longer than the part naming the on-disk key (see
/// [`HistorySchema::split_key`]) of a record it could fall among: every record of one
/// on-disk key starts with that part, so a boundary no longer than it compares alike with
/// all of them, and they fall into one shard. Copies of one key from two eras do too.
/// - Layout 1 keys start with the on-disk key's first byte, a nibble (or the separator, for
///   the root path), uniform over a hashed address: 16 shards, one per first byte, the
///   last also taking every byte above.
/// - Layout 2 flat and storage trie keys start with the hashed address: 16 shards by its
///   first byte's high nibble.
/// - Layout 2 account trie keys start with the path's head, its nibble count (with the leaf
///   bit), which most paths share with many others: the counts most records sit at
///   ([`HOT_ACCOUNT_TRIE_HEADS`]) are shards of their own, each cut in four by its first
///   packed byte. A head of no nibble, whose part naming the on-disk key is the head alone,
///   is never cut. (Trie node paths carry no leaf flag: a 65-byte key, 64 nibbles and the
///   flag, is a flat key.)
/// - The block index's keys start with their block number: a shard per era, split where
///   each era after the first starts (`era_starts`), at an 8-byte block number.
pub(crate) fn merge_shard_boundaries(
    name: &str,
    schema: HistorySchema,
    era_starts: &[BlockNumber],
) -> Vec<Vec<u8>> {
    if name == BLOCK_REVERSE_INDEX || NATIVE_MERKLE_CFS.contains(&name) {
        let mut boundaries: Vec<Vec<u8>> = era_starts
            .iter()
            .map(|start| start.to_be_bytes().to_vec())
            .collect();
        boundaries.sort_unstable();
        boundaries.dedup();
        return boundaries;
    }
    match schema {
        HistorySchema::V1 => (0x01..=0x0Fu8).map(|first| vec![first]).collect(),
        HistorySchema::V2 if name == ACCOUNT_TRIE_HISTORY => {
            let mut boundaries = Vec::new();
            for head in HOT_ACCOUNT_TRIE_HEADS {
                boundaries.push(vec![head]);
                for quarter in [0x40, 0x80, 0xC0] {
                    boundaries.push(vec![head, quarter]);
                }
            }
            boundaries.push(vec![HOT_ACCOUNT_TRIE_HEADS.end().saturating_add(1)]);
            boundaries
        }
        HistorySchema::V2 => (1..16u8).map(|high| vec![high << 4]).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::encode_changes;
    use crate::keys::{MAX_ON_DISK_KEY_LEN, encode_history_value};

    /// Flat account key every block rewrites: an account's flat key, as the main store
    /// writes it.
    fn shared() -> Vec<u8> {
        leaf_flat_key([0x01, 0x02, 0x00, 0x00])
    }

    fn open(dir: &tempfile::TempDir, mode: ArchiveMode) -> RocksDbArchiveStore {
        RocksDbArchiveStore::open_with_cache(dir.path().join("archive"), mode, 8 * 1024 * 1024)
            .expect("open archive")
    }

    /// [`open`] in the history key layout `schema`.
    fn open_in(
        dir: &tempfile::TempDir,
        mode: ArchiveMode,
        schema: HistorySchema,
    ) -> RocksDbArchiveStore {
        let stride = (mode == ArchiveMode::Sparse).then_some(DEFAULT_TRIE_CHECKPOINT_STRIDE);
        RocksDbArchiveStore::open_with_schema(
            dir.path().join("archive"),
            mode,
            8 * 1024 * 1024,
            stride,
            schema,
        )
        .expect("open archive")
    }

    /// The nibbles of `bytes`, the high one of each first: a trie path.
    fn nibbles(bytes: &[u8]) -> Vec<u8> {
        bytes
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0x0f])
            .collect()
    }

    /// A storage key of the account whose hashed address ends in `account`, as the main
    /// store writes them: the account's flat key, the separator nibble 17, then `rest` (a
    /// slot's flat key, or a storage trie path).
    fn storage_key(account: [u8; 4], rest: &[u8]) -> Vec<u8> {
        let mut key = leaf_flat_key(account);
        key.push(17);
        key.extend_from_slice(rest);
        key
    }

    /// Block `n` of chain `chain`: it rewrites [`shared`], creates a key of each other kind,
    /// in the shapes the main store writes, and carries a hash of its own chain.
    fn layer(chain: u64, n: BlockNumber) -> ArchiveCommitLayer {
        let (low, high) = ((n % 0x10) as u8, (n / 0x10 % 0x10) as u8);
        ArchiveCommitLayer {
            block_number: n,
            block_hash: H256::from_low_u64_be(chain << 32 | n),
            parent_state_root: H256::from_low_u64_be(0x5000 + n),
            account_flat_diff: vec![(shared(), Some(vec![0xa0, n as u8]))],
            storage_flat_diff: vec![(
                storage_key([0x02, 0, 0, 0], &leaf_flat_key([0x02, 0, high, low])),
                None,
            )],
            account_trie_diff: vec![(vec![0x03, low, high], None)],
            storage_trie_diff: vec![(
                storage_key([0x04, 0, 0, 0], &[low, high]),
                Some(vec![0xd0; 40]),
            )],
        }
    }

    /// Archives block `n` of chain 0 as a plain commit on a disk at block `n - 1`.
    fn commit(store: &RocksDbArchiveStore, n: BlockNumber, irreversible_upto: Option<u64>) {
        store
            .on_before_commit(None, &[layer(0, n)], Some(n - 1), irreversible_upto)
            .unwrap_or_else(|err| panic!("archive block {n}: {err}"));
    }

    fn index_record(store: &RocksDbArchiveStore, n: BlockNumber, tag: u8) -> Option<Vec<u8>> {
        let index = store.cf(BLOCK_REVERSE_INDEX).expect("index");
        store
            .db
            .get_cf(index, index_key(n, tag))
            .expect("read index")
    }

    fn history(
        store: &RocksDbArchiveStore,
        cf: HistoryCf,
        on_disk_key: &[u8],
        n: BlockNumber,
    ) -> Option<Vec<u8>> {
        let handle = store.cf(history_cf_name(cf)).expect("history");
        let key = store.schema().encode_key(cf, on_disk_key, n).ok()?;
        store.db.get_cf(handle, key).expect("read history")
    }

    /// Every history entry `layer` wrote, as stored, in the order of its four sections.
    fn stored_entries(
        store: &RocksDbArchiveStore,
        layer: &ArchiveCommitLayer,
    ) -> Vec<Option<Vec<u8>>> {
        [
            (HistoryCf::AccountFlat, &layer.account_flat_diff),
            (HistoryCf::StorageFlat, &layer.storage_flat_diff),
            (HistoryCf::AccountTrie, &layer.account_trie_diff),
            (HistoryCf::StorageTrie, &layer.storage_trie_diff),
        ]
        .into_iter()
        .flat_map(|(cf, diff)| {
            diff.iter()
                .map(move |(key, _)| history(store, cf, key, layer.block_number))
        })
        .collect()
    }

    /// Asserts that blocks `1..=pruned_upto` kept their header record and history entries
    /// and lost their changed-keys record, and blocks above it up to `highest` kept all three.
    fn assert_records(store: &RocksDbArchiveStore, pruned_upto: BlockNumber, highest: BlockNumber) {
        for n in 1..=highest {
            let pruned = n <= pruned_upto;
            assert!(
                index_record(store, n, HEADER_TAG).is_some(),
                "block {n} header"
            );
            assert_eq!(
                index_record(store, n, CHANGES_TAG).is_none(),
                pruned,
                "block {n} changes"
            );
            assert!(
                history(store, HistoryCf::AccountFlat, &shared(), n).is_some(),
                "block {n} history"
            );
        }
    }

    /// Changed-keys records SHALL be dropped up to the lower of the disk edge before the
    /// commit and the irreversible block, durably and only there; nothing else of those
    /// blocks goes, and the line survives a restart.
    #[test]
    fn changes_records_at_or_below_the_irreversible_edge_are_dropped() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = open(&dir, ArchiveMode::Full);
        for n in 1..=10 {
            commit(&store, n, None);
        }
        assert_eq!(store.changes_pruned_upto().ok(), Some(None));
        assert_records(&store, 0, 10);

        // Disk edge 10, irreversible 6.
        commit(&store, 11, Some(6));
        assert_eq!(store.changes_pruned_upto().ok(), Some(Some(6)));
        assert_records(&store, 6, 11);

        // Irreversible above the disk edge (11): this commit's block 12 is irreversible too,
        // so its record goes to the rollback file instead of the index.
        commit(&store, 12, Some(40));
        assert_eq!(store.changes_pruned_upto().ok(), Some(Some(11)));
        assert_records(&store, 11, 11);
        assert_eq!(index_record(&store, 12, CHANGES_TAG), None);
        assert_eq!(store.rollback_range().ok(), Some(Some((12, 12))));

        // No irreversible block: nothing more is dropped, and block 12's record goes back to
        // the index, the rollback file with it.
        commit(&store, 13, None);
        assert_records(&store, 11, 13);
        assert_eq!(store.rollback_range().ok(), Some(None));

        drop(store);
        let store = open(&dir, ArchiveMode::Full);
        assert_eq!(store.changes_pruned_upto().ok(), Some(Some(11)));
        assert_eq!(store.oldest_archived_block().ok(), Some(Some(0)));
        assert_eq!(store.highest_archived_block().ok(), Some(Some(13)));
        assert_records(&store, 11, 13);
    }

    /// One commit SHALL drop at most `changes_prune_limit` records, and the next ones SHALL
    /// carry on from where it stopped until they reach the line.
    #[test]
    fn dropping_changes_records_is_capped_per_commit() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut store = open(&dir, ArchiveMode::Full);
        store.changes_prune_limit = 4;
        for n in 1..=20 {
            commit(&store, n, None);
        }
        for (n, expected) in [(21, 4), (22, 8), (23, 12), (24, 16), (25, 18), (26, 18)] {
            commit(&store, n, Some(18));
            assert_eq!(
                store.changes_pruned_upto().ok(),
                Some(Some(expected)),
                "after block {n}"
            );
            assert_records(&store, expected, n);
        }
    }

    /// A deep reorg that would roll back a block whose changed-keys record is gone SHALL be
    /// refused before the main commit, leaving the archive untouched, and so SHALL a
    /// rollback at start; a reorg above the line SHALL still remove every entry the
    /// abandoned blocks wrote.
    #[test]
    fn rolling_back_below_the_dropped_records_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = open(&dir, ArchiveMode::Full);
        for n in 1..=10 {
            commit(&store, n, None);
        }
        commit(&store, 11, Some(6));

        let refused = store.on_before_commit(Some((6, 11)), &[layer(1, 6)], Some(11), None);
        assert!(refused.is_err(), "reorg from block 6");
        assert_eq!(store.read_pending().ok().map(|p| p.is_some()), Some(false));
        assert!(store.reconcile_to(5, None).is_err(), "rollback to block 5");
        assert_eq!(store.highest_archived_block().ok(), Some(Some(11)));
        assert_records(&store, 6, 11);

        // Block 7 on: the abandoned blocks go with every entry they wrote.
        let abandoned: Vec<_> = (7..=11)
            .map(|n| (layer(0, n), stored_entries(&store, &layer(0, n))))
            .collect();
        store
            .on_before_commit(Some((7, 11)), &[layer(1, 7)], Some(11), None)
            .expect("stage the reorg");
        store
            .on_after_commit(Some((7, 11)))
            .expect("apply the reorg");
        assert_eq!(store.highest_archived_block().ok(), Some(Some(7)));
        assert_eq!(store.changes_pruned_upto().ok(), Some(Some(6)));
        assert_records(&store, 6, 7);
        let new_header = index_record(&store, 7, HEADER_TAG)
            .map(|bytes| BlockHeaderRecord::decode(&bytes).map(|header| header.block_hash));
        assert_eq!(
            new_header.map(Result::ok),
            Some(Some(layer(1, 7).block_hash))
        );
        for (old, entries) in &abandoned[1..] {
            assert!(entries.iter().all(Option::is_some));
            assert!(
                stored_entries(&store, old).iter().all(Option::is_none),
                "block {} entries",
                old.block_number
            );
            assert!(index_record(&store, old.block_number, HEADER_TAG).is_none());
        }
    }

    /// The crash between an archive commit that dropped records and its main commit: the
    /// next start SHALL roll the commit's block back entirely, history entries included,
    /// even with the line at the disk edge itself, and archiving it again SHALL store the
    /// same bytes.
    #[test]
    fn a_commit_that_dropped_records_rolls_back_cleanly() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = open(&dir, ArchiveMode::Full);
        for n in 1..=10 {
            commit(&store, n, None);
        }
        commit(&store, 11, Some(40));
        assert_eq!(store.changes_pruned_upto().ok(), Some(Some(10)));
        let block_11 = layer(0, 11);
        let entries = stored_entries(&store, &block_11);
        let records = [HEADER_TAG, CHANGES_TAG].map(|tag| index_record(&store, 11, tag));
        assert!(entries.iter().all(Option::is_some));

        // The main commit of block 11 never landed: the disk is still at block 10.
        store.reconcile_to(10, None).expect("roll block 11 back");
        assert_eq!(store.highest_archived_block().ok(), Some(Some(10)));
        assert_eq!(store.changes_pruned_upto().ok(), Some(Some(10)));
        assert!(
            stored_entries(&store, &block_11)
                .iter()
                .all(Option::is_none)
        );
        assert_eq!(index_record(&store, 11, HEADER_TAG), None);
        assert_eq!(index_record(&store, 11, CHANGES_TAG), None);
        assert_records(&store, 10, 10);

        commit(&store, 11, Some(40));
        assert_eq!(stored_entries(&store, &block_11), entries);
        assert_eq!(
            [HEADER_TAG, CHANGES_TAG].map(|tag| index_record(&store, 11, tag)),
            records
        );
    }

    /// A new archive SHALL take the current layout and record it; reopened as any archive
    /// is, an archive SHALL keep the layout it was created in, whichever that is, and refuse
    /// to be opened in another.
    #[test]
    fn archives_keep_the_layout_they_were_created_in() {
        let recorded = |store: &RocksDbArchiveStore| {
            store
                .db
                .get_cf(store.cf(ARCHIVE_META).expect("meta"), SCHEMA_VERSION_KEY)
                .expect("read metadata")
        };
        let dir = tempfile::tempdir().expect("temp dir");
        let store = open(&dir, ArchiveMode::Full);
        assert_eq!(store.schema(), HistorySchema::CURRENT);
        assert_eq!(store.schema(), HistorySchema::V2);
        assert_eq!(ARCHIVE_SCHEMA_VERSION, 2);
        assert_eq!(recorded(&store), Some(2u64.to_be_bytes().to_vec()));
        drop(store);
        assert_eq!(open(&dir, ArchiveMode::Full).schema(), HistorySchema::V2);

        let dir = tempfile::tempdir().expect("temp dir");
        drop(open_in(&dir, ArchiveMode::Full, HistorySchema::V1));
        let store = open(&dir, ArchiveMode::Full);
        assert_eq!(store.schema(), HistorySchema::V1);
        assert_eq!(recorded(&store), Some(1u64.to_be_bytes().to_vec()));
        drop(store);
        let path = dir.path().join("archive");
        assert_eq!(
            RocksDbArchiveStore::open_existing(&path)
                .map(|store| store.schema())
                .ok(),
            Some(HistorySchema::V1)
        );
        assert!(
            RocksDbArchiveStore::open_with_schema(
                &path,
                ArchiveMode::Full,
                8 * 1024 * 1024,
                None,
                HistorySchema::V2
            )
            .is_err()
        );
    }

    /// What every key of [`layer`]'s chain 0 up to block `highest` held as of every block
    /// below it, read the way historical reads go (see [`HistoryReader`]) over an empty main
    /// database, in a fixed order.
    fn read_chain(store: &RocksDbArchiveStore, highest: BlockNumber) -> Vec<Option<Vec<u8>>> {
        use ethrex_storage::api::StorageBackend;
        let live = ethrex_storage::backend::in_memory::InMemoryBackend::open()
            .expect("in-memory backend")
            .begin_read()
            .expect("read the main database");
        let mut values = Vec::new();
        for target in 0..highest {
            let reader = HistoryReader {
                archive: Arc::new(ArchiveSnapshot::new(&store.db)),
                schema: store.schema(),
                target_block: target,
                disk_edge_block: highest,
                live_snapshot: live.clone(),
            };
            for n in 1..=highest {
                let block = layer(0, n);
                for (cf, diff) in [
                    (HistoryCf::AccountFlat, &block.account_flat_diff),
                    (HistoryCf::StorageFlat, &block.storage_flat_diff),
                    (HistoryCf::AccountTrie, &block.account_trie_diff),
                    (HistoryCf::StorageTrie, &block.storage_trie_diff),
                ] {
                    for (key, _) in diff {
                        values.push(reader.lookup(cf, key).expect("historical read"));
                    }
                }
            }
        }
        values
    }

    /// An archive of either layout SHALL store, read as of every block, extend and roll back
    /// one chain alike: a layout 1 archive reopened as one, its entries under its own keys,
    /// the same value of every key as of every block in both (also from fully compacted
    /// files, whose filters its extractor built), and the entries of rolled-back blocks gone.
    #[test]
    fn both_layouts_store_read_extend_and_roll_back_alike() {
        let mut reads = Vec::new();
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            let dir = tempfile::tempdir().expect("temp dir");
            let store = open_in(&dir, ArchiveMode::Full, schema);
            for n in 1..=8 {
                commit(&store, n, None);
            }
            drop(store);
            let store = open(&dir, ArchiveMode::Full);
            assert_eq!(store.schema(), schema);
            let shared_key = schema
                .encode_key(HistoryCf::AccountFlat, &shared(), 3)
                .expect("an account's flat key");
            assert_eq!(
                shared_key.len(),
                match schema {
                    HistorySchema::V1 => 74,
                    HistorySchema::V2 => 36,
                }
            );
            assert_eq!(
                store
                    .db
                    .get_cf(
                        store.cf(ACCOUNT_FLAT_HISTORY).expect("history"),
                        &shared_key
                    )
                    .expect("read history"),
                Some(encode_history_value(Some(&[0xa0, 3])))
            );
            let mut read = read_chain(&store, 8);
            // As of block 2, the shared key held what block 3 replaced.
            assert_eq!(read.get(2 * 8 * 4), Some(&Some(vec![0xa0, 3])));

            for n in 9..=12 {
                commit(&store, n, None);
            }
            read.extend(read_chain(&store, 12));
            store.reconcile_to(10, None).expect("roll back to block 10");
            assert_eq!(store.highest_archived_block().ok(), Some(Some(10)));
            for n in 11..=12 {
                assert!(
                    stored_entries(&store, &layer(0, n))
                        .iter()
                        .all(Option::is_none),
                    "{schema:?} block {n}"
                );
            }
            read.extend(read_chain(&store, 10));
            store.flush_and_compact().expect("flush and compact");
            read.extend(read_chain(&store, 10));
            reads.push(read);
        }
        assert_eq!(reads.first(), reads.last());
        assert!(reads.iter().flatten().any(Option::is_some));
    }

    /// A layout 2 archive SHALL store each entry under its packed key, 36 bytes for an
    /// account's flat key, 68 for a slot's and a path head, the packed path and the block for
    /// a trie node's, and SHALL refuse a commit holding a key in a shape it does not hold,
    /// left as it was.
    #[test]
    fn layout_2_stores_packed_keys_and_refuses_other_shapes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = open(&dir, ArchiveMode::Full);
        commit(&store, 1, None);
        let key_lengths = |name: &str| -> Vec<usize> {
            store
                .db
                .iterator_cf(
                    store.cf(name).expect("history"),
                    rocksdb::IteratorMode::Start,
                )
                .map(|entry| entry.expect("read entry").0.len())
                .collect()
        };
        assert_eq!(key_lengths(ACCOUNT_FLAT_HISTORY), vec![36]);
        assert_eq!(key_lengths(STORAGE_FLAT_HISTORY), vec![68]);
        // Three nibbles: the head, two packed bytes and the block.
        assert_eq!(key_lengths(ACCOUNT_TRIE_HISTORY), vec![1 + 2 + 4]);
        // The account, then two nibbles: the head, one packed byte and the block.
        assert_eq!(key_lengths(STORAGE_TRIE_HISTORY), vec![32 + 1 + 1 + 4]);
        assert!(
            stored_entries(&store, &layer(0, 1))
                .iter()
                .all(Option::is_some)
        );

        let cut_short = ArchiveCommitLayer {
            account_flat_diff: vec![(vec![0x01, 0x02], None)],
            ..layer(0, 2)
        };
        assert!(
            store
                .on_before_commit(None, &[cut_short], Some(1), None)
                .is_err()
        );
        assert_eq!(store.highest_archived_block().ok(), Some(Some(1)));
        assert_eq!(key_lengths(ACCOUNT_FLAT_HISTORY), vec![36]);
    }

    /// Era archives of another layout than the archive they merge into SHALL be refused,
    /// with nothing written: their records are copied byte for byte.
    #[test]
    fn eras_of_another_layout_do_not_merge() {
        use ethrex_storage::api::StorageBackend;
        let dirs = [(); 3].map(|()| tempfile::tempdir().expect("temp dir"));
        let older = open_in(&dirs[0], ArchiveMode::Full, HistorySchema::V1);
        let newer = open_in(&dirs[1], ArchiveMode::Full, HistorySchema::V2);
        for era in [&older, &newer] {
            commit(era, 1, None);
        }
        let disk = ethrex_storage::backend::in_memory::InMemoryBackend::open()
            .expect("in-memory backend")
            .begin_read()
            .expect("read the era's disk");
        let merged = open(&dirs[2], ArchiveMode::Full);
        assert!(merged.merge_eras_from(&[&older, &newer], &[disk]).is_err());
        assert!(!merged.db.path().join(MERGE_DIR).exists());
        assert_eq!(merged.highest_archived_block().ok(), Some(None));
    }

    /// Per history column family and block: entries a bulk commit's blocks give each.
    const BULK_KEYS_PER_BLOCK: u16 = 4_100;

    /// The flat key of a leaf whose hashed path ends in the bytes of `id`: its 64 nibbles and
    /// the leaf flag, as an account's flat key is (no byte of it is the separator, 0xFF).
    fn leaf_flat_key(id: [u8; 4]) -> Vec<u8> {
        let mut hashed = [0u8; 32];
        hashed[28..].copy_from_slice(&id);
        let mut key: Vec<u8> = hashed
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0x0f])
            .collect();
        key.push(16);
        key
    }

    /// Block `n` of a commit large enough to be written in bulk: every column family gets
    /// [`BULK_KEYS_PER_BLOCK`] keys, of which the even ones every block writes again (so a
    /// sparse archive keeps a trie key only at its first change in an interval) and the odd
    /// ones only this block. Every key has its real shape: an account's 64 nibbles and leaf
    /// flag, a slot's after its account's flat key and the separator nibble 17, an account
    /// trie path of nibbles, and a storage trie path after its account's flat key and the
    /// separator.
    fn bulk_layer(n: BlockNumber) -> ArchiveCommitLayer {
        let diff = |kind: u8| -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
            (0..BULK_KEYS_PER_BLOCK)
                .map(|i| {
                    // Base 200, so no key holds the separator byte (0xFF).
                    let (high, low) = ((i / 200) as u8, (i % 200) as u8);
                    let own = if i % 2 == 0 { 0 } else { n as u8 };
                    let previous = match i % 3 {
                        0 => None,
                        // An account's canonical RLP, which the account flat history keeps
                        // in its compact layout.
                        1 if kind == 0x01 => Some(account_rlp(n, i)),
                        _ => Some(vec![kind, n as u8, low]),
                    };
                    let id = [kind, high, low, own];
                    let key = match kind {
                        0x01 => leaf_flat_key(id),
                        0x02 => {
                            let mut key = leaf_flat_key([kind, 0, 0, high]);
                            key.push(17);
                            key.extend(leaf_flat_key(id));
                            key
                        }
                        0x03 => nibbles(&id),
                        _ => storage_key([kind, 0, 0, high], &nibbles(&id)),
                    };
                    (key, previous)
                })
                .collect()
        };
        ArchiveCommitLayer {
            block_number: n,
            block_hash: H256::from_low_u64_be(0x7000 + n),
            parent_state_root: H256::from_low_u64_be(0x8000 + n),
            account_flat_diff: diff(0x01),
            storage_flat_diff: diff(0x02),
            account_trie_diff: diff(0x03),
            storage_trie_diff: diff(0x04),
        }
    }

    /// The canonical RLP of an account block `n` changed, the `i`th of its block.
    fn account_rlp(n: BlockNumber, i: u16) -> Vec<u8> {
        let account = ethrex_common::types::AccountState {
            nonce: n,
            balance: ethrex_common::U256::from(i) << 64,
            ..Default::default()
        };
        ethrex_rlp::encode::RLPEncode::encode_to_vec(&account)
    }

    /// Every history entry and block index record `store` holds, per column family, with
    /// its bounds.
    #[allow(clippy::type_complexity)]
    fn contents(
        store: &RocksDbArchiveStore,
    ) -> (
        Vec<Vec<(Box<[u8]>, Box<[u8]>)>>,
        Option<BlockNumber>,
        Option<BlockNumber>,
    ) {
        let tables = [
            ACCOUNT_FLAT_HISTORY,
            STORAGE_FLAT_HISTORY,
            ACCOUNT_TRIE_HISTORY,
            STORAGE_TRIE_HISTORY,
            BLOCK_REVERSE_INDEX,
        ]
        .map(|name| {
            store
                .db
                .iterator_cf(store.cf(name).expect("table"), rocksdb::IteratorMode::Start)
                .map(|entry| entry.expect("read entry"))
                .collect()
        })
        .to_vec();
        (
            tables,
            store.oldest_archived_block().expect("lowest"),
            store.highest_archived_block().expect("highest"),
        )
    }

    /// A bulk commit, every history column family staged on a thread of its own and the
    /// rollback file written beside the SST files, SHALL store byte for byte what staging
    /// through a batch stores, in every mode: the same history entries (a sparse archive's
    /// trie keys kept only at their first change in an interval, across an interval boundary
    /// inside the commit), the same index records or rollback file records, in block order,
    /// and first-touch sets that make the next commit keep what it keeps after a batch.
    /// Rolling the commits back SHALL leave both the same as well.
    #[test]
    fn bulk_staging_stores_what_batch_staging_stores() {
        const STRIDE: u64 = 12;
        let first: Vec<ArchiveCommitLayer> = (1..=16).map(bulk_layer).collect();
        let second: Vec<ArchiveCommitLayer> = (17..=20).map(bulk_layer).collect();
        for mode in [ArchiveMode::Full, ArchiveMode::Sparse, ArchiveMode::Plain] {
            for irreversible_upto in [None, Some(u64::MAX)] {
                let dirs = [(); 2].map(|()| tempfile::tempdir().expect("temp dir"));
                let [bulk, batch] = [0, 1].map(|i| {
                    let path = dirs[i].path().join("archive");
                    let stride = (mode == ArchiveMode::Sparse).then_some(STRIDE);
                    RocksDbArchiveStore::open_with_options(path, mode, 8 * 1024 * 1024, stride)
                        .expect("open archive")
                });
                bulk.set_bulk_ingest(true);
                let refs: Vec<ArchiveCommitLayerRef<'_>> =
                    first.iter().map(ArchiveCommitLayerRef::from).collect();
                assert!(bulk.staged_entries(&refs) >= BULK_INGEST_MIN_ENTRIES);
                let label = format!("{mode} irreversible {irreversible_upto:?}");
                let same = |what: &str| {
                    assert!(contents(&bulk) == contents(&batch), "{label}: {what}");
                    assert_eq!(
                        rollback::read(bulk.db.path()).expect("rollback file"),
                        rollback::read(batch.db.path()).expect("rollback file"),
                        "{label}: {what}: rollback file"
                    );
                };

                for store in [&bulk, &batch] {
                    store
                        .on_before_commit(None, &first, Some(0), irreversible_upto)
                        .unwrap_or_else(|err| panic!("{label}: archive blocks 1..=16: {err}"));
                }
                same("first commit");
                // Both wrote the accounts in the compact layout, the other values as they are.
                let account_tags: std::collections::BTreeSet<Option<u8>> = contents(&bulk).0
                    [history_index(HistoryCf::AccountFlat)]
                .iter()
                .map(|(_, value)| value.first().copied())
                .collect();
                assert_eq!(
                    account_tags,
                    [Some(0x00), Some(0x01), Some(0x02)].into_iter().collect(),
                    "{label}"
                );
                if irreversible_upto.is_some() {
                    let records = rollback::read(bulk.db.path())
                        .expect("rollback file")
                        .expect("a rollback file");
                    let blocks: Vec<BlockNumber> =
                        records.blocks.iter().map(|(block, _)| *block).collect();
                    assert_eq!(blocks, (1..=16).collect::<Vec<_>>(), "{label}");
                }
                if mode == ArchiveMode::Sparse {
                    // A key every block rewrites: kept at its first change in each interval.
                    let shared = nibbles(&[0x03, 0x00, 0x02, 0x00]);
                    let kept = |n: BlockNumber| {
                        history(&bulk, HistoryCf::AccountTrie, &shared, n).is_some()
                    };
                    assert!(kept(1) && !kept(2) && !kept(12), "{label}");
                    assert!(kept(13) && !kept(14), "{label}");
                }

                // The crash before the main commit of blocks 1..=16: rolled back, then
                // archived again.
                for store in [&bulk, &batch] {
                    store
                        .reconcile_to(0, None)
                        .expect("roll the first commit back");
                }
                same("rolled back");
                for store in [&bulk, &batch] {
                    store
                        .on_before_commit(None, &first, Some(0), irreversible_upto)
                        .unwrap_or_else(|err| {
                            panic!("{label}: archive blocks 1..=16 again: {err}")
                        });
                }
                same("archived again");

                // A commit too small for a bulk write, staged against the first-touch sets
                // the first one left.
                for store in [&bulk, &batch] {
                    store
                        .on_before_commit(None, &second, Some(16), irreversible_upto)
                        .unwrap_or_else(|err| panic!("{label}: archive blocks 17..=20: {err}"));
                }
                same("second commit");
                for store in [&bulk, &batch] {
                    store
                        .reconcile_to(16, None)
                        .expect("roll the second commit back");
                }
                same("second commit rolled back");
            }
        }
    }

    /// The history value of a key of `cf` that held `previous`, in a buffer of its own.
    fn history_value(cf: HistoryCf, previous: Option<&[u8]>) -> Vec<u8> {
        let mut value = Vec::new();
        crate::keys::write_history_value_for(cf, &mut value, previous);
        value
    }

    /// What `stage_layers` stores in a layout 1 archive, which holds any on-disk key without
    /// its separator, SHALL be byte for byte what the allocating encoders give: counts on
    /// both sides of a varint boundary, keys of every length up to the longest, values of
    /// every kind (accounts in the account flat history's compact layout), an empty block,
    /// and Plain mode leaving the trie sections out.
    #[test]
    fn staged_records_match_the_reference_encoding() {
        // Two bytes are appended to each, so lengths run up to the longest on-disk key.
        let keys: Vec<Vec<u8>> = (0..=MAX_ON_DISK_KEY_LEN - 2)
            .map(|len| (0..len).map(|i| (i % 0x12) as u8).collect())
            .collect();
        let diff = |count: usize, salt: u8| -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
            (0..count)
                .map(|i| {
                    let mut key = keys[i % keys.len()].clone();
                    key.push(salt);
                    key.push((i / keys.len()) as u8);
                    let previous = match i % 4 {
                        0 => None,
                        1 => Some(Vec::new()),
                        2 => Some(vec![salt; i % 70]),
                        _ => Some(account_rlp(u64::from(salt), i as u16)),
                    };
                    (key, previous)
                })
                .collect()
        };
        let heavy = ArchiveCommitLayer {
            block_number: 1,
            block_hash: H256::repeat_byte(0x11),
            parent_state_root: H256::repeat_byte(0x22),
            account_flat_diff: diff(127, 0x01),
            storage_flat_diff: diff(1, 0x02),
            account_trie_diff: diff(140, 0x03),
            storage_trie_diff: diff(5, 0x04),
        };
        let empty = ArchiveCommitLayer {
            block_number: 2,
            block_hash: H256::repeat_byte(0x33),
            parent_state_root: H256::repeat_byte(0x44),
            account_flat_diff: Vec::new(),
            storage_flat_diff: Vec::new(),
            account_trie_diff: Vec::new(),
            storage_trie_diff: Vec::new(),
        };
        for mode in [ArchiveMode::Full, ArchiveMode::Plain] {
            let dir = tempfile::tempdir().expect("temp dir");
            let store = open_in(&dir, mode, HistorySchema::V1);
            store
                .on_before_commit(None, &[heavy.clone(), empty.clone()], Some(0), None)
                .expect("archive");
            for layer in [&heavy, &empty] {
                let n = layer.block_number;
                let mut sections = vec![
                    (HistoryCf::AccountFlat, &layer.account_flat_diff),
                    (HistoryCf::StorageFlat, &layer.storage_flat_diff),
                ];
                let trie = [
                    (HistoryCf::AccountTrie, &layer.account_trie_diff),
                    (HistoryCf::StorageTrie, &layer.storage_trie_diff),
                ];
                if mode == ArchiveMode::Full {
                    sections.extend(trie);
                } else {
                    for (cf, diff) in trie {
                        for (key, _) in diff {
                            assert_eq!(history(&store, cf, key, n), None, "{mode} trie entry");
                        }
                    }
                }
                let mut changes: Vec<(HistoryCf, &[u8])> = Vec::new();
                for (cf, diff) in sections {
                    for (key, previous) in diff {
                        assert_eq!(
                            store
                                .db
                                .get_cf(
                                    store.cf(history_cf_name(cf)).expect("history"),
                                    crate::keys::encode_history_key(key, n)
                                )
                                .expect("read history"),
                            Some(history_value(cf, previous.as_deref())),
                            "{mode} block {n} entry"
                        );
                        changes.push((cf, key.as_slice()));
                    }
                }
                assert_eq!(
                    index_record(&store, n, CHANGES_TAG),
                    Some(encode_changes(&changes)),
                    "{mode} block {n} changes"
                );
                let header = BlockHeaderRecord {
                    block_hash: layer.block_hash,
                    parent_state_root: layer.parent_state_root,
                };
                assert_eq!(
                    index_record(&store, n, HEADER_TAG),
                    Some(header.encode().to_vec())
                );
            }
            // A key longer than any the store writes is refused, not cut short.
            let too_long = ArchiveCommitLayer {
                block_number: 3,
                account_flat_diff: vec![(vec![0x01; MAX_ON_DISK_KEY_LEN + 1], None)],
                ..empty.clone()
            };
            assert!(
                store
                    .on_before_commit(None, &[too_long], Some(2), None)
                    .is_err()
            );
            assert_eq!(store.highest_archived_block().ok(), Some(Some(2)));
        }
    }

    /// The account whose hashed address ends in the four bytes of block `n`'s number.
    fn changed_account(n: BlockNumber) -> H256 {
        let mut hashed = [0u8; 32];
        hashed[28..].copy_from_slice(&u32::try_from(n).unwrap().to_be_bytes());
        H256(hashed)
    }

    /// Block `n`, whose only flat change is to [`changed_account`] of `n`.
    fn flat_change_layer(n: BlockNumber) -> ArchiveCommitLayer {
        ArchiveCommitLayer {
            block_number: n,
            block_hash: H256::from_low_u64_be(0x9000 + n),
            parent_state_root: H256::from_low_u64_be(0xa000 + n),
            account_flat_diff: vec![(leaf_flat_key(u32::try_from(n).unwrap().to_be_bytes()), None)],
            storage_flat_diff: Vec::new(),
            account_trie_diff: Vec::new(),
            storage_trie_diff: Vec::new(),
        }
    }

    /// An archive whose checkpoints are 1024 blocks apart SHALL read the flat changes of every
    /// block a rebuild needs, both from the 64-block chunks it wrote before coarse chunks and
    /// from the 512-block chunks it writes now, and from both in one read across the cutover.
    #[test]
    fn coarse_flat_changes_chunks_read_legacy_fine_chunks_alike() {
        use crate::index::FLAT_CHANGES_CHUNK_SIZE;
        const STRIDE: u64 = 1024;
        let coarse = flat_changes_chunk_size(STRIDE);
        assert_eq!(
            (
                coarse,
                flat_changes_chunk_size(256),
                flat_changes_chunk_size(4)
            ),
            (512, FLAT_CHANGES_CHUNK_SIZE, FLAT_CHANGES_CHUNK_SIZE)
        );

        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir, ArchiveMode::Sparse);
        let index = store.cf(BLOCK_REVERSE_INDEX).expect("index");
        // Blocks 1 to 1024 in fine chunks, as an archive wrote them before coarse ones, then
        // blocks 1025 to 2048 in coarse ones: commits of 100 blocks no deep reorg can unwind,
        // so a commit's blocks of a chunk share one record keyed at the last of them.
        let layers: Vec<ArchiveCommitLayer> = (1..=2 * STRIDE).map(flat_change_layer).collect();
        let (legacy, current) = layers.split_at(STRIDE as usize);
        for (blocks, chunk) in [(legacy, FLAT_CHANGES_CHUNK_SIZE), (current, coarse)] {
            for commit in blocks.chunks(100) {
                let refs: Vec<ArchiveCommitLayerRef<'_>> =
                    commit.iter().map(ArchiveCommitLayerRef::from).collect();
                let upto = commit.last().map(|layer| layer.block_number);
                for (key, value) in sparse_flat_changes_records(&refs, upto, chunk).unwrap() {
                    store.db.put_cf(index, key, value).unwrap();
                }
            }
        }

        let snapshot = ArchiveSnapshot::new(&store.db);
        let read = |low: u64, high: u64, chunk: u64| {
            crate::sparse::read_change_set(&snapshot, low, high, chunk)
                .unwrap()
                .accounts
        };
        for block in [
            1, 63, 64, 65, 500, 511, 512, 513, 1000, 1023, 1025, 1100, 1535, 1536, 1537, 2000, 2047,
        ] {
            // A rebuild from the checkpoint before the block, and one from the checkpoint after.
            let previous = (block - 1) / STRIDE * STRIDE;
            for (low, high) in [(previous, block), (block, previous + STRIDE)] {
                let accounts = read(low, high, coarse);
                for n in low + 1..=high {
                    assert!(
                        accounts.binary_search(&changed_account(n)).is_ok(),
                        "({low}, {high}] misses block {n}"
                    );
                }
                // Only blocks of the coarse chunks the range touches.
                let first = (low + 1) / coarse * coarse;
                let last = high / coarse * coarse + coarse - 1;
                assert!(
                    accounts
                        .iter()
                        .all(|account| (first..=last).contains(&changed_account_block(account))),
                    "({low}, {high}] reads blocks outside [{first}, {last}]"
                );
                // Below the coarse records, what the fine read of an archive before them found
                // is found again.
                if high <= STRIDE {
                    let fine = read(low, high, FLAT_CHANGES_CHUNK_SIZE);
                    for n in low + 1..=high {
                        assert!(fine.binary_search(&changed_account(n)).is_ok());
                    }
                    assert!(
                        fine.iter()
                            .all(|account| accounts.binary_search(account).is_ok())
                    );
                }
            }
        }
    }

    /// The flat-changes chunk SHALL be 64 blocks below a 512-block checkpoint stride, 512 from
    /// it, 4096 from a 4096-block stride and half the interval from a 16384-block one, up to
    /// 32768 blocks, each size a multiple of the smaller ones; an archive SHALL read every
    /// block's flat changes, with the largest chunk, from records written with each size in
    /// turn and across every cutover; and two commits that each hold part of one chunk SHALL
    /// each leave a record of their own, both read.
    #[test]
    fn flat_changes_chunks_of_every_size_read_alike() {
        use crate::index::{
            COARSE_FLAT_CHANGES_CHUNK_SIZE, FLAT_CHANGES_CHUNK_SIZE, MAX_FLAT_CHANGES_CHUNK_SIZE,
            WIDE_FLAT_CHANGES_CHUNK_SIZE, decode_index_key,
        };
        assert_eq!(
            [
                64,
                511,
                512,
                1024,
                4095,
                4096,
                8191,
                8192,
                65535,
                65536,
                1 << 20
            ]
            .map(flat_changes_chunk_size),
            [64, 64, 512, 512, 512, 4096, 4096, 4096, 16384, 32768, 32768]
        );
        let sizes = [
            FLAT_CHANGES_CHUNK_SIZE,
            COARSE_FLAT_CHANGES_CHUNK_SIZE,
            WIDE_FLAT_CHANGES_CHUNK_SIZE,
            flat_changes_chunk_size(16384),
            flat_changes_chunk_size(32768),
            MAX_FLAT_CHANGES_CHUNK_SIZE,
        ];
        for pair in sizes.windows(2) {
            assert_eq!(pair[1] % pair[0], 0, "{} divides {}", pair[0], pair[1]);
        }
        let put_commits = |store: &RocksDbArchiveStore,
                           blocks: &[ArchiveCommitLayer],
                           commit_len: usize,
                           chunk: u64| {
            let index = store.cf(BLOCK_REVERSE_INDEX).expect("index");
            let mut keys = Vec::new();
            for commit in blocks.chunks(commit_len) {
                let refs: Vec<ArchiveCommitLayerRef<'_>> =
                    commit.iter().map(ArchiveCommitLayerRef::from).collect();
                let upto = commit.last().map(|layer| layer.block_number);
                for (key, value) in sparse_flat_changes_records(&refs, upto, chunk).unwrap() {
                    keys.push(decode_index_key(&key).unwrap().0);
                    store.db.put_cf(index, key, value).unwrap();
                }
            }
            keys
        };

        // 4096 blocks written with each chunk size in turn, smallest first, in commits of 1000
        // blocks no deep reorg can unwind: several commits hold parts of one chunk.
        const SPAN: u64 = 4096;
        let upto = SPAN * sizes.len() as u64;
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir, ArchiveMode::Sparse);
        let layers: Vec<ArchiveCommitLayer> = (1..=upto).map(flat_change_layer).collect();
        for (blocks, chunk) in layers.chunks(SPAN as usize).zip(sizes) {
            put_commits(&store, blocks, 1000, chunk);
        }
        // The first block of the chunk after the widest one every read below ends in, with a
        // record of its own: no read reaches it.
        let widest = MAX_FLAT_CHANGES_CHUNK_SIZE;
        let sentinel = widest;
        assert!(sentinel > upto);
        put_commits(&store, &[flat_change_layer(sentinel)], 1, widest);
        let snapshot = ArchiveSnapshot::new(&store.db);
        for block in [
            1u64, 64, 1000, 1001, 2048, 4096, 4097, 5000, 8191, 8192, 8193, 10_000, 12_288, 12_289,
            15_000, 16_383, 16_384, 16_385, 20_480, 20_481, 24_575, 24_576,
        ] {
            for (low, high) in [
                (block - 1, block),
                (block.saturating_sub(SPAN), block),
                (block - 1, (block + SPAN - 1).min(upto)),
            ] {
                let accounts = crate::sparse::read_change_set(&snapshot, low, high, widest)
                    .unwrap()
                    .accounts;
                for n in low + 1..=high {
                    assert!(
                        accounts.binary_search(&changed_account(n)).is_ok(),
                        "({low}, {high}] misses block {n}"
                    );
                }
                let last = high / widest * widest + widest - 1;
                assert!(
                    accounts
                        .iter()
                        .all(|account| changed_account_block(account) <= last),
                    "({low}, {high}] reads blocks past {last}"
                );
                assert!(
                    accounts.binary_search(&changed_account(sentinel)).is_err(),
                    "({low}, {high}] reads the record past the widest chunk"
                );
            }
        }

        // Two commits of 1024 blocks over one chunk: the first leaves one record,
        // the second one for its blocks of that chunk and one for the next chunk's first block.
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir, ArchiveMode::Sparse);
        let layers: Vec<ArchiveCommitLayer> = (2049..=4096).map(flat_change_layer).collect();
        let keys = put_commits(&store, &layers, 1024, WIDE_FLAT_CHANGES_CHUNK_SIZE);
        assert_eq!(keys, vec![3072, 4095, 4096]);
        let snapshot = ArchiveSnapshot::new(&store.db);
        let accounts =
            crate::sparse::read_change_set(&snapshot, 2048, 3000, WIDE_FLAT_CHANGES_CHUNK_SIZE)
                .unwrap()
                .accounts;
        // Both records of the chunk are read: every block of it, the second commit's too.
        assert_eq!(
            accounts,
            (2049..=4095).map(changed_account).collect::<Vec<_>>()
        );
    }

    /// Archives blocks `first` to `last` ([`flat_change_layer`]) as one commit no deep reorg
    /// can unwind, on a disk at the block before `first`.
    fn commit_flat_changes(store: &RocksDbArchiveStore, first: BlockNumber, last: BlockNumber) {
        let layers: Vec<ArchiveCommitLayer> = (first..=last).map(flat_change_layer).collect();
        store
            .on_before_commit(None, &layers, Some(first - 1), Some(last))
            .unwrap_or_else(|err| panic!("archive blocks {first} to {last}: {err}"));
    }

    /// The blocks the flat-changes records of blocks `first` to `last` are keyed at.
    fn flat_changes_keys(
        store: &RocksDbArchiveStore,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Vec<BlockNumber> {
        store
            .flat_changes_records_in(first, last)
            .unwrap()
            .into_iter()
            .map(|(block_number, _)| block_number)
            .collect()
    }

    /// Asserts that every read of a block range around each block of `blocks`, none past
    /// `upto`, finds every block of the range changed.
    fn assert_reads_every_block(
        store: &RocksDbArchiveStore,
        blocks: &[BlockNumber],
        upto: BlockNumber,
    ) {
        let chunk = flat_changes_chunk_size(store.stride);
        let snapshot = ArchiveSnapshot::new(&store.db);
        for &block in blocks {
            for (low, high) in [
                (block - 1, block),
                (block.saturating_sub(chunk), block),
                (block - 1, (block + chunk - 1).min(upto)),
            ] {
                let accounts = crate::sparse::read_change_set(&snapshot, low, high, chunk)
                    .unwrap()
                    .accounts;
                for n in low + 1..=high {
                    assert!(
                        accounts.binary_search(&changed_account(n)).is_ok(),
                        "({low}, {high}] misses block {n}"
                    );
                }
            }
        }
    }

    /// The records several commits left in one chunk SHALL stay apart while the chunk is past
    /// the prune line, and, once the line passes its end, SHALL become one record at the last
    /// of them naming every block of the chunk once, with the cursor at the chunk's end; the
    /// next chunk, past the line, SHALL keep its records, and every range SHALL read the same
    /// blocks before and after.
    #[test]
    fn a_chunks_records_merge_once_the_prune_line_passes_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir, ArchiveMode::Sparse);
        let chunk = flat_changes_chunk_size(store.stride);
        assert_eq!(chunk, 4096);
        // Commits of 500 blocks: the one from 4001 ends the first chunk's records at 4095.
        for first in (1..=4001).step_by(500) {
            commit_flat_changes(&store, first, first + 499);
        }
        let probes = [1, 499, 500, 501, 2048, 4000, 4095, 4096, 4097, 4500];
        assert_eq!(
            flat_changes_keys(&store, 0, chunk - 1),
            vec![500, 1000, 1500, 2000, 2500, 3000, 3500, 4000, 4095]
        );
        assert_eq!(store.bounds().unwrap().flat_changes_coalesced_upto, None);
        assert_reads_every_block(&store, &probes, 4500);

        // The next commit's prune line, 4500, passes the first chunk's end.
        commit_flat_changes(&store, 4501, 5000);
        let records = store.flat_changes_records_in(0, chunk - 1).unwrap();
        assert_eq!(
            records.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            vec![4095]
        );
        let merged = decode_flat_changes(&records[0].1).unwrap();
        assert_eq!(
            merged.accounts,
            (1..=4095).map(changed_account).collect::<Vec<_>>()
        );
        assert!(merged.storage.is_empty());
        assert_eq!(
            store.bounds().unwrap().flat_changes_coalesced_upto,
            Some(chunk - 1)
        );
        assert_eq!(
            flat_changes_keys(&store, chunk, 2 * chunk - 1),
            vec![4500, 5000]
        );
        assert_reads_every_block(&store, &probes, 5000);

        // Reopened, the cursor is where the commit left it.
        drop(store);
        let store = open(&dir, ArchiveMode::Sparse);
        assert_eq!(
            store.bounds().unwrap().flat_changes_coalesced_upto,
            Some(chunk - 1)
        );
    }

    /// An index holding flat-changes records in both layouts, as one an archive wrote partly
    /// before records were kept compact does, SHALL read every block a rebuild needs across
    /// both, and a chunk of records in both SHALL merge into one compact record naming every
    /// block of the chunk.
    #[test]
    fn legacy_and_compact_flat_changes_records_read_and_merge_alike() {
        use crate::index::encode_legacy_flat_changes;

        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir, ArchiveMode::Sparse);
        let chunk = flat_changes_chunk_size(store.stride);
        for first in (1..=4001).step_by(500) {
            commit_flat_changes(&store, first, first + 499);
        }
        let index = store.cf(BLOCK_REVERSE_INDEX).unwrap();
        let records = store.flat_changes_records_in(0, 4500).unwrap();
        for (position, (block_number, record)) in records.iter().enumerate() {
            if position % 2 == 0 {
                let legacy = encode_legacy_flat_changes(&decode_flat_changes(record).unwrap());
                store
                    .db
                    .put_cf(index, index_key(*block_number, FLAT_CHANGES_TAG), legacy)
                    .unwrap();
            }
        }
        let compact = |records: &[(BlockNumber, Vec<u8>)]| {
            records
                .iter()
                .filter(|(_, record)| record.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE))
                .count()
        };
        let mixed = store.flat_changes_records_in(0, 4500).unwrap();
        // Records in each layout, in every part of the range.
        assert_eq!(mixed.len(), 10);
        assert_eq!(compact(&mixed), 5);
        let probes = [1, 499, 500, 501, 2048, 4000, 4095, 4096, 4097, 4500];
        assert_reads_every_block(&store, &probes, 4500);

        // The next commit's prune line passes the first chunk's end: its records merge.
        commit_flat_changes(&store, 4501, 5000);
        let records = store.flat_changes_records_in(0, chunk - 1).unwrap();
        assert_eq!(
            records.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            vec![4095]
        );
        assert_eq!(compact(&records), 1);
        assert_eq!(
            decode_flat_changes(&records[0].1).unwrap().accounts,
            (1..=4095).map(changed_account).collect::<Vec<_>>()
        );
        assert_reads_every_block(&store, &probes, 5000);
    }

    /// A rollback of blocks past the prune line SHALL leave a merged chunk below it as it is,
    /// and a deep reorg into it SHALL be refused; were a rollback to reach a merged chunk, the
    /// cursor SHALL go back to the end of the chunk before the one the rollback starts in.
    #[test]
    fn merged_chunks_outlive_rollbacks_above_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir, ArchiveMode::Sparse);
        let chunk = flat_changes_chunk_size(store.stride);
        for first in (1..=4501).step_by(500) {
            commit_flat_changes(&store, first, first + 499);
        }
        assert_eq!(flat_changes_keys(&store, 0, chunk - 1), vec![4095]);

        // The last commit's blocks archived again, as after its main commit failed.
        let layers: Vec<ArchiveCommitLayer> = (4501..=5000).map(flat_change_layer).collect();
        store
            .on_before_commit(None, &layers, Some(4500), Some(5000))
            .unwrap();
        assert_eq!(flat_changes_keys(&store, 0, chunk - 1), vec![4095]);
        assert_eq!(
            store.bounds().unwrap().flat_changes_coalesced_upto,
            Some(chunk - 1)
        );
        assert_reads_every_block(&store, &[1, 4095, 4096, 4500, 4501], 5000);

        // A deep reorg from block 3000, inside the merged chunk, is refused.
        assert!(
            store
                .on_before_commit(
                    Some((3000, 5000)),
                    &[flat_change_layer(3000)],
                    Some(5000),
                    None
                )
                .is_err()
        );
        assert_eq!(flat_changes_keys(&store, 0, chunk - 1), vec![4095]);

        // The cursor where a rollback from `from` leaves it.
        let rolled_back = |coalesced: BlockNumber, from: BlockNumber| {
            let mut bounds = store.bounds().unwrap();
            bounds.changes_pruned_upto = None;
            bounds.flat_changes_coalesced_upto = Some(coalesced);
            store
                .stage_rollback_from(
                    &mut WriteBatch::default(),
                    &mut bounds,
                    from,
                    &mut ArchiveWrite::default(),
                )
                .unwrap();
            bounds.flat_changes_coalesced_upto
        };
        assert_eq!(rolled_back(chunk - 1, 4801), Some(chunk - 1));
        assert_eq!(rolled_back(chunk - 1, 3000), None);
        assert_eq!(rolled_back(2 * chunk - 1, 5000), Some(chunk - 1));
    }

    /// An archive written before chunks were merged, its records in chunks of 64, 512 and
    /// 2048 blocks and no cursor, SHALL have its chunks merged from its lowest block on, at
    /// most four a commit, each into one record, and SHALL read every block alike throughout.
    #[test]
    fn chunks_written_before_merging_merge_over_later_commits() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir, ArchiveMode::Sparse);
        let chunk = flat_changes_chunk_size(store.stride);
        let index = store.cf(BLOCK_REVERSE_INDEX).unwrap();
        // Blocks 1 to 5 chunks' worth, in commits of 1000 blocks no deep reorg can unwind,
        // their records in the chunks archives used before.
        let upto = 5 * chunk;
        let layers: Vec<ArchiveCommitLayer> = (1..=upto).map(flat_change_layer).collect();
        for (blocks, legacy_chunk) in layers
            .chunks(chunk as usize)
            .zip([64, 512, 2048, 2048, 2048])
        {
            for commit in blocks.chunks(1000) {
                let refs: Vec<ArchiveCommitLayerRef<'_>> =
                    commit.iter().map(ArchiveCommitLayerRef::from).collect();
                let last = commit.last().map(|layer| layer.block_number);
                for (key, value) in sparse_flat_changes_records(&refs, last, legacy_chunk).unwrap()
                {
                    store.db.put_cf(index, key, value).unwrap();
                }
            }
        }
        let meta = store.cf(ARCHIVE_META).unwrap();
        for (key, value) in [
            (LOWEST_BLOCK_KEY, 0),
            (HIGHEST_BLOCK_KEY, upto),
            (CHANGES_PRUNED_UPTO_KEY, upto),
        ] {
            store.db.put_cf(meta, key, value.to_be_bytes()).unwrap();
        }
        drop(store);
        let store = open(&dir, ArchiveMode::Sparse);
        assert_eq!(store.bounds().unwrap().flat_changes_coalesced_upto, None);
        let records_of = |chunk_index: u64| {
            flat_changes_keys(&store, chunk_index * chunk, (chunk_index + 1) * chunk - 1).len()
        };
        assert!((0..5).all(|chunk_index| records_of(chunk_index) >= 2));
        let probes: Vec<BlockNumber> = (0..5)
            .flat_map(|chunk_index| {
                let start = chunk_index * chunk;
                [
                    start.max(1),
                    start + 1,
                    start + 63,
                    start + 64,
                    start + chunk - 1,
                ]
            })
            .collect();
        assert_reads_every_block(&store, &probes, upto);

        // The first commit merges the first four chunks, the next one the fifth.
        commit_flat_changes(&store, upto + 1, upto + 10);
        assert_eq!(
            store.bounds().unwrap().flat_changes_coalesced_upto,
            Some(4 * chunk - 1)
        );
        assert!((0..4).all(|chunk_index| records_of(chunk_index) == 1));
        assert!(records_of(4) >= 2);
        assert_reads_every_block(&store, &probes, upto);

        commit_flat_changes(&store, upto + 11, upto + 20);
        assert_eq!(
            store.bounds().unwrap().flat_changes_coalesced_upto,
            Some(5 * chunk - 1)
        );
        assert!((0..5).all(|chunk_index| records_of(chunk_index) == 1));
        assert_reads_every_block(&store, &probes, upto);
    }

    /// [`open`] as a sparse archive whose checkpoints are `stride` blocks apart.
    fn open_with_stride(dir: &tempfile::TempDir, stride: u64) -> RocksDbArchiveStore {
        RocksDbArchiveStore::open_with_schema(
            dir.path().join("archive"),
            ArchiveMode::Sparse,
            8 * 1024 * 1024,
            Some(stride),
            HistorySchema::CURRENT,
        )
        .expect("open archive")
    }

    /// Writes the flat-changes records of `layers`, archived in commits of `commit_len` blocks
    /// no deep reorg can unwind, in chunks of `chunk` blocks, straight into `store`'s index.
    fn put_flat_changes_records(
        store: &RocksDbArchiveStore,
        layers: &[ArchiveCommitLayer],
        commit_len: usize,
        chunk: u64,
    ) {
        let index = store.cf(BLOCK_REVERSE_INDEX).unwrap();
        for commit in layers.chunks(commit_len) {
            let refs: Vec<ArchiveCommitLayerRef<'_>> =
                commit.iter().map(ArchiveCommitLayerRef::from).collect();
            let last = commit.last().map(|layer| layer.block_number);
            for (key, value) in sparse_flat_changes_records(&refs, last, chunk).unwrap() {
                store.db.put_cf(index, key, value).unwrap();
            }
        }
    }

    /// Sets `store`'s bounds as an archive of blocks up to `highest`, with changed-keys
    /// records dropped up to it, holding the flat-changes merge cursor `coalesced`.
    fn put_bounds(
        store: &RocksDbArchiveStore,
        highest: BlockNumber,
        coalesced: Option<BlockNumber>,
    ) {
        let meta = store.cf(ARCHIVE_META).unwrap();
        for (key, value) in [
            (LOWEST_BLOCK_KEY, 0),
            (HIGHEST_BLOCK_KEY, highest),
            (CHANGES_PRUNED_UPTO_KEY, highest),
        ] {
            store.db.put_cf(meta, key, value.to_be_bytes()).unwrap();
        }
        if let Some(coalesced) = coalesced {
            store
                .db
                .put_cf(
                    meta,
                    FLAT_CHANGES_COALESCED_UPTO_KEY,
                    coalesced.to_be_bytes(),
                )
                .unwrap();
        }
    }

    /// An archive whose checkpoints are 16384, 32768 or 65536 blocks apart SHALL merge its
    /// records in chunks of half an interval, two chunks of 8192 blocks, one of 16384 or one of
    /// 32768 a commit, each
    /// into one record at its last naming every block of the chunk, and SHALL read every block
    /// alike throughout.
    #[test]
    fn half_interval_chunks_merge_fewer_per_commit() {
        for (stride, per_commit) in [(16384u64, 2u64), (32768, 1), (65536, 1)] {
            let dir = tempfile::tempdir().unwrap();
            let store = open_with_stride(&dir, stride);
            let chunk = flat_changes_chunk_size(store.stride);
            assert_eq!(chunk, stride / 2, "stride {stride}");
            assert_eq!(flat_changes_chunks_coalesced_per_commit(chunk), per_commit);
            // Three chunks' worth of blocks, in commits of 4096 blocks no deep reorg can
            // unwind, archived before chunks were merged: several records a chunk, no cursor.
            const CHUNKS: u64 = 3;
            let upto = CHUNKS * chunk;
            let layers: Vec<ArchiveCommitLayer> = (1..=upto).map(flat_change_layer).collect();
            put_flat_changes_records(&store, &layers, 4096, chunk);
            put_bounds(&store, upto, None);
            drop(store);
            let store = open_with_stride(&dir, stride);
            assert_eq!(store.bounds().unwrap().flat_changes_coalesced_upto, None);
            let records_of = |chunk_index: u64| {
                flat_changes_keys(&store, chunk_index * chunk, (chunk_index + 1) * chunk - 1)
            };
            assert!((0..CHUNKS).all(|chunk_index| records_of(chunk_index).len() >= 2));
            let probes: Vec<BlockNumber> = (0..CHUNKS)
                .flat_map(|chunk_index| {
                    let start = chunk_index * chunk;
                    [
                        start.max(1),
                        start + 1,
                        start + chunk / 2,
                        start + chunk - 1,
                    ]
                })
                .collect();
            assert_reads_every_block(&store, &probes, upto);

            let mut merged = 0;
            let mut next = upto + 1;
            while merged < CHUNKS {
                commit_flat_changes(&store, next, next + 9);
                next += 10;
                merged = (merged + per_commit).min(CHUNKS);
                let context = format!("stride {stride}, {merged} chunks merged");
                assert_eq!(
                    store.bounds().unwrap().flat_changes_coalesced_upto,
                    Some(merged * chunk - 1),
                    "{context}"
                );
                for chunk_index in 0..merged {
                    let end = (chunk_index + 1) * chunk - 1;
                    let records = store
                        .flat_changes_records_in(chunk_index * chunk, end)
                        .unwrap();
                    assert_eq!(
                        records.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                        vec![end],
                        "{context}"
                    );
                    let first = (chunk_index * chunk).max(1);
                    assert_eq!(
                        decode_flat_changes(&records[0].1).unwrap().accounts,
                        (first..=end).map(changed_account).collect::<Vec<_>>(),
                        "{context}"
                    );
                }
                assert!(
                    (merged..CHUNKS).all(|chunk_index| records_of(chunk_index).len() >= 2),
                    "{context}"
                );
                assert_reads_every_block(&store, &probes, upto);
            }
        }
    }

    /// An archive whose chunks grew with a wider stride, its records merged in 4096-block
    /// chunks up to a cursor inside an 8192-block chunk, SHALL merge that chunk whole on its
    /// next commit, the record merged before included, leave the chunks below the cursor as
    /// they are, and read every block alike.
    #[test]
    fn a_chunk_grown_with_the_stride_is_merged_whole() {
        use crate::index::WIDE_FLAT_CHANGES_CHUNK_SIZE;
        let dir = tempfile::tempdir().unwrap();
        let store = open_with_stride(&dir, 16384);
        let chunk = flat_changes_chunk_size(store.stride);
        assert_eq!(chunk, 8192);
        let previous_chunk = WIDE_FLAT_CHANGES_CHUNK_SIZE;
        // Blocks 1 to 12287 merged in 4096-block chunks, one record each, as an archive merged
        // them before its chunks grew; blocks 12288 to 24576 in commits of 1000 blocks, several
        // records a chunk.
        let upto = 3 * chunk;
        let layers: Vec<ArchiveCommitLayer> = (1..=upto).map(flat_change_layer).collect();
        let (merged_before, after) = layers.split_at(3 * previous_chunk as usize - 1);
        put_flat_changes_records(&store, merged_before, merged_before.len(), previous_chunk);
        put_flat_changes_records(&store, after, 1000, previous_chunk);
        let cursor = 3 * previous_chunk - 1;
        put_bounds(&store, upto, Some(cursor));
        drop(store);
        let store = open_with_stride(&dir, 16384);
        assert_eq!(
            store.bounds().unwrap().flat_changes_coalesced_upto,
            Some(cursor)
        );
        assert_eq!(
            flat_changes_keys(&store, 0, cursor),
            vec![4095, 8191, 12287]
        );
        assert!(flat_changes_keys(&store, cursor + 1, 2 * chunk - 1).len() >= 2);
        let probes = [1, 4095, 4096, 8191, 8192, 12287, 12288, 16383, 16384, 24575];
        assert_reads_every_block(&store, &probes, upto);

        // The chunk holding the cursor, from 8192 to 16383, merged whole, then the next one.
        commit_flat_changes(&store, upto + 1, upto + 10);
        assert_eq!(
            store.bounds().unwrap().flat_changes_coalesced_upto,
            Some(3 * chunk - 1)
        );
        let records = store.flat_changes_records_in(chunk, 2 * chunk - 1).unwrap();
        assert_eq!(
            records.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            vec![2 * chunk - 1]
        );
        assert_eq!(
            decode_flat_changes(&records[0].1).unwrap().accounts,
            (chunk..2 * chunk).map(changed_account).collect::<Vec<_>>()
        );
        assert_eq!(
            flat_changes_keys(&store, 2 * chunk, 3 * chunk - 1),
            vec![3 * chunk - 1]
        );
        // Below the cursor, the 4096-block records merged before stay as they were.
        assert_eq!(flat_changes_keys(&store, 0, chunk - 1), vec![4095, 8191]);
        assert_reads_every_block(&store, &probes, upto);
    }

    /// At the last block there is, a read SHALL still take the records keyed there, and the
    /// merge cursor SHALL reach it and stop, merging nothing further on later commits, with
    /// no overflow.
    #[test]
    fn reads_and_merges_end_at_the_last_block_number() {
        use crate::index::MAX_FLAT_CHANGES_CHUNK_SIZE;
        let dir = tempfile::tempdir().unwrap();
        let store = open_with_stride(&dir, 65536);
        let chunk = flat_changes_chunk_size(store.stride);
        assert_eq!(chunk, MAX_FLAT_CHANGES_CHUNK_SIZE);

        // A record keyed at the last block: a read ending there takes it.
        let last_account = H256::repeat_byte(0x77);
        let index = store.cf(BLOCK_REVERSE_INDEX).unwrap();
        store
            .db
            .put_cf(
                index,
                index_key(u64::MAX, FLAT_CHANGES_TAG),
                encode_flat_changes(&FlatChanges {
                    accounts: vec![last_account],
                    storage: Vec::new(),
                }),
            )
            .unwrap();
        let snapshot = ArchiveSnapshot::new(&store.db);
        assert_eq!(
            crate::sparse::read_change_set(&snapshot, u64::MAX - 1, u64::MAX, chunk)
                .unwrap()
                .accounts,
            vec![last_account]
        );

        // The cursor at the end of the chunk before the last one: the last chunk merges, the
        // cursor ends at the last block, and a later commit leaves it there.
        let mut bounds = store.bounds().unwrap();
        bounds.changes_pruned_upto = Some(u64::MAX);
        bounds.flat_changes_coalesced_upto = Some(u64::MAX - chunk);
        store
            .stage_flat_changes_coalesce(&mut WriteBatch::default(), &mut bounds, u64::MAX)
            .unwrap();
        assert_eq!(bounds.flat_changes_coalesced_upto, Some(u64::MAX));
        store
            .stage_flat_changes_coalesce(&mut WriteBatch::default(), &mut bounds, u64::MAX)
            .unwrap();
        assert_eq!(bounds.flat_changes_coalesced_upto, Some(u64::MAX));
    }

    /// The block [`changed_account`] gives `account` for.
    fn changed_account_block(account: &H256) -> u64 {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&account.as_bytes()[28..]);
        u64::from(u32::from_be_bytes(bytes))
    }

    /// The history column families, by name and kind.
    const HISTORY_KINDS: [(&str, HistoryCf); 4] = [
        (ACCOUNT_FLAT_HISTORY, HistoryCf::AccountFlat),
        (STORAGE_FLAT_HISTORY, HistoryCf::StorageFlat),
        (ACCOUNT_TRIE_HISTORY, HistoryCf::AccountTrie),
        (STORAGE_TRIE_HISTORY, HistoryCf::StorageTrie),
    ];

    /// The flat key of the hash whose first byte is `first` and every other `fill`: its 64
    /// nibbles and the leaf flag.
    fn flat_key_of(first: u8, fill: u8) -> Vec<u8> {
        let mut hashed = [fill; 32];
        hashed[0] = first;
        let mut key = nibbles(&hashed);
        key.push(16);
        key
    }

    /// On-disk keys of every column family, in the shapes the main store writes: accounts and
    /// slots whose hashes start with every high nibble, and trie paths of the depths shards
    /// cut at and of others, the root's included, under accounts of every high nibble.
    fn merge_test_keys() -> Vec<(HistoryCf, Vec<u8>)> {
        let path = |first: u8, depth: usize| -> Vec<u8> {
            (0..depth)
                .map(|nibble| (usize::from(first) + nibble * 7) as u8 & 0x0F)
                .collect()
        };
        let mut keys = Vec::new();
        for high in 0..16u8 {
            let account = flat_key_of(high << 4 | (15 - high), 0x5a);
            keys.push((HistoryCf::AccountFlat, account.clone()));
            let mut slot = account.clone();
            slot.push(17);
            slot.extend(flat_key_of((15 - high) << 4 | high, 0xa5));
            keys.push((HistoryCf::StorageFlat, slot));
            for depth in [0, 1, 3, 4, 5, 6, 7, 8, 9, 10, 12, 63] {
                if depth != 0 || high == 0 {
                    keys.push((HistoryCf::AccountTrie, path(high, depth)));
                }
                let mut storage_path = account.clone();
                storage_path.push(17);
                storage_path.extend(path(15 - high, depth));
                keys.push((HistoryCf::StorageTrie, storage_path));
            }
        }
        keys
    }

    /// The shards of an era merge SHALL be increasing and cover every key once, from the
    /// first to the last, and SHALL never part the records of one on-disk key, nor copies of
    /// one key from two eras, in either layout and for keys of every shape; the keys of
    /// hashes starting with every high nibble SHALL spread over every shard of a flat column
    /// family; and the block index SHALL be cut where each era after the first starts.
    #[test]
    fn merge_shards_cover_every_key_and_keep_each_on_disk_key_whole() {
        let shard_of = |boundaries: &[Vec<u8>], key: &[u8]| {
            boundaries.partition_point(|boundary| boundary.as_slice() <= key)
        };
        let blocks: [BlockNumber; 5] = [0, 1, 0xFF, 0x1_0000, u64::from(u32::MAX)];
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            for (name, cf) in HISTORY_KINDS {
                let boundaries = merge_shard_boundaries(name, schema, &[]);
                assert!(!boundaries.is_empty(), "{name} is sharded");
                assert!(boundaries.iter().all(|boundary| !boundary.is_empty()));
                assert!(
                    boundaries.windows(2).all(|pair| pair[0] < pair[1]),
                    "{name}'s boundaries increase"
                );
                let mut shards_hit = std::collections::BTreeSet::new();
                for (_, on_disk_key) in merge_test_keys()
                    .into_iter()
                    .filter(|(kind, _)| *kind == cf)
                {
                    let keys: Vec<Vec<u8>> = blocks
                        .iter()
                        .map(|&block| schema.encode_key(cf, &on_disk_key, block).unwrap())
                        .collect();
                    let shard = shard_of(&boundaries, &keys[0]);
                    assert!(
                        keys.iter().all(|key| shard_of(&boundaries, key) == shard),
                        "{name} parts the records of one on-disk key in layout {}",
                        schema.version()
                    );
                    let (identity, _) = schema.split_key(cf, &keys[0]).unwrap();
                    assert!(
                        boundaries
                            .iter()
                            .all(|boundary| identity.len() >= boundary.len()
                                || !boundary.starts_with(identity)),
                        "a {name} boundary extends one on-disk key's part"
                    );
                    shards_hit.insert(shard);
                }
                if matches!(cf, HistoryCf::AccountFlat | HistoryCf::StorageFlat) {
                    assert_eq!(shards_hit.len(), boundaries.len() + 1, "{name} spreads");
                } else {
                    assert!(shards_hit.len() > 1, "{name} spreads");
                }
            }
        }

        let boundaries =
            merge_shard_boundaries(BLOCK_REVERSE_INDEX, HistorySchema::V2, &[300, 100]);
        assert_eq!(
            boundaries,
            vec![100u64.to_be_bytes().to_vec(), 300u64.to_be_bytes().to_vec()]
        );
        for (block, shard) in [(0, 0), (99, 0), (100, 1), (299, 1), (300, 2), (u64::MAX, 2)] {
            for tag in [HEADER_TAG, CHANGES_TAG, FLAT_CHANGES_TAG] {
                assert_eq!(shard_of(&boundaries, &index_key(block, tag)), shard);
            }
        }
    }

    /// The column family `name` of `store`, every record in key order.
    fn raw_records(store: &RocksDbArchiveStore, name: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut options = ReadOptions::default();
        options.set_total_order_seek(true);
        let mut iterator = store
            .db
            .raw_iterator_cf_opt(store.cf(name).unwrap(), options);
        iterator.seek_to_first();
        let mut records = Vec::new();
        while let (Some(key), Some(value)) = (iterator.key(), iterator.value()) {
            records.push((key.to_vec(), value.to_vec()));
            iterator.next();
        }
        iterator.status().unwrap();
        records
    }

    /// Three eras merged SHALL hold, in every history column family and the block index,
    /// exactly the records an archive that ran every block holds, in either layout: keys of
    /// every shard, flat records the eras hold as they are, and each later era's first trie
    /// record of a path, which says the path held nothing, taking the node the newest earlier
    /// era's disk holding the path holds, from the era just before or one further back, or
    /// keeping nothing when no earlier era wrote the path.
    #[test]
    fn merged_eras_hold_the_records_of_one_timeline() {
        use ethrex_storage::api::StorageBackend;

        const ERA_ENDS: [BlockNumber; 3] = [3, 6, 9];
        let keys = merge_test_keys();
        // Key `index` is written by block `n`: most keys once in every era, some only in the
        // first and the last era, some only in the last.
        let writes = |index: usize, n: BlockNumber| {
            let n = n as usize;
            if index % 5 == 0 {
                n >= 7 && (index + n) % 2 == 0
            } else if index % 7 == 0 {
                n == 1 || n == 8
            } else {
                (index + n) % 3 == 0
            }
        };
        let is_trie = |cf: HistoryCf| matches!(cf, HistoryCf::AccountTrie | HistoryCf::StorageTrie);
        let empty_layer = |n: BlockNumber| ArchiveCommitLayer {
            block_number: n,
            block_hash: H256::from_low_u64_be(0x7000 + n),
            parent_state_root: H256::from_low_u64_be(0x8000 + n),
            account_flat_diff: Vec::new(),
            storage_flat_diff: Vec::new(),
            account_trie_diff: Vec::new(),
            storage_trie_diff: Vec::new(),
        };
        let push = |layer: &mut ArchiveCommitLayer, cf: HistoryCf, key: &[u8], previous| {
            let diff = match cf {
                HistoryCf::AccountFlat => &mut layer.account_flat_diff,
                HistoryCf::StorageFlat => &mut layer.storage_flat_diff,
                HistoryCf::AccountTrie => &mut layer.account_trie_diff,
                HistoryCf::StorageTrie => &mut layer.storage_trie_diff,
            };
            diff.push((key.to_vec(), previous));
        };

        for schema in [HistorySchema::V1, HistorySchema::V2] {
            let dirs = [(); 5].map(|()| tempfile::tempdir().expect("temp dir"));
            let timeline = open_in(&dirs[0], ArchiveMode::Full, schema);
            let eras = [1, 2, 3].map(|era| open_in(&dirs[era], ArchiveMode::Full, schema));
            let disks = [(); 2].map(|()| {
                ethrex_storage::backend::in_memory::InMemoryBackend::open()
                    .expect("in-memory backend")
            });
            // What every key holds, and what each era wrote of the trie paths.
            let mut current: std::collections::BTreeMap<usize, Vec<u8>> = Default::default();
            let mut written_in_era: [std::collections::BTreeMap<usize, Vec<u8>>; 3] =
                Default::default();
            let mut resolved_from_disks = 0usize;
            for n in 1..=ERA_ENDS[2] {
                let era = ERA_ENDS.iter().position(|end| n <= *end).unwrap();
                let mut timeline_layer = empty_layer(n);
                let mut era_layer = empty_layer(n);
                for (index, (cf, key)) in keys.iter().enumerate() {
                    if !writes(index, n) {
                        continue;
                    }
                    let previous = current.get(&index).cloned();
                    // An era from a checkpoint holds only the nodes its first state reaches:
                    // its first record of a trie path says the path held nothing.
                    let era_previous =
                        if is_trie(*cf) && era > 0 && !written_in_era[era].contains_key(&index) {
                            if previous.is_some() {
                                resolved_from_disks += 1;
                            }
                            None
                        } else {
                            previous.clone()
                        };
                    push(&mut timeline_layer, *cf, key.as_slice(), previous);
                    push(&mut era_layer, *cf, key.as_slice(), era_previous);
                    let value = vec![n as u8, index as u8, 0xee];
                    if is_trie(*cf) {
                        written_in_era[era].insert(index, value.clone());
                    }
                    current.insert(index, value);
                }
                timeline
                    .on_before_commit(None, &[timeline_layer], Some(n - 1), None)
                    .unwrap();
                eras[era]
                    .on_before_commit(None, &[era_layer], Some(n - 1), None)
                    .unwrap();
            }
            assert!(resolved_from_disks > 0);
            // Each era's disk as it ended: the nodes it wrote.
            let mut era_disks = Vec::new();
            for (era, disk) in disks.iter().enumerate() {
                let mut write = disk.begin_write().unwrap();
                for (index, value) in &written_in_era[era] {
                    let (cf, key) = &keys[*index];
                    write
                        .put(crate::lookup::live_table(*cf), key, value)
                        .unwrap();
                }
                write.commit().unwrap();
                era_disks.push(disk.begin_read().unwrap());
            }

            let merged = open_in(&dirs[4], ArchiveMode::Full, schema);
            let era_refs: Vec<&RocksDbArchiveStore> = eras.iter().collect();
            assert!(merged.merge_eras_from(&era_refs, &era_disks).unwrap() > 0);
            for name in HISTORY_COLUMN_FAMILIES
                .iter()
                .copied()
                .chain([BLOCK_REVERSE_INDEX])
            {
                assert_eq!(
                    raw_records(&merged, name),
                    raw_records(&timeline, name),
                    "{name} in layout {}",
                    schema.version()
                );
            }
            assert_eq!(
                (
                    merged.oldest_archived_block().unwrap(),
                    merged.highest_archived_block().unwrap()
                ),
                (Some(0), Some(ERA_ENDS[2]))
            );
        }
    }

    /// Accounts of several shapes, by index: externally owned, a contract with storage and
    /// code, one whose storage root is uncomputed, and one with code and no storage.
    fn account_of_shape(shape: usize, salt: u64) -> Vec<u8> {
        use ethrex_common::{U256, types::AccountState};
        let mut account = AccountState {
            nonce: salt,
            balance: U256::from(salt) << 70,
            ..AccountState::default()
        };
        match shape % 4 {
            0 => {}
            1 => {
                account.storage_root = H256::from_low_u64_be(0x5700 + salt);
                account.code_hash = H256::from_low_u64_be(0xc0de + salt);
            }
            2 => account.storage_root = ethrex_storage::UNCOMPUTED_STORAGE_ROOT,
            _ => account.code_hash = H256::from_low_u64_be(0xc0de + salt),
        }
        ethrex_rlp::encode::RLPEncode::encode_to_vec(&account)
    }

    /// Rewrites the account flat history entry of `on_disk_key` at block `n` in `store` as
    /// `0x01 || previous`, the layout archives used before accounts were kept compact, and
    /// returns the value it replaced.
    fn rewrite_as_verbatim(
        store: &RocksDbArchiveStore,
        on_disk_key: &[u8],
        n: BlockNumber,
    ) -> Vec<u8> {
        let cf = HistoryCf::AccountFlat;
        let handle = store.cf(history_cf_name(cf)).expect("history");
        let key = store.schema().encode_key(cf, on_disk_key, n).expect("key");
        let stored = store
            .db
            .get_cf(handle, &key)
            .expect("read history")
            .expect("an entry");
        let previous = crate::keys::decode_history_value_for(cf, &stored)
            .expect("a history value")
            .expect("a previous value");
        store
            .db
            .put_cf(handle, &key, encode_history_value(Some(&previous)))
            .expect("rewrite history");
        stored
    }

    /// An archive whose account history holds some accounts compact and some verbatim, as one
    /// written partly before accounts were kept compact does, SHALL read every account as of
    /// every block exactly as one holding either layout alone, key by key and batched, in
    /// both key layouts, before and after compaction.
    #[test]
    fn compact_and_verbatim_accounts_read_alike() {
        use crate::lookup::{HistoryReader, tests::archive_reader};
        use crate::view::account_leaf_key;

        let cf = HistoryCf::AccountFlat;
        // Per account: the blocks that changed it and what it held before each.
        let ids: Vec<H256> = (1..=4).map(H256::from_low_u64_be).collect();
        let changes_by_key: Vec<(Vec<u8>, crate::lookup::tests::KeyHistory)> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                let changes = (1..=8u64)
                    .filter(|n| (n + index as u64).is_multiple_of(2))
                    .map(|n| {
                        // The first account is created by its first change.
                        let previous =
                            (index != 0 || n != 2).then(|| account_of_shape(index + n as usize, n));
                        (n, previous)
                    })
                    .collect();
                (account_leaf_key(*id), changes)
            })
            .collect();
        let live: Vec<(Vec<u8>, Vec<u8>)> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (account_leaf_key(*id), account_of_shape(index, 99)))
            .collect();
        // What each account held as of `target`, with the disk edge at block 8.
        let expected = |target: BlockNumber| -> Vec<Option<Vec<u8>>> {
            changes_by_key
                .iter()
                .zip(&live)
                .map(|((_, changes), (_, live))| {
                    changes
                        .iter()
                        .find(|(n, _)| *n > target)
                        .map_or(Some(live.clone()), |(_, previous)| previous.clone())
                })
                .collect()
        };
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            let dir = tempfile::tempdir().expect("temp dir");
            let (store, mut reader) = archive_reader(&dir, schema, cf, 8, &changes_by_key, &live);
            // Every other change rewritten verbatim; the ones written compact were.
            let mut rewritten = 0;
            for (key, changes) in &changes_by_key {
                for (position, (n, previous)) in changes.iter().enumerate() {
                    let Some(_) = previous else { continue };
                    if position % 2 == 0 {
                        let stored = rewrite_as_verbatim(&store, key, *n);
                        assert_eq!(stored.first(), Some(&0x02));
                        rewritten += 1;
                    } else {
                        let stored = history(&store, cf, key, *n).expect("an entry");
                        assert_eq!(stored.first(), Some(&0x02));
                    }
                }
            }
            assert!(rewritten >= 4);
            for compacted in [false, true] {
                if compacted {
                    store.flush_and_compact().expect("flush and compact");
                }
                reader = store
                    .open_reader(
                        8,
                        ethrex_trie::EMPTY_TRIE_HASH,
                        8,
                        None,
                        reader.live_snapshot.clone(),
                    )
                    .expect("open a reader")
                    .expect("the archive serves its highest block");
                for target in 0..=8 {
                    let at = HistoryReader {
                        target_block: target,
                        ..reader.clone()
                    };
                    let context = format!("{schema:?} block {target} compacted {compacted}");
                    let each: Vec<Option<Vec<u8>>> = ids
                        .iter()
                        .map(|id| at.lookup(cf, &account_leaf_key(*id)).expect("read"))
                        .collect();
                    assert_eq!(each, expected(target), "{context}");
                    let batched = at
                        .lookup_many(cf, &ids, |id| account_leaf_key(*id))
                        .expect("batched read");
                    assert_eq!(batched, expected(target), "{context}");
                }
            }
        }
    }

    /// Two eras holding one account history entry in different layouts, compact in one and
    /// verbatim in the other, SHALL merge, keeping the first era's copy, which reads as the
    /// same account; copies that decode to different accounts SHALL still be refused.
    #[test]
    fn eras_holding_one_account_in_both_layouts_merge() {
        use ethrex_storage::api::StorageBackend;

        let key = leaf_flat_key([0x0a, 0x0c, 0x0c, 0x01]);
        let layer = |n: BlockNumber| ArchiveCommitLayer {
            block_number: n,
            block_hash: H256::from_low_u64_be(0x7000 + n),
            parent_state_root: H256::from_low_u64_be(0x8000 + n),
            account_flat_diff: vec![(key.clone(), Some(account_of_shape(n as usize, n)))],
            storage_flat_diff: Vec::new(),
            account_trie_diff: Vec::new(),
            storage_trie_diff: Vec::new(),
        };
        let cf = HistoryCf::AccountFlat;
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            for conflicting in [false, true] {
                let dirs = [(); 3].map(|()| tempfile::tempdir().expect("temp dir"));
                let eras = [0, 1].map(|era| open_in(&dirs[era], ArchiveMode::Full, schema));
                for n in 1..=6 {
                    eras[usize::from(n > 3)]
                        .on_before_commit(None, &[layer(n)], Some(n - 1), None)
                        .expect("archive");
                }
                // Each era also holds a copy of an entry of the other's, verbatim: the later
                // era a copy of block 2's, the earlier one a copy of block 5's.
                for (from, to, n) in [(0, 1, 2), (1, 0, 5)] {
                    let history_key = schema.encode_key(cf, &key, n).expect("key");
                    let stored = eras[from]
                        .db
                        .get_cf(
                            eras[from].cf(ACCOUNT_FLAT_HISTORY).expect("history"),
                            &history_key,
                        )
                        .expect("read")
                        .expect("an entry");
                    assert_eq!(stored.first(), Some(&0x02));
                    let mut previous = crate::keys::decode_history_value_for(cf, &stored)
                        .expect("decode")
                        .expect("a previous value");
                    if conflicting && n == 5 {
                        previous = account_of_shape(0, 1000);
                    }
                    eras[to]
                        .db
                        .put_cf(
                            eras[to].cf(ACCOUNT_FLAT_HISTORY).expect("history"),
                            &history_key,
                            encode_history_value(Some(&previous)),
                        )
                        .expect("copy the entry");
                }
                let disk = ethrex_storage::backend::in_memory::InMemoryBackend::open()
                    .expect("in-memory backend");
                let era_disks = vec![disk.begin_read().expect("read")];
                let merged = open_in(&dirs[2], ArchiveMode::Full, schema);
                let result = merged.merge_eras_from(&[&eras[0], &eras[1]], &era_disks);
                if conflicting {
                    assert!(result.is_err(), "{schema:?}");
                    assert!(!merged.db.path().join(MERGE_DIR).exists(), "{schema:?}");
                    continue;
                }
                assert!(result.expect("merge") > 0);
                let records = raw_records(&merged, ACCOUNT_FLAT_HISTORY);
                assert_eq!(records.len(), 6, "{schema:?}");
                for (n, tag) in [
                    (1, 0x02),
                    (2, 0x02),
                    (3, 0x02),
                    (4, 0x02),
                    (5, 0x01),
                    (6, 0x02),
                ] {
                    let history_key = schema.encode_key(cf, &key, n).expect("key");
                    let (_, value) = records
                        .iter()
                        .find(|(stored, _)| *stored == history_key)
                        .expect("a merged entry");
                    assert_eq!(value.first(), Some(&tag), "{schema:?} block {n}");
                    assert_eq!(
                        crate::keys::decode_history_value_for(cf, value).ok(),
                        Some(Some(account_of_shape(n as usize, n))),
                        "{schema:?} block {n}"
                    );
                }
            }
        }
    }

    /// Two eras in history key layout `schema`, opened in `dirs`, meeting at block 3: the
    /// first archived blocks 1 to 3, the second 4 to 6, each block rewriting one account.
    fn eras_meeting_at_block_3(
        dirs: &[tempfile::TempDir; 2],
        schema: HistorySchema,
    ) -> [RocksDbArchiveStore; 2] {
        let key = leaf_flat_key([0x0a, 0x0c, 0x0c, 0x02]);
        let eras = [0, 1].map(|era| open_in(&dirs[era], ArchiveMode::Full, schema));
        for n in 1..=6 {
            let layer = ArchiveCommitLayer {
                block_number: n,
                block_hash: H256::from_low_u64_be(0x7100 + n),
                parent_state_root: H256::from_low_u64_be(0x8100 + n),
                account_flat_diff: vec![(key.clone(), Some(account_of_shape(n as usize, n)))],
                storage_flat_diff: Vec::new(),
                account_trie_diff: Vec::new(),
                storage_trie_diff: Vec::new(),
            };
            eras[usize::from(n > 3)]
                .on_before_commit(None, &[layer], Some(n - 1), None)
                .expect("archive");
        }
        eras
    }

    /// Merges `eras` into a new archive in `dir`, with an empty disk for the first era.
    fn merge_two_eras(
        dir: &tempfile::TempDir,
        schema: HistorySchema,
        eras: &[RocksDbArchiveStore; 2],
    ) -> (RocksDbArchiveStore, Result<u64, StoreError>) {
        use ethrex_storage::api::StorageBackend;

        let disk =
            ethrex_storage::backend::in_memory::InMemoryBackend::open().expect("in-memory backend");
        let era_disks = vec![disk.begin_read().expect("read")];
        let merged = open_in(dir, ArchiveMode::Full, schema);
        let result = merged.merge_eras_from(&[&eras[0], &eras[1]], &era_disks);
        (merged, result)
    }

    /// Mounts `source` under `target` as blocks `start..=end`.
    fn mount_segment(
        target: &mut RocksDbArchiveStore,
        source: &RocksDbArchiveStore,
        start: u64,
        end: u64,
    ) {
        target.segments.push(crate::segments::MountedSegment {
            id: format!("seg-{start:08}-{end:08}"),
            path: source.db.path().to_path_buf(),
            start_block: start,
            end_block: end,
            start_hash: None,
            start_state_root: None,
            end_hash: H256::zero(),
            end_state_root: H256::zero(),
            db: source.db.clone(),
        });
    }

    /// Neither joining nor merging archives SHALL touch one with mounted segments, or take one as
    /// a source, whose segments it would leave out. Without them the merge SHALL go ahead.
    #[test]
    fn archives_with_segments_are_neither_joined_nor_merged() {
        let schema = HistorySchema::CURRENT;
        for segmented in ["target", "source", "none"] {
            let dirs = [0; 2].map(|_| tempfile::tempdir().expect("tempdir"));
            let [older, mut newer] = eras_meeting_at_block_3(&dirs, schema);
            let (other_dir, out_dir) = (
                tempfile::tempdir().expect("tempdir"),
                tempfile::tempdir().expect("tempdir"),
            );
            let other = open_in(&other_dir, ArchiveMode::Full, schema);
            let mut merged = open_in(&out_dir, ArchiveMode::Full, schema);
            match segmented {
                "target" => mount_segment(&mut merged, &other, 0, 1),
                "source" => mount_segment(&mut newer, &other, 0, 1),
                _ => {}
            }
            let zero = H256::zero();
            let joined = if segmented == "target" {
                merged.prepend_verified_era(&older, zero, zero, zero, None)
            } else {
                older.prepend_verified_era(&newer, zero, zero, zero, None)
            };
            use ethrex_storage::api::StorageBackend;
            let disk = ethrex_storage::backend::in_memory::InMemoryBackend::open().expect("disk");
            let result = merged.merge_eras_from(&[&older, &newer], &[disk.begin_read().unwrap()]);
            let refused = |result: Result<u64, StoreError>| {
                result.is_err_and(|error| error.to_string().contains("mounted read-only segments"))
            };
            if segmented == "none" {
                assert!(result.expect("merge") > 0);
                assert!(!refused(joined), "refused for another reason");
            } else {
                assert!(refused(result), "{segmented}");
                assert!(refused(joined), "{segmented}");
                assert_eq!(merged.bounds().expect("bounds").lowest, None);
            }
        }
    }

    /// The change records of a rebuild are read from the writable database alone, so a rebuild
    /// SHALL be refused over mounted segments, whose changes it would miss.
    #[test]
    fn change_sets_are_not_read_over_segments() {
        let schema = HistorySchema::CURRENT;
        let dirs = [0; 2].map(|_| tempfile::tempdir().expect("tempdir"));
        let other = open_in(&dirs[0], ArchiveMode::Full, schema);
        let mut store = open_in(&dirs[1], ArchiveMode::Full, schema);
        let read = |snapshot: &ArchiveSnapshot| crate::sparse::read_change_set(snapshot, 0, 5, 64);
        assert!(read(&store.pinned_snapshot()).is_ok());
        mount_segment(&mut store, &other, 0, 5);
        let error = match read(&store.pinned_snapshot()) {
            Ok(_) => panic!("read the changes of the tip alone"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("mounted segments"), "{error}");
    }

    /// An era holding a history value that does not read SHALL make the merge fail, before the
    /// value reaches the merged archive, whether the merge holds one copy of it or two in the
    /// same bytes: a compact account in the storage flat history, and a malformed compact
    /// account in the account flat history. The refused merge SHALL leave no staged file
    /// behind. Without one, the eras SHALL merge.
    #[test]
    fn eras_holding_history_values_that_do_not_read_are_refused() {
        let mut compact_account = Vec::new();
        write_history_value_for(
            HistoryCf::AccountFlat,
            &mut compact_account,
            Some(&account_of_shape(1, 9)),
        );
        assert_eq!(compact_account.first(), Some(&0x02));
        // Storage root bits 0b11.
        let malformed_account = vec![0x02, 0b011, 0x80, 0x80];
        let slot_key = storage_key([0x0b, 0, 0, 1], &leaf_flat_key([0x0b, 0, 0, 2]));
        let account_key = leaf_flat_key([0x0b, 0, 0, 3]);
        // A value put into an era's history: the era, the column family, the on-disk key, the
        // block and the value.
        type Injected<'a> = (usize, HistoryCf, &'a [u8], BlockNumber, &'a [u8]);
        let cases: [(&str, Vec<Injected>); 4] = [
            ("no corrupt value", Vec::new()),
            (
                "a compact account in the storage flat history",
                vec![(
                    1,
                    HistoryCf::StorageFlat,
                    slot_key.as_slice(),
                    5,
                    compact_account.as_slice(),
                )],
            ),
            (
                "a malformed compact account",
                vec![(
                    0,
                    HistoryCf::AccountFlat,
                    account_key.as_slice(),
                    2,
                    malformed_account.as_slice(),
                )],
            ),
            (
                "a malformed compact account in both eras, in the same bytes",
                vec![
                    (
                        0,
                        HistoryCf::AccountFlat,
                        account_key.as_slice(),
                        2,
                        malformed_account.as_slice(),
                    ),
                    (
                        1,
                        HistoryCf::AccountFlat,
                        account_key.as_slice(),
                        2,
                        malformed_account.as_slice(),
                    ),
                ],
            ),
        ];
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            for (case, injected) in &cases {
                let dirs = [(); 2].map(|()| tempfile::tempdir().expect("temp dir"));
                let eras = eras_meeting_at_block_3(&dirs, schema);
                for (era, cf, on_disk_key, n, value) in injected {
                    let history_key = schema.encode_key(*cf, on_disk_key, *n).expect("key");
                    let store = &eras[*era];
                    store
                        .db
                        .put_cf(
                            store.cf(history_cf_name(*cf)).expect("history"),
                            &history_key,
                            value,
                        )
                        .expect("inject the value");
                }
                let merged_dir = tempfile::tempdir().expect("temp dir");
                let (merged, result) = merge_two_eras(&merged_dir, schema, &eras);
                if injected.is_empty() {
                    assert!(result.expect("merge") > 0, "{schema:?} {case}");
                    continue;
                }
                match result {
                    Err(StoreError::Custom(message)) => {
                        assert!(
                            message.contains("compact account"),
                            "{schema:?} {case}: {message}"
                        )
                    }
                    other => panic!("{schema:?} {case}: {other:?}"),
                }
                for name in HISTORY_COLUMN_FAMILIES {
                    assert!(
                        raw_records(&merged, name).is_empty(),
                        "{schema:?} {case} {name}"
                    );
                }
                assert!(
                    !merged.db.path().join(MERGE_DIR).exists(),
                    "{schema:?} {case}"
                );
            }
        }
    }

    /// An era holding a compact [`FLAT_CHANGES_TAG`] record that does not read, of an unknown
    /// version or cut short, SHALL make the merge fail, whether one era holds it or both do in
    /// the same bytes, with no record in the merged archive and no staged file left behind.
    #[test]
    fn eras_holding_flat_changes_records_that_do_not_read_are_refused() {
        let mut unknown_version = VERSIONED_FLAT_CHANGES_ESCAPE.to_vec();
        // Version 2, then no account and no storage account.
        unknown_version.extend_from_slice(&[0x02, 0x00, 0x00]);
        let mut cut_short = VERSIONED_FLAT_CHANGES_ESCAPE.to_vec();
        // Version 1, then one account in a list of prefix width 0, its hash missing.
        cut_short.extend_from_slice(&[0x01, 0x01, 0x00]);
        let schema = HistorySchema::V2;
        for (malformed, record) in [
            ("unknown version", &unknown_version),
            ("cut short", &cut_short),
        ] {
            for holders in [&[0usize][..], &[0, 1]] {
                let case = format!("{malformed}, in eras {holders:?}");
                let dirs = [(); 2].map(|()| tempfile::tempdir().expect("temp dir"));
                let eras = eras_meeting_at_block_3(&dirs, schema);
                for era in holders {
                    let store = &eras[*era];
                    store
                        .db
                        .put_cf(
                            store.cf(BLOCK_REVERSE_INDEX).expect("index"),
                            index_key(2, FLAT_CHANGES_TAG),
                            record,
                        )
                        .expect("inject the record");
                }
                let merged_dir = tempfile::tempdir().expect("temp dir");
                let (merged, result) = merge_two_eras(&merged_dir, schema, &eras);
                match result {
                    Err(StoreError::Custom(message)) => assert!(
                        message.contains("archive flat changes record"),
                        "{case}: {message}"
                    ),
                    other => panic!("{case}: {other:?}"),
                }
                for name in HISTORY_COLUMN_FAMILIES
                    .into_iter()
                    .chain([BLOCK_REVERSE_INDEX])
                {
                    assert!(raw_records(&merged, name).is_empty(), "{case} {name}");
                }
                assert!(!merged.db.path().join(MERGE_DIR).exists(), "{case}");
            }
        }
    }

    /// Two eras holding one [`FLAT_CHANGES_TAG`] record in different bytes SHALL merge when
    /// both name the same accounts and slots, compact in one and legacy in the other, or naming
    /// an account's slots in two entries, keeping the first era's copy; copies naming other
    /// accounts, or other slots of the same accounts, SHALL be refused.
    #[test]
    fn eras_holding_one_flat_changes_record_in_both_layouts_merge() {
        use crate::index::encode_legacy_flat_changes;

        let hash = |byte: u8| H256::repeat_byte(byte);
        let set = FlatChanges {
            accounts: vec![hash(0x11), hash(0x22), hash(0x33)],
            storage: vec![
                (hash(0x11), vec![hash(0x01), hash(0x02)]),
                (hash(0x33), vec![hash(0x03)]),
            ],
        };
        let compact = encode_flat_changes(&set);
        let legacy = encode_legacy_flat_changes(&set);
        assert!(compact.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE));
        assert!(!legacy.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE));
        assert_ne!(compact, legacy);
        // The same set, its accounts out of order and repeated, an account's slots in two
        // entries.
        let split_owner = encode_legacy_flat_changes(&FlatChanges {
            accounts: vec![hash(0x33), hash(0x11), hash(0x22), hash(0x11)],
            storage: vec![
                (hash(0x33), vec![hash(0x03)]),
                (hash(0x11), vec![hash(0x02)]),
                (hash(0x11), vec![hash(0x01), hash(0x02)]),
            ],
        });
        let other_accounts = encode_flat_changes(&FlatChanges {
            accounts: vec![hash(0x11), hash(0x22), hash(0x44)],
            ..set.clone()
        });
        let other_slots = encode_legacy_flat_changes(&FlatChanges {
            storage: vec![
                (hash(0x11), vec![hash(0x01), hash(0x04)]),
                (hash(0x33), vec![hash(0x03)]),
            ],
            ..set
        });
        let schema = HistorySchema::V2;
        let record_key = index_key(2, FLAT_CHANGES_TAG);
        for (first, second, merges) in [
            (&compact, &legacy, true),
            (&legacy, &compact, true),
            (&compact, &split_owner, true),
            (&legacy, &other_accounts, false),
            (&compact, &other_slots, false),
        ] {
            assert_ne!(first, second);
            let dirs = [(); 2].map(|()| tempfile::tempdir().expect("temp dir"));
            let eras = eras_meeting_at_block_3(&dirs, schema);
            for (era, record) in [(0, first), (1, second)] {
                let store = &eras[era];
                store
                    .db
                    .put_cf(
                        store.cf(BLOCK_REVERSE_INDEX).expect("index"),
                        record_key,
                        record,
                    )
                    .expect("inject the record");
            }
            let merged_dir = tempfile::tempdir().expect("temp dir");
            let (merged, result) = merge_two_eras(&merged_dir, schema, &eras);
            let case = format!("{first:?} then {second:?}");
            if !merges {
                assert!(result.is_err(), "{case}");
                assert!(!merged.db.path().join(MERGE_DIR).exists(), "{case}");
                continue;
            }
            assert!(result.expect("merge") > 0, "{case}");
            let records = raw_records(&merged, BLOCK_REVERSE_INDEX);
            let kept: Vec<&Vec<u8>> = records
                .iter()
                .filter(|(key, _)| key.as_slice() == record_key)
                .map(|(_, value)| value)
                .collect();
            assert_eq!(kept, vec![first], "{case}");
        }
    }

    /// The archive's block cache SHALL be 1 GiB from 40 GiB of memory on, 512 MiB from
    /// 24 GiB, and the default below that or when the memory is unknown.
    #[test]
    fn archive_block_cache_follows_the_memory_this_process_may_use() {
        for (memory, cache) in [
            (None, DEFAULT_ARCHIVE_BLOCK_CACHE_SIZE),
            (Some(24 * GIB - 1), DEFAULT_ARCHIVE_BLOCK_CACHE_SIZE),
            (Some(24 * GIB), GIB / 2),
            (Some(40 * GIB - 1), GIB / 2),
            (Some(40 * GIB), GIB),
            (Some(47 * GIB), GIB),
        ] {
            assert_eq!(archive_block_cache_size_for(memory), cache, "{memory:?}");
        }
    }

    /// By default, everything an archive node on EthrexDB holds in memory SHALL fit in 24 GiB on
    /// a 64 GiB host, which reports about 62 GiB, and in 28 GiB while it ingests in bulk; and a
    /// host with up to 48 GiB SHALL not hold more for having an archive than without.
    #[test]
    fn an_archive_node_leaves_room_for_its_host_by_default() {
        use ethrex_storage::EthrexDbMemoryBudget;

        let total = |memory: usize, bulk_ingest: bool| {
            let node = EthrexDbMemoryBudget::for_host(Some(memory), true, bulk_ingest);
            assert!(node.archive_buffer_bytes > 0);
            node.total_bytes()
                + archive_block_cache_size_for(Some(memory)) as u64
                + DB_WRITE_BUFFER_SIZE as u64
        };
        for memory in [48 * GIB, 62 * GIB, 64 * GIB, 112 * GIB - 1] {
            let (live, bulk) = (total(memory, false), total(memory, true));
            assert!(live <= 24 * GIB as u64, "{memory}: {live}");
            assert!(bulk <= 28 * GIB as u64, "{memory}: {bulk}");
        }
        for memory in [16 * GIB, 24 * GIB, 32 * GIB, 40 * GIB, 48 * GIB - 1] {
            let without = EthrexDbMemoryBudget::for_host(Some(memory), false, false).total_bytes();
            let with = total(memory, false);
            assert!(with <= without, "{memory}: {with} > {without}");
            assert!(with <= memory as u64 / 2, "{memory}: {with}");
        }
    }

    /// The files of every history column family SHALL hold partitioned indexes (which
    /// partitioned filters require), whether a bulk write ingested them or a compaction wrote
    /// them, and the block index's files whole ones; what was written SHALL read back from
    /// either.
    #[test]
    fn history_files_partition_their_index_and_filters() {
        let partitioned = |store: &RocksDbArchiveStore, name: &str| {
            store
                .db
                .property_value_cf(
                    store.cf(name).expect("column family"),
                    "rocksdb.aggregated-table-properties",
                )
                .expect("read table properties")
                .is_some_and(|properties| properties.contains("# index partitions="))
        };
        let layers: Vec<ArchiveCommitLayer> = (1..=16).map(bulk_layer).collect();
        let dir = tempfile::tempdir().expect("temp dir");
        let store = open(&dir, ArchiveMode::Full);
        store.set_bulk_ingest(true);
        store
            .on_before_commit(None, &layers, Some(0), None)
            .expect("archive blocks 1..=16 in bulk");
        for compacted in [false, true] {
            if compacted {
                store.flush_and_compact().expect("flush and compact");
            }
            for name in HISTORY_COLUMN_FAMILIES {
                assert!(partitioned(&store, name), "{name} compacted {compacted}");
            }
            assert!(
                !partitioned(&store, BLOCK_REVERSE_INDEX),
                "compacted {compacted}"
            );
            for layer in layers.iter().step_by(5) {
                assert!(
                    stored_entries(&store, layer).iter().all(Option::is_some),
                    "block {} compacted {compacted}",
                    layer.block_number
                );
            }
        }
    }

    /// `ETHREX_ARCHIVE_ZSTD_DICT_KB` SHALL default to no dictionary and take an integer from 0
    /// to 64, surrounding blanks aside; anything else SHALL be refused with the value, never
    /// clamped.
    #[test]
    fn zstd_dictionary_size_takes_kib_from_0_to_64() {
        assert_eq!(parse_archive_zstd_dict_kb(None), Ok(0));
        for (raw, kb) in [("0", 0), ("1", 1), ("16", 16), (" 64 ", 64), ("\t8\n", 8)] {
            assert_eq!(parse_archive_zstd_dict_kb(Some(raw)), Ok(kb), "{raw:?}");
        }
        for raw in ["65", "-1", "", "  ", "16k", "1.5", "4294967296", "0x10"] {
            assert_eq!(
                parse_archive_zstd_dict_kb(Some(raw)),
                Err(raw.trim()),
                "{raw:?}"
            );
        }
    }

    /// Only the account flat history and the two trie histories SHALL train a dictionary, of
    /// the size asked for from sixteen times as many samples, and none SHALL with none asked.
    #[test]
    fn only_the_account_and_trie_histories_train_zstd_dictionaries() {
        for name in [
            ACCOUNT_FLAT_HISTORY,
            STORAGE_FLAT_HISTORY,
            ACCOUNT_TRIE_HISTORY,
            STORAGE_TRIE_HISTORY,
            BLOCK_REVERSE_INDEX,
            ARCHIVE_META,
        ] {
            let trains = matches!(
                name,
                ACCOUNT_FLAT_HISTORY | ACCOUNT_TRIE_HISTORY | STORAGE_TRIE_HISTORY
            );
            assert_eq!(bottommost_zstd_dictionary(name, 0), ZstdDictionary::NONE);
            for (kb, dict, train) in [
                (1, 1024, 16 * 1024),
                (16, 16_384, 262_144),
                (64, 65_536, 1 << 20),
                (65, 65_536, 1 << 20),
            ] {
                let expected = if trains {
                    ZstdDictionary {
                        max_dict_bytes: dict,
                        max_train_bytes: train,
                    }
                } else {
                    ZstdDictionary::NONE
                };
                assert_eq!(
                    bottommost_zstd_dictionary(name, kb),
                    expected,
                    "{name} {kb}"
                );
            }
        }
    }

    /// The bottommost compression options a database opened with `options` records in its
    /// options file, by name: what RocksDB itself took from them.
    fn recorded_bottommost_options(
        options: &Options,
    ) -> std::collections::BTreeMap<String, String> {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut options = options.clone();
        options.create_if_missing(true);
        drop(DB::open(&options, dir.path()).expect("open a database"));
        let file = std::fs::read_dir(dir.path())
            .expect("list the database")
            .map(|entry| entry.expect("a directory entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("OPTIONS-") && !name.ends_with(".dbtmp"))
            })
            .max()
            .expect("an options file");
        let text = std::fs::read_to_string(file).expect("read the options file");
        let recorded = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("bottommost_compression_opts="))
            .expect("bottommost compression options");
        recorded
            .trim_start_matches('{')
            .trim_end_matches('}')
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    /// With a dictionary asked for, RocksDB SHALL take one for the bottommost level of the
    /// account flat history and the two trie histories only, and none for any SST file a bulk
    /// write or an era merge writes, every column family's, those options still enabled at
    /// the level each writer compresses at (LZ4 at acceleration 4 for bulk history files, the
    /// bottommost Zstd level otherwise).
    #[test]
    fn external_sst_writers_never_train_zstd_dictionaries() {
        let cache = Cache::new_lru_cache(8 * 1024 * 1024);
        let zstd_level = ethrex_storage::rocksdb_bottommost_zstd_level().to_string();
        let option = |recorded: &std::collections::BTreeMap<String, String>, name: &str| {
            recorded
                .get(name)
                .cloned()
                .unwrap_or_else(|| panic!("{name} in {recorded:?}"))
        };
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            for name in HISTORY_COLUMN_FAMILIES
                .iter()
                .copied()
                .chain([BLOCK_REVERSE_INDEX, ARCHIVE_META])
            {
                let trains = matches!(
                    name,
                    ACCOUNT_FLAT_HISTORY | ACCOUNT_TRIE_HISTORY | STORAGE_TRIE_HISTORY
                );
                let history = HISTORY_COLUMN_FAMILIES.contains(&name);
                let bulk_level = if history {
                    "-4".to_string()
                } else {
                    zstd_level.clone()
                };
                for (what, options, dict, train, level) in [
                    (
                        "column family",
                        column_family_options_with(&cache, name, schema, 16),
                        if trains { "16384" } else { "0" },
                        if trains { "262144" } else { "0" },
                        zstd_level.clone(),
                    ),
                    (
                        "column family without a dictionary",
                        column_family_options_with(&cache, name, schema, 0),
                        "0",
                        "0",
                        zstd_level.clone(),
                    ),
                    (
                        "bulk write",
                        bulk_file_options(&cache, name, schema, 16),
                        "0",
                        "0",
                        bulk_level,
                    ),
                    (
                        "era merge",
                        external_file_options(&cache, name, schema, 16),
                        "0",
                        "0",
                        zstd_level.clone(),
                    ),
                ] {
                    let recorded = recorded_bottommost_options(&options);
                    let context = format!("{what} {name} {schema:?}");
                    assert_eq!(option(&recorded, "max_dict_bytes"), dict, "{context}");
                    assert_eq!(
                        option(&recorded, "zstd_max_train_bytes"),
                        train,
                        "{context}"
                    );
                    assert_eq!(option(&recorded, "enabled"), "true", "{context}");
                    assert_eq!(option(&recorded, "level"), level, "{context}");
                }
            }
        }
    }

    /// With a dictionary asked for, a bottommost compaction of the account trie history SHALL
    /// write files holding a trained dictionary that every entry reads back from, and the
    /// database opened again without one SHALL read them alike.
    #[test]
    fn history_compacted_with_a_zstd_dictionary_reads_back_with_and_without_one() {
        let cache = Cache::new_lru_cache(8 * 1024 * 1024);
        let dir = tempfile::tempdir().expect("temp dir");
        // Entries shaped like the account trie history's: a path's key, and a branch node's
        // RLP behind the verbatim tag, its child hashes pseudo-random.
        let entries: Vec<(Vec<u8>, Vec<u8>)> = (0..20_000u32)
            .map(|i| {
                let key = HistorySchema::V2
                    .encode_key(
                        HistoryCf::AccountTrie,
                        &nibbles(&i.to_be_bytes()),
                        u64::from(i % 97) + 1,
                    )
                    .expect("a trie path");
                let mut value = vec![0x01, 0xf8, 0x91];
                let mut state = u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
                for child in 0..16u32 {
                    if (i >> (child % 8)) & 1 == 0 {
                        value.push(0x80);
                        continue;
                    }
                    value.push(0xa0);
                    for _ in 0..4 {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        value.extend_from_slice(&state.to_be_bytes());
                    }
                }
                value.push(0x80);
                (key, value)
            })
            .collect();
        let open = |dict_kb: u32| {
            let mut options = column_family_options_with(
                &cache,
                ACCOUNT_TRIE_HISTORY,
                HistorySchema::V2,
                dict_kb,
            );
            options.create_if_missing(true);
            DB::open(&options, dir.path()).expect("open a database")
        };
        let read_back = |db: &DB, what: &str| {
            for (key, value) in &entries {
                assert_eq!(
                    db.get(key).expect("read an entry").as_deref(),
                    Some(value.as_slice()),
                    "{what}"
                );
            }
        };
        {
            let db = open(16);
            for (key, value) in &entries {
                db.put(key, value).expect("write an entry");
            }
            db.flush().expect("flush");
            let mut compaction = rocksdb::CompactOptions::default();
            compaction.set_bottommost_level_compaction(rocksdb::BottommostLevelCompaction::Force);
            db.compact_range_opt(None::<&[u8]>, None::<&[u8]>, &compaction);
            read_back(&db, "with a dictionary");
        }
        // Every file the compaction wrote names its dictionary block in its meta index.
        let files: Vec<Vec<u8>> = std::fs::read_dir(dir.path())
            .expect("list the database")
            .map(|entry| entry.expect("a directory entry").path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "sst"))
            .map(|path| std::fs::read(path).expect("read a file"))
            .collect();
        assert!(!files.is_empty());
        for file in &files {
            assert!(
                file.windows(24)
                    .any(|window| window == b"rocksdb.compression_dict"),
                "a compacted file holds no dictionary"
            );
        }
        let db = open(0);
        read_back(&db, "without a dictionary");
    }

    #[test]
    fn rollback_file_missing_or_corrupt_fails_closed_on_reconcile() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = open(&dir, ArchiveMode::Full);
        // Disable sync_writes via public setter to prove rollback-file paths still commit durably.
        store.set_sync_writes(false);
        for n in 1..=3 {
            commit(&store, n, Some(3));
        }
        // Commit 4..=6 with irreversible_upto = Some(6) & disk_edge = Some(3) -> writes rollback file.
        let layers: Vec<_> = (4..=6).map(|n| layer(n, n)).collect();
        store
            .on_before_commit(None, &layers, Some(3), Some(6))
            .expect("commit with rollback file");
        let meta = store
            .read_rollback_meta()
            .expect("read meta")
            .expect("ROLLBACK_META_KEY must be committed atomically with bounds");
        let rb_path = rollback::path_for(store.db.path(), &meta);
        let saved = std::fs::read(&rb_path).expect("read versioned pending rollback file");

        // 1. Missing rollback file MUST fail closed on reconcile_to(3).
        std::fs::remove_file(&rb_path).expect("remove rollback file");
        assert!(
            store.reconcile_to(3, None).is_err(),
            "reconcile_to must fail closed when required pending rollback file is missing"
        );

        // 2. Single-bit flip in payload MUST fail closed on reconcile_to(3).
        let mut corrupt = saved.clone();
        corrupt[16] ^= 0x01;
        std::fs::write(&rb_path, &corrupt).expect("write corrupt rollback file");
        assert!(
            store.reconcile_to(3, None).is_err(),
            "reconcile_to must fail closed when pending rollback file digest mismatches"
        );

        // 3. Restoring intact rollback file succeeds cleanly and clears ROLLBACK_META_KEY!
        std::fs::write(&rb_path, &saved).expect("restore intact rollback file");
        store
            .reconcile_to(3, None)
            .expect("reconcile_to succeeds with intact rollback file");
        assert_eq!(store.bounds().expect("bounds").highest, Some(3));
        assert!(
            store.read_rollback_meta().expect("read meta").is_none(),
            "ROLLBACK_META_KEY must be cleared after rollback"
        );
    }

    #[test]
    fn rollback_file_uncommitted_successor_preserves_prior_file_on_sparse_reopen() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("archive_sparse_rb");
        let store = RocksDbArchiveStore::open(&path, ArchiveMode::Sparse).expect("open sparse");
        for n in 1..=3 {
            commit(&store, n, Some(3));
        }
        let layers_4_6: Vec<_> = (4..=6).map(|n| layer(n, n)).collect();
        store
            .on_before_commit(None, &layers_4_6, Some(3), Some(6))
            .expect("commit 4..=6 with rollback file");
        let meta_4_6 = store
            .read_rollback_meta()
            .expect("read meta")
            .expect("meta 4..=6");
        let path_4_6 = rollback::path_for(store.db.path(), &meta_4_6);
        assert!(path_4_6.exists());

        // Simulate a crash AFTER writing the next commit's rollback file (7..=9) BEFORE RocksDB
        // updates ROLLBACK_META_KEY: both versioned files coexist on disk while ARCHIVE_META still
        // commits 4..=6.
        let mut writer_7_9 = RollbackWriter::create(store.db.path()).expect("create writer 7..=9");
        writer_7_9.push(7, b"stub-7").expect("push 7");
        writer_7_9.push(9, b"stub-9").expect("push 9");
        let meta_7_9 = writer_7_9.finish().expect("finish 7..=9");
        let path_7_9 = rollback::path_for(store.db.path(), &meta_7_9);
        assert!(
            path_4_6.exists(),
            "prior committed rollback file must remain intact"
        );
        assert!(
            path_7_9.exists(),
            "uncommitted successor rollback file exists"
        );
        drop(store);

        // Reopen MUST prune the uncommitted 7..=9 file, preserve 4..=6, rebuild sparse first-touch
        // cleanly, and allow reconcile_to(3) using the intact 4..=6 rollback file!
        let reopened =
            RocksDbArchiveStore::open(&path, ArchiveMode::Sparse).expect("reopen sparse");
        assert!(
            path_4_6.exists(),
            "committed rollback file 4..=6 preserved on reopen"
        );
        assert!(
            !path_7_9.exists(),
            "uncommitted successor 7..=9 pruned on reopen"
        );
        reopened
            .on_before_commit(None, &[layer(7, 7)], Some(6), Some(7))
            .expect("sparse commit triggers rebuild_first_touch over intact 4..=6 rollback file");
        assert_eq!(reopened.bounds().expect("bounds").highest, Some(7));
    }
}
