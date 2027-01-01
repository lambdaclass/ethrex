use crate::{
    cli::{LogColor, Options},
    utils::{
        display_chain_initialization, get_channel, get_client_version, get_client_version_string,
        init_datadir, is_memory_datadir, parse_socket_addr, read_jwtsecret_file,
        read_node_config_file, read_persisted_enr_seq,
    },
};
use ethrex_blockchain::{Blockchain, BlockchainOptions, BlockchainType};
use ethrex_common::fd_limit::raise_fd_limit;
use ethrex_common::{
    H256,
    types::{BlockNumber, Genesis},
};
use ethrex_config::networks::Network;
use ethrex_rpc::WebSocketConfig;

use ethrex_metrics::profiling::{
    FunctionProfilingFilter, FunctionProfilingLayer, initialize_block_processing_profile,
};
use ethrex_metrics::rpc::initialize_rpc_metrics;
use ethrex_p2p::rlpx::initiator::RLPxInitiator;
use ethrex_p2p::{
    DiscoveryConfig,
    network::{NetworkError, P2PContext},
    peer_handler::PeerHandler,
    peer_table::{PeerTable, PeerTableServer},
    sync::{BackfillConfig, HistoryChain, SyncMode},
    sync_manager::SyncManager,
    types::{LocalNode, NetworkConfig, Node, NodeError, NodeRecord, SharedLocalNode},
    utils::public_key_from_signing_key,
};
use ethrex_storage::{DB_COMMIT_THRESHOLD, EngineType, Store, StoreConfig, error::StoreError};
use local_ip_address::{local_ip, local_ipv6};
use rand::rngs::OsRng;
use secp256k1::SecretKey;
#[cfg(feature = "sync-test")]
use std::env;
use std::{
    fs,
    io::IsTerminal,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{Level, debug, error, info, warn};
use tracing_subscriber::{
    EnvFilter, Layer, Registry, filter::Directive, fmt, layer::SubscriberExt, reload,
};

pub fn init_tracing(
    opts: &Options,
) -> (
    reload::Handle<EnvFilter, Registry>,
    Option<tracing_appender::non_blocking::WorkerGuard>,
) {
    let log_filter = EnvFilter::builder()
        .with_default_directive(Directive::from(opts.log_level))
        .from_env_lossy();

    let (filter, filter_handle) = reload::Layer::new(log_filter);

    let stdout_is_tty = std::io::stdout().is_terminal();
    let use_color = match opts.log_color {
        LogColor::Always => true,
        LogColor::Never => false,
        LogColor::Auto => stdout_is_tty,
    };

    let include_target = matches!(opts.log_level, Level::DEBUG | Level::TRACE);

    let fmt_layer = fmt::layer()
        .with_target(include_target)
        .with_ansi(use_color);

    let (file_layer, guard) = if let Some(log_dir) = &opts.log_dir {
        if !log_dir.exists() {
            std::fs::create_dir_all(log_dir).expect("Failed to create log directory");
        }

        let branch = get_channel().replace('/', "-");
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let log_file = log_dir.join(format!("ethrex_{}_{}.log", branch, timestamp));

        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(log_file)
            .expect("Failed to open log file");

        let (non_blocking, guard) = tracing_appender::non_blocking(file);
        let file_layer = fmt::layer()
            .with_target(include_target)
            .with_ansi(false)
            .with_writer(non_blocking);
        (Some(file_layer), Some(guard))
    } else {
        (None, None)
    };

    let profiling_layer = opts.metrics_enabled.then(|| {
        let filter = if opts.metrics_profiling {
            FunctionProfilingFilter::with_state_reads()
        } else {
            FunctionProfilingFilter::block_level()
        };
        FunctionProfilingLayer.with_filter(filter)
    });

    let subscriber = Registry::default()
        .with(fmt_layer.and_then(file_layer).with_filter(filter))
        .with(profiling_layer);

    tracing::subscriber::set_global_default(subscriber).expect("setting default subscriber failed");

    // Emit once-per-process deprecation warnings for any legacy `ETHREX_*` / `ETHREXDB_*` env vars
    // that have been migrated to `ethrex.toml` (or that go away with RocksDB support).
    crate::config::emit_deprecated_env_warnings_once();

    (filter_handle, guard)
}

pub fn init_metrics(opts: &Options, network: &Network, tracker: TaskTracker) {
    // Initialize node version metrics
    ethrex_metrics::node::MetricsNode::init(
        env!("CARGO_PKG_VERSION"),
        env!("VERGEN_GIT_SHA"),
        &get_channel(),
        env!("VERGEN_RUSTC_SEMVER"),
        env!("VERGEN_RUSTC_HOST_TRIPLE"),
        &network.to_string(),
    );

    tracing::info!(
        "Starting metrics server on {}:{}",
        opts.metrics_addr,
        opts.metrics_port
    );
    let metrics_api = ethrex_metrics::api::start_prometheus_metrics_api(
        opts.metrics_addr.clone(),
        opts.metrics_port.clone(),
    );

    initialize_block_processing_profile();
    initialize_rpc_metrics();

    // Metrics is a non-fatal sidecar: its failure is logged loudly but must not down the node.
    spawn_logged(&tracker, "metrics server", metrics_api);
}

/// Interval between database observability samples.
const DB_METRICS_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Periodically computes the total on-disk size of `datadir` off the async runtime
/// and publishes it to `METRICS_PROCESS` (`datadir_size_bytes`).
///
/// A no-op for in-memory datadirs. Spawned only when metrics are enabled.
pub(crate) fn spawn_datadir_size_collector(
    datadir: PathBuf,
    tracker: &TaskTracker,
    cancel_token: CancellationToken,
) {
    if is_memory_datadir(&datadir) {
        return;
    }
    tracker.spawn(async move {
        ethrex_metrics::process::run_datadir_size_sampler(
            &ethrex_metrics::process::METRICS_PROCESS,
            datadir,
            ethrex_metrics::process::DATADIR_SIZE_SAMPLE_INTERVAL,
            cancel_token.cancelled(),
            ethrex_metrics::process::directory_size_cancellable,
        )
        .await;
    });
}

/// Export the history backfill frontier and cache accounting.
pub(crate) fn spawn_history_metrics_collector(
    store: Store,
    tracker: &TaskTracker,
    cancel_token: CancellationToken,
) {
    use ethrex_metrics::db::METRICS_DB;

    tracker.spawn(async move {
        loop {
            if let Some(status) = store.instant_boot_status() {
                METRICS_DB.set_instant_boot(&status);
            }
            if let Some(stats) = store.storage_stats() {
                METRICS_DB.set_history_cache(
                    stats.block_cache_usage_bytes,
                    stats.block_cache_capacity_bytes,
                );
            }
            if let Ok(frontier) = store.get_earliest_block_number().await {
                METRICS_DB.set_backfill_frontier(frontier);
            }
            tokio::select! {
                _ = tokio::time::sleep(DB_METRICS_SAMPLE_INTERVAL) => {}
                _ = cancel_token.cancelled() => return,
            }
        }
    });
}

/// Opens a new or pre-existing Store with default tunables and loads the initial
/// state provided by the network. See [`init_store_with_config`] for the variant
/// that lets production callers thread CLI-provided storage tunables through.
pub async fn init_store(datadir: impl AsRef<Path>, genesis: Genesis) -> Result<Store, StoreError> {
    init_store_with_config(datadir, genesis, StoreConfig::default()).await
}

/// Opens a Store with the supplied [`StoreConfig`] and explicit storage backend override, then
/// loads the initial state.
pub async fn init_store_with_config_and_backend(
    datadir: impl AsRef<Path>,
    genesis: Genesis,
    config: StoreConfig,
    backend_override: Option<&str>,
) -> Result<Store, StoreError> {
    let mut store = open_store_with_backend(datadir.as_ref(), backend_override, config)?;
    store.add_initial_state(genesis).await?;
    Ok(store)
}

/// Opens a Store with the supplied [`StoreConfig`] and loads the initial state.
pub async fn init_store_with_config(
    datadir: impl AsRef<Path>,
    genesis: Genesis,
    config: StoreConfig,
) -> Result<Store, StoreError> {
    init_store_with_config_and_backend(datadir, genesis, config, None).await
}

/// Like [`init_store`], but trusts a pre-existing datadir's genesis instead of
/// validating it against `genesis`. See [`Store::add_initial_state_skip_validation`].
pub async fn init_store_skip_validation(
    datadir: impl AsRef<Path>,
    genesis: Genesis,
) -> Result<Store, StoreError> {
    init_store_skip_validation_with_config(datadir, genesis, StoreConfig::default()).await
}

/// Like [`init_store_with_config_and_backend`], but trusts a pre-existing datadir's genesis
/// instead of validating it against `genesis`.
pub async fn init_store_skip_validation_with_config_and_backend(
    datadir: impl AsRef<Path>,
    genesis: Genesis,
    config: StoreConfig,
    backend_override: Option<&str>,
) -> Result<Store, StoreError> {
    let mut store = open_store_with_backend(datadir.as_ref(), backend_override, config)?;
    store.add_initial_state_skip_validation(genesis).await?;
    Ok(store)
}

/// Like [`init_store_with_config`], but trusts a pre-existing datadir's genesis
/// instead of validating it against `genesis`.
pub async fn init_store_skip_validation_with_config(
    datadir: impl AsRef<Path>,
    genesis: Genesis,
    config: StoreConfig,
) -> Result<Store, StoreError> {
    init_store_skip_validation_with_config_and_backend(datadir, genesis, config, None).await
}

/// Initializes a pre-existing Store with default tunables. See [`load_store_with_config`].
pub async fn load_store(datadir: &Path) -> Result<Store, StoreError> {
    load_store_with_config_and_backend(datadir, StoreConfig::default(), None).await
}

/// Initializes a pre-existing Store, applying the supplied [`StoreConfig`].
pub async fn load_store_with_config(
    datadir: &Path,
    config: StoreConfig,
) -> Result<Store, StoreError> {
    load_store_with_config_and_backend(datadir, config, None).await
}

/// Initializes a pre-existing Store with an explicit storage backend override and [`StoreConfig`].
pub async fn load_store_with_config_and_backend(
    datadir: &Path,
    config: StoreConfig,
    backend_override: Option<&str>,
) -> Result<Store, StoreError> {
    let store = open_store_with_backend(datadir, backend_override, config)?;
    store.load_initial_state().await?;
    Ok(store)
}

/// Opens a pre-existing Store or creates a new one with default tunables.
/// See [`open_store_with_config`].
pub fn open_store(datadir: &Path) -> Result<Store, StoreError> {
    open_store_with_config(datadir, StoreConfig::default())
}

/// Opens a pre-existing Store or creates a new one, applying the supplied [`StoreConfig`].
pub fn open_store_with_config(datadir: &Path, config: StoreConfig) -> Result<Store, StoreError> {
    open_store_with_backend(datadir, None, config)
}

/// Opens a pre-existing Store or creates a new one with an explicit optional storage backend
/// override (`"ethrexdb"` or `"ethrexdb-pure"`), falling back to
/// `ETHREX_STORAGE_BACKEND`.
pub fn open_store_with_backend(
    datadir: &Path,
    backend_override: Option<&str>,
    config: StoreConfig,
) -> Result<Store, StoreError> {
    if is_memory_datadir(datadir) {
        Store::new_with_config(datadir, EngineType::InMemory, config)
    } else {
        let env_backend = std::env::var("ETHREX_STORAGE_BACKEND").ok();
        let requested_raw = backend_override
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .or_else(|| {
                env_backend
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            });
        crate::labs_self_heal::normalize_storage_backend_name(requested_raw)?;
        #[cfg(not(feature = "ethrexdb"))]
        return Err(StoreError::Custom(format!(
            "this binary was built without the `ethrexdb` feature, so it can only use an in-memory database, not {}",
            datadir.display()
        )));
        #[cfg(feature = "ethrexdb")]
        {
            // Whatever wants to use it: a node, an L2 or an import.
            crate::verification::refuse_failed(datadir)?;
            Store::new_with_config(datadir, EngineType::EthrexDbPureRust, config)
        }
    }
}

pub fn init_blockchain(store: Store, blockchain_opts: BlockchainOptions) -> Arc<Blockchain> {
    info!("Initiating blockchain with levm");
    let blockchain = Blockchain::new(store, blockchain_opts);
    // The pool is built on first merkleization, which for a node is the first block
    // it imports. Force it here so a node that cannot spawn the 17 workers fails at
    // boot rather than panicking inside the merkleizer mid-`newPayload`.
    blockchain.preinitialize_merkle_pool();
    blockchain.into()
}

/// Cause of a fatal-subsystem shutdown, set by [`spawn_fatal`] before it cancels the node.
/// `main` inspects it after the shutdown sequence to exit non-zero on a fatal-initiated
/// shutdown (signal-triggered shutdowns leave it unset and exit zero).
static FATAL_SHUTDOWN_CAUSE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Returns the fatal-subsystem failure that initiated shutdown, if any.
pub fn fatal_shutdown_cause() -> Option<&'static str> {
    FATAL_SHUTDOWN_CAUSE.get().map(String::as_str)
}

/// Spawns a subsystem whose failure is fatal to the node. On an error raised *before*
/// shutdown has begun it logs loudly, records the cause (so `main` exits non-zero), and
/// cancels the node's token so the main loop tears everything down. An error surfacing
/// *after* cancellation (e.g. a client dropping during a graceful drain) is downgraded to
/// a debug line and does not re-cancel — this keeps the operator-facing shutdown reason
/// honest.
pub(crate) fn spawn_fatal<F, E>(
    tracker: &TaskTracker,
    cancel_token: CancellationToken,
    name: &'static str,
    fut: F,
) where
    F: std::future::Future<Output = Result<(), E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    tracker.spawn(async move {
        match fut.await {
            Ok(()) => {}
            Err(err) if cancel_token.is_cancelled() => {
                debug!("{name} returned after shutdown began: {err}");
            }
            Err(err) => {
                error!("{name} failed: {err}; shutting down the node");
                let _ = FATAL_SHUTDOWN_CAUSE.set(format!("{name}: {err}"));
                cancel_token.cancel();
            }
        }
    });
}

/// Spawns a non-fatal subsystem: an error is logged loudly but the node keeps running.
pub(crate) fn spawn_logged<F, E>(tracker: &TaskTracker, name: &'static str, fut: F)
where
    F: std::future::Future<Output = Result<(), E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    tracker.spawn(async move {
        if let Err(err) = fut.await {
            error!("{name} exited with error: {err}");
        }
    });
}

#[expect(clippy::too_many_arguments)]
pub async fn init_rpc_api(
    opts: &Options,
    datadir: &Path,
    peer_handler: PeerHandler,
    shared_local_node: SharedLocalNode,
    store: Store,
    blockchain: Arc<Blockchain>,
    cancel_token: CancellationToken,
    tracker: TaskTracker,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
) -> eyre::Result<CancellationToken> {
    Ok(init_rpc_api_with_prebound(
        opts,
        datadir,
        peer_handler,
        shared_local_node,
        store,
        blockchain,
        cancel_token,
        tracker,
        log_filter_handler,
        None,
        None,
    )
    .await?
    .0
    .done_token())
}

#[expect(clippy::too_many_arguments)]
async fn init_rpc_api_with_prebound(
    opts: &Options,
    datadir: &Path,
    peer_handler: PeerHandler,
    shared_local_node: SharedLocalNode,
    store: Store,
    blockchain: Arc<Blockchain>,
    cancel_token: CancellationToken,
    tracker: TaskTracker,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
    prebound: Option<ethrex_rpc::PreboundRpcListeners>,
    // The head that the consensus client has named before this start.
    sync_target: Option<H256>,
) -> eyre::Result<(ethrex_rpc::AuthRpcShutdownHandle, SocketAddr)> {
    if !is_memory_datadir(datadir) {
        init_datadir(datadir);
    }

    // Snap sync may not replace a database under verification, which needs blocks to go on.
    let syncmode = if opts.dev || store.verification_gate().protects_database() {
        &SyncMode::Full
    } else {
        &opts.syncmode
    };

    // Historical-chain backfill is opt-in via `--history.chain`; it is
    // meaningless in dev mode (single-node chain, full state from genesis), so
    // force it off there like syncmode.
    if !opts.dev && opts.history_chain == HistoryChain::Off && opts.history_transactions != 0 {
        warn!(
            "--history.transactions has no effect with --history.chain off: no backfill runs, so there is nothing to bound"
        );
    }
    let backfill_config = BackfillConfig {
        mode: if opts.dev {
            HistoryChain::Off
        } else {
            opts.history_chain.clone()
        },
        tx_index_horizon: opts.history_transactions,
    };

    // Create SyncManager
    let syncer = SyncManager::new_with_snap_version(
        peer_handler.clone(),
        syncmode,
        opts.snap_version,
        cancel_token.clone(),
        blockchain.clone(),
        store.clone(),
        datadir.to_path_buf(),
        backfill_config,
        tracker.clone(),
    )
    .await;
    if let Some(head) = sync_target {
        let _guard = store.lock_fcu().await;
        syncer.sync_to_fcu_head(head);
    }

    #[cfg(not(feature = "quote"))]
    let quotes = Default::default();
    #[cfg(feature = "quote")]
    // Keep subscriptions, maker requests and quotes for blocks being built
    // off for the entire lifetime of an Instant Boot follower.
    let quotes = if !opts.quote_any && opts.quote_pairs.is_empty() {
        None
    } else if store.follower_stop_signal().is_some() {
        warn!("An Instant Boot follower has no quotes");
        None
    } else {
        let new = if opts.quote_any {
            ethrex_quote_engine::QuoteEngine::for_any_token
        } else {
            ethrex_quote_engine::QuoteEngine::new
        };
        let engine = Arc::new(new(store.clone(), &opts.quote_pairs));
        tracker.spawn(Arc::clone(&engine).run(cancel_token.clone()));
        // Never hand these to the RPC server: they tell what is in a block before it is proposed.
        if let Some(blocks) = blockchain.follow_built_blocks() {
            let building = ethrex_quote_engine::BuildingQuotes::new(Arc::clone(&engine));
            tracker.spawn(Arc::new(building).run(blocks, cancel_token.clone()));
        }
        if let Some(url) = opts.quote_euclid.clone() {
            match ethrex_rpc::Euclid::new(url, tokio::runtime::Handle::current()) {
                Ok(euclid) => engine.ask_maker(Box::new(euclid)),
                Err(error) => warn!(%error, "Euclid is off"),
            }
        }
        if let Some(url) = opts.quote_makers.clone() {
            let engine = Arc::clone(&engine);
            tracker.spawn(ethrex_rpc::follow_makers(engine, url, cancel_token.clone()));
        }
        Some(engine)
    };

    let (http_addr, authrpc_addr, ws_addr) = match prebound.as_ref() {
        Some(p) => (p.http_addr, p.authrpc_addr, p.ws_addr),
        None => (
            get_http_socket_addr(opts),
            get_authrpc_socket_addr(opts),
            opts.ws_enabled.then(|| get_ws_socket_addr(opts)),
        ),
    };
    let ws_config = ws_addr.map(|addr| WebSocketConfig {
        addr,
        subscription_manager: ethrex_rpc::SubscriptionManager::spawn(store.clone()),
    });

    // Reject conflicting listener addresses at config time, before anything binds, with an
    // error naming both flags to change.
    validate_rpc_addrs(
        http_addr,
        Some(authrpc_addr),
        ws_config.as_ref().map(|ws| ws.addr),
    )?;

    // Bind in the foreground (or consume listeners already reserved during preflight) so a failure
    // (e.g. a port collision) aborts node startup with an actionable error, instead of being
    // swallowed by a detached task. Serving runs in the background once every listener is bound.
    let bound = match prebound {
        Some(prebound) => {
            ethrex_rpc::bind_api_with_listeners(
                cancel_token.clone(),
                http_addr,
                ws_config,
                authrpc_addr,
                store,
                blockchain,
                read_jwtsecret_file(&opts.authrpc_jwtsecret),
                shared_local_node,
                syncer,
                peer_handler,
                get_client_version(),
                log_filter_handler,
                opts.gas_limit,
                opts.rpc_gas_cap,
                opts.extra_data.clone(),
                opts.http_api.iter().copied().collect(),
                get_log_query_limits(opts),
                // Saturating: the budget is clamped to what the semaphore can count anyway.
                usize::try_from(opts.authrpc_max_inflight_body_size).unwrap_or(usize::MAX),
                quotes,
                prebound,
            )
            .await?
        }
        None => {
            let ipc = opts
                .ipc_path
                .as_deref()
                .map(ethrex_rpc::IpcListener::bind)
                .transpose()?;
            ethrex_rpc::bind_api(
                cancel_token.clone(),
                http_addr,
                ws_config,
                authrpc_addr,
                store,
                blockchain,
                read_jwtsecret_file(&opts.authrpc_jwtsecret),
                shared_local_node,
                syncer,
                peer_handler,
                get_client_version(),
                log_filter_handler,
                opts.gas_limit,
                opts.rpc_gas_cap,
                opts.extra_data.clone(),
                opts.http_api.iter().copied().collect(),
                get_log_query_limits(opts),
                // Saturating: the budget is clamped to what the semaphore can count anyway.
                usize::try_from(opts.authrpc_max_inflight_body_size).unwrap_or(usize::MAX),
                quotes,
                ipc,
            )
            .await?
        }
    };

    let authrpc_shutdown = bound.authrpc_shutdown_handle();
    let bound_authrpc_addr = bound.authrpc_local_addr()?;

    // Defensive wiring: axum's serve loop retries accept errors internally and only returns
    // after graceful shutdown, so today this error arm is unreachable for the RPC server. It
    // exists so any future serve error (an axum behavior change, a refactor) aborts the node
    // instead of being silently dropped — a node without its Engine API cannot sync.
    spawn_fatal(&tracker, cancel_token, "RPC server", bound.serve());
    Ok((authrpc_shutdown, bound_authrpc_addr))
}

/// Starts discovery and the P2P listener.
///
/// Fails when the network cannot start, such as when the record in
/// `shared_local_node` has no room for the entries this node adds to it.
#[allow(clippy::too_many_arguments)]
pub async fn init_network(
    opts: &Options,
    network: &Network,
    datadir: &Path,
    peer_handler: PeerHandler,
    tracker: TaskTracker,
    blockchain: Arc<Blockchain>,
    context: P2PContext,
    shared_local_node: SharedLocalNode,
) -> Result<(), NetworkError> {
    #[cfg(not(feature = "l2"))]
    if opts.dev {
        error!("Binary wasn't built with The feature flag `dev` enabled.");
        panic!(
            "Build the binary with the `dev` feature in order to use the `--dev` cli's argument."
        );
    }

    let bootnodes = get_bootnodes(opts, network, datadir);

    let discovery_config = DiscoveryConfig {
        discv4_enabled: opts.discv4_enabled,
        discv5_enabled: opts.discv5_enabled,
        nat_extip_set: opts.nat_extip.is_some(),
    };

    ethrex_p2p::start_network(context, bootnodes, discovery_config, shared_local_node).await?;

    tracker.spawn(ethrex_p2p::periodically_show_peer_stats(
        blockchain,
        peer_handler.peer_table,
    ));
    Ok(())
}

