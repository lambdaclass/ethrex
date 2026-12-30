//! Pages of an EthrexDB v6 state file as columns.
//!
//! A leaf page holds keys, values and trie hashes of many entries, with a directory, padding and a
//! checksum. Everything that follows from the rest is left out and made again: the checksum, the
//! page's own number, offsets, lengths of parts and padding. The rest is sorted by kind.
//!
//! This knows the layout only to make objects smaller. A page that it does not understand
//! completely is kept as it is, so a change of the layout cannot damage a snapshot.
use super::{
    columns::{Reader, put_varint, varint_len},
    slots::{SlotHash, SlotIndex},
};
use ethrexdb::{PAGE_SIZE, page::page_crc32c};

macro_rules! columns {
    ($($name:ident)*) => {
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        #[derive(Clone, Copy)]
        #[repr(usize)]
        enum Column { $($name),* }
        const NAMES: &[&str] = &[$(stringify!($name)),*];
    };
}

// The order is part of the format.
columns! {
    PageKind PageHead Prefix Owner EntryKind EntryAux AccountKeyFirst AccountKey SlotKeyFirst SlotKey
    AnchorKey AccountHead Nonce BalanceLen Balance StorageRoot CodeHash Generation ValueLen
    TrailingZeros Value8 Value19 Value20 Value31 Value32 AnchorFrame AnchorHash AnchorLeaf RawPage
    IsCommonSlot CommonSlot0 CommonSlot1 CommonSlot2 CommonSlot3
    IsApart
}
use Column::*;

/// Columns of a chunk with everything in one object.
pub(super) const COLUMNS: usize = IsApart as usize;
/// Columns of a chunk whose Merkle hashes are in an object of their own.
pub(super) const COLUMNS_WITHOUT_HASHES: usize = NAMES.len();
/// Columns of that other object: [`AnchorHash`], [`AnchorLeaf`] and [`StorageRoot`].
pub(super) const HASH_COLUMNS: usize = 3;

/// Place of a column that follows from accounts and slots among the [`HASH_COLUMNS`].
fn hash_column(column: Column) -> Option<usize> {
    match column {
        AnchorHash => Some(0),
        AnchorLeaf => Some(1),
        StorageRoot => Some(2),
        _ => None,
    }
}

/// An entry of a leaf: the page's place in its chunk, and the entry's place on the page.
pub(crate) type Entry = (u16, u16);

/// Hashes do not compress, so the fastest level is enough for columns full of them.
pub(super) fn level(column: usize, level: i32) -> i32 {
    let hashes = [
        Owner,
        AccountKey,
        SlotKey,
        StorageRoot,
        AnchorHash,
        AnchorLeaf,
    ];
    match hashes.iter().any(|hash| *hash as usize == column) {
        true => level.min(1),
        false => level,
    }
}

const ZERO: u8 = 0;
const RAW: u8 = 1;
const LEAF: u8 = 2;

const HEADER: usize = 64;
/// Page kind of a compressed leaf in the page header.
const LEAF_KIND: u8 = 6;
/// Number of owners that marks a page with slots of one contract in fixed-width columns.
const COLUMNAR: usize = 255;
/// An entry's kind byte holds its tag and these flags.
const TAG: u8 = 0x07;
const ACCOUNT: u8 = 1;
const SLOT: u8 = 3;
const STATE_ANCHOR: u8 = 4;
const STORAGE_ANCHOR: u8 = 5;
const SHARED_OWNER: u8 = 0x08;
const FIRST_GENERATION: u8 = 0x10;
const OTHER_GENERATION: u8 = 0x20;
const TRIMMED: u8 = 0x40;
/// Nibbles in the hash of an account.
const ACCOUNT_NIBBLES: usize = 64;
/// Shorter remains of a slot hash are not worth a reference of four bytes.
const MIN_REFERENCED: usize = 8;

fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
    let bytes = bytes.get(at..)?.first_chunk()?;
    Some(u16::from_le_bytes(*bytes).into())
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn checksum(page: &[u8]) -> Option<[u8; 4]> {
    let page: &[u8; PAGE_SIZE] = page.try_into().ok()?;
    Some(page_crc32c(page, 8).to_le_bytes())
}

fn value_column(len: usize) -> Column {
    match len {
        0..=8 => Value8,
        9..=19 => Value19,
        20 => Value20,
        21..=31 => Value31,
        _ => Value32,
    }
}

fn nibble(bytes: &[u8], at: usize) -> Option<u8> {
    let byte = bytes.get(at / 2)?;
    Some(if at.is_multiple_of(2) {
        byte >> 4
    } else {
        byte & 15
    })
}

/// Bytes at the start of a slot's key that belong to its account. The first `known` nibbles of the
/// key, which has 128, are in the page's prefix or come from a shared owner.
fn owner_part(known: usize) -> usize {
    ACCOUNT_NIBBLES.saturating_sub(known).div_ceil(2)
}

