#![forbid(unsafe_code)]
#![recursion_limit = "256"]

//! Read-only horizontal JSON-RPC replica sharing an on-disk EthrexDB or RocksDB datadir.
//!
//! Each replica mounts the datadir strictly read-only via
//! `Store::open_read_only_strict_with_config` (`LOCK_SH`, requiring an existing regular
//! `.ethrex_datadir.lock` so zero files are ever created), spawns zero writer/executor/P2P/Auth-RPC
//! threads, reuses `ethrex-rpc`'s zero-clone `Arc<RpcApiContext>` fast path, rejects all
//! mutating/admin/engine/filter/txpool methods fail-closed (`-32601`), enforces the read-only head
//! visibility ceiling, and supports atomic wait-free `ArcSwap` head-snapshot refreshes with strict
//! chain/genesis/head-progression validation, bounded live database instances, cancellation-safe
//! off-worker DB teardown, and bounded shutdown draining.

pub mod cli;
pub mod policy;
pub mod server;
pub mod snapshot;

pub use cli::{CliOptions, DEFAULT_REFRESH_MS, ReplicaConfig, StorageBackendChoice};
pub use policy::{READ_ONLY_REPLICA_METHODS, is_allowed_read_only_method};
pub use server::{BoundRpcReplica, DEFAULT_SHUTDOWN_DRAIN_TIMEOUT};
pub use snapshot::{
    ActiveSnapshot, DatadirFingerprint, HeadSnapshot, RefreshOutcome, RefreshStatus, ReplicaError,
    ReplicaState, ValidatedLayout, validate_backend_choice,
};