#[cfg(feature = "dev")]
pub async fn init_dev_network(
    opts: &Options,
    store: &Store,
    tracker: TaskTracker,
    cancel_token: CancellationToken,
) {
    init_dev_network_with_authrpc_addr(
        opts,
        get_authrpc_socket_addr(opts),
        store,
        tracker,
        cancel_token,
    )
    .await;
}

#[cfg(feature = "dev")]
async fn init_dev_network_with_authrpc_addr(
    opts: &Options,
    authrpc_socket_addr: SocketAddr,
    store: &Store,
    tracker: TaskTracker,
    cancel_token: CancellationToken,
) {
    info!("Running in DEV_MODE");

    let chain_config = store.get_chain_config();

    let (head_block_hash, target_gas_limit) = {
        let current_block_number = store.get_latest_block_number().unwrap();
        let head_block_hash = store
            .get_canonical_block_hash(current_block_number)
            .await
            .unwrap()
            .unwrap();
        // Use the head block's gas limit as the V4 target so the dev chain holds
        // its configured gas limit (execution-apis#796 requires target_gas_limit).
        let target_gas_limit = store
            .get_block_header(current_block_number)
            .unwrap()
            .unwrap()
            .gas_limit;
        (head_block_hash, target_gas_limit)
    };

    let max_tries = 3;

    let url = format!("http://{authrpc_socket_addr}");

    let block_producer_engine = ethrex_dev::block_producer::start_block_producer(
        url,
        read_jwtsecret_file(&opts.authrpc_jwtsecret),
        head_block_hash,
        max_tries,
        1000,
        ethrex_common::Address::default(),
        chain_config.amsterdam_time,
        target_gas_limit,
    );
    // The dev block producer is fatal: if it exhausts its retries, abort the dev node.
    spawn_fatal(
        &tracker,
        cancel_token,
        "block producer",
        block_producer_engine,
    );
}

pub fn get_network(opts: &Options) -> Network {
    let default = if opts.dev {
        Network::LocalDevnet
    } else {
        Network::mainnet()
    };
    opts.network.clone().unwrap_or(default)
}

pub fn get_bootnodes(opts: &Options, network: &Network, datadir: &Path) -> Vec<Node> {
    let mut bootnodes: Vec<Node> = opts.bootnodes.clone();

    bootnodes.extend(network.get_bootnodes());

    debug!("Loading known peers from config");

    match read_node_config_file(datadir) {
        Ok(Some(ref mut config)) => bootnodes.append(&mut config.known_peers),
        Ok(None) => {} // No config file, nothing to do
        Err(e) => warn!("Could not read from peers file: {e}"),
    };

    if bootnodes.is_empty() {
        warn!("No bootnodes specified. This node will not be able to connect to the network.");
    }

    bootnodes
}

pub fn get_signer(datadir: &Path) -> SecretKey {
    if is_memory_datadir(datadir) {
        return SecretKey::new(&mut OsRng);
    }

    // Get the signer from the default directory; only generate a new key when `node.key` is
    // genuinely absent (`NotFound`), using exclusive creation (`create_new(true)`), so transient
    // read errors (e.g. `EACCES`, `EIO`) can never silently overwrite an operator's node identity.
    let key_path = datadir.join("node.key");
    match fs::read(&key_path) {
        Ok(content) => SecretKey::from_slice(&content).expect("Signing key could not be created."),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            info!(
                "Key file not found, creating a new key and saving to {:?}",
                key_path
            );
            if let Some(parent) = key_path.parent() {
                fs::create_dir_all(parent).expect("Key file path could not be created.")
            }
            let signer = SecretKey::new(&mut OsRng);
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&key_path)
                .expect("Newly created signer could not be created exclusively on disk.");
            std::io::Write::write_all(&mut file, &signer.secret_bytes())
                .and_then(|()| file.sync_all())
                .expect("Newly created signer could not be saved to disk.");
            signer
        }
        Err(err) => {
            panic!(
                "Failed to read existing node identity key at {:?}: {err} (refusing to overwrite)",
                key_path
            );
        }
    }
}

/// Decide the bind and externally-announced addresses for the P2P endpoint.
///
/// Precedence:
/// - `--nat.extip` wins for the announced address; bind comes from `--p2p.addr` if given,
///   else the unspecified address of the matching family.
/// - `--p2p.addr` alone is used for both bind and announce, except when it's an unspecified
///   address (`0.0.0.0` / `::`). In that case the announced address falls back to the
///   auto-detected local IP of the matching family; this avoids advertising `0.0.0.0` in
///   the ENR, which would make the node unreachable for inbound connections. Operators
///   behind NAT still need `--nat.extip` for that case to resolve correctly.
/// - With neither flag set, the auto-detected local IP is used for both bind and announce.
fn resolve_p2p_endpoints(
    p2p_addr: Option<&str>,
    nat_extip: Option<&str>,
    local_v4: Option<IpAddr>,
    local_v6: Option<IpAddr>,
) -> (IpAddr, IpAddr) {
    match (p2p_addr, nat_extip) {
        (_, Some(extip)) => {
            let external: IpAddr = extip.parse().expect("Failed to parse --nat.extip address");
            let bind: IpAddr = p2p_addr
                .map(|a| {
                    let addr: IpAddr = a.parse().expect("Failed to parse p2p address");
                    assert!(
                        addr.is_ipv4() == external.is_ipv4(),
                        "--p2p.addr and --nat.extip must use the same address family (both IPv4 or both IPv6)"
                    );
                    addr
                })
                .unwrap_or_else(|| {
                    if external.is_ipv6() {
                        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
                    } else {
                        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
                    }
                });
            (bind, external)
        }
        (Some(addr), None) => {
            let bind: IpAddr = addr.parse().expect("Failed to parse p2p address");
            if bind.is_unspecified() {
                // Stay in the same address family: an IPv4 socket can't accept
                // inbound IPv6 connections (and vice versa), so falling back
                // across families would just advertise an unreachable address.
                let external = if bind.is_ipv6() { local_v6 } else { local_v4 };
                match external {
                    Some(ext) => {
                        info!(
                            announced = %ext,
                            bind = %bind,
                            "--p2p.addr is unspecified; announcing auto-detected local IP. Set --nat.extip to override."
                        );
                        (bind, ext)
                    }
                    None => {
                        warn!(
                            bind = %bind,
                            "--p2p.addr is unspecified and no local IP could be detected; \
                             announcing the unspecified address. Inbound peer connections will fail. \
                             Set --nat.extip=<ip> or --p2p.addr=<ip> to fix."
                        );
                        (bind, bind)
                    }
                }
            } else {
                (bind, bind)
            }
        }
        (None, None) => {
            let ip = local_v4
                .or(local_v6)
                .expect("Neither ipv4 nor ipv6 local address found");
            (ip, ip)
        }
    }
}

pub fn get_local_p2p_node(opts: &Options, signer: &SecretKey) -> (Node, NetworkConfig) {
    let (bind_addr, external_addr) = resolve_p2p_endpoints(
        opts.p2p_addr.as_deref(),
        opts.nat_extip.as_deref(),
        local_ip().ok(),
        local_ipv6().ok(),
    );
    get_local_p2p_node_with_endpoints(opts, signer, bind_addr, external_addr)
}

pub(crate) fn get_local_p2p_node_with_endpoints(
    opts: &Options,
    signer: &SecretKey,
    bind_addr: IpAddr,
    external_addr: IpAddr,
) -> (Node, NetworkConfig) {
    let tcp_port = opts.p2p_port.parse().expect("Failed to parse p2p port");
    let udp_port = opts
        .discovery_port
        .parse()
        .expect("Failed to parse discovery port");

    let local_public_key = public_key_from_signing_key(signer);

    // Advertise the detected address immediately, even when it is RFC1918 private.
    // On a flat private network (local / kurtosis devnet) the private IP is the
    // address peers actually reach us at, and tooling such as ethereum-package
    // snapshots `admin_nodeInfo` at startup to seed other nodes' bootnodes; an
    // advertised `0.0.0.0` there is undiallable and breaks discovery permanently.
    // For a genuinely NAT'd public node the IpPredictor upgrades this to the public
    // IP once PONG votes reach quorum (see IpPredictor::finalize_ip_vote_round, which
    // prefers a public winner and only falls back to a private one).
    let announce_addr = external_addr;

    let node = Node::new(announce_addr, udp_port, tcp_port, local_public_key);
    let network_config = NetworkConfig {
        bind_addr,
        tcp_port,
        udp_port,
    };

    // TODO Find a proper place to show node information
    // https://github.com/lambdaclass/ethrex/issues/836
    let enode = node.enode_url();
    info!(enode = %enode, "Local node initialized");

    (node, network_config)
}

/// The record the local node starts with, signed one `seq` past the record
/// persisted at the last shutdown, so peers that cached that one take this one.
///
/// Without a persisted record, as on the first boot, `seq` starts from the
/// current time.
///
/// Fails when `node_config.json` exists but its `seq` cannot be read. Starting
/// from the current time then could move `seq` backwards, and peers ignore a
/// record older than the one they hold.
///
/// Fails too when the persisted `seq` leaves no room to continue it: this
/// record takes the next `seq`, and `start_network` re-signs it once more to
/// add its own entries. A persisted `seq` of `u64::MAX - 1` or `u64::MAX` stops
/// the node here with the reason, instead of wrapping `seq` or failing later
/// when the network starts.
pub fn get_local_node_record(
    datadir: &Path,
    local_p2p_node: &Node,
    signer: &SecretKey,
) -> Result<NodeRecord, NodeError> {
    let persisted_seq = read_persisted_enr_seq(datadir).map_err(|err| {
        NodeError::InvalidFormat(format!(
            "cannot continue the persisted ENR sequence number: {err}. Restore the file, \
             or delete it to restart the sequence number from the current time"
        ))
    })?;
    match persisted_seq {
        Some(persisted_seq) => {
            let seq = persisted_seq
                .checked_add(1)
                .filter(|seq| *seq < u64::MAX)
                .ok_or_else(|| {
                    NodeError::InvalidFormat(format!(
                        "the ENR sequence number persisted in node_config.json \
                         ({persisted_seq}) leaves no room for the next record"
                    ))
                })?;
            NodeRecord::from_node(local_p2p_node, seq, signer)
        }
        None => {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            NodeRecord::from_node(local_p2p_node, timestamp, signer)
        }
    }
}

pub fn get_authrpc_socket_addr(opts: &Options) -> SocketAddr {
    parse_socket_addr(&opts.authrpc_addr, &opts.authrpc_port)
        .expect("Failed to parse authrpc address and port")
}

pub fn get_http_socket_addr(opts: &Options) -> SocketAddr {
    parse_socket_addr(&opts.http_addr, &opts.http_port)
        .expect("Failed to parse http address and port")
}

pub fn get_log_query_limits(opts: &Options) -> ethrex_rpc::LogQueryLimits {
    ethrex_rpc::LogQueryLimits::new(
        opts.rpc_max_blocks_per_filter,
        opts.rpc_max_logs_per_response,
        opts.rpc_max_log_query_work,
        opts.rpc_log_query_work_budget,
    )
}

/// Normalizes IPv4-mapped IPv6 addresses (`[::ffff:a.b.c.d]:P`) to their canonical IPv4 form
/// (`a.b.c.d:P`) so overlap checks catch cross-family mapped collisions (`127.0.0.1:P` vs
/// `[::ffff:127.0.0.1]:P`, `[::]:P` vs `[::ffff:127.0.0.1]:P`) before destructive datadir prep.
fn normalize_socket_addr_for_conflict(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), addr.port()),
            None => addr,
        },
        IpAddr::V4(_) => addr,
    }
}

/// Two configured listener addresses conflict when they are equal (including IPv4-mapped IPv6
/// equivalence), or when they share a port and one side is a same-family wildcard: Linux fails the
/// second bind with EADDRINUSE, but on macOS/BSD `SO_REUSEADDR` lets the specific bind succeed and
/// silently shadow the wildcard listener for that address.
fn rpc_addrs_conflict(a: SocketAddr, b: SocketAddr) -> bool {
    if a.port() == 0 || b.port() == 0 {
        return false;
    }
    let a = normalize_socket_addr_for_conflict(a);
    let b = normalize_socket_addr_for_conflict(b);
    a == b
        || (a.port() == b.port()
            && a.is_ipv4() == b.is_ipv4()
            && (a.ip().is_unspecified() || b.ip().is_unspecified()))
}

/// Validates the resolved RPC listener addresses at config time, before anything binds, so
/// a conflict aborts startup with an error naming BOTH flags to change (an OS bind error
/// can only ever blame the second binder). A WebSocket address exactly equal to the HTTP
/// one is not a conflict: both protocols share that listener.
pub(crate) fn validate_rpc_addrs(
    http: SocketAddr,
    authrpc: Option<SocketAddr>,
    ws: Option<SocketAddr>,
) -> eyre::Result<()> {
    use ethrex_rpc::RpcRole;

    // WS equal to HTTP shares the HTTP listener instead of binding its own.
    let ws = ws.filter(|ws| *ws != http);

    let http = (RpcRole::Http, http);
    let authrpc = authrpc.map(|addr| (RpcRole::AuthRpc, addr));
    let ws = ws.map(|addr| (RpcRole::Ws, addr));
    let pairs = [
        authrpc.map(|authrpc| (http, authrpc)),
        ws.map(|ws| (http, ws)),
        authrpc.zip(ws),
    ];
    for ((role_a, a), (role_b, b)) in pairs.into_iter().flatten() {
        if !rpc_addrs_conflict(a, b) {
            continue;
        }
        if normalize_socket_addr_for_conflict(a) == normalize_socket_addr_for_conflict(b) {
            eyre::bail!(
                "{a} is requested by both the {role_a} and the {role_b}; change {} or {}.",
                role_a.flags(),
                role_b.flags(),
            );
        }
        eyre::bail!(
            "{b} ({role_b}) overlaps {a} ({role_a}): a wildcard address covers every \
             interface on its port; change {} or {}.",
            role_a.flags(),
            role_b.flags(),
        );
    }
    Ok(())
}

/// On Linux with `net.ipv6.bindv6only=0` (the default), an IPv6 wildcard (`[::]:P`) binds dual-stack
/// and conflicts with any IPv4 listener on the same port `P`. Checking this in L1 startup preflight
/// prevents a destructive datadir transition from running right before TCP bind fails.
fn validate_dual_stack_rpc_conflicts(
    http: SocketAddr,
    authrpc: SocketAddr,
    ws: Option<SocketAddr>,
) -> eyre::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let bind_v6_only = fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
            .ok()
            .is_some_and(|v| v.trim() == "1");
        if !bind_v6_only {
            use ethrex_rpc::RpcRole;
            let ws = ws.filter(|ws| *ws != http);
            let http = (RpcRole::Http, http);
            let authrpc = (RpcRole::AuthRpc, authrpc);
            let ws = ws.map(|addr| (RpcRole::Ws, addr));
            let pairs = [
                Some((http, authrpc)),
                ws.map(|w| (http, w)),
                ws.map(|w| (authrpc, w)),
            ];
            for ((role_a, a), (role_b, b)) in pairs.into_iter().flatten() {
                let norm_a = normalize_socket_addr_for_conflict(a);
                let norm_b = normalize_socket_addr_for_conflict(b);
                if norm_a.port() == 0
                    || norm_a.port() != norm_b.port()
                    || norm_a.is_ipv4() == norm_b.is_ipv4()
                {
                    continue;
                }
                let (wildcard_role, wildcard_addr, other_role, other_addr) =
                    if norm_a.is_ipv6() && norm_a.ip().is_unspecified() && norm_b.is_ipv4() {
                        (role_a, a, role_b, b)
                    } else if norm_b.is_ipv6() && norm_b.ip().is_unspecified() && norm_a.is_ipv4() {
                        (role_b, b, role_a, a)
                    } else {
                        continue;
                    };
                eyre::bail!(
                    "{other_addr} ({other_role}) conflicts with dual-stack IPv6 wildcard {wildcard_addr} ({wildcard_role}) while net.ipv6.bindv6only=0; change {} or {}.",
                    wildcard_role.flags(),
                    other_role.flags(),
                );
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (http, authrpc, ws);
    }
    Ok(())
}

/// Validates that the enabled P2P TCP listener (`--p2p.port`) does not conflict with any enabled
/// RPC TCP listener (`--http.port`, `--authrpc.port`, `--ws.port`), including exact equality,
/// same-family wildcard overlap, IPv4-mapped IPv6 equivalence, and Linux dual-stack `[::]:P`
/// overlap (`net.ipv6.bindv6only=0`).
fn validate_rpc_and_p2p_tcp_conflicts(
    http: SocketAddr,
    authrpc: SocketAddr,
    ws: Option<SocketAddr>,
    p2p_tcp: Option<SocketAddr>,
) -> eyre::Result<()> {
    let Some(p2p) = p2p_tcp else {
        return Ok(());
    };
    if p2p.port() == 0 {
        return Ok(());
    }
    use ethrex_rpc::RpcRole;
    let ws = ws.filter(|w| *w != http);
    let rpc_endpoints = [
        Some((RpcRole::Http, http)),
        Some((RpcRole::AuthRpc, authrpc)),
        ws.map(|w| (RpcRole::Ws, w)),
    ];
    for (role, rpc_addr) in rpc_endpoints.into_iter().flatten() {
        if rpc_addrs_conflict(rpc_addr, p2p) {
            eyre::bail!(
                "{p2p} (P2P TCP) conflicts with {rpc_addr} ({role}); change {} or --p2p.port.",
                role.flags(),
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        let bind_v6_only = fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
            .ok()
            .is_some_and(|v| v.trim() == "1");
        if !bind_v6_only {
            let norm_p2p = normalize_socket_addr_for_conflict(p2p);
            for (role, rpc_addr) in rpc_endpoints.into_iter().flatten() {
                let norm_rpc = normalize_socket_addr_for_conflict(rpc_addr);
                if norm_rpc.port() == 0
                    || norm_rpc.port() != norm_p2p.port()
                    || norm_rpc.is_ipv4() == norm_p2p.is_ipv4()
                {
                    continue;
                }
                let overlaps = (norm_rpc.is_ipv6()
                    && norm_rpc.ip().is_unspecified()
                    && norm_p2p.is_ipv4())
                    || (norm_p2p.is_ipv6() && norm_p2p.ip().is_unspecified() && norm_rpc.is_ipv4());
                if overlaps {
                    eyre::bail!(
                        "{p2p} (P2P TCP) conflicts with dual-stack {rpc_addr} ({role}) while net.ipv6.bindv6only=0; change {} or --p2p.port.",
                        role.flags(),
                    );
                }
            }
        }
    }
    Ok(())
}

/// Normalizes a filesystem path (even if the final file does not yet exist) by making it absolute
/// and canonicalizing its nearest existing ancestor directory, so path-collision checks catch
/// relative/symlinked aliases between `node.key`, `--authrpc.jwtsecret`, and `--ipcpath`.
fn normalize_path_for_collision_check(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut out = canon_parent;
            for comp in tail.into_iter().rev() {
                out.push(comp);
            }
            return out;
        }
        cur = parent;
    }
    abs
}

/// Normalizes a filesystem path's parent directory while preserving the final pathname entry
/// itself (without dereferencing a final-component symlink), so symlinks located inside wipeable
/// datadir subdirectories (e.g. `<datadir>/snap1_trie_scratch/jwt.hex`) are still detected even
/// when they point outside `datadir`.
fn normalize_path_preserving_leaf(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut out = canon_parent;
            for comp in tail.into_iter().rev() {
                out.push(comp);
            }
            return out;
        }
        cur = parent;
    }
    abs
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn same_existing_inode(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
    }
    false
}

/// Rejects a configured file path (`--authrpc.jwtsecret`, `node.key`, or `--ipcpath`) that targets
/// a reserved datadir storage/identity artifact OR traverses any wipeable/L2/reserved datadir
/// component — inspecting EVERY intermediate path prefix AND every symlink hop (up to 40 hops) so
/// neither `snap1_trie_scratch/secrets/jwt.hex` (where `secrets -> /external`) nor
/// `node.key -> snap1_trie_scratch/key-link -> /external/key` can survive preflight and later get
/// unlinked by recursive cleanup.
pub(crate) fn reject_datadir_artifact_collision(
    flag_label: &str,
    candidate: &Path,
    datadir: &Path,
    allow_jwt_names: bool,
) -> eyre::Result<()> {
    let norm_datadir = normalize_path_for_collision_check(datadir);
    let check_one = |check_path: &Path| -> eyre::Result<()> {
        let Ok(rel) = check_path.strip_prefix(&norm_datadir) else {
            return Ok(());
        };
        let mut comps = rel.components();
        let Some(first) = comps.next().and_then(|c| c.as_os_str().to_str()) else {
            eyre::bail!(
                "Invalid {flag_label} {}: cannot point directly to datadir {}",
                candidate.display(),
                datadir.display()
            );
        };
        if comps.next().is_some() {
            if crate::labs_self_heal::is_wipeable_or_l2_datadir_subdir(first)
                || crate::labs_self_heal::is_reserved_datadir_artifact_name(first)
            {
                eyre::bail!(
                    "Invalid {flag_label} {}: cannot reside inside or traverse reserved/wipeable datadir component '{first}'",
                    candidate.display()
                );
            }
            return Ok(());
        }
        let collides = if allow_jwt_names {
            crate::labs_self_heal::is_reserved_non_jwt_datadir_artifact_name(first)
        } else {
            crate::labs_self_heal::is_reserved_datadir_artifact_name(first)
        };
        if collides {
            eyre::bail!(
                "Invalid {flag_label} {}: collides with reserved storage/identity artifact in datadir {}",
                candidate.display(),
                datadir.display()
            );
        }
        Ok(())
    };

    // 1) Check the configured pathname (preserving leaf) and its fully resolved path.
    check_one(&normalize_path_preserving_leaf(candidate))?;
    check_one(&normalize_path_for_collision_check(candidate))?;

    // 2) Walk every lexical prefix of the absolute candidate path (catching intermediate symlinked
    //    directories such as `<datadir>/snap1_trie_scratch/secrets/jwt.hex` where `secrets` is a
    //    symlink pointing outside `datadir`) AND follow each symlink hop one hop at a time.
    let abs_candidate = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(candidate))
            .unwrap_or_else(|_| candidate.to_path_buf())
    };
    let mut prefix = PathBuf::new();
    let mut remaining_comps: Vec<std::ffi::OsString> = abs_candidate
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    let mut hops = 0usize;
    let mut idx = 0usize;
    while idx < remaining_comps.len() {
        let comp = &remaining_comps[idx];
        let is_final = idx + 1 == remaining_comps.len();
        if comp == std::ffi::OsStr::new("..") {
            match fs::symlink_metadata(&prefix) {
                Ok(meta) if meta.is_dir() => {
                    prefix.pop();
                    if is_final {
                        check_one(&normalize_path_preserving_leaf(&prefix))?;
                    }
                    idx += 1;
                    continue;
                }
                Ok(_) => {
                    eyre::bail!(
                        "Invalid {flag_label} {}: traverses '..' through non-directory {}",
                        candidate.display(),
                        prefix.display()
                    );
                }
                Err(e) => {
                    eyre::bail!(
                        "Invalid {flag_label} {}: contains unresolved parent traversal ('..') through missing/inaccessible directory {}: {e}",
                        candidate.display(),
                        prefix.display()
                    );
                }
            }
        }
        prefix.push(comp);
        // Check the lexical prefix (with its parent canonicalized if present) before resolving any
        // symlink at this component.
        let check_prefix = normalize_path_preserving_leaf(&prefix);
        if is_final {
            check_one(&check_prefix)?;
        } else if let Ok(rel) = check_prefix.strip_prefix(&norm_datadir)
            && let Some(first) = rel.components().next().and_then(|c| c.as_os_str().to_str())
            && (crate::labs_self_heal::is_wipeable_or_l2_datadir_subdir(first)
                || crate::labs_self_heal::is_reserved_datadir_artifact_name(first))
        {
            eyre::bail!(
                "Invalid {flag_label} {}: intermediate path component traverses reserved/wipeable datadir component '{first}'",
                candidate.display()
            );
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    eyre::bail!(
                        "Invalid {flag_label} {}: symlink loop detected",
                        candidate.display()
                    );
                }
                let link_target = fs::read_link(&prefix).map_err(|e| {
                    eyre::eyre!(
                        "Invalid {flag_label} {}: failed to read symlink component {}: {e}",
                        candidate.display(),
                        prefix.display()
                    )
                })?;
                let resolved_hop = if link_target.is_absolute() {
                    link_target
                } else {
                    prefix
                        .parent()
                        .map(|p| p.join(&link_target))
                        .unwrap_or(link_target)
                };
                let mut rebuilt: Vec<std::ffi::OsString> = resolved_hop
                    .components()
                    .map(|c| c.as_os_str().to_os_string())
                    .collect();
                rebuilt.extend_from_slice(&remaining_comps[idx + 1..]);
                remaining_comps = rebuilt;
                prefix = PathBuf::new();
                idx = 0;
                continue;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eyre::bail!(
                    "Invalid {flag_label} {}: failed to inspect path component {}: {e}",
                    candidate.display(),
                    prefix.display()
                );
            }
        }
        idx += 1;
    }
    Ok(())
}

