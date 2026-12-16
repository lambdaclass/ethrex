//! One-shot EIP-1459 bootstrap for the signed Mainnet snap list.
//! Only traverse the ENR subtree. Delegated lists are outside this trust root.
use crate::{
    peer_table::{PeerTable, PeerTableServerProtocol as _},
    types::NodeRecord,
};
use data_encoding::{BASE32_NOPAD, BASE64URL_NOPAD};
use ethrex_blockchain::Blockchain;
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::decode::RLPDecode;
use futures::{StreamExt, stream};
use hickory_resolver::TokioResolver;
use rand::seq::SliceRandom;
use secp256k1::{Message, PublicKey, SECP256K1, ecdsa::Signature};
use std::sync::Arc;
use std::{collections::HashSet, time::Duration};
use tracing::{debug, info};

const DOMAIN: &str = "snap.mainnet.ethdisco.net.";
/// Secondary official `ethereum/discv4-dns-lists` Mainnet tree (same publisher key `KEY`),
/// filtered strictly to ENRs advertising `snap` so cold sync ramps past the ~1,000-node
/// `snap.` tree immediately to 120+ healthy snap peers.
const ALL_DOMAIN: &str = "all.mainnet.ethdisco.net.";
// ethereum/discv4-dns-lists publisher key, also pinned by geth in params/bootnodes.go.
const KEY: &str = "AKA3AM6LPBYEUDMVNU3BSVQJ5AD45Y7YPOHJLEF6W26QOE4VTUDPE";
const MAX_QUERIES: usize = 2_048;
const MAX_RECORDS: usize = 1_536;
const TOPUP_MAX_QUERIES: usize = 1_024;
const TOPUP_MAX_RECORDS: usize = 768;
const DNS_CONCURRENCY: usize = 64;
const TARGET_HEALTHY_SNAP_PEERS: usize = 144;
/// Fast-ramp healthy snap peer floor: while below this threshold with free slots, poll DNS
/// aggressively so a cold node reaches 120+ healthy snap peers within 2–3 minutes.
const FAST_RAMP_HEALTHY_SNAP_PEERS: usize = 120;
const FAST_TOPUP_INTERVAL: Duration = Duration::from_secs(5);
const TOPUP_INTERVAL: Duration = Duration::from_secs(20);
/// Reset the dedup set once we have walked the combined `snap.` + `all.` Mainnet snap lists (or
/// whenever a walk yields zero new identities) so discovery never stalls at `submitted=0`.
const SEEN_RESET_THRESHOLD: usize = 3_072;

fn should_reset_seen_identities(submitted: usize, total_seen: usize) -> bool {
    total_seen >= SEEN_RESET_THRESHOLD || (submitted == 0 && total_seen > 0)
}

fn topup_interval_for(healthy_snap_peers: usize, remaining_slots: usize) -> Duration {
    if remaining_slots > 0 && healthy_snap_peers < FAST_RAMP_HEALTHY_SNAP_PEERS {
        FAST_TOPUP_INTERVAL
    } else {
        TOPUP_INTERVAL
    }
}

fn valid_label(label: &str) -> bool {
    label.len() == 26 && BASE32_NOPAD.decode(label.as_bytes()).is_ok()
}

fn root_label<'a>(txt: &'a str, key: &str) -> Option<&'a str> {
    let (body, sig) = txt.split_once(" sig=")?;
    let sig = BASE64URL_NOPAD.decode(sig.as_bytes()).ok()?;
    let (compact, rec_id) = match sig.split_last() {
        Some((&rec_id, compact)) if compact.len() == 64 && rec_id <= 1 => (compact, rec_id),
        _ => return None,
    };
    let _ = rec_id;
    let key = PublicKey::from_slice(&BASE32_NOPAD.decode(key.as_bytes()).ok()?).ok()?;
    let message = Message::from_digest_slice(&keccak_hash(body.as_bytes())).ok()?;
    SECP256K1
        .verify_ecdsa(&message, &Signature::from_compact(compact).ok()?, &key)
        .ok()?;
    let (enrs, tail) = body.strip_prefix("enrtree-root:v1 e=")?.split_once(" l=")?;
    let (links, seq) = tail.split_once(" seq=")?;
    seq.parse::<u64>().ok()?;
    (valid_label(enrs) && valid_label(links)).then_some(enrs)
}

