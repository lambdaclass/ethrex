use crate::cli::Options as L1Options;
use crate::initializers::{
    self, get_authrpc_socket_addr, get_http_socket_addr, get_local_node_record, get_local_p2p_node,
    get_network, get_signer, get_ws_socket_addr, init_blockchain, init_network,
    regenerate_head_state,
};
use crate::l2::{L2Options, SequencerOptions};
use crate::utils::{
    NodeConfigFile, get_channel, get_client_version, get_client_version_string, init_datadir,
    read_jwtsecret_file, stop_discovery_at_shutdown, store_node_config_file,
};
use ethrex_blockchain::{Blockchain, BlockchainType, L2Config};
use ethrex_common::Address;
use ethrex_common::fd_limit::raise_fd_limit;
use ethrex_common::types::fee_config::{FeeConfig, L1FeeConfig, OperatorFeeConfig};
use ethrex_l2::SequencerConfig;
use ethrex_l2::sequencer::block_producer::{self, block_producer_protocol};
use ethrex_l2::sequencer::l1_committer::{self, l1_committer_protocol, regenerate_state};
use ethrex_l2::sequencer::native_rollup::settlement::check_l2_rules;
use ethrex_l2::sequencer::{SequencerState, initial_sequencer_status, initial_trusted_sequencer};
use ethrex_l2_sdk::get_native_rollup_chain_id;
use ethrex_p2p::{
    network::P2PContext,
    peer_handler::PeerHandler,
    peer_table::PeerTableServer,
    rlpx::{
        initiator::RLPxInitiator,
        l2::{
            block_importer::L2BlockImporter,
            l2_connection::{BatchQueue, P2PBasedContext},
            messages::ChainIdentity,
        },
    },
    sync::{BackfillConfig, HistoryChain, reconcile_history_bounds_at_startup},
    sync_manager::SyncManager,
    types::{LocalNode, SharedLocalNode},
};
use ethrex_rpc::{EthClient, SubscriptionManager, WebSocketConfig};
use ethrex_storage::{Store, StoreConfig};
use ethrex_storage_rollup::{EngineTypeRollup, RollupStoreError, StoreRollup};
use eyre::{OptionExt, WrapErr};

use spawned_concurrency::tasks::ActorRef;
use std::{fs::read_to_string, path::Path, sync::Arc, time::Duration};
use tokio::task::JoinSet;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, Registry, layer::SubscriberExt, reload};
use tui_logger::{LevelFilter, TuiTracingSubscriberLayer};
use url::Url;

#[allow(clippy::too_many_arguments)]
async fn init_rpc_api(
    opts: &L1Options,
    l2_opts: &L2Options,
    peer_handler: Option<PeerHandler>,
    shared_local_node: SharedLocalNode,
    store: Store,
    blockchain: Arc<Blockchain>,
    syncer: Option<Arc<SyncManager>>,
    tracker: TaskTracker,
    rollup_store: StoreRollup,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
    l2_gas_limit: u64,
    ws: Option<WebSocketConfig>,
    cancel_token: CancellationToken,
) -> eyre::Result<()> {
    init_datadir(&opts.datadir);

    let allowed_namespaces: std::collections::HashSet<_> = opts.http_api.iter().copied().collect();
    let ethrex_namespace_allowed = l2_opts.http_api_ethrex;

    // Reject conflicting listener addresses at config time, before anything binds. The L2
    // node binds no Auth-RPC listener, so only HTTP and WebSocket can conflict.
    initializers::validate_rpc_addrs(
        get_http_socket_addr(opts),
        None,
        ws.as_ref().map(|ws| ws.addr),
    )?;

    // Bind in the foreground so a bind failure aborts node startup with an actionable
    // error instead of being swallowed by a detached task; serve in the background.
    let bound = ethrex_l2_rpc::bind_api(
        cancel_token.clone(),
        get_http_socket_addr(opts),
        ws,
        get_authrpc_socket_addr(opts),
        store,
        blockchain,
        read_jwtsecret_file(&opts.authrpc_jwtsecret),
        shared_local_node,
        syncer,
        peer_handler,
        get_client_version(),
        get_valid_delegation_addresses(l2_opts),
        l2_opts.sponsor_private_key,
        rollup_store,
        log_filter_handler,
        l2_gas_limit,
        opts.rpc_gas_cap,
        l2_opts.sponsored_gas_limit,
        allowed_namespaces,
        ethrex_namespace_allowed,
        initializers::get_log_query_limits(opts),
    )
    .await?;

    // Fatal: if the L2 RPC server dies, cancel the sequencer token so the node shuts down
    // (rather than run on without RPC). The token is the sequencer's, so the L2 `select!`
    // observes the cancellation and tears the sequencer down too.
    initializers::spawn_fatal(&tracker, cancel_token, "L2 RPC server", bound.serve());
    Ok(())
}

fn get_valid_delegation_addresses(l2_opts: &L2Options) -> Vec<Address> {
    let Some(ref path) = l2_opts.sponsorable_addresses_file_path else {
        warn!("No valid addresses provided, ethrex_SendTransaction will always fail");
        return Vec::new();
    };
    let addresses: Vec<Address> = read_to_string(path)
        .unwrap_or_else(|_| panic!("Failed to load file {path}"))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.to_string().parse::<Address>())
        .filter_map(Result::ok)
        .collect();
    if addresses.is_empty() {
        warn!("No valid addresses provided, ethrex_SendTransaction will always fail");
    }
    addresses
}

/// The engine that this build has for the rollup store.
#[cfg(feature = "l2-sql")]
pub(super) const ROLLUP_STORE_ENGINE: EngineTypeRollup = EngineTypeRollup::SQL;
#[cfg(not(feature = "l2-sql"))]
pub(super) const ROLLUP_STORE_ENGINE: EngineTypeRollup = EngineTypeRollup::InMemory;

pub async fn init_rollup_store(datadir: &Path) -> eyre::Result<StoreRollup> {
    let rollup_store = StoreRollup::new(datadir, ROLLUP_STORE_ENGINE)
        .wrap_err_with(|| format!("failed to open the rollup store {}", datadir.display()))?;
    rollup_store.init().await.wrap_err_with(|| {
        format!(
            "failed to initialize the rollup store {}",
            datadir.display()
        )
    })?;
    Ok(rollup_store)
}

