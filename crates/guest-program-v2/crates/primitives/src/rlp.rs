//! Strict RLP as `ethereum-rlp` 0.1.6 decodes it (`ethereum_rlp/rlp.py`), and size-then-write
//! encoding.
//!
//! Decoding is lazy. A [`Decoder`] walks the items of a list payload one at a time and checks
//! each header as it reads it, so a typed decoder that reads every field and then calls
//! [`Decoder::finish`] accepts exactly what the spec's `decode_to` accepts. An item that is
//! not read field by field must go through [`Decoder::skip`] or [`validate`]: the spec's
//! `decode` checks the whole tree before any field is used, so a malformed item nested inside
//! an ignored one still fails it.
//!
//! Encoding is size-then-write: the `*_len` functions give the exact encoded size, so the
//! caller reserves the buffer once and the `write_*` functions never reallocate it.

use alloc::vec::Vec;

use crate::U256;

/// Nesting that [`validate`] and [`Decoder::skip`] follow before giving up. Every list
/// header takes at least one byte, so an item of at most `MAX_DEPTH` bytes (a witness node
/// or a header, both capped at 1 KiB) can never reach it.
pub const MAX_DEPTH: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The input ends inside an item.
    Truncated,
    /// A list has fewer items than the decoder reads, or the input is empty.
    MissingItem,
    /// Bytes after the item, or more items in a list than the decoder reads.
    TrailingBytes,
    /// A single byte below 0x80 wrapped in a string header (`0x81 0x00`..`0x81 0x7f`).
    SingleByteWrapped,
    /// A long-form header for a payload shorter than 56 bytes.
    LongFormForShortPayload,
    /// A long-form length with a leading zero byte.
    LengthLeadingZero,
    /// An integer with a leading zero byte; zero is the empty string.
    IntegerLeadingZero,
    /// An integer wider than its type.
    IntegerTooWide,
    /// A byte string of the wrong length for a fixed-size field.
    WrongLength,
    ExpectedBytes,
    ExpectedList,
    /// Lists nested deeper than [`MAX_DEPTH`].
    TooDeep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item<'a> {
    /// A byte string's payload.
    Bytes(&'a [u8]),
    /// A list's payload: the concatenated encodings of its items.
    List(&'a [u8]),
}

/// A cursor over a sequence of encoded items: the payload of a list, or a whole input
/// (which must then hold exactly one item).
///
/// Its typed readers are inlined, so a caller keeps the cursor and each field in registers: out
/// of line, every call stored the cursor, returned its result through memory and saved the return
/// address, which cost more than the header it parsed.
#[derive(Debug, Clone)]
pub struct Decoder<'a> {
    rest: &'a [u8],
}

impl<'a> Decoder<'a> {
    pub fn new(input: &'a [u8]) -> Self {
        Self { rest: input }
    }

    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    /// The encodings of the items not read yet, as they lie in the input.
    pub fn remaining(&self) -> &'a [u8] {
        self.rest
    }

    /// The next item, its header checked; a list's contents are checked as they are read.
    #[inline(always)]
    pub fn item(&mut self) -> Result<Item<'a>, DecodeError> {
        self.item_encoded().map(|(item, _)| item)
    }

    /// The next item and its whole encoding, header included: what `rlp.encode` gives back
    /// for the decoded item, since a strict decode round-trips.
    #[inline(always)]
    pub fn item_encoded(&mut self) -> Result<(Item<'a>, &'a [u8]), DecodeError> {
        if self.rest.is_empty() {
            return Err(DecodeError::MissingItem);
        }
        let Split { item, whole, rest } = split_item(self.rest)?;
        self.rest = rest;
        Ok((item, whole))
    }

    #[inline(always)]
    pub fn bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        match self.item()? {
            Item::Bytes(payload) => Ok(payload),
            Item::List(_) => Err(DecodeError::ExpectedBytes),
        }
    }

    #[inline(always)]
    pub fn list(&mut self) -> Result<Decoder<'a>, DecodeError> {
        match self.item()? {
            Item::List(payload) => Ok(Decoder::new(payload)),
            Item::Bytes(_) => Err(DecodeError::ExpectedList),
        }
    }

    #[inline(always)]
    pub fn fixed_bytes<const N: usize>(&mut self) -> Result<&'a [u8; N], DecodeError> {
        self.bytes()?
            .try_into()
            .map_err(|_| DecodeError::WrongLength)
    }

    #[inline(always)]
    pub fn u64(&mut self) -> Result<u64, DecodeError> {
        let digits = self.integer(8)?;
        Ok(digits
            .iter()
            .fold(0u64, |value, digit| (value << 8) | u64::from(*digit)))
    }

    #[inline(always)]
    pub fn u256(&mut self) -> Result<U256, DecodeError> {
        U256::from_be_slice(self.integer(32)?).ok_or(DecodeError::IntegerTooWide)
    }

    /// The big-endian digits of a canonical integer of at most `max_bytes` bytes.
    #[inline(always)]
    fn integer(&mut self, max_bytes: usize) -> Result<&'a [u8], DecodeError> {
        let digits = self.bytes()?;
        if digits.first() == Some(&0) {
            return Err(DecodeError::IntegerLeadingZero);
        }
        if digits.len() > max_bytes {
            return Err(DecodeError::IntegerTooWide);
        }
        Ok(digits)
    }

    /// Steps over the next item, checking everything nested in it.
    pub fn skip(&mut self) -> Result<(), DecodeError> {
        if let Item::List(payload) = self.item()? {
            validate_items(payload, 1)?;
        }
        Ok(())
    }

    /// Fails when items are left: a list with more items than its type has fields, or
    /// bytes after a top-level item.
    pub fn finish(&self) -> Result<(), DecodeError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes)
        }
    }
}