/// The whole slot hash of a key whose first `known` nibbles are in `prefix` and the others in
/// `key`. An odd number shifts the key by half a byte.
fn slot_hash(known: usize, prefix: &[u8], key: &[u8]) -> Option<SlotHash> {
    let mut hash = [0; 32];
    if known.is_multiple_of(2) {
        let (start, end) = hash.split_at_mut((known / 2).saturating_sub(32));
        if !start.is_empty() {
            start.copy_from_slice(prefix.get(32..32 + start.len())?);
        }
        end.copy_from_slice(key.get(owner_part(known)..)?.get(..end.len())?);
    } else {
        for (index, byte) in hash.iter_mut().enumerate() {
            for half in 0..2 {
                let at = ACCOUNT_NIBBLES + index * 2 + half;
                let nibble = match at.checked_sub(known) {
                    Some(at) => nibble(key, at)?,
                    None => nibble(prefix, at)?,
                };
                *byte = *byte << 4 | nibble;
            }
        }
    }
    Some(hash)
}

/// The opposite of [`slot_hash`]: append the part of the key after the account.
fn push_slot_key(out: &mut Vec<u8>, known: usize, len: usize, hash: &SlotHash) -> Option<()> {
    if known.is_multiple_of(2) {
        out.extend_from_slice(&hash[(known / 2).saturating_sub(32)..]);
        return Some(());
    }
    for index in owner_part(known)..len {
        let at = (index * 2 + known).checked_sub(ACCOUNT_NIBBLES)?;
        let low = nibble(hash, at + 1).unwrap_or(0);
        out.push(nibble(hash, at)? << 4 | low);
    }
    Some(())
}

/// The part of an entry of a leaf after its key, as it is on the page. `None` for a page of slots in
/// columns, and for a damaged one.
pub(crate) fn raw_value(page: &[u8; PAGE_SIZE], entry: usize) -> Option<std::ops::Range<usize>> {
    let (layout, directory) = directory(page)?;
    let at = directory + entry * 4;
    let start = u16_at(page, at)?;
    let end = match entry {
        0 => PAGE_SIZE,
        _ => u16_at(page, at - 4)?,
    };
    let (_, key_len) = layout.key(*page.get(at + 3)?, *page.get(at + 2)?)?;
    let value = start + key_len..end;
    (entry < layout.entries && page.get(value.clone()).is_some()).then_some(value)
}

fn directory(page: &[u8; PAGE_SIZE]) -> Option<(Layout, usize)> {
    let mut layout = Layout {
        prefix_nibbles: page[7].into(),
        entries: u16_at(page, 12)?,
        owners: 0,
    };
    layout.owners = (*page.get(layout.prefix_end())?).into();
    if page[4] != LEAF_KIND || layout.is_columnar() || layout.prefix_nibbles > 128 {
        return None;
    }
    let directory = layout.directory();
    Some((layout, directory))
}

/// Where the storage root is in the value of an account as [`raw_value`] gives it, if it has one.
pub(crate) fn storage_root(value: &[u8], kind: u8) -> Option<std::ops::Range<usize>> {
    let skip = match kind & (FIRST_GENERATION | OTHER_GENERATION) {
        FIRST_GENERATION => 0,
        OTHER_GENERATION => varint_len(value)?,
        // As a number of fixed length. `split` keeps such pages as they are.
        0 => 8,
        _ => return None,
    };
    let &[flags, nonce, balance] = value.get(skip..)?.first_chunk()?;
    let start = skip + 3 + usize::from(nonce) + usize::from(balance);
    (flags & 1 == 1 && value.len() >= start + 32).then(|| start..start + 32)
}

/// The kind byte of an entry.
pub(crate) fn kind(page: &[u8; PAGE_SIZE], entry: usize) -> Option<u8> {
    let (_, directory) = directory(page)?;
    page.get(directory + entry * 4 + 3).copied()
}

/// Make the checksum of a page right again.
pub(crate) fn seal(page: &mut [u8; PAGE_SIZE]) {
    let sum = page_crc32c(page, 8).to_le_bytes();
    page[8..12].copy_from_slice(&sum);
}

/// What both directions know about a leaf from its first bytes.
struct Layout {
    prefix_nibbles: usize,
    entries: usize,
    owners: usize,
}

impl Layout {
    fn prefix_end(&self) -> usize {
        HEADER + self.prefix_nibbles.div_ceil(2)
    }

    fn is_columnar(&self) -> bool {
        self.owners == COLUMNAR && self.prefix_nibbles > 60
    }

    /// Bytes of each entry in the table of shared owners.
    fn owner_len(&self) -> usize {
        match self.prefix_nibbles {
            0..=60 => (ACCOUNT_NIBBLES - self.prefix_nibbles).div_ceil(2),
            _ => 0,
        }
    }

    /// Bytes of a slot suffix on a columnar page.
    fn columnar_key_len(&self) -> Option<usize> {
        let whole = self.prefix_nibbles >= ACCOUNT_NIBBLES && self.prefix_nibbles <= 126;
        (whole && self.prefix_nibbles.is_multiple_of(2) && self.entries >= 2)
            .then(|| 64 - self.prefix_nibbles / 2)
    }

    fn directory(&self) -> usize {
        self.prefix_end() + 1 + self.owners * self.owner_len()
    }

