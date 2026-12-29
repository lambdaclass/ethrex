//! One canonical header without what its place in the chain says already.
//!
//! A row leaves out the block number and the parent hash, which the archive knows, and fields that
//! have the same value in most blocks. A bloom filter is a mask of its nonzero bytes and those bytes.
//! Every other field stays the RLP item it is in the header, so a row does not know what a field
//! means and new forks need no change here.
//!
//! [`encode`] returns a row only if [`decode`] gives back the same bytes. A header that does not fit
//! the layout is stored as it is.

use ethrex_common::{
    H256,
    constants::{DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH, EMPTY_TRIE_HASH},
};

const PARENT: usize = 0;
const OMMERS: usize = 1;
const COINBASE: usize = 2;
const STATE_ROOT: usize = 3;
const TRANSACTIONS_ROOT: usize = 4;
const RECEIPTS_ROOT: usize = 5;
const BLOOM: usize = 6;
const NUMBER: usize = 8;
const TIMESTAMP: usize = 11;
const EXTRA: usize = 12;
const MIX: usize = 13;
const NONCE: usize = 14;
const WITHDRAWALS_ROOT: usize = 16;
const REQUESTS_HASH: usize = 20;
/// Fields of a header from genesis. Later forks add to the end.
const MIN_FIELDS: usize = 15;
const MAX_FIELDS: usize = 64;

/// First byte of a row that holds the header as it is. A count of fields otherwise.
const PLAIN: u8 = 0;

const NO_OMMERS: u8 = 1;
const NO_TRANSACTIONS: u8 = 1 << 1;
const NO_RECEIPTS: u8 = 1 << 2;
const ZERO_NONCE: u8 = 1 << 3;
const NO_BLOOM: u8 = 1 << 4;
const FULL_BLOOM: u8 = 1 << 5;
const NO_WITHDRAWALS: u8 = 1 << 6;
const NO_REQUESTS: u8 = 1 << 7;

/// Index of a value that is not in a dictionary and follows in the row.
const NOT_LISTED: u8 = u8::MAX;
/// Most values a dictionary can hold.
pub(crate) const MAX_LISTED: usize = NOT_LISTED as usize;

/// Values that many headers share, by the byte that stands for them. They belong to the archive.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Dictionary {
    pub(crate) coinbases: Vec<[u8; 20]>,
    pub(crate) extra: Vec<Vec<u8>>,
}

/// What the archive knows of a header without its row.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Place {
    pub(crate) number: u64,
    pub(crate) parent_hash: H256,
    /// Not after the timestamp of the header.
    pub(crate) base_timestamp: u64,
}

/// The items of the header `rlp`, each with its prefix. `None` if it is not one flat, minimal list.
pub(crate) fn items(rlp: &[u8]) -> Option<Vec<&[u8]>> {
    let (&first, rest) = rlp.split_first()?;
    let mut rest = match first {
        0xc0..=0xf7 => (rest.len() == usize::from(first - 0xc0)).then_some(rest)?,
        0xf8..=0xff => {
            let (len, body) = rest.split_at_checked(usize::from(first - 0xf7))?;
            (big_endian(len)? == body.len() as u64).then_some(body)?
        }
        _ => return None,
    };
    let mut items = Vec::with_capacity(24);
    while let Some(&first) = rest.first() {
        let len = match first {
            0..=0x7f => 1,
            0x80..=0xb7 => 1 + usize::from(first - 0x80),
            0xb8..=0xbf => {
                let prefix = 1 + usize::from(first - 0xb7);
                prefix.checked_add(usize::try_from(big_endian(rest.get(1..prefix)?)?).ok()?)?
            }
            _ => return None,
        };
        let (item, tail) = rest.split_at_checked(len)?;
        items.push(item);
        rest = tail;
    }
    (items.len() <= MAX_FIELDS).then_some(items)
}

fn field(rlp: &[u8], field: usize) -> Option<&[u8]> {
    items(rlp)?.get(field).copied()
}

pub(crate) fn parent_hash(rlp: &[u8]) -> Option<H256> {
    fixed(field(rlp, PARENT)?).map(|hash| H256(*hash))
}