/// The spec's `rlp.decode` without building the tree: `input` is exactly one item and every
/// item nested in it is canonical.
pub fn validate(input: &[u8]) -> Result<(), DecodeError> {
    let mut decoder = Decoder::new(input);
    decoder.skip()?;
    decoder.finish()
}

fn validate_items(mut payload: &[u8], depth: usize) -> Result<(), DecodeError> {
    if depth > MAX_DEPTH {
        return Err(DecodeError::TooDeep);
    }
    while !payload.is_empty() {
        let Split { item, rest, .. } = split_item(payload)?;
        if let Item::List(inner) = item {
            validate_items(inner, depth + 1)?;
        }
        payload = rest;
    }
    Ok(())
}

/// An item split off the front of its input.
struct Split<'a> {
    item: Item<'a>,
    /// The item's encoding, header included.
    whole: &'a [u8],
    /// The bytes after the item.
    rest: &'a [u8],
}

/// Splits the first item off `input`, checking its header the way `decode_item_length`,
/// `decode_to_bytes` and `decode_to_sequence` do. Inlined so the caller gets the item in
/// registers: returned through memory, the result cost as much to move as the header did to
/// parse.
#[inline(always)]
fn split_item(input: &[u8]) -> Result<Split<'_>, DecodeError> {
    let Some(&prefix) = input.first() else {
        return Err(DecodeError::Truncated);
    };
    match prefix {
        0x00..=0x7f => {
            let (whole, rest) = input.split_at_checked(1).ok_or(DecodeError::Truncated)?;
            let item = Item::Bytes(whole);
            Ok(Split { item, whole, rest })
        }
        0x80..=0xb7 => {
            let split = split_payload(input, 1, usize::from(prefix - 0x80), Item::Bytes)?;
            if let Item::Bytes([byte]) = split.item
                && *byte < 0x80
            {
                return Err(DecodeError::SingleByteWrapped);
            }
            Ok(split)
        }
        0xb8..=0xbf => {
            let length_bytes = usize::from(prefix - 0xb7);
            let payload_len = long_payload_len(input, length_bytes)?;
            split_payload(input, 1 + length_bytes, payload_len, Item::Bytes)
        }
        0xc0..=0xf7 => split_payload(input, 1, usize::from(prefix - 0xc0), Item::List),
        0xf8..=0xff => {
            let length_bytes = usize::from(prefix - 0xf7);
            let payload_len = long_payload_len(input, length_bytes)?;
            split_payload(input, 1 + length_bytes, payload_len, Item::List)
        }
    }
}

/// The item of `kind` whose header of `header_len` bytes starts `input`. Cannot wrap: a payload
/// is under 56 bytes, under 2^16 with a one- or two-byte length, or fitted in `input` by
/// [`long_payload_len_checked`].
#[inline(always)]
fn split_payload<'a>(
    input: &'a [u8],
    header_len: usize,
    payload_len: usize,
    kind: fn(&'a [u8]) -> Item<'a>,
) -> Result<Split<'a>, DecodeError> {
    let (whole, rest) = input
        .split_at_checked(header_len + payload_len)
        .ok_or(DecodeError::Truncated)?;
    let item = kind(whole.get(header_len..).unwrap_or_default());
    Ok(Split { item, whole, rest })
}

/// The payload length of a long form whose prefix starts `input`: `length_bytes` (1 to 8)
/// big-endian length bytes follow it, then the payload. A valid one- or two-byte length (a
/// payload under 64 KiB, as every witness node's) is read inline and [`split_payload`] fits the
/// payload in `input`; anything else, every failure included, goes to
/// [`long_payload_len_checked`].
#[inline(always)]
fn long_payload_len(input: &[u8], length_bytes: usize) -> Result<usize, DecodeError> {
    match (length_bytes, input) {
        (1, [_, length, ..]) if *length >= 56 => Ok(usize::from(*length)),
        (2, [_, high, low, ..]) if *high != 0 => Ok(usize::from(*high) << 8 | usize::from(*low)),
        _ => long_payload_len_checked(input, length_bytes),
    }
}

/// [`long_payload_len`] for any long form, with every check in the spec's order; the payload
/// must fit in `input`, so the caller's header and payload lengths cannot wrap.
#[cold]
#[inline(never)]
fn long_payload_len_checked(input: &[u8], length_bytes: usize) -> Result<usize, DecodeError> {
    let header_len = 1 + length_bytes;
    let length = input.get(1..header_len).ok_or(DecodeError::Truncated)?;
    if length.first() == Some(&0) {
        return Err(DecodeError::LengthLeadingZero);
    }
    let length = length
        .iter()
        .fold(0u64, |value, digit| (value << 8) | u64::from(*digit));
    if length < 56 {
        return Err(DecodeError::LongFormForShortPayload);
    }
    let length = usize::try_from(length).map_err(|_| DecodeError::Truncated)?;
    if length > input.len() - header_len {
        return Err(DecodeError::Truncated);
    }
    Ok(length)
}