    /// Key nibbles of a slot that are not in its cell, and the length of the key in the cell.
    fn key(&self, kind: u8, aux: u8) -> Option<(usize, usize)> {
        let shared = kind & SHARED_OWNER != 0;
        let known = if shared {
            ACCOUNT_NIBBLES
        } else {
            self.prefix_nibbles
        };
        let nibbles = match kind & TAG {
            ACCOUNT => ACCOUNT_NIBBLES.checked_sub(known)?,
            SLOT => 128usize.checked_sub(known)?,
            // An owner is only shared by accounts and slots.
            _ if shared => return None,
            _ => aux.into(),
        };
        Some((known, nibbles.div_ceil(2)))
    }
}

// ------------------------------------------------------------------------------- page to columns

/// Says of the page with this number, which has this many entries with hashes, whether all of them
/// follow from accounts and slots, so that they can be in an object of their own.
pub(crate) type CanBeApart<'a> = &'a (dyn Fn(u64, usize) -> bool + Sync);

struct Splitter<'a> {
    columns: Vec<Vec<u8>>,
    slots: &'a SlotIndex,
    /// The hashes that are not among the columns.
    hashes: Vec<Vec<u8>>,
    can_be_apart: Option<CanBeApart<'a>>,
    /// Whether the hashes of the current page are kept apart.
    apart: bool,
}

/// Number of the anchors on a page, and of the accounts with a storage root.
fn entries_with_hashes(page: &[u8]) -> Option<usize> {
    let page = page.try_into().ok()?;
    let (layout, directory) = directory(page)?;
    let entries = page.get(directory..directory + layout.entries * 4)?;
    let mut count = 0;
    for (index, entry) in entries.as_chunks::<4>().0.iter().enumerate() {
        count += match entry[3] & TAG {
            ACCOUNT => {
                let value = raw_value(page, index)?;
                usize::from(storage_root(&page[value], entry[3]).is_some())
            }
            SLOT => 0,
            _ => 1,
        };
    }
    Some(count)
}

