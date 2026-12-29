//! Block headers in the append-only segments of the history as columns, one or two per field.
//!
//! A segment is a sequence of records: a mark, the length and the checksum of a value, and the
//! value. Most values are RLP-encoded headers in order of their numbers, so the hash of one is
//! the parent hash in the next. Anything else is kept as it is.
use super::columns::{Reader, put_varint};
use ethrexdb::keccak256;

const MARK: &[u8; 4] = b"EDBH";
const RECORD_HEADER: usize = 12;

/// More than any header has. Later fields fit in without a change of the format.
const FIELDS: usize = 32;
const LEAST_FIELDS: usize = 15;
const PARENT: usize = 0;
const BLOOM: usize = 6;
/// Number, gas limit and time change little from block to block.
const COUNTERS: [usize; 3] = [8, 9, 11];
/// Hashes do not compress: parent, state, transactions, receipts, randomness, withdrawals, beacon.
const HASHES: [usize; 7] = [0, 3, 4, 5, 13, 16, 19];

const KIND: usize = 0;
const OTHER_LEN: usize = 1;
const OTHER: usize = 2;
pub(super) const COLUMNS: usize = 3 + 2 * FIELDS;

const fn field(index: usize) -> usize {
    3 + 2 * index
}

const fn field_len(index: usize) -> usize {
    4 + 2 * index
}

/// A record that is not a header, and the number of a header's fields otherwise. The flag says that
/// the parent hash is that of the record before.
const NOT_A_HEADER: u8 = 0;
const FOLLOWS: u8 = 0x80;

pub(super) fn level(column: usize, level: i32) -> i32 {
    match HASHES.iter().any(|hash| field(*hash) == column) {
        true => level.min(1),
        false => level,
    }
}

/// Length of the record at the start of `bytes`, if they hold all of it. Not checked yet.
fn record_len(bytes: &[u8]) -> Option<usize> {
    let header: &[u8; RECORD_HEADER] = bytes.first_chunk()?;
    (header[..4] == *MARK).then(|| RECORD_HEADER.checked_add(len_field(header)))?
}

fn len_field(header: &[u8; RECORD_HEADER]) -> usize {
    u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize
}

fn push_record(out: &mut Vec<u8>, value: &[u8]) -> Option<()> {
    out.extend_from_slice(MARK);
    out.extend_from_slice(&u32::try_from(value.len()).ok()?.to_le_bytes());
    out.extend_from_slice(&crc32c::crc32c(value).to_le_bytes());
    out.extend_from_slice(value);
    Some(())
}

/// The strings in an RLP list, if it holds nothing else.
fn strings(list: &[u8]) -> Option<Vec<&[u8]>> {
    let start = match *list.first()? {
        short @ 0xc0..=0xf7 => (usize::from(short - 0xc0) == list.len() - 1).then_some(1)?,
        long @ 0xf8..=0xff => 1 + usize::from(long - 0xf7),
        _ => return None,
    };
    let (mut rest, mut found) = (list.get(start..)?, Vec::new());
    while let Some(first) = rest.first() {
        let (skip, len) = match *first {
            0..=0x7f => (0, 1),
            short @ 0x80..=0xb7 => (1, usize::from(short - 0x80)),
            long @ 0xb8..=0xbf => {
                let bytes = rest.get(1..1 + usize::from(long - 0xb7))?;
                let len = bytes.iter().try_fold(0usize, |len, byte| {
                    len.checked_mul(256)?.checked_add(usize::from(*byte))
                })?;
                (1 + bytes.len(), len)
            }
            _ => return None,
        };
        found.push(rest.get(skip..)?.get(..len)?);
        rest = &rest[skip + len..];
    }
    Some(found)
}

fn push_rlp_len(out: &mut Vec<u8>, short: u8, len: usize) {
    if len < 56 {
        out.push(short + len as u8);
        return;
    }
    let bytes = len.to_be_bytes();
    let bytes = &bytes[len.leading_zeros() as usize / 8..];
    out.push(short + 55 + bytes.len() as u8);
    out.extend_from_slice(bytes);
}

fn list(strings: &[&[u8]]) -> Vec<u8> {
    let mut items = Vec::with_capacity(1024);
    for string in strings {
        if !matches!(string, [0..=0x7f]) {
            push_rlp_len(&mut items, 0x80, string.len());
        }
        items.extend_from_slice(string);
    }
    let mut out = Vec::with_capacity(items.len() + 9);
    push_rlp_len(&mut out, 0xc0, items.len());
    out.extend(items);
    out
}

fn number(bytes: &[u8]) -> Option<u64> {
    let canonical = bytes.len() <= 8 && bytes.first() != Some(&0);
    canonical.then(|| {
        let bytes = bytes.iter();
        bytes.fold(0, |sum, byte| sum << 8 | u64::from(*byte))
    })
}

