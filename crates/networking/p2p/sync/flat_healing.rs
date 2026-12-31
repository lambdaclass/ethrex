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
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use rayon::prelude::*;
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
    AccountShardReaderCache, BranchChildAction, FlatAccountHashIndex, FlatStorageHashIndex,
    MAX_HEALING_RUNS_PER_SHARD, SHARD_COUNT, STORAGE_HASH_CACHE_DEPTH, SnapFlatStaging,
    StorageHealWriteBatch, StorageIndexBuildOutcome, StorageShardReaderCache, nibble_prefix_range,
    shard_for_account,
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
    #[cfg(test)]
    pub peak_storage_pending_nodes: usize,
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
fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[inline]
fn dec_h256(h: H256) -> Option<H256> {
    let v = U256::from_big_endian(&h.0);
    v.checked_sub(U256::one())
        .map(|prev| H256::from_uint(&prev))
}

#[inline]
fn inc_h256(h: H256) -> Option<H256> {
    let v = U256::from_big_endian(&h.0);
    v.checked_add(U256::one())
        .map(|next| H256::from_uint(&next))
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

    // Fast path: empty target state root (offloaded via guarded `spawn_blocking` so Tokio never
    // stalls and external cancellation cannot race a subsequent sync cycle — P1-1 / P2-5).
    if state_root == *EMPTY_TRIE_HASH {
        let mut idx = std::mem::take(hash_index);
        let returned_idx = staging
            .spawn_blocking_guarded(move |st| -> Result<FlatAccountHashIndex, SyncError> {
                let mut acct_cache = AccountShardReaderCache::new();
                let mut stor_cache = StorageShardReaderCache::new();
                st.delete_account_range_cached(
                    &mut acct_cache,
                    H256::zero(),
                    H256::repeat_byte(0xff),
                    None,
                    |deleted_batch| {
                        for &acct in deleted_batch {
                            idx.invalidate_key(acct);
                            st.delete_slot_range_cached(
                                &mut stor_cache,
                                acct,
                                H256::zero(),
                                H256::repeat_byte(0xff),
                                None,
                            )?;
                        }
                        stor_cache.clear();
                        Ok(())
                    },
                )?;
                Ok(idx)
            })
            .await?;
        *hash_index = returned_idx;
        storage_accounts
            .clear_all_for_empty_state()
            .map_err(|e| SyncError::FileSystem(format!("clear empty state tracking: {e}")))?;
        timings.healing_ms = timings
            .healing_ms
            .saturating_add(duration_ms(pass_start.elapsed()));
        return Ok(true);
    }

    // Incrementally refresh ONLY dirty depth-N buckets inside guarded `spawn_blocking` (O(dirty)
    // in parallel across shards, zero full-shard rescan, zero Tokio worker blocking!).
    if hash_index.has_dirty() {
        let refresh_t0 = Instant::now();
        let mut idx = std::mem::take(hash_index);
        let (returned_idx, refreshed) = staging
            .spawn_blocking_guarded(
                move |st| -> Result<(FlatAccountHashIndex, usize), SyncError> {
                    let count = idx.refresh_dirty(st)?;
                    Ok((idx, count))
                },
            )
            .await?;
        *hash_index = returned_idx;
        let refresh_elapsed = refresh_t0.elapsed();
        timings.verify_cpu_ms = timings
            .verify_cpu_ms
            .saturating_add(duration_ms(refresh_elapsed));
        SNAP_TELEMETRY.record_verify_cpu(refresh_elapsed);
        debug!(
            refreshed_buckets = refreshed,
            elapsed_ms = duration_ms(refresh_elapsed),
            "Incrementally refreshed dirty flat account hash index buckets"
        );
    }

    // Fast path: O(1) root hash comparison (~5 ns, zero disk I/O).
    if hash_index.root_hash() == Some(state_root) {
        debug!(%state_root, "Flat account state already matches pivot root; skipping state healing");
        timings.healing_ms = timings
            .healing_ms
            .saturating_add(duration_ms(pass_start.elapsed()));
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

    timings.healing_ms = timings
        .healing_ms
        .saturating_add(duration_ms(pass_start.elapsed()));
    Ok(healing_done)
}

struct StateBatchApplyOutput {
    child_reqs: Vec<RequestMetadata>,
    upserted_accounts: Vec<(H256, AccountState)>,
    deleted_accounts: Vec<H256>,
    leafs_applied: u64,
    verify_elapsed: Duration,
    write_elapsed: Duration,
}

#[allow(clippy::too_many_arguments)]
async fn handle_state_response(
    peer_id: H256,
    response: Result<(Vec<Node>, u64), SnapError>,
    batch: Vec<RequestMetadata>,
    rtt: Duration,
    staging: &Arc<SnapFlatStaging>,
    hash_index: &mut FlatAccountHashIndex,
    peers: &PeerHandler,
    paths: &mut BinaryHeap<DepthOrderedStateReq>,
    leafs_healed: &mut u64,
    global_leafs_healed: &mut u64,
    downloads_success: &mut u64,
    downloads_fail: &mut u64,
    storage_accounts: &mut AccountStorageRoots,
    code_hash_collector: &mut CodeHashCollector,
    timings: &mut FlatHealingTimings,
) -> Result<(), SyncError> {
    timings.wait_peer_ms = timings.wait_peer_ms.saturating_add(duration_ms(rtt));
    match response {
        Ok((nodes, verified_bytes)) => {
            peers
                .snap_scheduler
                .record_success(peer_id, verified_bytes, rtt, Instant::now());
            SNAP_TELEMETRY.record_verified_network_bytes(verified_bytes);
            peers.peer_table.record_success(peer_id)?;
            *downloads_success = downloads_success.saturating_add(1);
            let received = nodes.len();
            // Re-queue any trailing paths the peer truncated.
            if received < batch.len() {
                for missed in batch.iter().skip(received) {
                    paths.push(DepthOrderedStateReq(missed.clone()));
                }
            }

            // Offload all disk scans, subtrie hashing, and staging mutations to guarded
            // `spawn_blocking` so Tokio worker threads (and `PeerTable` / RPC actors) are NEVER
            // blocked and external cancellation cannot race a subsequent sync cycle (P1-1).
            let mut idx = std::mem::take(hash_index);
            let (returned_idx, out) = staging
                .spawn_blocking_guarded(
                    move |st| -> Result<(FlatAccountHashIndex, StateBatchApplyOutput), SyncError> {
                        let mut pairs: Vec<(RequestMetadata, Node)> =
                            batch.into_iter().zip(nodes).collect();
                        // Sort by path so consecutive nodes stay within the same shard and advance
                        // monotonically through `AccountShardReaderCache`.
                        pairs.sort_by(|a, b| a.0.path.cmp(&b.0.path));

                        let mut acct_cache = AccountShardReaderCache::new();
                        let mut stor_cache = StorageShardReaderCache::new();
                        let mut child_reqs = Vec::new();
                        let mut upserted_accounts = Vec::new();
                        let mut deleted_accounts = Vec::new();
                        let mut leafs_applied = 0u64;
                        let mut verify_elapsed = Duration::ZERO;
                        let mut write_elapsed = Duration::ZERO;

                        for (meta, node) in pairs {
                            leafs_applied =
                                leafs_applied.saturating_add(apply_healed_state_node_cached(
                                    &meta.path,
                                    &node,
                                    st,
                                    &mut idx,
                                    &mut acct_cache,
                                    &mut stor_cache,
                                    &mut upserted_accounts,
                                    &mut deleted_accounts,
                                    &mut child_reqs,
                                    &mut verify_elapsed,
                                    &mut write_elapsed,
                                )?);
                        }
                        Ok((
                            idx,
                            StateBatchApplyOutput {
                                child_reqs,
                                upserted_accounts,
                                deleted_accounts,
                                leafs_applied,
                                verify_elapsed,
                                write_elapsed,
                            },
                        ))
                    },
                )
                .await?;
            *hash_index = returned_idx;

            for del in out.deleted_accounts {
                storage_accounts.remove_deleted_account_with_cleared(del, true);
            }
            for (account_hash, account) in out.upserted_accounts {
                if account.code_hash != *EMPTY_KECCAK_HASH {
                    code_hash_collector.add(account.code_hash);
                }
                if account.storage_root == *EMPTY_TRIE_HASH {
                    storage_accounts.mark_empty_storage_with_cleared(account_hash, true);
                } else if storage_accounts.is_verified_for_root(account_hash, account.storage_root)
                {
                    storage_accounts.record_reused_storage();
                    timings.storage_accounts_reused =
                        timings.storage_accounts_reused.saturating_add(1);
                } else {
                    storage_accounts
                        .mark_account_storage_changed(account_hash, account.storage_root);
                }
            }
            code_hash_collector.flush_if_needed().await?;

            *leafs_healed = leafs_healed.saturating_add(out.leafs_applied);
            *global_leafs_healed = global_leafs_healed.saturating_add(out.leafs_applied);
            timings.state_leafs_healed =
                timings.state_leafs_healed.saturating_add(out.leafs_applied);
            timings.verify_cpu_ms = timings
                .verify_cpu_ms
                .saturating_add(duration_ms(out.verify_elapsed));
            timings.disk_write_ms = timings
                .disk_write_ms
                .saturating_add(duration_ms(out.write_elapsed));
            SNAP_TELEMETRY.record_verify_cpu(out.verify_elapsed);
            SNAP_TELEMETRY.record_disk_write(out.write_elapsed);

            for req in out.child_reqs {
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
            *downloads_fail = downloads_fail.saturating_add(1);
            for req in batch {
                paths.push(DepthOrderedStateReq(req));
            }
        }
    }
    Ok(())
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
            info!(
                status = if is_stale { "stopping" } else { "in progress" },
                inflight_tasks,
                leafs_healed,
                global_leafs_healed = *global_leafs_healed,
                paths_to_go = paths.len(),
                downloads_success,
                downloads_fail,
                "Flat State Healing progress",
            );
            downloads_success = 0;
            downloads_fail = 0;
        }

        // Drain any ready responses.
        while let Ok((peer_id, response, batch, rtt)) = task_receiver.try_recv() {
            inflight_tasks = inflight_tasks.saturating_sub(1);
            handle_state_response(
                peer_id,
                response,
                batch,
                rtt,
                staging,
                hash_index,
                &peers,
                &mut paths,
                &mut leafs_healed,
                global_leafs_healed,
                &mut downloads_success,
                &mut downloads_fail,
                storage_accounts,
                code_hash_collector,
                timings,
            )
            .await?;
        }

        while !is_stale && !paths.is_empty() && inflight_tasks < u64::from(MAX_IN_FLIGHT_REQUESTS) {
            if current_unix_time() > staleness_timestamp {
                is_stale = true;
                break;
            }
            let peer_opt = peers
                .select_snap_peer(&SNAP1_ONLY_CAPABILITIES)
                .await
                .unwrap_or(None);
            if current_unix_time() > staleness_timestamp {
                is_stale = true;
                break;
            }
            let Some((peer_id, connection, permit, tuning, sched_guard)) = peer_opt else {
                if logged_no_free_peers == 0 {
                    trace!("No free peers in heal_flat_state_round");
                    logged_no_free_peers = 500;
                }
                logged_no_free_peers = logged_no_free_peers.saturating_sub(1);
                if current_unix_time() > staleness_timestamp {
                    is_stale = true;
                } else if inflight_tasks == 0 {
                    let wait_t0 = Instant::now();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    SNAP_TELEMETRY.record_wait_peer(wait_t0.elapsed());
                }
                break;
            };
            let batch_size = paths.len().min(NODE_BATCH_SIZE);
            let mut batch = Vec::with_capacity(batch_size);
            for _ in 0..batch_size {
                if let Some(DepthOrderedStateReq(req)) = paths.pop() {
                    batch.push(req);
                }
            }
            if batch.is_empty() {
                break;
            }
            let tx = task_sender.clone();
            inflight_tasks = inflight_tasks.saturating_add(1);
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
        }
        if inflight_tasks > 0 {
            // Avoid busy-spinning while waiting on in-flight peer responses.
            let wait_t0 = Instant::now();
            let next = tokio::time::timeout(Duration::from_millis(25), task_receiver.recv()).await;
            SNAP_TELEMETRY.record_wait_peer(wait_t0.elapsed());
            if let Ok(Some((peer_id, response, batch, rtt))) = next {
                inflight_tasks = inflight_tasks.saturating_sub(1);
                handle_state_response(
                    peer_id,
                    response,
                    batch,
                    rtt,
                    staging,
                    hash_index,
                    &peers,
                    &mut paths,
                    &mut leafs_healed,
                    global_leafs_healed,
                    &mut downloads_success,
                    &mut downloads_fail,
                    storage_accounts,
                    code_hash_collector,
                    timings,
                )
                .await?;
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
fn apply_healed_state_node_cached(
    path: &Nibbles,
    node: &Node,
    staging: &SnapFlatStaging,
    hash_index: &mut FlatAccountHashIndex,
    acct_cache: &mut AccountShardReaderCache,
    stor_cache: &mut StorageShardReaderCache,
    upserted_accounts: &mut Vec<(H256, AccountState)>,
    deleted_accounts: &mut Vec<H256>,
    pending_paths: &mut Vec<RequestMetadata>,
    verify_elapsed: &mut Duration,
    write_elapsed: &mut Duration,
) -> Result<u64, SyncError> {
    let mut leafs = 0u64;
    match node {
        Node::Leaf(leaf) => {
            let w0 = Instant::now();
            let full_path = path.concat(&leaf.partial);
            let bytes = full_path.to_bytes();
            if bytes.len() != 32 {
                return Err(SyncError::InvalidRangeReceived);
            }
            let account_hash = H256::from_slice(&bytes);
            let account = AccountState::decode(&leaf.value)?;

            // Remove any stale accounts under `path` other than `account_hash` in O(1) RAM (P1-8).
            if hash_index.is_empty_clean(path) != Some(true) {
                let (lo, hi) = nibble_prefix_range(path);
                staging.delete_account_range_cached(
                    acct_cache,
                    lo,
                    hi,
                    Some(account_hash),
                    |deleted_batch| {
                        for &del in deleted_batch {
                            hash_index.invalidate_key(del);
                            deleted_accounts.push(del);
                            staging.delete_slot_range_cached(
                                stor_cache,
                                del,
                                H256::zero(),
                                H256::repeat_byte(0xff),
                                None,
                            )?;
                        }
                        stor_cache.clear();
                        Ok(())
                    },
                )?;
            }

            staging.upsert_account_releasing_caches(
                acct_cache,
                stor_cache,
                account_hash,
                account,
            )?;
            hash_index.invalidate_key(account_hash);
            if account.storage_root == *EMPTY_TRIE_HASH {
                acct_cache.clear();
                let res = staging.delete_slot_range_cached(
                    stor_cache,
                    account_hash,
                    H256::zero(),
                    H256::repeat_byte(0xff),
                    None,
                );
                stor_cache.clear();
                res?;
            }
            upserted_accounts.push((account_hash, account));
            *write_elapsed = write_elapsed.saturating_add(w0.elapsed());
            leafs = leafs.saturating_add(1);
        }
        Node::Extension(ext) => {
            let child_path = path.concat(&ext.prefix);
            let (path_lo, path_hi) = nibble_prefix_range(path);
            let (child_lo, child_hi) = nibble_prefix_range(&child_path);

            let w0 = Instant::now();
            if hash_index.is_empty_clean(path) != Some(true) {
                // Delete any stale accounts under `path` outside `child_path` in O(1) RAM (P1-8).
                if child_lo > path_lo
                    && let Some(left_hi) = dec_h256(child_lo)
                {
                    staging.delete_account_range_cached(
                        acct_cache,
                        path_lo,
                        left_hi,
                        None,
                        |deleted_batch| {
                            for &del in deleted_batch {
                                hash_index.invalidate_key(del);
                                deleted_accounts.push(del);
                                staging.delete_slot_range_cached(
                                    stor_cache,
                                    del,
                                    H256::zero(),
                                    H256::repeat_byte(0xff),
                                    None,
                                )?;
                            }
                            stor_cache.clear();
                            Ok(())
                        },
                    )?;
                }
                if child_hi < path_hi
                    && let Some(right_lo) = inc_h256(child_hi)
                {
                    staging.delete_account_range_cached(
                        acct_cache,
                        right_lo,
                        path_hi,
                        None,
                        |deleted_batch| {
                            for &del in deleted_batch {
                                hash_index.invalidate_key(del);
                                deleted_accounts.push(del);
                                staging.delete_slot_range_cached(
                                    stor_cache,
                                    del,
                                    H256::zero(),
                                    H256::repeat_byte(0xff),
                                    None,
                                )?;
                            }
                            stor_cache.clear();
                            Ok(())
                        },
                    )?;
                }
            }
            *write_elapsed = write_elapsed.saturating_add(w0.elapsed());

            leafs = leafs.saturating_add(inspect_state_child_cached(
                path,
                &child_path,
                &ext.child,
                staging,
                hash_index,
                acct_cache,
                stor_cache,
                upserted_accounts,
                deleted_accounts,
                pending_paths,
                verify_elapsed,
                write_elapsed,
            )?);
        }
        Node::Branch(branch) => {
            if path.len() >= hash_index.max_depth() && !path.is_empty() && path.len() < 64 {
                // Single-scan branch inspection: scans `[lo(path), hi(path)]` ONCE across all
                // 16 children instead of opening 32+ shard runs 16 separate times!
                let mut actions = [BranchChildAction::SkipInline; 16];
                for (action, choice) in actions.iter_mut().zip(branch.choices.iter()) {
                    *action = if !choice.is_valid() {
                        BranchChildAction::DeleteEmpty
                    } else if matches!(choice, NodeRef::Hash(NodeHash::Hashed(_))) {
                        BranchChildAction::HashChild
                    } else {
                        BranchChildAction::SkipInline
                    };
                }
                let scan_t0 = Instant::now();
                let child_hashes = staging.inspect_account_branch_cached(
                    acct_cache,
                    path,
                    &actions,
                    |deleted_batch| {
                        for &del in deleted_batch {
                            hash_index.invalidate_key(del);
                            deleted_accounts.push(del);
                            staging.delete_slot_range_cached(
                                stor_cache,
                                del,
                                H256::zero(),
                                H256::repeat_byte(0xff),
                                None,
                            )?;
                        }
                        stor_cache.clear();
                        Ok(())
                    },
                )?;
                *verify_elapsed = verify_elapsed.saturating_add(scan_t0.elapsed());

                for (index, (choice, child_hash)) in
                    branch.choices.iter().zip(child_hashes.iter()).enumerate()
                {
                    if !choice.is_valid() {
                        continue;
                    }
                    let Ok(nibble) = u8::try_from(index) else {
                        continue;
                    };
                    let child_path = path.append_new(nibble);
                    match choice {
                        NodeRef::Hash(NodeHash::Hashed(expected)) => {
                            if *child_hash != Some(*expected) {
                                pending_paths.push(RequestMetadata {
                                    hash: *expected,
                                    path: child_path,
                                    parent_path: path.clone(),
                                });
                            }
                        }
                        _ => {
                            leafs = leafs.saturating_add(inspect_state_child_cached(
                                path,
                                &child_path,
                                choice,
                                staging,
                                hash_index,
                                acct_cache,
                                stor_cache,
                                upserted_accounts,
                                deleted_accounts,
                                pending_paths,
                                verify_elapsed,
                                write_elapsed,
                            )?);
                        }
                    }
                }
            } else {
                // Upper-depth branch (`child_path.len() <= max_depth`): O(1) array lookups in
                // `FlatAccountHashIndex` with zero disk I/O for clean/empty children!
                for (index, choice) in branch.choices.iter().enumerate() {
                    let Ok(nibble) = u8::try_from(index) else {
                        continue;
                    };
                    let child_path = path.append_new(nibble);
                    if !choice.is_valid() {
                        if hash_index.is_empty_clean(&child_path) == Some(true) {
                            continue;
                        }
                        let w0 = Instant::now();
                        let (lo, hi) = nibble_prefix_range(&child_path);
                        staging.delete_account_range_cached(
                            acct_cache,
                            lo,
                            hi,
                            None,
                            |deleted_batch| {
                                for &del in deleted_batch {
                                    hash_index.invalidate_key(del);
                                    deleted_accounts.push(del);
                                    staging.delete_slot_range_cached(
                                        stor_cache,
                                        del,
                                        H256::zero(),
                                        H256::repeat_byte(0xff),
                                        None,
                                    )?;
                                }
                                stor_cache.clear();
                                Ok(())
                            },
                        )?;
                        *write_elapsed = write_elapsed.saturating_add(w0.elapsed());
                        continue;
                    }
                    leafs = leafs.saturating_add(inspect_state_child_cached(
                        path,
                        &child_path,
                        choice,
                        staging,
                        hash_index,
                        acct_cache,
                        stor_cache,
                        upserted_accounts,
                        deleted_accounts,
                        pending_paths,
                        verify_elapsed,
                        write_elapsed,
                    )?);
                }
            }
        }
    }
    Ok(leafs)
}

#[allow(clippy::too_many_arguments)]
fn inspect_state_child_cached(
    parent_path: &Nibbles,
    child_path: &Nibbles,
    child_ref: &NodeRef,
    staging: &SnapFlatStaging,
    hash_index: &mut FlatAccountHashIndex,
    acct_cache: &mut AccountShardReaderCache,
    stor_cache: &mut StorageShardReaderCache,
    upserted_accounts: &mut Vec<(H256, AccountState)>,
    deleted_accounts: &mut Vec<H256>,
    pending_paths: &mut Vec<RequestMetadata>,
    verify_elapsed: &mut Duration,
    write_elapsed: &mut Duration,
) -> Result<u64, SyncError> {
    match child_ref {
        NodeRef::Node(inline_node, _) => apply_healed_state_node_cached(
            child_path,
            inline_node.as_ref(),
            staging,
            hash_index,
            acct_cache,
            stor_cache,
            upserted_accounts,
            deleted_accounts,
            pending_paths,
            verify_elapsed,
            write_elapsed,
        ),
        NodeRef::Hash(child_hash @ NodeHash::Inline(_)) => {
            if !child_hash.is_valid() {
                return Ok(0);
            }
            let inline_node = Node::decode(child_hash.as_ref())?;
            apply_healed_state_node_cached(
                child_path,
                &inline_node,
                staging,
                hash_index,
                acct_cache,
                stor_cache,
                upserted_accounts,
                deleted_accounts,
                pending_paths,
                verify_elapsed,
                write_elapsed,
            )
        }
        NodeRef::Hash(NodeHash::Hashed(expected)) => {
            let t0 = Instant::now();
            let matched =
                hash_index.matches_subtree_cached(staging, acct_cache, child_path, *expected)?;
            *verify_elapsed = verify_elapsed.saturating_add(t0.elapsed());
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
/// Large enough to saturate dozens of snap peers in parallel while keeping sparse
/// `FlatStorageHashIndex` memory strictly bounded.
const STORAGE_HEAL_WAVE_SIZE: usize = 512;

/// Minimum wave size target before cutting off pipelined prefetch or skipping synchronous
/// top-up, preventing tiny 1..19-contract waves that starve network peers.
const STORAGE_HEAL_MIN_WAVE_TARGET: usize = 128;

/// Maximum wall-clock time spent preparing indices in one wave once at least one contract
/// is ready to dispatch, ensuring network healing begins promptly and mega-contracts defer
/// quickly to the parallel 16-nibble heavy index builder instead of burning single-threaded CPU.
const STORAGE_HEAL_PREP_BUDGET: Duration = Duration::from_millis(1_500);

/// Tighter top-up budget when a prefetched wave already has some ready contracts (`1..127`)
/// and we want to top it up toward [`STORAGE_HEAL_MIN_WAVE_TARGET`] without stalling on a
/// single mega-contract.
const STORAGE_HEAL_TOPUP_BUDGET: Duration = Duration::from_millis(1_000);

/// Maximum concurrent in-flight `GetTrieNodes` requests during flat storage healing so large
/// peer pools (`80..150` snap peers) stay saturated across waves.
const STORAGE_HEAL_MAX_IN_FLIGHT: usize = 128;

/// Target minimum parallel peer fan-out for storage healing `GetTrieNodes` requests so a
/// 64–512 contract wave distributes across many peers instead of stalling behind a few peers.
const STORAGE_HEAL_MIN_PEER_FANOUT: usize = 64;

/// Minimum nodes per `GetTrieNodes` request when fanning out across peers, avoiding excessive
/// 1-node round-trips on tiny queues or single-peer test setups.
const STORAGE_HEAL_MIN_BATCH_NODES: usize = 4;

fn storage_heal_batch_cap(
    queue_len: usize,
    inflight_len: usize,
    peer_cap: usize,
    snap_peers: usize,
) -> usize {
    let max_cap = peer_cap.clamp(1, STORAGE_BATCH_SIZE);
    let target_fanout = STORAGE_HEAL_MIN_PEER_FANOUT.min(snap_peers.max(1));
    let remaining_fanout = target_fanout.saturating_sub(inflight_len);
    if remaining_fanout > 1 {
        let min_batch = STORAGE_HEAL_MIN_BATCH_NODES.min(max_cap);
        queue_len
            .div_ceil(remaining_fanout)
            .clamp(min_batch, max_cap)
    } else {
        max_cap
    }
}

/// Worst-case transient run count per shard during healing (one newly flushed run published right
/// before `compact_storage_shard_locked` compacts it back down to `<= MAX_HEALING_RUNS_PER_SHARD`).
const PEAK_HEALING_RUNS_PER_SHARD: usize = MAX_HEALING_RUNS_PER_SHARD + 1;

/// Hard ceiling on total open segment reader FDs held across ALL concurrent flat storage healing
/// reader caches (background prefetch + foreground parallel shard apply + heavy parallel nibble
/// hashing: `17 * PEAK_HEALING_RUNS_PER_SHARD = 1,105` on high-`ulimit` hosts, further clamped to
/// `soft_nofile / 4` on low-`ulimit` hosts). Up to 4,641 where shards may have more runs, see
/// [`healing_reader_cache_fd_budget`].
const MAX_STORAGE_PREP_CACHE_FDS: usize = (SHARD_COUNT + 1) * PEAK_HEALING_RUNS_PER_SHARD;

/// Yield cadence on Tokio async loops over large candidate cohorts so `PeerTable` / RPC stay responsive.
const ASYNC_YIELD_CADENCE: usize = 4_096;

fn process_soft_nofile_limit() -> usize {
    super::flat_staging::process_nofile_soft_limit()
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(1024)
}

/// Compute the strict aggregate reader-cache FD ceiling (`min(soft_nofile / 4,
/// MAX_STORAGE_PREP_CACHE_FDS, live_available_fd_headroom_including_cached)`).
pub(crate) fn healing_reader_cache_fd_budget(staging: &SnapFlatStaging) -> usize {
    // Shards may have more runs than that where descriptors are plentiful.
    let max_cache_fds = MAX_STORAGE_PREP_CACHE_FDS.max(
        (SHARD_COUNT + 1).saturating_mul(staging.storage_healing_run_limit().saturating_add(1)),
    );
    let soft_budget = (process_soft_nofile_limit() / 4).min(max_cache_fds);
    soft_budget.min(staging.live_available_fd_headroom_including_cached())
}

/// Compute the unified aggregate reader-cache slot budget shared across ALL concurrent flat
/// storage healing activities (background wave prefetch, foreground parallel shard apply, and
/// parallel heavy-contract nibble hashing). Preserves `0` when even a single worst-case
/// `PEAK_HEALING_RUNS_PER_SHARD` cache exceeds the quarter-limit FD ceiling so callers compact
/// the shard to `<= healing_reader_cache_fd_budget` runs (or fail explicitly) instead of
/// silently exceeding the FD ceiling.
pub(crate) fn healing_reader_cache_total_slots(staging: &SnapFlatStaging) -> usize {
    let peak_runs = staging.max_shard_runs().max(PEAK_HEALING_RUNS_PER_SHARD);
    healing_reader_cache_fd_budget(staging)
        .checked_div(peak_runs)
        .unwrap_or(0)
}

/// Partition `total_cache_slots` between concurrent background wave prefetch and foreground wave
/// shard application so `prefetch_slots + foreground_slots <= total_cache_slots` ALWAYS holds
/// (preserving `(0, 0)` when `total_cache_slots == 0`).
#[inline]
fn partition_healing_cache_slots(
    total_cache_slots: usize,
    want_prefetch_slots: usize,
) -> (usize, usize) {
    if total_cache_slots == 0 {
        return (0, 0);
    }
    if want_prefetch_slots == 0 || total_cache_slots < 2 {
        return (0, total_cache_slots.clamp(1, SHARD_COUNT));
    }
    let prefetch_slots = want_prefetch_slots
        .min(total_cache_slots / 2)
        .min(SHARD_COUNT);
    let foreground_slots = total_cache_slots
        .saturating_sub(prefetch_slots)
        .clamp(1, SHARD_COUNT);
    (prefetch_slots, foreground_slots)
}

/// Enforce the strict quarter-limit reader-cache FD ceiling before opening a single shard reader
/// cache in tight-FD (`total_cache_slots == 0`) mode: compacts the shard to `<= fd_budget` runs,
/// or returns an explicit error if even 1 run cannot fit.
fn ensure_shard_fits_reader_cache_fd_budget(
    st: &SnapFlatStaging,
    shard: usize,
) -> Result<(), SyncError> {
    let fd_budget = healing_reader_cache_fd_budget(st);
    let shard_runs = st.storage_shard_run_count(shard)?;
    if shard_runs <= fd_budget {
        return Ok(());
    }
    if fd_budget == 0 {
        return Err(SyncError::Store(ethrex_storage::error::StoreError::Custom(
            format!(
                "insufficient reader-cache FD budget for storage healing \
                 (shard={shard}, shard_runs={shard_runs}, fd_budget=0)"
            ),
        )));
    }
    st.compact_storage_shard_to_run_limit(shard, fd_budget)?;
    let post_runs = st.storage_shard_run_count(shard)?;
    if post_runs > fd_budget {
        return Err(SyncError::Store(ethrex_storage::error::StoreError::Custom(
            format!(
                "storage shard {shard} still exceeds reader-cache FD budget after compaction \
                 (shard_runs={post_runs}, fd_budget={fd_budget})"
            ),
        )));
    }
    Ok(())
}

/// Compute FD-safe parallel shard concurrency (`1..=min(available_parallelism, SHARD_COUNT)`)
/// for storage healing prep, budgeting against peak healing run counts
/// (`max(live_max_runs, MAX_HEALING_RUNS_PER_SHARD)`) and reserving one shard's run FDs for the
/// concurrently running `heal_flat_storage_wave`.
pub(crate) fn compute_storage_prep_concurrency(staging: &SnapFlatStaging) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let fd_safe_shards = healing_reader_cache_total_slots(staging)
        .saturating_sub(1)
        .max(1);
    cpus.min(SHARD_COUNT).min(fd_safe_shards).max(1)
}

/// Re-verify live FD headroom before launching concurrent wave-N+1 prefetch alongside wave N.
/// Returns `false` whenever `total_slots == 0`, `(prefetch_shards + foreground_slots) > total_slots`,
/// or the foreground wave lacks `foreground_slots * peak_runs` immediately free descriptors.
fn can_pipeline_storage_prefetch_with_foreground(
    staging: &SnapFlatStaging,
    prefetch_shards: usize,
    foreground_slots: usize,
) -> bool {
    if prefetch_shards == 0 || foreground_slots == 0 {
        return false;
    }
    let peak_runs = staging.max_shard_runs().max(PEAK_HEALING_RUNS_PER_SHARD);
    let total_slots = healing_reader_cache_total_slots(staging);
    if total_slots == 0 {
        return false;
    }
    let free_headroom = staging.live_available_fd_headroom();
    let needed_fg_fds = foreground_slots.saturating_mul(peak_runs);
    prefetch_shards.saturating_add(foreground_slots) <= total_slots
        && needed_fg_fds <= free_headroom
}

fn can_pipeline_storage_prefetch(staging: &SnapFlatStaging, prefetch_shards: usize) -> bool {
    can_pipeline_storage_prefetch_with_foreground(staging, prefetch_shards, 1)
}

/// Outcome of classifying `storage_accounts.healed_accounts` after State Healing.
pub struct HealedStoragePartition {
    /// Accounts with non-empty `storage_root` and either zero local staged storage slots OR
    /// incomplete prior bulk downloads — routed to fast `GetStorageRanges` (`stream_storage_ranges_flat`)
    /// at 430k+ slots/s instead of slow `GetTrieNodes`!
    pub bulk_range_redownload: Vec<(H256, H256)>,
    /// Subset of `bulk_range_redownload` explicitly proven to have ZERO local staged storage slots
    /// (`!account_has_any_storage_cached`), safe to promote directly to `verified_storage_roots`
    /// if a clean multi-interval bulk download finishes all `[0x00..=0xff]` ranges on one pivot.
    pub proven_empty_bulk: HashSet<H256>,
    /// EOAs / deleted accounts pruned from `healed_accounts` in O(1).
    pub pruned_empty_or_missing: usize,
    /// Unchanged verified contracts reused in O(1).
    pub reused_verified: usize,
    /// `true` if `deadline` was reached before all shards finished scanning (already-classified
    /// results are still returned and applied so progress is strictly preserved).
    pub timed_out: bool,
}

/// Maximum healed-storage accounts materialized into a single bulk re-download wave so partition
/// candidate, scratch, and output collections stay bounded (`<= ~64 MiB`, independent of
/// per-shard staging reader caches).
pub const MAX_HEALED_BULK_WAVE: usize = 128_000;
const MAX_SHARD_SCAN_CHUNK: usize = 8_192;
const MAX_SUBBUCKET_CANDIDATES: usize = 65_536;

type PartitionCandidateMeta = (H256, Option<H256>, bool, bool);
type ShardPartitionOut = (Vec<H256>, Vec<H256>, Vec<(H256, H256)>, Vec<H256>, bool);

fn partition_single_shard(
    st: &SnapFlatStaging,
    shard_candidates: &mut [PartitionCandidateMeta],
    deadline: u64,
    bulk_budget: usize,
) -> Result<ShardPartitionOut, SyncError> {
    if shard_candidates.is_empty() {
        return Ok((Vec::new(), Vec::new(), Vec::new(), Vec::new(), false));
    }
    shard_candidates.sort_unstable_by_key(|(acct, _, _, _)| *acct);

    let mut empty_or_missing: Vec<H256> = Vec::new();
    let mut reused: Vec<H256> = Vec::new();
    let mut bulk_redownload: Vec<(H256, H256)> = Vec::new();
    let mut proven_empty: Vec<H256> = Vec::new();
    let mut stopped_early = false;

    // Process sorted candidates in bounded `MAX_SHARD_SCAN_CHUNK` slices so intermediate
    // Phase A -> Phase B scratch vectors stay `<= ~2.2 MiB` per worker even for huge shards.
    for chunk in shard_candidates.chunks(MAX_SHARD_SCAN_CHUNK) {
        let mut empty_or_missing_check: Vec<H256> = Vec::new();
        let mut need_storage_existence_check: Vec<(H256, H256)> = Vec::new();

        // Phase A: Account lookups only (holds `AccountShardReaderCache`, then drops it).
        {
            let mut acct_cache = AccountShardReaderCache::new();
            for (i, &(acct, verified_root, is_incomplete_bulk, is_exhausted)) in
                chunk.iter().enumerate()
            {
                if i > 0 && i.is_multiple_of(256) && current_unix_time() > deadline {
                    stopped_early = true;
                    break;
                }
                let Some(account) = st.get_account_cached(&mut acct_cache, acct)? else {
                    empty_or_missing_check.push(acct);
                    continue;
                };
                if account.storage_root == *EMPTY_TRIE_HASH {
                    empty_or_missing_check.push(acct);
                    continue;
                }
                if verified_root == Some(account.storage_root) {
                    reused.push(acct);
                    continue;
                }
                if !is_exhausted {
                    if is_incomplete_bulk {
                        if bulk_redownload.len() >= bulk_budget {
                            stopped_early = true;
                            break;
                        }
                        bulk_redownload.push((acct, account.storage_root));
                    } else {
                        need_storage_existence_check.push((acct, account.storage_root));
                    }
                }
            }
        }

        // Phase B: Storage existence checks & stale-slot cleanup only (holds
        // `StorageShardReaderCache` after `acct_cache` is dropped).
        if !stopped_early
            && (!empty_or_missing_check.is_empty() || !need_storage_existence_check.is_empty())
        {
            let mut stor_cache = StorageShardReaderCache::new();
            for (i, acct) in empty_or_missing_check.into_iter().enumerate() {
                if i > 0 && i.is_multiple_of(256) && current_unix_time() > deadline {
                    stopped_early = true;
                    break;
                }
                if st.account_has_any_storage_cached(&mut stor_cache, acct)? {
                    st.delete_slot_range_cached(
                        &mut stor_cache,
                        acct,
                        H256::zero(),
                        H256::repeat_byte(0xff),
                        None,
                    )?;
                }
                empty_or_missing.push(acct);
            }
            if !stopped_early {
                for (i, (acct, storage_root)) in
                    need_storage_existence_check.into_iter().enumerate()
                {
                    if i > 0 && i.is_multiple_of(256) && current_unix_time() > deadline {
                        stopped_early = true;
                        break;
                    }
                    if bulk_redownload.len() >= bulk_budget {
                        stopped_early = true;
                        break;
                    }
                    if !st.account_has_any_storage_cached(&mut stor_cache, acct)? {
                        bulk_redownload.push((acct, storage_root));
                        proven_empty.push(acct);
                    }
                }
            }
        }

        if stopped_early {
            break;
        }
    }

    Ok((
        empty_or_missing,
        reused,
        bulk_redownload,
        proven_empty,
        stopped_early,
    ))
}

/// Partition `storage_accounts.healed_accounts` into bulk-range redownload vs incremental delta
/// healing without touching RocksDB:
/// - Deleted or empty-storage accounts are cleaned of stale local slots and pruned immediately.
/// - Accounts whose local verified root already matches the healed root are reused immediately.
/// - Empty-local-storage and incomplete-bulk accounts are returned for fast `GetStorageRanges`
///   bulk download (up to `MAX_HEALED_BULK_WAVE` per call so RSS stays bounded even under
///   worst-case healing cohorts).
/// - Accounts that already have complete local storage on disk stay in `healed_accounts`
///   for fast incremental `GetTrieNodes` delta healing.
/// - Respects `deadline` (pivot staleness timestamp) and caps concurrent open shard reader caches
///   to avoid FD exhaustion (`EMFILE`) and pivot starvation.
pub async fn partition_healed_storage_for_bulk_redownload(
    staging: &Arc<SnapFlatStaging>,
    storage_accounts: &mut AccountStorageRoots,
    bulk_exhausted: &HashSet<H256>,
    deadline: u64,
    start_shard: &mut usize,
    timings: &mut FlatHealingTimings,
) -> Result<HealedStoragePartition, SyncError> {
    if storage_accounts.healed_accounts.is_empty() {
        return Ok(HealedStoragePartition {
            bulk_range_redownload: Vec::new(),
            proven_empty_bulk: HashSet::new(),
            pruned_empty_or_missing: 0,
            reused_verified: 0,
            timed_out: false,
        });
    }
    if current_unix_time() > deadline {
        return Ok(HealedStoragePartition {
            bulk_range_redownload: Vec::new(),
            proven_empty_bulk: HashSet::new(),
            pruned_empty_or_missing: 0,
            reused_verified: 0,
            timed_out: true,
        });
    }

    let t0 = Instant::now();
    let mut pruned_empty_or_missing = 0usize;
    let mut reused_verified = 0usize;
    let mut bulk_range_redownload = Vec::new();
    let mut proven_empty_bulk = HashSet::new();
    let mut timed_out = false;
    let mut processed = 0usize;

    if storage_accounts.healed_accounts.len() <= MAX_HEALED_BULK_WAVE {
        // Normal fast path (`<= 128k` candidates, `<= ~40 MiB` collections): bucket by shard and
        // run ONE sorted shard-batched merge-lookup per shard (zero random 16 KiB point reads, P2-4).
        let mut per_shard_keys: Vec<Vec<H256>> = vec![Vec::new(); SHARD_COUNT];
        for (idx, &acct) in storage_accounts.healed_accounts.iter().enumerate() {
            if idx > 0 && idx.is_multiple_of(ASYNC_YIELD_CADENCE) {
                tokio::task::yield_now().await;
            }
            if let Some(bucket) = per_shard_keys.get_mut(shard_for_account(acct)) {
                bucket.push(acct);
            }
        }
        let mut per_shard: Vec<Vec<PartitionCandidateMeta>> = vec![Vec::new(); SHARD_COUNT];
        for (s, mut keys) in per_shard_keys.into_iter().enumerate() {
            if keys.is_empty() {
                continue;
            }
            keys.sort_unstable();
            let verified_roots = storage_accounts
                .verified_storage_roots
                .try_lookup_sorted_shard_keys(s, &keys)
                .map_err(|e| {
                    SyncError::FileSystem(format!("verified roots shard {s} lookup: {e}"))
                })?;
            if let Some(bucket) = per_shard.get_mut(s) {
                bucket.reserve(keys.len());
                for (acct, verified_root) in keys.into_iter().zip(verified_roots) {
                    let is_incomplete_bulk =
                        storage_accounts.incomplete_bulk_accounts.contains(&acct);
                    let is_exhausted = bulk_exhausted.contains(&acct);
                    bucket.push((acct, verified_root, is_incomplete_bulk, is_exhausted));
                }
            }
        }

        // Rotate shard order from `*start_shard` so a heavy early shard can never starve later
        // shards across repeated deadline-bounded passes.
        let rotation = *start_shard % SHARD_COUNT;
        per_shard.rotate_left(rotation);

        let shard_concurrency = compute_storage_prep_concurrency(staging);
        let (shard_results, completed_shards): (Vec<Result<ShardPartitionOut, SyncError>>, usize) =
            staging
                .spawn_blocking_guarded(move |st| {
                    let mut all_results = Vec::with_capacity(SHARD_COUNT);
                    let mut completed_shards = 0usize;
                    for chunk in per_shard.chunks_mut(shard_concurrency) {
                        if current_unix_time() > deadline {
                            all_results.push(Ok((
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                true,
                            )));
                            break;
                        }
                        let chunk_len = chunk.len();
                        let chunk_results: Vec<Result<ShardPartitionOut, SyncError>> = chunk
                            .par_iter_mut()
                            .map(|shard_candidates| {
                                partition_single_shard(
                                    st,
                                    shard_candidates,
                                    deadline,
                                    MAX_HEALED_BULK_WAVE,
                                )
                            })
                            .collect();
                        let any_timeout = chunk_results
                            .iter()
                            .any(|r| matches!(r, Ok((_, _, _, _, true))));
                        let finished_in_chunk = chunk_results
                            .iter()
                            .filter(|r| matches!(r, Ok((_, _, _, _, false))))
                            .count();
                        all_results.extend(chunk_results);
                        if any_timeout {
                            let advance = if completed_shards == 0 {
                                finished_in_chunk.max(1)
                            } else {
                                finished_in_chunk
                            };
                            completed_shards = completed_shards
                                .saturating_add(advance)
                                .min(SHARD_COUNT.saturating_sub(1));
                            break;
                        }
                        completed_shards = completed_shards.saturating_add(chunk_len);
                    }
                    Ok((all_results, completed_shards))
                })
                .await?;

        *start_shard = start_shard.saturating_add(completed_shards) % SHARD_COUNT;

        for res in shard_results {
            let (empty_or_missing, reused, bulk, proven_empty, shard_timed_out) = res?;
            timed_out |= shard_timed_out;
            for acct in empty_or_missing {
                storage_accounts.healed_accounts.remove(&acct);
                let had_verified = storage_accounts
                    .verified_storage_roots
                    .try_remove(&acct)
                    .map_err(|e| SyncError::FileSystem(format!("verified roots remove: {e}")))?
                    .is_some();
                storage_accounts.retire_terminal_account_flags(&acct);
                if had_verified {
                    storage_accounts.mark_persisted_storage(acct);
                }
                pruned_empty_or_missing = pruned_empty_or_missing.saturating_add(1);
                processed = processed.saturating_add(1);
                if processed.is_multiple_of(ASYNC_YIELD_CADENCE) {
                    tokio::task::yield_now().await;
                }
            }
            for acct in reused {
                storage_accounts.healed_accounts.remove(&acct);
                storage_accounts.retire_terminal_account_flags(&acct);
                storage_accounts.record_reused_storage();
                timings.storage_accounts_reused = timings.storage_accounts_reused.saturating_add(1);
                reused_verified = reused_verified.saturating_add(1);
                processed = processed.saturating_add(1);
                if processed.is_multiple_of(ASYNC_YIELD_CADENCE) {
                    tokio::task::yield_now().await;
                }
            }
            bulk_range_redownload.extend(bulk);
            proven_empty_bulk.extend(proven_empty);
        }
    } else {
        // Bounded-RSS sub-bucket path (`> MAX_HEALED_BULK_WAVE` healed candidates): scan one
        // leading account-hash byte (`0..256`, 1/256th of keyspace) at a time with a strict
        // `MAX_SUBBUCKET_CANDIDATES` batch ceiling and stop as soon as the wave hits
        // `MAX_HEALED_BULK_WAVE`, keeping partition collections bounded (`<= ~64 MiB`).
        const SUB_BUCKETS: usize = 256;
        let start_sub = (*start_shard % SHARD_COUNT).saturating_mul(16);
        let mut completed_subs = 0usize;
        for sub_offset in 0..SUB_BUCKETS {
            if current_unix_time() > deadline {
                timed_out = true;
                break;
            }
            let bulk_budget = MAX_HEALED_BULK_WAVE.saturating_sub(bulk_range_redownload.len());
            if bulk_budget == 0 {
                timed_out = true;
                break;
            }
            let target_byte =
                u8::try_from(start_sub.saturating_add(sub_offset) % SUB_BUCKETS).unwrap_or(0);
            let mut sub_keys: Vec<H256> = Vec::new();
            let mut sub_truncated = false;
            for (idx, &acct) in storage_accounts.healed_accounts.iter().enumerate() {
                if idx > 0 && idx.is_multiple_of(ASYNC_YIELD_CADENCE) {
                    tokio::task::yield_now().await;
                }
                if acct.as_bytes().first().copied() != Some(target_byte) {
                    continue;
                }
                if sub_keys.len() >= MAX_SUBBUCKET_CANDIDATES {
                    sub_truncated = true;
                    break;
                }
                sub_keys.push(acct);
            }
            sub_keys.sort_unstable();
            let target_shard = usize::from(target_byte >> 4);
            let verified_roots = storage_accounts
                .verified_storage_roots
                .try_lookup_sorted_shard_keys(target_shard, &sub_keys)
                .map_err(|e| {
                    SyncError::FileSystem(format!(
                        "verified roots shard {target_shard} lookup: {e}"
                    ))
                })?;
            let mut sub_candidates: Vec<PartitionCandidateMeta> =
                Vec::with_capacity(sub_keys.len());
            for (acct, verified_root) in sub_keys.into_iter().zip(verified_roots) {
                let is_incomplete_bulk = storage_accounts.incomplete_bulk_accounts.contains(&acct);
                let is_exhausted = bulk_exhausted.contains(&acct);
                sub_candidates.push((acct, verified_root, is_incomplete_bulk, is_exhausted));
            }
            let (empty_or_missing, reused, bulk, proven_empty, shard_stopped_early) = staging
                .spawn_blocking_guarded(move |st| {
                    partition_single_shard(st, &mut sub_candidates, deadline, bulk_budget)
                })
                .await?;
            for acct in empty_or_missing {
                storage_accounts.healed_accounts.remove(&acct);
                let had_verified = storage_accounts
                    .verified_storage_roots
                    .try_remove(&acct)
                    .map_err(|e| SyncError::FileSystem(format!("verified roots remove: {e}")))?
                    .is_some();
                storage_accounts.retire_terminal_account_flags(&acct);
                if had_verified {
                    storage_accounts.mark_persisted_storage(acct);
                }
                pruned_empty_or_missing = pruned_empty_or_missing.saturating_add(1);
                processed = processed.saturating_add(1);
                if processed.is_multiple_of(ASYNC_YIELD_CADENCE) {
                    tokio::task::yield_now().await;
                }
            }
            for acct in reused {
                storage_accounts.healed_accounts.remove(&acct);
                storage_accounts.retire_terminal_account_flags(&acct);
                storage_accounts.record_reused_storage();
                timings.storage_accounts_reused = timings.storage_accounts_reused.saturating_add(1);
                reused_verified = reused_verified.saturating_add(1);
                processed = processed.saturating_add(1);
                if processed.is_multiple_of(ASYNC_YIELD_CADENCE) {
                    tokio::task::yield_now().await;
                }
            }
            bulk_range_redownload.extend(bulk);
            proven_empty_bulk.extend(proven_empty);
            if shard_stopped_early || sub_truncated {
                timed_out = true;
                break;
            }
            completed_subs = completed_subs.saturating_add(1);
        }
        let shard_advance = if completed_subs >= 16 {
            completed_subs / 16
        } else if timed_out && bulk_range_redownload.is_empty() {
            1
        } else {
            0
        };
        *start_shard = start_shard.saturating_add(shard_advance) % SHARD_COUNT;
    }

    let elapsed = t0.elapsed();
    timings.verify_cpu_ms = timings.verify_cpu_ms.saturating_add(duration_ms(elapsed));
    SNAP_TELEMETRY.record_verify_cpu(elapsed);

    Ok(HealedStoragePartition {
        bulk_range_redownload,
        proven_empty_bulk,
        pruned_empty_or_missing,
        reused_verified,
        timed_out,
    })
}

/// Evict an incomplete/unfetched contract from slow `GetTrieNodes` healing and escalate it to fast
/// bulk `GetStorageRanges` (2M+ slots/s) once its pending node fanout OR healed leaf count exceeds
/// these thresholds (e.g., partially downloaded mega-contracts left behind by a prior pivot
/// switch or restart).
pub const HEAVY_STORAGE_HEAL_PENDING_THRESHOLD: usize = 512;
pub const HEAVY_STORAGE_HEAL_LEAF_THRESHOLD: u64 = 2_048;

/// Much higher escalation ceiling for `delta_heal_eligible` contracts that ALREADY hold a complete
/// verified storage base on disk: a 100M-slot Mainnet contract (USDT/USDC/WETH) mutates 500–1,500
/// internal trie branch nodes in a single 20-minute pivot window (<0.002% of its trie). Delta-
/// healing ~1,000 nodes takes <2s, whereas escalating it to bulk `GetStorageRanges` discards 100M
/// slots and forces a 7-minute 230M-slot re-download that triggers a pivot-rotation loop!
pub const HEAVY_DELTA_STORAGE_HEAL_PENDING_THRESHOLD: usize = 65_536;
pub const HEAVY_DELTA_STORAGE_HEAL_LEAF_THRESHOLD: u64 = 131_072;

/// Return `(pending_node_limit, leaf_limit)` for heavy-contract escalation from `GetTrieNodes` to
/// bulk `GetStorageRanges`. Contracts with a complete verified storage base (`is_delta_base`) use
/// the higher delta-healing thresholds so routine multi-hundred-node pivot mutations never discard
/// and re-download 100M+ local slots; incomplete/partial contracts keep the tight `(512, 2_048)`
/// limits.
#[inline]
pub(crate) const fn heavy_storage_heal_limits(is_delta_base: bool) -> (usize, u64) {
    if is_delta_base {
        (
            HEAVY_DELTA_STORAGE_HEAL_PENDING_THRESHOLD,
            HEAVY_DELTA_STORAGE_HEAL_LEAF_THRESHOLD,
        )
    } else {
        (
            HEAVY_STORAGE_HEAL_PENDING_THRESHOLD,
            HEAVY_STORAGE_HEAL_LEAF_THRESHOLD,
        )
    }
}

#[inline]
pub(crate) fn should_escalate_heavy_storage_contract(
    storage_accounts: &AccountStorageRoots,
    acct: &H256,
    pending_nodes: usize,
    account_leafs: u64,
) -> bool {
    let is_delta_base = storage_accounts.is_delta_heal_eligible(acct)
        && !storage_accounts.incomplete_bulk_accounts.contains(acct);
    let (pending_limit, leaf_limit) = heavy_storage_heal_limits(is_delta_base);
    pending_nodes > pending_limit || account_leafs > leaf_limit
}

/// Flush escalated heavy contracts back to bulk `GetStorageRanges` early once this many accumulate.
const HEAVY_ESCALATION_EARLY_RETURN_BATCH: usize = 64;

/// Result of a [`heal_flat_storage`] pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlatStorageHealOutcome {
    /// All remaining healed contracts verified/healed cleanly for this pivot.
    Complete,
    /// Pivot went stale before all contracts finished; refresh pivot and retry (carrying any
    /// heavy contracts evicted before staleness so their escalation cap & cleanup stay consistent).
    Stale { escalated: Vec<H256> },
    /// One or more heavy/partially-downloaded contracts exceeded the `GetTrieNodes` fanout or
    /// leaf threshold and were evicted into `storage_accounts.incomplete_bulk_accounts` for fast
    /// bulk `GetStorageRanges` redownload.
    EscalatedHeavy(Vec<H256>),
}

/// Clear stale partial staged storage slots for heavy-escalated contracts in FD-bounded parallel
/// shard waves (width computed dynamically by [`compute_storage_prep_concurrency`]) before bulk
/// `GetStorageRanges` redownload so completed multi-interval downloads match the pivot
/// `storage_root` exactly.
pub async fn clear_escalated_storage_accounts(
    staging: &Arc<SnapFlatStaging>,
    accounts: Vec<H256>,
    timings: &mut FlatHealingTimings,
) -> Result<(), SyncError> {
    if accounts.is_empty() {
        return Ok(());
    }
    let t0 = Instant::now();
    let mut per_shard: Vec<(usize, Vec<H256>)> =
        (0..SHARD_COUNT).map(|s| (s, Vec::new())).collect();
    for acct in accounts {
        if let Some((_, bucket)) = per_shard.get_mut(shard_for_account(acct)) {
            bucket.push(acct);
        }
    }
    per_shard.retain(|(_, v)| !v.is_empty());

    let shard_concurrency = compute_storage_prep_concurrency(staging);
    staging
        .spawn_blocking_guarded(move |st| {
            for chunk in per_shard.chunks(shard_concurrency) {
                let res: Vec<Result<(), SyncError>> = chunk
                    .par_iter()
                    .map(|(shard, accts)| {
                        st.clear_accounts_storage_for_replacement_batch(*shard, accts)
                    })
                    .collect();
                for r in res {
                    r?;
                }
            }
            Ok(())
        })
        .await?;
    let elapsed = t0.elapsed();
    timings.disk_write_ms = timings.disk_write_ms.saturating_add(duration_ms(elapsed));
    SNAP_TELEMETRY.record_disk_write(elapsed);
    Ok(())
}

enum StoragePrepAction {
    RemoveMissingOrEmpty(H256),
    /// Already matched an existing verified storage root during shard-batched pre-check (no extra
    /// point lookup required on the main thread, P2-2).
    VerifiedReuse(H256),
    /// Local flat storage trie was freshly hashed and matched `storage_root`.
    VerifiedComputed(H256, H256),
    NeedsHeal {
        account_hash: H256,
        storage_root: H256,
        hash_index: FlatStorageHashIndex,
    },
}

struct StoragePrepBatchOutput {
    actions: Vec<StoragePrepAction>,
    unprocessed: Vec<(usize, Vec<(H256, H256)>)>,
    /// Contracts that aborted mid-index build due to `PrepBudgetExceeded` / cancellation.
    /// Deferred to the tail of the current shard group instead of being pushed back to the top
    /// of `resolved_group`, eliminating repeated aborted rescans of huge contracts across waves.
    deferred_heavy: Vec<(usize, Vec<(H256, H256)>)>,
    stor_caches: Vec<StorageShardReaderCache>,
    stale: bool,
    prep_budget_hit: bool,
    /// First shard slot rejected by byte-budget admission during this batch, prioritized on the
    /// next wave so rejected mega-contracts never starve behind earlier shards.
    rejected_slot: Option<usize>,
}

/// RAII guard for per-contract pre-build index memory reservation (`WORST_CASE_SINGLE_STORAGE_INDEX_BYTES`),
/// guaranteeing concurrent in-flight index construction + retained indexes strictly obey the
/// aggregate byte ceiling across all exit paths (errors, staleness, verified-skip, or retention).
struct BuildBytesReservation<'a> {
    ready_bytes: &'a AtomicUsize,
    reserved: usize,
}

impl<'a> BuildBytesReservation<'a> {
    fn try_acquire(
        ready_bytes: &'a AtomicUsize,
        has_ready: &AtomicBool,
        remaining_index_bytes: usize,
    ) -> Option<Self> {
        let reserve = WORST_CASE_SINGLE_STORAGE_INDEX_BYTES;
        let acquired = ready_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let allow_first =
                    cur == 0 && !has_ready.load(Ordering::Acquire) && remaining_index_bytes > 0;
                (allow_first || cur.saturating_add(reserve) <= remaining_index_bytes)
                    .then_some(cur.saturating_add(reserve))
            })
            .is_ok();
        acquired.then(|| Self {
            ready_bytes,
            reserved: reserve,
        })
    }

    /// Convert the pre-build reservation into the exact retained `actual_bytes`, releasing any
    /// unused slack (or atomically charging any excess if `actual_bytes > reserved`).
    fn commit(mut self, actual_bytes: usize) {
        if actual_bytes <= self.reserved {
            let slack = self.reserved.saturating_sub(actual_bytes);
            if slack > 0 {
                self.ready_bytes.fetch_sub(slack, Ordering::AcqRel);
            }
        } else {
            let extra = actual_bytes.saturating_sub(self.reserved);
            self.ready_bytes.fetch_add(extra, Ordering::AcqRel);
        }
        self.reserved = 0;
    }
}

impl Drop for BuildBytesReservation<'_> {
    fn drop(&mut self) {
        if self.reserved > 0 {
            self.ready_bytes.fetch_sub(self.reserved, Ordering::AcqRel);
            self.reserved = 0;
        }
    }
}

struct GroupAccountResolveOutput {
    actions: Vec<StoragePrepAction>,
    resolved: Vec<Vec<(H256, H256)>>,
    stor_caches: Vec<StorageShardReaderCache>,
    stale: bool,
}

/// Ensures a background wave-prep blocking task is cooperatively cancelled if `heal_flat_storage`
/// is dropped mid-await.
struct CancelPrefetchOnDrop(Arc<AtomicBool>);

impl Drop for CancelPrefetchOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn pop_storage_prep_slot_batches(
    resolved_group: &mut [Vec<(H256, H256)>],
    remaining_slots: usize,
    storage_accounts: &AccountStorageRoots,
    target_roots: &HashMap<H256, H256>,
    escalated_set: &HashSet<H256>,
) -> Vec<Vec<(H256, H256)>> {
    let active_slots = resolved_group.iter().filter(|v| !v.is_empty()).count();
    if active_slots == 0 || remaining_slots == 0 {
        return Vec::new();
    }
    let per_slot_cap = remaining_slots
        .saturating_mul(4)
        .checked_div(active_slots)
        .unwrap_or(16)
        .clamp(16, 128);
    let mut slot_batches = Vec::with_capacity(resolved_group.len());
    for slot_vec in resolved_group.iter_mut() {
        let mut batch = Vec::with_capacity(per_slot_cap.min(slot_vec.len()));
        while batch.len() < per_slot_cap {
            let Some((account_hash, storage_root)) = slot_vec.pop() else {
                break;
            };
            if !storage_accounts.healed_accounts.contains(&account_hash)
                || target_roots.contains_key(&account_hash)
                || escalated_set.contains(&account_hash)
            {
                continue;
            }
            batch.push((account_hash, storage_root));
        }
        slot_batches.push(batch);
    }
    slot_batches
}

/// Estimated memory (bytes) that the `FlatStorageHashIndex` structures of the wave in progress and of the
/// prefetched one can take, those under construction included. Each of these is counted with
/// `WORST_CASE_SINGLE_STORAGE_INDEX_BYTES` (a dense depth-4 index has ~28.6 MiB with its fixed 16.5 KiB dirty
/// bitsets), so this also sets how many contracts are indexed at the same time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HealIndexMemory {
    foreground: usize,
    prefetch: usize,
}

