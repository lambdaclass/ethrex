//! Byte layouts of the archive's keys and values.
//!
//! ## History keys
//!
//! A history entry records the value one on-disk key held *before* one block wrote it. How
//! its key names the on-disk key and the block is the archive's [`HistorySchema`], fixed when
//! the archive is created.
//!
//! ### Layout 1
//!
//! `on_disk_key || 0xFF || block_number.to_be_bytes()` (8 bytes), in every history column
//! family.
//!
//! Every byte of every key the main store writes to its trie and flat key-value column
//! families is a nibble (`0x00..=0x0F`), a leaf flag (`0x10`) or a storage prefix separator
//! (`0x11`). `0xFF` therefore never occurs inside an on-disk key, so the separator marks
//! exactly where the on-disk key ends: no history key of one on-disk key can be a prefix of,
//! or fall between, the history keys of another, even when one on-disk key is a prefix of
//! another (trie paths of different depths). The big-endian block number then orders one
//! key's entries by block.
//!
//! ### Layout 2
//!
//! The on-disk key packed two nibbles to a byte, in the shape the main store gives each
//! column family's keys, then the block number as a big-endian `u32` (4 bytes):
//!
//! | Column family | On-disk key | History key |
//! |---|---|---|
//! | account flat | 64 nibbles of the hashed address, `0x10` (65 bytes) | hashed address (32) `\|\|` block (4): 36 bytes |
//! | storage flat | the account's 65 bytes, `0x11`, 64 nibbles of the hashed slot, `0x10` (131 bytes) | hashed address (32) `\|\|` hashed slot (32) `\|\|` block (4): 68 bytes |
//! | account trie | a path of up to 64 nibbles, maybe `0x10` after them | path head (1) `\|\|` packed path `\|\|` block (4): at most 37 bytes |
//! | storage trie | the account's 65 bytes, `0x11`, a path as above | hashed address (32) `\|\|` path head (1) `\|\|` packed path `\|\|` block (4): at most 69 bytes |
//!
//! A path head is the path's nibble count, with bit `0x80` set when a leaf flag follows the
//! nibbles; the packed path holds the nibbles high one first, an odd count's last low half
//! zero. Every part before the block number is a bijection of the on-disk key, called its
//! identity here; any other on-disk key is refused, as layout 1 refuses one holding `0xFF`.
//!
//! No identity is a proper prefix of another of its column family: flat identities have one
//! length, and a path head gives the length of what follows it, so two identities with the
//! same first byte (or the same hashed address and head) have the same length. Entries of
//! two on-disk keys therefore never interleave: a key between two entries of one identity
//! starts with that identity, and so is one of its entries too. The big-endian block number
//! then orders one key's entries by block, and the flat identities order their keys as the
//! main store's flat tables do (hashed address, then hashed slot).
//!
//! ## History values
//!
//! `0x00` when the key did not exist before the block (the block created it), or
//! `0x01 || previous_value` when it did.
//!
//! The account flat history may also hold a previous value, which is an account's canonical
//! RLP, as `0x02` followed by the account in a compact layout (see
//! `write_history_value_for`):
//!
//! ```text
//! 0x02
//! flags        : 1 byte
//! nonce        : the nonce's canonical RLP integer
//! balance      : the balance's canonical RLP integer
//! storage_root : 32 bytes, present iff flags & 0b11 == 0b10
//! code_hash    : 32 bytes, present iff flags & 0b100 != 0
//! ```
//!
//! `flags & 0b11` is `0b00` for the empty trie's root, `0b01` for an uncomputed storage root
//! (the zero hash, `ethrex_storage::UNCOMPUTED_STORAGE_ROOT`), `0b10` for any other root,
//! which follows; `0b11` is invalid. `flags & 0b100` is clear for the empty code's hash, set
//! for any other, which follows. The other bits are zero. Readers get the account's canonical
//! RLP back, whichever layout holds it, so `0x01` and `0x02` values of one archive read alike.
//! An account held in another shape, or any value that is not an account, stays `0x01`.

use ethrex_common::{
    H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{AccountState, BlockNumber},
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{UNCOMPUTED_STORAGE_ROOT, error::StoreError};

use crate::index::HistoryCf;

/// Separates the on-disk key from the block number in a history key.
pub const HISTORY_KEY_SEPARATOR: u8 = 0xFF;

/// Length of the suffix a history key adds to its on-disk key.
pub const HISTORY_KEY_SUFFIX_LEN: usize = 1 + 8;

/// Builds the history key of `on_disk_key` at `block_number`.
pub fn encode_history_key(on_disk_key: &[u8], block_number: BlockNumber) -> Vec<u8> {
    let mut key = Vec::with_capacity(on_disk_key.len() + HISTORY_KEY_SUFFIX_LEN);
    key.extend_from_slice(on_disk_key);
    key.push(HISTORY_KEY_SEPARATOR);
    key.extend_from_slice(&block_number.to_be_bytes());
    key
}

/// Splits a history key into its on-disk key and block number. `None` if `history_key` is
/// not one.
pub fn decode_history_key(history_key: &[u8]) -> Option<(&[u8], BlockNumber)> {
    let split = history_key.len().checked_sub(HISTORY_KEY_SUFFIX_LEN)?;
    let (on_disk_key, suffix) = history_key.split_at(split);
    let (separator, number) = suffix.split_first()?;
    if *separator != HISTORY_KEY_SEPARATOR || on_disk_key.contains(&HISTORY_KEY_SEPARATOR) {
        return None;
    }
    let number = <[u8; 8]>::try_from(number).ok()?;
    Some((on_disk_key, BlockNumber::from_be_bytes(number)))
}

/// Longest on-disk key the main store writes: a storage leaf, 64 nibbles of the hashed
/// address, the leaf flag, the prefix separator, 64 nibbles of the hashed slot, the leaf flag.
pub const MAX_ON_DISK_KEY_LEN: usize = 131;

/// Longest history key.
pub const MAX_HISTORY_KEY_LEN: usize = MAX_ON_DISK_KEY_LEN + HISTORY_KEY_SUFFIX_LEN;

/// Writes the history key of `on_disk_key` at `block_number` into `buffer` without
/// allocating, and returns its length.
pub fn write_history_key(
    buffer: &mut [u8; MAX_HISTORY_KEY_LEN],
    on_disk_key: &[u8],
    block_number: BlockNumber,
) -> Result<usize, StoreError> {
    let len = on_disk_key.len();
    if len > MAX_ON_DISK_KEY_LEN {
        return Err(StoreError::Custom(format!(
            "on-disk key of {len} bytes is longer than any key the store writes"
        )));
    }
    buffer[..len].copy_from_slice(on_disk_key);
    buffer[len] = HISTORY_KEY_SEPARATOR;
    buffer[len + 1..len + HISTORY_KEY_SUFFIX_LEN].copy_from_slice(&block_number.to_be_bytes());
    Ok(len + HISTORY_KEY_SUFFIX_LEN)
}

/// The prefix-extractor transform of the history column families: the on-disk key and the
/// separator, so a prefix Bloom filter answers whether a key has any history at all.
///
/// RocksDB runs it on every key written and every seek. Those are history keys, whose
/// separator sits [`HISTORY_KEY_SUFFIX_LEN`] bytes from the end, or bare prefixes
/// (`on_disk_key || 0xFF`), which end with it: both are recognized in constant time, the
/// history key first, since a block number can end in `0xFF`. For both, the result is the
/// one a scan for the first separator gives, because no on-disk key holds `0xFF`
/// (`stage_layers` refuses one that does), so the filters of existing files stay valid. Any
/// other key is scanned.
pub fn history_key_prefix(history_key: &[u8]) -> &[u8] {
    if let Some(separator) = history_key.len().checked_sub(HISTORY_KEY_SUFFIX_LEN)
        && history_key[separator] == HISTORY_KEY_SEPARATOR
    {
        return &history_key[..=separator];
    }
    if history_key.last() == Some(&HISTORY_KEY_SEPARATOR) {
        return history_key;
    }
    match history_key
        .iter()
        .position(|byte| *byte == HISTORY_KEY_SEPARATOR)
    {
        Some(separator) => &history_key[..=separator],
        None => history_key,
    }
}

/// Whether `key` is in the domain of [`history_key_prefix`]: every history key is. Looks at
/// the separator's two usual places before scanning.
pub fn is_history_key(key: &[u8]) -> bool {
    key.len()
        .checked_sub(HISTORY_KEY_SUFFIX_LEN)
        .is_some_and(|separator| key[separator] == HISTORY_KEY_SEPARATOR)
        || key.last() == Some(&HISTORY_KEY_SEPARATOR)
        || key.contains(&HISTORY_KEY_SEPARATOR)
}

/// A prefix extractor's transform: the part of a history key that names its on-disk key.
pub type KeyPrefixFn = fn(&[u8]) -> &[u8];
/// A prefix extractor's domain check: whether [`KeyPrefixFn`] applies to a key.
pub type KeyDomainFn = fn(&[u8]) -> bool;

/// How an archive lays out its history keys (see the module documentation), fixed when the
/// archive is created and recorded as its schema version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HistorySchema {
    /// `on_disk_key || 0xFF || block_number` (8 bytes): any on-disk key without `0xFF`.
    V1,
    /// The on-disk key packed in its column family's shape, then the block number (4
    /// bytes): only the shapes the main store writes, and blocks up to `u32::MAX`.
    V2,
}

