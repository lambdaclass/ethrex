#[cfg(feature = "l2")]
use crate::rlpx::l2::l2_connection::P2PBasedContext;
#[cfg(not(feature = "l2"))]
#[derive(Clone, Debug)]
pub struct P2PBasedContext;
use crate::{
    discovery::{DiscoveryConfig, DiscoveryServer, DiscoveryServerError},
    metrics::{CurrentStepValue, METRICS},
    peer_table::{PeerData, PeerTable, PeerTableServerProtocol as _},
    rlpx::{
        connection::server::{PeerConnBroadcastSender, PeerConnection},
        message::Message,
        p2p::SUPPORTED_SNAP_CAPABILITIES,
    },
    snap::telemetry::{SNAP_TELEMETRY, SnapTelemetrySnapshot},
    tx_broadcaster::{TxBroadcaster, TxBroadcasterError},
    types::{LocalNode, NetworkConfig, Node, NodeError, SharedLocalNode},
};
use ethrex_blockchain::Blockchain;
use ethrex_common::H256;
use ethrex_common::types::ForkId;
use ethrex_storage::Store;
use secp256k1::SecretKey;
use spawned_concurrency::tasks::ActorRef;
use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::Ordering},
    time::Duration,
};
use tokio::net::{TcpListener, TcpSocket, UdpSocket};
use tokio::sync::{Notify, futures::OwnedNotified, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, error, info};

pub const MAX_MESSAGES_TO_BROADCAST: usize = 100000;

#[derive(Clone, Debug)]
pub struct P2PContext {
    pub tracker: TaskTracker,
    pub signer: SecretKey,
    pub table: PeerTable,
    pub storage: Store,
    pub blockchain: Arc<Blockchain>,
    pub(crate) broadcast: PeerConnBroadcastSender,
    /// Startup copy of the local node identity used only as the self-connection guard.
    /// Not live-updated; use SharedLocalNode for the current identity.
    pub local_node: Node,
    /// Network addressing configuration: bind vs. external addresses.
    pub network_config: NetworkConfig,
    pub client_version: String,
    #[cfg(feature = "l2")]
    pub based_context: Option<P2PBasedContext>,
    pub tx_broadcaster: ActorRef<TxBroadcaster>,
    pub initial_lookup_interval: f64,
    /// Caps concurrent INBOUND connections (including pre-handshake) so a flood of inbound
    /// dials can't accumulate connection actors/sockets without bound. Each inbound connection
    /// actor holds a permit for its lifetime; the permit is released when the actor is dropped.
    pub(crate) inbound_admission: Arc<tokio::sync::Semaphore>,
    /// Shared FIFO concurrency limiter and shutdown drainer for blocking snap serving jobs
    /// across all inbound and outbound peer connections (`GetAccountRange`, `GetStorageRanges`,
    /// `GetByteCodes`, `GetTrieNodes`, and `Snap2GetBlockAccessLists`).
    pub(crate) snap_serving_limiter: crate::snap::SnapServingLimiter,
    /// Shared FIFO concurrency limiter and shutdown drainer for expensive ETH/68–71 serving
    /// jobs (`GetBlockHeaders`, `GetBlockBodies`, `GetReceipts68/69/70`, `GetBlockAccessLists`).
    pub(crate) eth_serving_limiter: crate::rlpx::serving_limiter::BlockingServingLimiter,
    /// Dedicated 1-permit FIFO limiter for outbound eth/72 `GetCells` serving so CPU-heavy
    /// KZG cell expansion cannot consume DB-serving slots.
    pub(crate) cells_serving_limiter: crate::rlpx::serving_limiter::BlockingServingLimiter,
    /// Node-wide FIFO concurrency limiter and bounded queue for regular P2P transaction
    /// admission (`Message::Transactions` and regular branches of `PooledTransactions{,72}`).
    /// Kept independent of `kzg_verify_limiter()`.
    pub(crate) tx_admission_limiter: crate::rlpx::tx_admission::TxAdmissionLimiter,
    /// Node-wide shutdown token; each established connection derives a child token so node
    /// shutdown cancels queued and in-flight serving and admission across all connections.
    pub(crate) shutdown: CancellationToken,
    /// How far [`start_network`] and [`Self::stop_discovery`] have got. Shared by every clone
    /// of the context, so the clone a caller kept can stop the discovery another one started.
    pub(crate) discovery: Arc<Mutex<DiscoveryLifecycle>>,
}

/// The life of the one discovery server a [`P2PContext`] runs.
///
/// `Idle -> Starting -> Running -> Stopped`. A start that fails goes back to `Idle`, unless a
/// stop was requested meanwhile. `Stopped` is final, and reached from every other state.
#[derive(Debug, Default)]
pub(crate) enum DiscoveryLifecycle {
    #[default]
    Idle,
    /// [`start_network`] is running, and has no server to hand over yet.
    Starting {
        /// Notified when the start leaves this state, however it ends.
        finished: Arc<Notify>,
        /// Set by [`P2PContext::stop_discovery`]: the start stops the server it spawns instead
        /// of handing it over.
        stop_requested: bool,
    },
    Running(ActorRef<DiscoveryServer>),
    /// Holds the server that ran, if any: it was told to stop, but may still be handling its
    /// last message.
    Stopped(Option<ActorRef<DiscoveryServer>>),
}

/// The start [`start_network`] has in progress. Dropping it before [`Self::finish`] undoes the
/// claim, so a start that fails or is cancelled leaves nothing for a later one to trip over.
struct DiscoveryStart<'a> {
    context: &'a P2PContext,
    finished: Arc<Notify>,
}

impl<'a> DiscoveryStart<'a> {
    /// Claims the start for the caller. Fails when another start came first, whether it is still
    /// in progress or done, and once discovery was told to stop, even if that start has yet to
    /// act on it.
    fn claim(context: &'a P2PContext) -> Result<Self, NetworkError> {
        let mut lifecycle = context.lock_discovery();
        match *lifecycle {
            DiscoveryLifecycle::Idle => {}
            DiscoveryLifecycle::Starting {
                stop_requested: false,
                ..
            }
            | DiscoveryLifecycle::Running(_) => return Err(NetworkError::AlreadyStarted),
            DiscoveryLifecycle::Starting {
                stop_requested: true,
                ..
            }
            | DiscoveryLifecycle::Stopped(_) => return Err(NetworkError::Shutdown),
        }
        let finished = Arc::new(Notify::new());
        *lifecycle = DiscoveryLifecycle::Starting {
            finished: Arc::clone(&finished),
            stop_requested: false,
        };
        Ok(Self { context, finished })
    }

    /// Hands over the spawned server, and calls `spawn_tasks` to spawn the tasks that go with it.
    /// Returns `false` when a stop was requested meanwhile: the server has been told to stop,
    /// `spawn_tasks` was not called, and the network must not start.
    ///
    /// `spawn_tasks` runs under the lifecycle lock, so it must not block or take that lock. A stop
    /// takes the lock too: it comes either before the tasks, and none is spawned, or after all of
    /// them. None can be spawned once [`P2PContext::stop_discovery`] has returned `true`.
    fn finish(self, server: ActorRef<DiscoveryServer>, spawn_tasks: impl FnOnce()) -> bool {
        let mut lifecycle = self.context.lock_discovery();
        let stop_requested = matches!(
            *lifecycle,
            DiscoveryLifecycle::Starting {
                stop_requested: true,
                ..
            }
        );
        *lifecycle = if stop_requested {
            server.child_handle().stop();
            DiscoveryLifecycle::Stopped(Some(server))
        } else {
            spawn_tasks();
            DiscoveryLifecycle::Running(server)
        };
        // Released here because dropping `self` takes it again.
        drop(lifecycle);
        !stop_requested
    }
}

impl Drop for DiscoveryStart<'_> {
    fn drop(&mut self) {
        let mut lifecycle = self.context.lock_discovery();
        // Any other state means `finish` ran.
        if let DiscoveryLifecycle::Starting { stop_requested, .. } = *lifecycle {
            *lifecycle = if stop_requested {
                DiscoveryLifecycle::Stopped(None)
            } else {
                DiscoveryLifecycle::Idle
            };
        }
        drop(lifecycle);
        self.finished.notify_waiters();
    }
}

/// Max concurrent inbound connections (peer_table TARGET_PEERS = 100, plus headroom for
/// pre-handshake churn and short-lived overlap).
const MAX_INBOUND_CONNECTIONS: usize = 150;

/// Computes the node-wide concurrent snap/eth serving cap from the host's fast CPU count:
/// `(fast_cpus / 3).clamp(1, 4)` (`2` on 6-thread hosts, `4` on 16-thread hosts).
pub(crate) fn snap_serving_permits_for_cpus(fast_cpus: usize) -> usize {
    (fast_cpus / 3).clamp(1, 4)
}

/// Default node-wide concurrent snap/eth serving cap for this host.
pub(crate) fn default_snap_serving_permits() -> usize {
    snap_serving_permits_for_cpus(ethrex_common::utils::effective_fast_cpus())
}

/// Dedicated 1-permit cap for outbound eth/72 `GetCells` serving.
pub(crate) const CELLS_SERVING_PERMITS: usize = 1;

