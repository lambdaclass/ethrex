//! Read-only, non-destructive host, storage, and configuration diagnostics (`ethrex doctor`).
//!
//! `ethrex doctor` never mutates, migrates, locks, or writes inside the target datadir (or any
//! temporary file on disk). Exit code is `0` when all checks pass or produce warnings only, and
//! non-zero only on hard errors (such as an invalid `--config` file, invalid effective storage /
//! self-heal / runtime env vars, an unreadable custom genesis, an unsupported storage backend,
//! an unwritable/non-directory datadir, or an explicitly forced Linux `io_uring` backend on a
//! kernel where `io_uring` is disabled).

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

use ethrex_config::networks::{Network, PublicNetwork};
use ethrex_p2p::sync::SyncMode;
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME, EthrexDbConfig,
    EthrexDbIoBackend, HostMemoryInfo, IoUringProbeStatus,
};
use serde::Serialize;

use crate::{
    cli::{
        Options, StorageBackendArg, compute_effective_datadir,
        compute_effective_datadir_with_genesis,
    },
    config::{
        DeprecatedEnvReport, RuntimeConfig, default_rayon_threads, default_tokio_threads,
        inspect_deprecated_env_vars, resolve_rayon_thread_count,
        resolve_tokio_thread_count_override,
    },
    initializers::{
        assess_legacy_datadir_migration_readonly, get_network,
        validate_external_code_slab_collisions_with_stream_and_opts, validate_l1_network_addrs,
        validate_reserved_identity_and_ipc_paths_readonly, validate_stream_socket_paths_readonly,
    },
    labs_self_heal::{
        DatadirTransitionAssessment, ExpectedDbIdentity, assess_datadir_transition_readonly,
        is_ethrexdb_backend, resolve_l1_storage_policy_with_config,
    },
    utils::is_memory_datadir,
};

/// Minimum recommended open-file-descriptor limit (`RLIMIT_NOFILE`) for Snap Sync.
pub const RECOMMENDED_MIN_NOFILE: u64 = 4096;
/// Minimum recommended free disk space for Ethereum Mainnet (220 GiB).
pub const RECOMMENDED_MAINNET_FREE_DISK_BYTES: u64 = 220 * 1024 * 1024 * 1024;
/// Upper bound of the `SIGMA`-class constrained RAM profile (32 GiB).
pub const SIGMA_MEMORY_CEILING_BYTES: u64 = 32 * 1024 * 1024 * 1024;
/// Minimum RAM threshold below which Mainnet execution risks OOM pressure (16 GiB).
pub const MIN_RECOMMENDED_MEMORY_BYTES: u64 = 16 * 1024 * 1024 * 1024;

const GIB_F64: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB_F64: f64 = 1024.0 * 1024.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Error,
}

impl CheckStatus {
    const fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub name: &'static str,
    pub status: CheckStatus,
    pub summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FdLimits {
    /// `None` means `unlimited`.
    pub soft: Option<u64>,
    /// `None` means `unlimited`.
    pub hard: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactStatus {
    pub name: &'static str,
    pub path: String,
    pub exists: bool,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CpuMemorySnapshot {
    pub effective_fast_cpus: usize,
    pub logical_cpus: usize,
    pub affinity_mask: Option<String>,
    pub physical_ram_bytes: Option<u64>,
    pub cgroup_ram_limit_bytes: Option<u64>,
    pub effective_ram_bytes: Option<u64>,
    pub profile: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct DatadirSnapshot {
    pub base_datadir: String,
    pub effective_datadir: String,
    pub in_memory: bool,
    pub exists: bool,
    pub writable: Option<bool>,
    pub free_disk_bytes: Option<u64>,
    pub total_disk_bytes: Option<u64>,
    pub artifacts: Vec<ArtifactStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub healthy: bool,
    pub hard_errors: usize,
    pub warnings: usize,
    pub cpu_memory: CpuMemorySnapshot,
    pub fd_limits: Option<FdLimits>,
    pub datadir: DatadirSnapshot,
    pub deprecated_env_vars: DeprecatedEnvReport,
    pub checks: Vec<DoctorCheck>,
}

/// Result of validating `--config` prior to running `ethrex doctor` (captured instead of aborting
/// early so `ethrex doctor --json` always emits a complete structured report before exiting
/// non-zero on hard errors).
#[derive(Debug, Clone, Default)]
pub enum DoctorConfigStatus {
    #[default]
    None,
    Valid {
        path: PathBuf,
    },
    Error {
        summary: String,
        details: Vec<String>,
    },
}

/// Inputs collected from CLI parsing for `ethrex doctor`.
#[derive(Debug, Clone)]
pub struct DoctorInputs {
    pub effective_opts: Options,
    pub doctor_datadir: Option<PathBuf>,
    pub config_status: DoctorConfigStatus,
    pub runtime_config: Option<RuntimeConfig>,
    pub json: bool,
}

/// Effective EthrexDB I/O mode resolved strictly as `env > ethrex.toml > auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffectiveIoSelection {
    AutoUringBuffered,
    UringBufferedExplicit,
    UringDirect,
    Posix,
}

impl EffectiveIoSelection {
    const fn as_str(self) -> &'static str {
        match self {
            Self::AutoUringBuffered => "auto (uring-buffered with posix fallback)",
            Self::UringBufferedExplicit => "uring-buffered",
            Self::UringDirect => "uring-direct",
            Self::Posix => "posix",
        }
    }

    const fn explicitly_requires_uring(self) -> bool {
        matches!(self, Self::UringBufferedExplicit | Self::UringDirect)
    }
}

/// Runs `ethrex doctor`, prints either human-readable text or JSON to stdout, and returns an error
/// only if one or more hard errors were detected.
pub fn run_doctor(inputs: DoctorInputs) -> eyre::Result<()> {
    let report = collect_doctor_report(&inputs);
    if inputs.json {
        let rendered = serde_json::to_string_pretty(&report)?;
        println!("{rendered}");
    } else {
        print!("{}", format_human_report(&report));
    }

    if report.hard_errors > 0 {
        eyre::bail!(
            "ethrex doctor found {} hard error(s) and {} warning(s)",
            report.hard_errors,
            report.warnings
        );
    }
    Ok(())
}

/// Pure report collection separated from stdout/exit handling for deterministic unit testing.
pub fn collect_doctor_report(inputs: &DoctorInputs) -> DoctorReport {
    let mut checks = Vec::with_capacity(6);
    let effective_opts = &inputs.effective_opts;
    let ethrexdb_cfg = &effective_opts.ethrexdb_config;

    let effective_fast_cpus = ethrex_common::utils::effective_fast_cpus();
    let logical_cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);

    // Resolve effective EthrexDB cache, I/O backend, storage backend, self-heal policy, and
    // runtime thread counts using the SAME precedence and validation rules as startup (`init_l1`
    // and `main`), strictly read-only.
    let mut config_errors: Vec<String> = Vec::new();
    let mut config_warnings: Vec<String> = Vec::new();
    let mut config_details: Vec<String> = Vec::new();

    match &inputs.config_status {
        DoctorConfigStatus::None => {}
        DoctorConfigStatus::Valid { path } => {
            config_details.push(format!("path: {}", path.display()));
        }
        DoctorConfigStatus::Error { summary, details } => {
            config_errors.push(summary.clone());
            config_errors.extend(details.iter().cloned());
        }
    }

    // Validate runtime thread overrides BEFORE any genesis hashing so invalid/excessive
    // `RAYON_NUM_THREADS` / `TOKIO_WORKER_THREADS` are reported cleanly without ever initializing
    // the global Rayon pool.
    match resolve_rayon_thread_count(
        std::env::var("RAYON_NUM_THREADS").ok().as_deref(),
        std::env::var("RAYON_RS_NUM_CPUS").ok().as_deref(),
        inputs.runtime_config.as_ref().and_then(|r| r.rayon_threads),
        default_rayon_threads(effective_fast_cpus),
    ) {
        Ok(n) => config_details.push(format!("runtime.rayon_threads (effective): {n}")),
        Err(err) => config_errors.push(format!("{err:#}")),
    }
    match resolve_tokio_thread_count_override(
        std::env::var("TOKIO_WORKER_THREADS"),
        inputs
            .runtime_config
            .as_ref()
            .and_then(|r| r.tokio_threads)
            .unwrap_or_else(|| default_tokio_threads(effective_fast_cpus)),
    ) {
        Ok(n) => config_details.push(format!("runtime.tokio_threads (effective): {n}")),
        Err(err) => config_errors.push(format!("{err:#}")),
    }

    // Detect when Clap parsing failed and populated an empty `Options::default()` fallback so we
    // avoid emitting fabricated secondary listener/datadir/migration diagnostics from empty fields.
    let clap_fallback_empty_opts = matches!(inputs.config_status, DoctorConfigStatus::Error { .. })
        && effective_opts.http_addr.is_empty();

    // Resolve network, genesis, and effective datadir up front (read-only).
    // Compute the genesis block hash inside a dedicated 1-thread scoped Rayon pool so doctor
    // NEVER triggers lazy initialization of the global Rayon pool (which could fail/panic under
    // excessive `RAYON_NUM_THREADS`).
    let base_datadir = inputs
        .doctor_datadir
        .clone()
        .unwrap_or_else(|| effective_opts.datadir.clone());
    let network = get_network(effective_opts);
    let genesis_result = if clap_fallback_empty_opts {
        None
    } else {
        Some(network.get_genesis())
    };
    let (effective_datadir, expected_identity, genesis_err) = match &genesis_result {
        Some(Ok(genesis)) => match compute_genesis_hash_isolated(genesis) {
            Ok(genesis_hash) => (
                compute_effective_datadir_with_genesis(
                    &base_datadir,
                    &network,
                    genesis,
                    effective_opts.dev,
                ),
                Some(ExpectedDbIdentity {
                    chain_id: genesis.config.chain_id,
                    genesis_hash,
                    sync_mode: if effective_opts.dev {
                        "dev"
                    } else if effective_opts.syncmode == SyncMode::Full {
                        "full"
                    } else {
                        "snap"
                    },
                }),
                None,
            ),
            Err(err) => (
                compute_effective_datadir_with_genesis(
                    &base_datadir,
                    &network,
                    genesis,
                    effective_opts.dev,
                ),
                None,
                Some(err),
            ),
        },
        Some(Err(err)) => (
            compute_effective_datadir(&base_datadir, &network, effective_opts.dev),
            None,
            Some(format!(
                "failed to load genesis for network {network}: {err}"
            )),
        ),
        None => (base_datadir.clone(), None, None),
    };
    let in_memory = is_memory_datadir(&base_datadir) || is_memory_datadir(&effective_datadir);

    if let Some(err) = genesis_err {
        config_errors.push(err);
    }

    // Validate pure in-memory RPC / WebSocket / P2P listener & address-family configuration
    // (same checks as `init_l1`, strictly zero socket binds or filesystem writes).
    if !clap_fallback_empty_opts && let Err(err) = validate_l1_network_addrs(effective_opts) {
        config_errors.push(format!("{err:#}"));
    }

    // Validate effective EthrexDB I/O env + TOML settings strictly when the `ethrexdb` feature is
    // compiled in (matching `ethrex_storage::validate_ethrexdb_io_config`, which is a no-op on
    // builds without `ethrexdb`).
    let effective_io = if cfg!(feature = "ethrexdb") {
        let env_io_res = read_env_utf8_strict("ETHREXDB_IO_BACKEND");
        let env_direct_res = read_env_utf8_strict("ETHREXDB_DIRECT_IO");
        match (env_io_res, env_direct_res) {
            (Ok(env_io), Ok(env_direct)) => {
                match resolve_effective_io_selection(
                    env_io.as_deref(),
                    env_direct.as_deref(),
                    ethrexdb_cfg,
                ) {
                    Ok(mode) => {
                        if let Err(err) = ethrex_storage::validate_ethrexdb_io_config(ethrexdb_cfg)
                        {
                            config_errors.push(format!("{err}"));
                        }
                        Some(mode)
                    }
                    Err(err) => {
                        config_errors.push(err);
                        None
                    }
                }
            }
            (Err(e), _) | (_, Err(e)) => {
                config_errors.push(e);
                None
            }
        }
    } else {
        None
    };

    // A database that this release cannot read: startup takes it out of the way.
    let mut legacy_datadir = false;
    let mut unread_base = false;
    if !clap_fallback_empty_opts
        && !in_memory
        && let Some(identity) = expected_identity.as_ref()
    {
        let found =
            crate::legacy_datadir::LegacyDatadirPolicy::resolve(&effective_opts.self_heal_config)
                .and_then(|policy| {
                    let plan = crate::legacy_datadir::plan(&effective_datadir, identity, policy)?;
                    let base = !effective_opts.no_migrate
                        && crate::legacy_datadir::unread_base(
                            &base_datadir,
                            &effective_datadir,
                            policy,
                        )?;
                    Ok((plan, base))
                });
        match found {
            Ok((plan, base)) => {
                unread_base = base;

                legacy_datadir = plan.is_some();
                config_warnings.extend(plan.map(|plan| plan.describe_plan()));
            }
            Err(err) => config_errors.push(format!("legacy datadir check failed: {err}")),
        }
        if unread_base {
            config_warnings.push(format!(
                "{} has a database of an older ethrex that used RocksDB; startup will leave it there and sync again in {}",
                base_datadir.display(),
                effective_datadir.display()
            ));
        }
    }

    // Detect pending legacy unsuffixed datadir migration (strictly read-only, sharing the exact
    // journal, symlink, dynamic `chain-<digits>`, schema, and chain-ID logic with startup).
    let legacy_migration_pending =
        if !clap_fallback_empty_opts && !in_memory && !legacy_datadir && !unread_base {
            match assess_legacy_datadir_migration_readonly(
                &base_datadir,
                &effective_datadir,
                expected_identity.as_ref().map(|id| id.chain_id),
                effective_opts.no_migrate,
            ) {
                Ok(pending) => pending,
                Err(err) => {
                    config_errors.push(format!("datadir migration preflight failed: {err}"));
                    false
                }
            }
        } else {
            false
        };
    let assessment_datadir = if legacy_migration_pending {
        config_warnings.push(format!(
            "legacy unsuffixed database detected in {}; startup will migrate it into {} unless --no-migrate is set",
            base_datadir.display(),
            effective_datadir.display()
        ));
        &base_datadir
    } else {
        &effective_datadir
    };

    // Resolve effective L1 storage policy (backend, data_epoch, self-heal flags, and compile-time
    // `ethrexdb` feature enforcement) strictly read-only. Skipped on Clap empty-options fallback
    // so empty `Options::default()` fields never emit fabricated backend/syncmode diagnostics.
    let mut pending_pre_open_wipe = legacy_datadir;
    let effective_backend: Option<&'static str> = if clap_fallback_empty_opts {
        None
    } else {
        // Startup sees an empty datadir if it takes a legacy database out of the way.
        let empty = assessment_datadir.join(".ethrex_empty");
        let policy_result = resolve_l1_storage_policy_with_config(
            if legacy_datadir {
                &empty
            } else {
                assessment_datadir
            },
            in_memory,
            effective_opts
                .storage_backend
                .map(StorageBackendArg::as_str),
            &effective_opts.syncmode,
            effective_opts.dev,
            &effective_opts.self_heal_config,
        );
        match &policy_result {
            Ok(policy) => {
                let reported_backend = if in_memory { "memory" } else { policy.backend };
                config_details.push(format!("storage.backend (effective): {reported_backend}"));
                if !in_memory && is_ethrexdb_backend(policy.backend) && !cfg!(feature = "ethrexdb")
                {
                    config_errors.push(format!(
                        "storage backend '{}' requested, but this ethrex binary was compiled without the `ethrexdb` Cargo feature",
                        policy.backend
                    ));
                }
                if !in_memory
                    && policy.backend == "ethrexdb-pure"
                    && effective_opts.snap_version == ethrex_p2p::sync::SnapVersion::V2
                {
                    config_warnings.push(
                        "storage backend 'ethrexdb-pure' does not yet support --snap-version 2 (Snap/2 flat staging is memory-only); startup will use snap/1"
                            .to_string(),
                    );
                }
                if let Some(epoch) = &policy.data_epoch {
                    config_details
                        .push(format!("storage.self_heal.data_epoch (effective): {epoch}"));
                }
                config_details.push(format!(
                    "storage.self_heal (effective): mismatch_reset={}, corrupt_reset={}, max_boot_failures={}",
                    policy.auto_reset_on_mismatch,
                    policy.auto_reset_on_corrupt,
                    policy.max_boot_failures
                ));

                // Read-only existing-datadir transition/mismatch/identity/crash-loop assessment:
                if !in_memory && !legacy_datadir && assessment_datadir.is_dir() {
                    match assess_datadir_transition_readonly(
                        assessment_datadir,
                        policy,
                        expected_identity.as_ref(),
                        effective_opts.skip_genesis_validation,
                    ) {
                        Ok(DatadirTransitionAssessment::Ready) => {}
                        Ok(DatadirTransitionAssessment::PendingReset {
                            reason,
                            pre_open_wipe,
                        }) => {
                            pending_pre_open_wipe = pre_open_wipe;
                            config_warnings.push(reason);
                        }
                        Ok(DatadirTransitionAssessment::Refused { reason }) => {
                            config_errors.push(reason);
                        }
                        Err(err) => {
                            config_errors.push(format!(
                                "failed to assess existing datadir state {}: {err}",
                                assessment_datadir.display()
                            ));
                        }
                    }
                }

                Some(policy.backend)
            }
            Err(err) => {
                config_errors.push(format!("{err}"));
                None
            }
        }
    };

