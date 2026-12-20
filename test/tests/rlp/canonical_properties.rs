//! Canonical encoding, length and framing properties of `ethrex_rlp`, checked with proptest,
//! against `alloy_rlp` and against the RLP vectors of ethereum/tests.
//!
//! RLP gives every value exactly one encoding. A decoder that also accepts a quasi-encoding
//! (a header or a scalar RLP does not allow, as classified in "Ethereum's Recursive Length Prefix
//! in ACL2", arXiv:2009.13769) lets two byte strings stand for the same value. The properties
//! below hold the decoders of the types they check (those `check_canonical_all` lists) to that:
//! whatever one accepts is the encoding of what it returns. Not every decoder of the crate
//! does: the one of `IpAddr`, for instance, decodes a 16-byte IPv4-mapped IPv6 address
//! (`::ffff:a.b.c.d`) as the IPv4 address, which encodes in 4 bytes, so it is not checked here.

use bytes::{BufMut, Bytes};
use ethereum_types::U256;
use ethrex_rlp::decode::{
    RLPDecode, RlpItemKind, decode_rlp_item, get_item_with_prefix, get_rlp_bytes_item_payload,
    is_encoded_as_bytes, is_long_string_prefix,
};
use ethrex_rlp::encode::{RLPEncode, bytes_length, encode_length, list_length};
use ethrex_rlp::error::RLPDecodeError;
use ethrex_rlp::structs::Decoder;
use num_bigint::BigUint;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::Value;
use std::any::type_name;
use std::fmt::Debug;

// --- Any RLP value ---

/// Any RLP value: a byte string or a list of values. It decodes every canonical encoding, so it
/// fails only on input that is not one.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Bytes(Vec<u8>),
    List(Vec<Item>),
}

impl RLPEncode for Item {
    fn encode(&self, buf: &mut dyn BufMut) {
        match self {
            Item::Bytes(bytes) => bytes.as_slice().encode(buf),
            Item::List(items) => items.encode(buf),
        }
    }
}

impl RLPDecode for Item {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (is_list, payload, rest) = decode_rlp_item(rlp)?;
        if is_list {
            let (items, rest) = Vec::<Item>::decode_unfinished(rlp)?;
            Ok((Item::List(items), rest))
        } else {
            Ok((Item::Bytes(payload.to_vec()), rest))
        }
    }
}

/// Decodes the next item of `buf` with `alloy_rlp`, the reference decoder.
fn alloy_decode_item(buf: &mut &[u8]) -> alloy_rlp::Result<Item> {
    let header = alloy_rlp::Header::decode(buf)?;
    // A single byte below 0x80 is its own payload: `Header::decode` leaves it in `buf`.
    let (mut payload, rest) = buf
        .split_at_checked(header.payload_length)
        .ok_or(alloy_rlp::Error::InputTooShort)?;
    *buf = rest;
    if !header.list {
        return Ok(Item::Bytes(payload.to_vec()));
    }
    let mut items = Vec::new();
    while !payload.is_empty() {
        items.push(alloy_decode_item(&mut payload)?);
    }
    Ok(Item::List(items))
}

/// The item `alloy_rlp` decodes from exactly `input`, or `None` if it rejects it.
fn alloy_decode_item_exact(input: &[u8]) -> Option<Item> {
    let mut buf = input;
    let item = alloy_decode_item(&mut buf).ok()?;
    buf.is_empty().then_some(item)
}

/// Encodes `item` with `alloy_rlp`.
fn alloy_encode_item(item: &Item, out: &mut Vec<u8>) {
    match item {
        Item::Bytes(bytes) => alloy_rlp::Encodable::encode(bytes.as_slice(), out),
        Item::List(items) => {
            let mut payload = Vec::new();
            for item in items {
                alloy_encode_item(item, &mut payload);
            }
            alloy_rlp::Header {
                list: true,
                payload_length: payload.len(),
            }
            .encode(out);
            out.extend_from_slice(&payload);
        }
    }
}

/// Big-endian bytes of `value` without leading zeros (none for zero).
fn minimal_be(value: u128) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(16);
    bytes[start..].to_vec()
}

// --- Strategies ---

/// Integers of every byte width: uniform sampling almost always gives the full width.
macro_rules! uint_of_any_width {
    ($t:ty) => {
        (any::<$t>(), 0..=<$t>::BITS)
            .prop_map(|(value, bits)| value.checked_shr(<$t>::BITS - bits).unwrap_or(0))
    };
}

fn u256_strategy() -> impl Strategy<Value = U256> {
    (any::<[u8; 32]>(), 0..=32usize)
        .prop_map(|(bytes, width)| U256::from_big_endian(&bytes[..width]))
}

/// Byte strings around the lengths where the header changes form: one byte (its own encoding
/// below 0x80), 55 and 56 bytes (short and long form), 255 and 256 bytes (one and two length
/// bytes).
fn bytes_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        vec(any::<u8>(), 0..=2),
        vec(any::<u8>(), 54..=57),
        vec(any::<u8>(), 254..=257),
        vec(any::<u8>(), 0..=80),
    ]
}

fn item_strategy() -> impl Strategy<Value = Item> {
    bytes_strategy()
        .prop_map(Item::Bytes)
        .prop_recursive(4, 48, 8, |inner| vec(inner, 0..8).prop_map(Item::List))
}

/// Bytes that follow an item in its input.
fn suffix_strategy() -> impl Strategy<Value = Vec<u8>> {
    vec(any::<u8>(), 0..4)
}

/// A one-byte change to an encoding.
#[derive(Debug, Clone)]
enum Mutation {
    Replace(Index, u8),
    Insert(Index, u8),
    Remove(Index),
    Truncate(Index),
    Append(Vec<u8>),
}