impl HealIndexMemory {
    /// Enough for four contracts at a time, and two of the next wave.
    const MIN_BYTES: usize = 256 * 1024 * 1024;
    /// Enough for one contract of each of the 16 shards, and of the 8 that the next wave has with
    /// the usual 16 threads, with room for finished ones.
    const MAX_BYTES: usize = 1_536 * 1024 * 1024;

    /// A 64th of the memory, within the limits, in the proportion 5 to 3.
    fn for_limit(memory_limit: Option<usize>) -> Self {
        let total = (memory_limit.unwrap_or(0) / 64).clamp(Self::MIN_BYTES, Self::MAX_BYTES);
        let prefetch = (total / 8).saturating_mul(3);
        Self {
            foreground: total.saturating_sub(prefetch),
            prefetch,
        }
    }

    fn of_host() -> Self {
        static MEMORY: std::sync::OnceLock<HealIndexMemory> = std::sync::OnceLock::new();
        *MEMORY.get_or_init(|| {
            Self::for_limit(ethrex_storage::host_memory_info().effective_limit_bytes)
        })
    }
}

const WORST_CASE_SINGLE_STORAGE_INDEX_BYTES: usize = 32 * 1024 * 1024;

/// Compute `(outer_wave_width, heavy_nibble_budget)` for storage-healing index prep.
///
/// During `use_parallel_heavy` (draining mega-contracts such as USDT/USDC that previously exceeded
/// the short prep budget), serialize the outer shard loop to `outer_wave_width = 1` so EVERY heavy
/// contract gets the full `min(cpus, avail_cache_slots, 16)` parallel nibble fan-out inside
/// `build_storage_hash_index_parallel`, rather than dividing `cpus / active_shards` down to `1`
/// and stranding a single 50M-slot contract on 1 CPU core for 2+ minutes!
///
/// During regular prep, cap `outer_wave_width` by `remaining_budget_bytes / 32 MiB` so concurrent
/// in-flight index construction can never overshoot the aggregate byte ceiling even if every
/// active worker constructs a full 65,536-bucket dense index simultaneously.
#[inline]
fn storage_prep_wave_plan(
    use_parallel_heavy: bool,
    tight_fd_mode: bool,
    wave_width: usize,
    cpus: usize,
    avail_cache_slots: usize,
    remaining_budget_bytes: usize,
) -> (usize, usize) {
    if use_parallel_heavy && !tight_fd_mode {
        let nibble_budget = cpus.min(avail_cache_slots).clamp(1, 16);
        (1, nibble_budget)
    } else {
        // Reserve one full slot of slack (`saturating_sub(1)`) when > 1 slot fits so tiny
        // retained contracts from active workers don't collide against zero-slack pre-build
        // reservations and prematurely abort the wave.
        let budget_width = remaining_budget_bytes
            .checked_div(WORST_CASE_SINGLE_STORAGE_INDEX_BYTES)
            .unwrap_or(1)
            .saturating_sub(1)
            .max(1);
        (wave_width.min(budget_width).max(1), 1)
    }
}

