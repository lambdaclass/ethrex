use super::{
    message::RLPxMessage,
    utils::{decompress_pubkey, snappy_compress},
};
use crate::rlpx::utils::{compress_pubkey, finish_exact, snappy_decompress};
use bytes::BufMut;
use ethrex_common::H512;
use ethrex_rlp::structs::{Decoder, Encoder};
use ethrex_rlp::{
    decode::{RLPDecode, decode_rlp_item},
    encode::RLPEncode,
    error::{RLPDecodeError, RLPEncodeError},
};
use secp256k1::PublicKey;
use serde::Serialize;

pub const SUPPORTED_ETH_CAPABILITIES: [Capability; 5] = [
    Capability::eth(68),
    Capability::eth(69),
    Capability::eth(70),
    Capability::eth(71),
    Capability::eth(72),
];
pub const SUPPORTED_SNAP_CAPABILITIES: [Capability; 2] = [Capability::snap(1), Capability::snap(2)];

/// Peers usable for `GetTrieNodes`-based healing. snap/2 (EIP-8189) removes
/// `GetTrieNodes` / `TrieNodes`, so trie-node healing must restrict peer
/// selection to snap/1 capability.
pub const SNAP1_ONLY_CAPABILITIES: [Capability; 1] = [Capability::snap(1)];

/// The snap versions to advertise on a new connection.
///
/// EIP-8189 ("Backwards Compatibility") tells a node that is synchronizing data to use a
/// single snap version for state sync, and to serve both only once synchronization is
/// complete. snap/2 removes `GetTrieNodes`, so negotiating it costs a node running a
/// snap/1 state sync the only trie reconciliation it has.
///
/// The gate is that dependency, not whether the chain is at the head: a node that is not
/// state-syncing never asks for trie nodes, and neither does one on the snap/2 path,
/// which reconciles by applying access lists instead. Gating on "caught up" would leave
/// a node that imported its chain by other means, which is how the hive devp2p suite
/// runs one, permanently unable to negotiate snap/2.
pub const fn advertised_snap_capabilities(needs_trie_nodes: bool) -> &'static [Capability] {
    if needs_trie_nodes {
        &SNAP1_ONLY_CAPABILITIES
    } else {
        &SUPPORTED_SNAP_CAPABILITIES
    }
}

/// Returns the snap capabilities to advertise in `Hello` given the active storage backend.
///
/// Format v2/v6 inline-Merkle (`EthrexDB`) nodes do not yet serve native v6 snap ranges/nodes;
/// they negotiate snap capabilities ONLY while actively state-syncing (`state_sync_active == true`,
/// offering `snap/1` pre-Amsterdam when `needs_trie_nodes == true` and `snap/1 + snap/2`
/// post-Amsterdam when `needs_trie_nodes == false`), and withhold snap capabilities once synced so
/// peers do not issue state-range or trie-node requests that the hybrid backend cannot fulfill.
pub const fn advertised_snap_capabilities_for_store(
    state_sync_active: bool,
    needs_trie_nodes: bool,
    is_inline_merkle_v2: bool,
) -> &'static [Capability] {
    if is_inline_merkle_v2 {
        if state_sync_active {
            advertised_snap_capabilities(needs_trie_nodes)
        } else {
            &[]
        }
    } else {
        advertised_snap_capabilities(needs_trie_nodes)
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn a_node_that_still_needs_trie_nodes_withholds_snap2() {
        let advertised = advertised_snap_capabilities(true);
        assert!(advertised.contains(&Capability::snap(1)));
        assert!(!advertised.contains(&Capability::snap(2)));
    }

    #[test]
    fn a_node_with_no_trie_node_dependency_offers_both_versions() {
        let advertised = advertised_snap_capabilities(false);
        assert!(advertised.contains(&Capability::snap(1)));
        assert!(advertised.contains(&Capability::snap(2)));
    }

    #[test]
    fn ethrexdb_hybrid_node_withholds_snap_when_synced_and_offers_snap_while_syncing() {
        // Synced EthrexDB withholds snap/* completely.
        assert!(advertised_snap_capabilities_for_store(false, false, true).is_empty());
        // Pre-Amsterdam active EthrexDB snap sync advertises snap/1 only.
        assert_eq!(
            advertised_snap_capabilities_for_store(true, true, true),
            &SNAP1_ONLY_CAPABILITIES
        );
        // Post-Amsterdam active EthrexDB snap sync advertises snap/1 + snap/2!
        assert_eq!(
            advertised_snap_capabilities_for_store(true, false, true),
            &SUPPORTED_SNAP_CAPABILITIES
        );
        // RocksDB behavior unchanged.
        assert_eq!(
            advertised_snap_capabilities_for_store(false, false, false),
            &SUPPORTED_SNAP_CAPABILITIES
        );
    }
}