fn mutation_strategy() -> impl Strategy<Value = Mutation> {
    prop_oneof![
        (any::<Index>(), any::<u8>()).prop_map(|(at, byte)| Mutation::Replace(at, byte)),
        (any::<Index>(), any::<u8>()).prop_map(|(at, byte)| Mutation::Insert(at, byte)),
        any::<Index>().prop_map(Mutation::Remove),
        any::<Index>().prop_map(Mutation::Truncate),
        vec(any::<u8>(), 1..4).prop_map(Mutation::Append),
    ]
}

fn mutate(mut bytes: Vec<u8>, mutations: &[Mutation]) -> Vec<u8> {
    for mutation in mutations {
        match mutation {
            Mutation::Replace(at, byte) if !bytes.is_empty() => {
                let at = at.index(bytes.len());
                bytes[at] = *byte;
            }
            Mutation::Insert(at, byte) => {
                let at = at.index(bytes.len() + 1);
                bytes.insert(at, *byte);
            }
            Mutation::Remove(at) if !bytes.is_empty() => {
                let at = at.index(bytes.len());
                bytes.remove(at);
            }
            Mutation::Truncate(at) if !bytes.is_empty() => {
                let at = at.index(bytes.len());
                bytes.truncate(at);
            }
            Mutation::Append(tail) => bytes.extend_from_slice(tail),
            _ => {}
        }
    }
    bytes
}

/// A header RLP does not allow. Each one has a canonical alternative, so a decoder that accepts
/// it gives the item a second encoding.
#[derive(Debug, Clone, Copy)]
enum Defect {
    /// A byte below 0x80 wrapped in a one-byte string: `0x81 0x05` instead of `0x05`.
    WrappedSingleByte,
    /// A payload of fewer than 56 bytes in the long form: `0xb8 0x03 ..` instead of `0x83 ..`.
    LongFormShortPayload,
    /// The payload length with a leading zero byte: `0xb9 0x00 0x38 ..` instead of `0xb8 0x38 ..`,
    /// or `0xb8 0x00` instead of `0x80`.
    LeadingZeroLength,
}

fn defect_strategy() -> impl Strategy<Value = Defect> {
    prop_oneof![
        Just(Defect::WrappedSingleByte),
        Just(Defect::LongFormShortPayload),
        Just(Defect::LeadingZeroLength),
    ]
}

/// Whether `defect` applies to `item`'s own header.
fn takes_defect(item: &Item, defect: Defect) -> bool {
    match (defect, item) {
        (Defect::WrappedSingleByte, Item::Bytes(bytes)) => {
            matches!(bytes.as_slice(), [byte] if *byte < 0x80)
        }
        (Defect::WrappedSingleByte, Item::List(_)) => false,
        (Defect::LongFormShortPayload, item) => payload_length(item) < 56,
        (Defect::LeadingZeroLength, _) => true,
    }
}

fn payload_length(item: &Item) -> usize {
    match item {
        Item::Bytes(bytes) => bytes.len(),
        Item::List(items) => items.iter().map(RLPEncode::length).sum(),
    }
}

fn count_defect_targets(item: &Item, defect: Defect) -> usize {
    let own = usize::from(takes_defect(item, defect));
    match item {
        Item::Bytes(_) => own,
        Item::List(items) => {
            own + items
                .iter()
                .map(|item| count_defect_targets(item, defect))
                .sum::<usize>()
        }
    }
}

/// Encodes `item` canonically except for the `target`-th node, in pre-order, that `defect` applies
/// to: that one gets `defect` in its header. `None` if no node takes `defect`.
fn quasi_encode(item: &Item, defect: Defect, target: Index) -> Option<Vec<u8>> {
    let targets = count_defect_targets(item, defect);
    if targets == 0 {
        return None;
    }
    let mut remaining = Some(target.index(targets));
    let mut out = Vec::new();
    write_quasi(item, defect, &mut remaining, &mut out);
    assert_eq!(remaining, None);
    Some(out)
}

fn write_quasi(item: &Item, defect: Defect, remaining: &mut Option<usize>, out: &mut Vec<u8>) {
    let here = takes_defect(item, defect) && *remaining == Some(0);
    if takes_defect(item, defect) {
        *remaining = remaining.and_then(|left| left.checked_sub(1));
    }
    let (payload, is_list) = match item {
        Item::Bytes(bytes) => (bytes.clone(), false),
        Item::List(items) => {
            let mut payload = Vec::new();
            for item in items {
                write_quasi(item, defect, remaining, &mut payload);
            }
            (payload, true)
        }
    };
    if !here {
        if is_list {
            encode_length(payload.len(), out);
        } else if !matches!(payload.as_slice(), [byte] if *byte < 0x80) {
            // A canonical string header, written alone: `encode_length` writes list headers.
            let mut string = Vec::new();
            payload.as_slice().encode(&mut string);
            let header_length = string.len() - payload.len();
            out.extend_from_slice(&string[..header_length]);
        }
        out.extend_from_slice(&payload);
        return;
    }
    let long_base: u8 = if is_list { 0xf7 } else { 0xb7 };
    let length = minimal_be(payload.len() as u128);
    match defect {
        Defect::WrappedSingleByte => out.push(0x81),
        Defect::LongFormShortPayload => {
            out.push(long_base + 1);
            out.push(u8::try_from(payload.len()).unwrap());
        }
        Defect::LeadingZeroLength => {
            out.push(long_base + 1 + u8::try_from(length.len()).unwrap());
            out.push(0);
            out.extend_from_slice(&length);
        }
    }
    out.extend_from_slice(&payload);
}

// --- Checks ---