fn matches_label(label: &str, txt: &str) -> bool {
    let digest = keccak_hash(txt.as_bytes());
    let Some(prefix) = digest.get(..16) else {
        return false;
    };
    BASE32_NOPAD.encode(prefix) == label
}

fn candidate(txt: &str) -> Option<NodeRecord> {
    let bytes = BASE64URL_NOPAD
        .decode(txt.strip_prefix("enr:")?.as_bytes())
        .ok()?;
    if bytes.len() > 300 {
        return None;
    }
    let record = NodeRecord::decode(&bytes).ok()?;
    let pairs = record.pairs();
    let ip = pairs.ip?;
    let [a, b, c, _] = ip.octets();
    if a == 0
        || a >= 224
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_loopback()
        || ip.is_documentation()
        || (a == 100 && (64..=127).contains(&b))
        || (a == 198 && matches!(b, 18 | 19))
        || (a == 192 && b == 0 && c == 0)
        || pairs.tcp_port? == 0
        || pairs.udp_port == Some(0)
        || pairs.id.as_deref() != Some("v4")
        || pairs.eth.is_none()
        || !record.verify_signature()
    {
        return None;
    }
    Some(record)
}

async fn lookup(resolver: &TokioResolver, name: String) -> Vec<String> {
    let Ok(Ok(records)) =
        tokio::time::timeout(Duration::from_secs(2), resolver.txt_lookup(name)).await
    else {
        return Vec::new();
    };
    records
        .answers()
        .iter()
        .filter_map(|r| {
            let hickory_resolver::proto::rr::RData::TXT(txt) = &r.data else {
                return None;
            };
            String::from_utf8(txt.txt_data.concat()).ok()
        })
        .collect()
}

async fn walk(mut emit: impl FnMut(NodeRecord) -> bool) -> usize {
    walk_domain_bounded(
        DOMAIN,
        false,
        MAX_QUERIES,
        MAX_RECORDS,
        &mut HashSet::new(),
        &mut emit,
    )
    .await
}

async fn walk_domain_bounded(
    domain: &str,
    require_snap_enr: bool,
    max_queries: usize,
    max_records: usize,
    seen_identities: &mut HashSet<Option<ethrex_common::H256>>,
    emit: &mut impl FnMut(NodeRecord) -> bool,
) -> usize {
    if max_queries == 0 || max_records == 0 {
        return 0;
    }
    let Ok(builder) = TokioResolver::builder_tokio() else {
        return 0;
    };
    let Ok(resolver) = builder.build() else {
        return 0;
    };
    let roots = lookup(&resolver, domain.into()).await;
    let Some(root) = roots.iter().find_map(|s| root_label(s, KEY)) else {
        return 0;
    };
    let mut pending = vec![root.to_owned()];
    let mut seen = HashSet::from([root.to_owned()]);
    let mut count: usize = 0;
    let mut budget = max_queries;
    while !pending.is_empty() && budget > 0 {
        // Depth-first sampling reaches leaves even in large trees.
        let take = pending.len().min(DNS_CONCURRENCY).min(budget);
        let batch = pending.split_off(pending.len().saturating_sub(take));
        budget = budget.saturating_sub(take);
        let mut replies = stream::iter(batch)
            .map(|label| {
                let resolver = &resolver;
                async move {
                    lookup(resolver, format!("{label}.{domain}"))
                        .await
                        .into_iter()
                        .find(|txt| matches_label(&label, txt))
                }
            })
            .buffer_unordered(DNS_CONCURRENCY);
        while let Some(reply) = replies.next().await {
            let Some(txt) = reply else { continue };
            if let Some(list) = txt.strip_prefix("enrtree-branch:") {
                let mut children = list
                    .split(',')
                    .filter(|label| valid_label(label) && seen.insert((*label).to_owned()))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                children.shuffle(&mut rand::thread_rng());
                pending.extend(children);
            } else if let Some(record) = candidate(&txt) {
                if require_snap_enr && record.pairs().snap.is_none() {
                    continue;
                }
                let identity = record
                    .pairs()
                    .secp256k1
                    .map(|pk| ethrex_common::H256::from_slice(&keccak_hash(pk.as_bytes())));
                if seen_identities.insert(identity) {
                    count = count.saturating_add(1);
                    if !emit(record) || count >= max_records {
                        return count;
                    }
                }
            }
        }
    }
    count
}