/// The version of the base P2P protocol we support.
/// This is sent at the start of the Hello message instead of the capabilities list.
pub const SUPPORTED_P2P_CAPABILITY_VERSION: u8 = 5;

const CAPABILITY_NAME_MAX_LENGTH: usize = 8;

// Pads the input array to the right with zeros to ensure it is 8 bytes long.
// Panics if the input is longer than 8 bytes.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
const fn pad_right<const N: usize>(input: &[u8; N]) -> [u8; 8] {
    assert!(
        N <= CAPABILITY_NAME_MAX_LENGTH,
        "Input array must be 8 bytes or less"
    );

    let mut padded = [0_u8; CAPABILITY_NAME_MAX_LENGTH];
    let mut i = 0;
    while i < input.len() {
        padded[i] = input[i];
        i += 1;
    }
    padded
}

#[derive(Debug, Clone, PartialEq)]
/// A capability is identified by a short ASCII name (max eight characters) and version number
pub struct Capability {
    protocol: [u8; CAPABILITY_NAME_MAX_LENGTH],
    pub version: u8,
}

impl Capability {
    pub const fn eth(version: u8) -> Self {
        Capability {
            protocol: pad_right(b"eth"),
            version,
        }
    }

    pub const fn snap(version: u8) -> Self {
        Capability {
            protocol: pad_right(b"snap"),
            version,
        }
    }

    pub const fn based(version: u8) -> Self {
        Capability {
            protocol: pad_right(b"based"),
            version,
        }
    }

    #[allow(clippy::expect_used, clippy::indexing_slicing)]
    pub fn protocol(&self) -> &str {
        let len = self
            .protocol
            .iter()
            .position(|c| c == &b'\0')
            .unwrap_or(CAPABILITY_NAME_MAX_LENGTH);
        str::from_utf8(&self.protocol[..len]).expect("value parsed as utf8 in RLPDecode")
    }
}

impl RLPEncode for Capability {
    fn encode(&self, buf: &mut dyn BufMut) {
        Encoder::new(buf)
            .encode_field(&self.protocol())
            .encode_field(&self.version)
            .finish();
    }
}

impl RLPDecode for Capability {
    #[allow(clippy::indexing_slicing)]
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        // `[name, version]`. Decoded as a list, so the header's kind and length are checked
        // against the fields; this used to skip one byte, assuming a short list header.
        let decoder = Decoder::new(rlp)?;
        let (protocol_name, decoder): (String, _) = decoder.decode_field("name")?;
        if protocol_name.len() > CAPABILITY_NAME_MAX_LENGTH {
            return Err(RLPDecodeError::InvalidLength);
        }
        let (version, decoder): (u8, _) = decoder.decode_field("version")?;
        let rest = decoder.finish()?;
        let mut protocol = [0; CAPABILITY_NAME_MAX_LENGTH];
        protocol[..protocol_name.len()].copy_from_slice(protocol_name.as_bytes());
        Ok((Capability { protocol, version }, rest))
    }
}

impl Serialize for Capability {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&format!("{}/{}", self.protocol(), self.version))
    }
}

#[derive(Debug, Clone)]
pub struct HelloMessage {
    pub capabilities: Vec<Capability>,
    pub node_id: PublicKey,
    pub client_id: String,
}

impl HelloMessage {
    pub fn new(capabilities: Vec<Capability>, node_id: PublicKey, client_id: String) -> Self {
        Self {
            capabilities,
            node_id,
            client_id,
        }
    }
}

