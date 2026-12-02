#[cfg(not(feature = "std"))]
use alloc::{string::ToString, vec::Vec};
use core::array;

// Contains RLP encoding and decoding implementations for Trie Nodes
// This encoding is only used to store the nodes in the DB, it is not the encoding used for hash computation
use ethrex_rlp::{
    constants::RLP_NULL,
    decode::{RLPDecode, decode_bytes},
    encode::{RLPEncode, encode_length},
    error::RLPDecodeError,
    structs::{Decoder, Encoder},
};

use ethrex_crypto::NativeCrypto;

use super::node::{BranchNode, ExtensionNode, LeafNode, Node};
use crate::{Nibbles, NodeHash};

// SAFETY: `NativeCrypto` is used here instead of a crypto provider parameter because
// `RLPEncode` is a fixed trait signature that cannot accept extra parameters.
// This is safe in the `commit()` path: `NodeRef::commit()` recursively populates
// child `OnceLock` hashes before calling `encode()`, so `compute_hash_ref` returns
// cached values without invoking keccak. If `encode()` were called on uncommitted
// nodes (e.g. from `put_batch_no_alloc`), `NativeCrypto` would be used and the
// result stored in the `OnceLock` — but this only happens in native storage paths
// where `NativeCrypto` is the correct provider.
impl RLPEncode for BranchNode {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        // Resolve each child's hash once: the length pass and the encode pass
        // both needed it, so a 16-choice branch was paying 32 resolutions.
        let hashes: [&NodeHash; 16] =
            array::from_fn(|i| self.choices[i].compute_hash_ref(&NativeCrypto));

        let value_len = <[u8] as RLPEncode>::length(&self.value);
        let payload_len = hashes
            .iter()
            .fold(value_len, |acc, hash| acc + RLPEncode::length(*hash));

        encode_length(payload_len, buf);
        for hash in hashes {
            match hash {
                NodeHash::Hashed(hash) => hash.0.encode(buf),
                NodeHash::Inline((_, 0)) => buf.put_u8(RLP_NULL),
                NodeHash::Inline((encoded, len)) => buf.put_slice(&encoded[..*len as usize]),
            }
        }
        <[u8] as RLPEncode>::encode(&self.value, buf);
    }

    // Duplicated to prealloc the buffer and avoid calculating the payload length twice
    fn encode_to_vec(&self) -> Vec<u8> {
        let value_len = <[u8] as RLPEncode>::length(&self.value);
        let choices_len = self.choices.iter().fold(0, |acc, child| {
            acc + RLPEncode::length(child.compute_hash_ref(&NativeCrypto))
        });
        let payload_len = choices_len + value_len;

        let mut buf: Vec<u8> = Vec::with_capacity(payload_len + 3); // 3 byte prefix headroom

        encode_length(payload_len, &mut buf);
        for child in self.choices.iter() {
            match child.compute_hash_ref(&NativeCrypto) {
                NodeHash::Hashed(hash) => hash.0.encode(&mut buf),
                NodeHash::Inline((_, 0)) => buf.push(RLP_NULL),
                NodeHash::Inline((encoded, len)) => {
                    buf.extend_from_slice(&encoded[..*len as usize])
                }
            }
        }
        <[u8] as RLPEncode>::encode(&self.value, &mut buf);

        buf
    }
}

#[inline]
fn rlp_bytes_encoded_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 1 && bytes[0] < 0x80 {
        1
    } else if len < 56 {
        1 + len
    } else {
        let len_bytes = (usize::BITS as usize / 8) - (len.leading_zeros() as usize / 8);
        1 + len_bytes + len
    }
}

#[inline]
fn push_rlp_list_header(payload_len: usize, buf: &mut Vec<u8>) {
    if payload_len < 56 {
        buf.push(0xc0 + payload_len as u8);
    } else {
        let be = payload_len.to_be_bytes();
        let start = (payload_len.leading_zeros() / 8) as usize;
        let len_bytes = be.len() - start;
        buf.push(0xf7 + len_bytes as u8);
        buf.extend_from_slice(&be[start..]);
    }
}

#[inline]
fn push_rlp_bytes(bytes: &[u8], buf: &mut Vec<u8>) {
    let len = bytes.len();
    if len == 1 && bytes[0] < 0x80 {
        buf.push(bytes[0]);
    } else if len < 56 {
        buf.push(0x80 + len as u8);
        buf.extend_from_slice(bytes);
    } else {
        let be = len.to_be_bytes();
        let start = (len.leading_zeros() / 8) as usize;
        let len_bytes = be.len() - start;
        buf.push(0xb7 + len_bytes as u8);
        buf.extend_from_slice(&be[start..]);
        buf.extend_from_slice(bytes);
    }
}