async fn walk_bounded(
    max_queries: usize,
    max_records: usize,
    seen_identities: &mut HashSet<Option<ethrex_common::H256>>,
    emit: &mut impl FnMut(NodeRecord) -> bool,
) -> usize {
    let primary_queries = max_queries / 2;
    let primary = walk_domain_bounded(
        DOMAIN,
        false,
        primary_queries.max(1),
        max_records,
        seen_identities,
        emit,
    )
    .await;
    let remaining_records = max_records.saturating_sub(primary);
    if remaining_records == 0 {
        return primary;
    }
    let secondary_queries = max_queries.saturating_sub(primary_queries).max(1);
    let secondary = walk_domain_bounded(
        ALL_DOMAIN,
        true,
        secondary_queries,
        remaining_records,
        seen_identities,
        emit,
    )
    .await;
    primary.saturating_add(secondary)
}

#[allow(dead_code)]
pub(crate) async fn bootstrap(table: PeerTable) {
    let mut submitted: usize = 0;
    let task = walk(|record| {
        // Normal peer table admission verifies the ENR again and checks the fork.
        if table.new_contact_records(vec![record]).is_err() {
            return false;
        }
        submitted = submitted.saturating_add(1);
        true
    });
    if tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .is_err()
    {
        debug!("Snap DNS bootstrap reached its time budget");
    }
    info!(submitted, "Snap DNS bootstrap finished");
}

