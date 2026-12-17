//! Snap sync client - functions for requesting snap protocol data from peers
//!
//! This module contains all the client-side snap protocol request functions.

use crate::rlpx::message::Message as RLPxMessage;
use crate::{
    metrics::{CurrentStepValue, METRICS},
    peer_handler::PeerHandler,
    peer_table::{PeerTableServerProtocol as _, RequestPermit},
    rlpx::{
        connection::server::PeerConnection,
        error::PeerConnectionError,
        p2p::{Capability, SUPPORTED_SNAP_CAPABILITIES},
        snap::{
            AccountRange, AccountRangeUnit, ByteCodes, GetAccountRange, GetByteCodes,
            GetStorageRanges, GetTrieNodes, StorageRanges, TrieNodes,
        },
    },
    snap::{
        async_fs,
        constants::*,
        encodable_to_proof,
        error::SnapError,
        peer_scheduler::{MAX_ADAPTIVE_STORAGE_BATCH, PeerRequestTuning, SnapInFlightGuard},
        telemetry::SNAP_TELEMETRY,
    },
    sync::{
        AccountStorageRoots, SnapBlockSyncState, block_is_stale,
        code_collector::CodeHashCollector,
        storage_ingest::{
            EarlyFlatStoragePipeline, ParallelFlatAccountWriters, ParallelTrieStorageWriters,
        },
        update_pivot,
    },
    utils::{dump_accounts_to_file, get_account_state_snapshot_file},
};
use bytes::Bytes;
use ethrex_common::{
    BigEndianHash, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{AccountState, BlockHeader},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::Store;
use ethrex_trie::Nibbles;
use ethrex_trie::{Node, TrieNode, verify_range, verify_range_with_nodes};
use indexmap::IndexMap;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, trace, warn};

// Re-export DumpError from error module
pub use super::error::DumpError;

/// Verification failure classification for hedged snap responses.
#[derive(Debug, Clone, Copy)]
pub(crate) enum VerifyFailure {
    TimeoutOrEmpty,
    /// Valid wire response with empty payload and no proof on a fresh pivot (penalizes peer).
    EmptyResponse,
    /// Valid wire response with empty payload and no proof when `defer_mismatched_roots` is
    /// active (contract may have disappeared/emptied on the new pivot; do not cool down honest peers).
    StaleEmptyResponse,
    /// Proof mismatch against a cached pre-refresh storage root when `defer_mismatched_roots`
    /// is active (client-side stale root; do not cool down or ban honest peers).
    StaleRootMismatch,
    InvalidProof,
}

/// Verified outcome of a snap wire request after optional straggler hedging.
pub(crate) struct VerifiedHedgeOutcome<T> {
    pub peer_id: H256,
    pub result: Result<T, VerifyFailure>,
    pub verified_bytes: u64,
    pub rtt: Duration,
    /// Response decode budget reservation tied to whichever request (primary or hedge) produced
    /// `Ok(T)`, ensuring the winning response never outlives its own semaphore reservation while
    /// allowing the losing request's reservation to release as soon as its transport drains.
    pub winning_budget: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
}

/// Classification of a verified/unverified snap worker response for scheduler feedback.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WorkerOutcome {
    Verified {
        verified_bytes: u64,
        rtt: Duration,
    },
    TimeoutOrEmpty {
        rtt: Duration,
    },
    /// Client-side stale cached storage root on a refreshed pivot; peer responded cleanly and
    /// must not be cooled down or banned.
    StaleRootMismatch,
    InvalidProof,
}

fn record_immediate_failure(
    peers: &PeerHandler,
    peer_id: H256,
    failure: VerifyFailure,
    rtt: Duration,
) {
    let now = Instant::now();
    match failure {
        VerifyFailure::TimeoutOrEmpty | VerifyFailure::EmptyResponse => {
            peers
                .snap_scheduler
                .record_timeout_or_empty(peer_id, rtt, now);
            let _ = peers.peer_table.record_failure(peer_id);
        }
        VerifyFailure::StaleRootMismatch | VerifyFailure::StaleEmptyResponse => {}
        VerifyFailure::InvalidProof => {
            peers.snap_scheduler.record_invalid_proof(peer_id, now);
            let _ = peers.peer_table.record_critical_failure(peer_id);
        }
    }
}

/// Process-wide verification concurrency cap across all snap range workers (accounts, bulk
/// storage, and early storage). Combined with `SNAP_VERIFY_MEM_BUDGET` below, this bounds
/// simultaneous `verify_range` stateless trie reconstructions to `<= 24` tasks AND `<= 256 MiB`
/// of decoded verification scratch regardless of peer response size (P1-1 + P1-2).
static SNAP_VERIFY_CONCURRENCY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(24);

/// 64 KiB accounting quantum for `SNAP_VERIFY_MEM_BUDGET`.
const SNAP_VERIFY_MEM_UNIT_BYTES: usize = 64 * 1024;
/// 256 MiB total process-wide verification scratch budget (`4,096 × 64 KiB`).
const SNAP_VERIFY_MEM_TOTAL_UNITS: usize = 4_096;
/// Max permits any single verification call can request (`2,048 × 64 KiB = 128 MiB`), strictly
/// `< SNAP_VERIFY_MEM_TOTAL_UNITS` so `acquire_many` can never deadlock.
const SNAP_VERIFY_MEM_MAX_PER_CALL_UNITS: usize = 2_048;

static SNAP_VERIFY_MEM_BUDGET: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(SNAP_VERIFY_MEM_TOTAL_UNITS);

/// Conservative worst-case verification scratch bytes per leaf/account/slot (covers `hashed_keys`,
/// RLP `encoded_values`, stateless `Trie` leaf + internal branch (`16 × NodeRef` + `Arc<Node>` +
/// cached `NodeHash`) + extension nodes, and filtered output `Vec`/`Arc`, P1-3).
const SNAP_VERIFY_BYTES_PER_ENTRY: usize = 2_048;

/// Hard acceptance bounds on decoded `StorageRanges` / `AccountRange` responses enforced BEFORE
/// allocating `verify_range` key/value/trie scratch (aligned with `rlpx/snap/codec.rs` streaming
/// decode limits, `MAX_ACCOUNT_RANGE_REQUEST_BYTES = 1 MiB`, and
/// `MAX_STORAGE_RANGE_REQUEST_BYTES = 512 KiB` so honest fast peers — including Geth with its 10%
/// finish-account slack and 33 B minimum per-slot charge — never hit the ceiling or get banned).
pub(crate) const MAX_ACCEPTED_STORAGE_SLOTS_PER_RESP: usize = 18_432;
pub(crate) const MAX_ACCEPTED_STORAGE_LISTS_PER_RESP: usize = 1_024;
pub(crate) const MAX_ACCEPTED_STORAGE_PROOF_ELEMENTS: usize = 2_048;
pub(crate) const MAX_ACCEPTED_STORAGE_PROOF_BYTES: usize = 256 * 1024;
pub(crate) const MAX_ACCEPTED_ACCOUNTS_PER_RESP: usize = 32_768;
pub(crate) const MAX_ACCEPTED_ACCOUNT_PROOF_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_ACCEPTED_PROOF_ELEMENTS: usize = 4_096;

/// Soft byte cap for outgoing `GetAccountRange` requests (`1 MiB`), ensuring even compact slim
/// EOA ranges (~41 B/acct) yield <= ~26,000 accounts (well below `MAX_ACCEPTED_ACCOUNTS_PER_RESP`
/// and `CODEC_MAX_ACCOUNTS_PER_RESP`, P1-4).
pub(crate) const MAX_ACCOUNT_RANGE_REQUEST_BYTES: u64 = 1_048_576;

/// Soft byte cap for outgoing `GetStorageRanges` requests (`512 KiB`, matching Geth's client-side
/// `maxRequestSize`), ensuring even Geth's worst-case 10% finish-account slack
/// (`512 KiB × 1.10 = 576,717 B`) at minimum 33 B/slot yields `<= 17,477` slots
/// (`< CODEC_MAX_STORAGE_SLOTS_PER_RESP = 18,432`) and bounding per-message size-class decode
/// consumption to `~3.69 MiB` (budgeted at `4.75 MiB` per primary or on-demand hedge -> `160`
/// primary workers + up to `28` simultaneous hedges in `893 MiB`).
pub(crate) const MAX_STORAGE_RANGE_REQUEST_BYTES: u64 = 524_288;

/// Validate decoded response size bounds and compute weighted `SNAP_VERIFY_MEM_BUDGET` permits
/// (in 64 KiB units) from conservative worst-case trie-verification allocation bounds.
///
/// Rejects responses exceeding local resource bounds with `VerifyFailure::TimeoutOrEmpty` (NOT
/// `InvalidProof`) so an honest peer overshooting a soft byte limit is retried cleanly without
/// incurring a critical invalid-proof ban (P1-3 + P1-4).
pub(crate) fn estimate_snap_verify_permits(msg: &RLPxMessage) -> Result<u32, VerifyFailure> {
    let est_bytes = match msg {
        RLPxMessage::StorageRanges(r) => {
            if r.slots.len() > MAX_ACCEPTED_STORAGE_LISTS_PER_RESP
                || r.proof.len() > MAX_ACCEPTED_STORAGE_PROOF_ELEMENTS
            {
                return Err(VerifyFailure::TimeoutOrEmpty);
            }
            let total_slots = r
                .slots
                .iter()
                .map(Vec::len)
                .fold(0usize, usize::saturating_add);
            let proof_bytes = r
                .proof
                .iter()
                .map(bytes::Bytes::len)
                .fold(0usize, usize::saturating_add);
            if total_slots > MAX_ACCEPTED_STORAGE_SLOTS_PER_RESP
                || proof_bytes > MAX_ACCEPTED_STORAGE_PROOF_BYTES
            {
                return Err(VerifyFailure::TimeoutOrEmpty);
            }
            total_slots
                .saturating_mul(SNAP_VERIFY_BYTES_PER_ENTRY)
                .saturating_add(r.slots.len().saturating_mul(64))
                .saturating_add(proof_bytes.saturating_mul(4))
                .saturating_add(r.proof.len().saturating_mul(256))
        }
        RLPxMessage::AccountRange(r) => {
            if r.proof.len() > MAX_ACCEPTED_PROOF_ELEMENTS {
                return Err(VerifyFailure::TimeoutOrEmpty);
            }
            let total_accounts = r.accounts.len();
            let proof_bytes = r
                .proof
                .iter()
                .map(bytes::Bytes::len)
                .fold(0usize, usize::saturating_add);
            if total_accounts > MAX_ACCEPTED_ACCOUNTS_PER_RESP
                || proof_bytes > MAX_ACCEPTED_ACCOUNT_PROOF_BYTES
            {
                return Err(VerifyFailure::TimeoutOrEmpty);
            }
            total_accounts
                .saturating_mul(SNAP_VERIFY_BYTES_PER_ENTRY)
                .saturating_add(proof_bytes.saturating_mul(4))
                .saturating_add(r.proof.len().saturating_mul(256))
        }
        _ => SNAP_VERIFY_MEM_UNIT_BYTES,
    };
    let units = est_bytes.div_ceil(SNAP_VERIFY_MEM_UNIT_BYTES).max(1);
    if units > SNAP_VERIFY_MEM_MAX_PER_CALL_UNITS {
        return Err(VerifyFailure::TimeoutOrEmpty);
    }
    Ok(u32::try_from(units).unwrap_or(1))
}

pub(crate) async fn run_bounded_verify<T, V>(
    msg: RLPxMessage,
    verify_response: &V,
) -> Result<(T, u64), VerifyFailure>
where
    V: Fn(RLPxMessage) -> Result<(T, u64), VerifyFailure>,
{
    let mem_permits = estimate_snap_verify_permits(&msg)?;
    // Acquire weighted memory permits before concurrency permits so a task waiting on memory
    // never holds a concurrency slot idle; fixed global order makes deadlock impossible.
    let _mem_permit = SNAP_VERIFY_MEM_BUDGET.acquire_many(mem_permits).await;
    let _concurrency_permit = SNAP_VERIFY_CONCURRENCY.acquire().await;
    verify_response(msg)
}

/// Sends a snap wire request to the selected primary peer with its adaptive timeout and
/// byte budget. If the request lingers past `primary_tuning.hedge_after`, speculatively
/// dispatches a duplicate request to a strictly higher-ranked peer (bounded globally by
/// `SnapPeerScheduler`). The losing future is only cancelled AFTER the winning response
/// cryptographically verifies, so a fast malformed response can never sabotage an honest peer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_hedged_snap_request<T, F, V>(
    peers: &PeerHandler,
    capabilities: &[Capability],
    primary_peer_id: H256,
    mut primary_conn: PeerConnection,
    primary_permit: RequestPermit,
    primary_guard: SnapInFlightGuard,
    primary_tuning: PeerRequestTuning,
    response_budget: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
    hedge_budget: Option<(std::sync::Arc<tokio::sync::Semaphore>, u32)>,
    build_request: F,
    verify_response: V,
) -> VerifiedHedgeOutcome<T>
where
    F: Fn(u64, u64) -> RLPxMessage,
    V: Fn(RLPxMessage) -> Result<(T, u64), VerifyFailure>,
{
    let primary_start = Instant::now();
    let primary_req = build_request(rand::random(), primary_tuning.response_bytes);
    let primary_fut = primary_conn.outgoing_request_with_budget(
        primary_req,
        primary_tuning.timeout,
        response_budget.clone(),
    );
    tokio::pin!(primary_fut);

    // Fast path: most healthy requests finish before the P95-based hedge threshold.
    let early = tokio::select! {
        res = &mut primary_fut => Some(res),
        _ = tokio::time::sleep(primary_tuning.hedge_after) => None,
    };
    if let Some(response) = early {
        drop(primary_permit);
        drop(primary_guard);
        let rtt = primary_start.elapsed();
        return match response {
            Ok(msg) => match run_bounded_verify(msg, &verify_response).await {
                Ok((val, verified_bytes)) => VerifiedHedgeOutcome {
                    peer_id: primary_peer_id,
                    result: Ok(val),
                    verified_bytes,
                    rtt,
                    winning_budget: response_budget,
                },
                Err(failure) => VerifiedHedgeOutcome {
                    peer_id: primary_peer_id,
                    result: Err(failure),
                    verified_bytes: 0,
                    rtt,
                    winning_budget: None,
                },
            },
            Err(_) => VerifiedHedgeOutcome {
                peer_id: primary_peer_id,
                result: Err(VerifyFailure::TimeoutOrEmpty),
                verified_bytes: 0,
                rtt,
                winning_budget: None,
            },
        };
    }

    // Straggler path: acquire an on-demand hedge decode budget permit (if configured) BEFORE
    // selecting a hedge peer so full-budget bursts skip hedging cleanly without exceeding the
    // caller's worst-case decoded RAM cap, then try to hedge onto a strictly higher-ranked peer.
    let hedge_budget_hold = match hedge_budget {
        Some((sem, permits)) => match sem.try_acquire_many_owned(permits) {
            Ok(permit) => Some(std::sync::Arc::new(permit)),
            Err(_) => {
                let response = primary_fut.await;
                drop(primary_permit);
                drop(primary_guard);
                let rtt = primary_start.elapsed();
                return match response {
                    Ok(msg) => match run_bounded_verify(msg, &verify_response).await {
                        Ok((val, verified_bytes)) => VerifiedHedgeOutcome {
                            peer_id: primary_peer_id,
                            result: Ok(val),
                            verified_bytes,
                            rtt,
                            winning_budget: response_budget,
                        },
                        Err(failure) => VerifiedHedgeOutcome {
                            peer_id: primary_peer_id,
                            result: Err(failure),
                            verified_bytes: 0,
                            rtt,
                            winning_budget: None,
                        },
                    },
                    Err(_) => VerifiedHedgeOutcome {
                        peer_id: primary_peer_id,
                        result: Err(VerifyFailure::TimeoutOrEmpty),
                        verified_bytes: 0,
                        rtt,
                        winning_budget: None,
                    },
                };
            }
        },
        None => response_budget.clone(),
    };

    let hedge_selection = peers
        .select_snap_hedge_peer(capabilities, primary_peer_id, primary_tuning.response_bytes)
        .await
        .ok()
        .flatten();

    let Some((
        hedge_peer_id,
        mut hedge_conn,
        hedge_permit,
        hedge_tuning,
        hedge_guard,
        _hedge_cap_guard,
    )) = hedge_selection
    else {
        drop(hedge_budget_hold);
        let response = primary_fut.await;
        drop(primary_permit);
        drop(primary_guard);
        let rtt = primary_start.elapsed();
        return match response {
            Ok(msg) => match run_bounded_verify(msg, &verify_response).await {
                Ok((val, verified_bytes)) => VerifiedHedgeOutcome {
                    peer_id: primary_peer_id,
                    result: Ok(val),
                    verified_bytes,
                    rtt,
                    winning_budget: response_budget,
                },
                Err(failure) => VerifiedHedgeOutcome {
                    peer_id: primary_peer_id,
                    result: Err(failure),
                    verified_bytes: 0,
                    rtt,
                    winning_budget: None,
                },
            },
            Err(_) => VerifiedHedgeOutcome {
                peer_id: primary_peer_id,
                result: Err(VerifyFailure::TimeoutOrEmpty),
                verified_bytes: 0,
                rtt,
                winning_budget: None,
            },
        };
    };

    SNAP_TELEMETRY.record_hedge_triggered();
    let hedge_start = Instant::now();
    // Cap hedged response bytes to the primary reservation so concurrent hedges can never
    // exceed the caller's in-flight response byte budget (P1-4).
    let hedge_response_bytes = hedge_tuning
        .response_bytes
        .min(primary_tuning.response_bytes);
    let hedge_req = build_request(rand::random(), hedge_response_bytes);
    let hedge_fut = hedge_conn.outgoing_request_with_budget(
        hedge_req,
        hedge_tuning.timeout,
        hedge_budget_hold.clone(),
    );
    tokio::pin!(hedge_fut);

    enum FirstFinished {
        Primary(Result<RLPxMessage, PeerConnectionError>),
        Hedge(Result<RLPxMessage, PeerConnectionError>),
    }

    let first = tokio::select! {
        res = &mut primary_fut => FirstFinished::Primary(res),
        res = &mut hedge_fut => FirstFinished::Hedge(res),
    };

    match first {
        FirstFinished::Primary(primary_res) => {
            let primary_rtt = primary_start.elapsed();
            drop(primary_permit);
            drop(primary_guard);
            let primary_verified = match primary_res {
                Ok(msg) => run_bounded_verify(msg, &verify_response).await,
                Err(_) => Err(VerifyFailure::TimeoutOrEmpty),
            };
            match primary_verified {
                Ok((val, verified_bytes)) => {
                    drop(hedge_permit);
                    drop(hedge_guard);
                    VerifiedHedgeOutcome {
                        peer_id: primary_peer_id,
                        result: Ok(val),
                        verified_bytes,
                        rtt: primary_rtt,
                        winning_budget: response_budget,
                    }
                }
                Err(failure) => {
                    // Primary failed or sent invalid data; penalize it immediately, release its
                    // local budget reservation (mailbox frames retain their own Arc clone until
                    // drained), and await hedge.
                    drop(response_budget);
                    record_immediate_failure(peers, primary_peer_id, failure, primary_rtt);
                    let hedge_res = hedge_fut.await;
                    let hedge_rtt = hedge_start.elapsed();
                    drop(hedge_permit);
                    drop(hedge_guard);
                    let hedge_outcome = match hedge_res {
                        Ok(msg) => run_bounded_verify(msg, &verify_response).await,
                        Err(_) => Err(VerifyFailure::TimeoutOrEmpty),
                    };
                    match hedge_outcome {
                        Ok((val, verified_bytes)) => {
                            SNAP_TELEMETRY.record_hedge_won();
                            VerifiedHedgeOutcome {
                                peer_id: hedge_peer_id,
                                result: Ok(val),
                                verified_bytes,
                                rtt: hedge_rtt,
                                winning_budget: hedge_budget_hold,
                            }
                        }
                        Err(VerifyFailure::TimeoutOrEmpty)
                            if matches!(
                                failure,
                                VerifyFailure::StaleRootMismatch
                                    | VerifyFailure::StaleEmptyResponse
                            ) =>
                        {
                            // Record the hedge's timeout, but return the primary's stale-root
                            // evidence so callers advance their stale-deferral budget.
                            record_immediate_failure(
                                peers,
                                hedge_peer_id,
                                VerifyFailure::TimeoutOrEmpty,
                                hedge_rtt,
                            );
                            VerifiedHedgeOutcome {
                                peer_id: primary_peer_id,
                                result: Err(failure),
                                verified_bytes: 0,
                                rtt: primary_rtt,
                                winning_budget: None,
                            }
                        }
                        Err(h_failure) => VerifiedHedgeOutcome {
                            peer_id: hedge_peer_id,
                            result: Err(h_failure),
                            verified_bytes: 0,
                            rtt: hedge_rtt,
                            winning_budget: None,
                        },
                    }
                }
            }
        }
        FirstFinished::Hedge(hedge_res) => {
            let hedge_rtt = hedge_start.elapsed();
            drop(hedge_permit);
            drop(hedge_guard);
            let hedge_verified = match hedge_res {
                Ok(msg) => run_bounded_verify(msg, &verify_response).await,
                Err(_) => Err(VerifyFailure::TimeoutOrEmpty),
            };
            match hedge_verified {
                Ok((val, verified_bytes)) => {
                    // Verified hedge beat the lingering primary; cancel primary and nudge its RTT.
                    drop(primary_permit);
                    drop(primary_guard);
                    peers.snap_scheduler.record_straggler_preempted(
                        primary_peer_id,
                        primary_start.elapsed(),
                        Instant::now(),
                    );
                    SNAP_TELEMETRY.record_hedge_won();
                    VerifiedHedgeOutcome {
                        peer_id: hedge_peer_id,
                        result: Ok(val),
                        verified_bytes,
                        rtt: hedge_rtt,
                        winning_budget: hedge_budget_hold,
                    }
                }
                Err(h_failure) => {
                    // Hedge failed or sent invalid data; release its local budget reservation
                    // immediately (mailbox frames retain their own Arc clone until drained),
                    // quarantine/penalize hedge, and keep primary!
                    drop(hedge_budget_hold);
                    record_immediate_failure(peers, hedge_peer_id, h_failure, hedge_rtt);
                    let primary_res = primary_fut.await;
                    let primary_rtt = primary_start.elapsed();
                    drop(primary_permit);
                    drop(primary_guard);
                    let primary_outcome = match primary_res {
                        Ok(msg) => run_bounded_verify(msg, &verify_response).await,
                        Err(_) => Err(VerifyFailure::TimeoutOrEmpty),
                    };
                    match primary_outcome {
                        Ok((val, verified_bytes)) => VerifiedHedgeOutcome {
                            peer_id: primary_peer_id,
                            result: Ok(val),
                            verified_bytes,
                            rtt: primary_rtt,
                            winning_budget: response_budget,
                        },
                        Err(VerifyFailure::TimeoutOrEmpty)
                            if matches!(
                                h_failure,
                                VerifyFailure::StaleRootMismatch
                                    | VerifyFailure::StaleEmptyResponse
                            ) =>
                        {
                            record_immediate_failure(
                                peers,
                                primary_peer_id,
                                VerifyFailure::TimeoutOrEmpty,
                                primary_rtt,
                            );
                            VerifiedHedgeOutcome {
                                peer_id: hedge_peer_id,
                                result: Err(h_failure),
                                verified_bytes: 0,
                                rtt: hedge_rtt,
                                winning_budget: None,
                            }
                        }
                        Err(p_failure) => VerifiedHedgeOutcome {
                            peer_id: primary_peer_id,
                            result: Err(p_failure),
                            verified_bytes: 0,
                            rtt: primary_rtt,
                            winning_budget: None,
                        },
                    }
                }
            }
        }
    }
}