fn is_directory_form_path_str(raw: &str) -> bool {
    raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.ends_with('/')
        || raw.ends_with(std::path::MAIN_SEPARATOR)
        || raw.ends_with("/.")
        || raw.ends_with("/..")
        || (std::path::MAIN_SEPARATOR != '/'
            && (raw.ends_with(&format!("{}.", std::path::MAIN_SEPARATOR))
                || raw.ends_with(&format!("{}..", std::path::MAIN_SEPARATOR))))
        || Path::new(raw).file_name().is_none()
}

/// Cross-checks configured AND persisted external CodeSlab/index/tmp paths against
/// `--authrpc.jwtsecret`, `node.key`, and `--ipcpath` (checking equality, ancestor/descendant
/// nesting, AND existing hard-link `(dev, ino)` identity) before any destructive wipe or
/// EthrexDB open. Shared by L1 startup AND offline `import` / `import-bench` commands.
pub(crate) fn validate_external_code_slab_collisions_with_config(
    datadir: &Path,
    jwt_secret_path: &str,
    ipc_path: Option<&Path>,
    ethrexdb_cfg: &ethrex_storage::EthrexDbConfig,
) -> eyre::Result<()> {
    validate_external_code_slab_collisions_with_stream_and_opts(
        datadir,
        jwt_secret_path,
        ipc_path,
        None,
        ethrexdb_cfg,
        false,
    )
}

pub(crate) fn validate_external_code_slab_collisions_with_config_opts(
    datadir: &Path,
    jwt_secret_path: &str,
    ipc_path: Option<&Path>,
    ethrexdb_cfg: &ethrex_storage::EthrexDbConfig,
    skip_persisted: bool,
) -> eyre::Result<()> {
    validate_external_code_slab_collisions_with_stream_and_opts(
        datadir,
        jwt_secret_path,
        ipc_path,
        None,
        ethrexdb_cfg,
        skip_persisted,
    )
}

pub(crate) fn validate_external_code_slab_collisions_with_stream_and_opts(
    datadir: &Path,
    jwt_secret_path: &str,
    ipc_path: Option<&Path>,
    stream_socket_path: Option<&Path>,
    ethrexdb_cfg: &ethrex_storage::EthrexDbConfig,
    skip_persisted: bool,
) -> eyre::Result<()> {
    let external_slab_paths: Vec<PathBuf> =
        ethrex_storage::configured_external_code_slab_paths_with_config_opts(
            datadir,
            ethrexdb_cfg,
            skip_persisted,
        )?
        .into_iter()
        .map(|p| normalize_path_for_collision_check(&p))
        .collect();
    if external_slab_paths.is_empty() {
        return Ok(());
    }
    let norm_jwt = normalize_path_for_collision_check(Path::new(jwt_secret_path));
    let norm_key = normalize_path_for_collision_check(&datadir.join("node.key"));
    let norm_ipc = ipc_path.map(normalize_path_for_collision_check);
    let norm_stream = stream_socket_path.map(normalize_path_for_collision_check);
    let norm_stream_lock = stream_socket_path
        .and_then(ethrex_rpc::streams::stream_socket_lock_path)
        .map(|p| normalize_path_for_collision_check(&p));
    for slab_p in &external_slab_paths {
        if paths_overlap(slab_p, &norm_jwt) || same_existing_inode(slab_p, &norm_jwt) {
            eyre::bail!(
                "ETHREXDB_CODE_SLAB_PATH artifact {} collides with --authrpc.jwtsecret ({})",
                slab_p.display(),
                jwt_secret_path
            );
        }
        if paths_overlap(slab_p, &norm_key) || same_existing_inode(slab_p, &norm_key) {
            eyre::bail!(
                "ETHREXDB_CODE_SLAB_PATH artifact {} collides with node identity key",
                slab_p.display()
            );
        }
        if let Some(ref ipc_p) = norm_ipc
            && (paths_overlap(slab_p, ipc_p) || same_existing_inode(slab_p, ipc_p))
        {
            eyre::bail!(
                "ETHREXDB_CODE_SLAB_PATH artifact {} collides with --ipcpath",
                slab_p.display()
            );
        }
        if let Some(ref stream_p) = norm_stream
            && (paths_overlap(slab_p, stream_p) || same_existing_inode(slab_p, stream_p))
        {
            eyre::bail!(
                "ETHREXDB_CODE_SLAB_PATH artifact {} collides with --stream.socket",
                slab_p.display()
            );
        }
        if let Some(ref lock_p) = norm_stream_lock
            && (paths_overlap(slab_p, lock_p) || same_existing_inode(slab_p, lock_p))
        {
            eyre::bail!(
                "ETHREXDB_CODE_SLAB_PATH artifact {} collides with --stream.socket lockfile",
                slab_p.display()
            );
        }
    }
    Ok(())
}

/// Validates any pre-existing `node.key` and Engine API JWT secret file BEFORE destructive datadir
/// preparation so malformed operator identity files, dangling symlinks, unwritable JWT parent
/// directories, or `node.key` / reserved-artifact / wipeable-subdir collisions fail closed with
/// zero data loss.
fn validate_existing_identity_files(datadir: &Path, jwt_secret_path: &str) -> eyre::Result<()> {
    if is_directory_form_path_str(jwt_secret_path) {
        eyre::bail!(
            "Invalid --authrpc.jwtsecret '{jwt_secret_path}': must specify a file path, not a directory"
        );
    }
    if !is_memory_datadir(datadir) {
        let key_path = datadir.join("node.key");
        let norm_key = normalize_path_for_collision_check(&key_path);
        let norm_jwt = normalize_path_for_collision_check(Path::new(jwt_secret_path));
        if norm_key == norm_jwt {
            eyre::bail!(
                "--authrpc.jwtsecret ({jwt_secret_path}) cannot point to the node identity key path {}",
                key_path.display()
            );
        }
        reject_datadir_artifact_collision(
            "--authrpc.jwtsecret",
            Path::new(jwt_secret_path),
            datadir,
            true,
        )?;
        // If `node.key` is a symlink traversing or pointing into any wipeable/reserved datadir
        // component (including multi-hop chains `node.key -> snap1_trie_scratch/link -> /ext`),
        // reject BEFORE any destructive wipe can unlink an intermediate hop or target.
        match fs::symlink_metadata(&key_path) {
            Ok(sym_meta) if sym_meta.file_type().is_symlink() => {
                let first_hop = fs::read_link(&key_path).map_err(|e| {
                    eyre::eyre!(
                        "Failed to read node identity key symlink {}: {e}",
                        key_path.display()
                    )
                })?;
                let hop_path = if first_hop.is_absolute() {
                    first_hop
                } else {
                    datadir.join(first_hop)
                };
                reject_datadir_artifact_collision("node.key symlink", &hop_path, datadir, false)?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eyre::bail!(
                    "Failed to inspect node identity key path {}: {e}",
                    key_path.display()
                );
            }
        }
        match fs::read(&key_path) {
            Ok(bytes) => {
                SecretKey::from_slice(&bytes).map_err(|e| {
                    eyre::eyre!(
                        "Invalid existing node identity key at {}: {e}",
                        key_path.display()
                    )
                })?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match fs::symlink_metadata(&key_path) {
                    Ok(_) => {
                        eyre::bail!(
                            "Existing node identity key path {} is a dangling symlink",
                            key_path.display()
                        );
                    }
                    Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(meta_err) => {
                        eyre::bail!(
                            "Failed to inspect node identity key path {}: {meta_err}",
                            key_path.display()
                        );
                    }
                }
            }
            Err(err) => {
                eyre::bail!(
                    "Failed to read existing node identity key at {}: {err}",
                    key_path.display()
                );
            }
        }
    }

    match fs::read_to_string(jwt_secret_path) {
        Ok(contents) => {
            let trimmed = contents
                .strip_prefix("0x")
                .unwrap_or(&contents)
                .trim_end_matches('\n');
            let secret = hex::decode(trimmed).map_err(|e| {
                eyre::eyre!("Invalid hex in existing JWT secret file {jwt_secret_path}: {e}")
            })?;
            if secret.len() != crate::decode::JWT_SECRET_LEN {
                eyre::bail!(
                    "Invalid existing JWT secret file {jwt_secret_path}: must be {} bytes ({} hex characters), got {} bytes",
                    crate::decode::JWT_SECRET_LEN,
                    crate::decode::JWT_SECRET_LEN * 2,
                    secret.len()
                );
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(jwt_secret_path) {
                Ok(_) => {
                    eyre::bail!(
                        "Existing JWT secret file path {jwt_secret_path} is a dangling symlink"
                    );
                }
                Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                    // Missing JWT secret will be auto-generated later via `write_jwtsecret_file`;
                    // probe that its target/ancestor parent directory is a writable directory
                    // BEFORE any destructive datadir transition so an unwritable path fails closed
                    // with zero data loss.
                    let jwt_path = Path::new(jwt_secret_path);
                    let parent = match jwt_path.parent() {
                        Some(p) if !p.as_os_str().is_empty() => p,
                        _ => Path::new("."),
                    };
                    let mut existing_ancestor = parent;
                    loop {
                        match fs::symlink_metadata(existing_ancestor) {
                            Ok(sym_meta) => {
                                if sym_meta.file_type().is_symlink() {
                                    let target_meta = fs::metadata(existing_ancestor).map_err(|e| {
                                        eyre::eyre!(
                                            "Cannot create JWT secret file {jwt_secret_path}: ancestor symlink {} is dangling or unreadable: {e}",
                                            existing_ancestor.display()
                                        )
                                    })?;
                                    if !target_meta.is_dir() {
                                        eyre::bail!(
                                            "Cannot create JWT secret file {jwt_secret_path}: ancestor symlink {} does not point to a directory",
                                            existing_ancestor.display()
                                        );
                                    }
                                } else if !sym_meta.is_dir() {
                                    eyre::bail!(
                                        "Cannot create JWT secret file {jwt_secret_path}: ancestor {} is not a directory",
                                        existing_ancestor.display()
                                    );
                                }
                                break;
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                let Some(next) = existing_ancestor.parent() else {
                                    eyre::bail!(
                                        "Cannot create JWT secret file {jwt_secret_path}: parent directory {} does not exist",
                                        parent.display()
                                    );
                                };
                                existing_ancestor = if next.as_os_str().is_empty() {
                                    Path::new(".")
                                } else {
                                    next
                                };
                            }
                            Err(e) => {
                                eyre::bail!(
                                    "Cannot inspect parent directory for JWT secret file {jwt_secret_path}: {e}"
                                );
                            }
                        }
                    }
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let probe_path = existing_ancestor
                        .join(format!(".ethrex_jwt_probe.{}.{nanos}", std::process::id()));
                    struct JwtProbeCleanup(PathBuf);
                    impl Drop for JwtProbeCleanup {
                        fn drop(&mut self) {
                            let _ = fs::remove_file(&self.0);
                        }
                    }
                    let _cleanup = JwtProbeCleanup(probe_path.clone());
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&probe_path)
                        .map_err(|e| {
                            eyre::eyre!(
                                "Cannot create JWT secret file {jwt_secret_path}: parent directory {} is not writable: {e}",
                                existing_ancestor.display()
                            )
                        })?;
                }
                Err(meta_err) => {
                    eyre::bail!(
                        "Failed to inspect JWT secret file path {jwt_secret_path}: {meta_err}"
                    );
                }
            }
        }
        Err(err) => {
            eyre::bail!("Failed to read existing JWT secret file {jwt_secret_path}: {err}");
        }
    }
    Ok(())
}

pub fn get_ws_socket_addr(opts: &Options) -> SocketAddr {
    // When unset, WebSocket inherits the HTTP address/port, so an enabled WS shares the
    // HTTP listener by default (a single-port setup, matching geth/reth/nethermind).
    let addr = opts.ws_addr.as_deref().unwrap_or(&opts.http_addr);
    let port = opts.ws_port.as_deref().unwrap_or(&opts.http_port);
    let resolved =
        parse_socket_addr(addr, port).expect("Failed to parse websocket address and port");
    // Warn on the RESOLVED address (explicit or inherited) so L1 and L2 alike surface a
    // publicly reachable WebSocket bind.
    if !resolved.ip().is_loopback() {
        warn!(
            "WebSocket RPC is bound to {resolved}, reachable from all matching interfaces; bind 127.0.0.1 (the default) unless it sits behind a trusted proxy."
        );
    }
    resolved
}

#[cfg(feature = "sync-test")]
async fn set_sync_block(store: &Store) {
    if let Ok(block_number) = env::var("SYNC_BLOCK_NUM") {
        let block_number = block_number
            .parse()
            .expect("Block number provided by environment is not numeric");
        let block_hash = store
            .get_canonical_block_hash(block_number)
            .await
            .expect("Could not get hash for block number provided by env variable")
            .expect("Could not get hash for block number provided by env variable");
        store
            .forkchoice_update(vec![], block_number, block_hash, None, None)
            .await
            .expect("Could not set sync block");
    }
}

