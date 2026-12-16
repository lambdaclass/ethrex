use bytes::{BufMut, Bytes};
use ethrex_common::types::ForkId;
use ethrex_common::{H256, H264, H512};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::{
    decode::{RLPDecode, decode_rlp_item},
    encode::RLPEncode,
    error::RLPDecodeError,
    structs::{self, Decoder, Encoder},
};
use secp256k1::{PublicKey, SecretKey, ecdsa::Signature};
use serde::{Deserialize, Serialize, ser::Serializer};
use std::net::Ipv6Addr;
use std::{
    fmt::Display,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    str::FromStr,
    sync::{Arc, OnceLock, RwLock},
};
use thiserror::Error;

use crate::utils::node_id;

/// Holds the live, mutable copy of the local node identity.
///
/// Updated in-place whenever the IP predictor learns the public external IP
/// (via discv4/discv5 PONG voting). All reads must clone the needed values
/// out and drop the guard before any `.await`.
#[derive(Debug, Clone)]
pub struct LocalNode {
    pub node: Node,
    pub record: NodeRecord,
}

/// Shared, live local-node identity. Guards are `!Send`, so callers must
/// clone out values and drop the guard before crossing any `.await` point.
pub type SharedLocalNode = Arc<RwLock<LocalNode>>;

/// Holds the local node's network addressing configuration, separating the
/// socket bind address from the externally-announced address.
///
/// This is relevant for nodes running behind NAT: they bind to a private
/// address (e.g. `0.0.0.0`) but must announce their public IP to peers.
#[derive(Debug, Clone)]
pub struct NetworkConfig {
    /// Address to bind UDP/TCP sockets to (e.g. `0.0.0.0` or `::`)
    pub bind_addr: IpAddr,
    pub tcp_port: u16,
    pub udp_port: u16,
}

impl NetworkConfig {
    /// Returns the socket address to bind the TCP listener to.
    pub fn bind_tcp_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind_addr, self.tcp_port)
    }

    /// Returns the socket address to bind the UDP socket to.
    pub fn bind_udp_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind_addr, self.udp_port)
    }

    /// Builds a `NetworkConfig` where bind and external addresses are both
    /// taken from `node`. Useful when no NAT mapping is needed.
    pub fn from_node(node: &Node) -> Self {
        Self {
            bind_addr: node.ip,
            tcp_port: node.tcp_port,
            udp_port: node.udp_port,
        }
    }
}

#[derive(Debug, Error)]
pub enum NodeError {
    #[error("Invalid format: {0}")]
    InvalidFormat(String),
    #[error("Parse error: {0}")]
    ParseError(String),
    #[error("RLP decode error: {0}")]
    RLPDecodeError(#[from] RLPDecodeError),
    #[error("Missing field: {0}")]
    MissingField(String),
    /// The record names no address, or no port to reach it at: it describes the node
    /// without saying where it is.
    #[error("Record advertises no endpoint: {0}")]
    MissingEndpoint(String),
    /// The record names an endpoint that does not decode, which is not the same as
    /// naming none.
    #[error("Record advertises an invalid endpoint: {0}")]
    InvalidEndpoint(String),
    #[error("Signature error: {0}")]
    SignatureError(String),
}

/// Largest complete RLP encoding of a node record (EIP-778), for received and local
/// records alike.
const MAX_NODE_RECORD_ENCODED_SIZE: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    pub ip: IpAddr,
    pub udp_port: u16,
    pub tcp_port: u16,
}

impl RLPEncode for Endpoint {
    fn encode(&self, buf: &mut dyn BufMut) {
        Encoder::new(buf)
            .encode_field(&self.ip)
            .encode_field(&self.udp_port)
            .encode_field(&self.tcp_port)
            .finish();
    }
}

impl RLPDecode for Endpoint {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (ip, decoder) = decoder.decode_field("ip")?;
        let (udp_port, decoder) = decoder.decode_field("udp_port")?;
        let (tcp_port, decoder) = decoder.decode_field("tcp_port")?;
        let remaining = decoder.finish()?;
        let endpoint = Endpoint {
            ip,
            udp_port,
            tcp_port,
        };
        Ok((endpoint, remaining))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub ip: IpAddr,
    pub udp_port: u16,
    pub tcp_port: u16,
    pub public_key: H512,
    pub version: Option<String>,
    node_id: OnceLock<H256>,
}

impl RLPDecode for Node {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (ip, decoder) = decoder.decode_field("ip")?;
        let (udp_port, decoder) = decoder.decode_field("upd_port")?;
        let (tcp_port, decoder) = decoder.decode_field("tcp_port")?;
        let (public_key, decoder) = decoder.decode_field("public_key")?;
        let remaining = decoder.finish_unchecked();

        let node = Node::new(ip, udp_port, tcp_port, public_key);
        Ok((node, remaining))
    }
}

impl<'de> serde::de::Deserialize<'de> for Node {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Node::from_str(&<String>::deserialize(deserializer)?)
            .map_err(|e| serde::de::Error::custom(format!("{}", e)))
    }
}

impl serde::Serialize for Node {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.enode_url())
    }
}

impl FromStr for Node {
    type Err = NodeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            s if s.starts_with("enode://") => Self::from_enode_url(s),
            s if s.starts_with("enr:") => Self::from_enr_url(s),
            _ => Err(NodeError::InvalidFormat(
                "Invalid network address format".into(),
            )),
        }
    }
}

impl Node {
    pub fn new(ip: IpAddr, udp_port: u16, tcp_port: u16, public_key: H512) -> Self {
        Self {
            ip,
            udp_port,
            tcp_port,
            public_key,
            version: None,
            node_id: OnceLock::new(),
        }
    }

    pub fn client_name(&self) -> &str {
        self.version
            .as_deref()
            .and_then(|version| {
                let base = version
                    .split_once('/')
                    .map(|(name, _)| name.trim())
                    .unwrap_or_else(|| version.trim());
                if base.is_empty() { None } else { Some(base) }
            })
            .unwrap_or("unknown")
    }