pub(crate) fn record_worker_feedback(
    peers: &PeerHandler,
    peer_id: H256,
    outcome: WorkerOutcome,
) -> Result<(), SnapError> {
    let now = Instant::now();
    match outcome {
        WorkerOutcome::Verified {
            verified_bytes,
            rtt,
        } => {
            peers
                .snap_scheduler
                .record_success(peer_id, verified_bytes, rtt, now);
            SNAP_TELEMETRY.record_verified_network_bytes(verified_bytes);
            peers.peer_table.record_success(peer_id)?;
        }
        WorkerOutcome::TimeoutOrEmpty { rtt } => {
            peers
                .snap_scheduler
                .record_timeout_or_empty(peer_id, rtt, now);
            peers.peer_table.record_failure(peer_id)?;
        }
        WorkerOutcome::StaleRootMismatch => {}
        WorkerOutcome::InvalidProof => {
            peers.snap_scheduler.record_invalid_proof(peer_id, now);
            peers.peer_table.record_critical_failure(peer_id)?;
        }
    }
    Ok(())
}

/// When all work is in flight, wait for a response instead of repeatedly
/// asking the peer-table actor for a permit we would immediately drop.
/// If peers were busy, wake on the first result or retry selection after
/// 10 ms (also covers having no connected peers yet).
pub(crate) async fn next_response<T>(
    rx: &mut tokio::sync::mpsc::Receiver<T>,
    wait_for_response: bool,
    peers_busy: bool,
) -> Option<T> {
    if wait_for_response {
        rx.recv().await
    } else if peers_busy {
        tokio::time::timeout(Duration::from_millis(10), rx.recv())
            .await
            .ok()
            .flatten()
    } else {
        rx.try_recv().ok()
    }
}

/// Metadata for requesting trie nodes
#[derive(Debug, Clone)]
pub struct RequestMetadata {
    pub hash: H256,
    pub path: Nibbles,
    /// What node is the parent of this node
    pub parent_path: Nibbles,
}

/// Error type for storage trie node requests (includes request ID for tracking)
#[derive(Debug, thiserror::Error)]
#[error("Storage trie node request {request_id} failed: {source}")]
pub struct RequestStorageTrieNodesError {
    pub request_id: u64,
    #[source]
    pub source: SnapError,
}

/// An authenticated storage response. Only the last contract in a bulk
/// request can have a partial trie.
struct VerifiedStorage {
    slots: usize,
    nodes: Vec<TrieNode>,
    range_end: Option<H256>,
}

impl VerifiedStorage {
    fn len(&self) -> usize {
        self.slots
    }
}

/// Proof branches can name children that have not arrived yet. Healing
/// assumes every stored parent has all its children. Hold boundary nodes
/// until a contract downloaded from zero finishes on this same pivot.
/// On pivot rotation, memory pressure or a proof-only response, discard
/// the deferred parents and let normal storage healing fill the gaps.
#[derive(Default)]
struct RangeBoundaries {
    pending: HashMap<usize, BTreeMap<Nibbles, Vec<u8>>>,
    count: usize,
}

impl RangeBoundaries {
    fn take(&mut self, index: usize) -> Option<BTreeMap<Nibbles, Vec<u8>>> {
        let edges = self.pending.remove(&index)?;
        self.count = self.count.saturating_sub(edges.len());
        Some(edges)
    }

    fn stage(
        &mut self,
        index: usize,
        start: H256,
        end: H256,
        done: bool,
        mut nodes: Vec<TrieNode>,
    ) -> (Vec<TrieNode>, bool) {
        // Bound the aggregate number of retained edge nodes across contracts.
        // An RLP branch with 16 hash references is about 530 bytes.
        const MAX_EDGES: usize = 128 * 1024;
        if nodes.is_empty() {
            let had_pending = self.take(index).is_some();
            return (nodes, had_pending);
        }
        if start.is_zero() {
            self.pending.entry(index).or_default();
        }
        let left = Nibbles::from_bytes(&start.0);
        let right = Nibbles::from_bytes(&end.0);
        let mut pending = self.pending.get_mut(&index);
        let pending_was_none = pending.is_none();
        let mut had_edge = false;
        nodes.retain_mut(|(path, bytes)| {
            let lo = path.compare_prefix(&left);
            let hi = path.compare_prefix(&right);
            if lo.is_lt() || hi.is_gt() {
                // Peers may overrun an interval by a leaf. Its owner will
                // supply it, potentially under a different pivot.
                return false;
            }
            if lo.is_eq() || hi.is_eq() {
                had_edge = true;
                if let Some(edges) = &mut pending
                    && edges.insert(path.clone(), std::mem::take(bytes)).is_none()
                {
                    self.count = self.count.saturating_add(1);
                }
                // Invalidate any older parent before healing can trust it.
                bytes.clear();
            }
            true
        });
        // P0-4 / P2-2: Always publish completed boundaries BEFORE checking eviction so a complete
        // group never has its root invalidated and discarded! If an incomplete group's edges
        // are evicted (or were never retained due to earlier eviction / resumed fragment with no
        // pending edge map), signal `evicted = true` so the caller forces healing and never
        // certifies `verified_storage_roots`.
        let mut evicted = false;
        if done {
            if let Some(edges) = self.take(index) {
                nodes.extend(edges);
            } else if had_edge {
                evicted = true;
            }
        } else {
            if had_edge && pending_was_none {
                evicted = true;
            }
            if self.count > MAX_EDGES {
                self.take(index);
                evicted = true;
            }
        }
        (nodes, evicted)
    }
}

#[cfg(test)]
#[derive(Default)]
struct StorageBatch {
    updates: ethrex_storage::store::StorageUpdates,
    nodes: usize,
    slots: usize,
}

#[cfg(test)]
impl StorageBatch {
    async fn push(
        &mut self,
        writer: &tokio::sync::mpsc::Sender<Self>,
        accounts: &[H256],
        nodes: Vec<TrieNode>,
        slots: usize,
    ) -> Result<(), SnapError> {
        // Shared roots need identical nodes under each account prefix. Move
        // the original vector on the common single-account path.
        let Some((&last, others)) = accounts.split_last() else {
            return Err(SnapError::NoAccountHashes);
        };
        for &account in others {
            self.add(writer, account, nodes.clone(), slots).await?;
        }
        self.add(writer, last, nodes, slots).await
    }

    async fn add(
        &mut self,
        writer: &tokio::sync::mpsc::Sender<Self>,
        account: H256,
        nodes: Vec<TrieNode>,
        slots: usize,
    ) -> Result<(), SnapError> {
        self.nodes += nodes.len();
        self.slots += slots;
        self.updates.push((account, nodes));
        if self.nodes >= 20_000 {
            self.flush(writer).await?;
        }
        Ok(())
    }