/// How many shards the preparation of a wave works on at the same time. That of the next one leaves half of
/// the `threads` free. The answers for the wave in progress are decoded and applied on them as well, and
/// must not wait for the scan of a large contract.
fn storage_prep_width(
    concurrency: usize,
    cache_slots: usize,
    is_prefetch: bool,
    threads: usize,
) -> usize {
    let width = concurrency.min(cache_slots);
    let width = if is_prefetch {
        width.min(threads / 2)
    } else {
        width
    };
    width.max(1)
}

#[allow(clippy::too_many_arguments)]
fn run_storage_prep_batch_blocking(
    st: &SnapFlatStaging,
    slot_batches: Vec<Vec<(H256, H256)>>,
    mut caches_in: Vec<StorageShardReaderCache>,
    remaining_slots: usize,
    remaining_index_bytes: usize,
    slot_rotation: usize,
    staleness_timestamp: u64,
    prep_deadline: Option<Instant>,
    has_ready: Arc<AtomicBool>,
    ready_counter: Option<Arc<AtomicUsize>>,
    cancel_flag: Option<Arc<AtomicBool>>,
    max_cache_slots: usize,
) -> Result<StoragePrepBatchOutput, SyncError> {
    let slot_count = slot_batches.len();
    caches_in.resize_with(slot_count, StorageShardReaderCache::new);
    let ready_total = ready_counter.unwrap_or_else(|| Arc::new(AtomicUsize::new(0)));
    let ready_bytes = AtomicUsize::new(0);
    let rejected_slot = AtomicUsize::new(usize::MAX);
    let stale_flag = AtomicBool::new(false);
    let budget_flag = AtomicBool::new(false);

    type SlotPrepRes = (
        usize,
        Vec<StoragePrepAction>,
        Vec<(H256, H256)>,
        Vec<(H256, H256)>,
        StorageShardReaderCache,
    );
    let use_parallel_heavy = prep_deadline.is_none() && cancel_flag.is_none();
    let total_cache_slots = healing_reader_cache_total_slots(st).min(max_cache_slots);
    let tight_fd_mode = total_cache_slots == 0;
    let wave_width = if tight_fd_mode {
        1
    } else {
        storage_prep_width(
            compute_storage_prep_concurrency(st),
            total_cache_slots,
            cancel_flag.is_some(),
            rayon::current_num_threads(),
        )
    };
    let non_empty_slots = slot_batches.iter().filter(|b| !b.is_empty()).count();
    let retain_caches = !use_parallel_heavy
        && !tight_fd_mode
        && non_empty_slots <= wave_width
        && can_pipeline_storage_prefetch(st, non_empty_slots);
    type PairedPrepSlot = (usize, Vec<(H256, H256)>, StorageShardReaderCache);
    let mut paired_slots: Vec<PairedPrepSlot> = slot_batches
        .into_iter()
        .zip(caches_in)
        .enumerate()
        .map(|(slot, (cands, mut cache))| {
            if !retain_caches || cands.is_empty() {
                // Drop any previously retained cached FDs before running headroom-bounded waves or
                // parallel heavy nibble hashing so no hidden slot holds FDs outside the budget.
                cache.clear();
            }
            (slot, cands, cache)
        })
        .collect();
    if !paired_slots.is_empty() {
        let rot = slot_rotation.checked_rem(paired_slots.len()).unwrap_or(0);
        paired_slots.rotate_left(rot);
    }
    let mut slot_res: Vec<Result<SlotPrepRes, SyncError>> = Vec::with_capacity(slot_count);
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let peak_runs = st.max_shard_runs().max(PEAK_HEALING_RUNS_PER_SHARD);
    while !paired_slots.is_empty() {
        // Stop launching further waves immediately once byte/prep budget or staleness has tripped
        // (prevents hashing additional mega-contracts only to reject and re-queue them).
        if budget_flag.load(Ordering::Acquire)
            || stale_flag.load(Ordering::Acquire)
            || cancel_flag
                .as_deref()
                .is_some_and(|c| c.load(Ordering::Acquire))
            || ready_total.load(Ordering::Acquire) >= remaining_slots
            || (has_ready.load(Ordering::Acquire)
                && ready_bytes.load(Ordering::Acquire) >= remaining_index_bytes)
        {
            for (slot, cands, mut stor_cache) in paired_slots.drain(..) {
                if !retain_caches {
                    stor_cache.clear();
                }
                slot_res.push(Ok((slot, Vec::new(), cands, Vec::new(), stor_cache)));
            }
            break;
        }
        let free_cache_slots = st
            .live_available_fd_headroom()
            .checked_div(peak_runs)
            .unwrap_or(0);
        let avail_cache_slots = total_cache_slots.min(free_cache_slots);
        let remaining_budget_now =
            remaining_index_bytes.saturating_sub(ready_bytes.load(Ordering::Acquire));
        let (outer_wave_width, heavy_nibble_budget) = storage_prep_wave_plan(
            use_parallel_heavy,
            tight_fd_mode,
            wave_width,
            cpus,
            avail_cache_slots,
            remaining_budget_now,
        );
        let take = paired_slots.len().min(outer_wave_width);
        let chunk: Vec<_> = paired_slots.drain(..take).collect();
        let chunk_res: Vec<Result<SlotPrepRes, SyncError>> = chunk
            .into_par_iter()
            .map(
                |(slot, cands, mut stor_cache)| -> Result<SlotPrepRes, SyncError> {
                    if cands.is_empty() {
                        if !retain_caches {
                            stor_cache.clear();
                        }
                        return Ok((slot, Vec::new(), Vec::new(), Vec::new(), stor_cache));
                    }
                    let mut actions = Vec::new();
                    let mut unprocessed = Vec::new();
                    let mut deferred_heavy = Vec::new();
                    let mut idx_iter = cands.into_iter();
                    while let Some((account_hash, storage_root)) = idx_iter.next() {
                        let ready_now = ready_total.load(Ordering::Acquire);
                        if ready_now >= remaining_slots
                            || budget_flag.load(Ordering::Acquire)
                            || (has_ready.load(Ordering::Acquire)
                                && ready_bytes.load(Ordering::Acquire) >= remaining_index_bytes)
                        {
                            unprocessed.push((account_hash, storage_root));
                            unprocessed.extend(idx_iter);
                            break;
                        }
                        if cancel_flag
                            .as_deref()
                            .is_some_and(|c| c.load(Ordering::Acquire))
                        {
                            budget_flag.store(true, Ordering::Release);
                            unprocessed.push((account_hash, storage_root));
                            unprocessed.extend(idx_iter);
                            break;
                        }
                        if let Some(deadline) = prep_deadline
                            && has_ready.load(Ordering::Acquire)
                            && Instant::now() >= deadline
                        {
                            budget_flag.store(true, Ordering::Release);
                            unprocessed.push((account_hash, storage_root));
                            unprocessed.extend(idx_iter);
                            break;
                        }
                        if stale_flag.load(Ordering::Acquire)
                            || current_unix_time() > staleness_timestamp
                        {
                            stale_flag.store(true, Ordering::Release);
                            unprocessed.push((account_hash, storage_root));
                            unprocessed.extend(idx_iter);
                            break;
                        }

                        // Atomically reserve worst-case construction bytes BEFORE building the
                        // index so concurrent builders + retained indexes can NEVER exceed
                        // `remaining_index_bytes` even if every worker builds a dense index.
                        let Some(build_guard) = BuildBytesReservation::try_acquire(
                            &ready_bytes,
                            &has_ready,
                            remaining_index_bytes,
                        ) else {
                            budget_flag.store(true, Ordering::Release);
                            let _ = rejected_slot.compare_exchange(
                                usize::MAX,
                                slot,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                            unprocessed.push((account_hash, storage_root));
                            unprocessed.extend(idx_iter);
                            break;
                        };

                        let build_outcome = if use_parallel_heavy && heavy_nibble_budget >= 2 {
                            stor_cache.clear();
                            st.build_storage_hash_index_parallel(
                                account_hash,
                                STORAGE_HASH_CACHE_DEPTH,
                                staleness_timestamp,
                                heavy_nibble_budget,
                            )?
                        } else {
                            if tight_fd_mode {
                                stor_cache.clear();
                                ensure_shard_fits_reader_cache_fd_budget(
                                    st,
                                    shard_for_account(account_hash),
                                )?;
                            }
                            let build_deadline = prep_deadline.map(|dl| (dl, has_ready.as_ref()));
                            st.build_storage_hash_index_until_cached(
                                &mut stor_cache,
                                account_hash,
                                STORAGE_HASH_CACHE_DEPTH,
                                staleness_timestamp,
                                build_deadline,
                                cancel_flag.as_deref(),
                            )?
                        };
                        match build_outcome {
                            StorageIndexBuildOutcome::Stale => {
                                drop(build_guard);
                                stale_flag.store(true, Ordering::Release);
                                unprocessed.push((account_hash, storage_root));
                                unprocessed.extend(idx_iter);
                                break;
                            }
                            StorageIndexBuildOutcome::PrepBudgetExceeded => {
                                drop(build_guard);
                                budget_flag.store(true, Ordering::Release);
                                // The wave in progress was faster, which says nothing about the size.
                                let cancelled = cancel_flag
                                    .as_deref()
                                    .is_some_and(|c| c.load(Ordering::Acquire))
                                    && prep_deadline.is_none_or(|at| Instant::now() < at);
                                if cancelled {
                                    unprocessed.push((account_hash, storage_root));
                                } else {
                                    deferred_heavy.push((account_hash, storage_root));
                                }
                                unprocessed.extend(idx_iter);
                                break;
                            }
                            StorageIndexBuildOutcome::Ready(local_root, idx) => {
                                if local_root == storage_root {
                                    drop(idx);
                                    drop(build_guard);
                                    actions.push(StoragePrepAction::VerifiedComputed(
                                        account_hash,
                                        storage_root,
                                    ));
                                    continue;
                                }
                                let reserved = ready_total
                                    .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                                        (cur < remaining_slots).then_some(cur.saturating_add(1))
                                    })
                                    .is_ok();
                                if !reserved {
                                    drop(idx);
                                    drop(build_guard);
                                    unprocessed.push((account_hash, storage_root));
                                    unprocessed.extend(idx_iter);
                                    break;
                                }
                                let idx_bytes = idx.approx_memory_bytes();
                                build_guard.commit(idx_bytes);
                                has_ready.store(true, Ordering::Release);
                                actions.push(StoragePrepAction::NeedsHeal {
                                    account_hash,
                                    storage_root,
                                    hash_index: idx,
                                });
                            }
                        }
                    }
                    if !retain_caches {
                        stor_cache.clear();
                    }
                    Ok((slot, actions, unprocessed, deferred_heavy, stor_cache))
                },
            )
            .collect();
        slot_res.extend(chunk_res);
    }

    let mut all_actions = Vec::new();
    let mut all_unprocessed: Vec<(usize, Vec<(H256, H256)>)> = Vec::new();
    let mut all_deferred_heavy: Vec<(usize, Vec<(H256, H256)>)> = Vec::new();
    let mut stor_caches: Vec<StorageShardReaderCache> = (0..slot_count)
        .map(|_| StorageShardReaderCache::new())
        .collect();
    for res in slot_res {
        let (slot, actions, unprocessed, deferred_heavy, cache) = res?;
        all_actions.extend(actions);
        if !unprocessed.is_empty() {
            all_unprocessed.push((slot, unprocessed));
        }
        if !deferred_heavy.is_empty() {
            all_deferred_heavy.push((slot, deferred_heavy));
        }
        if let Some(slot_cache) = stor_caches.get_mut(slot) {
            *slot_cache = cache;
        }
    }

    let first_rejected = rejected_slot.load(Ordering::Acquire);
    Ok(StoragePrepBatchOutput {
        actions: all_actions,
        unprocessed: all_unprocessed,
        deferred_heavy: all_deferred_heavy,
        stor_caches,
        stale: stale_flag.load(Ordering::Acquire),
        prep_budget_hit: budget_flag.load(Ordering::Acquire),
        rejected_slot: (first_rejected != usize::MAX).then_some(first_rejected),
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_storage_prep_output(
    prep_out: StoragePrepBatchOutput,
    resolved_group: &mut [Vec<(H256, H256)>],
    deferred_heavy_group: &mut Vec<Vec<(H256, H256)>>,
    group_stor_caches: &mut Vec<StorageShardReaderCache>,
    storage_accounts: &mut AccountStorageRoots,
    timings: &mut FlatHealingTimings,
    target_roots: &mut HashMap<H256, H256>,
    hash_indices: &mut HashMap<H256, FlatStorageHashIndex>,
    pending_per_account: &mut HashMap<H256, usize>,
    download_queue: &mut BinaryHeap<DepthOrderedStorageReq>,
) -> (bool, bool) {
    *group_stor_caches = prep_out.stor_caches;
    if deferred_heavy_group.len() < resolved_group.len() {
        deferred_heavy_group.resize_with(resolved_group.len(), Vec::new);
    }
    for (slot, unprocessed) in prep_out.unprocessed {
        if let Some(dest) = resolved_group.get_mut(slot) {
            for pair in unprocessed.into_iter().rev() {
                dest.push(pair);
            }
        }
    }
    for (slot, deferred) in prep_out.deferred_heavy {
        if let Some(dest) = deferred_heavy_group.get_mut(slot) {
            dest.extend(deferred);
        }
    }
    for action in prep_out.actions {
        match action {
            StoragePrepAction::RemoveMissingOrEmpty(account_hash) => {
                storage_accounts.healed_accounts.remove(&account_hash);
                storage_accounts.retire_terminal_account_flags(&account_hash);
                storage_accounts
                    .verified_storage_roots
                    .remove(&account_hash);
            }
            StoragePrepAction::VerifiedReuse(account_hash) => {
                storage_accounts.record_reused_storage();
                timings.storage_accounts_reused = timings.storage_accounts_reused.saturating_add(1);
                storage_accounts.healed_accounts.remove(&account_hash);
            }
            StoragePrepAction::VerifiedComputed(account_hash, storage_root) => {
                storage_accounts.record_verified_storage_root(account_hash, storage_root);
                storage_accounts.healed_accounts.remove(&account_hash);
            }
            StoragePrepAction::NeedsHeal {
                account_hash,
                storage_root,
                hash_index,
            } => {
                target_roots.insert(account_hash, storage_root);
                hash_indices.insert(account_hash, hash_index);
                pending_per_account.insert(account_hash, 1);
                download_queue.push(DepthOrderedStorageReq(StorageHealRequest {
                    account_hash,
                    acc_path: Nibbles::from_bytes(&account_hash.0),
                    storage_path: Nibbles::default(),
                    hash: storage_root,
                }));
            }
        }
    }
    (prep_out.stale, prep_out.prep_budget_hit)
}

/// Heal flat storage tries for all contracts in `storage_accounts.healed_accounts`.
///
/// Contracts whose staged flat slots already hash to their healed `storage_root`
/// (or are already recorded in `verified_storage_roots` with the same root) are
/// skipped with zero P2P requests. Wave index prep runs dynamically across up to
/// `min(available_parallelism, 16)` shards (bounded strictly to `<= 512` open FDs via
/// [`compute_storage_prep_concurrency`]) AND pipelines the next wave's index preparation
/// concurrently while the current wave awaits `GetTrieNodes` network replies.
/// Any partially-downloaded mega-contract exceeding the `GetTrieNodes` fanout or leaf threshold
/// (and not in `no_escalate`) is evicted immediately into
/// `storage_accounts.incomplete_bulk_accounts` for fast bulk `GetStorageRanges` redownload.
#[allow(clippy::too_many_arguments)]
pub async fn heal_flat_storage(
    state_root: H256,
    staging: &Arc<SnapFlatStaging>,
    storage_accounts: &mut AccountStorageRoots,
    no_escalate: &HashSet<H256>,
    start_group: &mut usize,
    peers: &mut PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    timings: &mut FlatHealingTimings,
) -> Result<FlatStorageHealOutcome, SyncError> {
    let pass_start = Instant::now();
    METRICS.current_step.set(CurrentStepValue::HealingStorage);

    if storage_accounts.healed_accounts.is_empty() {
        storage_accounts
            .verified_storage_roots
            .check_healthy()
            .map_err(|e| SyncError::FileSystem(format!("verified storage roots I/O error: {e}")))?;
        timings.healing_ms = timings
            .healing_ms
            .saturating_add(duration_ms(pass_start.elapsed()));
        return Ok(FlatStorageHealOutcome::Complete);
    }

    let index_memory = HealIndexMemory::of_host();
    let prep_concurrency = compute_storage_prep_concurrency(staging);
    let group_count = SHARD_COUNT.div_ceil(prep_concurrency);
    let mut any_mismatched = false;
    let mut escalated_this_pass: Vec<H256> = Vec::new();
    let mut escalated_set: HashSet<H256> = HashSet::new();
    // Partition candidate worklist by shard (each sorted descending so popping visits ascending
    // keys within each shard). Process `prep_concurrency`-shard groups at a time so each group
    // resolves accounts ONCE (dropping `AccountShardReaderCache` before opening storage readers)
    // and reuses warm persistent `StorageShardReaderCache`s across waves while pipelining the
    // next wave's index prep concurrently during network healing.
    let mut pending_by_shard: [Vec<H256>; SHARD_COUNT] = Default::default();
    let mut resolved_group: Vec<Vec<(H256, H256)>> = Vec::new();
    let mut deferred_heavy_group: Vec<Vec<(H256, H256)>> = Vec::new();
    let mut draining_deferred_heavy = false;
    let mut group_stor_caches: Vec<StorageShardReaderCache> = Vec::new();
    let mut prefetched_next_wave: Option<StoragePrepBatchOutput> = None;
    let mut wave_rotation: usize = 0;

    while storage_accounts.healed_accounts.len() > escalated_set.len() {
        if current_unix_time() > staleness_timestamp {
            timings.healing_ms = timings
                .healing_ms
                .saturating_add(duration_ms(pass_start.elapsed()));
            return Ok(FlatStorageHealOutcome::Stale {
                escalated: escalated_this_pass,
            });
        }

        let mut download_queue: BinaryHeap<DepthOrderedStorageReq> = BinaryHeap::new();
        let mut target_roots: HashMap<H256, H256> = HashMap::new();
        let mut hash_indices: HashMap<H256, FlatStorageHashIndex> = HashMap::new();
        let mut pending_per_account: HashMap<H256, usize> = HashMap::new();
        let mut stale_during_prep = false;

        // First consume any next-wave batch pre-built concurrently during the previous wave!
        if let Some(prep_out) = prefetched_next_wave.take() {
            if let Some(slot) = prep_out.rejected_slot {
                wave_rotation = slot;
            }
            let (stale, _budget_hit) = apply_storage_prep_output(
                prep_out,
                &mut resolved_group,
                &mut deferred_heavy_group,
                &mut group_stor_caches,
                storage_accounts,
                timings,
                &mut target_roots,
                &mut hash_indices,
                &mut pending_per_account,
                &mut download_queue,
            );
            stale_during_prep = stale;
        }

        // Run synchronous prep on the first wave, on group transitions, or to top up a tiny
        // prefetched wave (`< STORAGE_HEAL_MIN_WAVE_TARGET`) so network peers stay saturated.
        if !stale_during_prep && target_roots.len() < STORAGE_HEAL_MIN_WAVE_TARGET {
            let verify_t0 = Instant::now();
            let prep_budget = if target_roots.is_empty() {
                STORAGE_HEAL_PREP_BUDGET
            } else {
                STORAGE_HEAL_TOPUP_BUDGET
            };
            while target_roots.len() < STORAGE_HEAL_WAVE_SIZE {
                if !target_roots.is_empty() && verify_t0.elapsed() >= prep_budget {
                    break;
                }
                if current_unix_time() > staleness_timestamp {
                    stale_during_prep = true;
                    break;
                }

                // If the active shard group's fast queue is drained, either drain its deferred
                // heavy contracts (only when `target_roots` is empty so they finish in one
                // uninterrupted pass instead of thrashing!) or pick the next non-empty shard group.
                if resolved_group.iter().all(Vec::is_empty) {
                    if deferred_heavy_group.iter().any(|v| !v.is_empty()) {
                        if !target_roots.is_empty() {
                            break;
                        }
                        std::mem::swap(&mut resolved_group, &mut deferred_heavy_group);
                        for slot_vec in &mut resolved_group {
                            slot_vec.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
                        }
                        draining_deferred_heavy = true;
                        continue;
                    }
                    draining_deferred_heavy = false;
                    deferred_heavy_group.clear();
                    group_stor_caches.clear();
                    if pending_by_shard.iter().all(Vec::is_empty) {
                        for (idx, &acct) in storage_accounts.healed_accounts.iter().enumerate() {
                            if idx > 0 && idx.is_multiple_of(ASYNC_YIELD_CADENCE) {
                                tokio::task::yield_now().await;
                            }
                            if !target_roots.contains_key(&acct)
                                && !escalated_set.contains(&acct)
                                && let Some(bucket) =
                                    pending_by_shard.get_mut(shard_for_account(acct))
                            {
                                bucket.push(acct);
                            }
                        }
                        for shard_vec in &mut pending_by_shard {
                            shard_vec.sort_unstable_by(|a, b| b.cmp(a));
                        }
                        if pending_by_shard.iter().all(Vec::is_empty) {
                            break;
                        }
                    }

                    // Bound account resolution per shard so a huge shard group resolves in ~50ms
                    // and immediately dispatches healing waves instead of starving across pivots.
                    const RESOLVE_BATCH_PER_SHARD: usize = 2_048;
                    let mut picked_group = None;
                    for offset in 0..group_count {
                        let g = start_group
                            .saturating_add(offset)
                            .checked_rem(group_count)
                            .unwrap_or(0);
                        let base = g.saturating_mul(prep_concurrency);
                        let end = base.saturating_add(prep_concurrency).min(SHARD_COUNT);
                        if pending_by_shard
                            .get(base..end)
                            .is_some_and(|slice| slice.iter().any(|v| !v.is_empty()))
                        {
                            picked_group = Some(g);
                            *start_group =
                                g.saturating_add(1).checked_rem(group_count).unwrap_or(0);
                            break;
                        }
                    }
                    let Some(g) = picked_group else {
                        break;
                    };
                    let base = g.saturating_mul(prep_concurrency);
                    let group_len = SHARD_COUNT.saturating_sub(base).min(prep_concurrency);
                    type RawSlotBatch = Vec<(H256, Option<H256>)>;
                    let mut raw_group: Vec<RawSlotBatch> = Vec::with_capacity(group_len);
                    for slot in 0..group_len {
                        let shard = base.saturating_add(slot);
                        let Some(shard_vec) = pending_by_shard.get_mut(shard) else {
                            raw_group.push(Vec::new());
                            continue;
                        };
                        // Drain up to `RESOLVE_BATCH_PER_SHARD` in strictly ascending order (pop
                        // from descending vec) and batch-lookup verified roots once per shard (P2-4).
                        let cap = shard_vec.len().min(RESOLVE_BATCH_PER_SHARD);
                        let mut cand_keys = Vec::with_capacity(cap);
                        while cand_keys.len() < RESOLVE_BATCH_PER_SHARD {
                            let Some(account_hash) = shard_vec.pop() else {
                                break;
                            };
                            if !storage_accounts.healed_accounts.contains(&account_hash)
                                || target_roots.contains_key(&account_hash)
                                || escalated_set.contains(&account_hash)
                            {
                                continue;
                            }
                            cand_keys.push(account_hash);
                        }
                        let cands = if cand_keys.is_empty() {
                            Vec::new()
                        } else {
                            let verified_roots = storage_accounts
                                .verified_storage_roots
                                .try_lookup_sorted_shard_keys(shard, &cand_keys)
                                .map_err(|e| {
                                    SyncError::FileSystem(format!(
                                        "verified roots shard {shard} lookup: {e}"
                                    ))
                                })?;
                            cand_keys.into_iter().zip(verified_roots).collect()
                        };
                        raw_group.push(cands);
                    }

                    if raw_group.iter().all(Vec::is_empty) {
                        continue;
                    }

                    let resolve_out = staging
                        .spawn_blocking_guarded(
                            move |st| -> Result<GroupAccountResolveOutput, SyncError> {
                                let stale_flag = AtomicBool::new(false);
                                type SlotResolveRes = (
                                    Vec<StoragePrepAction>,
                                    Vec<(H256, H256)>,
                                    StorageShardReaderCache,
                                );
                                let group_len = raw_group.len();
                                let wave_width = compute_storage_prep_concurrency(st);
                                let retain_caches = group_len <= wave_width
                                    && can_pipeline_storage_prefetch(st, group_len);
                                let mut pending_group = raw_group;
                                let mut slot_results: Vec<Result<SlotResolveRes, SyncError>> =
                                    Vec::with_capacity(group_len);
                                while !pending_group.is_empty() {
                                    let take = pending_group.len().min(wave_width);
                                    let chunk: Vec<_> = pending_group.drain(..take).collect();
                                    let chunk_res: Vec<Result<SlotResolveRes, SyncError>> = chunk
                                        .into_par_iter()
                                        .map(|cands| -> Result<SlotResolveRes, SyncError> {
                                            if cands.is_empty() {
                                                return Ok((
                                                    Vec::new(),
                                                    Vec::new(),
                                                    StorageShardReaderCache::new(),
                                                ));
                                            }
                                            let mut actions = Vec::new();
                                            let mut empty_or_missing_check = Vec::new();
                                            let mut to_index = Vec::new();

                                            // Phase A: Account lookups only (`AccountShardReaderCache` dropped before Phase B).
                                            {
                                                let mut acct_cache = AccountShardReaderCache::new();
                                                for (i, (account_hash, verified_root)) in
                                                    cands.into_iter().enumerate()
                                                {
                                                    if i > 0
                                                        && i.is_multiple_of(256)
                                                        && (stale_flag.load(Ordering::Acquire)
                                                            || current_unix_time()
                                                                > staleness_timestamp)
                                                    {
                                                        stale_flag.store(true, Ordering::Release);
                                                        break;
                                                    }
                                                    let Some(account) = st.get_account_cached(
                                                        &mut acct_cache,
                                                        account_hash,
                                                    )?
                                                    else {
                                                        empty_or_missing_check.push(account_hash);
                                                        continue;
                                                    };
                                                    if account.storage_root == *EMPTY_TRIE_HASH {
                                                        empty_or_missing_check.push(account_hash);
                                                        continue;
                                                    }
                                                    if verified_root == Some(account.storage_root) {
                                                        actions.push(
                                                            StoragePrepAction::VerifiedReuse(
                                                                account_hash,
                                                            ),
                                                        );
                                                        continue;
                                                    }
                                                    to_index
                                                        .push((account_hash, account.storage_root));
                                                }
                                            }

                                            // Open this shard's persistent `StorageShardReaderCache` and
                                            // clean any stale slots on missing/EOA accounts.
                                            let mut stor_cache = StorageShardReaderCache::new();
                                            if !stale_flag.load(Ordering::Acquire) {
                                                for (i, account_hash) in
                                                    empty_or_missing_check.into_iter().enumerate()
                                                {
                                                    if i > 0
                                                        && i.is_multiple_of(256)
                                                        && (stale_flag.load(Ordering::Acquire)
                                                            || current_unix_time()
                                                                > staleness_timestamp)
                                                    {
                                                        stale_flag.store(true, Ordering::Release);
                                                        break;
                                                    }
                                                    if st.account_has_any_storage_cached(
                                                        &mut stor_cache,
                                                        account_hash,
                                                    )? {
                                                        st.delete_slot_range_cached(
                                                            &mut stor_cache,
                                                            account_hash,
                                                            H256::zero(),
                                                            H256::repeat_byte(0xff),
                                                            None,
                                                        )?;
                                                    }
                                                    actions.push(
                                                        StoragePrepAction::RemoveMissingOrEmpty(
                                                            account_hash,
                                                        ),
                                                    );
                                                }
                                            }
                                            if !retain_caches {
                                                stor_cache.clear();
                                            }
                                            // Reverse so `.pop()` visits in strictly ascending key order!
                                            to_index.reverse();
                                            Ok((actions, to_index, stor_cache))
                                        })
                                        .collect();
                                    slot_results.extend(chunk_res);
                                }

                                let mut all_actions = Vec::new();
                                let mut resolved = Vec::with_capacity(slot_results.len());
                                let mut stor_caches = Vec::with_capacity(slot_results.len());
                                for res in slot_results {
                                    let (actions, to_index, cache) = res?;
                                    all_actions.extend(actions);
                                    resolved.push(to_index);
                                    stor_caches.push(cache);
                                }
                                Ok(GroupAccountResolveOutput {
                                    actions: all_actions,
                                    resolved,
                                    stor_caches,
                                    stale: stale_flag.load(Ordering::Acquire),
                                })
                            },
                        )
                        .await?;

                    for action in resolve_out.actions {
                        match action {
                            StoragePrepAction::RemoveMissingOrEmpty(account_hash) => {
                                storage_accounts.healed_accounts.remove(&account_hash);
                                storage_accounts.retire_terminal_account_flags(&account_hash);
                                storage_accounts
                                    .verified_storage_roots
                                    .remove(&account_hash);
                            }
                            StoragePrepAction::VerifiedReuse(account_hash) => {
                                storage_accounts.record_reused_storage();
                                timings.storage_accounts_reused =
                                    timings.storage_accounts_reused.saturating_add(1);
                                storage_accounts.healed_accounts.remove(&account_hash);
                            }
                            StoragePrepAction::VerifiedComputed(account_hash, storage_root) => {
                                storage_accounts
                                    .record_verified_storage_root(account_hash, storage_root);
                                storage_accounts.healed_accounts.remove(&account_hash);
                            }
                            StoragePrepAction::NeedsHeal { .. } => {}
                        }
                    }
                    if resolve_out.stale {
                        stale_during_prep = true;
                        break;
                    }
                    resolved_group = resolve_out.resolved;
                    deferred_heavy_group = vec![Vec::new(); resolved_group.len()];
                    group_stor_caches = resolve_out.stor_caches;
                    if resolved_group.iter().all(Vec::is_empty) {
                        continue;
                    }
                }

                let remaining_slots = STORAGE_HEAL_WAVE_SIZE.saturating_sub(target_roots.len());
                let fg_used_bytes: usize = hash_indices
                    .values()
                    .map(FlatStorageHashIndex::approx_memory_bytes)
                    .fold(0usize, usize::saturating_add);
                let remaining_fg_index_bytes =
                    index_memory.foreground.saturating_sub(fg_used_bytes);
                if !target_roots.is_empty() && remaining_fg_index_bytes == 0 {
                    break;
                }
                let slot_batches = if draining_deferred_heavy {
                    // Drain deferred heavy contracts at 1 per active shard with no prep deadline
                    // so every selected heavy contract finishes in a single uninterrupted pass
                    // (bounded only by pivot staleness).
                    let mut batches = Vec::with_capacity(resolved_group.len());
                    for slot_vec in &mut resolved_group {
                        let mut one = Vec::with_capacity(1);
                        while let Some((account_hash, storage_root)) = slot_vec.pop() {
                            if !storage_accounts.healed_accounts.contains(&account_hash)
                                || target_roots.contains_key(&account_hash)
                                || escalated_set.contains(&account_hash)
                            {
                                continue;
                            }
                            one.push((account_hash, storage_root));
                            break;
                        }
                        batches.push(one);
                    }
                    batches
                } else {
                    pop_storage_prep_slot_batches(
                        &mut resolved_group,
                        remaining_slots,
                        storage_accounts,
                        &target_roots,
                        &escalated_set,
                    )
                };
                if slot_batches.iter().all(Vec::is_empty) {
                    continue;
                }

                let has_ready = Arc::new(AtomicBool::new(!target_roots.is_empty()));
                let prep_deadline = (!draining_deferred_heavy)
                    .then(|| verify_t0.checked_add(prep_budget))
                    .flatten();
                let caches_in = std::mem::take(&mut group_stor_caches);
                let total_prep_slots = healing_reader_cache_total_slots(staging);
                let prep_rotation = wave_rotation;
                wave_rotation = wave_rotation.wrapping_add(1);
                let prep_out = staging
                    .spawn_blocking_guarded(move |st| {
                        run_storage_prep_batch_blocking(
                            st,
                            slot_batches,
                            caches_in,
                            remaining_slots,
                            remaining_fg_index_bytes,
                            prep_rotation,
                            staleness_timestamp,
                            prep_deadline,
                            has_ready,
                            None,
                            None,
                            total_prep_slots,
                        )
                    })
                    .await?;

                if let Some(slot) = prep_out.rejected_slot {
                    wave_rotation = slot;
                }
                let (stale, budget_hit) = apply_storage_prep_output(
                    prep_out,
                    &mut resolved_group,
                    &mut deferred_heavy_group,
                    &mut group_stor_caches,
                    storage_accounts,
                    timings,
                    &mut target_roots,
                    &mut hash_indices,
                    &mut pending_per_account,
                    &mut download_queue,
                );
                if stale {
                    stale_during_prep = true;
                    break;
                }
                if budget_hit || (draining_deferred_heavy && !target_roots.is_empty()) {
                    break;
                }
            }
            let verify_elapsed = verify_t0.elapsed();
            timings.verify_cpu_ms = timings
                .verify_cpu_ms
                .saturating_add(duration_ms(verify_elapsed));
            SNAP_TELEMETRY.record_verify_cpu(verify_elapsed);
        }

        if stale_during_prep {
            timings.healing_ms = timings
                .healing_ms
                .saturating_add(duration_ms(pass_start.elapsed()));
            return Ok(FlatStorageHealOutcome::Stale {
                escalated: escalated_this_pass,
            });
        }

        if download_queue.is_empty() {
            continue;
        }
        any_mismatched = true;

        info!(
            wave_contracts = target_roots.len(),
            prep_concurrency,
            remaining_candidates = storage_accounts
                .healed_accounts
                .len()
                .saturating_sub(escalated_set.len()),
            escalated_pending_bulk = escalated_this_pass.len(),
            "Starting bounded flat storage healing wave against staged shards"
        );

        // Pipeline next wave's index preparation concurrently while this wave awaits `GetTrieNodes`
        // network replies! Candidates popped here are strictly disjoint from `target_roots`,
        // `SnapFlatStaging` keeps concurrent overlay flushes linearizable and protects reader open
        // FDs under `storage_shards[shard].read()`, and `partition_healing_cache_slots` shares ONE
        // aggregate reader-cache FD budget between background prefetch and foreground wave apply.
        let mut active_prefetch = None;
        let total_cache_slots = healing_reader_cache_total_slots(staging);
        let active_prefetch_shards = resolved_group.iter().filter(|v| !v.is_empty()).count();
        let (prefetch_slot_cap, mut foreground_cache_slots) = if !draining_deferred_heavy
            && current_unix_time() <= staleness_timestamp
            && active_prefetch_shards > 0
        {
            partition_healing_cache_slots(total_cache_slots, active_prefetch_shards)
        } else {
            (0, total_cache_slots.min(SHARD_COUNT))
        };
        if prefetch_slot_cap > 0
            && can_pipeline_storage_prefetch_with_foreground(
                staging,
                prefetch_slot_cap,
                foreground_cache_slots,
            )
        {
            let mut prefetch_batches = pop_storage_prep_slot_batches(
                &mut resolved_group,
                STORAGE_HEAL_WAVE_SIZE,
                storage_accounts,
                &target_roots,
                &escalated_set,
            );
            // Enforce `prefetch_slot_cap` strictly by returning any excess non-empty slots back
            // to `resolved_group` before spawning background prefetch.
            let mut kept_non_empty = 0usize;
            let total_slots = prefetch_batches.len();
            for offset in 0..total_slots {
                let slot = wave_rotation
                    .saturating_add(offset)
                    .checked_rem(total_slots)
                    .unwrap_or(0);
                if let Some(batch) = prefetch_batches.get_mut(slot)
                    && !batch.is_empty()
                {
                    if kept_non_empty < prefetch_slot_cap {
                        kept_non_empty = kept_non_empty.saturating_add(1);
                    } else if let Some(dest) = resolved_group.get_mut(slot) {
                        for pair in std::mem::take(batch).into_iter().rev() {
                            dest.push(pair);
                        }
                    }
                }
            }
            let non_empty_batches = kept_non_empty;
            let actual_fg_slots = total_cache_slots
                .saturating_sub(non_empty_batches)
                .clamp(1, SHARD_COUNT);
            if non_empty_batches > 0
                && can_pipeline_storage_prefetch_with_foreground(
                    staging,
                    non_empty_batches,
                    actual_fg_slots,
                )
            {
                foreground_cache_slots = actual_fg_slots;
                let mut caches_in = std::mem::take(&mut group_stor_caches);
                caches_in.resize_with(prefetch_batches.len(), StorageShardReaderCache::new);
                // Drop open FDs for any drained/excluded slot BEFORE launching concurrent wave + prefetch.
                for (cache, batch) in caches_in.iter_mut().zip(prefetch_batches.iter()) {
                    if batch.is_empty() {
                        *cache = StorageShardReaderCache::new();
                    }
                }
                let cancel_prefetch = Arc::new(AtomicBool::new(false));
                let has_ready_prefetch = Arc::new(AtomicBool::new(false));
                let ready_count_prefetch = Arc::new(AtomicUsize::new(0));
                let cancel_worker = Arc::clone(&cancel_prefetch);
                let has_ready_worker = Arc::clone(&has_ready_prefetch);
                let ready_count_worker = Arc::clone(&ready_count_prefetch);
                let prep_deadline = Instant::now().checked_add(STORAGE_HEAL_PREP_BUDGET);
                let prefetch_rotation = wave_rotation;
                wave_rotation = wave_rotation.wrapping_add(1);
                let handle = staging
                    .spawn_blocking_guarded_handle(move |st| {
                        run_storage_prep_batch_blocking(
                            st,
                            prefetch_batches,
                            caches_in,
                            STORAGE_HEAL_WAVE_SIZE,
                            index_memory.prefetch,
                            prefetch_rotation,
                            staleness_timestamp,
                            prep_deadline,
                            has_ready_worker,
                            Some(ready_count_worker),
                            Some(cancel_worker),
                            non_empty_batches,
                        )
                    })
                    .await;
                active_prefetch = Some((
                    CancelPrefetchOnDrop(cancel_prefetch),
                    ready_count_prefetch,
                    handle,
                ));
            } else {
                for (slot, batch) in prefetch_batches.into_iter().enumerate() {
                    if let Some(dest) = resolved_group.get_mut(slot) {
                        for pair in batch.into_iter().rev() {
                            dest.push(pair);
                        }
                    }
                }
                group_stor_caches.clear();
                foreground_cache_slots = total_cache_slots.min(SHARD_COUNT);
            }
        } else {
            group_stor_caches.clear();
            foreground_cache_slots = total_cache_slots.min(SHARD_COUNT);
        }

        let wave_res = heal_flat_storage_wave(
            state_root,
            staging,
            storage_accounts,
            no_escalate,
            peers,
            staleness_timestamp,
            global_leafs_healed,
            timings,
            &mut download_queue,
            &mut target_roots,
            &mut hash_indices,
            &mut pending_per_account,
            &mut escalated_this_pass,
            &mut escalated_set,
            foreground_cache_slots,
        )
        .await;

        // Always cooperatively cancel once the foreground wave finishes and deterministically
        // drain the background prefetch task BEFORE returning or advancing so zero blocking tasks
        // leak and foreground healing never stalls behind an unfinished prefetch mega-contract!
        if let Some((cancel_guard, _ready_count_prefetch, handle)) = active_prefetch.take() {
            cancel_guard.0.store(true, Ordering::Release);
            let await_t0 = Instant::now();
            let join_res = handle.await;
            drop(cancel_guard);
            let wait_elapsed = await_t0.elapsed();
            if matches!(wave_res, Ok(true)) {
                timings.verify_cpu_ms = timings
                    .verify_cpu_ms
                    .saturating_add(duration_ms(wait_elapsed));
                SNAP_TELEMETRY.record_verify_cpu(wait_elapsed);
            }
            match join_res {
                Ok(Ok(out)) => {
                    if matches!(wave_res, Ok(true))
                        && escalated_this_pass.len() < HEAVY_ESCALATION_EARLY_RETURN_BATCH
                    {
                        prefetched_next_wave = Some(out);
                    }
                }
                Ok(Err(err)) => {
                    if wave_res.is_ok() {
                        return Err(err);
                    }
                }
                Err(join_err) => {
                    if wave_res.is_ok() {
                        return Err(SyncError::JoinHandle(join_err));
                    }
                }
            }
        }

        let wave_done = wave_res?;

        if !wave_done {
            timings.healing_ms = timings
                .healing_ms
                .saturating_add(duration_ms(pass_start.elapsed()));
            return Ok(FlatStorageHealOutcome::Stale {
                escalated: escalated_this_pass,
            });
        }

        if escalated_this_pass.len() >= HEAVY_ESCALATION_EARLY_RETURN_BATCH {
            timings.healing_ms = timings
                .healing_ms
                .saturating_add(duration_ms(pass_start.elapsed()));
            return Ok(FlatStorageHealOutcome::EscalatedHeavy(escalated_this_pass));
        }
    }

    if !escalated_this_pass.is_empty() {
        timings.healing_ms = timings
            .healing_ms
            .saturating_add(duration_ms(pass_start.elapsed()));
        return Ok(FlatStorageHealOutcome::EscalatedHeavy(escalated_this_pass));
    }

    if !any_mismatched {
        debug!("Flat storage healing had zero mismatched contracts");
    }
    storage_accounts
        .verified_storage_roots
        .check_healthy()
        .map_err(|e| SyncError::FileSystem(format!("verified storage roots I/O error: {e}")))?;
    timings.healing_ms = timings
        .healing_ms
        .saturating_add(duration_ms(pass_start.elapsed()));
    Ok(FlatStorageHealOutcome::Complete)
}

struct StorageBatchApplyOutput {
    batch_valid: Vec<bool>,
    touched_indices: HashMap<H256, FlatStorageHashIndex>,
    /// Per processed request: `(account_hash, child_reqs_count)` for `pending_per_account`.
    processed_deltas: Vec<(H256, usize)>,
    /// Per-account leaf counts applied across this drained response batch (for heavy escalation).
    applied_per_account: HashMap<H256, u64>,
    child_reqs: Vec<StorageHealRequest>,
    applied_total: u64,
    verify_elapsed: Duration,
    write_elapsed: Duration,
}

#[allow(clippy::too_many_arguments)]
async fn heal_flat_storage_wave(
    state_root: H256,
    staging: &Arc<SnapFlatStaging>,
    storage_accounts: &mut AccountStorageRoots,
    no_escalate: &HashSet<H256>,
    peers: &mut PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    timings: &mut FlatHealingTimings,
    download_queue: &mut BinaryHeap<DepthOrderedStorageReq>,
    target_roots: &mut HashMap<H256, H256>,
    hash_indices: &mut HashMap<H256, FlatStorageHashIndex>,
    pending_per_account: &mut HashMap<H256, usize>,
    escalated_accounts: &mut Vec<H256>,
    escalated_set: &mut HashSet<H256>,
    foreground_cache_slots: usize,
) -> Result<bool, SyncError> {
    let mut inflight: HashMap<u64, InflightStorageReq> = HashMap::new();
    let mut requests_joinset: JoinSet<()> = JoinSet::new();
    let mut task_req_ids: HashMap<tokio::task::Id, u64> = HashMap::new();
    let (task_sender, mut task_receiver) = tokio::sync::mpsc::channel::<(
        Result<TrieNodes, RequestStorageTrieNodesError>,
        Duration,
    )>(1000);

    let mut leafs_per_account: HashMap<H256, u64> = HashMap::with_capacity(target_roots.len());
    let mut evicted_accounts: HashSet<H256> = HashSet::new();
    let mut last_update = Instant::now();
    async fn count_selectable_snap1_peers(peers: &PeerHandler) -> Option<usize> {
        let peer_list = peers.peer_table.get_peers_data().await.ok()?;
        let now = Instant::now();
        let eligible = peer_list
            .into_iter()
            .filter(|peer| {
                peer.connection.is_some()
                    && SNAP1_ONLY_CAPABILITIES
                        .iter()
                        .any(|cap| peer.negotiated_capabilities.contains(cap))
                    && peers
                        .snap_scheduler
                        .stats_for(peer.node.node_id())
                        .is_none_or(|s| !s.is_banned(now) && !s.is_in_cooldown(now))
            })
            .count();
        Some(eligible.max(1))
    }
    let mut cached_snap_peers = count_selectable_snap1_peers(peers).await.unwrap_or(1);
    let mut last_peer_count_poll = Instant::now();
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
            info!(
                inflight_requests = inflight.len(),
                download_queue_len = download_queue.len(),
                leafs_healed,
                global_leafs_healed = *global_leafs_healed,
                roots_healed,
                evicted_heavy = evicted_accounts.len(),
                "Flat Storage Healing progress",
            );
        }

        if target_roots.is_empty() {
            requests_joinset.abort_all();
            while requests_joinset.try_join_next().is_some() {}
            return Ok(true);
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

        if last_peer_count_poll.elapsed() >= Duration::from_secs(1) {
            if let Some(eligible) = count_selectable_snap1_peers(peers).await {
                cached_snap_peers = eligible;
            }
            last_peer_count_poll = Instant::now();
        }

        // Fill up to `STORAGE_HEAL_MAX_IN_FLIGHT` concurrent peers BEFORE waiting on `task_receiver`
        // (checking staleness before and after peer selection, and never sleeping when `!inflight.is_empty()`).
        while inflight.len() < STORAGE_HEAL_MAX_IN_FLIGHT && !download_queue.is_empty() {
            if current_unix_time() > staleness_timestamp {
                break;
            }
            let peer_opt = peers
                .select_snap_peer(&SNAP1_ONLY_CAPABILITIES)
                .await
                .unwrap_or(None);
            if current_unix_time() > staleness_timestamp {
                break;
            }
            let Some((peer_id, connection, permit, tuning, sched_guard)) = peer_opt else {
                if inflight.is_empty() {
                    if logged_no_peers == 0 {
                        trace!("No free peers in heal_flat_storage");
                        logged_no_peers = 500;
                    }
                    logged_no_peers = logged_no_peers.saturating_sub(1);
                    let wait_t0 = Instant::now();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    SNAP_TELEMETRY.record_wait_peer(wait_t0.elapsed());
                }
                break;
            };
            let batch_cap = storage_heal_batch_cap(
                download_queue.len(),
                inflight.len(),
                tuning.storage_batch_size,
                cached_snap_peers,
            );
            let mut chunk = Vec::with_capacity(batch_cap.min(download_queue.len()));
            while chunk.len() < batch_cap {
                let Some(DepthOrderedStorageReq(req)) = download_queue.pop() else {
                    break;
                };
                if !evicted_accounts.contains(&req.account_hash) {
                    chunk.push(req);
                }
            }
            if chunk.is_empty() {
                break;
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
            let abort_handle = requests_joinset.spawn(async move {
                let _sched_guard = sched_guard;
                let t0 = Instant::now();
                let resp =
                    request_storage_trienodes_with_timeout(connection, permit, gtn, tuning.timeout)
                        .await;
                let rtt = t0.elapsed();
                let _ = tx.send((resp, rtt)).await;
            });
            task_req_ids.insert(abort_handle.id(), req_id);
        }

        // Reap ALL immediately completed request tasks so batched response draining can never
        // accumulate finished task handles in `JoinSet`, and requeue any abnormally terminated
        // task whose `req_id` never produced a response.
        while let Some(join_res) = requests_joinset.try_join_next_with_id() {
            match join_res {
                Ok((task_id, ())) => {
                    task_req_ids.remove(&task_id);
                }
                Err(err) => {
                    let task_id = err.id();
                    if let Some(req_id) = task_req_ids.remove(&task_id)
                        && let Some(req_entry) = inflight.remove(&req_id)
                    {
                        if !err.is_cancelled() {
                            tracing::warn!(
                                %err,
                                req_id,
                                "Flat storage healing request task terminated abnormally; requeuing batch"
                            );
                        }
                        download_queue.extend(
                            req_entry
                                .requests
                                .into_iter()
                                .filter(|r| !evicted_accounts.contains(&r.account_hash))
                                .map(DepthOrderedStorageReq),
                        );
                    }
                }
            }
        }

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

        let Some(first_msg) = resp_msg else {
            continue;
        };

        // Drain up to 16 immediately-ready responses together so RLP decode, Keccak verification,
        // subtrie scans, and overlay writes run in parallel across disjoint shards instead of
        // serializing one response per blocking hop.
        const MAX_DRAINED_STORAGE_HEAL_RESPS: usize = 16;
        let mut drained = Vec::with_capacity(MAX_DRAINED_STORAGE_HEAL_RESPS);
        drained.push(first_msg);
        while drained.len() < MAX_DRAINED_STORAGE_HEAL_RESPS {
            match task_receiver.try_recv() {
                Ok(msg) => drained.push(msg),
                Err(_) => break,
            }
        }

        struct ReadyStorageResp {
            req_entry: InflightStorageReq,
            raw_nodes: Vec<Bytes>,
            verified_bytes: u64,
            rtt: Duration,
        }

        let mut ready_resps: Vec<ReadyStorageResp> = Vec::with_capacity(drained.len());
        for (trie_nodes_result, rtt) in drained {
            timings.wait_peer_ms = timings.wait_peer_ms.saturating_add(duration_ms(rtt));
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
                        download_queue.extend(
                            req_entry
                                .requests
                                .into_iter()
                                .filter(|r| !evicted_accounts.contains(&r.account_hash))
                                .map(DepthOrderedStorageReq),
                        );
                        continue;
                    }
                    let verified_bytes =
                        u64::try_from(trie_nodes.nodes.length()).unwrap_or(u64::MAX);
                    ready_resps.push(ReadyStorageResp {
                        req_entry,
                        raw_nodes: trie_nodes.nodes,
                        verified_bytes,
                        rtt,
                    });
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
                        download_queue.extend(
                            req_entry
                                .requests
                                .into_iter()
                                .filter(|r| !evicted_accounts.contains(&r.account_hash))
                                .map(DepthOrderedStorageReq),
                        );
                    }
                }
            }
        }

        if ready_resps.is_empty() {
            continue;
        }

        let mut touched_indices: HashMap<H256, FlatStorageHashIndex> = HashMap::new();
        let mut worker_inputs: Vec<(Vec<StorageHealRequest>, Vec<Bytes>)> =
            Vec::with_capacity(ready_resps.len());
        let mut resp_meta: Vec<(H256, Vec<StorageHealRequest>, usize, u64, Duration)> =
            Vec::with_capacity(ready_resps.len());
        for resp in ready_resps {
            let received = resp.raw_nodes.len();
            for req in resp.req_entry.requests.iter().take(received) {
                if !evicted_accounts.contains(&req.account_hash)
                    && !touched_indices.contains_key(&req.account_hash)
                    && let Some(idx) = hash_indices.remove(&req.account_hash)
                {
                    touched_indices.insert(req.account_hash, idx);
                }
            }
            let reqs_for_worker: Vec<StorageHealRequest> = resp
                .req_entry
                .requests
                .iter()
                .take(received)
                .cloned()
                .collect();
            worker_inputs.push((reqs_for_worker, resp.raw_nodes));
            resp_meta.push((
                resp.req_entry.peer_id,
                resp.req_entry.requests,
                received,
                resp.verified_bytes,
                resp.rtt,
            ));
        }

        // Offload parallel RLP decode, Keccak hash verification, per-shard subtrie scans, and
        // batched overlay writes to guarded `spawn_blocking` so Tokio workers stay responsive,
        // `StorageShardReaderCache` stays warm per shard, and cancellation cannot race a
        // subsequent sync cycle (P1-1).
        let out = staging
            .spawn_blocking_guarded(
                move |st| -> Result<StorageBatchApplyOutput, SyncError> {
                    let verify_t0 = Instant::now();
                    let decoded_batches: Vec<(bool, Vec<(StorageHealRequest, Node)>)> =
                        if worker_inputs.len() >= 2 {
                            worker_inputs
                                .into_par_iter()
                                .map(|(reqs_for_worker, raw_nodes)| {
                                    let mut decoded = Vec::with_capacity(raw_nodes.len());
                                    let mut valid = true;
                                    for (req, raw) in
                                        reqs_for_worker.into_iter().zip(raw_nodes.iter())
                                    {
                                        match Node::decode(raw) {
                                            Ok(node)
                                                if node
                                                    .compute_hash(&NativeCrypto)
                                                    .finalize(&NativeCrypto)
                                                    == req.hash =>
                                            {
                                                decoded.push((req, node));
                                            }
                                            _ => {
                                                valid = false;
                                                break;
                                            }
                                        }
                                    }
                                    if valid {
                                        (true, decoded)
                                    } else {
                                        (false, Vec::new())
                                    }
                                })
                                .collect()
                        } else {
                            worker_inputs
                                .into_iter()
                                .map(|(reqs_for_worker, raw_nodes)| {
                                    let mut decoded = Vec::with_capacity(raw_nodes.len());
                                    let mut valid = true;
                                    for (req, raw) in
                                        reqs_for_worker.into_iter().zip(raw_nodes.iter())
                                    {
                                        match Node::decode(raw) {
                                            Ok(node)
                                                if node
                                                    .compute_hash(&NativeCrypto)
                                                    .finalize(&NativeCrypto)
                                                    == req.hash =>
                                            {
                                                decoded.push((req, node));
                                            }
                                            _ => {
                                                valid = false;
                                                break;
                                            }
                                        }
                                    }
                                    if valid {
                                        (true, decoded)
                                    } else {
                                        (false, Vec::new())
                                    }
                                })
                                .collect()
                        };
                    let mut verify_elapsed = verify_t0.elapsed();

                    let mut batch_valid = Vec::with_capacity(decoded_batches.len());
                    let mut per_shard_nodes: [Vec<(StorageHealRequest, Node)>; SHARD_COUNT] =
                        Default::default();
                    let mut any_valid = false;
                    for (valid, nodes) in decoded_batches {
                        batch_valid.push(valid);
                        if valid {
                            any_valid = true;
                            for item in nodes {
                                let shard = shard_for_account(item.0.account_hash);
                                if let Some(bucket) = per_shard_nodes.get_mut(shard) {
                                    bucket.push(item);
                                }
                            }
                        }
                    }

                    if !any_valid {
                        return Ok(StorageBatchApplyOutput {
                            batch_valid,
                            touched_indices,
                            processed_deltas: Vec::new(),
                            applied_per_account: HashMap::new(),
                            child_reqs: Vec::new(),
                            applied_total: 0,
                            verify_elapsed,
                            write_elapsed: Duration::ZERO,
                        });
                    }

                    let mut per_shard_indices: [HashMap<H256, FlatStorageHashIndex>; SHARD_COUNT] =
                        Default::default();
                    for (acct, idx) in touched_indices {
                        let shard = shard_for_account(acct);
                        if let Some(map) = per_shard_indices.get_mut(shard) {
                            map.insert(acct, idx);
                        }
                    }

                    type ShardWork = (
                        Vec<(StorageHealRequest, Node)>,
                        HashMap<H256, FlatStorageHashIndex>,
                    );
                    let mut active_shards: Vec<ShardWork> = Vec::new();
                    let mut returned_indices: HashMap<H256, FlatStorageHashIndex> = HashMap::new();
                    for (nodes, idxs) in per_shard_nodes.into_iter().zip(per_shard_indices) {
                        if nodes.is_empty() {
                            returned_indices.extend(idxs);
                        } else {
                            active_shards.push((nodes, idxs));
                        }
                    }

                    // Enforce the shared aggregate reader-cache FD budget (already partitioned
                    // against any concurrent `active_prefetch` wave!) AND live FD headroom so
                    // foreground parallel apply never exceeds `MAX_STORAGE_PREP_CACHE_FDS` or `EMFILE`.
                    let peak_runs = st.max_shard_runs().max(PEAK_HEALING_RUNS_PER_SHARD);
                    let total_budget_slots = healing_reader_cache_total_slots(st);
                    let live_free_slots = st
                        .live_available_fd_headroom()
                        .checked_div(peak_runs)
                        .unwrap_or(0);
                    let allowed_slots = foreground_cache_slots
                        .min(total_budget_slots)
                        .min(live_free_slots);
                    let tight_fd_mode = allowed_slots == 0;
                    let fd_wave_width = allowed_slots.clamp(1, SHARD_COUNT);

                    type ShardApplyRes = (
                        HashMap<H256, FlatStorageHashIndex>,
                        Vec<(H256, usize)>,
                        HashMap<H256, u64>,
                        Vec<StorageHealRequest>,
                        u64,
                        Duration,
                        Duration,
                    );
                    let mut processed_deltas = Vec::new();
                    let mut applied_per_account: HashMap<H256, u64> = HashMap::new();
                    let mut all_child_reqs = Vec::new();
                    let mut applied_total = 0u64;
                    let mut write_elapsed = Duration::ZERO;

                    while !active_shards.is_empty() {
                        let take = active_shards.len().min(fd_wave_width);
                        let chunk: Vec<ShardWork> = active_shards.drain(..take).collect();
                        let apply_one_shard =
                            |(mut decoded, mut shard_indices): ShardWork| -> Result<ShardApplyRes, SyncError> {
                                if tight_fd_mode
                                    && let Some((first_req, _)) = decoded.first()
                                {
                                    ensure_shard_fits_reader_cache_fd_budget(
                                        st,
                                        shard_for_account(first_req.account_hash),
                                    )?;
                                }
                                decoded.sort_by(|a, b| {
                                    a.0.account_hash
                                        .cmp(&b.0.account_hash)
                                        .then_with(|| a.0.storage_path.cmp(&b.0.storage_path))
                                });
                                let mut stor_cache = StorageShardReaderCache::new();
                                let mut write_batch = StorageHealWriteBatch::default();
                                let mut deltas = Vec::with_capacity(decoded.len());
                                let mut applied_map: HashMap<H256, u64> = HashMap::new();
                                let mut children = Vec::new();
                                let mut total = 0u64;
                                let mut v_elapsed = Duration::ZERO;
                                let mut prev_key: Option<(H256, Nibbles)> = None;

                                for (req, node) in decoded {
                                    let acct = req.account_hash;
                                    if prev_key.as_ref().is_some_and(|(pa, pp)| {
                                        *pa == acct && *pp == req.storage_path
                                    }) {
                                        deltas.push((acct, 0));
                                        continue;
                                    }
                                    prev_key = Some((acct, req.storage_path.clone()));

                                    let before_len = children.len();
                                    if let Some(idx) = shard_indices.get_mut(&acct) {
                                        let node_leafs = apply_healed_storage_node_cached(
                                            acct,
                                            &req.acc_path,
                                            &req.storage_path,
                                            &node,
                                            st,
                                            idx,
                                            &mut stor_cache,
                                            &mut write_batch,
                                            &mut children,
                                            &mut v_elapsed,
                                        )?;
                                        total = total.saturating_add(node_leafs);
                                        if node_leafs > 0 {
                                            let entry = applied_map.entry(acct).or_insert(0);
                                            *entry = entry.saturating_add(node_leafs);
                                        }
                                    }
                                    let added = children.len().saturating_sub(before_len);
                                    deltas.push((acct, added));
                                }

                                // Release cached storage readers BEFORE flushing the final write
                                // batch so tight `RLIMIT_NOFILE` never starves overlay flushes.
                                drop(stor_cache);
                                let w0 = Instant::now();
                                st.apply_storage_heal_write_batch(&mut write_batch)?;
                                let w_elapsed = w0.elapsed();

                                Ok((
                                    shard_indices,
                                    deltas,
                                    applied_map,
                                    children,
                                    total,
                                    v_elapsed,
                                    w_elapsed,
                                ))
                            };

                        let chunk_res: Vec<Result<ShardApplyRes, SyncError>> = if chunk.len() >= 2 {
                            chunk.into_par_iter().map(apply_one_shard).collect()
                        } else {
                            chunk.into_iter().map(apply_one_shard).collect()
                        };

                        for res in chunk_res {
                            let (idxs, deltas, applied_map, children, total, v_el, w_el) = res?;
                            returned_indices.extend(idxs);
                            processed_deltas.extend(deltas);
                            for (acct, cnt) in applied_map {
                                let entry = applied_per_account.entry(acct).or_insert(0);
                                *entry = entry.saturating_add(cnt);
                            }
                            all_child_reqs.extend(children);
                            applied_total = applied_total.saturating_add(total);
                            verify_elapsed = verify_elapsed.saturating_add(v_el);
                            write_elapsed = write_elapsed.saturating_add(w_el);
                        }
                    }

                    Ok(StorageBatchApplyOutput {
                        batch_valid,
                        touched_indices: returned_indices,
                        processed_deltas,
                        applied_per_account,
                        child_reqs: all_child_reqs,
                        applied_total,
                        verify_elapsed,
                        write_elapsed,
                    })
                },
            )
            .await?;

        for (acct, idx) in out.touched_indices {
            if !evicted_accounts.contains(&acct) {
                hash_indices.insert(acct, idx);
            }
        }

        timings.verify_cpu_ms = timings
            .verify_cpu_ms
            .saturating_add(duration_ms(out.verify_elapsed));
        SNAP_TELEMETRY.record_verify_cpu(out.verify_elapsed);

        let mut any_valid = false;
        for (valid, (peer_id, reqs_all, received, verified_bytes, rtt)) in
            out.batch_valid.into_iter().zip(resp_meta)
        {
            if !valid {
                peers
                    .snap_scheduler
                    .record_invalid_proof(peer_id, Instant::now());
                peers.peer_table.record_critical_failure(peer_id)?;
                download_queue.extend(
                    reqs_all
                        .into_iter()
                        .filter(|r| !evicted_accounts.contains(&r.account_hash))
                        .map(DepthOrderedStorageReq),
                );
                continue;
            }
            any_valid = true;
            peers
                .snap_scheduler
                .record_success(peer_id, verified_bytes, rtt, Instant::now());
            SNAP_TELEMETRY.record_verified_network_bytes(verified_bytes);
            peers.peer_table.record_success(peer_id)?;
            if reqs_all.len() > received {
                download_queue.extend(
                    reqs_all
                        .into_iter()
                        .skip(received)
                        .filter(|r| !evicted_accounts.contains(&r.account_hash))
                        .map(DepthOrderedStorageReq),
                );
            }
        }
        if !any_valid {
            continue;
        }

        for (acct, node_leafs) in out.applied_per_account {
            if node_leafs > 0 {
                // P1-1: Any partial healing write persisted to staging must mark
                // `FLAG_PERSISTED_STORAGE` so an interrupted mid-bulk heal can never
                // falsely qualify for clean-empty promotion on a subsequent pivot.
                storage_accounts.mark_persisted_storage(acct);
            }
            if !evicted_accounts.contains(&acct) {
                let entry = leafs_per_account.entry(acct).or_insert(0);
                *entry = entry.saturating_add(node_leafs);
            }
        }

        let mut newly_evicted = false;
        let mut touched_accounts: Vec<H256> = Vec::new();
        for (acct, added) in out.processed_deltas {
            if evicted_accounts.contains(&acct) {
                continue;
            }
            if let Some(rem) = pending_per_account.get_mut(&acct) {
                *rem = rem.saturating_sub(1).saturating_add(added);
                if *rem == 0 {
                    pending_per_account.remove(&acct);
                    leafs_per_account.remove(&acct);
                    hash_indices.remove(&acct);
                    if let Some(root) = target_roots.remove(&acct) {
                        storage_accounts.healed_accounts.remove(&acct);
                        storage_accounts.record_verified_storage_root(acct, root);
                        roots_healed = roots_healed.saturating_add(1);
                    }
                } else {
                    touched_accounts.push(acct);
                }
            }
        }

        for acct in touched_accounts {
            if evicted_accounts.contains(&acct)
                || no_escalate.contains(&acct)
                || escalated_set.contains(&acct)
                || !target_roots.contains_key(&acct)
            {
                continue;
            }
            let pending_nodes = pending_per_account.get(&acct).copied().unwrap_or(0);
            let account_leafs = leafs_per_account.get(&acct).copied().unwrap_or(0);
            #[cfg(test)]
            {
                timings.peak_storage_pending_nodes =
                    timings.peak_storage_pending_nodes.max(pending_nodes);
            }
            if should_escalate_heavy_storage_contract(
                storage_accounts,
                &acct,
                pending_nodes,
                account_leafs,
            ) {
                evicted_accounts.insert(acct);
                escalated_set.insert(acct);
                escalated_accounts.push(acct);
                target_roots.remove(&acct);
                hash_indices.remove(&acct);
                pending_per_account.remove(&acct);
                leafs_per_account.remove(&acct);
                storage_accounts.healed_accounts.insert(acct);
                storage_accounts.incomplete_bulk_accounts.insert(acct);
                if storage_accounts
                    .verified_storage_roots
                    .try_remove(&acct)
                    .map_err(|e| SyncError::FileSystem(format!("verified roots remove: {e}")))?
                    .is_some()
                {
                    storage_accounts.mark_persisted_storage(acct);
                }
                storage_accounts.clear_delta_heal_eligible(&acct);
                newly_evicted = true;
                info!(
                    account = %acct,
                    pending_nodes,
                    account_leafs,
                    remaining_wave_contracts = target_roots.len(),
                    "Escalating heavy storage-healing contract from GetTrieNodes to bulk GetStorageRanges"
                );
            }
        }

        if newly_evicted {
            download_queue
                .retain(|DepthOrderedStorageReq(r)| !evicted_accounts.contains(&r.account_hash));
        }

        for child in out.child_reqs {
            if !evicted_accounts.contains(&child.account_hash) {
                download_queue.push(DepthOrderedStorageReq(child));
            }
        }

        leafs_healed = leafs_healed.saturating_add(out.applied_total);
        *global_leafs_healed = global_leafs_healed.saturating_add(out.applied_total);
        timings.storage_leafs_healed = timings
            .storage_leafs_healed
            .saturating_add(out.applied_total);
        timings.disk_write_ms = timings
            .disk_write_ms
            .saturating_add(duration_ms(out.write_elapsed));
        SNAP_TELEMETRY.record_disk_write(out.write_elapsed);
        SNAP_TELEMETRY.record_persisted_slots(out.applied_total);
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
        let mut entry = Vec::with_capacity(reqs.len().saturating_add(1));
        entry.push(Bytes::from(acc_path.to_bytes()));
        for req in &reqs {
            entry.push(Bytes::from(req.storage_path.encode_compact()));
        }
        ordered.extend(reqs);
        paths.push(entry);
    }
    (paths, ordered)
}