    #[allow(clippy::arithmetic_side_effects)]
    pub fn from_enode_url(enode: &str) -> Result<Self, NodeError> {
        // Split on the separators instead of slicing at fixed offsets: the input comes from
        // the CLI and from `admin_addPeer`, and short or non-ASCII strings must be rejected
        // rather than panic on an out-of-range or mid-character index.
        let (public_key, address_part) = enode
            .strip_prefix("enode://")
            .and_then(|rest| rest.split_once('@'))
            .ok_or_else(|| {
                NodeError::ParseError("Expected enode://<public_key>@<ip>:<port>".into())
            })?;
        // `H512::from_str` also accepts a `0x` prefix; an enode carries exactly the 128 hex
        // digits of the public key.
        if public_key.len() != 128 {
            return Err(NodeError::ParseError("Could not parse public_key".into()));
        }
        let public_key = H512::from_str(public_key)
            .map_err(|_| NodeError::ParseError("Could not parse public_key".into()))?;

        // Remove `?discport=` if present
        let address_part = match address_part.find('?') {
            Some(pos) => &address_part[..pos],
            None => address_part,
        };

        let socket_address: SocketAddr = address_part
            .parse()
            .map_err(|_| NodeError::ParseError("Could not parse socket address".into()))?;
        let ip = socket_address.ip();
        let port = socket_address.port();

        let udp_port = match enode.find("?discport=") {
            Some(pos) => enode[pos + 10..]
                .parse()
                .map_err(|_| NodeError::ParseError("Could not parse discport".into()))?,
            None => port,
        };

        Ok(Self::new(ip, udp_port, port, public_key))
    }

    #[allow(clippy::indexing_slicing)]
    pub fn from_enr_url(enr: &str) -> Result<Self, NodeError> {
        let base64_decoded = ethrex_common::base64::decode(&enr.as_bytes()[4..]);
        let record = NodeRecord::decode(&base64_decoded).map_err(NodeError::from)?;
        Node::from_enr(&record)
    }

    /// The node a record describes. A transport the record does not advertise gets port
    /// 0, so a UDP-only record is never dialed over TCP and a TCP-only one never
    /// receives discovery packets.
    pub fn from_enr(record: &NodeRecord) -> Result<Self, NodeError> {
        let public_key = record.pairs().secp256k1.ok_or(NodeError::MissingField(
            "public key not found in record".into(),
        ))?;
        let verifying_key = PublicKey::from_slice(public_key.as_bytes()).map_err(|_| {
            NodeError::ParseError("public key could not be built from msg pub key bytes".into())
        })?;
        let encoded = verifying_key.serialize_uncompressed();
        let public_key = H512::from_slice(&encoded[1..]);
        let Endpoint {
            ip,
            udp_port,
            tcp_port,
        } = record.endpoint()?;

        Ok(Self::new(ip, udp_port, tcp_port, public_key))
    }

    pub fn enode_url(&self) -> String {
        let public_key = hex::encode(self.public_key);
        let node_ip = self.ip;
        let discovery_port = self.udp_port;
        let listener_port = self.tcp_port;
        if discovery_port != listener_port {
            format!("enode://{public_key}@{node_ip}:{listener_port}?discport={discovery_port}")
        } else {
            format!("enode://{public_key}@{node_ip}:{listener_port}")
        }
    }

    pub fn udp_addr(&self) -> SocketAddr {
        // Nodes that use ipv6 currently are only ipv4 masked addresses, so we can convert it to an ipv4 address.
        // If in the future we have real ipv6 nodes, we will need to handle them differently.
        SocketAddr::new(self.ip.to_canonical(), self.udp_port)
    }

    pub fn tcp_addr(&self) -> SocketAddr {
        SocketAddr::new(self.ip, self.tcp_port)
    }

    pub fn node_id(&self) -> H256 {
        *self.node_id.get_or_init(|| node_id(&self.public_key))
    }
}

impl Display for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&format!(
            "{0} #{1}({2}:{3})",
            self.client_name(),
            self.node_id(),
            self.ip,
            self.tcp_port
        ))
    }
}

/// Reference: [ENR records](https://github.com/ethereum/devp2p/blob/master/enr.md)
#[derive(Debug, Default, PartialEq, Eq, Clone, Serialize, Deserialize)]
pub struct NodeRecordPairs {
    /// The ID of the identity scheme: https://github.com/ethereum/devp2p/blob/master/enr.md#v4-identity-scheme
    /// This is always "v4".
    pub id: Option<String>,
    pub ip: Option<Ipv4Addr>,
    pub ip6: Option<Ipv6Addr>,
    // the record structure reference says that tcp_port and udp_ports are big-endian integers
    // but they are actually encoded as 2 bytes, see geth for example: https://github.com/ethereum/go-ethereum/blob/f544fc3b4659aeca24a6de83f820dd61ea9b39db/p2p/enr/entries.go#L60-L78
    // I think the confusion comes from the fact that geth decodes the bytes and then builds an IPV4/6 big-integer structure.
    pub tcp_port: Option<u16>,
    pub udp_port: Option<u16>,
    pub secp256k1: Option<H264>,
    // https://github.com/ethereum/devp2p/blob/master/enr-entries/eth.md
    pub eth: Option<ForkId>,
    // Served snap versions; an empty list means snap/1 only (ethereum/devp2p#286).
    pub snap: Option<Vec<u32>>,
    /// Entries outside the predefined dictionary, kept verbatim.
    ///
    /// Values are **already RLP-encoded**, and deliberately so. A record's
    /// signature covers its encoded bytes, so an entry only survives a
    /// decode/re-encode cycle if it comes back out exactly as it went in.
    /// Holding decoded payloads instead would mean committing to a shape: a
    /// value that is an RLP list rather than a byte string, which the dictionary
    /// has no room for and peers do emit, could not be represented at all, and a
    /// value that merely encodes unusually would be re-emitted canonically. In
    /// both cases the bytes we re-emit stop matching the bytes we verified.
    ///
    /// Keys here must be outside the dictionary. A dictionary key would be
    /// emitted twice by [`Self::encode_pairs`], once from its typed field and
    /// once from here, and EIP-778 requires keys to be unique. Such a record
    /// verifies locally, because both digests come from the same encoding, and
    /// is rejected by every remote. [`Self::set_extra`] and its siblings refuse
    /// those keys, and `encode_pairs` skips any that were written here directly,
    /// so no record ethrex signs can carry a duplicate.
    ///
    /// Prefer the setters over pushing tuples: hand-rolling the value encoding
    /// is easy to get wrong (see [`Self::set_extra`]). Pushing directly is for
    /// the values they cannot express, such as the RLP list EIP-7636 `client`
    /// carries, and then keeping the key unique is the caller's job.
    pub extra_fields: Vec<(Bytes, Bytes)>,
}