impl P2PContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        local_node: Node,
        network_config: NetworkConfig,
        tracker: TaskTracker,
        signer: SecretKey,
        peer_table: PeerTable,
        storage: Store,
        blockchain: Arc<Blockchain>,
        client_version: String,
        based_context: Option<P2PBasedContext>,
        tx_broadcasting_time_interval: u64,
        lookup_interval: f64,
    ) -> Result<Self, NetworkError> {
        let (channel_broadcast_send_end, _) = tokio::sync::broadcast::channel::<(
            tokio::task::Id,
            Arc<Message>,
        )>(MAX_MESSAGES_TO_BROADCAST);

        let tx_broadcaster = TxBroadcaster::spawn(
            peer_table.clone(),
            blockchain.clone(),
            tx_broadcasting_time_interval,
        )
        .inspect_err(|e| {
            error!("Failed to start Tx Broadcaster: {e}");
        })?;

        #[cfg(not(feature = "l2"))]
        let _ = &based_context;

        Ok(P2PContext {
            local_node,
            network_config,
            tracker,
            signer,
            table: peer_table,
            storage,
            blockchain,
            broadcast: channel_broadcast_send_end,
            client_version,
            #[cfg(feature = "l2")]
            based_context,
            tx_broadcaster,
            initial_lookup_interval: lookup_interval,
            inbound_admission: Arc::new(tokio::sync::Semaphore::new(MAX_INBOUND_CONNECTIONS)),
            snap_serving_limiter: crate::snap::SnapServingLimiter::new(
                default_snap_serving_permits(),
            ),
            eth_serving_limiter: crate::rlpx::serving_limiter::BlockingServingLimiter::new(
                default_snap_serving_permits(),
            ),
            cells_serving_limiter: crate::rlpx::serving_limiter::BlockingServingLimiter::new(
                CELLS_SERVING_PERMITS,
            ),
            tx_admission_limiter: crate::rlpx::tx_admission::TxAdmissionLimiter::for_cpus(
                ethrex_common::utils::effective_fast_cpus(),
            ),
            shutdown: CancellationToken::new(),
            discovery: Arc::default(),
        })
    }

    /// Closes snap serving, ETH serving, `GetCells` serving, and regular P2P transaction
    /// admission, and cancels all connection-scoped tokens immediately (non-blocking) so
    /// active blocking workers begin unwinding right away.
    pub fn begin_snap_serving_shutdown(&self) {
        self.shutdown.cancel();
        self.snap_serving_limiter.close();
        self.eth_serving_limiter.close();
        self.cells_serving_limiter.close();
        self.tx_admission_limiter.close();
    }

    /// Waits for all admitted blocking P2P serving and regular transaction admission jobs
    /// to finish (bounded by `timeout`). Returns `true` iff all four limiters drained before
    /// `timeout`.
    pub async fn drain_snap_serving(&self, timeout: Duration) -> bool {
        let (snap_ok, eth_ok, cells_ok, tx_ok) = tokio::join!(
            self.snap_serving_limiter.drain(timeout),
            self.eth_serving_limiter.drain(timeout),
            self.cells_serving_limiter.drain(timeout),
            self.tx_admission_limiter.drain(timeout),
        );
        snap_ok && eth_ok && cells_ok && tx_ok
    }

    /// Cancels all connection-scoped snap serving tokens, closes the shared snap serving
    /// limiter, and drains admitted blocking snap jobs (bounded by `timeout`) so no snap
    /// serving worker outlives shutdown or holds storage handles during DB flush.
    pub async fn shutdown_snap_serving(&self, timeout: Duration) -> bool {
        self.begin_snap_serving_shutdown();
        self.drain_snap_serving(timeout).await
    }

    /// Stops discovery for good and waits for it to exit (bounded by `timeout`). Returns `true`
    /// once it has, or when it never started: from then on discovery no longer changes the local
    /// ENR, and with this context [`start_network`] spawns no task and accepts no new start.
    ///
    /// A [`start_network`] in progress is waited for too: it stops the server it was starting and
    /// fails with [`NetworkError::Shutdown`].
    ///
    /// A message being handled runs to its end, and may still update the ENR; messages still
    /// queued are dropped. On `false` that last message, or the start in progress, has not
    /// finished yet, and both may still update the ENR. Calling again waits for them again.
    pub async fn stop_discovery(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            if let Some(start_finished) = self.request_discovery_stop() {
                start_finished.await;
            }
            // Read after the wait: the start may have left a server behind.
            let server = match &*self.lock_discovery() {
                DiscoveryLifecycle::Stopped(server) => server.clone(),
                _ => None,
            };
            if let Some(server) = server {
                server.wait_exit().await;
            }
        })
        .await
        .is_ok()
    }

    /// Tells discovery to stop, without waiting. Returns what to wait for when a start is in
    /// progress: only that start can stop the server it is about to spawn.
    fn request_discovery_stop(&self) -> Option<OwnedNotified> {
        let mut lifecycle = self.lock_discovery();
        match &mut *lifecycle {
            DiscoveryLifecycle::Idle => *lifecycle = DiscoveryLifecycle::Stopped(None),
            DiscoveryLifecycle::Starting {
                finished,
                stop_requested,
            } => {
                *stop_requested = true;
                // Created under the lock, so the notification cannot come before it and be lost.
                return Some(Arc::clone(finished).notified_owned());
            }
            DiscoveryLifecycle::Running(server) => {
                server.child_handle().stop();
                let server = server.clone();
                *lifecycle = DiscoveryLifecycle::Stopped(Some(server));
            }
            DiscoveryLifecycle::Stopped(_) => {}
        }
        None
    }

    fn lock_discovery(&self) -> MutexGuard<'_, DiscoveryLifecycle> {
        self.discovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    #[error("Failed to start discovery server: {0}")]
    DiscoveryError(#[from] DiscoveryServerError),
    #[error("Failed to start Tx Broadcaster: {0}")]
    TxBroadcasterError(#[from] TxBroadcasterError),
    #[error("Failed to bind UDP socket: {0}")]
    UdpSocketError(std::io::Error),
    #[error("Failed to build the local node record: {0}")]
    LocalNodeRecordError(#[from] NodeError),
    #[error("The network was already started with this context")]
    AlreadyStarted,
    #[error("Discovery was stopped with this context, so the network cannot start")]
    Shutdown,
}

/// Adds what this node announces about itself to the record in `local_node`:
/// our own EIP-2124 fork id and the `snap` entry.
///
/// Done here rather than inside discovery, which has no say in what this node
/// announces about itself.
///
/// An edit on top of the record the slot holds, not a rebuild. The initializer
/// seeds the slot with a `seq` past the one persisted at the last shutdown, so
/// the served `seq` keeps growing across restarts instead of falling back to
/// [`INITIAL_ENR_SEQ`](crate::types::INITIAL_ENR_SEQ), and entries a consumer
/// set before the network started survive. `signer` must own the record.
///
/// A chain that cannot supply a fork id leaves the entry out instead of failing
/// startup. The record is still usable for discovery, and a peer that requires
/// `eth` simply passes us over until we republish with it. A record we cannot
/// sign is different, and is reported.
///
/// Every connection offers snap (see
/// [`advertised_snap_capabilities`](crate::rlpx::p2p::advertised_snap_capabilities)),
/// so the record always carries the `snap` entry, listing the served versions
/// (ethereum/devp2p#286). DNS discovery lists such as the EIP-1459 `snap.*` trees
/// select snap servers by this entry.
pub(crate) fn advertise_local_entries(
    local_node: &SharedLocalNode,
    fork_id: Option<ForkId>,
    signer: &SecretKey,
) -> Result<Arc<LocalNode>, NodeError> {
    local_node.edit_record(signer, |entries| {
        entries.set_eth(fork_id.clone());
        entries.set_snap(Some(vec![1, 2]));
    })
}

/// The record [`advertise_local_entries`] makes of a fresh record for `node`,
/// signed at [`INITIAL_ENR_SEQ`](crate::types::INITIAL_ENR_SEQ).
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn local_node_record(
    node: &Node,
    fork_id: Option<ForkId>,
    signer: &SecretKey,
) -> Result<crate::types::NodeRecord, NodeError> {
    let record = crate::types::NodeRecord::from_node(node, crate::types::INITIAL_ENR_SEQ, signer)?;
    let local_node = SharedLocalNode::new(LocalNode {
        node: node.clone(),
        record,
    });
    Ok(advertise_local_entries(&local_node, fork_id, signer)?
        .record
        .clone())
}

/// Starts discovery, serving the record in `shared_local_node`, and the P2P listener.
///
/// A context starts its network once. Another start, while one is in progress or after it
/// succeeded, fails with [`NetworkError::AlreadyStarted`], and one after
/// [`P2PContext::stop_discovery`] was called, even if it timed out, fails with
/// [`NetworkError::Shutdown`]. Both are refused before a socket is bound or `shared_local_node` is
/// edited.
///
/// A start still in progress when `stop_discovery` is called stops the server it spawned, and
/// fails with [`NetworkError::Shutdown`] too. One that fails for any other reason can be tried
/// again.
pub async fn start_network(
    context: P2PContext,
    bootnodes: Vec<Node>,
    config: DiscoveryConfig,
    shared_local_node: SharedLocalNode,
) -> Result<(), NetworkError> {
    // Before anything else: a start that is going to be refused must not touch the socket or the
    // record that a running discovery uses.
    let start = DiscoveryStart::claim(&context)?;

    let udp_socket = Arc::new(
        UdpSocket::bind(context.network_config.bind_udp_addr())
            .await
            .map_err(NetworkError::UdpSocketError)?,
    );

    // Read once, so the refresh channel below is seeded with the exact fork id
    // the ENR advertises: a second storage read could straddle a fork crossing,
    // and a seed the ENR never carried is a change the refresh would never see.
    let initial_fork_id = context.storage.get_fork_id().await.ok();
    // Discovery serves straight from the shared slot, so this is the record
    // peers get, and the one RPC and shutdown read back. The slot was seeded
    // from `context.local_node`, so the endpoint already matches it.
    advertise_local_entries(&shared_local_node, initial_fork_id.clone(), &context.signer)?;

    // The ENR's `eth` entry is only correct for the fork the chain is on. Nothing
    // recomputed it after startup, so once the chain crossed a fork we kept
    // advertising the old fork id and geth's dial-candidate filter
    // (`NewNodeFilter`) dropped us. Publish it on a channel instead: this layer
    // decides what the node announces, discovery only republishes.
    let (fork_id_tx, fork_id_rx) = watch::channel(initial_fork_id);

    #[cfg(feature = "ethrexdb")]
    let seed_snap = context.storage.is_inline_merkle_v2()
        && (config.discv4_enabled || config.discv5_enabled)
        && context.storage.get_chain_config().chain_id == 1
        && !context.blockchain.is_synced();
    let discovery = DiscoveryServer::spawn(
        shared_local_node,
        context.signer,
        udp_socket,
        context.table.clone(),
        bootnodes,
        config,
        fork_id_rx,
    )
    .await
    .inspect_err(|e| {
        error!("Failed to start discovery server: {e}");
    })?;
    // Only once discovery runs: a refused start must not leave a task behind.
    let spawn_tasks = || {
        spawn_fork_id_publisher(&context, fork_id_tx);

        #[cfg(feature = "ethrexdb")]
        if seed_snap {
            let table = context.table.clone();
            let blockchain = context.blockchain.clone();
            let shutdown = context.shutdown.clone();
            context.tracker.spawn(async move {
                tokio::select! {
                    _ = shutdown.cancelled() => {},
                    _ = crate::discovery::snap_dns::bootstrap_and_maintain(table, blockchain) => {},
                }
            });
        }
        context.tracker.spawn(serve_p2p_requests(context.clone()));
    };
    if !start.finish(discovery.clone(), spawn_tasks) {
        discovery.wait_exit().await;
        return Err(NetworkError::Shutdown);
    }

    Ok(())
}

pub(crate) async fn serve_p2p_requests(context: P2PContext) {
    let tcp_addr = context.network_config.bind_tcp_addr();
    let listener = match listener(tcp_addr) {
        Ok(result) => result,
        Err(e) => {
            error!("Error opening tcp socket at {tcp_addr}: {e}. Stopping p2p server");
            return;
        }
    };
    serve_p2p_requests_on(context, listener).await;
}

pub(crate) async fn serve_p2p_requests_on(context: P2PContext, listener: TcpListener) {
    let tcp_addr = listener
        .local_addr()
        .unwrap_or_else(|_| context.network_config.bind_tcp_addr());
    let external_tcp_addr = context.local_node.tcp_addr();
    loop {
        let (stream, peer_addr) = match listener.accept().await {
            Ok(result) => result,
            Err(e) => {
                error!("Error receiving data from tcp socket {tcp_addr}: {e}. Stopping p2p server");
                return;
            }
        };

        if external_tcp_addr == peer_addr {
            // Ignore connections from self
            continue;
        }

        // Bound concurrent inbound connections: if we're at capacity, drop this one instead
        // of letting connection actors/sockets accumulate. The permit is moved into the
        // connection actor and released when the actor is dropped.
        let permit = match context.inbound_admission.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                tracing::debug!(peer = %peer_addr, "Inbound connection cap reached, dropping connection");
                continue;
            }
        };

        let _ = PeerConnection::spawn_as_receiver(context.clone(), peer_addr, stream, permit);
    }
}

fn listener(tcp_addr: SocketAddr) -> Result<TcpListener, io::Error> {
    let tcp_socket = match tcp_addr {
        SocketAddr::V4(_) => TcpSocket::new_v4(),
        SocketAddr::V6(_) => TcpSocket::new_v6(),
    }?;
    tcp_socket.set_reuseport(true).ok();
    tcp_socket.set_reuseaddr(true).ok();
    tcp_socket.bind(tcp_addr)?;

    tcp_socket.listen(50)
}

pub async fn periodically_show_peer_stats(blockchain: Arc<Blockchain>, peer_table: PeerTable) {
    periodically_show_peer_stats_during_syncing(blockchain, &peer_table).await;
    periodically_show_peer_stats_after_sync(&peer_table).await;
}