/// Round trip, `length()`, appending to a buffer, decoding with any bytes after the item, and
/// rejecting the item cut short.
fn check_value<T>(value: &T, suffix: &[u8])
where
    T: RLPEncode + RLPDecode + PartialEq + Debug,
{
    let encoded = value.encode_to_vec();
    let decoded = T::decode(&encoded)
        .unwrap_or_else(|err| panic!("{value:?} does not decode from {encoded:02x?}: {err}"));
    assert_eq!(&decoded, value, "{encoded:02x?}");
    assert_eq!(value.length(), encoded.len(), "length() of {value:?}");

    // Encoding appends to the buffer and leaves what it held untouched.
    let mut buf = suffix.to_vec();
    value.encode(&mut buf);
    assert_eq!(buf, [suffix, &encoded].concat());

    // Decoding stops at the end of the item.
    let input = [encoded.as_slice(), suffix].concat();
    let (decoded, rest) = T::decode_unfinished(&input)
        .unwrap_or_else(|err| panic!("{value:?} does not decode from {input:02x?}: {err}"));
    assert_eq!(&decoded, value);
    assert_eq!(rest, suffix);
    if !suffix.is_empty() {
        assert_eq!(T::decode(&input), Err(RLPDecodeError::InvalidLength));
    }

    for length in 0..encoded.len() {
        assert!(
            T::decode_unfinished(&encoded[..length]).is_err(),
            "{} accepts {length} bytes of {encoded:02x?}",
            type_name::<T>()
        );
    }
}

/// Whatever `T` decodes from `input` is encoded as the bytes it read: all of `input` for
/// `decode`, and everything before the rest it returns for `decode_unfinished`, a rest that is a
/// strict suffix of `input`. Returns whether `T::decode` accepts `input`.
fn check_canonical<T>(input: &[u8]) -> bool
where
    T: RLPEncode + RLPDecode + Debug,
{
    let accepted = match T::decode(input) {
        Ok(value) => {
            assert_eq!(
                value.encode_to_vec(),
                input,
                "{} decodes {input:02x?} as {value:?}",
                type_name::<T>()
            );
            true
        }
        Err(_) => false,
    };
    if let Ok((value, rest)) = T::decode_unfinished(input) {
        assert!(rest.len() < input.len(), "{input:02x?}");
        let read = input.len() - rest.len();
        assert!(std::ptr::eq(rest, &input[read..]));
        assert_eq!(
            value.encode_to_vec(),
            &input[..read],
            "{} decodes {input:02x?} as {value:?}",
            type_name::<T>()
        );
    }
    accepted
}

/// [`check_canonical`] for one type.
type CanonicalCheck = fn(&[u8]) -> bool;

/// [`check_canonical`] for every type under test. Returns the types that accept `input`.
fn check_canonical_all(input: &[u8]) -> Vec<&'static str> {
    let checks: [(&str, CanonicalCheck); 23] = [
        ("bool", check_canonical::<bool>),
        ("u8", check_canonical::<u8>),
        ("u16", check_canonical::<u16>),
        ("u32", check_canonical::<u32>),
        ("u64", check_canonical::<u64>),
        ("u128", check_canonical::<u128>),
        ("usize", check_canonical::<usize>),
        ("U256", check_canonical::<U256>),
        ("Bytes", check_canonical::<Bytes>),
        ("String", check_canonical::<String>),
        ("[u8; 0]", check_canonical::<[u8; 0]>),
        ("[u8; 1]", check_canonical::<[u8; 1]>),
        ("[u8; 4]", check_canonical::<[u8; 4]>),
        ("[u8; 8]", check_canonical::<[u8; 8]>),
        ("[u8; 20]", check_canonical::<[u8; 20]>),
        ("[u8; 32]", check_canonical::<[u8; 32]>),
        ("[u8; 64]", check_canonical::<[u8; 64]>),
        ("Vec<u64>", check_canonical::<Vec<u64>>),
        ("Vec<u8>", check_canonical::<Vec<u8>>),
        ("Vec<Bytes>", check_canonical::<Vec<Bytes>>),
        ("Vec<Vec<u64>>", check_canonical::<Vec<Vec<u64>>>),
        ("(u64, Bytes, bool)", check_canonical::<(u64, Bytes, bool)>),
        ("Item", check_canonical::<Item>),
    ];
    checks
        .into_iter()
        .filter(|(_, check)| check(input))
        .map(|(name, _)| name)
        .collect()
}

/// `T` decodes `input` like `alloy_rlp` does: the same value, from the same bytes, or neither
/// decodes it. `alloy_rlp` has no payload limit and `ethrex_rlp` rejects payloads above 1 GiB, a
/// difference no input here reaches.
fn check_decoding_against_alloy<T>(input: &[u8])
where
    T: RLPDecode + alloy_rlp::Decodable + PartialEq + Debug,
{
    let ours = <T as RLPDecode>::decode(input).ok();
    let theirs = alloy_rlp::decode_exact::<T>(input).ok();
    assert_eq!(ours, theirs, "{} on {input:02x?}", type_name::<T>());

    let ours = <T as RLPDecode>::decode_unfinished(input)
        .ok()
        .map(|(value, rest)| (value, rest.len()));
    let mut buf = input;
    let theirs = <T as alloy_rlp::Decodable>::decode(&mut buf)
        .ok()
        .map(|value| (value, buf.len()));
    assert_eq!(ours, theirs, "{} on {input:02x?}", type_name::<T>());
}

