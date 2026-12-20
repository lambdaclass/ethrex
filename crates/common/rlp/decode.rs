use super::{
    constants::{RLP_EMPTY_LIST, RLP_NULL},
    error::RLPDecodeError,
};
use alloc::string::String;
use alloc::vec::Vec;
use bytes::{Bytes, BytesMut};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use ethereum_types::{
    Address, Bloom, H32, H64, H128, H160, H256, H264, H512, H520, Signature, U256,
};

/// Max payload size accepted when decoding.
/// While technically any size is RLP spec-compliant, there are no well-formed messages
/// in our protocols that could carry such big payloads, so they are either bugs or malicious.
const MAX_RLP_BYTES: usize = 1024 * 1024 * 1024;
/// Strings and lists of fewer than this many bytes must use the short form
/// (`0x80..=0xB7` / `0xC0..=0xF7`); using the long form for a shorter payload is
/// non-canonical RLP and is rejected.
const RLP_SHORT_ITEM_LIMIT: usize = 56;

/// Trait for decoding RLP encoded slices of data.
/// See <https://ethereum.org/en/developers/docs/data-structures-and-encoding/rlp/#rlp-decoding> for more information.
/// The [`decode_unfinished`](RLPDecode::decode_unfinished) method is used to decode an RLP encoded slice of data and return the decoded value along with the remaining bytes.
/// The [`decode`](RLPDecode::decode) method is used to decode an RLP encoded slice of data and return the decoded value.
/// Implementors need to implement the [`decode_unfinished`](RLPDecode::decode_unfinished) method.
/// While consumers can use the [`decode`](RLPDecode::decode) method to decode the RLP encoded data.
pub trait RLPDecode: Sized {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError>;

    fn decode(rlp: &[u8]) -> Result<Self, RLPDecodeError> {
        let (decoded, remaining) = Self::decode_unfinished(rlp)?;
        if !remaining.is_empty() {
            return Err(RLPDecodeError::InvalidLength);
        }

        Ok(decoded)
    }
}

impl RLPDecode for bool {
    #[inline(always)]
    #[allow(clippy::indexing_slicing)]
    fn decode_unfinished(buf: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        if buf.is_empty() {
            return Err(RLPDecodeError::InvalidLength);
        }
        let value = match buf[0] {
            RLP_NULL => false,
            0x01 => true,
            _ => return Err(RLPDecodeError::MalformedBoolean),
        };

        Ok((value, &buf[1..]))
    }
}

impl RLPDecode for u8 {
    // Same canonical rules as the wider integers: `0x00` (a leading zero) and a byte below
    // 0x80 wrapped in a one-byte string (`0x81 0x05`) are rejected, so every value has
    // exactly one accepted encoding.
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (bytes, rest) = decode_bytes(rlp)?;
        let [value] = static_left_pad(bytes)?;
        Ok((value, rest))
    }
}

impl RLPDecode for u16 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (bytes, rest) = decode_bytes(rlp)?;
        let padded_bytes = static_left_pad(bytes)?;
        Ok((u16::from_be_bytes(padded_bytes), rest))
    }
}

impl RLPDecode for u32 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (bytes, rest) = decode_bytes(rlp)?;
        let padded_bytes = static_left_pad(bytes)?;
        Ok((u32::from_be_bytes(padded_bytes), rest))
    }
}

impl RLPDecode for u64 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (bytes, rest) = decode_bytes(rlp)?;
        let padded_bytes = static_left_pad(bytes)?;
        Ok((u64::from_be_bytes(padded_bytes), rest))
    }
}

impl RLPDecode for usize {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (bytes, rest) = decode_bytes(rlp)?;
        let padded_bytes = static_left_pad(bytes)?;
        Ok((usize::from_be_bytes(padded_bytes), rest))
    }
}

impl RLPDecode for u128 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (bytes, rest) = decode_bytes(rlp)?;
        let padded_bytes = static_left_pad(bytes)?;
        Ok((u128::from_be_bytes(padded_bytes), rest))
    }
}

// Decodes a slice of bytes of a fixed size. If you want to decode a list of elements,
// you should use the Vec<T> implementation (for elements of the same type),
// or use the decode implementation for tuples (for elements of different types)
impl<const N: usize> RLPDecode for [u8; N] {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (decoded_bytes, rest) = decode_bytes(rlp)?;
        let value = decoded_bytes
            .try_into()
            .map_err(|_| RLPDecodeError::InvalidLength);

        Ok((value?, rest))
    }
}