pub(crate) fn timestamp(rlp: &[u8]) -> Option<u64> {
    number(field(rlp, TIMESTAMP)?)
}

fn big_endian(bytes: &[u8]) -> Option<u64> {
    (bytes.len() <= 8).then(|| bytes.iter().fold(0, |n, b| n << 8 | u64::from(*b)))
}

/// The content of a string item of exactly `N` bytes.
pub(crate) fn fixed<const N: usize>(item: &[u8]) -> Option<&[u8; N]> {
    let (&prefix, content) = item.split_first()?;
    (N < 56 && usize::from(prefix) == 0x80 + N).then(|| content.try_into().ok())?
}

pub(crate) fn number(item: &[u8]) -> Option<u64> {
    match item {
        [n @ 0..=0x7f] => Some(u64::from(*n)),
        [prefix, content @ ..] if usize::from(*prefix) == 0x80 + content.len() => {
            big_endian(content)
        }
        _ => None,
    }
}

fn push_number(out: &mut Vec<u8>, n: u64) {
    match n {
        0 => out.push(0x80),
        1..=0x7f => out.push(n as u8),
        _ => {
            let bytes = n.to_be_bytes();
            let content = &bytes[n.leading_zeros() as usize / 8..];
            out.push(0x80 + content.len() as u8);
            out.extend_from_slice(content);
        }
    }
}

fn push_varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Reads a row from the front.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn byte(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn varint(&mut self) -> Option<u64> {
        let mut n = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            n |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(n);
            }
        }
        None
    }

    /// An RLP string with its prefix.
    fn item(&mut self) -> Option<&'a [u8]> {
        let len = match *self.0.first()? {
            0..=0x7f => 1,
            first @ 0x80..=0xb7 => 1 + usize::from(first - 0x80),
            first @ 0xb8..=0xbf => {
                let prefix = 1 + usize::from(first - 0xb7);
                prefix.checked_add(usize::try_from(big_endian(self.0.get(1..prefix)?)?).ok()?)?
            }
            _ => return None,
        };
        self.take(len)
    }
}

/// The row of the header `rlp`.
pub(crate) fn encode(rlp: &[u8], place: Place, dictionary: &Dictionary) -> Vec<u8> {
    if let Some(row) = encode_compact(rlp, place, dictionary)
        && row.len() <= rlp.len()
        && decode(&row, place, dictionary).as_deref() == Some(rlp)
    {
        return row;
    }
    let mut row = Vec::with_capacity(1 + rlp.len());
    row.push(PLAIN);
    row.extend_from_slice(rlp);
    row
}