fn init_metrics(opts: &L1Options, network: &str, tracker: TaskTracker) {
    // Initialize node version metrics
    ethrex_metrics::node::MetricsNode::init(
        env!("CARGO_PKG_VERSION"),
        env!("VERGEN_GIT_SHA"),
        &get_channel(),
        env!("VERGEN_RUSTC_SEMVER"),
        env!("VERGEN_RUSTC_HOST_TRIPLE"),
        network,
    );

    tracing::info!(
        "Starting metrics server on {}:{}",
        opts.metrics_addr,
        opts.metrics_port
    );
    let metrics_api = ethrex_metrics::l2::api::start_prometheus_metrics_api(
        opts.metrics_addr.clone(),
        opts.metrics_port.clone(),
    );
    // Metrics is a non-fatal sidecar: its failure is logged loudly but must not down the node.
    initializers::spawn_logged(&tracker, "metrics server", metrics_api);
}

pub fn init_tracing(
    opts: &L2Options,
) -> (
    Option<reload::Handle<EnvFilter, Registry>>,
    Option<tracing_appender::non_blocking::WorkerGuard>,
) {
    if !opts.sequencer_opts.no_monitor {
        let default_filter = "info,reqwest_tracing=off,hyper=off,libsql=off,ethrex::initializers=off,ethrex::l2::initializers=off,ethrex::l2::command=off";
        let level_filter = EnvFilter::builder().parse_lossy(
            std::env::var("RUST_LOG")
                .as_deref()
                .unwrap_or(default_filter),
        );
        let subscriber = tracing_subscriber::registry()
            .with(TuiTracingSubscriberLayer)
            .with(level_filter);
        tracing::subscriber::set_global_default(subscriber)
            .expect("setting default subscriber failed");
        tui_logger::init_logger(LevelFilter::max()).expect("Failed to initialize tui_logger");
        crate::config::emit_deprecated_env_warnings_once();

        // Monitor already registers all log levels
        (None, None)
    } else {
        let (handle, guard) = initializers::init_tracing(&opts.node_opts);
        (Some(handle), guard)
    }
}

async fn shutdown_sequencer_handles(
    committer_handle: Option<ActorRef<l1_committer::L1Committer>>,
    block_producer_handle: Option<ActorRef<block_producer::BlockProducer>>,
) {
    // Sending Abort triggers ctx.stop() and lets the actor unwind cleanly.
    if let Some(handle) = committer_handle {
        handle
            .send(l1_committer_protocol::Abort)
            .inspect_err(|err| warn!("Failed to send committer abort: {err:?}"))
            .ok();
    }
    if let Some(handle) = block_producer_handle {
        handle
            .send(block_producer_protocol::Abort)
            .inspect_err(|err| warn!("Failed to send block producer abort: {err:?}"))
            .ok();
    }
}

/// Apply CLI precedence and reject legacy or interrupted datadirs before opening a writer.
pub(crate) fn validate_l2_storage_backend_and_datadir(
    cli_backend: Option<crate::cli::StorageBackendArg>,
    datadir: Option<&Path>,
    role: &str,
) -> eyre::Result<()> {
    let effective_backend = match cli_backend {
        Some(arg) => arg.as_str(),
        None => {
            let env_backend =
                crate::labs_self_heal::read_env_utf8_strict("ETHREX_STORAGE_BACKEND")?;
            crate::labs_self_heal::normalize_storage_backend_name(env_backend.as_deref())?
        }
    };
    crate::labs_self_heal::normalize_storage_backend_name(Some(effective_backend))?;
    if let Some(dir) = datadir {
        crate::cli::validate_l2_datadir_layout(dir, role)?;
    }
    Ok(())
}

/// An L2 does not do the checks that `--verify-database` asks for, so it leaves such a database alone until
/// an L1 node has done them.
pub(crate) fn refuse_database_under_verification(datadir: &Path) -> eyre::Result<()> {
    eyre::ensure!(
        !ethrex_storage::verification::Verification::protects(datadir)?,
        "the database in {} waits for the verification that --verify-database asked for, or failed it. An L2 neither uses nor deletes it. `ethrex removedb` deletes it",
        datadir.display()
    );
    // The request may be in the other half of a database that is being moved.
    for dir in [Some(datadir), datadir.parent()].into_iter().flatten() {
        let marker = dir.join(crate::initializers::MIGRATION_MARKER_FILENAME);
        eyre::ensure!(
            !marker.try_exists()?,
            "the migration of a database in {} was interrupted ({}). An L2 neither uses nor deletes it",
            dir.display(),
            marker.display()
        );
    }
    Ok(())
}

