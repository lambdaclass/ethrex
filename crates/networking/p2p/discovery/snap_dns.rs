//! One-shot EIP-1459 bootstrap for the signed Mainnet snap list.
//! Only traverse the ENR subtree. Delegated lists are outside this trust root.
use crate::{
    peer_table::{PeerTable, PeerTableServerProtocol as _},
    types::{NodeRecord, VerifiedNodeRecord},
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

const SNAP_DOMAIN: &str = "snap.mainnet.ethdisco.net.";
const ALL_DOMAIN: &str = "all.mainnet.ethdisco.net.";
const DOMAINS: [&str; 2] = [SNAP_DOMAIN, ALL_DOMAIN];
// ethereum/discv4-dns-lists publisher key, also pinned by geth in params/bootnodes.go.
const KEY: &str = "AKA3AM6LPBYEUDMVNU3BSVQJ5AD45Y7YPOHJLEF6W26QOE4VTUDPE";
const MAX_QUERIES: usize = 3_072;
const MAX_RECORDS: usize = 2_560;
const TOPUP_MAX_QUERIES: usize = 1_024;
const TOPUP_MAX_RECORDS: usize = 1_024;
const DNS_CONCURRENCY: usize = 64;
const TARGET_HEALTHY_SNAP_PEERS: usize = 192;
/// Fast-ramp healthy snap peer floor: while below this threshold with free slots, poll DNS
/// aggressively so a cold node reaches 100+ healthy snap peers within 2–3 minutes.
const FAST_RAMP_HEALTHY_SNAP_PEERS: usize = 160;
const FAST_TOPUP_INTERVAL: Duration = Duration::from_secs(10);
const TOPUP_INTERVAL: Duration = Duration::from_secs(20);
/// Minimum interval between `requeue_snap_candidates` calls so mostly-full/dead ENRs from the
/// ~998-node snap list never flood `snap_priority_pool` every few seconds and starve fresh
/// `all.mainnet.ethdisco.net.` / `discv4` / `discv5` peers in `connection_pool`.
const REQUEUE_COOLDOWN: Duration = Duration::from_secs(60);
const FAST_RAMP_REQUEUE_COOLDOWN: Duration = Duration::from_secs(45);
const FAST_RAMP_REQUEUE_HEALTHY_FLOOR: usize = 60;
/// Reset the dedup set once we have walked across both signed Mainnet lists (or whenever a full
/// multi-tree walk yields zero new identities) so discovery never stalls at `submitted=0`.
const SEEN_RESET_THRESHOLD: usize = 4_096;

fn should_reset_seen_identities(submitted: usize, completed: bool, total_seen: usize) -> bool {
    total_seen >= SEEN_RESET_THRESHOLD || (submitted == 0 && completed && total_seen > 0)
}

/// Allocates a fair slice of remaining `(queries, records, deadline)` to the next domain out of
/// `rem_domains` so an early domain (e.g. `SNAP_DOMAIN` with ~1,000 leaves) can never starve
/// subsequent domains (e.g. `ALL_DOMAIN`) on bounded top-up rounds, while any unused budget from
/// an earlier domain automatically rolls over into later domains.
fn allocate_domain_slice(
    rem_queries: usize,
    rem_records: usize,
    now: Instant,
    deadline: Instant,
    rem_domains: usize,
) -> (usize, usize, Instant) {
    let denom = rem_domains.max(1);
    let queries = rem_queries
        .checked_div(denom)
        .unwrap_or(0)
        .max(usize::from(rem_queries > 0));
    let records = rem_records
        .checked_div(denom)
        .unwrap_or(0)
        .max(usize::from(rem_records > 0));
    let rem_time = deadline.saturating_duration_since(now);
    let denom_u32 = u32::try_from(denom).unwrap_or(u32::MAX);
    let domain_deadline = now
        .checked_add(rem_time.checked_div(denom_u32).unwrap_or(rem_time))
        .unwrap_or(deadline)
        .min(deadline);
    (queries, records, domain_deadline)
}

fn should_requeue_snap_candidates(
    last_requeue: Option<Instant>,
    now: Instant,
    healthy_snap_peers: usize,
) -> bool {
    let cooldown = if healthy_snap_peers < FAST_RAMP_REQUEUE_HEALTHY_FLOOR {
        FAST_RAMP_REQUEUE_COOLDOWN
    } else {
        REQUEUE_COOLDOWN
    };
    last_requeue.is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown)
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
    /// `true` iff every targeted domain's tree traversal ran to completion without hitting
    /// query/record/time caps or failing root authentication/lookup.
    completed: bool,
}

