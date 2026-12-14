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
        AccountStorageRoots, SnapBlockSyncState, block_is_stale, code_collector::CodeHashCollector,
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
    sync::atomic::Ordering,
    time::{Duration, Instant, SystemTime},
};
use tracing::{debug, error, trace, warn};

// Re-export DumpError from error module
pub use super::error::DumpError;

/// Verification failure classification for hedged snap responses.
#[derive(Debug, Clone, Copy)]
enum VerifyFailure {
    TimeoutOrEmpty,
    InvalidProof,
}

/// Verified outcome of a snap wire request after optional straggler hedging.
struct VerifiedHedgeOutcome<T> {
    peer_id: H256,
    result: Result<T, VerifyFailure>,
    verified_bytes: u64,
    rtt: Duration,
}

/// Classification of a verified/unverified snap worker response for scheduler feedback.
#[derive(Debug, Clone, Copy)]
enum WorkerOutcome {
    Verified { verified_bytes: u64, rtt: Duration },
    TimeoutOrEmpty { rtt: Duration },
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
        VerifyFailure::TimeoutOrEmpty => {
            peers
                .snap_scheduler
                .record_timeout_or_empty(peer_id, rtt, now);
            let _ = peers.peer_table.record_failure(peer_id);
        }
        VerifyFailure::InvalidProof => {
            peers.snap_scheduler.record_invalid_proof(peer_id, now);
            let _ = peers.peer_table.record_critical_failure(peer_id);
        }
    }
}

