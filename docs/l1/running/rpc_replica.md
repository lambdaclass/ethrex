# Horizontal Read-Only RPC Scaling (`ethrex-rpc-replica`)

`ethrex-rpc-replica` runs multiple lightweight, strictly read-only JSON-RPC server processes against a **shared on-disk `EthrexDB` (or `RocksDB`) datadir** so read RPC traffic can scale horizontally across worker processes without duplicating P2P, Auth-RPC, or block-validation loops.

## Architecture (Stage 1)

Each `ethrex-rpc-replica` process:

1. **Mounts the datadir strictly read-only (`LOCK_SH`, no lock creation):** Resolves `--datadir` to a concrete immutable target directory and opens storage through `Store::open_read_only_strict_with_config`, which opens `.ethrex_datadir.lock` strictly `O_RDONLY`, verifies regular-file and directory `(dev, ino)` identity before and after acquiring `LOCK_SH`, and never falls back to creating `.ethrex_datadir.lock`. Replicas spawn zero writer, executor, witness, mempool-prewarm, P2P, or Auth-RPC threads, and multiple replica processes can mount the exact same snapshot directory concurrently. (Because the upstream `rocksdb` Rust binding internally calls `fs::create_dir_all(&path)` when opening read-only CFs, snapshot target directories should remain immutable — or be mounted read-only — rather than removed/renamed out from under an opening replica; rotate snapshots via atomic symlink swaps over immutable target directories.)
2. **Reuses Ethrex's zero-clone HTTP fast path:** Parses UTF-8 JSON bodies and validates batch limits *before* pinning the active snapshot (returning `-32700` with `id: null` on invalid JSON syntax/structure), then loads `Arc<ActiveSnapshot>` wait-free via `ArcSwap` directly into `ethrex-rpc`'s `dispatch_public_request` pipeline (HTTP/1.1 + cleartext HTTP/2 auto-detect, `TCP_NODELAY`, direct response serialization, bounded batch concurrency, and shared-deadline `SIGINT`/`SIGTERM` draining with forced connection abort and bounded Tokio runtime shutdown).
3. **Fails closed on mutating/admin/engine RPCs:** Every single request and batch element is checked against a strict sorted allowlist of 42 read-only `eth_*`, `net_*`, and `web3_*` methods before dispatch. Transaction submission (`eth_sendRawTransaction`, `eth_sendTransaction`), stateful filter/subscription mutations (`eth_newFilter`, `eth_subscribe`, ...), unbudgeted BAL regeneration (`eth_getBlockAccessList`), `engine_*`, `admin_*`, `debug_*`, `txpool_*`, and `testing_*` are rejected with JSON-RPC `-32601` (`Method not found`).
4. **Atomically refreshes pinned snapshots (`--refresh-ms`):** A lightweight read-only poller captures a zero-write fingerprint of the canonicalized target directory (`stat()`, `ethrexdb.dat` dual 4 KiB CoW root pages, `ethrexdb.code`, RocksDB `CURRENT` + active `MANIFEST-*` tail + sorted SST/WAL metadata, and `chain_history/manifest.bin`). When unchanged, idle polling causes zero DB reopens and zero cache churn. When an atomic snapshot symlink advances to a new immutable snapshot directory, the replica atomically reserves a live-DB slot (capped at 2 live instances including draining backends and cancelled opens), opens and verifies the candidate on a blocking worker (enforcing identical `chain_id`, identical verified genesis block #0, non-decreasing `block_number`, and post-open directory consistency), enforces a universal read-only canonical head visibility ceiling across all canonical block/body/transaction/safe/finalized lookups, atomically swaps `ArcSwap`, and offloads retired DB teardown onto blocking workers via `ActiveSnapshot::drop`.

## Building

Build with `EthrexDB` support enabled (required for `EthrexDB` datadirs):

```bash
cargo build --release -p ethrex-rpc-replica --features ethrexdb
```

For plain `RocksDB` datadirs without `EthrexDB`:

```bash
cargo build --release -p ethrex-rpc-replica
```

## Usage

Launch multiple replicas pointing at the same read-only datadir (or an atomic snapshot symlink) on separate ports behind an HTTP load balancer (Nginx, HAProxy, Envoy):

```bash
# Replica 1
ethrex-rpc-replica \
  --datadir /mnt/nvme/ethrex-snapshot \
  --http.addr 127.0.0.1 \
  --http.port 8545 \
  --storage-backend ethrexdb \
  --refresh-ms 500

# Replica 2 (sharing the exact same datadir via LOCK_SH)
ethrex-rpc-replica \
  --datadir /mnt/nvme/ethrex-snapshot \
  --http.addr 127.0.0.1 \
  --http.port 8546 \
  --storage-backend ethrexdb \
  --refresh-ms 500
```

### CLI Options

| Flag | Default | Description |
| --- | --- | --- |
| `--datadir <PATH>` | *(required)* | Path to an existing Ethrex datadir (or symlink to a snapshot directory containing `.ethrex_datadir.lock`) to mount strictly read-only. |
| `--http.addr <ADDRESS>` | `127.0.0.1` | Listening IP address for the HTTP JSON-RPC server. |
| `--http.port <PORT>` | `8545` | Listening TCP port for the HTTP JSON-RPC server. |
| `--storage-backend <BACKEND>` | `auto` | Enforce backend layout: `auto`, `ethrexdb`, or `rocksdb`. Fails closed on mismatch (refuses to mount an EthrexDB hybrid datadir as plain `rocksdb`). |
| `--refresh-ms <MS>` | `500` | Polling cadence (ms) for zero-write datadir change detection; actual swap latency also includes candidate read-only open time. Set `0` to disable polling. |
| `--rpc-gas-cap <GAS>` | `50000000` | Maximum gas cap for simulation calls (`eth_call`, `eth_estimateGas`, `eth_createAccessList`). Set `0` to disable the cap. |
| `--log.level <LEVEL>` | `info` | Tracing filter level (`error`, `warn`, `info`, `debug`, `trace`). |

### Health & Readiness Endpoint

Each replica exposes `GET /health` returning `200 OK` with the pinned canonical head metadata and refresh health:

```json
{
  "status": "ok",
  "mode": "read-only-replica",
  "chainId": 1,
  "genesisHash": "0x...",
  "blockNumber": 22000000,
  "blockHash": "0x...",
  "stateRoot": "0x...",
  "backend": "ethrexdb",
  "snapshotGeneration": 1,
  "consecutiveRefreshFailures": 0
}
```

If a background refresh attempt fails (for example, a transient lock, rollback attempt, or chain mismatch), the replica continues serving its pinned snapshot and reports `consecutiveRefreshFailures` and `lastRefreshError` on `GET /health`.

## Stage 1 Deployment Pattern vs. Stage 2 Live-Writer CoW Coordination

### Stage 1 (Available Today — Mutual-Exclusion Protected)

In Stage 1, `.ethrex_datadir.lock` enforces strict `LOCK_EX` (writer) vs. `LOCK_SH` (read-only replicas) mutual exclusion:

- **N replicas can mount the same stopped datadir or copy-on-write filesystem snapshot (ZFS / LVM / Btrfs / XFS reflink) simultaneously** via `LOCK_SH` with zero replica-side writes.
- **Snapshot prerequisites:** To guarantee zero writes during replica startup, the mounted snapshot directory must already contain `.ethrex_datadir.lock` as a regular file (all writer-initialized Ethrex datadirs include it; if publishing a custom checkpoint directory that omits it, pre-create an empty `.ethrex_datadir.lock` before exposing the snapshot to replicas). Coordination via `.ethrex_datadir.lock` assumes participating `ethrex` writers that honor `LOCK_EX`. Also note that if the source node persisted an external `CodeSlab` path outside the datadir, filesystem snapshots must keep that external slab self-contained or immutable (default datadir-managed `ethrexdb.code` is already self-contained inside the datadir). Filesystem-level CoW snapshots (ZFS/LVM/reflink) avoid duplicating `ethrexdb.dat`, whereas `Store::create_checkpoint` on hybrid datadirs copies state/code files.
- **Zero-downtime head updates via atomic symlink swap:** Publish each new immutable snapshot directory (e.g., `/mnt/nvme/snapshots/block_N`), atomically flip a symlink (`ln -s` + `mv -T` / `rename` `active.next -> active`), and all running `ethrex-rpc-replica` instances pointing at `--datadir /mnt/nvme/active` detect the new target on their next `--refresh-ms` poll, verify chain ID, genesis hash, and non-decreasing block height (same-height reorgs are accepted; rollbacks to strictly lower block heights are rejected), atomically swap `ArcSwap`, and release the previous directory's `LOCK_SH` once in-flight queries finish.

### Stage 2 (Planned in `ethrexdb` — Live Single-Directory CoW Reader Epochs)

Directly sharing a **live, actively writing** `EthrexDB` directory without a snapshot/symlink indirection requires bounded **CoW reader-epoch coordination** inside `ethrexdb` (a shared-memory reader slot table with stale-PID reaping and max-pin TTL so the writer's page allocator never reclaims a freed 4 KiB page while any replica holds a query pinned to `generation - k`). Until Stage 2 lands in `ethrexdb`, Stage 1 intentionally fails closed whenever a live writer holds `LOCK_EX` on the same directory so replicas can never observe torn or recycled pages.
