//! This module contains the logic for state healing
//! State healing begins after we already downloaded the whole state trie and rebuilt it locally
//! It's purpose is to fix inconsistencies with the canonical state trie by downloading all the trie nodes that we don't have starting from the root node
//! The reason for these inconsistencies is that state download can spawn across multiple sync cycles each with a different pivot,
//! meaning that the resulting trie is made up of fragments of different state tries and is not consistent with any block's state trie
//! For each node downloaded, will add it to the trie's state and check if we have its children stored, if we don't we will download each missing child
//! Note that during this process the state trie for the pivot block and any prior pivot block will not be in a consistent state
//! This process will stop once it has fixed all trie inconsistencies or when the pivot becomes stale, in which case it can be resumed on the next cycle
//! All healed accounts will also have their bytecodes and storages healed by the corresponding processes

use std::{
    cmp::Ordering as CmpOrdering,
    collections::{BTreeMap, BinaryHeap, HashMap},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use ethrex_common::{H256, constants::EMPTY_KECCAK_HASH, types::AccountState};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::Store;
use ethrex_trie::{EMPTY_TRIE_HASH, Nibbles, Node, TrieDB, TrieError};
use tracing::{debug, trace};

use crate::{
    metrics::{CurrentStepValue, METRICS},
    peer_handler::{PeerHandler, RequestMetadata},
    peer_table::PeerTableServerProtocol as _,
    rlpx::p2p::SNAP1_ONLY_CAPABILITIES,
    snap::{
        SnapError,
        client::request_state_trienodes_tuned,
        constants::{HEALING_QUEUE_SOFT_LIMIT, NODE_BATCH_SIZE, SHOW_PROGRESS_INTERVAL_DURATION},
        telemetry::SNAP_TELEMETRY,
    },
    sync::{AccountStorageRoots, SyncError, code_collector::CodeHashCollector},
    utils::current_unix_time,
};

use super::types::{HealingQueueEntry, StateHealingQueue};

/// `RequestMetadata` ordered by `path` depth, deepest first.
///
/// Used inside a `BinaryHeap` (max-heap) so the dispatcher pops the deepest
/// pending node available. Depth-first draining is what shrinks `healing_queue`
/// fastest: committing a leaf cascades up through its ancestors via
/// `commit_node`, freeing pending parents. Shallow-first would instead keep
/// expanding the frontier and grow the queue without bound.
#[derive(Debug, Clone)]
struct DepthOrderedMetadata(RequestMetadata);

impl PartialEq for DepthOrderedMetadata {
    fn eq(&self, other: &Self) -> bool {
        self.0.path.len() == other.0.path.len()
    }
}

impl Eq for DepthOrderedMetadata {}

impl PartialOrd for DepthOrderedMetadata {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for DepthOrderedMetadata {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.0.path.len().cmp(&other.0.path.len())
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn heal_state_trie_wrap(
    state_root: H256,
    store: Store,
    peers: &PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    storage_accounts: &mut AccountStorageRoots,
    code_hash_collector: &mut CodeHashCollector,
) -> Result<bool, SyncError> {
    heal_state_trie_wrap_with_barrier(
        state_root,
        store,
        peers,
        staleness_timestamp,
        global_leafs_healed,
        storage_accounts,
        code_hash_collector,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn heal_state_trie_wrap_with_barrier(
    state_root: H256,
    store: Store,
    peers: &PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    storage_accounts: &mut AccountStorageRoots,
    code_hash_collector: &mut CodeHashCollector,
    cycle_barrier: Option<std::sync::Arc<tokio::sync::RwLock<()>>>,
) -> Result<bool, SyncError> {
    let mut healing_done = false;
    METRICS.current_step.set(CurrentStepValue::HealingState);
    debug!("Starting state healing");
    while !healing_done {
        healing_done = heal_state_trie(
            state_root,
            store.clone(),
            peers.clone(),
            staleness_timestamp,
            global_leafs_healed,
            HashMap::new(),
            storage_accounts,
            code_hash_collector,
            cycle_barrier.clone(),
        )
        .await?;
        if current_unix_time() > staleness_timestamp {
            debug!("Stopped state healing due to staleness");
            break;
        }
    }
    debug!("Stopped state healing");
    Ok(healing_done)
}

/// Heals the trie given its state_root by fetching any missing nodes in it via p2p
/// Returns true if healing was fully completed or false if we need to resume healing on the next sync cycle
/// This method also stores modified storage roots in the db for heal_storage_trie
/// Note: downloaders only gets updated when heal_state_trie, once per snap cycle
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::too_many_arguments
)]
async fn heal_state_trie(
    state_root: H256,
    store: Store,
    peers: PeerHandler,
    staleness_timestamp: u64,
    global_leafs_healed: &mut u64,
    mut healing_queue: StateHealingQueue,
    storage_accounts: &mut AccountStorageRoots,
    code_hash_collector: &mut CodeHashCollector,
    cycle_barrier: Option<std::sync::Arc<tokio::sync::RwLock<()>>>,
) -> Result<bool, SyncError> {
    // Add the current state trie root to the pending paths. `paths` is a
    // max-heap by depth so the dispatcher always pops the deepest pending
    // node — this bounds both `paths` and `healing_queue` by resolving deep
    // subtrees first instead of expanding the BFS frontier.
    let mut paths: BinaryHeap<DepthOrderedMetadata> =
        BinaryHeap::from([DepthOrderedMetadata(RequestMetadata {
            hash: state_root,
            path: Nibbles::default(), // We need to be careful, the root parent is a special case
            parent_path: Nibbles::default(),
        })]);
    let mut last_update = Instant::now();
    let mut inflight_tasks: u64 = 0;
    let mut is_stale = false;
    let mut longest_path_seen = 0;
    let mut downloads_success = 0;
    let mut downloads_fail = 0;
    let mut leafs_healed = 0;
    let mut empty_try_recv: u64 = 0;
    let mut heals_per_cycle: u64 = 0;
    // Count of loop iterations where dispatch was skipped because
    // `healing_queue.len() >= HEALING_QUEUE_SOFT_LIMIT`. Reset every progress
    // interval — logged value is a per-interval rate, not a cumulative total.
    let mut backpressure_stalls: usize = 0;
    let mut nodes_to_write: Vec<(Nibbles, Node)> = Vec::new();
    let mut db_joinset = tokio::task::JoinSet::new();

    // channel to send the tasks to the peers
    let (task_sender, mut task_receiver) = tokio::sync::mpsc::channel::<(
        H256,
        Result<(Vec<Node>, u64), SnapError>,
        Duration,
        Vec<RequestMetadata>,
    )>(1000);
    // Contains both nodes and their corresponding paths to heal
    let mut nodes_to_heal = Vec::new();

    let mut logged_no_free_peers_count = 0;

    loop {
        // Unconditional yield: ensures we cooperate with the tokio runtime even
        // when backpressure skips the dispatch branch (which holds the only
        // other yield point) and the response channel is empty.
        tokio::task::yield_now().await;

        if last_update.elapsed() >= SHOW_PROGRESS_INTERVAL_DURATION {
            let num_peers = peers
                .peer_table
                .peer_count_by_capabilities(SNAP1_ONLY_CAPABILITIES.to_vec())
                .await
                .unwrap_or(0);
            last_update = Instant::now();
            let downloads_rate =
                downloads_success as f64 / (downloads_success + downloads_fail) as f64;

            METRICS
                .global_state_trie_leafs_healed
                .store(*global_leafs_healed, Ordering::Relaxed);
            METRICS
                .healing_empty_try_recv
                .store(empty_try_recv, Ordering::Relaxed);
            debug!(
                status = if is_stale { "stopping" } else { "in progress" },
                snap_peers = num_peers,
                inflight_tasks,
                longest_path_seen,
                leafs_healed,
                global_leafs_healed,
                downloads_rate,
                paths_to_go = paths.len(),
                pending_nodes = healing_queue.len(),
                backpressure_stalls,
                heals_per_cycle,
                "State Healing",
            );
            downloads_success = 0;
            downloads_fail = 0;
            backpressure_stalls = 0;
        }

        // Attempt to receive a response from one of the peers
        // TODO: this match response should score the appropiate peers
        let res = task_receiver.try_recv();
        if res.is_err() {
            empty_try_recv += 1;
        }
        if let Ok((peer_id, response, rtt, batch)) = res {
            inflight_tasks -= 1;
            match response {
                // If the peers responded with nodes, add them to the nodes_to_heal vector
                Ok((nodes, verified_bytes)) => {
                    for (node, meta) in nodes.iter().zip(batch.iter()) {
                        if let Node::Leaf(node) = node {
                            let account = AccountState::decode(&node.value)?;
                            let account_hash =
                                H256::from_slice(&meta.path.concat(&node.partial).to_bytes());

                            // // Collect valid code hash
                            if account.code_hash != *EMPTY_KECCAK_HASH {
                                code_hash_collector.add(account.code_hash);
                                code_hash_collector.flush_if_needed().await?;
                            }

                            if account.storage_root == EMPTY_TRIE_HASH {
                                // P0-2 / P1-4: Emptied contract must be removed from pending
                                // storage ranges so range download never loops on EMPTY_TRIE_HASH.
                                storage_accounts.mark_empty_storage(account_hash);
                            } else if storage_accounts
                                .is_verified_for_root(account_hash, account.storage_root)
                            {
                                storage_accounts.record_reused_storage();
                            } else {
                                storage_accounts
                                    .verified_storage_roots
                                    .remove(&account_hash);
                                storage_accounts.healed_accounts.insert(account_hash);
                                let old_value = storage_accounts
                                    .accounts_with_storage_root
                                    .get_mut(&account_hash);
                                if let Some((old_root, _)) = old_value {
                                    *old_root = None;
                                }
                            }
                        }
                    }
                    leafs_healed += nodes
                        .iter()
                        .filter(|node| matches!(node, Node::Leaf(_)))
                        .count();
                    *global_leafs_healed += nodes
                        .iter()
                        .filter(|node| matches!(node, Node::Leaf(_)))
                        .count() as u64;
                    nodes_to_heal.push((nodes, batch));
                    downloads_success += 1;
                    peers.snap_scheduler.record_success(
                        peer_id,
                        verified_bytes,
                        rtt,
                        Instant::now(),
                    );
                    SNAP_TELEMETRY.record_verified_network_bytes(verified_bytes);
                    peers.peer_table.record_success(peer_id)?;
                }
                // If the peers failed to respond, reschedule the task by adding the batch to the paths vector
                Err(err) => {
                    paths.extend(batch.into_iter().map(DepthOrderedMetadata));
                    downloads_fail += 1;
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
                }
            }
        }

        // Backpressure: while the pending-parents map is at its soft limit,
        // stop dispatching new downloads and let in-flight requests drain it.
        // Because `paths` is a max-heap by depth, in-flight work is the
        // deepest available — exactly what cascades commits up through
        // `healing_queue` and frees entries fastest.
        //
        // The `inflight_tasks == 0` escape hatch is required: only in-flight
        // responses drain `healing_queue` via `commit_node` cascades. Without
        // it, reaching `inflight_tasks == 0 && healing_queue >= SOFT_LIMIT`
        // would spin with nothing in-flight to refill the channel.
        if !is_stale {
            let gate_open = healing_queue.len() < HEALING_QUEUE_SOFT_LIMIT || inflight_tasks == 0;
            if gate_open {
                let batch_size = paths.len().min(NODE_BATCH_SIZE);
                let mut batch: Vec<RequestMetadata> = Vec::with_capacity(batch_size);
                for _ in 0..batch_size {
                    match paths.pop() {
                        Some(DepthOrderedMetadata(req)) => batch.push(req),
                        None => break,
                    }
                }
                if !batch.is_empty() {
                    longest_path_seen = usize::max(
                        batch
                            .iter()
                            .map(|request_metadata| request_metadata.path.len())
                            .max()
                            .unwrap_or_default(),
                        longest_path_seen,
                    );
                    let Some((peer_id, connection, permit, tuning, sched_guard)) = peers
                        .select_snap_peer(&SNAP1_ONLY_CAPABILITIES)
                        .await
                        .inspect_err(|err| {
                            debug!(err=?err, "Error requesting a peer to perform state healing")
                        })
                        .unwrap_or(None)
                    else {
                        // If there are no peers available, re-add the batch to the paths vector, and continue
                        paths.extend(batch.into_iter().map(DepthOrderedMetadata));

                        // Log ~ once every 10 seconds
                        if logged_no_free_peers_count == 0 {
                            trace!("We are missing peers in heal_state_trie");
                            logged_no_free_peers_count = 1000;
                        }
                        logged_no_free_peers_count -= 1;

                        // With no peer to send the batch to, nothing else ends the pass, so
                        // the deadline is checked here too: a stale pass returns and the next
                        // cycle picks a new pivot.
                        if current_unix_time() > staleness_timestamp {
                            is_stale = true;
                        }

                        // Sleep a bit to avoid busy polling
                        let wait_start = Instant::now();
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        SNAP_TELEMETRY.record_wait_peer(wait_start.elapsed());
                        continue;
                    };

                    let tx = task_sender.clone();
                    inflight_tasks += 1;

                    tokio::spawn(async move {
                        let started = Instant::now();
                        // TODO: check errors to determine whether the current block is stale
                        let response = request_state_trienodes_tuned(
                            connection,
                            permit,
                            state_root,
                            batch.clone(),
                            tuning.response_bytes,
                            tuning.timeout,
                        )
                        .await;
                        drop(sched_guard);
                        let rtt = started.elapsed();
                        // TODO: add error handling
                        tx.send((peer_id, response, rtt, batch)).await.inspect_err(
                            |err| debug!(error=?err, "Failed to send state trie nodes response"),
                        )
                    });
                }
            } else {
                backpressure_stalls += 1;
            }
        }

        // If there is at least one "batch" of nodes to heal, heal it
        if let Some((nodes, batch)) = nodes_to_heal.pop() {
            heals_per_cycle += 1;
            let return_paths = heal_state_batch(
                batch,
                nodes,
                store.clone(),
                &mut healing_queue,
                &mut nodes_to_write,
            )
            .inspect_err(|err| {
                debug!(error=?err, "We have found a sync error while trying to write to DB a batch")
            })?;
            paths.extend(return_paths.into_iter().map(DepthOrderedMetadata));
        }

        let is_done = paths.is_empty() && nodes_to_heal.is_empty() && inflight_tasks == 0;

        if nodes_to_write.len() > 100_000 || is_done || is_stale {
            // PERF: reuse buffers?
            let to_write = std::mem::take(&mut nodes_to_write);
            let store = store.clone();
            // NOTE: we keep only a single task in the background to avoid out of order deletes
            if !db_joinset.is_empty()
                && let Some(result) = db_joinset.join_next().await
            {
                result??;
            }
            let write_guard = match &cycle_barrier {
                Some(b) => Some(b.clone().read_owned().await),
                None => None,
            };
            db_joinset.spawn_blocking(move || -> Result<(), SyncError> {
                let _guard = write_guard;
                let mut encoded_to_write = BTreeMap::new();
                for (path, node) in to_write {
                    for i in 0..path.len() {
                        encoded_to_write.insert(path.slice(0, i), vec![]);
                    }
                    encoded_to_write.insert(path, node.encode_to_vec());
                }
                let trie_db = store.open_direct_state_trie(EMPTY_TRIE_HASH)?;
                let db = trie_db.db();
                // PERF: use put_batch_no_alloc (note that it needs to remove nodes too)
                let write_start = Instant::now();
                db.put_batch(encoded_to_write.into_iter().collect())?;
                SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
                Ok(())
            });
        }

        // End loop if we have no more paths to fetch nor nodes to heal and no inflight tasks
        if is_done {
            debug!("Nothing more to heal found");
            for result in db_joinset.join_all().await {
                result?;
            }
            break;
        }

        // We check with a clock if we are stale
        if !is_stale && current_unix_time() > staleness_timestamp {
            debug!("state healing is stale");
            is_stale = true;
        }

        if is_stale && nodes_to_heal.is_empty() && inflight_tasks == 0 {
            debug!("Finished inflight tasks");
            for result in db_joinset.join_all().await {
                result?;
            }
            break;
        }
    }
    debug!("State Healing stopped, signaling storage healer");
    // Save paths for the next cycle. If there are no paths left, clear it in case pivot becomes stale during storage
    // Send empty batch to signal that no more batches are incoming
    // bytecode_sender.send(vec![]).await?;
    // bytecode_fetcher_handle.await??;
    Ok(paths.is_empty())
}

/// Receives a set of state trie paths, fetches their respective nodes, stores them,
/// and returns their children paths and the paths that couldn't be fetched so they can be returned to the queue
fn heal_state_batch(
    mut batch: Vec<RequestMetadata>,
    nodes: Vec<Node>,
    store: Store,
    healing_queue: &mut StateHealingQueue,
    nodes_to_write: &mut Vec<(Nibbles, Node)>, // TODO: change tuple to struct
) -> Result<Vec<RequestMetadata>, SyncError> {
    let trie = store.open_direct_state_trie(EMPTY_TRIE_HASH)?;
    for node in nodes.into_iter() {
        let path = batch.remove(0);
        let (pending_children_count, pending_children) =
            node_pending_children(&node, &path.path, trie.db())?;
        batch.extend(pending_children);
        if pending_children_count == 0 {
            commit_node(
                node,
                &path.path,
                &path.parent_path,
                healing_queue,
                nodes_to_write,
            )?;
        } else {
            let entry = HealingQueueEntry {
                node,
                pending_children_count,
                parent_path: path.parent_path.clone(),
            };
            healing_queue.insert(path.path.clone(), entry);
        }
    }
    Ok(batch)
}

#[allow(clippy::arithmetic_side_effects)]
fn commit_node(
    node: Node,
    path: &Nibbles,
    parent_path: &Nibbles,
    healing_queue: &mut StateHealingQueue,
    nodes_to_write: &mut Vec<(Nibbles, Node)>,
) -> Result<(), SyncError> {
    nodes_to_write.push((path.clone(), node));

    if parent_path == path {
        return Ok(()); // Case where we're saving the root
    }

    let mut healing_queue_entry = healing_queue.remove(parent_path).ok_or_else(|| {
        SyncError::HealingQueueInconsistency(format!("{parent_path:?}"), format!("{path:?}"))
    })?;

    healing_queue_entry.pending_children_count -= 1;
    if healing_queue_entry.pending_children_count == 0 {
        commit_node(
            healing_queue_entry.node,
            parent_path,
            &healing_queue_entry.parent_path,
            healing_queue,
            nodes_to_write,
        )?;
    } else {
        healing_queue.insert(parent_path.clone(), healing_queue_entry);
    }
    Ok(())
}

/// Returns the partial paths to the node's children if they are not already part of the trie state
#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
pub fn node_pending_children(
    node: &Node,
    path: &Nibbles,
    trie_state: &dyn TrieDB,
) -> Result<(usize, Vec<RequestMetadata>), TrieError> {
    let mut paths: Vec<RequestMetadata> = Vec::new();
    let mut pending_children_count: usize = 0;
    match &node {
        Node::Branch(node) => {
            for (index, child) in node.choices.iter().enumerate() {
                let child_path = path.clone().append_new(index as u8);
                if !child.is_valid() {
                    continue;
                }
                let validity = child
                    .get_node_checked(trie_state, child_path.clone())
                    .inspect_err(|_| {
                        debug!("Malformed data when doing get child of a branch node")
                    })?
                    .is_some();
                if validity {
                    continue;
                }

                pending_children_count += 1;
                paths.extend(vec![RequestMetadata {
                    hash: child.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
                    path: child_path,
                    parent_path: path.clone(),
                }]);
            }
        }
        Node::Extension(node) => {
            let child_path = path.concat(&node.prefix);
            if !node.child.is_valid() {
                return Ok((0, vec![]));
            }
            let validity = node
                .child
                .get_node_checked(trie_state, child_path.clone())
                .inspect_err(|_| debug!("Malformed data when doing get child of a branch node"))?
                .is_some();
            if validity {
                return Ok((0, vec![]));
            }
            pending_children_count += 1;

            paths.extend(vec![RequestMetadata {
                hash: node
                    .child
                    .compute_hash(&NativeCrypto)
                    .finalize(&NativeCrypto),
                path: child_path,
                parent_path: path.clone(),
            }]);
        }
        _ => {}
    }
    Ok((pending_children_count, paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    use ethrex_blockchain::Blockchain;
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;
    use tokio_util::task::TaskTracker;

    use crate::{
        network::P2PContext,
        peer_table::{PeerTableServer, TARGET_PEERS},
        rlpx::initiator::RLPxInitiator,
        types::{NetworkConfig, Node},
    };

    async fn peerless_handler(store: Store) -> PeerHandler {
        let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store.clone());
        let local_node = Node::new(
            "127.0.0.1".parse().expect("valid address"),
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
            Arc::new(Blockchain::for_test_harness(store)),
            String::new(),
            None,
            1000,
            100.0,
        )
        .expect("p2p context");
        PeerHandler::new(
            peer_table,
            RLPxInitiator::spawn_on_thread(context)
                .await
                .expect("spawn the RLPx initiator thread"),
        )
    }

    /// With no peer to heal from, a pass past its deadline must still end, so the sync can
    /// move to a new pivot.
    #[tokio::test]
    async fn state_healing_without_peers_stops_at_the_deadline() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let peers = peerless_handler(store.clone()).await;
        let collector_dir = tempfile::tempdir().expect("temp dir");
        let mut code_hash_collector = CodeHashCollector::new(collector_dir.path().to_path_buf());
        let mut storage_accounts = AccountStorageRoots::default();
        let mut global_leafs_healed = 0;

        let healing = heal_state_trie_wrap(
            H256::repeat_byte(0x11),
            store,
            &peers,
            current_unix_time().saturating_sub(1),
            &mut global_leafs_healed,
            &mut storage_accounts,
            &mut code_hash_collector,
        );
        let done = tokio::time::timeout(Duration::from_secs(10), healing)
            .await
            .expect("healing returns once its deadline has passed")
            .expect("healing does not fail");
        assert!(!done, "nothing was healed");
    }

    fn metadata_at_depth(depth: usize) -> RequestMetadata {
        RequestMetadata {
            hash: H256::zero(),
            path: Nibbles::from_bytes(&vec![0u8; depth.div_ceil(2)]).slice(0, depth),
            parent_path: Nibbles::default(),
        }
    }

    #[test]
    fn binary_heap_pops_deepest_first() {
        let depths = [1usize, 5, 3, 2, 4, 0, 7, 6];
        let mut heap: BinaryHeap<DepthOrderedMetadata> = depths
            .iter()
            .map(|&d| DepthOrderedMetadata(metadata_at_depth(d)))
            .collect();

        let mut popped = Vec::new();
        while let Some(DepthOrderedMetadata(req)) = heap.pop() {
            popped.push(req.path.len());
        }

        let mut expected: Vec<usize> = depths.to_vec();
        expected.sort_by(|a, b| b.cmp(a));
        assert_eq!(popped, expected);
    }

    #[test]
    fn equal_depth_pops_without_panic() {
        let mut heap: BinaryHeap<DepthOrderedMetadata> = (0..10)
            .map(|_| DepthOrderedMetadata(metadata_at_depth(4)))
            .collect();
        let mut count = 0;
        while heap.pop().is_some() {
            count += 1;
        }
        assert_eq!(count, 10);
    }
}