#[allow(clippy::type_complexity)]
pub async fn init_l1(
    mut opts: Options,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
) -> eyre::Result<(
    PathBuf,
    Option<crate::labs_self_heal::DatadirLock>,
    CancellationToken,
    ethrex_rpc::AuthRpcShutdownHandle,
    PeerTable,
    SharedLocalNode,
    Store,
    Arc<Blockchain>,
    P2PContext,
    &'static str,
)> {
    eyre::ensure!(
        !(opts.dev && opts.verify_database),
        "--verify-database cannot be used with --dev: that chain only goes on when this node builds, which an unverified node does not"
    );
    let network = get_network(&opts);
    // Validate genesis ONCE up front and derive `datadir` strictly from that validated genesis so
    // a transient read/decode failure on a custom `--network <path>` can never collapse
    // `datadir_suffix()` to `None`.
    let genesis = network.get_genesis()?;
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    if let Some(settings) = opts.instant_boot.clone() {
        eyre::ensure!(
            !opts.dev
                && !opts.skip_genesis_validation
                && opts.ethrexdb_config.code_slab != Some(false)
                && std::env::var_os("ETHREXDB_CODE_SLAB").is_none_or(|v| v.to_str().is_some_and(
                    |s| matches!(
                        s.trim().to_ascii_lowercase().as_str(),
                        "" | "1" | "true" | "on"
                    )
                ))
                && opts.ethrexdb_config.code_slab_path.is_none()
                && std::env::var_os("ETHREXDB_CODE_SLAB_PATH").is_none(),
            "Instant Boot requires validated L1 genesis and a managed slab"
        );
        let suffix = crate::cli::compute_effective_datadir_with_genesis(
            Path::new(""),
            &network,
            &genesis,
            false,
        );
        let epoch =
            crate::labs_self_heal::requested_data_epoch_from_env_or_config(&opts.self_heal_config)?;
        let initial = genesis.clone();
        let (base, follower) = tokio::task::spawn_blocking(move || {
            ethrex_clone::instant::prepare(&settings, initial, epoch, &suffix)
        })
        .await?
        .map_err(|e| eyre::eyre!("{e:#}"))?;
        opts.datadir = base;
        opts.ethrexdb_config.follower = Some(follower);
        opts.syncmode = SyncMode::Full;
    }
    // From here on it is a node with snap sync, that may find its datadir filled below.
    #[cfg_attr(
        not(all(feature = "ethrexdb", target_os = "linux")),
        allow(unused_variables)
    )]
    let mut auto_sync = opts.syncmode == SyncMode::Auto;
    if auto_sync {
        opts.syncmode = SyncMode::Snap;
    }
    let datadir = crate::cli::compute_effective_datadir_with_genesis(
        &opts.datadir,
        &network,
        &genesis,
        opts.dev,
    );

    // First of all, so that no error loses it. An old datadir that is moved here is looked at below.
    #[cfg(feature = "ethrexdb")]
    if opts.verify_database && !is_memory_datadir(&datadir) {
        crate::verification::request_with_lock(&datadir)?;
    }
    #[cfg(feature = "ethrexdb")]
    if !opts.dev && !is_memory_datadir(&datadir) && crate::verification::needs_snap_sync(&datadir)?
    {
        // Whatever the settings say: no other state is here, and no snapshot is tried again.
        opts.syncmode = SyncMode::Snap;
        auto_sync = false;
    }

    raise_fd_limit()?;

    // Refuse symlinked base datadir BEFORE acquiring any lock or running migration.
    if !is_memory_datadir(&datadir) {
        ethrex_storage::verify_dir_path_no_symlink(&opts.datadir)?;
    }

    // Reject unsupported `ethrexdb` / `ethrexdb-pure` backend selection OR an existing unsuffixed
    // EthrexDB / pure-Rust migration source BEFORE migrating files on builds compiled without
    // `--features ethrexdb`, so an unsupported binary never moves a database only to fail open.
    #[cfg(not(feature = "ethrexdb"))]
    if !is_memory_datadir(&datadir) {
        let env_backend = crate::labs_self_heal::read_env_utf8_strict("ETHREX_STORAGE_BACKEND")?;
        let explicit_backend = opts
            .storage_backend
            .map(|b| b.as_str().to_string())
            .or_else(|| {
                env_backend
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
            });
        if let Some(raw) = explicit_backend.as_deref() {
            let norm = crate::labs_self_heal::normalize_storage_backend_name(Some(raw))?;
            if crate::labs_self_heal::is_ethrexdb_backend(norm) {
                return Err(eyre::eyre!(
                    "storage backend '{norm}' requested, but this ethrex binary was compiled without the `ethrexdb` Cargo feature"
                ));
            }
        }
        if opts.datadir != datadir
            && opts.datadir.exists()
            && assess_legacy_datadir_migration_readonly(
                &opts.datadir,
                &datadir,
                Some(genesis.config.chain_id),
                opts.no_migrate,
            )?
        {
            let (base_backend, _, _) =
                crate::labs_self_heal::detect_existing_datadir_state(&opts.datadir)?;
            if let Some(b) = base_backend.as_deref()
                && crate::labs_self_heal::is_ethrexdb_backend(b)
            {
                return Err(eyre::eyre!(
                    "legacy datadir {} uses storage backend '{b}', which requires compiling with `--features ethrexdb`; refusing to migrate files with a non-ethrexdb binary",
                    opts.datadir.display()
                ));
            }
        }
    }

    // Serialize any base->network datadir migration under an exclusive lock on `opts.datadir`
    // BEFORE creating the network subdirectory `datadir` (creating `datadir` first would make
    // `migrate_datadir_if_needed` skip migrating an existing unsuffixed database).
    if !is_memory_datadir(&datadir) && opts.datadir != datadir && opts.datadir.exists() {
        let _base_migration_lock = crate::labs_self_heal::DatadirLock::try_acquire(&opts.datadir)?;
        // The migration moves everything, so the request goes along. A database that stays is not the one of
        // this start.
        #[cfg(feature = "ethrexdb")]
        if opts.verify_database
            && assess_legacy_datadir_migration_readonly(
                &opts.datadir,
                &datadir,
                Some(genesis.config.chain_id),
                opts.no_migrate,
            )?
        {
            crate::verification::request_if_needed(&opts.datadir)?;
        }
        migrate_datadir_if_needed_with_chain_id(
            &opts.datadir,
            &datadir,
            &network,
            genesis.config.chain_id,
            opts.no_migrate,
        )?;
    }

    // Refuse traversing a symlinked network-suffixed subdirectory (e.g. `<base>/mainnet -> /other`).
    if !is_memory_datadir(&datadir)
        && opts.datadir != datadir
        && let Some(suffix) = datadir.file_name().and_then(|s| s.to_str())
    {
        ethrex_storage::verify_datadir_child_no_symlink(&opts.datadir, suffix)?;
    }

    // Acquire an OS-enforced, lifetime-scoped datadir lock on the effective datadir BEFORE any
    // destructive recovery or DB open so overlapping startups or concurrent CLI tools can never
    // mutate or wipe files underneath a live process.
    let datadir_lock = if !is_memory_datadir(&datadir) {
        init_datadir(&datadir);
        Some(crate::labs_self_heal::DatadirLock::try_acquire(&datadir)?)
    } else {
        None
    };

    // Again, as another process may have held the lock until now.
    if !is_memory_datadir(&datadir) {
        refuse_half_a_database(&datadir)?;
    }

    // A start that was asked for it and failed before the record was there counts like the option.
    #[cfg(feature = "ethrexdb")]
    if !is_memory_datadir(&datadir)
        && ethrex_storage::verification::Verification::is_requested(&datadir)?
    {
        eyre::ensure!(
            !opts.dev,
            "the database in {} waits for its verification, which --dev cannot do",
            datadir.display()
        );
        opts.verify_database = true;
    }
    // Before anything else can fail or change.
    #[cfg(feature = "ethrexdb")]
    let had_blocks = opts.verify_database
        && !is_memory_datadir(&datadir)
        && crate::verification::request_if_needed(&datadir)?;

    display_chain_initialization(&genesis);
    debug!("Preloading KZG trusted setup");
    ethrex_crypto::kzg::warm_up_trusted_setup();

    // Validate ALL startup listener, wildcard conflict, port, IP, address-family, and EthrexDB
    // I/O configuration BEFORE any destructive datadir transition or wipe so operator
    // typos/misconfigurations always fail closed with zero data loss.
    let http_socket = parse_socket_addr(&opts.http_addr, &opts.http_port)?;
    let authrpc_socket = parse_socket_addr(&opts.authrpc_addr, &opts.authrpc_port)?;
    let ws_socket = if opts.ws_enabled {
        let ws_addr = opts.ws_addr.as_deref().unwrap_or(&opts.http_addr);
        let ws_port = opts.ws_port.as_deref().unwrap_or(&opts.http_port);
        let resolved = parse_socket_addr(ws_addr, ws_port)?;
        if !resolved.ip().is_loopback() {
            warn!(
                "WebSocket RPC is bound to {resolved}, reachable from all matching interfaces; bind 127.0.0.1 (the default) unless it sits behind a trusted proxy."
            );
        }
        Some(resolved)
    } else {
        None
    };
    validate_rpc_addrs(http_socket, Some(authrpc_socket), ws_socket)?;
    validate_dual_stack_rpc_conflicts(http_socket, authrpc_socket, ws_socket)?;
    validate_existing_identity_files(&datadir, &opts.authrpc_jwtsecret)?;
    let p2p_port: u16 = opts
        .p2p_port
        .parse()
        .map_err(|e| eyre::eyre!("Invalid --p2p.port '{}': {e}", opts.p2p_port))?;
    let discovery_port: u16 = opts
        .discovery_port
        .parse()
        .map_err(|e| eyre::eyre!("Invalid --discovery.port '{}': {e}", opts.discovery_port))?;
    let parsed_p2p_ip = if let Some(ref addr) = opts.p2p_addr {
        Some(
            addr.parse::<IpAddr>()
                .map_err(|e| eyre::eyre!("Invalid --p2p.addr '{addr}': {e}"))?,
        )
    } else {
        None
    };
    let parsed_nat_ip = if let Some(ref extip) = opts.nat_extip {
        Some(
            extip
                .parse::<IpAddr>()
                .map_err(|e| eyre::eyre!("Invalid --nat.extip '{extip}': {e}"))?,
        )
    } else {
        None
    };
    if let (Some(p2p_ip), Some(nat_ip)) = (parsed_p2p_ip, parsed_nat_ip)
        && p2p_ip.is_ipv4() != nat_ip.is_ipv4()
    {
        return Err(eyre::eyre!(
            "Address family mismatch between --p2p.addr ({p2p_ip}) and --nat.extip ({nat_ip})"
        ));
    }
    ethrex_storage::validate_ethrexdb_io_config(&opts.ethrexdb_config)?;

    #[cfg_attr(not(feature = "ethrexdb"), allow(unused_mut))]
    let mut storage_policy = crate::labs_self_heal::resolve_l1_storage_policy_with_config(
        &datadir,
        is_memory_datadir(&datadir),
        opts.storage_backend
            .map(crate::cli::StorageBackendArg::as_str),
        &opts.syncmode,
        opts.dev,
        &opts.self_heal_config,
    )?;
    // A healthy start clears the count of failed ones, also if this one may not reset anything.
    let counts_boot_failures = storage_policy.auto_reset_on_corrupt;
    // Not even the start that asks for the verification may delete the database, before that is on
    // record.
    #[cfg(feature = "ethrexdb")]
    if opts.verify_database
        && !is_memory_datadir(&datadir)
        && ethrex_storage::verification::Verification::read(&datadir)?.is_none()
    {
        storage_policy.auto_reset_on_corrupt = false;
        storage_policy.auto_reset_on_mismatch = false;
    }
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    if opts.instant_boot.is_some() {
        eyre::ensure!(
            storage_policy.backend == "ethrexdb-pure"
                && !storage_policy.auto_reset_on_corrupt
                && !storage_policy.auto_reset_on_mismatch,
            "Instant Boot requires ethrexdb-pure without automatic resets"
        );
    }
    let requested_backend = storage_policy.backend;
    let requested_epoch = storage_policy.data_epoch.clone();
    let auto_reset_on_mismatch = storage_policy.auto_reset_on_mismatch;
    let auto_reset_on_corrupt = storage_policy.auto_reset_on_corrupt;
    let max_boot_failures = storage_policy.max_boot_failures;
    let expected_identity = crate::labs_self_heal::ExpectedDbIdentity {
        chain_id: genesis.config.chain_id,
        genesis_hash: genesis.get_block().hash(),
        sync_mode: if opts.dev {
            "dev"
        } else if opts.syncmode == SyncMode::Full {
            "full"
        } else {
            "snap"
        },
    };

    if !is_memory_datadir(&datadir) && requested_backend == "ethrexdb-pure" {
        if opts.snap_version == ethrex_p2p::sync::SnapVersion::V2 {
            return Err(eyre::eyre!(
                "storage backend 'ethrexdb-pure' does not yet support --snap-version 2 (Snap/2 staging is memory-only); use --snap-version auto or --snap-version 1"
            ));
        }
        if opts.snap_version == ethrex_p2p::sync::SnapVersion::Auto {
            info!(
                "Constraining --snap-version auto to snap/1 on ethrexdb-pure (Snap/2 staging is memory-only)"
            );
            opts.snap_version = ethrex_p2p::sync::SnapVersion::V1;
        }
    }
    if let Some(cache_size) = opts.history_cache_size {
        ethrex_storage::validate_history_cache_size(cache_size)?;
    }

    // Determine whether an authorized pre-open wipe (interrupted transition marker OR authorized
    // backend/epoch mismatch) will run BEFORE `Store::open`, propagating any assessment I/O or
    // layout error instead of silently collapsing it to `false`. Skip ONLY superseded persisted
    // history metadata lookups when a wipe is pending, while ALWAYS validating configured I/O
    // capabilities, external CodeSlab headers/locks, `.cidx`/`.cidx.tmp` index paths, and
    // identity collisions BEFORE any destructive deletion occurs.
    let assessment = if is_memory_datadir(&datadir) {
        None
    } else {
        Some(crate::labs_self_heal::assess_datadir_transition_readonly(
            &datadir,
            &storage_policy,
            Some(&expected_identity),
            opts.skip_genesis_validation,
        )?)
    };
    let pending_pre_open_wipe = matches!(
        assessment,
        Some(
            crate::labs_self_heal::DatadirTransitionAssessment::PendingReset {
                pre_open_wipe: true,
                ..
            }
        )
    );
    if crate::labs_self_heal::is_ethrexdb_backend(requested_backend) && !is_memory_datadir(&datadir)
    {
        ethrex_storage::probe_ethrexdb_io_capabilities_with_config_opts(
            &datadir,
            &opts.ethrexdb_config,
            pending_pre_open_wipe,
        )?;
    }

    // Reject `--ipcpath` and `--stream.socket` colliding with any reserved storage/identity
    // artifact OR nested inside a wipeable/L2 datadir subdirectory BEFORE binding so binding can
    // never manufacture a spurious backend mismatch or have its socket unlinked by cleanup.
    let effective_stream_socket = if opts.stream_enabled {
        let sock = opts
            .stream_socket
            .clone()
            .unwrap_or_else(|| datadir.join("ethrex-stream.sock"));
        validate_stream_socket_paths_readonly(
            &datadir,
            &opts.authrpc_jwtsecret,
            opts.ipc_path.as_deref(),
            &sock,
        )?;
        Some(sock)
    } else {
        None
    };
    if !is_memory_datadir(&datadir)
        && let Some(ipc_path) = opts.ipc_path.as_deref()
    {
        reject_datadir_artifact_collision("--ipcpath", ipc_path, &datadir, false)?;
    }

    // Cross-check configured (and non-superseded persisted) external CodeSlab/index/tmp paths
    // against `--authrpc.jwtsecret`, `node.key`, and `--ipcpath` for persistent storage.
    if crate::labs_self_heal::is_ethrexdb_backend(requested_backend) && !is_memory_datadir(&datadir)
    {
        validate_external_code_slab_collisions_with_stream_and_opts(
            &datadir,
            &opts.authrpc_jwtsecret,
            opts.ipc_path.as_deref(),
            effective_stream_socket.as_deref(),
            &opts.ethrexdb_config,
            pending_pre_open_wipe,
        )?;
    }

    // Reserve the Ethrex Streams Unix socket listener during preflight BEFORE destructive datadir
    // preparation so invalid/occupied paths abort cleanly and RAII-drop removes the socket on any
    // subsequent initialization error.
    let prebound_stream = if let Some(ref stream_socket_path) = effective_stream_socket {
        let listener = ethrex_rpc::streams::StreamListener::bind(stream_socket_path)
            .await
            .map_err(|err| eyre::eyre!("{err}"))?;
        // Re-validate identity files AFTER binding the stream socket so a `--stream.socket`
        // colliding with a previously nonexistent `--authrpc.jwtsecret` or `node.key` fails closed
        // BEFORE any wipe.
        validate_existing_identity_files(&datadir, &opts.authrpc_jwtsecret)?;
        Some(listener)
    } else {
        None
    };
    // Resolve local P2P endpoints ONCE before destructive preparation for EVERY startup mode
    // (including `--p2p.disabled` / `--dev` on network-isolated hosts where loopback fallback is
    // used when networking is disabled) and validate P2P TCP against every configured RPC endpoint
    // before any probes or destructive transitions.
    let (p2p_bind_addr, p2p_external_addr) = {
        let local_v4 = local_ip().ok();
        let local_v6 = local_ipv6().ok();
        if opts.p2p_addr.is_none()
            && opts.nat_extip.is_none()
            && local_v4.is_none()
            && local_v6.is_none()
        {
            if opts.p2p_disabled || opts.dev {
                let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
                (loopback, loopback)
            } else {
                eyre::bail!(
                    "Neither IPv4 nor IPv6 local address could be detected for P2P networking"
                );
            }
        } else {
            resolve_p2p_endpoints(
                opts.p2p_addr.as_deref(),
                opts.nat_extip.as_deref(),
                local_v4,
                local_v6,
            )
        }
    };
    let p2p_tcp_addr =
        (!opts.dev && !opts.p2p_disabled).then(|| SocketAddr::new(p2p_bind_addr, p2p_port));
    validate_rpc_and_p2p_tcp_conflicts(http_socket, authrpc_socket, ws_socket, p2p_tcp_addr)?;

    // Helper that binds and retains real listening RPC TCP + IPC listeners strictly BEFORE any
    // destructive datadir transition/wipe so occupied ports, dual-stack/P2P conflicts, or invalid
    // IPC socket paths always abort startup with zero data loss.
    // What a small node prepares while this one downloads a snapshot. It has the engine API until this one needs
    // the address.
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    let early = tokio::sync::OnceCell::<crate::early_start::EarlyStart>::new();
    let bind_prebound_rpc = || async {
        #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
        if let Some(early) = early.get() {
            early.stop_engine().await;
        }
        let http = ethrex_rpc::bind_listener(ethrex_rpc::RpcRole::Http, http_socket).await?;
        let authrpc =
            ethrex_rpc::bind_listener(ethrex_rpc::RpcRole::AuthRpc, authrpc_socket).await?;
        let ws = match ws_socket {
            Some(ws_addr) if ws_addr != http_socket => {
                Some(ethrex_rpc::bind_listener(ethrex_rpc::RpcRole::Ws, ws_addr).await?)
            }
            _ => None,
        };
        let ipc = opts
            .ipc_path
            .as_deref()
            .map(ethrex_rpc::IpcListener::bind)
            .transpose()?;
        let bound_http_addr = http.local_addr()?;
        let bound_authrpc_addr = authrpc.local_addr()?;
        let bound_ws_addr = match (&ws, ws_socket) {
            (Some(ws_listener), _) => Some(ws_listener.local_addr()?),
            (None, Some(_)) => Some(bound_http_addr),
            (None, None) => None,
        };
        validate_rpc_addrs(bound_http_addr, Some(bound_authrpc_addr), bound_ws_addr)?;
        validate_dual_stack_rpc_conflicts(bound_http_addr, bound_authrpc_addr, bound_ws_addr)?;
        validate_rpc_and_p2p_tcp_conflicts(
            bound_http_addr,
            bound_authrpc_addr,
            bound_ws_addr,
            p2p_tcp_addr,
        )?;
        // Also probe P2P TCP while the real RPC listeners are held so ephemeral `:0` assignments
        // or OS-level collisions with P2P always fail closed before any destructive wipe.
        if let Some(p2p_addr) = p2p_tcp_addr {
            let tcp_probe = tokio::net::TcpListener::bind(p2p_addr).await.map_err(|e| {
                eyre::eyre!("Failed to bind P2P TCP port {p2p_addr} (--p2p.port): {e}")
            })?;
            drop(tcp_probe);
        }
        // Re-validate identity files AFTER IPC socket binding so a `--ipcpath` colliding with a
        // previously nonexistent `--authrpc.jwtsecret` or `node.key` fails closed BEFORE any wipe.
        validate_existing_identity_files(&datadir, &opts.authrpc_jwtsecret)?;
        Ok::<_, eyre::Report>(ethrex_rpc::PreboundRpcListeners {
            http_addr: bound_http_addr,
            authrpc_addr: bound_authrpc_addr,
            ws_addr: bound_ws_addr,
            http,
            authrpc,
            ws,
            ipc,
        })
    };

    // Only enter `TCP_LISTEN` early when `prepare_datadir_for_backend_and_epoch_checked` could
    // perform a destructive transition/wipe. On normal matching rolling restarts, run a fast
    // non-listening availability probe (immediately catching occupied ports) and defer entering
    // `TCP_LISTEN` until `init_rpc_api_with_prebound` runs AFTER DB open, `.lidx`/`.sflt` sidecar
    // loading, execution warmup, and head reconciliation — so consensus-client `engine_newPayload`
    // calls never hang in a stagnant kernel TCP accept queue during startup.
    let needs_early_prebind = datadir_lock.is_some()
        && crate::labs_self_heal::prepare_datadir_may_wipe(
            &datadir,
            requested_backend,
            requested_epoch.as_deref(),
        )?;
    let mut prebound_rpc = if needs_early_prebind {
        Some(bind_prebound_rpc().await?)
    } else {
        ethrex_rpc::probe_listener_available(ethrex_rpc::RpcRole::Http, http_socket)?;
        ethrex_rpc::probe_listener_available(ethrex_rpc::RpcRole::AuthRpc, authrpc_socket)?;
        if let Some(ws_addr) = ws_socket
            && ws_addr != http_socket
        {
            ethrex_rpc::probe_listener_available(ethrex_rpc::RpcRole::Ws, ws_addr)?;
        }
        None
    };

    if !opts.dev && !opts.p2p_disabled {
        let udp_probe = tokio::net::UdpSocket::bind((p2p_bind_addr, discovery_port))
            .await
            .map_err(|e| {
                eyre::eyre!(
                    "Failed to bind P2P discovery UDP port {p2p_bind_addr}:{discovery_port} (--discovery.port): {e}"
                )
            })?;
        let tcp_probe = tokio::net::TcpListener::bind((p2p_bind_addr, p2p_port))
            .await
            .map_err(|e| {
                eyre::eyre!(
                    "Failed to bind P2P TCP port {p2p_bind_addr}:{p2p_port} (--p2p.port): {e}"
                )
            })?;
        drop((udp_probe, tcp_probe));
    }

    // All settings are valid and the ports are free, so nothing silly can fail after a download.
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    let (may_have_changed, prepared) = crate::auto_sync::bootstrap(
        auto_sync,
        &opts,
        &datadir,
        &genesis,
        assessment.as_ref(),
        datadir_lock.as_ref(),
        async |base| {
            crate::early_start::EarlyStart::begin(
                &opts,
                &network,
                &datadir,
                genesis.clone(),
                base,
                (p2p_bind_addr, p2p_external_addr),
                authrpc_socket,
            )
            .await
        },
    )
    .await?;
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    if let Some(prepared) = prepared {
        let _ = early.set(prepared);
    }
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    let (storage_policy, requested_epoch) = if may_have_changed {
        // What the datadir holds now decides over the data epoch.
        let policy = crate::labs_self_heal::resolve_l1_storage_policy_with_config(
            &datadir,
            false,
            opts.storage_backend
                .map(crate::cli::StorageBackendArg::as_str),
            &opts.syncmode,
            opts.dev,
            &opts.self_heal_config,
        )?;
        let epoch = policy.data_epoch.clone();
        (policy, epoch)
    } else {
        (storage_policy, requested_epoch)
    };

    #[cfg(feature = "ethrexdb")]
    if let Some(ref lock) = datadir_lock {
        crate::verification::discard_failed(
            lock,
            requested_backend,
            requested_epoch.as_deref(),
            &expected_identity,
        )?;
    }
    let prepare_outcome = if let Some(ref lock) = datadir_lock {
        crate::labs_self_heal::prepare_datadir_for_l1_policy_checked(
            lock,
            &storage_policy,
            &expected_identity,
        )?
    } else {
        crate::labs_self_heal::DatadirPrepareOutcome::Ready
    };

    // Only for an accepted datadir: a refused one does not open, and a reset one is not kept.
    if prepare_outcome == crate::labs_self_heal::DatadirPrepareOutcome::Ready
        && storage_policy.auto_detected_existing_backend
    {
        info!(
            datadir = %datadir.display(),
            storage_backend = requested_backend,
            syncmode = ?opts.syncmode,
            dev = opts.dev,
            "Auto-detected existing datadir storage backend without explicit --storage-backend; opening safely without reset"
        );
    }

    // Verify sidecar persisted chain ID before opening the store; authoritative persisted
    // `ChainConfig.chain_id` enforcement runs inside `Store::add_initial_state_inner()` prior to
    // `set_chain_config()` without swallowing operational errors.
    if !is_memory_datadir(&datadir)
        && prepare_outcome == crate::labs_self_heal::DatadirPrepareOutcome::Ready
        && let Some(meta) = crate::labs_self_heal::read_storage_meta_checked(&datadir)?
        && let Some(meta_cid) = meta.chain_id
        && meta_cid != expected_identity.chain_id
    {
        return Err(StoreError::IncompatibleChainConfig.into());
    }

    // An explicit size skips memory detection entirely; the default path runs
    // it once and logs the derivation.
    let store_config = StoreConfig {
        code_cache_size: opts.code_cache_size,
        ethrexdb: opts.ethrexdb_config.clone(),
        ..opts
            .history_cache_size
            .map(StoreConfig::with_history_cache_size)
            .unwrap_or_default()
    };
    let open_l1_store = |genesis_arg: Genesis, cfg_arg: StoreConfig| {
        let datadir = datadir.clone();
        let skip_genesis = opts.skip_genesis_validation;
        async move {
            if skip_genesis {
                init_store_skip_validation_with_config_and_backend(
                    &datadir,
                    genesis_arg,
                    cfg_arg,
                    Some(requested_backend),
                )
                .await
            } else {
                init_store_with_config_and_backend(
                    &datadir,
                    genesis_arg,
                    cfg_arg,
                    Some(requested_backend),
                )
                .await
            }
        }
    };
    let mut store_result = open_l1_store(genesis.clone(), store_config.clone()).await;
    if let Err(ref err) = store_result {
        // Pre-bind RPC listeners and validate replacement post-wipe EthrexDB / CodeSlab
        // configuration BEFORE any destructive corrupt-open reset so port/IPC conflicts or broken
        // external CodeSlab paths still fail closed without wiping the datadir.
        if auto_reset_on_corrupt && crate::labs_self_heal::is_auto_resettable_open_error(err) {
            if prebound_rpc.is_none() {
                prebound_rpc = Some(bind_prebound_rpc().await?);
            }
            if crate::labs_self_heal::is_ethrexdb_backend(requested_backend)
                && !is_memory_datadir(&datadir)
            {
                ethrex_storage::probe_ethrexdb_io_capabilities_with_config_opts(
                    &datadir,
                    &opts.ethrexdb_config,
                    true,
                )?;
                validate_external_code_slab_collisions_with_config_opts(
                    &datadir,
                    &opts.authrpc_jwtsecret,
                    opts.ipc_path.as_deref(),
                    &opts.ethrexdb_config,
                    true,
                )?;
            }
        }
        if crate::labs_self_heal::maybe_reset_on_corrupt_open_error_with_identity(
            err,
            datadir_lock.as_ref(),
            auto_reset_on_corrupt,
            requested_backend,
            requested_epoch.as_deref(),
            &expected_identity,
        )? {
            store_result = open_l1_store(genesis.clone(), store_config.clone()).await;
        }
    }
    let mut store = match store_result {
        Ok(store) => store,
        // Written by a newer ethrex. The data is intact and needs no resync; the
        // fix is the binary, not the database. `removedb` is only mentioned as the
        // deliberate way to abandon it.
        Err(StoreError::IncompatibleDBVersion { found, expected }) if found > expected => {
            return Err(eyre::eyre!(
                "The database at {} was written by a newer ethrex (schema v{found}) than this binary supports (schema v{expected}). \
                 Downgrading a database is not supported and it has not been modified. \
                 Start an ethrex build that supports schema v{found} or later and the node will resume without resyncing. \
                 Only if you intend to abandon this database, erase it with `ethrex removedb` and resync from scratch.",
                datadir.display()
            ));
        }
        Err(err @ StoreError::IncompatibleDBVersion { .. })
        | Err(err @ StoreError::NotFoundDBVersion) => {
            return Err(eyre::eyre!(
                "{err}. Please erase your DB by running `ethrex removedb` and restart node to resync. Note that this will take a while."
            ));
        }
        Err(err @ StoreError::MigrationFailed { .. }) => {
            return Err(eyre::eyre!(
                "{err}. The database may be in an inconsistent state. Please erase your DB by running `ethrex removedb` and restart node to resync."
            ));
        }
        Err(error) => {
            #[cfg(feature = "ethrexdb")]
            if !matches!(error, StoreError::IncompatibleChainConfig) {
                crate::verification::blame_snapshot(&datadir, None, &error.to_string());
            }
            return Err(eyre::eyre!("Failed to create Store: {error}"));
        }
    };

    // Validate cross-DB genesis compatibility BEFORE stamping validated metadata or evaluating
    // the crash-loop circuit breaker so a protected genesis mismatch can NEVER poison metadata
    // or trigger automatic database deletion.
    if store.is_inline_merkle_v2() {
        store.verify_v2_genesis_compatibility()?;
    }

    // Stamp validated `(backend, data_epoch, sync_mode, chain_id, genesis_hash)` ONLY AFTER
    // store open + schema + chain-config + cross-DB genesis validation have succeeded. Query the
    // actual stored canonical block-0 hash so `--skip-genesis-validation` records the true DB
    // genesis hash rather than an unverified recomputed one.
    let actual_genesis_hash = store
        .get_canonical_block_hash(0)
        .await?
        .unwrap_or(expected_identity.genesis_hash);
    let validated_identity = crate::labs_self_heal::ExpectedDbIdentity {
        genesis_hash: actual_genesis_hash,
        sync_mode: crate::labs_self_heal::sync_mode_to_record(
            &store,
            &datadir,
            requested_backend,
            expected_identity.sync_mode,
        )
        .await?,
        ..expected_identity
    };
    if let Some(ref lock) = datadir_lock {
        crate::labs_self_heal::stamp_validated_storage_meta(
            lock,
            requested_backend,
            requested_epoch.as_deref(),
            &validated_identity,
        )?;
    }

    let out_of_band_genesis = actual_genesis_hash != expected_identity.genesis_hash;
    // Gate BOTH crash-loop threshold evaluation AND in-flight boot recording on whether this
    // datadir is actually eligible for automatic corruption resets (strictly snap-mode datadirs),
    // so a protected full-sync datadir can never accumulate boot failures or drop a healthy store
    // to attempt a reset that persisted full-mode protection will refuse.
    let corrupt_reset_eligible_for_boot = if auto_reset_on_corrupt && !out_of_band_genesis {
        crate::labs_self_heal::is_corrupt_reset_eligible_for_datadir(
            &datadir,
            validated_identity.sync_mode,
        )?
    } else {
        false
    };

    // Only AFTER store open + schema + chain-config + cross-DB genesis validation succeed,
    // evaluate the crash-loop circuit breaker (so repeated downgrade or wrong-network boots can
    // NEVER increment the counter or wipe the DB).
    if let Some(ref lock) = datadir_lock
        && let Some((prior_failures, threshold)) =
            crate::labs_self_heal::crash_loop_threshold_reached(
                &datadir,
                corrupt_reset_eligible_for_boot,
                max_boot_failures,
            )
    {
        if out_of_band_genesis {
            return Err(eyre::eyre!(
                "Refusing automatic crash-loop database reset for {}: stored canonical genesis hash ({actual_genesis_hash:#x}) differs from configured genesis ({:#x}, --skip-genesis-validation). Reinitializing would destroy an out-of-band chain state.",
                datadir.display(),
                expected_identity.genesis_hash
            ));
        }
        // Pre-bind RPC listeners before executing a destructive crash-loop reset so port/IPC
        // conflicts fail closed without wiping the datadir.
        if prebound_rpc.is_none() {
            prebound_rpc = Some(bind_prebound_rpc().await?);
        }
        // Drop the live `Store` BEFORE probing replacement EthrexDB / CodeSlab configuration so
        // its own external CodeSlab `flock` is released (while `datadir_lock` remains held to
        // serialize concurrent processes), and STILL validate BEFORE deleting any database state!
        drop(store);
        if crate::labs_self_heal::is_ethrexdb_backend(requested_backend)
            && !is_memory_datadir(&datadir)
        {
            ethrex_storage::probe_ethrexdb_io_capabilities_with_config_opts(
                &datadir,
                &opts.ethrexdb_config,
                true,
            )?;
            validate_external_code_slab_collisions_with_config_opts(
                &datadir,
                &opts.authrpc_jwtsecret,
                opts.ipc_path.as_deref(),
                &opts.ethrexdb_config,
                true,
            )?;
        }
        crate::labs_self_heal::execute_crash_loop_reset_with_identity(
            lock,
            requested_backend,
            requested_epoch.as_deref(),
            prior_failures,
            threshold,
            &validated_identity,
        )?;
        store = open_l1_store(genesis, store_config)
            .await
            .map_err(|error| {
                eyre::eyre!("Failed to reopen Store after crash-loop reset: {error}")
            })?;
    }

    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    eyre::ensure!(
        opts.instant_boot.is_none() || store.follower_stop_signal().is_some(),
        "Instant Boot requires the gated page reader"
    );

    // Complete non-DB configuration/resource initialization (`set_sync_block`, `Blockchain::new`,
    // thread-pool & mempool allocation) BEFORE arming `record_in_flight_boot` so invalid test
    // env vars or resource/config panics can never increment the crash-loop counter.
    #[cfg(feature = "sync-test")]
    set_sync_block(&store).await;

    let blockchain = init_blockchain(
        store.clone(),
        BlockchainOptions {
            max_mempool_size: opts.mempool_max_size,
            perf_logs_enabled: true,
            r#type: BlockchainType::L1,
            max_blobs_per_block: opts.max_blobs_per_block,
            precompute_witnesses: opts.precompute_witnesses,
            private_mempool: opts.mempool_private,
            precompile_cache_enabled: !opts.no_precompile_cache,
            min_tip_wei: opts.mempool_min_tip,
            price_bump_percent: opts.mempool_price_bump,
            blob_price_bump_percent: opts.mempool_blob_price_bump,
            max_queued_txs_per_account: opts.mempool_max_queued_txs_per_account,
            bal_parallel_exec_enabled: !opts.no_bal_parallel_exec,
            bal_prefetch_enabled: !opts.no_bal_prefetch,
            bal_parallel_trie_enabled: !opts.no_bal_parallel_trie,
            blob_sampling_enabled: opts.blob_sampling || opts.blob_eager_provider,
            blob_eager_provider: opts.blob_eager_provider,
            max_reorg_depth: opts.max_reorg_depth,
            gap_admit_occupancy_threshold: opts.mempool_gap_admit_occupancy_threshold,
            mempool_prewarm_enabled: true,
        },
    );

    blockchain.warm_up_for_execution();

    // Before the recovery, which can go back to genesis and hide that there were blocks. And before the
    // start counts as one that may fail: trouble with the record is no reason to reset the database.
    if opts.verify_database {
        #[cfg(feature = "ethrexdb")]
        // An Instant Boot follower downloads its state, and has it verified like any other download.
        if !is_memory_datadir(&datadir) && store.follower_stop_signal().is_none() {
            crate::verification::verify_existing(&store, &datadir, had_blocks).await?;
        }
        #[cfg(not(feature = "ethrexdb"))]
        eyre::bail!("--verify-database needs a binary built with the `ethrexdb` feature");
    }

    // As in `init_rpc_api`.
    let effective_syncmode = if opts.dev || store.verification_gate().protects_database() {
        SyncMode::Full
    } else {
        opts.syncmode.clone()
    };

    if effective_syncmode == SyncMode::Witness {
        let chain_config = store.get_chain_config();
        let coordinator = Arc::new(
            ethrex_blockchain::witness_sync::WitnessSyncCoordinator::new(
                chain_config,
                ethrex_blockchain::witness_sync::WitnessSyncConfig::default(),
            ),
        );
        let _ = blockchain.enable_witness_sync(coordinator);
        info!(
            chain_id = chain_config.chain_id,
            "Instant Sync (--syncmode witness) enabled: stateless witness validation + background snap sync"
        );
    }

    // Read the snap-recovery marker UNCONDITIONALLY BEFORE arming `record_in_flight_boot` so an
    // operational DB read error here (in either Full or Snap mode) can never increment the
    // crash-loop counter without protected restoration, and reuse the result during regeneration.
    let snap_recovery_in_progress = store.is_snap_recovery_in_progress()?;

    let should_generate_fkv = effective_syncmode == SyncMode::Full && !snap_recovery_in_progress;

    // Record this validated boot in flight strictly right before genuine DB recovery work
    // (`generate_flatkeyvalue` + `regenerate_head_state`). Never arm crash-loop counting on an
    // out-of-band `--skip-genesis-validation` DB or a protected `full`-sync datadir.
    let auto_reset_on_corrupt_for_boot = corrupt_reset_eligible_for_boot;
    let mut prior_boot_state = crate::labs_self_heal::BootFailureState::default();
    if let Some(ref lock) = datadir_lock {
        prior_boot_state = crate::labs_self_heal::read_boot_failure_state(&datadir);
        crate::labs_self_heal::record_in_flight_boot(
            lock,
            auto_reset_on_corrupt_for_boot,
            max_boot_failures,
        )?;
    }

    if should_generate_fkv && let Err(err) = store.generate_flatkeyvalue() {
        let report: eyre::Report = err.into();
        if let Some(ref lock) = datadir_lock
            && auto_reset_on_corrupt_for_boot
            && crate::labs_self_heal::is_protected_startup_error(&report)
        {
            crate::labs_self_heal::restore_boot_failure_state(lock, &prior_boot_state);
        }
        return Err(report);
    }

    let reconcile_started = std::time::Instant::now();
    if let Err(err) =
        regenerate_head_state_with_recovery_status(&store, &blockchain, snap_recovery_in_progress)
            .await
    {
        // If head regeneration/checkpointing failed with a protected error (cross-DB chain
        // incompatibility, disk full / ENOSPC, read-only FS, permissions, locks, OOM), restore
        // the prior boot-failure counter so transient operational failures never trigger a DB wipe.
        if let Some(ref lock) = datadir_lock
            && auto_reset_on_corrupt_for_boot
            && crate::labs_self_heal::is_protected_startup_error(&err)
        {
            crate::labs_self_heal::restore_boot_failure_state(lock, &prior_boot_state);
        }
        #[cfg(feature = "ethrexdb")]
        crate::verification::blame_snapshot(&datadir, Some(&store), &format!("{err:#}"));
        return Err(err);
    }
    let reconcile_duration_ms = reconcile_started.elapsed().as_millis() as u64;
    let canonical_head = store.get_latest_block_number().unwrap_or(0);
    let durable_head = store
        .inline_merkle_v2_durable_head_block()
        .map(|(n, _, _)| n)
        .unwrap_or(canonical_head);
    let boot_failures = if is_memory_datadir(&datadir) {
        0
    } else {
        crate::labs_self_heal::read_boot_failure_state(&datadir).consecutive_failures
    };
    let effective_backend_label = if is_memory_datadir(&datadir) {
        "memory"
    } else {
        requested_backend
    };
    info!(
        version = %get_client_version_string(),
        storage_backend = effective_backend_label,
        is_default_backend = storage_policy.is_default_backend,
        auto_detected_existing_backend = storage_policy.auto_detected_existing_backend,
        format = if is_memory_datadir(&datadir) {
            "memory"
        } else if store.is_inline_merkle_v2() {
            "ethrexdb-v6"
        } else {
            "legacy"
        },
        data_epoch = ?requested_epoch,
        transition_outcome = ?prepare_outcome,
        canonical_head,
        durable_head,
        lag_blocks = canonical_head.saturating_sub(durable_head),
        reconcile_duration_ms,
        boot_failures,
        auto_reset_on_mismatch,
        auto_reset_on_corrupt,
        "Storage initialized and reconciled"
    );

    // RAII unwind/error guard covering post-recovery configuration, listener binding, JWT, and
    // networking setup: if ANY of those steps returns an error OR panics (e.g. invalid
    // `ETHREX_HTTP_PORT`, P2P/WS port, or JWT permissions), `Drop` restores `prior_boot_state`
    // so operator configuration mistakes can never accumulate toward a destructive DB wipe.
    struct BootConfigGuard<'a> {
        lock: Option<&'a crate::labs_self_heal::DatadirLock>,
        prior: crate::labs_self_heal::BootFailureState,
        armed: bool,
    }
    impl Drop for BootConfigGuard<'_> {
        fn drop(&mut self) {
            if self.armed
                && let Some(lock) = self.lock
            {
                crate::labs_self_heal::restore_boot_failure_state(lock, &self.prior);
            }
        }
    }
    let mut boot_config_guard = BootConfigGuard {
        lock: datadir_lock.as_ref(),
        prior: prior_boot_state,
        armed: auto_reset_on_corrupt_for_boot,
    };

    // Re-warm head storage in case recovery adopted a committed head whose state root was not
    // yet active before `regenerate_head_state_with_recovery_status`.
    blockchain.warm_up_head_storage();

    // Attach and seed Ethrex Streams AFTER startup recovery completes (and before RPC/P2P/dev
    // services accept canonical mutations) so `latest_head` always reflects the reconciled head.
    let stream_hub = opts.stream_enabled.then(|| {
        Arc::new(ethrex_blockchain::streams::StreamHub::new(
            ethrex_blockchain::streams::StreamHubConfig {
                buffer_blocks: opts.stream_buffer_blocks,
                max_subscribers: opts.stream_max_subscribers,
                ..Default::default()
            },
        ))
    });
    if let Some(ref hub) = stream_hub {
        let _ = blockchain.enable_stream_hub(Arc::clone(hub));
    }

    if !is_memory_datadir(&datadir) {
        blockchain.configure_warm_start(datadir.clone());
    }

    let signer = get_signer(&datadir);

    let (local_p2p_node, network_config) =
        get_local_p2p_node_with_endpoints(&opts, &signer, p2p_bind_addr, p2p_external_addr);

    let local_node_record = get_local_node_record(&datadir, &local_p2p_node, &signer)?;

    // Build the shared live identity Arc once; threaded into RPC, discovery, and shutdown.
    let shared_local_node: SharedLocalNode = SharedLocalNode::new(LocalNode {
        node: local_p2p_node.clone(),
        record: local_node_record,
    });

    let peer_table =
        PeerTableServer::spawn(local_p2p_node.node_id(), opts.target_peers, store.clone());

    // TODO: Check every module starts properly.
    let tracker = TaskTracker::new();

    let cancel_token = tokio_util::sync::CancellationToken::new();
    if let Some(stop) = store.follower_stop_signal() {
        let shutdown = cancel_token.clone();
        spawn_fatal(
            &tracker,
            cancel_token.clone(),
            "Instant Boot follower",
            async move {
                tokio::select! {
                    _ = stop.notified() => Err("validation failed on unverified state"),
                    _ = shutdown.cancelled() => Ok(()),
                }
            },
        );
    }

    #[cfg(feature = "ethrexdb")]
    if !is_memory_datadir(&datadir) {
        let check = crate::verification::run(store.clone(), cancel_token.clone());
        spawn_fatal(
            &tracker,
            cancel_token.clone(),
            "Verification of the database",
            check,
        );
    }

    let p2p_context = P2PContext::new(
        local_p2p_node.clone(),
        network_config,
        tracker.clone(),
        signer,
        peer_table.clone(),
        store.clone(),
        blockchain.clone(),
        get_client_version_string(),
        None,
        opts.tx_broadcasting_time_interval,
        opts.lookup_interval,
    )
    .expect("P2P context could not be created");

    let initiator = RLPxInitiator::spawn(p2p_context.clone());

    let peer_handler = PeerHandler::new(peer_table.clone(), initiator);

    // Subscribe to canonical FCU commits BEFORE starting RPC/networking so an early committed FCU
    // can never be swallowed into `initial_epoch` before the health monitor spawns.
    let mut canonical_rx = store.canonical_commit_changes();
    let initial_commit_epoch = *canonical_rx.borrow();

    // Deferred normal-restart RPC/IPC listener bind: enters `TCP_LISTEN` only AFTER storage open,
    // `.lidx`/`.sflt` sidecars, execution warmup, head recovery, and P2P context creation finish,
    // while still running full actual-port (`:0`-safe) RPC/P2P conflict validation, P2P TCP
    // probing while RPC listeners are held, and post-IPC identity-file re-validation.
    if prebound_rpc.is_none() {
        prebound_rpc = Some(bind_prebound_rpc().await?);
    }

    // The engine API of the early start is closed now, so nothing is added any more.
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    let sync_target = match early.into_inner() {
        Some(early) => {
            let head = early.hand_over(&store).await?;
            forget_held_blocks_later(&store, &tracker, cancel_token.clone());
            head
        }
        None => None,
    };
    #[cfg(not(all(feature = "ethrexdb", target_os = "linux")))]
    let sync_target = None;

    // Track Auth-RPC shutdown completion independently of public HTTP/WS servers so
    // `server_shutdown` waits for Auth-RPC connection/classifier drain without being
    // delayed by a stalled public HTTP client before flushing the database.
    let (authrpc_done, bound_authrpc_addr) = init_rpc_api_with_prebound(
        &opts,
        &datadir,
        peer_handler.clone(),
        shared_local_node.clone(),
        store.clone(),
        blockchain.clone(),
        cancel_token.clone(),
        tracker.clone(),
        log_filter_handler,
        prebound_rpc,
        sync_target,
    )
    .await?;

    if let (Some(hub), Some(stream_listener)) = (stream_hub, prebound_stream) {
        let bound_stream = ethrex_rpc::streams::BoundStreamServer::from_listener(
            stream_listener,
            store.get_chain_config().chain_id,
            store.clone(),
            hub,
            cancel_token.clone(),
        );
        tracker.spawn(async move {
            if let Err(err) = bound_stream.serve().await {
                error!(error = %err, "Ethrex Streams server exited with error");
            }
        });
    }

    if opts.metrics_enabled {
        init_metrics(&opts, &network, tracker.clone());
        spawn_history_metrics_collector(store.clone(), &tracker, cancel_token.clone());
        spawn_datadir_size_collector(datadir.clone(), &tracker, cancel_token.clone());
    }

    if opts.dev {
        #[cfg(feature = "dev")]
        init_dev_network_with_authrpc_addr(
            &opts,
            bound_authrpc_addr,
            &store,
            tracker.clone(),
            cancel_token.clone(),
        )
        .await;
    } else if !opts.p2p_disabled {
        init_network(
            &opts,
            &network,
            &datadir,
            peer_handler.clone(),
            tracker.clone(),
            blockchain.clone(),
            p2p_context.clone(),
            shared_local_node.clone(),
        )
        .await?;
    } else {
        info!("P2P is disabled");
    }

    // All startup configuration, listeners, JWT, and networking succeeded; disarm the config
    // rollback guard so only runtime crashes before healthy steady-state count toward recovery.
    boot_config_guard.armed = false;
    drop(boot_config_guard);

    // Clear the boot-failure crash-loop counter once the node stays healthy for 60s OR completes
    // a real canonical FCU commit (strictly observing committed canonical epoch advancement
    // captured before RPC/P2P startup, never sync-request or diagnostic notifications).
    if !is_memory_datadir(&datadir) && counts_boot_failures {
        let health_datadir = datadir.clone();
        let health_cancel = cancel_token.clone();
        tracker.spawn(async move {
            if *canonical_rx.borrow() > initial_commit_epoch {
                crate::labs_self_heal::clear_boot_failures(&health_datadir);
                return;
            }
            let sleep_60s = tokio::time::sleep(std::time::Duration::from_secs(60));
            tokio::pin!(sleep_60s);
            loop {
                tokio::select! {
                    _ = health_cancel.cancelled() => break,
                    _ = &mut sleep_60s => {
                        crate::labs_self_heal::clear_boot_failures(&health_datadir);
                        break;
                    }
                    res = canonical_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        if *canonical_rx.borrow() > initial_commit_epoch {
                            crate::labs_self_heal::clear_boot_failures(&health_datadir);
                            break;
                        }
                    }
                }
            }
        });
    }

    Ok((
        datadir.clone(),
        datadir_lock,
        cancel_token,
        authrpc_done,
        peer_handler.peer_table,
        shared_local_node,
        store,
        blockchain,
        p2p_context,
        effective_backend_label,
    ))
}