    async fn flush(&mut self, writer: &tokio::sync::mpsc::Sender<Self>) -> Result<(), SnapError> {
        if !self.updates.is_empty() {
            writer
                .send(std::mem::take(self))
                .await
                .map_err(|_| SnapError::InternalError("storage writer stopped".into()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
async fn write_verified_storage(
    store: &Store,
    mut batches: tokio::sync::mpsc::Receiver<StorageBatch>,
) -> Result<(), SnapError> {
    while let Some(mut batch) = batches.recv().await {
        METRICS
            .storage_tries_insert_start_time
            .lock()
            .await
            .get_or_insert_with(SystemTime::now);
        // Preserve write order within an account. Deferred parents must
        // follow invalidations from all fragments in this batch.
        batch.updates.sort_by_key(|(account, _)| *account);
        let write_start = Instant::now();
        store.write_storage_trie_nodes_batch(batch.updates).await?;
        SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
        SNAP_TELEMETRY.record_persisted_slots(batch.slots as u64);
        METRICS.storage_leaves_inserted.inc_by(batch.slots as u64);
    }
    *METRICS.storage_tries_insert_end_time.lock().await = Some(SystemTime::now());
    Ok(())
}

struct StorageTaskResult {
    start_index: usize,
    account_storages: Vec<VerifiedStorage>,
    peer_id: H256,
    outcome: WorkerOutcome,
    remaining_start: usize,
    remaining_end: usize,
    remaining_hash_range: (H256, Option<H256>),
    // The start_hash of the original task. Distinct from remaining_hash_range.0,
    // which is the worker's advancing pointer (zero on full completion). Needed
    // by the response handler to match the completed interval unambiguously.
    task_start_hash: H256,
    rep_gen: usize,
    proof_mismatch: bool,
    empty_response: bool,
    empty_interval_verified: bool,
}

/// Summary metrics returned by one trie-backed storage download round so callers can
/// enforce bounded no-progress fallback independent of pending account count (P0-2).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct TrieStorageRoundStats {
    pub slots_downloaded: u64,
    pub accounts_completed: u64,
    pub accounts_deferred: u64,
}

#[derive(Debug)]
struct StorageTask {
    start_index: usize,
    end_index: usize,
    start_hash: H256,
    // end_hash is None if the task is for the first big storage request
    end_hash: Option<H256>,
}

/// Most storage roots have one owner. Allocate a list only for shared roots.
enum StorageOwners {
    One(H256),
    Shared(Vec<H256>),
}

impl StorageOwners {
    fn push(&mut self, account: H256) {
        match self {
            Self::One(first) => *self = Self::Shared(vec![*first, account]),
            Self::Shared(accounts) => accounts.push(account),
        }
    }

    fn accounts(&self) -> &[H256] {
        match self {
            Self::One(account) => std::slice::from_ref(account),
            Self::Shared(accounts) => accounts,
        }
    }
}

struct StorageGroup {
    root: H256,
    owners: StorageOwners,
}

struct GroupedStorageAccounts {
    groups: Vec<StorageGroup>,
    has_intervals: bool,
    stale_empty_or_deleted: Vec<H256>,
    reused_accounts: Vec<H256>,
}

/// Collect in address order. Only shared roots need sorting. Preserve the
/// original descending fanout and ascending first-address tie break.
/// Skips accounts that were deleted (`Ok(None)`) or became empty (`EMPTY_TRIE_HASH`),
/// returning them in `stale_empty_or_deleted` so callers remove them from pending ranges (P1-4),
/// and already-verified unchanged accounts in `reused_accounts` (P1).
/// When `revalidate_roots` is `true`, always queries `lookup` so deleted/mutated cached roots
/// from earlier pivots are pruned/updated immediately post-healing (P1-1).
fn group_storage_accounts(
    roots: &AccountStorageRoots,
    revalidate_roots: bool,
    mut lookup: impl FnMut(H256) -> Result<Option<H256>, SnapError>,
) -> Result<GroupedStorageAccounts, SnapError> {
    let mut has_intervals = false;
    let mut stale_empty_or_deleted = Vec::new();
    let mut reused_accounts = Vec::new();
    let mut groups = IndexMap::<H256, StorageOwners>::new();
    for (&account, (known_root, intervals)) in &roots.accounts_with_storage_root {
        let root = if revalidate_roots {
            match lookup(account)? {
                Some(root) => root,
                None => {
                    stale_empty_or_deleted.push(account);
                    continue;
                }
            }
        } else {
            match known_root {
                Some(root) => *root,
                None => match lookup(account)? {
                    Some(root) => root,
                    None => {
                        stale_empty_or_deleted.push(account);
                        continue;
                    }
                },
            }
        };
        if root == *EMPTY_TRIE_HASH {
            stale_empty_or_deleted.push(account);
            continue;
        }
        if intervals.is_empty() && roots.is_verified_for_root(account, root) {
            reused_accounts.push(account);
            continue;
        }
        has_intervals |= !intervals.is_empty();
        groups
            .entry(root)
            .and_modify(|owners| owners.push(account))
            .or_insert(StorageOwners::One(account));
    }
    let mut ordered = Vec::with_capacity(groups.len());
    let mut shared = Vec::new();
    for (root, owners) in groups {
        let group = StorageGroup { root, owners };
        match group.owners {
            StorageOwners::One(_) => ordered.push(group),
            StorageOwners::Shared(_) => shared.push(group),
        }
    }
    shared.sort_by_key(|group| std::cmp::Reverse(group.owners.accounts().len()));
    let shared_count = shared.len();
    ordered.extend(shared);
    ordered.rotate_right(shared_count);
    Ok(GroupedStorageAccounts {
        groups: ordered,
        has_intervals,
        stale_empty_or_deleted,
        reused_accounts,
    })
}

// A pivot change can make another account the first owner of a shared
// root. Continue the intervals on the account that actually owns them.
fn interval_owner(roots: &AccountStorageRoots, accounts: &[H256]) -> Option<H256> {
    accounts.iter().copied().find(|account| {
        roots
            .accounts_with_storage_root
            .get(account)
            .is_some_and(|(_, ivs)| !ivs.is_empty())
    })
}

/// Return false when a sibling already drained this group's intervals.
fn clear_completed_interval(
    account_storage_roots: &mut AccountStorageRoots,
    accounts: &[H256],
    done: &mut bool,
    interval: (H256, H256),
) -> Result<bool, SnapError> {
    let acc_hash = interval_owner(account_storage_roots, accounts);
    let Some(acc_hash) = acc_hash else {
        return Ok(false);
    };
    let (_, old_intervals) = account_storage_roots
        .accounts_with_storage_root
        .get_mut(&acc_hash)
        .ok_or_else(|| {
            SnapError::InternalError(
                "Tried to get the old download intervals for an account but did not find them"
                    .to_owned(),
            )
        })?;
    let pos = old_intervals
        .iter()
        .position(|iv| *iv == interval)
        .ok_or_else(|| {
            SnapError::InternalError(
                "Could not find an old interval that we were tracking".to_owned(),
            )
        })?;
    old_intervals.swap_remove(pos);
    if old_intervals.is_empty() {
        *done = true;
        account_storage_roots
            .healed_accounts
            .extend(accounts.iter().copied());
    }
    Ok(true)
}

/// Download verified account ranges to snapshot files.
pub async fn request_account_range(
    peers: &mut PeerHandler,
    start: H256,
    limit: H256,
    account_state_snapshots_dir: &Path,
    pivot_header: &mut BlockHeader,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &std::sync::Arc<tokio::sync::RwLock<crate::sync::SyncDiagnostics>>,
) -> Result<(), SnapError> {
    download_account_ranges(
        peers,
        start..=limit,
        account_state_snapshots_dir,
        pivot_header,
        block_sync_state,
        diagnostics,
        None,
        &mut None,
    )
    .await
    .map(|_| ())
}

/// Returns true only when every range used the original pivot.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_account_ranges(
    peers: &mut PeerHandler,
    range: std::ops::RangeInclusive<H256>,
    account_state_snapshots_dir: &Path,
    pivot_header: &mut BlockHeader,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &std::sync::Arc<tokio::sync::RwLock<crate::sync::SyncDiagnostics>>,
    metadata: Option<(&mut AccountStorageRoots, &mut CodeHashCollector)>,
    history: &mut Option<tokio::sync::oneshot::Receiver<crate::sync::AnchoredHistoryResult>>,
) -> Result<bool, SnapError> {
    download_account_ranges_inner(
        peers,
        range,
        Some(account_state_snapshots_dir),
        None,
        pivot_header,
        block_sync_state,
        diagnostics,
        metadata.map(|(storage, codes)| (Some(storage), codes)),
        history,
    )
    .await
}

/// Download verified account ranges directly into 16-shard [`ParallelFlatAccountWriters`]
/// (zero RocksDB SST files) while optionally feeding verified storage accounts immediately
/// into an [`EarlyFlatStoragePipeline`].
///
/// Passing `None` for the `AccountStorageRoots` slot skips populating the 29M-entry in-memory
/// `accounts_with_storage_root` `BTreeMap` (~3.1 GiB RSS), letting the downstream sliding-window
/// bulk storage feeder stream contract accounts directly from on-disk flat staging shards.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_account_ranges_to_flat_staging(
    peers: &mut PeerHandler,
    range: std::ops::RangeInclusive<H256>,
    flat_writers: &ParallelFlatAccountWriters,
    early_storage: Option<&EarlyFlatStoragePipeline>,
    pivot_header: &mut BlockHeader,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &std::sync::Arc<tokio::sync::RwLock<crate::sync::SyncDiagnostics>>,
    metadata: Option<(Option<&mut AccountStorageRoots>, &mut CodeHashCollector)>,
    history: &mut Option<tokio::sync::oneshot::Receiver<crate::sync::AnchoredHistoryResult>>,
) -> Result<bool, SnapError> {
    download_account_ranges_inner(
        peers,
        range,
        None,
        Some((flat_writers, early_storage)),
        pivot_header,
        block_sync_state,
        diagnostics,
        metadata,
        history,
    )
    .await
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::expect_used,
    clippy::too_many_arguments
)]
async fn download_account_ranges_inner(
    peers: &mut PeerHandler,
    range: std::ops::RangeInclusive<H256>,
    account_state_snapshots_dir: Option<&Path>,
    flat_sink: Option<(
        &ParallelFlatAccountWriters,
        Option<&EarlyFlatStoragePipeline>,
    )>,
    pivot_header: &mut BlockHeader,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &std::sync::Arc<tokio::sync::RwLock<crate::sync::SyncDiagnostics>>,
    mut metadata: Option<(Option<&mut AccountStorageRoots>, &mut CodeHashCollector)>,
    history: &mut Option<tokio::sync::oneshot::Receiver<crate::sync::AnchoredHistoryResult>>,
) -> Result<bool, SnapError> {
    let mut single_pivot = true;
    let (start, limit) = range.into_inner();
    METRICS
        .current_step
        .set(CurrentStepValue::RequestingAccountRanges);
    // 1) split the range in chunks of same length
    let start_u256 = U256::from_big_endian(&start.0);
    let limit_u256 = U256::from_big_endian(&limit.0);

    let range = limit_u256 - start_u256;
    // Bounded by ACCOUNT_RANGE_CHUNK_COUNT (800), always fits in usize.
    let chunk_count =
        usize::try_from(U256::from(ACCOUNT_RANGE_CHUNK_COUNT).min(range.max(U256::one())))
            .expect("chunk_count bounded by ACCOUNT_RANGE_CHUNK_COUNT");
    let chunk_size = range / chunk_count;

    // list of tasks to be executed
    let mut tasks_queue_not_started = VecDeque::<(H256, H256)>::new();
    for i in 0..(chunk_count as u64) {
        let chunk_start_u256 = chunk_size * i + start_u256;
        // We subtract one because ranges are inclusive
        let chunk_end_u256 = chunk_start_u256 + chunk_size - 1u64;
        let chunk_start = H256::from_uint(&(chunk_start_u256));
        let chunk_end = H256::from_uint(&(chunk_end_u256));
        tasks_queue_not_started.push_back((chunk_start, chunk_end));
    }
    // Modify the last chunk to include the limit
    let last_task = tasks_queue_not_started
        .back_mut()
        .ok_or(SnapError::NoTasks)?;
    last_task.1 = limit;

    // 2) request the chunks from peers

    let mut downloaded_count = 0_u64;
    let mut chunk = Vec::new();
    if let Some(dir) = account_state_snapshots_dir {
        async_fs::ensure_dir_exists(dir).await?;
    }

    // Supervised worker result returned through `worker_set: JoinSet<AccountTaskResult>` (P2-4).
    struct AccountTaskResult {
        accounts: Vec<AccountRangeUnit>,
        peer_id: H256,
        outcome: WorkerOutcome,
        chunk_left: Option<(H256, H256)>,
        pivot_epoch: u64,
        _budget_permit: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
    }
    // P1-2: Every `AccountRange::decode` pre-counts elements and calls `reserve_exact` once (zero
    // reallocations!). Peak memory INCLUDING the live `1.5 MiB` decompressed buffer during decode
    // is `1.5 + 4.25 + 1.125 = 6.875 MiB <= 8.0 MiB` per message. Reserving `128 × 64 KiB = 8 MiB`
    // per primary worker and acquiring another `128 × 64 KiB = 8 MiB` on demand ONLY when a hedge
    // fires against `8,192 × 64 KiB = 512 MiB` unlocks 48 concurrent account workers (`384 MiB`
    // primaries + up to 16 simultaneous hedges = `512 MiB` exact ceiling) with ZERO extra RAM!
    const MAX_INFLIGHT_ACCOUNT_WORKERS: usize = 48;
    const ACCOUNT_RESPONSE_BUDGET_PERMITS: usize = 8_192; // 512 MiB in 64 KiB units
    const ACCOUNT_WORKER_PRIMARY_PERMITS: u32 = 128; // 8 MiB exact single-response peak
    const MAX_ABNORMAL_ACCOUNT_WORKER_FAILURES: usize = 16;
    let response_budget =
        std::sync::Arc::new(tokio::sync::Semaphore::new(ACCOUNT_RESPONSE_BUDGET_PERMITS));
    let mut worker_set = tokio::task::JoinSet::<AccountTaskResult>::new();
    let mut inflight_ranges: std::collections::HashMap<tokio::task::Id, (H256, H256)> =
        std::collections::HashMap::new();
    let mut abnormal_worker_failures = 0usize;
    let mut budget_busy = false;

    debug!("Starting to download account ranges from peers");

    *METRICS.account_tries_download_start_time.lock().await = Some(SystemTime::now());

    let mut serving_peers = std::collections::HashSet::new();
    let mut window = tokio::time::Instant::now();
    let mut window_start = 0;
    let mut telemetry_window_start = SNAP_TELEMETRY.snapshot();
    let mut failed_ranges = 0u64;
    let mut completed_tasks = 0;
    let mut chunk_file = 0;
    let mut last_update: SystemTime = SystemTime::now();
    let mut write_set = tokio::task::JoinSet::new();

    let mut peers_busy = false;

    loop {
        if let Some(rx) = history.as_mut() {
            match rx.try_recv() {
                Ok(hist) => {
                    block_sync_state.install_anchored_history(hist);
                    *history = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    worker_set.abort_all();
                    while let Some(result) = write_set.join_next().await {
                        result??;
                    }
                    return Err(SnapError::ValidationError(
                        "snap header download failed".into(),
                    ));
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
        }
        let done = completed_tasks >= chunk_count;
        if let Some(dir) = account_state_snapshots_dir
            && !chunk.is_empty()
            && (done || chunk.len() * size_of::<(H256, AccountState)>() >= RANGE_FILE_CHUNK_SIZE)
        {
            // Bound memory when sorting and writing snapshots lags behind the peers.
            if write_set.len() >= 2
                && let Some(result) = write_set.join_next().await
            {
                result??;
            }
            let path = get_account_state_snapshot_file(dir, chunk_file);
            let batch = std::mem::take(&mut chunk);
            let write_guard = crate::sync::snap_cycle_barrier(dir.parent().unwrap_or(dir))
                .read_owned()
                .await;
            write_set.spawn_blocking(move || {
                let _guard = write_guard;
                let write_start = Instant::now();
                let res = dump_accounts_to_file(&path, batch);
                SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
                res
            });
            chunk_file += 1;
        }
        if done {
            break;
        }

        if last_update
            .elapsed()
            .expect("Time shouldn't be in the past")
            >= Duration::from_secs(1)
        {
            METRICS
                .downloaded_account_tries
                .store(downloaded_count, Ordering::Relaxed);
            last_update = SystemTime::now();
            if window.elapsed() >= Duration::from_secs(10) {
                let elapsed = window.elapsed();
                let secs = elapsed.as_secs_f64();
                let snap_peers = peers
                    .peer_table
                    .peer_count_by_capabilities(SUPPORTED_SNAP_CAPABILITIES.to_vec())
                    .await
                    .ok();
                let telemetry_now = SNAP_TELEMETRY.snapshot();
                let report = telemetry_now.report_since(&telemetry_window_start, elapsed);
                let sched = peers.snap_scheduler.summary(Instant::now());
                tracing::info!(
                    ?snap_peers,
                    serving_peers = serving_peers.len(),
                    proven_peers = sched.proven_peers,
                    cooled_down_peers = sched.cooled_down_peers,
                    banned_peers = sched.banned_peers,
                    top_peer_bps = sched.top_peer_bps,
                    median_rtt_ms = sched.median_rtt_ms,
                    failed_ranges,
                    verified_accounts_per_sec =
                        ((downloaded_count - window_start) as f64 / secs) as u64,
                    network_bytes_per_sec = report.network_bytes_per_sec,
                    unique_verified_slots_per_sec = report.unique_verified_slots_per_sec,
                    persisted_slots_per_sec = report.persisted_slots_per_sec,
                    shared_root_dedup_slots = report.shared_root_dedup_slots,
                    wait_peer_ms = report.wait_peer_ms,
                    verify_cpu_ms = report.verify_cpu_ms,
                    disk_write_ms = report.disk_write_ms,
                    rebuild_ms = report.rebuild_ms,
                    healing_ms = report.healing_ms,
                    hedges_triggered = report.hedges_triggered,
                    hedges_won = report.hedges_won,
                    waiting_ranges = tasks_queue_not_started.len(),
                    writers = write_set.len(),
                    "Snap account download over the last interval"
                );
                serving_peers.clear();
                window_start = downloaded_count;
                telemetry_window_start = telemetry_now;
                window = tokio::time::Instant::now();
                failed_ranges = 0;
            }
        }

        let blocked_on_dispatch = tasks_queue_not_started.is_empty()
            || worker_set.len() >= MAX_INFLIGHT_ACCOUNT_WORKERS
            || budget_busy;
        let waiting_on_peers = blocked_on_dispatch || peers_busy;
        let wait_start = waiting_on_peers.then(Instant::now);
        let joined = if blocked_on_dispatch {
            if worker_set.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
                budget_busy = false;
                None
            } else if budget_busy {
                let res =
                    tokio::time::timeout(Duration::from_millis(50), worker_set.join_next_with_id())
                        .await
                        .ok()
                        .flatten();
                if res.is_none() {
                    budget_busy = false;
                }
                res
            } else {
                worker_set.join_next_with_id().await
            }
        } else if peers_busy {
            if worker_set.is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
                None
            } else {
                tokio::select! {
                    res = worker_set.join_next_with_id() => res,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => None,
                }
            }
        } else {
            worker_set.try_join_next_with_id()
        };
        if let Some(started) = wait_start {
            SNAP_TELEMETRY.record_wait_peer(started.elapsed());
        }
        let next = match joined {
            Some(Ok((task_id, res))) => {
                inflight_ranges.remove(&task_id);
                budget_busy = false;
                Some(res)
            }
            Some(Err(join_err)) => {
                let task_id = join_err.id();
                budget_busy = false;
                if let Some(range) = inflight_ranges.remove(&task_id) {
                    abnormal_worker_failures = abnormal_worker_failures.saturating_add(1);
                    warn!(
                        error = %join_err,
                        abnormal_worker_failures,
                        "Account range worker terminated abnormally; requeuing range"
                    );
                    if abnormal_worker_failures >= MAX_ABNORMAL_ACCOUNT_WORKER_FAILURES {
                        worker_set.abort_all();
                        while let Some(result) = write_set.join_next().await {
                            result??;
                        }
                        return Err(SnapError::ValidationError(format!(
                            "account range workers failed abnormally {abnormal_worker_failures} times: {join_err}"
                        )));
                    }
                    tasks_queue_not_started.push_back(range);
                }
                None
            }
            None => None,
        };
        if let Some(AccountTaskResult {
            accounts,
            peer_id,
            outcome,
            chunk_left: chunk_start_end,
            pivot_epoch: task_pivot_epoch,
            _budget_permit,
        }) = next
        {
            if let Some((chunk_start, chunk_end)) = chunk_start_end {
                if chunk_start <= chunk_end {
                    tasks_queue_not_started.push_back((chunk_start, chunk_end));
                } else {
                    completed_tasks += 1;
                }
            }
            if chunk_start_end.is_none() {
                completed_tasks += 1;
            }
            record_worker_feedback(peers, peer_id, outcome)?;
            if accounts.is_empty() {
                // An authenticated empty suffix or a boundary leaf past
                // this interval completes the range without a local leaf.
                if chunk_start_end.is_some_and(|(start, end)| start <= end) {
                    failed_ranges += 1;
                }
                continue;
            }

            serving_peers.insert(peer_id);
            downloaded_count += accounts.len() as u64;

            debug!(
                "Downloaded {} accounts from peer {} (current count: {downloaded_count})",
                accounts.len(),
                peer_id
            );
            if let Some((storage, codes)) = &mut metadata {
                let mut early_batch = Vec::new();
                for unit in &accounts {
                    if unit.account.code_hash != *EMPTY_KECCAK_HASH {
                        codes.add(unit.account.code_hash);
                    }
                    if unit.account.storage_root != *EMPTY_TRIE_HASH {
                        if let Some(storage) = storage.as_deref_mut() {
                            storage
                                .accounts_with_storage_root
                                .insert(unit.hash, (Some(unit.account.storage_root), Vec::new()));
                        }
                        if flat_sink.is_some_and(|(_, early)| early.is_some()) {
                            early_batch.push((unit.hash, unit.account.storage_root));
                        }
                    }
                }
                if !early_batch.is_empty()
                    && let Some((_, Some(early_pipe))) = flat_sink
                {
                    early_pipe.try_enqueue_for_epoch(task_pivot_epoch, early_batch);
                }
                codes
                    .flush_if_needed()
                    .await
                    .map_err(|err| SnapError::InternalError(err.to_string()))?;
            }
            if let Some((flat_writers, _)) = flat_sink {
                flat_writers
                    .push_accounts(accounts.into_iter().map(|unit| (unit.hash, unit.account)))
                    .await
                    .map_err(|err| SnapError::InternalError(err.to_string()))?;
            } else {
                chunk.extend(accounts.into_iter().map(|unit| (unit.hash, unit.account)));
            }
        }

        if tasks_queue_not_started.is_empty() {
            continue;
        }
        // A pivot update also needs a free peer. Never hold a request
        // permit while waiting on the history barrier or updating the pivot.
        if block_is_stale(pivot_header) {
            debug!("Pivot became stale during account range download, updating pivot");
            if let Some(rx) = history.take() {
                let Ok(hist) = rx.await else {
                    while let Some(result) = write_set.join_next().await {
                        result??;
                    }
                    return Err(SnapError::ValidationError(
                        "snap header download failed".into(),
                    ));
                };
                block_sync_state.install_anchored_history(hist);
            }
            single_pivot = false;
            *pivot_header = update_pivot(
                pivot_header.number,
                pivot_header.timestamp,
                peers,
                block_sync_state,
                diagnostics,
            )
            .await
            .map_err(|err| SnapError::PivotUpdate(Box::new(err)))?;
            if let Some((_, Some(early_pipe))) = flat_sink {
                early_pipe.update_pivot(pivot_header.clone());
            }
        }

        if tasks_queue_not_started.is_empty()
            || worker_set.len() >= MAX_INFLIGHT_ACCOUNT_WORKERS
            || budget_busy
        {
            continue;
        }

        let Some((peer_id, connection, permit, mut tuning, sched_guard)) = peers
            .select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES)
            .await
            .inspect_err(|err| warn!(%err, "Error requesting a peer for account range"))
            .unwrap_or(None)
        else {
            if !peers_busy {
                trace!("We are missing peers in request_account_range");
            }
            peers_busy = true;
            continue;
        };
        peers_busy = false;
        // P1-4: Align outgoing `GetAccountRange.response_bytes` to <= 1 MiB so even compact slim
        // EOA ranges fit comfortably inside `MAX_ACCEPTED_ACCOUNTS_PER_RESP = 32,768`.
        tuning.response_bytes = tuning.response_bytes.min(MAX_ACCOUNT_RANGE_REQUEST_BYTES);

        // Charge the exact codec-enforced worst-case primary decoded footprint (8 MiB); hedges
        // acquire an additional 8 MiB on demand from the same shared `response_budget`.
        let Ok(budget_permit) = std::sync::Arc::clone(&response_budget)
            .try_acquire_many_owned(ACCOUNT_WORKER_PRIMARY_PERMITS)
        else {
            budget_busy = true;
            continue;
        };

        let Some((chunk_start, chunk_end)) = tasks_queue_not_started.pop_front() else {
            continue;
        };

        let worker_peers = peers.clone();
        let state_root = pivot_header.state_root;
        let dispatch_epoch = flat_sink
            .and_then(|(_, early)| early)
            .map_or(0, |early| early.current_epoch());

        let worker_budget = std::sync::Arc::new(budget_permit);
        let worker_hedge_budget = (
            std::sync::Arc::clone(&response_budget),
            ACCOUNT_WORKER_PRIMARY_PERMITS,
        );
        let abort_handle = worker_set.spawn(async move {
            let (accounts, final_peer_id, outcome, chunk_left, winning_budget) =
                request_account_range_worker(
                    worker_peers,
                    peer_id,
                    connection,
                    permit,
                    sched_guard,
                    tuning,
                    chunk_start,
                    chunk_end,
                    state_root,
                    worker_budget,
                    worker_hedge_budget,
                )
                .await;
            AccountTaskResult {
                accounts,
                peer_id: final_peer_id,
                outcome,
                chunk_left,
                pivot_epoch: dispatch_epoch,
                _budget_permit: winning_budget,
            }
        });
        inflight_ranges.insert(abort_handle.id(), (chunk_start, chunk_end));
    }

    while let Some(result) = write_set.join_next().await {
        result??;
    }

    METRICS
        .downloaded_account_tries
        .store(downloaded_count, Ordering::Relaxed);
    *METRICS.account_tries_download_end_time.lock().await = Some(SystemTime::now());

    Ok(single_pivot)
}

/// Requests bytecodes for the given code hashes
/// Returns the bytecodes or None if:
/// - There are no available peers (the node just started up or was rejected by all other nodes)
/// - No peer returned a valid response in the given time and retry limits
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
pub async fn request_bytecodes(
    peers: &mut PeerHandler,
    all_bytecode_hashes: &[H256],
) -> Result<Option<Vec<Bytes>>, SnapError> {
    const MAX_BYTECODES_REQUEST_SIZE: usize = 100;
    if all_bytecode_hashes.is_empty() {
        return Ok(Some(Vec::new()));
    }
    // Keep each task within the wire request size, including the final partial batch.
    // Track exact indices so honest servers that skip unavailable hashes (per snap/1 spec)
    // have their returned subsequence accepted while only omitted indices are re-queued.
    let mut tasks_queue_not_started: VecDeque<Vec<usize>> = (0..all_bytecode_hashes.len())
        .step_by(MAX_BYTECODES_REQUEST_SIZE)
        .map(|start| {
            (start..(start + MAX_BYTECODES_REQUEST_SIZE).min(all_bytecode_hashes.len())).collect()
        })
        .collect();
    let chunk_count = tasks_queue_not_started.len();

    // 2) request the chunks from peers
    let mut downloaded_count = 0_u64;
    let mut all_bytecodes = vec![Bytes::new(); all_bytecode_hashes.len()];

    // channel to send the tasks to the peers
    struct TaskResult {
        matched: Vec<(usize, Bytes)>,
        peer_id: H256,
        outcome: WorkerOutcome,
        missing_indices: Vec<usize>,
    }
    let (task_sender, mut task_receiver) = tokio::sync::mpsc::channel::<TaskResult>(1000);

    debug!("Starting to download bytecodes from peers");

    METRICS
        .bytecodes_to_download
        .fetch_add(all_bytecode_hashes.len() as u64, Ordering::Relaxed);

    let mut completed_tasks = 0;

    let mut peers_busy = false;

    loop {
        if completed_tasks >= chunk_count {
            break;
        }
        let waiting_on_peers = tasks_queue_not_started.is_empty() || peers_busy;
        let wait_start = waiting_on_peers.then(Instant::now);
        let next = next_response(
            &mut task_receiver,
            tasks_queue_not_started.is_empty(),
            peers_busy,
        )
        .await;
        if let Some(started) = wait_start {
            SNAP_TELEMETRY.record_wait_peer(started.elapsed());
        }
        if let Some(result) = next {
            let TaskResult {
                matched,
                peer_id,
                outcome,
                missing_indices,
            } = result;

            debug!(
                "Downloaded {} bytecodes from peer {peer_id} (current count: {downloaded_count})",
                matched.len(),
            );

            if !missing_indices.is_empty() {
                tasks_queue_not_started.push_back(missing_indices);
            } else {
                completed_tasks += 1;
            }
            record_worker_feedback(peers, peer_id, outcome)?;
            if matched.is_empty() {
                continue;
            }

            downloaded_count += matched.len() as u64;

            for (idx, bytecode) in matched {
                all_bytecodes[idx] = bytecode;
            }
        }

        if tasks_queue_not_started.is_empty() {
            continue;
        }
        let Some((peer_id, connection, permit, tuning, sched_guard)) = peers
            .select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES)
            .await
            .inspect_err(|err| warn!(%err, "Error requesting a peer for bytecodes"))
            .unwrap_or(None)
        else {
            if !peers_busy {
                trace!("We are missing peers in request_bytecodes");
            }
            peers_busy = true;
            continue;
        };
        peers_busy = false;

        let Some(indices_to_request) = tasks_queue_not_started.pop_front() else {
            continue;
        };

        let tx = task_sender.clone();
        let worker_peers = peers.clone();

        let hashes_to_request: Vec<H256> = indices_to_request
            .iter()
            .map(|&idx| all_bytecode_hashes[idx])
            .collect();

        tokio::spawn(async move {
            debug!(
                "Requesting {} bytecodes from peer {peer_id}",
                hashes_to_request.len()
            );
            let verified = send_hedged_snap_request(
                &worker_peers,
                &SUPPORTED_SNAP_CAPABILITIES,
                peer_id,
                connection,
                permit,
                sched_guard,
                tuning,
                None,
                None,
                |request_id, response_bytes| {
                    RLPxMessage::GetByteCodes(GetByteCodes {
                        id: request_id,
                        hashes: hashes_to_request.clone(),
                        bytes: response_bytes,
                    })
                },
                |msg| {
                    let RLPxMessage::ByteCodes(ByteCodes { id: _, codes }) = msg else {
                        return Err(VerifyFailure::TimeoutOrEmpty);
                    };
                    if codes.is_empty() {
                        return Err(VerifyFailure::TimeoutOrEmpty);
                    }
                    if codes.len() > hashes_to_request.len() {
                        return Err(VerifyFailure::InvalidProof);
                    }
                    let verify_start = Instant::now();
                    let wire_bytes = codes.length() as u64;
                    let mut matched = Vec::with_capacity(codes.len());
                    let mut missing = Vec::new();
                    let mut cursor = 0usize;
                    for code in codes {
                        let code_hash = ethrex_common::utils::keccak(&code);
                        let mut found = false;
                        while cursor < hashes_to_request.len() {
                            if hashes_to_request[cursor] == code_hash {
                                matched.push((indices_to_request[cursor], code));
                                cursor += 1;
                                found = true;
                                break;
                            }
                            missing.push(indices_to_request[cursor]);
                            cursor += 1;
                        }
                        if !found {
                            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                            return Err(VerifyFailure::InvalidProof);
                        }
                    }
                    while cursor < indices_to_request.len() {
                        missing.push(indices_to_request[cursor]);
                        cursor += 1;
                    }
                    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                    Ok(((matched, missing), wire_bytes))
                },
            )
            .await;

            let (matched, missing_indices, outcome) = match verified.result {
                Ok((matched, missing)) => (
                    matched,
                    missing,
                    WorkerOutcome::Verified {
                        verified_bytes: verified.verified_bytes,
                        rtt: verified.rtt,
                    },
                ),
                Err(VerifyFailure::InvalidProof) => {
                    (Vec::new(), indices_to_request, WorkerOutcome::InvalidProof)
                }
                Err(
                    VerifyFailure::TimeoutOrEmpty
                    | VerifyFailure::EmptyResponse
                    | VerifyFailure::StaleEmptyResponse
                    | VerifyFailure::StaleRootMismatch,
                ) => (
                    Vec::new(),
                    indices_to_request,
                    WorkerOutcome::TimeoutOrEmpty { rtt: verified.rtt },
                ),
            };

            let result = TaskResult {
                matched,
                peer_id: verified.peer_id,
                outcome,
                missing_indices,
            };
            tx.send(result).await.ok();
        });
    }

    METRICS
        .downloaded_bytecodes
        .fetch_add(downloaded_count, Ordering::Relaxed);
    debug!(
        "Finished downloading bytecodes, total bytecodes: {}",
        all_bytecode_hashes.len()
    );

    Ok(Some(all_bytecodes))
}