#[inline]
fn push_node_hash(hash: &NodeHash, buf: &mut Vec<u8>) {
    match hash {
        NodeHash::Hashed(h) => {
            buf.push(0xa0);
            buf.extend_from_slice(&h.0);
        }
        NodeHash::Inline((_, 0)) => buf.push(RLP_NULL),
        NodeHash::Inline((encoded, len)) => buf.extend_from_slice(&encoded[..*len as usize]),
    }
}

impl BranchNode {
    /// Concrete-typed sibling of `<Self as RLPEncode>::encode`, appending into a
    /// `Vec<u8>` directly without `&mut dyn BufMut` vtable calls.
    #[inline]
    pub fn encode_into_vec(&self, buf: &mut Vec<u8>) {
        let hashes: [&NodeHash; 16] =
            array::from_fn(|i| self.choices[i].compute_hash_ref(&NativeCrypto));

        let value_len = rlp_bytes_encoded_len(&self.value);
        let payload_len = hashes
            .iter()
            .fold(value_len, |acc, hash| acc + RLPEncode::length(*hash));

        buf.reserve(payload_len + 3);
        push_rlp_list_header(payload_len, buf);
        for hash in hashes {
            push_node_hash(hash, buf);
        }
        push_rlp_bytes(&self.value, buf);
    }
}

impl ExtensionNode {
    /// Zero-allocation monomorphic RLP encoding into `buf`.
    #[inline]
    pub fn encode_into_vec(&self, buf: &mut Vec<u8>) {
        let child_hash = self.child.compute_hash_ref(&NativeCrypto);
        let child_len = RLPEncode::length(child_hash);
        let mut stack_compact = [0u8; 34];
        let heap_compact;
        let compact: &[u8] = if let Some(s) = self.prefix.encode_compact_into(&mut stack_compact) {
            s
        } else {
            heap_compact = self.prefix.encode_compact();
            &heap_compact
        };
        let payload_len = rlp_bytes_encoded_len(compact) + child_len;
        buf.reserve(payload_len + 3);
        push_rlp_list_header(payload_len, buf);
        push_rlp_bytes(compact, buf);
        push_node_hash(child_hash, buf);
    }
}

/// Zero-allocation monomorphic RLP encoding of a leaf `(partial, value)` directly into `buf`.
#[inline]
pub(crate) fn encode_leaf_into_vec(partial: &Nibbles, value: &[u8], buf: &mut Vec<u8>) {
    let mut stack_compact = [0u8; 34];
    let heap_compact;
    let compact: &[u8] = if let Some(s) = partial.encode_compact_into(&mut stack_compact) {
        s
    } else {
        heap_compact = partial.encode_compact();
        &heap_compact
    };
    let payload_len = rlp_bytes_encoded_len(compact) + rlp_bytes_encoded_len(value);
    buf.reserve(payload_len + 3);
    push_rlp_list_header(payload_len, buf);
    push_rlp_bytes(compact, buf);
    push_rlp_bytes(value, buf);
}

impl LeafNode {
    /// Zero-allocation monomorphic RLP encoding into `buf`.
    #[inline]
    pub fn encode_into_vec(&self, buf: &mut Vec<u8>) {
        encode_leaf_into_vec(&self.partial, &self.value, buf);
    }
}

impl Node {
    #[inline]
    pub fn encode_into_vec(&self, buf: &mut Vec<u8>) {
        match self {
            Node::Branch(n) => n.encode_into_vec(buf),
            Node::Extension(n) => n.encode_into_vec(buf),
            Node::Leaf(n) => n.encode_into_vec(buf),
        }
    }
}

impl RLPEncode for ExtensionNode {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let mut encoder = Encoder::new(buf).encode_bytes(&self.prefix.encode_compact());
        encoder = self.child.compute_hash(&NativeCrypto).encode(encoder);
        encoder.finish();
    }

    fn encode_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode_into_vec(&mut buf);
        buf
    }
}

impl RLPEncode for LeafNode {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_bytes(&self.partial.encode_compact())
            .encode_bytes(&self.value)
            .finish()
    }

    fn encode_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode_into_vec(&mut buf);
        buf
    }
}

impl RLPEncode for Node {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        match self {
            Node::Branch(n) => n.encode(buf),
            Node::Extension(n) => n.encode(buf),
            Node::Leaf(n) => n.encode(buf),
        }
    }

    fn encode_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode_into_vec(&mut buf);
        buf
    }
}

