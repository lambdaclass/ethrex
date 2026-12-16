//! Canonical discovery addresses.
//!
//! One implementation of endpoint identity, network prefixes and address scope is
//! shared by response correlation, external-address voting and contact admission, so
//! the three can never disagree about whether two addresses are "the same" or about
//! what an address may be used for.
//!
//! Every address is canonicalized with [`IpAddr::to_canonical`] first: an
//! IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) is the IPv4 address it maps. No other
//! IPv6 form acquires IPv4 semantics: IPv4-compatible (`::a.b.c.d`) and NAT64
//! (`64:ff9b::/96`) addresses stay IPv6.
//!
//! Scope classification follows the IANA special-purpose address registries
//! (<https://www.iana.org/assignments/iana-ipv4-special-registry/> and
//! <https://www.iana.org/assignments/iana-ipv6-special-registry/>) explicitly, rather
//! than `IpAddr::is_global`, whose definition is not stable. Registry blocks nest, so
//! the most specific matching block decides.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::types::Node;

/// Leading bits of an IPv4 address that identify its network for diversity purposes.
pub const IPV4_PREFIX_BITS: usize = 24;
/// Leading bits of an IPv6 address that identify its network for diversity purposes.
pub const IPV6_PREFIX_BITS: usize = 48;

const IPV4_PREFIX_BYTES: usize = IPV4_PREFIX_BITS / 8;
const IPV6_PREFIX_BYTES: usize = IPV6_PREFIX_BITS / 8;

/// The network an address belongs to: its IPv4 `/24` or IPv6 `/48`.
///
/// Many addresses in one prefix are usually one operator, so prefixes rather than
/// addresses or identities are what external-address votes and admission quotas count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NetworkPrefix {
    V4([u8; IPV4_PREFIX_BYTES]),
    V6([u8; IPV6_PREFIX_BYTES]),
}

impl NetworkPrefix {
    /// The prefix of `ip`, after canonicalization.
    #[allow(clippy::indexing_slicing)]
    pub fn of(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V4(v4) => {
                let octets = v4.octets();
                let mut prefix = [0u8; IPV4_PREFIX_BYTES];
                prefix.copy_from_slice(&octets[..IPV4_PREFIX_BYTES]);
                NetworkPrefix::V4(prefix)
            }
            IpAddr::V6(v6) => {
                let octets = v6.octets();
                let mut prefix = [0u8; IPV6_PREFIX_BYTES];
                prefix.copy_from_slice(&octets[..IPV6_PREFIX_BYTES]);
                NetworkPrefix::V6(prefix)
            }
        }
    }
}

/// A canonical UDP endpoint: the address a request was sent to, or the address a
/// datagram came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiscoveryEndpoint {
    pub ip: IpAddr,
    pub port: u16,
}

impl DiscoveryEndpoint {
    pub fn new(ip: IpAddr, port: u16) -> Self {
        Self {
            ip: ip.to_canonical(),
            port,
        }
    }

    pub fn from_socket(addr: SocketAddr) -> Self {
        Self::new(addr.ip(), addr.port())
    }

    /// The UDP endpoint discovery packets for `node` are sent to.
    pub fn of_node(node: &Node) -> Self {
        Self::new(node.ip, node.udp_port)
    }

    /// What the endpoint counts against under the diversity quotas.
    pub fn diversity_key(&self) -> DiversityKey {
        DiversityKey::of(self.ip)
    }

    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.ip, self.port)
    }
}

/// What an address counts against under the diversity quotas.
///
/// On the public internet one operator usually holds a whole prefix, so the prefix is
/// counted. On a LAN every host legitimately shares one prefix, so each host address is
/// counted instead: many hosts fit, while one host gains nothing from many identities.
/// The same holds for loopback, where every local node shares the host address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiversityKey {
    Network(NetworkPrefix),
    Host(IpAddr),
}

impl DiversityKey {
    pub fn of(ip: IpAddr) -> Self {
        let ip = ip.to_canonical();
        if is_public_ip(ip) {
            DiversityKey::Network(NetworkPrefix::of(ip))
        } else {
            DiversityKey::Host(ip)
        }
    }
}

/// What an address can be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressScope {
    /// A globally reachable unicast address.
    Public,
    /// A host on a private network: RFC 1918 or an IPv6 unique-local address. The only
    /// non-loopback scope that may exchange private endpoints.
    PrivateLan,
    /// The local host.
    Loopback,
    /// Anything else the registries set apart, never a discovery endpoint: unspecified,
    /// link-local, multicast, carrier-grade NAT, documentation, benchmarking, discard,
    /// translation and transition prefixes, and reserved space.
    SpecialUnusable,
}

