use alloc::string::String;
use alloc::vec::Vec;
use bytes::{BufMut, Bytes};
use core::mem::MaybeUninit;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use ethereum_types::U256;

use super::constants::RLP_NULL;

/// Function for encoding a value to RLP.
/// For encoding the value into a buffer directly, use [`RLPEncode::encode`].
pub fn encode<T: RLPEncode>(value: T) -> Vec<u8> {
    let mut buf = Vec::new();
    value.encode(&mut buf);
    buf
}

/// Calculates the encoded length of the given integer bit width (ilog2 value) and lsb
#[inline(always)]
#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
const fn impl_length_integers(bits: u32, lsb: u8) -> usize {
    // bits is the ilog2 0 based result, +8 accounts for the first byte boundary
    let sig_len = (bits + 8) >> 3;
    let is_multibyte_mask = ((sig_len > 1) as usize) | ((lsb > 0x7f) as usize);
    1 + sig_len as usize * is_multibyte_mask
}

/// Computes the length needed for a given payload length
#[inline]
#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
pub const fn list_length(payload_len: usize) -> usize {
    if payload_len < 56 {
        // short prefix
        1 + payload_len
    } else {
        // encode payload_len as big endian without leading zeros
        let be_len = payload_len.ilog2() / 8 + 1;
        // prefix + payload_len encoding size + payload bytes
        1 + be_len as usize + payload_len
    }
}

/// Computes the length needed for a given byte-string and first byte
#[inline]
#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
pub const fn bytes_length(bytes_len: usize, first_byte: u8) -> usize {
    if bytes_len == 1 && first_byte <= 0x7f {
        return 1;
    }

    if bytes_len < 56 {
        return 1 + bytes_len; // prefix (0x80 + len) + payload
    }

    // long (>=56 bytes)
    let be_len = bytes_len.ilog2() / 8 + 1;
    1 + be_len as usize + bytes_len // prefix + len(len) + payload
}

/// Size of the scratch buffer `ByteCounter::chunk_mut` hands out.
const BYTE_COUNTER_SCRATCH: usize = 64;

/// Struct implementing `BufMut`, but only counting the number of bytes pushed into the buffer.
struct ByteCounter {
    count: usize,
    /// Writable memory for callers that go through `chunk_mut` (generic `BufMut`
    /// code, adapters such as `Limit`). Whatever they write there is discarded; only
    /// the length they advance by is counted. Left uninitialized: never read.
    scratch: [MaybeUninit<u8>; BYTE_COUNTER_SCRATCH],
}

impl ByteCounter {
    #[inline(always)]
    const fn new() -> Self {
        Self {
            count: 0,
            scratch: [MaybeUninit::uninit(); BYTE_COUNTER_SCRATCH],
        }
    }
}

// SAFETY: `BufMut` is unsafe to implement because callers write through the slice
// `chunk_mut()` returns (possibly via raw pointers) and then `advance_mut` over those
// bytes, trusting that the chunk is valid writable memory of the length it reports.
// `chunk_mut` returns `self.scratch`, a real, writable 64-byte buffer owned by the
// counter (an empty slice only once `remaining_mut()` is 0, as the trait documents),
// so writes through it are in bounds; it never panics. `advance_mut` only adds to
// `count`, saturating, which is how the trait says an advance past `remaining_mut()`
// must behave, and never reads the scratch bytes, so it does not rely on the caller
// having initialized them. The overridden `put`, `put_slice` and `put_bytes` (and the
// provided `put_u8`/`put_uN`, which call `put_slice`) skip the scratch and only count.
unsafe impl BufMut for ByteCounter {
    #[allow(clippy::arithmetic_side_effects)]
    fn remaining_mut(&self) -> usize {
        usize::MAX - self.count
    }

    #[allow(clippy::arithmetic_side_effects)]
    unsafe fn advance_mut(&mut self, cnt: usize) {
        self.count = self.count.saturating_add(cnt);
    }