impl RLPDecode for Node {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let mut rlp_items_len = 0;
        let mut rlp_items: [Option<&[u8]>; 17] = Default::default();
        let mut decoder = Decoder::new(rlp)?;
        let mut item;
        // Get encoded fields

        // Check if we reached the end or if we decoded more items than the ones we need
        while !decoder.is_done() && rlp_items_len < 17 {
            (item, decoder) = decoder.get_encoded_item_ref()?;
            rlp_items[rlp_items_len] = Some(item);
            rlp_items_len += 1;
        }
        if !decoder.is_done() {
            return Err(RLPDecodeError::Custom(
                "Invalid arg count for Node, expected 2 or 17, got more than 17".to_string(),
            ));
        }
        // Deserialize into node depending on the available fields
        let node = match rlp_items_len {
            // Leaf or Extension Node
            2 => {
                let (path, _) = decode_bytes(rlp_items[0].expect("we already checked the length"))?;
                let path = Nibbles::decode_compact(path);
                if path.is_leaf() {
                    // Decode as Leaf
                    let (value, _) =
                        decode_bytes(rlp_items[1].expect("we already checked the length"))?;
                    LeafNode {
                        partial: path,
                        value: value.to_vec(),
                    }
                    .into()
                } else {
                    // Decode as Extension
                    ExtensionNode {
                        prefix: path,
                        child: decode_child(rlp_items[1].expect("we already checked the length"))?
                            .into(),
                    }
                    .into()
                }
            }
            // Branch Node
            17 => {
                let mut choices = BranchNode::EMPTY_CHOICES;
                for (choice, item) in choices.iter_mut().zip(&rlp_items) {
                    *choice = decode_child(item.expect("we already checked the length"))?.into();
                }
                let (value, _) =
                    decode_bytes(rlp_items[16].expect("we already checked the length"))?;
                BranchNode {
                    choices,
                    value: value.to_vec(),
                }
                .into()
            }
            n => {
                return Err(RLPDecodeError::Custom(format!(
                    "Invalid arg count for Node, expected 2 or 17, got {n}"
                )));
            }
        };
        Ok((node, decoder.finish()?))
    }
}

/// Decodes a child reference: an empty string for no child, a 32-byte string
/// for the child's hash, or the child itself embedded as a list. A child is
/// embedded exactly when its encoding is shorter than a hash, so an embedded
/// child of 32 bytes or more is rejected, as is a string of any other length.
/// `NodeHash::from_slice` would otherwise panic on a longer one and read one of
/// exactly 32 bytes as a hash (execution-specs #3934).
fn decode_child(rlp: &[u8]) -> Result<NodeHash, RLPDecodeError> {
    match decode_bytes(rlp) {
        Ok((hash, &[])) if hash.len() == 32 => Ok(NodeHash::from_slice(hash)),
        Ok((&[], &[])) => Ok(NodeHash::default()),
        Ok(_) => Err(RLPDecodeError::InvalidLength),
        Err(_) if rlp.len() < 32 => Ok(NodeHash::from_slice(rlp)),
        Err(_) => Err(RLPDecodeError::InvalidLength),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch whose first child is `child` spliced in as is, with the other
    /// fifteen slots and the value empty.
    fn branch_with_raw_child(child: &[u8]) -> Vec<u8> {
        let mut payload = child.to_vec();
        payload.extend_from_slice(&[RLP_NULL; 16]);
        let mut encoded = Vec::new();
        encode_length(payload.len(), &mut encoded);
        encoded.extend_from_slice(&payload);
        encoded
    }

    fn leaf(value_len: usize) -> Vec<u8> {
        LeafNode::new(Nibbles::from_hex(vec![1, 16]), vec![0xab; value_len]).encode_to_vec()
    }

    #[test]
    fn decodes_an_embedded_child_shorter_than_a_hash() {
        let child = leaf(20);
        assert!(child.len() < 32);
        let Node::Branch(branch) = Node::decode(&branch_with_raw_child(&child)).unwrap() else {
            panic!("expected a branch");
        };
        assert_eq!(branch.choices[0], NodeHash::from_slice(&child).into());
    }

    #[test]
    fn rejects_an_embedded_child_of_32_bytes_or_more() {
        // 32 bytes used to be read as a hash, and longer ones panicked.
        for value_len in [29, 30, 60] {
            let child = leaf(value_len);
            assert!(child.len() >= 32);
            assert!(Node::decode(&branch_with_raw_child(&child)).is_err());
        }
    }

    #[test]
    fn rejects_a_child_string_that_is_not_a_hash() {
        let mut child = vec![0x80 + 20];
        child.extend_from_slice(&[0xab; 20]);
        assert!(Node::decode(&branch_with_raw_child(&child)).is_err());
    }
}
