use arc_swap::{ArcSwap, Guard};
use bytes::{BufMut, Bytes};
use ethrex_common::types::ForkId;
use ethrex_common::{H256, H264, H512};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::{
    decode::RLPDecode,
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
    sync::{Arc, OnceLock},
};
use thiserror::Error;

use crate::utils::node_id;

/// One version of the local node identity: the endpoint discovery believes it
/// is reachable at, and the ENR it serves.
#[derive(Debug, Clone)]
pub struct LocalNode {
    pub node: Node,
    pub record: NodeRecord,
}

/// The live local node identity, and the only copy of it.
///
/// Discovery serves the record from here on every PING, PONG, NODES, ENR
/// response and handshake, and its consumers (RPC, shutdown, a consensus
/// client that announces its own entries) read and edit the same slot. There
/// are no locks: [`Self::load`] takes a snapshot, and every write swaps a whole
/// new [`LocalNode`] in by compare-and-swap, retrying on top of whatever another
/// writer got in first. Two edits racing each other, such as a consumer's and
/// discovery's IP voting, therefore both land, instead of the later one
/// overwriting the earlier.
#[derive(Debug, Clone)]
pub struct SharedLocalNode(Arc<ArcSwap<LocalNode>>);

impl SharedLocalNode {
    pub fn new(local_node: LocalNode) -> Self {
        Self(Arc::new(ArcSwap::from_pointee(local_node)))
    }

    /// The current identity. A snapshot: later edits never show up in it.
    pub fn load(&self) -> Arc<LocalNode> {
        self.0.load_full()
    }

    /// Edit the served record's entries, the ones [`LocalRecordEdit`] reaches.
    ///
    /// Goes through [`NodeRecord::edit`], so the record is re-signed with
    /// `seq` bumped once, and discovery advertises the new `seq` on its next
    /// PING or PONG. `signer` must be the key the record is signed with;
    /// any other key is refused and the slot is left untouched. An edit that
    /// [`NodeRecord::edit`] refuses also leaves the slot untouched: one that
    /// takes the record over the EIP-778 size limit, or that would bump `seq`
    /// past `u64::MAX`.
    ///
    /// `edit` runs again on the newer record whenever another writer swaps
    /// one in first, so it must give the same result every time it runs, and
    /// it must be free of side effects: anything it does besides editing the
    /// entries happens once per run. It must never write to this slot, through
    /// this handle or a clone of it. Such a write lands between this call's
    /// read and its swap, so the swap fails, `edit` runs again and writes
    /// again, and the call never returns.
    ///
    /// Returns the identity the edit produced.
    pub fn edit_record<F>(
        &self,
        signer: &SecretKey,
        mut edit: F,
    ) -> Result<Arc<LocalNode>, NodeError>
    where
        F: FnMut(&mut LocalRecordEdit<'_>),
    {
        let signer_key =
            H264::from_slice(&PublicKey::from_secret_key(secp256k1::SECP256K1, signer).serialize());
        self.update(|current| {
            if current.record.pairs().secp256k1 != Some(signer_key) {
                return Err(NodeError::SignatureError(
                    "signer does not own the local record".into(),
                ));
            }
            let mut next = current.clone();
            next.record.edit(signer, |pairs| {
                edit(&mut LocalRecordEdit::new(pairs));
            })?;
            Ok(Some(next))
        })
    }

    /// Swap in what `update` makes of the current identity, retrying on top of
    /// a newer one when another writer swaps in between the read and the swap.
    /// `update` returns `None` to leave the identity as it is, without a swap.
    /// Returns the identity the slot holds afterwards.
    ///
    /// `update` runs once per attempt, so it must be free of side effects that
    /// are wrong to repeat: whatever it does besides computing its result, such
    /// as logging or setting a captured variable, happens again on every retry,
    /// and captured state has to be reset at the start of each run. It must
    /// never write to this slot, through this handle or a clone of it. Such a
    /// write lands between the read and the swap, so the swap fails, `update`
    /// runs again and writes again, and the loop never ends.
    pub(crate) fn update<F>(&self, mut update: F) -> Result<Arc<LocalNode>, NodeError>
    where
        F: FnMut(&LocalNode) -> Result<Option<LocalNode>, NodeError>,
    {
        let mut current = self.0.load_full();
        loop {
            let Some(next) = update(&current)? else {
                return Ok(current);
            };
            let next = Arc::new(next);
            // Holding `current` keeps its allocation alive, so a pointer match
            // means no other write landed in between.
            let previous = self.0.compare_and_swap(&current, Arc::clone(&next));
            if Arc::ptr_eq(&previous, &current) {
                return Ok(next);
            }
            current = Guard::into_inner(previous);
        }
    }
}

/// The entries of the local record a consumer may change, through
/// [`SharedLocalNode::edit_record`]: `eth`, `snap`, and any entry outside the
/// ENR dictionary except `tcp6` and `udp6`, such as a consensus client's
/// `eth2`, `attnets` or `quic`.
///
/// The rest are out of reach. `id` and `secp256k1` are fixed by the node key.
/// The endpoint entries (`ip`, `ip6`, `tcp`, `udp`, `tcp6`, `udp6`) belong to
/// discovery: IP voting rewrites them, and [`LocalNode::node`], which discovery
/// dials and answers from, would not follow a change made here. The extra
/// setters refuse every dictionary key and the two IPv6 ports, so they cannot
/// reach these either. Every entry can still be read, through [`Self::pairs`].
pub struct LocalRecordEdit<'a>(&'a mut NodeRecordPairs);