impl RLPDecode for Bytes {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (decoded, rest) = decode_bytes(rlp)?;
        Ok((Bytes::copy_from_slice(decoded), rest))
    }
}

impl RLPDecode for BytesMut {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (decoded, rest) = decode_bytes(rlp)?;
        Ok((BytesMut::from(decoded), rest))
    }
}

impl RLPDecode for H32 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((H32(value), rest))
    }
}

impl RLPDecode for H64 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((H64(value), rest))
    }
}

impl RLPDecode for H128 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((H128(value), rest))
    }
}

impl RLPDecode for H256 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((H256(value), rest))
    }
}

impl RLPDecode for H264 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((H264(value), rest))
    }
}

impl RLPDecode for Address {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((H160(value), rest))
    }
}

impl RLPDecode for H512 {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((H512(value), rest))
    }
}

impl RLPDecode for Signature {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((H520(value), rest))
    }
}

impl RLPDecode for U256 {
    #[inline]
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (bytes, rest) = decode_bytes(rlp)?;
        if bytes.len() > 32 {
            return Err(RLPDecodeError::InvalidLength);
        }
        if bytes.first() == Some(&0) {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok((U256::from_big_endian(bytes), rest))
    }
}

impl RLPDecode for Bloom {
    #[inline]
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (value, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((Bloom(value), rest))
    }
}

impl RLPDecode for String {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (str_bytes, rest) = decode_bytes(rlp)?;
        let value = core::str::from_utf8(str_bytes)
            .map(String::from)
            .map_err(|_| RLPDecodeError::MalformedData)?;
        Ok((value, rest))
    }
}

impl RLPDecode for Ipv4Addr {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (ip_bytes, rest) = decode_bytes(rlp)?;
        let octets: [u8; 4] = ip_bytes
            .try_into()
            .map_err(|_| RLPDecodeError::InvalidLength)?;
        Ok((Ipv4Addr::from(octets), rest))
    }
}

impl RLPDecode for Ipv6Addr {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (ip_bytes, rest) = decode_bytes(rlp)?;
        let octets: [u8; 16] = ip_bytes
            .try_into()
            .map_err(|_| RLPDecodeError::InvalidLength)?;
        Ok((Ipv6Addr::from(octets), rest))
    }
}

impl RLPDecode for IpAddr {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (ip_bytes, rest) = decode_bytes(rlp)?;

        match ip_bytes.len() {
            4 => {
                let octets: [u8; 4] = ip_bytes
                    .try_into()
                    .map_err(|_| RLPDecodeError::InvalidLength)?;
                Ok((IpAddr::V4(Ipv4Addr::from(octets)), rest))
            }
            16 => {
                let octets: [u8; 16] = ip_bytes
                    .try_into()
                    .map_err(|_| RLPDecodeError::InvalidLength)?;
                // Using to_canonical just in case it's an Ipv6-encoded Ipv4 address
                Ok((IpAddr::V6(Ipv6Addr::from(octets)).to_canonical(), rest))
            }
            _ => Err(RLPDecodeError::InvalidLength),
        }
    }
}

// Here we interpret a Vec<T> as a list of elements of the same type.
// If you need to decode a slice of bytes, you should decode it via the
// [u8; N] implementation or similar (Bytes, BytesMut, etc).
impl<T: RLPDecode> RLPDecode for Vec<T> {
    #[allow(clippy::indexing_slicing)]
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        if rlp.is_empty() {
            return Err(RLPDecodeError::InvalidLength);
        }

        if rlp[0] == RLP_EMPTY_LIST {
            return Ok((Vec::new(), &rlp[1..]));
        }

        let (is_list, payload, input_rest) = decode_rlp_item(rlp)?;
        if !is_list {
            return Err(RLPDecodeError::MalformedData);
        }

        let mut result = Vec::new();
        let mut current_slice = payload;

        while !current_slice.is_empty() {
            let (item, rest_current_list) = T::decode_unfinished(current_slice)?;
            result.push(item);
            current_slice = rest_current_list;
        }

        Ok((result, input_rest))
    }
}

impl<T1: RLPDecode, T2: RLPDecode> RLPDecode for (T1, T2) {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        if rlp.is_empty() {
            return Err(RLPDecodeError::InvalidLength);
        }

        let (is_list, payload, input_rest) = decode_rlp_item(rlp)?;
        if !is_list {
            return Err(RLPDecodeError::MalformedData);
        }