    #[allow(clippy::indexing_slicing)]
    fn chunk_mut(&mut self) -> &mut bytes::buf::UninitSlice {
        let len = if self.remaining_mut() == 0 {
            0
        } else {
            BYTE_COUNTER_SCRATCH
        };
        bytes::buf::UninitSlice::uninit(&mut self.scratch[..len])
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn put<T: bytes::buf::Buf>(&mut self, src: T)
    where
        Self: Sized,
    {
        self.count += src.remaining();
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn put_bytes(&mut self, _val: u8, cnt: usize) {
        self.count += cnt;
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn put_slice(&mut self, src: &[u8]) {
        self.count += src.len()
    }
}

pub trait RLPEncode {
    fn encode(&self, buf: &mut dyn BufMut);

    fn length(&self) -> usize {
        // Run the `encode` function, but only counting the bytes pushed.
        let mut counter = ByteCounter::new();
        self.encode(&mut counter);
        counter.count
    }

    fn encode_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode(&mut buf);
        buf
    }
}

impl RLPEncode for bool {
    #[inline(always)]
    fn encode(&self, buf: &mut dyn BufMut) {
        if *self {
            buf.put_u8(0x01);
        } else {
            buf.put_u8(RLP_NULL);
        }
    }

    #[inline(always)]
    fn length(&self) -> usize {
        1
    }
}

// integer types impls

#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
fn impl_encode<const N: usize>(value_be: [u8; N], buf: &mut dyn BufMut) {
    // count leading zeros
    let mut i = 0;
    while i < N && value_be[i] == 0 {
        i += 1;
    }

    // 0, also known as null or the empty string is 0x80
    if i == N {
        buf.put_u8(RLP_NULL);
        return;
    }

    let first = value_be[i];

    // for a single byte whose value is in the [0x00, 0x7f] range, that byte is its own RLP encoding.
    if i == N - 1 && first <= 0x7f {
        buf.put_u8(first);
        return;
    }

    // if a string is 0-55 bytes long, the RLP encoding consists of a
    // single byte with value RLP_NULL (0x80) plus the length of the string followed by the string.
    let len = N - i;
    buf.put_u8(RLP_NULL + len as u8);
    buf.put_slice(&value_be[i..]);
}

impl RLPEncode for u8 {
    fn encode(&self, buf: &mut dyn BufMut) {
        impl_encode(self.to_be_bytes(), buf);
    }

    #[inline]
    fn length(&self) -> usize {
        impl_length_integers(self.checked_ilog2().unwrap_or(0), *self)
    }
}

impl RLPEncode for u16 {
    fn encode(&self, buf: &mut dyn BufMut) {
        impl_encode(self.to_be_bytes(), buf);
    }
    #[inline]
    #[allow(clippy::as_conversions)]
    fn length(&self) -> usize {
        impl_length_integers(self.checked_ilog2().unwrap_or(0), (self & 0xff) as u8)
    }
}

impl RLPEncode for u32 {
    fn encode(&self, buf: &mut dyn BufMut) {
        impl_encode(self.to_be_bytes(), buf);
    }

    #[inline]
    #[allow(clippy::as_conversions)]
    fn length(&self) -> usize {
        impl_length_integers(self.checked_ilog2().unwrap_or(0), (self & 0xff) as u8)
    }
}

impl RLPEncode for u64 {
    fn encode(&self, buf: &mut dyn BufMut) {
        impl_encode(self.to_be_bytes(), buf);
    }

    #[inline]
    #[allow(clippy::as_conversions)]
    fn length(&self) -> usize {
        impl_length_integers(self.checked_ilog2().unwrap_or(0), (self & 0xff) as u8)
    }
}

impl RLPEncode for usize {
    fn encode(&self, buf: &mut dyn BufMut) {
        impl_encode(self.to_be_bytes(), buf);
    }

    #[inline]
    #[allow(clippy::as_conversions)]
    fn length(&self) -> usize {
        impl_length_integers(self.checked_ilog2().unwrap_or(0), (self & 0xff) as u8)
    }
}

impl RLPEncode for u128 {
    fn encode(&self, buf: &mut dyn BufMut) {
        impl_encode(self.to_be_bytes(), buf);
    }

    #[inline]
    #[allow(clippy::as_conversions)]
    fn length(&self) -> usize {
        impl_length_integers(self.checked_ilog2().unwrap_or(0), (self & 0xff) as u8)
    }
}

impl RLPEncode for () {
    fn encode(&self, buf: &mut dyn BufMut) {
        buf.put_u8(RLP_NULL);
    }
    #[inline]
    fn length(&self) -> usize {
        1
    }
}

impl RLPEncode for [u8] {
    #[inline(always)]
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing,
        clippy::unwrap_used
    )]
    fn encode(&self, buf: &mut dyn BufMut) {
        if self.len() == 1 && self[0] < RLP_NULL {
            buf.put_u8(self[0]);
        } else {
            let len = self.len();
            if len < 56 {
                buf.put_u8(RLP_NULL + len as u8);
            } else {
                let bytes = len.to_be_bytes();
                let start = bytes.iter().position(|&x| x != 0).unwrap();
                let len = bytes.len() - start;
                buf.put_u8(0xb7 + len as u8);
                buf.put_slice(&bytes[start..]);
            }
            buf.put_slice(self);
        }
    }

    #[inline]
    #[allow(clippy::indexing_slicing)]
    fn length(&self) -> usize {
        if self.is_empty() {
            return 1;
        }
        bytes_length(self.len(), self[0])
    }
}