impl<'a> LocalRecordEdit<'a> {
    pub(crate) fn new(pairs: &'a mut NodeRecordPairs) -> Self {
        Self(pairs)
    }

    /// The EIP-778 IPv6 endpoint ports. [`NodeRecordPairs`] has no typed field
    /// for them, so they are not dictionary keys there, and a record received
    /// from a peer keeps them as extra entries. In the local record they are
    /// endpoint entries all the same, and the extra setters must not reach them.
    fn is_ipv6_port_key(key: &[u8]) -> bool {
        matches!(key, b"tcp6" | b"udp6")
    }

    /// The record's entries as the edit has left them so far.
    pub fn pairs(&self) -> &NodeRecordPairs {
        self.0
    }

    /// Advertise `fork_id` as the `eth` entry, or drop the entry with `None`.
    pub fn set_eth(&mut self, fork_id: Option<ForkId>) {
        self.0.eth = fork_id;
    }

    /// Advertise the served snap versions as the `snap` entry, or drop the
    /// entry with `None` (ethereum/devp2p#286).
    pub fn set_snap(&mut self, versions: Option<Vec<u32>>) {
        self.0.snap = versions;
    }

    /// [`NodeRecordPairs::set_extra`]: returns `false`, changing nothing, for
    /// a dictionary key, `tcp6` or `udp6`.
    pub fn set_extra(&mut self, key: &[u8], payload: impl Into<Bytes>) -> bool {
        !Self::is_ipv6_port_key(key) && self.0.set_extra(key, payload)
    }