fn check_decoding_against_alloy_all(input: &[u8]) {
    check_decoding_against_alloy::<bool>(input);
    check_decoding_against_alloy::<u8>(input);
    check_decoding_against_alloy::<u16>(input);
    check_decoding_against_alloy::<u32>(input);
    check_decoding_against_alloy::<u64>(input);
    check_decoding_against_alloy::<u128>(input);
    check_decoding_against_alloy::<usize>(input);
    check_decoding_against_alloy::<Bytes>(input);
    check_decoding_against_alloy::<String>(input);
    check_decoding_against_alloy::<[u8; 0]>(input);
    check_decoding_against_alloy::<[u8; 1]>(input);
    check_decoding_against_alloy::<[u8; 4]>(input);
    check_decoding_against_alloy::<[u8; 8]>(input);
    check_decoding_against_alloy::<[u8; 20]>(input);
    check_decoding_against_alloy::<[u8; 32]>(input);
    check_decoding_against_alloy::<[u8; 64]>(input);
    check_decoding_against_alloy::<Vec<u64>>(input);
    check_decoding_against_alloy::<Vec<u8>>(input);
    check_decoding_against_alloy::<Vec<Bytes>>(input);
    check_decoding_against_alloy::<Vec<Vec<u64>>>(input);
    assert_eq!(
        Item::decode(input).ok(),
        alloy_decode_item_exact(input),
        "{input:02x?}"
    );
}

/// `T` encodes `value` like `alloy_rlp` does, and computes the same length.
fn check_encoding_against_alloy<T>(value: &T)
where
    T: RLPEncode + alloy_rlp::Encodable + Debug,
{
    assert_eq!(value.encode_to_vec(), alloy_rlp::encode(value), "{value:?}");
    assert_eq!(
        RLPEncode::length(value),
        alloy_rlp::Encodable::length(value),
        "{value:?}"
    );
}

/// `decode_rlp_item`, `get_item_with_prefix` and `Decoder::new` frame `input` the same way, the
/// prefix's `RlpItemKind` matches the item, and `get_rlp_bytes_item_payload` returns the payload
/// of exactly the long strings that fill `input`.
fn check_frames(input: &[u8]) {
    let item = decode_rlp_item(input);
    let split = get_item_with_prefix(input);
    match (&item, &split) {
        (Ok((is_list, payload, rest)), Ok((framed, split_rest))) => {
            assert!(std::ptr::eq(*rest, *split_rest), "{input:02x?}");
            assert_eq!(framed.len() + rest.len(), input.len());
            assert!(std::ptr::eq(*framed, &input[..framed.len()]));
            // The payload ends the item; the header is everything before it.
            assert_eq!(payload.as_ptr_range().end, framed.as_ptr_range().end);
            assert_eq!(*is_list, RlpItemKind::from_prefix(input[0]).is_list());
            match Decoder::new(input) {
                Ok(decoder) => {
                    assert!(*is_list);
                    assert_eq!(decoder.get_payload_len(), payload.len());
                    assert!(std::ptr::eq(decoder.finish_unchecked(), *rest));
                }
                Err(err) => {
                    assert!(!*is_list);
                    assert_eq!(err, RLPDecodeError::UnexpectedString);
                }
            }
        }
        (Err(item_err), Err(split_err)) => {
            assert_eq!(item_err, split_err, "{input:02x?}");
            assert_eq!(Decoder::new(input).unwrap_err(), *item_err);
        }
        _ => panic!("{input:02x?} decodes as {item:?} and splits as {split:?}"),
    }

    let expected = match item {
        Err(err) => Err(err),
        Ok((true, _, _)) => Err(RLPDecodeError::UnexpectedList),
        Ok((false, _, _)) if !is_long_string_prefix(input[0]) => Err(RLPDecodeError::MalformedData),
        Ok((false, _, rest)) if !rest.is_empty() => Err(RLPDecodeError::InvalidLength),
        Ok((false, payload, _)) => Ok(payload),
    };
    assert_eq!(get_rlp_bytes_item_payload(input), expected, "{input:02x?}");
    if let Ok(payload) = expected {
        assert_eq!(Bytes::decode(input).as_deref(), Ok(payload));
    }

    assert_eq!(
        is_encoded_as_bytes(input),
        input
            .first()
            .map(|prefix| is_long_string_prefix(*prefix))
            .ok_or(RLPDecodeError::MalformedData)
    );
}

/// Every check that applies to an arbitrary input.
fn check_input(input: &[u8]) {
    check_canonical_all(input);
    check_decoding_against_alloy_all(input);
    check_frames(input);
}

