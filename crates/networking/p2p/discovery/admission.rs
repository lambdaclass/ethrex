//! Provenance-aware admission of discovered contacts.
//!
//! Every endpoint the node learns occupies capacity in the connection pool and,
//! possibly, a routing bucket. A discovery response is an unauthenticated claim about
//! *other* nodes, so who made the claim and from which network decides how much of
//! that capacity it may consume:
//!
//! - one referring node may keep at most [`MAX_POOL_PER_SENDER`] of its referrals in
//!   the pool,
//! - one source may account for at most [`MAX_POOL_PER_SOURCE_PREFIX`] entries,
//! - one advertised location for at most [`MAX_POOL_PER_ENDPOINT_PREFIX`] entries,
//! - and within a routing bucket (main and replacement lists together) one referrer
//!   may hold at most [`MAX_BUCKET_PER_SENDER`] and one location at most
//!   [`MAX_BUCKET_PER_PREFIX`] entries.
//!
//! Sources and locations are counted by [`DiversityKey`]: public addresses by network,
//! private and loopback ones by host address. Many hosts on one flat private network
//! therefore all fit, and no single host can fill a bucket or the pool with identities.
//! Private and loopback endpoints are in turn only learned from private or loopback
//! peers (see [`super::address::is_relay_permitted`]).

use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

use ethrex_common::H256;
use rustc_hash::FxHashMap;

use super::address::{
    DiscoveryEndpoint, DiversityKey, is_acceptable_endpoint_ip, is_relay_permitted,
};
use crate::peer_table::ENDPOINT_PROOF_TTL;
use crate::types::{Node, NodeError, NodeRecord};

/// Referrals from one node that may be resident in the connection pool at once.
pub const MAX_POOL_PER_SENDER: usize = 32;
/// Pool entries one source (a public network or a private host) may account for.
pub const MAX_POOL_PER_SOURCE_PREFIX: usize = 64;
/// Pool entries whose advertised endpoint lies at one public network or private host.
pub const MAX_POOL_PER_ENDPOINT_PREFIX: usize = 64;
/// Entries one referrer may hold in a single routing bucket, main and replacements.
pub const MAX_BUCKET_PER_SENDER: usize = 2;
/// Entries one public network or private host may hold in a single routing bucket, main
/// and replacements.
pub const MAX_BUCKET_PER_PREFIX: usize = 4;
/// How long an entry stays in the pool without a live endpoint proof.
pub const UNVERIFIED_POOL_TTL: Duration = Duration::from_secs(30 * 60);
/// Pool entries inspected when a full pool needs room for a new one.
pub(crate) const EVICTION_SAMPLE: usize = 32;

/// How a contact came to be known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactOrigin {
    /// A bootnode supplied by the operator.
    Configured,
    /// A record from the signed EIP-1459 DNS tree.
    Dns,
    /// The node itself: it pinged us, completed a handshake with us, or answered with
    /// its own record.
    Direct { sender: H256, source: IpAddr },
    /// Another node named it in a discovery response.
    Referral { sender: H256, source: IpAddr },
}

impl ContactOrigin {
    /// The origin of a contact learned from the datagram `sender` sent from `source`.
    pub(crate) fn direct(sender: H256, source: IpAddr) -> Self {
        Self::Direct {
            sender,
            source: source.to_canonical(),
        }
    }

    /// The origin of contacts `sender` named in a response sent from `source`.
    pub(crate) fn referral(sender: H256, source: IpAddr) -> Self {
        Self::Referral {
            sender,
            source: source.to_canonical(),
        }
    }

    /// Whether this origin is the operator's own configuration or its DNS tree.
    pub fn is_bootstrap(&self) -> bool {
        matches!(self, Self::Configured | Self::Dns)
    }

    /// The node that made the claim, for referral accounting.
    pub fn referrer(&self) -> Option<H256> {
        match self {
            Self::Referral { sender, .. } => Some(*sender),
            _ => None,
        }
    }

    /// The address the claim arrived from.
    pub fn source(&self) -> Option<IpAddr> {
        match self {
            Self::Direct { source, .. } | Self::Referral { source, .. } => Some(*source),
            _ => None,
        }
    }