/// Encoded size of the byte string `payload`.
pub fn bytes_len(payload: &[u8]) -> usize {
    match payload {
        [byte] if *byte < 0x80 => 1,
        _ => header_len(payload.len()) + payload.len(),
    }
}

/// Encoded size of a list whose items' encodings total `payload_len` bytes.
pub fn list_len(payload_len: usize) -> usize {
    header_len(payload_len) + payload_len
}

/// Size of a string or list header announcing `payload_len` bytes.
pub fn header_len(payload_len: usize) -> usize {
    if payload_len < 56 {
        1
    } else {
        1 + minimal_be(payload_len as u64).len()
    }
}

pub fn u64_len(value: u64) -> usize {
    bytes_len(minimal_be(value).as_slice())
}

pub fn u256_len(value: &U256) -> usize {
    match value.to_u64() {
        Some(small) => u64_len(small),
        None => 1 + value.byte_len(),
    }
}

pub fn write_bytes(out: &mut Vec<u8>, payload: &[u8]) {
    if let [byte] = payload
        && *byte < 0x80
    {
        out.push(*byte);
        return;
    }
    write_header(out, 0x80, payload.len());
    out.extend_from_slice(payload);
}

/// Writes the header of a list; the caller then writes items totalling `payload_len` bytes.
pub fn write_list_header(out: &mut Vec<u8>, payload_len: usize) {
    write_header(out, 0xc0, payload_len);
}

/// Writes the header of a byte string of `payload_len` bytes that is not a single byte below
/// 0x80 (those are their own encoding); the payload itself goes elsewhere, for a hash that
/// reads it where it lies.
pub fn write_bytes_header(out: &mut Vec<u8>, payload_len: usize) {
    write_header(out, 0x80, payload_len);
}

pub fn write_u64(out: &mut Vec<u8>, value: u64) {
    write_bytes(out, minimal_be(value).as_slice());
}

pub fn write_u256(out: &mut Vec<u8>, value: &U256) {
    let bytes = value.to_be_bytes();
    let digits = bytes.get(32 - value.byte_len()..).unwrap_or_default();
    write_bytes(out, digits);
}

/// An encoding of at most 9 bytes held inline: a header, or an integer of at most 8 bytes, for
/// a hash that reads the rest of its input where it lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Short {
    bytes: [u8; 9],
    len: usize,
}

impl Short {
    fn push(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }
}

/// The header of a list whose items' encodings total `payload_len` bytes.
pub fn list_header(payload_len: usize) -> Short {
    let mut out = Short {
        bytes: [0; 9],
        len: 0,
    };
    if payload_len < 56 {
        out.push(0xc0 + payload_len as u8);
        return out;
    }
    let length = minimal_be(payload_len as u64);
    out.push(0xc0 + 55 + length.len() as u8);
    length.as_slice().iter().for_each(|byte| out.push(*byte));
    out
}

/// `rlp.encode(value)` of an integer.
pub fn encode_u64(value: u64) -> Short {
    let mut out = Short {
        bytes: [0; 9],
        len: 0,
    };
    match minimal_be(value).as_slice() {
        [byte] if *byte < 0x80 => out.push(*byte),
        digits => {
            out.push(0x80 + digits.len() as u8);
            digits.iter().for_each(|digit| out.push(*digit));
        }
    }
    out
}

fn write_header(out: &mut Vec<u8>, short_offset: u8, payload_len: usize) {
    if payload_len < 56 {
        out.push(short_offset + payload_len as u8);
        return;
    }
    let length = minimal_be(payload_len as u64);
    out.push(short_offset + 55 + length.len() as u8);
    out.extend_from_slice(length.as_slice());
}

/// The big-endian bytes of `value` without leading zeros; empty for zero.
struct MinimalBe {
    bytes: [u8; 8],
    start: usize,
}

impl MinimalBe {
    fn as_slice(&self) -> &[u8] {
        self.bytes.get(self.start..).unwrap_or_default()
    }

    fn len(&self) -> usize {
        self.as_slice().len()
    }
}

