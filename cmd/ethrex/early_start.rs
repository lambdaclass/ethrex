//! What a node prepares for its start while it downloads a snapshot, see
//! `docs/l1/architecture/sync_auto.md`.
//!
//! The consensus client needs an execution client to sync, if only one that answers `SYNCING`. Peers have
//! to be found, and the blocks since the snapshot have to be fetched. None of this needs the state. So a
//! second, small node does it: it has the genesis block in memory, the same identity and the same ports, and it
//! never executes, builds or syncs anything. When the snapshot is checked and in place, it hands over the head,
//! the blocks and the peers, and ends. The node then executes the blocks like any others.
use crate::{
    cli::Options,
    initializers::{
        get_bootnodes, get_local_node_record, get_local_p2p_node_with_endpoints, get_signer,
        init_blockchain,
    },
    utils::{
        NodeConfigFile, get_client_version, get_client_version_string, read_jwtsecret_file,
        store_node_config_file,
    },
};
use ethrex_blockchain::{BlockchainOptions, BlockchainType};
use ethrex_common::{
    H256,
    types::{Block, BlockNumber, Genesis},
};
use ethrex_config::networks::Network;
use ethrex_p2p::{
    discovery::DiscoveryConfig,
    network::P2PContext,
    peer_handler::{BlockRequestOrder, HeaderFetchOutcome, PeerHandler},
    peer_table::PeerTableServer,
    rlpx::initiator::RLPxInitiator,
    sync::{BackfillConfig, HistoryChain, SyncMode},
    sync_manager::SyncManager,
    types::{LocalNode, SharedLocalNode},
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_rpc::{PreboundRpcListeners, RpcRole, bind_listener};
use ethrex_storage::{EngineType, Store};
use std::{
    any::Any,
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::runtime::Runtime;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, info, warn};

/// Limits for the blocks that wait in memory: a bit more than a day of them, as snapshots are not older, and
/// so many bytes. The node fetches the rest itself.
const MAX_BLOCKS: usize = 8_192;
const MAX_BYTES: usize = 1 << 30;
/// Bodies to ask one peer for.
const BODIES: usize = 64;
const PAUSE: Duration = Duration::from_secs(1);
/// For the small node to let go of its ports.
const END: Duration = Duration::from_secs(5);

pub(crate) struct EarlyStart {
    /// The genesis block, and blocks that nobody has executed.
    store: Store,
    peers: PeerHandler,
    local_node: SharedLocalNode,
    /// Everything that talks to peers. Its tasks do not end by themselves, so they have a runtime of their own.
    network: Option<Runtime>,
    ports: [SocketAddr; 2],
    engine: CancellationToken,
    engine_done: CancellationToken,
    /// As long as this exists, no sync begins.
    _no_sync: Box<dyn Any + Send + Sync>,
}

impl Drop for EarlyStart {
    fn drop(&mut self) {
        self.engine.cancel();
        // A runtime must not be dropped in an async task.
        if let Some(network) = self.network.take() {
            network.shutdown_background();
        }
    }
}

impl EarlyStart {
    /// Open the engine API and look for peers and for the blocks above `base`, the one of the snapshot.
    pub(crate) async fn begin(
        opts: &Options,
        network: &Network,
        datadir: &Path,
        genesis: Genesis,
        base: BlockNumber,
        (p2p_bind, p2p_external): (IpAddr, IpAddr),
        authrpc: SocketAddr,
    ) -> eyre::Result<Self> {
        let mut store = Store::new("", EngineType::InMemory)?;
        store.add_initial_state(genesis).await?;
        let blockchain = init_blockchain(
            store.clone(),
            BlockchainOptions {
                r#type: BlockchainType::L1,
                perf_logs_enabled: false,
                ..Default::default()
            },
        );
        let signer = get_signer(datadir);
        let (node, network_config) =
            get_local_p2p_node_with_endpoints(opts, &signer, p2p_bind, p2p_external);
        let record = get_local_node_record(datadir, &node, &signer)?;
        let local_node = SharedLocalNode::new(LocalNode {
            node: node.clone(),
            record,
        });
        let ports = [
            network_config.bind_tcp_addr(),
            network_config.bind_udp_addr(),
        ];

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("early-p2p")
            .enable_all()
            .build()?;
        let (target_peers, broadcast, lookup) = (
            opts.target_peers,
            opts.tx_broadcasting_time_interval,
            opts.lookup_interval,
        );
        let bootnodes = (!opts.p2p_disabled).then(|| get_bootnodes(opts, network, datadir));
        let discovery = DiscoveryConfig {
            discv4_enabled: opts.discv4_enabled,
            discv5_enabled: opts.discv5_enabled,
            nat_extip_set: opts.nat_extip.is_some(),
        };
        let (peer_store, peer_chain, peer_node) =
            (store.clone(), blockchain.clone(), local_node.clone());
        let started = runtime.spawn(async move {
            let table = PeerTableServer::spawn(node.node_id(), target_peers, peer_store.clone());
            let context = P2PContext::new(
                node,
                network_config,
                TaskTracker::new(),
                signer,
                table.clone(),
                peer_store,
                peer_chain,
                get_client_version_string(),
                None,
                broadcast,
                lookup,
            )?;
            let peers = PeerHandler::new(table, RLPxInitiator::spawn(context.clone()));
            if let Some(bootnodes) = bootnodes {
                ethrex_p2p::start_network(context, bootnodes, discovery, peer_node).await?;
            }
            eyre::Ok(peers)
        });
        let started = started.await;
        let peers = match started.map_err(eyre::Report::from).and_then(|peers| peers) {
            Ok(peers) => peers,
            Err(err) => {
                runtime.shutdown_background();
                return Err(err);
            }
        };

        let engine = CancellationToken::new();
        // From here on, everything ends when this is dropped. In full sync, blocks without a known parent are
        // kept, and answered with `SYNCING`.
        let syncer = SyncManager::new(
            peers.clone(),
            &SyncMode::Full,
            engine.clone(),
            blockchain.clone(),
            store.clone(),
            PathBuf::new(),
            BackfillConfig {
                mode: HistoryChain::Off,
                tx_index_horizon: 0,
            },
            TaskTracker::new(),
        )
        .await;
        let Some(no_sync) = syncer.hold_sync_cycles() else {
            runtime.shutdown_background();
            eyre::bail!("a sync has begun");
        };
        let mut early = Self {
            store: store.clone(),
            peers: peers.clone(),
            local_node: local_node.clone(),
            network: Some(runtime),
            ports,
            engine: engine.clone(),
            engine_done: CancellationToken::new(),
            _no_sync: no_sync,
        };
        // Only the consensus client is served. The public server is part of the RPC stack, so it gets a port
        // that nobody knows, and no methods.
        let nowhere = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let http = bind_listener(RpcRole::Http, nowhere).await?;
        let authrpc = bind_listener(RpcRole::AuthRpc, authrpc).await?;
        let (http_addr, authrpc_addr) = (http.local_addr()?, authrpc.local_addr()?);
        let bound = ethrex_rpc::bind_api_with_listeners(
            engine,
            http_addr,
            None,
            authrpc_addr,
            store.clone(),
            blockchain,
            read_jwtsecret_file(&opts.authrpc_jwtsecret),
            local_node,
            syncer,
            peers.clone(),
            get_client_version(),
            None,
            opts.gas_limit,
            opts.rpc_gas_cap,
            opts.extra_data.clone(),
            Default::default(),
            Default::default(),
            usize::try_from(opts.authrpc_max_inflight_body_size).unwrap_or(usize::MAX),
            Default::default(),
            PreboundRpcListeners {
                http_addr,
                authrpc_addr,
                ws_addr: None,
                http,
                authrpc,
                ws: None,
                ipc: None,
            },
        )
        .await?;
        early.engine_done = bound.authrpc_shutdown_handle().done_token();
        tokio::spawn(async move {
            if let Err(err) = bound.serve().await {
                warn!("The engine API ended before the snapshot was there: {err}");
            }
        });
        if let Some(network) = &early.network {
            network.spawn(fetch_blocks(store, peers, base));
        }
        info!(%authrpc_addr, "Syncing the consensus client and looking for peers and new blocks meanwhile");
        Ok(early)
    }

    /// End everything that talks to peers, and keep the peers for the next start from `datadir`. The engine
    /// API stays open.
    pub(crate) async fn stop_network(&mut self, datadir: &Path) {
        let Some(network) = self.network.take() else {
            return;
        };
        let (table, local_node) = (self.peers.peer_table.clone(), self.local_node.clone());
        let config = network.spawn(async move { NodeConfigFile::new(table, &local_node).await });
        if let Ok(Ok(config)) = tokio::time::timeout(END, config).await {
            info!(
                peers = config.known_peers.len(),
                "Keeping the peers that were found"
            );
            store_node_config_file(config, datadir.join("node_config.json"));
        }
        network.shutdown_background();
        let [tcp, udp] = self.ports;
        let is_free = async || {
            tokio::net::TcpListener::bind(tcp).await.is_ok()
                && tokio::net::UdpSocket::bind(udp).await.is_ok()
        };
        let freed = tokio::time::timeout(END, async {
            while !is_free().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        if freed.await.is_err() {
            warn!("The P2P ports {tcp} and {udp} are still in use");
        }
    }

    /// Close the engine API. The blocks stay until this is dropped.
    pub(crate) async fn stop_engine(&self) {
        self.engine.cancel();
        if tokio::time::timeout(END, self.engine_done.cancelled())
            .await
            .is_err()
        {
            warn!("The engine API did not close in time");
        }
    }

    /// Give `store` the blocks up to the last head that the consensus client named, as far down as they are
    /// there. Returns that head, unless it is only a block that was sent: nobody has said that it is the head.
    pub(crate) async fn hand_over(&self, store: &Store) -> eyre::Result<Option<H256>> {
        let Some((head, is_named)) = self.peers.sync_target() else {
            return Ok(None);
        };
        let (mut hash, mut blocks) = (head, Vec::new());
        while !store.is_canonical_sync(hash)?
            && let Some(block) = self.store.get_pending_block(hash).await?
        {
            hash = block.header.parent_hash;
            blocks.push(block);
        }
        info!(
            ?head,
            blocks = blocks.len(),
            complete = store.is_canonical_sync(hash)?,
            "Blocks that were fetched meanwhile"
        );
        store.hold_blocks(blocks);
        Ok(is_named.then_some(head))
    }
}

/// Keep fetching what is missing between `base` and the head that the consensus client named last, newest first.
/// So what is there always reaches up to the head. All of it follows from the hash of the head: peers
/// cannot send another header or body.
async fn fetch_blocks(store: Store, mut peers: PeerHandler, base: BlockNumber) {
    // Number and parent of the blocks that are there, and how many bytes were fetched.
    let mut known: HashMap<H256, (BlockNumber, H256)> = HashMap::new();
    let (mut bytes, mut is_announced) = (0, false);
    loop {
        tokio::time::sleep(PAUSE).await;
        let Some((mut hash, _)) = peers.sync_target() else {
            continue;
        };
        let is_complete = loop {
            match known.get(&hash) {
                Some((number, _)) if *number <= base.saturating_add(1) => break true,
                Some((_, parent)) => hash = *parent,
                // The consensus client may have sent it.
                None => match store.get_pending_block(hash).await {
                    Ok(Some(block)) => {
                        known.insert(hash, (block.header.number, block.header.parent_hash));
                    }
                    _ => break false,
                },
            }
        };
        if is_complete && !is_announced {
            is_announced = true;
            info!(
                blocks = known.len(),
                "All blocks since the snapshot are there"
            );
        }
        if is_complete || known.len() >= MAX_BLOCKS || bytes >= MAX_BYTES {
            continue;
        }
        let order = BlockRequestOrder::NewToOld;
        let Ok(HeaderFetchOutcome::Headers(mut headers)) =
            peers.request_block_headers_from_hash(hash, order).await
        else {
            continue;
        };
        // None are left if the consensus client is behind the snapshot.
        headers.retain(|header| header.number > base);
        headers.truncate(MAX_BLOCKS.saturating_sub(known.len()));
        let mut left = headers.as_slice();
        while !left.is_empty() && bytes < MAX_BYTES {
            let part = &left[..left.len().min(BODIES)];
            let bodies = match peers.request_block_bodies(part).await {
                Ok(Some(bodies)) if !bodies.is_empty() => bodies,
                _ => break,
            };
            left = left.get(bodies.len()..).unwrap_or_default();
            for (header, body) in part.iter().cloned().zip(bodies) {
                let entry = (header.number, header.parent_hash);
                let block = Block { header, body };
                let hash = block.hash();
                bytes += block.length();
                if let Err(err) = store.add_pending_block(block) {
                    warn!("Could not keep a block: {err}");
                    return;
                }
                known.insert(hash, entry);
            }
        }
        debug!(blocks = known.len(), bytes, "Blocks since the snapshot");
    }
}