impl NodeRecordPairs {
    pub fn try_from_raw_pairs(
        pairs: Vec<(Bytes, Bytes)>,
    ) -> Result<NodeRecordPairs, RLPDecodeError> {
        let mut decoded_pairs = NodeRecordPairs::default();
        for (key, value) in pairs {
            match key.as_ref() {
                b"id" => decoded_pairs.id = Some(String::decode(&value)?),
                b"ip" => decoded_pairs.ip = Some(Ipv4Addr::decode(&value)?),
                b"ip6" => decoded_pairs.ip6 = Some(Ipv6Addr::decode(&value)?),
                b"tcp" => decoded_pairs.tcp_port = Some(u16::decode(&value)?),
                b"udp" => decoded_pairs.udp_port = Some(u16::decode(&value)?),
                b"secp256k1" => decoded_pairs.secp256k1 = Some(H264(<[u8; 33]>::decode(&value)?)),
                b"snap" => decoded_pairs.snap = Some(Vec::<u32>::decode(&value)?),
                b"eth" => {
                    // https://github.com/ethereum/devp2p/blob/master/enr-entries/eth.md
                    // entry-value = [[ forkHash, forkNext ], ...]
                    let decoder = Decoder::new(&value)?;
                    // Here we decode fork-id = [ forkHash, forkNext ]
                    let (fork_id, decoder) = decoder.decode_field("forkId")?;

                    // As per the spec, we should ignore any additional list elements in entry-value
                    decoder.finish_unchecked();
                    decoded_pairs.eth = Some(fork_id);
                }
                // Any other key. Kept verbatim so an entry in a shape we did
                // not expect cannot fail the decode of the whole record.
                _ => {
                    decoded_pairs.extra_fields.push((key, value));
                }
            }
        }

        Ok(decoded_pairs)
    }

    /// Encodes to a list of (key, value) where keys are ascii bytes and values are rlp encoded bytes.
    pub fn encode_pairs(&self) -> Vec<(Bytes, Bytes)> {
        // The key/value pairs must be sorted by key and must be unique
        let mut pairs = vec![];
        if let Some(eth) = &self.eth {
            // Without the Vec wrapper, RLP encoding fork_id directly would produce:
            // [forkHash, forkNext]
            // But the spec requires nested lists:
            // [[forkHash, forkNext]]
            let eth = vec![eth.clone()];
            pairs.push(("eth".into(), eth.encode_to_vec().into()));
        }
        if let Some(id) = self.id.as_ref() {
            pairs.push(("id".into(), id.encode_to_vec().into()));
        }
        if let Some(ip) = self.ip {
            pairs.push(("ip".into(), ip.encode_to_vec().into()));
        }
        if let Some(ip6) = self.ip6 {
            pairs.push(("ip6".into(), ip6.encode_to_vec().into()));
        }
        if let Some(secp256k1) = self.secp256k1 {
            pairs.push(("secp256k1".into(), secp256k1.encode_to_vec().into()));
        }
        if let Some(snap) = self.snap.as_ref() {
            pairs.push(("snap".into(), snap.encode_to_vec().into()));
        }
        if let Some(tcp) = self.tcp_port {
            pairs.push(("tcp".into(), tcp.encode_to_vec().into()));
        }
        if let Some(udp) = self.udp_port {
            pairs.push(("udp".into(), udp.encode_to_vec().into()));
        }
        // Filter out any duplicate fields, keeping the first occurrence.
        let extra_fields = self
            .extra_fields
            .iter()
            .filter(|(key, _)| !Self::is_dictionary_key(key))
            .cloned();
        pairs.extend(extra_fields);
        // Sort pairs by key to ensure they are in the correct order for RLP encoding.
        pairs.sort_by(|(left_key, _), (right_key, _)| left_key.cmp(right_key));
        pairs
    }

    /// [`Self::encode_pairs`] back to back, the form a record's signature covers.
    fn encode_to_bytes(&self) -> Bytes {
        let mut encoded = Vec::new();
        for (key, value) in self.encode_pairs() {
            key.encode(&mut encoded);
            encoded.extend_from_slice(&value);
        }
        encoded.into()
    }

    /// Whether `key` belongs to a typed field, and so may not be used for an
    /// extra entry.
    ///
    /// Exactly the keys [`Self::try_from_raw_pairs`] decodes into typed fields
    /// and [`Self::encode_pairs`] emits from them.
    pub fn is_dictionary_key(key: &[u8]) -> bool {
        matches!(
            key,
            b"id" | b"ip" | b"ip6" | b"tcp" | b"udp" | b"secp256k1" | b"snap" | b"eth"
        )
    }

    /// The RLP-decoded payload of an entry outside the predefined dictionary.
    ///
    /// Returns `None` when the key is absent *or* when its value is not an RLP
    /// byte string, so an entry whose shape we did not expect reads as missing
    /// rather than poisoning the record.
    pub fn extra(&self, key: &[u8]) -> Option<Bytes> {
        let (_, value) = self.extra_fields.iter().find(|(k, _)| k.as_ref() == key)?;
        Bytes::decode(value.as_ref()).ok()
    }

    /// An extra entry decoded as an integer, e.g. `quic`.
    ///
    /// `None` on an absent key or a value that is not a valid RLP integer,
    /// which includes the non-minimal encodings some clients emit.
    pub fn extra_int<T: RLPDecode>(&self, key: &[u8]) -> Option<T> {
        let (_, value) = self.extra_fields.iter().find(|(k, _)| k.as_ref() == key)?;
        T::decode(value.as_ref()).ok()
    }

    /// Advertise `payload` under `key`, replacing any existing entry. Returns
    /// whether it was stored, i.e. whether `key` is outside the dictionary.
    ///
    /// Encodes through [`Bytes`], whose `RLPEncode` delegates to `[u8]` and so
    /// emits a byte string. This is the step worth not hand-rolling: passing a
    /// bare `Vec<u8>` hits the blanket `Vec<T>` impl and emits a *list* of
    /// per-byte scalars, which is a well-formed ENR entry that no other client
    /// can read, and nothing local ever complains.
    pub fn set_extra(&mut self, key: &[u8], payload: impl Into<Bytes>) -> bool {
        let encoded = Bytes::from(payload.into().encode_to_vec());
        self.set_extra_encoded(key, encoded)
    }

