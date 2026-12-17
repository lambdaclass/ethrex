use ethrex::{
    cli::CLI,
    initializers::{init_l1, init_tracing},
    utils::{NodeConfigFile, get_client_version, is_memory_datadir, store_node_config_file},
};
use ethrex_blockchain::Blockchain;
use ethrex_p2p::{peer_table::PeerTable, types::SharedLocalNode};
use ethrex_storage::Store;
use eyre::Context as _;
use serde::Deserialize;
use std::{path::Path, time::Duration};
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

const LATEST_VERSION_URL: &str = "https://api.github.com/repos/lambdaclass/ethrex/releases/latest";

#[cfg(all(feature = "jemalloc", not(target_env = "msvc")))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn log_global_allocator() {
    if cfg!(all(feature = "jemalloc", not(target_env = "msvc"))) {
        tracing::info!("Global allocator: jemalloc (tikv-jemallocator)");
    } else {
        tracing::info!("Global allocator: system (std::alloc::System)");
    }
}

// jemalloc reads the exported `malloc_conf` symbol as a C `const char *` (a single
// pointer), not a Rust `&[u8]` fat pointer. Wrap `*const c_char` in a `Sync`
// transparent newtype so the exported symbol has the exact ABI jemalloc expects.
#[cfg(all(feature = "jemalloc", not(target_env = "msvc")))]
#[repr(transparent)]
pub struct MallocConf(*const core::ffi::c_char);

#[cfg(all(feature = "jemalloc", not(target_env = "msvc")))]
// SAFETY: points to a `'static` NUL-terminated byte string read immutably by jemalloc.
unsafe impl Sync for MallocConf {}

// Tune jemalloc for throughput: use a background thread for memory purging instead
// of doing it inline during malloc/free (which adds ~12% of total block execution CPU time
// to jemalloc purge calls, measured via perf profiling on mainnet blocks).
#[cfg(all(
    feature = "jemalloc",
    not(feature = "jemalloc_profiling"),
    not(target_env = "msvc")
))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "malloc_conf")]
pub static malloc_conf: MallocConf =
    MallocConf(c"background_thread:true,dirty_decay_ms:30000,muzzy_decay_ms:30000".as_ptr());

// This could be also enabled via `MALLOC_CONF` env var, but for consistency with the previous jemalloc feature
// usage, we keep it in the code and enable the profiling feature only with the `jemalloc_profiling` feature flag.
#[cfg(all(feature = "jemalloc_profiling", not(target_env = "msvc")))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "malloc_conf")]
pub static malloc_conf: MallocConf = MallocConf(
    c"prof:true,prof_active:true,lg_prof_sample:19,background_thread:true,dirty_decay_ms:30000,muzzy_decay_ms:30000".as_ptr(),
);