    /// What the source of the claim counts against. The operator's own sources are not
    /// limited this way.
    pub fn source_key(&self) -> Option<DiversityKey> {
        self.source().map(DiversityKey::of)
    }

    /// Whether `node` may be introduced by a contact of this origin.
    ///
    /// A node that advertises a single transport is still admissible: without a UDP port
    /// it is only ever a connection candidate, and without a TCP port it only takes part
    /// in discovery.
    pub fn permits_node(&self, node: &Node) -> bool {
        if (node.udp_port == 0 && node.tcp_port == 0) || !is_acceptable_endpoint_ip(node.ip) {
            return false;
        }
        match self.source() {
            None => true,
            Some(source) => is_relay_permitted(source, node.ip),
        }
    }
}

/// A discovered node whose identity has been checked once, ready for admission.
///
/// Built only through the verifying constructors, so nothing unverified can reach the
/// admission path.
#[derive(Debug, Clone)]
pub struct VerifiedCandidate {
    node_id: H256,
    node: Node,
    record: Option<NodeRecord>,
}

impl VerifiedCandidate {
    /// A candidate from a signed record: requires the `v4` identity scheme, a valid
    /// signature, and an endpoint a [`Node`] can be built from. Endpointless records
    /// may be validly signed but cannot introduce a dial candidate.
    pub fn from_record(record: NodeRecord) -> Option<Self> {
        if !record.verify_v4_identity() {
            return None;
        }
        let node = Node::from_enr(&record).ok()?;
        Some(Self {
            node_id: node.node_id(),
            node,
            record: Some(record),
        })
    }

    /// A candidate from a record already verified by the caller as `node_id`'s own.
    ///
    /// A record that names no endpoint comes back as `Err(Some(record))`: it can still
    /// update what is known about the node, but cannot introduce it. Any other record
    /// without a usable endpoint comes back as `Err(None)`.
    pub(crate) fn from_verified_record(
        node_id: H256,
        record: NodeRecord,
    ) -> Result<Self, Option<Box<NodeRecord>>> {
        match Node::from_enr(&record) {
            Ok(node) if node.node_id() == node_id => Ok(Self {
                node_id,
                node,
                record: Some(record),
            }),
            Err(NodeError::MissingEndpoint(_)) => Err(Some(Box::new(record))),
            _ => Err(None),
        }
    }

    /// A candidate from a bare endpoint (discv4 Neighbors, bootnodes): requires a
    /// public key that is a valid secp256k1 point.
    pub fn from_node(node: Node) -> Option<Self> {
        let mut key = [4u8; 65];
        key.get_mut(1..)?
            .copy_from_slice(node.public_key.as_bytes());
        secp256k1::PublicKey::from_slice(&key).ok()?;
        Some(Self {
            node_id: node.node_id(),
            node,
            record: None,
        })
    }

    /// A candidate whose identity the test vouches for, so that filling a pool does not
    /// need thousands of key derivations.
    #[cfg(test)]
    pub(crate) fn assume_verified(node: Node) -> Self {
        Self {
            node_id: node.node_id(),
            node,
            record: None,
        }
    }

    pub fn node_id(&self) -> H256 {
        self.node_id
    }

    pub fn node(&self) -> &Node {
        &self.node
    }

    pub fn record(&self) -> Option<&NodeRecord> {
        self.record.as_ref()
    }

    pub fn endpoint(&self) -> DiscoveryEndpoint {
        DiscoveryEndpoint::of_node(&self.node)
    }

    pub(crate) fn into_parts(self) -> (H256, Node, Option<NodeRecord>) {
        (self.node_id, self.node, self.record)
    }
}

/// The record and endpoint the table retains for an admitted candidate. A stale
/// incoming record never replaces a newer retained one, so this is what lookups use.
#[derive(Debug, Clone)]
pub struct AdmittedContact {
    pub node_id: H256,
    pub node: Node,
}

