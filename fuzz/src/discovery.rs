//! The discovery targets: discv4 packets, discv5 packets and ENRs, all of which any host on
//! the internet can send to the node's UDP port before any handshake.

use std::str::FromStr;

use bytes::Bytes;
use ethrex_p2p::{
    discovery::{
        fuzzing::{
            Discv4Harness, Discv5Harness, Discv5Received, discv4_message_variant,
            discv5_message_variant, enr_signer, is_signed_record_of,
        },
        is_discv4_packet,
    },
    discv4::messages::{Message as V4Message, Packet as V4Packet},
    discv5::messages::Message as V5Message,
    peer_filter::{EthForkIdFilter, PeerFilter},
    types::{Node, NodeRecord},
    utils::node_id,
};
use ethrex_rlp::{
    decode::{RLPDecode, decode_rlp_item, get_item_with_prefix},
    encode::RLPEncode,
    structs::Decoder,
};
use secp256k1::SecretKey;

use crate::take;

/// A record's encoding split into its raw items: signature, seq and each (key, value).
type RawRecord<'a> = (&'a [u8], &'a [u8], Vec<(Bytes, &'a [u8])>);

fn raw_record(bytes: &[u8]) -> Option<RawRecord<'_>> {
    let decoder = Decoder::new(bytes).ok()?;
    let (signature, decoder) = decoder.get_encoded_item_ref().ok()?;
    let (seq, mut decoder) = decoder.get_encoded_item_ref().ok()?;
    let mut pairs = vec![];
    loop {
        let (key, next): (Option<Bytes>, _) = decoder.decode_optional_field();
        let Some(key) = key else {
            return Some((signature, seq, pairs));
        };
        let (value, next) = next.get_encoded_item_ref().ok()?;
        pairs.push((key, value));
        decoder = next;
    }
}

/// Whether two encodings of a record differ only in the value of their `eth` entry. That
/// difference is known and left as is (see #7779): the node keeps only the fork id of an
/// `eth` entry, dropping later list elements as the eth ENR spec allows, and verifies the
/// signature over the rebuilt entry, so such a record verifies in a form other than the
/// one received. The target tolerates exactly that difference and fails on any other.
fn only_eth_entry_differs(received: &[u8], rebuilt: &[u8]) -> bool {
    let (Some(received), Some(rebuilt)) = (raw_record(received), raw_record(rebuilt)) else {
        return false;
    };
    let eth = |(_, _, pairs): &RawRecord<'_>| {
        pairs
            .iter()
            .find(|(key, _)| key.as_ref() == b"eth")
            .map(|(_, value)| value.to_vec())
    };
    let without_eth = |(signature, seq, pairs): &RawRecord<'_>| {
        let pairs: Vec<(Bytes, Vec<u8>)> = pairs
            .iter()
            .filter(|(key, _)| key.as_ref() != b"eth")
            .map(|(key, value)| (key.clone(), value.to_vec()))
            .collect();
        (signature.to_vec(), seq.to_vec(), pairs)
    };
    eth(&received).is_some()
        && eth(&received) != eth(&rebuilt)
        && without_eth(&received) == without_eth(&rebuilt)
}

/// The `discv4_packet` target: `mode || rest`. With an even `mode`, `rest` is `packet-type ||
/// packet-data`, hashed and signed by a fixed peer key as a real peer would; with an odd
/// one it is the datagram as is. Runs what the discovery server does with a datagram
/// before it consults its peer table, and returns the variant decoded.
pub fn discv4_packet(harness: &Discv4Harness, data: &[u8]) -> Option<&'static str> {
    let (mode, rest) = data.split_first()?;
    let sealed = mode.is_multiple_of(2);
    let wire = if sealed {
        harness.seal(rest)
    } else {
        rest.to_vec()
    };
    // The shared UDP port sends a datagram to discv4 only when the hash checks out.
    if !is_discv4_packet(&wire) {
        return None;
    }
    let packet = V4Packet::decode(&wire).ok()?;
    if sealed {
        assert_eq!(
            packet.get_public_key(),
            harness.peer_public_key(),
            "recovered the wrong sender from a correctly signed packet"
        );
    }
    let sender = packet.get_node_id();
    let message = packet.get_message();
    // The node re-encodes what it relays and answers with.
    let mut buf = Vec::new();
    message.encode_with_header(&mut buf, &enr_signer());
    match message {
        V4Message::Neighbors(neighbors) => {
            for node in &neighbors.nodes {
                let _ = node.node_id();
                let _ = node.udp_addr();
            }
        }
        V4Message::ENRResponse(response) => {
            if is_signed_record_of(&response.node_record, sender) {
                let _ = Node::from_enr(&response.node_record);
            }
        }
        V4Message::Ping(_)
        | V4Message::Pong(_)
        | V4Message::FindNode(_)
        | V4Message::ENRRequest(_) => {}
    }
    Some(discv4_message_variant(message))
}

