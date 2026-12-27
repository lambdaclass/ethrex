#[cfg(not(feature = "std"))]
use alloc::vec::Vec;
use ethereum_types::H256;
use ethrex_crypto::Crypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode, error::RLPDecodeError, structs::Encoder};

use crate::rkyv_utils::H256Wrapper;

/// Struct representing a trie node hash
/// If the encoded node is less than 32 bits, contains the encoded node itself
// TODO: Check if we can omit the Inline variant, as nodes will always be bigger than 32 bits in our use case
// TODO: Check if making this `Copy` can make the code less verbose at a reasonable performance cost
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Hash,
    PartialOrd,
    Ord,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    rkyv::Serialize,
    rkyv::Deserialize,
    rkyv::Archive,
)]
pub enum NodeHash {
    Hashed(#[rkyv(with=H256Wrapper)] H256),
    // Inline is always len < 32. We need to store the length of the data, a u8 is enough.
    Inline(([u8; 31], u8)),
}

impl AsRef<[u8]> for NodeHash {
    #[allow(clippy::as_conversions, clippy::indexing_slicing)]
    fn as_ref(&self) -> &[u8] {
        match self {
            NodeHash::Inline((slice, len)) => &slice[0..(*len as usize)],
            NodeHash::Hashed(x) => x.as_bytes(),
        }
    }
}

impl NodeHash {
    /// Returns the `NodeHash` of an encoded node (encoded using the NodeEncoder)
    ///
    /// `crypto` is a generic parameter, here and in every hashing function of
    /// this crate, instead of a `&dyn Crypto`. Passing a concrete provider to a
    /// `&dyn Crypto` parameter makes the compiler emit that provider's whole
    /// vtable, which keeps every one of its methods linked in. This crate names
    /// `NativeCrypto` where no provider is in scope, so a zkVM guest, which
    /// hashes through its own provider, would also link `NativeCrypto`'s
    /// modexp, pairing and signature code. With a generic parameter those calls
    /// are dispatched statically and reference `keccak256` alone. `?Sized`
    /// keeps accepting the callers that hold a `&dyn Crypto`.
    pub fn from_encoded(encoded: &[u8], crypto: &(impl Crypto + ?Sized)) -> NodeHash {
        if encoded.len() >= 32 {
            let hash = crypto.keccak256(encoded);
            NodeHash::Hashed(H256::from_slice(&hash))
        } else {
            NodeHash::from_slice(encoded)
        }
    }

    /// Converts a slice of an already hashed data (in case it's not inlineable) to a NodeHash.
    /// Panics if the slice is over 32 bytes
    /// If you need to hash it in case its len >= 32 see `from_encoded`
    #[allow(clippy::as_conversions, clippy::indexing_slicing)]
    pub(crate) fn from_slice(slice: &[u8]) -> NodeHash {
        match slice.len() {
            0..32 => {
                let mut buffer = [0; 31];
                buffer[0..slice.len()].copy_from_slice(slice);
                NodeHash::Inline((buffer, slice.len() as u8))
            }
            _ => NodeHash::Hashed(H256::from_slice(slice)),
        }
    }

    /// Returns the finalized hash
    /// NOTE: This will hash smaller nodes, only use to get the final root hash, not for intermediate node hashes
    pub fn finalize(self, crypto: &(impl Crypto + ?Sized)) -> H256 {
        match self {
            NodeHash::Inline(_) => H256(crypto.keccak256(self.as_ref())),
            NodeHash::Hashed(x) => x,
        }
    }

    /// Returns the inline RLP bytes iff `self` is a well-formed non-empty `NodeHash::Inline`
    /// (`1..=31` bytes). Returns `None` for `Hashed`, empty inline (`len == 0`), or malformed
    /// out-of-range inline lengths (`len > 31`) without panicking.
    #[inline]
    pub fn inline_bytes_checked(&self) -> Option<&[u8]> {
        match self {
            NodeHash::Inline((slice, len)) => {
                let len = usize::from(*len);
                if len == 0 || len > slice.len() {
                    None
                } else {
                    slice.get(..len)
                }
            }
            NodeHash::Hashed(_) => None,
        }
    }

    /// Returns true if the hash is valid.
    /// Empty inline hashes (`len == 0`) and malformed out-of-range inline lengths (`len > 31`)
    /// are considered invalid.
    pub fn is_valid(&self) -> bool {
        !matches!(self, NodeHash::Inline((slice, len)) if *len == 0 || usize::from(*len) > slice.len())
    }

    /// Encodes this NodeHash with the given encoder.
    pub fn encode<'a>(&self, mut encoder: Encoder<'a>) -> Encoder<'a> {
        match self {
            NodeHash::Inline(_) => {
                encoder = encoder.encode_raw(self.as_ref());
            }
            NodeHash::Hashed(_) => {
                encoder = encoder.encode_bytes(self.as_ref());
            }
        }
        encoder
    }

    #[allow(clippy::as_conversions)]
    pub fn len(&self) -> usize {
        match self {
            NodeHash::Hashed(h256) => h256.as_bytes().len(),
            NodeHash::Inline(value) => value.1 as usize,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            NodeHash::Hashed(h256) => h256.as_bytes().is_empty(),
            NodeHash::Inline(value) => value.1 == 0,
        }
    }
}

impl From<H256> for NodeHash {
    fn from(value: H256) -> Self {
        NodeHash::Hashed(value)
    }
}

impl From<NodeHash> for Vec<u8> {
    fn from(val: NodeHash) -> Self {
        val.as_ref().to_vec()
    }
}

impl From<&NodeHash> for Vec<u8> {
    fn from(val: &NodeHash) -> Self {
        val.as_ref().to_vec()
    }
}

impl Default for NodeHash {
    fn default() -> Self {
        NodeHash::Inline(([0; 31], 0))
    }
}

// Encoded as Vec<u8>
impl RLPEncode for NodeHash {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        RLPEncode::encode(&Into::<Vec<u8>>::into(self), buf)
    }

    #[allow(clippy::as_conversions)]
    fn length(&self) -> usize {
        match self {
            NodeHash::Hashed(_) => 33,                   // 1 byte prefix + 32 bytes
            NodeHash::Inline((_, 0)) => 1,               // if empty then it's encoded to RLP_NULL
            NodeHash::Inline((_, len)) => *len as usize, // already encoded
        }
    }
}

impl RLPDecode for NodeHash {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), ethrex_rlp::error::RLPDecodeError> {
        let (hash, rest): (Vec<u8>, &[u8]);
        (hash, rest) = RLPDecode::decode_unfinished(rlp)?;
        if hash.len() > 32 {
            return Err(RLPDecodeError::InvalidLength);
        }
        let hash = NodeHash::from_slice(&hash);
        Ok((hash, rest))
    }
}