#[allow(clippy::too_many_arguments)]
async fn server_shutdown(
    datadir: &Path,
    cancel_token: &CancellationToken,
    authrpc_done: &CancellationToken,
    peer_table: PeerTable,
    shared_local_node: SharedLocalNode,
    store: &Store,
    blockchain: &Blockchain,
    p2p_context: &ethrex_p2p::network::P2PContext,
    clean_user_shutdown: bool,
) {
    info!("Server shut down started...");
    let shutdown_started = std::time::Instant::now();
    // Close warm-start, payload-builder, and snap-serving admission and cancel all active
    // work immediately (before Auth-RPC teardown) so blocking jobs unwind in parallel.
    blockchain.begin_warm_start_shutdown();
    blockchain.begin_payload_build_shutdown().await;
    p2p_context.begin_snap_serving_shutdown();
    // Stop feeding new blocks before draining, so the persist queue can't grow.
    cancel_token.cancel();
    // Wait for Auth-RPC (bounded connection drain, handler cancellation, detached
    // `engine_newPayload` classifier drain, and runtime teardown) to finish before
    // flushing and closing the database, without waiting behind stalled public HTTP/WS
    // connections.
    if tokio::time::timeout(
        ethrex_rpc::AUTHRPC_MAX_SHUTDOWN_TIMEOUT,
        authrpc_done.cancelled(),
    )
    .await
    .is_err()
    {
        tracing::warn!("Auth-RPC server did not finish shutting down before deadline; continuing");
    }
    // Drain the persist worker, force-flush the block-data buffer, and fsync the
    // DB. Without this an abrupt exit (e.g. `docker restart -t 0`) loses the
    // buffered block-data tail and leaves the DB needing WAL recovery on next
    // start. In-memory trie diff-layers are intentionally left uncommitted and
    // re-executed on the next start (see `Store::shutdown`).
    // Wait in parallel for all payload-builder workers and runtime-independent blocking
    // closures, plus all admitted blocking snap serving jobs, to exit before flushing
    // storage. Enforce both drain results at the flush boundary so `store.shutdown()`
    // never overlaps live blocking storage readers/builders.
    let (payload_drained, snap_drained, warm_start_drained) = tokio::join!(
        blockchain.cancel_and_drain_payload_builds(Duration::from_secs(5)),
        p2p_context.drain_snap_serving(Duration::from_secs(5)),
        blockchain.drain_warm_start_db_reads(Duration::from_secs(5)),
    );
    if !payload_drained {
        tracing::error!(
            "Active payload-building blocking work did not finish within shutdown drain budget; skipping database flush to avoid overlapping live storage access"
        );
    }
    if !snap_drained {
        tracing::error!(
            "Active snap-serving blocking work did not finish within shutdown drain budget; skipping database flush to avoid overlapping live storage access"
        );
    }
    if !warm_start_drained {
        tracing::warn!(
            "Active read-only warm-start DB reads did not finish within shutdown drain budget; proceeding with database durability flush"
        );
    }
    let store_shutdown_ok = if payload_drained && snap_drained {
        info!("Flushing database to disk...");
        match store.shutdown().await {
            Ok(()) => true,
            Err(err) => {
                error!("Failed to flush database on shutdown: {err}");
                false
            }
        }
    } else {
        false
    };
    let canonical_head = store.get_latest_block_number().unwrap_or(0);
    let durable_head = store
        .inline_merkle_v2_durable_head_block()
        .map(|(n, _, _)| n)
        .unwrap_or(canonical_head);
    info!(
        version = %get_client_version(),
        backend = if store.is_inline_merkle_v2() { "ethrexdb" } else { "rocksdb" },
        payload_drained,
        snap_drained,
        warm_start_drained,
        store_shutdown_ok,
        canonical_head,
        durable_head,
        lag_blocks = canonical_head.saturating_sub(durable_head),
        shutdown_duration_ms = shutdown_started.elapsed().as_millis() as u64,
        "Graceful shutdown storage drain/flush summary"
    );
    // Best-effort keys-only warm-start checkpoint *after* database durability succeeds,
    // strictly bounded by the remaining shutdown grace budget (capped at 2s) and coordinated
    // via an atomic commit-state handoff so a timed-out write never renames after exit.
    if store_shutdown_ok && !is_memory_datadir(datadir) {
        // Only clear crash-loop failure evidence on a clean user-initiated stop (SIGINT/SIGTERM)
        // when no fatal subsystem failure has been recorded (prevents a `tokio::select!` race
        // between a simultaneous fatal cancellation and SIGTERM from erasing crash-loop evidence).
        if clean_user_shutdown && ethrex::initializers::fatal_shutdown_cause().is_none() {
            ethrex::labs_self_heal::clear_boot_failures(datadir);
        }
        let total_grace = ethrex_rpc::AUTHRPC_MAX_SHUTDOWN_TIMEOUT + Duration::from_secs(5);
        let remaining = total_grace
            .saturating_sub(shutdown_started.elapsed())
            .min(Duration::from_secs(2));
        if remaining >= Duration::from_millis(50) {
            let _ = blockchain
                .checkpoint_warm_start_keys_until(std::time::Instant::now() + remaining)
                .await;
        }
    }
    if !is_memory_datadir(datadir) {
        let node_config_path = datadir.join("node_config.json");
        info!("Storing config at {:?}...", node_config_path);
        // Clone the current (possibly updated) record out and drop the guard.
        let record = {
            let guard = shared_local_node
                .read()
                .expect("shared_local_node poisoned");
            guard.record.clone()
        };
        let node_config = NodeConfigFile::new(peer_table, record).await;
        store_node_config_file(node_config, node_config_path);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    info!("Server shutting down!");
}

/// Builds the CPU profile report and writes it to `profile.pb` in the current directory.
#[cfg(feature = "cpu_profiling")]
fn write_cpu_profile(guard: pprof::ProfilerGuard<'_>) -> eyre::Result<()> {
    use pprof::protos::Message;

    let report = guard.report().build()?;
    let profile = report.pprof()?;
    let mut content = Vec::new();
    profile.encode(&mut content)?;
    std::fs::write("profile.pb", &content)?;
    info!("CPU profile written to profile.pb");
    Ok(())
}

/// Fetches the latest release version on github
/// Returns None if there was an error when requesting the latest version
async fn latest_release_version() -> Option<String> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }
    let client = reqwest::Client::new();
    let response = client
        .get(LATEST_VERSION_URL)
        .header("User-Agent", "ethrex")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        None
    } else {
        Some(
            response
                .json::<Release>()
                .await
                .ok()?
                .tag_name
                .trim_start_matches("v")
                .to_string(),
        )
    }
}