/// Best-effort, cancellable bytecode fetcher for speculative background downloads.
///
/// Unlike `request_bytecodes`, this bounds empty/failed retries per chunk (`max_failures_per_chunk`)
/// and exits immediately on `cancel`, so obsolete or abandoned-fork contract hashes can NEVER
/// stall final pivot activation. Returns all cryptographically verified `(code_hash, bytecode)`
/// pairs downloaded before completion or cancellation.
pub(crate) async fn request_bytecodes_speculative(
    peers: &mut PeerHandler,
    all_bytecode_hashes: &[H256],
    max_failures_per_chunk: u8,
    cancel: &CancellationToken,
) -> Result<Vec<(H256, Bytes)>, SnapError> {
    if all_bytecode_hashes.is_empty() || cancel.is_cancelled() {
        return Ok(Vec::new());
    }

    struct SpecTaskResult {
        matched: Vec<(usize, Bytes)>,
        missing_indices: Vec<usize>,
        peer_id: H256,
        outcome: WorkerOutcome,
        failures: u8,
    }

    // P1-10: Partition wire requests to 100 hashes (matching `request_bytecodes`), NOT the
    // 50,000-hash disk batch size, with bounded concurrency and tracked worker JoinSet so
    // cancellation immediately drops in-flight peer permits (P2-4).
    const SPECULATIVE_WIRE_BATCH_SIZE: usize = 100;
    const MAX_SPEC_INFLIGHT: usize = 96;

    let mut tasks_queue_not_started: VecDeque<(Vec<usize>, u8)> = (0..all_bytecode_hashes.len())
        .step_by(SPECULATIVE_WIRE_BATCH_SIZE)
        .map(|start| {
            let end = start
                .saturating_add(SPECULATIVE_WIRE_BATCH_SIZE)
                .min(all_bytecode_hashes.len());
            ((start..end).collect(), 0)
        })
        .collect();

    let mut verified: Vec<(H256, Bytes)> = Vec::with_capacity(all_bytecode_hashes.len());
    let (task_sender, mut task_receiver) = tokio::sync::mpsc::channel::<SpecTaskResult>(64);
    let mut workers: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let mut inflight = 0usize;
    let mut peers_busy = false;
    let mut downloaded_count = 0u64;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        if tasks_queue_not_started.is_empty() && inflight == 0 {
            break;
        }

        let wait_resp = tasks_queue_not_started.is_empty() || inflight >= MAX_SPEC_INFLIGHT;
        let maybe_res = if wait_resp {
            tokio::select! {
                _ = cancel.cancelled() => break,
                res = task_receiver.recv() => res,
            }
        } else if peers_busy {
            tokio::select! {
                _ = cancel.cancelled() => break,
                res = tokio::time::timeout(Duration::from_millis(10), task_receiver.recv()) => {
                    res.ok().flatten()
                }
            }
        } else {
            task_receiver.try_recv().ok()
        };

        let _ = workers.try_join_next();

        if let Some(SpecTaskResult {
            matched,
            missing_indices,
            peer_id,
            outcome,
            failures,
        }) = maybe_res
        {
            inflight = inflight.saturating_sub(1);
            record_worker_feedback(peers, peer_id, outcome)?;
            if matched.is_empty() {
                let next_failures = failures.saturating_add(1);
                if !missing_indices.is_empty() && next_failures < max_failures_per_chunk {
                    tasks_queue_not_started.push_back((missing_indices, next_failures));
                } else if !missing_indices.is_empty() {
                    debug!(
                        remaining = missing_indices.len(),
                        failures = next_failures,
                        "Dropping speculative bytecode chunk after bounded retries"
                    );
                }
            } else {
                downloaded_count = downloaded_count
                    .saturating_add(u64::try_from(matched.len()).unwrap_or(u64::MAX));
                for (idx, bytecode) in matched {
                    if let Some(&hash) = all_bytecode_hashes.get(idx) {
                        verified.push((hash, bytecode));
                    }
                }
                if !missing_indices.is_empty() {
                    let next_failures = failures.saturating_add(1);
                    if next_failures < max_failures_per_chunk {
                        tasks_queue_not_started.push_back((missing_indices, next_failures));
                    }
                }
            }
        }

        if cancel.is_cancelled()
            || tasks_queue_not_started.is_empty()
            || inflight >= MAX_SPEC_INFLIGHT
        {
            continue;
        }

        let Some((peer_id, mut connection, permit, tuning, sched_guard)) = peers
            .select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES)
            .await
            .inspect_err(|err| warn!(%err, "Error requesting a peer for speculative bytecodes"))
            .unwrap_or(None)
        else {
            peers_busy = true;
            continue;
        };
        peers_busy = false;

        let Some((indices_to_request, failures)) = tasks_queue_not_started.pop_front() else {
            continue;
        };

        let tx = task_sender.clone();
        let hashes_to_request: Vec<H256> = indices_to_request
            .iter()
            .filter_map(|&idx| all_bytecode_hashes.get(idx).copied())
            .collect();
        inflight = inflight.saturating_add(1);
        workers.spawn(async move {
            let req_start = Instant::now();
            let request = RLPxMessage::GetByteCodes(GetByteCodes {
                id: rand::random(),
                hashes: hashes_to_request.clone(),
                bytes: tuning.response_bytes,
            });
            let response = connection.outgoing_request(request, tuning.timeout).await;
            drop(permit);
            drop(sched_guard);
            let rtt = req_start.elapsed();

            // Speculative background bytecode requests may include obsolete/abandoned-fork
            // code hashes that honest peers legitimately omit or reply empty for; NEVER cool
            // down honest peers in the shared scheduler for unavailable speculative hashes.
            let (matched, missing_indices, outcome) = match response {
                Ok(RLPxMessage::ByteCodes(ByteCodes { id: _, codes })) if !codes.is_empty() => {
                    let verify_start = Instant::now();
                    let mut matched = Vec::with_capacity(codes.len());
                    let mut missing = Vec::new();
                    let mut verified_bytes = 0u64;
                    let mut cursor = 0usize;
                    let mut invalid_hash = false;
                    for code in codes {
                        let code_hash = ethrex_common::utils::keccak(&code);
                        let mut found = false;
                        while let (Some(&expected_hash), Some(&req_idx)) = (
                            hashes_to_request.get(cursor),
                            indices_to_request.get(cursor),
                        ) {
                            if expected_hash == code_hash {
                                verified_bytes = verified_bytes
                                    .saturating_add(u64::try_from(code.len()).unwrap_or(u64::MAX));
                                matched.push((req_idx, code));
                                cursor = cursor.saturating_add(1);
                                found = true;
                                break;
                            }
                            missing.push(req_idx);
                            cursor = cursor.saturating_add(1);
                        }
                        if !found {
                            invalid_hash = true;
                            break;
                        }
                    }
                    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                    if invalid_hash {
                        (Vec::new(), indices_to_request, WorkerOutcome::InvalidProof)
                    } else {
                        if let Some(rest) = indices_to_request.get(cursor..) {
                            missing.extend_from_slice(rest);
                        }
                        let outcome = if matched.is_empty() {
                            WorkerOutcome::StaleRootMismatch
                        } else {
                            WorkerOutcome::Verified {
                                verified_bytes,
                                rtt,
                            }
                        };
                        (matched, missing, outcome)
                    }
                }
                Ok(RLPxMessage::ByteCodes(ByteCodes { .. })) => {
                    // Honest peer has none of these speculative hashes; do not cool it down.
                    (
                        Vec::new(),
                        indices_to_request,
                        WorkerOutcome::StaleRootMismatch,
                    )
                }
                _ => (
                    Vec::new(),
                    indices_to_request,
                    WorkerOutcome::TimeoutOrEmpty { rtt },
                ),
            };

            let _ = tx
                .send(SpecTaskResult {
                    matched,
                    missing_indices,
                    peer_id,
                    outcome,
                    failures,
                })
                .await;
        });
    }

    // P2-4: Abort any remaining in-flight workers on cancellation so peer permits release immediately.
    workers.abort_all();
    while workers.join_next().await.is_some() {}

    METRICS
        .downloaded_bytecodes
        .fetch_add(downloaded_count, Ordering::Relaxed);
    Ok(verified)
}

async fn flush_streaming_code_batch(
    store: &Store,
    write_buf: &mut Vec<(H256, ethrex_common::types::Code)>,
    write_buf_bytes: &mut usize,
    in_flight_or_queued: &mut rustc_hash::FxHashSet<H256>,
    persisted_this_run: &mut rustc_hash::FxHashSet<H256>,
) -> Result<(), crate::sync::SyncError> {
    const PERSISTED_CACHE_CAP: usize = 256_000;
    if write_buf.is_empty() {
        return Ok(());
    }
    let batch = std::mem::take(write_buf);
    *write_buf_bytes = 0;
    let count = u64::try_from(batch.len()).unwrap_or(u64::MAX);
    let flushed_hashes: Vec<H256> = batch.iter().map(|(h, _)| *h).collect();
    let write_start = Instant::now();
    store.write_account_code_batch(batch).await?;
    SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
    for hash in flushed_hashes {
        in_flight_or_queued.remove(&hash);
        if persisted_this_run.len() >= PERSISTED_CACHE_CAP {
            persisted_this_run.clear();
        }
        persisted_this_run.insert(hash);
    }
    METRICS
        .downloaded_bytecodes
        .fetch_add(count, Ordering::Relaxed);
    Ok(())
}

fn map_snap_err_to_sync(err: SnapError) -> crate::sync::SyncError {
    match err {
        SnapError::Store(store_err) => crate::sync::SyncError::Store(store_err),
        SnapError::PeerTable(actor_err) => crate::sync::SyncError::PeerTableError(actor_err),
        other => crate::sync::SyncError::Snap(other),
    }
}

async fn filter_missing_streaming_hashes(
    store: &Store,
    batch: Vec<H256>,
    in_flight_or_queued: &rustc_hash::FxHashSet<H256>,
    persisted_this_run: &rustc_hash::FxHashSet<H256>,
    check_store_presence: bool,
) -> Result<Vec<H256>, crate::sync::SyncError> {
    let mut candidates = Vec::new();
    let mut batch_seen = rustc_hash::FxHashSet::default();
    for hash in batch {
        if !in_flight_or_queued.contains(&hash)
            && !persisted_this_run.contains(&hash)
            && batch_seen.insert(hash)
        {
            candidates.push(hash);
        }
    }
    if candidates.is_empty() || !check_store_presence {
        return Ok(candidates);
    }
    let store_bg = store.clone();
    tokio::task::spawn_blocking(
        move || -> Result<Vec<H256>, ethrex_storage::error::StoreError> {
            let mut missing = Vec::with_capacity(candidates.len());
            for hash in candidates {
                if !store_bg.has_account_code(hash)? {
                    missing.push(hash);
                }
            }
            Ok(missing)
        },
    )
    .await?
    .map_err(crate::sync::SyncError::Store)
}

/// Streams required contract code hashes from `first_batch` and `rx`, fanning out
/// `GetByteCodes` requests concurrently across all available snap peers (with straggler
/// hedging and exact keccak verification) and persisting verified bytecodes incrementally in
/// bounded batches so per-batch tail barriers never stall final bytecode reconciliation.
pub(crate) async fn request_bytecodes_streaming(
    peers: &mut PeerHandler,
    store: &Store,
    first_batch: Vec<H256>,
    rx: tokio::sync::mpsc::Receiver<Vec<H256>>,
    check_store_presence: bool,
) -> Result<u64, crate::sync::SyncError> {
    const MAX_STREAM_NO_PROGRESS_RESULTS: u32 = 128;
    const STREAM_NO_PROGRESS_TIMEOUT: Duration = Duration::from_secs(180);
    request_bytecodes_streaming_with_limits(
        peers,
        store,
        first_batch,
        rx,
        check_store_presence,
        MAX_STREAM_NO_PROGRESS_RESULTS,
        STREAM_NO_PROGRESS_TIMEOUT,
    )
    .await
}