fn minimal_be(value: u64) -> MinimalBe {
    MinimalBe {
        bytes: value.to_be_bytes(),
        start: (value.leading_zeros() / 8) as usize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex;
    use DecodeError::*;

    fn bytes(text: &str) -> Vec<u8> {
        hex::decode(text).unwrap()
    }

    /// ethereum/tests `RLPTests/invalidRLPTest.json`, plus canonicality cases written for
    /// this table; every verdict was checked against `ethereum_rlp` 0.1.6 `rlp.decode` (the
    /// spec's decoder at tests-zkevm@v21.0.1).
    const INVALID: &[(&str, &str, DecodeError)] = &[
        ("int32Overflow", "bf0f000000000000021111", Truncated),
        ("int32Overflow2", "ff0f000000000000021111", Truncated),
        ("wrongSizeList", "f80180", LongFormForShortPayload),
        ("wrongSizeList2", "f80100", LongFormForShortPayload),
        (
            "incorrectLengthInArray",
            "b9002100dc2b275d0f74e8a53e6f4ec61b27f24278820be3f82ea2110e582081b0565df0",
            LengthLeadingZero,
        ),
        (
            "randomRLP",
            "f861f83eb9002100dc2b275d0f74e8a53e6f4ec61b27f24278820be3f82ea2110e582081b0565df027b9\
             0015002d5ef8325ae4d034df55d4b58d0dfba64d61ddd17be00000b9001a00dae30907045a2f66fa36\
             f2bb8aa9029cbb0b8a7b3b5c435ab331",
            LengthLeadingZero,
        ),
        ("bytesShouldBeSingleByte00", "8100", SingleByteWrapped),
        ("bytesShouldBeSingleByte01", "8101", SingleByteWrapped),
        ("bytesShouldBeSingleByte7F", "817f", SingleByteWrapped),
        ("fakelonglist", "ff7fffffffffffffffff", Truncated),
        ("fakelonglist2", "ff800000000000000000", Truncated),
        ("fakelongblob", "bf7fffffffffffffffff", Truncated),
        ("fakelongblob2", "bf800000000000000000", Truncated),
        (
            "fakelongblobinlist",
            "f2bf7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
             ffffffffffffffffffff",
            Truncated,
        ),
        (
            "fakelonglistinlist",
            "f2ff7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
             ffffffffffffffffffff",
            Truncated,
        ),
        ("smallblob1byteshort", "82ff", Truncated),
        (
            "longblob1byteshort",
            "b840ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
             ffffffffffffffffffffffffffffffffffffffffffffff",
            Truncated,
        ),
        ("empty input", "", MissingItem),
        (
            "string length with a leading zero",
            "b90038",
            LengthLeadingZero,
        ),
        (
            "string long form for a 1-byte payload",
            "b80100",
            LongFormForShortPayload,
        ),
        ("string length zero in long form", "b800", LengthLeadingZero),
        (
            "list length with a leading zero",
            "f90038",
            LengthLeadingZero,
        ),
        ("list length zero in long form", "f800", LengthLeadingZero),
        ("trailing byte after a string", "8000", TrailingBytes),
        ("trailing byte after a list", "c000", TrailingBytes),
        ("two single bytes", "0506", TrailingBytes),
        ("item after a list", "c1c0c0", TrailingBytes),
        (
            "wrapped single byte inside a list",
            "c2810a",
            SingleByteWrapped,
        ),
        (
            "wrapped zero byte inside a list",
            "c28100",
            SingleByteWrapped,
        ),
        (
            "wrapped byte inside a nested list",
            "c58204008100",
            SingleByteWrapped,
        ),
        ("list payload longer than the input", "c38180", Truncated),
        ("item crossing its list's end", "c2820000", Truncated),
        ("nested list crossing its parent's end", "c2c2c0", Truncated),
        ("list header alone", "c1", Truncated),
        ("string header alone", "81", Truncated),
        ("long string header alone", "b8", Truncated),
        ("long list header alone", "f8", Truncated),
        ("long string length bytes cut short", "b901", Truncated),
        ("long list length bytes cut short", "f901", Truncated),
        ("zero length byte cut short", "b900", Truncated),
        (
            "short long-form length with no payload",
            "b801",
            LongFormForShortPayload,
        ),
        (
            "short long-form list length with no payload",
            "f837",
            LongFormForShortPayload,
        ),
        // Lengths near 2^64: the header and payload lengths together wrap past zero.
        ("string length 2^64-1", "bfffffffffffffffff00", Truncated),
        ("list length 2^64-1", "ffffffffffffffffff00", Truncated),
        (
            "string length 2^64-9",
            "bffffffffffffffff7000000000000000000",
            Truncated,
        ),
        (
            "list length 2^64-9",
            "fffffffffffffffff7000000000000000000",
            Truncated,
        ),
    ];

    /// Valid encodings: ethereum/tests `RLPTests/rlptest.json` and nesting cases, every one
    /// accepted by `ethereum_rlp` 0.1.6 `rlp.decode`.
    const VALID: &[&str] = &[
        "80",
        "00",
        "7f",
        "8180",
        "83646f67",
        "820001",
        "8f102030405060708090a0b0c0d0e0f2",
        "c0",
        "cc83646f6783676f6483636174",
        "c6827a77c10401",
        "c4c2c0c0c0",
        "c7c0c1c0c3c0c1c0",
        "c4c3c2c1c0",
        "c2c180",
        "c3c1c0c0",
        "f840cf84617364668471776572847a786376cf84617364668471776572847a786376cf846173646684\
         71776572847a786376cf84617364668471776572847a786376",
    ];

    #[test]
    fn rlp_rejects_what_the_spec_rejects() {
        for (name, encoded, error) in INVALID {
            let encoded = bytes(encoded);
            assert_eq!(validate(&encoded), Err(*error), "{name}");
        }
    }

    #[test]
    fn rlp_accepts_what_the_spec_accepts() {
        for encoded in VALID {
            assert_eq!(validate(&bytes(encoded)), Ok(()), "{encoded}");
        }
        let mut long_string = bytes("b838");
        long_string.extend([0u8; 56]);
        assert_eq!(validate(&long_string), Ok(()));
        let mut long_list = bytes("f838");
        long_list.extend([0xc0u8; 56]);
        assert_eq!(validate(&long_list), Ok(()));
        let mut short_in_long_form = bytes("b837");
        short_in_long_form.extend([0u8; 55]);
        assert_eq!(validate(&short_in_long_form), Err(LongFormForShortPayload));
    }

    #[test]
    fn rlp_integers_are_canonical_and_bounded() {
        // `rlp.decode_to(U64 | U256, ...)` verdicts from `ethereum_rlp` 0.1.6, including its
        // own json_loader/test_rlp.py vectors.
        let u64_of = |text: &str| Decoder::new(&bytes(text)).u64();
        let u256_of = |text: &str| Decoder::new(&bytes(text)).u256();
        assert_eq!(u64_of("80"), Ok(0));
        assert_eq!(u64_of("01"), Ok(1));
        assert_eq!(u64_of("7f"), Ok(0x7f));
        assert_eq!(u64_of("8180"), Ok(0x80));
        assert_eq!(u64_of("820100"), Ok(0x100));
        assert_eq!(u64_of("88ffffffffffffffff"), Ok(u64::MAX));
        assert_eq!(u64_of("00"), Err(IntegerLeadingZero));
        assert_eq!(u64_of("820001"), Err(IntegerLeadingZero));
        assert_eq!(u64_of("83000001"), Err(IntegerLeadingZero));
        assert_eq!(u64_of("89010000000000000000"), Err(IntegerTooWide));
        assert_eq!(u64_of("8101"), Err(SingleByteWrapped));
        assert_eq!(u64_of("c0"), Err(ExpectedBytes));
        assert_eq!(u256_of("89010000000000000000"), Ok(U256([0, 1, 0, 0])));
        let mut max = bytes("a0");
        max.extend([0xff; 32]);
        assert_eq!(Decoder::new(&max).u256(), Ok(U256::MAX));
        let mut too_wide = bytes("a101");
        too_wide.extend([0; 32]);
        assert_eq!(Decoder::new(&too_wide).u256(), Err(IntegerTooWide));
        let mut leading_zero = bytes("a0");
        leading_zero.extend([0; 31]);
        leading_zero.push(1);
        assert_eq!(Decoder::new(&leading_zero).u256(), Err(IntegerLeadingZero));
    }

    #[test]
    fn rlp_decoder_reads_fields_and_counts_them() {
        // multilist from rlptest.json: ["zw", [4], 1].
        let encoded = bytes("c6827a77c10401");
        let mut outer = Decoder::new(&encoded);
        let mut fields = outer.list().unwrap();
        assert_eq!(fields.bytes(), Ok(&b"zw"[..]));
        let mut inner = fields.list().unwrap();
        assert_eq!(inner.u64(), Ok(4));
        assert_eq!(inner.finish(), Ok(()));
        assert_eq!(fields.u64(), Ok(1));
        assert_eq!(fields.finish(), Ok(()));
        assert_eq!(fields.u64(), Err(MissingItem));
        assert_eq!(outer.finish(), Ok(()));

        let mut short = Decoder::new(&encoded).list().unwrap();
        short.skip().unwrap();
        assert_eq!(short.finish(), Err(TrailingBytes));
        assert_eq!(Decoder::new(&encoded).bytes(), Err(ExpectedBytes));
        assert_eq!(Decoder::new(&bytes("8100")).skip(), Err(SingleByteWrapped));
    }

    #[test]
    fn rlp_item_encoded_is_the_item_with_its_header() {
        // ["zw", [4], 1], then a list of 56 bytes, whose header takes two bytes.
        let encoded = bytes("c6827a77c10401");
        let mut fields = Decoder::new(&encoded).list().unwrap();
        assert_eq!(
            fields.item_encoded(),
            Ok((Item::Bytes(&b"zw"[..]), &bytes("827a77")[..]))
        );
        assert_eq!(
            fields.item_encoded(),
            Ok((Item::List(&[0x04][..]), &bytes("c104")[..]))
        );
        assert_eq!(
            fields.item_encoded(),
            Ok((Item::Bytes(&[0x01][..]), &[0x01][..]))
        );
        assert_eq!(fields.item_encoded(), Err(MissingItem));
        let mut long = bytes("f838");
        long.extend([0x01; 56]);
        let (item, whole) = Decoder::new(&long).item_encoded().unwrap();
        assert_eq!(item, Item::List(&long[2..]));
        assert_eq!(whole, &long[..]);
        assert_eq!(
            Decoder::new(&bytes("c2810a"))
                .item_encoded()
                .map(|(_, whole)| whole.len()),
            Ok(3)
        );
        assert_eq!(
            Decoder::new(&bytes("8100")).item_encoded(),
            Err(SingleByteWrapped)
        );
    }

    #[test]
    fn rlp_inline_headers_and_integers_match_the_writers() {
        for len in [0usize, 1, 55, 56, 255, 256, 65_535, 65_536, 1 << 40] {
            let mut expected = Vec::new();
            write_list_header(&mut expected, len);
            assert_eq!(list_header(len).as_slice(), expected.as_slice(), "{len}");
        }
        for value in [0u64, 1, 0x7f, 0x80, 0xff, 0x100, 1 << 56, u64::MAX] {
            let mut expected = Vec::new();
            write_u64(&mut expected, value);
            assert_eq!(encode_u64(value).as_slice(), expected.as_slice(), "{value}");
        }
    }

    #[test]
    fn rlp_remaining_is_the_unread_items_as_they_lie() {
        let encoded = bytes("c6827a77c10401");
        let mut fields = Decoder::new(&encoded).list().unwrap();
        assert_eq!(fields.remaining(), &encoded[1..]);
        fields.bytes().unwrap();
        assert_eq!(fields.remaining(), &bytes("c10401")[..]);
        fields.skip().unwrap();
        fields.u64().unwrap();
        assert_eq!(fields.remaining(), &[] as &[u8]);
    }

    #[test]
    fn rlp_fixed_bytes_need_the_exact_length() {
        let mut encoded = bytes("94");
        encoded.extend([0xaa; 20]);
        assert_eq!(Decoder::new(&encoded).fixed_bytes::<20>(), Ok(&[0xaa; 20]));
        assert_eq!(Decoder::new(&encoded).fixed_bytes::<32>(), Err(WrongLength));
        assert_eq!(
            Decoder::new(&bytes("80")).fixed_bytes::<20>(),
            Err(WrongLength)
        );
    }

    #[test]
    fn rlp_skip_checks_what_it_steps_over_up_to_max_depth() {
        let nested = |depth: usize| {
            let mut encoded = Vec::new();
            for _ in 0..depth {
                let mut wrapped = Vec::with_capacity(list_len(encoded.len()));
                write_list_header(&mut wrapped, encoded.len());
                wrapped.extend_from_slice(&encoded);
                encoded = wrapped;
            }
            encoded
        };
        assert_eq!(validate(&nested(MAX_DEPTH)), Ok(()));
        assert_eq!(validate(&nested(MAX_DEPTH + 1)), Err(TooDeep));
        let mut ignored_but_malformed = bytes("c3c28100");
        assert_eq!(
            Decoder::new(&ignored_but_malformed).skip(),
            Err(SingleByteWrapped)
        );
        ignored_but_malformed[3] = 0x80;
        assert_eq!(validate(&ignored_but_malformed), Ok(()));
    }

    /// The spec's `decode_item_length`, `decode_to_bytes` and `decode_to_sequence` read one
    /// header at a time with no regard for cost: the oracle [`split_item`] must agree with on
    /// every input, error variant and slice positions included.
    fn reference_split_item(input: &[u8]) -> Result<(Item<'_>, &[u8]), DecodeError> {
        fn take(input: &[u8], len: usize) -> Result<(&[u8], &[u8]), DecodeError> {
            input.split_at_checked(len).ok_or(Truncated)
        }
        fn take_long(input: &[u8], length_bytes: usize) -> Result<(&[u8], &[u8]), DecodeError> {
            let (length, rest) = take(input, length_bytes)?;
            if length.first() == Some(&0) {
                return Err(LengthLeadingZero);
            }
            let length = length
                .iter()
                .fold(0u64, |value, digit| (value << 8) | u64::from(*digit));
            if length < 56 {
                return Err(LongFormForShortPayload);
            }
            let length = usize::try_from(length).map_err(|_| Truncated)?;
            take(rest, length)
        }
        let Some((&prefix, rest)) = input.split_first() else {
            return Err(Truncated);
        };
        match prefix {
            0x00..=0x7f => {
                let (byte, after) = take(input, 1)?;
                Ok((Item::Bytes(byte), after))
            }
            0x80..=0xb7 => {
                let (payload, after) = take(rest, usize::from(prefix - 0x80))?;
                if let [byte] = payload
                    && *byte < 0x80
                {
                    return Err(SingleByteWrapped);
                }
                Ok((Item::Bytes(payload), after))
            }
            0xb8..=0xbf => {
                let (payload, after) = take_long(rest, usize::from(prefix - 0xb7))?;
                Ok((Item::Bytes(payload), after))
            }
            0xc0..=0xf7 => {
                let (payload, after) = take(rest, usize::from(prefix - 0xc0))?;
                Ok((Item::List(payload), after))
            }
            0xf8..=0xff => {
                let (payload, after) = take_long(rest, usize::from(prefix - 0xf7))?;
                Ok((Item::List(payload), after))
            }
        }
    }

    fn reference_validate_items(mut payload: &[u8], depth: usize) -> Result<(), DecodeError> {
        if depth > MAX_DEPTH {
            return Err(TooDeep);
        }
        while !payload.is_empty() {
            let (item, rest) = reference_split_item(payload)?;
            if let Item::List(inner) = item {
                reference_validate_items(inner, depth + 1)?;
            }
            payload = rest;
        }
        Ok(())
    }

    fn reference_validate(input: &[u8]) -> Result<(), DecodeError> {
        let (item, rest) = match input {
            [] => return Err(MissingItem),
            _ => reference_split_item(input)?,
        };
        if let Item::List(inner) = item {
            reference_validate_items(inner, 1)?;
        }
        if rest.is_empty() {
            Ok(())
        } else {
            Err(TrailingBytes)
        }
    }

    /// The same bytes at the same place in the input.
    fn same(a: &[u8], b: &[u8]) -> bool {
        a.as_ptr() == b.as_ptr() && a.len() == b.len()
    }

    fn same_item(a: Item<'_>, b: Item<'_>) -> bool {
        match (a, b) {
            (Item::Bytes(a), Item::Bytes(b)) | (Item::List(a), Item::List(b)) => same(a, b),
            _ => false,
        }
    }

    /// Reads `input` as a list payload with [`Decoder`] and with the reference, item by item
    /// and into every nested list, and checks both make the same reads and stop on the same
    /// error; then the same for [`validate`]. Returns the number of headers compared.
    fn agree_with_reference(input: &[u8]) -> usize {
        assert_eq!(
            validate(input),
            reference_validate(input),
            "{}",
            hex::encode(input)
        );
        let mut compared = 1;
        let mut pending = vec![input];
        while let Some(payload) = pending.pop() {
            let mut decoder = Decoder::new(payload);
            let mut rest = payload;
            loop {
                compared += 1;
                let new = decoder.item_encoded();
                let old = match rest {
                    [] => Err(MissingItem),
                    _ => reference_split_item(rest),
                };
                match (new, old) {
                    (Ok((item, whole)), Ok((old_item, old_rest))) => {
                        let used = rest.len() - old_rest.len();
                        assert!(same_item(item, old_item), "{}", hex::encode(input));
                        assert!(same(whole, &rest[..used]), "{}", hex::encode(input));
                        assert!(
                            same(decoder.remaining(), old_rest),
                            "{}",
                            hex::encode(input)
                        );
                        if let Item::List(inner) = item {
                            pending.push(inner);
                        }
                        rest = old_rest;
                    }
                    (Err(error), Err(old_error)) => {
                        assert_eq!(error, old_error, "{}", hex::encode(input));
                        assert!(same(decoder.remaining(), rest), "{}", hex::encode(input));
                        break;
                    }
                    (new, old) => panic!("{}: {new:?} against {old:?}", hex::encode(input)),
                }
            }
        }
        compared
    }

    /// xorshift64*, seeded, so a failure reproduces.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }

        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.next() as u8).collect()
        }
    }

    /// The first bytes of every header class and of each class's boundaries.
    const PREFIXES: &[u8] = &[
        0x00, 0x01, 0x7f, 0x80, 0x81, 0x82, 0xa0, 0xb7, 0xb8, 0xb9, 0xba, 0xbe, 0xbf, 0xc0, 0xc1,
        0xe1, 0xf7, 0xf8, 0xf9, 0xfa, 0xfe, 0xff,
    ];

    /// A canonical item shaped like the trie and transaction encodings: single bytes, short and
    /// 32-byte strings, strings across the 56-byte boundary, and lists of up to 17 items.
    fn random_item(rng: &mut Rng, depth: usize) -> Vec<u8> {
        let mut out = Vec::new();
        match rng.below(if depth == 0 { 5 } else { 6 }) {
            0 => write_bytes(&mut out, &[rng.next() as u8 & 0x7f]),
            1 => write_bytes(&mut out, &[]),
            2 => write_bytes(&mut out, &rng.bytes(32)),
            3 => {
                let len = rng.below(70);
                write_bytes(&mut out, &rng.bytes(len));
            }
            4 => {
                let len = 50 + rng.below(300);
                write_bytes(&mut out, &rng.bytes(len));
            }
            _ => {
                let count = [0, 1, 2, 3, 16, 17, 18][rng.below(7)];
                let items: Vec<Vec<u8>> = (0..count).map(|_| random_item(rng, depth - 1)).collect();
                write_list_header(&mut out, items.iter().map(Vec::len).sum());
                items.iter().for_each(|item| out.extend(item));
            }
        }
        out
    }

    fn mutate(rng: &mut Rng, encoded: &mut Vec<u8>) {
        let at = rng.below(encoded.len() + 1);
        match rng.below(8) {
            0 if at < encoded.len() => encoded[at] = rng.next() as u8,
            1 if at < encoded.len() => encoded[at] = PREFIXES[rng.below(PREFIXES.len())],
            2 if at < encoded.len() => encoded[at] = encoded[at].wrapping_add(1),
            3 if at < encoded.len() => encoded[at] = encoded[at].wrapping_sub(1),
            4 => encoded.truncate(at),
            5 => encoded.insert(at, 0),
            6 => {
                let extra = rng.below(4) + 1;
                encoded.extend(rng.bytes(extra));
            }
            7 if at < encoded.len() => {
                let wrapped = encoded[at] & 0x7f;
                encoded.splice(at..=at, [0x81, wrapped]);
            }
            _ => encoded.truncate(encoded.len().saturating_sub(1)),
        }
    }

    #[test]
    fn rlp_split_item_agrees_with_the_reference_on_a_million_inputs() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut cases = 0;
        let mut compared = 0;
        while cases < 1_000_000 {
            // Raw bytes after a chosen prefix: every header class with any length bytes.
            let mut raw = vec![PREFIXES[rng.below(PREFIXES.len())]];
            let len = rng.below(12);
            raw.extend(rng.bytes(len));
            compared += agree_with_reference(&raw);
            // A canonical item, then up to three mutations of it.
            let mut encoded = random_item(&mut rng, 3);
            compared += agree_with_reference(&encoded);
            for _ in 0..3 {
                mutate(&mut rng, &mut encoded);
                compared += agree_with_reference(&encoded);
            }
            cases += 5;
        }
        assert!(
            compared > 2 * cases,
            "{compared} headers over {cases} inputs"
        );
    }

    enum Value {
        Bytes(Vec<u8>),
        Integer(U256),
        List(Vec<Value>),
    }

    fn encoded_len(value: &Value) -> usize {
        match value {
            Value::Bytes(payload) => bytes_len(payload),
            Value::Integer(integer) => u256_len(integer),
            Value::List(items) => list_len(items.iter().map(encoded_len).sum()),
        }
    }

    fn write(out: &mut Vec<u8>, value: &Value) {
        match value {
            Value::Bytes(payload) => write_bytes(out, payload),
            Value::Integer(integer) => write_u256(out, integer),
            Value::List(items) => {
                write_list_header(out, items.iter().map(encoded_len).sum());
                items.iter().for_each(|item| write(out, item));
            }
        }
    }

    fn text(s: &str) -> Value {
        Value::Bytes(s.as_bytes().to_vec())
    }

    fn int(n: u64) -> Value {
        Value::Integer(U256::from_u64(n))
    }

    #[test]
    fn rlp_encoding_matches_rlptest_and_fits_its_reserved_size() {
        // ethereum/tests RLPTests/rlptest.json inputs and outputs.
        let lorem55 = "Lorem ipsum dolor sit amet, consectetur adipisicing eli";
        let lorem56 = "Lorem ipsum dolor sit amet, consectetur adipisicing elit";
        let abc = || Value::List(vec![text("asdf"), text("qwer"), text("zxcv")]);
        let cases: Vec<(Value, String)> = vec![
            (text(""), "80".into()),
            (Value::Bytes(vec![0]), "00".into()),
            (Value::Bytes(vec![0x7f]), "7f".into()),
            (text("dog"), "83646f67".into()),
            (
                text(lorem55),
                format!("b7{}", hex::encode(lorem55.as_bytes())),
            ),
            (
                text(lorem56),
                format!("b838{}", hex::encode(lorem56.as_bytes())),
            ),
            (int(0), "80".into()),
            (int(1), "01".into()),
            (int(16), "10".into()),
            (int(127), "7f".into()),
            (int(128), "8180".into()),
            (int(1000), "8203e8".into()),
            (int(100000), "830186a0".into()),
            (
                Value::Integer(U256([0x8090_a0b0_c0d0_e0f2, 0x0010_2030_4050_6070, 0, 0])),
                "8f102030405060708090a0b0c0d0e0f2".into(),
            ),
            (Value::List(vec![]), "c0".into()),
            (
                Value::List(vec![text("dog"), text("god"), text("cat")]),
                "cc83646f6783676f6483636174".into(),
            ),
            (
                Value::List(vec![text("zw"), Value::List(vec![int(4)]), int(1)]),
                "c6827a77c10401".into(),
            ),
            (
                Value::List(vec![
                    Value::List(vec![Value::List(vec![]), Value::List(vec![])]),
                    Value::List(vec![]),
                ]),
                "c4c2c0c0c0".into(),
            ),
            (
                Value::List(vec![abc(), abc(), abc(), abc()]),
                format!("f840{}", ["cf84617364668471776572847a786376"; 4].concat()),
            ),
        ];
        for (value, expected) in cases {
            let size = encoded_len(&value);
            let mut out = Vec::with_capacity(size);
            let reserved = out.capacity();
            write(&mut out, &value);
            assert_eq!(hex::encode(&out), expected);
            assert_eq!(out.len(), size, "{expected}: size and write disagree");
            assert_eq!(
                out.capacity(),
                reserved,
                "{expected}: the write reallocated"
            );
            assert_eq!(validate(&out), Ok(()), "{expected}");
        }
    }

    #[test]
    fn rlp_bytes_header_is_the_head_of_the_string_encoding() {
        for payload_len in [0usize, 2, 55, 56, 255, 256, 65_536] {
            let payload = vec![0xab; payload_len];
            let mut whole = Vec::new();
            write_bytes(&mut whole, &payload);
            let mut header = Vec::new();
            write_bytes_header(&mut header, payload_len);
            assert_eq!(header.len(), header_len(payload_len));
            assert_eq!([header, payload].concat(), whole, "{payload_len}");
        }
    }

    #[test]
    fn rlp_long_lengths_round_trip() {
        for payload_len in [55usize, 56, 255, 256, 65535, 65536, 1 << 20] {
            let payload = vec![0xab; payload_len];
            let mut out = Vec::with_capacity(bytes_len(&payload));
            write_bytes(&mut out, &payload);
            assert_eq!(out.len(), bytes_len(&payload));
            assert_eq!(Decoder::new(&out).bytes(), Ok(payload.as_slice()));
            let mut list = Vec::with_capacity(list_len(payload_len));
            write_list_header(&mut list, payload_len);
            list.extend(core::iter::repeat_n(0x01, payload_len));
            assert_eq!(list.len(), list_len(payload_len));
            assert_eq!(validate(&list), Ok(()));
        }
        for value in [0u64, 1, 0x7f, 0x80, 0xff, 0x100, u64::MAX] {
            let mut out = Vec::new();
            write_u64(&mut out, value);
            assert_eq!(out.len(), u64_len(value));
            assert_eq!(Decoder::new(&out).u64(), Ok(value));
            let wide = U256::from_u64(value).shift_left(U256::from_u64(64));
            let mut out = Vec::new();
            write_u256(&mut out, &wide);
            assert_eq!(out.len(), u256_len(&wide));
            assert_eq!(Decoder::new(&out).u256(), Ok(wide));
        }
    }
}