/// Blocks that were fetched before the start take memory until the node has executed them, or for an hour if it
/// does not get there.
#[cfg(all(feature = "ethrexdb", target_os = "linux"))]
fn forget_held_blocks_later(store: &Store, tracker: &TaskTracker, cancel_token: CancellationToken) {
    let Some(last) = store.last_held_block() else {
        return;
    };
    let store = store.clone();
    tracker.spawn(async move {
        for _ in 0..360 {
            tokio::select! {
                _ = cancel_token.cancelled() => return,
                _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
            }
            if store
                .get_latest_block_number()
                .is_ok_and(|head| head >= last)
            {
                break;
            }
        }
        store.release_held_blocks();
    });
}

/// Strictly read-only subset of `validate_existing_identity_files` + `--ipcpath` reserved-artifact
/// Read-only validation that `--stream.socket` and its sibling `.<name>.lock` file do not collide
/// with reserved datadir artifacts, `--authrpc.jwtsecret`, or `--ipcpath`. Shared between node
/// startup preflight and `ethrex doctor`.
pub(crate) fn validate_stream_socket_paths_readonly(
    datadir: &Path,
    jwt_secret_path: &str,
    ipc_path: Option<&Path>,
    stream_socket: &Path,
) -> eyre::Result<()> {
    let lock_path = ethrex_rpc::streams::stream_socket_lock_path(stream_socket);
    let jwt_path = Path::new(jwt_secret_path);
    let collides = |a: &Path, b: &Path| {
        normalize_path_preserving_leaf(a) == normalize_path_preserving_leaf(b)
            || normalize_path_for_collision_check(a) == normalize_path_for_collision_check(b)
    };

    if !is_memory_datadir(datadir) {
        reject_datadir_artifact_collision("--stream.socket", stream_socket, datadir, false)?;
        if let Some(ref lock_p) = lock_path {
            reject_datadir_artifact_collision("--stream.socket lockfile", lock_p, datadir, false)?;
        }
    }
    if collides(stream_socket, jwt_path) {
        eyre::bail!(
            "`--stream.socket` ({}) must not collide with `--authrpc.jwtsecret` ({jwt_secret_path})",
            stream_socket.display()
        );
    }
    if let Some(ref lock_p) = lock_path
        && collides(lock_p, jwt_path)
    {
        eyre::bail!(
            "`--stream.socket` lockfile ({}) must not collide with `--authrpc.jwtsecret` ({jwt_secret_path})",
            lock_p.display()
        );
    }
    if let Some(ipc_path) = ipc_path {
        if collides(stream_socket, ipc_path) {
            eyre::bail!(
                "`--stream.socket` ({}) must not collide with `--ipcpath` ({})",
                stream_socket.display(),
                ipc_path.display()
            );
        }
        if let Some(ref lock_p) = lock_path
            && collides(lock_p, ipc_path)
        {
            eyre::bail!(
                "`--stream.socket` lockfile ({}) must not collide with `--ipcpath` ({})",
                lock_p.display(),
                ipc_path.display()
            );
        }
    }
    Ok(())
}