/// Tracks metric values at phase start and from the previous interval for rate calculations
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PhaseCounters {
    headers: u64,
    accounts: u64,
    accounts_inserted: u64,
    storage: u64,
    storage_inserted: u64,
    healed_accounts: u64,
    healed_storage: u64,
    bytecodes: u64,
}

impl PhaseCounters {
    fn capture_current() -> Self {
        Self {
            headers: METRICS.downloaded_headers.get(),
            accounts: METRICS.downloaded_account_tries.load(Ordering::Relaxed),
            accounts_inserted: METRICS.account_tries_inserted.load(Ordering::Relaxed),
            storage: METRICS.storage_leaves_downloaded.get(),
            storage_inserted: METRICS.storage_leaves_inserted.get(),
            healed_accounts: METRICS
                .global_state_trie_leafs_healed
                .load(Ordering::Relaxed),
            healed_storage: METRICS
                .global_storage_tries_leafs_healed
                .load(Ordering::Relaxed),
            bytecodes: METRICS.downloaded_bytecodes.load(Ordering::Relaxed),
        }
    }
}

/// Whether this process has run a sync: a sync step is set, or a sync counter moved.
fn sync_activity_recorded() -> bool {
    recorded_sync_activity(METRICS.current_step.get(), PhaseCounters::capture_current())
}

/// [`sync_activity_recorded`] with the step and counters given.
fn recorded_sync_activity(step: CurrentStepValue, counters: PhaseCounters) -> bool {
    step != CurrentStepValue::None || counters != PhaseCounters::default()
}