/// Sends a snap wire request to the selected primary peer with its adaptive timeout and
/// byte budget. If the request lingers past `primary_tuning.hedge_after`, speculatively
/// dispatches a duplicate request to a strictly higher-ranked peer (bounded globally by
/// `SnapPeerScheduler`). The losing future is only cancelled AFTER the winning response
/// cryptographically verifies, so a fast malformed response can never sabotage an honest peer.
#[allow(clippy::too_many_arguments)]
async fn send_hedged_snap_request<T, F, V>(
    peers: &PeerHandler,
    capabilities: &[Capability],
    primary_peer_id: H256,
    mut primary_conn: PeerConnection,
    primary_permit: RequestPermit,
    primary_guard: SnapInFlightGuard,
    primary_tuning: PeerRequestTuning,
    build_request: F,
    verify_response: V,
) -> VerifiedHedgeOutcome<T>
where
    F: Fn(u64, u64) -> RLPxMessage,
    V: Fn(RLPxMessage) -> Result<(T, u64), VerifyFailure>,
{
    let primary_start = Instant::now();
    let primary_req = build_request(rand::random(), primary_tuning.response_bytes);
    let primary_fut = primary_conn.outgoing_request(primary_req, primary_tuning.timeout);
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
            Ok(msg) => match verify_response(msg) {
                Ok((val, verified_bytes)) => VerifiedHedgeOutcome {
                    peer_id: primary_peer_id,
                    result: Ok(val),
                    verified_bytes,
                    rtt,
                },
                Err(failure) => VerifiedHedgeOutcome {
                    peer_id: primary_peer_id,
                    result: Err(failure),
                    verified_bytes: 0,
                    rtt,
                },
            },
            Err(_) => VerifiedHedgeOutcome {
                peer_id: primary_peer_id,
                result: Err(VerifyFailure::TimeoutOrEmpty),
                verified_bytes: 0,
                rtt,
            },
        };
    }

    // Straggler path: try to hedge onto a strictly higher-ranked peer.
    let hedge_selection = peers
        .select_snap_hedge_peer(capabilities, primary_peer_id)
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
        let response = primary_fut.await;
        drop(primary_permit);
        drop(primary_guard);
        let rtt = primary_start.elapsed();
        return match response {
            Ok(msg) => match verify_response(msg) {
                Ok((val, verified_bytes)) => VerifiedHedgeOutcome {
                    peer_id: primary_peer_id,
                    result: Ok(val),
                    verified_bytes,
                    rtt,
                },
                Err(failure) => VerifiedHedgeOutcome {
                    peer_id: primary_peer_id,
                    result: Err(failure),
                    verified_bytes: 0,
                    rtt,
                },
            },
            Err(_) => VerifiedHedgeOutcome {
                peer_id: primary_peer_id,
                result: Err(VerifyFailure::TimeoutOrEmpty),
                verified_bytes: 0,
                rtt,
            },
        };
    };

    SNAP_TELEMETRY.record_hedge_triggered();
    let hedge_start = Instant::now();
    let hedge_req = build_request(rand::random(), hedge_tuning.response_bytes);
    let hedge_fut = hedge_conn.outgoing_request(hedge_req, hedge_tuning.timeout);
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
                Ok(msg) => verify_response(msg),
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
                    }
                }
                Err(failure) => {
                    // Primary failed or sent invalid data; penalize it immediately and await hedge.
                    record_immediate_failure(peers, primary_peer_id, failure, primary_rtt);
                    let hedge_res = hedge_fut.await;
                    let hedge_rtt = hedge_start.elapsed();
                    drop(hedge_permit);
                    drop(hedge_guard);
                    match hedge_res {
                        Ok(msg) => match verify_response(msg) {
                            Ok((val, verified_bytes)) => {
                                SNAP_TELEMETRY.record_hedge_won();
                                VerifiedHedgeOutcome {
                                    peer_id: hedge_peer_id,
                                    result: Ok(val),
                                    verified_bytes,
                                    rtt: hedge_rtt,
                                }
                            }
                            Err(h_failure) => VerifiedHedgeOutcome {
                                peer_id: hedge_peer_id,
                                result: Err(h_failure),
                                verified_bytes: 0,
                                rtt: hedge_rtt,
                            },
                        },
                        Err(_) => VerifiedHedgeOutcome {
                            peer_id: hedge_peer_id,
                            result: Err(VerifyFailure::TimeoutOrEmpty),
                            verified_bytes: 0,
                            rtt: hedge_rtt,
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
                Ok(msg) => verify_response(msg),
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
                    }
                }
                Err(h_failure) => {
                    // Hedge failed or sent invalid data; quarantine/penalize hedge and keep primary!
                    record_immediate_failure(peers, hedge_peer_id, h_failure, hedge_rtt);
                    let primary_res = primary_fut.await;
                    let primary_rtt = primary_start.elapsed();
                    drop(primary_permit);
                    drop(primary_guard);
                    match primary_res {
                        Ok(msg) => match verify_response(msg) {
                            Ok((val, verified_bytes)) => VerifiedHedgeOutcome {
                                peer_id: primary_peer_id,
                                result: Ok(val),
                                verified_bytes,
                                rtt: primary_rtt,
                            },
                            Err(p_failure) => VerifiedHedgeOutcome {
                                peer_id: primary_peer_id,
                                result: Err(p_failure),
                                verified_bytes: 0,
                                rtt: primary_rtt,
                            },
                        },
                        Err(_) => VerifiedHedgeOutcome {
                            peer_id: primary_peer_id,
                            result: Err(VerifyFailure::TimeoutOrEmpty),
                            verified_bytes: 0,
                            rtt: primary_rtt,
                        },
                    }
                }
            }
        }
    }
}

fn record_worker_feedback(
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
        self.count -= edges.len();
        Some(edges)
    }

    fn stage(
        &mut self,
        index: usize,
        start: H256,
        end: H256,
        done: bool,
        mut nodes: Vec<TrieNode>,
    ) -> Vec<TrieNode> {
        // Bound the aggregate number of retained edge nodes across contracts.
        // An RLP branch with 16 hash references is about 530 bytes.
        const MAX_EDGES: usize = 128 * 1024;
        if nodes.is_empty() {
            self.take(index);
            return nodes;
        }
        if start.is_zero() {
            self.pending.entry(index).or_default();
        }
        let left = Nibbles::from_bytes(&start.0);
        let right = Nibbles::from_bytes(&end.0);
        let mut pending = self.pending.get_mut(&index);
        nodes.retain_mut(|(path, bytes)| {
            let lo = path.compare_prefix(&left);
            let hi = path.compare_prefix(&right);
            if lo.is_lt() || hi.is_gt() {
                // Peers may overrun an interval by a leaf. Its owner will
                // supply it, potentially under a different pivot.
                return false;
            }
            if lo.is_eq() || hi.is_eq() {
                if let Some(edges) = &mut pending
                    && edges.insert(path.clone(), std::mem::take(bytes)).is_none()
                {
                    self.count += 1;
                }
                // Invalidate any older parent before healing can trust it.
                bytes.clear();
            }
            true
        });
        if self.count > MAX_EDGES {
            self.take(index);
        } else if done && let Some(edges) = self.take(index) {
            nodes.extend(edges);
        }
        nodes
    }
}