// --- Properties ---

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn scalars_round_trip(
        flag in any::<bool>(),
        byte in uint_of_any_width!(u8),
        half in uint_of_any_width!(u16),
        word in uint_of_any_width!(u32),
        long in uint_of_any_width!(u64),
        wide in uint_of_any_width!(u128),
        size in uint_of_any_width!(usize),
        big in u256_strategy(),
        suffix in suffix_strategy(),
    ) {
        check_value(&flag, &suffix);
        check_value(&byte, &suffix);
        check_value(&half, &suffix);
        check_value(&word, &suffix);
        check_value(&long, &suffix);
        check_value(&wide, &suffix);
        check_value(&size, &suffix);
        check_value(&big, &suffix);

        check_encoding_against_alloy(&flag);
        check_encoding_against_alloy(&byte);
        check_encoding_against_alloy(&half);
        check_encoding_against_alloy(&word);
        check_encoding_against_alloy(&long);
        check_encoding_against_alloy(&wide);
        check_encoding_against_alloy(&size);
        // A `U256` encodes as its big-endian bytes without leading zeros.
        let big_be = big.to_big_endian();
        let start = big_be.iter().position(|byte| *byte != 0).unwrap_or(32);
        prop_assert_eq!(big.encode_to_vec(), alloy_rlp::encode(&big_be[start..]));
    }

    #[test]
    fn byte_strings_round_trip(bytes in bytes_strategy(), suffix in suffix_strategy()) {
        let value = Bytes::from(bytes);
        check_value(&value, &suffix);
        check_encoding_against_alloy(&value);
        check_input(&value.encode_to_vec());
    }

    #[test]
    fn fixed_size_arrays_round_trip(
        empty in any::<[u8; 0]>(),
        one in any::<[u8; 1]>(),
        four in any::<[u8; 4]>(),
        eight in any::<[u8; 8]>(),
        twenty in any::<[u8; 20]>(),
        thirty_two in any::<[u8; 32]>(),
        sixty_four in any::<[u8; 64]>(),
        suffix in suffix_strategy(),
    ) {
        check_value(&empty, &suffix);
        check_value(&one, &suffix);
        check_value(&four, &suffix);
        check_value(&eight, &suffix);
        check_value(&twenty, &suffix);
        check_value(&thirty_two, &suffix);
        check_value(&sixty_four, &suffix);

        check_encoding_against_alloy(&empty);
        check_encoding_against_alloy(&one);
        check_encoding_against_alloy(&four);
        check_encoding_against_alloy(&eight);
        check_encoding_against_alloy(&twenty);
        check_encoding_against_alloy(&thirty_two);
        check_encoding_against_alloy(&sixty_four);
    }

    #[test]
    fn lists_round_trip(
        longs in vec(uint_of_any_width!(u64), 0..20),
        bytes in vec(uint_of_any_width!(u8), 0..80),
        strings in vec(bytes_strategy().prop_map(Bytes::from), 0..6),
        nested in vec(vec(uint_of_any_width!(u64), 0..10), 0..6),
        tuple in (uint_of_any_width!(u64), bytes_strategy().prop_map(Bytes::from), any::<bool>()),
        suffix in suffix_strategy(),
    ) {
        check_value(&longs, &suffix);
        check_value(&bytes, &suffix);
        check_value(&strings, &suffix);
        check_value(&nested, &suffix);
        check_value(&tuple, &suffix);

        check_encoding_against_alloy(&longs);
        check_encoding_against_alloy(&bytes);
        check_encoding_against_alloy(&strings);
        check_encoding_against_alloy(&nested);
        // `alloy_rlp` has no tuples: a tuple is the list of its fields.
        let mut fields = Vec::new();
        alloy_rlp::Encodable::encode(&tuple.0, &mut fields);
        alloy_rlp::Encodable::encode(&tuple.1, &mut fields);
        alloy_rlp::Encodable::encode(&tuple.2, &mut fields);
        let mut expected = Vec::new();
        alloy_rlp::Header { list: true, payload_length: fields.len() }.encode(&mut expected);
        expected.extend_from_slice(&fields);
        prop_assert_eq!(tuple.encode_to_vec(), expected);

        check_input(&longs.encode_to_vec());
        check_input(&nested.encode_to_vec());
    }

    #[test]
    fn items_round_trip(item in item_strategy(), suffix in suffix_strategy()) {
        check_value(&item, &suffix);
        let encoded = item.encode_to_vec();
        let mut expected = Vec::new();
        alloy_encode_item(&item, &mut expected);
        prop_assert_eq!(&encoded, &expected);
        check_input(&encoded);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// Arbitrary bytes rarely decode, but whatever does decode must be canonical.
    #[test]
    fn arbitrary_bytes_decode_only_as_canonical_encodings(input in vec(any::<u8>(), 0..96)) {
        check_input(&input);
    }

    /// Encodings with a byte changed, inserted, removed, cut off or appended.
    #[test]
    fn mutated_encodings_decode_only_as_canonical_encodings(
        item in item_strategy(),
        mutations in vec(mutation_strategy(), 1..4),
    ) {
        check_input(&mutate(item.encode_to_vec(), &mutations));
    }

    #[test]
    fn mutated_scalar_encodings_decode_only_as_canonical_encodings(
        value in uint_of_any_width!(u128),
        mutations in vec(mutation_strategy(), 1..3),
    ) {
        check_input(&mutate(value.encode_to_vec(), &mutations));
    }

    /// An item with one non-canonical header anywhere in it fails to decode, at every depth.
    #[test]
    fn non_canonical_headers_are_rejected(
        item in item_strategy(),
        defect in defect_strategy(),
        target in any::<Index>(),
        suffix in suffix_strategy(),
    ) {
        let Some(input) = quasi_encode(&item, defect, target) else {
            return Ok(());
        };
        prop_assert_ne!(&input, &item.encode_to_vec());
        prop_assert_eq!(Item::decode(&input), Err(RLPDecodeError::MalformedData));
        prop_assert_eq!(alloy_decode_item_exact(&input), None);
        let accepted = check_canonical_all(&input);
        prop_assert!(accepted.is_empty(), "{:?} accept {:02x?}", accepted, input);
        check_input(&input);
        check_input(&[input.as_slice(), &suffix].concat());
    }

    /// A scalar with leading zero bytes is not an integer encoding, though it is a valid string.
    #[test]
    fn non_minimal_scalars_are_rejected(
        value in uint_of_any_width!(u128),
        zeros in 1..=3usize,
    ) {
        let bytes = [vec![0; zeros], minimal_be(value)].concat();
        let input = bytes.as_slice().encode_to_vec();
        prop_assert_eq!(u8::decode(&input), Err(RLPDecodeError::MalformedData));
        prop_assert_eq!(u16::decode(&input), Err(RLPDecodeError::MalformedData));
        prop_assert_eq!(u32::decode(&input), Err(RLPDecodeError::MalformedData));
        prop_assert_eq!(u64::decode(&input), Err(RLPDecodeError::MalformedData));
        prop_assert_eq!(u128::decode(&input), Err(RLPDecodeError::MalformedData));
        prop_assert_eq!(usize::decode(&input), Err(RLPDecodeError::MalformedData));
        prop_assert_eq!(U256::decode(&input), Err(RLPDecodeError::MalformedData));
        prop_assert_eq!(Bytes::decode(&input), Ok(Bytes::from(bytes)));
        check_input(&input);
    }

    /// `list_length` and `bytes_length` count the header `encode_length` and the string encoder
    /// write, and saturate instead of wrapping.
    #[test]
    fn length_helpers_count_the_header(
        payload_length in any::<usize>(),
        shift in 0..usize::BITS,
    ) {
        let payload_length = payload_length >> shift;
        let mut header = Vec::new();
        encode_length(payload_length, &mut header);
        prop_assert_eq!(list_length(payload_length), payload_length.saturating_add(header.len()));
        prop_assert_eq!(bytes_length(payload_length, 0x80), list_length(payload_length));
    }

    /// Only an empty list payload is `None`: a field that does not decode is an error.
    #[test]
    fn decode_trailing_field_reads_until_the_end_of_the_list(
        fields in vec(uint_of_any_width!(u64), 0..6),
        tail in vec(any::<u8>(), 0..6),
    ) {
        let mut payload = Vec::new();
        for field in &fields {
            field.encode(&mut payload);
        }
        payload.extend_from_slice(&tail);
        let mut input = Vec::new();
        encode_length(payload.len(), &mut input);
        input.extend_from_slice(&payload);

        let mut decoder = Decoder::new(&input).unwrap();
        let mut remaining = payload.as_slice();
        loop {
            let expected = if remaining.is_empty() {
                Ok((None, remaining))
            } else {
                u64::decode_unfinished(remaining).map(|(field, rest)| (Some(field), rest))
            };
            match (decoder.decode_trailing_field::<u64>(), expected) {
                (Ok((None, next)), Ok((None, _))) => {
                    prop_assert_eq!(next.finish(), Ok([].as_slice()));
                    break;
                }
                (Ok((Some(field), next)), Ok((Some(expected), rest))) => {
                    prop_assert_eq!(field, expected);
                    prop_assert_eq!(next.get_payload_len(), rest.len());
                    decoder = next;
                    remaining = rest;
                }
                (Err(err), Err(expected)) => {
                    prop_assert_eq!(err, expected);
                    prop_assert!(!tail.is_empty());
                    break;
                }
                (got, expected) => {
                    return Err(TestCaseError::fail(format!(
                        "{:?} vs {:?}",
                        got.map(|(field, _)| field),
                        expected
                    )));
                }
            }
        }
    }
}

