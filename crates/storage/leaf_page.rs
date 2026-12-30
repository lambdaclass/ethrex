//! Where things are on a leaf page of an EthrexDB v6 state file.
//!
//! The engine gives keys and values, but not the places of the Merkle hashes on the page. Whoever computes these
//! hashes or leaves them out of a snapshot needs the places.
use ethrexdb::{PAGE_SIZE, page::page_crc32c};

pub const HEADER: usize = 64;
/// Page kind of a compressed leaf in the page header.
pub const LEAF_KIND: u8 = 6;
/// Number of owners that marks a page with slots of one contract in fixed-width columns.
pub const COLUMNAR: usize = 255;
/// An entry's kind byte holds its tag and these flags.
pub const TAG: u8 = 0x07;
pub const ACCOUNT: u8 = 1;
pub const SLOT: u8 = 3;
pub const STATE_ANCHOR: u8 = 4;
pub const STORAGE_ANCHOR: u8 = 5;
pub const SHARED_OWNER: u8 = 0x08;
pub const FIRST_GENERATION: u8 = 0x10;
pub const OTHER_GENERATION: u8 = 0x20;
pub const TRIMMED: u8 = 0x40;
/// Nibbles in the hash of an account.
pub const ACCOUNT_NIBBLES: usize = 64;

pub fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
    let bytes = bytes.get(at..)?.first_chunk()?;
    Some(u16::from_le_bytes(*bytes).into())
}

/// Length of the number at the start of `bytes`, at most ten bytes.
pub fn varint_len(bytes: &[u8]) -> Option<usize> {
    let end = bytes.iter().take(10).position(|byte| byte & 128 == 0)?;
    Some(end + 1)
}

/// The part of an entry of a leaf after its key, as it is on the page. `None` for a page of slots in
/// columns, and for a damaged one.
pub fn raw_value(page: &[u8; PAGE_SIZE], entry: usize) -> Option<std::ops::Range<usize>> {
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

pub fn directory(page: &[u8; PAGE_SIZE]) -> Option<(Layout, usize)> {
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
pub fn storage_root(value: &[u8], kind: u8) -> Option<std::ops::Range<usize>> {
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
pub fn kind(page: &[u8; PAGE_SIZE], entry: usize) -> Option<u8> {
    let (_, directory) = directory(page)?;
    page.get(directory + entry * 4 + 3).copied()
}

/// Make the checksum of a page right again.
pub fn seal(page: &mut [u8; PAGE_SIZE]) {
    let sum = page_crc32c(page, 8).to_le_bytes();
    page[8..12].copy_from_slice(&sum);
}

/// What both directions know about a leaf from its first bytes.
pub struct Layout {
    pub prefix_nibbles: usize,
    pub entries: usize,
    pub owners: usize,
}

impl Layout {
    pub fn prefix_end(&self) -> usize {
        HEADER + self.prefix_nibbles.div_ceil(2)
    }

    pub fn is_columnar(&self) -> bool {
        self.owners == COLUMNAR && self.prefix_nibbles > 60
    }

    /// Bytes of each entry in the table of shared owners.
    pub fn owner_len(&self) -> usize {
        match self.prefix_nibbles {
            0..=60 => (ACCOUNT_NIBBLES - self.prefix_nibbles).div_ceil(2),
            _ => 0,
        }
    }

    /// Bytes of a slot suffix on a columnar page.
    pub fn columnar_key_len(&self) -> Option<usize> {
        let whole = self.prefix_nibbles >= ACCOUNT_NIBBLES && self.prefix_nibbles <= 126;
        (whole && self.prefix_nibbles.is_multiple_of(2) && self.entries >= 2)
            .then(|| 64 - self.prefix_nibbles / 2)
    }

    pub fn directory(&self) -> usize {
        self.prefix_end() + 1 + self.owners * self.owner_len()
    }

    /// Key nibbles of a slot that are not in its cell, and the length of the key in the cell.
    pub fn key(&self, kind: u8, aux: u8) -> Option<(usize, usize)> {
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