        let (first, first_rest) = T1::decode_unfinished(payload)?;
        let (second, second_rest) = T2::decode_unfinished(first_rest)?;

        // check that there is no more data to parse after the second element.
        if !second_rest.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }

        Ok(((first, second), input_rest))
    }
}

impl<T1: RLPDecode, T2: RLPDecode, T3: RLPDecode> RLPDecode for (T1, T2, T3) {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        if rlp.is_empty() {
            return Err(RLPDecodeError::InvalidLength);
        }
        let (is_list, payload, input_rest) = decode_rlp_item(rlp)?;
        if !is_list {
            return Err(RLPDecodeError::MalformedData);
        }
        let (first, first_rest) = T1::decode_unfinished(payload)?;
        let (second, second_rest) = T2::decode_unfinished(first_rest)?;
        let (third, third_rest) = T3::decode_unfinished(second_rest)?;
        // check that there is no more data to decode after the third element.
        if !third_rest.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }

        Ok(((first, second, third), input_rest))
    }
}

// This implementation is useful when the message is a list with elements of mixed types
// for example, the P2P message 'GetBlockHeaders', mixes hashes and numbers.
impl<T1: RLPDecode, T2: RLPDecode, T3: RLPDecode, T4: RLPDecode> RLPDecode for (T1, T2, T3, T4) {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        if rlp.is_empty() {
            return Err(RLPDecodeError::InvalidLength);
        }
        let (is_list, payload, input_rest) = decode_rlp_item(rlp)?;
        if !is_list {
            return Err(RLPDecodeError::MalformedData);
        }
        let (first, first_rest) = T1::decode_unfinished(payload)?;
        let (second, second_rest) = T2::decode_unfinished(first_rest)?;
        let (third, third_rest) = T3::decode_unfinished(second_rest)?;
        let (fourth, fourth_rest) = T4::decode_unfinished(third_rest)?;
        // check that there is no more data to decode after the fourth element.
        if !fourth_rest.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }

        Ok(((first, second, third, fourth), input_rest))
    }
}

/// The kind of item an RLP prefix, the first byte of an item, starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RlpItemKind {
    /// `0x00..=0x7f`: a single byte below 0x80, which is its own encoding.
    SingleByte,
    /// `0x80..=0xb7`: a string of 0 to 55 bytes, its length in the prefix.
    ShortString,
    /// `0xb8..=0xbf`: a string of 56 bytes or more, its length in the 1 to 8 bytes after the
    /// prefix.
    LongString,
    /// `0xc0..=0xf7`: a list whose payload is 0 to 55 bytes, its length in the prefix.
    ShortList,
    /// `0xf8..=0xff`: a list whose payload is 56 bytes or more, its length in the 1 to 8 bytes
    /// after the prefix.
    LongList,
}

impl RlpItemKind {
    /// Returns the kind of item `prefix` starts. Only the prefix is read: the item may still be
    /// truncated or non-canonical, which [`decode_rlp_item`] checks.
    pub const fn from_prefix(prefix: u8) -> Self {
        match prefix {
            0x00..=0x7f => Self::SingleByte,
            0x80..=0xb7 => Self::ShortString,
            0xb8..=0xbf => Self::LongString,
            0xc0..=0xf7 => Self::ShortList,
            0xf8..=0xff => Self::LongList,
        }
    }

    /// Whether the item is a list, in the short or the long form.
    pub const fn is_list(self) -> bool {
        matches!(self, Self::ShortList | Self::LongList)
    }
}

/// Whether `prefix` starts a long string (`0xb8..=0xbf`), a string of 56 bytes or more.
pub const fn is_long_string_prefix(prefix: u8) -> bool {
    matches!(RlpItemKind::from_prefix(prefix), RlpItemKind::LongString)
}