impl<const N: usize> RLPEncode for [u8; N] {
    #[inline]
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_ref().encode(buf)
    }

    #[inline]
    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    fn length(&self) -> usize {
        if N == 1 && self[0] <= 0x7f {
            return 1;
        }

        if N < 56 {
            return 1 + N;
        }

        // long case
        let be_len = if N == 0 {
            1
        } else {
            (N.ilog2() as usize / 8) + 1
        };

        1 + be_len + N
    }
}

impl RLPEncode for str {
    #[inline]
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for &str {
    #[inline]
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for String {
    #[inline]
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for U256 {
    #[inline]
    #[allow(clippy::as_conversions, clippy::indexing_slicing)]
    fn encode(&self, buf: &mut dyn BufMut) {
        if self.is_zero() {
            buf.put_u8(RLP_NULL);
            return;
        }
        let leading_zeros_in_bytes: usize = (self.leading_zeros() / 8) as usize;
        let bytes = self.to_big_endian();
        bytes[leading_zeros_in_bytes..].encode(buf)
    }

    #[inline]
    #[allow(clippy::as_conversions)]
    fn length(&self) -> usize {
        let ilog = self.bits().saturating_sub(1);
        impl_length_integers(ilog as u32, (self.low_u32() & 0xff) as u8)
    }
}

impl<T: RLPEncode> RLPEncode for Vec<T> {
    #[inline(always)]
    fn encode(&self, buf: &mut dyn BufMut) {
        if self.is_empty() {
            buf.put_u8(0xc0);
        } else {
            let payload_len: usize = self.iter().map(|item| item.length()).sum();

            encode_length(payload_len, buf);

            for item in self {
                item.encode(buf);
            }
        }
    }

    #[inline]
    #[allow(clippy::arithmetic_side_effects)]
    fn length(&self) -> usize {
        if self.is_empty() {
            // 0xc0 (1 byte)
            return 1;
        }

        let mut payload_len = 0usize;
        for item in self {
            payload_len += item.length();
        }

        list_length(payload_len)
    }
}

#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
pub fn encode_length(total_len: usize, buf: &mut dyn BufMut) {
    if total_len < 56 {
        buf.put_u8(0xc0 + total_len as u8);
    } else {
        let bytes = total_len.to_be_bytes();
        let start = (total_len.leading_zeros() / 8) as usize;
        let len = bytes.len() - start;
        buf.put_u8(0xf7 + len as u8);
        buf.put_slice(&bytes[start..]);
    }
}

impl<S: RLPEncode, T: RLPEncode> RLPEncode for (S, T) {
    fn encode(&self, buf: &mut dyn BufMut) {
        super::structs::Encoder::new(buf)
            .encode_field(&self.0)
            .encode_field(&self.1)
            .finish();
    }

    #[inline]
    #[allow(clippy::arithmetic_side_effects)]
    fn length(&self) -> usize {
        let payload_len = self.0.length() + self.1.length();
        list_length(payload_len)
    }
}

impl<S: RLPEncode, T: RLPEncode, U: RLPEncode> RLPEncode for (S, T, U) {
    fn encode(&self, buf: &mut dyn BufMut) {
        super::structs::Encoder::new(buf)
            .encode_field(&self.0)
            .encode_field(&self.1)
            .encode_field(&self.2)
            .finish();
    }

    #[inline]
    #[allow(clippy::arithmetic_side_effects)]
    fn length(&self) -> usize {
        let payload_len = self.0.length() + self.1.length() + self.2.length();
        list_length(payload_len)
    }
}

impl<S: RLPEncode, T: RLPEncode, U: RLPEncode, V: RLPEncode> RLPEncode for (S, T, U, V) {
    fn encode(&self, buf: &mut dyn BufMut) {
        super::structs::Encoder::new(buf)
            .encode_field(&self.0)
            .encode_field(&self.1)
            .encode_field(&self.2)
            .encode_field(&self.3)
            .finish();
    }

    #[inline]
    #[allow(clippy::arithmetic_side_effects)]
    fn length(&self) -> usize {
        let payload_len = self.0.length() + self.1.length() + self.2.length() + self.3.length();
        list_length(payload_len)
    }
}

impl<S: RLPEncode, T: RLPEncode, U: RLPEncode, V: RLPEncode, W: RLPEncode> RLPEncode
    for (S, T, U, V, W)
{
    fn encode(&self, buf: &mut dyn BufMut) {
        super::structs::Encoder::new(buf)
            .encode_field(&self.0)
            .encode_field(&self.1)
            .encode_field(&self.2)
            .encode_field(&self.3)
            .encode_field(&self.4)
            .finish();
    }

    #[inline]
    #[allow(clippy::arithmetic_side_effects)]
    fn length(&self) -> usize {
        let payload_len =
            self.0.length() + self.1.length() + self.2.length() + self.3.length() + self.4.length();
        list_length(payload_len)
    }
}

impl RLPEncode for Ipv4Addr {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.octets().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(&self.octets())
    }
}

impl RLPEncode for Ipv6Addr {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.octets().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(&self.octets())
    }
}

impl RLPEncode for IpAddr {
    fn encode(&self, buf: &mut dyn BufMut) {
        match self {
            IpAddr::V4(ip) => ip.encode(buf),
            IpAddr::V6(ip) => ip.encode(buf),
        }
    }