#[allow(clippy::as_conversions)]
pub async fn periodically_show_peer_stats_during_syncing(
    blockchain: Arc<Blockchain>,
    peer_table: &PeerTable,
) {
    let start = std::time::Instant::now();
    let sync_start_telemetry = SNAP_TELEMETRY.snapshot();
    let mut phases = PhaseTracker::new(start);
    let mut last_interval_time = std::time::Instant::now();
    let mut prev_telemetry = sync_start_telemetry;
    let mut sync_started_logged = false;

    // Track metrics from previous interval for rate calculations, and when they were taken
    let mut prev_interval = PhaseCounters::default();
    let mut prev_interval_at = std::time::Instant::now();

    loop {
        if blockchain.is_synced() {
            // A sync can start and finish between two samples, before the started banner is
            // logged; its counters still tell it apart from a node that already had state.
            if !sync_started_logged && !sync_activity_recorded() {
                info!("Node already has state; following chain via full sync");
                return;
            }
            // The gauges keep the final values of the phase the sync ended in.
            #[cfg(feature = "metrics")]
            push_final_sync_prometheus_metrics(phases.step);
            // Log sync complete summary
            let total_duration = start.elapsed();
            let total_elapsed = format_duration(total_duration);
            let final_telemetry = SNAP_TELEMETRY.snapshot();
            let total_report = final_telemetry.report_since(&sync_start_telemetry, total_duration);
            let headers_downloaded = METRICS.downloaded_headers.get();
            let accounts_downloaded = METRICS.downloaded_account_tries.load(Ordering::Relaxed);
            let storage_downloaded = METRICS.storage_leaves_downloaded.get();
            let bytecodes_downloaded = METRICS.downloaded_bytecodes.load(Ordering::Relaxed);
            let healed_accounts = METRICS
                .global_state_trie_leafs_healed
                .load(Ordering::Relaxed);
            let healed_storage = METRICS
                .global_storage_tries_leafs_healed
                .load(Ordering::Relaxed);

            info!("");
            info!(
                "╭──────────────────────────────────────────────────────────────────────────────╮"
            );
            info!(
                "│ SNAP SYNC COMPLETE                                                           │"
            );
            info!(
                "├──────────────────────────────────────────────────────────────────────────────┤"
            );
            info!("│ {:<76}│", format!("Total time: {}", total_elapsed));
            info!(
                "├──────────────────────────────────────────────────────────────────────────────┤"
            );
            info!(
                "│ Data summary:                                                                │"
            );
            let headers_accounts = format!(
                "  Headers: {:<14} │  Accounts: {}",
                format_thousands(headers_downloaded),
                format_thousands(accounts_downloaded)
            );
            info!("│ {:<76}│", headers_accounts);
            let storage_bytecodes = format!(
                "  Unique slots: {:<10} │  Dedup slots: {} │ Bytecodes: {}",
                format_thousands(storage_downloaded),
                format_thousands(total_report.shared_root_dedup_slots),
                format_thousands(bytecodes_downloaded)
            );
            info!("│ {:<76}│", storage_bytecodes);
            let rates_line = format!(
                "  Rates: {} B/s net │ {} unique/s │ {} persisted/s",
                format_thousands(total_report.network_bytes_per_sec),
                format_thousands(total_report.unique_verified_slots_per_sec),
                format_thousands(total_report.persisted_slots_per_sec),
            );
            info!("│ {:<76}│", rates_line);
            let timing_line = format!(
                "  Time(ms): wait_peer={} verify={} disk={} rebuild={} heal={}",
                total_report.wait_peer_ms,
                total_report.verify_cpu_ms,
                total_report.disk_write_ms,
                total_report.rebuild_ms,
                total_report.healing_ms,
            );
            info!("│ {:<76}│", timing_line);
            let healed = format!(
                "  Healed: {} state paths + {} storage accounts",
                format_thousands(healed_accounts),
                format_thousands(healed_storage)
            );
            info!("│ {:<76}│", healed);
            info!(
                "╰──────────────────────────────────────────────────────────────────────────────╯"
            );
            info!(
                network_bytes_per_sec = total_report.network_bytes_per_sec,
                unique_verified_slots_per_sec = total_report.unique_verified_slots_per_sec,
                persisted_slots_per_sec = total_report.persisted_slots_per_sec,
                shared_root_dedup_slots = total_report.shared_root_dedup_slots,
                wait_peer_ms = total_report.wait_peer_ms,
                verify_cpu_ms = total_report.verify_cpu_ms,
                disk_write_ms = total_report.disk_write_ms,
                rebuild_ms = total_report.rebuild_ms,
                healing_ms = total_report.healing_ms,
                hedges_triggered = total_report.hedges_triggered,
                hedges_won = total_report.hedges_won,
                "Snap sync final separated telemetry"
            );
            return;
        }

        let metrics_enabled = *METRICS.enabled.lock().await;
        if !metrics_enabled {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }

        let current_step = METRICS.current_step.get();
        let peer_number = peer_table.peer_count().await.unwrap_or(0);

        // Log sync started banner when we have valid sync head data
        if !sync_started_logged && current_step != CurrentStepValue::None {
            let sync_head_block = METRICS.sync_head_block.load(Ordering::Relaxed);
            let sync_head_hash = *METRICS.sync_head_hash.lock().await;

            // Only show banner when sync_head data is populated (not genesis/default)
            if sync_head_block > 0 && sync_head_hash != H256::zero() {
                let head_short = format!("{:x}", sync_head_hash);
                let head_short = &head_short[..8.min(head_short.len())];

                info!("");
                info!("╭─────────────────────────────────────────────────────────────╮");
                info!("│ {:<59} │", "SNAP SYNC STARTED");
                let target_content = format!(
                    "Target: {}... (block #{})",
                    head_short,
                    format_thousands(sync_head_block)
                );
                info!("│ {:<59} │", target_content);
                info!("│ {:<59} │", format!("Peers: {}", peer_number));
                info!("╰─────────────────────────────────────────────────────────────╯");
                sync_started_logged = true;
            }
        }

        // Only show phase progress after the SNAP SYNC STARTED banner
        if !sync_started_logged {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }

        // Detect phase transition
        let transition = if current_step == CurrentStepValue::None {
            PhaseTransition::Same
        } else {
            phases.observe(
                current_step,
                std::time::Instant::now(),
                PhaseCounters::capture_current(),
            )
        };
        if let PhaseTransition::Began { ended } = &transition {
            // Log completion of previous phase (if any)
            if let Some(ended) = ended {
                // Force a final progress print so the bar doesn't look incomplete
                let total_elapsed = format_duration(start.elapsed());
                log_phase_progress(
                    ended.step,
                    ended.elapsed,
                    &total_elapsed,
                    peer_number,
                    &prev_interval,
                    prev_interval_at.elapsed(),
                )
                .await;

                log_phase_completion(
                    ended.step,
                    format_duration(ended.elapsed),
                    &phase_metrics(ended.step, &ended.start).await,
                );

                // Emit final metrics for completed phase
                #[cfg(feature = "metrics")]
                push_sync_prometheus_metrics(ended.step);
            }

            // Rates restart with the new phase.
            prev_interval = PhaseCounters::capture_current();
            prev_interval_at = std::time::Instant::now();
        }
        if !matches!(transition, PhaseTransition::Same) {
            // Record phase start timestamp for Grafana elapsed panels. A snap/2
            // download resuming after a catch-up keeps the one it started with.
            #[cfg(feature = "metrics")]
            {
                if matches!(transition, PhaseTransition::Began { .. })
                    || current_step != CurrentStepValue::Snap2DownloadingState
                {
                    let (_, phase_name) = phase_info(current_step);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    ethrex_metrics::sync::METRICS_SYNC
                        .phase_start_timestamp
                        .with_label_values(&[phase_name])
                        .set(now as i64);
                }
            }

            log_phase_separator(current_step);
        }

        // Log phase-specific progress update
        let phase_elapsed = phases.elapsed(std::time::Instant::now());
        let total_elapsed = format_duration(start.elapsed());
        let telemetry_now_ts = std::time::Instant::now();
        let interval_elapsed = telemetry_now_ts.saturating_duration_since(last_interval_time);
        let current_telemetry = SNAP_TELEMETRY.snapshot();

        log_phase_progress(
            current_step,
            phase_elapsed,
            &total_elapsed,
            peer_number,
            &prev_interval,
            telemetry_now_ts.saturating_duration_since(prev_interval_at),
        )
        .await;
        log_separated_telemetry_interval(&current_telemetry, &prev_telemetry, interval_elapsed);

        // Push progress + peer health to Prometheus
        #[cfg(feature = "metrics")]
        {
            push_sync_prometheus_metrics(current_step);
            let diag = peer_table.get_peer_diagnostics().await.unwrap_or_default();
            let snap_peers = diag
                .iter()
                .filter(|p| p.capabilities.iter().any(|c| c.starts_with("snap/")))
                .count();
            let eligible = diag.iter().filter(|p| p.eligible).count();
            let inflight: i64 = diag.iter().map(|p| p.inflight_requests).sum();
            ethrex_metrics::sync::METRICS_SYNC.set_snap_peers(snap_peers as i64);
            ethrex_metrics::sync::METRICS_SYNC.set_eligible_peers(eligible as i64);
            ethrex_metrics::sync::METRICS_SYNC.set_inflight_requests(inflight);
        }

        // Update previous interval counters using the exact snapshot timestamp to prevent clock skew.
        prev_interval = PhaseCounters::capture_current();
        prev_interval_at = telemetry_now_ts;
        prev_telemetry = current_telemetry;
        last_interval_time = telemetry_now_ts;

        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// How the step the progress report just read relates to the phase it was in.
#[derive(Debug, PartialEq, Eq)]
enum PhaseTransition {
    /// Still the same step.
    Same,
    /// A new phase began, ending the previous one if there was one.
    Began { ended: Option<EndedPhase> },
    /// The snap/2 download moved between downloading and catching up, which
    /// ends nothing.
    Resumed,
}

/// A phase that ended, to summarize.
#[derive(Debug, PartialEq, Eq)]
struct EndedPhase {
    step: CurrentStepValue,
    elapsed: Duration,
    /// The counters when the phase began, which its totals are counted from.
    start: PhaseCounters,
}

/// Which phase the progress report is in, and where it began.
///
/// The snap/2 download stops for a catch-up every time the pivot moves and then
/// carries on, so its two steps alternate within one download attempt. They are
/// reported as one phase: no summary until the download ends, its elapsed time
/// running from the start of the attempt, and its totals counted from zero,
/// since each attempt starts its counters from zero.
struct PhaseTracker {
    step: CurrentStepValue,
    started: std::time::Instant,
    counters: PhaseCounters,
    /// When the snap/2 download under way began, while its steps alternate.
    snap2_download: Option<std::time::Instant>,
}

impl PhaseTracker {
    fn new(now: std::time::Instant) -> Self {
        Self {
            step: CurrentStepValue::None,
            started: now,
            counters: PhaseCounters::default(),
            snap2_download: None,
        }
    }

    /// Record that the sync is at `step` as of `now`, with `counters` current.
    fn observe(
        &mut self,
        step: CurrentStepValue,
        now: std::time::Instant,
        counters: PhaseCounters,
    ) -> PhaseTransition {
        if step == self.step {
            return PhaseTransition::Same;
        }
        let previous = std::mem::replace(&mut self.step, step);
        if let Some(download_start) = self.snap2_download {
            if is_snap2_download(step) {
                self.started = if step == CurrentStepValue::Snap2DownloadingState {
                    download_start
                } else {
                    now
                };
                return PhaseTransition::Resumed;
            }
            self.snap2_download = None;
            let ended = EndedPhase {
                step: CurrentStepValue::Snap2DownloadingState,
                elapsed: now.saturating_duration_since(download_start),
                start: PhaseCounters::default(),
            };
            self.begin(step, now, counters);
            return PhaseTransition::Began { ended: Some(ended) };
        }
        let ended = (previous != CurrentStepValue::None).then(|| EndedPhase {
            step: previous,
            elapsed: now.saturating_duration_since(self.started),
            start: self.counters,
        });
        self.begin(step, now, counters);
        PhaseTransition::Began { ended }
    }

    fn begin(&mut self, step: CurrentStepValue, now: std::time::Instant, counters: PhaseCounters) {
        self.started = now;
        self.counters = counters;
        if is_snap2_download(step) {
            self.snap2_download = Some(now);
        }
    }

    /// How long the current phase has run as of `now`.
    fn elapsed(&self, now: std::time::Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }
}

/// Whether `step` is part of a snap/2 download: downloading, or catching up
/// after the pivot moved.
fn is_snap2_download(step: CurrentStepValue) -> bool {
    matches!(
        step,
        CurrentStepValue::Snap2DownloadingState | CurrentStepValue::Snap2CatchUp
    )
}

/// Returns (phase_number, phase_name) for the current step
fn phase_info(step: CurrentStepValue) -> (u8, &'static str) {
    match step {
        CurrentStepValue::DownloadingHeaders => (1, "BLOCK HEADERS"),
        CurrentStepValue::RequestingAccountRanges => (2, "ACCOUNT RANGES"),
        CurrentStepValue::InsertingAccountRanges | CurrentStepValue::InsertingAccountRangesNoDb => {
            (3, "ACCOUNT INSERTION")
        }
        CurrentStepValue::RequestingStorageRanges => (4, "STORAGE RANGES"),
        CurrentStepValue::InsertingStorageRanges => (5, "STORAGE INSERTION"),
        CurrentStepValue::HealingState => (6, "STATE HEALING"),
        CurrentStepValue::HealingStorage => (7, "STORAGE HEALING"),
        CurrentStepValue::RequestingBytecodes => (8, "BYTECODES"),
        CurrentStepValue::Snap2DownloadingState => (9, "SNAP/2 STATE DOWNLOAD"),
        CurrentStepValue::Snap2CatchUp => (10, "SNAP/2 CATCH-UP"),
        CurrentStepValue::Snap2ReconstructingState => (11, "SNAP/2 TRIE RECONSTRUCTION"),
        CurrentStepValue::None => (0, "UNKNOWN"),
    }
}

/// The separator line announcing a phase. snap/2 replaces the snap/1 range,
/// insertion and healing phases with its own three, so it is numbered apart.
fn phase_header(step: CurrentStepValue) -> String {
    let (phase_num, phase_name) = phase_info(step);
    match step {
        CurrentStepValue::Snap2DownloadingState => format!("── SNAP/2 PHASE 1/3: {phase_name} "),
        CurrentStepValue::Snap2CatchUp => format!("── SNAP/2 PHASE 2/3: {phase_name} "),
        CurrentStepValue::Snap2ReconstructingState => {
            format!("── SNAP/2 PHASE 3/3: {phase_name} ")
        }
        _ => format!("── PHASE {}/8: {} ", phase_num, phase_name),
    }
}

fn log_phase_separator(step: CurrentStepValue) {
    let header = phase_header(step);
    let header_width = header.chars().count();
    let padding_width = 80usize.saturating_sub(header_width);
    let padding = "─".repeat(padding_width);
    info!("");
    info!("{}{}", header, padding);
}

fn log_phase_completion(step: CurrentStepValue, elapsed: String, summary: &str) {
    let (_, phase_name) = phase_info(step);
    info!("✓ {} complete: {} in {}", phase_name, summary, elapsed);
}

async fn phase_metrics(step: CurrentStepValue, phase_start: &PhaseCounters) -> String {
    match step {
        CurrentStepValue::DownloadingHeaders => {
            let downloaded = METRICS
                .downloaded_headers
                .get()
                .saturating_sub(phase_start.headers);
            format!("{} headers", format_thousands(downloaded))
        }
        CurrentStepValue::RequestingAccountRanges => {
            let downloaded = METRICS
                .downloaded_account_tries
                .load(Ordering::Relaxed)
                .saturating_sub(phase_start.accounts);
            format!("{} accounts", format_thousands(downloaded))
        }
        CurrentStepValue::InsertingAccountRanges | CurrentStepValue::InsertingAccountRangesNoDb => {
            let inserted = METRICS
                .account_tries_inserted
                .load(Ordering::Relaxed)
                .saturating_sub(phase_start.accounts_inserted);
            format!("{} accounts inserted", format_thousands(inserted))
        }
        CurrentStepValue::RequestingStorageRanges => {
            let downloaded = METRICS
                .storage_leaves_downloaded
                .get()
                .saturating_sub(phase_start.storage);
            format!("{} storage slots", format_thousands(downloaded))
        }
        CurrentStepValue::InsertingStorageRanges => {
            let inserted = METRICS
                .storage_leaves_inserted
                .get()
                .saturating_sub(phase_start.storage_inserted);
            format!("{} storage slots inserted", format_thousands(inserted))
        }
        CurrentStepValue::HealingState => {
            let healed = METRICS
                .global_state_trie_leafs_healed
                .load(Ordering::Relaxed)
                .saturating_sub(phase_start.healed_accounts);
            format!("{} state paths healed", format_thousands(healed))
        }
        CurrentStepValue::HealingStorage => {
            let healed = METRICS
                .global_storage_tries_leafs_healed
                .load(Ordering::Relaxed)
                .saturating_sub(phase_start.healed_storage);
            format!("{} storage slots healed", format_thousands(healed))
        }
        CurrentStepValue::RequestingBytecodes => {
            let downloaded = METRICS
                .downloaded_bytecodes
                .load(Ordering::Relaxed)
                .saturating_sub(phase_start.bytecodes);
            format!("{} bytecodes", format_thousands(downloaded))
        }
        CurrentStepValue::Snap2DownloadingState => {
            let accounts = METRICS
                .downloaded_account_tries
                .load(Ordering::Relaxed)
                .saturating_sub(phase_start.accounts);
            let slots = METRICS
                .storage_leaves_downloaded
                .get()
                .saturating_sub(phase_start.storage);
            format!(
                "{} accounts, {} storage slots",
                format_thousands(accounts),
                format_thousands(slots)
            )
        }
        CurrentStepValue::Snap2CatchUp => format!(
            "flat state at pivot #{}",
            format_thousands(METRICS.snap2_pivot_block.load(Ordering::Relaxed))
        ),
        CurrentStepValue::Snap2ReconstructingState => {
            let accounts = METRICS
                .account_tries_inserted
                .load(Ordering::Relaxed)
                .saturating_sub(phase_start.accounts_inserted);
            let slots = METRICS
                .storage_leaves_inserted
                .get()
                .saturating_sub(phase_start.storage_inserted);
            format!(
                "{} accounts, {} storage slots inserted",
                format_thousands(accounts),
                format_thousands(slots)
            )
        }
        CurrentStepValue::None => String::new(),
    }
}

/// Items per second over an interval. The progress loop wakes on a fixed
/// sleep but the work between wakes takes time too, so the rate is taken over
/// the measured interval, never less than a second.
#[allow(clippy::as_conversions)]
fn per_second(delta: u64, interval: Duration) -> u64 {
    (delta as f64 / interval.as_secs_f64().max(1.0)) as u64
}

#[allow(clippy::as_conversions)]
async fn log_phase_progress(
    step: CurrentStepValue,
    phase_elapsed: Duration,
    total_elapsed: &str,
    peer_count: usize,
    prev_interval: &PhaseCounters,
    interval: Duration,
) {
    let phase_elapsed_str = format_duration(phase_elapsed);

    // Use consistent column widths: left column 40 chars, then │, then right column
    let col1_width = 40;

    match step {
        CurrentStepValue::DownloadingHeaders => {
            let headers_to_download = METRICS.sync_head_block.load(Ordering::Relaxed);
            let headers_downloaded =
                u64::min(METRICS.downloaded_headers.get(), headers_to_download);
            let interval_downloaded = headers_downloaded.saturating_sub(prev_interval.headers);
            let percentage = if headers_to_download == 0 {
                0.0
            } else {
                (headers_downloaded as f64 / headers_to_download as f64) * 100.0
            };
            let rate = per_second(interval_downloaded, interval);

            let progress = progress_bar(percentage, 40);
            info!("  {} {:>5.1}%", progress, percentage);
            info!("");
            let col1 = format!(
                "Headers: {} / {}",
                format_thousands(headers_downloaded),
                format_thousands(headers_to_download)
            );
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} headers/s", format_thousands(rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::RequestingAccountRanges => {
            let accounts_downloaded = METRICS.downloaded_account_tries.load(Ordering::Relaxed);
            let interval_downloaded = accounts_downloaded.saturating_sub(prev_interval.accounts);
            let rate = per_second(interval_downloaded, interval);

            info!("");
            let col1 = format!(
                "Accounts fetched: {}",
                format_thousands(accounts_downloaded)
            );
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} accounts/s", format_thousands(rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::InsertingAccountRanges | CurrentStepValue::InsertingAccountRangesNoDb => {
            let accounts_to_insert = METRICS.downloaded_account_tries.load(Ordering::Relaxed);
            let accounts_inserted = METRICS.account_tries_inserted.load(Ordering::Relaxed);
            let interval_inserted =
                accounts_inserted.saturating_sub(prev_interval.accounts_inserted);
            let percentage = if accounts_to_insert == 0 {
                0.0
            } else {
                (accounts_inserted as f64 / accounts_to_insert as f64) * 100.0
            };
            let rate = per_second(interval_inserted, interval);

            let progress = progress_bar(percentage, 40);
            info!("  {} {:>5.1}%", progress, percentage);
            info!("");
            let col1 = format!(
                "Accounts: {} / {}",
                format_thousands(accounts_inserted),
                format_thousands(accounts_to_insert)
            );
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} accounts/s", format_thousands(rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::RequestingStorageRanges => {
            let storage_downloaded = METRICS.storage_leaves_downloaded.get();
            let interval_downloaded = storage_downloaded.saturating_sub(prev_interval.storage);
            let rate = per_second(interval_downloaded, interval);

            info!("");
            let col1 = format!(
                "Storage slots fetched: {}",
                format_thousands(storage_downloaded)
            );
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} slots/s", format_thousands(rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::InsertingStorageRanges => {
            let storage_inserted = METRICS.storage_leaves_inserted.get();
            let interval_inserted = storage_inserted.saturating_sub(prev_interval.storage_inserted);
            let rate = per_second(interval_inserted, interval);

            info!("");
            let col1 = format!(
                "Storage slots inserted: {}",
                format_thousands(storage_inserted)
            );
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} slots/s", format_thousands(rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::HealingState => {
            let healed = METRICS
                .global_state_trie_leafs_healed
                .load(Ordering::Relaxed);
            let interval_healed = healed.saturating_sub(prev_interval.healed_accounts);
            let rate = per_second(interval_healed, interval);

            info!("");
            let col1 = format!("State paths healed: {}", format_thousands(healed));
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} paths/s", format_thousands(rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::HealingStorage => {
            let healed = METRICS
                .global_storage_tries_leafs_healed
                .load(Ordering::Relaxed);
            let interval_healed = healed.saturating_sub(prev_interval.healed_storage);
            let rate = per_second(interval_healed, interval);

            info!("");
            let col1 = format!("Storage accounts healed: {}", format_thousands(healed));
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} accounts/s", format_thousands(rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::RequestingBytecodes => {
            let bytecodes_to_download = METRICS.bytecodes_to_download.load(Ordering::Relaxed);
            let bytecodes_downloaded = METRICS.downloaded_bytecodes.load(Ordering::Relaxed);
            let interval_downloaded = bytecodes_downloaded.saturating_sub(prev_interval.bytecodes);
            let percentage = if bytecodes_to_download == 0 {
                0.0
            } else {
                (bytecodes_downloaded as f64 / bytecodes_to_download as f64) * 100.0
            };
            let rate = per_second(interval_downloaded, interval);

            let progress = progress_bar(percentage, 40);
            info!("  {} {:>5.1}%", progress, percentage);
            info!("");
            let col1 = format!(
                "Bytecodes: {} / {}",
                format_thousands(bytecodes_downloaded),
                format_thousands(bytecodes_to_download)
            );
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} codes/s", format_thousands(rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::Snap2DownloadingState => {
            let accounts = METRICS.downloaded_account_tries.load(Ordering::Relaxed);
            let slots = METRICS.storage_leaves_downloaded.get();
            let account_rate =
                per_second(accounts.saturating_sub(prev_interval.accounts), interval);
            let slot_rate = per_second(slots.saturating_sub(prev_interval.storage), interval);
            let ranges_total = METRICS.snap2_ranges_total.load(Ordering::Relaxed);
            let ranges_done =
                ranges_total.saturating_sub(METRICS.snap2_ranges_remaining.load(Ordering::Relaxed));
            let percentage = if ranges_total == 0 {
                0.0
            } else {
                (ranges_done as f64 / ranges_total as f64) * 100.0
            };
            let pivot = METRICS.snap2_pivot_block.load(Ordering::Relaxed);

            let progress = progress_bar(percentage, 40);
            info!("  {} {:>5.1}%", progress, percentage);
            info!("");
            let col1 = format!("Accounts: {}", format_thousands(accounts));
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} accounts/s", format_thousands(account_rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            let col1 = format!("Storage slots: {}", format_thousands(slots));
            info!(
                "  {:<col1_width$} │  Ranges: {} / {}",
                col1,
                format_thousands(ranges_done),
                format_thousands(ranges_total)
            );
            let col1 = format!("Rate: {} slots/s", format_thousands(slot_rate));
            info!(
                "  {:<col1_width$} │  Pivot: #{}",
                col1,
                format_thousands(pivot)
            );
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::Snap2CatchUp => {
            let pivot = METRICS.snap2_pivot_block.load(Ordering::Relaxed);
            info!("");
            let col1 = format!("Applying access lists from #{}", format_thousands(pivot));
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!(
                "Ranges left: {}",
                format_thousands(METRICS.snap2_ranges_remaining.load(Ordering::Relaxed))
            );
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::Snap2ReconstructingState => {
            let accounts = METRICS.account_tries_inserted.load(Ordering::Relaxed);
            let slots = METRICS.storage_leaves_inserted.get();
            let account_rate = per_second(
                accounts.saturating_sub(prev_interval.accounts_inserted),
                interval,
            );
            let slot_rate = per_second(
                slots.saturating_sub(prev_interval.storage_inserted),
                interval,
            );

            info!("");
            let col1 = format!("Accounts inserted: {}", format_thousands(accounts));
            info!("  {:<col1_width$} │  Elapsed: {}", col1, phase_elapsed_str);
            let col1 = format!("Rate: {} accounts/s", format_thousands(account_rate));
            info!("  {:<col1_width$} │  Peers: {}", col1, peer_count);
            let col1 = format!("Storage slots inserted: {}", format_thousands(slots));
            info!("  {}", col1);
            let col1 = format!("Rate: {} slots/s", format_thousands(slot_rate));
            info!("  {}", col1);
            info!("  Total time: {}", total_elapsed);
        }
        CurrentStepValue::None => {}
    }
}