// --- Item kinds and framing ---

#[test]
fn item_kind_follows_the_prefix_ranges() {
    for prefix in 0..=u8::MAX {
        let expected = match prefix {
            0x00..=0x7f => RlpItemKind::SingleByte,
            0x80..=0xb7 => RlpItemKind::ShortString,
            0xb8..=0xbf => RlpItemKind::LongString,
            0xc0..=0xf7 => RlpItemKind::ShortList,
            0xf8..=0xff => RlpItemKind::LongList,
        };
        assert_eq!(RlpItemKind::from_prefix(prefix), expected);
        assert_eq!(RlpItemKind::from_prefix(prefix).is_list(), prefix >= 0xc0);
        assert_eq!(
            is_long_string_prefix(prefix),
            (0xb8..=0xbf).contains(&prefix)
        );
        assert_eq!(
            is_encoded_as_bytes(&[prefix]),
            Ok(is_long_string_prefix(prefix))
        );
        check_frames(&[prefix]);
    }
    assert_eq!(is_encoded_as_bytes(&[]), Err(RLPDecodeError::MalformedData));
}

#[test]
fn get_rlp_bytes_item_payload_takes_one_canonical_long_string() {
    let payload = [0xab; 56];
    let long_string = payload.as_slice().encode_to_vec();
    assert_eq!(long_string[..2], [0xb8, 56]);
    assert_eq!(
        get_rlp_bytes_item_payload(&long_string),
        Ok(payload.as_slice())
    );

    let payload = [0xcd; 300];
    let long_string = payload.as_slice().encode_to_vec();
    assert_eq!(long_string[..3], [0xb9, 0x01, 0x2c]);
    assert_eq!(
        get_rlp_bytes_item_payload(&long_string),
        Ok(payload.as_slice())
    );

    let cases: [(&str, Vec<u8>, RLPDecodeError); 12] = [
        ("empty", vec![], RLPDecodeError::InvalidLength),
        (
            "trailing bytes",
            [long_string.as_slice(), &[0x01]].concat(),
            RLPDecodeError::InvalidLength,
        ),
        (
            "truncated payload",
            long_string[..long_string.len() - 1].to_vec(),
            RLPDecodeError::InvalidLength,
        ),
        (
            "truncated length",
            vec![0xb9, 0x01],
            RLPDecodeError::InvalidLength,
        ),
        (
            "long form for 55 bytes",
            [&[0xb8, 55][..], &[0xab; 55]].concat(),
            RLPDecodeError::MalformedData,
        ),
        (
            "leading zero in the length",
            [&[0xb9, 0x00, 56][..], &[0xab; 56]].concat(),
            RLPDecodeError::MalformedData,
        ),
        (
            "zero length",
            vec![0xb8, 0x00],
            RLPDecodeError::MalformedData,
        ),
        ("single byte", vec![0x05], RLPDecodeError::MalformedData),
        (
            "short string",
            vec![0x83, b'd', b'o', b'g'],
            RLPDecodeError::MalformedData,
        ),
        ("empty string", vec![0x80], RLPDecodeError::MalformedData),
        (
            "short list",
            vec![0xc1, 0x01],
            RLPDecodeError::UnexpectedList,
        ),
        (
            "long list",
            [&[0xf8, 56][..], &[0x01; 56]].concat(),
            RLPDecodeError::UnexpectedList,
        ),
    ];
    for (name, input, error) in cases {
        assert_eq!(get_rlp_bytes_item_payload(&input), Err(error), "{name}");
        check_frames(&input);
    }
}

// --- Strict trailing fields ---