    let effective_stream_socket = if !clap_fallback_empty_opts && effective_opts.stream_enabled {
        if in_memory && effective_opts.stream_socket.is_none() {
            config_errors.push(
                "--stream.enabled with --datadir memory requires an explicit --stream.socket path"
                    .to_string(),
            );
            None
        } else {
            Some(
                effective_opts
                    .stream_socket
                    .clone()
                    .unwrap_or_else(|| assessment_datadir.join("ethrex-stream.sock")),
            )
        }
    } else {
        None
    };

    // Deterministic read-only startup storage, identity, IPC, and Streams preflight checks:
    if !clap_fallback_empty_opts {
        if let Err(err) = validate_reserved_identity_and_ipc_paths_readonly(
            assessment_datadir,
            &effective_opts.authrpc_jwtsecret,
            effective_opts.ipc_path.as_deref(),
        ) {
            config_errors.push(format!("{err:#}"));
        }
        if let Some(stream_socket) = effective_stream_socket.as_deref()
            && let Err(err) = validate_stream_socket_paths_readonly(
                assessment_datadir,
                &effective_opts.authrpc_jwtsecret,
                effective_opts.ipc_path.as_deref(),
                stream_socket,
            )
        {
            config_errors.push(format!("{err:#}"));
        }
    }
    if let Some(cache_size) = effective_opts.history_cache_size
        && let Err(err) = ethrex_storage::validate_history_cache_size(cache_size)
    {
        config_errors.push(format!("{err}"));
    }
    if !clap_fallback_empty_opts && !in_memory && effective_backend.is_some_and(is_ethrexdb_backend)
    {
        if let Err(err) = ethrex_storage::validate_ethrexdb_code_slab_config_readonly(
            assessment_datadir,
            ethrexdb_cfg,
            pending_pre_open_wipe,
        ) {
            config_errors.push(format!("{err}"));
        }
        if let Err(err) = validate_external_code_slab_collisions_with_stream_and_opts(
            assessment_datadir,
            &effective_opts.authrpc_jwtsecret,
            effective_opts.ipc_path.as_deref(),
            effective_stream_socket.as_deref(),
            ethrexdb_cfg,
            pending_pre_open_wipe,
        ) {
            config_errors.push(format!("{err:#}"));
        }
    }

    // Effective EthrexDB page cache override (`ETHREXDB_CACHE_BYTES` env > TOML `cache_bytes`).
    let effective_cache_bytes = resolve_effective_cache_bytes(
        std::env::var("ETHREXDB_CACHE_BYTES").ok().as_deref(),
        ethrexdb_cfg.cache_bytes,
    );
    if !in_memory && effective_backend.is_some_and(is_ethrexdb_backend) {
        if let Some(cache) = effective_cache_bytes {
            config_details.push(format!(
                "storage.ethrexdb.cache_bytes (effective): {} ({})",
                cache,
                format_bytes(cache as u64)
            ));
        }
        if let Some(io) = effective_io {
            config_details.push(format!(
                "storage.ethrexdb.io_backend (effective): {}",
                io.as_str()
            ));
        }
    }

    // 1. Config check (e)
    let config_check = if !config_errors.is_empty() {
        let summary = config_errors[0].clone();
        let mut details = config_errors[1..].to_vec();
        details.extend(config_warnings);
        details.extend(config_details);
        DoctorCheck {
            name: "config",
            status: CheckStatus::Error,
            summary,
            details,
        }
    } else if !config_warnings.is_empty() {
        let summary = config_warnings[0].clone();
        let mut details = config_warnings[1..].to_vec();
        details.extend(config_details);
        DoctorCheck {
            name: "config",
            status: CheckStatus::Warn,
            summary,
            details,
        }
    } else {
        let summary = match &inputs.config_status {
            DoctorConfigStatus::Valid { path } => format!("config valid ({})", path.display()),
            DoctorConfigStatus::None => {
                "no --config file specified (effective CLI/env/defaults valid)".to_string()
            }
            DoctorConfigStatus::Error { .. } => unreachable!("captured in config_errors"),
        };
        DoctorCheck {
            name: "config",
            status: CheckStatus::Ok,
            summary,
            details: config_details,
        }
    };
    checks.push(config_check);

    // 2. Host / container CPU & RAM check (a)
    let mem_info = ethrex_storage::host_memory_info();
    let affinity_mask = read_linux_cpu_affinity_mask();
    let cache_for_ram_check = if !in_memory && effective_backend.is_some_and(is_ethrexdb_backend) {
        effective_cache_bytes
    } else {
        None
    };
    let (cpu_memory, cpu_mem_check) = evaluate_cpu_and_memory(
        effective_fast_cpus,
        logical_cpus,
        affinity_mask,
        mem_info,
        cache_for_ram_check,
    );
    checks.push(cpu_mem_check);