impl RLPxMessage for HelloMessage {
    const CODE: u8 = 0x00;
    fn encode(&self, mut buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        Encoder::new(&mut buf)
            .encode_field(&SUPPORTED_P2P_CAPABILITY_VERSION) // protocolVersion
            .encode_field(&self.client_id) // clientId
            .encode_field(&self.capabilities) // capabilities
            .encode_field(&0u8) // listenPort (ignored)
            .encode_field(&decompress_pubkey(&self.node_id)) // nodeKey
            .finish();
        Ok(())
    }

    #[allow(clippy::as_conversions)]
    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        // decode hello message: [protocolVersion: P, clientId: B, capabilities, listenPort: P, nodeId: B_64, ...]
        let decoder = Decoder::new(msg_data)?;
        let (protocol_version, decoder): (u64, _) = decoder.decode_field("protocolVersion")?;

        // Implementations must ignore any difference in protocol version, so a higher version
        // is accepted and the session runs at ours. A version below 5 runs without Snappy
        // compression (EIP-706), which this implementation does not support.
        if protocol_version < SUPPORTED_P2P_CAPABILITY_VERSION as u64 {
            return Err(RLPDecodeError::IncompatibleProtocol(format!(
                "Received p2p version {} is below the supported p2p version {}",
                protocol_version, SUPPORTED_P2P_CAPABILITY_VERSION
            )));
        }

        let (client_id, decoder): (String, _) = decoder.decode_field("clientId")?;

        // [[cap1, capVersion1], [cap2, capVersion2], ...]
        let (capabilities, decoder): (Vec<Capability>, _) = decoder.decode_field("capabilities")?;

        // This field should be ignored
        let (_listen_port, decoder): (u16, _) = decoder.decode_field("listenPort")?;

        let (node_id, decoder): (H512, _) = decoder.decode_field("nodeId")?;

        // Implementations must ignore any additional list elements
        let _padding = decoder.finish_unchecked();

        Ok(Self::new(
            capabilities,
            compress_pubkey(node_id).ok_or(RLPDecodeError::MalformedData)?,
            client_id,
        ))
    }
}

// Create disconnectreason enum
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DisconnectReason {
    DisconnectRequested = 0x00,
    NetworkError = 0x01,
    ProtocolError = 0x02,
    UselessPeer = 0x03,
    TooManyPeers = 0x04,
    AlreadyConnected = 0x05,
    IncompatibleVersion = 0x06,
    InvalidIdentity = 0x07,
    ClientQuitting = 0x08,
    UnexpectedIdentity = 0x09,
    SelfIdentity = 0x0a,
    PingTimeout = 0x0b,
    SubprotocolError = 0x10,
    InvalidReason = 0xff,
}

impl DisconnectReason {
    // Returns a vector of all DisconnectReason variants, we need to update this method when we add,
    // change or remove any DisconnectReason variants which are used in metrics.
    // A test ensures this method is up to date.
    pub fn all() -> Vec<DisconnectReason> {
        vec![
            DisconnectReason::DisconnectRequested,
            DisconnectReason::NetworkError,
            DisconnectReason::ProtocolError,
            DisconnectReason::UselessPeer,
            DisconnectReason::TooManyPeers,
            DisconnectReason::AlreadyConnected,
            DisconnectReason::IncompatibleVersion,
            DisconnectReason::InvalidIdentity,
            DisconnectReason::ClientQuitting,
            DisconnectReason::UnexpectedIdentity,
            DisconnectReason::SelfIdentity,
            DisconnectReason::PingTimeout,
            DisconnectReason::SubprotocolError,
            DisconnectReason::InvalidReason,
        ]
    }
}

