#![recursion_limit = "256"]

use ethrex::{
    cli::CLI,
    initializers::{init_l1, init_tracing},
    utils::{
        NodeConfigFile, get_client_version, is_memory_datadir, stop_discovery_at_shutdown,
        store_node_config_file,
    },
};
use ethrex_blockchain::Blockchain;
use ethrex_p2p::{peer_table::PeerTable, types::SharedLocalNode};
use ethrex_storage::Store;
use eyre::Context as _;
use serde::Deserialize;
use std::{path::Path, sync::Arc, time::Duration};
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
// to jemalloc purge calls, measured via perf profiling on mainnet blocks). On Linux, also
// enable transparent huge pages for jemalloc metadata and extents to cut dTLB pressure on
// multi-GiB RocksDB/FlatStateCache heaps without increasing peak RSS.
#[cfg(all(
    feature = "jemalloc",
    not(feature = "jemalloc_profiling"),
    target_os = "linux"
))]
const MALLOC_CONF_STR: &core::ffi::CStr =
    c"background_thread:true,dirty_decay_ms:30000,muzzy_decay_ms:30000,metadata_thp:auto,thp:always";

#[cfg(all(
    feature = "jemalloc",
    not(feature = "jemalloc_profiling"),
    not(target_os = "linux"),
    not(target_env = "msvc")
))]
const MALLOC_CONF_STR: &core::ffi::CStr =
    c"background_thread:true,dirty_decay_ms:30000,muzzy_decay_ms:30000";

#[cfg(all(
    feature = "jemalloc",
    not(feature = "jemalloc_profiling"),
    not(target_env = "msvc")
))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "malloc_conf")]
pub static malloc_conf: MallocConf = MallocConf(MALLOC_CONF_STR.as_ptr());

// This could be also enabled via `MALLOC_CONF` env var, but for consistency with the previous jemalloc feature
// usage, we keep it in the code and enable the profiling feature only with the `jemalloc_profiling` feature flag.
#[cfg(all(feature = "jemalloc_profiling", target_os = "linux"))]
const MALLOC_CONF_PROF_STR: &core::ffi::CStr = c"prof:true,prof_active:true,lg_prof_sample:19,background_thread:true,dirty_decay_ms:30000,muzzy_decay_ms:30000,metadata_thp:auto,thp:always";

#[cfg(all(
    feature = "jemalloc_profiling",
    not(target_os = "linux"),
    not(target_env = "msvc")
))]
const MALLOC_CONF_PROF_STR: &core::ffi::CStr =
    c"prof:true,prof_active:true,lg_prof_sample:19,background_thread:true,dirty_decay_ms:30000,muzzy_decay_ms:30000";

#[cfg(all(feature = "jemalloc_profiling", not(target_env = "msvc")))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "malloc_conf")]
pub static malloc_conf: MallocConf = MallocConf(MALLOC_CONF_PROF_STR.as_ptr());