/// The leaf flag that ends a flat key and may end a trie path.
const LEAF_FLAG: u8 = 0x10;
/// The separator between an account's key and a storage key.
const PREFIX_SEPARATOR: u8 = 0x11;
/// Nibbles of a hashed address or slot.
const HASH_NIBBLES: usize = 64;
/// A flat key: the nibbles of a hash and the leaf flag.
const LEAF_KEY_LEN: usize = HASH_NIBBLES + 1;
/// Bytes of a packed hash.
const PACKED_HASH_LEN: usize = 32;
/// Most nibbles a trie path holds.
const MAX_PATH_NIBBLES: usize = 64;
/// Bit of a path head set when the leaf flag follows the path's nibbles.
const PATH_LEAF_BIT: u8 = 0x80;
/// Length of a layout 2 key's block number.
const V2_SUFFIX_LEN: usize = 4;
/// A layout 2 account flat key: the hashed address and the block number.
const V2_ACCOUNT_FLAT_LEN: usize = PACKED_HASH_LEN + V2_SUFFIX_LEN;
/// A layout 2 storage flat key: the hashed address and slot, and the block number.
const V2_STORAGE_FLAT_LEN: usize = 2 * PACKED_HASH_LEN + V2_SUFFIX_LEN;

/// Packs `nibbles` two to a byte, the high one first and an odd count's last low half zero,
/// into the front of `out`, and returns how many bytes that took; `None` when one of them is
/// not a nibble or `out` is too short.
fn pack_nibbles(nibbles: &[u8], out: &mut [u8]) -> Option<usize> {
    let len = nibbles.len().div_ceil(2);
    let out = out.get_mut(..len)?;
    for (byte, pair) in out.iter_mut().zip(nibbles.chunks(2)) {
        let high = *pair.first()?;
        let low = pair.get(1).copied().unwrap_or(0);
        if high > 0x0F || low > 0x0F {
            return None;
        }
        *byte = (high << 4) | low;
    }
    Some(len)
}

/// Appends to `out` the `count` nibbles [`pack_nibbles`] packed into `packed`; `None` when
/// `packed` is not exactly what packing `count` nibbles gives.
fn unpack_nibbles(packed: &[u8], count: usize, out: &mut Vec<u8>) -> Option<()> {
    if packed.len() != count.div_ceil(2) {
        return None;
    }
    for (position, byte) in packed.iter().enumerate() {
        out.push(byte >> 4);
        if 2 * position + 1 < count {
            out.push(byte & 0x0F);
        } else if byte & 0x0F != 0 {
            return None;
        }
    }
    Some(())
}

/// Packs a flat key (64 nibbles and the leaf flag) into the 32 bytes of the hash it spells.
fn pack_leaf_key(key: &[u8], out: &mut [u8]) -> Option<usize> {
    let (&LEAF_FLAG, nibbles) = key.split_last()? else {
        return None;
    };
    if nibbles.len() != HASH_NIBBLES {
        return None;
    }
    pack_nibbles(nibbles, out)
}

/// Appends to `out` the flat key whose hash `packed` holds.
fn unpack_leaf_key(packed: &[u8], out: &mut Vec<u8>) -> Option<()> {
    unpack_nibbles(packed, HASH_NIBBLES, out)?;
    out.push(LEAF_FLAG);
    Some(())
}

/// Packs a trie path (up to 64 nibbles, maybe followed by the leaf flag) as its head and its
/// packed nibbles.
fn pack_path(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let (nibbles, leaf) = match path.split_last() {
        Some((&LEAF_FLAG, nibbles)) => (nibbles, true),
        _ => (path, false),
    };
    if nibbles.len() > MAX_PATH_NIBBLES {
        return None;
    }
    let (head, rest) = out.split_first_mut()?;
    let leaf_bit = if leaf { PATH_LEAF_BIT } else { 0 };
    *head = u8::try_from(nibbles.len()).ok()? | leaf_bit;
    Some(1 + pack_nibbles(nibbles, rest)?)
}

/// Length of a packed path whose head is `head`; `None` when no path has that head.
fn packed_path_len(head: u8) -> Option<usize> {
    let count = usize::from(head & !PATH_LEAF_BIT);
    (count <= MAX_PATH_NIBBLES).then(|| 1 + count.div_ceil(2))
}

/// Appends to `out` the trie path [`pack_path`] packed into `packed`.
fn unpack_path(packed: &[u8], out: &mut Vec<u8>) -> Option<()> {
    let (&head, nibbles) = packed.split_first()?;
    let count = usize::from(head & !PATH_LEAF_BIT);
    if count > MAX_PATH_NIBBLES {
        return None;
    }
    unpack_nibbles(nibbles, count, out)?;
    if head & PATH_LEAF_BIT != 0 {
        out.push(LEAF_FLAG);
    }
    Some(())
}

/// Splits a storage key into its account's flat key and what follows the separator.
fn split_storage_key(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let (account, rest) = key.split_at_checked(LEAF_KEY_LEN)?;
    let (&PREFIX_SEPARATOR, rest) = rest.split_first()? else {
        return None;
    };
    Some((account, rest))
}

/// The identity of `on_disk_key` in `cf`'s layout 2 keys, written into the front of `out`,
/// and its length; `None` when `cf` holds no such on-disk key.
fn pack_identity(cf: HistoryCf, on_disk_key: &[u8], out: &mut [u8]) -> Option<usize> {
    match cf {
        HistoryCf::AccountFlat => pack_leaf_key(on_disk_key, out),
        HistoryCf::StorageFlat => {
            let (account, slot) = split_storage_key(on_disk_key)?;
            let written = pack_leaf_key(account, out)?;
            Some(written + pack_leaf_key(slot, out.get_mut(written..)?)?)
        }
        HistoryCf::AccountTrie => pack_path(on_disk_key, out),
        HistoryCf::StorageTrie => {
            let (account, path) = split_storage_key(on_disk_key)?;
            let written = pack_leaf_key(account, out)?;
            Some(written + pack_path(path, out.get_mut(written..)?)?)
        }
    }
}

/// Length of the identity a layout 2 key of `cf` starts with, from its first bytes; `None`
/// when no identity starts that way.
fn identity_len(cf: HistoryCf, key: &[u8]) -> Option<usize> {
    match cf {
        HistoryCf::AccountFlat => Some(PACKED_HASH_LEN),
        HistoryCf::StorageFlat => Some(2 * PACKED_HASH_LEN),
        HistoryCf::AccountTrie => packed_path_len(*key.first()?),
        HistoryCf::StorageTrie => {
            Some(PACKED_HASH_LEN + packed_path_len(*key.get(PACKED_HASH_LEN)?)?)
        }
    }
}

/// Splits a layout 2 key of `cf` into its identity and block number; `None` when its length
/// is not the one its identity gives.
fn split_v2_key(cf: HistoryCf, key: &[u8]) -> Option<(&[u8], BlockNumber)> {
    let identity = identity_len(cf, key)?;
    if key.len() != identity.checked_add(V2_SUFFIX_LEN)? {
        return None;
    }
    let (identity, block) = key.split_at(identity);
    let block = <[u8; V2_SUFFIX_LEN]>::try_from(block).ok()?;
    Some((identity, BlockNumber::from(u32::from_be_bytes(block))))
}

/// Appends to `out` the on-disk key whose identity in `cf`'s layout 2 keys is `identity`.
fn unpack_identity(cf: HistoryCf, identity: &[u8], out: &mut Vec<u8>) -> Option<()> {
    match cf {
        HistoryCf::AccountFlat => unpack_leaf_key(identity, out),
        HistoryCf::StorageFlat => {
            let (account, slot) = identity.split_at_checked(PACKED_HASH_LEN)?;
            unpack_leaf_key(account, out)?;
            out.push(PREFIX_SEPARATOR);
            unpack_leaf_key(slot, out)
        }
        HistoryCf::AccountTrie => unpack_path(identity, out),
        HistoryCf::StorageTrie => {
            let (account, path) = identity.split_at_checked(PACKED_HASH_LEN)?;
            unpack_leaf_key(account, out)?;
            out.push(PREFIX_SEPARATOR);
            unpack_path(path, out)
        }
    }
}

/// The prefix extractor of layout 2's account flat history: the hashed address. A key of
/// another length, a bare identity included, is outside its domain and left whole.
fn v2_account_flat_prefix(key: &[u8]) -> &[u8] {
    if v2_account_flat_in_domain(key) {
        key.get(..PACKED_HASH_LEN).unwrap_or(key)
    } else {
        key
    }
}