#[derive(Debug, Default)]
struct DnsWalkState {
    /// Highest accepted ENR sequence per verified secp256k1 identity so newer ENRs from a later
    /// round (e.g. updated IP/port) always reach `PeerTable` rather than being masked by an older
    /// record.
    seen_identities: HashMap<ethrex_common::H256, u64>,
    /// Highest authenticated EIP-1459 root sequence per signed domain (persisted across identity
    /// dedup resets to enforce per-tree rollback protection).
    highest_root_seqs: HashMap<&'static str, u64>,
}

impl DnsWalkState {
    fn accept_root_seq(&mut self, domain: &'static str, seq: u64) -> bool {
        let entry = self.highest_root_seqs.entry(domain).or_insert(0);
        if seq < *entry {
            return false;
        }
        *entry = seq;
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

fn candidate(txt: &str) -> Option<VerifiedNodeRecord> {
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
    {
        return None;
    }
    VerifiedNodeRecord::verify(record).ok()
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

async fn walk(mut emit: impl FnMut(VerifiedNodeRecord) -> bool) -> usize {
    let mut state = DnsWalkState::default();
    let now = Instant::now();
    let deadline = now.checked_add(Duration::from_secs(30)).unwrap_or(now);
    walk_domains_bounded(0, MAX_QUERIES, MAX_RECORDS, deadline, &mut state, &mut emit)
        .await
        .submitted
}

async fn walk_domains_bounded(
    start_domain_idx: usize,
    max_queries: usize,
    max_records: usize,
    deadline: Instant,
    state: &mut DnsWalkState,
    emit: &mut impl FnMut(VerifiedNodeRecord) -> bool,
) -> WalkResult {
    let mut total = WalkResult {
        completed: true,
        ..WalkResult::default()
    };
    let n_domains = DOMAINS.len();
    for offset in 0..n_domains {
        let Some(&domain) = start_domain_idx
            .wrapping_add(offset)
            .checked_rem(n_domains)
            .and_then(|idx| DOMAINS.get(idx))
        else {
            break;
        };
        let rem_domains = n_domains.saturating_sub(offset);
        let rem_queries = max_queries.saturating_sub(total.queries_used);
        let rem_records = max_records.saturating_sub(total.submitted);
        let now = Instant::now();
        if rem_queries == 0 || rem_records == 0 || now >= deadline {
            total.completed = false;
            break;
        }
        let (domain_queries, domain_records, domain_deadline) =
            allocate_domain_slice(rem_queries, rem_records, now, deadline, rem_domains);
        let res = walk_domain_bounded(
            domain,
            domain_queries,
            domain_records,
            domain_deadline,
            state,
            emit,
        )
        .await;
        total.submitted = total.submitted.saturating_add(res.submitted);
        total.queries_used = total.queries_used.saturating_add(res.queries_used);
        total.completed &= res.completed;
        if res.stopped_by_caller {
            total.stopped_by_caller = true;
            total.completed = false;
            break;
        }
    }
    total
}

async fn walk_domain_bounded(
    domain: &'static str,
    max_queries: usize,
    max_records: usize,
    deadline: Instant,
    state: &mut DnsWalkState,
    emit: &mut impl FnMut(VerifiedNodeRecord) -> bool,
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
            completed: false,
        };
    };
    if !state.accept_root_seq(domain, root_seq) {
        debug!(domain, root_seq, "Rejected rolled-back EIP-1459 DNS root");
        return WalkResult {
            submitted: 0,
            queries_used,
            stopped_by_caller: false,
            completed: false,
        };
    }
    let mut pending = vec![root.to_owned()];
    let mut seen = HashSet::from([root.to_owned()]);
    let mut count: usize = 0;
    let mut had_lookup_failure = false;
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
            let Some(txt) = reply else {
                had_lookup_failure = true;
                continue;
            };
            if let Some(list) = txt.strip_prefix("enrtree-branch:") {
                let mut children = list
                    .split(',')
                    .filter(|label| valid_label(label) && seen.insert((*label).to_owned()))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                children.shuffle(&mut rand::thread_rng());
                pending.extend(children);
            } else if let Some(record) = candidate(&txt) {
                let Some(pk) = record.record().pairs().secp256k1 else {
                    continue;
                };
                let identity = ethrex_common::H256::from_slice(&keccak_hash(pk.as_bytes()));
                if state.should_emit_record(identity, record.record().seq) {
                    if !emit(record) {
                        return WalkResult {
                            submitted: count,
                            queries_used,
                            stopped_by_caller: true,
                            completed: false,
                        };
                    }
                    count = count.saturating_add(1);
                    if count >= max_records {
                        return WalkResult {
                            submitted: count,
                            queries_used,
                            stopped_by_caller: false,
                            completed: false,
                        };
                    }
                }
            }
        }
    }
    let completed = pending.is_empty() && !had_lookup_failure && Instant::now() < deadline;
    WalkResult {
        submitted: count,
        queries_used,
        stopped_by_caller: false,
        completed,
    }
}