impl AddressScope {
    pub fn of(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V4(v4) => ipv4_scope(v4),
            IpAddr::V6(v6) => ipv6_scope(v6),
        }
    }
}

/// Whether `ip` is a globally reachable unicast address, the only kind that may vote
/// on, or be predicted as, this node's external address.
pub fn is_public_ip(ip: IpAddr) -> bool {
    AddressScope::of(ip) == AddressScope::Public
}

/// Whether `ip` may be a discovery endpoint at all, whatever its provenance.
pub fn is_acceptable_endpoint_ip(ip: IpAddr) -> bool {
    AddressScope::of(ip) != AddressScope::SpecialUnusable
}

/// Whether a peer whose datagrams come from `source` may introduce `target` as a
/// dialable discovery endpoint.
///
/// A public peer can only point us at public addresses: otherwise any internet host
/// could make the node probe its own loopback or LAN. A private deployment learns
/// private endpoints from private peers, and loopback endpoints only ever come from
/// loopback peers. Special-purpose space has no part in discovery on either side.
pub fn is_relay_permitted(source: IpAddr, target: IpAddr) -> bool {
    use AddressScope::{Loopback, PrivateLan, Public, SpecialUnusable};
    match (AddressScope::of(source), AddressScope::of(target)) {
        (SpecialUnusable, _) | (_, SpecialUnusable) => false,
        (_, Public) => true,
        (PrivateLan | Loopback, PrivateLan) => true,
        (Loopback, Loopback) => true,
        (Public, PrivateLan | Loopback) | (PrivateLan, Loopback) => false,
    }
}

/// Whether two addresses belong to the same canonical family.
pub fn same_family(a: IpAddr, b: IpAddr) -> bool {
    a.to_canonical().is_ipv4() == b.to_canonical().is_ipv4()
}

/// The IPv4 scope of `ip`: that of the most specific registry block containing it, public
/// when none does. A block's exceptions come before it.
fn ipv4_scope(ip: Ipv4Addr) -> AddressScope {
    use AddressScope::{Loopback, PrivateLan, Public, SpecialUnusable};
    match ip.octets() {
        [10, ..] | [172, 16..=31, ..] | [192, 168, ..] => PrivateLan,
        [127, ..] => Loopback,
        // Port Control Protocol and TURN anycast, inside the IETF protocol assignments.
        [192, 0, 0, 9 | 10] => Public,
        [0, ..]                    // "this network"
        | [100, 64..=127, ..]      // shared address space (carrier-grade NAT)
        | [169, 254, ..]           // link-local
        | [192, 0, 0, _]           // IETF protocol assignments
        | [192, 0, 2, _]           // documentation (TEST-NET-1)
        | [192, 88, 99, _]         // deprecated 6to4 relay anycast
        | [198, 18..=19, ..]       // benchmarking
        | [198, 51, 100, _]        // documentation (TEST-NET-2)
        | [203, 0, 113, _]         // documentation (TEST-NET-3)
        | [224..=255, ..] => SpecialUnusable, // multicast, reserved, limited broadcast
        _ => Public,
    }
}