/// One connection-pool entry: the endpoint to dial plus the provenance that bounds it.
///
/// The entry is the authority on the node. Its routing contact, which comes and goes with
/// bucket capacity, mirrors the record, filter verdict and exclusion held here.
#[derive(Debug, Clone)]
pub struct PoolEntry {
    pub node: Node,
    pub origin: ContactOrigin,
    /// The newest signed record known for the node. Only a record with a higher sequence
    /// number replaces it.
    pub record: Option<NodeRecord>,
    /// Whether [`Self::record`] made it through the consumer's filter, or `None` while
    /// there was none to filter.
    pub passes_filter: Option<bool>,
    /// Set once a connection showed the node to be useless to us. It must not be dialed.
    pub unwanted: bool,
    /// Whether the current endpoint is nothing more than a third party's unsigned claim:
    /// never signed by the node, proven, configured, or the source of a PING from the node
    /// itself. Only such an endpoint may follow a PING from elsewhere. Kept apart from
    /// [`Self::origin`], which keeps counting against the original referrer.
    pub endpoint_is_referral_claim: bool,
    /// When the current endpoint last proved reachable (a correlated PONG), if ever.
    pub validated_at: Option<Instant>,
    /// When the entry last became unverified: on insertion, when the operator's own
    /// sources listed it again, or when it left an endpoint that had been proven.
    pub unverified_since: Instant,
}

impl PoolEntry {
    pub fn new(node: Node, origin: ContactOrigin, now: Instant) -> Self {
        Self {
            node,
            origin,
            record: None,
            passes_filter: None,
            unwanted: false,
            endpoint_is_referral_claim: false,
            validated_at: None,
            unverified_since: now,
        }
    }

    pub fn endpoint(&self) -> DiscoveryEndpoint {
        DiscoveryEndpoint::of_node(&self.node)
    }

    /// Whether the current endpoint answered a PING within [`ENDPOINT_PROOF_TTL`].
    pub fn has_live_proof(&self, now: Instant) -> bool {
        self.validated_at
            .is_some_and(|at| now.saturating_duration_since(at) <= ENDPOINT_PROOF_TTL)
    }

    /// Whether the entry is protected from eviction by newcomers.
    pub fn is_protected(&self, now: Instant) -> bool {
        self.has_live_proof(now) || self.origin == ContactOrigin::Configured
    }

    /// How long the entry has gone without a live endpoint proof. Once a proof expires
    /// the count starts over, so a node that was reachable gets the full
    /// [`UNVERIFIED_POOL_TTL`] to prove itself again.
    pub fn unverified_for(&self, now: Instant) -> Duration {
        let since_unverified = now.saturating_duration_since(self.unverified_since);
        match self.validated_at {
            Some(at) => now
                .saturating_duration_since(at)
                .saturating_sub(ENDPOINT_PROOF_TTL)
                .min(since_unverified),
            None => since_unverified,
        }
    }

    /// Whether an unprotected entry has outlived [`UNVERIFIED_POOL_TTL`].
    pub fn is_expired(&self, now: Instant) -> bool {
        !self.is_protected(now) && self.unverified_for(now) >= UNVERIFIED_POOL_TTL
    }

    /// Moves the entry to `node`'s endpoint. `validated_at` is when that endpoint was
    /// last proven, if a proof carries over; losing one starts a new unverified period.
    pub fn move_endpoint(&mut self, node: Node, validated_at: Option<Instant>, now: Instant) {
        if self.validated_at.is_some() && validated_at.is_none() {
            self.unverified_since = now;
        }
        self.node = node;
        self.validated_at = validated_at;
    }
}

/// Resident pool entries per referrer, per source and per advertised location.
///
/// Every key maps to a non-zero count of live entries, so the maps never hold more
/// keys than the pool holds entries.
#[derive(Debug, Default, Clone)]
pub struct PoolCounters {
    by_sender: FxHashMap<H256, usize>,
    by_source: FxHashMap<DiversityKey, usize>,
    by_endpoint: FxHashMap<DiversityKey, usize>,
}

/// Why a candidate was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaRefusal {
    Sender,
    SourcePrefix,
    EndpointPrefix,
}

fn increment<K: std::hash::Hash + Eq>(map: &mut FxHashMap<K, usize>, key: K) {
    let count = map.entry(key).or_insert(0);
    *count = count.saturating_add(1);
}