/// Whether to use an L2 journal, and if so whether it can be created. Creation is explicit: later
/// starts find the file, or require it if `mode` is `existing`.
///
/// An empty file is what a start that was killed while it created the journal leaves: the complete
/// journal replaces it at once. So the next start creates the journal again.
pub fn l2_journal_mode(mode: Option<&str>, journal: &Path) -> eyre::Result<Option<bool>> {
    let create = match mode {
        Some("create") => true,
        Some("existing") => false,
        None => match std::fs::symlink_metadata(journal) {
            Ok(metadata) => {
                let is_empty = metadata.is_file() && metadata.len() == 0;
                if is_empty {
                    warn!(
                        "The block journal {} is empty, as an interrupted creation leaves it. Creating it again. If it was restored from a backup, the blocks it had are missing",
                        journal.display()
                    );
                }
                is_empty
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        },
        Some(_) => {
            return Err(eyre::eyre!(
                "ETHREX_L2_BLOCK_JOURNAL must be create or existing"
            ));
        }
    };
    Ok(Some(create))
}

/// Complete an interrupted leadership change and restore journaled blocks before RPC starts.
pub async fn recover_l2_chain(
    store: &Store,
    rollup_store: &StoreRollup,
    blockchain: &Arc<Blockchain>,
    journal: &Path,
    create_journal: Option<bool>,
) -> eyre::Result<()> {
    // Regenerate only through the target so abandoned blocks are never
    // executed or checkpointed. Keep the intent until journal and SQL also agree.
    let rewind = store.pending_l2_rewind()?;
    if let Some((batch, hash, journaled)) = rewind {
        let header = store
            .get_block_header_by_hash(hash)?
            .ok_or_else(|| eyre::eyre!("missing rewind header"))?;
        let number = header.number;
        if journaled != create_journal.is_some()
            || store.get_canonical_block_hash_sync(number)? != Some(hash)
            || rollup_store
                .get_block_numbers_by_batch(batch)
                .await?
                .and_then(|v| v.last().copied())
                != Some(number)
            || store
                .inline_merkle_v2_rollback_floor()
                .is_some_and(|floor| number < floor)
        {
            return Err(eyre::eyre!(
                "invalid L2 rewind target or journal configuration"
            ));
        }
        // FCU requires the exact native block state. The target may itself
        // have been in the unsealed suffix lost on process death. Regeneration
        // takes an exclusive upper bound, even though FCU takes the head.
        let end = number
            .checked_add(1)
            .ok_or_else(|| eyre::eyre!("L2 rewind height overflow"))?;
        regenerate_state(store, rollup_store, blockchain, Some(end)).await?;
        store
            .forkchoice_update(vec![], number, hash, Some(number), Some(number))
            .await?;
    } else {
        regenerate_state(store, rollup_store, blockchain, None).await?;
    }

    // Attaching it verifies its database UUID and lineage before the sequencer or any RPC
    // listener starts.
    if let Some(create) = create_journal {
        let mut pending = store.attach_l2_journal(journal, create && rewind.is_none())?;
        if let Some((_, hash, _)) = rewind {
            let header = store
                .get_block_header_by_hash(hash)?
                .ok_or_else(|| eyre::eyre!("missing rewind target"))?;
            store.apply_l2_rewind(&header)?;
            pending.clear();
        }
        for block in pending {
            let hash = block.hash();
            let fee = rollup_store
                .get_fee_config_by_block(hash)
                .await?
                .ok_or_else(|| eyre::eyre!("missing fee config for journal block {hash:#x}"))?;
            blockchain.add_l2_block(block, fee)?;
            ethrex_blockchain::fork_choice::apply_fork_choice(store, hash, hash, hash, None)
                .await?;
        }
    }

    if let Some((batch, _, _)) = rewind {
        rollup_store.revert_to_batch(batch).await?;
        store.complete_l2_rewind()?;
    }

    Ok(())
}

pub async fn init_l2(
    mut opts: L2Options,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
) -> eyre::Result<()> {
    raise_fd_limit()?;
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    eyre::ensure!(
        opts.node_opts.instant_boot.is_none(),
        "Instant Boot is only supported on L1"
    );
    eyre::ensure!(
        !opts.node_opts.verify_database,
        "--verify-database is only supported on L1"
    );
    let datadir = opts.node_opts.datadir.clone();
    validate_l2_storage_backend_and_datadir(opts.node_opts.storage_backend, Some(&datadir), "L2")?;
    check_rollup_store_outlives_a_restart(&datadir, ROLLUP_STORE_ENGINE)?;
    // Before anything is created or changed.
    let journal = datadir.join("ethrexdb.journal");
    let create_journal = l2_journal_mode(
        crate::labs_self_heal::read_env_utf8_strict("ETHREX_L2_BLOCK_JOURNAL")?.as_deref(),
        &journal,
    )?;
    init_datadir(&opts.node_opts.datadir);
    let _datadir_lock = if cfg!(feature = "l2-sql") || !crate::utils::is_memory_datadir(&datadir) {
        Some(crate::labs_self_heal::DatadirLock::try_acquire(&datadir)?)
    } else {
        None
    };
    refuse_database_under_verification(&datadir)?;

    let rollup_store_dir = datadir.join("rollup_store");

    // Checkpoints are stored in the main datadir
    let checkpoints_dir = datadir.clone();

    let network = get_network(&opts.node_opts);

    let genesis = network.get_genesis()?;
    // An explicit size skips memory detection entirely; the default path runs
    // it once and logs the derivation.
    let store_config = opts
        .node_opts
        .history_cache_size
        .map(StoreConfig::with_history_cache_size)
        .unwrap_or_default();
    let store = crate::initializers::init_store_with_config_and_backend(
        &datadir,
        genesis.clone(),
        store_config,
        Some("ethrexdb-pure"),
    )
    .await?;
    let rollup_store = init_rollup_store(&rollup_store_dir).await?;
    // Before anything reads a fee config or changes the canonical chain.
    let moved_fee_configs = rollup_store
        .move_fee_configs_by_number(|number| {
            store
                .get_canonical_block_hash_sync(number)
                .map_err(|e| RollupStoreError::Custom(e.to_string()))
        })
        .await?;
    if moved_fee_configs > 0 {
        info!("The fee configs of {moved_fee_configs} blocks are now stored by block hash");
    }

    let operator_fee_config = get_operator_fee_config(&opts.sequencer_opts)?;
    let l1_fee_config = get_l1_fee_config(&opts.sequencer_opts);

    let fee_config = FeeConfig {
        base_fee_vault: opts
            .sequencer_opts
            .block_producer_opts
            .base_fee_vault_address,
        operator_fee_config,
        l1_fee_config,
    };

    // We wrap fee_config in an Arc<RwLock> to let the watcher
    // update the L1 fee periodically.
    let l2_config = L2Config {
        fee_config: Arc::new(std::sync::RwLock::new(fee_config)),
    };

    let blockchain_opts = ethrex_blockchain::BlockchainOptions {
        max_mempool_size: opts.node_opts.mempool_max_size,
        r#type: BlockchainType::L2(l2_config),
        perf_logs_enabled: true,
        max_blobs_per_block: None, // L2 doesn't support blob transactions
        blob_sampling_enabled: false, // L2 rejects blob txs; no eth/72 sampling
        blob_eager_provider: false,
        precompute_witnesses: opts.node_opts.precompute_witnesses,
        private_mempool: opts.node_opts.mempool_private,
        precompile_cache_enabled: true,
        min_tip_wei: opts.node_opts.mempool_min_tip,
        price_bump_percent: opts.node_opts.mempool_price_bump,
        blob_price_bump_percent: opts.node_opts.mempool_blob_price_bump,
        max_queued_txs_per_account: opts.node_opts.mempool_max_queued_txs_per_account,
        bal_parallel_exec_enabled: true,
        bal_prefetch_enabled: true,
        bal_parallel_trie_enabled: true,
        max_reorg_depth: opts.node_opts.max_reorg_depth,
        gap_admit_occupancy_threshold: opts.node_opts.mempool_gap_admit_occupancy_threshold,
        mempool_prewarm_enabled: true,
    };

    let blockchain = init_blockchain(store.clone(), blockchain_opts.clone());

    recover_l2_chain(&store, &rollup_store, &blockchain, &journal, create_journal).await?;

    let signer = get_signer(&datadir);

    let (local_p2p_node, network_config) = get_local_p2p_node(&opts.node_opts, &signer);

    let local_node_record = get_local_node_record(&datadir, &local_p2p_node, &signer)?;

    // Build the shared live identity Arc once; threaded into RPC, discovery, and shutdown.
    let shared_local_node: SharedLocalNode = SharedLocalNode::new(LocalNode {
        node: local_p2p_node.clone(),
        record: local_node_record,
    });

    // TODO: Check every module starts properly.
    let tracker = TaskTracker::new();
    let mut join_set = JoinSet::new();

    let cancel_token = tokio_util::sync::CancellationToken::new();

    // `opts.sequencer_opts` holds defaults from here on: read `sequencer_cfg` instead.
    let sequencer_cfg: SequencerConfig = std::mem::take(&mut opts.sequencer_opts).try_into()?;
    let sequencer_state = SequencerState::from(initial_sequencer_status(&sequencer_cfg));
    let trusted_sequencer = initial_trusted_sequencer(&sequencer_cfg);

    let (peer_handler, syncer, p2p_context) = if !opts.node_opts.p2p_disabled {
        if !sequencer_cfg.based.enabled {
            blockchain.set_synced();
        }
        let peer_table = PeerTableServer::spawn(
            local_p2p_node.node_id(),
            opts.node_opts.target_peers,
            store.clone(),
        );
        let p2p_context = P2PContext::new(
            local_p2p_node.clone(),
            network_config,
            tracker.clone(),
            signer,
            peer_table.clone(),
            store.clone(),
            blockchain.clone(),
            get_client_version_string(),
            #[cfg(feature = "l2")]
            Some(P2PBasedContext {
                store_rollup: rollup_store.clone(),
                signer: Arc::new(sequencer_cfg.l1_committer.signer.clone()),
                chain: ChainIdentity {
                    chain_id: genesis.config.chain_id,
                    genesis_hash: genesis.get_block().hash(),
                },
                block_importer: L2BlockImporter::spawn(
                    store.clone(),
                    blockchain.clone(),
                    rollup_store.clone(),
                    sequencer_state.clone(),
                    trusted_sequencer.clone(),
                ),
                batch_queue: BatchQueue::default(),
            }),
            opts.node_opts.tx_broadcasting_time_interval,
            opts.node_opts.lookup_interval,
        )
        .expect("P2P context could not be created");
        let initiator = RLPxInitiator::spawn(p2p_context.clone());
        let peer_handler = PeerHandler::new(peer_table, initiator);

        let syncer = init_syncer(
            &opts.node_opts,
            peer_handler.clone(),
            cancel_token.clone(),
            blockchain.clone(),
            store.clone(),
            tracker.clone(),
        )
        .await;

        // TODO: This should be handled differently, the current problem
        // with using opts.node_opts.p2p_disabled is that with the removal
        // of the l2 feature flag, p2p_disabled is set to false by default
        // prioritizing the L1 UX.
        init_network(
            &opts.node_opts,
            &network,
            &datadir,
            peer_handler.clone(),
            tracker.clone(),
            blockchain.clone(),
            p2p_context.clone(),
            shared_local_node.clone(),
        )
        .await?;
        (
            Some(peer_handler),
            Some(Arc::new(syncer)),
            Some(p2p_context),
        )
    } else {
        // No sync manager runs here to reconcile the history bounds of a database created
        // before they were tracked, and `eth_capabilities` reports no history until then.
        tracker.spawn(reconcile_history_bounds_at_startup(
            store.clone(),
            cancel_token.clone(),
        ));
        (None, None, None)
    };

    let l2_gas_limit = ethrex_l2::sequencer::utils::get_l2_gas_limit(
        sequencer_cfg.eth.rpc_url.clone(),
        sequencer_cfg.l1_watcher.bridge_address,
    )
    .await?;

    // Create WebSocket config when WS is enabled.
    let ws_config = if opts.node_opts.ws_enabled {
        Some(WebSocketConfig {
            addr: get_ws_socket_addr(&opts.node_opts),
            subscription_manager: SubscriptionManager::spawn(store.clone()),
        })
    } else {
        None
    };

    // Created before the RPC starts so the same token drives both the RPC graceful
    // shutdown and the sequencer `select!` below (avoids a split-brain shutdown).
    let sequencer_cancellation_token = CancellationToken::new();

    init_rpc_api(
        &opts.node_opts,
        &opts,
        peer_handler.clone(),
        shared_local_node.clone(),
        store.clone(),
        blockchain.clone(),
        syncer,
        tracker.clone(),
        rollup_store.clone(),
        log_filter_handler,
        l2_gas_limit,
        ws_config.clone(),
        sequencer_cancellation_token.clone(),
    )
    .await?;

    // Initialize metrics if enabled
    if opts.node_opts.metrics_enabled {
        init_metrics(&opts.node_opts, &network.to_string(), tracker.clone());
        initializers::spawn_history_metrics_collector(
            store.clone(),
            &tracker,
            cancel_token.clone(),
        );
        initializers::spawn_datadir_size_collector(datadir.clone(), &tracker, cancel_token.clone());
    }

    let l2_url = Url::parse(&format!(
        "http://{}:{}",
        opts.node_opts.http_addr, opts.node_opts.http_port
    ))
    .map_err(|err| eyre::eyre!("Failed to parse L2 RPC URL: {err}"))?;
    let (committer_handle, block_producer_handle, l2_sequencer) = ethrex_l2::start_l2(
        store,
        rollup_store,
        blockchain.clone(),
        sequencer_cfg,
        sequencer_state,
        trusted_sequencer,
        sequencer_cancellation_token.clone(),
        l2_url,
        genesis,
        checkpoints_dir,
        l2_gas_limit,
        ws_config.as_ref().map(|ws| ws.subscription_manager.clone()),
    )
    .await?;
    join_set.spawn(l2_sequencer);

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            shutdown_sequencer_handles(
                committer_handle.clone(),
                block_producer_handle.clone()
            ).await;
            join_set.abort_all();
        }
        _ = sequencer_cancellation_token.cancelled() => {
            shutdown_sequencer_handles(committer_handle.clone(), block_producer_handle.clone()).await;
        }
    }
    info!("Server shut down started...");
    let node_config_path = datadir.join("node_config.json");
    info!(path = %node_config_path.display(), "Storing node config");
    cancel_token.cancel();
    if let Some(ref p2p_ctx) = p2p_context {
        p2p_ctx.begin_snap_serving_shutdown();
    }
    if !blockchain
        .cancel_and_drain_payload_builds(Duration::from_secs(5))
        .await
    {
        tracing::error!(
            "Active payload-building blocking work did not finish within L2 shutdown drain budget"
        );
    }
    if let Some(ref p2p_ctx) = p2p_context
        && !p2p_ctx.drain_snap_serving(Duration::from_secs(5)).await
    {
        tracing::error!(
            "Active snap-serving blocking work did not finish within L2 shutdown drain budget"
        );
    }
    if let Some(ref p2p_ctx) = p2p_context {
        let peer_handler = peer_handler.ok_or_eyre("Peer handler not initialized")?;
        stop_discovery_at_shutdown(p2p_ctx, &shared_local_node).await;
        let config = NodeConfigFile::new(peer_handler.peer_table, &shared_local_node).await;
        store_node_config_file(config, node_config_path);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    info!("Server shutting down!");
    // A shutdown initiated by a failing subsystem exits non-zero so orchestrators can tell
    // a crashed node from a clean signal-triggered stop.
    if let Some(cause) = initializers::fatal_shutdown_cause() {
        return Err(eyre::eyre!(
            "node shut down after a fatal subsystem failure: {cause}"
        ));
    }
    Ok(())
}