/// collision checks for `ethrex doctor` (never creates files or probes directory writability via
/// temp files).
pub(crate) fn validate_reserved_identity_and_ipc_paths_readonly(
    datadir: &Path,
    jwt_secret_path: &str,
    ipc_path: Option<&Path>,
) -> eyre::Result<()> {
    if is_directory_form_path_str(jwt_secret_path) {
        eyre::bail!(
            "Invalid --authrpc.jwtsecret '{jwt_secret_path}': must specify a file path, not a directory"
        );
    }
    if !is_memory_datadir(datadir) {
        let key_path = datadir.join("node.key");
        let norm_key = normalize_path_for_collision_check(&key_path);
        let norm_jwt = normalize_path_for_collision_check(Path::new(jwt_secret_path));
        if norm_key == norm_jwt {
            eyre::bail!(
                "--authrpc.jwtsecret ({jwt_secret_path}) cannot point to the node identity key path {}",
                key_path.display()
            );
        }
        reject_datadir_artifact_collision(
            "--authrpc.jwtsecret",
            Path::new(jwt_secret_path),
            datadir,
            true,
        )?;
        if let Some(ipc) = ipc_path {
            reject_datadir_artifact_collision("--ipcpath", ipc, datadir, false)?;
        }
        match fs::symlink_metadata(&key_path) {
            Ok(sym_meta) if sym_meta.file_type().is_symlink() => {
                let first_hop = fs::read_link(&key_path).map_err(|e| {
                    eyre::eyre!(
                        "Failed to read node identity key symlink {}: {e}",
                        key_path.display()
                    )
                })?;
                let hop_path = if first_hop.is_absolute() {
                    first_hop
                } else {
                    datadir.join(first_hop)
                };
                reject_datadir_artifact_collision("node.key symlink", &hop_path, datadir, false)?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eyre::bail!(
                    "Failed to inspect node identity key path {}: {e}",
                    key_path.display()
                );
            }
        }
        match fs::read(&key_path) {
            Ok(bytes) => {
                SecretKey::from_slice(&bytes).map_err(|e| {
                    eyre::eyre!(
                        "Invalid existing node identity key at {}: {e}",
                        key_path.display()
                    )
                })?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(&key_path).is_ok() {
                    eyre::bail!(
                        "Existing node identity key path {} is a dangling symlink",
                        key_path.display()
                    );
                }
            }
            Err(err) => {
                eyre::bail!(
                    "Failed to read existing node identity key at {}: {err}",
                    key_path.display()
                );
            }
        }
    }
    match fs::read_to_string(jwt_secret_path) {
        Ok(contents) => {
            let trimmed = contents
                .strip_prefix("0x")
                .unwrap_or(&contents)
                .trim_end_matches('\n');
            let secret = hex::decode(trimmed).map_err(|e| {
                eyre::eyre!("Invalid hex in existing JWT secret file {jwt_secret_path}: {e}")
            })?;
            if secret.len() != crate::decode::JWT_SECRET_LEN {
                eyre::bail!(
                    "Invalid existing JWT secret file {jwt_secret_path}: must be {} bytes ({} hex characters), got {} bytes",
                    crate::decode::JWT_SECRET_LEN,
                    crate::decode::JWT_SECRET_LEN * 2,
                    secret.len()
                );
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if fs::symlink_metadata(jwt_secret_path).is_ok() {
                eyre::bail!(
                    "Existing JWT secret file path {jwt_secret_path} is a dangling symlink"
                );
            }
        }
        Err(err) => {
            eyre::bail!("Failed to read existing JWT secret file {jwt_secret_path}: {err}");
        }
    }
    Ok(())
}

/// Pure in-memory validation of L1 RPC, WebSocket, and P2P listener/NAT options shared with
/// `ethrex doctor` (never binds sockets or touches the filesystem).
pub(crate) fn validate_l1_network_addrs(opts: &Options) -> eyre::Result<()> {
    let http_socket = parse_socket_addr(&opts.http_addr, &opts.http_port)?;
    let authrpc_socket = parse_socket_addr(&opts.authrpc_addr, &opts.authrpc_port)?;
    let ws_socket = if opts.ws_enabled {
        let ws_addr = opts.ws_addr.as_deref().unwrap_or(&opts.http_addr);
        let ws_port = opts.ws_port.as_deref().unwrap_or(&opts.http_port);
        Some(parse_socket_addr(ws_addr, ws_port)?)
    } else {
        None
    };
    validate_rpc_addrs(http_socket, Some(authrpc_socket), ws_socket)?;
    validate_dual_stack_rpc_conflicts(http_socket, authrpc_socket, ws_socket)?;
    let p2p_port: u16 = opts
        .p2p_port
        .parse()
        .map_err(|e| eyre::eyre!("Invalid --p2p.port '{}': {e}", opts.p2p_port))?;
    let _discovery_port: u16 = opts
        .discovery_port
        .parse()
        .map_err(|e| eyre::eyre!("Invalid --discovery.port '{}': {e}", opts.discovery_port))?;
    let parsed_p2p_ip = if let Some(ref addr) = opts.p2p_addr {
        Some(
            addr.parse::<IpAddr>()
                .map_err(|e| eyre::eyre!("Invalid --p2p.addr '{addr}': {e}"))?,
        )
    } else {
        None
    };
    let parsed_nat_ip = if let Some(ref extip) = opts.nat_extip {
        Some(
            extip
                .parse::<IpAddr>()
                .map_err(|e| eyre::eyre!("Invalid --nat.extip '{extip}': {e}"))?,
        )
    } else {
        None
    };
    if let (Some(p2p_ip), Some(nat_ip)) = (parsed_p2p_ip, parsed_nat_ip)
        && p2p_ip.is_ipv4() != nat_ip.is_ipv4()
    {
        return Err(eyre::eyre!(
            "Address family mismatch between --p2p.addr ({p2p_ip}) and --nat.extip ({nat_ip})"
        ));
    }
    if !opts.dev && !opts.p2p_disabled {
        let local_v4 = local_ip().ok();
        let local_v6 = local_ipv6().ok();
        if opts.p2p_addr.is_some()
            || opts.nat_extip.is_some()
            || local_v4.is_some()
            || local_v6.is_some()
        {
            let (p2p_bind_addr, _) = resolve_p2p_endpoints(
                opts.p2p_addr.as_deref(),
                opts.nat_extip.as_deref(),
                local_v4,
                local_v6,
            );
            validate_rpc_and_p2p_tcp_conflicts(
                http_socket,
                authrpc_socket,
                ws_socket,
                Some(SocketAddr::new(p2p_bind_addr, p2p_port)),
            )?;
        }
    }
    Ok(())
}

/// Shared pre-lock classification used by both `ethrex doctor` and startup migration so their
/// marker, symlink, `MigratingDbState`, network-subdirectory, and `--no-migrate` decisions stay
/// 100% identical.
///
/// Returns `Ok(true)` when `base_datadir` is an eligible unsuffixed legacy database that should
/// proceed to ChainConfig verification and migration into `network_datadir`, `Ok(false)` when
/// migration does not apply (already migrated, interrupted transition at destination ready for
/// normal transition recovery, empty, other network subdir present, or `no_migrate`), and `Err`
/// on interrupted migration markers, symlinks, malformed/incompatible schema, mixed layouts,
/// incomplete metadata-only databases, or ambiguous empty/incomplete destination directories.
pub(crate) fn assess_legacy_datadir_migration_prelock(
    base_datadir: &Path,
    network_datadir: &Path,
    no_migrate: bool,
) -> Result<bool, StoreError> {
    use ethrex_storage::MigratingDbState;

    refuse_half_a_database(base_datadir)?;
    refuse_half_a_database(network_datadir)?;
    if base_datadir == network_datadir {
        return Ok(false);
    }
    let Some(network_dir_name) = network_datadir.file_name().and_then(|n| n.to_str()) else {
        return Err(StoreError::Custom(format!(
            "invalid non-UTF-8 network datadir name {}",
            network_datadir.display()
        )));
    };
    let dest_exists =
        ethrex_storage::verify_datadir_child_no_symlink(base_datadir, network_dir_name)?;
    if dest_exists {
        if ethrex_storage::inspect_datadir_layout(network_datadir)?.has_rocksdb_files {
            return Err(StoreError::Custom(
                "legacy RocksDB datadir is unsupported, use a fresh datadir".into(),
            ));
        }
        match ethrex_storage::inspect_migrating_db_state(network_datadir)? {
            MigratingDbState::ValidDb | MigratingDbState::InterruptedTransition => {
                // Destination either already holds a valid DB or has an active transition marker
                // that normal startup's transition recovery owns.
                return Ok(false);
            }
            MigratingDbState::Empty | MigratingDbState::IncompleteDestination => {}
        }
    }
    if no_migrate {
        return Ok(false);
    }
    for entry in std::fs::read_dir(base_datadir).map_err(|e| {
        StoreError::Custom(format!(
            "failed to enumerate {} during migration check: {e}",
            base_datadir.display()
        ))
    })? {
        let entry = entry.map_err(|e| {
            StoreError::Custom(format!(
                "failed to read entry in {} during migration check: {e}",
                base_datadir.display()
            ))
        })?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if is_network_datadir_suffix_name(&name) {
            let ft = entry.file_type().map_err(|e| {
                StoreError::Custom(format!(
                    "failed to stat {}/{name} during migration check: {e}",
                    base_datadir.display()
                ))
            })?;
            if ft.is_symlink() {
                return Err(StoreError::Custom(format!(
                    "refusing datadir migration: network subdirectory {}/{name} is a symlink",
                    base_datadir.display()
                )));
            }
            if ft.is_dir() && entry.path() != network_datadir {
                return Ok(false);
            }
        }
    }
    if ethrex_storage::inspect_datadir_layout(base_datadir)?.has_rocksdb_files {
        return Err(StoreError::Custom(
            "legacy RocksDB migration source is unsupported, use a fresh datadir".into(),
        ));
    }
    match ethrex_storage::inspect_migrating_db_state(base_datadir)? {
        MigratingDbState::Empty => return Ok(false),
        MigratingDbState::InterruptedTransition => {
            return Err(StoreError::Custom(format!(
                "legacy base datadir {} has an interrupted transition marker (.ethrex_transition_in_progress); resolve it before migrating to {}",
                base_datadir.display(),
                network_datadir.display()
            )));
        }
        MigratingDbState::IncompleteDestination => {
            return Err(StoreError::Custom(format!(
                "legacy base datadir {} contains metadata.json without initialized database files; remove the incomplete metadata or restore database files before restarting",
                base_datadir.display()
            )));
        }
        MigratingDbState::ValidDb => {}
    }
    if dest_exists {
        return Err(StoreError::Custom(format!(
            "ambiguous empty or incomplete migration destination {} exists alongside legacy database in {}; remove the empty/incomplete destination or finish migrating manually before restarting",
            network_datadir.display(),
            base_datadir.display()
        )));
    }
    Ok(true)
}

/// Strictly read-only, fallible migration assessment shared between startup and `ethrex doctor`.
///
/// Mirrors [`migrate_datadir_if_needed_with_chain_id`] without acquiring locks or writing files:
/// - Propagates interrupted `.ethrex_migration_in_progress` markers, symlinked base/target dirs,
///   unreadable/malformed/incompatible schema metadata, mixed layouts, incomplete metadata-only
///   bases, and ambiguous empty/incomplete network destinations as `Err`.
/// - Recognizes both static `Network::all_datadir_suffixes()` and dynamic `chain-<digits>` dirs.
/// - Returns `Ok(true)` when startup would migrate `base_datadir` into `network_datadir`.
pub(crate) fn assess_legacy_datadir_migration_readonly(
    base_datadir: &Path,
    network_datadir: &Path,
    expected_chain_id: Option<u64>,
    no_migrate: bool,
) -> Result<bool, StoreError> {
    if !assess_legacy_datadir_migration_prelock(base_datadir, network_datadir, no_migrate)? {
        return Ok(false);
    }
    let Some(expected_cid) = expected_chain_id else {
        return Ok(false);
    };
    let db_cid = ethrex_storage::try_read_chain_id_from_db(base_datadir)?.ok_or_else(|| {
        StoreError::Custom(format!(
            "found a database at {} with valid store metadata but missing ChainConfig; refusing to silently skip migration and initialize a fresh database at {}",
            base_datadir.display(),
            network_datadir.display()
        ))
    })?;
    Ok(db_cid == expected_cid)
}

/// Migrates data from a pre-suffix datadir layout to the new network-specific
/// subdirectory. Migration happens automatically unless `--no-migrate` is set.
///
/// Migration is performed when ALL of the following hold:
/// - `base_datadir != network_datadir` (a suffix was applied)
/// - The network-specific dir does not already contain a valid DB
/// - The base dir contains a valid DB with a matching chain ID
/// - No other network subdirectories exist in the base dir
/// - `no_migrate` is `false`
pub fn migrate_datadir_if_needed(
    base_datadir: &Path,
    network_datadir: &Path,
    network: &Network,
    no_migrate: bool,
) {
    let expected_chain_id = match network.get_genesis() {
        Ok(genesis) => genesis.config.chain_id,
        Err(_) => return,
    };
    if let Err(err) = migrate_datadir_if_needed_with_chain_id(
        base_datadir,
        network_datadir,
        network,
        expected_chain_id,
        no_migrate,
    ) {
        warn!("Skipping datadir migration from {base_datadir:?} to {network_datadir:?}: {err}");
    }
}

pub(crate) const MIGRATION_MARKER_FILENAME: &str = ".ethrex_migration_in_progress";

/// Files that belong to a database, such as the request for its verification, can still be in the other
/// directory if its migration was interrupted. So neither half is used.
fn refuse_half_a_database(datadir: &Path) -> Result<(), StoreError> {
    let marker = interrupted_migration(datadir).map_err(|err| {
        StoreError::Custom(format!(
            "failed to look for the marker of a migration of {}: {err}",
            datadir.display()
        ))
    })?;
    match marker {
        Some(marker) => Err(StoreError::Custom(format!(
            "interrupted datadir migration marker {} exists; resolve it or finish moving the database files next to it into the directory that it names before restarting",
            marker.display()
        ))),
        None => Ok(()),
    }
}

/// An L2 does not do the checks that a downloaded state needs, or that `--verify-database` asks for. So it
/// leaves such a database alone until an L1 node has done them.
pub(crate) fn refuse_database_under_verification(datadir: &Path) -> Result<(), StoreError> {
    if ethrex_storage::verification::Verification::is_unverified(datadir)? {
        return Err(StoreError::Custom(format!(
            "the database in {} is not verified yet, or failed that. An L2 neither uses nor deletes it. `ethrex removedb` deletes it",
            datadir.display()
        )));
    }
    refuse_half_a_database(datadir)
}

/// The marker of an interrupted migration out of this datadir, or into it from the directory above.
pub(crate) fn interrupted_migration(datadir: &Path) -> std::io::Result<Option<PathBuf>> {
    let own = datadir.join(MIGRATION_MARKER_FILENAME);
    if own.try_exists()? {
        return Ok(Some(own));
    }
    // A relative path need not name the directory above. One that does not exist yet has one too.
    let datadir = datadir
        .canonicalize()
        .or_else(|_| std::path::absolute(datadir))?;
    let Some(above) = datadir.parent() else {
        return Ok(None);
    };
    let marker = above.join(MIGRATION_MARKER_FILENAME);
    Ok(marker.try_exists()?.then_some(marker))
}

fn is_network_datadir_suffix_name(name: &str) -> bool {
    Network::all_datadir_suffixes().contains(&name)
        || name
            .strip_prefix("chain-")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// Variant of [`migrate_datadir_if_needed`] that uses the already-validated `expected_chain_id`
/// from the single upfront genesis parse, eliminating independent re-reads of custom genesis files.
///
/// Acquires the native `<base_datadir>/LOCK` guard BEFORE authorizing or moving files,
/// locks the fresh non-symlinked destination directory, journals migration progress durably with
/// `.ethrex_migration_in_progress`, and propagates inspection, enumeration, symlink, and rollback
/// failures so an interrupted or damaged migration can NEVER silently initialize a fresh database.
pub fn migrate_datadir_if_needed_with_chain_id(
    base_datadir: &Path,
    network_datadir: &Path,
    network: &Network,
    expected_chain_id: u64,
    no_migrate: bool,
) -> Result<(), StoreError> {
    // Run the shared pre-lock decision engine (marker, symlink, MigratingDbState, other network
    // subdirs, `--no-migrate`) before acquiring any native lock.
    if !assess_legacy_datadir_migration_prelock(base_datadir, network_datadir, no_migrate)? {
        if no_migrate && base_datadir != network_datadir {
            info!(
                "Skipping legacy datadir migration from {base_datadir:?} to {network_datadir:?} (--no-migrate or destination already initialized)."
            );
        }
        return Ok(());
    }

    let migration_marker = base_datadir.join(MIGRATION_MARKER_FILENAME);
    let network_dir_name = network_datadir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "invalid non-UTF-8 network datadir name {}",
                network_datadir.display()
            ))
        })?
        .to_string();

    // Acquire exclusive native `<base_datadir>/LOCK` ownership BEFORE reading identity or moving
    // any files, and retain it across enumeration, renames, and rollback so an older running node
    // holding only `LOCK` can never have its database moved out from underneath it.
    let native_lock = ethrex_storage::acquire_history_lock_guard(base_datadir)?;

    // Verify chain IDs match under the held native lock, propagating mixed-layout and read errors
    // instead of collapsing them into `None`.
    let db_chain_id = match ethrex_storage::try_read_chain_id_from_db(base_datadir)? {
        Some(cid) => cid,
        None => {
            return Err(StoreError::Custom(format!(
                "found a database at {} with valid store metadata but missing ChainConfig; refusing to silently skip migration and initialize a fresh database at {}",
                base_datadir.display(),
                network_datadir.display()
            )));
        }
    };
    if db_chain_id != expected_chain_id {
        warn!(
            "Existing database at {base_datadir:?} has chain ID {db_chain_id}, \
             expected {expected_chain_id} for {network}. Skipping migration."
        );
        return Ok(());
    }

    // Durably publish `.ethrex_migration_in_progress` BEFORE creating `network_datadir` so even a
    // crash or failure immediately after `create_dir` can NEVER leave an unjournaled empty
    // network directory that silently suppresses migration retry on next startup!
    info!("Migrating existing database from {base_datadir:?} to {network_datadir:?}.");
    {
        use std::io::Write as _;
        let mut marker_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&migration_marker)
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed to create migration marker {}: {e}",
                    migration_marker.display()
                ))
            })?;
        marker_file
            .write_all(format!("target={network_dir_name}\n").as_bytes())
            .and_then(|()| marker_file.sync_all())
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed to sync migration marker {}: {e}",
                    migration_marker.display()
                ))
            })?;
    }
    native_lock.fsync_datadir()?;

    let remove_migration_marker_durable = || -> Result<(), StoreError> {
        std::fs::remove_file(&migration_marker).map_err(|e| {
            StoreError::Custom(format!(
                "failed removing migration marker {} (marker still present): {e}",
                migration_marker.display()
            ))
        })?;
        native_lock.fsync_datadir().map_err(|e| {
            StoreError::Custom(format!(
                "migration marker {} was unlinked but base datadir fsync failed: {e}",
                migration_marker.display()
            ))
        })?;
        Ok(())
    };

    // Create fresh destination exclusively and lock it; NEVER unlink any lock file we do not own,
    // NEVER swallow cleanup/fsync errors, and ALWAYS report actual journal state honestly!
    if let Err(e) = std::fs::create_dir(network_datadir) {
        return match remove_migration_marker_durable() {
            Ok(()) => Err(StoreError::Custom(format!(
                "failed to create fresh migration destination {}: {e} (migration marker cleaned up)",
                network_datadir.display()
            ))),
            Err(cleanup_err) => Err(StoreError::Custom(format!(
                "failed to create fresh migration destination {}: {e}; additionally {cleanup_err}",
                network_datadir.display()
            ))),
        };
    }
    let dest_datadir_lock = match crate::labs_self_heal::DatadirLock::try_acquire(network_datadir) {
        Ok(l) => l,
        Err(e) => {
            // We own NO lock files inside `network_datadir` — NEVER unlink `LOCK` or
            // `.ethrex_datadir.lock`! Attempt only empty-directory removal + journal cleanup.
            let cleanup_res: Result<(), StoreError> = (|| {
                std::fs::remove_dir(network_datadir).map_err(|re| {
                    StoreError::Custom(format!(
                        "failed removing empty migration destination {} (migration marker {} retained): {re}",
                        network_datadir.display(),
                        migration_marker.display()
                    ))
                })?;
                native_lock.fsync_datadir().map_err(|fe| {
                    StoreError::Custom(format!(
                        "failed fsyncing base datadir after removing empty destination (migration marker {} retained): {fe}",
                        migration_marker.display()
                    ))
                })?;
                remove_migration_marker_durable()
            })();
            return match cleanup_res {
                Ok(()) => Err(StoreError::Custom(format!(
                    "failed locking fresh migration destination {}: {e} (empty destination and migration marker cleaned up)",
                    network_datadir.display()
                ))),
                Err(cleanup_err) => Err(StoreError::Custom(format!(
                    "failed locking fresh migration destination {}: {e}; rollback cleanup incomplete ({cleanup_err})",
                    network_datadir.display()
                ))),
            };
        }
    };
    let dest_native_lock = match ethrex_storage::acquire_history_lock_guard(network_datadir) {
        Ok(l) => l,
        Err(e) => {
            // We do NOT own `<network_datadir>/LOCK`, so refuse to unlink any lock files inside
            // `network_datadir` and fail closed retaining the migration journal for operator
            // inspection.
            drop(dest_datadir_lock);
            return Err(StoreError::Custom(format!(
                "failed acquiring native LOCK in migration destination {}: {e}; refusing to unlink unowned locks; {} retained",
                network_datadir.display(),
                migration_marker.display()
            )));
        }
    };

    // Helper when we hold BOTH `dest_native_lock` AND `dest_datadir_lock`: unlink ONLY our owned
    // lock files (verifying exact `(dev, ino)` of both `LOCK` and `.ethrex_datadir.lock` on Unix)
    // via the pinned destination descriptor, remove the verified empty destination via
    // `native_lock`'s pinned parent descriptor, fsync, and clear the migration marker.
    let cleanup_owned_dest_and_clear_marker = |dest_native: ethrex_storage::HistoryLockGuard,
                                               dest_datadir: crate::labs_self_heal::DatadirLock|
     -> Result<(), StoreError> {
        #[cfg(unix)]
        {
            dest_native.unlink_owned_locks_and_rmdir_from_parent(
                &native_lock,
                &network_dir_name,
                Some((
                    crate::labs_self_heal::DATADIR_LOCK_FILENAME,
                    Some(dest_datadir.lock_file()),
                )),
            )?;
            drop(dest_datadir);
        }
        #[cfg(not(unix))]
        {
            drop(dest_datadir);
            dest_native.unlink_owned_locks_and_rmdir_from_parent(
                &native_lock,
                &network_dir_name,
                Some((crate::labs_self_heal::DATADIR_LOCK_FILENAME, None)),
            )?;
        }
        remove_migration_marker_durable()
    };

    // Collect entries to move, propagating ALL enumeration and destination stat errors.
    let mut moves: Vec<(std::ffi::OsString, PathBuf, PathBuf)> = Vec::new();
    let collect_res: Result<(), StoreError> = (|| {
        for entry in std::fs::read_dir(base_datadir).map_err(|e| {
            StoreError::Custom(format!(
                "failed to read {} during migration: {e}",
                base_datadir.display()
            ))
        })? {
            let entry = entry.map_err(|e| {
                StoreError::Custom(format!(
                    "failed to enumerate entry in {} during migration: {e}",
                    base_datadir.display()
                ))
            })?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == network_dir_name
                || name_str == crate::labs_self_heal::DATADIR_LOCK_FILENAME
                || name_str == "LOCK"
                || name_str == MIGRATION_MARKER_FILENAME
            {
                continue;
            }
            let dest = network_datadir.join(&name);
            match std::fs::symlink_metadata(&dest) {
                Ok(_) => {
                    return Err(StoreError::Custom(format!(
                        "migration destination {} already exists; aborting with source {} untouched",
                        dest.display(),
                        entry.path().display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed statting migration destination {}: {e}",
                        dest.display()
                    )));
                }
            }
            moves.push((name, entry.path(), dest));
        }
        Ok(())
    })();
    if let Err(e) = collect_res {
        return match cleanup_owned_dest_and_clear_marker(dest_native_lock, dest_datadir_lock) {
            Ok(()) => Err(StoreError::Custom(format!(
                "{e} (empty destination and migration marker cleaned up)"
            ))),
            Err(cleanup_err) => Err(StoreError::Custom(format!(
                "{e}; additionally rollback cleanup failed ({cleanup_err})"
            ))),
        };
    }

    // Perform pinned-descriptor no-replace moves in BOTH forward AND rollback directions,
    // propagating ALL fsync errors and retaining the journal whenever durability is uncertain!
    let mut moved_indices: Vec<usize> = Vec::with_capacity(moves.len());
    for (idx, (name, src, dest)) in moves.iter().enumerate() {
        if let Err(e) = native_lock.rename_entry_to_locked_dest(&dest_native_lock, name.as_os_str())
        {
            warn!("Failed to move {src:?} to {dest:?}: {e}. Rolling back.");
            let mut rollback_errors = Vec::new();
            for &moved_idx in moved_indices.iter().rev() {
                let (orig_name, orig_src, orig_dest) = &moves[moved_idx];
                if let Err(re) = dest_native_lock
                    .rename_entry_to_locked_dest(&native_lock, orig_name.as_os_str())
                {
                    rollback_errors.push(format!(
                        "{} -> {}: {re}",
                        orig_dest.display(),
                        orig_src.display()
                    ));
                }
            }
            let rollback_sync_err = native_lock.fsync_datadir().err();
            let dest_sync_err = dest_native_lock.fsync_datadir().err();
            if rollback_errors.is_empty() && rollback_sync_err.is_none() && dest_sync_err.is_none()
            {
                return match cleanup_owned_dest_and_clear_marker(
                    dest_native_lock,
                    dest_datadir_lock,
                ) {
                    Ok(()) => Err(StoreError::Custom(format!(
                        "datadir migration from {} to {} failed moving {}: {e} (rolled back cleanly and migration marker removed)",
                        base_datadir.display(),
                        network_datadir.display(),
                        src.display()
                    ))),
                    Err(cleanup_err) => Err(StoreError::Custom(format!(
                        "datadir migration from {} to {} failed moving {}: {e}; files rolled back but cleanup failed ({cleanup_err})",
                        base_datadir.display(),
                        network_datadir.display(),
                        src.display()
                    ))),
                };
            } else {
                drop(dest_native_lock);
                drop(dest_datadir_lock);
                return Err(StoreError::Custom(format!(
                    "datadir migration from {} to {} failed ({e}) AND rollback/sync durability was incomplete (rollback_errors={rollback_errors:?}, base_sync={rollback_sync_err:?}, dest_sync={dest_sync_err:?}); {} retained",
                    base_datadir.display(),
                    network_datadir.display(),
                    migration_marker.display()
                )));
            }
        }
        moved_indices.push(idx);
    }

    // All moves succeeded — durably fsync destination and base directories BEFORE removing the
    // migration marker, propagating every fsync error so the journal is retained on uncertainty.
    dest_native_lock.fsync_datadir()?;
    native_lock.fsync_datadir()?;
    drop(dest_native_lock);
    drop(dest_datadir_lock);
    remove_migration_marker_durable()?;
    info!("Database migrated to {network_datadir:?}.");
    Ok(())
}