/// The fields of a value that [`list`] turns back into exactly the same bytes.
fn header(value: &[u8]) -> Option<Vec<&[u8]>> {
    let fields = strings(value)?;
    let is_header = (LEAST_FIELDS..=FIELDS).contains(&fields.len())
        && fields[PARENT].len() == 32
        && fields[BLOOM].len() == 256
        && COUNTERS
            .iter()
            .all(|index| number(fields[*index]).is_some());
    (is_header && list(&fields) == value).then_some(fields)
}

/// Split a chunk of a segment whose first `skip` bytes belong to a record that starts before it.
/// Also returns how much of the next chunk belongs to the last record of this one.
pub(super) fn split(chunk: &[u8], skip: usize) -> (Vec<Vec<u8>>, usize) {
    let mut columns = vec![Vec::new(); COLUMNS];
    let keep = |columns: &mut Vec<Vec<u8>>, bytes: &[u8]| {
        put_varint(&mut columns[OTHER_LEN], bytes.len() as u64);
        columns[OTHER].extend_from_slice(bytes);
    };
    let (start, mut rest) = chunk.split_at(skip.min(chunk.len()));
    keep(&mut columns, start);
    let mut next = skip.saturating_sub(chunk.len());
    let (mut parent, mut last) = ([0; 32], [0u64; FIELDS]);
    while let Some(len) = record_len(rest) {
        let Some((record, others)) = rest.split_at_checked(len) else {
            next = len - rest.len();
            break;
        };
        let value = &record[RECORD_HEADER..];
        if record[8..RECORD_HEADER] != crc32c::crc32c(value).to_le_bytes() {
            break;
        }
        rest = others;
        if let Some(fields) = header(value) {
            let follows = fields[PARENT] == parent;
            columns[KIND].push(fields.len() as u8 | if follows { FOLLOWS } else { 0 });
            for (index, bytes) in fields.iter().enumerate() {
                if index == PARENT && follows {
                    continue;
                }
                if COUNTERS.contains(&index) {
                    let value = number(bytes).unwrap_or_default();
                    let step = value.wrapping_sub(last[index]) as i64;
                    // Small steps down are small numbers, too.
                    let step = (step << 1 ^ step >> 63) as u64;
                    put_varint(&mut columns[field(index)], step);
                    last[index] = value;
                } else {
                    columns[field(index)].extend_from_slice(bytes);
                    put_varint(&mut columns[field_len(index)], bytes.len() as u64);
                }
            }
        } else {
            columns[KIND].push(NOT_A_HEADER);
            keep(&mut columns, value);
        }
        parent = keccak256(value).0;
    }
    // A record that continues in the next chunk, or something that is not a record.
    keep(&mut columns, rest);
    (columns, next)
}

/// The opposite of [`split`] for a chunk of `len` bytes.
pub(super) fn join(columns: &[Vec<u8>], len: usize) -> Option<Vec<u8>> {
    let mut columns = Reader::new(columns);
    let other = |columns: &mut Reader<'_>| {
        let len = usize::try_from(columns.varint(OTHER_LEN)?).ok()?;
        columns.take(OTHER, len).map(<[u8]>::to_vec)
    };
    let mut chunk = Vec::with_capacity(len);
    chunk.extend(other(&mut columns)?);
    let (mut parent, mut last) = ([0; 32], [0u64; FIELDS]);
    while let Some(kind) = columns.byte(KIND) {
        let value = if kind == NOT_A_HEADER {
            other(&mut columns)?
        } else {
            let count = usize::from(kind & !FOLLOWS);
            if !(LEAST_FIELDS..=FIELDS).contains(&count) {
                return None;
            }
            let mut counters = [[0; 8]; FIELDS];
            for index in COUNTERS {
                let step = columns.varint(field(index))?;
                let step = step >> 1 ^ (step & 1).wrapping_neg();
                last[index] = last[index].wrapping_add(step);
                counters[index] = last[index].to_be_bytes();
            }
            let mut fields: Vec<&[u8]> = Vec::with_capacity(count);
            for index in 0..count {
                fields.push(if index == PARENT && kind & FOLLOWS != 0 {
                    &parent
                } else if COUNTERS.contains(&index) {
                    &counters[index][last[index].leading_zeros() as usize / 8..]
                } else {
                    let len = usize::try_from(columns.varint(field_len(index))?).ok()?;
                    columns.take(field(index), len)?
                });
            }
            list(&fields)
        };
        parent = keccak256(&value).0;
        push_record(&mut chunk, &value)?;
        if chunk.len() > len {
            return None;
        }
    }
    chunk.extend(other(&mut columns)?);
    (chunk.len() == len && columns.is_empty()).then_some(chunk)
}
