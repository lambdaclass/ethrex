# Configuration

This page covers configuration options for running an L1 node with ethrex via CLI flags, environment variables, or a typed `ethrex.toml` configuration file. For the complete flag reference, see the [CLI reference](../../CLI.md).

## Configuration File (`--config`)

You can configure an L1 node (and L1 maintenance subcommands such as `import`, `export`, `check-db`, and `removedb`) with a strongly-typed TOML file:

```sh
ethrex --config /path/to/ethrex.toml
```

See the complete annotated template in [ethrex.toml.example](./ethrex.toml.example).

### Precedence Rules

Effective configuration is resolved strictly from highest to lowest precedence:

1. **Explicit CLI flags** (for example `--http.port 8545`, `--metrics`)
2. **Explicit environment variables** (for example `ETHREX_HTTP_PORT`, `RAYON_NUM_THREADS`, `TOKIO_WORKER_THREADS`)
3. **Values in `ethrex.toml`** (loaded via `--config <PATH>`)
4. **Built-in typed defaults**

When `--config` is omitted, existing valid CLI and environment-variable invocations behave the same; cross-field dependencies (`metrics.profiling`, `ws.addr`/`ws.port`) and protocol limits (`builder.extra_data` <= 32 bytes) are validated on the final effective values.

### Strict Validation (Fail-Closed)

- Every section in `ethrex.toml` rejects unknown keys (`#[serde(deny_unknown_fields)]`), so typos or removed keys fail immediately at startup instead of being silently ignored.
- Range, enum, enode URL, port (`u16`), header `extra_data` (32-byte Ethereum limit), and cross-field constraints (such as `metrics.profiling = true` requiring `metrics.enabled = true`, `rpc.ws_addr` / `rpc.ws_port` requiring `rpc.ws_enabled = true`, and `node.dev = true` requiring a build with the `dev` Cargo feature) are validated before starting the node.
- Destructive one-shot flags such as `--force` are intentionally CLI-only and not accepted in `ethrex.toml`.
- Store `ethrex.toml` outside your base `datadir` (for example `/etc/ethrex/ethrex.toml`) so automatic migration of a legacy unsuffixed datadir does not relocate the configuration file.

### Sections Overview

| Section | Key Fields | Notes |
| --- | --- | --- |
| `[node]` | `network`, `datadir`, `dev`, `log_level`, `log_color`, `log_dir`, `no_migrate`, `skip_genesis_validation`, `precompute_witnesses`, `max_reorg_depth` | Also includes benchmarking/debug toggles (`no_precompile_cache`, `no_bal_*`). |
| `[mempool]` | `max_size`, `min_tip`, `private`, `price_bump`, `blob_price_bump`, `gap_admit_occupancy_threshold`, `max_queued_txs_per_account` | `gap_admit_occupancy_threshold` must be in `0..=100`. |
| `[storage]` | `backend`, `rocksdb_block_cache_size`, `code_cache_size` | `backend` accepts `"ethrexdb"` or `"rocksdb"`. |
| `[storage.ethrexdb]` | `cache_bytes`, `workers`, `io_backend`, `direct_io`, `code_slab`, `code_slab_path`, `lidx`, `auto_sflt`, `sflt_path`, `pin_base_snapshot`, `flat_cache_mib`, `tight_stream`, `ira_arena` | Overridden by explicit `ETHREXDB_*` / `ETHREX_IRA_ARENA` env vars; `io_backend` accepts `"posix"`, `"uring-buffered"`, or `"uring-direct"`. |
| `[storage.self_heal]` | `auto_reset_on_mismatch`, `auto_reset_on_corrupt`, `max_boot_failures`, `data_epoch` | Overridden by explicit `ETHREX_AUTO_RESET_*` / `ETHREX_MAX_BOOT_FAILURES` / `ETHREX_DATA_EPOCH` env vars; `max_boot_failures >= 1`. |
| `[sync]` | `mode`, `snap_version`, `history_chain`, `history_transactions` | `snap_version` accepts `"auto"` (default), `"1"`, or `"2"`, and is overridden by `--snap-version` / `ETHREX_SNAP_VERSION`; `history_chain` accepts `"off"`, `"postmerge"`, `"all"`, or a block number. |
| `[p2p]` | `disabled`, `addr`, `nat_extip`, `port`, `discovery_port`, `discv4`, `discv5`, `bootnodes`, `target_peers`, `tx_broadcasting_interval_ms`, `lookup_interval_ms`, `blob_sampling`, `blob_eager_provider` | Ports are validated as `u16`; intervals must be `> 0`. |
| `[rpc]` | `http_addr`, `http_port`, `http_api`, `gas_cap`, `ws_enabled`, `ws_addr`, `ws_port`, `ipc_path`, `max_blocks_per_filter`, `max_logs_per_response`, `max_log_query_work`, `log_query_work_budget`, `authrpc_addr`, `authrpc_port`, `authrpc_jwtsecret`, `authrpc_max_inflight_body_size` | `http_api` rejects `"engine"`; `authrpc_max_inflight_body_size >= 134217728` (128 MiB). |
| `[metrics]` | `enabled`, `addr`, `port`, `profiling` | `profiling = true` requires effective `enabled = true`. |
| `[builder]` | `extra_data`, `gas_limit`, `max_blobs` | `max_blobs >= 1`. |
| `[runtime]` | `rayon_threads`, `tokio_threads` | Each `>= 1`; overridden by `RAYON_NUM_THREADS` / `RAYON_RS_NUM_CPUS` and `TOKIO_WORKER_THREADS`. |