/// Runs an aggressive initial EIP-1459 snap DNS bootstrap and periodically tops up fresh
/// snap-capable ENRs while active snap sync is underway, capacity remains available, and
/// healthy eligible snap peers are below target.
pub(crate) async fn bootstrap_and_maintain(table: PeerTable, blockchain: Arc<Blockchain>) {
    let mut seen_identities = HashSet::new();
    let mut round: u32 = 0;

    loop {
        if blockchain.is_synced() {
            debug!("Node is synced; stopping snap DNS top-up");
            return;
        }

        let remaining_slots = table.remaining_peer_slots().await.unwrap_or(0);
        let diag = table.get_peer_diagnostics().await.unwrap_or_default();
        let healthy_snap_peers = diag
            .iter()
            .filter(|p| p.eligible && p.capabilities.iter().any(|c| c.starts_with("snap/")))
            .count();
        let total_capacity = diag.len().saturating_add(remaining_slots);
        let desired_healthy = TARGET_HEALTHY_SNAP_PEERS.min(total_capacity.saturating_mul(4) / 5);

        if round == 0 || (remaining_slots > 0 && healthy_snap_peers < desired_healthy) {
            let (max_queries, max_records, timeout_secs) = if round == 0 {
                (MAX_QUERIES, MAX_RECORDS, 30)
            } else {
                (TOPUP_MAX_QUERIES, TOPUP_MAX_RECORDS, 20)
            };

            let mut submitted = 0usize;
            {
                let mut emit = |record: NodeRecord| {
                    if table.new_contact_records(vec![record]).is_err() {
                        return false;
                    }
                    submitted = submitted.saturating_add(1);
                    true
                };
                let task = walk_bounded(max_queries, max_records, &mut seen_identities, &mut emit);
                if tokio::time::timeout(Duration::from_secs(timeout_secs), task)
                    .await
                    .is_err()
                {
                    debug!(round, "Snap DNS bootstrap round reached its time budget");
                }
            }

            // If the signed tree is fully exhausted (`submitted == 0` with previously seen
            // identities), clear `seen_identities`, re-prioritize eligible snap contacts in the
            // peer table, and run an immediate fresh walk so a starved node never stalls at
            // `submitted=0` (e.g. Mainnet's ~1,000-node tree below any higher cap).
            if submitted == 0 && !seen_identities.is_empty() {
                seen_identities.clear();
                let _ = table.requeue_snap_candidates();
                let mut emit = |record: NodeRecord| {
                    if table.new_contact_records(vec![record]).is_err() {
                        return false;
                    }
                    submitted = submitted.saturating_add(1);
                    true
                };
                let task = walk_bounded(max_queries, max_records, &mut seen_identities, &mut emit);
                if tokio::time::timeout(Duration::from_secs(timeout_secs), task)
                    .await
                    .is_err()
                {
                    debug!(round, "Snap DNS re-probe round reached its time budget");
                }
            } else if should_reset_seen_identities(submitted, seen_identities.len()) {
                seen_identities.clear();
                let _ = table.requeue_snap_candidates();
            }

            info!(
                round,
                submitted,
                healthy_snap_peers,
                remaining_slots,
                desired_healthy,
                total_seen = seen_identities.len(),
                "Snap DNS peer discovery round finished"
            );
            round = round.saturating_add(1);
        }

        tokio::time::sleep(topup_interval_for(healthy_snap_peers, remaining_slots)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticates_root_and_branch() {
        let signer = secp256k1::SecretKey::from_byte_array(&[42; 32]).unwrap();
        let key = BASE32_NOPAD.encode(&PublicKey::from_secret_key(SECP256K1, &signer).serialize());
        let branch = "enrtree-branch:2XS2367YHAXJFGLZHVAWLQD4ZY,H4FHT4B454P6UXFD7JCYQ5PWDY,MHTDO6TMUBRIA2XWG5LUDACK24";
        let body =
            "enrtree-root:v1 e=JWXYDBPXYWG6FX3GMDIBFA6CJ4 l=C7HRFPF3BLGF3YR4DY5KX3SMBE seq=1";
        let msg = Message::from_digest_slice(&keccak_hash(body.as_bytes())).unwrap();
        let (id, sig) = SECP256K1
            .sign_ecdsa_recoverable(&msg, &signer)
            .serialize_compact();
        let mut sig = sig.to_vec();
        sig.push(i32::from(id) as u8);
        let txt = format!("{body} sig={}", BASE64URL_NOPAD.encode(&sig));
        let label = root_label(&txt, &key).unwrap();
        assert!(matches_label(label, branch));
        assert!(!matches_label(label, &branch[..branch.len() - 1]));
        assert!(root_label(&txt, KEY).is_none());
        assert!(root_label(&txt.replace("seq=1", "seq=2"), &key).is_none());
        assert!(root_label("", &key).is_none());
        assert!(candidate("enr:AAAA").is_none());
    }

    #[test]
    fn seen_reset_and_fast_topup_cadence_prevent_peer_starvation() {
        // Exhausting a ~1,000-node tree (`submitted=0, total_seen=1000`) MUST reset immediately.
        assert!(should_reset_seen_identities(0, 1_000));
        assert!(should_reset_seen_identities(10, SEEN_RESET_THRESHOLD));
        assert!(!should_reset_seen_identities(10, 500));
        assert!(!should_reset_seen_identities(0, 0));

        // While starved (< FAST_RAMP_HEALTHY_SNAP_PEERS with open slots), top up every 10s.
        assert_eq!(topup_interval_for(10, 90), FAST_TOPUP_INTERVAL);
        assert_eq!(
            topup_interval_for(FAST_RAMP_HEALTHY_SNAP_PEERS - 1, 10),
            FAST_TOPUP_INTERVAL
        );
        // Once >= FAST_RAMP_HEALTHY_SNAP_PEERS or no remaining slots, revert to steady cadence.
        assert_eq!(
            topup_interval_for(FAST_RAMP_HEALTHY_SNAP_PEERS, 50),
            TOPUP_INTERVAL
        );
        assert_eq!(topup_interval_for(10, 0), TOPUP_INTERVAL);
    }

    #[tokio::test]
    #[ignore = "uses the system DNS resolver, never connects to peers"]
    async fn signed_mainnet_list() {
        let start = std::time::Instant::now();
        let n = walk(|_| true).await;
        eprintln!(
            "authenticated_records={n} elapsed_ms={}",
            start.elapsed().as_millis()
        );
        assert!(n > 0);
    }
}