    /// Advertise an integer under `key`, replacing any existing entry. Returns
    /// whether it was stored, i.e. whether `key` is outside the dictionary.
    ///
    /// Takes a `u64` rather than any [`RLPEncode`] so this cannot become the
    /// footgun [`Self::set_extra`] exists to close: a `Vec<u8>` passed to a
    /// generic bound would encode as an RLP list, under a method named for
    /// integers. Every ENR integer entry fits, being at most a uint64.
    pub fn set_extra_int(&mut self, key: &[u8], value: u64) -> bool {
        let encoded = Bytes::from(value.encode_to_vec());
        self.set_extra_encoded(key, encoded)
    }

    /// The write both setters end in, once the value is encoded: the dictionary
    /// guard and the replace-rather-than-append rule live here so neither can
    /// be reached without them.
    ///
    /// Replacing matters because EIP-778 requires keys to be unique, and
    /// appending a second entry for the same key yields a record that verifies
    /// locally (both digests come from the same encoding) yet is rejected by
    /// every remote, with no local symptom.
    ///
    /// Private: an already-encoded value is exactly the footgun the setters
    /// above exist to close, so the escape hatch is not offered. A value the
    /// typed setters cannot express, such as the RLP list EIP-7636 `client`
    /// carries, has to go onto [`Self::extra_fields`] directly; `encode_pairs`
    /// still refuses to emit a dictionary key from there.
    fn set_extra_encoded(&mut self, key: &[u8], encoded: Bytes) -> bool {
        if Self::is_dictionary_key(key) {
            return false;
        }
        self.extra_fields.retain(|(k, _)| k.as_ref() != key);
        self.extra_fields
            .push((Bytes::copy_from_slice(key), encoded));
        true
    }
}

pub const INITIAL_ENR_SEQ: u64 = 1;

/// Reference: [ENR records](https://github.com/ethereum/devp2p/blob/master/enr.md#record-structure)
#[derive(Debug, PartialEq, Clone, Eq, Default, Serialize, Deserialize)]
#[serde(from = "NodeRecordFields")]
pub struct NodeRecord {
    pub signature: H512,
    pub seq: u64,
    /// The typed view of the key/value pairs. It may hold less than the record does: an
    /// `eth` entry, for one, may carry list elements past the fork id that are ignored.
    pairs: NodeRecordPairs,
    /// The key/value pairs exactly as signed, RLP-encoded back to back. Signature
    /// verification and re-encoding use these bytes and never the typed view, so a
    /// record is judged on, and relayed with, precisely what its owner signed.
    #[serde(skip_serializing)]
    encoded_pairs: Bytes,
}

/// The stored form of a [`NodeRecord`], whose encoded pairs are rebuilt from the typed
/// ones. Only records this node signed itself are stored, and those hold nothing the
/// typed view does not.
#[derive(Deserialize)]
struct NodeRecordFields {
    signature: H512,
    seq: u64,
    pairs: NodeRecordPairs,
}

impl From<NodeRecordFields> for NodeRecord {
    fn from(fields: NodeRecordFields) -> Self {
        Self::new(fields.signature, fields.seq, fields.pairs)
    }
}

impl NodeRecord {
    pub fn new(signature: H512, seq: u64, pairs: NodeRecordPairs) -> Self {
        let encoded_pairs = pairs.encode_to_bytes();
        Self {
            signature,
            seq,
            pairs,
            encoded_pairs,
        }
    }

    /// The `udp6` or `tcp6` entry, which the typed view does not decode. A present entry
    /// that is not a port makes the record's endpoint invalid rather than absent.
    fn ipv6_port(&self, key: &[u8]) -> Result<Option<u16>, NodeError> {
        let entry = self
            .pairs
            .extra_fields
            .iter()
            .find(|(k, _)| k.as_ref() == key);
        entry
            .map(|(_, value)| u16::decode(value))
            .transpose()
            .map_err(|_| NodeError::InvalidEndpoint("malformed IPv6 port entry".into()))
    }

    /// The endpoint the record advertises, with port 0 for a transport it does not.
    ///
    /// The IPv4 address is preferred, but an address counts only with a port to reach it
    /// at. An IPv6 endpoint uses `udp6`/`tcp6` when present, falling back to `udp`/`tcp`
    /// (EIP-778). Every endpoint entry is checked whichever address is used, so a
    /// malformed one makes the whole endpoint invalid rather than being treated as absent.
    pub fn endpoint(&self) -> Result<Endpoint, NodeError> {
        let pairs = &self.pairs;
        let (udp6, tcp6) = (self.ipv6_port(b"udp6")?, self.ipv6_port(b"tcp6")?);
        let ipv4 = pairs
            .ip
            .map(|ip| (IpAddr::from(ip), pairs.udp_port, pairs.tcp_port));
        let ipv6 = pairs.ip6.map(|ip| {
            let (udp, tcp) = (udp6.or(pairs.udp_port), tcp6.or(pairs.tcp_port));
            (IpAddr::from(ip), udp, tcp)
        });
        [ipv4, ipv6]
            .into_iter()
            .flatten()
            .map(|(ip, udp, tcp)| Endpoint {
                ip,
                udp_port: udp.unwrap_or(0),
                tcp_port: tcp.unwrap_or(0),
            })
            .find(|endpoint| endpoint.udp_port != 0 || endpoint.tcp_port != 0)
            .ok_or_else(|| {
                NodeError::MissingEndpoint("no IP address with a UDP or TCP port".into())
            })
    }

    /// Every UDP endpoint a recipient of the record could pick: one per address family
    /// with an address and a nonzero port. A dual-stack record has two.
    pub fn udp_endpoints(&self) -> Result<Vec<SocketAddr>, NodeError> {
        let pairs = &self.pairs;
        let udp6 = self.ipv6_port(b"udp6")?;
        self.ipv6_port(b"tcp6")?;
        let ipv4 = pairs
            .ip
            .zip(pairs.udp_port)
            .map(|(ip, port)| (IpAddr::from(ip), port));
        let ipv6 = pairs
            .ip6
            .zip(udp6.or(pairs.udp_port))
            .map(|(ip, port)| (IpAddr::from(ip), port));
        Ok([ipv4, ipv6]
            .into_iter()
            .flatten()
            .filter(|(_, port)| *port != 0)
            .map(|(ip, port)| SocketAddr::new(ip, port))
            .collect())
    }

    pub fn enr_url(&self) -> Result<String, NodeError> {
        let rlp_encoded = self.encode_to_vec();
        let base64_encoded = ethrex_common::base64::encode(&rlp_encoded);
        let mut result: String = "enr:".into();
        let base64_encoded = String::from_utf8(base64_encoded)
            .map_err(|_| NodeError::ParseError("Could not base 64 encode enr record".into()))?;
        // ENR text uses unpadded URL-safe base64 (EIP-778).
        result.push_str(base64_encoded.trim_end_matches('='));
        Ok(result)
    }

