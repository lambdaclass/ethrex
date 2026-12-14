//! Sound flat-state Snap/1 healing against [`SnapFlatStaging`].
//!
//! Eliminates intermediate RocksDB trie persistence on EthrexDB while keeping
//! Snap/1 state and storage healing 100% cryptographically verified:
//! - Walks top-down from `pivot.state_root` (and each modified contract's
//!   `storage_root`), skipping unchanged subtrees in O(1) via [`FlatAccountHashIndex`]
//!   and [`FlatStorageHashIndex`].
//! - Applies every hash-verified `Node::Leaf`, `Node::Extension`, `Node::Branch`,
//!   and recursively embedded inline `NodeRef::Node` directly to flat staging,
//!   including exact range deletions for empty branches, shortened extensions,
//!   and collapsed leaves.
//! - Preserves verified storage across pivot moves: if a healed account's
//!   `storage_root` matches `storage_accounts.verified_storage_roots`, it is
//!   skipped with zero redundant storage downloads or storage healing.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::AccountState;
use ethrex_common::{BigEndianHash, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_trie::{Nibbles, Node, NodeHash, NodeRef};
use rand::random;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::task::JoinSet;
use tracing::{debug, info, trace};

use crate::metrics::{CurrentStepValue, METRICS};
use crate::peer_handler::{PeerHandler, RequestMetadata};
use crate::peer_table::PeerTableServerProtocol as _;
use crate::rlpx::p2p::SNAP1_ONLY_CAPABILITIES;
use crate::rlpx::snap::{GetTrieNodes, TrieNodes};
use crate::snap::client::{request_state_trienodes_tuned, request_storage_trienodes_with_timeout};
use crate::snap::constants::{
    MAX_IN_FLIGHT_REQUESTS, NODE_BATCH_SIZE, SHOW_PROGRESS_INTERVAL_DURATION, STORAGE_BATCH_SIZE,
};
use crate::snap::telemetry::SNAP_TELEMETRY;
use crate::snap::{RequestStorageTrieNodesError, SnapError};
use crate::sync::code_collector::CodeHashCollector;
use crate::sync::flat_staging::{
    FlatAccountHashIndex, FlatStorageHashIndex, STORAGE_HASH_CACHE_DEPTH, SnapFlatStaging,
    StorageIndexBuildOutcome, nibble_prefix_range,
};
use crate::sync::{AccountStorageRoots, SyncError};
use crate::utils::current_unix_time;

/// Timing breakdown emitted by flat healing passes for Mainnet bottleneck visibility.
#[derive(Debug, Default, Clone, Copy)]
pub struct FlatHealingTimings {
    pub healing_ms: u64,
    pub wait_peer_ms: u64,
    pub verify_cpu_ms: u64,
    pub disk_write_ms: u64,
    pub state_leafs_healed: u64,
    pub storage_leafs_healed: u64,
    pub storage_accounts_reused: u64,
}

#[derive(Debug, Clone)]
struct DepthOrderedStateReq(RequestMetadata);

impl PartialEq for DepthOrderedStateReq {
    fn eq(&self, other: &Self) -> bool {
        self.0.path.len() == other.0.path.len()
    }
}

impl Eq for DepthOrderedStateReq {}

impl PartialOrd for DepthOrderedStateReq {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for DepthOrderedStateReq {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.0.path.len().cmp(&other.0.path.len())
    }
}

#[derive(Debug, Clone)]
struct StorageHealRequest {
    account_hash: H256,
    acc_path: Nibbles,
    storage_path: Nibbles,
    hash: H256,
}

#[derive(Debug, Clone)]
struct DepthOrderedStorageReq(StorageHealRequest);

impl PartialEq for DepthOrderedStorageReq {
    fn eq(&self, other: &Self) -> bool {
        self.0.storage_path.len() == other.0.storage_path.len()
    }
}

impl Eq for DepthOrderedStorageReq {}

impl PartialOrd for DepthOrderedStorageReq {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for DepthOrderedStorageReq {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.0.storage_path.len().cmp(&other.0.storage_path.len())
    }
}

struct InflightStorageReq {
    requests: Vec<StorageHealRequest>,
    peer_id: H256,
}

#[inline]
fn dec_h256(h: H256) -> Option<H256> {
    let v = U256::from_big_endian(&h.0);
    if v.is_zero() {
        None
    } else {
        Some(H256::from_uint(&(v - U256::one())))
    }
}

#[inline]
fn inc_h256(h: H256) -> Option<H256> {
    let v = U256::from_big_endian(&h.0);
    if v == U256::MAX {
        None
    } else {
        Some(H256::from_uint(&(v + U256::one())))
    }
}

/// Heal flat account state in `staging` to match `state_root`.
///
/// Returns `Ok(true)` when the entire state trie matches `state_root`, or `Ok(false)`
/// when `staleness_timestamp` elapsed before completion (caller should advance pivot).
#[allow(clippy::too_many_arguments)]
pub async fn heal_flat_state_wrap(
    state_root: H256,
    staging: &Arc<SnapFlatStaging>,
    hash_index: &mut FlatAccountHashIndex,
    peers: &PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    storage_accounts: &mut AccountStorageRoots,
    code_hash_collector: &mut CodeHashCollector,
    timings: &mut FlatHealingTimings,
) -> Result<bool, SyncError> {
    let pass_start = Instant::now();
    METRICS.current_step.set(CurrentStepValue::HealingState);

    // Fast path: empty target state root.
    if state_root == *EMPTY_TRIE_HASH {
        staging.delete_account_range(H256::zero(), H256::repeat_byte(0xff), None, |acct| {
            hash_index.invalidate_key(acct);
            storage_accounts.remove_deleted_account(acct);
            staging.clear_account_storage(acct)
        })?;
        timings.healing_ms += pass_start.elapsed().as_millis() as u64;
        return Ok(true);
    }

    // Fast path: already matches `state_root` with zero P2P requests.
    let verify_t0 = Instant::now();
    let already_matches = hash_index.matches_subtree(staging, &Nibbles::default(), state_root)?;
    let verify_elapsed = verify_t0.elapsed();
    timings.verify_cpu_ms += verify_elapsed.as_millis() as u64;
    SNAP_TELEMETRY.record_verify_cpu(verify_elapsed);
    if already_matches {
        debug!(%state_root, "Flat account state already matches pivot root; skipping state healing");
        timings.healing_ms += pass_start.elapsed().as_millis() as u64;
        return Ok(true);
    }

    let mut healing_done = false;
    while !healing_done {
        healing_done = heal_flat_state_round(
            state_root,
            staging,
            hash_index,
            peers.clone(),
            staleness_timestamp,
            global_leafs_healed,
            storage_accounts,
            code_hash_collector,
            timings,
        )
        .await?;
        if current_unix_time() > staleness_timestamp {
            debug!("Stopped flat state healing due to staleness");
            break;
        }
    }

    timings.healing_ms += pass_start.elapsed().as_millis() as u64;
    Ok(healing_done)
}

#[allow(clippy::too_many_arguments)]
async fn heal_flat_state_round(
    state_root: H256,
    staging: &Arc<SnapFlatStaging>,
    hash_index: &mut FlatAccountHashIndex,
    peers: PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    storage_accounts: &mut AccountStorageRoots,
    code_hash_collector: &mut CodeHashCollector,
    timings: &mut FlatHealingTimings,
) -> Result<bool, SyncError> {
    let mut paths: BinaryHeap<DepthOrderedStateReq> =
        BinaryHeap::from([DepthOrderedStateReq(RequestMetadata {
            hash: state_root,
            path: Nibbles::default(),
            parent_path: Nibbles::default(),
        })]);

    let (task_sender, mut task_receiver) = tokio::sync::mpsc::channel::<(
        H256,
        Result<(Vec<Node>, u64), SnapError>,
        Vec<RequestMetadata>,
        Duration,
    )>(1000);

    let mut inflight_tasks: u64 = 0;
    let mut is_stale = false;
    let mut last_update = Instant::now();
    let mut leafs_healed: u64 = 0;
    let mut downloads_success: u64 = 0;
    let mut downloads_fail: u64 = 0;
    let mut logged_no_free_peers = 0u32;

    loop {
        tokio::task::yield_now().await;

        if last_update.elapsed() >= SHOW_PROGRESS_INTERVAL_DURATION {
            last_update = Instant::now();
            METRICS
                .global_state_trie_leafs_healed
                .store(*global_leafs_healed, Ordering::Relaxed);
            debug!(
                status = if is_stale { "stopping" } else { "in progress" },
                inflight_tasks,
                leafs_healed,
                global_leafs_healed = *global_leafs_healed,
                paths_to_go = paths.len(),
                downloads_success,
                downloads_fail,
                "Flat State Healing",
            );
            downloads_success = 0;
            downloads_fail = 0;
        }

        // Drain any ready responses.
        while let Ok((peer_id, response, batch, rtt)) = task_receiver.try_recv() {
            inflight_tasks = inflight_tasks.saturating_sub(1);
            timings.wait_peer_ms += rtt.as_millis() as u64;
            match response {
                Ok((nodes, verified_bytes)) => {
                    peers.snap_scheduler.record_success(
                        peer_id,
                        verified_bytes,
                        rtt,
                        Instant::now(),
                    );
                    SNAP_TELEMETRY.record_verified_network_bytes(verified_bytes);
                    peers.peer_table.record_success(peer_id)?;
                    downloads_success += 1;
                    let received = nodes.len();
                    // Re-queue any trailing paths the peer truncated.
                    if received < batch.len() {
                        for missed in batch.iter().skip(received) {
                            paths.push(DepthOrderedStateReq(missed.clone()));
                        }
                    }

                    let apply_t0 = Instant::now();
                    let mut child_reqs = Vec::new();
                    for (node, meta) in nodes.into_iter().zip(batch) {
                        let applied = apply_healed_state_node(
                            &meta.path,
                            &node,
                            staging,
                            hash_index,
                            storage_accounts,
                            code_hash_collector,
                            &mut child_reqs,
                            timings,
                        )?;
                        leafs_healed += applied;
                        *global_leafs_healed += applied;
                        timings.state_leafs_healed += applied;
                    }
                    code_hash_collector.flush_if_needed().await?;
                    let apply_elapsed = apply_t0.elapsed();
                    timings.disk_write_ms += apply_elapsed.as_millis() as u64;
                    SNAP_TELEMETRY.record_disk_write(apply_elapsed);
                    for req in child_reqs {
                        paths.push(DepthOrderedStateReq(req));
                    }
                }
                Err(err) => {
                    // Only `InvalidHash` proves cryptographic misbehavior; `InvalidData` includes
                    // legitimate empty `TrieNodes` responses around pivot rotation.
                    if matches!(err, SnapError::InvalidHash) {
                        peers
                            .snap_scheduler
                            .record_invalid_proof(peer_id, Instant::now());
                        peers.peer_table.record_critical_failure(peer_id)?;
                    } else {
                        peers
                            .snap_scheduler
                            .record_timeout_or_empty(peer_id, rtt, Instant::now());
                        peers.peer_table.record_failure(peer_id)?;
                    }
                    downloads_fail += 1;
                    for req in batch {
                        paths.push(DepthOrderedStateReq(req));
                    }
                }
            }
        }

        if !is_stale && !paths.is_empty() && inflight_tasks < MAX_IN_FLIGHT_REQUESTS as u64 {
            let batch_size = paths.len().min(NODE_BATCH_SIZE);
            let mut batch = Vec::with_capacity(batch_size);
            for _ in 0..batch_size {
                if let Some(DepthOrderedStateReq(req)) = paths.pop() {
                    batch.push(req);
                }
            }
            if !batch.is_empty() {
                let peer_opt = peers
                    .select_snap_peer(&SNAP1_ONLY_CAPABILITIES)
                    .await
                    .unwrap_or(None);
                if let Some((peer_id, connection, permit, tuning, sched_guard)) = peer_opt {
                    let tx = task_sender.clone();
                    inflight_tasks += 1;
                    tokio::spawn(async move {
                        let _sched_guard = sched_guard;
                        let t0 = Instant::now();
                        let response = request_state_trienodes_tuned(
                            connection,
                            permit,
                            state_root,
                            batch.clone(),
                            tuning.response_bytes,
                            tuning.timeout,
                        )
                        .await;
                        let rtt = t0.elapsed();
                        let _ = tx.send((peer_id, response, batch, rtt)).await;
                    });
                } else {
                    for req in batch {
                        paths.push(DepthOrderedStateReq(req));
                    }
                    if logged_no_free_peers == 0 {
                        trace!("No free peers in heal_flat_state_round");
                        logged_no_free_peers = 500;
                    }
                    logged_no_free_peers -= 1;
                    if current_unix_time() > staleness_timestamp {
                        is_stale = true;
                    } else {
                        let wait_t0 = Instant::now();
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        SNAP_TELEMETRY.record_wait_peer(wait_t0.elapsed());
                    }
                }
            }
        } else if inflight_tasks > 0 {
            // Avoid busy-spinning while waiting on in-flight peer responses.
            let wait_t0 = Instant::now();
            let next = tokio::time::timeout(Duration::from_millis(25), task_receiver.recv()).await;
            SNAP_TELEMETRY.record_wait_peer(wait_t0.elapsed());
            if let Ok(Some((peer_id, response, batch, rtt))) = next {
                inflight_tasks = inflight_tasks.saturating_sub(1);
                timings.wait_peer_ms += rtt.as_millis() as u64;
                match response {
                    Ok((nodes, verified_bytes)) => {
                        peers.snap_scheduler.record_success(
                            peer_id,
                            verified_bytes,
                            rtt,
                            Instant::now(),
                        );
                        SNAP_TELEMETRY.record_verified_network_bytes(verified_bytes);
                        peers.peer_table.record_success(peer_id)?;
                        downloads_success += 1;
                        let received = nodes.len();
                        if received < batch.len() {
                            for missed in batch.iter().skip(received) {
                                paths.push(DepthOrderedStateReq(missed.clone()));
                            }
                        }
                        let apply_t0 = Instant::now();
                        let mut child_reqs = Vec::new();
                        for (node, meta) in nodes.into_iter().zip(batch) {
                            let applied = apply_healed_state_node(
                                &meta.path,
                                &node,
                                staging,
                                hash_index,
                                storage_accounts,
                                code_hash_collector,
                                &mut child_reqs,
                                timings,
                            )?;
                            leafs_healed += applied;
                            *global_leafs_healed += applied;
                            timings.state_leafs_healed += applied;
                        }
                        code_hash_collector.flush_if_needed().await?;
                        let apply_elapsed = apply_t0.elapsed();
                        timings.disk_write_ms += apply_elapsed.as_millis() as u64;
                        SNAP_TELEMETRY.record_disk_write(apply_elapsed);
                        for req in child_reqs {
                            paths.push(DepthOrderedStateReq(req));
                        }
                    }
                    Err(err) => {
                        // Only `InvalidHash` proves cryptographic misbehavior; `InvalidData` includes
                        // legitimate empty `TrieNodes` responses around pivot rotation.
                        if matches!(err, SnapError::InvalidHash) {
                            peers
                                .snap_scheduler
                                .record_invalid_proof(peer_id, Instant::now());
                            peers.peer_table.record_critical_failure(peer_id)?;
                        } else {
                            peers.snap_scheduler.record_timeout_or_empty(
                                peer_id,
                                rtt,
                                Instant::now(),
                            );
                            peers.peer_table.record_failure(peer_id)?;
                        }
                        downloads_fail += 1;
                        for req in batch {
                            paths.push(DepthOrderedStateReq(req));
                        }
                    }
                }
            }
        }

        if paths.is_empty() && inflight_tasks == 0 {
            return Ok(true);
        }
        if !is_stale && current_unix_time() > staleness_timestamp {
            is_stale = true;
        }
        if is_stale && inflight_tasks == 0 {
            return Ok(false);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_healed_state_node(
    path: &Nibbles,
    node: &Node,
    staging: &SnapFlatStaging,
    hash_index: &mut FlatAccountHashIndex,
    storage_accounts: &mut AccountStorageRoots,
    code_hash_collector: &mut CodeHashCollector,
    pending_paths: &mut Vec<RequestMetadata>,
    timings: &mut FlatHealingTimings,
) -> Result<u64, SyncError> {
    let mut leafs = 0u64;
    match node {
        Node::Leaf(leaf) => {
            let full_path = path.concat(&leaf.partial);
            let bytes = full_path.to_bytes();
            if bytes.len() != 32 {
                return Err(SyncError::InvalidRangeReceived);
            }
            let account_hash = H256::from_slice(&bytes);
            let account = AccountState::decode(&leaf.value)?;

            // Remove any stale accounts under `path` other than `account_hash` in O(1) RAM (P1-8).
            let (lo, hi) = nibble_prefix_range(path);
            staging.delete_account_range(lo, hi, Some(account_hash), |del| {
                hash_index.invalidate_key(del);
                storage_accounts.remove_deleted_account(del);
                staging.clear_account_storage(del)
            })?;

            staging.upsert_account(account_hash, account)?;
            hash_index.invalidate_key(account_hash);
            leafs += 1;

            if account.code_hash != *EMPTY_KECCAK_HASH {
                code_hash_collector.add(account.code_hash);
            }

            if account.storage_root == *EMPTY_TRIE_HASH {
                staging.clear_account_storage(account_hash)?;
                storage_accounts.mark_empty_storage(account_hash);
            } else if storage_accounts.is_verified_for_root(account_hash, account.storage_root) {
                storage_accounts.record_reused_storage();
                timings.storage_accounts_reused += 1;
            } else {
                storage_accounts.mark_account_storage_changed(account_hash, account.storage_root);
            }
        }
        Node::Extension(ext) => {
            let child_path = path.concat(&ext.prefix);
            let (path_lo, path_hi) = nibble_prefix_range(path);
            let (child_lo, child_hi) = nibble_prefix_range(&child_path);

            // Delete any stale accounts under `path` outside `child_path` in O(1) RAM (P1-8).
            if child_lo > path_lo
                && let Some(left_hi) = dec_h256(child_lo)
            {
                staging.delete_account_range(path_lo, left_hi, None, |del| {
                    hash_index.invalidate_key(del);
                    storage_accounts.remove_deleted_account(del);
                    staging.clear_account_storage(del)
                })?;
            }
            if child_hi < path_hi
                && let Some(right_lo) = inc_h256(child_hi)
            {
                staging.delete_account_range(right_lo, path_hi, None, |del| {
                    hash_index.invalidate_key(del);
                    storage_accounts.remove_deleted_account(del);
                    staging.clear_account_storage(del)
                })?;
            }

            leafs += inspect_state_child(
                path,
                &child_path,
                &ext.child,
                staging,
                hash_index,
                storage_accounts,
                code_hash_collector,
                pending_paths,
                timings,
            )?;
        }
        Node::Branch(branch) => {
            for (index, choice) in branch.choices.iter().enumerate() {
                let child_path = path.append_new(index as u8);
                if !choice.is_valid() {
                    let (lo, hi) = nibble_prefix_range(&child_path);
                    staging.delete_account_range(lo, hi, None, |del| {
                        hash_index.invalidate_key(del);
                        storage_accounts.remove_deleted_account(del);
                        staging.clear_account_storage(del)
                    })?;
                    continue;
                }
                leafs += inspect_state_child(
                    path,
                    &child_path,
                    choice,
                    staging,
                    hash_index,
                    storage_accounts,
                    code_hash_collector,
                    pending_paths,
                    timings,
                )?;
            }
        }
    }
    Ok(leafs)
}

#[allow(clippy::too_many_arguments)]
fn inspect_state_child(
    parent_path: &Nibbles,
    child_path: &Nibbles,
    child_ref: &NodeRef,
    staging: &SnapFlatStaging,
    hash_index: &mut FlatAccountHashIndex,
    storage_accounts: &mut AccountStorageRoots,
    code_hash_collector: &mut CodeHashCollector,
    pending_paths: &mut Vec<RequestMetadata>,
    timings: &mut FlatHealingTimings,
) -> Result<u64, SyncError> {
    match child_ref {
        NodeRef::Node(inline_node, _) => apply_healed_state_node(
            child_path,
            inline_node.as_ref(),
            staging,
            hash_index,
            storage_accounts,
            code_hash_collector,
            pending_paths,
            timings,
        ),
        NodeRef::Hash(child_hash @ NodeHash::Inline(_)) => {
            if !child_hash.is_valid() {
                return Ok(0);
            }
            let inline_node = Node::decode(child_hash.as_ref())?;
            apply_healed_state_node(
                child_path,
                &inline_node,
                staging,
                hash_index,
                storage_accounts,
                code_hash_collector,
                pending_paths,
                timings,
            )
        }
        NodeRef::Hash(NodeHash::Hashed(expected)) => {
            let t0 = Instant::now();
            let matched = hash_index.matches_subtree(staging, child_path, *expected)?;
            let elapsed = t0.elapsed();
            timings.verify_cpu_ms += elapsed.as_millis() as u64;
            SNAP_TELEMETRY.record_verify_cpu(elapsed);
            if !matched {
                pending_paths.push(RequestMetadata {
                    hash: *expected,
                    path: child_path.clone(),
                    parent_path: parent_path.clone(),
                });
            }
            Ok(0)
        }
    }
}

/// Maximum number of mismatching contracts indexed & healed concurrently in one wave.
/// Keeps peak `FlatStorageHashIndex` memory strictly bounded and dispatches network requests
/// quickly before indexing additional contracts (P1-9).
const STORAGE_HEAL_WAVE_SIZE: usize = 64;

/// Maximum wall-clock time spent preparing indices in one wave once at least one contract
/// is ready to dispatch, ensuring network healing begins promptly even on huge contracts.
const STORAGE_HEAL_PREP_BUDGET: Duration = Duration::from_secs(2);

/// Heal flat storage tries for all contracts in `storage_accounts.healed_accounts`.
///
/// Contracts whose staged flat slots already hash to their healed `storage_root`
/// (or are already recorded in `verified_storage_roots` with the same root) are
/// skipped with zero P2P requests.
#[allow(clippy::too_many_arguments)]
pub async fn heal_flat_storage(
    state_root: H256,
    staging: &Arc<SnapFlatStaging>,
    storage_accounts: &mut AccountStorageRoots,
    peers: &mut PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    timings: &mut FlatHealingTimings,
) -> Result<bool, SyncError> {
    let pass_start = Instant::now();
    METRICS.current_step.set(CurrentStepValue::HealingStorage);

    if storage_accounts.healed_accounts.is_empty() {
        timings.healing_ms += pass_start.elapsed().as_millis() as u64;
        return Ok(true);
    }

    let mut any_mismatched = false;
    // P2-1: Pop candidates in O(1) from a linear worklist instead of repeatedly restarting
    // `healed_accounts.iter()` across emptied HashSet buckets (strictly O(N) total across waves).
    let mut pending_worklist: Vec<H256> = Vec::new();

    while !storage_accounts.healed_accounts.is_empty() {
        if current_unix_time() > staleness_timestamp {
            timings.healing_ms += pass_start.elapsed().as_millis() as u64;
            return Ok(false);
        }

        let mut download_queue: BinaryHeap<DepthOrderedStorageReq> = BinaryHeap::new();
        let mut target_roots: HashMap<H256, H256> = HashMap::new();
        let mut hash_indices: HashMap<H256, FlatStorageHashIndex> = HashMap::new();
        let mut pending_per_account: HashMap<H256, usize> = HashMap::new();
        let mut stale_during_prep = false;

        let verify_t0 = Instant::now();
        while target_roots.len() < STORAGE_HEAL_WAVE_SIZE {
            if !target_roots.is_empty() && verify_t0.elapsed() >= STORAGE_HEAL_PREP_BUDGET {
                break;
            }
            if current_unix_time() > staleness_timestamp {
                stale_during_prep = true;
                break;
            }
            if pending_worklist.is_empty() {
                pending_worklist.extend(
                    storage_accounts
                        .healed_accounts
                        .iter()
                        .copied()
                        .filter(|acct| !target_roots.contains_key(acct)),
                );
                if pending_worklist.is_empty() {
                    break;
                }
            }
            let Some(account_hash) = pending_worklist.pop() else {
                break;
            };
            if !storage_accounts.healed_accounts.contains(&account_hash)
                || target_roots.contains_key(&account_hash)
            {
                continue;
            }

            let Some(account) = staging.get_account(account_hash)? else {
                staging.clear_account_storage(account_hash)?;
                storage_accounts.healed_accounts.remove(&account_hash);
                continue;
            };
            if account.storage_root == *EMPTY_TRIE_HASH {
                staging.clear_account_storage(account_hash)?;
                storage_accounts.healed_accounts.remove(&account_hash);
                continue;
            }
            if storage_accounts.is_verified_for_root(account_hash, account.storage_root) {
                storage_accounts.record_reused_storage();
                timings.storage_accounts_reused += 1;
                storage_accounts.healed_accounts.remove(&account_hash);
                continue;
            }

            // P1-3 / P1-6: Enforce prep budget INSIDE `build_storage_hash_index_until` (including
            // across tombstones & shadowed duplicates) once >= 1 contract is already ready so
            // indexing a huge contract never delays or discards already-prepared wave work!
            let prep_dl = if target_roots.is_empty() {
                None
            } else {
                Some(verify_t0 + STORAGE_HEAL_PREP_BUDGET)
            };
            match staging.build_storage_hash_index_until(
                account_hash,
                STORAGE_HASH_CACHE_DEPTH,
                staleness_timestamp,
                prep_dl,
            )? {
                StorageIndexBuildOutcome::Stale => {
                    pending_worklist.push(account_hash);
                    stale_during_prep = true;
                    break;
                }
                StorageIndexBuildOutcome::PrepBudgetExceeded => {
                    pending_worklist.push(account_hash);
                    break;
                }
                StorageIndexBuildOutcome::Ready(local_root, idx) => {
                    if local_root == account.storage_root {
                        storage_accounts.healed_accounts.remove(&account_hash);
                        storage_accounts
                            .record_verified_storage_root(account_hash, account.storage_root);
                        continue;
                    }
                    target_roots.insert(account_hash, account.storage_root);
                    hash_indices.insert(account_hash, idx);
                    pending_per_account.insert(account_hash, 1);
                    download_queue.push(DepthOrderedStorageReq(StorageHealRequest {
                        account_hash,
                        acc_path: Nibbles::from_bytes(&account_hash.0),
                        storage_path: Nibbles::default(),
                        hash: account.storage_root,
                    }));
                }
            }
        }
        let verify_elapsed = verify_t0.elapsed();
        timings.verify_cpu_ms += verify_elapsed.as_millis() as u64;
        SNAP_TELEMETRY.record_verify_cpu(verify_elapsed);

        if stale_during_prep {
            timings.healing_ms += pass_start.elapsed().as_millis() as u64;
            return Ok(false);
        }

        if download_queue.is_empty() {
            continue;
        }
        any_mismatched = true;

        info!(
            wave_contracts = target_roots.len(),
            remaining_candidates = storage_accounts.healed_accounts.len(),
            "Starting bounded flat storage healing wave against staged shards"
        );

        let wave_done = heal_flat_storage_wave(
            state_root,
            staging,
            storage_accounts,
            peers,
            staleness_timestamp,
            global_leafs_healed,
            timings,
            &mut download_queue,
            &mut target_roots,
            &mut hash_indices,
            &mut pending_per_account,
        )
        .await?;

        if !wave_done {
            timings.healing_ms += pass_start.elapsed().as_millis() as u64;
            return Ok(false);
        }
    }

    if !any_mismatched {
        debug!("Flat storage healing had zero mismatched contracts");
    }
    timings.healing_ms += pass_start.elapsed().as_millis() as u64;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn heal_flat_storage_wave(
    state_root: H256,
    staging: &Arc<SnapFlatStaging>,
    storage_accounts: &mut AccountStorageRoots,
    peers: &mut PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    timings: &mut FlatHealingTimings,
    download_queue: &mut BinaryHeap<DepthOrderedStorageReq>,
    target_roots: &mut HashMap<H256, H256>,
    hash_indices: &mut HashMap<H256, FlatStorageHashIndex>,
    pending_per_account: &mut HashMap<H256, usize>,
) -> Result<bool, SyncError> {
    let mut inflight: HashMap<u64, InflightStorageReq> = HashMap::new();
    let mut requests_joinset: JoinSet<()> = JoinSet::new();
    let (task_sender, mut task_receiver) = tokio::sync::mpsc::channel::<(
        Result<TrieNodes, RequestStorageTrieNodesError>,
        Duration,
    )>(1000);

    let mut last_update = Instant::now();
    let mut leafs_healed = 0u64;
    let mut roots_healed = 0u64;
    let mut logged_no_peers = 0u32;

    loop {
        tokio::task::yield_now().await;

        if last_update.elapsed() >= SHOW_PROGRESS_INTERVAL_DURATION {
            last_update = Instant::now();
            METRICS
                .global_storage_tries_leafs_healed
                .store(*global_leafs_healed, Ordering::Relaxed);
            debug!(
                inflight_requests = inflight.len(),
                download_queue_len = download_queue.len(),
                leafs_healed,
                global_leafs_healed = *global_leafs_healed,
                roots_healed,
                "Flat Storage Healing",
            );
        }

        let is_done = inflight.is_empty() && download_queue.is_empty();
        if is_done {
            while requests_joinset.join_next().await.is_some() {}
            return Ok(true);
        }

        if current_unix_time() > staleness_timestamp {
            requests_joinset.abort_all();
            while requests_joinset.try_join_next().is_some() {}
            return Ok(false);
        }

        // Dispatch new storage trie node batches while below inflight cap.
        if (inflight.len() as u32) < MAX_IN_FLIGHT_REQUESTS && !download_queue.is_empty() {
            let peer_opt = peers
                .select_snap_peer(&SNAP1_ONLY_CAPABILITIES)
                .await
                .unwrap_or(None);
            if let Some((peer_id, connection, permit, tuning, sched_guard)) = peer_opt {
                let batch_cap = tuning.storage_batch_size.min(STORAGE_BATCH_SIZE);
                let mut chunk = Vec::with_capacity(batch_cap.min(download_queue.len()));
                for _ in 0..batch_cap {
                    if let Some(DepthOrderedStorageReq(req)) = download_queue.pop() {
                        chunk.push(req);
                    } else {
                        break;
                    }
                }
                let req_id: u64 = random();
                let (paths, ordered_reqs) = build_storage_get_trie_nodes(chunk);
                inflight.insert(
                    req_id,
                    InflightStorageReq {
                        requests: ordered_reqs,
                        peer_id,
                    },
                );
                let gtn = GetTrieNodes {
                    id: req_id,
                    root_hash: state_root,
                    paths,
                    bytes: tuning.response_bytes,
                };
                let tx = task_sender.clone();
                requests_joinset.spawn(async move {
                    let _sched_guard = sched_guard;
                    let t0 = Instant::now();
                    let resp = request_storage_trienodes_with_timeout(
                        connection,
                        permit,
                        gtn,
                        tuning.timeout,
                    )
                    .await;
                    let rtt = t0.elapsed();
                    let _ = tx.send((resp, rtt)).await;
                });
            } else {
                if logged_no_peers == 0 {
                    trace!("No free peers in heal_flat_storage");
                    logged_no_peers = 500;
                }
                logged_no_peers -= 1;
                let wait_t0 = Instant::now();
                tokio::time::sleep(Duration::from_millis(10)).await;
                SNAP_TELEMETRY.record_wait_peer(wait_t0.elapsed());
            }
        }

        let _ = requests_joinset.try_join_next();

        let resp_msg = match task_receiver.try_recv() {
            Ok(msg) => Some(msg),
            Err(TryRecvError::Empty) => {
                if !inflight.is_empty() {
                    let wait_t0 = Instant::now();
                    let res = tokio::time::timeout(Duration::from_millis(25), task_receiver.recv())
                        .await
                        .ok()
                        .flatten();
                    SNAP_TELEMETRY.record_wait_peer(wait_t0.elapsed());
                    res
                } else {
                    None
                }
            }
            Err(TryRecvError::Disconnected) => None,
        };

        let Some((trie_nodes_result, rtt)) = resp_msg else {
            continue;
        };
        timings.wait_peer_ms += rtt.as_millis() as u64;

        match trie_nodes_result {
            Ok(trie_nodes) => {
                let Some(req_entry) = inflight.remove(&trie_nodes.id) else {
                    continue;
                };
                let received = trie_nodes.nodes.len();
                if received == 0 || received > req_entry.requests.len() {
                    peers.snap_scheduler.record_timeout_or_empty(
                        req_entry.peer_id,
                        rtt,
                        Instant::now(),
                    );
                    peers.peer_table.record_failure(req_entry.peer_id)?;
                    download_queue
                        .extend(req_entry.requests.into_iter().map(DepthOrderedStorageReq));
                    continue;
                }

                let verify_t0 = Instant::now();
                let verified_bytes = trie_nodes.nodes.length() as u64;
                let mut decoded: Vec<(StorageHealRequest, Node)> = Vec::with_capacity(received);
                let mut valid = true;
                for (req, raw) in req_entry.requests.iter().zip(trie_nodes.nodes.iter()) {
                    match Node::decode(raw) {
                        Ok(node)
                            if node.compute_hash(&NativeCrypto).finalize(&NativeCrypto)
                                == req.hash =>
                        {
                            decoded.push((req.clone(), node));
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                let verify_elapsed = verify_t0.elapsed();
                timings.verify_cpu_ms += verify_elapsed.as_millis() as u64;
                SNAP_TELEMETRY.record_verify_cpu(verify_elapsed);

                if !valid {
                    peers
                        .snap_scheduler
                        .record_invalid_proof(req_entry.peer_id, Instant::now());
                    peers
                        .peer_table
                        .record_critical_failure(req_entry.peer_id)?;
                    download_queue
                        .extend(req_entry.requests.into_iter().map(DepthOrderedStorageReq));
                    continue;
                }

                peers.snap_scheduler.record_success(
                    req_entry.peer_id,
                    verified_bytes,
                    rtt,
                    Instant::now(),
                );
                SNAP_TELEMETRY.record_verified_network_bytes(verified_bytes);
                peers.peer_table.record_success(req_entry.peer_id)?;
                if req_entry.requests.len() > received {
                    download_queue.extend(
                        req_entry
                            .requests
                            .into_iter()
                            .skip(received)
                            .map(DepthOrderedStorageReq),
                    );
                }

                let apply_t0 = Instant::now();
                let mut applied_total = 0u64;
                for (req, node) in decoded {
                    let acct = req.account_hash;
                    let mut child_reqs = Vec::new();
                    if let Some(idx) = hash_indices.get_mut(&acct) {
                        let applied = apply_healed_storage_node(
                            acct,
                            &req.acc_path,
                            &req.storage_path,
                            &node,
                            staging,
                            idx,
                            &mut child_reqs,
                            timings,
                        )?;
                        leafs_healed += applied;
                        applied_total += applied;
                        *global_leafs_healed += applied;
                        timings.storage_leafs_healed += applied;
                    }
                    let added = child_reqs.len();
                    for child in child_reqs {
                        download_queue.push(DepthOrderedStorageReq(child));
                    }
                    if let Some(rem) = pending_per_account.get_mut(&acct) {
                        *rem = rem.saturating_sub(1) + added;
                        if *rem == 0 {
                            pending_per_account.remove(&acct);
                            hash_indices.remove(&acct);
                            if let Some(root) = target_roots.remove(&acct) {
                                storage_accounts.healed_accounts.remove(&acct);
                                storage_accounts.record_verified_storage_root(acct, root);
                                roots_healed += 1;
                            }
                        }
                    }
                }
                let apply_elapsed = apply_t0.elapsed();
                timings.disk_write_ms += apply_elapsed.as_millis() as u64;
                SNAP_TELEMETRY.record_disk_write(apply_elapsed);
                SNAP_TELEMETRY.record_persisted_slots(applied_total);
            }
            Err(RequestStorageTrieNodesError {
                request_id,
                source: _err,
            }) => {
                if let Some(req_entry) = inflight.remove(&request_id) {
                    peers.snap_scheduler.record_timeout_or_empty(
                        req_entry.peer_id,
                        rtt,
                        Instant::now(),
                    );
                    peers.peer_table.record_failure(req_entry.peer_id)?;
                    download_queue
                        .extend(req_entry.requests.into_iter().map(DepthOrderedStorageReq));
                }
            }
        }
    }
}

fn build_storage_get_trie_nodes(
    requests: Vec<StorageHealRequest>,
) -> (Vec<Vec<Bytes>>, Vec<StorageHealRequest>) {
    let mut grouped: HashMap<Nibbles, Vec<StorageHealRequest>> = HashMap::new();
    for req in requests {
        grouped.entry(req.acc_path.clone()).or_default().push(req);
    }
    let mut ordered = Vec::new();
    let mut paths = Vec::with_capacity(grouped.len());
    for (acc_path, reqs) in grouped {
        let mut entry = Vec::with_capacity(1 + reqs.len());
        entry.push(Bytes::from(acc_path.to_bytes()));
        for req in &reqs {
            entry.push(Bytes::from(req.storage_path.encode_compact()));
        }
        ordered.extend(reqs);
        paths.push(entry);
    }
    (paths, ordered)
}

#[allow(clippy::too_many_arguments)]
fn apply_healed_storage_node(
    account_hash: H256,
    acc_path: &Nibbles,
    storage_path: &Nibbles,
    node: &Node,
    staging: &SnapFlatStaging,
    hash_index: &mut FlatStorageHashIndex,
    pending_reqs: &mut Vec<StorageHealRequest>,
    timings: &mut FlatHealingTimings,
) -> Result<u64, SyncError> {
    let mut leafs = 0u64;
    match node {
        Node::Leaf(leaf) => {
            let full_path = storage_path.concat(&leaf.partial);
            let bytes = full_path.to_bytes();
            if bytes.len() != 32 {
                return Err(SyncError::InvalidRangeReceived);
            }
            let slot_hash = H256::from_slice(&bytes);
            let value = U256::decode(&leaf.value)?;

            let (lo, hi) = nibble_prefix_range(storage_path);
            staging.delete_slot_range(account_hash, lo, hi, Some(slot_hash))?;
            staging.upsert_slot(account_hash, slot_hash, value)?;
            hash_index.invalidate_prefix(storage_path);
            hash_index.invalidate_key(slot_hash);
            leafs += 1;
        }
        Node::Extension(ext) => {
            let child_path = storage_path.concat(&ext.prefix);
            let (path_lo, path_hi) = nibble_prefix_range(storage_path);
            let (child_lo, child_hi) = nibble_prefix_range(&child_path);

            if child_lo > path_lo
                && let Some(left_hi) = dec_h256(child_lo)
            {
                staging.delete_slot_range(account_hash, path_lo, left_hi, None)?;
                hash_index.invalidate_prefix(storage_path);
            }
            if child_hi < path_hi
                && let Some(right_lo) = inc_h256(child_hi)
            {
                staging.delete_slot_range(account_hash, right_lo, path_hi, None)?;
                hash_index.invalidate_prefix(storage_path);
            }

            leafs += inspect_storage_child(
                account_hash,
                acc_path,
                &child_path,
                &ext.child,
                staging,
                hash_index,
                pending_reqs,
                timings,
            )?;
        }
        Node::Branch(branch) => {
            for (index, choice) in branch.choices.iter().enumerate() {
                let child_path = storage_path.append_new(index as u8);
                if !choice.is_valid() {
                    let (lo, hi) = nibble_prefix_range(&child_path);
                    staging.delete_slot_range(account_hash, lo, hi, None)?;
                    hash_index.invalidate_prefix(&child_path);
                    continue;
                }
                leafs += inspect_storage_child(
                    account_hash,
                    acc_path,
                    &child_path,
                    choice,
                    staging,
                    hash_index,
                    pending_reqs,
                    timings,
                )?;
            }
        }
    }
    Ok(leafs)
}

#[allow(clippy::too_many_arguments)]
fn inspect_storage_child(
    account_hash: H256,
    acc_path: &Nibbles,
    child_path: &Nibbles,
    child_ref: &NodeRef,
    staging: &SnapFlatStaging,
    hash_index: &mut FlatStorageHashIndex,
    pending_reqs: &mut Vec<StorageHealRequest>,
    timings: &mut FlatHealingTimings,
) -> Result<u64, SyncError> {
    match child_ref {
        NodeRef::Node(inline_node, _) => apply_healed_storage_node(
            account_hash,
            acc_path,
            child_path,
            inline_node.as_ref(),
            staging,
            hash_index,
            pending_reqs,
            timings,
        ),
        NodeRef::Hash(child_hash @ NodeHash::Inline(_)) => {
            if !child_hash.is_valid() {
                return Ok(0);
            }
            let inline_node = Node::decode(child_hash.as_ref())?;
            apply_healed_storage_node(
                account_hash,
                acc_path,
                child_path,
                &inline_node,
                staging,
                hash_index,
                pending_reqs,
                timings,
            )
        }
        NodeRef::Hash(NodeHash::Hashed(expected)) => {
            let t0 = Instant::now();
            let matched =
                hash_index.matches_subtree(staging, account_hash, child_path, *expected)?;
            let elapsed = t0.elapsed();
            timings.verify_cpu_ms += elapsed.as_millis() as u64;
            SNAP_TELEMETRY.record_verify_cpu(elapsed);
            if !matched {
                pending_reqs.push(StorageHealRequest {
                    account_hash,
                    acc_path: acc_path.clone(),
                    storage_path: child_path.clone(),
                    hash: *expected,
                });
            }
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_rlp::encode::RLPEncode;
    use ethrex_trie::node::{BranchNode, LeafNode};

    /// Verifies that embedded inline (`< 32 bytes`) `NodeHash::Inline` children decoded
    /// from wire RLP `Branch` nodes are applied directly to flat staging without enqueueing
    /// unservable `GetTrieNodes` requests, and empty branch slots delete stale keys.
    #[test]
    fn inline_storage_leaf_and_empty_branch_deletion_are_applied_directly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging = SnapFlatStaging::open_fresh(dir.path().join("stage")).expect("open");
        let acct = H256::repeat_byte(0xab);
        let acc_path = Nibbles::from_bytes(&acct.0);

        // Two keys differing only at the last nibble (depth 63):
        // - nibble 0x1 has a small value (RLP < 32B -> inline child in Branch!)
        // - nibble 0x2 has a stale slot that is deleted in the healed Branch.
        let mut k_live = H256::repeat_byte(0x11);
        k_live.0[31] = 0x11;
        let mut k_stale = H256::repeat_byte(0x11);
        k_stale.0[31] = 0x12;

        staging
            .upsert_slot(acct, k_stale, U256::from(999))
            .expect("seed stale");

        // Build wire-encoded Branch at depth 63 (nibbles 0..63 = 0x11..0x11, 0x1).
        let parent_path = Nibbles::from_bytes(&k_live.0).slice(0, 63);
        let inline_leaf: Node = LeafNode {
            partial: Nibbles::from_slice(&[16]),
            value: U256::from(7).encode_to_vec(),
        }
        .into();
        let inline_hash = inline_leaf.compute_hash(&NativeCrypto);
        assert!(matches!(inline_hash, NodeHash::Inline(_)));

        let mut branch = BranchNode {
            choices: BranchNode::EMPTY_CHOICES,
            value: vec![],
        };
        branch.choices[1] = inline_hash.into();
        let wire = Node::from(branch).encode_to_vec();
        let decoded = Node::decode(&wire).expect("decode wire branch");

        let mut idx = FlatStorageHashIndex::default();
        let mut pending = Vec::new();
        let mut timings = FlatHealingTimings::default();
        let leafs = apply_healed_storage_node(
            acct,
            &acc_path,
            &parent_path,
            &decoded,
            &staging,
            &mut idx,
            &mut pending,
            &mut timings,
        )
        .expect("apply branch");

        assert_eq!(leafs, 1);
        assert!(
            pending.is_empty(),
            "inline child must NOT enqueue a GetTrieNodes fetch"
        );
        let slots = staging
            .scan_slots_range(acct, H256::zero(), H256::repeat_byte(0xff))
            .expect("scan");
        assert_eq!(slots, vec![(k_live, U256::from(7))]);
    }
}
