//! Byte columns, each compressed on its own. Values of one kind compress better next to each other.
use super::{unzip, zip};

/// Columns to read from the front. Reading past an end gives `None`, whatever the lengths say.
pub(super) struct Reader<'a>(Vec<&'a [u8]>);

impl<'a> Reader<'a> {
    pub(super) fn new(columns: &'a [Vec<u8>]) -> Self {
        Self(columns.iter().map(Vec::as_slice).collect())
    }

    pub(super) fn take(&mut self, column: usize, len: usize) -> Option<&'a [u8]> {
        let rest = self.0.get_mut(column)?;
        let (taken, left) = rest.split_at_checked(len)?;
        *rest = left;
        Some(taken)
    }

    pub(super) fn byte(&mut self, column: usize) -> Option<u8> {
        self.take(column, 1).map(|byte| byte[0])
    }

    pub(super) fn varint(&mut self, column: usize) -> Option<u64> {
        let len = varint_len(self.0.get(column)?)?;
        let bytes = self.take(column, len)?;
        let groups = bytes.iter().rev();
        Some(groups.fold(0, |sum, byte| sum << 7 | u64::from(byte & 127)))
    }

    /// The bytes of one number, as they are.
    pub(super) fn raw_varint(&mut self, column: usize) -> Option<&'a [u8]> {
        let len = varint_len(self.0.get(column)?)?;
        self.take(column, len)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.iter().all(|column| column.is_empty())
    }
}

/// Length of the number at the start of `bytes`, at most ten bytes.
pub(super) fn varint_len(bytes: &[u8]) -> Option<usize> {
    let end = bytes.iter().take(10).position(|byte| byte & 128 == 0)?;
    Some(end + 1)
}

pub(super) fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        out.push(value as u8 | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

/// All columns in one buffer: the plain and the packed length of each, then their contents. A
/// column that does not get smaller is stored plain, with two equal lengths.
pub(super) fn join(
    out: &mut Vec<u8>,
    columns: &[Vec<u8>],
    level: impl Fn(usize) -> i32,
) -> anyhow::Result<()> {
    let mut packed = Vec::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        let zipped = zip(column, level(index))?;
        let smaller = zipped.len() < column.len();
        packed.push(if smaller { zipped } else { column.clone() });
    }
    for (column, packed) in columns.iter().zip(&packed) {
        out.extend_from_slice(&u32::try_from(column.len())?.to_le_bytes());
        out.extend_from_slice(&u32::try_from(packed.len())?.to_le_bytes());
    }
    for packed in packed {
        out.extend_from_slice(&packed);
    }
    Ok(())
}

/// The opposite of [`join`] for `count` columns that together hold at most `limit` bytes.
pub(super) fn split(data: &[u8], count: usize, limit: usize) -> Option<Vec<Vec<u8>>> {
    let (lengths, mut rest) = data.split_at_checked(count * 8)?;
    let (mut columns, mut total) = (Vec::with_capacity(count), 0usize);
    let (lengths, _) = lengths.as_chunks::<4>();
    for pair in lengths.as_chunks::<2>().0 {
        let [plain, packed] = pair.map(|len| u32::from_le_bytes(len) as usize);
        total = total.checked_add(plain).filter(|total| *total <= limit)?;
        let (column, left) = rest.split_at_checked(packed)?;
        rest = left;
        columns.push(match packed == plain {
            true => column.to_vec(),
            false => unzip(column, plain)?,
        });
    }
    rest.is_empty().then_some(columns)
}