async fn request_bytecodes_streaming_with_limits(
    peers: &mut PeerHandler,
    store: &Store,
    first_batch: Vec<H256>,
    mut rx: tokio::sync::mpsc::Receiver<Vec<H256>>,
    check_store_presence: bool,
    max_no_progress_results: u32,
    no_progress_timeout: Duration,
) -> Result<u64, crate::sync::SyncError> {
    const WIRE_BATCH_SIZE: usize = 100;
    const MAX_STREAM_INFLIGHT: usize = 128;
    const MAX_QUEUED_WIRE_TASKS: usize = 256;
    const MAX_SCANNER_BATCHES_PER_ITER: usize = 8;
    const CODE_WRITE_FLUSH_COUNT: usize = 1_000;
    const CODE_WRITE_FLUSH_BYTES: usize = 16 * 1024 * 1024;

    struct StreamTaskResult {
        matched: Vec<(H256, Bytes)>,
        missing_hashes: Vec<H256>,
        peer_id: H256,
        outcome: WorkerOutcome,
    }

    let mut in_flight_or_queued: rustc_hash::FxHashSet<H256> = rustc_hash::FxHashSet::default();
    let mut persisted_this_run: rustc_hash::FxHashSet<H256> = rustc_hash::FxHashSet::default();
    let mut pending_hashes: Vec<H256> = Vec::with_capacity(WIRE_BATCH_SIZE);
    let mut tasks_queue: VecDeque<Vec<H256>> = VecDeque::new();
    let mut write_buf: Vec<(H256, ethrex_common::types::Code)> =
        Vec::with_capacity(CODE_WRITE_FLUSH_COUNT);
    let mut write_buf_bytes: usize = 0;

    let enqueue_missing = |missing: Vec<H256>,
                           in_flight_or_queued: &mut rustc_hash::FxHashSet<H256>,
                           pending_hashes: &mut Vec<H256>,
                           tasks_queue: &mut VecDeque<Vec<H256>>| {
        let mut added = 0u64;
        for hash in missing {
            if in_flight_or_queued.insert(hash) {
                pending_hashes.push(hash);
                added = added.saturating_add(1);
                if pending_hashes.len() >= WIRE_BATCH_SIZE {
                    tasks_queue.push_back(std::mem::replace(
                        pending_hashes,
                        Vec::with_capacity(WIRE_BATCH_SIZE),
                    ));
                }
            }
        }
        if added > 0 {
            METRICS
                .bytecodes_to_download
                .fetch_add(added, Ordering::Relaxed);
        }
    };

    let initial_missing = filter_missing_streaming_hashes(
        store,
        first_batch,
        &in_flight_or_queued,
        &persisted_this_run,
        check_store_presence,
    )
    .await?;
    enqueue_missing(
        initial_missing,
        &mut in_flight_or_queued,
        &mut pending_hashes,
        &mut tasks_queue,
    );

    // Workers return `StreamTaskResult` directly through `JoinSet` so `workers.len()` is the
    // exact live in-flight count and any worker panic surfaces immediately instead of stranding.
    let mut workers: tokio::task::JoinSet<StreamTaskResult> = tokio::task::JoinSet::new();
    let mut rx_closed = false;
    let mut peers_busy = false;
    let mut total_downloaded = 0u64;
    let mut consecutive_no_progress_results = 0u32;
    let mut last_progress = Instant::now();

    loop {
        // 1. Pull up to a bounded slice of batches from the scanner while the wire queue has
        // headroom, so completed workers and peer dispatch are never starved behind ingestion.
        let was_idle = tasks_queue.is_empty() && pending_hashes.is_empty() && workers.is_empty();
        let mut ingested_batches = 0usize;
        while !rx_closed
            && tasks_queue.len() < MAX_QUEUED_WIRE_TASKS
            && ingested_batches < MAX_SCANNER_BATCHES_PER_ITER
        {
            match rx.try_recv() {
                Ok(batch) => {
                    ingested_batches = ingested_batches.saturating_add(1);
                    let missing = filter_missing_streaming_hashes(
                        store,
                        batch,
                        &in_flight_or_queued,
                        &persisted_this_run,
                        check_store_presence,
                    )
                    .await?;
                    enqueue_missing(
                        missing,
                        &mut in_flight_or_queued,
                        &mut pending_hashes,
                        &mut tasks_queue,
                    );
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    rx_closed = true;
                    break;
                }
            }
        }

        // Promote partial tail hashes immediately when no full wire chunk is queued so peers
        // never sit idle waiting for the scanner to fill 100 hashes.
        if tasks_queue.is_empty() && !pending_hashes.is_empty() {
            tasks_queue.push_back(std::mem::replace(
                &mut pending_hashes,
                Vec::with_capacity(WIRE_BATCH_SIZE),
            ));
        }

        if was_idle && (!tasks_queue.is_empty() || !pending_hashes.is_empty()) {
            last_progress = Instant::now();
        }

        if rx_closed && tasks_queue.is_empty() && pending_hashes.is_empty() && workers.is_empty() {
            break;
        }

        // Enforce bounded no-progress exit when pending work cannot make forward progress.
        let has_pending_work =
            !tasks_queue.is_empty() || !pending_hashes.is_empty() || !workers.is_empty();
        if has_pending_work
            && (consecutive_no_progress_results >= max_no_progress_results
                || last_progress.elapsed() >= no_progress_timeout)
        {
            workers.abort_all();
            while workers.join_next().await.is_some() {}
            flush_streaming_code_batch(
                store,
                &mut write_buf,
                &mut write_buf_bytes,
                &mut in_flight_or_queued,
                &mut persisted_this_run,
            )
            .await?;
            return Err(crate::sync::SyncError::PeerHandler(
                crate::peer_handler::PeerHandlerError::NoResponseFromPeer,
            ));
        }

        // 2. Dispatch concurrent hedged GetByteCodes requests across all available snap peers.
        while workers.len() < MAX_STREAM_INFLIGHT && !tasks_queue.is_empty() {
            let selection = match peers.select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES).await {
                Ok(sel) => sel,
                Err(peer_err) => {
                    if !peer_err.is_recoverable() {
                        workers.abort_all();
                        while workers.join_next().await.is_some() {}
                        let _ = flush_streaming_code_batch(
                            store,
                            &mut write_buf,
                            &mut write_buf_bytes,
                            &mut in_flight_or_queued,
                            &mut persisted_this_run,
                        )
                        .await;
                        return Err(crate::sync::SyncError::PeerHandler(peer_err));
                    }
                    warn!(err = %peer_err, "Transient peer-table error selecting peer for streaming bytecodes");
                    None
                }
            };
            let Some((peer_id, connection, permit, tuning, sched_guard)) = selection else {
                if !peers_busy {
                    trace!("We are missing peers in request_bytecodes_streaming");
                }
                peers_busy = true;
                break;
            };
            peers_busy = false;

            let Some(hashes_to_request) = tasks_queue.pop_front() else {
                break;
            };

            let worker_peers = peers.clone();
            workers.spawn(async move {
                let verified = send_hedged_snap_request(
                    &worker_peers,
                    &SUPPORTED_SNAP_CAPABILITIES,
                    peer_id,
                    connection,
                    permit,
                    sched_guard,
                    tuning,
                    None,
                    None,
                    |request_id, response_bytes| {
                        RLPxMessage::GetByteCodes(GetByteCodes {
                            id: request_id,
                            hashes: hashes_to_request.clone(),
                            bytes: response_bytes,
                        })
                    },
                    |msg| {
                        let RLPxMessage::ByteCodes(ByteCodes { id: _, codes }) = msg else {
                            return Err(VerifyFailure::TimeoutOrEmpty);
                        };
                        if codes.is_empty() {
                            return Err(VerifyFailure::TimeoutOrEmpty);
                        }
                        if codes.len() > hashes_to_request.len() {
                            return Err(VerifyFailure::InvalidProof);
                        }
                        let verify_start = Instant::now();
                        let wire_bytes = u64::try_from(codes.length()).unwrap_or(u64::MAX);
                        let mut matched = Vec::with_capacity(codes.len());
                        let mut missing = Vec::new();
                        let mut cursor = 0usize;
                        for code in codes {
                            let code_hash = ethrex_common::utils::keccak(&code);
                            let mut found = false;
                            while let Some(&expected_hash) = hashes_to_request.get(cursor) {
                                if expected_hash == code_hash {
                                    matched.push((code_hash, code));
                                    cursor = cursor.saturating_add(1);
                                    found = true;
                                    break;
                                }
                                missing.push(expected_hash);
                                cursor = cursor.saturating_add(1);
                            }
                            if !found {
                                SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                                return Err(VerifyFailure::InvalidProof);
                            }
                        }
                        if let Some(rest) = hashes_to_request.get(cursor..) {
                            missing.extend_from_slice(rest);
                        }
                        SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                        Ok(((matched, missing), wire_bytes))
                    },
                )
                .await;

                let (matched, missing_hashes, outcome) = match verified.result {
                    Ok((matched, missing)) => (
                        matched,
                        missing,
                        WorkerOutcome::Verified {
                            verified_bytes: verified.verified_bytes,
                            rtt: verified.rtt,
                        },
                    ),
                    Err(VerifyFailure::InvalidProof) => {
                        (Vec::new(), hashes_to_request, WorkerOutcome::InvalidProof)
                    }
                    Err(
                        VerifyFailure::TimeoutOrEmpty
                        | VerifyFailure::EmptyResponse
                        | VerifyFailure::StaleEmptyResponse
                        | VerifyFailure::StaleRootMismatch,
                    ) => (
                        Vec::new(),
                        hashes_to_request,
                        WorkerOutcome::TimeoutOrEmpty { rtt: verified.rtt },
                    ),
                };

                StreamTaskResult {
                    matched,
                    missing_hashes,
                    peer_id: verified.peer_id,
                    outcome,
                }
            });
        }

        // 3. Drain all immediately available worker completions first so we refill peers rapidly.
        let mut drained_any = false;
        while let Some(join_res) = workers.try_join_next() {
            drained_any = true;
            let res = match join_res {
                Ok(r) => r,
                Err(join_err) => {
                    workers.abort_all();
                    while workers.join_next().await.is_some() {}
                    let _ = flush_streaming_code_batch(
                        store,
                        &mut write_buf,
                        &mut write_buf_bytes,
                        &mut in_flight_or_queued,
                        &mut persisted_this_run,
                    )
                    .await;
                    return Err(crate::sync::SyncError::JoinHandle(join_err));
                }
            };
            record_worker_feedback(peers, res.peer_id, res.outcome)
                .map_err(map_snap_err_to_sync)?;
            if !res.missing_hashes.is_empty() {
                tasks_queue.push_back(res.missing_hashes);
            }
            if res.matched.is_empty() {
                consecutive_no_progress_results = consecutive_no_progress_results.saturating_add(1);
            } else {
                consecutive_no_progress_results = 0;
                last_progress = Instant::now();
                for (hash, code) in res.matched {
                    write_buf_bytes = write_buf_bytes.saturating_add(code.len());
                    write_buf.push((
                        hash,
                        ethrex_common::types::Code::from_bytecode_unchecked(code, hash),
                    ));
                    total_downloaded = total_downloaded.saturating_add(1);
                }
                if write_buf.len() >= CODE_WRITE_FLUSH_COUNT
                    || write_buf_bytes >= CODE_WRITE_FLUSH_BYTES
                {
                    flush_streaming_code_batch(
                        store,
                        &mut write_buf,
                        &mut write_buf_bytes,
                        &mut in_flight_or_queued,
                        &mut persisted_this_run,
                    )
                    .await?;
                }
            }
        }
        if drained_any && !tasks_queue.is_empty() && workers.len() < MAX_STREAM_INFLIGHT {
            continue;
        }

        // 4. Wait for the next worker completion or scanner batch without busy spinning.
        if workers.is_empty() && tasks_queue.is_empty() && pending_hashes.is_empty() {
            if rx_closed {
                break;
            }
            flush_streaming_code_batch(
                store,
                &mut write_buf,
                &mut write_buf_bytes,
                &mut in_flight_or_queued,
                &mut persisted_this_run,
            )
            .await?;
            match rx.recv().await {
                Some(batch) => {
                    let missing = filter_missing_streaming_hashes(
                        store,
                        batch,
                        &in_flight_or_queued,
                        &persisted_this_run,
                        check_store_presence,
                    )
                    .await?;
                    enqueue_missing(
                        missing,
                        &mut in_flight_or_queued,
                        &mut pending_hashes,
                        &mut tasks_queue,
                    );
                    if !tasks_queue.is_empty() || !pending_hashes.is_empty() {
                        last_progress = Instant::now();
                    }
                }
                None => rx_closed = true,
            }
            continue;
        }

        if workers.is_empty() {
            // `tasks_queue` is non-empty but no peer was available (`peers_busy`).
            let wait_start = Instant::now();
            tokio::time::sleep(Duration::from_millis(10)).await;
            SNAP_TELEMETRY.record_wait_peer(wait_start.elapsed());
            continue;
        }

        let wait_start = Instant::now();
        let can_accept_more = !rx_closed && tasks_queue.len() < MAX_QUEUED_WIRE_TASKS;
        let remaining_budget = no_progress_timeout.saturating_sub(last_progress.elapsed());
        let poll_timeout = if peers_busy {
            Duration::from_millis(10).min(remaining_budget)
        } else {
            Duration::from_secs(1).min(remaining_budget)
        };
        enum StreamWakeup {
            Worker(Option<Result<StreamTaskResult, tokio::task::JoinError>>),
            Scanner(Option<Vec<H256>>),
            Tick,
        }
        let wakeup = if can_accept_more {
            tokio::select! {
                res = workers.join_next() => StreamWakeup::Worker(res),
                batch = rx.recv() => StreamWakeup::Scanner(batch),
                _ = tokio::time::sleep(poll_timeout) => StreamWakeup::Tick,
            }
        } else {
            tokio::select! {
                res = workers.join_next() => StreamWakeup::Worker(res),
                _ = tokio::time::sleep(poll_timeout) => StreamWakeup::Tick,
            }
        };
        SNAP_TELEMETRY.record_wait_peer(wait_start.elapsed());

        match wakeup {
            StreamWakeup::Scanner(Some(batch)) => {
                let missing = filter_missing_streaming_hashes(
                    store,
                    batch,
                    &in_flight_or_queued,
                    &persisted_this_run,
                    check_store_presence,
                )
                .await?;
                enqueue_missing(
                    missing,
                    &mut in_flight_or_queued,
                    &mut pending_hashes,
                    &mut tasks_queue,
                );
            }
            StreamWakeup::Scanner(None) => rx_closed = true,
            StreamWakeup::Tick => {}
            StreamWakeup::Worker(Some(join_res)) => {
                let res = match join_res {
                    Ok(r) => r,
                    Err(join_err) => {
                        workers.abort_all();
                        while workers.join_next().await.is_some() {}
                        let _ = flush_streaming_code_batch(
                            store,
                            &mut write_buf,
                            &mut write_buf_bytes,
                            &mut in_flight_or_queued,
                            &mut persisted_this_run,
                        )
                        .await;
                        return Err(crate::sync::SyncError::JoinHandle(join_err));
                    }
                };
                record_worker_feedback(peers, res.peer_id, res.outcome)
                    .map_err(map_snap_err_to_sync)?;
                if !res.missing_hashes.is_empty() {
                    tasks_queue.push_back(res.missing_hashes);
                }
                if res.matched.is_empty() {
                    consecutive_no_progress_results =
                        consecutive_no_progress_results.saturating_add(1);
                } else {
                    consecutive_no_progress_results = 0;
                    last_progress = Instant::now();
                    for (hash, code) in res.matched {
                        write_buf_bytes = write_buf_bytes.saturating_add(code.len());
                        write_buf.push((
                            hash,
                            ethrex_common::types::Code::from_bytecode_unchecked(code, hash),
                        ));
                        total_downloaded = total_downloaded.saturating_add(1);
                    }
                    if write_buf.len() >= CODE_WRITE_FLUSH_COUNT
                        || write_buf_bytes >= CODE_WRITE_FLUSH_BYTES
                    {
                        flush_streaming_code_batch(
                            store,
                            &mut write_buf,
                            &mut write_buf_bytes,
                            &mut in_flight_or_queued,
                            &mut persisted_this_run,
                        )
                        .await?;
                    }
                }
            }
            StreamWakeup::Worker(None) => {}
        }
    }

    flush_streaming_code_batch(
        store,
        &mut write_buf,
        &mut write_buf_bytes,
        &mut in_flight_or_queued,
        &mut persisted_this_run,
    )
    .await?;
    Ok(total_downloaded)
}

/// Download one pivot's storage ranges. This entry point preserves the
/// snapshot index for callers using the file-based API.
pub async fn request_storage_ranges(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    _: &Path,
    chunk_index: u64,
    pivot_header: &mut BlockHeader,
    store: Store,
) -> Result<u64, SnapError> {
    stream_storage_ranges(peers, account_storage_roots, pivot_header, &store).await?;
    Ok(chunk_index)
}