fn v2_account_flat_in_domain(key: &[u8]) -> bool {
    key.len() == V2_ACCOUNT_FLAT_LEN
}

/// The prefix extractor of layout 2's storage flat history: the hashed address and slot.
fn v2_storage_flat_prefix(key: &[u8]) -> &[u8] {
    if v2_storage_flat_in_domain(key) {
        key.get(..2 * PACKED_HASH_LEN).unwrap_or(key)
    } else {
        key
    }
}

fn v2_storage_flat_in_domain(key: &[u8]) -> bool {
    key.len() == V2_STORAGE_FLAT_LEN
}

/// The prefix extractor of layout 2's account trie history: the path's identity.
fn v2_account_trie_prefix(key: &[u8]) -> &[u8] {
    split_v2_key(HistoryCf::AccountTrie, key).map_or(key, |(identity, _)| identity)
}

fn v2_account_trie_in_domain(key: &[u8]) -> bool {
    split_v2_key(HistoryCf::AccountTrie, key).is_some()
}

/// The prefix extractor of layout 2's storage trie history: the account and the path's
/// identity.
fn v2_storage_trie_prefix(key: &[u8]) -> &[u8] {
    split_v2_key(HistoryCf::StorageTrie, key).map_or(key, |(identity, _)| identity)
}

fn v2_storage_trie_in_domain(key: &[u8]) -> bool {
    split_v2_key(HistoryCf::StorageTrie, key).is_some()
}

impl HistorySchema {
    /// The layout new archives are created with.
    pub const CURRENT: HistorySchema = HistorySchema::V2;

    /// The schema version the archive's metadata records for this layout.
    pub const fn version(self) -> u64 {
        match self {
            HistorySchema::V1 => 1,
            HistorySchema::V2 => 2,
        }
    }

    /// The layout of schema version `version`, if this binary reads it.
    pub fn from_version(version: u64) -> Option<Self> {
        match version {
            1 => Some(HistorySchema::V1),
            2 => Some(HistorySchema::V2),
            _ => None,
        }
    }

    /// The highest block number this layout keys.
    pub const fn max_block(self) -> BlockNumber {
        match self {
            HistorySchema::V1 => BlockNumber::MAX,
            HistorySchema::V2 => u32::MAX as BlockNumber,
        }
    }

    /// Writes the key of `on_disk_key`'s entry in `cf` at `block_number` into `buffer`
    /// without allocating, and returns its length. Refuses an on-disk key this layout does
    /// not hold, and a block past [`Self::max_block`].
    pub fn write_key(
        self,
        cf: HistoryCf,
        buffer: &mut [u8; MAX_HISTORY_KEY_LEN],
        on_disk_key: &[u8],
        block_number: BlockNumber,
    ) -> Result<usize, StoreError> {
        match self {
            HistorySchema::V1 => {
                if on_disk_key.contains(&HISTORY_KEY_SEPARATOR) {
                    return Err(StoreError::Custom(format!(
                        "block {block_number} writes an on-disk key containing the archive's \
                         separator byte"
                    )));
                }
                write_history_key(buffer, on_disk_key, block_number)
            }
            HistorySchema::V2 => {
                let block = u32::try_from(block_number).map_err(|_| {
                    StoreError::Custom(format!(
                        "block {block_number} is past the highest block the archive's layout \
                         keys ({})",
                        u32::MAX
                    ))
                })?;
                let identity = pack_identity(cf, on_disk_key, buffer).ok_or_else(|| {
                    StoreError::Custom(format!(
                        "block {block_number} writes a {cf:?} key of {} bytes in a shape the \
                         archive's layout does not hold",
                        on_disk_key.len()
                    ))
                })?;
                let end = identity + V2_SUFFIX_LEN;
                buffer
                    .get_mut(identity..end)
                    .ok_or_else(|| {
                        StoreError::Custom(format!("a {cf:?} history key overruns its buffer"))
                    })?
                    .copy_from_slice(&block.to_be_bytes());
                Ok(end)
            }
        }
    }

    /// [`Self::write_key`], allocating the key.
    pub fn encode_key(
        self,
        cf: HistoryCf,
        on_disk_key: &[u8],
        block_number: BlockNumber,
    ) -> Result<Vec<u8>, StoreError> {
        let mut buffer = [0u8; MAX_HISTORY_KEY_LEN];
        let len = self.write_key(cf, &mut buffer, on_disk_key, block_number)?;
        Ok(buffer.get(..len).unwrap_or_default().to_vec())
    }

    /// Splits a history key of `cf` into the part naming its on-disk key, which every entry
    /// of that key shares and no entry of another key starts with, and its block number;
    /// `None` when `key` is not one. Two keys name the same on-disk key exactly when their
    /// first parts are equal.
    pub fn split_key(self, cf: HistoryCf, key: &[u8]) -> Option<(&[u8], BlockNumber)> {
        match self {
            HistorySchema::V1 => {
                let (on_disk_key, block) = decode_history_key(key)?;
                Some((key.get(..=on_disk_key.len())?, block))
            }
            HistorySchema::V2 => split_v2_key(cf, key),
        }
    }

    /// Appends to `out` the on-disk key a history key of `cf` names, and returns its block
    /// number; `None` when `key` is not one.
    pub fn decode_key_into(
        self,
        cf: HistoryCf,
        key: &[u8],
        out: &mut Vec<u8>,
    ) -> Option<BlockNumber> {
        match self {
            HistorySchema::V1 => {
                let (on_disk_key, block) = decode_history_key(key)?;
                out.extend_from_slice(on_disk_key);
                Some(block)
            }
            HistorySchema::V2 => {
                let (identity, block) = split_v2_key(cf, key)?;
                let start = out.len();
                if unpack_identity(cf, identity, out).is_none() {
                    out.truncate(start);
                    return None;
                }
                Some(block)
            }
        }
    }

    /// The on-disk key a history key of `cf` names, and its block number.
    pub fn decode_key(self, cf: HistoryCf, key: &[u8]) -> Option<(Vec<u8>, BlockNumber)> {
        let mut on_disk_key = Vec::new();
        let block = self.decode_key_into(cf, key, &mut on_disk_key)?;
        Some((on_disk_key, block))
    }

    /// The most bytes the history key of an on-disk key of `on_disk_len` bytes takes in
    /// `cf`, for sizing buffers ahead of encoding.
    pub fn max_key_len(self, cf: HistoryCf, on_disk_len: usize) -> usize {
        match self {
            HistorySchema::V1 => on_disk_len.saturating_add(HISTORY_KEY_SUFFIX_LEN),
            HistorySchema::V2 => match cf {
                HistoryCf::AccountFlat => V2_ACCOUNT_FLAT_LEN,
                HistoryCf::StorageFlat => V2_STORAGE_FLAT_LEN,
                HistoryCf::AccountTrie => 1 + on_disk_len.div_ceil(2) + V2_SUFFIX_LEN,
                HistoryCf::StorageTrie => {
                    PACKED_HASH_LEN
                        + 1
                        + on_disk_len.saturating_sub(LEAF_KEY_LEN + 1).div_ceil(2)
                        + V2_SUFFIX_LEN
                }
            },
        }
    }

    /// The prefix extractor of `cf`'s history column family in this layout: its name, which
    /// every file built with it records, its transform and its domain. Layout 1 keeps the one
    /// its archives were built with, so their files' filters stay in use.
    pub fn prefix_extractor(self, cf: HistoryCf) -> (&'static str, KeyPrefixFn, KeyDomainFn) {
        match (self, cf) {
            (HistorySchema::V1, _) => ("history_key_prefix", history_key_prefix, is_history_key),
            (HistorySchema::V2, HistoryCf::AccountFlat) => (
                "history_key_prefix_v2_account_flat",
                v2_account_flat_prefix,
                v2_account_flat_in_domain,
            ),
            (HistorySchema::V2, HistoryCf::StorageFlat) => (
                "history_key_prefix_v2_storage_flat",
                v2_storage_flat_prefix,
                v2_storage_flat_in_domain,
            ),
            (HistorySchema::V2, HistoryCf::AccountTrie) => (
                "history_key_prefix_v2_account_trie",
                v2_account_trie_prefix,
                v2_account_trie_in_domain,
            ),
            (HistorySchema::V2, HistoryCf::StorageTrie) => (
                "history_key_prefix_v2_storage_trie",
                v2_storage_trie_prefix,
                v2_storage_trie_in_domain,
            ),
        }
    }
}

/// Encodes the value a key held before a block: `None` if the block created it.
pub fn encode_history_value(previous: Option<&[u8]>) -> Vec<u8> {
    match previous {
        None => vec![0x00],
        Some(value) => {
            let mut out = Vec::with_capacity(1 + value.len());
            out.push(0x01);
            out.extend_from_slice(value);
            out
        }
    }
}

