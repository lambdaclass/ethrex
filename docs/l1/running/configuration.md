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
| `[storage]` | `backend`, `history_cache_size`, `code_cache_size` | Persistent storage defaults to `"ethrexdb-pure"`. See [Storage backend](#storage-backend). |
| `[storage.ethrexdb]` | `cache_bytes`, `workers`, `io_backend`, `direct_io`, `code_slab`, `code_slab_path`, `lidx`, `auto_sflt`, `sflt_path`, `pin_base_snapshot`, `flat_cache_mib`, `tight_stream`, `ira_arena` | Overridden by explicit `ETHREXDB_*` / `ETHREX_IRA_ARENA` env vars; `io_backend` accepts `"posix"`, `"uring-buffered"`, or `"uring-direct"`. |
| `[storage.self_heal]` | `auto_reset_on_mismatch`, `auto_reset_on_corrupt`, `max_boot_failures`, `data_epoch` | Overridden by explicit `ETHREX_AUTO_RESET_*` / `ETHREX_MAX_BOOT_FAILURES` / `ETHREX_DATA_EPOCH` env vars; `max_boot_failures >= 1`. |
| `[sync]` | `mode`, `snap_version`, `history_chain`, `history_transactions` | `snap_version` accepts `"auto"` (default), `"1"`, or `"2"`, and is overridden by `--snap-version` / `ETHREX_SNAP_VERSION`; `history_chain` accepts `"off"`, `"postmerge"`, `"all"`, or a block number. |
| `[p2p]` | `disabled`, `addr`, `nat_extip`, `port`, `discovery_port`, `discv4`, `discv5`, `bootnodes`, `target_peers`, `tx_broadcasting_interval_ms`, `lookup_interval_ms`, `blob_sampling`, `blob_eager_provider` | Ports are validated as `u16`; intervals must be `> 0`. |
| `[rpc]` | `http_addr`, `http_port`, `http_api`, `gas_cap`, `ws_enabled`, `ws_addr`, `ws_port`, `ipc_path`, `max_blocks_per_filter`, `max_logs_per_response`, `max_log_query_work`, `log_query_work_budget`, `authrpc_addr`, `authrpc_port`, `authrpc_jwtsecret`, `authrpc_max_inflight_body_size` | `http_api` rejects `"engine"`; `authrpc_max_inflight_body_size >= 134217728` (128 MiB). |
| `[stream]` | `enabled`, `socket`, `buffer_blocks`, `max_subscribers` | Out-of-process NDJSON Unix domain socket stream (`buffer_blocks` in `1..=4096`, `max_subscribers` in `1..=1024`; no stream allocations or locks when disabled). |
| `[metrics]` | `enabled`, `addr`, `port`, `profiling` | `profiling = true` requires effective `enabled = true`. |
| `[builder]` | `extra_data`, `gas_limit`, `max_blobs` | `max_blobs >= 1`. |
| `[runtime]` | `rayon_threads`, `tokio_threads` | Each `>= 1`; overridden by `RAYON_NUM_THREADS` / `RAYON_RS_NUM_CPUS` and `TOKIO_WORKER_THREADS`. |

## Sync Modes

Ethrex supports different sync modes for node operation:

- **snap** (default): Fast sync using state snapshots (recommended for most users).
- **full**: Downloads and verifies the entire chain.
- **witness**: Instant Sync (Stage 1) — enables the stateless witness validation coordinator alongside background Snap Sync and verified handoff to local storage (requires an in-process witness producer in Stage 1; otherwise operates through background Snap Sync; see [Instant Sync](./instant_sync.md)).

Set the sync mode with:

```sh
ethrex --syncmode <mode>
```

## Storage backend

The default persistent engine is `ethrexdb-pure`. The `ethrexdb` spelling selects the same engine.
An on-disk node keeps inline-Merkle state in `ethrexdb.dat`, bytecode in CodeSlab by default,
and canonical chain history in `chain_history/`. Keep these files together when taking a checkpoint.
Use `ethrex doctor` to check the directory before starting the writer.

Set `--history.cache-size`, `ETHREX_HISTORY_CACHE_SIZE`, or `[storage] history_cache_size` in bytes.
The default request is 32 MiB. The segment value cache and decoded SST cache apply their own
limits to this setting. The SST cache is capped at 16 MiB. The history cache metrics report the
combined usage and capacity of both caches.

For snap sync, use `--snap-version auto` or `1`. Persistent nodes select snap/1 because snap/2
staging currently holds the download in memory. Inline nodes can serve bytecode and block access
lists. They return empty account ranges, storage ranges and trie node responses to snap peers.

### Upgrading to a release with compact databases

The node opens the existing database and moves its old headers to compact files within minutes of the start.
**After that an earlier release refuses the datadir.** Going back then needs a backup of the datadir from
before the upgrade, or a new sync in an empty datadir. See
[Compact databases](../fundamentals/databases.md#compact-databases).

### Upgrading from v34

This release has no RocksDB, so it can neither open nor convert a database that used it. That includes
older EthrexDB datadirs with the chain history in RocksDB, the default of v35. A node that starts on one
takes the old database out of the way and syncs again without help:

- **It is moved** to `ethrex_legacy_db.<unix time>/` inside the datadir. Delete that directory once you do
  not need it.
- **It is deleted instead if the disk has no room for it next to a new sync**, because a node that fills its
  disk stops as well. This needs 320 GiB of free space on Mainnet, as a snap sync peaks at about 300 GiB.
  Other networks need twice the size of the old database plus 20 GiB, at most 320 GiB.
- **It is only deleted if it records that it is from a snap sync of the same network**, and the node snap
  syncs again. All others are moved whatever the space, as peers may not have the history of a full sync.
  That includes databases from v34 and earlier, which did not record the sync mode. The disk may then fill
  up during the new sync.
- **An old database outside the subdirectory of the network**, directly in `--datadir`, stays where it is. The
  node key is copied to the subdirectory.

The node logs one warning with what it did. It only touches the database files of ethrex. The node key,
the JWT secret, peers, logs and unknown files stay. If the start is interrupted, the next one finishes the job.

| `ETHREX_LEGACY_DATADIR` | Effect |
| --- | --- |
| unset or `auto` | As above. |
| `move` | Always move the old database. |
| `delete` | Always delete it, also the history of a full sync. |
| `refuse` | Stop with an error and change nothing. Also the effect of `auto_reset_on_mismatch = false` if this variable is unset. |

To go back to the older release, stop the node, remove the new database (`ethrex removedb`) and move the
files from the backup directory back. L2 datadirs with RocksDB files are refused, not replaced: an L2
cannot sync its state again from peers. They need the older release, v36.0.0-rc.2 or earlier.

These settings of older releases are ignored with a warning: `rocksdb_block_cache_size` in `ethrex.toml`,
`--rocksdb.block-cache-size`, `ETHREX_ROCKSDB_BLOCK_CACHE_SIZE`, the storage backend `rocksdb`, and
`--snap-version 2`. The cache that replaced the one of RocksDB has its own setting, `history_cache_size`.

### Optional L2 sequencer journal

For a persistent standard L2 sequencer with SQL rollup storage, set
`ETHREX_L2_BLOCK_JOURNAL=create` to initialize `ethrexdb.journal`. On subsequent starts,
use `existing` to require the file. When unset, the node opens a journal if present and runs
without one otherwise. If the start that creates the journal is killed, start again with
`create`, which completes the creation. An empty journal is refused otherwise, as it may have lost its
blocks: restore it from a backup if it was in use before. The journal can be created on a chain that already has blocks: the node
seals its canonical head first. Back up the journal and rollup database along with the chain.

The sequencer saves the fee configuration and rollup data, syncs the signed block to the
journal, then publishes fork choice. Startup checks the database identity and lineage and
replays pending blocks with their stored fee configurations before serving RPC. Missing fee
data stops startup. Pruning keeps entries needed by the fallback checkpoint. The journal
does not cover the separate native-rollup producer. Based fetchers and peer followers journal imported blocks
before publishing them. Leadership changes serialize with publication. A rewind records
its target in chain history before truncating the journal and reverting SQL batches.
Restart the node to complete an interrupted rewind. While recovery is pending, `revert-batch`
refuses to change SQL or chain data. If the committed block is below the native rollback
floor, publication stops. Restore a matching chain, SQL and journal checkpoint at or before
the committed batch, or resync into a fresh datadir. Destructive batch reverts refuse a
journaled directory or a target below the available rollback floor.

### Automatic resets

These settings only act on a mismatch or on corruption. A datadir that matches is opened as is.

| Setting | Without it | With it |
| --- | --- | --- |
| `ETHREX_AUTO_RESET_ON_MISMATCH` / `auto_reset_on_mismatch` | A datadir whose backend differs is refused. So is one whose epoch differs from an explicit `data_epoch`. | `1`: delete the database and resync. `0`: always refuse. |
| `ETHREX_DATA_EPOCH` / `data_epoch` | New EthrexDB datadirs are tagged with the epoch built into the binary. | An explicit value different from the stored tag asks for a reset, which also needs `auto_reset_on_mismatch`. Removing the setting preserves the existing tag. |
| `ETHREX_AUTO_RESET_ON_CORRUPT` / `auto_reset_on_corrupt` | A corrupt database is refused and kept. | `1`: delete it and resync, also after `max_boot_failures` (3) failed starts in a row. |

The Docker images set none of them.

### When startup refuses a datadir

The error says how to keep the database: start with `--storage-backend` set to the backend that the datadir already uses, and without `ETHREX_DATA_EPOCH` or `data_epoch`. The datadir keeps its epoch then.

A build without `--features ethrexdb` cannot open an EthrexDB datadir. The default features, the release binaries and the Docker images have it.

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
- **Datadir & Storage**: directory existence, read-only write-permission probe, free disk space (warns if `< 220 GiB` on Mainnet), and existing `ethrexdb.dat` / `.lidx` / `.sflt` / `ethrexdb.code` artifact presence. The config check reports the storage backend the node would use and flags incompatible legacy files.
- **Config Validation**: full fail-closed `ethrex.toml` + effective option validation when `--config` is passed.
- **Deprecated Env-Var Migration (`env`)**: detects any active legacy `ETHREXDB_*` / `ETHREX_AUTO_RESET_*` / `ETHREX_ROCKSDB_*` environment variables (warning-only, exit code `0`) and prints a copy-pasteable `ethrex.toml` migration snippet when any TOML-migrated variables are set (also exposed under `deprecated_env_vars` in `--json`).

Exit code is `0` when healthy (including warnings-only), and non-zero only on hard errors (such as an invalid `--config` file, an unwritable/non-directory datadir, or an explicitly forced unavailable `io_uring` backend).

## Migrating from `ETHREX_*` / `ETHREXDB_*` Environment Variables to `ethrex.toml`

Starting in `v35.0.0`, `ethrex` emits a **once-per-process deprecation warning** at startup whenever a legacy env-only storage or self-healing tuning variable is set, while **preserving 100% existing precedence (`CLI > env > ethrex.toml > default`)** so existing scripts, systemd units, and CI jobs continue to work unchanged.

To generate a copy-pasteable `ethrex.toml` snippet from your current environment without touching the datadir, run:

```sh
ethrex doctor --datadir /var/lib/ethrex
# or machine-readable JSON:
ethrex doctor --datadir /var/lib/ethrex --json
```

### Deprecated Storage & Self-Healing Environment Variables

| Legacy Environment Variable | `ethrex.toml` Replacement | Notes |
| --- | --- | --- |
| `ETHREXDB_CACHE_BYTES` | `[storage.ethrexdb]` `cache_bytes` | Integer bytes (`>= 1`). |
| `ETHREXDB_WORKERS` | `[storage.ethrexdb]` `workers` | `io_uring` workers (`1..=128`). |
| `ETHREXDB_IO_BACKEND` | `[storage.ethrexdb]` `io_backend` | `"posix"`, `"uring-buffered"`, or `"uring-direct"` (legacy `"direct"` / `"uring"` -> `"uring-direct"`, `"buffered"` -> `"uring-buffered"`). |
| `ETHREXDB_DIRECT_IO` | `[storage.ethrexdb]` `direct_io` | Boolean (`true` / `false`); on Linux, `direct_io = true` is equivalent to `io_backend = "uring-direct"`. |
| `ETHREXDB_CODE_SLAB` | `[storage.ethrexdb]` `code_slab` | Boolean (`true` / `false`). |
| `ETHREXDB_CODE_SLAB_PATH` | `[storage.ethrexdb]` `code_slab_path` | String path outside the datadir. |
| `ETHREXDB_LIDX` | `[storage.ethrexdb]` `lidx` | Boolean (`true` / `false`). |
| `ETHREXDB_AUTO_SFLT` | `[storage.ethrexdb]` `auto_sflt` | Boolean (`true` / `false`). |
| `ETHREXDB_SFLT_PATH` | `[storage.ethrexdb]` `sflt_path` | String path to custom `.sflt` sidecar. |
| `ETHREXDB_PIN_BASE_SNAPSHOT` | `[storage.ethrexdb]` `pin_base_snapshot` | Boolean (`true` / `false`). |
| `ETHREXDB_FLAT_CACHE_MIB` | `[storage.ethrexdb]` `flat_cache_mib` | Integer MiB (`0..=1048576`). |
| `ETHREXDB_TIGHT_STREAM` | `[storage.ethrexdb]` `tight_stream` | Boolean (`true` / `false`). |
| `ETHREX_IRA_ARENA` | `[storage.ethrexdb]` `ira_arena` | Boolean (`true` / `false`). |
| `ETHREX_AUTO_RESET_ON_MISMATCH` | `[storage.self_heal]` `auto_reset_on_mismatch` | Boolean (`true` / `false`); see [Automatic resets](#automatic-resets). |
| `ETHREX_AUTO_RESET_ON_CORRUPT` | `[storage.self_heal]` `auto_reset_on_corrupt` | Boolean (`true` / `false`). |
| `ETHREX_MAX_BOOT_FAILURES` | `[storage.self_heal]` `max_boot_failures` | Integer (`>= 1`). |
| `ETHREX_DATA_EPOCH` | `[storage.self_heal]` `data_epoch` | Non-empty string tag; see [Automatic resets](#automatic-resets). |
| `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY`, `ETHREX_ROCKSDB_DIRECT_COMPACTION`, `ETHREX_ROCKSDB_STATISTICS`, `ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE`, `ETHREX_ROCKSDB_RIBBON_FILTER` | *(none; removed with RocksDB)* | Ignored. See [Upgrading from v34](#upgrading-from-v34). |

## Operational Environment Variable Inventory & Migration Status

`ethrex` consolidates operational environment variables into `ethrex.toml`. Standard CLI-backed `ETHREX_*` and runtime environment variables (`RAYON_NUM_THREADS`, `TOKIO_WORKER_THREADS`) continue to work as overrides with strict `CLI > env > ethrex.toml > default` precedence and do **not** trigger deprecation warnings.

| Category | Environment Variables | Status / Migration Plan |
| --- | --- | --- |
| **CLI & runtime** | All CLI-backed `ETHREX_*` flags, `RAYON_NUM_THREADS`, `RAYON_RS_NUM_CPUS`, `TOKIO_WORKER_THREADS` | **Available in `ethrex.toml`** (`[node]`, `[mempool]`, `[storage]`, `[sync]`, `[p2p]`, `[rpc]`, `[metrics]`, `[stream]`, `[builder]`, `[runtime]`). Existing CLI-backed env vars remain first-class overrides (not deprecated). |
| **EthrexDB storage tuning** | `ETHREXDB_CACHE_BYTES`, `ETHREXDB_WORKERS`, `ETHREXDB_IO_BACKEND`, `ETHREXDB_DIRECT_IO`, `ETHREXDB_CODE_SLAB`, `ETHREXDB_CODE_SLAB_PATH`, `ETHREXDB_LIDX`, `ETHREXDB_AUTO_SFLT`, `ETHREXDB_SFLT_PATH`, `ETHREXDB_PIN_BASE_SNAPSHOT`, `ETHREXDB_FLAT_CACHE_MIB`, `ETHREXDB_TIGHT_STREAM`, `ETHREX_IRA_ARENA` | **Deprecated in `v35.0.0`** (once-per-process warning + `ethrex doctor` migration snippet). Migrate to `[storage.ethrexdb]` in `ethrex.toml`. Legacy override precedence remains active for backward compatibility. |
| **Fleet self-healing** | `ETHREX_AUTO_RESET_ON_MISMATCH`, `ETHREX_AUTO_RESET_ON_CORRUPT`, `ETHREX_MAX_BOOT_FAILURES`, `ETHREX_DATA_EPOCH` | **Deprecated in `v35.0.0`** (once-per-process warning + `ethrex doctor` migration snippet). Migrate to `[storage.self_heal]` in `ethrex.toml`. Legacy override precedence remains active for backward compatibility. |
| **Legacy RocksDB tuning** | `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY`, `ETHREX_ROCKSDB_DIRECT_COMPACTION`, `ETHREX_ROCKSDB_STATISTICS`, `ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE`, `ETHREX_ROCKSDB_RIBBON_FILTER` | **Deprecated** (once-per-process warning + `ethrex doctor` notice); ignored by EthrexDB. |
| **System, release, diagnostic, & emergency escape hatches (keep as env)** | `RUST_LOG`, `ETHREX_CHANNEL`, `ETHREX_DISABLE_CPU_AFFINITY`, `ETHREX_GAS_DIAGNOSTICS`, `ETHREX_KECCAK64_STATS`, `ETHREX_IRA_TELEMETRY`, `ETHREXDB_M28_TELEMETRY`, `ETHREX_IMPORT_ALLOW_PARTIAL`, `ETHREX_STRICT_FKV_WIPE_CLEAN`, `ETHREX_VERIFY_V2_FINAL`, `ETHREX_STARTUP_REWIND_TO_DURABLE`, `SYNC_BLOCK_NUM`, `SKIP_START_SNAP_SYNC`, `ETHREX_FAILPOINT_REPORT`, `ETHREX_WATCHER_BRIDGE_ADDRESS`, `ETHREX_TDX_DEV_MODE` | Intentionally kept as environment variables (build/release promotion, one-shot recovery/diagnostics, or test harnesses; never trigger deprecation warnings). |