pub(crate) async fn stream_storage_ranges(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    pivot_header: &BlockHeader,
    store: &Store,
) -> Result<TrieStorageRoundStats, SnapError> {
    stream_storage_ranges_with_options(
        peers,
        account_storage_roots,
        pivot_header,
        store,
        false,
        true,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_storage_ranges_with_options(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    pivot_header: &BlockHeader,
    store: &Store,
    defer_mismatched_roots: bool,
    revalidate_roots: bool,
    stop_when: Option<&AtomicBool>,
    cycle_barrier: Option<std::sync::Arc<tokio::sync::RwLock<()>>>,
) -> Result<TrieStorageRoundStats, SnapError> {
    // P0 #3: 16 account-hash-partitioned parallel storage writers (bounded queue depth 32/shard),
    // strictly preserving per-account FIFO write ordering so deferred boundary parents always
    // follow invalidations for that account.
    let mut writers =
        ParallelTrieStorageWriters::spawn_with_barrier(store.clone(), cycle_barrier).await;
    let download_res = download_storage_ranges(
        peers,
        account_storage_roots,
        pivot_header,
        store,
        &mut writers,
        defer_mismatched_roots,
        revalidate_roots,
        stop_when,
    )
    .await;
    let finish_res = writers.finish().await;
    let stats = download_res?;
    let _disk_write_ms = finish_res?;
    Ok(stats)
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::too_many_arguments
)]
async fn download_storage_ranges(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    pivot_header: &BlockHeader,
    store: &Store,
    writers: &mut ParallelTrieStorageWriters,
    defer_mismatched_roots: bool,
    revalidate_roots: bool,
    stop_when: Option<&AtomicBool>,
) -> Result<TrieStorageRoundStats, SnapError> {
    METRICS
        .current_step
        .set(CurrentStepValue::RequestingStorageRanges);
    debug!("Starting request_storage_ranges function");
    // P1-1 / P1-4: Missing (deleted) or empty-storage accounts in the healed trie are removed
    // cleanly from pending ranges instead of lingering with obsolete cached roots or failing;
    // already-verified accounts whose authoritative root is unchanged are reused directly.
    let GroupedStorageAccounts {
        groups,
        has_intervals,
        stale_empty_or_deleted,
        reused_accounts,
    } = group_storage_accounts(account_storage_roots, revalidate_roots, |account| {
        Ok(store
            .get_account_state_by_root_and_acc_hash(pivot_header.state_root, account)?
            .map(|state| state.storage_root))
    })?;
    for account in &reused_accounts {
        account_storage_roots
            .accounts_with_storage_root
            .remove(account);
        account_storage_roots.record_reused_storage();
    }
    for acct in stale_empty_or_deleted {
        account_storage_roots
            .accounts_with_storage_root
            .remove(&acct);
        account_storage_roots.verified_storage_roots.remove(&acct);
        // P0-1: Keep `acct` tracked in `healed_accounts` instead of dropping it: if a later pivot
        // restores the identical account leaf from disk, state healing skips re-visiting existing
        // leaves, so keeping `acct` here guarantees storage healing still verifies it if
        // resurrected (and safely skips it in O(1) when still absent or empty).
        account_storage_roots.healed_accounts.insert(acct);
    }
    if groups.is_empty() {
        return Ok(TrieStorageRoundStats::default());
    }
    // Group contiguous bulk runs up to MAX_ADAPTIVE_STORAGE_BATCH; at dispatch time each
    // bulk task is sliced to the selected peer's adaptive `storage_batch_size` so fast
    // peers fetch larger batches (up to 600) while slow peers get smaller ones (128).
    let chunk_size = MAX_ADAPTIVE_STORAGE_BATCH;

    // Partition into bulk-path tasks (fresh accounts with empty intervals) and
    // per-interval tasks (big accounts marked in a prior call). The previous
    // implementation queued every account from `start_hash: zero` and relied
    // on the response handler's bulk-task big-account split path to re-queue
    // per-interval tasks each call. That fails when peers cover a big account
    // fully without hitting their response limit on it: the split path doesn't
    // fire, no per-interval tasks get queued, intervals never drain, the
    // account is stuck pending forever even after its data is on disk.
    let mut tasks_queue_not_started = VecDeque::<StorageTask>::new();
    let mut bulk_chunk_start: Option<usize> = None;
    for (i, group) in groups.iter().enumerate() {
        if has_intervals
            && let Some(owner) = interval_owner(account_storage_roots, group.owners.accounts())
        {
            let intervals = &account_storage_roots.accounts_with_storage_root[&owner].1;
            if let Some(start) = bulk_chunk_start.take() {
                tasks_queue_not_started.push_back(StorageTask {
                    start_index: start,
                    end_index: i,
                    start_hash: H256::zero(),
                    end_hash: None,
                });
            }
            for &(start_hash, end_hash) in intervals.iter() {
                tasks_queue_not_started.push_back(StorageTask {
                    start_index: i,
                    end_index: i + 1,
                    start_hash,
                    end_hash: Some(end_hash),
                });
            }
        } else {
            let chunk_start = *bulk_chunk_start.get_or_insert(i);
            if i + 1 - chunk_start >= chunk_size {
                tasks_queue_not_started.push_back(StorageTask {
                    start_index: chunk_start,
                    end_index: i + 1,
                    start_hash: H256::zero(),
                    end_hash: None,
                });
                bulk_chunk_start = None;
            }
        }
    }
    if let Some(start) = bulk_chunk_start {
        tasks_queue_not_started.push_back(StorageTask {
            start_index: start,
            end_index: groups.len(),
            start_hash: H256::zero(),
            end_hash: None,
        });
    }

    // Encoded nodes occupy more space than wire slots. Bound outstanding
    // workers as well as the channel so a slow disk cannot build a backlog
    // of workers waiting to send their verified nodes.
    const MAX_STORAGE_RESPONSES: usize = 256;
    let (task_sender, mut task_receiver) =
        tokio::sync::mpsc::channel::<StorageTaskResult>(MAX_STORAGE_RESPONSES);
    let mut outstanding = 0usize;

    let mut task_count = tasks_queue_not_started.len();
    let mut completed_tasks = 0;
    let mut completed = vec![false; groups.len()];
    let mut deferred_stale = vec![false; groups.len()];
    let mut rep_offsets = vec![0usize; groups.len()];
    let mut mismatch_counts: HashMap<usize, u8> = HashMap::new();
    let mut bulk_empty_failures: HashMap<(usize, usize), u8> = HashMap::new();
    let mut single_empty_failures: HashMap<usize, u8> = HashMap::new();
    let mut consecutive_stale_responses: u32 = 0;
    const MAX_CONSECUTIVE_STALE_RESPONSES: u32 = 64;
    let mut round_stats = TrieStorageRoundStats::default();
    let mut boundaries = RangeBoundaries::default();
    let mut peers_busy = false;
    let mut window = tokio::time::Instant::now();
    let mut telemetry_window_start = SNAP_TELEMETRY.snapshot();
    let mut serving_peers = std::collections::HashSet::new();
    let mut failed_batches = 0u64;
    let mut last_slot_progress = tokio::time::Instant::now();
    let mut last_stall_warn = tokio::time::Instant::now();
    debug!("Starting request_storage_ranges loop");
    loop {
        if completed_tasks >= task_count {
            break;
        }
        if window.elapsed() >= Duration::from_secs(10) {
            let elapsed = window.elapsed();
            let snap_peers = peers
                .peer_table
                .peer_count_by_capabilities(SUPPORTED_SNAP_CAPABILITIES.to_vec())
                .await
                .ok();
            let telemetry_now = SNAP_TELEMETRY.snapshot();
            let report = telemetry_now.report_since(&telemetry_window_start, elapsed);
            let sched = peers.snap_scheduler.summary(Instant::now());
            tracing::info!(
                pivot = pivot_header.number,
                ?snap_peers,
                serving_peers = serving_peers.len(),
                proven_peers = sched.proven_peers,
                cooled_down_peers = sched.cooled_down_peers,
                banned_peers = sched.banned_peers,
                top_peer_bps = sched.top_peer_bps,
                median_rtt_ms = sched.median_rtt_ms,
                failed_batches,
                network_bytes_per_sec = report.network_bytes_per_sec,
                unique_verified_slots_per_sec = report.unique_verified_slots_per_sec,
                persisted_slots_per_sec = report.persisted_slots_per_sec,
                shared_root_dedup_slots = report.shared_root_dedup_slots,
                wait_peer_ms = report.wait_peer_ms,
                verify_cpu_ms = report.verify_cpu_ms,
                disk_write_ms = report.disk_write_ms,
                rebuild_ms = report.rebuild_ms,
                healing_ms = report.healing_ms,
                hedges_triggered = report.hedges_triggered,
                hedges_won = report.hedges_won,
                outstanding,
                waiting_tasks = tasks_queue_not_started.len(),
                writer_queue_depth = writers.queue_depth(),
                reused_accounts = reused_accounts.len(),
                "Snap storage download over the last interval"
            );
            serving_peers.clear();
            telemetry_window_start = telemetry_now;
            window = tokio::time::Instant::now();
            failed_batches = 0;
            if last_slot_progress.elapsed() >= Duration::from_secs(10)
                && last_stall_warn.elapsed() >= Duration::from_secs(10)
            {
                warn!(
                    stall_secs = last_slot_progress.elapsed().as_secs(),
                    pivot = pivot_header.number,
                    active_workers = outstanding,
                    queued_tasks = tasks_queue_not_started.len(),
                    writer_queue_depth = writers.queue_depth(),
                    "Snap trie storage download stall detected (>10s without new slots)"
                );
                last_stall_warn = tokio::time::Instant::now();
            }
        }
        // Cap wait at 1s so `block_is_stale(pivot_header)` triggers promptly even if peers stall.
        let wait_resp = tasks_queue_not_started.is_empty() || outstanding >= MAX_STORAGE_RESPONSES;
        let waiting_on_peers = wait_resp || peers_busy;
        let wait_start = waiting_on_peers.then(Instant::now);
        let maybe_result = if wait_resp {
            tokio::time::timeout(Duration::from_secs(1), task_receiver.recv())
                .await
                .ok()
                .flatten()
        } else {
            next_response(&mut task_receiver, false, peers_busy).await
        };
        if let Some(started) = wait_start {
            SNAP_TELEMETRY.record_wait_peer(started.elapsed());
        }
        if let Some(result) = maybe_result {
            let StorageTaskResult {
                start_index,
                account_storages,
                peer_id,
                outcome,
                remaining_start,
                remaining_end,
                remaining_hash_range: (hash_start, hash_end),
                task_start_hash,
                rep_gen,
                proof_mismatch,
                empty_response,
                empty_interval_verified,
            } = result;
            outstanding -= 1;
            completed_tasks += 1;

            if (hash_end.is_some() && deferred_stale[start_index])
                || (remaining_start + 1 == remaining_end && deferred_stale[remaining_start])
            {
                // Late reply for a group (or completed/failed sibling interval) already deferred to healing.
                continue;
            }

            if empty_interval_verified {
                consecutive_stale_responses = 0;
                record_worker_feedback(peers, peer_id, outcome)?;
                serving_peers.insert(peer_id);
                if let Some(hash_end) = hash_end {
                    clear_completed_interval(
                        account_storage_roots,
                        groups[start_index].owners.accounts(),
                        &mut completed[start_index],
                        (task_start_hash, hash_end),
                    )?;
                }
                continue;
            }

            if proof_mismatch && defer_mismatched_roots && remaining_start < remaining_end {
                record_worker_feedback(peers, peer_id, outcome)?;
                failed_batches += 1;
                if remaining_start + 1 < remaining_end || rep_gen == rep_offsets[remaining_start] {
                    consecutive_stale_responses = consecutive_stale_responses.saturating_add(1);
                }
                if consecutive_stale_responses >= MAX_CONSECUTIVE_STALE_RESPONSES {
                    for (idx, group) in groups.iter().enumerate() {
                        if !completed[idx] && !deferred_stale[idx] {
                            deferred_stale[idx] = true;
                            for &acct in group.owners.accounts() {
                                account_storage_roots.healed_accounts.insert(acct);
                                account_storage_roots
                                    .accounts_with_storage_root
                                    .remove(&acct);
                            }
                            round_stats.accounts_deferred += group.owners.accounts().len() as u64;
                        }
                    }
                    break;
                }
                if remaining_start + 1 < remaining_end && hash_end.is_none() {
                    // P1-7: Bisect failed bulk task so one changed contract cannot block 299 unchanged ones.
                    let mid = remaining_start + (remaining_end - remaining_start) / 2;
                    tasks_queue_not_started.push_back(StorageTask {
                        start_index: remaining_start,
                        end_index: mid,
                        start_hash: H256::zero(),
                        end_hash: None,
                    });
                    tasks_queue_not_started.push_back(StorageTask {
                        start_index: mid,
                        end_index: remaining_end,
                        start_hash: H256::zero(),
                        end_hash: None,
                    });
                    task_count += 2;
                    continue;
                }
                if remaining_start + 1 == remaining_end && rep_gen == rep_offsets[remaining_start] {
                    let owners = groups[remaining_start].owners.accounts();
                    let max_reps = owners.len().min(3);
                    if rep_offsets[remaining_start] + 1 < max_reps {
                        // Rotate to another shared-root representative before deferring (P2-5).
                        rep_offsets[remaining_start] += 1;
                        mismatch_counts.remove(&remaining_start);
                        tasks_queue_not_started.push_back(StorageTask {
                            start_index: remaining_start,
                            end_index: remaining_end,
                            start_hash: hash_start,
                            end_hash: hash_end,
                        });
                        task_count += 1;
                        continue;
                    }
                    let count = mismatch_counts
                        .entry(remaining_start)
                        .and_modify(|c| *c = c.saturating_add(1))
                        .or_insert(1);
                    if *count >= 2 {
                        deferred_stale[remaining_start] = true;
                        // Atomically transfer ownership from range-download to healing (P2-6 lazy skip).
                        for &acct in owners {
                            account_storage_roots.healed_accounts.insert(acct);
                            account_storage_roots
                                .accounts_with_storage_root
                                .remove(&acct);
                        }
                        round_stats.accounts_deferred += owners.len() as u64;
                        continue;
                    }
                }
                tasks_queue_not_started.push_back(StorageTask {
                    start_index: remaining_start,
                    end_index: remaining_end,
                    start_hash: hash_start,
                    end_hash: hash_end,
                });
                task_count += 1;
                continue;
            }

            // P0-2: Handle empty/failed responses cleanly (bisect bulk failures; bound single-group
            // empty failures and mass-stale cohorts when deferring mismatched roots).
            if account_storages.is_empty() && remaining_start < remaining_end {
                record_worker_feedback(peers, peer_id, outcome)?;
                failed_batches += 1;
                if empty_response && defer_mismatched_roots {
                    if remaining_start + 1 < remaining_end
                        || rep_gen == rep_offsets[remaining_start]
                    {
                        consecutive_stale_responses = consecutive_stale_responses.saturating_add(1);
                    }
                    if consecutive_stale_responses >= MAX_CONSECUTIVE_STALE_RESPONSES {
                        for (idx, group) in groups.iter().enumerate() {
                            if !completed[idx] && !deferred_stale[idx] {
                                deferred_stale[idx] = true;
                                for &acct in group.owners.accounts() {
                                    account_storage_roots.healed_accounts.insert(acct);
                                    account_storage_roots
                                        .accounts_with_storage_root
                                        .remove(&acct);
                                }
                                round_stats.accounts_deferred +=
                                    group.owners.accounts().len() as u64;
                            }
                        }
                        break;
                    }
                }
                if remaining_start + 1 < remaining_end && hash_end.is_none() {
                    let threshold = if empty_response && defer_mismatched_roots {
                        1
                    } else {
                        2
                    };
                    let count = bulk_empty_failures
                        .entry((remaining_start, remaining_end))
                        .and_modify(|c| *c = c.saturating_add(1))
                        .or_insert(1);
                    if *count >= threshold {
                        let mid = remaining_start + (remaining_end - remaining_start) / 2;
                        tasks_queue_not_started.push_back(StorageTask {
                            start_index: remaining_start,
                            end_index: mid,
                            start_hash: H256::zero(),
                            end_hash: None,
                        });
                        tasks_queue_not_started.push_back(StorageTask {
                            start_index: mid,
                            end_index: remaining_end,
                            start_hash: H256::zero(),
                            end_hash: None,
                        });
                        task_count += 2;
                        continue;
                    }
                } else if defer_mismatched_roots
                    && remaining_start + 1 == remaining_end
                    && rep_gen == rep_offsets[remaining_start]
                {
                    let owners = groups[remaining_start].owners.accounts();
                    let max_reps = owners.len().min(3);
                    if rep_offsets[remaining_start] + 1 < max_reps {
                        rep_offsets[remaining_start] += 1;
                        single_empty_failures.remove(&remaining_start);
                    } else {
                        let count = single_empty_failures
                            .entry(remaining_start)
                            .and_modify(|c| *c = c.saturating_add(1))
                            .or_insert(1);
                        if *count >= 2 {
                            deferred_stale[remaining_start] = true;
                            for &acct in owners {
                                account_storage_roots.healed_accounts.insert(acct);
                                account_storage_roots
                                    .accounts_with_storage_root
                                    .remove(&acct);
                            }
                            round_stats.accounts_deferred += owners.len() as u64;
                            continue;
                        }
                    }
                }
                tasks_queue_not_started.push_back(StorageTask {
                    start_index: remaining_start,
                    end_index: remaining_end,
                    start_hash: hash_start,
                    end_hash: hash_end,
                });
                task_count += 1;
                continue;
            }

            // A bulk response covers whole groups up to its first partial
            // result. Interval responses complete only after the last sibling.
            if hash_end.is_none() {
                completed[start_index..remaining_start].fill(true);
            }

            if remaining_start < remaining_end {
                debug!("Failed to download entire chunk from peer {peer_id}");
                if hash_start.is_zero() {
                    // Task is common storage range request
                    let task = StorageTask {
                        start_index: remaining_start,
                        end_index: remaining_end,
                        start_hash: H256::zero(),
                        end_hash: None,
                    };
                    tasks_queue_not_started.push_back(task);
                    task_count += 1;
                } else if let Some(hash_end) = hash_end {
                    // Task was a big storage account result
                    if hash_start <= hash_end {
                        let task = StorageTask {
                            start_index: remaining_start,
                            end_index: remaining_end,
                            start_hash: hash_start,
                            end_hash: Some(hash_end),
                        };
                        tasks_queue_not_started.push_back(task);
                        task_count += 1;

                        let accounts = groups[remaining_start].owners.accounts();
                        let owner =
                            interval_owner(account_storage_roots, accounts).ok_or_else(|| {
                                SnapError::InternalError("missing storage interval owner".into())
                            })?;
                        let (old_start, _) = account_storage_roots
                            .accounts_with_storage_root
                            .get_mut(&owner)
                            .and_then(|(_, ranges)| {
                                ranges
                                    .iter_mut()
                                    .find(|range| **range == (task_start_hash, hash_end))
                            })
                            .ok_or_else(|| {
                                SnapError::InternalError("missing partial storage interval".into())
                            })?;
                        *old_start = hash_start;
                        account_storage_roots
                            .healed_accounts
                            .extend(accounts.iter().copied());
                    } else {
                        // Peer overran the original interval limit; the original
                        // task's interval is fully covered. Remaining work in
                        // this chunk still exists, so no sibling task has
                        // drained the account yet — a missing acc_hash here
                        // indicates corruption.
                        let found = clear_completed_interval(
                            account_storage_roots,
                            groups[remaining_start].owners.accounts(),
                            &mut completed[remaining_start],
                            (task_start_hash, hash_end),
                        )?;
                        // Each interval has one task in flight, so this needs broken
                        // bookkeeping, not a peer. Fail the sync step rather than
                        // panic the task if that ever happens.
                        if !found {
                            return Err(SnapError::InternalError(
                                "Storage range overran an interval no account still tracks"
                                    .to_owned(),
                            ));
                        }
                    }
                } else {
                    if remaining_start + 1 < remaining_end {
                        let task = StorageTask {
                            start_index: remaining_start + 1,
                            end_index: remaining_end,
                            start_hash: H256::zero(),
                            end_hash: None,
                        };
                        tasks_queue_not_started.push_back(task);
                        task_count += 1;
                    }
                    // Task found a big storage account, so we split the chunk into multiple chunks
                    let start_hash_u256 = U256::from_big_endian(&hash_start.0);
                    let missing_storage_range = U256::MAX - start_hash_u256;

                    // Big accounts need to be marked for storage healing unconditionally
                    for account in groups[remaining_start].owners.accounts() {
                        account_storage_roots.healed_accounts.insert(*account);
                    }

                    let slot_count = account_storages
                        .last()
                        .map(|v| v.len())
                        .ok_or(SnapError::NoAccountStorages)?
                        .max(1);
                    let storage_density = start_hash_u256 / slot_count;
                    let target_width = storage_density
                        .saturating_mul(U256::from(10_000))
                        .max(U256::one());
                    let chunk_count = usize::try_from(missing_storage_range / target_width)
                        .unwrap_or(ACCOUNT_RANGE_CHUNK_COUNT)
                        .clamp(1, ACCOUNT_RANGE_CHUNK_COUNT);
                    let chunk_size = missing_storage_range / chunk_count;

                    let first_acc_hash = *groups[remaining_start]
                        .owners
                        .accounts()
                        .first()
                        .ok_or(SnapError::InternalError("Empty accounts vector".to_owned()))?;

                    let (served_root, intervals) = account_storage_roots
                        .accounts_with_storage_root
                        .entry(first_acc_hash)
                        .or_default();
                    if intervals.is_empty() {
                        // P1-6: Keep the authenticated root associated with these split
                        // intervals so a decoupled round on a refreshed pivot never queries
                        // an unbuilt account trie in `store`.
                        *served_root = Some(groups[remaining_start].root);
                        // Bounds are inclusive. Adjacent workers must never
                        // own the same slot, even across a pivot rotation.
                        for i in 0..chunk_count {
                            let start = start_hash_u256 + chunk_size * i;
                            let end = if i + 1 == chunk_count {
                                U256::MAX
                            } else {
                                start + chunk_size - 1
                            };
                            intervals.push((H256::from_uint(&start), H256::from_uint(&end)));
                        }
                        debug!("Split big storage account into {chunk_count} chunks.");
                    }
                    for &(start_hash, end_hash) in intervals.iter() {
                        tasks_queue_not_started.push_back(StorageTask {
                            start_index: remaining_start,
                            end_index: remaining_start + 1,
                            start_hash,
                            end_hash: Some(end_hash),
                        });
                        task_count += 1;
                    }
                }
            } else if let Some(hash_end) = hash_end {
                // Per-interval task completed: the peer covered
                // [task_start_hash, hash_end] fully and verify_range reported
                // should_continue=false, so the worker returns
                // remaining_start == remaining_end and the guard above does
                // not fire. Drop the matching interval here so the account
                // can finalize across calls; otherwise the partition logic
                // at function entry would re-queue the same range forever.
                //
                // The helper returns false when no live interval is found —
                // that happens when a sibling per-interval task for the same
                // account already drained the last interval and finalized it
                // earlier in this call's loop. Unlike the partial-completion
                // path above (which panics on a missing acc_hash because no
                // sibling can have drained while work still remains in the
                // chunk), here we silently skip.
                clear_completed_interval(
                    account_storage_roots,
                    groups[start_index].owners.accounts(),
                    &mut completed[start_index],
                    (task_start_hash, hash_end),
                )?;
            }

            record_worker_feedback(peers, peer_id, outcome)?;
            if account_storages.is_empty() {
                failed_batches += 1;
                continue;
            }
            serving_peers.insert(peer_id);

            let n_storages = account_storages.len();
            let n_slots: usize = account_storages.iter().map(|storage| storage.len()).sum();

            // Record ONLY unique proof-verified slots in unique_verified_slots &
            // storage_leaves_downloaded; track shared-storage-root reuse separately
            // in shared_root_dedup_slots so reported slots/sec is never inflated.
            for (i, storage) in account_storages.iter().enumerate() {
                let owners = groups[start_index + i].owners.accounts().len();
                SNAP_TELEMETRY.record_storage_batch_verified(storage.len(), owners, 0);
            }
            if n_slots > 0 {
                consecutive_stale_responses = 0;
                round_stats.slots_downloaded += n_slots as u64;
                last_slot_progress = tokio::time::Instant::now();
            }

            METRICS.storage_leaves_downloaded.inc_by(n_slots as u64);

            debug!("Downloaded {n_storages} storages ({n_slots} slots) from peer {peer_id}");
            debug!(
                "Total tasks: {task_count}, completed tasks: {completed_tasks}, queued tasks: {}",
                tasks_queue_not_started.len()
            );
            // Workers hand off only fully verified responses. Queue writes
            // here so a late reply from a stale pivot cannot race
            // the next round or the final healing pass.
            for (i, storage) in account_storages.into_iter().enumerate() {
                let index = start_index + i;
                let accounts = groups[index].owners.accounts();
                let nodes = if let Some(last) = storage.range_end {
                    if storage.nodes.is_empty() {
                        // An exact singleton proof can verify a value without
                        // reconstructing its trie path. Healing must supply it.
                        account_storage_roots
                            .healed_accounts
                            .extend(accounts.iter().copied());
                    }
                    let done = completed[index];
                    let (staged_nodes, evicted) = boundaries.stage(
                        index,
                        task_start_hash,
                        last.min(hash_end.unwrap_or(HASH_MAX)),
                        done,
                        storage.nodes,
                    );
                    if evicted {
                        // P0-4: Evicted boundary nodes mean this contract's storage trie
                        // is incomplete; force storage healing and prevent root certification!
                        account_storage_roots
                            .healed_accounts
                            .extend(accounts.iter().copied());
                    }
                    staged_nodes
                } else {
                    storage.nodes
                };
                let persisted_slots = if nodes.is_empty() { 0 } else { storage.slots };
                writers.push(accounts, nodes, persisted_slots).await?;
            }
        }

        if stop_when.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            debug!(
                "Account trie build completed during decoupled storage round; handing off to state healing"
            );
            break;
        }

        if block_is_stale(pivot_header) {
            debug!("Pivot became stale during storage range download, stopping this round");
            break;
        }

        if tasks_queue_not_started.is_empty() || outstanding >= MAX_STORAGE_RESPONSES {
            continue;
        }
        let Some((peer_id, connection, permit, tuning, sched_guard)) = peers
            .select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES)
            .await
            .inspect_err(|err| warn!(%err, "Error requesting a peer for storage ranges"))
            .unwrap_or(None)
        else {
            if !peers_busy {
                trace!("We are missing peers in request_storage_ranges");
            }
            peers_busy = true;
            continue;
        };
        peers_busy = false;

        let Some(mut task) = tasks_queue_not_started.pop_front() else {
            continue;
        };
        // P2-6: Lazy O(1) skip of queued tasks for already-deferred groups.
        if task.start_index + 1 == task.end_index && deferred_stale[task.start_index] {
            completed_tasks += 1;
            continue;
        }

        // Slice bulk storage tasks to this peer's adaptive batch size so fast peers
        // pull larger batches while slow peers stay compact.
        if task.end_hash.is_none()
            && task.end_index.saturating_sub(task.start_index) > tuning.storage_batch_size
        {
            let split_at = task.start_index + tuning.storage_batch_size;
            let remainder = StorageTask {
                start_index: split_at,
                end_index: task.end_index,
                start_hash: H256::zero(),
                end_hash: None,
            };
            task.end_index = split_at;
            tasks_queue_not_started.push_front(remainder);
            task_count += 1;
        }

        let tx = task_sender.clone();
        let worker_peers = peers.clone();
        let rep_gen = if task.start_index + 1 == task.end_index {
            rep_offsets[task.start_index]
        } else {
            0
        };

        let (chunk_account_hashes, chunk_storage_roots): (Vec<_>, Vec<_>) = groups
            [task.start_index..task.end_index]
            .iter()
            .enumerate()
            .map(|(offset, group)| {
                let owners = group.owners.accounts();
                let rep = rep_offsets[task.start_index + offset] % owners.len();
                (owners[rep], group.root)
            })
            .unzip();

        if task_count - completed_tasks < 30 {
            debug!(
                "Assigning task: {task:?}, account_hash: {}, storage_root: {}",
                chunk_account_hashes.first().unwrap_or(&H256::zero()),
                chunk_storage_roots.first().unwrap_or(&H256::zero()),
            );
        }
        outstanding += 1;
        tokio::spawn(request_storage_ranges_worker(
            worker_peers,
            task,
            rep_gen,
            defer_mismatched_roots,
            peer_id,
            connection,
            permit,
            sched_guard,
            tuning,
            pivot_header.state_root,
            chunk_account_hashes,
            chunk_storage_roots,
            tx,
        ));
    }

    for (idx, (group, &done)) in groups.iter().zip(completed.iter()).enumerate() {
        if done && !deferred_stale[idx] {
            for &account in group.owners.accounts() {
                account_storage_roots
                    .accounts_with_storage_root
                    .remove(&account);
                if !account_storage_roots.healed_accounts.contains(&account) {
                    account_storage_roots
                        .verified_storage_roots
                        .insert(account, group.root);
                }
                round_stats.accounts_completed += 1;
            }
        }
    }

    Ok(round_stats)
}

/// Requests state trie nodes at the given paths from an already-selected peer.
/// Releases the peer slot as soon as the wire response is in; hash
/// verification below is pure computation.
/// Returns `SnapError::InvalidHash` if any returned node's hash does not match
/// the requested path, and `SnapError::InvalidData` on an empty or oversized
/// response.
#[allow(clippy::indexing_slicing)]
pub async fn request_state_trienodes(
    connection: PeerConnection,
    permit: RequestPermit,
    state_root: H256,
    paths: Vec<RequestMetadata>,
) -> Result<Vec<Node>, SnapError> {
    request_state_trienodes_tuned(
        connection,
        permit,
        state_root,
        paths,
        MAX_RESPONSE_BYTES,
        PEER_REPLY_TIMEOUT,
    )
    .await
    .map(|(nodes, _)| nodes)
}

/// Adaptive variant of [`request_state_trienodes`] using per-peer byte budget and timeout,
/// returning `(verified_nodes, verified_wire_bytes)`.
pub(crate) async fn request_state_trienodes_tuned(
    mut connection: PeerConnection,
    permit: RequestPermit,
    state_root: H256,
    paths: Vec<RequestMetadata>,
    response_bytes: u64,
    timeout: Duration,
) -> Result<(Vec<Node>, u64), SnapError> {
    let expected_nodes = paths.len();

    let request_id = rand::random();
    let request = RLPxMessage::GetTrieNodes(GetTrieNodes {
        id: request_id,
        root_hash: state_root,
        // [acc_path, acc_path,...] -> [[acc_path], [acc_path]]
        paths: paths
            .iter()
            .map(|vec| vec![Bytes::from(vec.path.encode_compact())])
            .collect(),
        bytes: response_bytes,
    });
    let response = connection.outgoing_request(request, timeout).await;
    drop(permit);

    let verify_start = Instant::now();
    let (nodes, verified_bytes) = match response {
        Ok(RLPxMessage::TrieNodes(trie_nodes)) => {
            let bytes = u64::try_from(trie_nodes.nodes.length()).unwrap_or(u64::MAX);
            let decoded = trie_nodes
                .nodes
                .iter()
                .map(|node| Node::decode(node))
                .collect::<Result<Vec<_>, _>>()
                .map_err(SnapError::from)?;
            (decoded, bytes)
        }
        Ok(other_msg) => {
            return Err(SnapError::Protocol(
                PeerConnectionError::UnexpectedResponse(
                    "TrieNodes".to_string(),
                    other_msg.to_string(),
                ),
            ));
        }
        Err(other_err) => return Err(SnapError::Protocol(other_err)),
    };

    if nodes.is_empty() || nodes.len() > expected_nodes {
        SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
        return Err(SnapError::InvalidData);
    }

    for (index, node) in nodes.iter().enumerate() {
        let Some(expected) = paths.get(index) else {
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
            return Err(SnapError::InvalidData);
        };
        if node.compute_hash(&NativeCrypto).finalize(&NativeCrypto) != expected.hash {
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
            debug!(
                "A peer is sending wrong data for the state trie node {:?}",
                expected.path
            );
            return Err(SnapError::InvalidHash);
        }
    }
    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());

    Ok((nodes, verified_bytes))
}