fn decrement<K: std::hash::Hash + Eq>(map: &mut FxHashMap<K, usize>, key: &K) {
    if let Some(count) = map.get_mut(key) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            map.remove(key);
        }
    }
}

impl PoolCounters {
    pub fn sender_count(&self, sender: &H256) -> usize {
        self.by_sender.get(sender).copied().unwrap_or(0)
    }

    pub fn source_count(&self, key: &DiversityKey) -> usize {
        self.by_source.get(key).copied().unwrap_or(0)
    }

    pub fn endpoint_count(&self, key: &DiversityKey) -> usize {
        self.by_endpoint.get(key).copied().unwrap_or(0)
    }

    /// Number of distinct keys across all three indexes.
    #[cfg(test)]
    pub fn key_count(&self) -> usize {
        self.by_sender
            .len()
            .saturating_add(self.by_source.len())
            .saturating_add(self.by_endpoint.len())
    }

    /// Checks whether one more entry of `origin` at `endpoint` fits every quota.
    /// Bootstrap origins bypass the referral quotas but not endpoint diversity.
    pub fn check(
        &self,
        origin: &ContactOrigin,
        endpoint: &DiscoveryEndpoint,
    ) -> Result<(), QuotaRefusal> {
        if let Some(sender) = origin.referrer()
            && self.sender_count(&sender) >= MAX_POOL_PER_SENDER
        {
            return Err(QuotaRefusal::Sender);
        }
        if let Some(source) = origin.source_key()
            && self.source_count(&source) >= MAX_POOL_PER_SOURCE_PREFIX
        {
            return Err(QuotaRefusal::SourcePrefix);
        }
        self.check_endpoint(endpoint)
    }

    /// Checks whether `endpoint`'s location has room for one more entry.
    pub fn check_endpoint(&self, endpoint: &DiscoveryEndpoint) -> Result<(), QuotaRefusal> {
        if self.endpoint_count(&endpoint.diversity_key()) >= MAX_POOL_PER_ENDPOINT_PREFIX {
            return Err(QuotaRefusal::EndpointPrefix);
        }
        Ok(())
    }

    /// Accounts for a newly resident entry.
    pub fn add(&mut self, entry: &PoolEntry) {
        if let Some(sender) = entry.origin.referrer() {
            increment(&mut self.by_sender, sender);
        }
        if let Some(source) = entry.origin.source_key() {
            increment(&mut self.by_source, source);
        }
        increment(&mut self.by_endpoint, entry.endpoint().diversity_key());
    }

    /// Releases a departing entry.
    pub fn remove(&mut self, entry: &PoolEntry) {
        if let Some(sender) = entry.origin.referrer() {
            decrement(&mut self.by_sender, &sender);
        }
        if let Some(source) = entry.origin.source_key() {
            decrement(&mut self.by_source, &source);
        }
        decrement(&mut self.by_endpoint, &entry.endpoint().diversity_key());
    }

    /// Moves an entry's endpoint accounting from `old` to `new`.
    pub fn move_endpoint(&mut self, old: &DiscoveryEndpoint, new: &DiscoveryEndpoint) {
        decrement(&mut self.by_endpoint, &old.diversity_key());
        increment(&mut self.by_endpoint, new.diversity_key());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::H512;

    fn public_node(seed: u64, ip: &str) -> Node {
        Node::new(
            ip.parse().expect("valid address"),
            30303,
            30303,
            H512::from_low_u64_be(seed),
        )
    }

    #[test]
    fn referrals_cannot_point_public_peers_at_local_targets() {
        let origin = ContactOrigin::referral(H256::repeat_byte(1), "8.8.8.8".parse().unwrap());
        for target in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.0.1",
            "0.0.0.0",
            "224.0.0.1",
        ] {
            assert!(
                !origin.permits_node(&public_node(1, target)),
                "{target} must be refused"
            );
        }
        let mut node = public_node(1, "1.1.1.1");
        assert!(origin.permits_node(&node));
        node.udp_port = 0;
        assert!(origin.permits_node(&node), "TCP-only nodes can be dialed");
        node.tcp_port = 0;
        assert!(!origin.permits_node(&node), "no transport at all");
        node.udp_port = 30303;
        assert!(
            origin.permits_node(&node),
            "UDP-only nodes can be discovered"
        );
    }