## Sync Modes

Ethrex supports different sync modes for node operation:

- **snap** (default): Fast sync using state snapshots (recommended for most users).
- **full**: Downloads and verifies the entire chain.

Set the sync mode with:

```sh
ethrex --syncmode <mode>
```

## File Locations

By default, ethrex stores its data in:

- Linux: `~/.local/share/ethrex`
- macOS: `~/Library/Application Support/ethrex`

You can change the data directory with:

```sh
ethrex --datadir <path>
```

## Ports

Default ports used by ethrex:

- `8545`: JSON-RPC (HTTP)
- `8551`: Auth JSON-RPC
- `30303`: P2P networking (TCP/UDP)
- `9090`: Metrics

You can change ports with the corresponding flags: `--http.port`, `--authrpc.port`, `--p2p.port`, `--discovery.port`, `--metrics.port` (or their counterparts in `ethrex.toml`).

The HTTP JSON-RPC and Auth RPC servers listen on `127.0.0.1` by default so a fresh install on a public host is not exposed to the open internet. P2P networking and metrics listen on `0.0.0.0`. Use the corresponding `--http.addr`, `--authrpc.addr`, `--metrics.addr` flags to override.

The HTTP RPC also restricts which JSON-RPC namespaces it serves. By default only `eth`, `net`, and `web3` are reachable; enable `admin`, `debug`, or `txpool` explicitly with `--http.api` (or `rpc.http_api` in `ethrex.toml`), for example:

```sh
ethrex --http.api eth,net,web3,debug
```

`--http.api` is independent of `--http.addr`: it controls which methods are served on the port, not who can reach it. If you also need remote callers to reach the RPC port, pass `--http.addr 0.0.0.0` — only do so when the node sits behind a trusted firewall or reverse proxy, since the `admin_*`, `debug_*`, and `txpool_*` namespaces are unauthenticated.

## Log Levels

Control log verbosity with:

```sh
ethrex --log.level <level>
```

Levels: `error`, `warn`, `info` (default), `debug`, `trace`

## Dev Mode (Localnet)

For local development and testing, you can use dev mode:

```sh
ethrex --dev
```