    // 3. Linux io_uring check (b) — strictly file-free read-only check.
    let io_uring_status = ethrex_storage::probe_io_uring_support();
    let uring_required_for_effective_store = effective_backend.is_some_and(is_ethrexdb_backend)
        && !in_memory
        && effective_io.is_some_and(EffectiveIoSelection::explicitly_requires_uring);
    let io_uring_check = evaluate_io_uring(io_uring_status, uring_required_for_effective_store);
    checks.push(io_uring_check);

    // 4. File descriptor limits check (c)
    let fd_limits = read_linux_fd_limits();
    let fd_check = evaluate_fd_limits(fd_limits.as_ref());
    checks.push(fd_check);

    // 5. Datadir existence, permissions, free space, and EthrexDB artifacts check (d)
    let is_mainnet = matches!(network, Network::PublicNetwork(PublicNetwork::Mainnet));
    let (datadir_snapshot, datadir_check) =
        if clap_fallback_empty_opts && inputs.doctor_datadir.is_none() {
            (
            DatadirSnapshot {
                base_datadir: String::new(),
                effective_datadir: String::new(),
                in_memory: false,
                exists: false,
                writable: None,
                free_disk_bytes: None,
                total_disk_bytes: None,
                artifacts: Vec::new(),
            },
            DoctorCheck {
                name: "datadir",
                status: CheckStatus::Warn,
                summary:
                    "datadir check skipped (CLI parsing failed before datadir could be resolved)"
                        .to_string(),
                details: Vec::new(),
            },
        )
        } else {
            check_datadir(
                &base_datadir,
                &effective_datadir,
                assessment_datadir,
                is_mainnet,
                effective_backend,
                pending_pre_open_wipe,
            )
        };
    checks.push(datadir_check);

    // 6. Deprecated `ETHREX_*` / `ETHREXDB_*` environment variable migration check (f) — strictly
    // read-only, warning-only (never a hard error so existing scripts keep exit code 0).
    let deprecated_env_vars = inspect_deprecated_env_vars();
    let env_check = evaluate_deprecated_env_vars(&deprecated_env_vars);
    checks.push(env_check);

    let hard_errors = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Error)
        .count();
    let warnings = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Warn)
        .count();

    DoctorReport {
        healthy: hard_errors == 0,
        hard_errors,
        warnings,
        cpu_memory,
        fd_limits,
        datadir: datadir_snapshot,
        deprecated_env_vars,
        checks,
    }
}

fn evaluate_deprecated_env_vars(report: &DeprecatedEnvReport) -> DoctorCheck {
    if report.active.is_empty() {
        return DoctorCheck {
            name: "env",
            status: CheckStatus::Ok,
            summary: "no deprecated ETHREX_* / ETHREXDB_* environment variables set".to_string(),
            details: Vec::new(),
        };
    }

    let details = report
        .active
        .iter()
        .map(|entry| match (entry.toml_section, entry.toml_key) {
            (Some(section), Some(key)) => {
                format!("{} -> [{section}].{key} ({})", entry.env_var, entry.note)
            }
            _ => format!("{} -> {}", entry.env_var, entry.note),
        })
        .collect();

    let summary = if report.migration_toml_snippet.is_some() {
        format!(
            "{} deprecated environment variable(s) set; migrate to ethrex.toml; legacy environment variables will be removed in a future release",
            report.active.len()
        )
    } else {
        format!(
            "{} legacy RocksDB tuning environment variable(s) set (ignored by EthrexDB)",
            report.active.len()
        )
    };

    DoctorCheck {
        name: "env",
        status: CheckStatus::Warn,
        summary,
        details,
    }
}

fn compute_genesis_hash_isolated(
    genesis: &ethrex_common::types::Genesis,
) -> Result<ethrex_common::H256, String> {
    // Run genesis trie/block hashing inside an isolated 1-thread Rayon pool so `ethrex doctor`
    // NEVER triggers lazy initialization of Rayon's global thread pool (which reads
    // `RAYON_NUM_THREADS` directly and could panic before `--json` diagnostics are printed).
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .thread_name(|_| "ethrex-doctor-genesis".to_string())
        .build()
        .map_err(|err| format!("failed to build isolated genesis hashing thread pool: {err}"))?;
    Ok(pool.install(|| genesis.get_block().hash()))
}

fn read_env_utf8_strict(var: &str) -> Result<Option<String>, String> {
    match std::env::var_os(var) {
        None => Ok(None),
        Some(os) => os
            .into_string()
            .map(Some)
            .map_err(|_| format!("non-UTF-8 value for {var}")),
    }
}

fn resolve_effective_cache_bytes(
    env_raw: Option<&str>,
    config_cache_bytes: Option<usize>,
) -> Option<usize> {
    env_raw
        .and_then(|v| v.trim().parse::<usize>().ok())
        .or(config_cache_bytes)
}

fn resolve_effective_io_selection(
    env_io_backend: Option<&str>,
    env_direct_io: Option<&str>,
    ethrexdb_cfg: &EthrexDbConfig,
) -> Result<EffectiveIoSelection, String> {
    let parsed_direct_io = match env_direct_io.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw)
            if raw == "1" || raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("on") =>
        {
            Some(true)
        }
        Some(raw)
            if raw == "0"
                || raw.eq_ignore_ascii_case("false")
                || raw.eq_ignore_ascii_case("off") =>
        {
            Some(false)
        }
        Some(raw) => {
            return Err(format!(
                "invalid ETHREXDB_DIRECT_IO value '{raw}'; expected 0/1/true/false/on/off"
            ));
        }
    };

    let mode = if let Some(raw) = env_io_backend.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.eq_ignore_ascii_case("posix") {
            EffectiveIoSelection::Posix
        } else if raw.eq_ignore_ascii_case("uring-direct")
            || raw.eq_ignore_ascii_case("direct")
            || raw.eq_ignore_ascii_case("uring")
        {
            EffectiveIoSelection::UringDirect
        } else if raw.eq_ignore_ascii_case("uring-buffered") || raw.eq_ignore_ascii_case("buffered")
        {
            EffectiveIoSelection::UringBufferedExplicit
        } else {
            return Err(format!(
                "invalid ETHREXDB_IO_BACKEND value '{raw}'; expected 'posix', 'uring-buffered', or 'uring-direct'"
            ));
        }
    } else if parsed_direct_io == Some(true) {
        EffectiveIoSelection::UringDirect
    } else if parsed_direct_io == Some(false) {
        match ethrexdb_cfg.io_backend {
            Some(EthrexDbIoBackend::Posix) => EffectiveIoSelection::Posix,
            Some(EthrexDbIoBackend::UringBuffered) => EffectiveIoSelection::UringBufferedExplicit,
            _ => EffectiveIoSelection::AutoUringBuffered,
        }
    } else if let Some(cfg_backend) = ethrexdb_cfg.io_backend {
        match cfg_backend {
            EthrexDbIoBackend::Posix => EffectiveIoSelection::Posix,
            EthrexDbIoBackend::UringBuffered => EffectiveIoSelection::UringBufferedExplicit,
            EthrexDbIoBackend::UringDirect => EffectiveIoSelection::UringDirect,
        }
    } else if ethrexdb_cfg.direct_io == Some(true) {
        EffectiveIoSelection::UringDirect
    } else {
        EffectiveIoSelection::AutoUringBuffered
    };

    #[cfg(not(target_os = "linux"))]
    if mode.explicitly_requires_uring() {
        return Err(format!(
            "ETHREXDB_IO_BACKEND={} is only supported on Linux",
            mode.as_str()
        ));
    }

    Ok(mode)
}

fn evaluate_cpu_and_memory(
    effective_fast_cpus: usize,
    logical_cpus: usize,
    affinity_mask: Option<String>,
    mem_info: HostMemoryInfo,
    configured_cache_bytes: Option<usize>,
) -> (CpuMemorySnapshot, DoctorCheck) {
    let physical_ram_bytes = mem_info.physical_bytes.map(|b| b as u64);
    let cgroup_ram_limit_bytes = mem_info.cgroup_limit_bytes.map(|b| b as u64);
    let effective_ram_bytes = mem_info.effective_limit_bytes.map(|b| b as u64);

    let profile = match effective_ram_bytes {
        Some(ram) if ram <= SIGMA_MEMORY_CEILING_BYTES => "sigma-32gib",
        Some(_) => "utility",
        None => "unknown",
    };

    let mut status = CheckStatus::Ok;
    let mut details = Vec::new();
    details.push(format!(
        "CPUs: {effective_fast_cpus} effective fast CPU(s), {logical_cpus} logical CPU(s)"
    ));
    if let Some(mask) = &affinity_mask {
        details.push(format!("CPU affinity mask (Cpus_allowed_list): {mask}"));
    }
    if let Some(phys) = physical_ram_bytes {
        details.push(format!("Physical host RAM: {}", format_bytes(phys)));
    }
    if let Some(cg) = cgroup_ram_limit_bytes {
        details.push(format!("Cgroup memory limit: {}", format_bytes(cg)));
    }
    if let Some(eff) = effective_ram_bytes {
        details.push(format!("Effective memory ceiling: {}", format_bytes(eff)));
        if eff < MIN_RECOMMENDED_MEMORY_BYTES {
            status = CheckStatus::Warn;
            details.push(format!(
                "Effective RAM ({}) is below 16 GiB; Mainnet nodes may face memory pressure",
                format_bytes(eff)
            ));
        } else if eff <= SIGMA_MEMORY_CEILING_BYTES {
            details.push(
                "SIGMA-class (<= 32 GiB) memory profile: keep EthrexDB page cache at the default 4 GiB to maintain <= 8-10 GiB RSS headroom".to_string(),
            );
        } else {
            details.push("UTILITY-class (> 32 GiB) memory headroom detected".to_string());
        }
        if let Some(cache_bytes) = configured_cache_bytes {
            let cache_u64 = cache_bytes as u64;
            let warn_ratio = if eff <= SIGMA_MEMORY_CEILING_BYTES {
                eff / 2
            } else {
                (eff / 4).saturating_mul(3)
            };
            if cache_u64 > warn_ratio {
                status = CheckStatus::Warn;
                details.push(format!(
                    "Effective EthrexDB cache_bytes ({}) exceeds safe share of effective RAM ({})",
                    format_bytes(cache_u64),
                    format_bytes(eff)
                ));
            }
        }
    } else {
        details.push("Memory ceiling: unavailable (non-Linux or unreadable /proc/meminfo)".into());
    }

    if effective_fast_cpus < 4 {
        status = CheckStatus::Warn;
        details.push(format!(
            "Only {effective_fast_cpus} effective fast CPU(s) available (< 4 recommended for Mainnet)"
        ));
    }

    let ram_label = effective_ram_bytes
        .map(format_bytes)
        .unwrap_or_else(|| "unknown RAM".to_string());
    let summary = format!(
        "{effective_fast_cpus} fast CPU(s), {ram_label} effective RAM (profile: {profile})"
    );

    let snapshot = CpuMemorySnapshot {
        effective_fast_cpus,
        logical_cpus,
        affinity_mask,
        physical_ram_bytes,
        cgroup_ram_limit_bytes,
        effective_ram_bytes,
        profile,
    };

    (
        snapshot,
        DoctorCheck {
            name: "cpu_memory",
            status,
            summary,
            details,
        },
    )
}