#[allow(dead_code)]
pub(crate) async fn bootstrap(table: PeerTable) {
    let mut submitted: usize = 0;
    let task = walk(|record| {
        // The peer table takes the ENR as verified and checks the fork.
        if table.new_verified_contact_records(vec![record]).is_err() {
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
    let mut last_requeue: Option<Instant> = None;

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
            // Single shared round deadline across both signed trees and any zero-result re-probe.
            let now = Instant::now();
            let round_deadline = now
                .checked_add(Duration::from_secs(timeout_secs))
                .unwrap_or(now);

            let start_domain_idx = usize::try_from(round)
                .unwrap_or(0)
                .checked_rem(DOMAINS.len())
                .unwrap_or(0);
            let mut submitted = 0usize;
            let first_res = {
                let mut emit = |record: VerifiedNodeRecord| {
                    if table.new_verified_contact_records(vec![record]).is_err() {
                        return false;
                    }
                    submitted = submitted.saturating_add(1);
                    true
                };
                walk_domains_bounded(
                    start_domain_idx,
                    max_queries,
                    max_records,
                    round_deadline,
                    &mut walk_state,
                    &mut emit,
                )
                .await
            };

            // Only clear the identity dedup map on a 0-submission walk when BOTH signed trees
            // actually walked to completion (`first_res.completed`), preserving per-domain root
            // sequence rollback guards and throttling `requeue_snap_candidates` behind
            // `REQUEUE_COOLDOWN` so partial/budget-limited walks never thrash dedup.
            let remaining_round_queries = max_queries.saturating_sub(first_res.queries_used);
            let requeue_now = Instant::now();
            if !first_res.stopped_by_caller
                && first_res.completed
                && submitted == 0
                && !walk_state.seen_identities.is_empty()
                && remaining_round_queries > 0
                && requeue_now < round_deadline
            {
                walk_state.seen_identities.clear();
                if should_requeue_snap_candidates(last_requeue, requeue_now, healthy_snap_peers) {
                    last_requeue = Some(requeue_now);
                    let _ = table.requeue_snap_candidates();
                }
                let mut emit = |record: VerifiedNodeRecord| {
                    if table.new_verified_contact_records(vec![record]).is_err() {
                        return false;
                    }
                    submitted = submitted.saturating_add(1);
                    true
                };
                let _ = walk_domains_bounded(
                    start_domain_idx,
                    remaining_round_queries,
                    max_records,
                    round_deadline,
                    &mut walk_state,
                    &mut emit,
                )
                .await;
            } else if !first_res.stopped_by_caller
                && should_reset_seen_identities(
                    submitted,
                    first_res.completed,
                    walk_state.seen_identities.len(),
                )
            {
                walk_state.seen_identities.clear();
                if should_requeue_snap_candidates(last_requeue, requeue_now, healthy_snap_peers) {
                    last_requeue = Some(requeue_now);
                    let _ = table.requeue_snap_candidates();
                }
            } else if !first_res.stopped_by_caller
                && submitted == 0
                && should_requeue_snap_candidates(last_requeue, requeue_now, healthy_snap_peers)
            {
                // Decouple cooldown-bounded snap candidate requeueing from full-tree dedup resets
                // so large stable trees (> TOPUP_MAX_QUERIES) still periodically retry previously
                // tried snap peers after transient connection failures.
                last_requeue = Some(requeue_now);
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
    use crate::{
        peer_table::PeerTableServer,
        types::{NodeRecordPairs, SIGNATURE_CHECKS},
    };
    use bytes::Bytes;
    use ethrex_common::{H256, H264, H512, types::ForkId};
    use ethrex_rlp::encode::RLPEncode;
    use std::net::Ipv4Addr;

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

        // Per-domain EIP-1459 root sequence rollback protection + seq-aware dedup.
        let mut st = DnsWalkState::default();
        assert!(st.accept_root_seq(SNAP_DOMAIN, 10));
        assert!(st.accept_root_seq(SNAP_DOMAIN, 10));
        assert!(!st.accept_root_seq(SNAP_DOMAIN, 9));
        // Independent sequence tracking for `ALL_DOMAIN`.
        assert!(st.accept_root_seq(ALL_DOMAIN, 5));
        assert!(!st.accept_root_seq(ALL_DOMAIN, 4));
        let id = ethrex_common::H256::from_low_u64_be(42);
        assert!(st.should_emit_record(id, 1));
        assert!(!st.should_emit_record(id, 1));
        assert!(st.should_emit_record(id, 2));
        // Clearing identity dedup preserves per-domain root sequence rollback guards.
        st.seen_identities.clear();
        assert!(!st.accept_root_seq(SNAP_DOMAIN, 9));
        assert!(!st.accept_root_seq(ALL_DOMAIN, 4));
    }

    /// The text of a validly signed record a DNS tree may list, with `quic` as an entry whose
    /// value is given RLP-encoded.
    fn listed_record(quic: &'static [u8]) -> String {
        let signer = secp256k1::SecretKey::from_byte_array(&[42; 32]).unwrap();
        let public_key = PublicKey::from_secret_key(SECP256K1, &signer).serialize();
        let pairs = NodeRecordPairs {
            id: Some("v4".to_string()),
            ip: Some(Ipv4Addr::new(8, 8, 8, 8)),
            tcp_port: Some(30303),
            udp_port: Some(30303),
            secp256k1: Some(H264(public_key)),
            eth: Some(ForkId {
                fork_hash: ethrex_common::H32([0xfc, 0x64, 0xec, 0x04]),
                fork_next: 0,
            }),
            extra_fields: vec![("quic".into(), Bytes::from_static(quic))],
            ..Default::default()
        };
        let mut record = NodeRecord::new_unchecked(H512::zero(), 1, pairs);
        record.signature = record.sign_record(&signer).unwrap();
        assert!(record.verify_signature());
        format!("enr:{}", BASE64URL_NOPAD.encode(&record.encode_to_vec()))
    }

    #[test]
    fn a_listed_record_with_a_non_canonical_byte_string_is_no_candidate() {
        assert!(candidate(&listed_record(&[0x0a])).is_some());
        // The same byte wrapped in a string, and a one-byte string in the long form.
        assert!(candidate(&listed_record(&[0x81, 0x0a])).is_none());
        assert!(candidate(&listed_record(&[0xb8, 0x01, 0xaa])).is_none());
    }

    /// A listed record is verified when it is read, and the peer table takes it as verified.
    #[tokio::test]
    async fn the_signature_of_a_listed_record_is_checked_once() {
        let table = PeerTableServer::spawn(
            H256::zero(),
            10,
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap(),
        );
        let text = listed_record(&[0x0a]);

        let before = SIGNATURE_CHECKS.get();
        let record = candidate(&text).unwrap();
        let node_id = record.node().node_id();
        table.new_verified_contact_records(vec![record]).unwrap();
        // Answered once the table has taken the record.
        assert!(table.get_contact(node_id).await.unwrap().is_some());
        assert_eq!(SIGNATURE_CHECKS.get() - before, 1);
    }

    #[test]
    fn a_listed_record_with_a_bad_signature_is_no_candidate() {
        let listed = candidate(&listed_record(&[0x0a])).unwrap();
        let record = listed.record();
        let forged = NodeRecord::new(record.signature, 2, record.pairs().clone()).unwrap();
        assert!(candidate(&forged.enr_url().unwrap()).is_none());
    }

    #[test]
    fn seen_reset_and_fast_topup_cadence_prevent_peer_starvation() {
        // Exhausting both signed trees (`submitted=0, completed=true, total_seen>0`) MUST reset.
        assert!(should_reset_seen_identities(0, true, 1_000));
        // An incomplete (budget/deadline-limited) 0-submission walk MUST preserve `seen_identities`.
        assert!(!should_reset_seen_identities(0, false, 1_000));
        assert!(should_reset_seen_identities(
            10,
            false,
            SEEN_RESET_THRESHOLD
        ));
        assert!(!should_reset_seen_identities(10, true, 500));
        assert!(!should_reset_seen_identities(0, true, 0));

        // Per-domain budget slicing reserves half for the second domain and rolls unused budget over.
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(20);
        let (q1, r1, d1) = allocate_domain_slice(1024, 512, t0, deadline, 2);
        assert_eq!(q1, 512);
        assert_eq!(r1, 256);
        assert_eq!(d1, t0 + Duration::from_secs(10));
        // If domain 1 only used 200 queries, domain 2 gets the full 824 remaining queries.
        let (q2, r2, d2) =
            allocate_domain_slice(824, 412, t0 + Duration::from_secs(3), deadline, 1);
        assert_eq!(q2, 824);
        assert_eq!(r2, 412);
        assert_eq!(d2, deadline);

        // Requeue throttling prevents 998 dead snap ENRs from flooding `snap_priority_pool`,
        // using a 45s cooldown while starved (< 60 healthy snap peers) and 60s once ramped.
        assert!(should_requeue_snap_candidates(None, t0, 10));
        assert!(!should_requeue_snap_candidates(
            Some(t0),
            t0 + Duration::from_secs(30),
            10
        ));
        assert!(should_requeue_snap_candidates(
            Some(t0),
            t0 + FAST_RAMP_REQUEUE_COOLDOWN,
            10
        ));
        assert!(!should_requeue_snap_candidates(
            Some(t0),
            t0 + FAST_RAMP_REQUEUE_COOLDOWN,
            FAST_RAMP_REQUEUE_HEALTHY_FLOOR
        ));
        assert!(should_requeue_snap_candidates(
            Some(t0),
            t0 + REQUEUE_COOLDOWN,
            FAST_RAMP_REQUEUE_HEALTHY_FLOOR
        ));

        // While starved (< FAST_RAMP_HEALTHY_SNAP_PEERS with open slots), top up at fast cadence.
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