/// Fails if a restart would keep the chain of an L2 and lose its rollup store, which has the batches
/// of the chain's blocks, and the fee configs that its last blocks are executed again with when the
/// node starts.
///
/// The one of a native rollup has the EXECUTE inputs of the blocks that are not settled yet. An
/// input can be made again only from the state of the parent of its block, which the node keeps for
/// the last blocks: without the others, the rollup could never settle again.
pub(super) fn check_rollup_store_outlives_a_restart(
    datadir: &Path,
    rollup_store_engine: EngineTypeRollup,
) -> eyre::Result<()> {
    let chain_is_on_disk = !crate::utils::is_memory_datadir(datadir);
    if chain_is_on_disk && rollup_store_engine == EngineTypeRollup::InMemory {
        return Err(eyre::eyre!(
            "an L2 with its chain on disk ({}) needs its rollup store on disk too, and this build \
             only has one in memory: a restart would lose the batches and the fee configs of its \
             blocks, or the EXECUTE inputs of the blocks of a native rollup that are not settled \
             yet. Build with the `l2-sql` feature, or use `--datadir memory` for a chain that a \
             restart also loses",
            datadir.display()
        ));
    }
    Ok(())
}

/// Fails if the rollup contract settles the blocks of another chain id than `chain_id`, the one of the
/// L2: every `advance()` would revert, from block 1 on.
async fn check_l2_chain_id(
    l1_rpc_urls: &[Url],
    contract_address: Address,
    chain_id: u64,
) -> eyre::Result<()> {
    let l1_client = EthClient::new_with_multiple_urls(l1_rpc_urls.to_vec())?;
    let settled_chain_id = get_native_rollup_chain_id(&l1_client, contract_address)
        .await
        .wrap_err("failed to get the chain id of the native rollup contract")?;
    if settled_chain_id != chain_id {
        return Err(eyre::eyre!(
            "the L2 genesis has the chain id {chain_id}, and the native rollup contract at \
             {contract_address:#x} settles only blocks of the chain id {settled_chain_id}"
        ));
    }
    Ok(())
}