/// Reads current crate version
fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Returns true if the received latest version is higher than the current ethrex version
fn is_higher_than_current(latest_version: &str) -> bool {
    let current_version_numbers = current_version()
        .split(".")
        .map(|c| c.parse::<u64>().unwrap_or_default());
    let latest_version_numbers = latest_version
        .split(".")
        .map(|c| c.parse::<u64>().unwrap_or_default());
    for (current, latest) in current_version_numbers.zip(latest_version_numbers) {
        match current.cmp(&latest) {
            std::cmp::Ordering::Less => return true,
            std::cmp::Ordering::Equal => {}
            std::cmp::Ordering::Greater => return false,
        };
    }
    false
}

/// Checks if the latest released version is higher than the current version and emits an info log
/// Won't emit a log line if the current version is newer or equal, or if there was a problem reading either version
async fn check_version_update() {
    if let Some(latest_version) = latest_release_version().await
        && is_higher_than_current(&latest_version)
    {
        info!(
            "There is a newer ethrex version available, current version: {} vs latest version: {latest_version}",
            current_version()
        );
    }
}

/// Checks if there is a newer ethrex verison available every hour
async fn periodically_check_version_update() {
    let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
    loop {
        interval.tick().await;
        check_version_update().await;
    }
}

/// Resolves `TOKIO_WORKER_THREADS`: uses `default` when absent, and returns an error on zero or
/// unparseable values to match Tokio's own startup validation.
fn resolve_tokio_thread_count_override(
    raw: Result<String, std::env::VarError>,
    default: usize,
) -> eyre::Result<usize> {
    match raw {
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(std::env::VarError::NotUnicode(_)) => Err(eyre::eyre!(
            "TOKIO_WORKER_THREADS must be valid UTF-8 and a positive integer"
        )),
        Ok(value) => match value.parse::<usize>() {
            Ok(n) if (1..=ethrex::config::MAX_RUNTIME_THREADS).contains(&n) => Ok(n),
            _ => Err(eyre::eyre!(
                "invalid TOKIO_WORKER_THREADS={value:?}; expected an integer in 1..={}",
                ethrex::config::MAX_RUNTIME_THREADS
            )),
        },
    }
}

/// Resolves Rayon's thread-count override matching `rayon`'s own precedence:
/// `RAYON_NUM_THREADS` first (with `0` explicitly requesting automatic `auto_default` sizing
/// without consulting `RAYON_RS_NUM_CPUS`), then legacy `RAYON_RS_NUM_CPUS`, then an optional
/// `ethrex.toml` `[runtime].rayon_threads` value, otherwise `auto_default`.
fn resolve_rayon_thread_count(
    primary: Option<&str>,
    legacy: Option<&str>,
    config_value: Option<usize>,
    auto_default: usize,
) -> eyre::Result<usize> {
    let parse = |raw: Option<&str>| raw.and_then(|v| v.parse::<usize>().ok());
    let resolved = if let Some(n) = parse(primary) {
        if n == 0 { auto_default } else { n }
    } else if let Some(n) = parse(legacy) {
        if n == 0 { auto_default } else { n }
    } else {
        config_value.unwrap_or(auto_default)
    };
    if resolved == 0 || resolved > ethrex::config::MAX_RUNTIME_THREADS {
        return Err(eyre::eyre!(
            "invalid Rayon thread count {resolved}; expected an integer in 1..={}",
            ethrex::config::MAX_RUNTIME_THREADS
        ));
    }
    Ok(resolved)
}