#[test]
fn decode_trailing_field_is_none_only_at_the_end_of_the_list() {
    let input = (1u64, 2u64).encode_to_vec();
    let decoder = Decoder::new(&input).unwrap();
    let (first, decoder) = decoder.decode_trailing_field::<u64>().unwrap();
    let (second, decoder) = decoder.decode_trailing_field::<u64>().unwrap();
    let (third, decoder) = decoder.decode_trailing_field::<u64>().unwrap();
    assert_eq!((first, second, third), (Some(1), Some(2), None));
    assert_eq!(decoder.finish(), Ok([].as_slice()));

    let input = Vec::<u64>::new().encode_to_vec();
    let (field, decoder) = Decoder::new(&input)
        .unwrap()
        .decode_trailing_field::<u64>()
        .unwrap();
    assert_eq!(field, None);
    assert!(decoder.is_done());
}

#[test]
fn decode_trailing_field_fails_on_a_malformed_field() {
    let cases: [(&str, &[u8], RLPDecodeError); 4] = [
        // `0x81 0x05`: 5 wrapped in a one-byte string.
        (
            "non-canonical",
            &[0xc3, 0x01, 0x81, 0x05],
            RLPDecodeError::MalformedData,
        ),
        // `0x82 0x00 0x05`: 5 with a leading zero.
        (
            "leading zero",
            &[0xc4, 0x01, 0x82, 0x00, 0x05],
            RLPDecodeError::MalformedData,
        ),
        // `0x82 0x05`: a string of two bytes with one left in the list.
        (
            "truncated",
            &[0xc3, 0x01, 0x82, 0x05],
            RLPDecodeError::InvalidLength,
        ),
        // `0xc0`: a list where a `u64` belongs.
        ("list", &[0xc2, 0x01, 0xc0], RLPDecodeError::UnexpectedList),
    ];
    for (name, input, error) in cases {
        let (first, decoder) = Decoder::new(input)
            .unwrap()
            .decode_field::<u64>("first")
            .unwrap();
        assert_eq!(first, 1);
        assert_eq!(
            decoder.decode_trailing_field::<u64>().unwrap_err(),
            error,
            "{name}"
        );

        // `decode_optional_field` turns the same field into `None` and leaves it unread, so
        // `finish` rejects the list and `finish_unchecked` drops the field.
        let (_, decoder) = Decoder::new(input)
            .unwrap()
            .decode_field::<u64>("first")
            .unwrap();
        let (field, decoder) = decoder.decode_optional_field::<u64>();
        assert_eq!(field, None, "{name}");
        assert_eq!(decoder.get_payload_len(), input.len() - 2, "{name}");
        assert_eq!(decoder.finish(), Err(RLPDecodeError::MalformedData));
        let (_, decoder) = Decoder::new(input)
            .unwrap()
            .decode_field::<u64>("first")
            .unwrap();
        let (_, decoder) = decoder.decode_optional_field::<u64>();
        assert!(decoder.finish_unchecked().is_empty(), "{name}");
    }
}

#[test]
fn finish_rejects_unread_fields_and_finish_unchecked_drops_them() {
    let input = [(1u64, 2u64, 3u64).encode_to_vec(), vec![0x2a]].concat();
    let (first, decoder) = Decoder::new(&input)
        .unwrap()
        .decode_field::<u64>("first")
        .unwrap();
    assert_eq!(first, 1);
    assert_eq!(decoder.finish(), Err(RLPDecodeError::MalformedData));

    let (_, decoder) = Decoder::new(&input)
        .unwrap()
        .decode_field::<u64>("first")
        .unwrap();
    assert_eq!(decoder.finish_unchecked(), [0x2a].as_slice());
}

// --- Lengths ---

/// Claims an encoded length without holding the bytes, to reach lengths no value in memory has.
struct ClaimedLength(usize);

impl RLPEncode for ClaimedLength {
    fn encode(&self, _buf: &mut dyn BufMut) {}

    fn length(&self) -> usize {
        self.0
    }
}

/// Writes `usize::MAX` bytes in two halves, which only the counter behind the default
/// `length()` can take.
struct HugeEncoding;

impl RLPEncode for HugeEncoding {
    fn encode(&self, buf: &mut dyn BufMut) {
        buf.put_bytes(0, usize::MAX / 2 + 1);
        buf.put_bytes(0, usize::MAX / 2 + 1);
    }
}

#[test]
fn aggregate_lengths_saturate_instead_of_wrapping() {
    let huge = || ClaimedLength(usize::MAX - 1);
    assert_eq!(list_length(usize::MAX), usize::MAX);
    // Near `usize::MAX` the header is the prefix and every byte of a `usize`: the largest
    // payload that fits fills the range exactly, and one more byte saturates.
    let widest_header = 1 + size_of::<usize>();
    assert_eq!(list_length(usize::MAX - widest_header), usize::MAX);
    assert_eq!(list_length(usize::MAX - widest_header + 1), usize::MAX);
    assert_eq!(list_length(usize::MAX - widest_header - 1), usize::MAX - 1);
    assert_eq!(bytes_length(usize::MAX, 0xff), usize::MAX);
    // Each sum below exceeds `usize::MAX`, so a wrapping one would come out small.
    assert_eq!(vec![huge(), ClaimedLength(2)].length(), usize::MAX);
    assert_eq!((huge(), ClaimedLength(2)).length(), usize::MAX);
    assert_eq!(
        (ClaimedLength(1), ClaimedLength(1), huge()).length(),
        usize::MAX
    );
    assert_eq!(
        (ClaimedLength(1), ClaimedLength(1), ClaimedLength(1), huge()).length(),
        usize::MAX
    );
    assert_eq!(
        (
            ClaimedLength(1),
            ClaimedLength(1),
            ClaimedLength(1),
            ClaimedLength(1),
            huge()
        )
            .length(),
        usize::MAX
    );
    assert_eq!(HugeEncoding.length(), usize::MAX);

    // Lengths whose bound times their count overflows, but whose sum fits: the exact sum.
    let half = usize::MAX / 2;
    assert_eq!(
        vec![ClaimedLength(half), ClaimedLength(1), ClaimedLength(1)].length(),
        list_length(half + 2)
    );
}