fn log_separated_telemetry_interval(
    current: &SnapTelemetrySnapshot,
    previous: &SnapTelemetrySnapshot,
    elapsed: Duration,
) {
    let report = current.report_since(previous, elapsed);
    info!(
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
        "Snap sync separated telemetry"
    );
}

/// Push snap sync progress to Prometheus gauges (from METRICS atomics).
/// Called each polling cycle. Rates are NOT computed here — use rate() in Grafana.
#[cfg(feature = "metrics")]
#[allow(clippy::as_conversions)]
fn push_sync_prometheus_metrics(step: CurrentStepValue) {
    use ethrex_metrics::sync::METRICS_SYNC;
    use std::sync::atomic::Ordering::Relaxed;

    let (phase_num, _) = phase_info(step);
    METRICS_SYNC.stage.set(phase_num as i64);
    // snap/2 moves its own pivot while it downloads; the sync head is not it.
    let pivot_block = match step {
        CurrentStepValue::Snap2DownloadingState
        | CurrentStepValue::Snap2CatchUp
        | CurrentStepValue::Snap2ReconstructingState => METRICS.snap2_pivot_block.load(Relaxed),
        _ => METRICS.sync_head_block.load(Relaxed),
    };
    METRICS_SYNC.pivot_block.set(pivot_block as i64);

    // Push raw pivot timestamp — Grafana computes age via time() - timestamp
    let pivot_ts = METRICS.pivot_timestamp.load(Relaxed);
    if pivot_ts > 0 {
        METRICS_SYNC.pivot_timestamp.set(pivot_ts as i64);
    }
    // Also update pivot_age_seconds for RPC/peer_top consumers
    if pivot_ts > 0 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        METRICS_SYNC
            .pivot_age_seconds
            .set(now.saturating_sub(pivot_ts) as i64);
    }

    match step {
        CurrentStepValue::DownloadingHeaders => {
            let total = METRICS.sync_head_block.load(Relaxed);
            let downloaded = u64::min(METRICS.downloaded_headers.get(), total);
            METRICS_SYNC.headers_downloaded.set(downloaded as i64);
            METRICS_SYNC.headers_total.set(total as i64);
        }
        CurrentStepValue::RequestingAccountRanges => {
            let downloaded = METRICS.downloaded_account_tries.load(Relaxed);
            METRICS_SYNC.accounts_downloaded.set(downloaded as i64);
        }
        CurrentStepValue::InsertingAccountRanges | CurrentStepValue::InsertingAccountRangesNoDb => {
            let total = METRICS.downloaded_account_tries.load(Relaxed);
            let inserted = METRICS.account_tries_inserted.load(Relaxed);
            METRICS_SYNC.accounts_downloaded.set(total as i64);
            METRICS_SYNC.accounts_inserted.set(inserted as i64);
        }
        CurrentStepValue::RequestingStorageRanges => {
            let downloaded = METRICS.storage_leaves_downloaded.get();
            METRICS_SYNC.storage_downloaded.set(downloaded as i64);
        }
        CurrentStepValue::InsertingStorageRanges => {
            let inserted = METRICS.storage_leaves_inserted.get();
            METRICS_SYNC.storage_inserted.set(inserted as i64);
        }
        CurrentStepValue::HealingState => {
            let healed = METRICS.global_state_trie_leafs_healed.load(Relaxed);
            METRICS_SYNC.state_leaves_healed.set(healed as i64);
        }
        CurrentStepValue::HealingStorage => {
            let healed = METRICS.global_storage_tries_leafs_healed.load(Relaxed);
            METRICS_SYNC.storage_leaves_healed.set(healed as i64);
        }
        CurrentStepValue::RequestingBytecodes => {
            let total = METRICS.bytecodes_to_download.load(Relaxed);
            let downloaded = METRICS.downloaded_bytecodes.load(Relaxed);
            METRICS_SYNC.bytecodes_downloaded.set(downloaded as i64);
            METRICS_SYNC.bytecodes_total.set(total as i64);
        }
        // snap/2 downloads accounts and storage together, so both gauges move.
        CurrentStepValue::Snap2DownloadingState | CurrentStepValue::Snap2CatchUp => {
            let accounts = METRICS.downloaded_account_tries.load(Relaxed);
            let slots = METRICS.storage_leaves_downloaded.get();
            METRICS_SYNC.accounts_downloaded.set(accounts as i64);
            METRICS_SYNC.storage_downloaded.set(slots as i64);
        }
        CurrentStepValue::Snap2ReconstructingState => {
            let accounts = METRICS.account_tries_inserted.load(Relaxed);
            let slots = METRICS.storage_leaves_inserted.get();
            METRICS_SYNC.accounts_inserted.set(accounts as i64);
            METRICS_SYNC.storage_inserted.set(slots as i64);
        }
        CurrentStepValue::None => {}
    }
}

/// The cumulative sync counters the final Prometheus snapshot publishes, read at one moment.
#[cfg(feature = "metrics")]
#[derive(Debug, Clone, Copy)]
struct SyncTotals {
    headers_total: u64,
    headers_downloaded: u64,
    accounts_downloaded: u64,
    accounts_inserted: u64,
    storage_downloaded: u64,
    storage_inserted: u64,
    state_leaves_healed: u64,
    storage_leaves_healed: u64,
    bytecodes_downloaded: u64,
    bytecodes_total: u64,
}

#[cfg(feature = "metrics")]
impl SyncTotals {
    fn capture() -> Self {
        use std::sync::atomic::Ordering::Relaxed;

        Self {
            headers_total: METRICS.sync_head_block.load(Relaxed),
            headers_downloaded: METRICS.downloaded_headers.get(),
            accounts_downloaded: METRICS.downloaded_account_tries.load(Relaxed),
            accounts_inserted: METRICS.account_tries_inserted.load(Relaxed),
            storage_downloaded: METRICS.storage_leaves_downloaded.get(),
            storage_inserted: METRICS.storage_leaves_inserted.get(),
            state_leaves_healed: METRICS.global_state_trie_leafs_healed.load(Relaxed),
            storage_leaves_healed: METRICS.global_storage_tries_leafs_healed.load(Relaxed),
            bytecodes_downloaded: METRICS.downloaded_bytecodes.load(Relaxed),
            bytecodes_total: METRICS.bytecodes_to_download.load(Relaxed),
        }
    }
}