/// Re-apply blocks from the last on-disk state root up to the head block,
/// rebuilding the in-memory trie diff-layers lost across a restart.
pub async fn regenerate_head_state(
    store: &Store,
    blockchain: &Arc<Blockchain>,
) -> eyre::Result<()> {
    let snap_recovery_in_progress = store.is_snap_recovery_in_progress()?;
    regenerate_head_state_with_recovery_status(store, blockchain, snap_recovery_in_progress).await
}

async fn regenerate_head_state_with_recovery_status(
    store: &Store,
    blockchain: &Arc<Blockchain>,
    snap_recovery_in_progress: bool,
) -> eyre::Result<()> {
    regenerate_head_state_inner(store, blockchain, snap_recovery_in_progress).await?;

    // Run optional final EthrexDB durable verification on EVERY successful startup path
    // (`InSync`, `Rewound`, already-current, replay, or replay-fallback) so zero-lag graceful
    // restarts never silently bypass `ETHREX_VERIFY_V2_FINAL=1`.
    if store.is_inline_merkle_v2()
        && std::env::var("ETHREX_VERIFY_V2_FINAL")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    {
        let durable_head = store.inline_merkle_v2_durable_head_block();
        let exec_head = store.inline_merkle_v2_head_block();
        let verified_root = store.verify_inline_merkle_v2()?;
        if let Some(root) = verified_root {
            info!(
                durable_block = durable_head.map(|(n, _, _)| n),
                durable_hash = ?durable_head.map(|(_, h, _)| h),
                durable_state_root = %format!("{root:#x}"),
                exec_block = exec_head.map(|(n, _, _)| n),
                exec_state_root = ?exec_head.map(|(_, _, r)| r),
                "[VERIFY_V2_FINAL] PASS durable_state_root={root:#x}"
            );
        }
    }

    Ok(())
}

async fn regenerate_head_state_inner(
    store: &Store,
    blockchain: &Arc<Blockchain>,
    snap_recovery_in_progress: bool,
) -> eyre::Result<()> {
    // Startup Two-DB Head Reconciler for EthrexDB Format v6: compare chain history's canonical head
    // against EthrexDB's durable checkpoint before walking state. Automatically rewinds chain history
    // canonical/safe/finalized pointers to EthrexDB's exact durable block on SIGKILL missing-body
    // gaps, fork mismatches, or when `ETHREX_STARTUP_REWIND_TO_DURABLE=1` is set.
    if store.is_inline_merkle_v2() {
        let reconcile_t0 = std::time::Instant::now();
        let force_rewind = std::env::var("ETHREX_STARTUP_REWIND_TO_DURABLE")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
        let outcome = store.reconcile_v2_head_on_startup(force_rewind)?;
        let duration_ms = reconcile_t0.elapsed().as_millis() as u64;
        match outcome {
            ethrex_storage::V2StartupReconcileOutcome::InSync {
                block_number,
                block_hash,
            } => {
                info!(
                    outcome = "in_sync",
                    block_number,
                    block_hash = %block_hash,
                    duration_ms,
                    "EthrexDB startup head reconciliation complete"
                );
                return Ok(());
            }
            ethrex_storage::V2StartupReconcileOutcome::Rewound {
                from_latest,
                to_number,
                to_hash,
            } => {
                warn!(
                    outcome = "rewound",
                    from_latest,
                    to_number,
                    to_hash = %to_hash,
                    duration_ms,
                    "EthrexDB startup head reconciliation rewound chain history to durable head"
                );
                return Ok(());
            }
            ethrex_storage::V2StartupReconcileOutcome::ReplayableLag {
                durable_number,
                rocks_latest,
            } => {
                info!(
                    outcome = "replayable_lag",
                    durable_number,
                    rocks_latest,
                    lag_blocks = rocks_latest.saturating_sub(durable_number),
                    duration_ms,
                    "EthrexDB durable head lags chain history; replaying canonical blocks"
                );
            }
            ethrex_storage::V2StartupReconcileOutcome::NotApplicable => {}
        }
    }

    // Precondition: the store was opened via `add_initial_state`/`load_initial_state`,
    // which clamp `LatestBlockNumber` to `flushed_upto`. All blocks up to
    // `head_block_number` are therefore on disk; callers that skip that clamp
    // would break this assumption.
    let head_block_number = store.get_latest_block_number()?;
    debug!("regenerate_head_state head clamped to durable block {head_block_number}");

    if snap_recovery_in_progress {
        warn!(
            head_block_number,
            "Interrupted Snap state recovery detected on disk; deferring state regeneration so SnapSync can resume cleanly"
        );
        return Ok(());
    }

    let Some(last_header) = store.get_block_header(head_block_number)? else {
        unreachable!("Database is empty, genesis block should be present");
    };

    // The persist worker journals every trie layer it commits above the head under
    // its block number. An entry above the head means the full-sync batch that produced it
    // was interrupted before its forkchoice update, and the walk below would
    // descend to genesis (or to the snap pivot) without a hit: the only state on
    // disk is above the head. Try the O(1) recovery first.
    // `set_sync_block` (`sync-test`) moves the head down on purpose right before
    // this runs; the state above it is then not an interrupted batch and must not
    // be re-adopted.
    #[cfg(feature = "sync-test")]
    let rewound_on_purpose = env::var("SYNC_BLOCK_NUM").is_ok();
    #[cfg(not(feature = "sync-test"))]
    let rewound_on_purpose = false;

    // A deep reorg that became canonical before its reconciliation commit leaves the
    // old chain's state on disk, above the pivot: rebuild the pivot's state from the
    // journal so the walk below finds it and re-executes the canonical blocks above.
    // The journal entries above the head then belong to the old chain, not to an
    // interrupted batch.
    let deep_reorg = store.recover_interrupted_deep_reorg()?;
    if let Some(marker) = deep_reorg {
        info!(
            "Recovering an interrupted deep reorg: unwound the state of old block {} to pivot {}",
            marker.old_tip_number, marker.pivot_number
        );
    }

    match store.highest_state_history_block_number() {
        Ok(Some(journaled))
            if journaled > head_block_number && !rewound_on_purpose && deep_reorg.is_none() =>
        {
            match adopt_committed_head_above(store, head_block_number).await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                // The walk's own diagnostic below is the one operators know; a
                // broken journal must not replace it.
                Err(err) => warn!(
                    "Interrupted-batch recovery failed; continuing with the state walk: {err}"
                ),
            }
        }
        Ok(_) => {}
        Err(err) => warn!("Could not read the trie-commit journal: {err}"),
    }

    let mut current_last_header = last_header;

    // Find the last block with a known exact block state (avoids equal-state-root aliasing on v2/v6).
    while !store.has_block_state(&current_last_header)? {
        if current_last_header.number == 0 {
            return Err(eyre::eyre!(
                "Unknown state found in DB. Please run `ethrex removedb` and restart node"
            ));
        }
        let parent_number = current_last_header.number - 1;

        debug!("Need to regenerate state for block {parent_number}");

        let Some(parent_header) = store.get_block_header(parent_number)? else {
            return Err(eyre::eyre!(
                "Parent header for block {parent_number} not found"
            ));
        };

        current_last_header = parent_header;
    }

    let last_state_number = current_last_header.number;

    if last_state_number == head_block_number {
        debug!("State is already up to date");
        return Ok(());
    }

    info!("Regenerating state from block {last_state_number} to {head_block_number}");

    // Re-apply blocks from the last known state root to the head block.
    // On Format v2 inline-Merkle storage, bound unsealed replay depth by the rollback window so
    // restarting can still replay all already-canonical blocks without exhausting the ring.
    let v2_max_unsealed = if store.is_inline_merkle_v2() {
        store
            .inline_merkle_v2_rollback_window()
            .saturating_sub(1)
            .max(1)
    } else {
        usize::MAX
    };
    for i in (last_state_number + 1)..=head_block_number {
        if store.is_inline_merkle_v2() && store.inline_merkle_v2_unsealed_depth() >= v2_max_unsealed
        {
            // Every block up to `i - 1` is already durably canonical in chain history and materialized
            // in EthrexDB; advance EthrexDB's durable checkpoint to free rollback headroom while
            // keeping as much of the configured lag as fits in `v2_max_unsealed`.
            let prev_num = i.saturating_sub(1);
            let keep_unsealed = store
                .inline_merkle_v2_fcu_checkpoint_lag()
                .min(v2_max_unsealed.saturating_sub(1) as u64);
            let floor = store.inline_merkle_v2_rollback_floor().unwrap_or(0);
            let candidate_num = prev_num.saturating_sub(keep_unsealed);
            let ckpt_num = if candidate_num > floor {
                candidate_num
            } else {
                prev_num
            };
            let ckpt_hash = store
                .get_canonical_block_hash_sync(ckpt_num)?
                .ok_or_else(|| {
                    eyre::eyre!("Canonical hash for block {ckpt_num} missing during recovery")
                })?;
            store.checkpoint_inline_merkle_v2_through(ckpt_hash)?;
        }

        debug!("Re-applying block {i} to regenerate state");

        let mut block = store
            .get_block_by_number(i)
            .await?
            .ok_or_else(|| eyre::eyre!("Block {i} not found"))?;

        // Stored blocks produced by older ethrex versions may carry the legacy
        // omitted-withdrawals body shape, which block validation now rejects.
        ethrex_common::types::normalize_legacy_withdrawals(&block.header, &mut block.body);

        // Single canonical chain: commit by depth so the in-memory trie-layer
        // backlog stays bounded (~DB_COMMIT_THRESHOLD) instead of growing with the
        // regeneration gap and OOMing on a large gap.
        if let Err(err) = blockchain.add_block_pipeline_bounded(block, None, DB_COMMIT_THRESHOLD) {
            if store.is_inline_merkle_v2() {
                warn!(
                    block_number = i,
                    error = %err,
                    "EthrexDB startup replay failed; rewinding chain history canonical pointers to EthrexDB durable head so the CL can replay cleanly"
                );
                store.reconcile_v2_head_on_startup(true)?;
                // If the replay failed in an unclear way, the databases agree again on disk, but
                // this store would refuse to work with them.
                store.check_writes_determinate()?;
                return Ok(());
            }
            return Err(err.into());
        }
    }

    info!("Finished regenerating state");
    Ok(())
}

/// Recovers a database whose canonical head lags the state on disk.
///
/// `add_blocks_in_batch` executes up to `EXECUTE_BATCH_SIZE` blocks per full-sync
/// batch and commits trie layers by depth as it goes, but records the canonical
/// head (`forkchoice_update`) only once, when the batch ends. A restart more than
/// `DB_COMMIT_THRESHOLD` blocks into a batch therefore finds `LatestBlockNumber`
/// at the previous batch end while the only state on disk (a single-version path
/// store) belongs to a later block, and the downward walk in
/// `regenerate_head_state` can never find it.
///
/// The persist worker journals every layer it commits above the head into
/// `STATE_HISTORY`, keyed by block number and carrying the block hash (it may skip
/// layers at or below both the head and finality, which this never needs), and it
/// flushes the block data up
/// to and including the block being executed before each commit. So the newest
/// journal entry names the block whose post-state is on disk, and the headers
/// from there back to the head are on disk by hash. Verify the root, walk the
/// parent hashes down to the head, and canonicalize the range.
///
/// The gap is not bounded by `EXECUTE_BATCH_SIZE`: when the consensus client has
/// already delivered every block of the gap, full sync executes all of them in a
/// single `add_blocks_in_batch` call, so an interrupted batch can be thousands of
/// blocks long (a node that fell behind on Plataberget was killed 1 895 blocks into
/// one). A head that was moved down on purpose is indistinguishable from an
/// interrupted batch by the data alone. `set_sync_block` (`sync-test` feature) is
/// excluded by its caller. `debug_setHead` only moves the head marker: a rewind
/// that stays at or above the committed root leaves nothing journaled above the
/// head, so this does not fire; a rewind below the committed root is re-adopted
/// here on restart, where the walk used to fail with "Unknown state" instead (such
/// a rewind never survived a restart). Blocks above the journaled one that did not
/// change the state root have no journal entry and are left non-canonical; the
/// sync fetches them again.
///
/// Returns whether a head was adopted; `false` leaves the database untouched and
/// the caller reports it as unrecoverable.
async fn adopt_committed_head_above(store: &Store, head_number: BlockNumber) -> eyre::Result<bool> {
    let Some(committed) = store.highest_state_history_block_number()? else {
        debug!("Interrupted-batch recovery: STATE_HISTORY is empty");
        return Ok(false);
    };
    if committed <= head_number {
        debug!(
            "Interrupted-batch recovery: newest journaled block {committed} is not above head {head_number}"
        );
        return Ok(false);
    }
    let Some(committed_hash) = store.get_state_history_block_hash(committed)? else {
        debug!("Interrupted-batch recovery: journal entry {committed} vanished while reading it");
        return Ok(false);
    };
    let Some(committed_header) = store.get_block_header_by_hash(committed_hash)? else {
        debug!(
            "Interrupted-batch recovery: header {committed_hash:?} of journaled block {committed} is not on disk"
        );
        return Ok(false);
    };
    if !store.has_state_root(committed_header.state_root)? {
        debug!(
            "Interrupted-batch recovery: state root of journaled block {committed} is not on disk"
        );
        return Ok(false);
    }
    let Some(head_header) = store.get_block_header(head_number)? else {
        debug!(
            "Interrupted-batch recovery: canonical header for head {head_number} is not on disk"
        );
        return Ok(false);
    };

    // Walk back from the committed block to the head through the flushed headers,
    // collecting the range to canonicalize; every step must chain by hash.
    let mut range = Vec::with_capacity((committed - head_number) as usize);
    let mut header = committed_header;
    let mut hash = committed_hash;
    for number in ((head_number + 1)..=committed).rev() {
        if header.number != number {
            debug!(
                "Interrupted-batch recovery: header {hash:?} has number {} where {number} was expected",
                header.number
            );
            return Ok(false);
        }
        range.push((number, hash));
        let parent_hash = header.parent_hash;
        if number == head_number + 1 {
            if parent_hash != head_header.hash() {
                debug!(
                    "Interrupted-batch recovery: block {number} does not extend head {head_number}"
                );
                return Ok(false);
            }
            break;
        }
        let Some(parent) = store.get_block_header_by_hash(parent_hash)? else {
            debug!(
                "Interrupted-batch recovery: header {parent_hash:?} (block {}) is not on disk",
                number - 1
            );
            return Ok(false);
        };
        header = parent;
        hash = parent_hash;
    }

    // Safe and finalized are left as they were: this only restores the head the
    // interrupted batch would have recorded.
    store
        .forkchoice_update(range, committed, committed_hash, None, None)
        .await?;
    // `anchor_to_durable_head` clamps the head to the flushed-upto marker on the
    // next start, and the failed starts before this one walked that marker down
    // to the old head; raise it to the adopted head or the recovery repeats on
    // every boot.
    store.advance_flushed_upto(committed)?;
    info!(
        "Recovered from an interrupted full-sync batch: canonical head moved from \
         {head_number} to {committed}, whose state is the one on disk"
    );
    Ok(true)
}

#[cfg(test)]
mod interrupted_batch_recovery_tests {
    //! `adopt_committed_head_above` against an in-memory store: genesis is the
    //! canonical head, headers above it are on disk by hash only (as the persist
    //! worker leaves them mid-batch), and `STATE_HISTORY` names the block whose
    //! state is on disk.
    use super::adopt_committed_head_above;
    use ethrex_common::H256;
    use ethrex_common::types::{BlockHeader, Genesis};
    use ethrex_storage::journal::JournalEntry;
    use ethrex_storage::{EngineType, Store};

    async fn store_at_genesis() -> (Store, BlockHeader) {
        let genesis: Genesis =
            serde_json::from_slice(include_bytes!("../../fixtures/genesis/l1.json")).unwrap();
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        (store, genesis_header)
    }

    /// A header chained onto `parent` with the given state root; the hash cache
    /// starts empty so it is computed from these fields.
    fn child(parent: &BlockHeader, state_root: H256) -> BlockHeader {
        BlockHeader {
            hash: Default::default(),
            number: parent.number + 1,
            parent_hash: parent.hash(),
            state_root,
            ..parent.clone()
        }
    }

    fn journal(store: &Store, header: &BlockHeader) {
        let entry = JournalEntry {
            block_hash: header.hash(),
            parent_state_root: H256::zero(),
            account_trie_diff: vec![],
            storage_trie_diff: vec![],
            account_flat_diff: vec![],
            storage_flat_diff: vec![],
        };
        store
            .put_state_history_entry_for_test(header.number, &entry.encode())
            .unwrap();
    }

    #[tokio::test]
    async fn adopts_the_journaled_block_and_canonicalizes_the_range() {
        let (store, genesis) = store_at_genesis().await;
        // Blocks 1 and 2 changed state that is no longer on disk; block 3's state
        // root is the one on disk (the genesis root stands in for it).
        let b1 = child(&genesis, H256::random());
        let b2 = child(&b1, H256::random());
        let b3 = child(&b2, genesis.state_root);
        for h in [&b1, &b2, &b3] {
            store.add_block_header(h.hash(), h.clone()).await.unwrap();
        }
        journal(&store, &b3);

        assert!(adopt_committed_head_above(&store, 0).await.unwrap());

        assert_eq!(store.get_latest_block_number().unwrap(), 3);
        for h in [&b1, &b2, &b3] {
            assert_eq!(
                store.get_canonical_block_hash_sync(h.number).unwrap(),
                Some(h.hash())
            );
        }
        assert_eq!(store.read_flushed_upto().unwrap(), 3);
    }

    #[tokio::test]
    async fn rejects_a_journaled_block_that_does_not_chain_onto_the_head() {
        let (store, genesis) = store_at_genesis().await;
        let b1 = child(&genesis, H256::random());
        let mut b2 = child(&b1, H256::random());
        b2.parent_hash = H256::random();
        b2.hash = Default::default();
        let b3 = child(&b2, genesis.state_root);
        for h in [&b1, &b2, &b3] {
            store.add_block_header(h.hash(), h.clone()).await.unwrap();
        }
        journal(&store, &b3);

        assert!(!adopt_committed_head_above(&store, 0).await.unwrap());
        assert_eq!(store.get_latest_block_number().unwrap(), 0);
        assert_eq!(store.get_canonical_block_hash_sync(1).unwrap(), None);
    }

    #[tokio::test]
    async fn rejects_a_journaled_block_whose_state_is_not_on_disk() {
        let (store, genesis) = store_at_genesis().await;
        let b1 = child(&genesis, H256::random());
        store.add_block_header(b1.hash(), b1.clone()).await.unwrap();
        journal(&store, &b1);

        assert!(!adopt_committed_head_above(&store, 0).await.unwrap());
        assert_eq!(store.get_latest_block_number().unwrap(), 0);
    }

    #[tokio::test]
    async fn adopts_a_journaled_block_thousands_of_blocks_above_the_head() {
        // A gap the size of a consensus-delivered pending-blocks batch (no
        // EXECUTE_BATCH_SIZE chunking): the recovery must not cap it.
        let (store, genesis) = store_at_genesis().await;
        let mut headers = Vec::with_capacity(1800);
        let mut parent = genesis.clone();
        for i in 0..1800u64 {
            let root = if i == 1799 {
                genesis.state_root
            } else {
                H256::random()
            };
            let h = child(&parent, root);
            store.add_block_header(h.hash(), h.clone()).await.unwrap();
            parent = h.clone();
            headers.push(h);
        }
        journal(&store, headers.last().unwrap());

        assert!(adopt_committed_head_above(&store, 0).await.unwrap());
        assert_eq!(store.get_latest_block_number().unwrap(), 1800);
        assert_eq!(
            store.get_canonical_block_hash_sync(900).unwrap(),
            Some(headers[899].hash())
        );
    }

