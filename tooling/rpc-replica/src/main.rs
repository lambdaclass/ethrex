#![forbid(unsafe_code)]

use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::Instant;

use clap::Parser;
use ethrex_rpc_replica::{
    BoundRpcReplica, CliOptions, DEFAULT_SHUTDOWN_DRAIN_TIMEOUT, ReplicaConfig,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let opts = CliOptions::parse();

    let filter = match EnvFilter::try_new(&opts.log_level) {
        Ok(filter) => filter,
        Err(err) => {
            eprintln!("Invalid --log.level {:?}: {err}", opts.log_level);
            return ExitCode::FAILURE;
        }
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .init();

    let cancel = CancellationToken::new();
    let shutdown_deadline = Arc::new(OnceLock::<Instant>::new());
    let main_done = Arc::new((Mutex::new(false), Condvar::new()));

    // Spawn an independent OS thread with its own isolated single-threaded Tokio runtime to
    // listen for SIGINT/SIGTERM and enforce the hard shutdown deadline. Because this supervisor
    // shares zero workers with the RPC runtime, even 100% wedged RPC workers cannot delay signal
    // reception or prevent bounded termination.
    if let Err(err) = spawn_independent_shutdown_supervisor(
        cancel.clone(),
        Arc::clone(&shutdown_deadline),
        Arc::clone(&main_done),
    ) {
        error!(error = %err, "Failed to register independent shutdown signal supervisor");
        return ExitCode::FAILURE;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            error!(error = %err, "Failed to initialize Tokio runtime");
            mark_main_done(&main_done);
            return ExitCode::FAILURE;
        }
    };

    let exit_code = runtime.block_on(async_main(opts, cancel));

    // Charge Tokio runtime teardown strictly against the single shared shutdown deadline.
    let runtime_budget = match shutdown_deadline.get() {
        Some(deadline) => deadline.saturating_duration_since(Instant::now()),
        None => DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
    };
    runtime.shutdown_timeout(runtime_budget);
    mark_main_done(&main_done);
    exit_code
}

fn mark_main_done(main_done: &(Mutex<bool>, Condvar)) {
    let (lock, cvar) = main_done;
    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
    *done = true;
    cvar.notify_all();
}

async fn async_main(opts: CliOptions, cancel: CancellationToken) -> ExitCode {
    let config = ReplicaConfig::from(opts);
    let replica = tokio::select! {
        _ = cancel.cancelled() => {
            info!("Shutdown signal received during startup; exiting cleanly");
            return ExitCode::SUCCESS;
        }
        res = BoundRpcReplica::bind(config) => match res {
            Ok(replica) => replica,
            Err(err) => {
                error!(error = %err, "Failed to start ethrex-rpc-replica");
                return ExitCode::FAILURE;
            }
        }
    };

    match replica.serve(cancel).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(error = %err, "ethrex-rpc-replica exited with error");
            ExitCode::FAILURE
        }
    }
}

fn spawn_independent_shutdown_supervisor(
    cancel: CancellationToken,
    shutdown_deadline: Arc<OnceLock<Instant>>,
    main_done: Arc<(Mutex<bool>, Condvar)>,
) -> std::io::Result<()> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<std::io::Result<()>>(1);
    std::thread::Builder::new()
        .name("replica-shutdown".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };

            let signaled = rt.block_on(async move {
                #[cfg(unix)]
                {
                    let mut sigint = match tokio::signal::unix::signal(
                        tokio::signal::unix::SignalKind::interrupt(),
                    ) {
                        Ok(s) => s,
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return false;
                        }
                    };
                    let mut sigterm = match tokio::signal::unix::signal(
                        tokio::signal::unix::SignalKind::terminate(),
                    ) {
                        Ok(s) => s,
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return false;
                        }
                    };
                    let _ = ready_tx.send(Ok(()));
                    tokio::select! {
                        _ = sigint.recv() => {}
                        _ = sigterm.recv() => {}
                    }
                    true
                }
                #[cfg(not(unix))]
                {
                    let _ = ready_tx.send(Ok(()));
                    tokio::signal::ctrl_c().await.is_ok()
                }
            });

            if !signaled {
                return;
            }

            // Record the hard deadline and cancel BEFORE any logging or other I/O (never invoke
            // tracing/stdout/stderr from the supervisor thread so a blocked pipe or logger lock
            // can never stall cancellation or the forced-exit watchdog).
            let deadline = Instant::now() + DEFAULT_SHUTDOWN_DRAIN_TIMEOUT;
            let _ = shutdown_deadline.set(deadline);
            cancel.cancel();

            // Hard watchdog on this independent OS thread: if graceful drain + runtime teardown
            // does not complete by `deadline` (e.g. all RPC workers blocked in synchronous I/O),
            // terminate the process immediately without blocking on logging.
            let (lock, cvar) = &*main_done;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    std::process::exit(1);
                }
                let (guard, timeout_res) = cvar
                    .wait_timeout(done, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                done = guard;
                if timeout_res.timed_out() && !*done {
                    std::process::exit(1);
                }
            }
        })?;

    ready_rx.recv().map_err(|_| {
        std::io::Error::other(
            "shutdown supervisor thread exited before registering signal handlers",
        )
    })?
}
