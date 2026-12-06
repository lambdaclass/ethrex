//! Deterministic discovery (discv4, discv5, ENR) entry points for the cargo-fuzz targets in
//! `fuzz/`.
//!
//! A discv4 packet carries a keccak hash and a signature, a discv5 packet is AES-masked and
//! its message AES-GCM sealed under session keys, and a handshake carries an id-signature
//! over the node's challenge. Random bytes pass none of these, so a fuzzer that only feeds
//! datagrams stops at the first check. These helpers seal fuzzer-chosen plaintext with the
//! node's own encoders under fixed keys, the way a peer would, so every decoder behind the
//! checks sees attacker-controlled input. The decoding itself is always the node's.
//!
//! Only compiled with the `fuzzing` feature. The keys are hard-coded: never enable it in a
//! node build.

// Test support, compiled only with the `fuzzing` feature: like test code, it may panic on
// states its own fixed inputs rule out.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use bytes::BufMut;
use ethrex_common::{H256, H512};
use secp256k1::{PublicKey, SecretKey};

use crate::{
    discv4::messages::{self as v4, seal_packet},
    discv5::{
        messages::{
            self as v5, HandshakeAuthdata, Ordinary, Packet, PacketCodecError, PacketHeader,
            PacketTrait, WhoAreYou, decrypt_message,
        },
        session::{
            Session, accept_handshake, build_challenge_data, create_id_signature,
            derive_session_keys, handshake_record_pubkey,
        },
    },
    types::{Endpoint, Node, NodeRecord, NodeRecordPairs},
    utils::{node_id, public_key_from_signing_key},
};

fn key(byte: u8) -> SecretKey {
    SecretKey::from_byte_array(&[byte; 32]).expect("valid secret key")
}

/// Whether `record` is validly signed and its `secp256k1` key belongs to `node_id`: the
/// check the peer table runs on the record of a discv4 `ENRResponse` before keeping it.
pub fn is_signed_record_of(record: &NodeRecord, node_id: H256) -> bool {
    crate::peer_table::is_signed_record_of(record, node_id)
}

/// A discv4 peer with a fixed key.
pub struct Discv4Harness {
    peer_key: SecretKey,
}

impl Default for Discv4Harness {
    fn default() -> Self {
        Self::new()
    }
}

impl Discv4Harness {
    pub fn new() -> Self {
        Self { peer_key: key(31) }
    }

    /// The packet a peer sends for `body` (`packet-type || packet-data`): hashed and signed
    /// by the node's own encoder, so `Packet::decode` gets past both checks to the message.
    pub fn seal(&self, body: &[u8]) -> Vec<u8> {
        let mut data = vec![0; 65];
        data.extend_from_slice(body);
        let mut wire = Vec::new();
        seal_packet(&mut data, &self.peer_key, &mut wire);
        wire
    }

    /// The peer's public key, which the node recovers from a sealed packet.
    pub fn peer_public_key(&self) -> H512 {
        public_key_from_signing_key(&self.peer_key)
    }
}

macro_rules! discv4_variants {
    ($($variant:ident),+ $(,)?) => {
        /// The name of a discv4 `message`'s variant. The `match` has no wildcard arm: a new
        /// message type does not compile until it is listed here, and then fails the fuzz
        /// crate's coverage test until it has a sample and a seed.
        pub fn discv4_message_variant(message: &v4::Message) -> &'static str {
            match message {
                $(v4::Message::$variant(_) => stringify!($variant),)+
            }
        }

        /// Every discv4 message variant the fuzz targets must reach.
        pub const DISCV4_MESSAGE_VARIANTS: &[&str] = &[$(stringify!($variant)),+];
    };
}

discv4_variants!(Ping, Pong, FindNode, Neighbors, ENRRequest, ENRResponse);

macro_rules! discv5_variants {
    ($($variant:ident),+ $(,)?) => {
        /// The name of a discv5 `message`'s variant, exhaustive like
        /// [`discv4_message_variant`].
        pub fn discv5_message_variant(message: &v5::Message) -> &'static str {
            match message {
                $(v5::Message::$variant(_) => stringify!($variant),)+
            }
        }

        /// Every discv5 message variant the fuzz targets must reach.
        pub const DISCV5_MESSAGE_VARIANTS: &[&str] = &[$(stringify!($variant)),+];
    };
}

discv5_variants!(Ping, Pong, FindNode, Nodes, TalkReq, TalkRes, Ticket);

fn endpoint(port: u16) -> Endpoint {
    Endpoint {
        ip: [10, 0, 0, 1].into(),
        udp_port: port,
        tcp_port: port + 1,
    }
}