/// Push the final snap sync snapshot to Prometheus once the sync completes.
///
/// The progress loop samples the step every 10 seconds and pushes only the gauges that step
/// moves, so a last phase that starts and ends between two samples, such as a snap/2 trie
/// reconstruction or a short bytecode download, is never pushed: the stage and its gauges would
/// keep the phase before it. This pushes the step the sync ended in, or `last_step` if no step is
/// set, and then every cumulative gauge, whichever phase moves it.
#[cfg(feature = "metrics")]
fn push_final_sync_prometheus_metrics(last_step: CurrentStepValue) {
    publish_final_sync_metrics(METRICS.current_step.get(), last_step, SyncTotals::capture());
}

/// [`push_final_sync_prometheus_metrics`] with the live step and the counters given.
#[cfg(feature = "metrics")]
fn publish_final_sync_metrics(
    live_step: CurrentStepValue,
    last_step: CurrentStepValue,
    totals: SyncTotals,
) {
    use ethrex_metrics::sync::METRICS_SYNC;

    let step = if live_step == CurrentStepValue::None {
        last_step
    } else {
        live_step
    };
    // A sync that never reported a step has no stage to show.
    if step != CurrentStepValue::None {
        push_sync_prometheus_metrics(step);
    }

    // Like the per-step push, report no more headers than the sync head, once it is known.
    let headers_downloaded = if totals.headers_total > 0 {
        totals.headers_downloaded.min(totals.headers_total)
    } else {
        totals.headers_downloaded
    };
    let gauge = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    METRICS_SYNC.headers_total.set(gauge(totals.headers_total));
    METRICS_SYNC
        .headers_downloaded
        .set(gauge(headers_downloaded));
    METRICS_SYNC
        .accounts_downloaded
        .set(gauge(totals.accounts_downloaded));
    METRICS_SYNC
        .accounts_inserted
        .set(gauge(totals.accounts_inserted));
    METRICS_SYNC
        .storage_downloaded
        .set(gauge(totals.storage_downloaded));
    METRICS_SYNC
        .storage_inserted
        .set(gauge(totals.storage_inserted));
    METRICS_SYNC
        .state_leaves_healed
        .set(gauge(totals.state_leaves_healed));
    METRICS_SYNC
        .storage_leaves_healed
        .set(gauge(totals.storage_leaves_healed));
    METRICS_SYNC
        .bytecodes_downloaded
        .set(gauge(totals.bytecodes_downloaded));
    METRICS_SYNC
        .bytecodes_total
        .set(gauge(totals.bytecodes_total));
}

#[allow(clippy::as_conversions)]
fn progress_bar(percentage: f64, width: usize) -> String {
    let clamped_percentage = percentage.clamp(0.0, 100.0);
    let filled = ((clamped_percentage / 100.0) * width as f64) as usize;
    let filled = filled.min(width);
    let empty = width.saturating_sub(filled);
    format!("{}{}", "▓".repeat(filled), "░".repeat(empty))
}

fn format_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut result = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

/// Shows the amount of connected peers, active peers, and peers suitable for snap sync on a set interval
pub async fn periodically_show_peer_stats_after_sync(peer_table: &PeerTable) {
    const INTERVAL_DURATION: tokio::time::Duration = tokio::time::Duration::from_secs(60);
    let mut interval = tokio::time::interval(INTERVAL_DURATION);
    loop {
        // clone peers to keep the lock short
        let peers: Vec<PeerData> = peer_table.get_peers_data().await.unwrap_or(Vec::new());
        let active_peers = peers
            .iter()
            .filter(|peer| -> bool { peer.connection.as_ref().is_some() })
            .count();
        let snap_active_peers = peers
            .iter()
            .filter(|peer| -> bool {
                peer.connection.as_ref().is_some()
                    && SUPPORTED_SNAP_CAPABILITIES
                        .iter()
                        .any(|cap| peer.supported_capabilities.contains(cap))
            })
            .count();
        info!("Peers: {active_peers} (snap-capable: {snap_active_peers})");
        interval.tick().await;
    }
}

fn format_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// How often to re-derive the fork id. A fork boundary is a timestamp, so the ENR
/// can lag a crossing by at most this long; cheap enough to keep tight.
const FORK_ID_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// Publishes the current fork id on `tx`, re-deriving it periodically, until
/// discovery, which holds the receiver, is gone.
///
/// The channel must be seeded with the fork id the initial ENR was built with: what
/// the record actually advertises, not a fresh storage read, or a fork crossed
/// between the two reads would never register as a change. `None` (the chain could
/// not supply one at startup) still needs the publisher: the first successful
/// derivation then counts as a change and gives the ENR its `eth` entry, instead of
/// a transient startup failure disabling refresh for good.
fn spawn_fork_id_publisher(context: &P2PContext, tx: watch::Sender<Option<ForkId>>) {
    let storage = context.storage.clone();
    context.tracker.spawn(async move {
        let mut interval = tokio::time::interval(FORK_ID_REFRESH_INTERVAL);
        loop {
            tokio::select! {
                () = tx.closed() => return,
                _ = interval.tick() => {}
            }
            match storage.get_fork_id().await {
                // `send_if_modified` keeps the receiver's change flag clean when the
                // chain has not moved across a fork, so discovery does no work.
                Ok(fork_id) => {
                    tx.send_if_modified(|current| {
                        if current.as_ref() == Some(&fork_id) {
                            false
                        } else {
                            *current = Some(fork_id);
                            true
                        }
                    });
                }
                // Transient: the next tick retries. Logging every 30s would be noise.
                Err(e) => debug!(error = ?e, "Could not derive the fork id for the local ENR"),
            }
        }
    });
}

#[cfg(test)]
mod sync_progress_tests {
    use super::*;

    /// A rate is the interval's delta over the interval actually measured, not
    /// over a fixed period the loop does not sleep for.
    #[test]
    fn rates_divide_by_the_measured_interval() {
        assert_eq!(per_second(450_000, Duration::from_secs(10)), 45_000);
        assert_eq!(per_second(450_000, Duration::from_millis(12_500)), 36_000);
        // A near-zero interval is clamped to a second rather than inflating the rate.
        assert_eq!(per_second(500, Duration::from_millis(1)), 500);
        assert_eq!(per_second(0, Duration::ZERO), 0);
    }

    /// A sync that starts and finishes before the progress loop first samples
    /// it SHALL still count as a sync that ran, so its final snapshot is
    /// published: a set step or any moved sync counter tells it apart from a
    /// node that already had its state, which has neither.
    #[test]
    fn a_sync_finished_before_the_first_sample_is_told_apart_from_an_idle_node() {
        let idle = PhaseCounters::default();
        assert!(!recorded_sync_activity(CurrentStepValue::None, idle));
        assert!(recorded_sync_activity(
            CurrentStepValue::Snap2ReconstructingState,
            idle
        ));

        let moved = [
            PhaseCounters { headers: 1, ..idle },
            PhaseCounters {
                accounts: 1,
                ..idle
            },
            PhaseCounters {
                accounts_inserted: 1,
                ..idle
            },
            PhaseCounters { storage: 1, ..idle },
            PhaseCounters {
                storage_inserted: 1,
                ..idle
            },
            PhaseCounters {
                healed_accounts: 1,
                ..idle
            },
            PhaseCounters {
                healed_storage: 1,
                ..idle
            },
            PhaseCounters {
                bytecodes: 1,
                ..idle
            },
        ];
        for counters in moved {
            assert!(
                recorded_sync_activity(CurrentStepValue::None, counters),
                "{counters:?}"
            );
        }
    }

    /// Each snap/2 step reports a phase of its own, past the snap/1 numbering
    /// the stage gauge already uses.
    #[test]
    fn snap2_steps_have_their_own_phases() {
        assert_eq!(
            phase_info(CurrentStepValue::Snap2DownloadingState),
            (9, "SNAP/2 STATE DOWNLOAD")
        );
        assert_eq!(
            phase_info(CurrentStepValue::Snap2CatchUp),
            (10, "SNAP/2 CATCH-UP")
        );
        assert_eq!(
            phase_info(CurrentStepValue::Snap2ReconstructingState),
            (11, "SNAP/2 TRIE RECONSTRUCTION")
        );
        assert_eq!(phase_info(CurrentStepValue::RequestingBytecodes).0, 8);
        assert!(phase_header(CurrentStepValue::Snap2CatchUp).starts_with("── SNAP/2 PHASE 2/3"));
        assert!(phase_header(CurrentStepValue::DownloadingHeaders).starts_with("── PHASE 1/8"));
    }

    fn counters(accounts: u64, storage: u64) -> PhaseCounters {
        PhaseCounters {
            accounts,
            storage,
            ..PhaseCounters::default()
        }
    }

    /// A snap/2 download that stops for catch-ups SHALL be reported as one
    /// phase: moving to a catch-up and back ends nothing, the download's
    /// elapsed time runs from its start throughout, and the summary it gets
    /// when it ends counts the whole attempt.
    #[test]
    fn a_snap2_download_is_one_phase_across_its_catch_ups() {
        use CurrentStepValue::{Snap2CatchUp, Snap2DownloadingState, Snap2ReconstructingState};
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut phases = PhaseTracker::new(t0);

        assert_eq!(
            phases.observe(Snap2DownloadingState, at(0), counters(3, 30)),
            PhaseTransition::Began { ended: None }
        );
        assert_eq!(
            phases.observe(Snap2DownloadingState, at(10), counters(50, 500)),
            PhaseTransition::Same
        );
        assert_eq!(
            phases.observe(Snap2CatchUp, at(20), counters(100, 1_000)),
            PhaseTransition::Resumed
        );
        assert_eq!(phases.elapsed(at(25)), Duration::from_secs(5));
        assert_eq!(
            phases.observe(Snap2DownloadingState, at(30), counters(100, 1_000)),
            PhaseTransition::Resumed
        );
        assert_eq!(phases.elapsed(at(35)), Duration::from_secs(35));
        assert_eq!(
            phases.observe(Snap2ReconstructingState, at(40), counters(300, 3_000)),
            PhaseTransition::Began {
                ended: Some(EndedPhase {
                    step: Snap2DownloadingState,
                    elapsed: Duration::from_secs(40),
                    start: PhaseCounters::default(),
                })
            }
        );
        assert_eq!(phases.elapsed(at(45)), Duration::from_secs(5));
    }

    /// A snap/2 download that ends while catching up SHALL be summarized as
    /// the download, from its start.
    #[test]
    fn a_snap2_download_ending_in_a_catch_up_is_summarized_whole() {
        use CurrentStepValue::{DownloadingHeaders, Snap2CatchUp, Snap2DownloadingState};
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut phases = PhaseTracker::new(t0);

        phases.observe(DownloadingHeaders, at(0), counters(0, 0));
        phases.observe(Snap2DownloadingState, at(10), counters(0, 0));
        phases.observe(Snap2CatchUp, at(50), counters(80, 800));
        assert_eq!(
            phases.observe(DownloadingHeaders, at(60), counters(80, 800)),
            PhaseTransition::Began {
                ended: Some(EndedPhase {
                    step: Snap2DownloadingState,
                    elapsed: Duration::from_secs(50),
                    start: PhaseCounters::default(),
                })
            }
        );
        // The next attempt's download is a phase of its own.
        assert_eq!(
            phases.observe(Snap2DownloadingState, at(70), counters(0, 0)),
            PhaseTransition::Began {
                ended: Some(EndedPhase {
                    step: DownloadingHeaders,
                    elapsed: Duration::from_secs(10),
                    start: counters(80, 800),
                })
            }
        );
        assert_eq!(phases.elapsed(at(75)), Duration::from_secs(5));
    }