#[derive(Default)]
struct StorageBatch {
    updates: ethrex_storage::store::StorageUpdates,
    nodes: usize,
    slots: usize,
}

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

/// Collect in address order. Only shared roots need sorting. Preserve the
/// original descending fanout and ascending first-address tie break.
/// Accounts whose resolved storage root is `EMPTY_TRIE_HASH` (e.g. cleared after
/// state healing) are returned separately so they are dropped before dispatch —
/// snap/1 servers omit empty-root accounts, which would shift bulk responses.
fn group_storage_accounts(
    roots: &AccountStorageRoots,
    mut lookup: impl FnMut(H256) -> Result<H256, SnapError>,
) -> Result<(Vec<StorageGroup>, bool, Vec<H256>), SnapError> {
    let mut has_intervals = false;
    let mut empty_accounts = Vec::new();
    let mut groups = IndexMap::<H256, StorageOwners>::new();
    for (&account, (known_root, intervals)) in &roots.accounts_with_storage_root {
        let root = match known_root {
            Some(root) => *root,
            None => lookup(account)?,
        };
        if root == *EMPTY_TRIE_HASH {
            empty_accounts.push(account);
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
    Ok((ordered, has_intervals, empty_accounts))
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
    mut metadata: Option<(&mut AccountStorageRoots, &mut CodeHashCollector)>,
    history: &mut Option<tokio::sync::oneshot::Receiver<Vec<H256>>>,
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
    async_fs::ensure_dir_exists(account_state_snapshots_dir).await?;

    // channel to send the tasks to the peers
    struct AccountTaskResult {
        accounts: Vec<AccountRangeUnit>,
        peer_id: H256,
        outcome: WorkerOutcome,
        chunk_left: Option<(H256, H256)>,
    }
    let (task_sender, mut task_receiver) = tokio::sync::mpsc::channel::<AccountTaskResult>(1000);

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
                Ok(hashes) => {
                    block_sync_state.block_hashes = hashes;
                    *history = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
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
        if !chunk.is_empty()
            && (done || chunk.len() * size_of::<(H256, AccountState)>() >= RANGE_FILE_CHUNK_SIZE)
        {
            // Bound memory when sorting and writing snapshots lags behind the peers.
            if write_set.len() >= 2
                && let Some(result) = write_set.join_next().await
            {
                result??;
            }
            let path = get_account_state_snapshot_file(account_state_snapshots_dir, chunk_file);
            let batch = std::mem::take(&mut chunk);
            write_set.spawn_blocking(move || {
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
        if let Some(AccountTaskResult {
            accounts,
            peer_id,
            outcome,
            chunk_left: chunk_start_end,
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
                for unit in &accounts {
                    if unit.account.code_hash != *EMPTY_KECCAK_HASH {
                        codes.add(unit.account.code_hash);
                    }
                    if unit.account.storage_root != *EMPTY_TRIE_HASH {
                        storage
                            .accounts_with_storage_root
                            .insert(unit.hash, (Some(unit.account.storage_root), Vec::new()));
                    }
                }
                codes
                    .flush_if_needed()
                    .await
                    .map_err(|err| SnapError::InternalError(err.to_string()))?;
            }
            chunk.extend(accounts.into_iter().map(|unit| (unit.hash, unit.account)));
        }

        if tasks_queue_not_started.is_empty() {
            continue;
        }
        // A pivot update also needs a free peer. Never hold a request
        // permit while waiting on the history barrier or updating the pivot.
        if block_is_stale(pivot_header) {
            debug!("Pivot became stale during account range download, updating pivot");
            if let Some(rx) = history.take() {
                let Ok(hashes) = rx.await else {
                    while let Some(result) = write_set.join_next().await {
                        result??;
                    }
                    return Err(SnapError::ValidationError(
                        "snap header download failed".into(),
                    ));
                };
                block_sync_state.block_hashes = hashes;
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
            .map_err(|err| SnapError::InternalError(err.to_string()))?
        }

        let Some((peer_id, connection, permit, tuning, sched_guard)) = peers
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

        let Some((chunk_start, chunk_end)) = tasks_queue_not_started.pop_front() else {
            continue;
        };

        let tx = task_sender.clone();
        let worker_peers = peers.clone();
        let state_root = pivot_header.state_root;

        tokio::spawn(async move {
            let (accounts, final_peer_id, outcome, chunk_left) = request_account_range_worker(
                worker_peers,
                peer_id,
                connection,
                permit,
                sched_guard,
                tuning,
                chunk_start,
                chunk_end,
                state_root,
            )
            .await;
            let _ = tx
                .send(AccountTaskResult {
                    accounts,
                    peer_id: final_peer_id,
                    outcome,
                    chunk_left,
                })
                .await;
        });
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
                Err(VerifyFailure::TimeoutOrEmpty) => (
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
) -> Result<(), SnapError> {
    // Drain the bounded writer before changing pivot or starting healing.
    let (writer, batches) = tokio::sync::mpsc::channel(1);
    let (download, written) = tokio::join!(
        download_storage_ranges(peers, account_storage_roots, pivot_header, store, writer),
        write_verified_storage(store, batches),
    );
    written?;
    download
}

async fn download_storage_ranges(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    pivot_header: &BlockHeader,
    store: &Store,
    writer: tokio::sync::mpsc::Sender<StorageBatch>,
) -> Result<(), SnapError> {
    METRICS
        .current_step
        .set(CurrentStepValue::RequestingStorageRanges);
    debug!("Starting request_storage_ranges function");
    let (groups, has_intervals, empty_accounts) =
        group_storage_accounts(account_storage_roots, |account| {
            store
                .get_account_state_by_root_and_acc_hash(pivot_header.state_root, account)?
                .map(|state| state.storage_root)
                .ok_or_else(|| {
                    SnapError::InternalError(
                        "Could not find account that should have been downloaded or healed"
                            .to_string(),
                    )
                })
        })?;
    for account in empty_accounts {
        account_storage_roots
            .accounts_with_storage_root
            .remove(&account);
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
    let mut boundaries = RangeBoundaries::default();
    let mut peers_busy = false;
    let mut verified = StorageBatch::default();
    let mut window = tokio::time::Instant::now();
    let mut telemetry_window_start = SNAP_TELEMETRY.snapshot();
    let mut serving_peers = std::collections::HashSet::new();
    let mut failed_batches = 0u64;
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
                "Snap storage download over the last interval"
            );
            serving_peers.clear();
            telemetry_window_start = telemetry_now;
            window = tokio::time::Instant::now();
            failed_batches = 0;
        }
        let waiting_on_peers = tasks_queue_not_started.is_empty()
            || outstanding >= MAX_STORAGE_RESPONSES
            || peers_busy;
        let wait_start = waiting_on_peers.then(Instant::now);
        let next = next_response(
            &mut task_receiver,
            tasks_queue_not_started.is_empty() || outstanding >= MAX_STORAGE_RESPONSES,
            peers_busy,
        )
        .await;
        if let Some(started) = wait_start {
            SNAP_TELEMETRY.record_wait_peer(started.elapsed());
        }
        if let Some(result) = next {
            let StorageTaskResult {
                start_index,
                account_storages,
                peer_id,
                outcome,
                remaining_start,
                remaining_end,
                remaining_hash_range: (hash_start, hash_end),
                task_start_hash,
            } = result;
            outstanding -= 1;
            completed_tasks += 1;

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
                        *served_root = None;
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
                    boundaries.stage(
                        index,
                        task_start_hash,
                        last.min(hash_end.unwrap_or(HASH_MAX)),
                        done,
                        storage.nodes,
                    )
                } else {
                    storage.nodes
                };
                let persisted_slots = if nodes.is_empty() { 0 } else { storage.slots };
                verified
                    .push(&writer, accounts, nodes, persisted_slots)
                    .await?;
            }
        }

        if block_is_stale(pivot_header) {
            debug!("Pivot became stale during storage range download, stopping this round");
            break;
        }

        if tasks_queue_not_started.is_empty() {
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

        let (chunk_account_hashes, chunk_storage_roots): (Vec<_>, Vec<_>) = groups
            [task.start_index..task.end_index]
            .iter()
            .map(|group| (group.owners.accounts()[0], group.root))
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

    verified.flush(&writer).await?;
    let pending = &mut account_storage_roots.accounts_with_storage_root;
    if completed.iter().all(|done| *done) {
        pending.clear();
    } else {
        for (group, done) in groups.iter().zip(completed) {
            if done {
                for account in group.owners.accounts() {
                    pending.remove(account);
                }
            }
        }
    }

    Ok(())
}

/// Requests state trie nodes at the given paths from an already-selected peer.
/// Releases the peer slot as soon as the wire response is in; hash
/// verification below is pure computation.
/// Returns `SnapError::InvalidHash` if any returned node's hash does not match
/// the requested path, and `SnapError::InvalidData` on an empty or oversized
/// response.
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
            let bytes = trie_nodes.nodes.length() as u64;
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
        if node.compute_hash(&NativeCrypto).finalize(&NativeCrypto) != paths[index].hash {
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
            debug!(
                "A peer is sending wrong data for the state trie node {:?}",
                paths[index].path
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

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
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
) -> (
    Vec<AccountRangeUnit>,
    H256,
    WorkerOutcome,
    Option<(H256, H256)>,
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
            let wire_bytes = (accounts.length() + proof.length()) as u64;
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
        Err(VerifyFailure::TimeoutOrEmpty) => {
            tracing::debug!("Failed to get account range from peer {}", verified.peer_id);
            (
                Vec::new(),
                WorkerOutcome::TimeoutOrEmpty { rtt: verified.rtt },
                Some((chunk_start, chunk_end)),
            )
        }
    };

    (accounts_out, verified.peer_id, outcome, chunk_left)
}

#[allow(clippy::too_many_arguments)]
async fn request_storage_ranges_worker(
    peers: PeerHandler,
    task: StorageTask,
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

    tracing::trace!(peer_id = %peer_id, msg_type = "GetStorageRanges", "Sending storage range request");

    let verified = send_hedged_snap_request(
        &peers,
        &SUPPORTED_SNAP_CAPABILITIES,
        peer_id,
        connection,
        permit,
        sched_guard,
        tuning,
        |request_id, response_bytes| {
            RLPxMessage::GetStorageRanges(GetStorageRanges {
                id: request_id,
                root_hash: state_root,
                account_hashes: chunk_account_hashes.clone(),
                starting_hash: start_hash,
                limit_hash,
                response_bytes,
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
            if slots.is_empty() && proof.is_empty() {
                return Err(VerifyFailure::TimeoutOrEmpty);
            }
            if slots.len() > chunk_storage_roots.len() {
                return Err(VerifyFailure::InvalidProof);
            }
            if slots.is_empty() {
                return Err(VerifyFailure::TimeoutOrEmpty);
            }

            let verify_start = Instant::now();
            // Exact RLP wire payload size (zero extra allocation).
            let wire_bytes = (slots.length() + proof.length()) as u64;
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
                    return Err(VerifyFailure::InvalidProof);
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
                ),
                wire_bytes,
            ))
        },
    )
    .await;

    let final_peer_id = verified.peer_id;
    let (account_storages, outcome, remaining_start, remaining_end, remaining_hash_range) =
        match verified.result {
            Ok((account_storages, remaining_start, remaining_end, remaining_start_hash)) => {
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
        let (groups, resumed, empty_accounts) =
            group_storage_accounts(&roots, |_| panic!("all roots are known")).expect("group");
        assert!(!resumed);
        assert!(empty_accounts.is_empty());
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
        let (groups, resumed, empty_accounts) = group_storage_accounts(&roots, |account| {
            assert_eq!(account, owner);
            Ok(root)
        })
        .expect("group");
        assert!(resumed);
        assert!(empty_accounts.is_empty());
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
        let (groups, resumed, empty_accounts) = group_storage_accounts(&roots, |account| {
            assert_eq!(account, empty_acc);
            Ok(*EMPTY_TRIE_HASH)
        })
        .expect("group");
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
            let nodes = boundaries.stage(0, start, H256::from_low_u64_be(end), done, nodes);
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
        let updates = next.stage(
            0,
            H256::repeat_byte(0x71),
            HASH_MAX,
            true,
            vec![root_node, interior.clone()],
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
}