    pub fn from_node(node: &Node, seq: u64, signer: &SecretKey) -> Result<Self, NodeError> {
        let mut pairs = NodeRecordPairs {
            tcp_port: Some(node.tcp_port),
            udp_port: Some(node.udp_port),
            ..Default::default()
        };
        // Per EIP-778: a record without endpoint information is still valid.
        // When the IP is unspecified (not yet known), omit the ip/ip6 key entirely
        // rather than advertising 0.0.0.0, which peers would cache as unreachable.
        if !node.ip.is_unspecified() {
            match node.ip.to_canonical() {
                IpAddr::V4(ip) => pairs.ip = Some(ip),
                IpAddr::V6(ip) => pairs.ip6 = Some(ip),
            }
        }

        Self::from_pairs(seq, signer, pairs)
    }

    /// Builds a signed record from a fully specified entry set.
    ///
    /// `id` and `secp256k1` are always overwritten: both are fixed by the v4
    /// identity scheme and the signer, not chosen by the caller. Every other
    /// entry is taken verbatim, so a node with no TCP listener simply leaves
    /// `tcp_port` unset rather than encoding that intent as a port of 0.
    ///
    /// Fails if the complete encoding would exceed the 300 bytes every peer enforces.
    pub fn from_pairs(
        seq: u64,
        signer: &SecretKey,
        mut pairs: NodeRecordPairs,
    ) -> Result<Self, NodeError> {
        pairs.id = Some("v4".to_string());
        pairs.secp256k1 = Some(H264::from_slice(
            &PublicKey::from_secret_key(secp256k1::SECP256K1, signer).serialize(),
        ));

        let mut record = NodeRecord::new(H512::zero(), seq, pairs);
        record.ensure_encoded_size()?;
        record.signature = record.sign_record(signer)?;

        Ok(record)
    }

    /// Refuses a record no peer would decode. The signature has a fixed length, so this
    /// may run before signing.
    fn ensure_encoded_size(&self) -> Result<(), NodeError> {
        let size = self.encode_to_vec().len();
        if size > MAX_NODE_RECORD_ENCODED_SIZE {
            return Err(NodeError::InvalidFormat(format!(
                "node record of {size} bytes exceeds the {MAX_NODE_RECORD_ENCODED_SIZE}-byte limit"
            )));
        }
        Ok(())
    }

    pub fn set_fork_id(&mut self, fork_id: ForkId, signer: &SecretKey) -> Result<(), NodeError> {
        self.edit(signer, |pairs| pairs.eth = Some(fork_id))
    }

    pub fn get_fork_id(&self) -> Option<&ForkId> {
        self.pairs.eth.as_ref()
    }

    /// The single path for changing a local record: apply `apply_edit` to the
    /// entry set, bump `seq` once, and re-sign.
    ///
    /// All or nothing. The edit lands on a copy that is committed only once it fits
    /// the size limit and the new signature is in hand, so a failure leaves the record
    /// exactly as it was instead of at a bumped `seq` its signature no longer covers. A
    /// half-updated record is worse than an unchanged one: it verifies nowhere,
    /// and the next edit bumps past the `seq` peers have already seen.
    ///
    /// Prefer this over rebuilding a record from a [`Node`]. A rebuild only
    /// carries the entries [`Self::from_node`] knows how to derive, so anything
    /// the caller added separately is silently lost, and stitching the lost
    /// entries back on afterwards bumps `seq` a second time.
    pub fn edit<F>(&mut self, signer: &SecretKey, apply_edit: F) -> Result<(), NodeError>
    where
        F: FnOnce(&mut NodeRecordPairs),
    {
        let mut pairs = self.pairs.clone();
        apply_edit(&mut pairs);
        let seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| NodeError::InvalidFormat("ENR sequence number exhausted".into()))?;
        let mut edited = NodeRecord::new(self.signature, seq, pairs);
        edited.ensure_encoded_size()?;
        edited.signature = edited.sign_record(signer)?;

        *self = edited;
        Ok(())
    }

    pub fn sign_record(&self, signer: &SecretKey) -> Result<H512, NodeError> {
        let digest = &self.get_signature_digest();
        let msg = secp256k1::Message::from_digest_slice(digest)
            .map_err(|_| NodeError::SignatureError("Invalid message digest".into()))?;
        let (_recovery_id, signature_bytes) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, signer)
            .serialize_compact();

        Ok(H512::from_slice(&signature_bytes))
    }

    pub fn get_signature_digest(&self) -> [u8; 32] {
        let mut rlp = vec![];
        structs::Encoder::new(&mut rlp)
            .encode_field(&self.seq)
            .encode_raw(&self.encoded_pairs)
            .finish();
        keccak_hash(&rlp)
    }

    /// Verifies the ENR signature using the embedded public key.
    /// Returns true if the signature is valid, false otherwise.
    pub fn verify_signature(&self) -> bool {
        let pairs = self.pairs();
        let Some(pubkey_bytes) = pairs.secp256k1 else {
            return false;
        };

        let Ok(pubkey) = PublicKey::from_slice(pubkey_bytes.as_bytes()) else {
            return false;
        };

        let digest = self.get_signature_digest();
        let Ok(message) = secp256k1::Message::from_digest_slice(&digest) else {
            return false;
        };

        let Ok(signature) = Signature::from_compact(self.signature.as_bytes()) else {
            return false;
        };

        secp256k1::SECP256K1
            .verify_ecdsa(&message, &signature, &pubkey)
            .is_ok()
    }

    /// The node id the record's `secp256k1` key derives, if it carries a valid key.
    pub fn node_id(&self) -> Option<H256> {
        let key = PublicKey::from_slice(self.pairs.secp256k1?.as_bytes()).ok()?;
        let uncompressed = key.serialize_uncompressed();
        let public_key = H512::from_slice(uncompressed.get(1..)?);
        Some(node_id(&public_key))
    }

    /// Whether the record uses the `v4` identity scheme, the only one this client
    /// supports, and carries a valid signature under it.
    pub fn verify_v4_identity(&self) -> bool {
        self.pairs.id.as_deref() == Some("v4") && self.verify_signature()
    }

    pub fn pairs(&self) -> &NodeRecordPairs {
        &self.pairs
    }
}