#[test]
fn lengths_at_the_header_boundaries() {
    let cases = [
        (0, 1),
        (1, 2),
        (55, 56),
        (56, 58),
        (255, 257),
        (256, 259),
        (65_535, 65_538),
        (65_536, 65_540),
        (16_777_215, 16_777_219),
        (16_777_216, 16_777_221),
    ];
    for (payload_length, encoded_length) in cases {
        assert_eq!(list_length(payload_length), encoded_length);
        assert_eq!(bytes_length(payload_length, 0x80), encoded_length);
    }
    // A length that takes all eight bytes, which only a 64-bit `usize` holds.
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(list_length(1 << 56), (1 << 56) + 9);
        assert_eq!(bytes_length(1 << 56, 0x80), (1 << 56) + 9);
    }
    assert_eq!(bytes_length(1, 0x7f), 1);
    assert_eq!(bytes_length(1, 0x80), 2);
}

/// Payloads whose length takes three bytes, beyond what the strategies generate.
#[test]
fn long_payloads_round_trip() {
    for length in [65_535, 65_536, 70_000] {
        let value = Bytes::from(vec![0x5a; length]);
        check_value(&value, &[0x01]);
        check_encoding_against_alloy(&value);
        check_input(&value.encode_to_vec());

        let list = vec![value, Bytes::from_static(&[0x01])];
        check_value(&list, &[]);
        check_encoding_against_alloy(&list);
        check_input(&list.encode_to_vec());
    }
}

// --- ethereum/tests vectors ---

// RLPTests/rlptest.json and RLPTests/invalidRLPTest.json from ethereum/tests (MIT), commit
// c67e485ff8b5be9abc8ad15345ec21aa22e290d9, with its license in vectors/LICENSE.
const VALID_VECTORS: &str = include_str!("vectors/rlptest.json");
const INVALID_VECTORS: &str = include_str!("vectors/invalidRLPTest.json");

fn hex_bytes(hex: &str) -> Vec<u8> {
    hex::decode(hex.strip_prefix("0x").unwrap_or(hex)).unwrap()
}

/// The vector's input: a string is its bytes, a number or a `#`-prefixed decimal is a scalar,
/// an array is a list.
fn vector_item(value: &Value) -> Item {
    match value {
        Value::String(text) => match text.strip_prefix('#') {
            Some(decimal) => Item::Bytes(big_integer_bytes(decimal)),
            None => {
                assert!(text.is_ascii(), "{text:?}");
                Item::Bytes(text.as_bytes().to_vec())
            }
        },
        Value::Number(number) => Item::Bytes(minimal_be(number.as_u64().unwrap().into())),
        Value::Array(items) => Item::List(items.iter().map(vector_item).collect()),
        other => panic!("unexpected vector input {other}"),
    }
}

fn big_integer_bytes(decimal: &str) -> Vec<u8> {
    let value = BigUint::parse_bytes(decimal.as_bytes(), 10).unwrap();
    if value == BigUint::ZERO {
        return Vec::new();
    }
    value.to_bytes_be()
}

#[test]
fn ethereum_valid_vectors_decode_and_encode() {
    let vectors: serde_json::Map<String, Value> = serde_json::from_str(VALID_VECTORS).unwrap();
    assert_eq!(vectors.len(), 28);
    for (name, vector) in &vectors {
        let expected = hex_bytes(vector["out"].as_str().unwrap());
        let item = vector_item(&vector["in"]);

        assert_eq!(item.encode_to_vec(), expected, "{name}");
        assert_eq!(item.length(), expected.len(), "{name}");
        assert_eq!(Item::decode(&expected).as_ref(), Ok(&item), "{name}");
        let mut alloy_encoded = Vec::new();
        alloy_encode_item(&item, &mut alloy_encoded);
        assert_eq!(alloy_encoded, expected, "{name}");
        assert_eq!(alloy_decode_item_exact(&expected).as_ref(), Some(&item));
        check_input(&expected);

        match &vector["in"] {
            Value::Number(number) => {
                let number = number.as_u64().unwrap();
                assert_eq!(u64::decode(&expected), Ok(number), "{name}");
                assert_eq!(number.encode_to_vec(), expected, "{name}");
            }
            Value::String(text) if text.starts_with('#') => {
                let bytes = big_integer_bytes(&text[1..]);
                if bytes.len() <= 32 {
                    let number = U256::from_big_endian(&bytes);
                    assert_eq!(U256::decode(&expected), Ok(number), "{name}");
                    assert_eq!(number.encode_to_vec(), expected, "{name}");
                } else {
                    // `bigint` is 2^256, one bit too wide for a `U256`.
                    assert_eq!(
                        U256::decode(&expected),
                        Err(RLPDecodeError::InvalidLength),
                        "{name}"
                    );
                }
            }
            Value::String(text) => {
                assert_eq!(String::decode(&expected).as_ref(), Ok(text), "{name}");
                assert_eq!(text.encode_to_vec(), expected, "{name}");
            }
            _ => {}
        }
    }
}

#[test]
fn ethereum_invalid_vectors_are_rejected() {
    let vectors: serde_json::Map<String, Value> = serde_json::from_str(INVALID_VECTORS).unwrap();
    assert_eq!(vectors.len(), 26);
    for (name, vector) in &vectors {
        assert_eq!(vector["in"], "INVALID", "{name}");
        let input = hex_bytes(vector["out"].as_str().unwrap());
        assert!(Item::decode(&input).is_err(), "{name}");
        assert_eq!(alloy_decode_item_exact(&input), None, "{name}");
        let accepted = check_canonical_all(&input);
        assert!(accepted.is_empty(), "{name}: {accepted:?} accept it");
        check_input(&input);
    }
}
