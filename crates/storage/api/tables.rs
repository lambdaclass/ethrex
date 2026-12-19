//! Table names used by the storage engine.

/// Canonical block hashes column family: [`u8;_`] => [`Vec<u8>`]
/// - [`u8;_`] = `block_number.to_le_bytes()`
/// - [`Vec<u8>`] = `block_hash.encode_to_vec()`
pub const CANONICAL_BLOCK_HASHES: &str = "canonical_block_hashes";

/// Block numbers column family: [`Vec<u8>`] => [`u8;_`]
/// - [`Vec<u8>`] = `block_hash.encode_to_vec()`
/// - [`u8;_`] = `block_number.to_le_bytes()`
pub const BLOCK_NUMBERS: &str = "block_numbers";

/// Block headers column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = `block_hash.encode_to_vec()`
/// - [`Vec<u8>`] = `BlockHeaderRLP::from(block.header.clone()).bytes().clone()`
pub const HEADERS: &str = "headers";

/// Block bodies column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = `block_hash.encode_to_vec();`
/// - [`Vec<u8>`] = `BlockBodyRLP::from(block.body.clone()).bytes().clone()`
pub const BODIES: &str = "bodies";

/// Consecutive blocks one packed row ([`BODIES_V2`], [`RECEIPTS_V4`]) holds: a chunk is
/// blocks `index * PACKED_CHUNK_BLOCKS` to `index * PACKED_CHUNK_BLOCKS + count - 1`.
pub const PACKED_CHUNK_BLOCKS: u64 = 64;

/// Block bodies packed 64 blocks to a row: [`u8; 8`] => [`Vec<u8>`]
/// - [`u8; 8`] = `(block_number / 64).to_be_bytes()`, the chunk's index: the row holds the
///   bodies of blocks `index * 64` to `index * 64 + count - 1`
/// - [`Vec<u8>`] = `0x01 || count || entries || bodies`, where `0x01` is the layout's
///   version, `count` (`u16`, big-endian, 1 to 64) the blocks the row holds, `entries` one
///   `block_hash (32 bytes) || body_len (u32, big-endian)` per block in block order, and
///   `bodies` their bodies, encoded as in [`BODIES`], one after the other in the same order
///
/// Only full chunks of a run of blocks written together are packed (`count` is then 64);
/// every other body stays in [`BODIES`], where a reader looks for a body its chunk does not
/// hold under the block's hash. A row is only written where none is, so bodies reachable by
/// hash are never overwritten. Its blobs are compressed one row at a time, so what blocks
/// near each other share compresses across them.
pub const BODIES_V2: &str = "bodies_v2";

/// Account codes column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = `code_hash.as_bytes().to_vec()`
/// - [`Vec<u8>`] = `AccountCodeRLP::from(code).bytes().clone()`
pub const ACCOUNT_CODES: &str = "account_codes";

/// Account code metadata column family: [`Vec<u8>`] => [`u8; 8`]
/// - [`Vec<u8>`] = `code_hash.as_bytes().to_vec()`
/// - [`u8; 8`] = `code_length.to_be_bytes()`
pub const ACCOUNT_CODE_METADATA: &str = "account_code_metadata";

/// Receipts column family (legacy, pre-v2): [`Vec<u8>`] => [`Vec<u8>`]
/// Used only for migration reads (v1→v2). Not listed in `TABLES`, so
/// `drop_obsolete_cfs()` removes it right after migration completes
/// (same startup).
pub const RECEIPTS: &str = "receipts";

/// Receipts v2 column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - Key: `block_hash (32B) || index (8B big-endian u64)` — fixed-width raw key
///   enabling cursor-based prefix iteration by block hash.
/// - Value: `receipt.encode_storage()` (internal storage codec; NOT the
///   wire/consensus format — byte-identical to `encode_to_vec()` for
///   non-frame receipts, full-fidelity layout for frame receipts)
///
/// Blocks are no longer written here whole (see [`RECEIPTS_V3`]); it is read for the
/// blocks stored before, and holds the receipts added one at a time to a block without a
/// packed row.
pub const RECEIPTS_V2: &str = "receipts_v2";