#[cfg(test)]
fn resolve_rayon_thread_count_override(
    primary: Option<&str>,
    legacy: Option<&str>,
    default: usize,
) -> usize {
    resolve_rayon_thread_count(primary, legacy, None, default)
        .expect("valid test rayon thread count")
}

/// Default global Rayon worker count: bounded by the fast/P-core CPU budget (`1..=16`) so hybrid
/// NUCs avoid spawning extra Rayon workers beyond their P-core capacity and high-core servers do
/// not oversubscribe SMT threads alongside dedicated merkle, warming, and Tokio pools.
fn default_rayon_threads(fast_cpus: usize) -> usize {
    fast_cpus.clamp(1, 16)
}

/// Default Tokio multi-thread worker count: bounded to `2..=8` (`fast_cpus / 2`) since Engine API
/// executes on its dedicated `block_executor` thread and CPU-heavy RPC runs on `spawn_blocking`,
/// avoiding excess idle async worker threads alongside execution, merkle, and warming pools.
fn default_tokio_threads(fast_cpus: usize) -> usize {
    (fast_cpus / 2).clamp(2, 8)
}

fn main() -> eyre::Result<()> {
    let _ = ethrex_metrics::init_boot_instant();
    let (CLI { opts, command, .. }, runtime_config) = CLI::parse_with_config()?;

    let fast_cpus = ethrex_common::utils::effective_fast_cpus();
    let rayon_threads = resolve_rayon_thread_count(
        std::env::var("RAYON_NUM_THREADS").ok().as_deref(),
        std::env::var("RAYON_RS_NUM_CPUS").ok().as_deref(),
        runtime_config.as_ref().and_then(|r| r.rayon_threads),
        default_rayon_threads(fast_cpus),
    )?;
    let tokio_threads = resolve_tokio_thread_count_override(
        std::env::var("TOKIO_WORKER_THREADS"),
        runtime_config
            .as_ref()
            .and_then(|r| r.tokio_threads)
            .unwrap_or_else(|| default_tokio_threads(fast_cpus)),
    )?;

    // Cap registered global Rayon workers to match `default_rayon_threads`'s upper bound so a
    // high `RAYON_NUM_THREADS` override cannot starve persistent `merkle-worker` or `shard-read`
    // threads of process-wide inline batched-read slots.
    const MAX_REGISTERED_RAYON_WORKERS: usize = 16;

    let resolved_implicit_ethrexdb = command.is_none()
        && opts.storage_backend.is_none()
        && resolve_implicit_l1_is_ethrexdb(&opts);
    let register_rocksdb_batched_reads = should_register_rocksdb_batched_reads(
        opts.storage_backend,
        command.is_some(),
        resolved_implicit_ethrexdb,
    );

    if register_rocksdb_batched_reads {
        // Register LEVM's process-lifetime warming workers (`read-ahead` and `warm-rewarm`) for
        // inline RocksDB batched reads (`io_uring`) before any pool can be lazily initialized.
        ethrex_vm::set_persistent_worker_start_hook(|| {
            ethrex_storage::read_batches_on_this_thread();
        });
    }

    let mut rayon_builder = rayon::ThreadPoolBuilder::new()
        .num_threads(rayon_threads)
        .thread_name(|i| format!("rayon-worker-{i}"));
    if register_rocksdb_batched_reads {
        rayon_builder = rayon_builder.start_handler(|i| {
            if i < MAX_REGISTERED_RAYON_WORKERS {
                ethrex_storage::read_batches_on_this_thread();
            }
        });
    }
    rayon_builder
        .build_global()
        .context("failed to build rayon threadpool")?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(tokio_threads)
        .enable_all()
        .build()?;

    runtime.block_on(async_main(opts, command, rayon_threads, tokio_threads))
}