/// Writes what [`encode_history_value`] returns into `buffer`, replacing its contents, so
/// one buffer serves every entry of a commit.
pub fn write_history_value(buffer: &mut Vec<u8>, previous: Option<&[u8]>) {
    buffer.clear();
    match previous {
        None => buffer.push(0x00),
        Some(value) => {
            buffer.push(0x01);
            buffer.extend_from_slice(value);
        }
    }
}

/// Decodes a value written by [`encode_history_value`].
pub fn decode_history_value(bytes: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
    match bytes.split_first() {
        Some((0x00, [])) => Ok(None),
        Some((0x01, value)) => Ok(Some(value.to_vec())),
        _ => Err(StoreError::Custom(format!(
            "archive history value is malformed: {} bytes, tag {:?}",
            bytes.len(),
            bytes.first()
        ))),
    }
}

/// Tag of an account flat history value holding the previous account in the compact layout
/// (see the module documentation).
const COMPACT_ACCOUNT_TAG: u8 = 0x02;
/// Bits of a compact account's flags saying how its storage root is held.
const STORAGE_ROOT_BITS: u8 = 0b11;
/// Storage root bits of an account whose storage is the empty trie.
const EMPTY_STORAGE_ROOT_BITS: u8 = 0b00;
/// Storage root bits of an account whose storage root is uncomputed.
const UNCOMPUTED_STORAGE_ROOT_BITS: u8 = 0b01;
/// Storage root bits of an account whose storage root follows its balance.
const EXPLICIT_STORAGE_ROOT_BITS: u8 = 0b10;
/// Flag of a compact account whose code hash follows its balance and storage root.
const EXPLICIT_CODE_HASH_FLAG: u8 = 0b100;
/// Flags no compact account sets.
const RESERVED_ACCOUNT_FLAGS: u8 = !(STORAGE_ROOT_BITS | EXPLICIT_CODE_HASH_FLAG);
/// Longest canonical RLP integer a compact account holds: a 32-byte balance and its prefix.
const MAX_RLP_INTEGER_LEN: usize = 33;

/// Writes into `buffer`, replacing its contents, the history value of a key of `cf` that held
/// `previous` before the block: what [`write_history_value`] writes, except that an account
/// flat value that is an account's canonical RLP is written in the compact layout (see the
/// module documentation) when that is shorter than `0x01 || previous`, as it always is. Any
/// other value, a non-canonical encoding of an account included, is written as it is, so no
/// value is refused or altered.
pub(crate) fn write_history_value_for(
    cf: HistoryCf,
    buffer: &mut Vec<u8>,
    previous: Option<&[u8]>,
) {
    if cf == HistoryCf::AccountFlat
        && let Some(raw) = previous
        && write_compact_account(buffer, raw)
    {
        return;
    }
    write_history_value(buffer, previous);
}

/// Writes into `buffer`, replacing its contents, the compact history value of the account
/// whose RLP is `raw`, and says whether it did: not when `raw` is no account's canonical RLP,
/// nor when the compact value would not be shorter than `0x01 || raw`. After `false` the
/// buffer holds anything.
fn write_compact_account(buffer: &mut Vec<u8>, raw: &[u8]) -> bool {
    let Ok(account) = AccountState::decode(raw) else {
        return false;
    };
    // Canonical when it encodes back to the same bytes. The buffer, reused for every entry
    // of a commit, takes the re-encoding, so the check allocates nothing once it has grown.
    buffer.clear();
    account.encode(buffer);
    if buffer.as_slice() != raw {
        return false;
    }
    let storage_root_bits = if account.storage_root == *EMPTY_TRIE_HASH {
        EMPTY_STORAGE_ROOT_BITS
    } else if account.storage_root == UNCOMPUTED_STORAGE_ROOT {
        UNCOMPUTED_STORAGE_ROOT_BITS
    } else {
        EXPLICIT_STORAGE_ROOT_BITS
    };
    let explicit_code_hash = account.code_hash != *EMPTY_KECCAK_HASH;
    let code_hash_flag = if explicit_code_hash {
        EXPLICIT_CODE_HASH_FLAG
    } else {
        0
    };
    buffer.clear();
    buffer.push(COMPACT_ACCOUNT_TAG);
    buffer.push(storage_root_bits | code_hash_flag);
    account.nonce.encode(buffer);
    account.balance.encode(buffer);
    if storage_root_bits == EXPLICIT_STORAGE_ROOT_BITS {
        buffer.extend_from_slice(account.storage_root.as_bytes());
    }
    if explicit_code_hash {
        buffer.extend_from_slice(account.code_hash.as_bytes());
    }
    buffer.len() < raw.len().saturating_add(1)
}

/// Decodes a history value of `cf` written by [`write_history_value_for`] (or by
/// [`write_history_value`]): the value the key held before the block, the account's canonical
/// RLP for a compact account, or `None` when the block created the key.
///
/// Refuses a compact account outside the account flat history, and a malformed one: reserved
/// flags set, storage root bits `0b11`, a nonce or balance that is not a canonical RLP
/// integer, a storage root or code hash held explicitly that its flags name without bytes,
/// bytes missing or past its end.
pub(crate) fn decode_history_value_for(
    cf: HistoryCf,
    bytes: &[u8],
) -> Result<Option<Vec<u8>>, StoreError> {
    match bytes.split_first() {
        Some((&COMPACT_ACCOUNT_TAG, compact)) if cf == HistoryCf::AccountFlat => {
            parse_compact_account(compact).map(|account| Some(account.encode_to_vec()))
        }
        Some((&COMPACT_ACCOUNT_TAG, _)) => Err(StoreError::Custom(format!(
            "archive {cf:?} history value holds a compact account"
        ))),
        _ => decode_history_value(bytes),
    }
}

/// Checks that [`decode_history_value_for`] reads `bytes` as a history value of `cf`, refusing
/// what it refuses, without building the value: nothing is allocated for a value it reads.
pub(crate) fn validate_history_value_for(cf: HistoryCf, bytes: &[u8]) -> Result<(), StoreError> {
    match bytes.split_first() {
        Some((&COMPACT_ACCOUNT_TAG, compact)) if cf == HistoryCf::AccountFlat => {
            parse_compact_account(compact).map(drop)
        }
        Some((0x00, [])) | Some((0x01, _)) => Ok(()),
        // Malformed: the decoder refuses it, and says why.
        _ => decode_history_value_for(cf, bytes).map(drop),
    }
}

/// The account the compact history value `compact`, the bytes after its tag, holds.
fn parse_compact_account(compact: &[u8]) -> Result<AccountState, StoreError> {
    let malformed =
        |what: &str| StoreError::Custom(format!("archive compact account history value {what}"));
    let Some((&flags, mut rest)) = compact.split_first() else {
        return Err(malformed("has no flags"));
    };
    if flags & RESERVED_ACCOUNT_FLAGS != 0 {
        return Err(malformed(&format!("sets reserved flags in {flags:#010b}")));
    }
    let nonce: u64 =
        take_canonical_integer(&mut rest).ok_or_else(|| malformed("has no canonical nonce"))?;
    let balance: U256 =
        take_canonical_integer(&mut rest).ok_or_else(|| malformed("has no canonical balance"))?;
    let storage_root = match flags & STORAGE_ROOT_BITS {
        EMPTY_STORAGE_ROOT_BITS => *EMPTY_TRIE_HASH,
        UNCOMPUTED_STORAGE_ROOT_BITS => UNCOMPUTED_STORAGE_ROOT,
        EXPLICIT_STORAGE_ROOT_BITS => take_hash(&mut rest)
            .filter(|root| *root != *EMPTY_TRIE_HASH && *root != UNCOMPUTED_STORAGE_ROOT)
            .ok_or_else(|| malformed("has no storage root its flags leave out"))?,
        _ => {
            return Err(malformed(&format!(
                "has invalid storage root bits in {flags:#010b}"
            )));
        }
    };
    let code_hash = if flags & EXPLICIT_CODE_HASH_FLAG != 0 {
        take_hash(&mut rest)
            .filter(|hash| *hash != *EMPTY_KECCAK_HASH)
            .ok_or_else(|| malformed("has no code hash its flags leave out"))?
    } else {
        *EMPTY_KECCAK_HASH
    };
    if !rest.is_empty() {
        return Err(malformed(&format!("has {} trailing bytes", rest.len())));
    }
    Ok(AccountState {
        nonce,
        balance,
        storage_root,
        code_hash,
    })
}

/// Takes a canonical RLP integer off the front of `bytes`. `None`, leaving `bytes` as it was,
/// when they do not start with one: the RLP decoders take some encodings the encoders never
/// write, so the integer read is encoded again and must give back the bytes it was read from.
fn take_canonical_integer<T: RLPDecode + RLPEncode>(bytes: &mut &[u8]) -> Option<T> {
    let (value, rest) = T::decode_unfinished(bytes).ok()?;
    let consumed = bytes.get(..bytes.len().checked_sub(rest.len())?)?;
    if consumed.len() > MAX_RLP_INTEGER_LEN || value.length() != consumed.len() {
        return None;
    }
    let mut canonical = [0u8; MAX_RLP_INTEGER_LEN];
    let mut unwritten: &mut [u8] = &mut canonical;
    value.encode(&mut unwritten);
    if canonical.get(..consumed.len())? != consumed {
        return None;
    }
    *bytes = rest;
    Some(value)
}