// impl display for disconnectreason
impl std::fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DisconnectReason::DisconnectRequested => write!(f, "Disconnect Requested"),
            DisconnectReason::NetworkError => write!(f, "TCP Subsystem Error"),
            DisconnectReason::ProtocolError => write!(f, "Breach of Protocol"),
            DisconnectReason::UselessPeer => write!(f, "Useless Peer"),
            DisconnectReason::TooManyPeers => write!(f, "Too Many Peers"),
            DisconnectReason::AlreadyConnected => write!(f, "Already Connected"),
            DisconnectReason::IncompatibleVersion => {
                write!(f, "Incompatible P2P Protocol Version")
            }
            DisconnectReason::InvalidIdentity => write!(f, "Null Node Identity Received"),
            DisconnectReason::ClientQuitting => write!(f, "Client Quitting"),
            DisconnectReason::UnexpectedIdentity => {
                write!(f, "Unexpected Identity in Handshake")
            }
            DisconnectReason::SelfIdentity => {
                write!(f, "Identity is the Same as This Node")
            }
            DisconnectReason::PingTimeout => write!(f, "Ping Timeout"),
            DisconnectReason::SubprotocolError => {
                write!(f, "Some Other Reason Specific to a Subprotocol")
            }
            DisconnectReason::InvalidReason => write!(f, "Invalid Disconnect Reason"),
        }
    }
}

impl From<u8> for DisconnectReason {
    fn from(value: u8) -> Self {
        match value {
            0x00 => DisconnectReason::DisconnectRequested,
            0x01 => DisconnectReason::NetworkError,
            0x02 => DisconnectReason::ProtocolError,
            0x03 => DisconnectReason::UselessPeer,
            0x04 => DisconnectReason::TooManyPeers,
            0x05 => DisconnectReason::AlreadyConnected,
            0x06 => DisconnectReason::IncompatibleVersion,
            0x07 => DisconnectReason::InvalidIdentity,
            0x08 => DisconnectReason::ClientQuitting,
            0x09 => DisconnectReason::UnexpectedIdentity,
            0x0a => DisconnectReason::SelfIdentity,
            0x0b => DisconnectReason::PingTimeout,
            0x10 => DisconnectReason::SubprotocolError,
            _ => DisconnectReason::InvalidReason,
        }
    }
}

impl From<DisconnectReason> for u8 {
    #[allow(clippy::as_conversions)]
    fn from(val: DisconnectReason) -> Self {
        val as u8
    }
}
#[derive(Debug, Clone)]
pub struct DisconnectMessage {
    pub reason: Option<DisconnectReason>,
}

impl DisconnectMessage {
    pub fn new(reason: Option<DisconnectReason>) -> Self {
        Self { reason }
    }

    /// Returns the meaning of the disconnect reason's error code
    /// The meaning of each error code is defined by the spec: https://github.com/ethereum/devp2p/blob/master/rlpx.md#disconnect-0x01
    pub fn reason(&self) -> DisconnectReason {
        self.reason.unwrap_or(DisconnectReason::InvalidReason)
    }
}

impl RLPxMessage for DisconnectMessage {
    const CODE: u8 = 0x01;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        // Disconnect msg_data is reason or none
        match self.reason.map(Into::<u8>::into) {
            Some(value) => Encoder::new(&mut encoded_data)
                .encode_field(&value)
                .finish(),
            None => Vec::<u8>::new().encode(&mut encoded_data),
        }
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        // The body is `[reason]`, or the empty list for no reason. Older peers send a reason
        // as one bare byte, or as the bare RLP integer, where 0 is `0x80`. Either may be
        // snappy-compressed or not, and the bare reason 0x00 is also how snappy writes no
        // bytes at all, so it is read before decompressing.
        let msg_data = match msg_data {
            [0x00] => msg_data.to_vec(),
            _ => snappy_decompress(msg_data).unwrap_or_else(|_| msg_data.to_vec()),
        };
        let reason = match msg_data.as_slice() {
            [] => None,
            [0x80] => Some(0),
            // Any other byte below 0xc0 is not a list header.
            &[reason] if reason < 0xc0 => Some(reason),
            [0xc0] => None,
            // The reason is the only item of the list, and nothing follows the list.
            _ => {
                let (reason, decoder): (u8, _) = Decoder::new(&msg_data)?.decode_field("reason")?;
                finish_exact(decoder)?;
                Some(reason)
            }
        };

        Ok(Self::new(reason.map(|r| r.into())))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PingMessage {}

impl RLPxMessage for PingMessage {
    const CODE: u8 = 0x02;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        // Ping msg_data is only []
        Vec::<u8>::new().encode(&mut encoded_data);
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        // The body is the empty list `0xc0`, snappy-compressed. The empty string `0x80` is
        // accepted too: it carries nothing either, and go-ethereum discards a ping's body
        // unread, so rejecting it would only cost interop. Anything with content is rejected.
        let decompressed_data = snappy_decompress(msg_data)?;
        let (_, payload, remaining) = decode_rlp_item(&decompressed_data)?;