/// Requests storage trie nodes from an already-selected peer. The `GetTrieNodes`
/// payload carries the state root and the per-account paths (hashed address
/// prefix followed by storage-trie paths, which may be full or partial).
/// Consumes a `RequestPermit` reserved by the caller at peer selection time;
/// the permit drops when this function returns, releasing the slot.
/// Errors are returned as `RequestStorageTrieNodesError` carrying the
/// request ID so the caller can reconcile it with its in-flight map.
pub async fn request_storage_trienodes(
    connection: PeerConnection,
    permit: RequestPermit,
    get_trie_nodes: GetTrieNodes,
) -> Result<TrieNodes, RequestStorageTrieNodesError> {
    request_storage_trienodes_with_timeout(connection, permit, get_trie_nodes, PEER_REPLY_TIMEOUT)
        .await
}

/// Adaptive-timeout variant of [`request_storage_trienodes`].
pub(crate) async fn request_storage_trienodes_with_timeout(
    mut connection: PeerConnection,
    _permit: RequestPermit,
    get_trie_nodes: GetTrieNodes,
    timeout: Duration,
) -> Result<TrieNodes, RequestStorageTrieNodesError> {
    let request_id = get_trie_nodes.id;
    let request = RLPxMessage::GetTrieNodes(get_trie_nodes);
    let res = connection.outgoing_request(request, timeout).await;
    match res {
        Ok(RLPxMessage::TrieNodes(trie_nodes)) => Ok(trie_nodes),
        Ok(other_msg) => Err(RequestStorageTrieNodesError {
            request_id,
            source: SnapError::Protocol(PeerConnectionError::UnexpectedResponse(
                "TrieNodes".to_string(),
                other_msg.to_string(),
            )),
        }),
        Err(e) => Err(RequestStorageTrieNodesError {
            request_id,
            source: SnapError::Protocol(e),
        }),
    }
}

fn verified_empty_suffix(root: H256, start: H256, proof: &[Bytes]) -> bool {
    !proof.is_empty()
        && matches!(
            verify_range(root, &start, &[], &[], &encodable_to_proof(proof)),
            Ok(false)
        )
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::too_many_arguments,
    clippy::type_complexity
)]
async fn request_account_range_worker(
    peers: PeerHandler,
    peer_id: H256,
    connection: PeerConnection,
    permit: RequestPermit,
    sched_guard: SnapInFlightGuard,
    tuning: PeerRequestTuning,
    chunk_start: H256,
    chunk_end: H256,
    state_root: H256,
    response_budget: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
    hedge_budget: (std::sync::Arc<tokio::sync::Semaphore>, u32),
) -> (
    Vec<AccountRangeUnit>,
    H256,
    WorkerOutcome,
    Option<(H256, H256)>,
    Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
) {
    debug!("Requesting account range from peer {peer_id}, chunk: {chunk_start:?} - {chunk_end:?}");
    let verified = send_hedged_snap_request(
        &peers,
        &SUPPORTED_SNAP_CAPABILITIES,
        peer_id,
        connection,
        permit,
        sched_guard,
        tuning,
        Some(response_budget),
        Some(hedge_budget),
        |request_id, response_bytes| {
            RLPxMessage::GetAccountRange(GetAccountRange {
                id: request_id,
                root_hash: state_root,
                starting_hash: chunk_start,
                limit_hash: chunk_end,
                response_bytes,
            })
        },
        |msg| {
            let RLPxMessage::AccountRange(AccountRange {
                id: _,
                accounts,
                proof,
            }) = msg
            else {
                return Err(VerifyFailure::TimeoutOrEmpty);
            };
            let verify_start = Instant::now();
            // Slim RLP wire payload size (zero extra allocation).
            let wire_bytes =
                u64::try_from(accounts.length().saturating_add(proof.length())).unwrap_or(u64::MAX);
            let res = if accounts.is_empty() {
                // A proof of no further keys is a complete answer for a sparse
                // trie. An empty refusal without proof must still be retried.
                if verified_empty_suffix(state_root, chunk_start, &proof) {
                    Ok(((Vec::new(), None), wire_bytes))
                } else if !proof.is_empty() {
                    Err(VerifyFailure::InvalidProof)
                } else {
                    Err(VerifyFailure::TimeoutOrEmpty)
                }
            } else {
                // Validate response — build the verification inputs by borrowing
                // `accounts` so we can still consume it for the filtered output.
                let proof = encodable_to_proof(&proof);
                let account_hashes: Vec<H256> = accounts.iter().map(|u| u.hash).collect();
                let encoded_accounts: Vec<_> =
                    accounts.iter().map(|u| u.account.encode_to_vec()).collect();

                match verify_range(
                    state_root,
                    &chunk_start,
                    &account_hashes,
                    &encoded_accounts,
                    &proof,
                ) {
                    Ok(should_continue) => {
                        let chunk_left = if should_continue {
                            match account_hashes.last() {
                                Some(last_hash) => {
                                    let new_start_u256 = U256::from_big_endian(&last_hash.0) + 1;
                                    let new_start = H256::from_uint(&new_start_u256);
                                    Some((new_start, chunk_end))
                                }
                                None => {
                                    // Unreachable: accounts is non-empty here.
                                    error!("Account hashes last failed, this shouldn't happen");
                                    Some((chunk_start, chunk_end))
                                }
                            }
                        } else {
                            None
                        };
                        let filtered = accounts
                            .into_iter()
                            .filter(|unit| unit.hash <= chunk_end)
                            .collect::<Vec<_>>();
                        Ok(((filtered, chunk_left), wire_bytes))
                    }
                    Err(_) => Err(VerifyFailure::InvalidProof),
                }
            };
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
            res
        },
    )
    .await;

    let (accounts_out, outcome, chunk_left) = match verified.result {
        Ok((accounts, chunk_left)) => (
            accounts,
            WorkerOutcome::Verified {
                verified_bytes: verified.verified_bytes,
                rtt: verified.rtt,
            },
            chunk_left,
        ),
        Err(VerifyFailure::InvalidProof) => {
            tracing::debug!(
                "Received invalid account range from peer {}",
                verified.peer_id
            );
            (
                Vec::new(),
                WorkerOutcome::InvalidProof,
                Some((chunk_start, chunk_end)),
            )
        }
        Err(
            VerifyFailure::TimeoutOrEmpty
            | VerifyFailure::EmptyResponse
            | VerifyFailure::StaleEmptyResponse
            | VerifyFailure::StaleRootMismatch,
        ) => {
            tracing::debug!("Failed to get account range from peer {}", verified.peer_id);
            (
                Vec::new(),
                WorkerOutcome::TimeoutOrEmpty { rtt: verified.rtt },
                Some((chunk_start, chunk_end)),
            )
        }
    };

    (
        accounts_out,
        verified.peer_id,
        outcome,
        chunk_left,
        verified.winning_budget,
    )
}

#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)]
async fn request_storage_ranges_worker(
    peers: PeerHandler,
    task: StorageTask,
    rep_gen: usize,
    defer_mismatched_roots: bool,
    peer_id: H256,
    connection: PeerConnection,
    permit: RequestPermit,
    sched_guard: SnapInFlightGuard,
    tuning: PeerRequestTuning,
    state_root: H256,
    chunk_account_hashes: Vec<H256>,
    chunk_storage_roots: Vec<H256>,
    tx: tokio::sync::mpsc::Sender<StorageTaskResult>,
) -> Result<(), SnapError> {
    let start = task.start_index;
    let end = task.end_index;
    let start_hash = task.start_hash;
    let limit_hash = task.end_hash.unwrap_or(HASH_MAX);
    let proof_err = || {
        if defer_mismatched_roots {
            VerifyFailure::StaleRootMismatch
        } else {
            VerifyFailure::InvalidProof
        }
    };

    let mut tuning = tuning;
    tuning.response_bytes = tuning.response_bytes.min(MAX_STORAGE_RANGE_REQUEST_BYTES);

    tracing::trace!(peer_id = %peer_id, msg_type = "GetStorageRanges", "Sending storage range request");

    let verified = send_hedged_snap_request(
        &peers,
        &SUPPORTED_SNAP_CAPABILITIES,
        peer_id,
        connection,
        permit,
        sched_guard,
        tuning,
        None,
        None,
        |request_id, response_bytes| {
            RLPxMessage::GetStorageRanges(GetStorageRanges {
                id: request_id,
                root_hash: state_root,
                account_hashes: chunk_account_hashes.clone(),
                starting_hash: start_hash,
                limit_hash,
                response_bytes: response_bytes.min(MAX_STORAGE_RANGE_REQUEST_BYTES),
            })
        },
        |msg| {
            let RLPxMessage::StorageRanges(StorageRanges {
                id: _,
                slots,
                proof,
            }) = msg
            else {
                return Err(VerifyFailure::TimeoutOrEmpty);
            };
            // P1-5 parity: verify proof-backed empty storage suffix intervals on the trie path too.
            let is_empty_resp =
                slots.is_empty() || (slots.len() == 1 && slots.first().is_some_and(Vec::is_empty));
            if is_empty_resp
                && task.end_hash.is_some()
                && chunk_storage_roots.len() == 1
                && !proof.is_empty()
                && let Some(&first_root) = chunk_storage_roots.first()
            {
                let verify_start = Instant::now();
                let wire_bytes = u64::try_from(slots.length().saturating_add(proof.length()))
                    .unwrap_or(u64::MAX);
                let proof_vecs = encodable_to_proof(&proof);
                let ok = matches!(
                    verify_range(first_root, &start_hash, &[], &[], &proof_vecs),
                    Ok(false)
                );
                SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                return if ok {
                    Ok(((Vec::new(), end, end, H256::zero(), true), wire_bytes))
                } else {
                    Err(proof_err())
                };
            }
            if is_empty_resp && proof.is_empty() {
                return Err(if defer_mismatched_roots {
                    VerifyFailure::StaleEmptyResponse
                } else {
                    VerifyFailure::EmptyResponse
                });
            }
            if slots.len() > chunk_storage_roots.len() {
                return Err(VerifyFailure::InvalidProof);
            }
            if slots.is_empty() {
                return Err(if defer_mismatched_roots {
                    VerifyFailure::StaleEmptyResponse
                } else {
                    VerifyFailure::EmptyResponse
                });
            }

            let verify_start = Instant::now();
            // Exact RLP wire payload size (zero extra allocation).
            let wire_bytes =
                u64::try_from(slots.length().saturating_add(proof.length())).unwrap_or(u64::MAX);
            let proof = encodable_to_proof(&proof);
            let mut account_storages: Vec<VerifiedStorage> = Vec::with_capacity(slots.len());
            let mut should_continue = false;
            let last_slot_index = slots.len() - 1;
            for (i, next_account_slots) in slots.into_iter().enumerate() {
                if next_account_slots.is_empty() {
                    debug!("Received empty storage range, skipping");
                    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                    return Err(VerifyFailure::InvalidProof);
                }
                let encoded_values = next_account_slots
                    .iter()
                    .map(|slot| slot.data.encode_to_vec())
                    .collect::<Vec<_>>();
                let hashed_keys: Vec<_> = next_account_slots.iter().map(|slot| slot.hash).collect();

                let Some(&storage_root) = chunk_storage_roots.get(i) else {
                    debug!("No storage root for account {i}");
                    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                    return Err(VerifyFailure::InvalidProof);
                };

                let edge = if i == last_slot_index {
                    proof.as_slice()
                } else {
                    &[]
                };
                let Ok((more, nodes)) = verify_range_with_nodes(
                    storage_root,
                    &start_hash,
                    &hashed_keys,
                    &encoded_values,
                    edge,
                ) else {
                    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                    return Err(proof_err());
                };
                should_continue = more;
                let range_end = if edge.is_empty() && task.end_hash.is_none() {
                    None
                } else {
                    hashed_keys.last().copied()
                };
                // Count only slots owned by this requested interval `[start_hash, limit_hash]`
                // so boundary-overrun leaves permitted by snap/1 never overcount verified slots.
                let owned_slots = hashed_keys
                    .iter()
                    .filter(|h| **h >= start_hash && **h <= limit_hash)
                    .count();
                account_storages.push(VerifiedStorage {
                    slots: owned_slots,
                    nodes,
                    range_end,
                });
            }
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());

            let (remaining_start, remaining_end, remaining_start_hash) = if should_continue {
                let Some(last_hash) = account_storages.last().and_then(|s| s.range_end) else {
                    return Err(VerifyFailure::InvalidProof);
                };
                let next_hash_u256 = U256::from_big_endian(&last_hash.0).saturating_add(1.into());
                let next_hash = H256::from_uint(&next_hash_u256);
                (start + account_storages.len() - 1, end, next_hash)
            } else {
                (start + account_storages.len(), end, H256::zero())
            };
            Ok((
                (
                    account_storages,
                    remaining_start,
                    remaining_end,
                    remaining_start_hash,
                    false,
                ),
                wire_bytes,
            ))
        },
    )
    .await;

    let final_peer_id = verified.peer_id;
    let (
        account_storages,
        outcome,
        remaining_start,
        remaining_end,
        remaining_hash_range,
        proof_mismatch,
        empty_response,
        empty_interval_verified,
    ) = match verified.result {
        Ok((
            account_storages,
            remaining_start,
            remaining_end,
            remaining_start_hash,
            empty_interval_verified,
        )) => {
            let slot_count: usize = account_storages.iter().map(|s| s.len()).sum();
            #[cfg(feature = "metrics")]
            ethrex_metrics::sync::METRICS_SYNC.inc_storage_request("success");
            tracing::trace!(peer_id = %final_peer_id, msg_type = "StorageRanges", outcome = "success", slots = slot_count, "Storage range response received");
            (
                account_storages,
                WorkerOutcome::Verified {
                    verified_bytes: verified.verified_bytes,
                    rtt: verified.rtt,
                },
                remaining_start,
                remaining_end,
                (remaining_start_hash, task.end_hash),
                false,
                false,
                empty_interval_verified,
            )
        }
        Err(VerifyFailure::StaleRootMismatch) => {
            #[cfg(feature = "metrics")]
            ethrex_metrics::sync::METRICS_SYNC.inc_storage_request("invalid");
            (
                Vec::new(),
                WorkerOutcome::StaleRootMismatch,
                task.start_index,
                task.end_index,
                (start_hash, task.end_hash),
                true,
                false,
                false,
            )
        }
        Err(VerifyFailure::InvalidProof) => {
            #[cfg(feature = "metrics")]
            ethrex_metrics::sync::METRICS_SYNC.inc_storage_request("invalid");
            (
                Vec::new(),
                WorkerOutcome::InvalidProof,
                task.start_index,
                task.end_index,
                (start_hash, task.end_hash),
                true,
                false,
                false,
            )
        }
        Err(VerifyFailure::StaleEmptyResponse) => {
            #[cfg(feature = "metrics")]
            ethrex_metrics::sync::METRICS_SYNC.inc_storage_request("empty");
            tracing::trace!(peer_id = %final_peer_id, msg_type = "StorageRanges", outcome = "empty", "Storage range response empty");
            (
                Vec::new(),
                WorkerOutcome::StaleRootMismatch,
                task.start_index,
                task.end_index,
                (start_hash, task.end_hash),
                false,
                true,
                false,
            )
        }
        Err(VerifyFailure::EmptyResponse) => {
            #[cfg(feature = "metrics")]
            ethrex_metrics::sync::METRICS_SYNC.inc_storage_request("empty");
            tracing::trace!(peer_id = %final_peer_id, msg_type = "StorageRanges", outcome = "empty", "Storage range response empty");
            (
                Vec::new(),
                WorkerOutcome::TimeoutOrEmpty { rtt: verified.rtt },
                task.start_index,
                task.end_index,
                (start_hash, task.end_hash),
                false,
                true,
                false,
            )
        }
        Err(VerifyFailure::TimeoutOrEmpty) => {
            #[cfg(feature = "metrics")]
            ethrex_metrics::sync::METRICS_SYNC.inc_storage_request("timeout");
            tracing::trace!(peer_id = %final_peer_id, msg_type = "GetStorageRanges", outcome = "timeout", "Storage range request failed");
            (
                Vec::new(),
                WorkerOutcome::TimeoutOrEmpty { rtt: verified.rtt },
                task.start_index,
                task.end_index,
                (start_hash, task.end_hash),
                false,
                false,
                false,
            )
        }
    };

    let task_result = StorageTaskResult {
        start_index: start,
        account_storages,
        peer_id: final_peer_id,
        outcome,
        remaining_start,
        remaining_end,
        remaining_hash_range,
        task_start_hash: start_hash,
        rep_gen,
        proof_mismatch,
        empty_response,
        empty_interval_verified,
    };
    tx.send(task_result).await.ok();
    Ok::<(), SnapError>(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_storage::EngineType;
    use ethrex_trie::{Trie, verify_complete_range};

    #[test]
    fn empty_account_suffix_requires_proof_that_no_keys_remain() {
        let mut trie = Trie::empty_in_memory();
        let key = H256::repeat_byte(0x44);
        trie.insert(key.0.to_vec(), vec![1; 32]).unwrap();
        let root = trie.hash_no_commit(&NativeCrypto);
        let end = H256::repeat_byte(0xff);
        let proof = crate::snap::proof_to_encodable(trie.get_proof(&end.0).unwrap());
        assert!(verified_empty_suffix(root, end, &proof));
        assert!(!verified_empty_suffix(root, end, &[]));
        assert!(!verified_empty_suffix(root, key, &proof));
        assert!(!verified_empty_suffix(root, H256::zero(), &proof));
        assert!(!verified_empty_suffix(H256::zero(), end, &proof));

        trie.insert(H256::zero().0.to_vec(), vec![2; 32]).unwrap();
        let root = trie.hash_no_commit(&NativeCrypto);
        let before = H256::repeat_byte(0x43);
        let proof = crate::snap::proof_to_encodable(trie.get_proof(&before.0).unwrap());
        assert!(!verified_empty_suffix(root, before, &proof));
        let proof = crate::snap::proof_to_encodable(trie.get_proof(&end.0).unwrap());
        assert!(verified_empty_suffix(root, end, &proof));
    }

    #[test]
    fn scheduling_preserves_shared_root_priority_and_address_order() {
        let mut roots = AccountStorageRoots::default();
        let hash = H256::from_low_u64_be;
        // First-seen order differs from numerical root order. There are
        // two shared groups of equal size and two independent accounts.
        for (i, root) in [8, 7, 5, 1, 7, 3, 1, 5, 1].into_iter().enumerate() {
            roots
                .accounts_with_storage_root
                .insert(hash(i as u64), (Some(hash(root)), vec![]));
        }
        let GroupedStorageAccounts {
            groups,
            has_intervals: resumed,
            stale_empty_or_deleted: skipped,
            reused_accounts: reused,
        } = group_storage_accounts(&roots, false, |_| panic!("all roots are known"))
            .expect("group");
        assert!(skipped.is_empty());
        assert!(reused.is_empty());
        assert!(!resumed);
        assert_eq!(
            groups.iter().map(|g| g.root).collect::<Vec<_>>(),
            [1, 7, 5, 8, 3].map(hash)
        );
        assert_eq!(groups[0].owners.accounts(), &[hash(3), hash(6), hash(8)]);
        assert_eq!(groups[1].owners.accounts(), &[hash(1), hash(4)]);
        assert_eq!(groups[4].owners.accounts(), &[hash(5)]);
    }

    #[test]
    fn resumed_group_completes_only_when_its_last_interval_drains() {
        let mut roots = AccountStorageRoots::default();
        let first = H256::repeat_byte(1);
        let owner = H256::repeat_byte(2);
        let root = H256::repeat_byte(3);
        let left = (H256::zero(), first);
        let right = (owner, HASH_MAX);
        roots
            .accounts_with_storage_root
            .insert(first, (Some(root), vec![]));
        roots
            .accounts_with_storage_root
            .insert(owner, (None, vec![left, right]));
        let GroupedStorageAccounts {
            groups,
            has_intervals: resumed,
            stale_empty_or_deleted: skipped,
            reused_accounts: reused,
        } = group_storage_accounts(&roots, false, |account| {
            assert_eq!(account, owner);
            Ok(Some(root))
        })
        .expect("group");
        assert!(skipped.is_empty());
        assert!(reused.is_empty());
        assert!(resumed);
        assert_eq!(groups.len(), 1);
        let accounts = groups[0].owners.accounts();
        assert_eq!(interval_owner(&roots, accounts), Some(owner));
        let mut done = false;
        assert!(clear_completed_interval(&mut roots, accounts, &mut done, right).expect("first"));
        assert!(!done);
        assert!(clear_completed_interval(&mut roots, accounts, &mut done, left).expect("last"));
        assert!(done);
        assert!(accounts.iter().all(|a| roots.healed_accounts.contains(a)));
        assert!(!clear_completed_interval(&mut roots, accounts, &mut done, left).expect("late"));
    }

    #[test]
    fn group_storage_accounts_filters_empty_storage_roots() {
        let mut roots = AccountStorageRoots::default();
        let non_empty_acc = H256::from_low_u64_be(1);
        let empty_acc = H256::from_low_u64_be(2);
        let root = H256::repeat_byte(0xaa);
        roots
            .accounts_with_storage_root
            .insert(non_empty_acc, (Some(root), vec![]));
        roots
            .accounts_with_storage_root
            .insert(empty_acc, (None, vec![]));
        let GroupedStorageAccounts {
            groups,
            has_intervals: resumed,
            stale_empty_or_deleted: empty_accounts,
            reused_accounts,
        } = group_storage_accounts(&roots, false, |account| {
            assert_eq!(account, empty_acc);
            Ok(Some(*EMPTY_TRIE_HASH))
        })
        .expect("group");
        assert!(reused_accounts.is_empty());
        assert!(!resumed);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].owners.accounts(), &[non_empty_acc]);
        assert_eq!(empty_accounts, vec![empty_acc]);
    }

    fn verified_fragment(
        trie: &Trie,
        root: H256,
        start: H256,
        keys: &[H256],
        values: &[Vec<u8>],
    ) -> Vec<TrieNode> {
        let mut proof = trie.get_proof(&start.0).expect("left proof");
        proof.extend(
            trie.get_proof(&keys.last().expect("keys").0)
                .expect("right proof"),
        );
        let (more, nodes) =
            verify_range_with_nodes(root, &start, keys, values, &proof).expect("valid range");
        assert_eq!(
            more,
            verify_range(root, &start, keys, values, &proof).expect("verify")
        );
        nodes
    }

    #[tokio::test]
    async fn split_storage_out_of_order_reopens_without_healing() {
        let store = Store::new("", EngineType::InMemory).expect("store");
        let accounts = [H256::repeat_byte(1), H256::repeat_byte(2)];
        let mut trie = Trie::empty_in_memory();
        let keys = (1..=96u64)
            .map(|i| H256::from_low_u64_be(i * 2))
            .collect::<Vec<_>>();
        let values = (1..=96u8).map(|i| vec![i; 32]).collect::<Vec<_>>();
        for (key, value) in keys.iter().zip(&values) {
            trie.insert(key.0.to_vec(), value.clone()).expect("insert");
        }
        let root = trie.hash_no_commit(&NativeCrypto);
        let mut boundaries = RangeBoundaries::default();
        // The middle request arrives last. The server also returns the first
        // slot beyond its inclusive limit, as permitted by snap/1.
        for (first, stop, start, end, done) in [
            (0, 32, 0, 64, false),
            (64, 96, 130, 192, false),
            (32, 65, 65, 129, true),
        ] {
            let start = H256::from_low_u64_be(start);
            let nodes =
                verified_fragment(&trie, root, start, &keys[first..stop], &values[first..stop]);
            let (nodes, evicted) =
                boundaries.stage(0, start, H256::from_low_u64_be(end), done, nodes);
            assert!(!evicted);
            assert_eq!(
                nodes
                    .iter()
                    .any(|(path, data)| path.is_empty() && !data.is_empty()),
                done
            );
            let (writer, batches) = tokio::sync::mpsc::channel(1);
            let mut batch = StorageBatch::default();
            batch
                .push(&writer, &accounts, nodes, stop - first)
                .await
                .expect("add");
            batch.flush(&writer).await.expect("flush");
            drop(writer);
            write_verified_storage(&store, batches)
                .await
                .expect("write");
        }
        assert_eq!(boundaries.count, 0);
        for account in accounts {
            let stored = store.open_direct_storage_trie(account, root).expect("open");
            for (key, value) in keys.iter().zip(&values) {
                assert_eq!(stored.get(&key.0).expect("read").as_ref(), Some(value));
            }
            stored.validate().expect("complete trie");
        }
    }

    #[test]
    fn resumed_storage_never_publishes_partial_ancestors() {
        let root_node = (Nibbles::default(), vec![1]);
        let interior = (Nibbles::from_slice(&[10]), vec![2]);
        let mut first = RangeBoundaries::default();
        first.stage(
            0,
            H256::zero(),
            H256::repeat_byte(0x70),
            false,
            vec![root_node.clone()],
        );
        assert_eq!(first.count, 1);
        // Each pivot creates its own boundary set. The second one starts
        // mid-contract and may only persist fully covered subtrees.
        let mut next = RangeBoundaries::default();
        let (updates, evicted) = next.stage(
            0,
            H256::repeat_byte(0x71),
            HASH_MAX,
            true,
            vec![root_node, interior.clone()],
        );
        assert!(
            evicted,
            "root boundary invalidated without prior edges must signal healing"
        );
        assert!(updates.contains(&interior));
        assert!(
            updates
                .iter()
                .all(|(path, data)| !path.is_empty() || data.is_empty())
        );
        assert_eq!(next.count, 0);
    }

    #[tokio::test]
    async fn shared_storage_root_is_persisted_under_each_account() {
        let store = Store::new("", EngineType::InMemory).expect("store");
        let accounts = [
            H256::repeat_byte(1),
            H256::repeat_byte(2),
            H256::repeat_byte(3),
        ];
        let key = H256::repeat_byte(4);
        let mut trie = Trie::empty_in_memory();
        trie.insert(key.0.to_vec(), vec![42]).expect("insert");
        let root = trie.hash_no_commit(&NativeCrypto);
        let nodes = verify_complete_range(root, &[key], &[vec![42]]).expect("verify");

        let isolated = crate::snap::telemetry::SnapTelemetry::new();
        // Record the unique verified storage root (1 slot across 3 owners -> 1 unique, 2 dedup).
        isolated.record_storage_batch_verified(1, accounts.len(), 64);

        let before_persisted = SNAP_TELEMETRY.snapshot().persisted_slots;
        let (writer, batches) = tokio::sync::mpsc::channel(1);
        let mut batch = StorageBatch::default();
        batch
            .push(&writer, &accounts, nodes, 1)
            .await
            .expect("buffer");
        batch.flush(&writer).await.expect("flush");
        drop(writer);
        write_verified_storage(&store, batches)
            .await
            .expect("persist");

        let iso_snap = isolated.snapshot();
        assert_eq!(iso_snap.unique_verified_slots, 1);
        assert_eq!(iso_snap.shared_root_dedup_slots, 2);
        assert_eq!(iso_snap.verified_network_bytes, 64);
        assert!(SNAP_TELEMETRY.snapshot().persisted_slots >= before_persisted + 3);

        for account in accounts {
            let stored = store.open_direct_storage_trie(account, root).expect("open");
            assert_eq!(stored.get(key.as_bytes()).expect("read"), Some(vec![42]));
        }
    }

    #[tokio::test]
    async fn wait_for_work_when_queue_is_empty() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        assert_eq!(next_response(&mut rx, false, false).await, None);
        let response = next_response(&mut rx, true, false);
        tokio::pin!(response);
        assert!(futures::poll!(&mut response).is_pending());
        tx.send(42).await.expect("send");
        assert_eq!(response.await, Some(42));
    }

    #[tokio::test]
    async fn streaming_bytecodes_deduplicates_already_stored_hashes_without_peers() {
        let store = Store::new("", EngineType::InMemory).expect("store");
        let code = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]);
        let code_hash = ethrex_common::utils::keccak(&code);
        store
            .write_account_code_batch(vec![(
                code_hash,
                ethrex_common::types::Code::from_bytecode_unchecked(code, code_hash),
            )])
            .await
            .expect("seed code");

        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = crate::types::Node::new(
            std::net::Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        );
        let peer_table = crate::peer_table::PeerTableServer::spawn(
            node.node_id(),
            crate::peer_table::TARGET_PEERS,
            store.clone(),
        );
        let blockchain = std::sync::Arc::new(ethrex_blockchain::Blockchain::default_with_store(
            store.clone(),
        ));
        let ctx = crate::network::P2PContext::new(
            node.clone(),
            crate::types::NetworkConfig::from_node(&node),
            tokio_util::task::TaskTracker::new(),
            signer,
            peer_table.clone(),
            store.clone(),
            blockchain,
            "ethrex/stream-code-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = crate::rlpx::initiator::RLPxInitiator::spawn(ctx);
        let mut peers = PeerHandler::new(peer_table, initiator);
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(vec![code_hash, code_hash]).await.expect("send");
        drop(tx);

        let downloaded = request_bytecodes_streaming(&mut peers, &store, vec![code_hash], rx, true)
            .await
            .expect("streaming should complete without peers when all hashes already exist");
        assert_eq!(downloaded, 0);

        // Missing hashes with zero peers must exit cleanly with a recoverable error once
        // the bounded no-progress timeout elapses, instead of retrying forever.
        let missing_hash = H256::repeat_byte(0x42);
        let (tx2, rx2) = tokio::sync::mpsc::channel(4);
        drop(tx2);
        let err = request_bytecodes_streaming_with_limits(
            &mut peers,
            &store,
            vec![missing_hash],
            rx2,
            false,
            4,
            Duration::from_millis(50),
        )
        .await
        .expect_err("missing bytecode with no peers must terminate after no-progress budget");
        assert!(
            err.is_recoverable(),
            "stalled streaming bytecode download must return a recoverable SyncError, got {err:?}"
        );

        // Store errors mapped via `map_snap_err_to_sync` must stay recoverable `SyncError::Store`.
        let mapped = map_snap_err_to_sync(SnapError::Store(
            ethrex_storage::error::StoreError::Custom("transient db error".into()),
        ));
        assert!(mapped.is_recoverable());
    }
}