    #[test]
    fn counters_track_live_entries_and_drop_empty_keys() {
        let mut counters = PoolCounters::default();
        let origin = ContactOrigin::referral(H256::repeat_byte(9), "8.8.8.8".parse().unwrap());
        let now = Instant::now();
        let entries: Vec<_> = (0..3u64)
            .map(|i| PoolEntry::new(public_node(i + 1, "1.1.1.1"), origin, now))
            .collect();
        for entry in &entries {
            counters.add(entry);
        }
        assert_eq!(counters.sender_count(&H256::repeat_byte(9)), 3);
        assert_eq!(counters.key_count(), 3);
        for entry in &entries {
            counters.remove(entry);
        }
        assert_eq!(counters.key_count(), 0, "zero-count keys must be removed");
    }

    #[test]
    fn a_flat_private_network_fits_and_one_private_host_does_not() {
        let now = Instant::now();
        for (subnet, host) in [("172.16.0", "172.16.0.5"), ("127.0.0", "127.0.0.1")] {
            let mut counters = PoolCounters::default();
            for i in 1..=200u64 {
                let ip = format!("{subnet}.{i}");
                let origin = ContactOrigin::direct(H256::from_low_u64_be(i), ip.parse().unwrap());
                let entry = PoolEntry::new(public_node(i, &ip), origin, now);
                assert_eq!(counters.check(&entry.origin, &entry.endpoint()), Ok(()));
                counters.add(&entry);
            }

            let mut counters = PoolCounters::default();
            let mut admitted = 0;
            for i in 1..=200u64 {
                let origin = ContactOrigin::direct(H256::from_low_u64_be(i), host.parse().unwrap());
                let entry = PoolEntry::new(public_node(i, host), origin, now);
                if counters.check(&entry.origin, &entry.endpoint()).is_ok() {
                    counters.add(&entry);
                    admitted += 1;
                }
            }
            assert_eq!(admitted, MAX_POOL_PER_SOURCE_PREFIX, "{host}");
        }
    }

    #[test]
    fn protection_follows_the_live_proof() {
        let now = Instant::now();
        let origin = ContactOrigin::direct(H256::repeat_byte(1), "8.8.8.8".parse().unwrap());
        let mut entry = PoolEntry::new(public_node(1, "8.8.8.8"), origin, now);
        assert!(!entry.is_protected(now));

        entry.validated_at = Some(now);
        assert!(entry.is_protected(now + ENDPOINT_PROOF_TTL));
        let expired = now + ENDPOINT_PROOF_TTL + Duration::from_secs(1);
        assert!(
            !entry.is_protected(expired),
            "a proof past its lifetime protects nothing"
        );
        assert!(
            !entry.is_expired(expired),
            "an entry whose proof just expired gets time to prove itself again"
        );
        assert!(entry.is_expired(now + ENDPOINT_PROOF_TTL + UNVERIFIED_POOL_TTL));

        // Leaving a proven endpoint starts a new unverified period; moving again while
        // unverified does not extend it.
        let moved_at = now + Duration::from_secs(60 * 60);
        entry.move_endpoint(public_node(1, "8.8.4.4"), None, moved_at);
        assert!(!entry.is_protected(moved_at));
        assert!(!entry.is_expired(moved_at + UNVERIFIED_POOL_TTL - Duration::from_secs(1)));
        entry.move_endpoint(
            public_node(1, "1.1.1.1"),
            None,
            moved_at + Duration::from_secs(60),
        );
        assert!(entry.is_expired(moved_at + UNVERIFIED_POOL_TTL));
    }

    #[test]
    fn neighbors_candidates_need_a_valid_curve_point() {
        let invalid = Node::new(
            "1.1.1.1".parse().unwrap(),
            30303,
            30303,
            H512::repeat_byte(0xff),
        );
        assert!(VerifiedCandidate::from_node(invalid).is_none());
        let signer = secp256k1::SecretKey::from_slice(&[7u8; 32]).unwrap();
        let valid = Node::new(
            "1.1.1.1".parse().unwrap(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        );
        assert!(VerifiedCandidate::from_node(valid).is_some());
    }
}