        // Peer-controlled: a non-empty ping is a protocol error, not a bug here.
        if !payload.is_empty() || !remaining.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok(Self {})
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PongMessage {}

impl RLPxMessage for PongMessage {
    const CODE: u8 = 0x03;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        // Pong msg_data is only []
        Vec::<u8>::new().encode(&mut encoded_data);
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        // decode pong message: data is empty list [] or string but it is snappy compressed
        let decompressed_data = snappy_decompress(msg_data)?;
        let (_, payload, remaining) = decode_rlp_item(&decompressed_data)?;

        // Peer-controlled: a non-empty pong is a protocol error, not a bug here.
        if !payload.is_empty() || !remaining.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok(Self {})
    }
}

#[cfg(test)]
mod decode_tests {
    use super::*;
    use crate::rlpx::utils::snappy_compress;

    /// The reason that a body decodes to, sent raw and sent compressed.
    fn decoded(body: &[u8]) -> [Option<DisconnectReason>; 2] {
        let compressed = snappy_compress(body.to_vec()).expect("compress");
        [body, &compressed].map(|data| DisconnectMessage::decode(data).expect("decode").reason)
    }

    #[test]
    fn disconnect_without_a_reason_round_trips() {
        let mut encoded = vec![];
        DisconnectMessage::new(None)
            .encode(&mut encoded)
            .expect("encode");
        let message = DisconnectMessage::decode(&encoded).expect("decode");
        assert_eq!(message.reason, None);
        // The empty list, raw or compressed.
        assert_eq!(decoded(&[0xc0]), [None, None]);
        // No body at all. Its compressed form is the bare reason 0x00.
        assert_eq!(
            DisconnectMessage::decode(&[]).map(|message| message.reason),
            Ok(None)
        );
    }

    #[test]
    fn disconnect_reasons_round_trip() {
        for reason in DisconnectReason::all() {
            let mut encoded = vec![];
            DisconnectMessage::new(Some(reason))
                .encode(&mut encoded)
                .expect("encode");
            let message = DisconnectMessage::decode(&encoded).expect("decode");
            assert_eq!(message.reason, Some(reason));
        }
    }

    /// Every form peers send: a list holding the reason, the bare reason byte, or the bare RLP
    /// integer, each raw or snappy-compressed. `0x80` is the RLP form of 0.
    #[test]
    fn disconnect_reasons_are_read_from_every_wire_form() {
        let defined = DisconnectReason::all()
            .into_iter()
            .filter(|reason| *reason != DisconnectReason::InvalidReason);
        for reason in defined {
            let code = u8::from(reason);
            assert_eq!(decoded(&[code]), [Some(reason); 2], "bare {code:#04x}");
            let item = if code == 0 { 0x80 } else { code };
            assert_eq!(decoded(&[item]), [Some(reason); 2], "bare {item:#04x}");
            assert_eq!(
                decoded(&[0xc1, item]),
                [Some(reason); 2],
                "list {item:#04x}"
            );
        }
        // Bytes that are no reason, and not a list either.
        for code in [0x0c, 0x0f, 0x11, 0x7f, 0x81, 0xbf] {
            assert_eq!(
                decoded(&[code]),
                [Some(DisconnectReason::InvalidReason); 2],
                "bare {code:#04x}"
            );
        }
    }

