use arc_swap::{ArcSwap, Guard};
use bytes::{BufMut, Bytes};
use ethrex_common::types::ForkId;
use ethrex_common::{H256, H264, H512};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::{
    constants::RLP_EMPTY_LIST,
    decode::{RLPDecode, decode_rlp_item, get_item_with_prefix},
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
///
/// [`Self::freeze`] ends the writes, so that shutdown can store the record
/// knowing that no newer one follows.
#[derive(Debug, Clone)]
pub struct SharedLocalNode(Arc<ArcSwap<Slot>>);

/// What a [`SharedLocalNode`] holds. `frozen` is swapped together with the
/// identity rather than kept beside it: a write that began before the freeze
/// then fails its compare-and-swap, instead of landing after it.
#[derive(Debug)]
struct Slot {
    identity: Arc<LocalNode>,
    frozen: bool,
}

/// What [`SharedLocalNode::update`] did, with the identity the slot held right
/// afterwards.
#[derive(Debug)]
pub(crate) enum Updated {
    /// This call swapped the identity in.
    Swapped(Arc<LocalNode>),
    /// The update changed nothing, or the slot is frozen.
    Unchanged(Arc<LocalNode>),
}

impl SharedLocalNode {
    pub fn new(local_node: LocalNode) -> Self {
        Self(Arc::new(ArcSwap::from_pointee(Slot {
            identity: Arc::new(local_node),
            frozen: false,
        })))
    }

    /// The current identity. A snapshot: later edits never show up in it.
    pub fn load(&self) -> Arc<LocalNode> {
        Arc::clone(&self.0.load().identity)
    }

    /// Ends every write to the slot, for good: once this returns, the identity
    /// it holds is the last one it will ever hold.
    ///
    /// A write in progress either landed before the freeze, and is part of
    /// that identity, or does not land at all. From then on
    /// [`Self::edit_record`] and discovery's own updates change nothing.
    pub fn freeze(&self) {
        self.0.rcu(|slot| Slot {
            identity: Arc::clone(&slot.identity),
            frozen: true,
        });
    }

    /// Edit the served record's entries, the ones [`LocalRecordEdit`] reaches.
    ///
    /// Goes through [`NodeRecord::edit`], so the record is re-signed with
    /// `seq` bumped once, and discovery advertises the new `seq` on its next
    /// PING or PONG. `signer` must be the key the record is signed with;
    /// any other key is refused and the slot is left untouched. An edit that
    /// [`NodeRecord::edit`] refuses also leaves the slot untouched: one that
    /// takes the record over the EIP-778 size limit, repeats a key, or would
    /// bump `seq` past `u64::MAX`.
    ///
    /// An edit that leaves the signed entries as they were is no change: the
    /// record is not re-signed, `seq` stays, and the slot is left untouched.
    /// That covers an edit whose only setter calls were refused, and one that
    /// sets an entry to the value it already has. A refused setter is reported
    /// by its return value only, not as an error here.
    ///
    /// Once the slot is frozen (see [`Self::freeze`]), every call is no change
    /// either, whatever its `signer`, and `edit` does not run.
    ///
    /// `edit` runs again on the newer record whenever another writer swaps
    /// one in first, so it must give the same result every time it runs, and
    /// it must be free of side effects: anything it does besides editing the
    /// entries happens once per run. It must never write to this slot, through
    /// this handle or a clone of it. Such a write lands between this call's
    /// read and its swap, so the swap fails, `edit` runs again and writes
    /// again, and the call never returns.
    ///
    /// Returns the identity the slot holds afterwards: the edited one, or the
    /// current one when the edit changed nothing.
    pub fn edit_record<F>(
        &self,
        signer: &SecretKey,
        mut edit: F,
    ) -> Result<Arc<LocalNode>, NodeError>
    where
        F: FnMut(&mut LocalRecordEdit<'_>),
    {
        let signer_key = record_key(signer);
        let updated = self.update(|current| {
            // Checked before the edit runs, so a foreign signer is refused
            // even by an edit that turns out to change nothing.
            if current.record.pairs().secp256k1 != Some(signer_key) {
                return Err(NodeError::SignatureError(
                    "signer does not own the local record".into(),
                ));
            }
            let mut entries = current.record.pairs().clone();
            edit(&mut LocalRecordEdit::new(&mut entries));
            // Compared as signed: setting an entry to the value it already has
            // moves it within `extra_fields`, yet signs the same record.
            if entries.encode_pairs() == current.record.pairs().encode_pairs() {
                return Ok(None);
            }
            let mut next = current.clone();
            next.record.edit(signer, |pairs| *pairs = entries)?;
            Ok(Some(next))
        })?;
        match updated {
            Updated::Swapped(identity) | Updated::Unchanged(identity) => Ok(identity),
        }
    }

    /// Swap in what `update` makes of the current identity, retrying on top of
    /// a newer one when another writer swaps in between the read and the swap.
    /// `update` returns `None` to leave the identity as it is, without a swap,
    /// and does not run on a frozen slot.
    ///
    /// `update` runs once per attempt, so it must be free of side effects that
    /// are wrong to repeat: whatever it does besides computing its result, such
    /// as logging or setting a captured variable, happens again on every retry,
    /// and captured state has to be reset at the start of each run. A run may
    /// also be discarded without a retry, when the slot is frozen before its
    /// swap, so only [`Updated::Swapped`] says that its result landed. It must
    /// never write to this slot, through this handle or a clone of it. Such a
    /// write lands between the read and the swap, so the swap fails, `update`
    /// runs again and writes again, and the loop never ends.
    pub(crate) fn update<F>(&self, mut update: F) -> Result<Updated, NodeError>
    where
        F: FnMut(&LocalNode) -> Result<Option<LocalNode>, NodeError>,
    {
        let mut current = self.0.load_full();
        loop {
            if current.frozen {
                return Ok(Updated::Unchanged(Arc::clone(&current.identity)));
            }
            let Some(next) = update(&current.identity)? else {
                return Ok(Updated::Unchanged(Arc::clone(&current.identity)));
            };
            let next = Arc::new(next);
            // Holding `current` keeps its allocation alive, so a pointer match
            // means no other write, and no freeze, landed in between.
            let previous = self.0.compare_and_swap(
                &current,
                Arc::new(Slot {
                    identity: Arc::clone(&next),
                    frozen: false,
                }),
            );
            if Arc::ptr_eq(&previous, &current) {
                return Ok(Updated::Swapped(next));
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
    /// a dictionary key, `tcp6` or `udp6`, or an entry too large for any record.
    pub fn set_extra(&mut self, key: &[u8], payload: impl AsRef<[u8]>) -> bool {
        !Self::is_ipv6_port_key(key) && self.0.set_extra(key, payload)
    }

    /// [`NodeRecordPairs::set_extra_int`]: returns `false`, changing nothing,
    /// for a dictionary key, `tcp6` or `udp6`, or an entry too large for any
    /// record.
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

/// EIP-778 limits the whole RLP encoding of a record, its list header included.
const MAX_NODE_RECORD_ENCODED_SIZE: usize = 300;
/// Length of the unpadded base64 of [`MAX_NODE_RECORD_ENCODED_SIZE`] bytes.
const MAX_NODE_RECORD_BASE64_LEN: usize = 400;
const BASE64_URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// The `secp256k1` entry of a record `signer` signs: its compressed public key.
pub(crate) fn record_key(signer: &SecretKey) -> H264 {
    H264(PublicKey::from_secret_key(secp256k1::SECP256K1, signer).serialize())
}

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

    pub fn from_enr_url(enr: &str) -> Result<Self, NodeError> {
        Node::from_enr(&record_from_enr_url(enr)?)
    }

    /// Builds the node a record describes. Fails unless the record's signature verifies, so
    /// the endpoint is one the owner of the public key announced.
    ///
    /// [`NodeError::MissingField`] means the record states no endpoint, which EIP-778 allows. Any
    /// other error means the record is not to be used: it is not validly signed, or an entry it
    /// has is malformed.
    pub fn from_enr(record: &NodeRecord) -> Result<Self, NodeError> {
        if !record.verify_signature() {
            return Err(NodeError::SignatureError(
                "record is not signed under the \"v4\" identity scheme".into(),
            ));
        }
        Self::from_verified_enr(record)
    }

    /// [`Self::from_enr`] without its signature check, for a record whose signature the caller
    /// has already verified: [`NodeRecord::verify_signature`] is true for it.
    pub(crate) fn from_verified_enr(record: &NodeRecord) -> Result<Self, NodeError> {
        let pairs = record.pairs();
        let public_key = pairs.secp256k1.ok_or(NodeError::MissingField(
            "public key not found in record".into(),
        ))?;
        let verifying_key = PublicKey::from_slice(public_key.as_bytes()).map_err(|_| {
            NodeError::ParseError("public key could not be built from msg pub key bytes".into())
        })?;
        let encoded = verifying_key.serialize_uncompressed();
        let public_key = H512::from_slice(&encoded[1..]);

        // A `tcp6` or `udp6` entry that is present but not a port fails the record whatever
        // address it has, as one of `tcp` or `udp` fails its decoding. They are read before the
        // address, so such a record is not taken for one that only lacks an address.
        let ipv6_port = |key: &[u8]| {
            pairs.try_extra_int::<u16>(key).map_err(|error| {
                NodeError::ParseError(format!(
                    "{} is not a port: {error}",
                    String::from_utf8_lossy(key)
                ))
            })
        };
        let (tcp6, udp6) = (ipv6_port(b"tcp6")?, ipv6_port(b"udp6")?);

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

        // An IPv6 endpoint takes the IPv6-specific ports, and `tcp` and `udp` where the record
        // has none (EIP-778).
        let (tcp, udp) = match ip {
            IpAddr::V6(_) => (tcp6.or(pairs.tcp_port), udp6.or(pairs.udp_port)),
            IpAddr::V4(_) => (pairs.tcp_port, pairs.udp_port),
        };
        // both udp and tcp can be defined in the pairs or only one
        // in the latter case, we have to default both ports to the one provided
        let udp_port = udp
            .or(tcp)
            .ok_or(NodeError::MissingField("No port found in record".into()))?;
        let tcp_port = tcp
            .or(udp)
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

/// The record an `enr:` text holds.
fn record_from_enr_url(enr: &str) -> Result<NodeRecord, NodeError> {
    let encoded = enr
        .strip_prefix("enr:")
        .ok_or_else(|| NodeError::ParseError("Expected enr:<base64 record>".into()))?;
    Ok(NodeRecord::decode(&decode_enr_base64(encoded)?)?)
}

/// Decodes the base64 text of a record. EIP-778 uses the URL-safe alphabet without padding, and
/// anything else is rejected: other characters, padding, whitespace, and a final character with
/// non-zero unused bits, which would give the same record more than one text form.
fn decode_enr_base64(text: &str) -> Result<Vec<u8>, NodeError> {
    let invalid =
        || NodeError::ParseError("Could not parse enr as unpadded URL-safe base64".into());
    if text.is_empty() {
        return Err(invalid());
    }
    if text.len() > MAX_NODE_RECORD_BASE64_LEN {
        return Err(NodeError::ParseError(format!(
            "enr is longer than {MAX_NODE_RECORD_ENCODED_SIZE} bytes"
        )));
    }

    let mut decoded = Vec::with_capacity(MAX_NODE_RECORD_ENCODED_SIZE);
    for characters in text.as_bytes().chunks(4) {
        // Four characters hold 24 bits, i.e. three bytes. A shorter final group is filled with
        // zero bits, and the bytes it does not encode have to come out as zero.
        let mut group: u32 = 0;
        for position in 0..4 {
            let sextet = match characters.get(position) {
                Some(character) => BASE64_URL_ALPHABET
                    .iter()
                    .position(|symbol| symbol == character)
                    .and_then(|index| u32::try_from(index).ok())
                    .ok_or_else(invalid)?,
                None => 0,
            };
            group = (group << 6) | sextet;
        }
        match (characters.len(), group.to_be_bytes()) {
            (4, [_, a, b, c]) => decoded.extend_from_slice(&[a, b, c]),
            (3, [_, a, b, 0]) => decoded.extend_from_slice(&[a, b]),
            (2, [_, a, 0, 0]) => decoded.push(a),
            _ => return Err(invalid()),
        }
    }
    Ok(decoded)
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
    /// The `eth` entry as a decoded record carried it, RLP-encoded, when that is not what
    /// [`Self::eth`] alone encodes to.
    ///
    /// The entry-value is a list whose first element is the fork id. A reader skips the
    /// elements after it, but the record's signature covers them, so while its first element
    /// is still [`Self::eth`], [`Self::encode_pairs`] emits this instead of rebuilding the
    /// entry, and the record is verified and re-encoded as it was signed.
    pub eth_entry: Option<Box<[u8]>>,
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
    /// carries, and then keeping the key unique is the caller's job:
    /// [`NodeRecord::from_pairs`] and [`NodeRecord::edit`] refuse to sign a
    /// record that repeats one.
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
                    let (fork_id, decoder): (ForkId, _) = decoder.decode_field("forkId")?;

                    // As per the spec, we should ignore any additional list elements in entry-value
                    decoder.finish_unchecked();
                    // but the signature covers them, so the entry is kept as it came.
                    if value != vec![fork_id.clone()].encode_to_vec() {
                        decoded_pairs.eth_entry = Some(Box::from(value.as_ref()));
                    }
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
            let entry = match &self.eth_entry {
                // The entry as it was signed, while it still names this fork id.
                Some(entry) if first_fork_id(entry).as_ref() == Some(eth) => {
                    Bytes::copy_from_slice(entry)
                }
                // Without the Vec wrapper, RLP encoding fork_id directly would produce:
                // [forkHash, forkNext]
                // But the spec requires nested lists:
                // [[forkHash, forkNext]]
                _ => vec![eth.clone()].encode_to_vec().into(),
            };
            pairs.push(("eth".into(), entry));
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
        self.try_extra_int(key).ok().flatten()
    }

    /// [`Self::extra_int`], telling an absent key, `Ok(None)`, from a value that is not a valid
    /// RLP integer, an error. For an entry whose absence has a meaning that a malformed value
    /// must not take on, such as an IPv6 port, absent when the IPv4 port applies.
    fn try_extra_int<T: RLPDecode>(&self, key: &[u8]) -> Result<Option<T>, RLPDecodeError> {
        self.extra_fields
            .iter()
            .find(|(k, _)| k.as_ref() == key)
            .map(|(_, value)| T::decode(value.as_ref()))
            .transpose()
    }

    /// Advertise `payload` under `key`, replacing any existing entry. Returns
    /// whether it was stored: `false`, leaving any existing entry in place, for
    /// a dictionary key, or for an entry that alone takes more than the 300
    /// bytes EIP-778 allows a whole record. The payload is only borrowed, and
    /// an oversized one is refused before it is encoded, so it is never copied.
    ///
    /// Encodes the payload as a `[u8]`, whose `RLPEncode` emits a byte string.
    /// This is the step worth not hand-rolling: encoding a bare `Vec<u8>` hits
    /// the blanket `Vec<T>` impl and emits a *list* of per-byte scalars, which
    /// is a well-formed ENR entry that no other client can read, and nothing
    /// local ever complains.
    pub fn set_extra(&mut self, key: &[u8], payload: impl AsRef<[u8]>) -> bool {
        self.set_extra_value(key, payload.as_ref())
    }

    /// Advertise an integer under `key`, replacing any existing entry. Returns
    /// whether it was stored, under the same rules as [`Self::set_extra`].
    ///
    /// Takes a `u64` rather than any [`RLPEncode`] so this cannot become the
    /// footgun [`Self::set_extra`] exists to close: a `Vec<u8>` passed to a
    /// generic bound would encode as an RLP list, under a method named for
    /// integers. Every ENR integer entry fits, being at most a uint64.
    pub fn set_extra_int(&mut self, key: &[u8], value: u64) -> bool {
        self.set_extra_value(key, &value)
    }

    /// The write both setters end in: the dictionary guard, the size bound and
    /// the replace-rather-than-append rule live here so neither can be reached
    /// without them.
    ///
    /// The bound counts the key and the encoded value, the least the entry adds
    /// to a record. It is measured without encoding, so a refused value
    /// allocates nothing. An entry that passes may still not fit next to the
    /// others; [`NodeRecord::from_pairs`] and [`NodeRecord::edit`] check the
    /// exact size of the whole record.
    ///
    /// Replacing matters because EIP-778 requires keys to be unique, and
    /// appending a second entry for the same key yields a record that verifies
    /// locally (both digests come from the same encoding) yet is rejected by
    /// every remote, with no local symptom.
    ///
    /// Private: a value of any [`RLPEncode`] type is exactly the footgun the
    /// setters above exist to close, so the escape hatch is not offered. A value the
    /// typed setters cannot express, such as the RLP list EIP-7636 `client`
    /// carries, has to go onto [`Self::extra_fields`] directly; `encode_pairs`
    /// still refuses to emit a dictionary key from there.
    fn set_extra_value(&mut self, key: &[u8], value: &(impl RLPEncode + ?Sized)) -> bool {
        if Self::is_dictionary_key(key)
            || key.len().saturating_add(value.length()) > MAX_NODE_RECORD_ENCODED_SIZE
        {
            return false;
        }
        let encoded = Bytes::from(value.encode_to_vec());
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
    /// A record of the given parts, which must pass [`Self::check_encoding`]. The signature is
    /// taken as it is: whether it verifies is for [`Self::verify_signature`] to tell.
    pub fn new(signature: H512, seq: u64, pairs: NodeRecordPairs) -> Result<Self, NodeError> {
        let record = Self {
            signature,
            seq,
            pairs,
        };
        record.check_encoding()?;
        Ok(record)
    }

    /// [`Self::new`] without its checks, for tests that need records no node may build.
    #[cfg(test)]
    pub(crate) fn new_unchecked(signature: H512, seq: u64, pairs: NodeRecordPairs) -> Self {
        Self {
            signature,
            seq,
            pairs,
        }
    }

    /// Fails unless the record can be signed and published: its keys are unique, every value
    /// frames exactly one RLP item, whose lists, nested ones included, are each filled exactly by
    /// whole items, its whole encoding takes at most the 300 bytes EIP-778 allows, that encoding
    /// decodes, which requires every item to be canonical RLP, and a `tcp6` or `udp6` entry,
    /// when present, holds a port. A value that
    /// frames no item or more than one would shift every key and value after it, and a list
    /// whose last item runs past its end is refused by every decoder.
    ///
    /// The framing is checked without recursion, before the size: only an encoding of at most
    /// 300 bytes is decoded. Extra entries that alone take more than that are refused first.
    fn check_encoding(&self) -> Result<(), NodeError> {
        // Every extra entry the record emits takes at least the bytes of its
        // key and of its already-encoded value. This bound needs no encoding,
        // so an entry of any size is refused without being copied, encoded or
        // hashed.
        let extra_size = self
            .pairs
            .extra_fields
            .iter()
            .filter(|(key, _)| !NodeRecordPairs::is_dictionary_key(key))
            .fold(0usize, |size, (key, value)| {
                size.saturating_add(key.len()).saturating_add(value.len())
            });
        if extra_size > MAX_NODE_RECORD_ENCODED_SIZE {
            return Err(NodeError::InvalidFormat(format!(
                "node record extra entries take {extra_size} bytes, over the EIP-778 \
                 limit of {MAX_NODE_RECORD_ENCODED_SIZE}"
            )));
        }
        let pairs = self.pairs.encode_pairs();
        // Sorted, so a repeated key is next to itself.
        if let Some(((key, _), _)) = pairs
            .iter()
            .zip(pairs.iter().skip(1))
            .find(|((key, _), (next, _))| key == next)
        {
            return Err(NodeError::InvalidFormat(format!(
                "record repeats the key {key:?}"
            )));
        }
        if let Some((key, _)) = pairs.iter().find(|(_, value)| !frames_one_item(value)) {
            return Err(NodeError::InvalidFormat(format!(
                "the value of {key:?} is not one RLP item"
            )));
        }
        // A signature always encodes to the same 64-byte string, so the size
        // with the signature the record holds now is the size once signed.
        self.check_encoded_size()?;
        // A peer decodes the record this way in every form it receives it in, so one that would
        // fail there is neither signed nor published.
        NodeRecord::decode(&self.encode_to_vec()).map_err(|error| {
            NodeError::InvalidFormat(format!("record does not decode from its encoding: {error}"))
        })?;
        // A `tcp6` or `udp6` entry that is not a port fails the node a peer reads from the
        // record, so it is refused here too.
        for key in [b"tcp6".as_slice(), b"udp6"] {
            self.pairs.try_extra_int::<u16>(key).map_err(|error| {
                NodeError::InvalidFormat(format!(
                    "{} is not a port: {error}",
                    String::from_utf8_lossy(key)
                ))
            })?;
        }
        Ok(())
    }

    /// The record's text form, unless it fails [`Self::check_encoding`]: no peer would accept it.
    pub fn enr_url(&self) -> Result<String, NodeError> {
        self.check_encoding()?;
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
    /// Fails, before any signing work, when the record does not pass [`Self::check_encoding`],
    /// e.g. when it would exceed the EIP-778 size limit or repeat a key.
    pub fn from_pairs(
        seq: u64,
        signer: &SecretKey,
        mut pairs: NodeRecordPairs,
    ) -> Result<Self, NodeError> {
        pairs.id = Some("v4".to_string());
        pairs.secp256k1 = Some(record_key(signer));

        NodeRecord {
            seq,
            pairs,
            ..Default::default()
        }
        .into_signed(signer)
    }

    /// Signs the record, refusing first, without any signing work, one no peer would accept: it
    /// fails [`Self::check_encoding`], or names a public key other than the one of `signer`.
    fn into_signed(mut self, signer: &SecretKey) -> Result<Self, NodeError> {
        self.check_encoding()?;
        if self.pairs.secp256k1 != Some(record_key(signer)) {
            return Err(NodeError::SignatureError(
                "the record names a public key other than the signer's".into(),
            ));
        }
        self.signature = self.sign_record(signer)?;
        // The signed record encodes to the size `check_encoding` measured;
        // checked again on the exact bytes peers receive.
        self.check_encoded_size()?;
        Ok(self)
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
    /// new signature is in hand and the record is known to fit in the 300 bytes
    /// EIP-778 allows, so a failure leaves the record exactly as it was instead
    /// of at a bumped `seq` its signature no longer covers. A
    /// half-updated record is worse than an unchanged one: it verifies nowhere,
    /// and the next edit bumps past the `seq` peers have already seen.
    ///
    /// Also fails, leaving the record as it was, when `signer` does not own
    /// the record, before `apply_edit` runs, or when `apply_edit` replaces the
    /// record's `secp256k1` entry: either way `signer` would sign a record
    /// that names another key. It fails as well when `seq` is already
    /// `u64::MAX`, as no higher `seq` is left for peers to prefer the edit by,
    /// and, before any signing work, when the edited record does not pass
    /// [`Self::check_encoding`], e.g. it repeats a key or exceeds the EIP-778
    /// size limit, records that peers following the EIP reject.
    ///
    /// Prefer this over rebuilding a record from a [`Node`]. A rebuild only
    /// carries the entries [`Self::from_node`] knows how to derive, so anything
    /// the caller added separately is silently lost, and stitching the lost
    /// entries back on afterwards bumps `seq` a second time.
    pub fn edit<F>(&mut self, signer: &SecretKey, apply_edit: F) -> Result<(), NodeError>
    where
        F: FnOnce(&mut NodeRecordPairs),
    {
        let signer_key = record_key(signer);
        if self.pairs.secp256k1 != Some(signer_key) {
            return Err(NodeError::SignatureError(
                "signer does not own the record".into(),
            ));
        }
        let seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| NodeError::InvalidFormat("ENR sequence number overflow".into()))?;
        let mut edited = self.clone();
        apply_edit(&mut edited.pairs);
        edited.seq = seq;

        *self = edited.into_signed(signer)?;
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
    /// Returns true if the record uses the "v4" identity scheme and its signature is valid,
    /// false otherwise: the rules checked here are the ones of that scheme, and a record that
    /// names another one is not signed under them.
    pub fn verify_signature(&self) -> bool {
        let pairs = self.pairs();
        if pairs.id.as_deref() != Some("v4") {
            return false;
        }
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

        let Ok(mut signature) = Signature::from_compact(self.signature.as_bytes()) else {
            return false;
        };
        // The v4 scheme does not restrict `s` to the lower half of the curve order, and either
        // value of `s` makes a valid signature, but libsecp256k1 verifies only the lower one.
        // The copy verified is normalized; the record keeps the bytes it carries.
        signature.normalize_s();

        #[cfg(test)]
        SIGNATURE_CHECKS.set(SIGNATURE_CHECKS.get().saturating_add(1));
        secp256k1::SECP256K1
            .verify_ecdsa(&message, &signature, &pubkey)
            .is_ok()
    }

    pub fn pairs(&self) -> &NodeRecordPairs {
        &self.pairs
    }
}

#[cfg(test)]
thread_local! {
    /// The signatures [`NodeRecord::verify_signature`] has checked on this thread.
    pub(crate) static SIGNATURE_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A record whose signature was verified, with the node it describes. Whoever takes one does
/// not verify the signature again: it is built only from a record whose signature verifies.
#[derive(Debug, Clone)]
pub struct VerifiedNodeRecord {
    node: Node,
    record: NodeRecord,
}

impl VerifiedNodeRecord {
    /// Verifies the signature of `record` and reads its node, failing as [`Node::from_enr`] does.
    pub fn verify(record: NodeRecord) -> Result<Self, NodeError> {
        let node = Node::from_enr(&record)?;
        Ok(Self { node, record })
    }

    /// [`Self::verify`] for a record whose signature the caller has already verified.
    pub(crate) fn from_verified(record: NodeRecord) -> Result<Self, NodeError> {
        let node = Node::from_verified_enr(&record)?;
        Ok(Self { node, record })
    }

    pub fn node(&self) -> &Node {
        &self.node
    }

    pub fn record(&self) -> &NodeRecord {
        &self.record
    }

    pub fn into_parts(self) -> (Node, NodeRecord) {
        (self.node, self.record)
    }
}

impl RLPDecode for NodeRecord {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        // Only the record counts: inside a discovery message `rlp` continues past it.
        let (encoded_record, _) = get_item_with_prefix(rlp)?;
        if encoded_record.len() > MAX_NODE_RECORD_ENCODED_SIZE {
            return Err(RLPDecodeError::InvalidLength);
        }
        // The fields below split the record into its items without holding their headers to
        // canonical RLP, and an entry kept as it came is not read at all. A record has one
        // encoding, so an item in another form, at any depth, fails it, whichever way it came.
        validate_rlp_items(encoded_record)?;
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
///
/// The spec requires the keys to be sorted and unique, and a record in any other order is
/// rejected: the signature covers the record as [`NodeRecordPairs::encode_pairs`] re-encodes
/// it (sorted, one entry per key), so accepting another order or a repeated key would
/// accept, as validly signed, encodings the signer never produced.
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

/// Checks that `items` is a sequence of canonical RLP items, the contents of lists included.
///
/// The recursion is bounded by the length of `items`, since every list takes at least a byte.
fn validate_rlp_items(mut items: &[u8]) -> Result<(), RLPDecodeError> {
    while !items.is_empty() {
        let (is_list, payload, rest) = decode_rlp_item(items)?;
        if is_list {
            validate_rlp_items(payload)?;
        }
        items = rest;
    }
    Ok(())
}

/// The fork id an `eth` entry-value starts with, or `None` when it does not start with one.
fn first_fork_id(entry: &[u8]) -> Option<ForkId> {
    let (fork_id, _) = Decoder::new(entry).ok()?.decode_field("forkId").ok()?;
    Some(fork_id)
}

/// Whether `value` is exactly one RLP item, as [`declared_item_len`] frames it, and the payload of
/// every list in it, nested ones included, is exactly a sequence of such items. Only the framing
/// is read, not whether the headers are canonical.
///
/// The lists are walked with a stack of the item sequences still to read, not by recursion, so
/// no depth of nesting can exhaust the call stack.
fn frames_one_item(value: &[u8]) -> bool {
    if declared_item_len(value) != Some(value.len()) {
        return false;
    }
    let mut sequences = vec![value];
    while let Some(mut items) = sequences.pop() {
        while !items.is_empty() {
            let Some((item, rest)) =
                declared_item_len(items).and_then(|len| items.split_at_checked(len))
            else {
                return false;
            };
            if let Some(payload) = list_payload(item) {
                sequences.push(payload);
            }
            items = rest;
        }
    }
    true
}

/// The payload of `item`, one RLP item as [`declared_item_len`] frames it, when it is a list, or
/// `None` when it is a string.
fn list_payload(item: &[u8]) -> Option<&[u8]> {
    let header_len = match *item.first()? {
        RLP_EMPTY_LIST..=0xf7 => 1,
        // The prefix, then `prefix - 0xf7` bytes of length.
        prefix @ 0xf8..=0xff => usize::from(prefix.checked_sub(0xf7)?).checked_add(1)?,
        _ => return None,
    };
    item.get(header_len..)
}

/// The length, header included, that the header at the start of `value` declares for its RLP
/// item, or `None` when the header is cut short. Only the framing is read: whether the header is
/// in its canonical form is not checked.
#[allow(clippy::arithmetic_side_effects)]
fn declared_item_len(value: &[u8]) -> Option<usize> {
    let (&prefix, rest) = value.split_first()?;
    let (length_of_length, short_length) = match prefix {
        0x00..=0x7f => return Some(1),
        0x80..=0xb7 => (0, prefix - 0x80),
        0xb8..=0xbf => (prefix - 0xb7, 0),
        RLP_EMPTY_LIST..=0xf7 => (0, prefix - RLP_EMPTY_LIST),
        0xf8..=0xff => (prefix - 0xf7, 0),
    };
    let length_of_length = usize::from(length_of_length);
    let payload_len = rest
        .get(..length_of_length)?
        .iter()
        .try_fold(usize::from(short_length), |length, &byte| {
            length.checked_mul(256)?.checked_add(usize::from(byte))
        })?;
    payload_len.checked_add(1 + length_of_length)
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

    /// A payload the extra setters accept, as the entry alone is under 300
    /// bytes, but that no signed record has room for next to its signature,
    /// `id` and `secp256k1`.
    const OVERFLOWING_PAYLOAD_LEN: usize = 200;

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
            assert!(entries.set_extra(b"eth2", vec![0xab; OVERFLOWING_PAYLOAD_LEN]));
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
            NodeRecord::new_unchecked(H512::zero(), record.seq + 1, pairs)
                .encode_to_vec()
                .len()
        };
        let len_at_limit = (0..OVERFLOWING_PAYLOAD_LEN)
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
        assert!(pairs.set_extra(b"eth2", vec![0xab; OVERFLOWING_PAYLOAD_LEN]));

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

    #[test]
    fn edit_record_with_only_refused_setters_keeps_seq_and_the_slot() {
        let signer = test_signer();
        let (local_node, _, record) = shared_local_node(&signer);
        let before = local_node.load();

        let after = local_node
            .edit_record(&signer, |entries| {
                assert!(!entries.set_extra(b"ip", vec![10, 0, 0, 1]));
                assert!(!entries.set_extra_int(b"udp6", 1));
            })
            .unwrap();

        assert!(
            Arc::ptr_eq(&after, &before) && Arc::ptr_eq(&local_node.load(), &before),
            "an edit that changes nothing must leave the slot exactly as it was"
        );
        assert_eq!(after.record.seq, record.seq, "nothing changed, so no bump");
    }

    #[test]
    fn edit_record_setting_an_entry_to_its_value_keeps_seq_and_the_slot() {
        let signer = test_signer();
        let (local_node, _, _) = shared_local_node(&signer);
        let edited = local_node
            .edit_record(&signer, |entries| {
                assert!(entries.set_extra(b"eth2", vec![0xab; 16]));
                assert!(entries.set_extra_int(b"quic", 9001));
            })
            .unwrap();

        // `set_extra` replaces by removing the entry and appending it, so
        // `eth2` moves behind `quic` in `extra_fields`; the signed record is
        // the same.
        let after = local_node
            .edit_record(&signer, |entries| {
                assert!(entries.set_extra(b"eth2", vec![0xab; 16]));
            })
            .unwrap();

        assert!(
            Arc::ptr_eq(&after, &edited) && Arc::ptr_eq(&local_node.load(), &edited),
            "an edit that changes nothing must leave the slot exactly as it was"
        );
    }

    #[test]
    fn edit_record_after_a_freeze_changes_nothing() {
        let signer = test_signer();
        let (local_node, _, _) = shared_local_node(&signer);
        let last = local_node
            .edit_record(&signer, |entries| {
                assert!(entries.set_extra(b"eth2", vec![0xab; 16]));
            })
            .unwrap();

        local_node.freeze();
        let after = local_node
            .edit_record(&signer, |entries| {
                entries.set_extra(b"eth2", vec![0xcd; 16]);
            })
            .unwrap();

        assert_eq!(after.record.seq, last.record.seq, "`seq` must not advance");
        assert!(
            Arc::ptr_eq(&after, &last) && Arc::ptr_eq(&local_node.load(), &last),
            "the frozen slot must keep the identity it held"
        );
    }

    /// The freeze lands between the edit's read of the slot and its swap, as it
    /// does when shutdown overtakes a handler that is still signing.
    #[test]
    fn a_freeze_discards_an_edit_already_in_progress() {
        let signer = test_signer();
        let (local_node, _, _) = shared_local_node(&signer);
        let before = local_node.load();

        let mut runs = 0;
        let after = local_node
            .edit_record(&signer, |entries| {
                runs += 1;
                if runs == 1 {
                    local_node.freeze();
                }
                entries.set_extra(b"eth2", vec![0xab; 16]);
            })
            .unwrap();

        assert_eq!(runs, 1, "the edit must not be retried on a frozen slot");
        assert!(
            Arc::ptr_eq(&after, &before) && Arc::ptr_eq(&local_node.load(), &before),
            "an edit that swaps after the freeze must not land"
        );
    }

    #[test]
    fn edit_refuses_a_foreign_signer_and_leaves_the_record_unchanged() {
        let signer = test_signer();
        let (_, _, record) = shared_local_node(&signer);

        let mut edited = record.clone();
        let mut ran = false;
        let result = edited.edit(&test_signer(), |pairs| {
            ran = true;
            pairs.snap = Some(vec![1]);
        });

        assert!(
            matches!(result, Err(NodeError::SignatureError(_))),
            "a key that does not own the record must be refused, got {result:?}"
        );
        assert!(!ran, "the edit must not run for a foreign signer");
        assert_eq!(edited, record, "a refused edit leaves the record as it was");
    }

    #[test]
    fn edit_refuses_to_replace_the_record_key() {
        let signer = test_signer();
        let (_, _, record) = shared_local_node(&signer);
        let foreign_key = record_key(&test_signer());

        let mut edited = record.clone();
        let result = edited.edit(&signer, |pairs| pairs.secp256k1 = Some(foreign_key));

        assert!(
            matches!(result, Err(NodeError::SignatureError(_))),
            "a record naming another key must not be signed, got {result:?}"
        );
        assert_eq!(edited, record, "a refused edit leaves the record as it was");
    }

    #[test]
    fn a_repeated_extra_key_is_refused_instead_of_signed() {
        let signer = test_signer();
        let (_, _, record) = shared_local_node(&signer);
        let eth2 = |byte: u8| {
            (
                Bytes::from_static(b"eth2"),
                Bytes::from(Bytes::from(vec![byte; 4]).encode_to_vec()),
            )
        };
        let mut repeated = record.pairs().clone();
        repeated.extra_fields.extend([eth2(1), eth2(2)]);
        // What a peer would make of such a record.
        let unsigned = NodeRecord::new_unchecked(H512::zero(), record.seq, repeated.clone());
        assert!(NodeRecord::decode(&unsigned.encode_to_vec()).is_err());

        let built = NodeRecord::from_pairs(record.seq, &signer, repeated);
        assert!(
            matches!(built, Err(NodeError::InvalidFormat(_))),
            "`from_pairs` must refuse a repeated key, got {built:?}"
        );

        let mut edited = record.clone();
        let result = edited.edit(&signer, |pairs| {
            pairs.extra_fields.extend([eth2(1), eth2(2)]);
        });
        assert!(
            matches!(result, Err(NodeError::InvalidFormat(_))),
            "`edit` must refuse a repeated key, got {result:?}"
        );
        assert_eq!(edited, record, "a refused edit leaves the record as it was");

        // The key once is fine, and peers decode the signed record.
        let mut single = record;
        single
            .edit(&signer, |pairs| pairs.extra_fields.push(eth2(1)))
            .unwrap();
        let decoded = NodeRecord::decode(&single.encode_to_vec()).unwrap();
        assert_eq!(decoded, single);
        assert!(decoded.verify_signature());
    }

    /// The setters refuse a 1 MiB payload, but `extra_fields` can be written
    /// directly, and signing must refuse such an entry too.
    #[test]
    fn an_entry_far_over_the_size_limit_is_refused() {
        let signer = test_signer();
        let (_, _, record) = shared_local_node(&signer);
        let huge = (
            Bytes::from_static(b"eth2"),
            Bytes::from(Bytes::from(vec![0xab; 1 << 20]).encode_to_vec()),
        );

        let mut pairs = record.pairs().clone();
        pairs.extra_fields.push(huge.clone());
        let built = NodeRecord::from_pairs(record.seq, &signer, pairs);
        assert!(
            matches!(built, Err(NodeError::InvalidFormat(_))),
            "`from_pairs` must refuse a record over 300 bytes, got {built:?}"
        );

        let mut edited = record.clone();
        let result = edited.edit(&signer, |pairs| pairs.extra_fields.push(huge));
        assert!(
            matches!(result, Err(NodeError::InvalidFormat(_))),
            "`edit` must refuse a record over 300 bytes, got {result:?}"
        );
        assert_eq!(edited, record, "a refused edit leaves the record as it was");
    }

    /// A value that reports a 1 MiB encoding and fails the test when encoded.
    struct NeverEncoded;

    impl RLPEncode for NeverEncoded {
        fn encode(&self, _buf: &mut dyn BufMut) {
            panic!("a refused value must not be encoded");
        }

        fn length(&self) -> usize {
            1 << 20
        }
    }

    #[test]
    fn an_oversized_extra_value_is_refused_before_it_is_encoded() {
        let mut pairs = NodeRecordPairs::default();
        assert!(pairs.set_extra(b"eth2", vec![0xab; 16]));
        let before = pairs.clone();

        assert!(!pairs.set_extra_value(b"eth2", &NeverEncoded));
        // Passed as a borrow of a local: a setter that needed an owned payload
        // to measure it would not compile here.
        let oversized = vec![0xab; 1 << 20];
        assert!(!pairs.set_extra(b"eth2", oversized.as_slice()));
        assert!(!pairs.set_extra_int(&[b'k'; 1 << 20], 1));
        assert!(!LocalRecordEdit::new(&mut pairs).set_extra(b"eth2", oversized.as_slice()));
        assert_eq!(
            pairs, before,
            "a refused value must leave the existing entry in place"
        );
    }

    /// The bound counts the key and the value's encoding, header included.
    #[test]
    fn an_extra_entry_of_300_bytes_is_stored_and_one_byte_more_is_refused() {
        // A 4-byte key, and a 3-byte RLP header on a payload over 255 bytes.
        let payload_at_limit = MAX_NODE_RECORD_ENCODED_SIZE - 4 - 3;

        let mut pairs = NodeRecordPairs::default();
        assert!(!pairs.set_extra(b"eth2", vec![0xab; payload_at_limit + 1]));
        assert!(pairs.extra_fields.is_empty());

        assert!(pairs.set_extra(b"eth2", vec![0xab; payload_at_limit]));
        let (key, value) = &pairs.extra_fields[0];
        assert_eq!(key.len() + value.len(), MAX_NODE_RECORD_ENCODED_SIZE);
    }

    /// The example record of EIP-778.
    const EIP_778_RECORD: &str = "enr:-IS4QHCYrYZbAKWCBRlAy5zzaDZXJBGkcnh4MHcBFZntXNFrdvJjX04jRzjzCBOonrkTfj499SZuOh8R33Ls8RRcy5wBgmlkgnY0gmlwhH8AAAGJc2VjcDI1NmsxoQPKY0yuDUmstAHYpMa2_oxVtw0RW_QAdpzBQA8yWM0xOIN1ZHCCdl8";

    fn endpoint_pairs() -> NodeRecordPairs {
        NodeRecordPairs {
            ip: Some(Ipv4Addr::LOCALHOST),
            tcp_port: Some(30303),
            udp_port: Some(30303),
            ..Default::default()
        }
    }

    /// Signs `pairs` as they are, with `id` and without the checks of [`NodeRecord::from_pairs`],
    /// as another node could.
    fn sign_unchecked(id: Option<&str>, pairs: NodeRecordPairs) -> NodeRecord {
        let signer = test_signer();
        let public_key = PublicKey::from_secret_key(secp256k1::SECP256K1, &signer);
        let pairs = NodeRecordPairs {
            id: id.map(str::to_string),
            secp256k1: Some(H264::from_slice(&public_key.serialize())),
            ..pairs
        };
        let mut record = NodeRecord::new_unchecked(H512::zero(), 1, pairs);
        record.signature = record.sign_record(&signer).unwrap();
        record
    }

    /// An entry set with an opaque entry of `filler_len` bytes.
    fn pairs_with_filler(filler_len: usize) -> NodeRecordPairs {
        let mut pairs = endpoint_pairs();
        // Pushed, as the setters refuse an entry over the size limit.
        let filler = Bytes::from(vec![0xaa; filler_len]);
        pairs
            .extra_fields
            .push((Bytes::from_static(b"zz"), filler.encode_to_vec().into()));
        pairs
    }

    /// The filler that makes a record of [`pairs_with_filler`] take `encoded_len` bytes.
    fn filler_for(encoded_len: usize) -> usize {
        (0..encoded_len)
            .find(|filler_len| {
                let record = sign_unchecked(Some("v4"), pairs_with_filler(*filler_len));
                record.encode_to_vec().len() == encoded_len
            })
            .unwrap()
    }

    fn signed_record_of_len(encoded_len: usize) -> NodeRecord {
        sign_unchecked(Some("v4"), pairs_with_filler(filler_for(encoded_len)))
    }

    /// The `enr:` text of `bytes`, whatever they hold.
    fn text_of_bytes(bytes: &[u8]) -> String {
        let text = ethrex_common::base64::encode(bytes);
        let text = std::str::from_utf8(&text).unwrap();
        format!("enr:{}", text.trim_end_matches('='))
    }

    /// The `enr:` text of `record`, made without the checks of [`NodeRecord::enr_url`].
    fn text_of(record: &NodeRecord) -> String {
        text_of_bytes(&record.encode_to_vec())
    }

    #[test]
    fn node_record_size_limit_covers_the_whole_encoding() {
        for encoded_len in [299, 300] {
            let record = signed_record_of_len(encoded_len);
            let encoded = record.encode_to_vec();
            assert_eq!(encoded.len(), encoded_len);

            let decoded = NodeRecord::decode(&encoded).unwrap();
            assert_eq!(decoded, record);
            assert!(decoded.verify_signature());
            assert!(Node::from_enr_url(&record.enr_url().unwrap()).is_ok());
        }
        // The payload of these is at most 300 bytes: the list header is what exceeds the limit.
        for encoded_len in [301, 302, 303] {
            let record = signed_record_of_len(encoded_len);
            let encoded = record.encode_to_vec();
            assert_eq!(encoded.len(), encoded_len);
            assert!(record.verify_signature());

            assert_eq!(
                NodeRecord::decode(&encoded),
                Err(RLPDecodeError::InvalidLength)
            );
            assert_eq!(
                NodeRecord::decode_unfinished(&encoded),
                Err(RLPDecodeError::InvalidLength)
            );
            assert!(matches!(record.enr_url(), Err(NodeError::InvalidFormat(_))));
            assert!(Node::from_enr_url(&text_of(&record)).is_err());
        }
    }

    /// Discovery messages carry records inside lists, so what follows a record must not count
    /// towards its size.
    #[test]
    fn node_record_size_limit_ignores_the_bytes_after_the_record() {
        let record = signed_record_of_len(300);
        let next = signed_record_of_len(299);
        let data = [record.encode_to_vec(), next.encode_to_vec()].concat();

        let (decoded, rest) = NodeRecord::decode_unfinished(&data).unwrap();
        assert_eq!(decoded, record);
        assert_eq!(rest, next.encode_to_vec());
        assert_eq!(
            NodeRecord::decode(&data),
            Err(RLPDecodeError::InvalidLength)
        );

        let records = vec![record, next];
        assert_eq!(
            Vec::<NodeRecord>::decode(&records.encode_to_vec()),
            Ok(records)
        );
    }

    #[test]
    fn local_records_over_the_size_limit_are_not_created() {
        let signer = test_signer();
        let fitting = filler_for(300);

        let record = NodeRecord::from_pairs(1, &signer, pairs_with_filler(fitting)).unwrap();
        assert_eq!(record.encode_to_vec().len(), 300);
        assert!(record.verify_signature());
        for oversized in [fitting + 1, 1_000] {
            assert!(matches!(
                NodeRecord::from_pairs(1, &signer, pairs_with_filler(oversized)),
                Err(NodeError::InvalidFormat(_))
            ));
        }
    }

    #[test]
    fn an_edit_over_the_size_limit_leaves_the_record_unchanged() {
        let signer = test_signer();
        let fitting = filler_for(300);
        let mut record = NodeRecord::from_pairs(1, &signer, endpoint_pairs()).unwrap();
        let original = record.clone();

        let result = record.edit(&signer, |pairs| {
            pairs.set_extra(b"zz", vec![0xaa; fitting + 1]);
        });
        assert!(matches!(result, Err(NodeError::InvalidFormat(_))));
        assert_eq!(record, original);

        record
            .edit(&signer, |pairs| {
                pairs.set_extra(b"zz", vec![0xaa; fitting]);
            })
            .unwrap();
        assert_eq!(record.encode_to_vec().len(), 300);
        assert_eq!(record.seq, original.seq + 1);
        assert!(record.verify_signature());

        // The record is full, so there is no room for a fork id.
        let full = record.clone();
        let result = record.set_fork_id(ForkId::default(), &signer);
        assert!(matches!(result, Err(NodeError::InvalidFormat(_))));
        assert_eq!(record, full);
    }

    fn record_with_raw_entry(key: &'static [u8], value: &[u8]) -> NodeRecord {
        let mut pairs = endpoint_pairs();
        pairs
            .extra_fields
            .push((Bytes::from_static(key), Bytes::copy_from_slice(value)));
        sign_unchecked(Some("v4"), pairs)
    }

    #[test]
    fn opaque_list_entries_are_kept_verbatim() {
        // Lists nested until they take more than 100 bytes.
        let mut deep = vec![RLP_EMPTY_LIST];
        while deep.len() <= 100 {
            let payload_len = u8::try_from(deep.len()).unwrap();
            let mut outer = match payload_len {
                0..=55 => vec![RLP_EMPTY_LIST + payload_len],
                _ => vec![0xf8, payload_len],
            };
            outer.extend_from_slice(&deep);
            deep = outer;
        }
        for value in [
            [0xc0].as_slice(),
            &[0xc2, 0x01, 0x02],
            &[0xc4, 0xc3, 0xc2, 0x01, 0x02],
            &[0xc6, 0x82, 0xab, 0xcd, 0x80, 0x81, 0x80],
            &deep,
        ] {
            let record = record_with_raw_entry(b"list", value);
            let encoded = record.encode_to_vec();
            let decoded = NodeRecord::decode(&encoded).unwrap();
            assert_eq!(decoded.pairs().extra_fields, record.pairs().extra_fields);
            assert_eq!(decoded.encode_to_vec(), encoded);
            assert!(decoded.verify_signature());
        }
    }

    #[test]
    fn a_malformed_item_inside_an_opaque_list_fails_the_record() {
        for value in [
            // A single byte below 0x80 wrapped in a string, at depths one and two.
            [0xc2, 0x81, 0x01].as_slice(),
            &[0xc3, 0xc2, 0x81, 0x01],
            // After a valid item, and after a valid nested list.
            &[0xc3, 0x01, 0x81, 0x01],
            &[0xc4, 0xc1, 0x01, 0x81, 0x01],
            // A one-byte string and a one-byte list in the long form.
            &[0xc3, 0xb8, 0x01, 0xaa],
            &[0xc3, 0xf8, 0x01, 0x01],
            // A length with a leading zero.
            &[0xc2, 0xb8, 0x00],
            // Items that end past the list holding them.
            &[0xc1, 0x82],
            &[0xc2, 0xc2, 0x01],
            // The list itself in the long form.
            &[0xf8, 0x01, 0x01],
        ] {
            let record = record_with_raw_entry(b"list", value);
            assert!(record.verify_signature());
            assert!(
                NodeRecord::decode(&record.encode_to_vec()).is_err(),
                "{value:02x?}"
            );
        }
    }

    #[test]
    fn verify_signature_requires_the_v4_identity_scheme() {
        let without_endpoint = NodeRecordPairs::default();
        for pairs in [endpoint_pairs(), without_endpoint] {
            assert!(sign_unchecked(Some("v4"), pairs.clone()).verify_signature());
            for id in [Some("v5"), Some("V4"), Some(""), None] {
                assert!(
                    !sign_unchecked(id, pairs.clone()).verify_signature(),
                    "{id:?}"
                );
            }
        }
    }

    #[test]
    fn a_node_is_built_only_from_a_record_signed_under_v4() {
        let signed = sign_unchecked(Some("v4"), endpoint_pairs());
        let node = Node::from_enr(&signed).unwrap();
        assert_eq!(node.ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!((node.tcp_port, node.udp_port), (30303, 30303));
        assert_eq!(
            Node::from_enr_url(&signed.enr_url().unwrap()).unwrap(),
            node
        );

        let unsigned = NodeRecord::new(H512::zero(), signed.seq, signed.pairs().clone()).unwrap();
        let tampered =
            NodeRecord::new(signed.signature, signed.seq + 1, signed.pairs().clone()).unwrap();
        let other_key = NodeRecordPairs {
            secp256k1: sign_unchecked(Some("v4"), endpoint_pairs())
                .pairs()
                .secp256k1,
            ..signed.pairs().clone()
        };
        let signed_by_another = NodeRecord::new(signed.signature, signed.seq, other_key).unwrap();
        let other_scheme = sign_unchecked(Some("v5"), endpoint_pairs());
        for record in [unsigned, tampered, signed_by_another, other_scheme] {
            // Decoding stays structural: it does not look at the signature.
            assert_eq!(
                NodeRecord::decode(&record.encode_to_vec()).as_ref(),
                Ok(&record)
            );
            assert!(matches!(
                Node::from_enr(&record),
                Err(NodeError::SignatureError(_))
            ));
            assert!(matches!(
                Node::from_enr_url(&record.enr_url().unwrap()),
                Err(NodeError::SignatureError(_))
            ));
        }
    }

    #[test]
    fn from_enr_url_parses_records_of_every_base64_length() {
        let node = Node::from_enr_url(EIP_778_RECORD).unwrap();
        assert_eq!(
            node.udp_addr(),
            "127.0.0.1:30303".parse::<SocketAddr>().unwrap()
        );

        // The last base64 group of these encodes three, one and two bytes.
        let signer = test_signer();
        for (seq, remainder) in [(1, 0), (128, 1), (256, 2)] {
            let record = NodeRecord::from_pairs(seq, &signer, endpoint_pairs()).unwrap();
            assert_eq!(record.encode_to_vec().len() % 3, remainder);
            let node = Node::from_enr_url(&record.enr_url().unwrap()).unwrap();
            assert_eq!(node, Node::from_enr(&record).unwrap());
        }
    }

    #[test]
    fn decode_enr_base64_inverts_the_encoder() {
        let bytes: Vec<u8> = (0..=u8::MAX).collect();
        for length in 1..=bytes.len() {
            let text = ethrex_common::base64::encode(&bytes[..length]);
            let text = std::str::from_utf8(&text).unwrap();
            assert_eq!(decode_enr_base64(text).unwrap(), bytes[..length]);
        }
    }

    #[test]
    fn bundled_enr_bootnodes_parse() {
        for bootnodes in [
            include_str!("../../../cmd/ethrex/networks/mainnet/bootnodes.json"),
            include_str!("../../../cmd/ethrex/networks/sepolia/bootnodes.json"),
            include_str!("../../../cmd/ethrex/networks/hoodi/bootnodes.json"),
        ] {
            let urls: Vec<_> = bootnodes
                .split('"')
                .filter(|text| text.starts_with("enr:"))
                .collect();
            assert!(!urls.is_empty());
            for url in urls {
                assert!(Node::from_enr_url(url).is_ok(), "{url}");
            }
        }
    }

    /// Malformed input must come back as an error, never as a panic from slicing the string at
    /// a fixed offset, and never as a node read from a guess at the intended text.
    #[test]
    fn from_enr_url_rejects_malformed_text() {
        let valid = NodeRecord::from_pairs(1, &test_signer(), endpoint_pairs())
            .unwrap()
            .enr_url()
            .unwrap();
        assert!(Node::from_enr_url(&valid).is_ok());
        let text = valid.strip_prefix("enr:").unwrap();
        assert_eq!(text.len() % 4, 0);
        let with_remainder = |remainder: usize| &valid[..valid.len() - 4 + remainder];
        let cases = [
            String::new(),
            "e".to_string(),
            "enr".to_string(),
            "enr:".to_string(),
            "é".to_string(),
            "enré".to_string(),
            "enr:é".to_string(),
            format!("foo:{text}"),
            format!("ENR:{text}"),
            text.to_string(),
            // Padding, in and out of place.
            "enr:=".to_string(),
            format!("{valid}="),
            format!("{}=", with_remainder(3)),
            format!("{}==", with_remainder(2)),
            // The standard alphabet.
            EIP_778_RECORD.replace('_', "/"),
            EIP_778_RECORD.replace("enr:-", "enr:+"),
            // Whitespace and other characters outside the alphabet.
            format!("{valid} "),
            format!("{valid}\n"),
            format!("enr: {text}"),
            format!("enr:{}.{}", &text[..8], &text[9..]),
            format!("enr:{}\0{}", &text[..8], &text[9..]),
            format!("enr:{}é{}", &text[..8], &text[10..]),
            // No byte sequence encodes to these lengths.
            "enr:A".to_string(),
            with_remainder(1).to_string(),
            format!("{valid}A"),
            // Longer than any record.
            format!("enr:{}", "A".repeat(401)),
            format!("enr:{}", "A".repeat(100_000)),
            text_of(&signed_record_of_len(301)),
        ];
        for enr in cases {
            let result = Node::from_enr_url(&enr);
            assert!(
                matches!(result, Err(NodeError::ParseError(_))),
                "expected ParseError for {enr:?}, got {result:?}"
            );
        }

        // Valid base64 of something other than one record.
        for enr in [
            "enr:AAAA".to_string(),
            format!("enr:{}", "A".repeat(400)),
            format!("{valid}AAAA"),
            with_remainder(0).to_string(),
        ] {
            let result = Node::from_enr_url(&enr);
            assert!(
                matches!(result, Err(NodeError::RLPDecodeError(_))),
                "expected RLPDecodeError for {enr:?}, got {result:?}"
            );
        }
    }

    /// The bits of the last character that encode no byte must be zero: otherwise one record
    /// would have several text forms.
    #[test]
    fn from_enr_url_rejects_non_zero_trailing_bits() {
        let signer = test_signer();
        // `unused` bits of the last character encode nothing.
        for (seq, unused) in [(128, 4), (256, 2)] {
            let url = NodeRecord::from_pairs(seq, &signer, endpoint_pairs())
                .unwrap()
                .enr_url()
                .unwrap();
            let (rest, last) = url.split_at(url.len() - 1);
            let last = BASE64_URL_ALPHABET
                .iter()
                .position(|symbol| *symbol == last.as_bytes()[0])
                .unwrap();
            assert!(Node::from_enr_url(&url).is_ok());
            for trailing_bits in 1..1 << unused {
                let symbol = char::from(BASE64_URL_ALPHABET[last + trailing_bits]);
                let result = Node::from_enr_url(&format!("{rest}{symbol}"));
                assert!(
                    matches!(result, Err(NodeError::ParseError(_))),
                    "expected ParseError for trailing bits {trailing_bits:b}, got {result:?}"
                );
            }
        }
    }

    /// The bytes of a record of `pairs`, given as they go on the wire, signed by `signer` over
    /// exactly those bytes: built from the raw pairs, not from [`NodeRecordPairs`].
    fn wire_record(signer: &SecretKey, seq: u64, pairs: &[(Bytes, Bytes)]) -> Vec<u8> {
        let mut content = Vec::new();
        Encoder::new(&mut content)
            .encode_field(&seq)
            .encode_key_value_list::<Bytes>(&pairs.to_vec())
            .finish();
        let message = secp256k1::Message::from_digest(keccak_hash(&content));
        let signature = secp256k1::SECP256K1
            .sign_ecdsa(&message, signer)
            .serialize_compact();
        let mut record = Vec::new();
        Encoder::new(&mut record)
            .encode_field(&H512(signature))
            .encode_field(&seq)
            .encode_key_value_list::<Bytes>(&pairs.to_vec())
            .finish();
        record
    }

    /// The pairs of a v4 record of `signer` at 127.0.0.1:30303, with `extra` added, sorted.
    fn raw_pairs(signer: &SecretKey, extra: &[(&'static [u8], Vec<u8>)]) -> Vec<(Bytes, Bytes)> {
        let public_key = PublicKey::from_secret_key(secp256k1::SECP256K1, signer).serialize();
        let mut pairs: Vec<(Bytes, Bytes)> = vec![
            ("id".into(), "v4".to_string().encode_to_vec().into()),
            ("ip".into(), Ipv4Addr::LOCALHOST.encode_to_vec().into()),
            ("secp256k1".into(), H264(public_key).encode_to_vec().into()),
            ("udp".into(), 30303u16.encode_to_vec().into()),
        ];
        pairs.extend(
            extra
                .iter()
                .map(|(key, value)| (Bytes::from_static(key), Bytes::from(value.clone()))),
        );
        pairs.sort_by(|(left, _), (right, _)| left.cmp(right));
        pairs
    }

    /// An `eth` entry-value with an element after the fork id, which readers skip.
    fn extended_eth_entry(fork_id: &ForkId, extension: u64) -> Vec<u8> {
        let mut entry = Vec::new();
        Encoder::new(&mut entry)
            .encode_field(fork_id)
            .encode_field(&extension)
            .finish();
        entry
    }

    /// A record whose `eth` entry has elements after the fork id verifies over, and re-encodes
    /// to, the bytes it was signed with; changing those elements breaks the signature.
    #[test]
    fn an_extended_eth_entry_is_kept_as_signed() {
        let signer = test_signer();
        let fork_id = ForkId {
            fork_hash: ethrex_common::H32([0xfc, 0x64, 0xec, 0x04]),
            fork_next: 1_150_000,
        };
        let pairs = raw_pairs(&signer, &[(b"eth", extended_eth_entry(&fork_id, 7))]);
        let wire = wire_record(&signer, 3, &pairs);

        let record = NodeRecord::decode(&wire).unwrap();
        assert_eq!(record.get_fork_id(), Some(&fork_id));
        assert!(record.verify_signature());
        assert_eq!(record.encode_to_vec(), wire);
        assert!(Node::from_enr_url(&text_of_bytes(&wire)).is_ok());
        assert_eq!(record.enr_url().unwrap(), text_of_bytes(&wire));

        let mut tampered_pairs = pairs;
        for (key, value) in &mut tampered_pairs {
            if key.as_ref() == b"eth" {
                *value = extended_eth_entry(&fork_id, 8).into();
            }
        }
        // The signature of the original, over the changed entry.
        let mut tampered = NodeRecord::decode(&wire_record(&signer, 3, &tampered_pairs)).unwrap();
        tampered.signature = record.signature;
        assert_eq!(tampered.get_fork_id(), Some(&fork_id));
        assert!(!tampered.verify_signature());

        // A record that names another fork id no longer carries the entry it received.
        let other = ForkId {
            fork_next: 0,
            ..fork_id
        };
        let mut edited = record.pairs().clone();
        edited.eth = Some(other.clone());
        let entry = edited
            .encode_pairs()
            .into_iter()
            .find(|(key, _)| key.as_ref() == b"eth")
            .unwrap()
            .1;
        assert_eq!(entry.as_ref(), vec![other].encode_to_vec());
    }

    /// Every item of a record is held to canonical RLP, byte strings included, even in a record
    /// whose signature is valid, and whether it comes alone, in a discovery message or as text.
    #[test]
    fn a_record_with_a_non_canonical_item_is_refused_in_every_form() {
        use crate::{discv4::messages::ENRResponseMessage, discv5::messages::NodesMessage};

        // The record as it is, in a discv4 ENRResponse, in a discv5 NODES, which leaves out the
        // records it refuses, and as text.
        let decode_forms = |wire: &[u8]| -> [Result<NodeRecord, RLPDecodeError>; 4] {
            let mut response = Vec::new();
            Encoder::new(&mut response)
                .encode_field(&H256::zero())
                .encode_raw(wire)
                .finish();
            let nodes = nodes_response(&[wire]);
            [
                NodeRecord::decode(wire),
                ENRResponseMessage::decode(&response).map(|message| message.node_record),
                NodesMessage::decode(&nodes).and_then(|mut message| {
                    message.nodes.pop().ok_or(RLPDecodeError::MalformedData)
                }),
                record_from_enr_url(&text_of_bytes(wire)).map_err(|error| match error {
                    NodeError::RLPDecodeError(error) => error,
                    other => panic!("{other}"),
                }),
            ]
        };
        let signer = test_signer();
        for value in [
            // A single byte, and a two-byte string that is no integer because of its leading
            // zero but is a canonical string.
            [0x0a].as_slice(),
            &[0x82, 0x00, 0x0a],
            // A list with a string and a list in it.
            &[0xc5, 0x82, 0xab, 0xcd, 0xc1, 0x01],
        ] {
            let wire = wire_record(
                &signer,
                1,
                &raw_pairs(&signer, &[(b"quic", value.to_vec())]),
            );
            for decoded in decode_forms(&wire) {
                let decoded = decoded.unwrap();
                assert!(decoded.verify_signature(), "{value:02x?}");
                assert_eq!(decoded.encode_to_vec(), wire, "{value:02x?}");
            }
        }

        for value in [
            // A single byte below 0x80 wrapped in a string.
            [0x81, 0x0a].as_slice(),
            // A one-byte string in the long form.
            &[0xb8, 0x01, 0xaa],
            // The same, inside a list.
            &[0xc3, 0xb8, 0x01, 0xaa],
        ] {
            let wire = wire_record(
                &signer,
                1,
                &raw_pairs(&signer, &[(b"quic", value.to_vec())]),
            );
            for (form, decoded) in decode_forms(&wire).into_iter().enumerate() {
                assert!(decoded.is_err(), "form {form}, {value:02x?}");
            }
        }
    }

    /// A discv5 NODES response whose records are `records`, given as they go on the wire.
    fn nodes_response(records: &[&[u8]]) -> Vec<u8> {
        let mut list = Vec::new();
        Encoder::new(&mut list)
            .encode_raw(&records.concat())
            .finish();
        let mut nodes = Vec::new();
        Encoder::new(&mut nodes)
            .encode_field(&Bytes::from_static(&[1]))
            .encode_field(&1u64)
            .encode_raw(&list)
            .finish();
        nodes
    }

    /// A NODES response holds records other nodes signed: one that does not decode is left out
    /// and the others are kept.
    #[test]
    fn a_nodes_response_keeps_the_records_around_one_that_does_not_decode() {
        use crate::discv5::messages::NodesMessage;

        let signer = test_signer();
        let record = |seq| NodeRecord::from_pairs(seq, &signer, endpoint_pairs()).unwrap();
        let (first, last) = (record(1), record(2));
        let non_canonical = raw_pairs(&signer, &[(b"quic", vec![0x81, 0x0a])]);
        for refused in [
            wire_record(&signer, 3, &non_canonical),
            signed_record_of_len(301).encode_to_vec(),
            // An empty list and a string.
            vec![0xc0],
            vec![0x82, 0xab, 0xcd],
        ] {
            let response =
                nodes_response(&[&first.encode_to_vec(), &refused, &last.encode_to_vec()]);
            let decoded = NodesMessage::decode(&response).unwrap();
            assert_eq!(decoded.nodes, [first.clone(), last.clone()]);
        }

        // An item that runs past the end of the list leaves nothing to tell the records apart by.
        let cut_short = nodes_response(&[&first.encode_to_vec(), &[0xc2, 0x01]]);
        assert!(NodesMessage::decode(&cut_short).is_err());
    }

    /// An item of a NODES response is as long as its header declares, so a record whose header is
    /// not the canonical one for its length is left out like any other that does not decode, and
    /// the records around it are kept.
    #[test]
    fn a_nodes_response_keeps_the_records_around_one_with_a_non_canonical_header() {
        use crate::discv5::messages::NodesMessage;

        let signer = test_signer();
        let record = |seq| NodeRecord::from_pairs(seq, &signer, endpoint_pairs()).unwrap();
        let (first, last) = (record(1), record(2));
        let wire = record(3).encode_to_vec();
        // The record is a list of 56 to 255 bytes: `0xf8`, the length in a byte, the payload.
        let [0xf8, length, payload @ ..] = wire.as_slice() else {
            panic!("{wire:02x?}");
        };
        let with_header = |header: &[u8]| [header, payload].concat();
        for refused in [
            // Its length with leading zeros, in two bytes and in the eight there can be.
            with_header(&[0xf9, 0x00, *length]),
            with_header(&[0xff, 0, 0, 0, 0, 0, 0, 0, *length]),
            // The same for a string.
            with_header(&[0xb9, 0x00, *length]),
            // The long form for an empty list, for a short one and for a string.
            vec![0xf8, 0x00],
            vec![0xf8, 0x02, 0x01, 0x02],
            vec![0xb8, 0x01, 0xaa],
        ] {
            assert!(NodeRecord::decode(&refused).is_err(), "{refused:02x?}");
            let response =
                nodes_response(&[&first.encode_to_vec(), &refused, &last.encode_to_vec()]);
            let decoded = NodesMessage::decode(&response).unwrap();
            assert_eq!(
                decoded.nodes,
                [first.clone(), last.clone()],
                "{refused:02x?}"
            );
        }

        for cut_short in [
            // The payload ends after the list, by a byte and by more than can be counted.
            with_header(&[0xf9, 0x00, length.saturating_add(1)]),
            with_header(&[0xff; 9]),
            // The length does.
            vec![0xf9, 0x00],
        ] {
            let response = nodes_response(&[&first.encode_to_vec(), &cut_short]);
            assert!(NodesMessage::decode(&response).is_err(), "{cut_short:02x?}");
        }
    }

    /// `signature` with `s` replaced by the curve order minus `s`.
    fn with_high_s(signature: H512) -> H512 {
        let mut bytes = signature.0;
        let s = SecretKey::from_slice(&bytes[32..]).unwrap().negate();
        bytes[32..].copy_from_slice(&s.secret_bytes());
        H512(bytes)
    }

    /// Either value of `s` makes a valid signature, and a record keeps the one it carries.
    #[test]
    fn a_signature_verifies_with_either_s_value() {
        let low_s = NodeRecord::from_pairs(1, &test_signer(), endpoint_pairs()).unwrap();
        let high_s = NodeRecord::new(
            with_high_s(low_s.signature),
            low_s.seq,
            low_s.pairs().clone(),
        )
        .unwrap();
        assert_ne!(high_s.signature, low_s.signature);
        for record in [low_s, high_s] {
            assert!(record.verify_signature());
            let encoded = record.encode_to_vec();
            let decoded = NodeRecord::decode(&encoded).unwrap();
            assert_eq!(decoded.signature, record.signature);
            assert_eq!(decoded.encode_to_vec(), encoded);
            assert!(decoded.verify_signature());
            assert!(Node::from_enr_url(&record.enr_url().unwrap()).is_ok());
        }
    }

    /// No record is built, signed or published with a repeated key, a value that is not one
    /// canonical RLP item, or more than 300 bytes.
    #[test]
    fn records_that_no_peer_accepts_are_neither_built_nor_published() {
        let signer = test_signer();
        let record = NodeRecord::from_pairs(1, &signer, endpoint_pairs()).unwrap();
        let with_extra = |key: &'static [u8], value: &[u8]| {
            let mut pairs = endpoint_pairs();
            pairs
                .extra_fields
                .push((Bytes::from_static(key), Bytes::copy_from_slice(value)));
            pairs
        };
        let mut repeated = with_extra(b"zz", &[0x01]);
        repeated
            .extra_fields
            .push((Bytes::from_static(b"zz"), Bytes::from_static(&[0x02])));
        let oversized = signed_record_of_len(301).pairs().clone();
        let mut refused = vec![repeated, oversized];
        for value in [
            [].as_slice(),
            &[0x01, 0x02],
            &[0x82, 0x01],
            &[0xb8],
            &[0xb8, 0x02, 0xaa],
            &[0xc2, 0x01],
            &[0xc1, 0x01, 0x02],
            // A list whose last item runs past its end, directly and one list down.
            &[0xc1, 0x82],
            &[0xc2, 0xc2, 0x01],
            &[0xc3, 0xc2, 0xc1, 0x82],
            // Values that frame one item each, but whose header is not canonical, which no
            // decoder accepts: directly and inside a list.
            &[0x81, 0x0a],
            &[0xb8, 0x01, 0xaa],
            &[0xf8, 0x01, 0x01],
            &[0xc3, 0xf8, 0x01, 0x01],
        ] {
            refused.push(with_extra(b"zz", value));
        }
        // An `eth` entry whose element after the fork id is not canonical.
        let fork_id = ForkId {
            fork_hash: ethrex_common::H32([0xfc, 0x64, 0xec, 0x04]),
            fork_next: 1_150_000,
        };
        let mut eth_entry = Vec::new();
        Encoder::new(&mut eth_entry)
            .encode_field(&fork_id)
            .encode_raw(&[0x81, 0x0a])
            .finish();
        refused.push(NodeRecordPairs {
            eth: Some(fork_id),
            eth_entry: Some(eth_entry.into()),
            ..endpoint_pairs()
        });
        for pairs in refused {
            let invalid = |result: Result<NodeRecord, NodeError>| {
                matches!(result, Err(NodeError::InvalidFormat(_)))
            };
            assert!(
                invalid(NodeRecord::new(record.signature, 1, pairs.clone())),
                "{pairs:?}"
            );
            assert!(
                invalid(NodeRecord::from_pairs(1, &signer, pairs.clone())),
                "{pairs:?}"
            );
            let mut edited = record.clone();
            let edit = edited.edit(&signer, |current| *current = pairs.clone());
            assert!(
                matches!(edit, Err(NodeError::InvalidFormat(_))),
                "{pairs:?}"
            );
            assert_eq!(edited, record);
            let unchecked = NodeRecord::new_unchecked(record.signature, 1, pairs.clone());
            assert!(
                matches!(unchecked.enr_url(), Err(NodeError::InvalidFormat(_))),
                "{pairs:?}"
            );
        }

        // A record over the limit once its `seq` is set by hand is not published.
        let mut full = signed_record_of_len(300);
        assert!(full.enr_url().is_ok());
        full.seq = u64::MAX;
        assert!(full.encode_to_vec().len() > 300);
        assert!(matches!(full.enr_url(), Err(NodeError::InvalidFormat(_))));
    }

    /// Every record the node builds reads back from its text form as the same record, the same
    /// bytes its signature covers, and as the same node when it has an address.
    #[test]
    fn a_built_record_reads_back_from_its_text_form() {
        let signer = test_signer();
        let public_key =
            PublicKey::from_secret_key(secp256k1::SECP256K1, &signer).serialize_uncompressed();
        let public_key = H512::from_slice(&public_key[1..]);
        let fork_id = ForkId {
            fork_hash: ethrex_common::H32([0xfc, 0x64, 0xec, 0x04]),
            fork_next: 1_150_000,
        };
        let mut records = Vec::new();

        // From a node with an IPv4 or an IPv6 address, or with none yet.
        for ip in [
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        ] {
            let node = Node::new(ip, 30301, 30303, public_key);
            records.push(NodeRecord::from_node(&node, 1, &signer).unwrap());
        }

        // Every typed entry, the entries the setters write, and a list pushed as it is.
        let mut pairs = NodeRecordPairs {
            ip6: Some(Ipv6Addr::LOCALHOST),
            eth: Some(fork_id.clone()),
            snap: Some(vec![1, 2]),
            ..endpoint_pairs()
        };
        assert!(pairs.set_extra(b"opaque", vec![0xfd, 0xca]));
        assert!(pairs.set_extra_int(b"quic", 9001));
        assert!(pairs.set_extra_int(b"tcp6", 30304));
        assert!(pairs.set_extra_int(b"udp6", 0));
        let client = vec![Bytes::from_static(b"ethrex"), Bytes::from_static(b"1.0")];
        pairs
            .extra_fields
            .push((Bytes::from_static(b"client"), client.encode_to_vec().into()));
        let mut record = NodeRecord::from_pairs(7, &signer, pairs).unwrap();
        records.push(record.clone());
        let next_fork_id = ForkId {
            fork_next: 0,
            ..fork_id
        };
        record.set_fork_id(next_fork_id, &signer).unwrap();
        records.push(record);

        // A received record whose `eth` entry has an element after the fork id, signed again
        // with the entry kept, then edited.
        let received_pairs = raw_pairs(&signer, &[(b"eth", extended_eth_entry(&fork_id, 7))]);
        let received = NodeRecord::decode(&wire_record(&signer, 3, &received_pairs)).unwrap();
        let mut resigned = NodeRecord::from_pairs(4, &signer, received.pairs().clone()).unwrap();
        assert!(resigned.pairs().eth_entry.is_some());
        records.push(resigned.clone());
        resigned
            .edit(&signer, |pairs| pairs.udp_port = Some(30304))
            .unwrap();
        assert!(resigned.pairs().eth_entry.is_some());
        records.push(resigned);

        for record in records {
            let text = record.enr_url().unwrap();
            let read = record_from_enr_url(&text).unwrap();
            assert_eq!(read.encode_to_vec(), record.encode_to_vec(), "{text}");
            assert!(read.verify_signature(), "{text}");
            assert_eq!(read.enr_url().unwrap(), text);
            match Node::from_enr(&record) {
                Ok(node) => assert_eq!(Node::from_enr_url(&text).unwrap(), node),
                // EIP-778 allows a record without an address, which describes no endpoint.
                Err(_) => {
                    assert!(record.pairs().ip.is_none() && record.pairs().ip6.is_none());
                    assert!(matches!(
                        Node::from_enr_url(&text),
                        Err(NodeError::MissingField(_))
                    ));
                }
            }
        }
    }

    /// The lists of a value are walked without recursion: a value nested far deeper than a call
    /// stack could follow is refused, and does not overflow it.
    #[test]
    fn a_deeply_nested_value_is_checked_without_recursion() {
        // The innermost list's item runs past its end. Each list around it has a long-form
        // header, innermost first.
        let innermost = [0xc1, 0x82];
        let mut headers = Vec::new();
        let mut len = innermost.len();
        for _ in 0..100_000 {
            let len_bytes = len.to_be_bytes();
            let len_bytes = &len_bytes[len_bytes.iter().position(|&byte| byte != 0).unwrap()..];
            let mut header = vec![0xf7 + len_bytes.len() as u8];
            header.extend_from_slice(len_bytes);
            len += header.len();
            headers.push(header);
        }
        let mut value: Vec<u8> = headers.into_iter().rev().flatten().collect();
        value.extend_from_slice(&innermost);
        assert_eq!(value.len(), len);
        assert!(!frames_one_item(&value));
        let mut pairs = endpoint_pairs();
        pairs
            .extra_fields
            .push((Bytes::from_static(b"zz"), Bytes::from(value)));
        let signature = NodeRecord::from_pairs(1, &test_signer(), endpoint_pairs())
            .unwrap()
            .signature;
        assert!(matches!(
            NodeRecord::new(signature, 1, pairs),
            Err(NodeError::InvalidFormat(_))
        ));
    }

    /// A record whose `seq` is `u64::MAX` cannot be edited, and stays as it was.
    #[test]
    fn an_edit_at_the_largest_seq_leaves_the_record_unchanged() {
        let signer = test_signer();
        let mut record = NodeRecord::from_pairs(u64::MAX, &signer, endpoint_pairs()).unwrap();
        let original = record.clone();

        let result = record.edit(&signer, |pairs| pairs.udp_port = Some(30304));
        assert!(matches!(result, Err(NodeError::InvalidFormat(_))));
        assert_eq!(record, original);
        assert!(record.verify_signature());
    }

    /// A `tcp6` or `udp6` entry that is present but not a port fails the record, whichever
    /// addresses it has: no other port stands in for it, and a record without an address is not
    /// taken for one that only lacks it.
    #[test]
    fn a_malformed_ipv6_port_fails_the_record_whatever_its_address() {
        let addresses = [
            (None, Some(Ipv6Addr::LOCALHOST)),
            (Some(Ipv4Addr::LOCALHOST), Some(Ipv6Addr::LOCALHOST)),
            (Some(Ipv4Addr::LOCALHOST), None),
            (None, None),
        ];
        for (ip, ip6) in addresses {
            let record = |extra_fields: Vec<(Bytes, Bytes)>| {
                let pairs = NodeRecordPairs {
                    ip,
                    ip6,
                    tcp_port: Some(1),
                    udp_port: Some(2),
                    extra_fields,
                    ..Default::default()
                };
                let record = sign_unchecked(Some("v4"), pairs);
                // As a peer receives it: the entry is well formed, just not a port.
                assert_eq!(
                    NodeRecord::decode(&record.encode_to_vec()).as_ref(),
                    Ok(&record)
                );
                assert!(record.verify_signature());
                record
            };
            for key in [b"tcp6".as_slice(), b"udp6"] {
                for value in [
                    // More than 16 bits.
                    [0x83, 0x01, 0x00, 0x00].as_slice(),
                    // A list.
                    &[0xc1, 0x05],
                    // A port with a leading zero.
                    &[0x82, 0x00, 0x05],
                ] {
                    let value = Bytes::copy_from_slice(value);
                    let malformed = record(vec![(Bytes::copy_from_slice(key), value.clone())]);
                    assert!(
                        matches!(Node::from_enr(&malformed), Err(NodeError::ParseError(_))),
                        "{key:?} {value:02x?} {ip:?} {ip6:?}"
                    );
                }
            }

            let ports = |key: &'static [u8]| (Bytes::from_static(key), Bytes::from_static(&[5]));
            let well_formed = Node::from_enr(&record(vec![ports(b"tcp6"), ports(b"udp6")]));
            match (ip, ip6) {
                (None, None) => {
                    assert!(matches!(well_formed, Err(NodeError::MissingField(_))));
                }
                (None, Some(_)) => {
                    let node = well_formed.unwrap();
                    assert_eq!((node.tcp_port, node.udp_port), (5, 5));
                }
                (Some(_), _) => {
                    let node = well_formed.unwrap();
                    assert_eq!((node.tcp_port, node.udp_port), (1, 2));
                }
            }
        }
    }

    /// A record whose `tcp6` or `udp6` entry is not a port is neither built nor published: a
    /// peer reading its text form would fail it.
    #[test]
    fn a_record_with_a_malformed_ipv6_port_is_neither_built_nor_published() {
        let signer = test_signer();
        for key in [b"tcp6".as_slice(), b"udp6"] {
            let mut pairs = NodeRecordPairs {
                ip6: Some(Ipv6Addr::LOCALHOST),
                tcp_port: Some(1),
                udp_port: Some(2),
                ..Default::default()
            };
            // Three bytes in canonical RLP: more than a port's 16 bits.
            assert!(pairs.set_extra(key, vec![0x01, 0x00, 0x00]));
            assert!(
                NodeRecord::from_pairs(1, &signer, pairs.clone()).is_err(),
                "{key:?}"
            );
            let record = sign_unchecked(Some("v4"), pairs);
            assert!(Node::from_enr(&record).is_err(), "{key:?}");
            assert!(record.enr_url().is_err(), "{key:?}");
        }
    }

    /// An IPv6 endpoint takes `tcp6` and `udp6` where the record has them, and `tcp` and `udp`
    /// otherwise. An IPv4 endpoint ignores them.
    #[test]
    fn an_ipv6_endpoint_takes_the_ipv6_ports() {
        let signer = test_signer();
        let endpoint = |ip4: bool, ports: &[(&[u8], u16)]| {
            let mut pairs = NodeRecordPairs {
                ip: ip4.then_some(Ipv4Addr::LOCALHOST),
                ip6: Some(Ipv6Addr::LOCALHOST),
                ..Default::default()
            };
            for &(key, port) in ports {
                match key {
                    b"tcp" => pairs.tcp_port = Some(port),
                    b"udp" => pairs.udp_port = Some(port),
                    _ => assert!(pairs.set_extra_int(key, u64::from(port))),
                }
            }
            let record = NodeRecord::from_pairs(1, &signer, pairs).unwrap();
            let node = Node::from_enr(&record).unwrap();
            assert_eq!(
                Node::from_enr_url(&record.enr_url().unwrap()).unwrap(),
                node
            );
            (node.ip, node.tcp_port, node.udp_port)
        };
        let ip6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let ip4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let all: &[(&[u8], u16)] = &[(b"tcp", 1), (b"udp", 2), (b"tcp6", 3), (b"udp6", 4)];

        assert_eq!(endpoint(false, all), (ip6, 3, 4));
        assert_eq!(endpoint(false, &[(b"tcp", 1), (b"udp", 2)]), (ip6, 1, 2));
        assert_eq!(
            endpoint(false, &[(b"tcp", 1), (b"udp", 2), (b"udp6", 4)]),
            (ip6, 1, 4)
        );
        assert_eq!(
            endpoint(false, &[(b"tcp", 1), (b"udp", 2), (b"tcp6", 3)]),
            (ip6, 3, 2)
        );
        // With a single port, both take it.
        assert_eq!(endpoint(false, &[(b"tcp6", 3)]), (ip6, 3, 3));
        assert_eq!(endpoint(false, &[(b"udp", 2)]), (ip6, 2, 2));
        // A record with both addresses is reached over IPv4.
        assert_eq!(endpoint(true, all), (ip4, 1, 2));
    }
}