    #[tokio::test]
    async fn does_nothing_when_the_journal_is_not_above_the_head() {
        let (store, genesis) = store_at_genesis().await;
        journal(&store, &genesis);
        assert!(!adopt_committed_head_above(&store, 0).await.unwrap());
        assert_eq!(store.get_latest_block_number().unwrap(), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        resolve_p2p_endpoints, validate_dual_stack_rpc_conflicts, validate_existing_identity_files,
        validate_rpc_addrs, validate_rpc_and_p2p_tcp_conflicts,
    };
    use std::net::{IpAddr, SocketAddr};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// The default layout (distinct ports) must validate.
    #[test]
    fn distinct_rpc_addrs_are_valid() {
        let result = validate_rpc_addrs(
            addr("127.0.0.1:8545"),
            Some(addr("127.0.0.1:8551")),
            Some(addr("127.0.0.1:8546")),
        );
        assert!(result.is_ok());
    }

    /// WebSocket exactly equal to HTTP shares the HTTP listener (merged single-port
    /// setup) — it must NOT be reported as a conflict.
    #[test]
    fn ws_sharing_the_http_listener_is_not_a_conflict() {
        let result = validate_rpc_addrs(
            addr("127.0.0.1:8545"),
            Some(addr("127.0.0.1:8551")),
            Some(addr("127.0.0.1:8545")),
        );
        assert!(result.is_ok());
    }

    /// A duplicate address must fail at config time with an error naming BOTH flags,
    /// since an OS bind error can only ever blame the second binder.
    #[test]
    fn duplicate_rpc_addr_names_both_flags() {
        let err = validate_rpc_addrs(
            addr("127.0.0.1:8545"),
            Some(addr("127.0.0.1:8551")),
            Some(addr("127.0.0.1:8551")),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Auth-RPC server"), "{err}");
        assert!(err.contains("WebSocket server"), "{err}");
        assert!(err.contains("--authrpc.port"), "{err}");
        assert!(err.contains("--ws.port"), "{err}");
    }

    /// A same-family wildcard on the same port covers the specific address: Linux fails
    /// the second bind, macOS/BSD lets it shadow the wildcard. Both must be rejected up
    /// front, uniformly.
    #[test]
    fn wildcard_overlap_is_rejected() {
        let err = validate_rpc_addrs(
            addr("0.0.0.0:8545"),
            Some(addr("127.0.0.1:8551")),
            Some(addr("127.0.0.1:8545")),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("overlaps"), "{err}");
        assert!(err.contains("--http.port"), "{err}");
        assert!(err.contains("--ws.port"), "{err}");
    }

    /// Cross-family wildcard overlap ([::] vs 0.0.0.0) depends on the platform's
    /// dual-stack configuration; it is deliberately left to the kernel to decide at bind.
    #[test]
    fn cross_family_wildcards_are_left_to_the_kernel() {
        let result = validate_rpc_addrs(
            addr("0.0.0.0:8545"),
            Some(addr("127.0.0.1:8551")),
            Some(addr("[::]:8545")),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn p2p_addr_unspecified_v4_announces_local_ip() {
        let local = ip("10.0.0.5");
        let (bind, ext) = resolve_p2p_endpoints(Some("0.0.0.0"), None, Some(local), None);
        assert_eq!(bind, ip("0.0.0.0"));
        assert_eq!(ext, local);
    }

    #[test]
    fn p2p_addr_unspecified_without_local_ip_keeps_unspecified() {
        let (bind, ext) = resolve_p2p_endpoints(Some("0.0.0.0"), None, None, None);
        assert_eq!(bind, ip("0.0.0.0"));
        assert_eq!(ext, ip("0.0.0.0"));
    }

    #[test]
    fn extip_overrides_unspecified_bind() {
        let (bind, ext) = resolve_p2p_endpoints(
            Some("0.0.0.0"),
            Some("203.0.113.5"),
            Some(ip("10.0.0.5")),
            None,
        );
        assert_eq!(bind, ip("0.0.0.0"));
        assert_eq!(ext, ip("203.0.113.5"));
    }

    #[test]
    fn specific_p2p_addr_used_for_both() {
        let (bind, ext) =
            resolve_p2p_endpoints(Some("10.0.0.5"), None, Some(ip("192.168.1.1")), None);
        assert_eq!(bind, ip("10.0.0.5"));
        assert_eq!(ext, ip("10.0.0.5"));
    }

    #[test]
    fn no_flags_uses_local_v4_when_available() {
        let local = ip("10.0.0.5");
        let (bind, ext) = resolve_p2p_endpoints(None, None, Some(local), Some(ip("fe80::1")));
        assert_eq!(bind, local);
        assert_eq!(ext, local);
    }

    #[test]
    fn extip_only_uses_unspecified_bind() {
        let (bind, ext) = resolve_p2p_endpoints(None, Some("203.0.113.5"), None, None);
        assert_eq!(bind, ip("0.0.0.0"));
        assert_eq!(ext, ip("203.0.113.5"));
    }

    #[test]
    fn p2p_addr_unspecified_v6_announces_local_ipv6() {
        let local6 = ip("fe80::1");
        let (bind, ext) = resolve_p2p_endpoints(Some("::"), None, None, Some(local6));
        assert_eq!(bind, ip("::"));
        assert_eq!(ext, local6);
    }

    #[test]
    #[should_panic(expected = "--p2p.addr and --nat.extip must use the same address family")]
    fn family_mismatch_panics() {
        let _ = resolve_p2p_endpoints(Some("0.0.0.0"), Some("::1"), None, None);
    }

    /// Regression: on a flat private network (docker / kurtosis devnet) with no
    /// `--nat.extip` or `--p2p.addr`, the detected RFC1918 IP must be announced
    /// as-is. Previously `get_local_p2p_node` clobbered any private IP to `0.0.0.0`,
    /// producing an undiallable `enode://...@0.0.0.0` that broke peer discovery.
    #[test]
    fn no_flags_announces_detected_private_ip() {
        let docker_ip = ip("172.16.0.10");
        let (bind, ext) = resolve_p2p_endpoints(None, None, Some(docker_ip), None);
        assert_eq!(bind, docker_ip);
        assert_eq!(ext, docker_ip, "private IP must be announced, not 0.0.0.0");
    }

    #[test]
    fn jwt_terminal_dot_and_ephemeral_dual_stack_regressions() {
        let dir = tempfile::tempdir().unwrap();
        // Directory-form JWT paths including terminal `/.` and `/..` must fail preflight.
        for bad_jwt in [
            "",
            ".",
            "..",
            "/tmp/missing-jwt/",
            "/tmp/missing-jwt/.",
            "/tmp/missing-jwt/..",
        ] {
            let err = validate_existing_identity_files(dir.path(), bad_jwt)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("must specify a file path, not a directory"),
                "expected directory-form rejection for '{bad_jwt}', got: {err}"
            );
        }

        // Ephemeral port 0 requests independent kernel-allocated ports and MUST NOT be
        // statically rejected as either a same-family or dual-stack conflict.
        validate_rpc_addrs(addr("127.0.0.1:0"), Some(addr("127.0.0.1:0")), None)
            .expect("127.0.0.1:0 + 127.0.0.1:0 must be allowed");
        validate_dual_stack_rpc_conflicts(addr("[::]:0"), addr("127.0.0.1:0"), None)
            .expect("[::]:0 + 127.0.0.1:0 must be allowed");
        assert!(
            validate_rpc_addrs(
                addr("127.0.0.1:8551"),
                Some(addr("[::ffff:127.0.0.1]:8551")),
                None
            )
            .is_err(),
            "IPv4-mapped IPv6 [::ffff:127.0.0.1]:8551 must conflict with 127.0.0.1:8551"
        );
        assert!(
            validate_rpc_addrs(
                addr("127.0.0.1:8551"),
                Some(addr("[::ffff:0.0.0.0]:8551")),
                None
            )
            .is_err(),
            "IPv4-mapped IPv6 wildcard [::ffff:0.0.0.0]:8551 must conflict with 127.0.0.1:8551"
        );
        assert!(
            validate_rpc_and_p2p_tcp_conflicts(
                addr("127.0.0.1:8545"),
                addr("127.0.0.1:8551"),
                None,
                Some(addr("127.0.0.1:8551")),
            )
            .is_err(),
            "P2P TCP 127.0.0.1:8551 must conflict with Auth-RPC 127.0.0.1:8551"
        );
        assert!(
            validate_rpc_and_p2p_tcp_conflicts(
                addr("127.0.0.1:8545"),
                addr("127.0.0.1:8551"),
                None,
                Some(addr("[::ffff:127.0.0.1]:8551")),
            )
            .is_err(),
            "IPv4-mapped P2P TCP [::ffff:127.0.0.1]:8551 must conflict with Auth-RPC 127.0.0.1:8551"
        );
        assert!(
            validate_rpc_and_p2p_tcp_conflicts(
                addr("127.0.0.1:8545"),
                addr("0.0.0.0:8551"),
                None,
                Some(addr("127.0.0.1:8551")),
            )
            .is_err(),
            "P2P TCP 127.0.0.1:8551 must conflict with wildcard Auth-RPC 0.0.0.0:8551"
        );
        validate_rpc_and_p2p_tcp_conflicts(
            addr("127.0.0.1:8545"),
            addr("127.0.0.1:8551"),
            None,
            Some(addr("0.0.0.0:30303")),
        )
        .expect("distinct P2P TCP port 30303 must be allowed");

        // Unresolved parent traversal `..` through a missing intermediate directory MUST
        // be rejected so `<datadir>/missing/../node.key` cannot bypass collision checks.
        let missing_dotdot_jwt = dir.path().join("missing/../node.key");
        let err =
            validate_existing_identity_files(dir.path(), missing_dotdot_jwt.to_str().unwrap())
                .unwrap_err()
                .to_string();
        assert!(
            err.contains("unresolved parent traversal"),
            "expected unresolved parent traversal rejection, got: {err}"
        );
    }

    fn persisted_node(signer: &secp256k1::SecretKey) -> ethrex_p2p::types::Node {
        ethrex_p2p::types::Node::new(
            ip("203.0.113.7"),
            30303,
            30303,
            ethrex_p2p::utils::public_key_from_signing_key(signer),
        )
    }

    fn store_record_at_seq(
        datadir: &std::path::Path,
        node: &ethrex_p2p::types::Node,
        signer: &secp256k1::SecretKey,
        seq: u64,
    ) {
        let node_record = ethrex_p2p::types::NodeRecord::from_node(node, seq, signer).unwrap();
        crate::utils::store_node_config_file(
            crate::utils::NodeConfigFile {
                known_peers: vec![],
                node_record,
            },
            datadir.join("node_config.json"),
        );
    }

    /// A restart continues the persisted `seq`, leaving room for the edit
    /// `start_network` makes on top of it.
    #[test]
    fn local_record_continues_the_persisted_seq() {
        let signer = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let node = persisted_node(&signer);

        for persisted_seq in [41, u64::MAX - 2] {
            let dir = tempfile::tempdir().unwrap();
            store_record_at_seq(dir.path(), &node, &signer, persisted_seq);

            let mut record = super::get_local_node_record(dir.path(), &node, &signer).unwrap();
            assert_eq!(record.seq, persisted_seq + 1);
            record
                .edit(&signer, |pairs| pairs.snap = Some(vec![1, 2]))
                .unwrap();
            assert_eq!(record.seq, persisted_seq + 2);
        }
    }

    /// A persisted `seq` that cannot be continued stops the node with an
    /// error, instead of wrapping or failing once the network starts.
    #[test]
    fn local_record_refuses_a_persisted_seq_without_room() {
        let signer = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let node = persisted_node(&signer);

        for persisted_seq in [u64::MAX - 1, u64::MAX] {
            let dir = tempfile::tempdir().unwrap();
            store_record_at_seq(dir.path(), &node, &signer, persisted_seq);

            let result = super::get_local_node_record(dir.path(), &node, &signer);
            assert!(
                matches!(result, Err(ethrex_p2p::types::NodeError::InvalidFormat(_))),
                "persisted seq {persisted_seq} must be refused, got {result:?}"
            );
        }
    }

    /// Only a missing `node_config.json` is a first boot, whose `seq` starts
    /// from the current time.
    #[test]
    fn local_record_starts_from_the_current_time_without_a_persisted_one() {
        let signer = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let node = persisted_node(&signer);
        let dir = tempfile::tempdir().unwrap();
        let now = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        };

        let before = now();
        let record = super::get_local_node_record(dir.path(), &node, &signer).unwrap();

        assert!((before..=now()).contains(&record.seq), "{}", record.seq);
    }

    /// A `node_config.json` whose `seq` cannot be read stops the node, instead
    /// of falling back to a `seq` that may be behind the one peers hold.
    #[test]
    fn local_record_refuses_a_node_config_it_cannot_read() {
        let signer = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let node = persisted_node(&signer);
        let corrupt = tempfile::tempdir().unwrap();
        std::fs::write(corrupt.path().join("node_config.json"), "{\"known_pe").unwrap();
        let unreadable = tempfile::tempdir().unwrap();
        std::fs::create_dir(unreadable.path().join("node_config.json")).unwrap();
        // Damaged only in a peer, a field the parse of the `seq` skips.
        let not_utf8 = tempfile::tempdir().unwrap();
        store_record_at_seq(not_utf8.path(), &node, &signer, 41);
        let path = not_utf8.path().join("node_config.json");
        let stored = std::fs::read_to_string(&path).unwrap();
        let (before, after) = stored.split_once("\"known_peers\":[").unwrap();
        let contents = [
            before.as_bytes(),
            b"\"known_peers\":[\"\xff\"",
            after.as_bytes(),
        ]
        .concat();
        std::fs::write(&path, contents).unwrap();

        for dir in [corrupt, unreadable, not_utf8] {
            let result = super::get_local_node_record(dir.path(), &node, &signer);
            assert!(
                matches!(result, Err(ethrex_p2p::types::NodeError::InvalidFormat(_))),
                "an unreadable node config must be refused, got {result:?}"
            );
        }
    }

    /// A P2P context for `node` on free localhost ports.
    async fn localhost_context(
        node: ethrex_p2p::types::Node,
        signer: secp256k1::SecretKey,
    ) -> ethrex_p2p::network::P2PContext {
        let genesis: ethrex_common::types::Genesis =
            serde_json::from_slice(include_bytes!("../../fixtures/genesis/l1.json")).unwrap();
        let mut store =
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let opts = crate::cli::Options::default();
        ethrex_p2p::network::P2PContext::new(
            node.clone(),
            ethrex_p2p::types::NetworkConfig {
                bind_addr: ip("127.0.0.1"),
                tcp_port: 0,
                udp_port: 0,
            },
            tokio_util::task::TaskTracker::new(),
            signer,
            ethrex_p2p::peer_table::PeerTableServer::spawn(node.node_id(), 10, store.clone()),
            store.clone(),
            std::sync::Arc::new(ethrex_blockchain::Blockchain::default_with_store(store)),
            "test".to_string(),
            None,
            opts.tx_broadcasting_time_interval,
            opts.lookup_interval,
        )
        .unwrap()
    }

    /// A record seeded at exactly 300 bytes has no room for the entries
    /// `start_network` adds, which must come back as an error, not a panic.
    #[tokio::test]
    async fn init_network_returns_an_error_when_the_seeded_record_is_full() {
        use ethrex_p2p::{
            network::NetworkError,
            peer_handler::PeerHandler,
            rlpx::initiator::RLPxInitiator,
            types::{LocalNode, NodeError, NodeRecord, SharedLocalNode},
        };
        use ethrex_rlp::encode::RLPEncode;

        let signer = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let node = persisted_node(&signer);
        let seeded = NodeRecord::from_node(&node, 41, &signer).unwrap();
        let full_record = (0..200)
            .find_map(|len| {
                let mut record = seeded.clone();
                record
                    .edit(&signer, |pairs| {
                        assert!(pairs.set_extra(b"eth2", vec![0xab; len]));
                    })
                    .ok()?;
                (record.encode_to_vec().len() == 300).then_some(record)
            })
            .expect("some `eth2` length fills the record");
        let shared_local_node = SharedLocalNode::new(LocalNode {
            node: node.clone(),
            record: full_record.clone(),
        });

        let context = localhost_context(node, signer).await;
        let opts = crate::cli::Options::default();
        let peer_handler =
            PeerHandler::new(context.table.clone(), RLPxInitiator::spawn(context.clone()));
        let dir = tempfile::tempdir().unwrap();

        let result = super::init_network(
            &opts,
            &ethrex_config::networks::Network::LocalDevnet,
            dir.path(),
            peer_handler,
            context.tracker.clone(),
            context.blockchain.clone(),
            context,
            shared_local_node.clone(),
        )
        .await;

        assert!(
            matches!(
                result,
                Err(NetworkError::LocalNodeRecordError(
                    NodeError::InvalidFormat(_)
                ))
            ),
            "a full record must be reported, got {result:?}"
        );
        assert_eq!(shared_local_node.load().record, full_record);
    }

    /// At shutdown the stored record is the last one discovery can have
    /// served: discovery stops first, and no edit lands after the record is read.
    #[tokio::test]
    async fn the_node_config_stored_at_shutdown_holds_the_last_record() {
        use ethrex_p2p::types::{LocalNode, NodeRecord, SharedLocalNode};
        use std::{future::Future, task::Poll, time::Duration};

        let signer = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let node = persisted_node(&signer);
        let local_node = SharedLocalNode::new(LocalNode {
            node: node.clone(),
            record: NodeRecord::from_node(&node, 41, &signer).unwrap(),
        });
        let context = localhost_context(node, signer).await;
        let config = ethrex_p2p::DiscoveryConfig {
            discv4_enabled: false,
            discv5_enabled: true,
            nat_extip_set: false,
        };
        ethrex_p2p::start_network(context.clone(), vec![], config, local_node.clone())
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();

        // An edit lands every time storing the config has to wait for something.
        let mut edits = 0;
        {
            let mut stored = std::pin::pin!(async {
                crate::utils::stop_discovery_at_shutdown(&context, &local_node).await;
                let config =
                    crate::utils::NodeConfigFile::new(context.table.clone(), &local_node).await;
                crate::utils::store_node_config_file(config, dir.path().join("node_config.json"));
            });
            while std::future::poll_fn(|cx| Poll::Ready(stored.as_mut().poll(cx).is_pending()))
                .await
            {
                edits += 1;
                local_node
                    .edit_record(&signer, |entries| {
                        assert!(entries.set_extra_int(b"cgc", edits));
                    })
                    .unwrap();
                tokio::task::yield_now().await;
            }
        }

        assert!(edits > 0, "storing the config takes at least one wait");
        // Polled once, so no other task runs meanwhile: only a server that has
        // already exited can answer.
        let mut stopped = std::pin::pin!(context.stop_discovery(Duration::from_secs(5)));
        let stopped = std::future::poll_fn(|cx| Poll::Ready(stopped.as_mut().poll(cx))).await;
        assert_eq!(
            stopped,
            Poll::Ready(true),
            "discovery must have stopped already"
        );
        local_node
            .edit_record(&signer, |entries| {
                assert!(entries.set_extra_int(b"cgc", edits + 1));
            })
            .unwrap();
        let config = crate::utils::read_node_config_file(dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(config.node_record, local_node.load().record);
    }

    /// Discovery that does not stop in time is still at work when shutdown
    /// stores the record. It must not get to publish a newer one.
    #[tokio::test]
    async fn the_record_is_final_even_when_discovery_does_not_stop_in_time() {
        use ethrex_p2p::{
            network::NetworkError,
            types::{LocalNode, NodeRecord, SharedLocalNode},
        };
        use std::{future::Future, task::Poll};

        let signer = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let node = persisted_node(&signer);
        let local_node = SharedLocalNode::new(LocalNode {
            node: node.clone(),
            record: NodeRecord::from_node(&node, 41, &signer).unwrap(),
        });
        let context = localhost_context(node, signer).await;
        // The start pings the bootnode, which takes a wait, and is not polled
        // again until shutdown has given up on it.
        let bootnode = ethrex_p2p::types::Node::new(
            ip("127.0.0.1"),
            9,
            9,
            ethrex_p2p::utils::public_key_from_signing_key(
                &secp256k1::SecretKey::from_slice(&[9; 32]).unwrap(),
            ),
        );
        let config = ethrex_p2p::DiscoveryConfig {
            discv4_enabled: true,
            discv5_enabled: true,
            nat_extip_set: false,
        };
        let mut start = std::pin::pin!(ethrex_p2p::start_network(
            context.clone(),
            vec![bootnode],
            config,
            local_node.clone()
        ));
        let waiting =
            std::future::poll_fn(|cx| Poll::Ready(start.as_mut().poll(cx).is_pending())).await;
        assert!(waiting, "the start must still be in progress");

        crate::utils::stop_discovery_at_shutdown(&context, &local_node).await;

        let last = local_node.load();
        local_node
            .edit_record(&signer, |entries| {
                assert!(entries.set_extra_int(b"cgc", 1));
            })
            .unwrap();
        let started = start.await;
        assert!(
            matches!(started, Err(NetworkError::Shutdown)),
            "{started:?}"
        );
        assert!(
            std::sync::Arc::ptr_eq(&local_node.load(), &last),
            "the record changed after shutdown was done with discovery"
        );
    }

    /// Storing the node config replaces the file whole and leaves no
    /// temporary file behind.
    #[test]
    fn node_config_file_is_replaced_whole() {
        let signer = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let node = persisted_node(&signer);
        let dir = tempfile::tempdir().unwrap();

        store_record_at_seq(dir.path(), &node, &signer, 41);
        store_record_at_seq(dir.path(), &node, &signer, 7);

        let config = crate::utils::read_node_config_file(dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(config.node_record.seq, 7);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["node_config.json"]);
    }
}

#[cfg(test)]
#[tokio::test]
#[allow(clippy::unwrap_used)]
async fn initialized_destination_takes_precedence_over_a_legacy_base() {
    let base = tempfile::tempdir().unwrap();
    let dest = base.path().join("mainnet");
    let mut store =
        ethrex_storage::Store::new(&dest, ethrex_storage::EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(Default::default()).await.unwrap();
    store.shutdown().await.unwrap();
    drop(store);
    std::fs::write(base.path().join("CURRENT"), b"MANIFEST-000001\n").unwrap();
    assert!(!assess_legacy_datadir_migration_prelock(base.path(), &dest, false).unwrap());
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn half_a_migrated_database_is_not_used_from_either_side() {
    let base = tempfile::tempdir().unwrap();
    let half = base.path().join("mainnet");
    std::fs::create_dir(&half).unwrap();
    let assess = |base: &Path| {
        assess_legacy_datadir_migration_prelock(base, &base.join("mainnet"), true)
            .map_err(|err| err.to_string())
    };
    assert!(!assess(&half).unwrap());
    std::fs::write(
        base.path().join(MIGRATION_MARKER_FILENAME),
        "target=mainnet\n",
    )
    .unwrap();
    for base in [base.path(), &half, &half.join(".")] {
        assert!(assess(base).unwrap_err().contains("interrupted"));
    }
    // Two levels below, it is another database.
    assert!(!assess(&half.join("deeper")).unwrap());
    // The other way round: the database that this would use was being moved further down.
    let marker = base.path().join(MIGRATION_MARKER_FILENAME);
    std::fs::rename(marker, half.join(MIGRATION_MARKER_FILENAME)).unwrap();
    assert!(assess(base.path()).unwrap_err().contains("interrupted"));
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn unrelated_legacy_base_does_not_shadow_selected_network() {
    let base = tempfile::tempdir().unwrap();
    let dest = base.path().join("mainnet");
    let assess = |skip| assess_legacy_datadir_migration_prelock(base.path(), &dest, skip);
    std::fs::write(base.path().join("CURRENT"), b"MANIFEST-000001\n").unwrap();
    assert!(assess(false).is_err());
    assert!(!assess(true).unwrap());
    std::fs::create_dir(base.path().join("sepolia")).unwrap();
    assert!(!assess(false).unwrap());
    std::fs::create_dir(&dest).unwrap();
    std::fs::write(dest.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
    assert!(assess(true).is_err());
}