/// A validly signed record with every entry the node decodes into a typed field.
pub fn sample_record(signer: &SecretKey) -> NodeRecord {
    let pairs = NodeRecordPairs {
        ip: Some([10, 0, 0, 1].into()),
        ip6: Some("2001:db8::1".parse().expect("valid ipv6")),
        tcp_port: Some(30303),
        udp_port: Some(30303),
        eth: Some(ethrex_common::types::ForkId {
            fork_hash: [1, 2, 3, 4].into(),
            fork_next: 5,
        }),
        snap: Some(vec![]),
        ..Default::default()
    };
    NodeRecord::from_pairs(7, signer, pairs).expect("sample record signs")
}

/// One well-formed message of every discv4 variant, built with the node's own types.
pub fn discv4_sample_messages() -> Vec<v4::Message> {
    let expiration = u64::from(u32::MAX);
    let node = Node::new([10, 0, 0, 2].into(), 30303, 30303, H512::repeat_byte(9));
    vec![
        v4::Message::Ping(
            v4::PingMessage::new(endpoint(30303), endpoint(30305), expiration).with_enr_seq(3),
        ),
        v4::Message::Pong(
            v4::PongMessage::new(endpoint(30303), H256::repeat_byte(1), expiration).with_enr_seq(3),
        ),
        v4::Message::FindNode(v4::FindNodeMessage::new(H512::repeat_byte(2), expiration)),
        v4::Message::Neighbors(v4::NeighborsMessage::new(vec![node], expiration)),
        v4::Message::ENRRequest(v4::ENRRequestMessage::new(expiration)),
        v4::Message::ENRResponse(v4::ENRResponseMessage::new(
            H256::repeat_byte(3),
            sample_record(&key(31)),
        )),
    ]
}

/// `packet-type || packet-data` of `message`, as the node's encoder writes it.
pub fn discv4_body(message: &v4::Message) -> Vec<u8> {
    // The packet is `hash (32) || signature (65) || body`.
    let mut wire = Vec::new();
    message.encode_with_header(&mut wire, &key(31));
    wire.split_off(97)
}

/// One well-formed message of every discv5 variant, built with the node's own types.
pub fn discv5_sample_messages() -> Vec<v5::Message> {
    let req_id = bytes::Bytes::from_static(&[1, 2, 3, 4]);
    vec![
        v5::Message::Ping(v5::PingMessage::new(req_id.clone(), 3)),
        v5::Message::Pong(v5::PongMessage {
            req_id: req_id.clone(),
            enr_seq: 3,
            recipient_addr: "10.0.0.1:30303".parse().expect("valid address"),
        }),
        v5::Message::FindNode(v5::FindNodeMessage {
            req_id: req_id.clone(),
            distances: vec![0, 255, 256],
        }),
        v5::Message::Nodes(v5::NodesMessage {
            req_id: req_id.clone(),
            total: 1,
            nodes: vec![sample_record(&key(32))],
        }),
        v5::Message::TalkReq(v5::TalkReqMessage {
            req_id: req_id.clone(),
            protocol: bytes::Bytes::from_static(b"portal"),
            request: bytes::Bytes::from_static(&[5; 8]),
        }),
        v5::Message::TalkRes(v5::TalkResMessage {
            req_id: req_id.clone(),
            response: vec![6; 8],
        }),
        v5::Message::Ticket(v5::TicketMessage {
            req_id,
            ticket: bytes::Bytes::from_static(&[7; 8]),
            wait_time: 60,
        }),
    ]
}

/// `message-type || message-data` of `message`, the discv5 plaintext a packet encrypts.
pub fn discv5_plaintext(message: &v5::Message) -> Vec<u8> {
    let mut plaintext = Vec::new();
    message.encode(&mut plaintext);
    plaintext
}

/// A packet of type `FLAG` whose message is already-encoded plaintext and whose authdata is
/// given as is, so the node's [`PacketTrait::encode`] masks the header and seals the
/// message around fuzzer bytes.
struct RawPacket<const FLAG: u8> {
    authdata: Vec<u8>,
    plaintext: Vec<u8>,
}

impl<const FLAG: u8> PacketTrait for RawPacket<FLAG> {
    const TYPE_FLAG: u8 = FLAG;

    fn encode_authdata(&self, buf: &mut dyn BufMut) -> Result<(), PacketCodecError> {
        buf.put_slice(&self.authdata);
        Ok(())
    }

    fn get_encoded_message(&self) -> Vec<u8> {
        self.plaintext.clone()
    }
}