/// Takes 32 bytes off the front of `bytes` as a hash; `None` when fewer are left.
fn take_hash(bytes: &mut &[u8]) -> Option<H256> {
    let (hash, rest) = bytes.split_at_checked(32)?;
    *bytes = rest;
    Some(H256::from_slice(hash))
}

/// Appends `value` as an unsigned LEB128 varint.
pub(crate) fn encode_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Reads an unsigned LEB128 varint from the front of `bytes`, advancing it.
pub(crate) fn decode_varint(bytes: &mut &[u8]) -> Result<u64, StoreError> {
    let mut result: u64 = 0;
    for shift in (0..64).step_by(7) {
        let Some((&byte, rest)) = bytes.split_first() else {
            return Err(StoreError::Custom(
                "archive varint is truncated".to_string(),
            ));
        };
        *bytes = rest;
        let chunk = u64::from(byte & 0x7f);
        if shift == 63 && chunk > 1 {
            break;
        }
        result |= chunk << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
    }
    Err(StoreError::Custom(
        "archive varint overflows u64".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// On-disk key bytes as the main store writes them: nibbles, leaf flag, prefix separator.
    fn on_disk_key(max_len: usize) -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(0u8..=0x11, 0..=max_len)
    }

    #[test]
    fn history_key_round_trips_for_every_trie_key_length() {
        for len in 0..=131usize {
            let key: Vec<u8> = (0..len).map(|i| (i % 0x12) as u8).collect();
            for block in [0u64, 1, 255, 256, u64::MAX - 1, u64::MAX] {
                let history_key = encode_history_key(&key, block);
                assert_eq!(history_key.len(), len + HISTORY_KEY_SUFFIX_LEN);
                assert_eq!(
                    decode_history_key(&history_key),
                    Some((key.as_slice(), block))
                );
            }
        }
    }

    /// A key that is a prefix of another (a shallower trie path) must have all its history
    /// entries outside the other key's range, so a seek within one key never reads another.
    #[test]
    fn prefix_keys_do_not_interleave_exhaustive() {
        for len in 0..=131usize {
            let short: Vec<u8> = (0..len).map(|i| (i % 0x10) as u8).collect();
            for extra in 0u8..=0x11 {
                let mut long = short.clone();
                long.push(extra);
                for (a, b) in [(0u64, u64::MAX), (u64::MAX, 0), (7, 7)] {
                    let short_key = encode_history_key(&short, a);
                    let long_key = encode_history_key(&long, b);
                    assert!(
                        !long_key.starts_with(&short_key[..short.len() + 1]),
                        "history key of a longer key carries the shorter key's separator prefix"
                    );
                    // All of `long`'s entries sort before all of `short`'s: `extra` < 0xFF.
                    assert!(long_key < short_key);
                }
            }
        }
    }

    proptest! {
        #[test]
        fn distinct_keys_never_share_a_history_prefix(
            a in on_disk_key(131),
            b in on_disk_key(131),
            block_a in any::<u64>(),
            block_b in any::<u64>(),
        ) {
            prop_assume!(a != b);
            let key_a = encode_history_key(&a, block_a);
            let key_b = encode_history_key(&b, block_b);
            let mut range_a = a.clone();
            range_a.push(HISTORY_KEY_SEPARATOR);
            // `b`'s entry is never inside the range of `a`'s entries.
            prop_assert!(!key_b.starts_with(&range_a));
            prop_assert_ne!(&key_a, &key_b);
            prop_assert_eq!(decode_history_key(&key_b), Some((b.as_slice(), block_b)));
        }

        #[test]
        fn history_keys_order_by_block_within_a_key(
            key in on_disk_key(131),
            first in any::<u64>(),
            second in any::<u64>(),
        ) {
            let ordering = encode_history_key(&key, first).cmp(&encode_history_key(&key, second));
            prop_assert_eq!(ordering, first.cmp(&second));
        }

        #[test]
        fn varint_round_trips(value in any::<u64>()) {
            let mut out = Vec::new();
            encode_varint(&mut out, value);
            let mut slice = out.as_slice();
            prop_assert_eq!(decode_varint(&mut slice).ok(), Some(value));
            prop_assert!(slice.is_empty());
        }
    }

    #[test]
    fn stack_history_key_matches_the_allocating_one() {
        let mut buffer = [0u8; MAX_HISTORY_KEY_LEN];
        for len in [0usize, 1, 64, 65, 66, 130, 131] {
            let key: Vec<u8> = (0..len).map(|i| (i % 0x12) as u8).collect();
            let written =
                write_history_key(&mut buffer, &key, 0x0102_0304_ff06_0708).expect("fits");
            assert_eq!(
                &buffer[..written],
                encode_history_key(&key, 0x0102_0304_ff06_0708)
            );
            // The prefix ends at the separator, even when the block number holds 0xFF.
            assert_eq!(history_key_prefix(&buffer[..written]), &buffer[..=len]);
        }
        assert!(write_history_key(&mut buffer, &[0u8; 132], 1).is_err());
    }

    /// The scan [`history_key_prefix`] did before its constant-time paths, which built the
    /// filters of every file already on disk.
    fn prefix_by_scan(key: &[u8]) -> &[u8] {
        match key.iter().position(|byte| *byte == HISTORY_KEY_SEPARATOR) {
            Some(separator) => &key[..=separator],
            None => key,
        }
    }

    proptest! {
        #[test]
        fn prefix_matches_the_scan_for_every_key_the_archive_uses(
            key in on_disk_key(131),
            block in any::<u64>(),
        ) {
            let history_key = encode_history_key(&key, block);
            prop_assert_eq!(history_key_prefix(&history_key), prefix_by_scan(&history_key));
            prop_assert_eq!(history_key_prefix(&history_key), &history_key[..=key.len()]);
            let mut bare = key.clone();
            bare.push(HISTORY_KEY_SEPARATOR);
            prop_assert_eq!(history_key_prefix(&bare), prefix_by_scan(&bare));
            // No separator at all: outside the domain, the whole key.
            prop_assert_eq!(history_key_prefix(&key), prefix_by_scan(&key));
        }

        #[test]
        fn domain_check_matches_the_scan_on_any_bytes(
            bytes in proptest::collection::vec(any::<u8>(), 0..=160),
        ) {
            prop_assert_eq!(is_history_key(&bytes), bytes.contains(&HISTORY_KEY_SEPARATOR));
        }
    }

    /// A block number holding `0xFF` must not be taken for a bare prefix ending in the
    /// separator: the history key's own separator is checked first.
    #[test]
    fn prefix_ends_at_the_separator_wherever_the_block_number_holds_0xff() {
        for len in [0usize, 1, 8, 9, 10, 64, 131] {
            let key: Vec<u8> = (0..len).map(|i| (i % 0x12) as u8).collect();
            let mut blocks: Vec<u64> = (0..8)
                .map(|position| {
                    let mut bytes = [0x01u8; 8];
                    bytes[position] = HISTORY_KEY_SEPARATOR;
                    u64::from_be_bytes(bytes)
                })
                .collect();
            blocks.extend([0, 0xFF, u64::MAX]);
            for block in blocks {
                let history_key = encode_history_key(&key, block);
                assert_eq!(history_key_prefix(&history_key), &history_key[..=len]);
                assert_eq!(
                    history_key_prefix(&history_key),
                    prefix_by_scan(&history_key)
                );
                assert!(is_history_key(&history_key));
            }
        }
    }

    /// The one shape on which the constant-time path and the scan disagree: an on-disk key
    /// holding the separator, which the archive refuses to write.
    #[test]
    fn prefix_differs_from_the_scan_only_for_on_disk_keys_holding_the_separator() {
        let history_key = encode_history_key(&[0x01, HISTORY_KEY_SEPARATOR, 0x02], 7);
        assert_eq!(history_key_prefix(&history_key), &history_key[..4]);
        assert_eq!(prefix_by_scan(&history_key), &history_key[..2]);
    }

    /// The flat key of a hash: its 64 nibbles and the leaf flag.
    fn leaf(hash: &[u8; 32]) -> Vec<u8> {
        let mut key: Vec<u8> = hash
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0x0F])
            .collect();
        key.push(LEAF_FLAG);
        key
    }

    /// A storage key: the account's flat key, the separator, and `rest`.
    fn storage(account: &[u8; 32], rest: &[u8]) -> Vec<u8> {
        let mut key = leaf(account);
        key.push(PREFIX_SEPARATOR);
        key.extend_from_slice(rest);
        key
    }

    /// Trie paths of every length, with and without the leaf flag.
    fn paths() -> Vec<Vec<u8>> {
        let mut paths = Vec::new();
        for len in 0..=MAX_PATH_NIBBLES {
            let nibbles: Vec<u8> = (0..len).map(|i| ((i * 7 + 3) % 16) as u8).collect();
            let mut flagged = nibbles.clone();
            flagged.push(LEAF_FLAG);
            paths.push(nibbles);
            paths.push(flagged);
        }
        paths
    }

    /// Every on-disk key shape layout 2 holds, per column family.
    fn v2_keys() -> Vec<(HistoryCf, Vec<u8>)> {
        let hashes = [[0u8; 32], [0xFF; 32], [0x5A; 32], {
            let mut hash = [0u8; 32];
            hash[31] = 1;
            hash
        }];
        let mut keys = Vec::new();
        for hash in &hashes {
            keys.push((HistoryCf::AccountFlat, leaf(hash)));
            for slot in &hashes {
                keys.push((HistoryCf::StorageFlat, storage(hash, &leaf(slot))));
            }
        }
        for path in paths() {
            keys.push((HistoryCf::AccountTrie, path.clone()));
            for hash in &hashes[..2] {
                keys.push((HistoryCf::StorageTrie, storage(hash, &path)));
            }
        }
        keys
    }

    const BLOCKS: [BlockNumber; 6] = [0, 1, 0xFF, 0x0100, 0xFFFF_FFFE, 0xFFFF_FFFF];

    /// Every shape layout 2 holds SHALL round-trip through its key, at the length the module
    /// documentation gives, both through the buffer and the allocating encoder.
    #[test]
    fn layout_2_keys_round_trip_every_shape() {
        let mut buffer = [0u8; MAX_HISTORY_KEY_LEN];
        for (cf, on_disk_key) in v2_keys() {
            for block in BLOCKS {
                let len = HistorySchema::V2
                    .write_key(cf, &mut buffer, &on_disk_key, block)
                    .expect("a shape the layout holds");
                let key = &buffer[..len];
                assert_eq!(
                    HistorySchema::V2
                        .encode_key(cf, &on_disk_key, block)
                        .ok()
                        .as_deref(),
                    Some(key)
                );
                let expected_len = match cf {
                    HistoryCf::AccountFlat => 36,
                    HistoryCf::StorageFlat => 68,
                    HistoryCf::AccountTrie => {
                        let nibbles =
                            on_disk_key.len() - usize::from(on_disk_key.last() == Some(&LEAF_FLAG));
                        1 + nibbles.div_ceil(2) + 4
                    }
                    HistoryCf::StorageTrie => {
                        let path = &on_disk_key[66..];
                        let nibbles = path.len() - usize::from(path.last() == Some(&LEAF_FLAG));
                        32 + 1 + nibbles.div_ceil(2) + 4
                    }
                };
                assert_eq!(
                    len,
                    expected_len,
                    "{cf:?} key of {} bytes",
                    on_disk_key.len()
                );
                assert!(len <= HistorySchema::V2.max_key_len(cf, on_disk_key.len()));
                assert_eq!(
                    HistorySchema::V2.decode_key(cf, key),
                    Some((on_disk_key.clone(), block))
                );
                let (identity, split_block) = HistorySchema::V2
                    .split_key(cf, key)
                    .expect("a layout 2 key");
                assert_eq!((identity, split_block), (&key[..len - 4], block));
                // The extractor gives the identity, on the key and on the identity alike.
                let (_, prefix, in_domain) = HistorySchema::V2.prefix_extractor(cf);
                assert!(in_domain(key));
                assert_eq!(prefix(key), identity);
                assert!(!in_domain(identity), "a bare identity is out of the domain");
                assert_eq!(prefix(identity), identity);
            }
        }
        // The longest keys: a 64-nibble path with the leaf flag.
        let longest = paths().pop().expect("a path");
        assert_eq!(
            HistorySchema::V2
                .encode_key(HistoryCf::AccountTrie, &longest, 1)
                .map(|key| key.len())
                .ok(),
            Some(37)
        );
        assert_eq!(
            HistorySchema::V2
                .encode_key(HistoryCf::StorageTrie, &storage(&[3; 32], &longest), 1)
                .map(|key| key.len())
                .ok(),
            Some(69)
        );
    }

    /// Layout 2 SHALL refuse every on-disk key not in its column family's shape, and every
    /// block past `u32::MAX`, cleanly.
    #[test]
    fn layout_2_refuses_other_shapes_and_blocks_past_u32() {
        let hash = [0x12u8; 32];
        let refused: Vec<(HistoryCf, Vec<u8>)> = vec![
            (HistoryCf::AccountFlat, Vec::new()),
            (HistoryCf::AccountFlat, leaf(&hash)[..64].to_vec()),
            (HistoryCf::AccountFlat, {
                let mut key = leaf(&hash);
                key[3] = 0x10;
                key
            }),
            (HistoryCf::AccountFlat, {
                let mut key = leaf(&hash);
                key.push(0);
                key
            }),
            (HistoryCf::StorageFlat, leaf(&hash)),
            (HistoryCf::StorageFlat, storage(&hash, &leaf(&hash)[..64])),
            (HistoryCf::StorageFlat, {
                let mut key = storage(&hash, &leaf(&hash));
                key[65] = 0x10;
                key
            }),
            (HistoryCf::AccountTrie, vec![0x11]),
            (HistoryCf::AccountTrie, vec![0x01, 0x10, 0x02]),
            (HistoryCf::AccountTrie, vec![0x03; 65]),
            (HistoryCf::AccountTrie, vec![0x01, 0x10, 0x10]),
            (HistoryCf::StorageTrie, vec![0x01, 0x02]),
            (HistoryCf::StorageTrie, storage(&hash, &[0x03; 65])),
            (HistoryCf::StorageTrie, {
                let mut key = storage(&hash, &[0x01]);
                key[64] = 0x01;
                key
            }),
        ];
        let mut buffer = [0u8; MAX_HISTORY_KEY_LEN];
        for (cf, key) in refused {
            assert!(
                HistorySchema::V2
                    .write_key(cf, &mut buffer, &key, 1)
                    .is_err(),
                "{cf:?} key {key:?}"
            );
        }
        let account = leaf(&hash);
        assert!(
            HistorySchema::V2
                .write_key(
                    HistoryCf::AccountFlat,
                    &mut buffer,
                    &account,
                    u64::from(u32::MAX) + 1
                )
                .is_err()
        );
        assert_eq!(HistorySchema::V2.max_block(), u64::from(u32::MAX));
        assert_eq!(HistorySchema::V1.max_block(), u64::MAX);
        // A key whose odd path's padding is not zero, or whose length disagrees with its
        // head, names no on-disk key.
        let mut key = HistorySchema::V2
            .encode_key(HistoryCf::AccountTrie, &[0x01], 9)
            .expect("a path");
        assert_eq!(
            HistorySchema::V2.decode_key(HistoryCf::AccountTrie, &key),
            Some((vec![0x01], 9))
        );
        key[1] |= 0x01;
        assert_eq!(
            HistorySchema::V2.decode_key(HistoryCf::AccountTrie, &key),
            None
        );
        key.pop();
        assert_eq!(
            HistorySchema::V2.split_key(HistoryCf::AccountTrie, &key),
            None
        );
        assert_eq!(
            HistorySchema::V2.split_key(HistoryCf::AccountTrie, &[0x41, 0, 0, 0, 0]),
            None
        );
    }

    /// Layout 2's entries of one on-disk key SHALL sort together and by block, and no key of
    /// one on-disk key SHALL fall between two of another's or start with another's identity,
    /// in every column family: checked over every pair of the shapes above, at both ends of
    /// the block range.
    #[test]
    fn layout_2_entries_of_distinct_keys_never_interleave() {
        let keys = v2_keys();
        for (cf, a) in &keys {
            for (other_cf, b) in &keys {
                if cf != other_cf || a == b {
                    continue;
                }
                let encode = |key: &[u8], block| {
                    HistorySchema::V2
                        .encode_key(*cf, key, block)
                        .expect("a shape the layout holds")
                };
                let (a_low, a_high) = (encode(a, 0), encode(a, u64::from(u32::MAX)));
                let a_identity = &a_low[..a_low.len() - 4];
                for block in [0, 7, u64::from(u32::MAX)] {
                    let b_key = encode(b, block);
                    assert!(
                        b_key < a_low || b_key > a_high,
                        "{cf:?}: an entry of {b:?} falls among those of {a:?}"
                    );
                    assert!(!b_key.starts_with(a_identity));
                }
            }
            let ordering = HistorySchema::V2
                .encode_key(*cf, a, 5)
                .ok()
                .cmp(&HistorySchema::V2.encode_key(*cf, a, 6).ok());
            assert_eq!(ordering, std::cmp::Ordering::Less);
        }
    }

    /// Layout 1 SHALL key, split and decode exactly as before, its extractor kept, and refuse
    /// an on-disk key holding the separator.
    #[test]
    fn layout_1_is_the_original_layout() {
        let mut buffer = [0u8; MAX_HISTORY_KEY_LEN];
        for cf in [
            HistoryCf::AccountFlat,
            HistoryCf::StorageFlat,
            HistoryCf::AccountTrie,
            HistoryCf::StorageTrie,
        ] {
            let on_disk_key = [0x01, 0x10, 0x11, 0x05];
            let len = HistorySchema::V1
                .write_key(cf, &mut buffer, &on_disk_key, 0x0102_0304_0506_0708)
                .expect("a key without the separator");
            assert_eq!(
                &buffer[..len],
                encode_history_key(&on_disk_key, 0x0102_0304_0506_0708)
            );
            assert_eq!(
                HistorySchema::V1.split_key(cf, &buffer[..len]),
                Some((&buffer[..=on_disk_key.len()], 0x0102_0304_0506_0708))
            );
            assert_eq!(
                HistorySchema::V1.decode_key(cf, &buffer[..len]),
                Some((on_disk_key.to_vec(), 0x0102_0304_0506_0708))
            );
            let (name, prefix, in_domain) = HistorySchema::V1.prefix_extractor(cf);
            assert_eq!(name, "history_key_prefix");
            assert_eq!(prefix(&buffer[..len]), history_key_prefix(&buffer[..len]));
            assert!(in_domain(&buffer[..len]));
            assert!(
                HistorySchema::V1
                    .write_key(cf, &mut buffer, &[0x01, HISTORY_KEY_SEPARATOR], 1)
                    .is_err()
            );
        }
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            assert_eq!(HistorySchema::from_version(schema.version()), Some(schema));
        }
        assert_eq!(HistorySchema::from_version(0), None);
        assert_eq!(HistorySchema::from_version(3), None);
        assert_eq!(HistorySchema::CURRENT, HistorySchema::V2);
    }

    proptest! {
        /// Any account or storage flat key, from any hashes, SHALL round-trip through layout
        /// 2 and keep the order of the main store's flat tables.
        #[test]
        fn layout_2_flat_keys_round_trip_and_keep_the_flat_order(
            a in any::<[u8; 32]>(),
            b in any::<[u8; 32]>(),
            slot_a in any::<[u8; 32]>(),
            slot_b in any::<[u8; 32]>(),
            block in 0..=u64::from(u32::MAX),
        ) {
            for (cf, key_a, key_b) in [
                (HistoryCf::AccountFlat, leaf(&a), leaf(&b)),
                (HistoryCf::StorageFlat, storage(&a, &leaf(&slot_a)), storage(&b, &leaf(&slot_b))),
            ] {
                let encoded_a = HistorySchema::V2.encode_key(cf, &key_a, block).unwrap();
                let encoded_b = HistorySchema::V2.encode_key(cf, &key_b, block).unwrap();
                prop_assert_eq!(
                    HistorySchema::V2.decode_key(cf, &encoded_a),
                    Some((key_a.clone(), block))
                );
                prop_assert_eq!(encoded_a.cmp(&encoded_b), key_a.cmp(&key_b));
            }
        }

        /// Any byte string SHALL either be a layout 2 key the extractor maps to its
        /// identity, or lie outside the extractor's domain; the extractor never panics.
        #[test]
        fn layout_2_extractors_take_any_bytes(
            bytes in proptest::collection::vec(any::<u8>(), 0..=80),
        ) {
            for cf in [
                HistoryCf::AccountFlat,
                HistoryCf::StorageFlat,
                HistoryCf::AccountTrie,
                HistoryCf::StorageTrie,
            ] {
                let (_, prefix, in_domain) = HistorySchema::V2.prefix_extractor(cf);
                let transformed = prefix(&bytes);
                prop_assert!(bytes.starts_with(transformed));
                prop_assert_eq!(prefix(transformed), transformed);
                if in_domain(&bytes) {
                    prop_assert_eq!(transformed.len() + 4, bytes.len());
                } else {
                    prop_assert_eq!(transformed, bytes.as_slice());
                }
            }
        }
    }

    #[test]
    fn written_history_value_matches_the_encoded_one() {
        let mut buffer = vec![0xAA; 700];
        for previous in [None, Some(vec![]), Some(vec![0x00]), Some(vec![0xff; 600])] {
            write_history_value(&mut buffer, previous.as_deref());
            assert_eq!(buffer, encode_history_value(previous.as_deref()));
        }
    }

    #[test]
    fn history_value_round_trips() {
        assert_eq!(
            decode_history_value(&encode_history_value(None)).ok(),
            Some(None)
        );
        for value in [vec![], vec![0x00], vec![0x01, 0x02], vec![0xff; 600]] {
            assert_eq!(
                decode_history_value(&encode_history_value(Some(&value))).ok(),
                Some(Some(value))
            );
        }
        assert!(decode_history_value(&[]).is_err());
        assert!(decode_history_value(&[0x00, 0x01]).is_err());
        assert!(decode_history_value(&[0x02]).is_err());
    }

    const ALL_CFS: [HistoryCf; 4] = [
        HistoryCf::AccountFlat,
        HistoryCf::StorageFlat,
        HistoryCf::AccountTrie,
        HistoryCf::StorageTrie,
    ];

    /// Accounts of every kind the compact layout tells apart: each kind of storage root and of
    /// code hash, with nonces and balances on both sides of RLP's integer length boundaries.
    fn accounts() -> Vec<AccountState> {
        let roots = [
            *EMPTY_TRIE_HASH,
            UNCOMPUTED_STORAGE_ROOT,
            H256::repeat_byte(0x5a),
        ];
        let code_hashes = [*EMPTY_KECCAK_HASH, H256::repeat_byte(0xc0)];
        let nonces = [0, 1, 127, 128, 255, 256, u64::MAX];
        let balances = [
            U256::zero(),
            U256::one(),
            U256::from(127),
            U256::from(128),
            U256::from(u64::MAX),
            U256::MAX,
        ];
        let mut accounts = Vec::new();
        for storage_root in roots {
            for code_hash in code_hashes {
                for nonce in nonces {
                    for balance in balances {
                        accounts.push(AccountState {
                            nonce,
                            balance,
                            storage_root,
                            code_hash,
                        });
                    }
                }
            }
        }
        accounts
    }

    /// The history value of `previous` in `cf`, written into a fresh buffer.
    fn written(cf: HistoryCf, previous: Option<&[u8]>) -> Vec<u8> {
        let mut buffer = Vec::new();
        write_history_value_for(cf, &mut buffer, previous);
        buffer
    }

    /// Every kind of account SHALL be written in the compact layout, with the flags and length
    /// the layout gives, shorter than `0x01 || rlp`, and read back as its canonical RLP; an
    /// uncomputed storage root SHALL stay the zero hash, never the empty trie's root. Every
    /// other column family SHALL keep the value as it is, and a created key SHALL be `0x00`.
    #[test]
    fn compact_account_values_round_trip_every_kind_of_account() {
        for account in accounts() {
            let raw = account.encode_to_vec();
            let compact = written(HistoryCf::AccountFlat, Some(&raw));
            let explicit_root = account.storage_root != *EMPTY_TRIE_HASH
                && account.storage_root != UNCOMPUTED_STORAGE_ROOT;
            let explicit_code_hash = account.code_hash != *EMPTY_KECCAK_HASH;
            let root_bits = if account.storage_root == *EMPTY_TRIE_HASH {
                0b00
            } else if account.storage_root == UNCOMPUTED_STORAGE_ROOT {
                0b01
            } else {
                0b10
            };
            let flags = root_bits | if explicit_code_hash { 0b100 } else { 0 };
            assert_eq!(compact.first(), Some(&0x02), "{account:?}");
            assert_eq!(compact.get(1), Some(&flags), "{account:?}");
            assert_eq!(
                compact.len(),
                2 + account.nonce.length()
                    + account.balance.length()
                    + 32 * usize::from(explicit_root)
                    + 32 * usize::from(explicit_code_hash),
                "{account:?}"
            );
            assert!(compact.len() < 1 + raw.len(), "{account:?}");
            let decoded = decode_history_value_for(HistoryCf::AccountFlat, &compact)
                .expect("a compact account")
                .expect("a previous value");
            assert_eq!(decoded, raw, "{account:?}");
            assert_eq!(
                AccountState::decode(&decoded)
                    .ok()
                    .map(|read| read.storage_root),
                Some(account.storage_root)
            );
            for cf in &ALL_CFS[1..] {
                let verbatim = written(*cf, Some(&raw));
                assert_eq!(verbatim, encode_history_value(Some(&raw)), "{cf:?}");
                assert_eq!(
                    decode_history_value_for(*cf, &verbatim).ok(),
                    Some(Some(raw.clone()))
                );
            }
        }
        for cf in ALL_CFS {
            assert_eq!(written(cf, None), vec![0x00]);
            assert_eq!(decode_history_value_for(cf, &[0x00]).ok(), Some(None));
        }
    }

    /// The compact layout's savings on the two usual shapes: an externally owned account
    /// (empty storage, empty code) and a contract with storage and code.
    #[test]
    fn compact_account_values_take_the_bytes_the_layout_gives() {
        let externally_owned = AccountState {
            nonce: 9,
            balance: U256::from(10u64.pow(18)),
            ..AccountState::default()
        };
        let contract = AccountState {
            nonce: 1,
            balance: U256::zero(),
            storage_root: H256::repeat_byte(0x11),
            code_hash: H256::repeat_byte(0x22),
        };
        for (account, verbatim_len, compact_len) in [(externally_owned, 79, 12), (contract, 71, 68)]
        {
            let raw = account.encode_to_vec();
            assert_eq!(encode_history_value(Some(&raw)).len(), verbatim_len);
            assert_eq!(
                written(HistoryCf::AccountFlat, Some(&raw)).len(),
                compact_len
            );
        }
    }

    /// An account in a non-canonical encoding, and any value that is no account, SHALL be
    /// written as it is and read back byte for byte.
    #[test]
    fn non_canonical_account_values_stay_verbatim() {
        let account = AccountState {
            nonce: 5,
            balance: U256::from(1000),
            ..AccountState::default()
        };
        let canonical = account.encode_to_vec();
        // The same fields under a list header in its long form for a short payload.
        let payload = canonical.get(2..).expect("a long list").to_vec();
        let mut long_header = vec![0xf9, 0x00, u8::try_from(payload.len()).expect("short")];
        long_header.extend_from_slice(&payload);
        // The nonce as a one-byte string instead of the byte itself.
        let fields = |nonce: &[u8]| {
            let mut payload = nonce.to_vec();
            payload.push(0x82);
            payload.extend_from_slice(&1000u16.to_be_bytes());
            payload.push(0xa0);
            payload.extend_from_slice(EMPTY_TRIE_HASH.as_bytes());
            payload.push(0xa0);
            payload.extend_from_slice(EMPTY_KECCAK_HASH.as_bytes());
            let mut list = vec![0xf8, u8::try_from(payload.len()).expect("short")];
            list.extend_from_slice(&payload);
            list
        };
        assert_eq!(fields(&[0x05]), canonical);
        let mut trailing = canonical.clone();
        trailing.push(0x00);
        let values = [
            long_header,
            fields(&[0x81, 0x05]),
            fields(&[0x82, 0x00, 0x05]),
            trailing,
            canonical[..canonical.len() - 1].to_vec(),
            Vec::new(),
            vec![0xa0, 3],
            vec![0xc0],
            vec![0xff; 600],
        ];
        for raw in values {
            let value = written(HistoryCf::AccountFlat, Some(&raw));
            assert_eq!(value, encode_history_value(Some(&raw)), "{raw:?}");
            assert_eq!(
                decode_history_value_for(HistoryCf::AccountFlat, &value).ok(),
                Some(Some(raw.clone()))
            );
        }
    }

    /// A compact account SHALL be refused outside the account flat history, and with reserved
    /// flags, storage root bits `0b11`, a non-canonical or missing nonce or balance, a root or
    /// code hash held explicitly that its flags name without bytes, or bytes missing or past
    /// its end.
    #[test]
    fn malformed_compact_account_values_are_refused() {
        let contract = AccountState {
            nonce: 300,
            balance: U256::from(77),
            storage_root: H256::repeat_byte(0x11),
            code_hash: H256::repeat_byte(0x22),
        };
        let valid = written(HistoryCf::AccountFlat, Some(&contract.encode_to_vec()));
        assert!(validate_history_value_for(HistoryCf::AccountFlat, &valid).is_ok());
        for cf in &ALL_CFS[1..] {
            assert!(decode_history_value_for(*cf, &valid).is_err(), "{cf:?}");
            assert!(validate_history_value_for(*cf, &valid).is_err(), "{cf:?}");
        }
        for length in 0..valid.len() {
            assert!(
                decode_history_value_for(HistoryCf::AccountFlat, &valid[..length]).is_err(),
                "cut to {length} bytes"
            );
            assert!(
                validate_history_value_for(HistoryCf::AccountFlat, &valid[..length]).is_err(),
                "cut to {length} bytes"
            );
        }
        let mut trailing = valid.clone();
        trailing.push(0x00);
        let flagged = |flags: u8, rest: &[u8]| {
            let mut value = vec![0x02, flags];
            value.extend_from_slice(rest);
            value
        };
        let mut refused = vec![trailing, flagged(0b11, &[0x80, 0x80])];
        for bit in 3..8 {
            refused.push(flagged(1 << bit, &[0x80, 0x80]));
        }
        for integers in [
            &[0x81, 0x05, 0x80][..],
            &[0x82, 0x00, 0x05, 0x80],
            &[0x00, 0x80],
            &[0x80, 0x81, 0x05],
            &[0x80, 0x82, 0x00, 0x05],
            &[0x80, 0x00],
            &[0xc0, 0x80],
            &[0x80, 0xc0],
            &[0x80],
            &[0x89, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0x80],
        ] {
            refused.push(flagged(0b000, integers));
        }
        for (flags, hash) in [
            (0b010, *EMPTY_TRIE_HASH),
            (0b010, UNCOMPUTED_STORAGE_ROOT),
            (0b100, *EMPTY_KECCAK_HASH),
        ] {
            let mut rest = vec![0x80, 0x80];
            rest.extend_from_slice(hash.as_bytes());
            refused.push(flagged(flags, &rest));
        }
        for value in refused {
            assert!(
                decode_history_value_for(HistoryCf::AccountFlat, &value).is_err(),
                "{value:?}"
            );
            assert!(
                validate_history_value_for(HistoryCf::AccountFlat, &value).is_err(),
                "{value:?}"
            );
        }
    }

    /// One buffer SHALL serve compact, verbatim and created values in turn, each replacing
    /// what the one before left.
    #[test]
    fn one_buffer_serves_every_kind_of_history_value() {
        let raw = AccountState::default().encode_to_vec();
        let mut buffer = vec![0xAA; 700];
        let cases: [(HistoryCf, Option<&[u8]>); 5] = [
            (HistoryCf::AccountFlat, Some(&raw)),
            (HistoryCf::AccountFlat, Some(&[0xa0, 3])),
            (HistoryCf::AccountFlat, Some(&raw)),
            (HistoryCf::AccountFlat, None),
            (HistoryCf::StorageTrie, Some(&raw)),
        ];
        for (cf, previous) in cases {
            write_history_value_for(cf, &mut buffer, previous);
            assert_eq!(buffer, written(cf, previous));
            assert_eq!(
                decode_history_value_for(cf, &buffer).ok(),
                Some(previous.map(<[u8]>::to_vec))
            );
        }
    }

    proptest! {
        /// Any account SHALL round-trip through the compact layout.
        #[test]
        fn any_account_round_trips_through_the_compact_layout(
            nonce in any::<u64>(),
            balance in any::<[u8; 32]>(),
            root_kind in 0u8..3,
            root in any::<[u8; 32]>(),
            explicit_code_hash in any::<bool>(),
            code_hash in any::<[u8; 32]>(),
        ) {
            let account = AccountState {
                nonce,
                balance: U256::from_big_endian(&balance),
                storage_root: match root_kind {
                    0 => *EMPTY_TRIE_HASH,
                    1 => UNCOMPUTED_STORAGE_ROOT,
                    _ => H256(root),
                },
                code_hash: if explicit_code_hash { H256(code_hash) } else { *EMPTY_KECCAK_HASH },
            };
            let raw = account.encode_to_vec();
            let value = written(HistoryCf::AccountFlat, Some(&raw));
            prop_assert_eq!(value.first(), Some(&0x02));
            prop_assert!(validate_history_value_for(HistoryCf::AccountFlat, &value).is_ok());
            prop_assert_eq!(
                decode_history_value_for(HistoryCf::AccountFlat, &value).ok(),
                Some(Some(raw))
            );
        }

        /// Validating any value of any column family SHALL accept exactly what decoding it
        /// reads.
        #[test]
        fn validation_accepts_exactly_what_decoding_reads(
            tag in 0u8..4,
            bytes in proptest::collection::vec(any::<u8>(), 0..=80),
        ) {
            let mut value = vec![tag];
            value.extend_from_slice(&bytes);
            for cf in ALL_CFS {
                prop_assert_eq!(
                    validate_history_value_for(cf, &value).is_ok(),
                    decode_history_value_for(cf, &value).is_ok(),
                    "{:?} {:?}", cf, value
                );
            }
        }

        /// Any bytes after the compact tag SHALL be refused or read as an account whose
        /// compact value is exactly those bytes: one layout per account.
        #[test]
        fn compact_account_decoding_takes_any_bytes(
            bytes in proptest::collection::vec(any::<u8>(), 0..=120),
        ) {
            let mut value = vec![0x02];
            value.extend_from_slice(&bytes);
            if let Ok(Some(raw)) = decode_history_value_for(HistoryCf::AccountFlat, &value) {
                prop_assert_eq!(written(HistoryCf::AccountFlat, Some(&raw)), value);
            }
        }
    }
}