async fn async_main(
    opts: ethrex::cli::Options,
    command: Option<ethrex::cli::Subcommand>,
    rayon_threads: usize,
    tokio_threads: usize,
) -> eyre::Result<()> {
    if let Some(subcommand) = command {
        return subcommand.run(&opts).await;
    }

    let (log_filter_handler, _guard) = init_tracing(&opts);

    #[cfg(feature = "cpu_profiling")]
    let profiler_guard = {
        let guard = pprof::ProfilerGuardBuilder::default()
            .frequency(1000)
            .build()
            .expect("failed to build CPU profiler");
        info!("CPU profiling enabled (1000 Hz), will write profile.pb at shutdown");
        guard
    };

    info!(
        "ethrex version: {} (rayon_threads={rayon_threads}, tokio_threads={tokio_threads})",
        get_client_version()
    );
    tokio::spawn(periodically_check_version_update());

    let (
        datadir,
        _datadir_lock,
        cancel_token,
        authrpc_done,
        peer_table,
        shared_local_node,
        store,
        blockchain,
        p2p_context,
    ) = init_l1(opts, Some(log_filter_handler)).await?;

    let mut signal_terminate = signal(SignalKind::terminate())?;

    log_global_allocator();

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            server_shutdown(&datadir, &cancel_token, &authrpc_done, peer_table, shared_local_node, &store, &blockchain, &p2p_context, true).await;
        }
        _ = signal_terminate.recv() => {
            server_shutdown(&datadir, &cancel_token, &authrpc_done, peer_table, shared_local_node, &store, &blockchain, &p2p_context, true).await;
        }
        // A fatal subsystem (e.g. the RPC server) cancels the token to abort the node.
        _ = cancel_token.cancelled() => {
            server_shutdown(&datadir, &cancel_token, &authrpc_done, peer_table, shared_local_node, &store, &blockchain, &p2p_context, false).await;
        }
    }

    #[cfg(feature = "cpu_profiling")]
    if let Err(e) = write_cpu_profile(profiler_guard) {
        tracing::error!("Failed to write CPU profile: {e}");
    }

    // A shutdown initiated by a failing subsystem exits non-zero so orchestrators
    // (systemd `Restart=on-failure`, Docker restart policies) can tell a crashed node
    // from a clean signal-triggered stop.
    if let Some(cause) = ethrex::initializers::fatal_shutdown_cause() {
        return Err(eyre::eyre!(
            "node shut down after a fatal subsystem failure: {cause}"
        ));
    }

    Ok(())
}

/// Resolves whether an L1 startup with omitted `--storage-backend` will open EthrexDB using
/// the exact effective network-scoped datadir and `resolve_l1_storage_policy` rules. Falls back
/// conservatively to `false` (preserving RocksDB registration) on any error.
fn resolve_implicit_l1_is_ethrexdb(opts: &ethrex::cli::Options) -> bool {
    let network = ethrex::initializers::get_network(opts);
    let Ok(genesis) = network.get_genesis() else {
        return false;
    };
    let effective_datadir = ethrex::cli::compute_effective_datadir_with_genesis(
        &opts.datadir,
        &network,
        &genesis,
        opts.dev,
    );
    ethrex::labs_self_heal::resolve_l1_storage_policy(
        &effective_datadir,
        is_memory_datadir(&effective_datadir),
        None,
        &opts.syncmode,
        opts.dev,
    )
    .is_ok_and(|policy| policy.backend == "ethrexdb")
}