#[cfg(test)]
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
    let mut stor_cache = StorageShardReaderCache::new();
    let mut write_batch = StorageHealWriteBatch::default();
    let mut verify_elapsed = Duration::ZERO;
    let leafs = apply_healed_storage_node_cached(
        account_hash,
        acc_path,
        storage_path,
        node,
        staging,
        hash_index,
        &mut stor_cache,
        &mut write_batch,
        pending_reqs,
        &mut verify_elapsed,
    )?;
    // Release cached storage readers BEFORE flushing the final write batch so tight
    // `RLIMIT_NOFILE` never starves overlay flushes.
    drop(stor_cache);
    let w0 = Instant::now();
    staging.apply_storage_heal_write_batch(&mut write_batch)?;
    timings.verify_cpu_ms += verify_elapsed.as_millis() as u64;
    timings.disk_write_ms += w0.elapsed().as_millis() as u64;
    Ok(leafs)
}

#[allow(clippy::too_many_arguments)]
fn apply_healed_storage_node_cached(
    account_hash: H256,
    acc_path: &Nibbles,
    storage_path: &Nibbles,
    node: &Node,
    staging: &SnapFlatStaging,
    hash_index: &mut FlatStorageHashIndex,
    stor_cache: &mut StorageShardReaderCache,
    write_batch: &mut StorageHealWriteBatch,
    pending_reqs: &mut Vec<StorageHealRequest>,
    verify_elapsed: &mut Duration,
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

            if hash_index.is_empty_clean(storage_path) != Some(true) {
                let s0 = Instant::now();
                let (lo, hi) = nibble_prefix_range(storage_path);
                staging.collect_delete_slot_range_cached(
                    stor_cache,
                    account_hash,
                    lo,
                    hi,
                    Some(slot_hash),
                    write_batch,
                )?;
                *verify_elapsed = verify_elapsed.saturating_add(s0.elapsed());
            }
            write_batch.push_upsert(account_hash, slot_hash, value);
            hash_index.invalidate_prefix(storage_path);
            hash_index.invalidate_key(slot_hash);
            leafs = leafs.saturating_add(1);
        }
        Node::Extension(ext) => {
            let child_path = storage_path.concat(&ext.prefix);
            let (path_lo, path_hi) = nibble_prefix_range(storage_path);
            let (child_lo, child_hi) = nibble_prefix_range(&child_path);

            if hash_index.is_empty_clean(storage_path) != Some(true) {
                let s0 = Instant::now();
                if child_lo > path_lo
                    && let Some(left_hi) = dec_h256(child_lo)
                {
                    staging.collect_delete_slot_range_cached(
                        stor_cache,
                        account_hash,
                        path_lo,
                        left_hi,
                        None,
                        write_batch,
                    )?;
                    hash_index.invalidate_prefix(storage_path);
                }
                if child_hi < path_hi
                    && let Some(right_lo) = inc_h256(child_hi)
                {
                    staging.collect_delete_slot_range_cached(
                        stor_cache,
                        account_hash,
                        right_lo,
                        path_hi,
                        None,
                        write_batch,
                    )?;
                    hash_index.invalidate_prefix(storage_path);
                }
                *verify_elapsed = verify_elapsed.saturating_add(s0.elapsed());
            }

            leafs = leafs.saturating_add(inspect_storage_child_cached(
                account_hash,
                acc_path,
                &child_path,
                &ext.child,
                staging,
                hash_index,
                stor_cache,
                write_batch,
                pending_reqs,
                verify_elapsed,
            )?);
        }
        Node::Branch(branch) => {
            if storage_path.len() >= hash_index.max_depth() && storage_path.len() < 64 {
                let mut actions = [BranchChildAction::SkipInline; 16];
                for (action, choice) in actions.iter_mut().zip(branch.choices.iter()) {
                    *action = if !choice.is_valid() {
                        BranchChildAction::DeleteEmpty
                    } else if matches!(choice, NodeRef::Hash(NodeHash::Hashed(_))) {
                        BranchChildAction::HashChild
                    } else {
                        BranchChildAction::SkipInline
                    };
                }
                let scan_t0 = Instant::now();
                let child_hashes = staging.inspect_storage_branch_cached(
                    stor_cache,
                    account_hash,
                    storage_path,
                    &actions,
                    write_batch,
                )?;
                *verify_elapsed = verify_elapsed.saturating_add(scan_t0.elapsed());

                for (index, (choice, child_hash)) in
                    branch.choices.iter().zip(child_hashes.iter()).enumerate()
                {
                    let Ok(nibble) = u8::try_from(index) else {
                        continue;
                    };
                    let child_path = storage_path.append_new(nibble);
                    if !choice.is_valid() {
                        hash_index.invalidate_prefix(&child_path);
                        continue;
                    }
                    match choice {
                        NodeRef::Hash(NodeHash::Hashed(expected)) => {
                            if *child_hash != Some(*expected) {
                                pending_reqs.push(StorageHealRequest {
                                    account_hash,
                                    acc_path: acc_path.clone(),
                                    storage_path: child_path,
                                    hash: *expected,
                                });
                            }
                        }
                        _ => {
                            leafs = leafs.saturating_add(inspect_storage_child_cached(
                                account_hash,
                                acc_path,
                                &child_path,
                                choice,
                                staging,
                                hash_index,
                                stor_cache,
                                write_batch,
                                pending_reqs,
                                verify_elapsed,
                            )?);
                        }
                    }
                }
            } else {
                for (index, choice) in branch.choices.iter().enumerate() {
                    let Ok(nibble) = u8::try_from(index) else {
                        continue;
                    };
                    let child_path = storage_path.append_new(nibble);
                    if !choice.is_valid() {
                        if hash_index.is_empty_clean(&child_path) == Some(true) {
                            continue;
                        }
                        let s0 = Instant::now();
                        let (lo, hi) = nibble_prefix_range(&child_path);
                        staging.collect_delete_slot_range_cached(
                            stor_cache,
                            account_hash,
                            lo,
                            hi,
                            None,
                            write_batch,
                        )?;
                        hash_index.invalidate_prefix(&child_path);
                        *verify_elapsed = verify_elapsed.saturating_add(s0.elapsed());
                        continue;
                    }
                    leafs = leafs.saturating_add(inspect_storage_child_cached(
                        account_hash,
                        acc_path,
                        &child_path,
                        choice,
                        staging,
                        hash_index,
                        stor_cache,
                        write_batch,
                        pending_reqs,
                        verify_elapsed,
                    )?);
                }
            }
        }
    }
    Ok(leafs)
}

