use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use ethrex_rpc::{
    HttpServerConfig, serve_http_with_drain_timeout, serve_read_only_http_request_with,
};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;
use tracing::{debug, info, warn};

use crate::cli::ReplicaConfig;
use crate::policy::is_allowed_read_only_method;
use crate::snapshot::{HeadSnapshot, RefreshOutcome, RefreshStatus, ReplicaError, ReplicaState};

/// Maximum total duration `BoundRpcReplica::serve` waits across HTTP connection draining and
/// background refresh-task termination after shutdown cancellation.
pub const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    status: &'static str,
    mode: &'static str,
    #[serde(flatten)]
    head: HeadSnapshot,
    #[serde(flatten)]
    refresh: RefreshStatus,
}

async fn handle_replica_rpc(State(state): State<Arc<ReplicaState>>, request: Request) -> Response {
    // Parse and validate the HTTP body + JSON-RPC envelope BEFORE pinning `ActiveSnapshot`.
    // `ActiveSnapshot::drop` guarantees off-worker teardown if this request (or cancellation)
    // releases the final reference to a retired database generation.
    let (response, _maybe_active) = serve_read_only_http_request_with(
        request,
        || state.load_active(),
        |snap| snap.context(),
        is_allowed_read_only_method,
    )
    .await;
    response
}

async fn handle_health(State(state): State<Arc<ReplicaState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        mode: "read-only-replica",
        head: state.head_snapshot(),
        refresh: state.refresh_status(),
    })
}

/// A bound, strictly read-only JSON-RPC replica ready to serve requests.
pub struct BoundRpcReplica {
    listener: TcpListener,
    local_addr: SocketAddr,
    state: Arc<ReplicaState>,
    shutdown_drain_timeout: Duration,
}

impl BoundRpcReplica {
    /// Opens the shared datadir read-only (`LOCK_SH`) and binds the HTTP listener.
    pub async fn bind(config: ReplicaConfig) -> Result<Self, ReplicaError> {
        let bind_addr = SocketAddr::new(config.http_addr, config.http_port);
        let state = tokio::task::spawn_blocking(move || ReplicaState::open_initial(config))
            .await
            .map_err(|err| ReplicaError::TaskJoin(err.to_string()))??;
        let state = Arc::new(state);

        let listener = TcpListener::bind(bind_addr)
            .await
            .map_err(|source| ReplicaError::Bind {
                addr: bind_addr,
                source,
            })?;
        let local_addr = listener.local_addr().map_err(|source| ReplicaError::Bind {
            addr: bind_addr,
            source,
        })?;

        let head = state.head_snapshot();
        info!(
            addr = %local_addr,
            datadir = %state.datadir().display(),
            backend = head.backend,
            chain_id = head.chain_id,
            genesis_hash = %head.genesis_hash,
            block_number = head.block_number,
            block_hash = %head.block_hash,
            refresh_ms = state.refresh_interval().as_millis() as u64,
            "Read-only RPC replica bound"
        );

        Ok(Self {
            listener,
            local_addr,
            state,
            shutdown_drain_timeout: DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
        })
    }

    /// Overrides the shared bounded graceful drain timeout used after shutdown cancellation.
    pub fn with_shutdown_drain_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_drain_timeout = timeout;
        self
    }

    /// Returns the actual bound socket address (useful when binding port `0` in tests).
    #[inline]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns a handle to the hot-swappable read-only [`ReplicaState`].
    #[inline]
    pub fn state(&self) -> Arc<ReplicaState> {
        Arc::clone(&self.state)
    }

    /// Serves read-only JSON-RPC traffic (and optional periodic head-snapshot refresh) until
    /// `cancel` is triggered, then drains and forcibly cancels any remaining HTTP connections and
    /// stops the refresh loop within one shared bounded shutdown deadline before releasing
    /// `LOCK_SH`.
    pub async fn serve(self, cancel: CancellationToken) -> Result<(), ReplicaError> {
        let router = Router::new()
            .route("/", post(handle_replica_rpc))
            .route("/health", get(handle_health))
            .layer(CorsLayer::permissive())
            .with_state(Arc::clone(&self.state));

        let refresh_guard = RefreshTaskGuard {
            cancel: cancel.clone(),
            handle: spawn_refresh_task(Arc::clone(&self.state), cancel.clone()),
        };
        let drain_timeout = self.shutdown_drain_timeout;

        let shutdown_started = Arc::new(tokio::sync::OnceCell::<Instant>::new());
        let shutdown_started_clone = Arc::clone(&shutdown_started);
        let cancel_for_http = cancel.clone();

        // `serve_http_with_drain_timeout` owns every accepted connection inside a `JoinSet` and
        // aborts + bounded-reaps all remaining connections when `drain_timeout` elapses.
        let serve_result = serve_http_with_drain_timeout(
            self.listener,
            router,
            HttpServerConfig::default(),
            async move {
                cancel_for_http.cancelled().await;
                let _ = shutdown_started_clone.set(Instant::now());
            },
            drain_timeout,
        )
        .await
        .map_err(ReplicaError::Serve);

        // Compute remaining budget from the single shared shutdown deadline for joining the
        // background refresh task.
        cancel.cancel();
        let started = shutdown_started.get().copied().unwrap_or_else(Instant::now);
        let deadline = started + drain_timeout;
        refresh_guard
            .shutdown_bounded(deadline, drain_timeout)
            .await;

        info!(
            addr = %self.local_addr,
            "Read-only RPC replica shut down cleanly"
        );
        serve_result
    }
}