#[allow(clippy::too_many_arguments)]
async fn server_shutdown(
    datadir: &Path,
    cancel_token: &CancellationToken,
    authrpc_shutdown: &ethrex_rpc::AuthRpcShutdownHandle,
    peer_table: PeerTable,
    shared_local_node: SharedLocalNode,
    store: &Store,
    blockchain: &Arc<Blockchain>,
    p2p_context: &ethrex_p2p::network::P2PContext,
    resolved_backend: &'static str,
    clean_user_shutdown: bool,
) -> bool {
    info!("Server shut down started...");
    let shutdown_started = std::time::Instant::now();
    // Close warm-start admission and stop accepting new Engine API connections/requests
    // synchronously on SIGTERM BEFORE awaiting payload-builder async mutexes, so in-flight
    // `engine_newPayload` calls drain cleanly while background work unwinds in parallel.
    blockchain.begin_warm_start_shutdown();
    cancel_token.cancel();
    p2p_context.begin_snap_serving_shutdown();
    blockchain.begin_payload_build_shutdown().await;
    // Wait for Auth-RPC (bounded connection drain, handler cancellation, detached
    // `engine_newPayload` classifier + admitted store-write drain, synchronous `block_executor`
    // drain, and runtime teardown) to finish before flushing and closing the database, without
    // waiting behind stalled public HTTP/WS connections.
    let authrpc_finished = tokio::time::timeout(
        ethrex_rpc::AUTHRPC_MAX_SHUTDOWN_TIMEOUT,
        authrpc_shutdown.wait(),
    )
    .await
    .is_ok();
    let authrpc_drained = authrpc_finished && authrpc_shutdown.drained_cleanly();
    if !authrpc_drained {
        tracing::error!(
            authrpc_finished,
            "Auth-RPC handlers/executors did not finish within shutdown drain budget; skipping database flush to avoid overlapping live storage access"
        );
    }
    // No block is imported any more: stop the witness builds before the store shuts down, so
    // none writes to it afterwards. A build already running finishes first.
    let witness_blockchain = Arc::clone(blockchain);
    if let Err(err) =
        tokio::task::spawn_blocking(move || witness_blockchain.shutdown_witness_worker()).await
    {
        error!("Failed to stop the execution witness builds: {err}");
    }
    // Drain the persist worker, force-flush the block-data buffer, and fsync the
    // DB. Without this an abrupt exit (e.g. `docker restart -t 0`) loses the
    // buffered block-data tail and leaves the DB needing WAL recovery on next
    // start. In-memory trie diff-layers are intentionally left uncommitted and
    // re-executed on the next start (see `Store::shutdown`).
    // Wait in parallel for all payload-builder workers and runtime-independent blocking
    // closures, plus all admitted blocking snap serving jobs, to exit before flushing
    // storage. Enforce Auth-RPC, payload-builder, and snap-serving drain results at the
    // flush boundary so `store.shutdown()` does not overlap those drained subsystems.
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
    let store_shutdown_ok = if authrpc_drained && payload_drained && snap_drained {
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
        backend = resolved_backend,
        authrpc_drained,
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
    stop_discovery_at_shutdown(p2p_context, &shared_local_node).await;
    if !is_memory_datadir(datadir) {
        let node_config_path = datadir.join("node_config.json");
        info!("Storing config at {:?}...", node_config_path);
        let config = NodeConfigFile::new(peer_table, &shared_local_node).await;
        store_node_config_file(config, node_config_path);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    info!("Server shutting down!");
    store_shutdown_ok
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

use ethrex::config::{
    default_rayon_threads, default_tokio_threads, resolve_rayon_thread_count,
    resolve_tokio_thread_count_override,
};

#[cfg(test)]
fn resolve_rayon_thread_count_override(
    primary: Option<&str>,
    legacy: Option<&str>,
    default: usize,
) -> usize {
    resolve_rayon_thread_count(primary, legacy, None, default)
        .expect("valid test rayon thread count")
}

fn main() -> eyre::Result<()> {
    let _ = ethrex_metrics::init_boot_instant();
    let (CLI { opts, command, .. }, runtime_config) = CLI::parse_with_config()?;

    // Offline snapshots must never start networking, migrate a datadir or load node keys.
    #[cfg(feature = "ethrexdb")]
    if let Some(ethrex::cli::Subcommand::Clone(command)) = command {
        return command.run().map_err(|err| eyre::eyre!("{err:#}"));
    }

    // Dispatch synchronous read-only `ethrex doctor` BEFORE Rayon/Tokio threadpool setup so
    // invalid runtime env vars (`TOKIO_WORKER_THREADS=0`, excessive `RAYON_NUM_THREADS`, etc.)
    // are reported cleanly inside `doctor`'s structured report (including `--json`).
    if let Some(ethrex::cli::Subcommand::Doctor {
        datadir,
        json,
        resolved_config,
        ..
    }) = command
    {
        return ethrex::doctor::run_doctor(ethrex::doctor::DoctorInputs {
            effective_opts: opts,
            doctor_datadir: datadir,
            config_status: resolved_config,
            runtime_config,
            json,
        });
    }

    // Apply typed `[storage.ethrexdb]` process-wide defaults before any execution or storage work
    // begins (explicit `ETHREX_IRA_ARENA` / `ETHREXDB_TIGHT_STREAM` env vars still take precedence).
    if let Some(ira_arena) = opts.ethrexdb_config.ira_arena {
        ethrex_storage::set_ira_arena_default(ira_arena);
    }
    if let Some(tight_stream) = opts.ethrexdb_config.tight_stream {
        ethrex_vm::set_ethrexdb_tight_stream_default(tight_stream);
    }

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

    // Install SIGTERM handling BEFORE `init_l1` so an overlapping rollout termination arriving
    // while RPC/P2P are still initializing is queued for graceful `server_shutdown()` instead of
    // killing the process with the default signal disposition.
    let mut signal_terminate = signal(SignalKind::terminate())?;

    let (
        datadir,
        _datadir_lock,
        cancel_token,
        authrpc_shutdown,
        peer_table,
        shared_local_node,
        store,
        blockchain,
        p2p_context,
        resolved_backend,
    ) = init_l1(opts, Some(log_filter_handler)).await?;

    log_global_allocator();

    let store_shutdown_ok = tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            server_shutdown(&datadir, &cancel_token, &authrpc_shutdown, peer_table, shared_local_node, &store, &blockchain, &p2p_context, resolved_backend, true).await
        }
        _ = signal_terminate.recv() => {
            server_shutdown(&datadir, &cancel_token, &authrpc_shutdown, peer_table, shared_local_node, &store, &blockchain, &p2p_context, resolved_backend, true).await
        }
        // A fatal subsystem (e.g. the RPC server) cancels the token to abort the node.
        _ = cancel_token.cancelled() => {
            server_shutdown(&datadir, &cancel_token, &authrpc_shutdown, peer_table, shared_local_node, &store, &blockchain, &p2p_context, resolved_backend, false).await
        }
    };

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

    if !store_shutdown_ok {
        return Err(eyre::eyre!(
            "node shutdown failed to flush {resolved_backend} database durability barrier"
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
    ethrex::labs_self_heal::resolve_l1_storage_policy_with_config(
        &effective_datadir,
        is_memory_datadir(&effective_datadir),
        None,
        &opts.syncmode,
        opts.dev,
        &opts.self_heal_config,
    )
    .is_ok_and(|policy| ethrex::labs_self_heal::is_ethrexdb_backend(policy.backend))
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
        Some(
            ethrex::cli::StorageBackendArg::Ethrexdb | ethrex::cli::StorageBackendArg::EthrexdbPure,
        ) => false,
        None => has_subcommand || !resolved_implicit_l1_ethrexdb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node that keeps nothing on disk has no config to store at shutdown,
    /// but its discovery must stop all the same.
    #[tokio::test]
    async fn shutdown_stops_discovery_of_an_in_memory_node() {
        use clap::Parser as _;
        use std::{future::Future, task::Poll};

        let dir = tempfile::tempdir().unwrap();
        let datadir = dir.path().join("memory");
        let jwt_secret = dir.path().join("jwt.hex");
        let cli = CLI::parse_from([
            "ethrex",
            "--network",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/genesis/l1.json"
            ),
            "--datadir",
            datadir.to_str().unwrap(),
            "--authrpc.jwtsecret",
            jwt_secret.to_str().unwrap(),
            "--http.addr",
            "127.0.0.1",
            "--http.port",
            "0",
            "--authrpc.addr",
            "127.0.0.1",
            "--authrpc.port",
            "0",
            "--p2p.addr",
            "127.0.0.1",
            "--p2p.port",
            "0",
            "--discovery.port",
            "0",
        ]);
        let (
            datadir,
            _datadir_lock,
            cancel_token,
            authrpc_shutdown,
            peer_table,
            shared_local_node,
            store,
            blockchain,
            p2p_context,
            resolved_backend,
        ) = init_l1(cli.opts, None).await.unwrap();
        assert!(is_memory_datadir(&datadir));

        server_shutdown(
            &datadir,
            &cancel_token,
            &authrpc_shutdown,
            peer_table,
            shared_local_node.clone(),
            &store,
            &blockchain,
            &p2p_context,
            resolved_backend,
            true,
        )
        .await;

        // Polled once: only a server that has already exited can answer.
        let mut stopped = std::pin::pin!(p2p_context.stop_discovery(Duration::from_secs(5)));
        let stopped = std::future::poll_fn(|cx| Poll::Ready(stopped.as_mut().poll(cx))).await;
        assert_eq!(
            stopped,
            Poll::Ready(true),
            "discovery must have stopped already"
        );
        let last = shared_local_node.load();
        shared_local_node
            .edit_record(&p2p_context.signer, |entries| {
                assert!(entries.set_extra_int(b"cgc", 1));
            })
            .unwrap();
        assert!(
            Arc::ptr_eq(&shared_local_node.load(), &last),
            "the record must be final after shutdown"
        );
        assert!(!datadir.exists(), "nothing may be written to disk");
    }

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
        assert!(!should_register_rocksdb_batched_reads(
            Some(StorageBackendArg::EthrexdbPure),
            false,
            false,
        ));
        assert!(!should_register_rocksdb_batched_reads(
            Some(StorageBackendArg::EthrexdbPure),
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