#[cfg(test)]
pub(crate) mod storage_range_tail_tests {
    use super::*;
    use crate::{
        network::P2PContext,
        peer_table::PeerTableServer,
        rlpx::{
            connection::server::{ConnectionId, OutboundItem, tx_announcement_tests::session},
            initiator::RLPxInitiator,
            p2p::Capability,
            snap::StorageSlot,
        },
        snap::process_storage_ranges_request,
        sync::calculate_staleness_timestamp,
        types::{NetworkConfig, Node},
        utils::current_unix_time,
    };
    use ethrex_blockchain::Blockchain;
    use ethrex_common::{
        Address,
        types::{Genesis, GenesisAccount},
    };
    use ethrex_crypto::keccak::keccak_hash;
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;
    use std::sync::{Arc, atomic::AtomicUsize};
    use tokio::sync::{Semaphore, mpsc};
    use tokio_util::task::TaskTracker;

    /// A state with one account holding storage.
    pub(crate) struct State {
        pub(crate) store: Store,
        pub(crate) root: H256,
        pub(crate) account: H256,
        pub(crate) storage_root: H256,
        /// The hashes of the slots, in trie order.
        pub(crate) slots: Vec<H256>,
    }

    /// A state whose account holds `slots` storage slots.
    pub(crate) async fn state(slots: u64) -> State {
        let address = Address::from_low_u64_be(0x1001);
        let genesis = Genesis {
            alloc: [(
                address,
                GenesisAccount {
                    code: Bytes::new(),
                    storage: (1..=slots)
                        .map(|key| (U256::from(key), U256::from(key * 100)))
                        .collect(),
                    balance: U256::one(),
                    nonce: 0,
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let mut store = Store::new("memory", EngineType::InMemory).expect("store");
        store.add_initial_state(genesis).await.expect("genesis");
        let root = store
            .get_block_header(0)
            .expect("header")
            .expect("genesis")
            .state_root;
        let account = H256(keccak_hash(address.as_bytes()));
        let (_, account_state) = store
            .iter_accounts(root)
            .expect("accounts")
            .find(|(hash, _)| *hash == account)
            .expect("account");
        let slots = store
            .iter_storage(root, account)
            .expect("storage")
            .expect("account")
            .map(|(hash, _)| hash)
            .collect();
        State {
            store,
            root,
            account,
            storage_root: account_state.storage_root,
            slots,
        }
    }

    pub(crate) fn after(hash: H256) -> H256 {
        H256::from_uint(&(U256::from_big_endian(&hash.0) + 1))
    }

    pub(crate) fn before(hash: H256) -> H256 {
        H256::from_uint(&(U256::from_big_endian(&hash.0) - 1))
    }

    /// A handler connected to one snap/1 peer, with the peer's id, its connection, and the
    /// receiving end of what the handler sends it.
    pub(crate) async fn connect_peer(
        store: &Store,
    ) -> (
        PeerHandler,
        H256,
        PeerConnection,
        mpsc::Receiver<OutboundItem>,
    ) {
        let (session_state, outbound) = session(68);
        let peer = session_state.node.clone();
        let connection = PeerConnection::start_established_for_test(session_state);

        let peer_table = PeerTableServer::spawn(H256::zero(), 10, store.clone());
        let registered = peer_table
            .new_connected_peer(
                peer.clone(),
                connection.clone(),
                ConnectionId::next(),
                vec![Capability::snap(1)],
                vec![Capability::snap(1)],
                None,
                false,
            )
            .await
            .expect("register peer");
        assert!(registered.is_some());
        let local_node = Node::new(
            "127.0.0.1".parse().expect("address"),
            30303,
            30303,
            Default::default(),
        );
        let context = P2PContext::new(
            local_node.clone(),
            NetworkConfig::from_node(&local_node),
            TaskTracker::default(),
            SecretKey::from_byte_array(&[0xcd; 32]).expect("32 bytes, within curve order"),
            peer_table.clone(),
            store.clone(),
            Arc::new(Blockchain::for_test_harness(store.clone())),
            String::new(),
            None,
            3_600_000,
            100.0,
        )
        .expect("p2p context");
        let peers = PeerHandler::new(peer_table, RLPxInitiator::spawn_on_thread(context));
        (peers, peer.node_id(), connection, outbound)
    }

    /// What a download of one pending interval left behind.
    struct Download {
        roots: AccountStorageRoots,
        /// The `GetStorageRanges` requests the peer answered.
        requests: usize,
        peer_score: i64,
    }

    /// Downloads the interval of `state`'s account from `start` to the last hash, from one
    /// snap/1 peer. The peer answers as a node holding `state` does, through
    /// `process_storage_ranges_request`, after `alter` changes the reply to the request of
    /// that index.
    async fn download_interval(
        state: &State,
        start: H256,
        alter: impl Fn(usize, &mut StorageRanges) + Send + 'static,
    ) -> Download {
        download_interval_until(state, start, current_unix_time(), usize::MAX, alter).await
    }

    /// [`download_interval`] under a pivot of `pivot_timestamp`, which ends the download once
    /// it is stale, from a peer that answers the first `answers` requests only.
    async fn download_interval_until(
        state: &State,
        start: H256,
        pivot_timestamp: u64,
        answers: usize,
        alter: impl Fn(usize, &mut StorageRanges) + Send + 'static,
    ) -> Download {
        let (mut peers, peer_id, connection, mut outbound) = connect_peer(&state.store).await;

        let requests = Arc::new(AtomicUsize::new(0));
        let server_store = state.store.clone();
        let answered = requests.clone();
        let server = tokio::spawn(async move {
            let permits = Arc::new(Semaphore::new(1));
            while let Some(item) = outbound.recv().await {
                let RLPxMessage::GetStorageRanges(request) = item.message else {
                    continue;
                };
                if answered.load(Ordering::Relaxed) == answers {
                    continue;
                }
                let mut reply = process_storage_ranges_request(request, server_store.clone())
                    .await
                    .expect("storage ranges");
                alter(answered.fetch_add(1, Ordering::Relaxed), &mut reply);
                let permit = permits.clone().acquire_owned().await.expect("permit");
                connection
                    .incoming_message_for_test(RLPxMessage::StorageRanges(reply), permit)
                    .expect("deliver the reply");
            }
        });

        let mut roots = AccountStorageRoots::default();
        roots.accounts_with_storage_root.insert(
            state.account,
            (Some(state.storage_root), vec![(start, HASH_MAX)]),
        );
        let mut pivot = BlockHeader {
            state_root: state.root,
            timestamp: pivot_timestamp,
            ..Default::default()
        };
        let snapshots = tempfile::tempdir().expect("tempdir");
        tokio::time::timeout(
            Duration::from_secs(30),
            request_storage_ranges(
                &mut peers,
                &mut roots,
                snapshots.path(),
                0,
                &mut pivot,
                state.store.clone(),
            ),
        )
        .await
        .expect("the download must end")
        .expect("the download must succeed");
        server.abort();

        Download {
            roots,
            requests: requests.load(Ordering::Relaxed),
            peer_score: peers
                .peer_table
                .get_score(peer_id)
                .await
                .expect("peer score"),
        }
    }

    /// An interval that starts past the account's last slot is answered with the account's
    /// empty slot list and the proof that no slot is left. That completes it: the account is
    /// done after one request, and the peer is credited for its answer. So it is when the peer
    /// leaves the empty list out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interval_past_the_last_slot_completes_on_its_proof() {
        for slots in [1, 4] {
            let state = state(slots).await;
            let past_the_last = after(*state.slots.last().expect("slot"));
            for leave_the_list_out in [false, true] {
                let download = download_interval(&state, past_the_last, move |_, reply| {
                    assert!(matches!(reply.slots.as_slice(), [list] if list.is_empty()));
                    assert!(!reply.proof.is_empty());
                    if leave_the_list_out {
                        reply.slots.clear();
                    }
                })
                .await;
                assert_eq!(download.requests, 1);
                assert!(download.roots.accounts_with_storage_root.is_empty());
                assert!(download.roots.healed_accounts.contains(&state.account));
                assert_eq!(download.peer_score, 1);
            }
        }
    }

    /// An empty reply whose proof holds a slot of the interval does not complete it, though the
    /// path to that slot is a prefix of the interval's start: the interval stays pending as it
    /// was, and the peer is not credited. With one slot the storage root is that slot's leaf;
    /// with four, the leaf is under a branch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interval_stays_pending_when_the_proof_of_an_empty_reply_holds_a_slot() {
        // Long enough for the first reply to be handled before the pivot is stale.
        let seconds_left = 3;
        let single = state(1).await;
        let several = state(4).await;
        let pivot_timestamp = current_unix_time() + seconds_left - calculate_staleness_timestamp(0);
        let refused = async |state: &State, emptied: Vec<Vec<StorageSlot>>| {
            let start = before(*state.slots.last().expect("slot"));
            let download =
                download_interval_until(state, start, pivot_timestamp, 1, move |_, reply| {
                    assert_eq!(reply.slots.len(), 1);
                    assert_eq!(reply.slots[0].len(), 1);
                    assert!(!reply.proof.is_empty());
                    reply.slots = emptied.clone();
                })
                .await;
            assert_eq!(download.requests, 1);
            let (_, pending) = &download.roots.accounts_with_storage_root[&state.account];
            assert_eq!(pending, &vec![(start, HASH_MAX)]);
            assert!(download.peer_score < 0);
        };
        tokio::join!(
            refused(&single, vec![]),
            refused(&single, vec![vec![]]),
            refused(&several, vec![]),
            refused(&several, vec![vec![]]),
        );
    }

    /// An empty slot list is believed only with a proof that no slot is left: one without a
    /// proof leaves the interval to be requested again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_slot_list_without_its_proof_is_requested_again() {
        let state = state(4).await;
        let download = download_interval(&state, after(state.slots[1]), |index, reply| {
            assert_eq!(reply.slots.len(), 1);
            assert_eq!(reply.slots[0].len(), 2);
            if index == 0 {
                reply.slots.clear();
                reply.proof.clear();
            }
        })
        .await;
        assert_eq!(download.requests, 2);
        assert!(download.roots.accounts_with_storage_root.is_empty());
        assert!(download.roots.healed_accounts.contains(&state.account));
    }
}