    /// Any other phase SHALL end when the next one begins, counted from the
    /// values it began with.
    #[test]
    fn other_phases_end_when_the_next_begins() {
        use CurrentStepValue::{RequestingAccountRanges, RequestingStorageRanges};
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut phases = PhaseTracker::new(t0);

        phases.observe(RequestingAccountRanges, at(0), counters(0, 0));
        assert_eq!(
            phases.observe(RequestingStorageRanges, at(30), counters(900, 0)),
            PhaseTransition::Began {
                ended: Some(EndedPhase {
                    step: RequestingAccountRanges,
                    elapsed: Duration::from_secs(30),
                    start: counters(0, 0),
                })
            }
        );
        assert_eq!(
            phases.observe(RequestingAccountRanges, at(40), counters(900, 50)),
            PhaseTransition::Began {
                ended: Some(EndedPhase {
                    step: RequestingStorageRanges,
                    elapsed: Duration::from_secs(10),
                    start: counters(900, 0),
                })
            }
        );
    }

    /// The final snapshot SHALL report the phase the sync ended in even when the
    /// progress loop last sampled an earlier one, along with every cumulative
    /// gauge, including those only that last phase moves. Without a live step
    /// it falls back to the last phase sampled.
    #[cfg(feature = "metrics")]
    #[test]
    fn the_final_snapshot_reports_a_phase_the_progress_loop_never_sampled() {
        use ethrex_metrics::sync::METRICS_SYNC;

        let totals = SyncTotals {
            headers_total: 1_000,
            headers_downloaded: 1_200,
            accounts_downloaded: 21,
            accounts_inserted: 22,
            storage_downloaded: 23,
            storage_inserted: 24,
            state_leaves_healed: 25,
            storage_leaves_healed: 26,
            bytecodes_downloaded: 27,
            bytecodes_total: 28,
        };
        publish_final_sync_metrics(
            CurrentStepValue::Snap2ReconstructingState,
            CurrentStepValue::Snap2DownloadingState,
            totals,
        );

        let (reconstruction_stage, _) = phase_info(CurrentStepValue::Snap2ReconstructingState);
        assert_eq!(METRICS_SYNC.stage.get(), i64::from(reconstruction_stage));
        assert_eq!(METRICS_SYNC.headers_total.get(), 1_000);
        assert_eq!(
            METRICS_SYNC.headers_downloaded.get(),
            1_000,
            "headers past the sync head are clamped"
        );
        assert_eq!(METRICS_SYNC.accounts_downloaded.get(), 21);
        assert_eq!(METRICS_SYNC.accounts_inserted.get(), 22);
        assert_eq!(METRICS_SYNC.storage_downloaded.get(), 23);
        assert_eq!(METRICS_SYNC.storage_inserted.get(), 24);
        assert_eq!(METRICS_SYNC.state_leaves_healed.get(), 25);
        assert_eq!(METRICS_SYNC.storage_leaves_healed.get(), 26);
        assert_eq!(METRICS_SYNC.bytecodes_downloaded.get(), 27);
        assert_eq!(METRICS_SYNC.bytecodes_total.get(), 28);

        publish_final_sync_metrics(
            CurrentStepValue::None,
            CurrentStepValue::RequestingBytecodes,
            SyncTotals {
                headers_total: 0,
                ..totals
            },
        );

        let (bytecodes_stage, _) = phase_info(CurrentStepValue::RequestingBytecodes);
        assert_eq!(METRICS_SYNC.stage.get(), i64::from(bytecodes_stage));
        assert_eq!(
            METRICS_SYNC.headers_downloaded.get(),
            1_200,
            "without a sync head there is nothing to clamp to"
        );
    }
}

#[cfg(test)]
mod snap_serving_cap_tests {
    use super::snap_serving_permits_for_cpus;

    #[test]
    fn snap_serving_permits_scales_with_fast_cpus() {
        assert_eq!(snap_serving_permits_for_cpus(0), 1);
        assert_eq!(snap_serving_permits_for_cpus(1), 1);
        assert_eq!(snap_serving_permits_for_cpus(3), 1);
        assert_eq!(snap_serving_permits_for_cpus(6), 2);
        assert_eq!(snap_serving_permits_for_cpus(9), 3);
        assert_eq!(snap_serving_permits_for_cpus(12), 4);
        assert_eq!(snap_serving_permits_for_cpus(16), 4);
        assert_eq!(snap_serving_permits_for_cpus(64), 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::server::DiscoveryServerProtocol as _;
    use crate::peer_table::{PeerTableServer, TARGET_PEERS};
    use crate::types::NodeRecord;
    use crate::utils::public_key_from_signing_key;
    use ethrex_common::H32;
    use ethrex_storage::EngineType;
    use spawned_concurrency::ExitReason;
    use std::{
        pin::{Pin, pin},
        sync::{Barrier, TryLockError},
        task::Poll,
        time::Instant,
    };

    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    fn localhost_node(key: &SecretKey) -> Node {
        Node::new(
            "127.0.0.1".parse().unwrap(),
            0,
            0,
            public_key_from_signing_key(key),
        )
    }

    /// A context on free localhost ports, and the slot `start_network` takes,
    /// holding `node` and a record `signer` owns.
    fn localhost_network(signer: SecretKey, node: Node) -> (P2PContext, SharedLocalNode) {
        let storage = Store::new("", EngineType::InMemory).unwrap();
        let context = P2PContext::new(
            node.clone(),
            NetworkConfig::from_node(&node),
            TaskTracker::new(),
            signer,
            PeerTableServer::spawn(node.node_id(), TARGET_PEERS, storage.clone()),
            storage.clone(),
            Arc::new(Blockchain::default_with_store(storage)),
            "test".to_string(),
            None,
            1000,
            100.0,
        )
        .unwrap();
        let record = NodeRecord::from_node(&localhost_node(&signer), 1, &signer).unwrap();
        (context, SharedLocalNode::new(LocalNode { node, record }))
    }

    fn discv5_only() -> DiscoveryConfig {
        DiscoveryConfig {
            discv4_enabled: false,
            discv5_enabled: true,
            nat_extip_set: false,
        }
    }

    /// The server [`start_network`] spawns, without the rest of the network.
    async fn spawn_discovery(
        context: &P2PContext,
        local_node: SharedLocalNode,
        fork_id_rx: watch::Receiver<Option<ForkId>>,
    ) -> ActorRef<DiscoveryServer> {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        DiscoveryServer::spawn(
            local_node,
            context.signer,
            socket,
            context.table.clone(),
            vec![],
            discv5_only(),
            fork_id_rx,
        )
        .await
        .unwrap()
    }

    fn running_discovery(context: &P2PContext) -> ActorRef<DiscoveryServer> {
        match &*context.lock_discovery() {
            DiscoveryLifecycle::Running(server) => server.clone(),
            other => panic!("discovery must be running, not {other:?}"),
        }
    }

    /// What `start_network` needs to stay in progress after its first poll: it pings the
    /// bootnode before it starts the server, and a new UDP socket is only writable once the
    /// runtime has polled it.
    fn suspending_start() -> (Vec<Node>, DiscoveryConfig) {
        let bootnode = Node::new(
            "127.0.0.1".parse().unwrap(),
            9,
            9,
            public_key_from_signing_key(&SecretKey::from_slice(&[9; 32]).unwrap()),
        );
        let config = DiscoveryConfig {
            discv4_enabled: true,
            ..discv5_only()
        };
        (vec![bootnode], config)
    }

    /// Polls once. No other task runs meanwhile, so the result does not depend on timing.
    async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
    }

    /// Clones share the network, so a start through one must be refused once another started
    /// it. The refusal comes before the socket: the second clone is given a port that is taken,
    /// and must not get as far as finding out.
    #[tokio::test]
    async fn a_second_start_is_refused_before_it_touches_the_socket_or_the_record() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        start_network(context.clone(), vec![], discv5_only(), local_node)
            .await
            .unwrap();
        let discovery = running_discovery(&context);
        let tasks = context.tracker.len();
        let taken = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let taken_port = taken.local_addr().unwrap().port();

        for udp_port in [0, taken_port] {
            let mut second = context.clone();
            second.network_config.udp_port = udp_port;
            // A record with neither `eth` nor `snap`, which a start would add.
            let (_, slot) = localhost_network(signer, localhost_node(&signer));
            let before = slot.load();

            let result = start_network(second, vec![], discv5_only(), slot.clone()).await;

            assert!(
                matches!(result, Err(NetworkError::AlreadyStarted)),
                "port {udp_port}: {result:?}"
            );
            assert!(
                Arc::ptr_eq(&slot.load(), &before),
                "port {udp_port}: the refused start changed the record"
            );
            assert_eq!(context.tracker.len(), tasks, "port {udp_port}");
            assert_eq!(
                running_discovery(&context).id(),
                discovery.id(),
                "port {udp_port}: the refused start replaced the running server"
            );
        }
        assert_eq!(discovery.exit_reason(), None);
        assert!(context.stop_discovery(TEST_TIMEOUT).await);
    }

    #[tokio::test]
    async fn a_start_is_refused_while_another_is_in_progress() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        let (bootnodes, config) = suspending_start();
        let mut first = pin!(start_network(
            context.clone(),
            bootnodes,
            config,
            local_node.clone()
        ));
        assert!(poll_once(first.as_mut()).await.is_pending());
        let advertised = local_node.load();

        let second =
            start_network(context.clone(), vec![], discv5_only(), local_node.clone()).await;