fn evaluate_io_uring(status: IoUringProbeStatus, explicitly_requires_uring: bool) -> DoctorCheck {
    match status {
        IoUringProbeStatus::Available { detail } => DoctorCheck {
            name: "io_uring",
            status: CheckStatus::Ok,
            summary: format!("Linux io_uring available ({detail})"),
            details: Vec::new(),
        },
        IoUringProbeStatus::Restricted { reason } => DoctorCheck {
            name: "io_uring",
            status: CheckStatus::Warn,
            summary: format!("Linux io_uring restricted or unverified ({reason})"),
            details: vec![
                "EthrexDB auto-falls back to POSIX if io_uring_setup returns EPERM/ENOSYS unless `io_backend = \"uring-*\"` is explicitly forced.".to_string(),
            ],
        },
        IoUringProbeStatus::Unavailable { reason } => {
            if explicitly_requires_uring {
                DoctorCheck {
                    name: "io_uring",
                    status: CheckStatus::Error,
                    summary:
                        "Linux io_uring is unavailable, but configuration explicitly requires io_uring"
                            .to_string(),
                    details: vec![
                        format!("probe error: {reason}"),
                        "Allow io_uring_setup in kernel/seccomp or set storage.ethrexdb.io_backend = \"posix\"".to_string(),
                    ],
                }
            } else {
                DoctorCheck {
                    name: "io_uring",
                    status: CheckStatus::Warn,
                    summary: "Linux io_uring unavailable; EthrexDB will fall back to POSIX I/O"
                        .to_string(),
                    details: vec![format!("probe detail: {reason}")],
                }
            }
        }
        IoUringProbeStatus::UnsupportedPlatform => {
            if explicitly_requires_uring {
                DoctorCheck {
                    name: "io_uring",
                    status: CheckStatus::Error,
                    summary: format!(
                        "io_uring is not supported on {}, but configuration explicitly requires it",
                        std::env::consts::OS
                    ),
                    details: vec![
                        "Use storage.ethrexdb.io_backend = \"posix\" on non-Linux hosts."
                            .to_string(),
                    ],
                }
            } else {
                DoctorCheck {
                    name: "io_uring",
                    status: CheckStatus::Ok,
                    summary: format!(
                        "io_uring not applicable on {} (using POSIX I/O)",
                        std::env::consts::OS
                    ),
                    details: Vec::new(),
                }
            }
        }
    }
}

fn evaluate_fd_limits(limits: Option<&FdLimits>) -> DoctorCheck {
    let Some(limits) = limits else {
        return DoctorCheck {
            name: "fd_limits",
            status: CheckStatus::Ok,
            summary: format!(
                "RLIMIT_NOFILE check via /proc/self/limits unavailable on {}",
                std::env::consts::OS
            ),
            details: Vec::new(),
        };
    };

    let fmt_lim = |v: Option<u64>| match v {
        Some(n) => n.to_string(),
        None => "unlimited".to_string(),
    };
    let soft_str = fmt_lim(limits.soft);
    let hard_str = fmt_lim(limits.hard);

    let soft_low = limits.soft.is_some_and(|s| s < RECOMMENDED_MIN_NOFILE);
    let hard_low = limits.hard.is_some_and(|h| h < RECOMMENDED_MIN_NOFILE);

    if hard_low {
        DoctorCheck {
            name: "fd_limits",
            status: CheckStatus::Warn,
            summary: format!(
                "RLIMIT_NOFILE soft={soft_str}, hard={hard_str} (< {RECOMMENDED_MIN_NOFILE} recommended for Snap Sync)"
            ),
            details: vec![
                "Both soft and hard open-file limits are below 4096; raise container/systemd LimitNOFILE.".to_string(),
            ],
        }
    } else if soft_low {
        DoctorCheck {
            name: "fd_limits",
            status: CheckStatus::Warn,
            summary: format!(
                "RLIMIT_NOFILE soft={soft_str} (< {RECOMMENDED_MIN_NOFILE}), hard={hard_str}"
            ),
            details: vec![
                "Soft limit is below 4096; ethrex attempts to raise it up to the hard limit on startup, or set `ulimit -n` explicitly.".to_string(),
            ],
        }
    } else {
        DoctorCheck {
            name: "fd_limits",
            status: CheckStatus::Ok,
            summary: format!("RLIMIT_NOFILE soft={soft_str}, hard={hard_str}"),
            details: Vec::new(),
        }
    }
}