impl RLPDecode for NodeRecord {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        // EIP-778 bounds the complete encoded record, its RLP list header included.
        let (encoded_record, _) = ethrex_rlp::decode::get_item_with_prefix(rlp)?;
        if encoded_record.len() > MAX_NODE_RECORD_ENCODED_SIZE {
            return Err(RLPDecodeError::InvalidLength);
        }
        let decoder = Decoder::new(rlp)?;
        let (signature, decoder) = decoder.decode_field("signature")?;
        let (seq, decoder) = decoder.decode_field("seq")?;
        // Everything after `seq` is the signed key/value list, kept as received.
        let (_, payload, _) = decode_rlp_item(rlp)?;
        let encoded_pairs = payload
            .len()
            .checked_sub(decoder.get_payload_len())
            .and_then(|start| payload.get(start..))
            .map(Bytes::copy_from_slice)
            .ok_or(RLPDecodeError::InvalidLength)?;
        let (pairs, decoder) = decode_node_record_optional_fields(vec![], decoder)?;

        // all fields in pairs are optional except for id
        let id_pair = pairs.iter().find(|(k, _v)| k.eq("id".as_bytes()));
        if id_pair.is_some() {
            let pairs = NodeRecordPairs::try_from_raw_pairs(pairs)?;
            let node_record = NodeRecord {
                signature,
                seq,
                pairs,
                encoded_pairs,
            };
            let remaining = decoder.finish()?;
            Ok((node_record, remaining))
        } else {
            Err(RLPDecodeError::Custom(
                "Invalid node record, 'id' field missing".into(),
            ))
        }
    }
}

/// The NodeRecord optional fields are encoded as key/value pairs, according to the documentation
/// <https://github.com/ethereum/devp2p/blob/master/enr.md#record-structure>
/// This function returns a vector with (key, value) tuples. Both keys and values are stored as Bytes.
/// Each value is the actual RLP encoding of the field including its prefix so it can be decoded as T::decode(value)
///
/// The spec requires the keys to be sorted and unique, and a record in any other order is
/// rejected, even when its signature covers it as it stands.
fn decode_node_record_optional_fields(
    mut pairs: Vec<(Bytes, Bytes)>,
    decoder: Decoder,
) -> Result<(Vec<(Bytes, Bytes)>, Decoder), RLPDecodeError> {
    let (key, decoder): (Option<Bytes>, Decoder) = decoder.decode_optional_field();
    if let Some(k) = key {
        if pairs.last().is_some_and(|(previous, _)| *previous >= k) {
            return Err(RLPDecodeError::Custom(
                "Invalid node record, keys not sorted or repeated".into(),
            ));
        }
        let (value, decoder): (Vec<u8>, Decoder) = decoder.get_encoded_item()?;
        pairs.push((k, Bytes::from(value)));
        decode_node_record_optional_fields(pairs, decoder)
    } else {
        Ok((pairs, decoder))
    }
}

impl RLPEncode for NodeRecord {
    fn encode(&self, buf: &mut dyn BufMut) {
        structs::Encoder::new(buf)
            .encode_field(&self.signature)
            .encode_field(&self.seq)
            .encode_raw(&self.encoded_pairs)
            .finish();
    }
}

impl RLPEncode for Node {
    fn encode(&self, buf: &mut dyn BufMut) {
        structs::Encoder::new(buf)
            .encode_field(&self.ip)
            .encode_field(&self.udp_port)
            .encode_field(&self.tcp_port)
            .encode_field(&self.public_key)
            .finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use secp256k1::SecretKey;

    fn test_signer() -> SecretKey {
        SecretKey::new(&mut rand::rngs::OsRng)
    }

    fn test_pubkey() -> H512 {
        let signer = test_signer();
        let pubkey = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &signer);
        let encoded = pubkey.serialize_uncompressed();
        H512::from_slice(&encoded[1..])
    }

    /// A signed record re-encoded with its pairs out of order, or with a key repeated,
    /// must not decode. The signature covers the sorted, unique encoding, so a decoder
    /// that accepts either takes, as validly signed, bytes the signer never produced.
    /// Found by the `enr` fuzz target.
    #[test]
    fn node_record_with_unsorted_or_repeated_keys_does_not_decode() {
        let node = Node::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            30303,
            30303,
            test_pubkey(),
        );
        let record = NodeRecord::from_node(&node, 1, &test_signer()).unwrap();
        let encode = |pairs: &Vec<(Bytes, Bytes)>| {
            let mut buf = Vec::new();
            ethrex_rlp::structs::Encoder::new(&mut buf)
                .encode_field(&record.signature)
                .encode_field(&record.seq)
                .encode_key_value_list::<Bytes>(pairs)
                .finish();
            buf
        };
        let sorted = record.pairs().encode_pairs();
        assert_eq!(NodeRecord::decode(&encode(&sorted)).unwrap(), record);

        let mut reversed = sorted.clone();
        reversed.reverse();
        assert!(NodeRecord::decode(&encode(&reversed)).is_err());