        assert!(
            matches!(second, Err(NetworkError::AlreadyStarted)),
            "{second:?}"
        );
        assert!(Arc::ptr_eq(&local_node.load(), &advertised));
        first
            .await
            .expect("the refused start must not undo the one in progress");
        assert_eq!(running_discovery(&context).exit_reason(), None);
        assert!(context.stop_discovery(TEST_TIMEOUT).await);
    }

    /// A stop that comes before the server exists has nothing to stop yet. It must wait for the
    /// start and leave no server behind, or shutdown would store a record that is still changing.
    #[tokio::test]
    async fn a_stop_during_a_start_leaves_nothing_running() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        let (bootnodes, config) = suspending_start();
        let mut start = pin!(start_network(
            context.clone(),
            bootnodes,
            config,
            local_node.clone()
        ));
        assert!(poll_once(start.as_mut()).await.is_pending());

        let mut stop = pin!(context.stop_discovery(TEST_TIMEOUT));
        assert!(
            poll_once(stop.as_mut()).await.is_pending(),
            "the start in progress can still spawn a server"
        );
        let (started, stopped) = tokio::join!(start, stop);

        assert!(
            matches!(started, Err(NetworkError::Shutdown)),
            "{started:?}"
        );
        assert!(stopped);
        let lifecycle = context.lock_discovery();
        let DiscoveryLifecycle::Stopped(Some(server)) = &*lifecycle else {
            panic!("the start spawned a server and must have stopped it, not {lifecycle:?}");
        };
        assert_eq!(server.exit_reason(), Some(ExitReason::Normal));
        assert_eq!(context.tracker.len(), 0, "a task outlived the stop");
    }

    /// The stop comes when the server is already spawned, just before the start hands it over.
    #[tokio::test]
    async fn a_start_told_to_stop_does_not_spawn_its_tasks() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        let start = DiscoveryStart::claim(&context).unwrap();
        let discovery = spawn_discovery(&context, local_node, watch::channel(None).1).await;
        let mut stop = pin!(context.stop_discovery(TEST_TIMEOUT));
        assert!(poll_once(stop.as_mut()).await.is_pending());

        let mut spawned = false;
        let running = start.finish(discovery.clone(), || spawned = true);

        assert!(!running);
        assert!(!spawned, "the network is not going to start");
        assert!(stop.await);
        assert_eq!(discovery.exit_reason(), Some(ExitReason::Normal));
    }

    /// A stop takes the lifecycle lock, so holding it while the tasks are spawned is what keeps
    /// a stop from returning in between.
    #[tokio::test]
    async fn a_start_holds_the_lifecycle_lock_while_it_spawns_its_tasks() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        let start = DiscoveryStart::claim(&context).unwrap();
        let discovery = spawn_discovery(&context, local_node, watch::channel(None).1).await;

        let mut locked = None;
        let running = start.finish(discovery, || {
            locked = Some(matches!(
                context.discovery.try_lock(),
                Err(TryLockError::WouldBlock)
            ));
        });

        assert!(running);
        assert_eq!(locked, Some(true));
        assert!(context.stop_discovery(TEST_TIMEOUT).await);
    }

    /// Whoever sees discovery running can stop it, so the tasks must all be there by then: one
    /// spawned later could come after the stop. Another thread looks for the first moment it runs,
    /// over several rounds because it can miss a short gap.
    #[tokio::test]
    async fn a_running_network_has_spawned_all_its_tasks() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        for round in 0..50 {
            let context = P2PContext {
                tracker: TaskTracker::new(),
                discovery: Arc::default(),
                ..context.clone()
            };
            let watched = context.clone();
            let watching = Arc::new(Barrier::new(2));
            let ready = Arc::clone(&watching);
            let watcher = std::thread::spawn(move || {
                ready.wait();
                let deadline = Instant::now() + TEST_TIMEOUT;
                while Instant::now() < deadline {
                    // Counted before the lock is released, so nothing can be spawned meanwhile.
                    if let DiscoveryLifecycle::Running(_) = &*watched.lock_discovery() {
                        return Some(watched.tracker.len());
                    }
                }
                None
            });
            watching.wait();

            start_network(context.clone(), vec![], discv5_only(), local_node.clone())
                .await
                .unwrap();

            assert_eq!(
                watcher.join().unwrap(),
                Some(2),
                "round {round}: the fork id publisher and the TCP listener"
            );
            assert!(context.stop_discovery(TEST_TIMEOUT).await);
        }
    }

    /// A stop that ran out of time leaves the start in progress, but the network is shut down all
    /// the same: another start must be told so, and the first must spawn nothing when it goes on.
    #[tokio::test]
    async fn a_start_after_a_stop_that_timed_out_is_refused_as_shut_down() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        let (bootnodes, config) = suspending_start();
        let mut first = pin!(start_network(
            context.clone(),
            bootnodes,
            config,
            local_node.clone()
        ));
        assert!(poll_once(first.as_mut()).await.is_pending());
        // The start is not polled meanwhile, so the stop cannot see it end.
        assert!(!context.stop_discovery(Duration::from_millis(10)).await);
        let advertised = local_node.load();

        let second =
            start_network(context.clone(), vec![], discv5_only(), local_node.clone()).await;

        assert!(matches!(second, Err(NetworkError::Shutdown)), "{second:?}");
        assert!(Arc::ptr_eq(&local_node.load(), &advertised));
        let first = first.await;
        assert!(matches!(first, Err(NetworkError::Shutdown)), "{first:?}");
        assert_eq!(context.tracker.len(), 0, "a task outlived the stop");
        assert!(context.stop_discovery(TEST_TIMEOUT).await);
    }

    /// A failed start goes back to `Idle` for another try, but not once a stop was requested:
    /// that try would run after `stop_discovery` returned.
    #[tokio::test]
    async fn a_stop_during_a_start_that_fails_still_holds() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        let start = DiscoveryStart::claim(&context).unwrap();
        let mut stop = pin!(context.stop_discovery(TEST_TIMEOUT));
        assert!(poll_once(stop.as_mut()).await.is_pending());

        drop(start);

        assert!(stop.await);
        let before = local_node.load();
        let result =
            start_network(context.clone(), vec![], discv5_only(), local_node.clone()).await;
        assert!(matches!(result, Err(NetworkError::Shutdown)), "{result:?}");
        assert!(Arc::ptr_eq(&local_node.load(), &before));
        assert_eq!(context.tracker.len(), 0);
    }

    /// Stopping a network that never started is final too, and the refusal comes before the
    /// socket: the port is taken, and the start must not get as far as finding out.
    #[tokio::test]
    async fn a_start_after_a_stop_is_refused_before_it_touches_the_socket_or_the_record() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (mut context, local_node) = localhost_network(signer, localhost_node(&signer));
        let taken = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        context.network_config.udp_port = taken.local_addr().unwrap().port();
        assert!(context.stop_discovery(TEST_TIMEOUT).await);
        let before = local_node.load();

        let result =
            start_network(context.clone(), vec![], discv5_only(), local_node.clone()).await;

        assert!(matches!(result, Err(NetworkError::Shutdown)), "{result:?}");
        assert!(Arc::ptr_eq(&local_node.load(), &before));
        assert_eq!(context.tracker.len(), 0);
    }

    /// A stop that ran out of time leaves the server handling its last message. Calling again
    /// must wait for it, not report it gone because it was already told to stop.
    #[tokio::test]
    async fn a_repeated_stop_still_waits_for_the_server() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        start_network(context.clone(), vec![], discv5_only(), local_node)
            .await
            .unwrap();

        // Dropped while it waits, as when its time runs out. The server does not get to run
        // between the two polls, so it cannot have exited by the second.
        assert!(
            poll_once(pin!(context.stop_discovery(TEST_TIMEOUT)))
                .await
                .is_pending()
        );
        let mut again = pin!(context.stop_discovery(TEST_TIMEOUT));
        assert!(poll_once(again.as_mut()).await.is_pending());

        assert!(again.await);
    }

    #[tokio::test]
    async fn a_failed_start_can_be_tried_again() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (mut context, local_node) = localhost_network(signer, localhost_node(&signer));
        let taken = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        context.network_config.udp_port = taken.local_addr().unwrap().port();

        let failed =
            start_network(context.clone(), vec![], discv5_only(), local_node.clone()).await;
        assert!(
            matches!(failed, Err(NetworkError::UdpSocketError(_))),
            "{failed:?}"
        );

        drop(taken);
        context.network_config.udp_port = 0;
        start_network(context.clone(), vec![], discv5_only(), local_node)
            .await
            .unwrap();
        assert_eq!(running_discovery(&context).exit_reason(), None);
        assert!(context.stop_discovery(TEST_TIMEOUT).await);
    }

    fn fork_id(fork_next: u64) -> ForkId {
        ForkId {
            fork_hash: H32::from_low_u64_be(0xdead_beef),
            fork_next,
        }
    }

    /// Nothing ends the fork id publisher of a network that never started, so
    /// a refused start must not have spawned it.
    #[tokio::test]
    async fn a_refused_start_leaves_no_task_running() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let foreign = SecretKey::from_slice(&[8; 32]).unwrap();
        // The record is the signer's, so it is edited; the node is not, so
        // discovery refuses the identity.
        let (context, local_node) = localhost_network(signer, localhost_node(&foreign));

        let result = start_network(context.clone(), vec![], discv5_only(), local_node).await;

        assert!(
            matches!(
                result,
                Err(NetworkError::DiscoveryError(
                    DiscoveryServerError::ForeignSigner("node")
                ))
            ),
            "{result:?}"
        );
        assert_eq!(context.tracker.len(), 0, "a task outlived the refusal");
        assert!(
            context.stop_discovery(TEST_TIMEOUT).await,
            "there is no discovery to wait for"
        );
    }

    /// The caller stops discovery through the clone of the context it kept, and
    /// the fork id publisher ends with it.
    #[tokio::test]
    async fn stop_discovery_ends_the_server_and_its_fork_id_publisher() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        start_network(context.clone(), vec![], discv5_only(), local_node)
            .await
            .unwrap();
        let discovery = running_discovery(&context);
        assert_eq!(discovery.exit_reason(), None);
        assert_eq!(
            context.tracker.len(),
            2,
            "the fork id publisher and the TCP listener"
        );

        assert!(context.stop_discovery(TEST_TIMEOUT).await);

        assert_eq!(discovery.exit_reason(), Some(ExitReason::Normal));
        tokio::time::timeout(TEST_TIMEOUT, async {
            while context.tracker.len() > 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the fork id publisher must end once discovery is gone");
    }

    /// Shutdown stores the record right after stopping discovery, so an update
    /// still queued by then, or sent later, must not reach it.
    #[tokio::test]
    async fn no_enr_update_lands_after_discovery_stopped() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let (context, local_node) = localhost_network(signer, localhost_node(&signer));
        let (fork_id_tx, fork_id_rx) = watch::channel(None);
        let discovery = spawn_discovery(&context, local_node.clone(), fork_id_rx).await;
        *context.lock_discovery() = DiscoveryLifecycle::Running(discovery.clone());

        // While discovery runs, a new fork id reaches the record on a prune.
        fork_id_tx.send(Some(fork_id(1))).unwrap();
        discovery.prune().unwrap();
        tokio::time::timeout(TEST_TIMEOUT, async {
            while local_node.load().record.get_fork_id() != Some(&fork_id(1)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a running discovery must publish the fork id");

        fork_id_tx.send(Some(fork_id(2))).unwrap();
        discovery.prune().unwrap();
        assert!(context.stop_discovery(TEST_TIMEOUT).await);
        let stored = local_node.load();

        let _ = fork_id_tx.send(Some(fork_id(3)));
        assert!(
            discovery.prune().is_err(),
            "a stopped discovery must not take another message"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            Arc::ptr_eq(&local_node.load(), &stored),
            "the record changed after discovery stopped"
        );
    }

    #[test]
    fn advertising_local_entries_edits_the_seeded_record_instead_of_rebuilding_it() {
        let signer = SecretKey::from_slice(&[7; 32]).unwrap();
        let node = Node::new(
            "203.0.113.7".parse().unwrap(),
            30303,
            30303,
            public_key_from_signing_key(&signer),
        );
        // The slot as the initializer seeds it after a restart, at the persisted
        // `seq` plus one, with an entry a consumer set before the network started.
        let mut record = NodeRecord::from_node(&node, 100, &signer).unwrap();
        record
            .edit(&signer, |pairs| {
                assert!(pairs.set_extra(b"eth2", vec![0xab; 16]));
            })
            .unwrap();
        assert_eq!(record.seq, 101);
        let local_node = SharedLocalNode::new(LocalNode {
            node: node.clone(),
            record: record.clone(),
        });
        let fork_id = ForkId {
            fork_hash: H32::from_low_u64_be(0xdead_beef),
            fork_next: 42,
        };

        let advertised =
            advertise_local_entries(&local_node, Some(fork_id.clone()), &signer).unwrap();

        assert_eq!(
            advertised.record.seq, 102,
            "one bump on top of the seeded seq, never back to INITIAL_ENR_SEQ"
        );
        let (before, after) = (record.pairs(), advertised.record.pairs());
        assert_eq!(after.eth, Some(fork_id));
        assert_eq!(after.snap, Some(vec![1, 2]));
        assert_eq!(after.extra(b"eth2"), Some(vec![0xab; 16].into()));
        assert_eq!(
            (after.ip, after.ip6, after.tcp_port, after.udp_port),
            (before.ip, before.ip6, before.tcp_port, before.udp_port)
        );
        assert_eq!(advertised.node, node);
        assert!(advertised.record.verify_signature());
        assert!(
            Arc::ptr_eq(&local_node.load(), &advertised),
            "the advertised record must be what the slot serves"
        );
    }
}