fn array<const N: usize>(data: &mut &[u8]) -> [u8; N] {
    let mut out = [0; N];
    let bytes = take(data, N);
    out[..bytes.len()].copy_from_slice(bytes);
    out
}

/// How a `discv5_packet` input was sealed, by `mode % 5`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Discv5Mode {
    /// An ordinary packet under the established session.
    Ordinary,
    /// A handshake from a known contact, without a record.
    HandshakeKnown,
    /// A handshake from an unknown node, vouched for by the record it carries.
    HandshakeWithRecord,
    /// Any flag and authdata, the message bytes unencrypted.
    Header,
    /// The datagram as is.
    Raw,
}

/// The `discv5_packet` target: `mode || nonce (12) || masking-iv (16) || rest`, sealed by
/// `mode % 5` (see [`Discv5Mode`]):
/// - ordinary and known handshake: `rest` is the message plaintext;
/// - handshake with record: `u16 length || record || plaintext`;
/// - header: `flag || u16 length || authdata || message`;
/// - raw: `rest` is the datagram (the nonce and IV bytes are part of it).
///
/// Returns the mode and what the node made of it.
pub fn discv5_packet(
    harness: &Discv5Harness,
    data: &[u8],
) -> Option<(Discv5Mode, Result<Discv5Received, String>)> {
    let (mode, mut rest) = data.split_first()?;
    let raw = rest;
    let nonce = array::<12>(&mut rest);
    let iv = array::<16>(&mut rest);
    let (mode, wire) = match mode % 5 {
        0 => (Discv5Mode::Ordinary, harness.seal_ordinary(nonce, iv, rest)),
        1 => (
            Discv5Mode::HandshakeKnown,
            harness.seal_handshake(nonce, iv, &[], rest),
        ),
        2 => {
            let record = crate::take_record(&mut rest);
            (
                Discv5Mode::HandshakeWithRecord,
                harness.seal_handshake(nonce, iv, record, rest),
            )
        }
        3 => {
            let flag = take(&mut rest, 1).first().copied().unwrap_or(0);
            let authdata = crate::take_record(&mut rest);
            (
                Discv5Mode::Header,
                harness.seal_header(flag, nonce, iv, authdata, rest),
            )
        }
        _ => (Discv5Mode::Raw, raw.to_vec()),
    };
    let received = harness.receive(&wire, mode == Discv5Mode::HandshakeKnown);
    if let Ok(Discv5Received::Ordinary(message) | Discv5Received::Handshake(message)) = &received {
        discv5_message_handling(message);
    }
    Some((mode, received))
}

/// What the node does with a decoded discv5 message before it needs its peer table:
/// re-encode it (requests are answered with their `req_id`), and check and convert the
/// records of a NODES response as `new_contact_records` does.
fn discv5_message_handling(message: &V5Message) {
    let mut buf = Vec::new();
    message.encode(&mut buf);
    match message {
        V5Message::Nodes(nodes) => {
            for record in &nodes.nodes {
                if record.verify_signature() {
                    let _ = Node::from_enr(record);
                }
            }
        }
        V5Message::Ping(_)
        | V5Message::Pong(_)
        | V5Message::FindNode(_)
        | V5Message::TalkReq(_)
        | V5Message::TalkRes(_)
        | V5Message::Ticket(_) => {}
    }
    let _ = discv5_message_variant(message);
}

/// What the `enr` target did with an input, for the coverage test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EnrOutcome {
    /// The record decoded but its signature did not verify.
    Unverified,
    /// The record decoded and verified.
    Verified,
    /// The text parsed as an `enode://` or `enr:` URL.
    Url,
    /// The record decoded, but its keys are not sorted and unique. The node's decoder
    /// still accepts such records, and the signature covers their sorted re-encoding, so
    /// the encoding checks below would fail on them; they are a known issue, fixed
    /// separately, and the target skips those checks for them.
    UnsortedKeys,
}