impl Splitter<'_> {
    fn add(&mut self, column: Column, bytes: &[u8]) {
        match hash_column(column) {
            Some(index) if self.apart => self.hashes[index].extend_from_slice(bytes),
            _ => self.columns[column as usize].extend_from_slice(bytes),
        }
    }

    /// Sorted keys differ little in their first byte. Store its distance to the one before.
    fn key(&mut self, first: Column, rest: Column, key: &[u8], last: &mut u8) {
        if let Some((byte, others)) = key.split_first() {
            self.add(first, &[byte.wrapping_sub(*last)]);
            *last = *byte;
            self.add(rest, others);
        }
    }

    fn slot_key(&mut self, known: usize, prefix: &[u8], key: &[u8], last: &mut u8) -> Option<()> {
        let owner = owner_part(known);
        let common = match key.len().checked_sub(owner)? >= MIN_REFERENCED {
            true => self.slots.find(&slot_hash(known, prefix, key)?),
            false => None,
        };
        let Some(place) = common else {
            self.add(IsCommonSlot, &[0]);
            self.key(SlotKeyFirst, SlotKey, key, last);
            return Some(());
        };
        self.add(IsCommonSlot, &[1]);
        self.add(Owner, &key[..owner]);
        *last = key[0];
        let place = place.to_le_bytes();
        for (column, byte) in [CommonSlot0, CommonSlot1, CommonSlot2, CommonSlot3]
            .into_iter()
            .zip(place)
        {
            self.add(column, &[byte]);
        }
        Some(())
    }

    /// Take a generation off the front of a value, unless the entry says that it is the first.
    fn generation<'v>(&mut self, kind: u8, value: &'v [u8]) -> Option<&'v [u8]> {
        match kind & (FIRST_GENERATION | OTHER_GENERATION) {
            FIRST_GENERATION => Some(value),
            OTHER_GENERATION => {
                let (generation, rest) = value.split_at(varint_len(value)?);
                self.add(Generation, generation);
                Some(rest)
            }
            _ => None,
        }
    }

    fn leaf(&mut self, page: &[u8], number: u64, last_prefix: &mut Vec<u8>) -> Option<()> {
        let known = page.len() == PAGE_SIZE
            && page[..4] == *b"EDP1"
            && page[4..7] == [LEAF_KIND, 1, 0]
            && u64_at(page, 24)? == number
            && page[8..12] == checksum(page)?
            && page[18..24]
                .iter()
                .chain(&page[40..HEADER])
                .all(|byte| *byte == 0);
        if !known {
            return None;
        }
        let mut layout = Layout {
            prefix_nibbles: page[7].into(),
            entries: u16_at(page, 12)?,
            owners: 0,
        };
        let (low, high) = (u16_at(page, 14)?, u16_at(page, 16)?);
        let end = layout.prefix_end();
        layout.owners = (*page.get(end)?).into();
        if page.get(low..high)?.iter().any(|byte| *byte != 0) || layout.prefix_nibbles > 128 {
            return None;
        }
        self.add(PageHead, &[page[7]]);
        put_varint(&mut self.columns[PageHead as usize], layout.entries as u64);
        self.add(PageHead, &[page[end]]);
        put_varint(&mut self.columns[Generation as usize], u64_at(page, 32)?);
        let prefix = &page[HEADER..end];
        let same = prefix.iter().zip(&*last_prefix).take_while(|(a, b)| a == b);
        let same = same.count();
        self.add(Prefix, &[same as u8]);
        self.add(Prefix, &prefix[same..]);
        *last_prefix = prefix.to_vec();
        match layout.is_columnar() {
            true => self.columnar(page, &layout, low, high),
            false => {
                if let Some(can_be_apart) = self.can_be_apart {
                    self.apart = can_be_apart(number, entries_with_hashes(page)?);
                    self.add(IsApart, &[self.apart as u8]);
                }
                let done = self.entries(page, &layout, low, high);
                self.apart = false;
                done
            }
        }
    }

    fn columnar(&mut self, page: &[u8], layout: &Layout, low: usize, high: usize) -> Option<()> {
        let (end, count) = (layout.prefix_end(), layout.entries);
        let (prefix, key_len) = (&page[HEADER..end], layout.columnar_key_len()?);
        let flags = *page.get(end + 1)?;
        self.add(PageHead, &[flags]);
        let mut at = end + 2;
        if flags & 0x40 != 0 {
            let len = varint_len(&page[at..])?;
            self.add(Generation, &page[at..at + len]);
            at += len;
        }
        let keys = page.get(at..at + count * key_len)?;
        let mut last = 0;
        for key in keys.chunks_exact(key_len) {
            self.slot_key(layout.prefix_nibbles, prefix, key, &mut last)?;
        }
        at += keys.len();
        let width = usize::from(flags & 0x3f);
        let values = &page[high..];
        if width > 0 {
            self.add(value_column(width), values);
            return (at == low && values.len() == count * width).then_some(());
        }
        let lengths = page.get(at..at + count)?;
        let mut value = 0;
        for (index, meta) in lengths.iter().enumerate() {
            if index > 0 && index.is_multiple_of(32) {
                let mark = u16_at(page, at + count + (index / 32 - 1) * 2)?;
                if mark != value {
                    return None;
                }
            }
            self.add(ValueLen, &[*meta]);
            if meta & 0x80 != 0 {
                self.add(TrailingZeros, &[*values.get(value)?]);
                value += 1;
            }
            let len = usize::from(meta & 0x3f);
            self.add(value_column(len), values.get(value..value + len)?);
            value += len;
        }
        (at + count + (count - 1) / 32 * 2 == low && value == values.len()).then_some(())
    }

    fn entries(&mut self, page: &[u8], layout: &Layout, low: usize, high: usize) -> Option<()> {
        let (end, owner_len) = (layout.prefix_end(), layout.owner_len());
        let (prefix, directory) = (&page[HEADER..end], layout.directory());
        if layout.owners > 0 {
            let owners = page.get(end + 1..directory)?;
            let mut last = 0;
            for owner in owners.chunks_exact(owner_len.max(1)) {
                self.key(AccountKeyFirst, Owner, owner, &mut last);
            }
            if owner_len == 0 {
                return None;
            }
        }
        let (mut last_account, mut last_slot, mut last_owner) = (0, 0, 0);
        let mut cell_end = PAGE_SIZE;
        for entry in page.get(directory..low)?.chunks(4) {
            let &[offset_low, offset_high, aux, kind] = entry else {
                return None;
            };
            let start = u16::from_le_bytes([offset_low, offset_high]).into();
            let cell = page.get(start..cell_end)?;
            cell_end = start;
            self.add(EntryKind, &[kind]);
            let tag = kind & TAG;
            if kind & SHARED_OWNER != 0 {
                self.add(EntryAux, &[aux.wrapping_sub(last_owner)]);
                if aux != last_owner {
                    last_slot = 0;
                }
                last_owner = aux;
            } else if !matches!(tag, ACCOUNT | SLOT) {
                self.add(EntryAux, &[aux]);
            } else if aux != 0 {
                return None;
            }
            let (known, key_len) = layout.key(kind, aux)?;
            let (key, value) = cell.split_at_checked(key_len)?;
            match tag {
                ACCOUNT => {
                    self.key(AccountKeyFirst, AccountKey, key, &mut last_account);
                    let value = self.generation(kind, value)?;
                    self.account(value)?;
                }
                SLOT => {
                    self.slot_key(known, prefix, key, &mut last_slot)?;
                    let mut value = self.generation(kind, value)?;
                    if kind & TRIMMED != 0 {
                        let (zeros, rest) = value.split_first()?;
                        self.add(TrailingZeros, &[*zeros]);
                        value = rest;
                    }
                    if value.len() > 32 {
                        return None;
                    }
                    self.add(ValueLen, &[value.len() as u8]);
                    self.add(value_column(value.len()), value);
                }
                STATE_ANCHOR | STORAGE_ANCHOR => {
                    self.add(AnchorKey, key);
                    let (generation, value) =
                        value.split_at_checked(if tag == STORAGE_ANCHOR { 8 } else { 0 })?;
                    self.add(AnchorFrame, generation);
                    if self.anchor(value, false)? != value.len() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        let count = (low - directory) / 4;
        (count == layout.entries && cell_end == high).then_some(())
    }

    /// Flags, lengths of nonce and balance, then nonce, balance, storage root and code hash.
    fn account(&mut self, value: &[u8]) -> Option<()> {
        let (&[flags, nonce, balance], rest) = value.split_first_chunk()?;
        self.add(AccountHead, &[flags, nonce]);
        self.add(BalanceLen, &[balance]);
        let (nonce, rest) = rest.split_at_checked(nonce.into())?;
        let (balance, rest) = rest.split_at_checked(balance.into())?;
        let (root, code) = rest.split_at_checked(usize::from(flags & 1) * 32)?;
        self.add(Nonce, nonce);
        self.add(Balance, balance);
        self.add(StorageRoot, root);
        self.add(CodeHash, code);
        (code.len() == usize::from(flags >> 1 & 1) * 32).then_some(())
    }

    /// A summary of a part of the trie, with the hashes of its nodes. Returns its length.
    fn anchor(&mut self, value: &[u8], nested: bool) -> Option<usize> {
        let tag = *value.first()?;
        self.add(AnchorFrame, &[tag]);
        match tag {
            0 => Some(1),
            // One leaf: its key, the length of its value, and the value.
            1 => {
                let len = u16_at(value, 33)?;
                self.add(AnchorFrame, &value[33..35]);
                self.add(AnchorLeaf, &value[1..33]);
                self.add(AnchorLeaf, value.get(35..35 + len)?);
                Some(35 + len)
            }
            2 | 3 | 6 => Some(1 + self.node(&value[1..])?),
            // A branch with a summary of each of its 16 children.
            5 if !nested => {
                let mut at = 1 + self.node(&value[1..])?;
                for _ in 0..16 {
                    let child = *value.get(at)?;
                    self.add(AnchorFrame, &[child]);
                    at += 1;
                    match child {
                        0 => {}
                        1 | 2 | 4 => {
                            self.add(AnchorHash, value.get(at..at + 32)?);
                            at += 32;
                        }
                        3 => {
                            let len = u16_at(value, at)?;
                            at += 2;
                            if self.anchor(value.get(at..at + len)?, true)? != len {
                                return None;
                            }
                            at += len;
                        }
                        5 => {
                            self.add(AnchorFrame, value.get(at..at + 2)?);
                            self.add(AnchorHash, value.get(at + 2..at + 34)?);
                            at += 34;
                        }
                        _ => return None,
                    }
                }
                Some(at)
            }
            _ => None,
        }
    }

    /// The path of a node and its hash, or the node itself if it is short.
    fn node(&mut self, value: &[u8]) -> Option<usize> {
        let path = 1 + usize::from(*value.first()?).div_ceil(2);
        let kind = *value.get(path)?;
        self.add(AnchorFrame, &value[..=path]);
        let at = path + 1;
        let (column, len) = node_kind(kind);
        self.add(column, value.get(at..at + len)?);
        Some(at + len)
    }
}

fn node_kind(kind: u8) -> (Column, usize) {
    match kind {
        0 => (AnchorHash, 32),
        1..=31 => (AnchorFrame, kind.into()),
        _ => (AnchorFrame, 0),
    }
}

/// Split a chunk of a state file whose first page has number `first`. The second part are the hashes
/// that `can_be_apart` allows to take out of the first.
pub(super) fn split(
    chunk: &[u8],
    first: u64,
    slots: &SlotIndex,
    can_be_apart: Option<CanBeApart<'_>>,
) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let count = match can_be_apart {
        Some(_) => COLUMNS_WITHOUT_HASHES,
        None => COLUMNS,
    };
    let mut out = Splitter {
        columns: vec![Vec::new(); count],
        slots,
        hashes: vec![Vec::new(); HASH_COLUMNS],
        can_be_apart,
        apart: false,
    };
    let mut prefix = Vec::new();
    for (index, page) in chunk.chunks(PAGE_SIZE).enumerate() {
        if page.iter().all(|byte| *byte == 0) {
            out.add(PageKind, &[ZERO]);
            continue;
        }
        let all = |out: &Splitter<'_>| -> Vec<_> {
            out.columns
                .iter()
                .chain(&out.hashes)
                .map(Vec::len)
                .collect()
        };
        let lengths = all(&out);
        let before = prefix.clone();
        out.add(PageKind, &[LEAF]);
        if out.leaf(page, first + index as u64, &mut prefix).is_none() {
            let columns = out.columns.iter_mut().chain(&mut out.hashes);
            for (column, len) in columns.zip(lengths) {
                column.truncate(len);
            }
            prefix = before;
            out.add(PageKind, &[RAW]);
            out.add(RawPage, page);
        }
    }
    (out.columns, out.hashes)
}