#[allow(clippy::too_many_arguments)]
fn inspect_storage_child_cached(
    account_hash: H256,
    acc_path: &Nibbles,
    child_path: &Nibbles,
    child_ref: &NodeRef,
    staging: &SnapFlatStaging,
    hash_index: &mut FlatStorageHashIndex,
    stor_cache: &mut StorageShardReaderCache,
    write_batch: &mut StorageHealWriteBatch,
    pending_reqs: &mut Vec<StorageHealRequest>,
    verify_elapsed: &mut Duration,
) -> Result<u64, SyncError> {
    match child_ref {
        NodeRef::Node(inline_node, _) => apply_healed_storage_node_cached(
            account_hash,
            acc_path,
            child_path,
            inline_node.as_ref(),
            staging,
            hash_index,
            stor_cache,
            write_batch,
            pending_reqs,
            verify_elapsed,
        ),
        NodeRef::Hash(child_hash @ NodeHash::Inline(_)) => {
            if !child_hash.is_valid() {
                return Ok(0);
            }
            let inline_node = Node::decode(child_hash.as_ref())?;
            apply_healed_storage_node_cached(
                account_hash,
                acc_path,
                child_path,
                &inline_node,
                staging,
                hash_index,
                stor_cache,
                write_batch,
                pending_reqs,
                verify_elapsed,
            )
        }
        NodeRef::Hash(NodeHash::Hashed(expected)) => {
            let t0 = Instant::now();
            let matched = hash_index.matches_subtree_cached(
                staging,
                stor_cache,
                account_hash,
                child_path,
                *expected,
            )?;
            *verify_elapsed = verify_elapsed.saturating_add(t0.elapsed());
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

    #[test]
    fn storage_heal_batch_cap_fans_out_across_peers_instead_of_single_peer_stall() {
        // A 64-contract wave spreads across a large peer pool (min 4 nodes each), not 1 peer.
        assert_eq!(storage_heal_batch_cap(64, 0, 300, 100), 4);
        // A 512-contract wave spreads evenly across 64 fanout peers (8 nodes each).
        assert_eq!(storage_heal_batch_cap(512, 0, 300, 100), 8);
        assert_eq!(storage_heal_batch_cap(496, 2, 300, 100), 8);
        // On a 1-peer setup, pack full batches instead of tripping per-peer rate limits with tiny chunks.
        assert_eq!(storage_heal_batch_cap(256, 0, 300, 1), 300);
        // Once all 64 fanout peers are already in flight, use full peer batch cap.
        assert_eq!(storage_heal_batch_cap(256, 64, 300, 100), 300);
        // Very large queues saturate peer batch cap immediately.
        assert_eq!(storage_heal_batch_cap(20_000, 0, 300, 100), 300);
        // Tiny peer caps are always respected.
        assert_eq!(storage_heal_batch_cap(64, 0, 2, 100), 2);
    }

    #[test]
    fn apply_storage_prep_output_defers_heavy_aborted_contracts_instead_of_repushing_to_top() {
        let fast_a = H256::from_low_u64_be(1);
        let fast_b = H256::from_low_u64_be(2);
        let heavy_c = H256::from_low_u64_be(3);
        let root = H256::from_low_u64_be(0xaa);

        let prep_out = StoragePrepBatchOutput {
            actions: Vec::new(),
            unprocessed: vec![(0, vec![(fast_a, root), (fast_b, root)])],
            deferred_heavy: vec![(0, vec![(heavy_c, root)])],
            stor_caches: vec![StorageShardReaderCache::new()],
            stale: false,
            prep_budget_hit: true,
            rejected_slot: None,
        };

        let mut resolved_group = vec![Vec::new()];
        let mut deferred_heavy_group = vec![Vec::new()];
        let mut group_stor_caches = Vec::new();
        let mut storage_accounts = AccountStorageRoots::default();
        let mut timings = FlatHealingTimings::default();
        let mut target_roots = HashMap::new();
        let mut hash_indices = HashMap::new();
        let mut pending_per_account = HashMap::new();
        let mut download_queue = BinaryHeap::new();

        let (stale, budget_hit) = apply_storage_prep_output(
            prep_out,
            &mut resolved_group,
            &mut deferred_heavy_group,
            &mut group_stor_caches,
            &mut storage_accounts,
            &mut timings,
            &mut target_roots,
            &mut hash_indices,
            &mut pending_per_account,
            &mut download_queue,
        );
        assert!(!stale);
        assert!(budget_hit);
        // Untouched fast contracts stay on top of `resolved_group[0]` in ascending pop order.
        assert_eq!(resolved_group[0].pop(), Some((fast_a, root)));
        assert_eq!(resolved_group[0].pop(), Some((fast_b, root)));
        assert!(resolved_group[0].is_empty());
        // Mid-build aborted heavy contract was moved to `deferred_heavy_group[0]`, NOT re-popped first.
        assert_eq!(deferred_heavy_group[0], vec![(heavy_c, root)]);
    }

    #[test]
    fn partition_healing_cache_slots_strictly_respects_aggregate_budget() {
        // Zero total slots MUST preserve `(0, 0)` (never round up to 1!).
        for want in 0..=20 {
            assert_eq!(partition_healing_cache_slots(0, want), (0, 0));
        }
        for total in 1..=32 {
            for want in 0..=20 {
                let (prefetch, fg) = partition_healing_cache_slots(total, want);
                assert!((1..=SHARD_COUNT).contains(&fg));
                assert!(prefetch <= want && prefetch <= SHARD_COUNT);
                assert!(
                    prefetch.saturating_add(fg) <= total,
                    "total={total} want={want} -> prefetch={prefetch} fg={fg} exceeded total"
                );
            }
        }
        // High-ulimit 17-slot budget splits 8 prefetch + 9 foreground = 17.
        assert_eq!(partition_healing_cache_slots(17, 16), (8, 9));
        // Without prefetch, foreground gets up to all 16 shards.
        assert_eq!(partition_healing_cache_slots(17, 0), (0, 16));
        // Minimal 1-slot budget disables prefetch and reserves 1 foreground cache.
        assert_eq!(partition_healing_cache_slots(1, 8), (0, 1));
    }

    #[test]
    fn storage_prep_wave_plan_gives_full_parallel_nibbles_to_heavy_contracts() {
        let small = HealIndexMemory::for_limit(None);
        // Heavy drain mode (`use_parallel_heavy = true`) MUST serialize outer shards to 1 so
        // every mega-contract gets the full parallel nibble fan-out instead of dividing by
        // active shards down to 1!
        assert_eq!(
            storage_prep_wave_plan(true, false, 16, 16, 17, small.foreground),
            (1, 16)
        );
        assert_eq!(
            storage_prep_wave_plan(true, false, 16, 32, 12, small.foreground),
            (1, 12)
        );
        assert_eq!(
            storage_prep_wave_plan(true, false, 10, 16, 16, small.foreground),
            (1, 16)
        );
        // Tight FD mode keeps single-threaded nibble scan and outer width 1.
        assert_eq!(
            storage_prep_wave_plan(true, true, 1, 16, 0, small.foreground),
            (1, 1)
        );
        // Regular (non-heavy) prep caps outer concurrency by `(remaining_budget / 32 MiB) - 1`
        // (min 1) so concurrent dense-index builds cannot overshoot the aggregate ceiling while
        // leaving 32 MiB slack for tiny retained contracts.
        assert_eq!(
            storage_prep_wave_plan(false, false, 16, 16, 17, small.foreground),
            (4, 1)
        );
        assert_eq!(
            storage_prep_wave_plan(false, false, 16, 16, 17, small.prefetch),
            (2, 1)
        );
        assert_eq!(
            storage_prep_wave_plan(false, false, 8, 16, 8, 10 * 1024 * 1024),
            (1, 1)
        );
        // With enough memory it is not what limits the shards that are in work, in both waves.
        for gib in [1, 8, 16, 32, 64, 128, 1024] {
            let memory = HealIndexMemory::for_limit(Some(gib << 30));
            let width = |bytes| storage_prep_wave_plan(false, false, 16, 32, 17, bytes).0;
            let expected = match gib {
                ..=16 => (4, 2),
                32 => (9, 5),
                64 => (16, 11),
                _ => (16, 16),
            };
            assert_eq!((width(memory.foreground), width(memory.prefetch)), expected);
            assert!(memory.foreground + memory.prefetch <= HealIndexMemory::MAX_BYTES);
        }
    }

    /// Ten contracts, each the first one of its shard. Their scan looks more than once whether it is
    /// cancelled, which it does every 4,096 slots.
    fn contracts_in_ten_shards(staging: &SnapFlatStaging) -> Vec<Vec<(H256, H256)>> {
        let slots = 10_000u64;
        let mut by_shard = vec![Vec::new(); SHARD_COUNT];
        for (shard, contracts) in by_shard.iter_mut().enumerate().take(10) {
            let account = H256::repeat_byte((shard as u8) << 4);
            let entries = (1..=slots)
                .map(|slot| (account, H256::from_low_u64_be(slot), U256::from(slot)))
                .collect();
            staging.write_storage_batch(shard, entries).unwrap();
            contracts.push((account, H256::zero()));
        }
        by_shard
    }

    /// While the next wave scans large contracts there are threads for the answers of this one.
    #[test]
    fn the_preparation_of_the_next_wave_leaves_threads_free() {
        assert_eq!(storage_prep_width(16, 17, false, 16), 16);
        assert_eq!(storage_prep_width(16, 17, true, 16), 8);
        assert_eq!(storage_prep_width(8, 8, true, 8), 4);
        assert_eq!(storage_prep_width(16, 3, true, 16), 3);
        assert_eq!(storage_prep_width(1, 1, true, 1), 1);

        let dir = tempfile::tempdir().unwrap();
        let staging = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        let batches = contracts_in_ten_shards(&staging);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let ready = Arc::new(AtomicUsize::new(0));
        // Scans wait at their start for as long as the gate is held.
        let gate = Arc::new(std::sync::RwLock::new(()));
        let (inside, most_inside) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (started, has_started) = std::sync::mpsc::channel();
        let _ = staging.on_storage_scan.set(Box::new({
            let (gate, most_inside) = (Arc::clone(&gate), Arc::clone(&most_inside));
            move || {
                let now = inside.fetch_add(1, Ordering::AcqRel).saturating_add(1);
                most_inside.fetch_max(now, Ordering::AcqRel);
                let _ = started.send(());
                drop(gate.read());
                inside.fetch_sub(1, Ordering::AcqRel);
            }
        }));
        let limit = Duration::from_secs(60);
        std::thread::scope(|scope| {
            let held = gate.write().unwrap();
            let next_wave = scope.spawn(|| {
                pool.install(|| {
                    run_storage_prep_batch_blocking(
                        &staging,
                        batches,
                        Vec::new(),
                        STORAGE_HEAL_WAVE_SIZE,
                        HealIndexMemory::MAX_BYTES,
                        0,
                        u64::MAX,
                        None,
                        Arc::default(),
                        Some(Arc::clone(&ready)),
                        Some(Arc::default()),
                        17,
                    )
                })
            });
            has_started.recv_timeout(limit).expect("a scan starts");
            let (answered, answers) = std::sync::mpsc::channel();
            for _ in 0..2 {
                let answered = answered.clone();
                pool.spawn(move || {
                    let _ = answered.send(());
                });
            }
            for _ in 0..2 {
                answers.recv_timeout(limit).expect("no thread was free");
            }
            assert_eq!(ready.load(Ordering::Acquire), 0);
            drop(held);
            let out = next_wave.join().unwrap().unwrap();
            assert_eq!(out.actions.len(), 10);
        });
        assert!(most_inside.load(Ordering::Acquire) <= 2);
    }

    /// A contract whose scan was cancelled is not taken for a large one.
    #[test]
    fn a_cancelled_scan_is_not_deferred_as_heavy() {
        let dir = tempfile::tempdir().unwrap();
        let staging = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        let batches = contracts_in_ten_shards(&staging);
        let cancel = Arc::new(AtomicBool::new(false));
        let _ = staging.on_storage_scan.set(Box::new({
            let cancel = Arc::clone(&cancel);
            move || cancel.store(true, Ordering::Release)
        }));
        let out = run_storage_prep_batch_blocking(
            &staging,
            batches,
            Vec::new(),
            STORAGE_HEAL_WAVE_SIZE,
            HealIndexMemory::MAX_BYTES,
            0,
            u64::MAX,
            Instant::now().checked_add(Duration::from_secs(600)),
            Arc::default(),
            None,
            Some(Arc::clone(&cancel)),
            17,
        )
        .unwrap();
        assert!(cancel.load(Ordering::Acquire), "no scan started");
        assert!(out.actions.is_empty());
        assert!(out.deferred_heavy.is_empty());
        let left: usize = out.unprocessed.iter().map(|(_, rest)| rest.len()).sum();
        assert_eq!(left, 10);
    }

    /// How long the preparation of contracts takes with the memory of a small host and of this one, without
    /// anything else at the same time.
    /// `HEAL_BENCH=<contracts>x<slots>`.
    #[test]
    #[ignore = "a measurement"]
    #[allow(clippy::print_stdout)]
    fn bench_storage_heal_preparation() {
        let size = std::env::var("HEAL_BENCH").unwrap_or_else(|_| "320x20000".into());
        let (contracts, slots) = size.split_once('x').unwrap();
        let (contracts, slots): (usize, usize) =
            (contracts.parse().unwrap(), slots.parse().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let staging = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        let hash = |n: usize| H256(ethrex_common::utils::keccak(n.to_be_bytes()).0);
        let accounts: Vec<H256> = (0..contracts).map(hash).collect();
        let mut by_shard: Vec<Vec<(H256, H256)>> = vec![Vec::new(); SHARD_COUNT];
        for account in accounts {
            by_shard[shard_for_account(account)].push((account, H256::zero()));
        }
        by_shard
            .par_iter()
            .enumerate()
            .for_each(|(shard, accounts)| {
                for (account, _) in accounts {
                    let mut entries: Vec<_> = (0..slots)
                        .map(|slot| (*account, hash(slot), U256::from(slot + 1)))
                        .collect();
                    entries.sort_unstable_by_key(|entry| entry.1);
                    staging.write_storage_batch(shard, entries).unwrap();
                }
            });
        let slots_total = healing_reader_cache_total_slots(&staging);
        let (slots_prefetch, _) = partition_healing_cache_slots(slots_total, SHARD_COUNT);
        let small = HealIndexMemory::for_limit(None);
        for memory in [
            small,
            HealIndexMemory::of_host(),
            small,
            HealIndexMemory::of_host(),
        ] {
            for (name, bytes, cache_slots, cancel) in [
                ("foreground", memory.foreground, slots_total, None),
                (
                    "prefetch",
                    memory.prefetch,
                    slots_prefetch,
                    Some(Arc::default()),
                ),
            ] {
                let start = Instant::now();
                let (mut left, mut waves, mut ready) = (by_shard.clone(), 0, 0);
                while left.iter().any(|shard| !shard.is_empty()) {
                    let out = run_storage_prep_batch_blocking(
                        &staging,
                        std::mem::take(&mut left),
                        Vec::new(),
                        STORAGE_HEAL_WAVE_SIZE,
                        bytes,
                        waves,
                        u64::MAX,
                        Instant::now().checked_add(STORAGE_HEAL_PREP_BUDGET),
                        Arc::new(AtomicBool::new(false)),
                        None,
                        cancel.clone(),
                        cache_slots,
                    )
                    .unwrap();
                    ready += out.actions.len();
                    waves += 1;
                    left = vec![Vec::new(); SHARD_COUNT];
                    for (slot, rest) in out.unprocessed.into_iter().chain(out.deferred_heavy) {
                        left[slot].extend(rest);
                    }
                }
                assert_eq!(ready, contracts);
                println!(
                    "{name} {} MiB: {ready} contracts of {slots} slots in {waves} waves, {:.1} s",
                    bytes >> 20,
                    start.elapsed().as_secs_f64()
                );
            }
        }
    }
}