/// Returns whether global Rayon and persistent VM warming workers should register for inline
/// RocksDB `io_uring` batched reads at process startup. When `ethrexdb` is selected (explicitly
/// or via the resolved L1 storage policy), state I/O runs through EthrexDB's own `io_uring`
/// worker pool and RocksDB serves only archival metadata via point reads without `io_uring`, so
/// registering 16+ Rayon/VM threads for RocksDB `io_uring` would only consume unused slots.
fn should_register_rocksdb_batched_reads(
    storage_backend: Option<ethrex::cli::StorageBackendArg>,
    has_subcommand: bool,
    resolved_implicit_l1_ethrexdb: bool,
) -> bool {
    match storage_backend {
        Some(ethrex::cli::StorageBackendArg::Rocksdb) => true,
        Some(ethrex::cli::StorageBackendArg::Ethrexdb) => false,
        None => has_subcommand || !resolved_implicit_l1_ethrexdb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rocksdb_batched_read_registration_skips_ethrexdb_and_preserves_rocksdb() {
        use ethrex::cli::StorageBackendArg;

        // Explicit backend selection always wins.
        assert!(!should_register_rocksdb_batched_reads(
            Some(StorageBackendArg::Ethrexdb),
            false,
            false,
        ));
        assert!(!should_register_rocksdb_batched_reads(
            Some(StorageBackendArg::Ethrexdb),
            true,
            false,
        ));
        assert!(should_register_rocksdb_batched_reads(
            Some(StorageBackendArg::Rocksdb),
            false,
            true,
        ));

        // Omitted backend defers to the resolved L1 storage policy (and preserves RocksDB
        // registration for subcommands whose backend is resolved per subcommand).
        assert!(!should_register_rocksdb_batched_reads(None, false, true));
        assert!(should_register_rocksdb_batched_reads(None, false, false));
        assert!(should_register_rocksdb_batched_reads(None, true, true));
    }

    #[test]
    fn thread_count_defaults_and_overrides_are_bounded() {
        assert_eq!(default_rayon_threads(1), 1);
        assert_eq!(default_rayon_threads(12), 12);
        assert_eq!(default_rayon_threads(32), 16);

        assert_eq!(default_tokio_threads(1), 2);
        assert_eq!(default_tokio_threads(12), 6);
        assert_eq!(default_tokio_threads(32), 8);

        assert_eq!(
            resolve_tokio_thread_count_override(Err(std::env::VarError::NotPresent), 12).unwrap(),
            12
        );
        assert_eq!(
            resolve_tokio_thread_count_override(Ok("24".to_string()), 12).unwrap(),
            24
        );
        assert!(resolve_tokio_thread_count_override(Ok(" 24 ".to_string()), 12).is_err());
        assert!(resolve_tokio_thread_count_override(Ok(String::new()), 12).is_err());
        assert!(resolve_tokio_thread_count_override(Ok("0".to_string()), 12).is_err());
        assert!(resolve_tokio_thread_count_override(Ok("invalid".to_string()), 12).is_err());

        assert_eq!(resolve_rayon_thread_count_override(None, None, 12), 12);
        assert_eq!(resolve_rayon_thread_count_override(None, Some("1"), 12), 1);
        assert_eq!(
            resolve_rayon_thread_count_override(Some("0"), Some("3"), 12),
            12
        );
        assert_eq!(
            resolve_rayon_thread_count_override(Some(" 32 "), Some("4"), 12),
            4
        );
        assert_eq!(
            resolve_rayon_thread_count_override(Some("invalid"), Some("3"), 12),
            3
        );
        assert_eq!(
            resolve_rayon_thread_count_override(Some("8"), Some("3"), 12),
            8
        );

        // Runtime TOML config sits below env vars and above auto defaults, while
        // `RAYON_NUM_THREADS=0` still explicitly resets to auto sizing.
        assert_eq!(
            resolve_rayon_thread_count(None, None, Some(6), 12).unwrap(),
            6
        );
        assert_eq!(
            resolve_rayon_thread_count(Some("8"), None, Some(6), 12).unwrap(),
            8
        );
        assert_eq!(
            resolve_rayon_thread_count(None, Some("5"), Some(6), 12).unwrap(),
            5
        );
        assert_eq!(
            resolve_rayon_thread_count(Some("0"), None, Some(6), 12).unwrap(),
            12
        );
        assert!(resolve_rayon_thread_count(Some("5000"), None, None, 12).is_err());
        assert!(resolve_rayon_thread_count(None, Some("5000"), None, 12).is_err());
        assert!(resolve_tokio_thread_count_override(Ok("5000".to_string()), 12).is_err());
    }
}