/// Call `f` with the slot hashes of a page that [`split`] could replace. Pages are not checked: a
/// wrong hash only wastes a place in the table.
pub(super) fn for_each_slot(page: &[u8], mut f: impl FnMut(&SlotHash)) {
    let mut walk = || -> Option<()> {
        if page.len() != PAGE_SIZE || page[..4] != *b"EDP1" || page[4] != LEAF_KIND {
            return None;
        }
        let mut layout = Layout {
            prefix_nibbles: page[7].into(),
            entries: u16_at(page, 12)?,
            owners: 0,
        };
        let end = layout.prefix_end();
        layout.owners = (*page.get(end)?).into();
        let prefix = &page[HEADER..end];
        let mut visit = |known: usize, key: &[u8]| -> Option<()> {
            if key.len().checked_sub(owner_part(known))? >= MIN_REFERENCED {
                f(&slot_hash(known, prefix, key)?);
            }
            Some(())
        };
        if layout.is_columnar() {
            let len = layout.columnar_key_len()?;
            let mut at = end + 2;
            if page.get(end + 1)? & 0x40 != 0 {
                at += varint_len(&page[at..])?;
            }
            for key in page.get(at..at + layout.entries * len)?.chunks_exact(len) {
                visit(layout.prefix_nibbles, key)?;
            }
            return Some(());
        }
        let directory = layout.directory();
        let entries = page.get(directory..directory + layout.entries * 4)?;
        for entry in entries.as_chunks::<4>().0 {
            if entry[3] & TAG == SLOT {
                let (known, len) = layout.key(entry[3], entry[2])?;
                let start = u16_at(entry, 0)?;
                visit(known, page.get(start..start + len)?)?;
            }
        }
        Some(())
    };
    walk();
}