/// Whether the keys of the record encoded in `bytes` are strictly increasing, as EIP-778
/// requires. `true` when `bytes` does not split into a record, so the node's own decoder
/// decides.
fn keys_sorted_and_unique(bytes: &[u8]) -> bool {
    raw_record(bytes).is_none_or(|(_, _, pairs)| pairs.windows(2).all(|w| w[0].0 < w[1].0))
}

/// `record` with its signature replaced by `signer`'s signature over its content, computed
/// with the node's own `sign_record`. A record that names `signer`'s key then verifies, so
/// the fuzzer reaches the checks behind the signature.
pub fn resign(record: &[u8], signer: &SecretKey) -> Option<Vec<u8>> {
    let decoded = NodeRecord::decode(record).ok()?;
    let signature = decoded.sign_record(signer).ok()?;
    // The signature is the record's first item, a 64-byte string: `0xb8 0x40 || bytes`.
    let (_, payload, _) = decode_rlp_item(record).ok()?;
    let (first, _) = get_item_with_prefix(payload).ok()?;
    let start = payload.as_ptr() as usize - record.as_ptr() as usize + 2;
    if first.len() != 66 || first[..2] != [0xb8, 0x40] {
        return None;
    }
    let mut out = record.to_vec();
    out.get_mut(start..start + 64)?
        .copy_from_slice(signature.as_bytes());
    Some(out)
}

/// The `enr` target: `mode || bytes`, by `mode % 3`:
/// - 0: `bytes` is an RLP node record, as a peer sends it in an `ENRResponse`, a discv5
///   NODES response or a handshake;
/// - 1: the same, re-signed with [`enr_signer`] (see [`resign`]);
/// - 2: `bytes` is text parsed as a node URL (`enode://...` or `enr:...`), as the CLI's
///   bootnodes and the `admin_addPeer` RPC method take it.
///
/// A record is decoded, its signature verified, converted to a node, its fork id judged by
/// the node's peer filter, and turned into an `enr:` URL. Checks:
/// - decoding the node's own encoding of a record yields the same record;
/// - a record whose signature verifies is the canonical encoding of its content. The
///   signature covers the content, re-encoded: a decoder that accepts another encoding
///   accepts bytes nobody signed.
pub fn enr(filter: &EthForkIdFilter, data: &[u8]) -> Option<EnrOutcome> {
    let (mode, rest) = data.split_first()?;
    let bytes = match mode % 3 {
        0 => rest.to_vec(),
        1 => resign(rest, &enr_signer())?,
        _ => {
            let text = std::str::from_utf8(rest).ok()?;
            let node = Node::from_str(text).ok()?;
            let _ = node.enode_url();
            let _ = node.node_id();
            return Some(EnrOutcome::Url);
        }
    };
    let record = NodeRecord::decode(&bytes).ok()?;
    if !keys_sorted_and_unique(&bytes) {
        let _ = record.verify_signature();
        let _ = Node::from_enr(&record);
        let _ = filter.accepts(&record);
        return Some(EnrOutcome::UnsortedKeys);
    }
    let encoded = record.encode_to_vec();
    let again = NodeRecord::decode(&encoded)
        .unwrap_or_else(|err| panic!("a record's own encoding does not decode: {err}"));
    assert_eq!(
        again, record,
        "ENR encoding check failed: a record changed across encode and decode"
    );

    let verified = record.verify_signature();
    if verified && encoded != bytes && !only_eth_entry_differs(&bytes, &encoded) {
        panic!(
            "ENR encoding check failed: accepted a validly signed record in a non-canonical \
             encoding: {record:?}"
        );
    }
    if let Ok(node) = Node::from_enr(&record) {
        let _ = node.node_id();
        let _ = node.udp_addr();
        if verified {
            let _ = is_signed_record_of(&record, node_id(&node.public_key));
        }
    }
    let _ = record.get_fork_id();
    let _ = filter.accepts(&record);
    if let Ok(url) = record.enr_url() {
        let _ = Node::from_str(&url);
    }
    Some(if verified {
        EnrOutcome::Verified
    } else {
        EnrOutcome::Unverified
    })
}