fn check_datadir(
    base_datadir: &Path,
    effective_datadir: &Path,
    artifact_dir: &Path,
    is_mainnet: bool,
    effective_backend: Option<&'static str>,
    pending_pre_open_wipe: bool,
) -> (DatadirSnapshot, DoctorCheck) {
    if is_memory_datadir(base_datadir) || is_memory_datadir(effective_datadir) {
        let snapshot = DatadirSnapshot {
            base_datadir: base_datadir.display().to_string(),
            effective_datadir: effective_datadir.display().to_string(),
            in_memory: true,
            exists: false,
            writable: None,
            free_disk_bytes: None,
            total_disk_bytes: None,
            artifacts: Vec::new(),
        };
        return (
            snapshot,
            DoctorCheck {
                name: "datadir",
                status: CheckStatus::Ok,
                summary: "in-memory datadir configured (disk checks skipped)".to_string(),
                details: Vec::new(),
            },
        );
    }

    let mut status = CheckStatus::Ok;
    let mut details = Vec::new();
    details.push(format!("base datadir: {}", base_datadir.display()));
    if effective_datadir != base_datadir {
        details.push(format!(
            "effective datadir: {}",
            effective_datadir.display()
        ));
    }

    // Check if either base_datadir or effective_datadir exists as a non-directory, dangling
    // symlink, or triggers a filesystem error such as ELOOP/EACCES (hard error).
    for (label, path) in [
        ("base datadir", base_datadir),
        ("effective datadir", effective_datadir),
    ] {
        match std::fs::metadata(path) {
            Ok(meta) if !meta.is_dir() => {
                status = CheckStatus::Error;
                details.push(format!(
                    "{label} {} exists but is not a directory",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Ok(sym) = std::fs::symlink_metadata(path)
                    && sym.file_type().is_symlink()
                {
                    status = CheckStatus::Error;
                    details.push(format!("{label} {} is a dangling symlink", path.display()));
                }
            }
            Err(err) => {
                status = CheckStatus::Error;
                details.push(format!("failed to stat {label} {}: {err}", path.display()));
            }
        }
    }

    let exists = effective_datadir.is_dir();
    let (writable, free_disk_bytes, total_disk_bytes) =
        match nearest_existing_ancestor(effective_datadir) {
            Ok(Some(ref ancestor)) if ancestor.is_dir() => {
                if ancestor != effective_datadir {
                    details.push(format!(
                        "effective datadir does not exist yet; probing ancestor {}",
                        ancestor.display()
                    ));
                }
                match ethrex_storage::probe_directory_readonly(ancestor) {
                    Ok(info) => {
                        if !info.writable {
                            status = CheckStatus::Error;
                            details.push(format!(
                                "directory {} is not writable by the current user",
                                ancestor.display()
                            ));
                        } else {
                            details.push(format!("write permissions: ok ({})", ancestor.display()));
                        }
                        if let Some(avail) = info.available_bytes {
                            let total_part = info
                                .total_bytes
                                .map(|t| format!(" / {} total", format_bytes(t)))
                                .unwrap_or_default();
                            details.push(format!(
                                "free disk space: {}{}",
                                format_bytes(avail),
                                total_part
                            ));
                            if is_mainnet && avail < RECOMMENDED_MAINNET_FREE_DISK_BYTES {
                                if status == CheckStatus::Ok {
                                    status = CheckStatus::Warn;
                                }
                                details.push(format!(
                                "free disk space ({}) is below the 220 GiB Mainnet recommendation",
                                format_bytes(avail)
                            ));
                            }
                        }
                        (Some(info.writable), info.available_bytes, info.total_bytes)
                    }
                    Err(err) => {
                        status = CheckStatus::Error;
                        details.push(format!("failed to inspect {}: {err}", ancestor.display()));
                        (Some(false), None, None)
                    }
                }
            }
            Ok(Some(ref non_dir)) => {
                status = CheckStatus::Error;
                details.push(format!("ancestor {} is not a directory", non_dir.display()));
                (Some(false), None, None)
            }
            Ok(None) => {
                status = CheckStatus::Error;
                details.push(format!(
                    "no existing parent directory found for {}",
                    effective_datadir.display()
                ));
                (Some(false), None, None)
            }
            Err(err) => {
                status = CheckStatus::Error;
                details.push(format!(
                    "failed to traverse path {}: {err}",
                    effective_datadir.display()
                ));
                (Some(false), None, None)
            }
        };

    // Inspect EthrexDB artifacts strictly read-only in the resolved active datadir.
    let artifact_names: [&str; 4] = [
        ETHREXDB_STATE_FILENAME,
        "ethrexdb.dat.lidx",
        "ethrexdb.dat.sflt",
        ETHREXDB_CODE_FILENAME,
    ];
    let mut artifacts = Vec::with_capacity(artifact_names.len());
    let mut present_labels = Vec::new();
    for name in artifact_names {
        let p = artifact_dir.join(name);
        let (file_exists, size_bytes) = match std::fs::metadata(&p) {
            Ok(meta) if meta.is_file() => (true, Some(meta.len())),
            _ => (false, None),
        };
        if file_exists {
            present_labels.push(format!(
                "{name} ({})",
                format_bytes(size_bytes.unwrap_or(0))
            ));
        }
        artifacts.push(ArtifactStatus {
            name,
            path: p.display().to_string(),
            exists: file_exists,
            size_bytes,
        });
    }
    if present_labels.is_empty() {
        details.push("EthrexDB artifacts: none present (fresh or RocksDB datadir)".to_string());
    } else {
        details.push(format!("EthrexDB artifacts: {}", present_labels.join(", ")));
    }

    // Inspect pure-Rust `chain_history/` directory strictly read-only (zero locks, zero writes).
    let history_path = artifact_dir.join(CHAIN_HISTORY_SUBDIR);
    let has_ethrexdb_state_file = artifacts
        .iter()
        .any(|a| a.name == ETHREXDB_STATE_FILENAME && a.exists);
    match ethrex_storage::inspect_pure_rust_history_readonly(artifact_dir) {
        Ok(Some(health)) => {
            artifacts.push(ArtifactStatus {
                name: CHAIN_HISTORY_SUBDIR,
                path: history_path.display().to_string(),
                exists: true,
                size_bytes: Some(health.total_physical_bytes),
            });
            let crc_mode = if health.full_segment_crc_verified {
                "crc=full"
            } else {
                "crc=structural (>256 MiB)"
            };
            let superseded_note = if health.superseded_wal_count > 0 {
                format!(
                    ", superseded_wals={} [{}]",
                    health.superseded_wal_count,
                    format_bytes(health.superseded_wal_bytes)
                )
            } else {
                String::new()
            };
            let temp_note = if health.temp_file_bytes > 0 {
                format!(", temp_files={}", format_bytes(health.temp_file_bytes))
            } else {
                String::new()
            };
            let sst_note = if health.sst_count > 0 {
                format!(
                    ", ssts={} [{}]",
                    health.sst_count,
                    format_bytes(health.sst_bytes)
                )
            } else {
                String::new()
            };
            details.push(format!(
                "pure-Rust chain_history/: ok (segments={} [{}]{sst_note}, wals={} [{}]{superseded_note}{temp_note}, manifest={}, total={}, durable_seq={}, entries={}, {crc_mode})",
                health.segment_count,
                format_bytes(health.segment_bytes),
                health.wal_count,
                format_bytes(health.wal_bytes),
                format_bytes(health.manifest_bytes),
                format_bytes(health.total_physical_bytes),
                health.durable_seq,
                health.total_entries,
            ));
            if !pending_pre_open_wipe
                && !has_ethrexdb_state_file
                && !artifact_dir
                    .join(ethrex_storage::ETHREXDB_PIVOT_MANIFEST_FILENAME)
                    .exists()
                && health.total_entries > 0
            {
                status = CheckStatus::Error;
                details.push(format!(
                    "pure-Rust chain_history/ is populated (entries={}) while {ETHREXDB_STATE_FILENAME} is missing; startup will refuse to initialize fresh state over populated history",
                    health.total_entries
                ));
            }
        }
        Ok(None) => {
            artifacts.push(ArtifactStatus {
                name: CHAIN_HISTORY_SUBDIR,
                path: history_path.display().to_string(),
                exists: false,
                size_bytes: None,
            });
            if has_ethrexdb_state_file
                && !pending_pre_open_wipe
                && matches!(effective_backend, Some("ethrexdb-pure" | "ethrexdb"))
            {
                status = CheckStatus::Error;
                details.push(format!(
                        "pure-Rust chain_history/ missing beside existing {ETHREXDB_STATE_FILENAME}; startup will refuse to open"
                    ));
            }
        }
        Err(err) => {
            artifacts.push(ArtifactStatus {
                name: CHAIN_HISTORY_SUBDIR,
                path: history_path.display().to_string(),
                exists: history_path.exists(),
                size_bytes: None,
            });
            if pending_pre_open_wipe {
                if status == CheckStatus::Ok {
                    status = CheckStatus::Warn;
                }
                details.push(format!(
                    "pure-Rust chain_history/ integrity warning (startup will auto-reset): {err}"
                ));
            } else {
                status = CheckStatus::Error;
                details.push(format!("pure-Rust chain_history/ integrity error: {err}"));
            }
        }
    }
    if !pending_pre_open_wipe
        && let Err(staging_err) =
            ethrex_storage::validate_pure_rust_init_staging_readonly(artifact_dir)
    {
        status = CheckStatus::Error;
        details.push(format!(
            "pure-Rust init staging validation error (startup will refuse): {staging_err}"
        ));
    }

    let summary = match status {
        CheckStatus::Error => format!("datadir {} has hard error(s)", effective_datadir.display()),
        CheckStatus::Warn => format!(
            "datadir {} writable, but has warning(s)",
            effective_datadir.display()
        ),
        CheckStatus::Ok => {
            let disk_label = free_disk_bytes
                .map(|b| format!(" ({} free)", format_bytes(b)))
                .unwrap_or_default();
            format!("datadir {} ready{disk_label}", effective_datadir.display())
        }
    };

    let snapshot = DatadirSnapshot {
        base_datadir: base_datadir.display().to_string(),
        effective_datadir: effective_datadir.display().to_string(),
        in_memory: false,
        exists,
        writable,
        free_disk_bytes,
        total_disk_bytes,
        artifacts,
    };

    (
        snapshot,
        DoctorCheck {
            name: "datadir",
            status,
            summary,
            details,
        },
    )
}

fn nearest_existing_ancestor(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cur = resolved.as_path();
    loop {
        if cur.try_exists()? {
            return Ok(Some(cur.to_path_buf()));
        }
        let Some(parent) = cur.parent() else {
            return Ok(None);
        };
        cur = parent;
    }
}

fn read_linux_cpu_affinity_mask() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let contents = std::fs::read_to_string("/proc/self/status").ok()?;
        parse_proc_status_cpus_allowed(&contents)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Parses `Cpus_allowed_list:` from Linux `/proc/self/status`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_status_cpus_allowed(contents: &str) -> Option<String> {
    contents.lines().find_map(|line| {
        line.strip_prefix("Cpus_allowed_list:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

fn read_linux_fd_limits() -> Option<FdLimits> {
    #[cfg(target_os = "linux")]
    {
        let contents = std::fs::read_to_string("/proc/self/limits").ok()?;
        parse_proc_limits_nofile(&contents)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Parses the `Max open files` row from Linux `/proc/self/limits`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_limits_nofile(contents: &str) -> Option<FdLimits> {
    let rest = contents
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?;
    let mut tokens = rest.split_whitespace();
    let soft_raw = tokens.next()?;
    let hard_raw = tokens.next()?;
    let parse_val = |raw: &str| -> Option<Option<u64>> {
        if raw.eq_ignore_ascii_case("unlimited") {
            Some(None)
        } else {
            raw.parse::<u64>().ok().map(Some)
        }
    };
    Some(FdLimits {
        soft: parse_val(soft_raw)?,
        hard: parse_val(hard_raw)?,
    })
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", bytes as f64 / GIB_F64)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB_F64)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_human_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "ethrex doctor report");
    let _ = writeln!(out, "====================");
    for check in &report.checks {
        let _ = writeln!(
            out,
            "[{:<5}] {:<10} {}",
            check.status.label(),
            check.name,
            check.summary
        );
        for detail in &check.details {
            let _ = writeln!(out, "        - {detail}");
        }
    }
    if let Some(snippet) = &report.deprecated_env_vars.migration_toml_snippet {
        let _ = writeln!(out);
        let _ = writeln!(out, "Suggested ethrex.toml migration snippet:");
        let _ = writeln!(out, "----------------------------------------");
        let _ = write!(out, "{snippet}");
        if !snippet.ends_with('\n') {
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "----------------------------------------");
    }
    let overall = if report.hard_errors > 0 {
        "FAIL"
    } else if report.warnings > 0 {
        "OK (with warnings)"
    } else {
        "OK"
    };
    let _ = writeln!(
        out,
        "Summary: {overall} ({} error(s), {} warning(s))",
        report.hard_errors, report.warnings
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    #[test]
    fn parse_proc_limits_handles_numeric_and_unlimited() {
        let sample = "\
Limit                     Soft Limit           Hard Limit           Units     \n\
Max cpu time              unlimited            unlimited            seconds   \n\
Max open files            1024                 1048576              files     \n";
        assert_eq!(
            parse_proc_limits_nofile(sample),
            Some(FdLimits {
                soft: Some(1024),
                hard: Some(1_048_576),
            })
        );

        let unlimited =
            "Max open files            unlimited            unlimited            files\n";
        assert_eq!(
            parse_proc_limits_nofile(unlimited),
            Some(FdLimits {
                soft: None,
                hard: None,
            })
        );
    }

    #[test]
    fn parse_proc_status_extracts_cpus_allowed_list() {
        let sample = "Name:\tethrex\nCpus_allowed_list:\t0-5\nMems_allowed_list:\t0\n";
        assert_eq!(
            parse_proc_status_cpus_allowed(sample).as_deref(),
            Some("0-5")
        );
    }

    #[test]
    fn fd_limits_evaluation_flags_below_4096() {
        let ok = evaluate_fd_limits(Some(&FdLimits {
            soft: Some(65536),
            hard: Some(65536),
        }));
        assert_eq!(ok.status, CheckStatus::Ok);

        let soft_low = evaluate_fd_limits(Some(&FdLimits {
            soft: Some(1024),
            hard: Some(65536),
        }));
        assert_eq!(soft_low.status, CheckStatus::Warn);

        let both_low = evaluate_fd_limits(Some(&FdLimits {
            soft: Some(1024),
            hard: Some(2048),
        }));
        assert_eq!(both_low.status, CheckStatus::Warn);
    }

    #[test]
    fn sigma_32gib_profile_and_oversized_cache_warning() {
        let mem = HostMemoryInfo {
            physical_bytes: Some(64 * 1024 * 1024 * 1024),
            cgroup_limit_bytes: Some(32 * 1024 * 1024 * 1024),
            effective_limit_bytes: Some(32 * 1024 * 1024 * 1024),
        };
        let (snap, check) = evaluate_cpu_and_memory(6, 6, Some("0-5".into()), mem, None);
        assert_eq!(snap.profile, "sigma-32gib");
        assert_eq!(check.status, CheckStatus::Ok);

        // Cache > 50% of 32 GiB triggers a SIGMA safety warning:
        let (_, warn_check) =
            evaluate_cpu_and_memory(6, 6, Some("0-5".into()), mem, Some(20 * 1024 * 1024 * 1024));
        assert_eq!(warn_check.status, CheckStatus::Warn);
    }

    #[test]
    fn doctor_validates_healthy_temp_datadir_and_emits_valid_json() {
        let dir = TempDir::new().expect("tempdir");
        let eff = dir.path().join("mainnet");
        std::fs::create_dir_all(&eff).unwrap();
        let mut cfg_file = NamedTempFile::new().unwrap();
        writeln!(
            cfg_file,
            "[node]\nnetwork = \"mainnet\"\n[storage.ethrexdb]\ncache_bytes = 4294967296\n"
        )
        .unwrap();

        let (cli, runtime_config) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "doctor",
            "--datadir",
            dir.path().to_str().unwrap(),
            "--config",
            cfg_file.path().to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir,
            json,
            resolved_config,
            ..
        }) = cli.command
        else {
            panic!("expected Doctor subcommand");
        };

        let inputs = DoctorInputs {
            effective_opts: cli.opts,
            doctor_datadir: datadir,
            config_status: resolved_config,
            runtime_config,
            json,
        };
        let report = collect_doctor_report(&inputs);
        assert!(
            report.healthy,
            "report should have zero hard errors: {report:?}"
        );
        assert_eq!(report.hard_errors, 0);

        // JSON serialization must be valid JSON:
        let json_str = serde_json::to_string_pretty(&report).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["healthy"], true);

        // Verify `check_datadir` accurately reports EthrexDB artifact presence and sizes, AND
        // verify a truncated/corrupt `ethrexdb.dat` with `auto_reset_on_corrupt=false` is rejected
        // on EthrexDB builds:
        std::fs::write(eff.join(ETHREXDB_STATE_FILENAME), b"mock-state").unwrap();
        std::fs::write(eff.join("ethrexdb.dat.lidx"), b"mock-lidx").unwrap();
        let (snap, _) = check_datadir(dir.path(), &eff, &eff, true, None, false);
        assert!(
            snap.artifacts
                .iter()
                .any(|a| a.name == ETHREXDB_STATE_FILENAME && a.exists && a.size_bytes == Some(10))
        );
        assert!(
            snap.artifacts
                .iter()
                .any(|a| a.name == "ethrexdb.dat.lidx" && a.exists && a.size_bytes == Some(9))
        );

        if crate::labs_self_heal::compiled_default_l1_snap_is_ethrexdb() {
            crate::labs_self_heal::write_storage_meta(
                &eff,
                &crate::labs_self_heal::StorageDatadirMeta {
                    backend: "ethrexdb-pure".to_string(),
                    data_epoch: None,
                    chain_id: Some(1),
                    genesis_hash: Some(
                        "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3"
                            .to_string(),
                    ),
                    sync_mode: Some("snap".to_string()),
                },
            )
            .unwrap();
            let mut cfg_corrupt = NamedTempFile::new().unwrap();
            writeln!(
                cfg_corrupt,
                "[storage]\nbackend = \"ethrexdb\"\n[storage.self_heal]\nauto_reset_on_corrupt = false\n"
            )
            .unwrap();
            let (cli_c, rt_c) = crate::cli::CLI::try_parse_from_with_config([
                "ethrex",
                "doctor",
                "--datadir",
                dir.path().to_str().unwrap(),
                "--config",
                cfg_corrupt.path().to_str().unwrap(),
            ])
            .unwrap();
            let Some(crate::cli::Subcommand::Doctor {
                datadir: dc,
                json: jc,
                resolved_config: rcc,
                ..
            }) = cli_c.command
            else {
                panic!("expected Doctor");
            };
            let rep_c = collect_doctor_report(&DoctorInputs {
                effective_opts: cli_c.opts,
                doctor_datadir: dc,
                config_status: rcc,
                runtime_config: rt_c,
                json: jc,
            });
            assert!(
                !rep_c.healthy,
                "truncated ethrexdb.dat with no valid root page must be rejected: {rep_c:?}"
            );
        }
    }

    #[test]
    fn doctor_reports_hard_error_on_invalid_config_and_file_datadir() {
        let mut bad_cfg = NamedTempFile::new().unwrap();
        writeln!(bad_cfg, "[node]\nunknown_key = 123\n").unwrap();

        let not_a_dir = NamedTempFile::new().unwrap();

        let (cli, runtime_config) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            bad_cfg.path().to_str().unwrap(),
            "doctor",
            "--datadir",
            not_a_dir.path().to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir,
            json,
            resolved_config,
            ..
        }) = cli.command
        else {
            panic!("expected Doctor subcommand");
        };

        let inputs = DoctorInputs {
            effective_opts: cli.opts,
            doctor_datadir: datadir,
            config_status: resolved_config,
            runtime_config,
            json,
        };
        let report = collect_doctor_report(&inputs);
        assert!(!report.healthy);
        assert!(report.hard_errors >= 2);
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.name == "config" && c.status == CheckStatus::Error)
        );
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.name == "datadir" && c.status == CheckStatus::Error)
        );
        assert!(run_doctor(inputs).is_err());
    }

    #[test]
    fn doctor_reports_hard_error_on_invalid_custom_genesis() {
        let dir = TempDir::new().unwrap();
        let (cli, runtime_config) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "--network",
            "/nonexistent/custom-genesis.json",
            "doctor",
            "--datadir",
            dir.path().to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir,
            json,
            resolved_config,
            ..
        }) = cli.command
        else {
            panic!("expected Doctor subcommand");
        };

        let report = collect_doctor_report(&DoctorInputs {
            effective_opts: cli.opts,
            doctor_datadir: datadir,
            config_status: resolved_config,
            runtime_config,
            json,
        });
        assert!(!report.healthy);
        assert!(report.checks.iter().any(|c| c.name == "config"
            && c.status == CheckStatus::Error
            && c.summary.contains("genesis")));
    }

    #[test]
    fn doctor_catches_invalid_env_vars_and_leaves_tmpdir_datadir_untouched() {
        const CHILD_ENV: &str = "ETHREX_TEST_DOCTOR_ENV_VALIDATION_CHILD";
        const DATADIR_ENV: &str = "ETHREX_TEST_DOCTOR_DATADIR_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let base = PathBuf::from(std::env::var_os(DATADIR_ENV).unwrap());
            let eff = base.join("mainnet");
            let entries_before: Vec<_> = std::fs::read_dir(&eff).unwrap().collect();
            assert!(entries_before.is_empty());

            let (cli, runtime_config) = crate::cli::CLI::try_parse_from_with_config([
                "ethrex",
                "doctor",
                "--datadir",
                base.to_str().unwrap(),
                "--json",
            ])
            .unwrap();
            let Some(crate::cli::Subcommand::Doctor {
                datadir,
                json,
                resolved_config,
                ..
            }) = cli.command
            else {
                panic!("expected Doctor subcommand");
            };

            let report = collect_doctor_report(&DoctorInputs {
                effective_opts: cli.opts,
                doctor_datadir: datadir,
                config_status: resolved_config,
                runtime_config,
                json,
            });
            assert!(!report.healthy);
            let cfg_check = report.checks.iter().find(|c| c.name == "config").unwrap();
            assert_eq!(cfg_check.status, CheckStatus::Error);
            let combined = format!("{}\n{}", cfg_check.summary, cfg_check.details.join("\n"));
            assert!(
                combined.contains("TOKIO_WORKER_THREADS"),
                "expected TOKIO_WORKER_THREADS error, got: {combined}"
            );
            assert!(
                combined.contains("ETHREX_MAX_BOOT_FAILURES"),
                "expected ETHREX_MAX_BOOT_FAILURES error, got: {combined}"
            );
            // Verify strictly zero files created inside datadir even when TMPDIR == eff:
            let entries_after: Vec<_> = std::fs::read_dir(&eff).unwrap().collect();
            assert!(entries_after.is_empty());
            return;
        }

        let dir = TempDir::new().unwrap();
        let eff = dir.path().join("mainnet");
        std::fs::create_dir_all(&eff).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("doctor::tests::doctor_catches_invalid_env_vars_and_leaves_tmpdir_datadir_untouched")
            .env(CHILD_ENV, "1")
            .env(DATADIR_ENV, dir.path())
            .env("TMPDIR", &eff)
            .env("TOKIO_WORKER_THREADS", "0")
            .env("ETHREX_MAX_BOOT_FAILURES", "0")
            .status()
            .expect("spawn child test process");
        assert!(status.success(), "child test failed with {status}");
    }

    #[test]
    fn doctor_captures_clap_parse_errors_and_startup_preflight_failures() {
        // Invalid CLI-backed flag/env on `doctor --json` must still produce a structured Doctor
        // command carrying the error rather than failing before JSON emission:
        let (cli, runtime_config) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "--storage-backend",
            "bogus",
            "doctor",
            "--json",
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir,
            json,
            resolved_config,
            ..
        }) = cli.command
        else {
            panic!("expected Doctor fallback on clap error");
        };
        assert!(json);
        let report = collect_doctor_report(&DoctorInputs {
            effective_opts: cli.opts,
            doctor_datadir: datadir,
            config_status: resolved_config,
            runtime_config,
            json,
        });
        assert!(!report.healthy);
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.name == "config" && c.status == CheckStatus::Error)
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&serde_json::to_string_pretty(&report).unwrap()).unwrap();
        assert_eq!(parsed["healthy"], false);

        // `storage.history_cache_size = 0` is rejected deterministically by doctor:
        let dir = TempDir::new().unwrap();
        let mut cfg_zero = NamedTempFile::new().unwrap();
        writeln!(cfg_zero, "[storage]\nhistory_cache_size = 0\n").unwrap();
        let (cli2, rt2) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "doctor",
            "--datadir",
            dir.path().to_str().unwrap(),
            "--config",
            cfg_zero.path().to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir: d2,
            json: j2,
            resolved_config: rc2,
            ..
        }) = cli2.command
        else {
            panic!("expected Doctor");
        };
        let rep2 = collect_doctor_report(&DoctorInputs {
            effective_opts: cli2.opts,
            doctor_datadir: d2,
            config_status: rc2,
            runtime_config: rt2,
            json: j2,
        });
        assert!(!rep2.healthy);

        // Existing RocksDB datadir with epoch `v1` + config requesting epoch `v2` &
        // `auto_reset_on_mismatch = false` is reported as a hard error (startup would refuse):
        let eff = dir.path().join("mainnet");
        std::fs::create_dir_all(&eff).unwrap();
        crate::labs_self_heal::write_storage_meta(
            &eff,
            &crate::labs_self_heal::StorageDatadirMeta {
                backend: "rocksdb".to_string(),
                data_epoch: Some("v1".to_string()),
                chain_id: Some(1),
                genesis_hash: None,
                sync_mode: Some("snap".to_string()),
            },
        )
        .unwrap();
        let mut cfg_mismatch = NamedTempFile::new().unwrap();
        writeln!(
            cfg_mismatch,
            "[storage]\nbackend = \"ethrexdb-pure\"\n[storage.self_heal]\ndata_epoch = \"v2\"\nauto_reset_on_mismatch = false\n"
        )
        .unwrap();
        let (cli3, rt3) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "doctor",
            "--datadir",
            dir.path().to_str().unwrap(),
            "--config",
            cfg_mismatch.path().to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir: d3,
            json: j3,
            resolved_config: rc3,
            ..
        }) = cli3.command
        else {
            panic!("expected Doctor");
        };
        let rep3 = collect_doctor_report(&DoctorInputs {
            effective_opts: cli3.opts,
            doctor_datadir: d3,
            config_status: rc3,
            runtime_config: rt3,
            json: j3,
        });
        assert!(!rep3.healthy);
        assert!(
            rep3.checks
                .iter()
                .any(|c| c.name == "config" && c.status == CheckStatus::Error)
        );

        // In-memory datadir does not falsely fail on backend feature availability:
        let (cli_mem, rt_mem) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "doctor",
            "--datadir",
            "memory",
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir: dm,
            json: jm,
            resolved_config: rcm,
            ..
        }) = cli_mem.command
        else {
            panic!("expected Doctor");
        };
        let rep_mem = collect_doctor_report(&DoctorInputs {
            effective_opts: cli_mem.opts,
            doctor_datadir: dm,
            config_status: rcm,
            runtime_config: rt_mem,
            json: jm,
        });
        assert!(rep_mem.healthy);
        assert!(rep_mem.datadir.in_memory);
    }

    #[cfg(not(feature = "ethrexdb"))]
    #[test]
    fn doctor_rejects_ethrexdb_backend_when_feature_not_compiled() {
        let dir = TempDir::new().unwrap();
        let mut cfg_file = NamedTempFile::new().unwrap();
        writeln!(cfg_file, "[storage]\nbackend = \"ethrexdb\"\n").unwrap();

        let (cli, runtime_config) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "doctor",
            "--datadir",
            dir.path().to_str().unwrap(),
            "--config",
            cfg_file.path().to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir,
            json,
            resolved_config,
            ..
        }) = cli.command
        else {
            panic!("expected Doctor subcommand");
        };

        let report = collect_doctor_report(&DoctorInputs {
            effective_opts: cli.opts,
            doctor_datadir: datadir,
            config_status: resolved_config,
            runtime_config,
            json,
        });
        assert!(!report.healthy);
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.name == "config" && c.status == CheckStatus::Error)
        );
    }

    /// The notice says that the datadir opens in place, so it must not show next to a refusal.
    #[cfg(all(target_os = "linux", feature = "ethrexdb", not(feature = "l2")))]
    #[tokio::test]
    async fn doctor_reports_pure_epoch_refusal() {
        let dir = TempDir::new().unwrap();
        let eff = dir.path().join("mainnet");
        {
            let mut store =
                ethrex_storage::Store::new(&eff, ethrex_storage::EngineType::EthrexDbPureRust)
                    .unwrap();
            let genesis = ethrex_config::networks::Network::mainnet()
                .get_genesis()
                .unwrap();
            store.add_initial_state(genesis).await.unwrap();
            store.shutdown().await.unwrap();
        }
        for (self_heal, opens) in [("", true), ("data_epoch = \"e2\"\n", false)] {
            let mut config = NamedTempFile::new().unwrap();
            writeln!(config, "[storage.self_heal]\n{self_heal}").unwrap();
            let (cli, runtime_config) = crate::cli::CLI::try_parse_from_with_config([
                "ethrex",
                "doctor",
                "--datadir",
                dir.path().to_str().unwrap(),
                "--config",
                config.path().to_str().unwrap(),
            ])
            .unwrap();
            let Some(crate::cli::Subcommand::Doctor {
                datadir,
                json,
                resolved_config,
                ..
            }) = cli.command
            else {
                panic!("expected Doctor");
            };
            let report = collect_doctor_report(&DoctorInputs {
                effective_opts: cli.opts,
                doctor_datadir: datadir,
                config_status: resolved_config,
                runtime_config,
                json,
            });
            let report = serde_json::to_string(&report).unwrap();
            assert!(!report.contains("is kept and opened in place"), "{report}");
            assert_eq!(
                report.contains("startup will refuse to open"),
                !opens,
                "{report}"
            );
        }
    }

    #[test]
    fn doctor_explicit_uring_precedence_respects_env_over_toml() {
        let forced_cfg = EthrexDbConfig {
            io_backend: Some(EthrexDbIoBackend::UringBuffered),
            ..Default::default()
        };
        #[cfg(target_os = "linux")]
        assert_eq!(
            resolve_effective_io_selection(None, None, &forced_cfg).unwrap(),
            EffectiveIoSelection::UringBufferedExplicit
        );
        assert_eq!(
            resolve_effective_io_selection(Some("posix"), None, &forced_cfg).unwrap(),
            EffectiveIoSelection::Posix
        );
        assert!(resolve_effective_io_selection(Some("invalid"), None, &forced_cfg).is_err());
    }

    #[test]
    fn io_uring_unavailable_is_warn_by_default_and_error_when_explicitly_forced() {
        let unavailable = IoUringProbeStatus::Unavailable {
            reason: "kernel.io_uring_disabled=2".to_string(),
        };
        assert_eq!(
            evaluate_io_uring(unavailable.clone(), false).status,
            CheckStatus::Warn
        );
        assert_eq!(
            evaluate_io_uring(unavailable, true).status,
            CheckStatus::Error
        );

        let restricted = IoUringProbeStatus::Restricted {
            reason: "Seccomp: 2".to_string(),
        };
        let restricted_check = evaluate_io_uring(restricted, false);
        assert_eq!(restricted_check.status, CheckStatus::Warn);
        assert!(restricted_check.summary.contains("Seccomp: 2"));
    }

    #[test]
    fn doctor_regressions_clap_json_epoch_l2_marker_and_rpc_collision() {
        // 1) `ethrex doctor --datadir --json` must NOT swallow `--json` as the `--datadir` value:
        let (cli_missing_val, rt_missing) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "doctor",
            "--datadir",
            "--json",
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir: d_mv,
            json: j_mv,
            resolved_config: rc_mv,
            ..
        }) = cli_missing_val.command
        else {
            panic!("expected Doctor fallback");
        };
        assert!(
            j_mv,
            "--json must remain true when --datadir misses its value"
        );
        assert!(d_mv.is_none());
        let rep_mv = collect_doctor_report(&DoctorInputs {
            effective_opts: cli_missing_val.opts,
            doctor_datadir: d_mv,
            config_status: rc_mv,
            runtime_config: rt_missing,
            json: j_mv,
        });
        assert!(!rep_mv.healthy);

        // 1b) `--network doctor --bogus` and `ethrex import doctor --bogus` must NOT misidentify
        //     `doctor` as the doctor subcommand:
        assert!(
            crate::cli::CLI::try_parse_from_with_config([
                "ethrex",
                "--network",
                "doctor",
                "--bogus"
            ])
            .is_err(),
            "option value `doctor` after `--network` must not trigger doctor fallback"
        );
        assert!(
            crate::cli::CLI::try_parse_from_with_config(["ethrex", "import", "doctor", "--bogus"])
                .is_err(),
            "positional `doctor` under another subcommand must not trigger doctor fallback"
        );

        // 2) Existing RocksDB datadir with epoch `Some("v1")` vs effective policy epoch `None`
        //    and `auto_reset_on_mismatch = false` must be refused (matches startup line 2049):
        let dir = TempDir::new().unwrap();
        let eff = dir.path().join("mainnet");
        std::fs::create_dir_all(&eff).unwrap();
        crate::labs_self_heal::write_storage_meta(
            &eff,
            &crate::labs_self_heal::StorageDatadirMeta {
                backend: "rocksdb".to_string(),
                data_epoch: Some("v1".to_string()),
                chain_id: Some(1),
                genesis_hash: None,
                sync_mode: Some("snap".to_string()),
            },
        )
        .unwrap();
        let policy_no_epoch = crate::labs_self_heal::L1StoragePolicy {
            backend: "rocksdb",
            is_default_backend: false,
            auto_detected_existing_backend: false,

            explicit_mismatch_opt_in: false,
            explicit_corrupt_opt_in: false,
            data_epoch: None,
            auto_reset_on_mismatch: false,
            auto_reset_on_corrupt: false,
            max_boot_failures: 3,
        };
        let ep_assessment =
            assess_datadir_transition_readonly(&eff, &policy_no_epoch, None, false).unwrap();
        assert!(
            matches!(ep_assessment, DatadirTransitionAssessment::Refused { .. }),
            "epoch Some(v1) -> None mismatch must be Refused, got: {ep_assessment:?}"
        );

        // 3) L2 artifact in datadir must be refused unconditionally even when backend/epoch match:
        let dir_l2 = TempDir::new().unwrap();
        let eff_l2 = dir_l2.path().join("mainnet");
        std::fs::create_dir_all(&eff_l2).unwrap();
        std::fs::write(eff_l2.join("rollup_store.db"), b"l2").unwrap();
        let (cli_l2, rt_l2) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "doctor",
            "--datadir",
            dir_l2.path().to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir: d_l2,
            json: j_l2,
            resolved_config: rc_l2,
            ..
        }) = cli_l2.command
        else {
            panic!("expected Doctor");
        };
        let rep_l2 = collect_doctor_report(&DoctorInputs {
            effective_opts: cli_l2.opts,
            doctor_datadir: d_l2,
            config_status: rc_l2,
            runtime_config: rt_l2,
            json: j_l2,
        });
        assert!(
            !rep_l2.healthy,
            "L2 artifact in L1 datadir must be a hard error: {rep_l2:?}"
        );

        // 4) Interrupted `Corrupt` transition marker (complete valid v1 JSON with `started_unix`)
        //    with `auto_reset_on_corrupt = false` must be refused at the authorization check:
        let dir_mk = TempDir::new().unwrap();
        let eff_mk = dir_mk.path().join("mainnet");
        std::fs::create_dir_all(&eff_mk).unwrap();
        std::fs::write(
            eff_mk.join(".ethrex_transition_in_progress"),
            r#"{"version":1,"reset_kind":"corrupt","target_backend":"ethrexdb-pure","target_epoch":null,"target_chain_id":1,"target_genesis_hash":"0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3","target_sync_mode":"snap","reason":"test","started_unix":1700000000}"#,
        )
        .unwrap();
        let mut cfg_no_corrupt = NamedTempFile::new().unwrap();
        writeln!(
            cfg_no_corrupt,
            "[storage]\nbackend = \"ethrexdb-pure\"\n[storage.self_heal]\nauto_reset_on_corrupt = false\n"
        )
        .unwrap();
        let (cli_mk, rt_mk) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "doctor",
            "--datadir",
            dir_mk.path().to_str().unwrap(),
            "--config",
            cfg_no_corrupt.path().to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir: d_mk,
            json: j_mk,
            resolved_config: rc_mk,
            ..
        }) = cli_mk.command
        else {
            panic!("expected Doctor");
        };
        let rep_mk = collect_doctor_report(&DoctorInputs {
            effective_opts: cli_mk.opts,
            doctor_datadir: d_mk,
            config_status: rc_mk,
            runtime_config: rt_mk,
            json: j_mk,
        });
        assert!(
            !rep_mk.healthy,
            "unauthorized corrupt marker must be a hard error: {rep_mk:?}"
        );
        let mk_cfg = rep_mk.checks.iter().find(|c| c.name == "config").unwrap();
        assert!(
            mk_cfg.summary.contains("refuse to resume"),
            "expected authorization refusal (not JSON parse error), got: {}",
            mk_cfg.summary
        );

        // 5) RPC HTTP/AuthRPC port collision must be reported as a hard error:
        let dir_rpc = TempDir::new().unwrap();
        let (cli_rpc, rt_rpc) = crate::cli::CLI::try_parse_from_with_config([
            "ethrex",
            "--http.port",
            "8551",
            "--authrpc.port",
            "8551",
            "doctor",
            "--datadir",
            dir_rpc.path().to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::cli::Subcommand::Doctor {
            datadir: d_rpc,
            json: j_rpc,
            resolved_config: rc_rpc,
            ..
        }) = cli_rpc.command
        else {
            panic!("expected Doctor");
        };
        let rep_rpc = collect_doctor_report(&DoctorInputs {
            effective_opts: cli_rpc.opts,
            doctor_datadir: d_rpc,
            config_status: rc_rpc,
            runtime_config: rt_rpc,
            json: j_rpc,
        });
        assert!(
            !rep_rpc.healthy,
            "RPC port collision must be a hard error: {rep_rpc:?}"
        );
    }

    #[test]
    fn doctor_reports_deprecated_env_vars_and_valid_migration_snippet_in_human_and_json() {
        const CHILD_ENV: &str = "ETHREX_TEST_DOCTOR_DEPRECATED_ENV_CHILD";
        const DATADIR_ENV: &str = "ETHREX_TEST_DOCTOR_DEPRECATED_DATADIR_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let base = PathBuf::from(std::env::var_os(DATADIR_ENV).unwrap());
            let (cli, runtime_config) = crate::cli::CLI::try_parse_from_with_config([
                "ethrex",
                "doctor",
                "--datadir",
                base.to_str().unwrap(),
                "--json",
            ])
            .unwrap();
            let Some(crate::cli::Subcommand::Doctor {
                datadir,
                json,
                resolved_config,
                ..
            }) = cli.command
            else {
                panic!("expected Doctor subcommand");
            };

            let report = collect_doctor_report(&DoctorInputs {
                effective_opts: cli.opts,
                doctor_datadir: datadir,
                config_status: resolved_config,
                runtime_config,
                json,
            });
            // Deprecated env vars are warnings ONLY (must NOT make `ethrex doctor` fail!):
            assert!(
                report.healthy,
                "deprecated env vars must stay warning-only: {report:?}"
            );
            assert_eq!(report.hard_errors, 0);
            assert!(report.warnings >= 1);

            let env_check = report.checks.iter().find(|c| c.name == "env").unwrap();
            assert_eq!(env_check.status, CheckStatus::Warn);
            assert_eq!(report.deprecated_env_vars.active.len(), 3);

            // Verify `--json` serialization contains both structured entries and valid TOML snippet:
            let json_str = serde_json::to_string_pretty(&report).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
            let active = parsed["deprecated_env_vars"]["active"].as_array().unwrap();
            assert_eq!(active.len(), 3);
            let snippet = parsed["deprecated_env_vars"]["migration_toml_snippet"]
                .as_str()
                .expect("expected migration_toml_snippet in JSON");
            assert!(snippet.contains("[storage.ethrexdb]"));
            assert!(snippet.contains("cache_bytes = 4294967296"));
            assert!(snippet.contains("[storage.self_heal]"));
            assert!(snippet.contains("auto_reset_on_mismatch = true"));

            // Snippet emitted by `ethrex doctor` MUST parse cleanly as an `ethrex.toml`:
            let cfg = crate::config::EthrexConfig::from_toml_str(snippet)
                .unwrap_or_else(|e| panic!("doctor snippet must parse cleanly:\n{snippet}\n{e:#}"));
            assert_eq!(cfg.storage.ethrexdb.cache_bytes, Some(4_294_967_296));
            assert_eq!(cfg.storage.self_heal.auto_reset_on_mismatch, Some(true));

            // Human output must also render the `[WARN ] env` check and copy-pasteable snippet:
            let human = format_human_report(&report);
            assert!(human.contains("[WARN ] env"));
            assert!(human.contains("Suggested ethrex.toml migration snippet:"));
            assert!(human.contains("cache_bytes = 4294967296"));
            assert!(human.contains("auto_reset_on_mismatch = true"));
            assert!(human.contains("ETHREX_ROCKSDB_STATISTICS"));
            return;
        }

        let dir = TempDir::new().unwrap();
        let eff = dir.path().join("mainnet");
        std::fs::create_dir_all(&eff).unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.arg("--exact")
            .arg("doctor::tests::doctor_reports_deprecated_env_vars_and_valid_migration_snippet_in_human_and_json");
        // Strip any ambient deprecated env vars inherited from the parent shell so the test stays
        // strictly hermetic.
        for spec in crate::config::DEPRECATED_ENV_VARS {
            cmd.env_remove(spec.env_var);
        }
        let status = cmd
            .env(CHILD_ENV, "1")
            .env(DATADIR_ENV, dir.path())
            .env("ETHREXDB_CACHE_BYTES", "4294967296")
            .env("ETHREX_AUTO_RESET_ON_MISMATCH", "1")
            .env("ETHREX_ROCKSDB_STATISTICS", "1")
            .status()
            .expect("spawn child test process");
        assert!(status.success(), "child test failed with {status}");
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn doctor_validates_pure_rust_datadir_readonly_and_detects_corruption() {
        let dir = TempDir::new().unwrap();
        let network = Network::PublicNetwork(PublicNetwork::Hoodi);
        let genesis = network.get_genesis().unwrap();
        let eff = compute_effective_datadir_with_genesis(dir.path(), &network, &genesis, false);
        std::fs::create_dir_all(&eff).unwrap();

        {
            let mut store =
                ethrex_storage::Store::new(&eff, ethrex_storage::EngineType::EthrexDbPureRust)
                    .expect("open pure-rust store");
            store
                .add_initial_state(genesis.clone())
                .await
                .expect("init genesis");
            store.shutdown().await.expect("clean shutdown");
        }
        assert!(
            !eff.join("CURRENT").exists(),
            "pure-Rust datadir must not contain RocksDB CURRENT"
        );
        assert!(
            eff.join(CHAIN_HISTORY_SUBDIR).is_dir(),
            "pure-Rust datadir must contain chain_history/"
        );

        let mut opts = Options {
            datadir: dir.path().to_path_buf(),
            network: Some(network.clone()),
            dev: false,
            syncmode: SyncMode::Full,
            storage_backend: Some(StorageBackendArg::EthrexdbPure),
            ..Options::default_l1()
        };
        let report = collect_doctor_report(&DoctorInputs {
            effective_opts: opts.clone(),
            doctor_datadir: None,
            config_status: DoctorConfigStatus::None,
            runtime_config: None,
            json: false,
        });
        assert!(
            report.healthy,
            "doctor must report healthy on valid ethrexdb-pure datadir: {:#?}",
            report.checks
        );
        let cfg_check = report.checks.iter().find(|c| c.name == "config").unwrap();
        assert!(
            cfg_check
                .details
                .iter()
                .any(|d| d.contains("storage.backend (effective): ethrexdb-pure")),
            "expected effective ethrexdb-pure in config details: {:?}",
            cfg_check.details
        );
        let dd_check = report.checks.iter().find(|c| c.name == "datadir").unwrap();
        assert_eq!(dd_check.status, CheckStatus::Ok);
        assert!(
            dd_check
                .details
                .iter()
                .any(|d| d.contains("pure-Rust chain_history/: ok")),
            "expected pure-Rust chain_history ok detail: {:?}",
            dd_check.details
        );
        assert!(
            report
                .datadir
                .artifacts
                .iter()
                .any(|a| a.name == CHAIN_HISTORY_SUBDIR && a.exists && a.size_bytes.is_some()),
            "expected chain_history artifact entry: {:?}",
            report.datadir.artifacts
        );
        assert!(
            !eff.join("CURRENT").exists(),
            "doctor must remain strictly read-only and never create RocksDB CURRENT"
        );

        // Omitted `--storage-backend` under `--syncmode full` auto-detects `ethrexdb-pure`.
        opts.storage_backend = None;
        let auto_report = collect_doctor_report(&DoctorInputs {
            effective_opts: opts.clone(),
            doctor_datadir: None,
            config_status: DoctorConfigStatus::None,
            runtime_config: None,
            json: false,
        });
        assert!(
            auto_report.healthy,
            "auto-detected ethrexdb-pure datadir must be healthy: {:#?}",
            auto_report.checks
        );
        let auto_cfg = auto_report
            .checks
            .iter()
            .find(|c| c.name == "config")
            .unwrap();
        assert!(
            auto_cfg
                .details
                .iter()
                .any(|d| d.contains("storage.backend (effective): ethrexdb-pure")),
            "expected auto-detected ethrexdb-pure: {:?}",
            auto_cfg.details
        );

        // Corrupting `chain_history/manifest.bin` must fail doctor closed strictly read-only.
        let manifest_path = eff.join(CHAIN_HISTORY_SUBDIR).join("manifest.bin");
        let mut bad = std::fs::read(&manifest_path).unwrap();
        bad[0] ^= 0xff;
        std::fs::write(&manifest_path, &bad).unwrap();

        opts.storage_backend = Some(StorageBackendArg::EthrexdbPure);
        let corrupt_report = collect_doctor_report(&DoctorInputs {
            effective_opts: opts,
            doctor_datadir: None,
            config_status: DoctorConfigStatus::None,
            runtime_config: None,
            json: false,
        });
        assert!(
            !corrupt_report.healthy,
            "corrupt chain_history/manifest.bin must fail doctor"
        );
        let corrupt_dd = corrupt_report
            .checks
            .iter()
            .find(|c| c.name == "datadir")
            .unwrap();
        assert_eq!(corrupt_dd.status, CheckStatus::Error);
        assert!(
            corrupt_dd
                .details
                .iter()
                .any(|d| d.contains("pure-Rust chain_history/ integrity error")),
            "expected pure-Rust chain_history integrity error: {:?}",
            corrupt_dd.details
        );
        assert_eq!(
            std::fs::read(&manifest_path).unwrap(),
            bad,
            "doctor must not modify corrupt manifest.bin"
        );
        // Restore manifest.bin so the datadir is healthy, then verify explicit `--snap-version 2`
        // with `ethrexdb-pure` is only warned about, as startup falls back to snap/1.
        bad[0] ^= 0xff;
        std::fs::write(&manifest_path, &bad).unwrap();
        let mut snap2_opts = Options {
            datadir: dir.path().to_path_buf(),
            network: Some(network.clone()),
            dev: false,
            syncmode: SyncMode::Full,
            storage_backend: Some(StorageBackendArg::EthrexdbPure),
            snap_version: ethrex_p2p::sync::SnapVersion::V2,
            ..Options::default_l1()
        };
        let snap2_report = collect_doctor_report(&DoctorInputs {
            effective_opts: snap2_opts.clone(),
            doctor_datadir: None,
            config_status: DoctorConfigStatus::None,
            runtime_config: None,
            json: false,
        });
        assert!(
            snap2_report.healthy,
            "--snap-version 2 is ignored, not an error: {snap2_report:?}"
        );
        let snap2_cfg = snap2_report
            .checks
            .iter()
            .find(|c| c.name == "config")
            .unwrap();
        assert!(
            snap2_cfg.summary.contains("--snap-version 2")
                || snap2_cfg
                    .details
                    .iter()
                    .any(|d| d.contains("--snap-version 2")),
            "expected a --snap-version 2 warning: {snap2_cfg:?}"
        );

        // Now corrupt a compacted cold segment payload IN-PLACE (same byte length) — doctor's
        // full segment CRC verification MUST catch it!
        let seg_path = eff.join(CHAIN_HISTORY_SUBDIR).join("seg-000000.dat");
        let mut seg_bytes = std::fs::read(&seg_path).unwrap();
        assert!(seg_bytes.len() > 16, "expected populated cold segment");
        let last_idx = seg_bytes.len() - 1;
        seg_bytes[last_idx] ^= 0x55;
        std::fs::write(&seg_path, &seg_bytes).unwrap();
        snap2_opts.snap_version = ethrex_p2p::sync::SnapVersion::Auto;
        let seg_corrupt_report = collect_doctor_report(&DoctorInputs {
            effective_opts: snap2_opts.clone(),
            doctor_datadir: None,
            config_status: DoctorConfigStatus::None,
            runtime_config: None,
            json: false,
        });
        assert!(
            !seg_corrupt_report.healthy,
            "same-length compacted segment CRC corruption MUST fail doctor"
        );

        // Removing `chain_history/` beside an existing `ethrexdb.dat` MUST fail doctor both when
        // `ethrexdb-pure` is selected AND when omitted (auto-detected hybrid without CURRENT,
        // Pass 2 P1 #9)!
        std::fs::remove_dir_all(eff.join(CHAIN_HISTORY_SUBDIR)).unwrap();
        let missing_hist_report = collect_doctor_report(&DoctorInputs {
            effective_opts: snap2_opts.clone(),
            doctor_datadir: None,
            config_status: DoctorConfigStatus::None,
            runtime_config: None,
            json: false,
        });
        assert!(
            !missing_hist_report.healthy,
            "missing chain_history/ beside ethrexdb.dat MUST fail doctor"
        );
        snap2_opts.storage_backend = None;
        let missing_both_hist_report = collect_doctor_report(&DoctorInputs {
            effective_opts: snap2_opts,
            doctor_datadir: None,
            config_status: DoctorConfigStatus::None,
            runtime_config: None,
            json: false,
        });
        assert!(
            !missing_both_hist_report.healthy,
            "missing BOTH CURRENT and chain_history/ beside genesis ethrexdb.dat MUST fail doctor"
        );
    }
}