fn encode_compact(rlp: &[u8], place: Place, dictionary: &Dictionary) -> Option<Vec<u8>> {
    let items = items(rlp)?;
    if items.len() < MIN_FIELDS
        || fixed::<32>(items[PARENT])? != &place.parent_hash.0
        || number(items[NUMBER])? != place.number
    {
        return None;
    }
    let mut flags = 0;
    let mut out = vec![items.len() as u8, 0];
    for (field, item) in items.iter().enumerate() {
        let mut unless_usual = |flag: u8, usual: &[u8]| {
            if item.get(1..) == Some(usual) && usize::from(item[0]) == 0x80 + usual.len() {
                flags |= flag;
            } else {
                out.extend_from_slice(item);
            }
        };
        match field {
            PARENT | NUMBER => {}
            OMMERS => unless_usual(NO_OMMERS, &DEFAULT_OMMERS_HASH.0),
            TRANSACTIONS_ROOT => unless_usual(NO_TRANSACTIONS, &EMPTY_TRIE_HASH.0),
            RECEIPTS_ROOT => unless_usual(NO_RECEIPTS, &EMPTY_TRIE_HASH.0),
            NONCE => unless_usual(ZERO_NONCE, &[0; 8]),
            WITHDRAWALS_ROOT => unless_usual(NO_WITHDRAWALS, &EMPTY_TRIE_HASH.0),
            REQUESTS_HASH => unless_usual(NO_REQUESTS, &DEFAULT_REQUESTS_HASH.0),
            STATE_ROOT | MIX => out.extend_from_slice(fixed::<32>(item)?),
            COINBASE => {
                let coinbase = fixed::<20>(item)?;
                match dictionary.coinbases.iter().position(|c| c == coinbase) {
                    Some(at) => out.push(at as u8),
                    None => {
                        out.push(NOT_LISTED);
                        out.extend_from_slice(coinbase);
                    }
                }
            }
            EXTRA => match dictionary.extra.iter().position(|e| e == item) {
                Some(at) => out.push(at as u8),
                None => {
                    out.push(NOT_LISTED);
                    out.extend_from_slice(item);
                }
            },
            TIMESTAMP => push_varint(&mut out, number(item)?.checked_sub(place.base_timestamp)?),
            BLOOM => {
                let bloom: &[u8; 256] = item.strip_prefix(&[0xb9, 1, 0])?.try_into().ok()?;
                let nonzero = bloom.iter().filter(|byte| **byte != 0).count();
                if nonzero == 0 {
                    flags |= NO_BLOOM;
                } else if nonzero + 32 >= bloom.len() {
                    flags |= FULL_BLOOM;
                    out.extend_from_slice(bloom);
                } else {
                    for bytes in bloom.chunks(8) {
                        let bits = bytes.iter().enumerate();
                        out.push(bits.fold(0, |mask, (i, b)| mask | u8::from(*b != 0) << i));
                    }
                    out.extend(bloom.iter().filter(|byte| **byte != 0));
                }
            }
            _ => out.extend_from_slice(item),
        }
    }
    out[1] = flags;
    Some(out)
}

/// The header of a row that [`encode`] made with the same place and dictionary. `None` if the row
/// cannot be one. A damaged row can also give another header, so check its hash.
pub(crate) fn decode(row: &[u8], place: Place, dictionary: &Dictionary) -> Option<Vec<u8>> {
    let mut input = Input(row);
    let fields = usize::from(input.byte()?);
    if fields == usize::from(PLAIN) {
        return Some(input.0.to_vec());
    }
    if !(MIN_FIELDS..=MAX_FIELDS).contains(&fields) {
        return None;
    }
    let flags = input.byte()?;
    let mut body = Vec::with_capacity(700);
    for field in 0..fields {
        let usual: Option<(u8, &[u8])> = match field {
            OMMERS => Some((NO_OMMERS, &DEFAULT_OMMERS_HASH.0)),
            TRANSACTIONS_ROOT => Some((NO_TRANSACTIONS, &EMPTY_TRIE_HASH.0)),
            RECEIPTS_ROOT => Some((NO_RECEIPTS, &EMPTY_TRIE_HASH.0)),
            NONCE => Some((ZERO_NONCE, &[0; 8])),
            WITHDRAWALS_ROOT => Some((NO_WITHDRAWALS, &EMPTY_TRIE_HASH.0)),
            REQUESTS_HASH => Some((NO_REQUESTS, &DEFAULT_REQUESTS_HASH.0)),
            _ => None,
        };
        if let Some((_, usual)) = usual.filter(|(flag, _)| flags & flag != 0) {
            body.push(0x80 + usual.len() as u8);
            body.extend_from_slice(usual);
            continue;
        }
        match field {
            PARENT => {
                body.push(0xa0);
                body.extend_from_slice(&place.parent_hash.0);
            }
            NUMBER => push_number(&mut body, place.number),
            STATE_ROOT | MIX => {
                body.push(0xa0);
                body.extend_from_slice(input.take(32)?);
            }
            COINBASE => {
                body.push(0x94);
                match input.byte()? {
                    NOT_LISTED => body.extend_from_slice(input.take(20)?),
                    at => body.extend_from_slice(dictionary.coinbases.get(usize::from(at))?),
                }
            }
            EXTRA => match input.byte()? {
                NOT_LISTED => body.extend_from_slice(input.item()?),
                at => body.extend_from_slice(dictionary.extra.get(usize::from(at))?),
            },
            TIMESTAMP => push_number(
                &mut body,
                place.base_timestamp.checked_add(input.varint()?)?,
            ),
            BLOOM => {
                body.extend_from_slice(&[0xb9, 1, 0]);
                if flags & NO_BLOOM != 0 {
                    body.resize(body.len() + 256, 0);
                } else if flags & FULL_BLOOM != 0 {
                    body.extend_from_slice(input.take(256)?);
                } else {
                    for mask in input.take(32)? {
                        for bit in 0..8 {
                            let set = mask >> bit & 1 != 0;
                            body.push(if set { input.byte()? } else { 0 });
                        }
                    }
                }
            }
            _ => body.extend_from_slice(input.item()?),
        }
    }
    if !input.0.is_empty() {
        return None;
    }
    let mut rlp = Vec::with_capacity(body.len() + 4);
    match body.len() {
        len @ 0..=55 => rlp.push(0xc0 + len as u8),
        len => {
            let bytes = (len as u64).to_be_bytes();
            let bytes = &bytes[(len as u64).leading_zeros() as usize / 8..];
            rlp.push(0xf7 + bytes.len() as u8);
            rlp.extend_from_slice(bytes);
        }
    }
    rlp.extend_from_slice(&body);
    Some(rlp)
}