/// Decodes an RLP item from a slice of bytes.
/// It returns a 3-element tuple with the following elements:
/// - A boolean indicating if the item is a list or not.
/// - The payload of the item, without its prefix.
/// - The remaining bytes after the item.
///
/// The header must be canonical: a single byte below 0x80 is never wrapped in a one-byte string,
/// a payload of fewer than 56 bytes never uses the long form, and a length has no leading zeros.
/// Violations fail with [`RLPDecodeError::MalformedData`]; a truncated item, or a payload longer
/// than the decoder accepts, with [`RLPDecodeError::InvalidLength`].
pub fn decode_rlp_item(data: &[u8]) -> Result<(bool, &[u8], &[u8]), RLPDecodeError> {
    // Failed splits return through `let ... else`, not `ok_or(error)?`: `ok_or` takes the error by
    // value, so it is built and dropped even when the split succeeds, and as `RLPDecodeError` can
    // own a `String`, that drop can compile to an out-of-line call on this hot path.
    let Some((prefix, after_prefix)) = data.split_first() else {
        return Err(RLPDecodeError::InvalidLength);
    };

    // Each arm matches the prefix range it subtracts from, so no subtraction wraps.
    match *prefix {
        0..=0x7F => Ok((false, core::slice::from_ref(prefix), after_prefix)),
        0x80..=0xB7 => {
            let length = usize::from(prefix.wrapping_sub(RLP_NULL));
            let Some((payload, rest)) = after_prefix.split_at_checked(length) else {
                return Err(RLPDecodeError::InvalidLength);
            };
            // Canonical RLP: a single byte in 0x00..=0x7f is its own encoding, so it must
            // never be wrapped in a 1-byte string (e.g. `0x81 0x01` instead of `0x01`).
            if matches!(payload, [byte] if *byte < RLP_NULL) {
                return Err(RLPDecodeError::MalformedData);
            }
            Ok((false, payload, rest))
        }
        0xB8..=0xBF => {
            let (payload, rest) = split_long_payload(after_prefix, prefix.wrapping_sub(0xB7))?;
            Ok((false, payload, rest))
        }
        RLP_EMPTY_LIST..=0xF7 => {
            let length = usize::from(prefix.wrapping_sub(RLP_EMPTY_LIST));
            let Some((payload, rest)) = after_prefix.split_at_checked(length) else {
                return Err(RLPDecodeError::InvalidLength);
            };
            Ok((true, payload, rest))
        }
        0xF8..=0xFF => {
            let (payload, rest) = split_long_payload(after_prefix, prefix.wrapping_sub(0xF7))?;
            Ok((true, payload, rest))
        }
    }
}

/// Splits the payload of a long-form string or list off `data`, the bytes after its prefix,
/// which start with the payload length in `length_of_length` big-endian bytes. Returns the
/// payload and the bytes after it.
///
/// Failed splits return through `let ... else`, for the reason given in [`decode_rlp_item`].
#[inline(always)]
fn split_long_payload(data: &[u8], length_of_length: u8) -> Result<(&[u8], &[u8]), RLPDecodeError> {
    let Some((length_bytes, after_length)) = data.split_at_checked(usize::from(length_of_length))
    else {
        return Err(RLPDecodeError::InvalidLength);
    };
    // `static_left_pad` rejects leading-zero length bytes (non-minimal length).
    let length = usize::from_be_bytes(static_left_pad(length_bytes)?);
    // Canonical RLP: payloads < 56 must use the short form (0x80..=0xB7 or 0xC0..=0xF7).
    if length < RLP_SHORT_ITEM_LIMIT {
        return Err(RLPDecodeError::MalformedData);
    }
    if length > MAX_RLP_BYTES {
        return Err(RLPDecodeError::InvalidLength);
    }
    let Some(split) = after_length.split_at_checked(length) else {
        return Err(RLPDecodeError::InvalidLength);
    };
    Ok(split)
}

/// Splits an RLP item in two:
/// - The first item including its prefix
/// - The remaining bytes after the item
///
/// It returns a 2-element tuple with the following elements:
/// - The payload of the item, including its prefix.
/// - The remaining bytes after the item.
///
/// The item's header is held to the same canonical rules as in [`decode_rlp_item`]. The split is
/// shallow: the items inside a list are not inspected.
pub fn get_item_with_prefix(data: &[u8]) -> Result<(&[u8], &[u8]), RLPDecodeError> {
    let (_, _, rest) = decode_rlp_item(data)?;
    // `rest` is a suffix of `data`, so the item is everything before it. Were it not, the
    // subtraction would wrap to more than `data.len()`, which `get` refuses.
    let item_length = data.len().wrapping_sub(rest.len());
    // `let ... else` for the reason given in `decode_rlp_item`.
    let Some(item) = data.get(..item_length) else {
        return Err(RLPDecodeError::InvalidLength);
    };
    Ok((item, rest))
}