/// What the node made of one discv5 datagram.
#[derive(Debug)]
pub enum Discv5Received {
    /// An ordinary packet, decrypted with the established session.
    Ordinary(v5::Message),
    /// A WHOAREYOU challenge.
    WhoAreYou(WhoAreYou),
    /// A handshake whose id-signature verified, and the message it carried.
    Handshake(v5::Message),
    /// A handshake from a node the node sent no challenge to, or whose sender's key could
    /// not be established or whose signature did not verify: dropped, as the server does.
    Ignored,
}

/// The node's side of discv5 with a fixed key, an established session with one peer, and a
/// pending WHOAREYOU challenge to that peer.
pub struct Discv5Harness {
    local_key: SecretKey,
    peer_key: SecretKey,
    peer_ephemeral_key: SecretKey,
    challenge_data: Vec<u8>,
    /// The node's session with the peer, as `accept_handshake` derives it.
    session: Session,
}

impl Default for Discv5Harness {
    fn default() -> Self {
        Self::new()
    }
}

impl Discv5Harness {
    pub fn new() -> Self {
        let local_key = key(41);
        let peer_key = key(42);
        let peer_ephemeral_key = key(43);
        let local_id = node_id(&public_key_from_signing_key(&local_key));
        let peer_id = node_id(&public_key_from_signing_key(&peer_key));
        // The challenge the node sent the peer, built as `discv5_send_who_are_you` builds it.
        let who_are_you = WhoAreYou {
            id_nonce: 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10,
            enr_seq: 0,
        };
        let masking_iv = [0x11; 16];
        let challenge = who_are_you
            .encode(&[0x22; 12], masking_iv, &[0; 16])
            .expect("WHOAREYOU encodes");
        let challenge_data = build_challenge_data(
            &masking_iv,
            &challenge.header.static_header,
            &challenge.header.authdata,
        );
        let session = derive_session_keys(
            &local_key,
            &peer_ephemeral_key.public_key(secp256k1::SECP256K1),
            &peer_id,
            &local_id,
            &challenge_data,
            false,
        );
        Self {
            local_key,
            peer_key,
            peer_ephemeral_key,
            challenge_data,
            session,
        }
    }

    pub fn local_node_id(&self) -> H256 {
        node_id(&public_key_from_signing_key(&self.local_key))
    }

    pub fn peer_node_id(&self) -> H256 {
        node_id(&public_key_from_signing_key(&self.peer_key))
    }

    /// The peer's validly signed record, for handshakes from a node the node has no contact
    /// for.
    pub fn peer_record(&self) -> Vec<u8> {
        ethrex_rlp::encode::RLPEncode::encode_to_vec(&sample_record(&self.peer_key))
    }

    /// The peer's keys as the initiator of the handshake (its outbound key seals).
    fn peer_session(&self) -> Session {
        derive_session_keys(
            &self.peer_ephemeral_key,
            &self.local_key.public_key(secp256k1::SECP256K1),
            &self.peer_node_id(),
            &self.local_node_id(),
            &self.challenge_data,
            true,
        )
    }

    fn wire(&self, packet: &Packet) -> Vec<u8> {
        let mut wire = Vec::new();
        // The masking key is the destination's id: the node's.
        let _ = packet.encode(&mut wire, &self.local_node_id());
        wire
    }

    /// An ordinary packet from the peer carrying `plaintext` (`message-type ||
    /// message-data`), sealed under the established session.
    pub fn seal_ordinary(
        &self,
        nonce: [u8; 12],
        masking_iv: [u8; 16],
        plaintext: &[u8],
    ) -> Vec<u8> {
        let packet = RawPacket::<0x00> {
            authdata: self.peer_node_id().as_bytes().to_vec(),
            plaintext: plaintext.to_vec(),
        }
        .encode(&nonce, masking_iv, &self.peer_session().outbound_key);
        packet.map(|packet| self.wire(&packet)).unwrap_or_default()
    }

    /// The peer's handshake answering the node's challenge: a valid id-signature, the
    /// peer's ephemeral key, `record` as the authdata's record bytes (any bytes), and
    /// `plaintext` sealed under the keys the handshake establishes.
    pub fn seal_handshake(
        &self,
        nonce: [u8; 12],
        masking_iv: [u8; 16],
        record: &[u8],
        plaintext: &[u8],
    ) -> Vec<u8> {
        let ephemeral = self
            .peer_ephemeral_key
            .public_key(secp256k1::SECP256K1)
            .serialize();
        let signature = create_id_signature(
            &self.peer_key,
            &self.challenge_data,
            &ephemeral,
            &self.local_node_id(),
        )
        .serialize_compact();
        let mut authdata = self.peer_node_id().as_bytes().to_vec();
        authdata.push(signature.len() as u8);
        authdata.push(ephemeral.len() as u8);
        authdata.extend_from_slice(&signature);
        authdata.extend_from_slice(&ephemeral);
        authdata.extend_from_slice(record);
        let packet = RawPacket::<0x02> {
            authdata,
            plaintext: plaintext.to_vec(),
        }
        .encode(&nonce, masking_iv, &self.peer_session().outbound_key);
        packet.map(|packet| self.wire(&packet)).unwrap_or_default()
    }