    #[inline]
    fn length(&self) -> usize {
        match self {
            IpAddr::V4(ipv4_addr) => RLPEncode::length(&ipv4_addr.octets()),
            IpAddr::V6(ipv6_addr) => RLPEncode::length(&ipv6_addr.octets()),
        }
    }
}

impl RLPEncode for Bytes {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_ref().encode(buf)
    }

    fn length(&self) -> usize {
        self.as_ref().length()
    }
}

// encoding for Ethereum types

impl RLPEncode for ethereum_types::H32 {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for ethereum_types::H64 {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for ethereum_types::H128 {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for ethereum_types::Address {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for ethereum_types::H256 {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for ethereum_types::H264 {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for ethereum_types::H512 {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for ethereum_types::Signature {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.as_bytes().encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(self.as_bytes())
    }
}

impl RLPEncode for ethereum_types::Bloom {
    fn encode(&self, buf: &mut dyn BufMut) {
        self.0.encode(buf)
    }

    #[inline]
    fn length(&self) -> usize {
        RLPEncode::length(&self.0)
    }
}

pub trait PayloadRLPEncode {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut);
    fn encode_payload_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode_payload(&mut buf);
        buf
    }
}

#[cfg(test)]
mod byte_counter_tests {
    use super::*;
    use alloc::vec;

    /// Encodes like the wrapped value but keeps the provided `length()`, which runs
    /// `encode` into a `ByteCounter`. Most `RLPEncode` impls override `length()` with
    /// arithmetic, so without the wrapper the counter would never run.
    struct DefaultLength<'a, T: ?Sized>(&'a T);

    impl<T: RLPEncode + ?Sized> RLPEncode for DefaultLength<'_, T> {
        fn encode(&self, buf: &mut dyn BufMut) {
            self.0.encode(buf)
        }
    }

    fn check<T: RLPEncode + ?Sized>(value: &T) {
        let wrapped = DefaultLength(value);
        assert_eq!(wrapped.length(), value.encode_to_vec().len());
        assert_eq!(value.length(), value.encode_to_vec().len());
    }

    /// `length()` on `DefaultLength` drives the `unsafe impl BufMut for ByteCounter`
    /// through every write path the encoders use (single bytes, short and long
    /// strings, list headers, nested lists, whose items' own `length()` also runs).
    #[test]
    fn byte_counter_length_matches_encoding() {
        check(&true);
        check(&0u8);
        check(&0x7fu8);
        check(&0x80u8);
        check(&u64::MAX);
        check(&u128::MAX);
        check(&U256::MAX);
        check(&());
        check("");
        check("a string longer than fifty-five bytes, to take the long-length path");
        check(&[0u8; 0][..]);
        check(&[1u8; 56][..]);
        check(&[0xAAu8; 32]);
        check(&Bytes::from_static(&[7u8; 300]));
        check(&vec![1u64, 2, 3]);
        check(&vec![vec![0u8; 60]; 5]);
        check(&(1u8, String::from("x"), vec![U256::one()]));
        check(&IpAddr::V6(Ipv6Addr::LOCALHOST));
        check(&ethereum_types::H256::repeat_byte(0x11));
    }

    /// Generic `BufMut` code writes through `chunk_mut` and `advance_mut` instead of
    /// the overridden `put_*` methods. `Limit` does (its `put_slice` is the provided
    /// one), so this writes into the scratch buffer across several chunks.
    #[test]
    fn byte_counter_through_chunk_mut() {
        let mut counter = ByteCounter::new();
        let chunk = counter.chunk_mut();
        assert_eq!(chunk.len(), BYTE_COUNTER_SCRATCH);
        chunk.write_byte(0, 0xAA);
        chunk.copy_from_slice(&[0x55; BYTE_COUNTER_SCRATCH]);
        // SAFETY: the whole chunk was just written.
        unsafe { counter.advance_mut(BYTE_COUNTER_SCRATCH) };
        assert_eq!(counter.count, BYTE_COUNTER_SCRATCH);

        let mut limited = (&mut counter).limit(1000);
        limited.put_slice(&[1u8; 150]);
        limited.put_bytes(2, 30);
        assert_eq!(counter.count, BYTE_COUNTER_SCRATCH + 180);

        // At the end of the range the chunk is empty, as `BufMut` requires.
        counter.count = usize::MAX;
        assert_eq!(counter.remaining_mut(), 0);
        assert_eq!(counter.chunk_mut().len(), 0);
    }
}