    /// [`NodeRecordPairs::set_extra_int`]: returns `false`, changing nothing,
    /// for a dictionary key, `tcp6` or `udp6`.
    pub fn set_extra_int(&mut self, key: &[u8], value: u64) -> bool {
        !Self::is_ipv6_port_key(key) && self.0.set_extra_int(key, value)
    }
}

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
    #[error("Signature error: {0}")]
    SignatureError(String),
}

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

    pub fn from_enr_url(enr: &str) -> Result<Self, NodeError> {
        let base64_decoded = ethrex_common::base64::decode(&enr.as_bytes()[4..]);
        let record = NodeRecord::decode(&base64_decoded).map_err(NodeError::from)?;
        Node::from_enr(&record)
    }

    pub fn from_enr(record: &NodeRecord) -> Result<Self, NodeError> {
        let pairs = record.pairs();
        let public_key = pairs.secp256k1.ok_or(NodeError::MissingField(
            "public key not found in record".into(),
        ))?;
        let verifying_key = PublicKey::from_slice(public_key.as_bytes()).map_err(|_| {
            NodeError::ParseError("public key could not be built from msg pub key bytes".into())
        })?;
        let encoded = verifying_key.serialize_uncompressed();
        let public_key = H512::from_slice(&encoded[1..]);

        let ip: IpAddr = match (pairs.ip, pairs.ip6) {
            (None, None) => {
                return Err(NodeError::MissingField(
                    "Ip not found in record, can't construct node".into(),
                ));
            }
            (None, Some(ipv6)) => IpAddr::from(ipv6),
            (Some(ipv4), None) => IpAddr::from(ipv4),
            (Some(ipv4), Some(_ipv6)) => IpAddr::from(ipv4),
        };

        // both udp and tcp can be defined in the pairs or only one
        // in the latter case, we have to default both ports to the one provided
        let udp_port = pairs
            .udp_port
            .or(pairs.tcp_port)
            .ok_or(NodeError::MissingField("No port found in record".into()))?;
        let tcp_port = pairs
            .tcp_port
            .or(pairs.udp_port)
            .ok_or(NodeError::MissingField("No port found in record".into()))?;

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
    // TODO implement ipv6 specific ports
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
pub struct NodeRecord {
    pub signature: H512,
    pub seq: u64,
    /// The remainder of the record consists of key/value pairs represented as NodeRecordPairs
    pairs: NodeRecordPairs,
}

impl NodeRecord {
    pub fn new(signature: H512, seq: u64, pairs: NodeRecordPairs) -> Self {
        Self {
            signature,
            seq,
            pairs,
        }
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
    /// Fails when the signed record would exceed the EIP-778 size limit.
    pub fn from_pairs(
        seq: u64,
        signer: &SecretKey,
        mut pairs: NodeRecordPairs,
    ) -> Result<Self, NodeError> {
        pairs.id = Some("v4".to_string());
        pairs.secp256k1 = Some(H264::from_slice(
            &PublicKey::from_secret_key(secp256k1::SECP256K1, signer).serialize(),
        ));

        let mut record = NodeRecord {
            seq,
            pairs,
            ..Default::default()
        };
        record.signature = record.sign_record(signer)?;
        record.check_encoded_size()?;

        Ok(record)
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
    /// All or nothing. The edit lands on a copy that is committed only once the
    /// new signature is in hand, so a failure leaves the record exactly as it
    /// was instead of at a bumped `seq` its signature no longer covers. A
    /// half-updated record is worse than an unchanged one: it verifies nowhere,
    /// and the next edit bumps past the `seq` peers have already seen.
    ///
    /// Also fails, leaving the record as it was, when `seq` is already
    /// `u64::MAX`, or when the edited record would exceed the EIP-778 size
    /// limit, which peers that follow the EIP reject.
    ///
    /// Prefer this over rebuilding a record from a [`Node`]. A rebuild only
    /// carries the entries [`Self::from_node`] knows how to derive, so anything
    /// the caller added separately is silently lost, and stitching the lost
    /// entries back on afterwards bumps `seq` a second time.
    pub fn edit<F>(&mut self, signer: &SecretKey, apply_edit: F) -> Result<(), NodeError>
    where
        F: FnOnce(&mut NodeRecordPairs),
    {
        let seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| NodeError::InvalidFormat("ENR sequence number overflow".into()))?;
        let mut edited = self.clone();
        apply_edit(&mut edited.pairs);
        edited.seq = seq;
        edited.signature = edited.sign_record(signer)?;
        edited.check_encoded_size()?;

        *self = edited;
        Ok(())
    }

    /// EIP-778 caps a record's complete RLP encoding, signature and outer list
    /// header included, at [`MAX_NODE_RECORD_ENCODED_SIZE`] bytes.
    fn check_encoded_size(&self) -> Result<(), NodeError> {
        let size = self.encode_to_vec().len();
        if size > MAX_NODE_RECORD_ENCODED_SIZE {
            return Err(NodeError::InvalidFormat(format!(
                "encoded node record is {size} bytes, over the EIP-778 limit of \
                 {MAX_NODE_RECORD_ENCODED_SIZE}"
            )));
        }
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
            .encode_key_value_list::<Bytes>(&self.pairs.encode_pairs())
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

    pub fn pairs(&self) -> &NodeRecordPairs {
        &self.pairs
    }
}

impl RLPDecode for NodeRecord {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        if decoder.get_payload_len() > MAX_NODE_RECORD_ENCODED_SIZE {
            return Err(RLPDecodeError::InvalidLength);
        }
        let (signature, decoder) = decoder.decode_field("signature")?;
        let (seq, decoder) = decoder.decode_field("seq")?;
        let (pairs, decoder) = decode_node_record_optional_fields(vec![], decoder)?;

        // all fields in pairs are optional except for id
        let id_pair = pairs.iter().find(|(k, _v)| k.eq("id".as_bytes()));
        if id_pair.is_some() {
            let pairs = NodeRecordPairs::try_from_raw_pairs(pairs)?;
            let node_record = NodeRecord {
                signature,
                seq,
                pairs,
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
fn decode_node_record_optional_fields(
    mut pairs: Vec<(Bytes, Bytes)>,
    decoder: Decoder,
) -> Result<(Vec<(Bytes, Bytes)>, Decoder), RLPDecodeError> {
    let (key, decoder): (Option<Bytes>, Decoder) = decoder.decode_optional_field();
    if let Some(k) = key {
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
            .encode_key_value_list::<Bytes>(&self.pairs.encode_pairs())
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

    fn shared_local_node(signer: &SecretKey) -> (SharedLocalNode, Node, NodeRecord) {
        shared_local_node_at_seq(signer, 1)
    }

    fn shared_local_node_at_seq(
        signer: &SecretKey,
        seq: u64,
    ) -> (SharedLocalNode, Node, NodeRecord) {
        let pubkey = crate::utils::public_key_from_signing_key(signer);
        let node = Node::new("203.0.113.7".parse().unwrap(), 30303, 30301, pubkey);
        let record = NodeRecord::from_node(&node, seq, signer).unwrap();
        let local_node = SharedLocalNode::new(LocalNode {
            node: node.clone(),
            record: record.clone(),
        });
        (local_node, node, record)
    }

    #[test]
    fn a_consumer_edit_reaches_its_entries_and_not_the_endpoint() {
        let signer = test_signer();
        let (local_node, node, record) = shared_local_node(&signer);
        let fork_id = ForkId {
            fork_hash: ethrex_common::H32::from_low_u64_be(0xdead_beef),
            fork_next: 42,
        };

        let edited = local_node
            .edit_record(&signer, |entries| {
                entries.set_eth(Some(fork_id.clone()));
                entries.set_snap(Some(vec![1, 2]));
                assert!(entries.set_extra(b"eth2", vec![0xab; 16]));
                assert!(entries.set_extra_int(b"quic", 9001));
                // The endpoint is discovery's: the extra setters cannot reach
                // it through its dictionary keys, nor through the IPv6 ports,
                // which are extra entries to `NodeRecordPairs`.
                let untouched = entries.pairs().clone();
                assert!(!entries.set_extra(b"ip", vec![10, 0, 0, 1]));
                assert!(!entries.set_extra_int(b"udp", 1));
                assert!(!entries.set_extra_int(b"tcp", 1));
                assert!(!entries.set_extra(b"tcp6", vec![0x76, 0x5f]));
                assert!(!entries.set_extra_int(b"tcp6", 1));
                assert!(!entries.set_extra(b"udp6", vec![0x76, 0x5d]));
                assert!(!entries.set_extra_int(b"udp6", 1));
                assert_eq!(entries.pairs(), &untouched);
            })
            .unwrap();

        let (before, after) = (record.pairs(), edited.record.pairs());
        assert_eq!(after.eth, Some(fork_id));
        assert_eq!(after.snap, Some(vec![1, 2]));
        assert_eq!(after.extra(b"eth2"), Some(vec![0xab; 16].into()));
        assert_eq!(after.extra_int::<u16>(b"quic"), Some(9001));
        assert_eq!(
            (after.id.clone(), after.secp256k1, after.ip, after.ip6),
            (before.id.clone(), before.secp256k1, before.ip, before.ip6)
        );
        assert_eq!(
            (after.tcp_port, after.udp_port),
            (before.tcp_port, before.udp_port)
        );
        let extra_keys: Vec<&[u8]> = after.extra_fields.iter().map(|(k, _)| k.as_ref()).collect();
        assert_eq!(extra_keys, [b"eth2".as_slice(), b"quic".as_slice()]);
        assert_eq!(edited.node, node);
        assert_eq!(edited.record.seq, record.seq + 1);
        assert!(edited.record.verify_signature());
        assert!(
            Arc::ptr_eq(&local_node.load(), &edited),
            "the edit must be what the slot serves"
        );
    }

    #[test]
    fn edit_record_rejects_wrong_signer_and_leaves_slot_unchanged() {
        let signer = test_signer();
        let (local_node, _, _) = shared_local_node(&signer);
        let before = local_node.load();

        let mut ran = false;
        let result = local_node.edit_record(&test_signer(), |entries| {
            ran = true;
            entries.set_extra(b"eth2", vec![0xab; 16]);
        });

        assert!(
            matches!(result, Err(NodeError::SignatureError(_))),
            "a key that does not own the record must be refused, got {result:?}"
        );
        assert!(!ran, "the edit must not run for a foreign signer");
        assert!(
            Arc::ptr_eq(&local_node.load(), &before),
            "a refused edit must leave the slot exactly as it was"
        );
    }

    #[test]
    fn edit_record_refuses_a_record_over_the_size_limit_and_leaves_slot_unchanged() {
        let signer = test_signer();
        let (local_node, _, _) = shared_local_node(&signer);
        let before = local_node.load();

        let result = local_node.edit_record(&signer, |entries| {
            assert!(entries.set_extra(b"eth2", vec![0xab; MAX_NODE_RECORD_ENCODED_SIZE]));
        });

        assert!(
            matches!(result, Err(NodeError::InvalidFormat(_))),
            "a record over 300 bytes must not be signed and published, got {result:?}"
        );
        assert!(
            Arc::ptr_eq(&local_node.load(), &before),
            "a refused edit must leave the slot exactly as it was"
        );
    }

    /// The limit covers the complete encoding, signature and outer list header
    /// included: a record of exactly 300 bytes is accepted, one byte more is not.
    #[test]
    fn edit_accepts_a_record_at_the_size_limit_and_refuses_one_byte_more() {
        let signer = test_signer();
        let (_, _, record) = shared_local_node(&signer);
        // The signature is a fixed 64 bytes, so a placeholder encodes to the
        // same size as the signature `edit` computes.
        let encoded_size_with_extra = |len: usize| {
            let mut pairs = record.pairs().clone();
            assert!(pairs.set_extra(b"eth2", vec![0xab; len]));
            NodeRecord::new(H512::zero(), record.seq + 1, pairs)
                .encode_to_vec()
                .len()
        };
        let len_at_limit = (0..MAX_NODE_RECORD_ENCODED_SIZE)
            .find(|&len| encoded_size_with_extra(len) == MAX_NODE_RECORD_ENCODED_SIZE)
            .expect("some `eth2` length puts the record exactly at the limit");

        let mut at_limit = record.clone();
        at_limit
            .edit(&signer, |pairs| {
                assert!(pairs.set_extra(b"eth2", vec![0xab; len_at_limit]));
            })
            .unwrap();
        assert_eq!(at_limit.encode_to_vec().len(), MAX_NODE_RECORD_ENCODED_SIZE);
        assert!(at_limit.verify_signature());

        let mut over_limit = record.clone();
        let result = over_limit.edit(&signer, |pairs| {
            assert!(pairs.set_extra(b"eth2", vec![0xab; len_at_limit + 1]));
        });
        assert!(
            matches!(result, Err(NodeError::InvalidFormat(_))),
            "a 301-byte record must be refused, got {result:?}"
        );
        assert_eq!(
            over_limit, record,
            "a refused edit leaves the record as it was"
        );
    }

    #[test]
    fn from_pairs_refuses_a_record_over_the_size_limit() {
        let mut pairs = NodeRecordPairs::default();
        assert!(pairs.set_extra(b"eth2", vec![0xab; MAX_NODE_RECORD_ENCODED_SIZE]));

        let result = NodeRecord::from_pairs(1, &test_signer(), pairs);

        assert!(
            matches!(result, Err(NodeError::InvalidFormat(_))),
            "a record over 300 bytes must not be built, got {result:?}"
        );
    }

    #[test]
    fn edit_record_refuses_to_wrap_seq_and_leaves_slot_unchanged() {
        let signer = test_signer();
        let (local_node, _, record) = shared_local_node_at_seq(&signer, u64::MAX);
        let before = local_node.load();

        let result = local_node.edit_record(&signer, |entries| {
            entries.set_snap(Some(vec![1, 2]));
        });

        assert!(
            matches!(result, Err(NodeError::InvalidFormat(_))),
            "`seq` must not wrap past u64::MAX, got {result:?}"
        );
        assert!(
            Arc::ptr_eq(&local_node.load(), &before),
            "a refused edit must leave the slot exactly as it was"
        );
        assert_eq!(before.record, record);
    }
}