/// Receipts v3 column family, one row per block with receipts: [`Vec<u8>`] => [`Vec<u8>`]
/// - Key: `block_hash.as_bytes()` (32 bytes)
/// - Value: `0x01 || count (4B big-endian u32) || (len (4B big-endian u32) || receipt)*`,
///   each receipt as `receipt.encode_storage()` (see [`RECEIPTS_V2`]), in index order (see
///   `encode_block_receipts`)
///
/// A block with no receipts has no row. Reads take a block's entry in a [`RECEIPTS_V4`] row
/// first, then its row here, and fall back to [`RECEIPTS_V2`] for a block stored before
/// this table.
pub const RECEIPTS_V3: &str = "receipts_v3";

/// Receipts packed 64 blocks to a row, laid out as [`BODIES_V2`] rows are: [`u8; 8`] =>
/// [`Vec<u8>`]
/// - [`u8; 8`] = `(block_number / 64).to_be_bytes()`, the chunk's index
/// - [`Vec<u8>`] = `0x01 || count || entries || payloads`, where `count` (`u16`, big-endian,
///   1 to 64) is the blocks the row holds, `entries` one `block_hash (32 bytes) ||
///   payload_len (u32, big-endian)` per block in block order, and each block's payload its
///   [`RECEIPTS_V3`] value, or nothing for a block with no receipts
///
/// Every block of a packed chunk has an entry, so an empty payload says the block has no
/// receipts: a reader that finds the block's entry looks no further. A block whose entry is
/// not here, under its hash at its height, is read from [`RECEIPTS_V3`] and then
/// [`RECEIPTS_V2`]. Changing a packed block's receipts first moves the row's receipts to
/// [`RECEIPTS_V3`] rows. A row is only written where none is.
pub const RECEIPTS_V4: &str = "receipts_v4";

/// Transaction locations column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - Key: `transaction_hash.as_bytes()` (32 bytes)
/// - Value: `0x01 || (block_number (4B BE) || index (2B BE))*`, or
///   `0x02 || (block_number (8B BE) || index (8B BE))*` for locations past those widths;
///   values written before these layouts are `Vec<(block_number, block_hash, index)>.encode_to_vec()`
///
/// The value is a list because, in the rare case of a reorg, the same
/// transaction may appear in multiple blocks. Readers must filter by the
/// canonical chain to pick the right `(block_number, block_hash, index)`; a
/// location without a block hash counts only where the canonical block at its
/// height holds the transaction at its index.
pub const TRANSACTION_LOCATIONS: &str = "transaction_locations";

/// Chain data column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = `chain_data_key(ChainDataIndex::ChainConfig)`
/// - [`Vec<u8>`] = `serde_json::to_string(chain_config)`
pub const CHAIN_DATA: &str = "chain_data";

/// Snap state column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = `snap_state_key(SnapStateIndex::HeaderDownloadCheckpoint)`
/// - [`Vec<u8>`] = `block_hash.encode_to_vec()`
pub const SNAP_STATE: &str = "snap_state";

/// Account State trie nodes column family: [`Nibbles`] => [`Vec<u8>`]
/// - [`Nibbles`] = `node_hash.as_ref()`
/// - [`Vec<u8>`] = `node_data`
pub const ACCOUNT_TRIE_NODES: &str = "account_trie_nodes";

/// Storage trie nodes column family: [`Nibbles`] => [`Vec<u8>`]
/// - [`Nibbles`] = `node_hash.as_ref()`
/// - [`Vec<u8>`] = `node_data`
pub const STORAGE_TRIE_NODES: &str = "storage_trie_nodes";

/// Pending blocks column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = `BlockHashRLP::from(block.hash()).bytes().clone()`
/// - [`Vec<u8>`] = `BlockRLP::from(block).bytes().clone()`
pub const PENDING_BLOCKS: &str = "pending_blocks";

/// Invalid ancestors column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = `BlockHashRLP::from(bad_block).bytes().clone()`
/// - [`Vec<u8>`] = `BlockHashRLP::from(latest_valid).bytes().clone()`
pub const INVALID_CHAINS: &str = "invalid_ancestors";

/// Block headers downloaded during fullsync column family: [`u8;_`] => [`Vec<u8>`]
/// - [`u8;_`] = `block_number.to_le_bytes()`
/// - [`Vec<u8>`] = `BlockHeaderRLP::from(block.header.clone()).bytes().clone()`
pub const FULLSYNC_HEADERS: &str = "fullsync_headers";