        let mut repeated = sorted;
        let udp = repeated
            .iter()
            .position(|(k, _)| k.as_ref() == b"udp")
            .unwrap();
        repeated.insert(
            udp,
            (Bytes::from_static(b"udp"), 1u16.encode_to_vec().into()),
        );
        assert!(NodeRecord::decode(&encode(&repeated)).is_err());
    }

    /// A record whose `eth` entry carries list elements past the fork id, as the entry's
    /// specification allows, signed over exactly those bytes by `signer`.
    fn record_with_extended_eth(signer: &SecretKey) -> (NodeRecord, Vec<u8>) {
        let fork_id = ForkId {
            fork_hash: ethrex_common::H32::from_low_u64_be(0xdead_beef),
            fork_next: 42,
        };
        let mut pairs = NodeRecordPairs {
            ip: Some(Ipv4Addr::new(1, 2, 3, 4)),
            udp_port: Some(30303),
            tcp_port: Some(30303),
            eth: Some(fork_id.clone()),
            ..Default::default()
        };
        assert!(pairs.set_extra(b"unknown", Bytes::from_static(b"entry")));
        let plain = NodeRecord::from_pairs(3, signer, pairs).unwrap();
        let mut entries = plain.pairs().encode_pairs();
        let mut extended = Vec::new();
        structs::Encoder::new(&mut extended)
            .encode_field(&fork_id)
            .encode_field(&7u64)
            .encode_field(&Bytes::from_static(b"later"))
            .finish();
        entries.iter_mut().find(|(k, _)| k == "eth").unwrap().1 = extended.into();

        // Signed and encoded by hand, as another client would.
        let mut content = Vec::new();
        structs::Encoder::new(&mut content)
            .encode_field(&3u64)
            .encode_key_value_list::<Bytes>(&entries)
            .finish();
        let digest = secp256k1::Message::from_digest_slice(&keccak_hash(&content)).unwrap();
        let signature = secp256k1::SECP256K1.sign_ecdsa(&digest, signer);
        let mut wire = Vec::new();
        structs::Encoder::new(&mut wire)
            .encode_field(&H512::from_slice(&signature.serialize_compact()))
            .encode_field(&3u64)
            .encode_key_value_list::<Bytes>(&entries)
            .finish();
        (NodeRecord::decode(&wire).unwrap(), wire)
    }

    #[test]
    fn a_record_is_verified_and_relayed_as_its_owner_signed_it() {
        let signer = test_signer();
        let (record, wire) = record_with_extended_eth(&signer);
        assert_eq!(record.get_fork_id().unwrap().fork_next, 42);
        assert!(
            record.verify_v4_identity(),
            "the signature covers the entry as received"
        );
        assert_eq!(record.encode_to_vec(), wire, "and so does what we relay");
        assert!(NodeRecord::decode(&wire).unwrap().verify_v4_identity());

        // The typed view alone is not what was signed.
        let rebuilt = NodeRecord::new(record.signature, record.seq, record.pairs().clone());
        assert!(!rebuilt.verify_signature());
        assert_ne!(rebuilt, record);
    }

    fn record_of(pairs: NodeRecordPairs) -> NodeRecord {
        NodeRecord::from_pairs(1, &test_signer(), pairs).unwrap()
    }

    #[test]
    fn each_port_stands_for_its_own_transport() {
        let pairs = |udp_port, tcp_port| NodeRecordPairs {
            ip: Some(Ipv4Addr::new(1, 2, 3, 4)),
            udp_port,
            tcp_port,
            ..Default::default()
        };
        let ports = |udp, tcp| {
            let node = Node::from_enr(&record_of(pairs(udp, tcp))).unwrap();
            (node.udp_port, node.tcp_port)
        };
        assert_eq!(ports(Some(1), Some(2)), (1, 2));
        assert_eq!(ports(Some(1), None), (1, 0), "no TCP listener to dial");
        assert_eq!(ports(None, Some(2)), (0, 2), "no discovery endpoint");
        for (udp, tcp) in [(None, None), (Some(0), None), (Some(0), Some(0))] {
            assert!(matches!(
                Node::from_enr(&record_of(pairs(udp, tcp))),
                Err(NodeError::MissingEndpoint(_))
            ));
        }
    }

    #[test]
    fn a_malformed_port_is_not_a_missing_one() {
        let ipv6 = || NodeRecordPairs {
            ip6: Some("2a01:4f8::1".parse().unwrap()),
            udp_port: Some(1),
            tcp_port: Some(2),
            ..Default::default()
        };
        let ports = |pairs| Node::from_enr(&record_of(pairs)).map(|n| (n.udp_port, n.tcp_port));
        assert_eq!(ports(ipv6()).unwrap(), (1, 2));
        let mut own_ports = ipv6();
        own_ports.set_extra_int(b"udp6", 3);
        own_ports.set_extra_int(b"tcp6", 4);
        assert_eq!(ports(own_ports).unwrap(), (3, 4));

        for key in [b"udp6", b"tcp6"] {
            let mut malformed = ipv6();
            malformed.set_extra(key, Bytes::from_static(&[1, 2, 3]));
            assert!(matches!(
                ports(malformed),
                Err(NodeError::InvalidEndpoint(_))
            ));
        }
        assert!(matches!(
            ports(NodeRecordPairs::default()),
            Err(NodeError::MissingEndpoint(_))
        ));
    }

    #[test]
    fn every_endpoint_entry_of_a_dual_stack_record_is_checked() {
        let dual_stack = || NodeRecordPairs {
            ip: Some(Ipv4Addr::new(1, 2, 3, 4)),
            ip6: Some("2a01:4f8::1".parse().unwrap()),
            udp_port: Some(30303),
            tcp_port: Some(30303),
            ..Default::default()
        };
        let record = record_of(dual_stack());
        let node = Node::from_enr(&record).unwrap();
        assert_eq!(node.ip, IpAddr::from(Ipv4Addr::new(1, 2, 3, 4)));
        let mut sockets = record.udp_endpoints().unwrap();
        sockets.sort();
        assert_eq!(
            sockets,
            ["1.2.3.4:30303", "[2a01:4f8::1]:30303"].map(|s| s.parse::<SocketAddr>().unwrap())
        );

        // The IPv4 endpoint is the one used, yet a malformed IPv6 port spoils the record.
        for key in [b"udp6", b"tcp6"] {
            let mut pairs = dual_stack();
            pairs.set_extra(key, Bytes::from_static(&[1, 2, 3]));
            let record = record_of(pairs);
            assert!(matches!(
                Node::from_enr(&record),
                Err(NodeError::InvalidEndpoint(_))
            ));
            assert!(matches!(
                record.udp_endpoints(),
                Err(NodeError::InvalidEndpoint(_))
            ));
        }
        let mut own_port = dual_stack();
        own_port.set_extra_int(b"udp6", 9000);
        assert!(
            record_of(own_port)
                .udp_endpoints()
                .unwrap()
                .contains(&"[2a01:4f8::1]:9000".parse().unwrap())
        );
    }

    #[test]
    fn an_address_without_a_port_leaves_the_endpoint_to_the_other_family() {
        let ipv6: Ipv6Addr = "2a01:4f8::1".parse().unwrap();
        let endpoint = |udp_port, tcp_port, udp6: Option<u64>, tcp6: Option<u64>| {
            let mut pairs = NodeRecordPairs {
                ip: Some(Ipv4Addr::new(1, 2, 3, 4)),
                ip6: Some(ipv6),
                udp_port,
                tcp_port,
                ..Default::default()
            };
            for (key, port) in [(b"udp6", udp6), (b"tcp6", tcp6)] {
                if let Some(port) = port {
                    pairs.set_extra_int(key, port);
                }
            }
            let record = record_of(pairs);
            let sockets = record.udp_endpoints().unwrap();
            Node::from_enr(&record).map(|node| {
                let udp = node.udp_addr();
                assert!(udp.port() == 0 || sockets.contains(&udp));
                (node.ip.is_ipv6(), node.udp_port, node.tcp_port)
            })
        };
        assert_eq!(endpoint(None, None, Some(9), None).unwrap(), (true, 9, 0));
        assert_eq!(endpoint(None, None, None, Some(8)).unwrap(), (true, 0, 8));
        assert_eq!(
            endpoint(Some(0), Some(0), Some(9), Some(8)).unwrap(),
            (true, 9, 8)
        );
        // One usable IPv4 transport is enough to prefer IPv4.
        assert_eq!(
            endpoint(Some(1), None, Some(9), Some(8)).unwrap(),
            (false, 1, 0)
        );
        assert_eq!(
            endpoint(None, Some(2), Some(9), Some(8)).unwrap(),
            (false, 0, 2)
        );
        for (udp6, tcp6) in [(None, None), (Some(0), None), (Some(0), Some(0))] {
            assert!(matches!(
                endpoint(None, None, udp6, tcp6),
                Err(NodeError::MissingEndpoint(_))
            ));
        }
    }

    #[test]
    fn a_local_record_never_exceeds_the_size_peers_accept() {
        let signer = test_signer();
        let with_payload = |len: usize| {
            let mut pairs = NodeRecordPairs::default();
            pairs.set_extra(b"x", vec![7u8; len]);
            NodeRecord::from_pairs(127, &signer, pairs)
        };
        let largest = (0..300)
            .rev()
            .find(|len| with_payload(*len).is_ok())
            .unwrap();
        let mut record = with_payload(largest).unwrap();
        let encoded = record.encode_to_vec();
        assert_eq!(encoded.len(), MAX_NODE_RECORD_ENCODED_SIZE);
        assert!(NodeRecord::decode(&encoded).is_ok());
        assert!(matches!(
            with_payload(largest + 1),
            Err(NodeError::InvalidFormat(_))
        ));

        // Bumping the sequence number to 128 takes one more byte, which no longer fits.
        let before = record.clone();
        assert!(record.edit(&signer, |_| {}).is_err());
        assert_eq!(record, before, "a refused edit changes nothing");
        record
            .edit(&signer, |pairs| {
                pairs.set_extra(b"x", vec![7u8; largest - 1]);
            })
            .unwrap();
        assert_eq!(record.seq, 128);
        assert!(record.verify_signature());
    }

    /// A NodeRecord built from a Node with an unspecified IP must omit the `ip` key entirely.
    /// Per EIP-778, this produces a valid endpoint-less ENR rather than advertising 0.0.0.0.
    #[test]
    fn node_record_from_unspecified_node_omits_ip_key() {
        let pubkey = test_pubkey();
        let node = Node::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 30303, 30303, pubkey);
        let signer = test_signer();
        let record = NodeRecord::from_node(&node, 1, &signer).unwrap();
        assert!(
            record.pairs().ip.is_none(),
            "ip key must be absent for unspecified address"
        );
        assert!(
            record.pairs().ip6.is_none(),
            "ip6 key must also be absent for unspecified address"
        );
        // The record must still have a valid signature (endpoint-less ENR is valid per EIP-778).
        assert!(
            record.verify_signature(),
            "endpoint-less ENR must have valid signature"
        );
    }

    /// A NodeRecord built from a Node with a public IP must include the `ip` key.
    #[test]
    fn node_record_from_public_node_includes_ip_key() {
        let pubkey = test_pubkey();
        let node = Node::new("1.2.3.4".parse().unwrap(), 30303, 30303, pubkey);
        let signer = test_signer();
        let record = NodeRecord::from_node(&node, 1, &signer).unwrap();
        assert!(
            record.pairs().ip.is_some(),
            "ip key must be present for a public address"
        );
        assert!(
            record.verify_signature(),
            "ENR with public IP must have valid signature"
        );
    }

    const ENODE_PUBLIC_KEY: &str = "4aeb4ab6c14b23e2c4cfdce879c04b0748a20d8e9b59e25ded2a08143e265c6c25936e74cbc8e641e3312ca288673d91f2f93f8e277de3cfa444ecdaaf982052";

    #[test]
    fn from_enode_url_parses_valid_urls() {
        let node = Node::from_enode_url(&format!("enode://{ENODE_PUBLIC_KEY}@157.90.35.166:30303"))
            .expect("valid enode");
        assert_eq!(hex::encode(node.public_key), ENODE_PUBLIC_KEY);
        assert_eq!(node.ip, "157.90.35.166".parse::<IpAddr>().unwrap());
        assert_eq!((node.tcp_port, node.udp_port), (30303, 30303));

        let node = Node::from_enode_url(&format!(
            "enode://{ENODE_PUBLIC_KEY}@157.90.35.166:30303?discport=30301"
        ))
        .expect("valid enode with discport");
        assert_eq!((node.tcp_port, node.udp_port), (30303, 30301));
    }

    /// Malformed input must come back as `ParseError`, never as a panic from slicing the
    /// string at fixed offsets.
    #[test]
    fn from_enode_url_rejects_malformed_urls() {
        let short_key = &ENODE_PUBLIC_KEY[..127];
        // A two-byte character straddling the old fixed slice boundary at byte 136.
        let non_ascii_key = format!("{short_key}é");
        let cases = [
            String::new(),
            "enode://".to_string(),
            "enode://abc".to_string(),
            format!("enode://{ENODE_PUBLIC_KEY}"),
            format!("enode://{ENODE_PUBLIC_KEY}@"),
            format!("enr://{ENODE_PUBLIC_KEY}@157.90.35.166:30303"),
            format!("enode://{short_key}@157.90.35.166:30303"),
            format!("enode://{non_ascii_key}@157.90.35.166:30303"),
            format!("enode://0x{ENODE_PUBLIC_KEY}@157.90.35.166:30303"),
            format!("enode://{}@157.90.35.166:30303", "z".repeat(128)),
            format!("enode://{ENODE_PUBLIC_KEY}@157.90.35.166"),
            format!("enode://{ENODE_PUBLIC_KEY}@not-an-ip:30303"),
            format!("enode://{ENODE_PUBLIC_KEY}@157.90.35.166:30303?discport="),
            format!("enode://{ENODE_PUBLIC_KEY}@157.90.35.166:30303?discport=99999"),
        ];
        for enode in cases {
            let result = Node::from_enode_url(&enode);
            assert!(
                matches!(result, Err(NodeError::ParseError(_))),
                "expected ParseError for {enode:?}, got {result:?}"
            );
        }
    }
}