// ------------------------------------------------------------------------------- columns to page

struct Joiner<'a> {
    columns: Reader<'a>,
    slots: &'a dyn Fn(usize) -> Option<SlotHash>,
    /// Whether some hashes are not among the columns.
    without_hashes: bool,
    /// Those hashes.
    hashes: Option<Reader<'a>>,
    apart: bool,
    /// Entries whose hashes are not known. They are zero on the page.
    missing: Vec<Entry>,
}

/// Longer than any part of an entry.
const ZEROS: &[u8] = &[0; PAGE_SIZE];

fn put(page: &mut [u8], at: usize, bytes: &[u8]) -> Option<()> {
    let end = at.checked_add(bytes.len())?;
    page.get_mut(at..end)?.copy_from_slice(bytes);
    Some(())
}

impl<'a> Joiner<'a> {
    fn take(&mut self, column: Column, len: usize) -> Option<&'a [u8]> {
        match (hash_column(column), &mut self.hashes) {
            (Some(index), Some(hashes)) if self.apart => hashes.take(index, len),
            (Some(_), None) if self.apart => ZEROS.get(..len),
            _ => self.columns.take(column as usize, len),
        }
    }

    /// Before an entry that has hashes.
    fn begin(&mut self, entry: Entry) {
        if self.apart && self.hashes.is_none() {
            self.missing.push(entry);
        }
    }

    fn byte(&mut self, column: Column) -> Option<u8> {
        self.columns.byte(column as usize)
    }

    fn key(
        &mut self,
        first: Column,
        rest: Column,
        len: usize,
        last: &mut u8,
        out: &mut Vec<u8>,
    ) -> Option<()> {
        if let Some(others) = len.checked_sub(1) {
            *last = last.wrapping_add(self.byte(first)?);
            out.push(*last);
            out.extend_from_slice(self.take(rest, others)?);
        }
        Some(())
    }

    fn slot_key(
        &mut self,
        known: usize,
        len: usize,
        last: &mut u8,
        out: &mut Vec<u8>,
    ) -> Option<()> {
        if self.byte(IsCommonSlot)? == 0 {
            return self.key(SlotKeyFirst, SlotKey, len, last, out);
        }
        let start = out.len();
        out.extend_from_slice(self.take(Owner, owner_part(known))?);
        let place = [
            self.byte(CommonSlot0)?,
            self.byte(CommonSlot1)?,
            self.byte(CommonSlot2)?,
            self.byte(CommonSlot3)?,
        ];
        let hash = (self.slots)(u32::from_le_bytes(place) as usize)?;
        push_slot_key(out, known, len, &hash)?;
        *last = *out.get(start)?;
        Some(())
    }

    fn generation(&mut self, kind: u8, out: &mut Vec<u8>) -> Option<()> {
        match kind & (FIRST_GENERATION | OTHER_GENERATION) {
            FIRST_GENERATION => {}
            OTHER_GENERATION => {
                out.extend_from_slice(self.columns.raw_varint(Generation as usize)?);
            }
            // The engine reads the rest in another way then. `split` keeps such pages as they are.
            _ => return None,
        }
        Some(())
    }

    /// Fill `page`, which is all zeros and has this place in the chunk.
    fn leaf(
        &mut self,
        page: &mut [u8],
        place: u16,
        number: u64,
        prefix: &mut Vec<u8>,
    ) -> Option<()> {
        let nibbles = self.byte(PageHead)?;
        let entries = u16::try_from(self.columns.varint(PageHead as usize)?).ok()?;
        let owners = self.byte(PageHead)?;
        let layout = Layout {
            prefix_nibbles: nibbles.into(),
            entries: entries.into(),
            owners: owners.into(),
        };
        put(page, 0, b"EDP1")?;
        put(page, 4, &[LEAF_KIND, 1, 0, nibbles])?;
        put(page, 12, &entries.to_le_bytes())?;
        put(page, 24, &number.to_le_bytes())?;
        let generation = self.columns.varint(Generation as usize)?;
        put(page, 32, &generation.to_le_bytes())?;
        let end = layout.prefix_end();
        let same = self.byte(Prefix)?.into();
        let rest = (end - HEADER).checked_sub(same)?;
        prefix.get(..same)?;
        prefix.truncate(same);
        prefix.extend_from_slice(self.take(Prefix, rest)?);
        put(page, HEADER, prefix)?;
        put(page, end, &[owners])?;
        let (low, high) = match layout.is_columnar() {
            true => self.columnar(page, &layout)?,
            false => {
                self.apart = match self.without_hashes {
                    true => match self.byte(IsApart)? {
                        0 => false,
                        1 => true,
                        _ => return None,
                    },
                    false => false,
                };
                self.entries(page, place, &layout, prefix)?
            }
        };
        self.apart = false;
        put(page, 14, &u16::try_from(low).ok()?.to_le_bytes())?;
        put(page, 16, &u16::try_from(high).ok()?.to_le_bytes())?;
        put(page, 8, &checksum(page)?)
    }

    fn columnar(&mut self, page: &mut [u8], layout: &Layout) -> Option<(usize, usize)> {
        let (end, count) = (layout.prefix_end(), layout.entries);
        let key_len = layout.columnar_key_len()?;
        let flags = self.byte(PageHead)?;
        put(page, end + 1, &[flags])?;
        let mut at = end + 2;
        if flags & 0x40 != 0 {
            let generation = self.columns.raw_varint(Generation as usize)?;
            put(page, at, generation)?;
            at += generation.len();
        }
        let (mut keys, mut last) = (Vec::with_capacity(PAGE_SIZE), 0);
        for _ in 0..count {
            self.slot_key(layout.prefix_nibbles, key_len, &mut last, &mut keys)?;
        }
        put(page, at, &keys)?;
        at += keys.len();
        let width = usize::from(flags & 0x3f);
        if width > 0 {
            let values = self.take(value_column(width), count * width)?;
            let high = PAGE_SIZE.checked_sub(values.len())?;
            put(page, high, values)?;
            return Some((at, high));
        }
        let mut values = Vec::with_capacity(PAGE_SIZE);
        for index in 0..count {
            if index > 0 && index.is_multiple_of(32) {
                let mark = u16::try_from(values.len()).ok()?;
                let mark_at = at + count + (index / 32 - 1) * 2;
                put(page, mark_at, &mark.to_le_bytes())?;
            }
            let meta = self.byte(ValueLen)?;
            put(page, at + index, &[meta])?;
            if meta & 0x80 != 0 {
                values.push(self.byte(TrailingZeros)?);
            }
            let len = usize::from(meta & 0x3f);
            values.extend_from_slice(self.take(value_column(len), len)?);
        }
        let high = PAGE_SIZE.checked_sub(values.len())?;
        put(page, high, &values)?;
        Some((at + count + (count - 1) / 32 * 2, high))
    }

    fn entries(
        &mut self,
        page: &mut [u8],
        place: u16,
        layout: &Layout,
        prefix: &[u8],
    ) -> Option<(usize, usize)> {
        let directory = layout.directory();
        let (mut cell, mut last) = (Vec::with_capacity(PAGE_SIZE), 0);
        for _ in 0..layout.owners {
            self.key(
                AccountKeyFirst,
                Owner,
                layout.owner_len(),
                &mut last,
                &mut cell,
            )?;
        }
        put(page, layout.prefix_end() + 1, &cell)?;
        let (mut last_account, mut last_slot, mut last_owner) = (0, 0, 0u8);
        let mut high = PAGE_SIZE;
        for index in 0..layout.entries {
            cell.clear();
            let kind = self.byte(EntryKind)?;
            let tag = kind & TAG;
            let mut aux = 0;
            if kind & SHARED_OWNER != 0 {
                let step = self.byte(EntryAux)?;
                if step != 0 {
                    last_slot = 0;
                }
                last_owner = last_owner.wrapping_add(step);
                aux = last_owner;
            } else if !matches!(tag, ACCOUNT | SLOT) {
                aux = self.byte(EntryAux)?;
            }
            let (known, key_len) = layout.key(kind, aux)?;
            match tag {
                ACCOUNT => {
                    self.key(
                        AccountKeyFirst,
                        AccountKey,
                        key_len,
                        &mut last_account,
                        &mut cell,
                    )?;
                    self.generation(kind, &mut cell)?;
                    self.account((place, index as u16), &mut cell)?;
                }
                SLOT => {
                    self.slot_key(known, key_len, &mut last_slot, &mut cell)?;
                    self.generation(kind, &mut cell)?;
                    if kind & TRIMMED != 0 {
                        cell.push(self.byte(TrailingZeros)?);
                    }
                    let len = self.byte(ValueLen)?.into();
                    cell.extend_from_slice(self.take(value_column(len), len)?);
                }
                STATE_ANCHOR | STORAGE_ANCHOR => {
                    cell.extend_from_slice(self.take(AnchorKey, key_len)?);
                    if tag == STORAGE_ANCHOR {
                        cell.extend_from_slice(self.take(AnchorFrame, 8)?);
                    }
                    self.begin((place, index as u16));
                    let mut path = Vec::with_capacity(129);
                    for (bytes, len) in [(prefix, known), (cell.as_slice(), aux.into())] {
                        for at in 0..len {
                            path.push(nibble(bytes, at)?);
                        }
                    }
                    if tag == STORAGE_ANCHOR {
                        path = path.get(ACCOUNT_NIBBLES..)?.to_vec();
                    }
                    self.anchor(&mut cell, false, &mut path)?;
                }
                _ => return None,
            }
            high = high.checked_sub(cell.len())?;
            put(page, high, &cell)?;
            let entry = directory + index * 4;
            put(page, entry, &u16::try_from(high).ok()?.to_le_bytes())?;
            put(page, entry + 2, &[aux, kind])?;
        }
        Some((directory + layout.entries * 4, high))
    }

    fn account(&mut self, entry: Entry, out: &mut Vec<u8>) -> Option<()> {
        let head = self.take(AccountHead, 2)?;
        if head[0] & 1 == 1 {
            self.begin(entry);
        }
        let balance = self.byte(BalanceLen)?;
        out.extend_from_slice(head);
        out.push(balance);
        out.extend_from_slice(self.take(Nonce, head[1].into())?);
        out.extend_from_slice(self.take(Balance, balance.into())?);
        out.extend_from_slice(self.take(StorageRoot, usize::from(head[0] & 1) * 32)?);
        out.extend_from_slice(self.take(CodeHash, usize::from(head[0] >> 1 & 1) * 32)?);
        Some(())
    }

    /// `path` is where the summary belongs, in nibbles.
    fn anchor(&mut self, out: &mut Vec<u8>, nested: bool, path: &mut Vec<u8>) -> Option<()> {
        let tag = self.byte(AnchorFrame)?;
        out.push(tag);
        match tag {
            0 => {}
            1 => {
                let len = self.take(AnchorFrame, 2)?;
                let start = out.len();
                out.extend_from_slice(self.take(AnchorLeaf, 32)?);
                if self.apart && self.hashes.is_none() {
                    // The engine only reads a page if the start of this key is right. It is known.
                    for (at, nibble) in path.iter().enumerate() {
                        let shift = if at.is_multiple_of(2) { 4 } else { 0 };
                        *out[start..].first_chunk_mut::<32>()?.get_mut(at / 2)? |= nibble << shift;
                    }
                }
                out.extend_from_slice(len);
                out.extend_from_slice(self.take(AnchorLeaf, u16_at(len, 0)?)?);
            }
            2 | 3 | 6 => self.node(out)?,
            5 if !nested => {
                self.node(out)?;
                for number in 0..16 {
                    let child = self.byte(AnchorFrame)?;
                    out.push(child);
                    match child {
                        0 => {}
                        1 | 2 | 4 => out.extend_from_slice(self.take(AnchorHash, 32)?),
                        3 => {
                            let start = out.len();
                            out.extend_from_slice(&[0, 0]);
                            path.push(number);
                            self.anchor(out, true, path)?;
                            path.pop();
                            let len = u16::try_from(out.len() - start - 2).ok()?;
                            put(out, start, &len.to_le_bytes())?;
                        }
                        5 => {
                            out.extend_from_slice(self.take(AnchorFrame, 2)?);
                            out.extend_from_slice(self.take(AnchorHash, 32)?);
                        }
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn node(&mut self, out: &mut Vec<u8>) -> Option<()> {
        let nibbles = self.byte(AnchorFrame)?;
        out.push(nibbles);
        out.extend_from_slice(self.take(AnchorFrame, usize::from(nibbles).div_ceil(2))?);
        let kind = self.byte(AnchorFrame)?;
        out.push(kind);
        let (column, len) = node_kind(kind);
        out.extend_from_slice(self.take(column, len)?);
        Some(())
    }
}

/// The opposite of [`split`] for a chunk of `len` bytes. Whoever made the columns, this ends and
/// uses little more memory than they do. The last part are the entries that lack their hashes, because
/// they are apart and `hashes` is not given. The pages are complete except for them.
pub(super) fn join(
    columns: &[Vec<u8>],
    hashes: Option<&[Vec<u8>]>,
    first: u64,
    len: usize,
    slots: &dyn Fn(usize) -> Option<SlotHash>,
) -> Option<(Vec<u8>, Vec<Entry>)> {
    let mut joiner = Joiner {
        columns: Reader::new(columns),
        slots,
        without_hashes: columns.len() == COLUMNS_WITHOUT_HASHES,
        hashes: hashes.map(Reader::new),
        apart: false,
        missing: Vec::new(),
    };
    let (mut chunk, mut prefix) = (vec![0; len], Vec::new());
    for (index, page) in chunk.chunks_mut(PAGE_SIZE).enumerate() {
        match joiner.byte(PageKind)? {
            ZERO => {}
            RAW => page.copy_from_slice(joiner.take(RawPage, page.len())?),
            LEAF if page.len() == PAGE_SIZE => {
                let place = u16::try_from(index).ok()?;
                joiner.leaf(page, place, first.checked_add(index as u64)?, &mut prefix)?;
            }
            _ => return None,
        }
    }
    let hashes = joiner.hashes.is_none_or(|hashes| hashes.is_empty());
    // Whoever fills in the hashes looks for them at these places. No other bytes may be missing.
    let pages = chunk.as_chunks::<PAGE_SIZE>().0;
    let is_known = |&(page, entry): &Entry| {
        let page = &pages[usize::from(page)];
        let known = kind(page, entry.into()).zip(raw_value(page, entry.into()));
        known.is_some_and(|(kind, value)| match kind & TAG {
            ACCOUNT => storage_root(&page[value.clone()], kind)
                .is_some_and(|root| page[value][root] == [0; 32]),
            tag => matches!(tag, STATE_ANCHOR | STORAGE_ANCHOR),
        })
    };
    let done = joiner.columns.is_empty() && hashes && joiner.missing.iter().all(is_known);
    done.then_some((chunk, joiner.missing))
}