    /// A packet with any flag and authdata, whose message bytes go out as they are (not
    /// encrypted): the header mask is the only layer applied.
    pub fn seal_header(
        &self,
        flag: u8,
        nonce: [u8; 12],
        masking_iv: [u8; 16],
        authdata: &[u8],
        message: &[u8],
    ) -> Vec<u8> {
        let Ok(authdata_size) = u16::try_from(authdata.len()) else {
            return Vec::new();
        };
        let mut static_header = [0; 23];
        static_header[8] = flag;
        static_header[9..21].copy_from_slice(&nonce);
        static_header[21..].copy_from_slice(&authdata_size.to_be_bytes());
        self.wire(&Packet {
            masking_iv,
            header: PacketHeader {
                static_header,
                flag,
                nonce,
                authdata: authdata.to_vec(),
                header_end_offset: 0,
            },
            encrypted_message: message.to_vec(),
        })
    }

    /// One datagram through the node's discv5 path, as `DiscoveryServer` runs it, stopping
    /// where the server would need its peer table: `Packet::decode` with the node's id,
    /// then by flag the ordinary decryption under the session, the WHOAREYOU authdata, or
    /// the handshake (authdata, ephemeral key, the sender's key from its record unless
    /// `known_contact`, the id-signature, key derivation, decryption and the message).
    pub fn receive(&self, wire: &[u8], known_contact: bool) -> Result<Discv5Received, String> {
        let packet = Packet::decode(&self.local_node_id(), wire).map_err(|e| e.to_string())?;
        match packet.header.flag {
            0x00 => {
                let src_id = Ordinary::src_id(&packet).map_err(|e| e.to_string())?;
                if src_id != self.peer_node_id() {
                    // No session: the server answers with WHOAREYOU.
                    return Ok(Discv5Received::Ignored);
                }
                let ordinary = Ordinary::decode(&packet, &self.session.inbound_key)
                    .map_err(|e| e.to_string())?;
                Ok(Discv5Received::Ordinary(ordinary.message))
            }
            0x01 => WhoAreYou::decode(&packet)
                .map(Discv5Received::WhoAreYou)
                .map_err(|e| e.to_string()),
            0x02 => {
                let authdata = HandshakeAuthdata::decode(&packet.header.authdata)
                    .map_err(|e| e.to_string())?;
                if authdata.src_id != self.peer_node_id() {
                    // No challenge pending for that node.
                    return Ok(Discv5Received::Ignored);
                }
                let eph_pubkey =
                    PublicKey::from_slice(&authdata.eph_pubkey).map_err(|e| e.to_string())?;
                let src_pubkey = if known_contact {
                    Some(self.peer_key.public_key(secp256k1::SECP256K1))
                } else {
                    authdata
                        .record
                        .as_ref()
                        .and_then(|record| handshake_record_pubkey(record, &authdata.src_id))
                };
                let Some(src_pubkey) = src_pubkey else {
                    return Ok(Discv5Received::Ignored);
                };
                let Some(session) = accept_handshake(
                    &authdata,
                    &eph_pubkey,
                    &src_pubkey,
                    &self.challenge_data,
                    &self.local_key,
                    &self.local_node_id(),
                )
                .map_err(|e| e.to_string())?
                else {
                    return Ok(Discv5Received::Ignored);
                };
                if let Some(record) = &authdata.record {
                    // What the peer table does with it (`new_contact_records`).
                    if record.verify_signature() {
                        let _ = Node::from_enr(record);
                    }
                }
                let mut message = packet.encrypted_message.clone();
                decrypt_message(&session.inbound_key, &packet, &mut message)
                    .map_err(|e| e.to_string())?;
                v5::Message::decode(&message)
                    .map(Discv5Received::Handshake)
                    .map_err(|e| e.to_string())
            }
            flag => Err(format!("unexpected flag {flag}")),
        }
    }
}

/// A fixed key that signs ENRs for the `enr` target.
pub fn enr_signer() -> SecretKey {
    key(51)
}