    /// A list that holds anything but one reason, or that something follows, is malformed. It is
    /// not a disconnect without a reason.
    #[test]
    fn malformed_disconnect_lists_are_rejected() {
        for body in [
            // A reason that is no canonical byte: 0x0100, 0 and 4 with a longer encoding, a
            // truncated one, a list.
            &[0xc3, 0x82, 0x01, 0x00][..],
            &[0xc1, 0x00],
            &[0xc2, 0x81, 0x04],
            &[0xc1, 0x81],
            &[0xc1, 0xc0],
            &[0xc2, 0xc1, 0x04],
            // An item after the reason.
            &[0xc2, 0x04, 0x04],
            &[0xc2, 0x80, 0xc0],
            // Bytes after the list.
            &[0xc0, 0x00],
            &[0xc0, 0xc0],
            &[0xc1, 0x04, 0x00],
            &[0xc1, 0x04, 0xc1, 0x04],
            // A list longer than the body.
            &[0xc2, 0x04],
            // A string that is not a bare byte.
            &[0x82, 0x04, 0x04],
        ] {
            let compressed = snappy_compress(body.to_vec()).expect("compress");
            for data in [body, &compressed] {
                let decoded = DisconnectMessage::decode(data);
                assert!(decoded.is_err(), "{body:02x?} as {data:02x?}: {decoded:?}");
            }
        }
    }

    /// Found by the `p2p_message` and `rlpx_frame` fuzz targets: a ping or pong whose body
    /// was not the empty list hit an `assert_eq!` and panicked the connection task. Any
    /// peer could send one, before or after Hello.
    #[test]
    fn ping_and_pong_with_a_body_are_rejected_not_panicked() {
        for body in [
            vec![0x01],
            vec![0xc1, 0x01],
            vec![0xc0, 0xc0],
            vec![0x81, 0xff],
        ] {
            let data = snappy_compress(body).expect("compress");
            assert!(PingMessage::decode(&data).is_err());
            assert!(PongMessage::decode(&data).is_err());
        }
        // The empty list, and the empty string, which carries nothing either (see decode).
        for body in [vec![0xc0], vec![0x80]] {
            let empty = snappy_compress(body).expect("compress");
            assert!(PingMessage::decode(&empty).is_ok());
            assert!(PongMessage::decode(&empty).is_ok());
        }
    }

    /// Capability used to skip its first byte as if it were a short list header, without
    /// checking it: a string, a long-list header or a list whose length disagrees with
    /// its fields was decoded anyway, as long as the bytes after it parsed.
    #[test]
    fn capability_checks_its_list_header() {
        let eth = Capability::eth(68);
        let encoded = eth.encode_to_vec();
        assert_eq!(Capability::decode(&encoded), Ok(eth));

        // `0x83 "eth" 0x44` behind a string header instead of a list header.
        let mut as_string = encoded.clone();
        as_string[0] = 0x80 + (as_string[0] - 0xc0);
        assert!(Capability::decode(&as_string).is_err());

        // A list header claiming one byte more than the input holds.
        let mut too_long = encoded.clone();
        too_long[0] += 1;
        assert!(Capability::decode(&too_long).is_err());

        // An extra field.
        let mut extra = encoded;
        extra[0] += 1;
        extra.push(0x01);
        assert!(Capability::decode(&extra).is_err());
    }
}

#[cfg(test)]
mod hello_tests {
    use super::*;
    use secp256k1::{SECP256K1, SecretKey};

    /// The Hello message data with the given `protocolVersion` and the fields of `hello`.
    fn encode_hello_with_version(hello: &HelloMessage, protocol_version: u64) -> Vec<u8> {
        let mut buf = vec![];
        Encoder::new(&mut buf)
            .encode_field(&protocol_version)
            .encode_field(&hello.client_id)
            .encode_field(&hello.capabilities)
            .encode_field(&0u8)
            .encode_field(&decompress_pubkey(&hello.node_id))
            .finish();
        buf
    }

    fn hello() -> HelloMessage {
        let key = SecretKey::from_slice(&[1; 32]).unwrap();
        HelloMessage::new(
            vec![Capability::eth(68)],
            PublicKey::from_secret_key(SECP256K1, &key),
            "test".to_string(),
        )
    }

    #[test]
    fn hello_with_a_higher_p2p_version_is_accepted() {
        let hello = hello();
        let decoded = HelloMessage::decode(&encode_hello_with_version(&hello, 6)).unwrap();
        assert_eq!(decoded.node_id, hello.node_id);
        assert_eq!(decoded.capabilities, hello.capabilities);
    }

    #[test]
    fn hello_with_a_p2p_version_below_5_is_rejected() {
        let hello = hello();
        assert!(HelloMessage::decode(&encode_hello_with_version(&hello, 4)).is_err());
    }
}
