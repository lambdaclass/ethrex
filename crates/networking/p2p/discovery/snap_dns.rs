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
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};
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

fn root_label<'a>(txt: &'a str, key: &str) -> Option<(&'a str, u64)> {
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
    let seq = seq.parse::<u64>().ok()?;
    (valid_label(enrs) && valid_label(links)).then_some((enrs, seq))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WalkResult {
    submitted: usize,
    queries_used: usize,
    stopped_by_caller: bool,
}

#[derive(Debug, Default)]
struct DnsWalkState {
    /// Highest accepted ENR sequence per verified secp256k1 identity so newer ENRs from a
    /// secondary tree or later round (e.g. advertising `snap` or updated IP/port) always reach
    /// `PeerTable` rather than being masked by an older record.
    seen_identities: HashMap<ethrex_common::H256, u64>,
    /// Independent highest authenticated EIP-1459 root sequence per domain (persisted across
    /// identity dedup resets to enforce rollback protection on both `DOMAIN` and `ALL_DOMAIN`).
    highest_root_seq: [u64; 2],
}

impl DnsWalkState {
    fn accept_root_seq(&mut self, domain_idx: usize, seq: u64) -> bool {
        let Some(slot) = self.highest_root_seq.get_mut(domain_idx) else {
            return false;
        };
        if seq < *slot {
            return false;
        }
        *slot = seq;
        true
    }

    fn should_emit_record(&mut self, identity: ethrex_common::H256, seq: u64) -> bool {
        match self.seen_identities.get_mut(&identity) {
            Some(prev_seq) if seq <= *prev_seq => false,
            Some(prev_seq) => {
                *prev_seq = seq;
                true
            }
            None => {
                self.seen_identities.insert(identity, seq);
                true
            }
        }
    }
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

async fn lookup_before(resolver: &TokioResolver, name: String, deadline: Instant) -> Vec<String> {
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Vec::new();
    };
    let timeout = Duration::from_secs(2).min(remaining);
    if timeout.is_zero() {
        return Vec::new();
    }
    let Ok(Ok(records)) = tokio::time::timeout(timeout, resolver.txt_lookup(name)).await else {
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
    let mut state = DnsWalkState::default();
    let now = Instant::now();
    let deadline = now.checked_add(Duration::from_secs(30)).unwrap_or(now);
    walk_domain_bounded(
        DOMAIN,
        0,
        false,
        MAX_QUERIES,
        MAX_RECORDS,
        deadline,
        &mut state,
        &mut emit,
    )
    .await
    .submitted
}

#[allow(clippy::too_many_arguments)]
async fn walk_domain_bounded(
    domain: &str,
    domain_idx: usize,
    require_snap_enr: bool,
    max_queries: usize,
    max_records: usize,
    deadline: Instant,
    state: &mut DnsWalkState,
    emit: &mut impl FnMut(NodeRecord) -> bool,
) -> WalkResult {
    // Root TXT lookup consumes 1 query from `max_queries` so total logical lookups never exceed
    // the caller's exact budget.
    if max_queries == 0 || max_records == 0 || Instant::now() >= deadline {
        return WalkResult::default();
    }
    let Ok(builder) = TokioResolver::builder_tokio() else {
        return WalkResult::default();
    };
    let Ok(resolver) = builder.build() else {
        return WalkResult::default();
    };
    let roots = lookup_before(&resolver, domain.into(), deadline).await;
    let mut queries_used: usize = 1;
    let mut budget = max_queries.saturating_sub(1);
    let Some((root, root_seq)) = roots.iter().find_map(|s| root_label(s, KEY)) else {
        return WalkResult {
            submitted: 0,
            queries_used,
            stopped_by_caller: false,
        };
    };
    if !state.accept_root_seq(domain_idx, root_seq) {
        debug!(domain, root_seq, "Rejected rolled-back EIP-1459 DNS root");
        return WalkResult {
            submitted: 0,
            queries_used,
            stopped_by_caller: false,
        };
    }
    let mut pending = vec![root.to_owned()];
    let mut seen = HashSet::from([root.to_owned()]);
    let mut count: usize = 0;
    while !pending.is_empty() && budget > 0 && Instant::now() < deadline {
        // Depth-first sampling reaches leaves even in large trees.
        let take = pending.len().min(DNS_CONCURRENCY).min(budget);
        let batch = pending.split_off(pending.len().saturating_sub(take));
        budget = budget.saturating_sub(take);
        queries_used = queries_used.saturating_add(take);
        let mut replies = stream::iter(batch)
            .map(|label| {
                let resolver = &resolver;
                async move {
                    lookup_before(resolver, format!("{label}.{domain}"), deadline)
                        .await
                        .into_iter()
                        .find(|txt| matches_label(&label, txt))
                }
            })
            .buffer_unordered(DNS_CONCURRENCY);
        while let Some(reply) = replies.next().await {
            if Instant::now() >= deadline {
                break;
            }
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
                let Some(pk) = record.pairs().secp256k1 else {
                    continue;
                };
                let identity = ethrex_common::H256::from_slice(&keccak_hash(pk.as_bytes()));
                if state.should_emit_record(identity, record.seq) {
                    if !emit(record) {
                        return WalkResult {
                            submitted: count,
                            queries_used,
                            stopped_by_caller: true,
                        };
                    }
                    count = count.saturating_add(1);
                    if count >= max_records {
                        return WalkResult {
                            submitted: count,
                            queries_used,
                            stopped_by_caller: false,
                        };
                    }
                }
            }
        }
    }
    WalkResult {
        submitted: count,
        queries_used,
        stopped_by_caller: false,
    }
}

async fn walk_bounded(
    max_queries: usize,
    max_records: usize,
    round_deadline: Instant,
    state: &mut DnsWalkState,
    emit: &mut impl FnMut(NodeRecord) -> bool,
) -> WalkResult {
    let now = Instant::now();
    if max_queries == 0 || max_records == 0 || now >= round_deadline {
        return WalkResult::default();
    }
    // Split query budget and time budget across `DOMAIN` and `ALL_DOMAIN` so a slow primary tree
    // can never starve `ALL_DOMAIN` within the single shared round deadline.
    let primary_queries = max_queries.div_ceil(2);
    let secondary_queries = max_queries.saturating_sub(primary_queries);
    let remaining_time = round_deadline.saturating_duration_since(now);
    let primary_deadline = if secondary_queries > 0 {
        let half = remaining_time.checked_div(2).unwrap_or(Duration::ZERO);
        now.checked_add(half).unwrap_or(round_deadline)
    } else {
        round_deadline
    };

    let primary = walk_domain_bounded(
        DOMAIN,
        0,
        false,
        primary_queries,
        max_records,
        primary_deadline,
        state,
        emit,
    )
    .await;
    if primary.stopped_by_caller {
        return primary;
    }
    let remaining_records = max_records.saturating_sub(primary.submitted);
    let remaining_queries = max_queries.saturating_sub(primary.queries_used);
    if remaining_records == 0 || remaining_queries == 0 || Instant::now() >= round_deadline {
        return primary;
    }
    let secondary = walk_domain_bounded(
        ALL_DOMAIN,
        1,
        true,
        remaining_queries,
        remaining_records,
        round_deadline,
        state,
        emit,
    )
    .await;
    WalkResult {
        submitted: primary.submitted.saturating_add(secondary.submitted),
        queries_used: primary.queries_used.saturating_add(secondary.queries_used),
        stopped_by_caller: secondary.stopped_by_caller,
    }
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
    let mut walk_state = DnsWalkState::default();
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
            // Single shared round deadline across both trees and any zero-result re-probe.
            let now = Instant::now();
            let round_deadline = now
                .checked_add(Duration::from_secs(timeout_secs))
                .unwrap_or(now);

            let mut submitted = 0usize;
            let first_res = {
                let mut emit = |record: NodeRecord| {
                    if table.new_contact_records(vec![record]).is_err() {
                        return false;
                    }
                    submitted = submitted.saturating_add(1);
                    true
                };
                walk_bounded(
                    max_queries,
                    max_records,
                    round_deadline,
                    &mut walk_state,
                    &mut emit,
                )
                .await
            };

            // If both signed trees yielded zero new/newer records without caller cancellation,
            // clear the identity dedup map (preserving per-domain root sequence rollback guards!),
            // re-prioritize eligible snap contacts, and re-probe strictly within the remaining
            // round query budget and shared round deadline.
            let remaining_round_queries = max_queries.saturating_sub(first_res.queries_used);
            if !first_res.stopped_by_caller
                && submitted == 0
                && !walk_state.seen_identities.is_empty()
                && remaining_round_queries > 0
                && Instant::now() < round_deadline
            {
                walk_state.seen_identities.clear();
                let _ = table.requeue_snap_candidates();
                let mut emit = |record: NodeRecord| {
                    if table.new_contact_records(vec![record]).is_err() {
                        return false;
                    }
                    submitted = submitted.saturating_add(1);
                    true
                };
                let _ = walk_bounded(
                    remaining_round_queries,
                    max_records,
                    round_deadline,
                    &mut walk_state,
                    &mut emit,
                )
                .await;
            } else if !first_res.stopped_by_caller
                && should_reset_seen_identities(submitted, walk_state.seen_identities.len())
            {
                walk_state.seen_identities.clear();
                let _ = table.requeue_snap_candidates();
            }

            info!(
                round,
                submitted,
                healthy_snap_peers,
                remaining_slots,
                desired_healthy,
                total_seen = walk_state.seen_identities.len(),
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
        let (label, seq) = root_label(&txt, &key).unwrap();
        assert_eq!(seq, 1);
        assert!(matches_label(label, branch));
        assert!(!matches_label(label, &branch[..branch.len() - 1]));
        assert!(root_label(&txt, KEY).is_none());
        assert!(root_label(&txt.replace("seq=1", "seq=2"), &key).is_none());
        assert!(root_label("", &key).is_none());
        assert!(candidate("enr:AAAA").is_none());

        // Independent per-domain EIP-1459 root sequence rollback protection + seq-aware dedup.
        let mut st = DnsWalkState::default();
        assert!(st.accept_root_seq(0, 10));
        assert!(st.accept_root_seq(0, 10));
        assert!(!st.accept_root_seq(0, 9));
        assert!(st.accept_root_seq(1, 5));
        assert!(!st.accept_root_seq(1, 4));
        let id = ethrex_common::H256::from_low_u64_be(42);
        assert!(st.should_emit_record(id, 1));
        assert!(!st.should_emit_record(id, 1));
        assert!(st.should_emit_record(id, 2));
        // Clearing identity dedup preserves root sequence rollback guards.
        st.seen_identities.clear();
        assert!(!st.accept_root_seq(0, 9));
        assert!(!st.accept_root_seq(1, 4));
    }

    #[test]
    fn seen_reset_and_fast_topup_cadence_prevent_peer_starvation() {
        // Exhausting the combined trees (`submitted=0, total_seen>0`) MUST reset immediately.
        assert!(should_reset_seen_identities(0, 1_000));
        assert!(should_reset_seen_identities(10, SEEN_RESET_THRESHOLD));
        assert!(!should_reset_seen_identities(10, 500));
        assert!(!should_reset_seen_identities(0, 0));

        // While starved (< FAST_RAMP_HEALTHY_SNAP_PEERS with open slots), top up every 5s.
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