/// The values worth a place in the dictionary: the most frequent ones, if they occur more than once.
#[derive(Default)]
pub(crate) struct Counter {
    coinbases: rustc_hash::FxHashMap<[u8; 20], u64>,
    extra: rustc_hash::FxHashMap<Vec<u8>, u64>,
}

impl Counter {
    pub(crate) fn add(&mut self, rlp: &[u8]) {
        let Some(items) = items(rlp).filter(|items| items.len() >= MIN_FIELDS) else {
            return;
        };
        if let Some(coinbase) = fixed::<20>(items[COINBASE]) {
            *self.coinbases.entry(*coinbase).or_default() += 1;
        }
        match self.extra.get_mut(items[EXTRA]) {
            Some(count) => *count += 1,
            None => {
                self.extra.insert(items[EXTRA].to_vec(), 1);
            }
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        for (value, count) in other.coinbases {
            *self.coinbases.entry(value).or_default() += count;
        }
        for (value, count) in other.extra {
            *self.extra.entry(value).or_default() += count;
        }
    }

    pub(crate) fn into_dictionary(self) -> Dictionary {
        fn top<T: Ord>(counts: rustc_hash::FxHashMap<T, u64>, gain: impl Fn(&T) -> u64) -> Vec<T> {
            let mut all: Vec<_> = counts.into_iter().filter(|(_, count)| *count > 1).collect();
            all.sort_unstable_by(|(a, m), (b, n)| (n * gain(b), a).cmp(&(m * gain(a), b)));
            all.truncate(MAX_LISTED);
            all.into_iter().map(|(value, _)| value).collect()
        }
        Dictionary {
            coinbases: top(self.coinbases, |_| 1),
            extra: top(self.extra, |extra| extra.len() as u64),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ethrex_common::{Address, Bloom, U256, types::BlockHeader};
    use ethrex_rlp::encode::RLPEncode;
    use proptest::prelude::*;

    fn dictionary() -> Dictionary {
        Dictionary {
            coinbases: vec![[7; 20], [8; 20]],
            extra: vec![b"\x84geth".to_vec(), b"\x80".to_vec()],
        }
    }

    fn check(rlp: &[u8], place: Place) -> Vec<u8> {
        let dictionary = dictionary();
        let row = encode(rlp, place, &dictionary);
        assert_eq!(decode(&row, place, &dictionary).as_deref(), Some(rlp));
        assert!(row.len() <= rlp.len() + 1);
        for cut in 0..row.len() {
            // Never a panic, and never this header.
            assert_ne!(
                decode(&row[..cut], place, &dictionary).as_deref(),
                Some(rlp)
            );
        }
        row
    }

    fn header(number: u64) -> (BlockHeader, Place) {
        let parent_hash = H256([number as u8; 32]);
        let header = BlockHeader {
            parent_hash,
            number,
            timestamp: 1_700_000_000 + number,
            coinbase: Address::from([7; 20]),
            extra_data: bytes::Bytes::from_static(b"geth"),
            ..Default::default()
        };
        let place = Place {
            number,
            parent_hash,
            base_timestamp: 1_700_000_000,
        };
        (header, place)
    }

    #[test]
    fn an_empty_block_takes_little_more_than_its_two_hashes() {
        let (mut header, place) = header(1_000);
        header.ommers_hash = *DEFAULT_OMMERS_HASH;
        header.transactions_root = *EMPTY_TRIE_HASH;
        header.receipts_root = *EMPTY_TRIE_HASH;
        let row = check(&header.encode_to_vec(), place);
        assert!(row[0] != PLAIN && row.len() < 80, "{}", row.len());
    }

    #[test]
    fn a_header_out_of_place_is_stored_as_it_is() {
        let (header, place) = header(1_000);
        let rlp = header.encode_to_vec();
        for place in [
            Place {
                number: 999,
                ..place
            },
            Place {
                parent_hash: H256::zero(),
                ..place
            },
            Place {
                base_timestamp: u64::MAX,
                ..place
            },
        ] {
            assert_eq!(check(&rlp, place)[0], PLAIN);
        }
        for other in [
            &[][..],
            &[0xc0],
            &[0x80],
            &[0xc1, 0xc0],
            &[1, 2, 3],
            &rlp[1..],
            &rlp[..40],
        ] {
            assert_eq!(check(other, place)[0], PLAIN);
        }
    }

    proptest! {
        #[test]
        fn every_header_comes_back(
            number in any::<u64>(),
            passed in 0..1_000_000u64,
            hashes in prop::array::uniform5(prop::array::uniform32(any::<u8>())),
            usual in any::<u16>(),
            bloom in prop::collection::vec((0..256usize, any::<u8>()), 0..400),
            gas in any::<(u64, u64, u64)>(),
            difficulty in any::<u128>(),
            extra in prop::collection::vec(any::<u8>(), 0..70),
            forks in 0..=8usize,
        ) {
            let (mut header, place) = header(number.min(u64::MAX - 1_700_000_001));
            let pick = |bit: u16, usual_value: H256, other: usize| {
                if usual >> bit & 1 != 0 { usual_value } else { H256(hashes[other]) }
            };
            header.ommers_hash = pick(0, *DEFAULT_OMMERS_HASH, 0);
            header.transactions_root = pick(1, *EMPTY_TRIE_HASH, 1);
            header.receipts_root = pick(2, *EMPTY_TRIE_HASH, 2);
            header.state_root = H256(hashes[3]);
            header.prev_randao = H256(hashes[4]);
            header.nonce = if usual >> 3 & 1 != 0 { 0 } else { gas.2 };
            header.timestamp = place.base_timestamp + passed;
            header.gas_limit = gas.0;
            header.gas_used = gas.1;
            header.difficulty = U256::from(difficulty);
            if usual >> 4 & 1 != 0 { header.extra_data = extra.into(); }
            if usual >> 5 & 1 != 0 { header.coinbase = Address::from([9; 20]); }
            let mut bytes = [0u8; 256];
            for (at, byte) in bloom { bytes[at] = byte; }
            header.logs_bloom = Bloom::from(bytes);
            let fork = |n: usize| forks >= n;
            header.base_fee_per_gas = fork(1).then_some(gas.0);
            header.withdrawals_root = fork(2).then(|| pick(6, *EMPTY_TRIE_HASH, 0));
            header.blob_gas_used = fork(3).then_some(131_072);
            header.excess_blob_gas = fork(4).then_some(gas.1);
            header.parent_beacon_block_root = fork(5).then_some(H256(hashes[1]));
            header.requests_hash = fork(6).then(|| pick(7, *DEFAULT_REQUESTS_HASH, 2));
            header.block_access_list_hash = fork(7).then_some(H256(hashes[2]));
            header.slot_number = fork(8).then_some(gas.2);
            let row = check(&header.encode_to_vec(), place);
            prop_assert_ne!(row[0], PLAIN);
        }

        #[test]
        fn no_row_makes_decoding_panic(row in prop::collection::vec(any::<u8>(), 0..400)) {
            let (_, place) = header(5);
            let _ = decode(&row, place, &dictionary());
        }
    }
}