This runs a local network with block production and no external peers. This network has a list of [predefined accounts](https://github.com/lambdaclass/ethrex/blob/main/fixtures/keys/private_keys_l1.txt) with funds for testing purposes.

## Diagnostics (`ethrex doctor`)

Run read-only, non-destructive host, storage, and configuration diagnostics before starting or upgrading a node:

```sh
ethrex doctor --config /path/to/ethrex.toml
ethrex doctor --datadir /var/lib/ethrex --json
```

`ethrex doctor` inspects:

- **CPU & Memory**: `effective_fast_cpus()`, Linux affinity mask (`Cpus_allowed_list`), physical vs cgroup RAM, and `SIGMA`-class 32 GiB safety recommendations.
- **Linux `io_uring`**: kernel `io_uring_disabled` sysctl and non-destructive ring availability probe (clean non-Linux fallback; hard error if config explicitly forces `uring-*` while unavailable).
- **File Descriptor Limits**: soft/hard `RLIMIT_NOFILE` (warns when `< 4096` for Snap Sync).
- **Datadir & Storage**: directory existence, read-only write-permission probe, free disk space (warns if `< 220 GiB` on Mainnet), and existing `ethrexdb.dat` / `.lidx` / `.sflt` / `ethrexdb.code` artifact presence.
- **Config Validation**: full fail-closed `ethrex.toml` + effective option validation when `--config` is passed.

Exit code is `0` when healthy (including warnings-only), and non-zero only on hard errors (such as an invalid `--config` file, an unwritable/non-directory datadir, or an explicitly forced unavailable `io_uring` backend).

## Operational Environment Variable Inventory & Migration Status

`ethrex` consolidates operational environment variables into `ethrex.toml` (Wave C). Standard CLI-backed `ETHREX_*` and `ETHREXDB_*` environment variables continue to work as overrides, with strict `CLI > env > ethrex.toml > default` precedence.

| Category | Environment Variables | Status / Migration Plan |
| --- | --- | --- |
| **CLI & runtime (migrated in Wave C Step 1)** | All `ETHREX_*` CLI flags, `RAYON_NUM_THREADS`, `RAYON_RS_NUM_CPUS`, `TOKIO_WORKER_THREADS` | **Available in `ethrex.toml`** (`[node]`, `[mempool]`, `[storage]`, `[sync]`, `[p2p]`, `[rpc]`, `[fork]`, `[metrics]`, `[builder]`, `[runtime]`). Existing env vars remain supported as overrides. |
| **EthrexDB storage tuning (migrated in Wave C Step 2)** | `ETHREXDB_CACHE_BYTES`, `ETHREXDB_WORKERS`, `ETHREXDB_IO_BACKEND`, `ETHREXDB_DIRECT_IO`, `ETHREXDB_CODE_SLAB`, `ETHREXDB_CODE_SLAB_PATH`, `ETHREXDB_LIDX`, `ETHREXDB_AUTO_SFLT`, `ETHREXDB_SFLT_PATH`, `ETHREXDB_PIN_BASE_SNAPSHOT`, `ETHREXDB_FLAT_CACHE_MIB`, `ETHREXDB_TIGHT_STREAM`, `ETHREX_IRA_ARENA` | **Available in `ethrex.toml`** (`[storage.ethrexdb]`). Existing env vars remain 100% backward-compatible as higher-precedence overrides. |
| **Fleet self-healing (migrated in Wave C Step 2)** | `ETHREX_AUTO_RESET_ON_MISMATCH`, `ETHREX_AUTO_RESET_ON_CORRUPT`, `ETHREX_MAX_BOOT_FAILURES`, `ETHREX_DATA_EPOCH` | **Available in `ethrex.toml`** (`[storage.self_heal]`). Existing env vars remain 100% backward-compatible as higher-precedence overrides. |
| **Legacy RocksDB tuning (Wave A removal)** | `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY`, `ETHREX_ROCKSDB_DIRECT_COMPACTION`, `ETHREX_ROCKSDB_STATISTICS`, `ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE`, `ETHREX_ROCKSDB_RIBBON_FILTER` | Legacy backend tuning; scheduled for retirement alongside RocksDB removal (Wave A) rather than adding new TOML surface. |
| **System, release, diagnostic, & emergency escape hatches (keep as env)** | `RUST_LOG`, `ETHREX_CHANNEL`, `ETHREX_DISABLE_CPU_AFFINITY`, `ETHREX_GAS_DIAGNOSTICS`, `ETHREX_KECCAK64_STATS`, `ETHREX_IRA_TELEMETRY`, `ETHREXDB_M28_TELEMETRY`, `ETHREX_IMPORT_ALLOW_PARTIAL`, `ETHREX_STRICT_FKV_WIPE_CLEAN`, `ETHREX_VERIFY_V2_FINAL`, `ETHREX_STARTUP_REWIND_TO_DURABLE`, `SYNC_BLOCK_NUM`, `SKIP_START_SNAP_SYNC`, `ETHREX_FAILPOINT_REPORT`, `ETHREX_WATCHER_BRIDGE_ADDRESS`, `ETHREX_TDX_DEV_MODE` | Intentionally kept as environment variables (build/release promotion, one-shot recovery/diagnostics, or test harnesses). |