/// Bodies and receipts of blocks from before the first proof-of-stake block, kept only until
/// no recovery can execute them again, on a database that keeps the chain's payloads from
/// that block on (see `ChainHistoryRetention`): [`u8; 40`] => [`Vec<u8>`]
/// - [`u8; 40`] = `block_number.to_be_bytes() || block_hash`, so rows sort by height and two
///   blocks at one height never share a row
/// - [`Vec<u8>`] = `0x01 || body_len || body || receipts`, where `0x01` is the layout's
///   version, `body_len` (`u32`, big-endian) the length of `body`, the block's body encoded as
///   in [`BODIES`], and `receipts` the block's [`RECEIPTS_V3`] value, or nothing for a block
///   with no receipts
///
/// The table's rows are deleted by height ranges, so it keeps its values in the LSM rather
/// than in blob files: a range deletion reclaims them at compaction.
pub const FULLSYNC_REPLAY: &str = "fullsync_replay";

/// Account sate flat key-value store: [`Nibbles`] => [`Vec<u8>`]
/// - [`Nibbles`] = `node_hash.as_ref()`
/// - [`Vec<u8>`] = `node_data`
pub const ACCOUNT_FLATKEYVALUE: &str = "account_flatkeyvalue";

/// Storage slots key-value store: [`Nibbles`] => [`Vec<u8>`]
/// - [`Nibbles`] = `node_hash.as_ref()`
/// - [`Vec<u8>`] = `node_data`
pub const STORAGE_FLATKEYVALUE: &str = "storage_flatkeyvalue";

pub const MISC_VALUES: &str = "misc_values";

/// State-history journal column family: [`u8; 8`] => [`Vec<u8>`]
/// - [`u8; 8`] = `block_number.to_be_bytes()` (big-endian so lex order == numeric order)
/// - [`Vec<u8>`] = `JournalEntry::encode()`
///
/// Stores one reverse-diff entry per committed block that is not yet final, enabling
/// reorgs deeper than the in-memory `TrieLayerCache`. Pruned at finality.
pub const STATE_HISTORY: &str = "state_history";

/// Execution witnesses column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = Composite key
///    ```rust,no_run
///     // let mut composite_key = Vec::with_capacity(8 + 32);
///     // composite_key.extend_from_slice(&block_number.to_be_bytes());
///     // composite_key.extend_from_slice(block_hash.as_bytes());
///    ```
/// - [`Vec<u8>`] = `serde_json::to_vec(&witness)`
pub const EXECUTION_WITNESSES: &str = "execution_witnesses";

/// Block access lists column family: [`Vec<u8>`] => [`Vec<u8>`]
/// - [`Vec<u8>`] = `block_hash.as_bytes().to_vec()`
/// - [`Vec<u8>`] = RLP-encoded `BlockAccessList`
pub const BLOCK_ACCESS_LISTS: &str = "block_access_lists";

/// Bad blocks column family: single-keyed list of the most recent bad blocks
/// seen by the client, served by `debug_getBadBlocks`.
/// - [`Vec<u8>`] = [`BAD_BLOCKS_KEY`]
/// - [`Vec<u8>`] = RLP-encoded `Vec<Block>` (sorted by descending block number)
pub const BAD_BLOCKS: &str = "bad_blocks";

pub const TABLES: [&str; 26] = [
    CHAIN_DATA,
    ACCOUNT_CODES,
    ACCOUNT_CODE_METADATA,
    BODIES,
    BODIES_V2,
    BLOCK_NUMBERS,
    CANONICAL_BLOCK_HASHES,
    HEADERS,
    PENDING_BLOCKS,
    TRANSACTION_LOCATIONS,
    RECEIPTS_V2,
    RECEIPTS_V3,
    RECEIPTS_V4,
    SNAP_STATE,
    INVALID_CHAINS,
    ACCOUNT_TRIE_NODES,
    STORAGE_TRIE_NODES,
    FULLSYNC_HEADERS,
    FULLSYNC_REPLAY,
    ACCOUNT_FLATKEYVALUE,
    STORAGE_FLATKEYVALUE,
    MISC_VALUES,
    EXECUTION_WITNESSES,
    BLOCK_ACCESS_LISTS,
    STATE_HISTORY,
    BAD_BLOCKS,
];