/// RAII owner for the background refresh task: if the enclosing `serve` future is dropped or
/// aborted at ANY point (including mid-shutdown), cancels the token and aborts the refresh task
/// immediately so it can never outlive `serve` or retain a snapshot/lock.
struct RefreshTaskGuard {
    cancel: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl RefreshTaskGuard {
    async fn shutdown_bounded(mut self, deadline: Instant, total_budget: Duration) {
        self.cancel.cancel();
        // Keep `self.handle` stored inside `self` while awaiting so dropping `serve()` mid-await
        // still triggers `RefreshTaskGuard::drop` -> `handle.abort()`.
        let Some(handle) = self.handle.as_mut() else {
            return;
        };
        match tokio::time::timeout_at(deadline, &mut *handle).await {
            Ok(Ok(())) => {
                self.handle = None;
            }
            Ok(Err(err)) => {
                self.handle = None;
                warn!(error = %err, "Head-snapshot refresh task terminated unexpectedly");
            }
            Err(_) => {
                warn!(
                    timeout_ms = total_budget.as_millis() as u64,
                    "Head-snapshot refresh task did not stop within shared shutdown deadline; aborting"
                );
                handle.abort();
                // Do not extend past `deadline`; `Drop` is a safe no-op if already aborted.
                let _ = tokio::time::timeout(Duration::ZERO, &mut *handle).await;
                self.handle = None;
            }
        }
    }
}

impl Drop for RefreshTaskGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

fn spawn_refresh_task(
    state: Arc<ReplicaState>,
    cancel: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let interval_dur = state.refresh_interval();
    if interval_dur == Duration::ZERO {
        return None;
    }

    Some(tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval_dur);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Consume the immediate tick at t=0; initial snapshot was just opened.
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let outcome = tokio::select! {
                        _ = cancel.cancelled() => break,
                        res = state.refresh_if_changed() => res,
                    };
                    match outcome {
                        Ok(RefreshOutcome::HeadAdvanced) => {
                            let head = state.head_snapshot();
                            info!(
                                block_number = head.block_number,
                                block_hash = %head.block_hash,
                                state_root = %head.state_root,
                                snapshot_generation = head.snapshot_generation,
                                "Read-only RPC replica advanced to newer head snapshot"
                            );
                        }
                        Ok(RefreshOutcome::SameHeightReorg) => {
                            let head = state.head_snapshot();
                            info!(
                                block_number = head.block_number,
                                block_hash = %head.block_hash,
                                state_root = %head.state_root,
                                snapshot_generation = head.snapshot_generation,
                                "Read-only RPC replica swapped to reorganized head at same height"
                            );
                        }
                        Ok(RefreshOutcome::SnapshotRefreshed) => {
                            let head = state.head_snapshot();
                            info!(
                                block_number = head.block_number,
                                block_hash = %head.block_hash,
                                snapshot_generation = head.snapshot_generation,
                                "Read-only RPC replica refreshed pinned snapshot"
                            );
                        }
                        Ok(RefreshOutcome::Unchanged) => {
                            debug!("Read-only RPC replica datadir unchanged; keeping pinned snapshot");
                        }
                        Err(err) => {
                            warn!(
                                error = %err,
                                "Head snapshot refresh skipped; continuing to serve pinned snapshot"
                            );
                        }
                    }
                }
            }
        }
    }))
}