pub async fn init_native_rollup_l2(
    opts: L2Options,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
) -> eyre::Result<()> {
    use ethrex_l2::NativeRollupConfig;
    use ethrex_l2_rpc::signer::LocalSigner;

    raise_fd_limit()?;
    let datadir = opts.node_opts.datadir.clone();
    validate_l2_storage_backend_and_datadir(
        opts.node_opts.storage_backend,
        Some(&datadir),
        "native rollup",
    )?;
    check_rollup_store_outlives_a_restart(&datadir, ROLLUP_STORE_ENGINE)?;
    init_datadir(&opts.node_opts.datadir);
    let _datadir_lock = if cfg!(feature = "l2-sql") || !crate::utils::is_memory_datadir(&datadir) {
        Some(crate::labs_self_heal::DatadirLock::try_acquire(&datadir)?)
    } else {
        None
    };
    refuse_database_under_verification(&datadir)?;

    let network = get_network(&opts.node_opts);
    let genesis = network.get_genesis()?;
    // The deployer checks this too, but the hash of the genesis block, which the contract has, does
    // not cover the chain config: the node can get another one with the same genesis block.
    check_l2_rules(&genesis).map_err(|e| eyre::eyre!(e))?;
    let native_opts = &opts.sequencer_opts.native_rollup_opts;
    let contract_address = native_opts
        .contract_address
        .ok_or_else(|| eyre::eyre!("--native-rollups.contract-address is required"))?;
    let l1_rpc_urls = opts.sequencer_opts.eth_opts.rpc_url.clone();
    // The hash of the genesis block does not cover the chain id either. This is before the store is
    // opened, as opening it writes the chain config of the genesis to it.
    check_l2_chain_id(&l1_rpc_urls, contract_address, genesis.config.chain_id).await?;
    let store = crate::initializers::init_store_with_config_and_backend(
        &datadir,
        genesis,
        StoreConfig::default(),
        Some("ethrexdb-pure"),
    )
    .await?;

    // Native rollup L2 uses BlockchainType::L1 because the whole point of native
    // rollups is that L2 blocks run through an unmodified L1 execution environment
    // (the EXECUTE precompile). The L2 must produce blocks that the L1 VM can
    // re-execute identically, so the L2 node uses the same precompile set and
    // execution rules as L1.
    let blockchain_opts = ethrex_blockchain::BlockchainOptions {
        max_mempool_size: opts.node_opts.mempool_max_size,
        r#type: BlockchainType::L1,
        perf_logs_enabled: true,
        max_blobs_per_block: None,
        blob_sampling_enabled: false, // L2 rejects blob txs; no eth/72 sampling
        blob_eager_provider: false,
        precompute_witnesses: opts.node_opts.precompute_witnesses,
        precompile_cache_enabled: true,
        max_queued_txs_per_account: opts.node_opts.mempool_max_queued_txs_per_account,
        bal_parallel_exec_enabled: true,
        bal_prefetch_enabled: true,
        bal_parallel_trie_enabled: true,
        max_reorg_depth: opts.node_opts.max_reorg_depth,
        gap_admit_occupancy_threshold: opts.node_opts.mempool_gap_admit_occupancy_threshold,
        private_mempool: opts.node_opts.mempool_private,
        price_bump_percent: opts.node_opts.mempool_price_bump,
        blob_price_bump_percent: opts.node_opts.mempool_blob_price_bump,
        min_tip_wei: opts.node_opts.mempool_min_tip,
        mempool_prewarm_enabled: true,
    };

    let blockchain = init_blockchain(store.clone(), blockchain_opts);
    // The state of the last blocks is only in memory, and a restart loses it. Without it, no
    // block could be produced on the head, nor settled.
    regenerate_head_state(&store, &blockchain).await?;
    blockchain.set_synced();

    let signer = get_signer(&datadir);
    let (local_p2p_node, _network_config) = get_local_p2p_node(&opts.node_opts, &signer);
    let local_node_record = get_local_node_record(&datadir, &local_p2p_node, &signer)?;
    // No discovery runs on this devnet path, so the shared identity never changes
    // after construction; RPC still reads it through the same Arc as the full node.
    let shared_local_node: SharedLocalNode = SharedLocalNode::new(LocalNode {
        node: local_p2p_node,
        record: local_node_record,
    });

    let tracker = TaskTracker::new();

    // Init the rollup store: the EXECUTE inputs of the blocks that are not settled yet are
    // in it, and the RPC needs it.
    let rollup_store_dir = datadir.join("rollup_store");
    let rollup_store = init_rollup_store(&rollup_store_dir).await?;

    let block_gas_limit =
        ethrex_l2::sequencer::utils::get_l2_gas_limit(l1_rpc_urls.clone(), contract_address)
            .await?;

    // Fresh token: this native-rollup devnet RPC path has no graceful-shutdown
    // wiring, so the token is never cancelled (matches prior behavior).
    let cancel_token = CancellationToken::new();
    // No sync manager runs here to reconcile the history bounds of a database created
    // before they were tracked, and `eth_capabilities` reports no history until then.
    // This path has no graceful shutdown, so nothing waits for the task either.
    tracker.spawn(reconcile_history_bounds_at_startup(
        store.clone(),
        cancel_token.clone(),
    ));
    init_rpc_api(
        &opts.node_opts,
        &opts,
        None, // no p2p peer handler
        shared_local_node,
        store.clone(),
        blockchain.clone(),
        None, // no syncer
        tracker,
        rollup_store.clone(),
        log_filter_handler,
        block_gas_limit,
        None, // no websocket for the native rollup devnet RPC
        cancel_token,
    )
    .await?;

    let relayer_private_key = native_opts
        .relayer_private_key
        .ok_or_else(|| eyre::eyre!("--native-rollups.relayer-pk is required"))?;
    let l1_private_key = native_opts
        .l1_private_key
        .ok_or_else(|| eyre::eyre!("--native-rollups.l1-pk is required"))?;
    let relayer_signer: ethrex_l2_rpc::signer::Signer =
        LocalSigner::new(relayer_private_key).into();
    let l1_signer: ethrex_l2_rpc::signer::Signer = LocalSigner::new(l1_private_key).into();

    let config = NativeRollupConfig {
        l1_rpc_urls,
        contract_address,
        block_time_ms: native_opts.block_time_ms,
        watch_interval_ms: opts.sequencer_opts.watcher_opts.watch_interval_ms,
        advance_interval_ms: native_opts.advance_interval_ms,
        max_block_step: opts.sequencer_opts.watcher_opts.max_block_step,
        coinbase: relayer_signer.address(),
        block_gas_limit,
        chain_id: store.get_chain_config().chain_id,
        relayer_signer,
        l1_signer,
    };

    let (_watcher_handle, _producer_handle, _advancer_handle) =
        ethrex_l2::start_native_rollup_l2(store, rollup_store, blockchain, config)
            .map_err(|e| eyre::eyre!("Failed to start native rollup L2: {e}"))?;

    info!("Native Rollup L2 started, press Ctrl+C to stop");

    tokio::signal::ctrl_c().await?;

    info!("Shutting down Native Rollup L2...");
    Ok(())
}