/// The IPv6 scope of `ip`: that of the most specific registry block containing it. A
/// block's exceptions come before it.
///
/// Only `2000::/3` is allocated for global unicast. Outside it, unique-local and the
/// loopback address are the only usable blocks: unspecified, IPv4-compatible,
/// discard-only, translation (`64:ff9b::/96`, `64:ff9b:1::/48`), SRv6, link-local,
/// multicast and unassigned space are not. Translation prefixes stay out even where the
/// registry calls them reachable: they name an IPv4 destination that would escape the
/// IPv4 rules.
fn ipv6_scope(ip: Ipv6Addr) -> AddressScope {
    use AddressScope::{Loopback, PrivateLan, Public, SpecialUnusable};
    match ip.segments() {
        [0, 0, 0, 0, 0, 0, 0, 1] => Loopback,
        [0xfc00..=0xfdff, ..] => PrivateLan, // unique-local
        // Inside the IETF protocol assignments (2001::/23): Port Control Protocol, TURN
        // and DNS-SD anycast, AMT, AS112-v6, ORCHIDv2 and drone remote ID tags.
        [0x2001, 1, 0, 0, 0, 0, 0, 1..=3]
        | [0x2001, 3, ..]
        | [0x2001, 4, 0x112, ..]
        | [0x2001, 0x20..=0x3f, ..] => Public,
        [0x2001, 0..=0x1ff, ..]     // IETF protocol assignments
        | [0x2001, 0xdb8, ..]       // documentation
        | [0x2002, ..]              // 6to4
        | [0x3fff, 0..=0xfff, ..] => SpecialUnusable, // documentation
        [0x2000..=0x3fff, ..] => Public,
        _ => SpecialUnusable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("valid address literal")
    }

    #[test]
    fn mapped_ipv4_is_the_ipv4_address() {
        let v4 = ip("8.8.8.1");
        let mapped = ip("::ffff:8.8.8.1");
        assert_eq!(
            DiscoveryEndpoint::new(v4, 30303),
            DiscoveryEndpoint::new(mapped, 30303)
        );
        assert_eq!(NetworkPrefix::of(v4), NetworkPrefix::of(mapped));
        assert_eq!(AddressScope::of(mapped), AddressScope::Public);
    }

    #[test]
    fn ipv4_prefix_is_a_slash_24() {
        assert_eq!(
            NetworkPrefix::of(ip("8.8.8.1")),
            NetworkPrefix::of(ip("8.8.8.254"))
        );
        assert_ne!(
            NetworkPrefix::of(ip("8.8.8.255")),
            NetworkPrefix::of(ip("8.8.9.0"))
        );
    }

    #[test]
    fn ipv6_prefix_is_a_slash_48() {
        assert_eq!(
            NetworkPrefix::of(ip("2a01:4f8:1:0::1")),
            NetworkPrefix::of(ip("2a01:4f8:1:ffff:ffff::9"))
        );
        assert_ne!(
            NetworkPrefix::of(ip("2a01:4f8:1::1")),
            NetworkPrefix::of(ip("2a01:4f8:2::1"))
        );
    }

    #[test]
    fn compatible_and_nat64_addresses_stay_ipv6() {
        for literal in ["::8.8.8.1", "64:ff9b::808:801"] {
            let prefix = NetworkPrefix::of(ip(literal));
            assert!(
                matches!(prefix, NetworkPrefix::V6(_)),
                "{literal} must not acquire IPv4 semantics"
            );
            assert_ne!(prefix, NetworkPrefix::of(ip("8.8.8.1")));
            assert!(!is_public_ip(ip(literal)), "{literal} is not public");
        }
    }

    #[test]
    fn endpoint_keeps_the_port_and_prefix_ignores_it() {
        let a = DiscoveryEndpoint::new(ip("8.8.8.1"), 30303);
        let b = DiscoveryEndpoint::new(ip("8.8.8.1"), 30304);
        assert_ne!(a, b);
        assert_eq!(a.diversity_key(), b.diversity_key());
    }

    fn assert_scope(scope: AddressScope, literals: &[&str]) {
        for literal in literals {
            assert_eq!(AddressScope::of(ip(literal)), scope, "{literal}");
        }
    }

    /// One address inside each row of the IPv4 registry, at the edges of the blocks that
    /// surround an exception, plus ordinary public neighbours.
    #[test]
    fn every_ipv4_registry_block_has_its_scope() {
        assert_scope(
            AddressScope::PrivateLan,
            &[
                "10.0.0.0",
                "10.255.255.255",
                "172.16.0.0",
                "172.31.255.255",
                "192.168.0.0",
                "192.168.255.255",
            ],
        );
        assert_scope(AddressScope::Loopback, &["127.0.0.1", "127.255.255.254"]);
        assert_scope(
            AddressScope::SpecialUnusable,
            &[
                "0.0.0.0",
                "0.255.255.255",
                "100.64.0.0",
                "100.127.255.255",
                "169.254.1.1",
                "192.0.0.0",
                "192.0.0.8",
                "192.0.0.11",
                "192.0.0.170",
                "192.0.0.171",
                "192.0.0.255",
                "192.0.2.1",
                "192.88.99.1",
                "192.88.99.2",
                "198.18.0.0",
                "198.19.255.255",
                "198.51.100.1",
                "203.0.113.1",
                "224.0.0.1",
                "239.255.255.255",
                "240.0.0.1",
                "255.255.255.255",
            ],
        );
        assert_scope(
            AddressScope::Public,
            &[
                "192.0.0.9",
                "192.0.0.10",
                "192.31.196.1",
                "192.52.193.1",
                "192.175.48.1",
                "1.1.1.1",
                "8.8.8.8",
                "9.255.255.255",
                "11.0.0.0",
                "100.63.255.255",
                "100.128.0.0",
                "172.15.255.255",
                "172.32.0.0",
                "192.0.1.0",
                "198.20.0.0",
            ],
        );
    }

    #[test]
    fn subnet_edge_addresses_are_not_blanket_rejected() {
        // Directed broadcast depends on an interface mask that discovery cannot know.
        assert!(is_public_ip(ip("8.8.8.0")));
        assert!(is_public_ip(ip("8.8.8.255")));
    }

    /// One address inside each row of the IPv6 registry, at the edges of the blocks that
    /// surround an exception, plus ordinary public addresses.
    #[test]
    fn every_ipv6_registry_block_has_its_scope() {
        assert_scope(AddressScope::PrivateLan, &["fc00::1", "fd12:3456::1"]);
        assert_scope(AddressScope::Loopback, &["::1"]);
        assert_scope(
            AddressScope::SpecialUnusable,
            &[
                "::",
                "::8.8.8.8",
                "64:ff9b::808:808",
                "64:ff9b:1::1",
                "100::1",
                "100:0:0:1::1",
                "2001::1",
                "2001:1::",
                "2001:1::4",
                "2001:2::1",
                "2001:4::1",
                "2001:4:111:ffff::1",
                "2001:4:113::1",
                "2001:10::1",
                "2001:1ff:ffff::1",
                "2001:db8::1",
                "2002:808:808::1",
                "3fff::1",
                "3fff:fff::1",
                "4000::1",
                "5f00::1",
                "fe80::1",
                "fec0::1",
                "ff02::1",
            ],
        );
        assert_scope(
            AddressScope::Public,
            &[
                "2001:1::1",
                "2001:1::2",
                "2001:1::3",
                "2001:3::1",
                "2001:4:112::1",
                "2001:20::1",
                "2001:2f:ffff::1",
                "2001:30::1",
                "2001:200::1",
                "2620:4f:8000::1",
                "2a01:4f8::1",
                "2606:4700:4700::1111",
                "2400:cb00::1",
                "3fff:1000::1",
            ],
        );
    }

    #[test]
    fn private_hosts_are_counted_one_by_one_and_public_ones_by_network() {
        let key = |literal| DiversityKey::of(ip(literal));
        assert_eq!(key("8.8.8.1"), key("8.8.8.254"));
        assert_eq!(key("2a01:4f8:1::1"), key("2a01:4f8:1:ffff::9"));
        for (one, another) in [
            ("10.0.0.1", "10.0.0.2"),
            ("192.168.1.1", "192.168.1.2"),
            ("fd00::1", "fd00::2"),
            ("127.0.0.1", "127.0.0.2"),
        ] {
            assert_ne!(key(one), key(another));
        }
        assert_eq!(key("10.0.0.1"), key("::ffff:10.0.0.1"));
    }

    #[test]
    fn relay_policy_keeps_public_peers_away_from_local_targets() {
        let public = ip("8.8.8.8");
        let private = ip("10.0.0.1");
        let loopback = ip("127.0.0.1");
        let link_local = ip("169.254.1.1");
        assert!(is_relay_permitted(public, ip("1.1.1.1")));
        assert!(!is_relay_permitted(public, private));
        assert!(!is_relay_permitted(public, loopback));
        assert!(!is_relay_permitted(public, link_local));
        assert!(is_relay_permitted(private, ip("10.0.0.2")));
        assert!(is_relay_permitted(private, public));
        assert!(!is_relay_permitted(private, loopback));
        assert!(is_relay_permitted(loopback, ip("127.0.0.2")));
        assert!(!is_relay_permitted(loopback, link_local));
    }

    #[test]
    fn special_purpose_space_never_gets_private_network_privileges() {
        for special in [
            "100.64.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "203.0.113.1",
            "240.0.0.1",
            "64:ff9b::a00:1",
            "100::1",
            "2001:db8::1",
            "4000::1",
        ] {
            let special = ip(special);
            assert!(!is_acceptable_endpoint_ip(special), "{special}");
            for other in ["10.0.0.1", "127.0.0.1", "8.8.8.8", "fd00::1"] {
                assert!(
                    !is_relay_permitted(special, ip(other)),
                    "{special} must not introduce {other}"
                );
                assert!(
                    !is_relay_permitted(ip(other), special),
                    "{other} must not introduce {special}"
                );
            }
        }
    }
}