/// Whether `rlp` starts with a long-string prefix (`0xb8..=0xbf`), the header of a string of 56
/// bytes or more. Only the prefix is read, so the item may still be truncated or non-canonical.
/// A short string (`0x80..=0xb7`) or a single byte returns `false`: use
/// [`RlpItemKind::from_prefix`] to tell any string from a list.
///
/// The receipt decoder (`ReceiptWithBloom`) uses it to tell a typed receipt, wrapped in a byte
/// string that its 256-byte bloom alone makes long, from a legacy receipt, which is a list.
///
/// Fails with [`RLPDecodeError::MalformedData`] on empty input.
pub fn is_encoded_as_bytes(rlp: &[u8]) -> Result<bool, RLPDecodeError> {
    let prefix = rlp.first().ok_or(RLPDecodeError::MalformedData)?;
    Ok(is_long_string_prefix(*prefix))
}

/// Decodes `rlp` as one complete, canonical long string (prefix `0xb8..=0xbf`, see
/// [`is_encoded_as_bytes`]) with nothing after it, and returns its payload.
///
/// The item is framed by [`decode_rlp_item`], so its header must be canonical and its payload
/// complete. Fails with:
/// - the error of [`decode_rlp_item`] on an empty, truncated or non-canonical item;
/// - [`RLPDecodeError::UnexpectedList`] on a list;
/// - [`RLPDecodeError::MalformedData`] on a single byte or a short string;
/// - [`RLPDecodeError::InvalidLength`] when bytes follow the item.
///
/// To read a string from a stream that goes on after it, use [`decode_bytes`], which takes a
/// string of any length and returns the bytes that follow it.
pub fn get_rlp_bytes_item_payload(rlp: &[u8]) -> Result<&[u8], RLPDecodeError> {
    let (is_list, payload, rest) = decode_rlp_item(rlp)?;
    if is_list {
        return Err(RLPDecodeError::UnexpectedList);
    }
    if !is_encoded_as_bytes(rlp)? {
        return Err(RLPDecodeError::MalformedData);
    }
    if !rest.is_empty() {
        return Err(RLPDecodeError::InvalidLength);
    }
    Ok(payload)
}

/// Decodes the payload of an RLP item from a slice of bytes.
/// It returns a 2-element tuple with the following elements:
/// - The payload of the item.
/// - The remaining bytes after the item.
pub fn decode_bytes(data: &[u8]) -> Result<(&[u8], &[u8]), RLPDecodeError> {
    let (is_list, payload, rest) = decode_rlp_item(data)?;
    if is_list {
        return Err(RLPDecodeError::UnexpectedList);
    }
    Ok((payload, rest))
}

/// Pads a slice of bytes with zeros on the left to make it a fixed size slice.
/// The size of the data must be less than or equal to the size of the output array.
#[inline]
#[allow(clippy::indexing_slicing)]
pub fn static_left_pad<const N: usize>(data: &[u8]) -> Result<[u8; N], RLPDecodeError> {
    let mut result = [0; N];

    if data.is_empty() {
        return Ok(result);
    }
    if data[0] == 0 {
        return Err(RLPDecodeError::MalformedData);
    }
    if data.len() > N {
        return Err(RLPDecodeError::InvalidLength);
    }
    let data_start_index = N.saturating_sub(data.len());
    result
        .get_mut(data_start_index..)
        .ok_or(RLPDecodeError::InvalidLength)?
        .copy_from_slice(data);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Found by the `rlp_roundtrip` fuzz target (input `00`): `u8` accepted `0x00` and a
    /// byte below 0x80 wrapped in a one-byte string, so `5` had two encodings (`0x05` and
    /// `0x81 0x05`) and `0` had two (`0x80` and `0x00`). Every wider integer rejects both.
    #[test]
    fn u8_rejects_non_canonical_encodings() {
        assert_eq!(u8::decode(&[0x00]), Err(RLPDecodeError::MalformedData));
        assert_eq!(
            u8::decode(&[0x81, 0x05]),
            Err(RLPDecodeError::MalformedData)
        );
        assert_eq!(
            u8::decode(&[0x81, 0x00]),
            Err(RLPDecodeError::MalformedData)
        );
        assert_eq!(
            u8::decode(&[0x82, 0x01, 0x00]),
            Err(RLPDecodeError::InvalidLength)
        );
        assert_eq!(u8::decode(&[0x80]), Ok(0));
        assert_eq!(u8::decode(&[0x05]), Ok(5));
        assert_eq!(u8::decode(&[0x7f]), Ok(0x7f));
        assert_eq!(u8::decode(&[0x81, 0x80]), Ok(0x80));
        assert_eq!(u8::decode(&[0x81, 0xff]), Ok(0xff));
        assert_eq!(u16::decode(&[0x00]), u8::decode(&[0x00]).map(u16::from));
    }
}