/// The L2 node's sync manager, set up from the node options like the L1 one,
/// `--snap-version` included.
async fn init_syncer(
    node_opts: &L1Options,
    peer_handler: PeerHandler,
    cancel_token: CancellationToken,
    blockchain: Arc<Blockchain>,
    store: Store,
    tracker: TaskTracker,
) -> SyncManager {
    SyncManager::new_with_snap_version(
        peer_handler,
        &node_opts.syncmode,
        node_opts.snap_version,
        cancel_token,
        blockchain,
        store,
        node_opts.datadir.clone(),
        // L2 nodes do not backfill L1 historical chain data.
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        tracker,
    )
    .await
}

pub fn get_l1_fee_config(sequencer_opts: &SequencerOptions) -> Option<L1FeeConfig> {
    if sequencer_opts.based {
        // If based is enabled, skip L1 fee configuration
        return None;
    }

    sequencer_opts
        .block_producer_opts
        .l1_fee_vault_address
        .map(|addr| L1FeeConfig {
            l1_fee_vault: addr,
            l1_fee_per_blob_gas: 0, // This is set by the L1 watcher
        })
}

pub fn get_operator_fee_config(
    sequencer_opts: &SequencerOptions,
) -> eyre::Result<Option<OperatorFeeConfig>> {
    if sequencer_opts.based {
        // If based is enabled, skip operator fee configuration
        return Ok(None);
    }

    let fee = sequencer_opts.block_producer_opts.operator_fee_per_gas;

    let address = sequencer_opts
        .block_producer_opts
        .operator_fee_vault_address;

    let operator_fee_config =
        if let (Some(operator_fee_vault), Some(operator_fee_per_gas)) = (address, fee) {
            Some(OperatorFeeConfig {
                operator_fee_vault,
                operator_fee_per_gas,
            })
        } else {
            None
        };
    Ok(operator_fee_config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use ethrex_common::{genesis_utils::write_genesis_as_json, types::Genesis, utils::keccak};
    use ethrex_config::networks::Network;
    use ethrex_p2p::{peer_table::TARGET_PEERS, sync::SnapVersion, types::NetworkConfig};
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;
    use serde_json::{Value, json};

    /// Before anything is written next to it: an L1 node refuses a datadir with a rollup store.
    #[test]
    fn a_database_under_verification_is_left_alone() {
        use ethrex_storage::verification::{Check, Method, Verification};
        let dir = tempfile::tempdir().unwrap();
        let refuses = || refuse_database_under_verification(dir.path()).is_err();
        assert!(!refuses());
        let header = Default::default();
        let mut record = Verification::new(Method::Existing, &header, Default::default());
        record.write(dir.path()).unwrap();
        assert!(refuses());
        for check in Check::ALL {
            record.pass(check, 0, Default::default());
        }
        record.write(dir.path()).unwrap();
        assert!(!refuses());
        record.failed = Some("wrong root".into());
        record.write(dir.path()).unwrap();
        assert!(refuses());
        Verification::forget(dir.path()).unwrap();
        assert!(!refuses());
        // Half of a database, whichever half is asked about.
        let marker = dir
            .path()
            .join(crate::initializers::MIGRATION_MARKER_FILENAME);
        std::fs::write(marker, "").unwrap();
        assert!(refuses());
        assert!(refuse_database_under_verification(&dir.path().join("mainnet")).is_err());
    }

    #[test]
    fn journal_selection_is_independent_of_the_initial_role() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("ethrexdb.journal");
        assert_eq!(
            l2_journal_mode(Some("create"), &journal).unwrap(),
            Some(true)
        );
        assert_eq!(
            l2_journal_mode(Some("existing"), &journal).unwrap(),
            Some(false)
        );
        assert!(l2_journal_mode(Some("other"), &journal).is_err());
        assert_eq!(l2_journal_mode(None, &journal).unwrap(), None);
        // Its creation was interrupted.
        std::fs::write(&journal, "").unwrap();
        assert_eq!(l2_journal_mode(None, &journal).unwrap(), Some(true));
        std::fs::write(&journal, "contents").unwrap();
        assert_eq!(l2_journal_mode(None, &journal).unwrap(), Some(false));
    }

    /// A peer handler whose peer table never gains a peer.
    fn peerless_handler(store: &Store, blockchain: Arc<Blockchain>) -> PeerHandler {
        let signer = SecretKey::new(&mut rand::rngs::OsRng);
        let node = ethrex_p2p::types::Node::new(
            std::net::Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            ethrex_p2p::utils::public_key_from_signing_key(&signer),
        );
        let peer_table = PeerTableServer::spawn(node.node_id(), TARGET_PEERS, store.clone());
        let context = P2PContext::new(
            node.clone(),
            NetworkConfig::from_node(&node),
            TaskTracker::new(),
            signer,
            peer_table.clone(),
            store.clone(),
            blockchain,
            "ethrex/l2-syncer-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("p2p context");
        PeerHandler::new(peer_table, RLPxInitiator::spawn(context))
    }

    /// A database can have lost a part of batch 0. The node reports it and stops as with any other
    /// error.
    #[cfg(feature = "l2-sql")]
    #[tokio::test]
    async fn a_rollup_store_without_a_complete_first_batch_is_an_error() {
        use ethrex_storage_rollup::{RollupStoreError, SQLStore};

        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("rollup_store");
        let rollup_store = init_rollup_store(&path).await.expect("a new store");
        assert!(rollup_store.contains_batch(&0).await.expect("batch"));
        SQLStore::new(&path)
            .expect("database")
            .query("DELETE FROM privileged_transactions WHERE batch = 0", ())
            .await
            .expect("delete");

        let error = init_rollup_store(&path).await.expect_err("incomplete");

        assert!(
            matches!(
                error.downcast_ref(),
                Some(RollupStoreError::MissingGenesisBatch)
            ),
            "{error:?}"
        );
    }

    /// A native rollup can keep its rollup store in memory only if its chain is in memory too.
    #[test]
    fn rollup_store_of_a_native_rollup_lasts_as_long_as_its_chain() {
        let [on_disk, in_memory] = ["/data/native_l2", "memory"].map(Path::new);
        let check = check_rollup_store_outlives_a_restart;
        let error = check(on_disk, EngineTypeRollup::InMemory).expect_err("inputs would be lost");
        assert!(error.to_string().contains("/data/native_l2"), "{error}");
        check(in_memory, EngineTypeRollup::InMemory).expect("nothing outlives a restart");
        #[cfg(feature = "l2-sql")]
        for datadir in [on_disk, in_memory] {
            check(datadir, EngineTypeRollup::SQL).expect("the inputs are on disk");
        }
    }

    /// A rollup store that cannot be opened, or that is no database, is an error and not a panic.
    #[cfg(feature = "l2-sql")]
    #[tokio::test]
    async fn rollup_store_that_cannot_be_opened_is_an_error() {
        let dir = tempfile::tempdir().expect("a directory");
        let no_database = dir.path().join("rollup_store");
        std::fs::write(&no_database, "no database".repeat(1_000)).expect("a file");
        for path in [dir.path().join("missing/rollup_store"), no_database] {
            let error = init_rollup_store(&path).await.expect_err("no rollup store");
            let error = format!("{error:#}");
            assert!(error.contains(&path.display().to_string()), "{error}");
        }
        let store = init_rollup_store(&dir.path().join("new")).await;
        store.expect("a new rollup store");
    }

    /// The node stops before it makes the chain that its rollup store would not outlive.
    #[cfg(not(feature = "l2-sql"))]
    #[tokio::test]
    async fn native_rollup_on_disk_does_not_start_with_its_rollup_store_in_memory() {
        let dir = tempfile::tempdir().expect("a directory");
        let datadir = dir.path().join("native_l2");
        let opts = L2Options {
            node_opts: L1Options {
                datadir: datadir.clone(),
                ..Default::default()
            },
            ..Default::default()
        };
        let error = init_native_rollup_l2(opts, None)
            .await
            .expect_err("a rollup store in memory");
        assert!(error.to_string().contains("`l2-sql`"), "{error}");
        assert!(!datadir.exists());
    }

    /// The node does not start with blocks to come that advance() would refuse, even if the genesis
    /// block is the one that the contract has.
    #[tokio::test]
    async fn native_rollup_does_not_start_with_other_rules_than_advance() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/native_l2.json"
        );
        let mut genesis = Genesis::try_from(Path::new(path)).expect("the genesis of the fixture");
        let genesis_hash = genesis.get_block().hash();
        genesis.config.lstar_time = Some(u64::MAX);
        assert_eq!(genesis.get_block().hash(), genesis_hash);
        let dir = tempfile::tempdir().expect("a directory");
        let genesis_path = dir.path().join("genesis.json");
        write_genesis_as_json(genesis, &genesis_path).expect("a genesis file");
        let opts = L2Options {
            node_opts: L1Options {
                datadir: dir.path().join("memory"),
                network: Some(Network::GenesisPath(genesis_path)),
                ..Default::default()
            },
            ..Default::default()
        };
        let error = init_native_rollup_l2(opts, None)
            .await
            .expect_err("a fork that EXECUTE does not have");
        assert!(
            error.to_string().contains("cannot schedule LStar"),
            "{error}"
        );
    }

    /// An L1 node on which every call returns `chain_id` if it is for `chainId()`, and nothing
    /// otherwise.
    async fn l1_with_chain_id(chain_id: String) -> Url {
        let answer = move |Json(request): Json<Value>| {
            let input = request["params"][0]["input"].as_str().expect("a call");
            let selector = hex::encode(&keccak("chainId()")[..4]);
            let result = if input.ends_with(&selector) {
                chain_id.clone()
            } else {
                "0x".to_string()
            };
            async move { Json(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })) }
        };
        let router = Router::new().route("/", post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port");
        let address = listener.local_addr().expect("an address");
        tokio::spawn(async move { axum::serve(listener, router).await });
        Url::parse(&format!("http://{address}")).expect("a URL")
    }

    /// The node starts only with the chain id that the contract settles blocks of. Another one in the
    /// genesis leaves the genesis block, and its hash, as they are.
    #[tokio::test]
    async fn native_rollup_does_not_start_with_another_chain_id_than_the_contract() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/native_l2.json"
        );
        let genesis_path = Path::new(path);
        let chain_id = Genesis::try_from(genesis_path)
            .expect("the genesis of the fixture")
            .config
            .chain_id;
        let other = format!("settles only blocks of the chain id {}", chain_id + 1);
        for (returned, reason) in [
            (format!("0x{:064x}", chain_id + 1), other.as_str()),
            // The right number, in less than a word, and past 64 bits.
            (format!("0x{chain_id:x}"), "a 32-byte word"),
            (format!("0x01{chain_id:062x}"), "over 64 bits"),
            ("0x".to_string(), "no native rollup contract at"),
            // It goes on with the same one, and stops as `l2GasLimit()` returns nothing.
            (format!("0x{chain_id:064x}"), "L2 gas limit"),
        ] {
            let dir = tempfile::tempdir().expect("a directory");
            let mut opts = L2Options {
                node_opts: L1Options {
                    datadir: dir.path().join("memory"),
                    network: Some(Network::GenesisPath(genesis_path.to_path_buf())),
                    p2p_addr: Some("127.0.0.1".to_string()),
                    ..L1Options::default_l2()
                },
                ..Default::default()
            };
            opts.sequencer_opts.eth_opts.rpc_url = vec![l1_with_chain_id(returned.clone()).await];
            opts.sequencer_opts.native_rollup_opts.contract_address =
                Some(Address::repeat_byte(0xc0));
            let error = init_native_rollup_l2(opts, None)
                .await
                .expect_err("an L1 without the contract of the L2");
            assert!(
                format!("{error:#}").contains(reason),
                "{returned}: {error:#}"
            );
        }
    }

    #[cfg(not(feature = "l2-sql"))]
    #[tokio::test]
    async fn a_chain_on_disk_does_not_start_with_a_rollup_store_in_memory() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let datadir = dir.path().join("l2");
        let opts = L2Options {
            node_opts: L1Options {
                datadir: datadir.clone(),
                ..L1Options::default()
            },
            ..L2Options::default()
        };
        let error = init_l2(opts, None).await.expect_err("lost by a restart");
        assert!(error.to_string().contains("`l2-sql`"), "{error}");
        assert!(!datadir.exists(), "nothing is created");
    }

    /// The state of its last blocks can be missing when the node starts, and it executes them again
    /// with their fee configs. Older versions stored them by number.
    #[cfg(feature = "l2-sql")]
    #[tokio::test]
    async fn a_node_of_an_older_version_starts_with_the_fee_configs_that_it_had() {
        use ethrex_common::types::{Block, BlockHeader};
        use ethrex_storage_rollup::SQLStore;

        let dir = tempfile::tempdir().expect("temporary directory");
        let datadir = dir.path().join("l2");
        let genesis = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/l2.json"
        );
        let network = Network::GenesisPath(genesis.into());
        let store =
            crate::initializers::init_store(&datadir, network.get_genesis().expect("genesis"))
                .await
                .expect("blockchain store");
        let parent = store.get_block_header(0).expect("genesis");
        let parent = parent.expect("genesis");
        // Its state is never written to disk, so it is executed again. It isn't a valid one.
        let header = BlockHeader {
            number: 1,
            parent_hash: parent.hash(),
            state_root: parent.state_root,
            ..Default::default()
        };
        let block = Block::new(header, Default::default());
        let hash = block.hash();
        let state_root = parent.state_root;
        store
            .commit_flat_v2_block(0, parent.hash(), state_root, 1, hash, None, &[])
            .expect("state");
        store.add_block(block).await.expect("block");
        store
            .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
            .await
            .expect("head");
        store.shutdown().await.expect("close the store");
        drop(store);

        let start = async || {
            let opts = L2Options {
                node_opts: L1Options {
                    datadir: datadir.clone(),
                    network: Some(network.clone()),
                    ..L1Options::default()
                },
                ..L2Options::default()
            };
            let error = init_l2(opts, None)
                .await
                .expect_err("the block is not valid");
            error.to_string()
        };
        let missing = "Fee config for block 1 not found";
        let error = start().await;
        assert!(error.contains(missing), "{error}");

        let path = datadir.join("rollup_store");
        let rollup_store = StoreRollup::new(&path, EngineTypeRollup::SQL).expect("rollup store");
        let fee_config = FeeConfig {
            base_fee_vault: Some(Address::repeat_byte(7)),
            ..Default::default()
        };
        rollup_store
            .store_fee_config_by_block(hash, fee_config)
            .await
            .expect("fee config");
        let database = SQLStore::new(&path).expect("rollup store");
        for statement in [
            "INSERT INTO fee_config SELECT 1, fee_config FROM fee_configs_by_hash",
            "DELETE FROM fee_configs_by_hash",
        ] {
            database.query(statement, ()).await.expect(statement);
        }

        let error = start().await;

        assert!(!error.contains(missing), "{error}");
        let stored = rollup_store.get_fee_config_by_block(hash).await;
        let stored = stored.expect("rollup store").expect("fee config");
        assert_eq!(stored.base_fee_vault, fee_config.base_fee_vault);
    }

    /// The L2 sync manager SHALL use the `--snap-version` the node was started
    /// with, not the default.
    #[tokio::test]
    async fn the_l2_syncer_keeps_the_configured_snap_version() {
        for snap_version in [SnapVersion::Auto, SnapVersion::V1, SnapVersion::V2] {
            let store = Store::new("", EngineType::InMemory).expect("in-memory store");
            let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
            let node_opts = L1Options {
                snap_version,
                ..L1Options::default()
            };

            let syncer = init_syncer(
                &node_opts,
                peerless_handler(&store, blockchain.clone()),
                CancellationToken::new(),
                blockchain,
                store,
                TaskTracker::new(),
            )
            .await;

            assert_eq!(syncer.snap_version(), snap_version);
        }
    }
}
