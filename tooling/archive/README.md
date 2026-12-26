# ethrex-archive

`ethrex-archive` stores per-block reverse flat diffs beside the live state database so requests
for old blocks can reconstruct their post-state after live layers have been evicted.
Running an archive node requires the `archive` build feature and runtime activation with `--archive`,
which defaults to `false`.
Historical reads pair pinned main-database and Archive RocksDB snapshots at the same durable
block boundary; historical calls use read-only state views without changing live execution state.

## Why

A historical contract call needs the account, bytecode, and storage values from its requested
block, even when those values have since changed or disappeared.
The archive retains the values each block replaced and combines them with a pinned live snapshot.

Historical state availability does not make that state eligible for mutable block execution.
[`every_state_rpc_answers_at_archived_blocks`](tests/rpc.rs) asserts that archived RPC results
match results recorded while those blocks were live, and that `StoreVmDatabase::new` still
rejects historical-only state while `StoreVmDatabase::new_read_only` accepts it.

## Modes and backends

All modes retain `account_flat_history`, `storage_flat_history`, and `block_reverse_index`.
The main backend can be EthrexDB Format v6 or RocksDB; the archive itself always uses RocksDB.

| Mode | Default | `ethrexdb` | `rocksdb` | Additional history | Historical proofs and execution witnesses | Tradeoff |
|---|---|---|---|---|---|---|
| `plain` | Yes | Supported | Supported | No trie history | Unavailable once the target leaves live/retained state | Avoids trie-history storage and writes; cannot authenticate archived state through Merkle proofs |
| `sparse` | No | Native depth-3 Merkle checkpoints | Periodic trie-node checkpoints | Checkpoints every configured stride | Supported at every covered block through reconstruction and root verification | Retains less trie history than `full`; cold proofs require additional reads and hashing |
| `full` | No | Rejected | Supported | Per-block account and storage trie-node reverse diffs | Supported through direct trie-node lookups | Avoids checkpoint reconstruction for cold proofs; retains the most trie history |

Within available coverage, all modes serve `eth_getBalance`, `eth_getStorageAt`,
`eth_getStorageValues`, `eth_getCode`, `eth_getTransactionCount`, `eth_call`,
`eth_estimateGas`, `eth_createAccessList`, `eth_simulateV1`, and `debug_trace*`.

Historical EIP-1186 `eth_getProof` and `debug_executionWitness` require `sparse` or `full`.
A `plain` archive returns unavailable for historical trie access; it does not substitute head state.
[`plain_archive_serves_reads_but_not_proofs`](tests/rpc.rs) checks the historical proof rejection.

EthrexDB sparse archives also retain per-block depth-1 root summaries in `merkle_block_root`
and depth-3 dirty-bucket sets in `merkle_dirty_prefixes`.
EthrexDB supports L1 nodes only; `open_archive` and `check_backend_archive_mode` in
[`cmd/ethrex/archive/mod.rs`](../../cmd/ethrex/archive/mod.rs) reject its `full` archive mode.

## Sync strategies and trust model

| Workflow | Backends and modes | Coverage | Advantage and cost |
|---|---|---|---|
| Full sync from genesis | Both backends, subject to the mode matrix | Genesis through head | Initializes genesis and executes subsequent blocks locally; all preceding execution must finish before reaching tip |
| SnapSync plus backfill join | EthrexDB, `plain` or `sparse` | Pivot `P` onward, then genesis through head after joining | Starts live archiving at the pivot; pre-pivot reads remain unavailable until a separate backfill completes |
| Optional era-parallel import and merge | Both backends, subject to the mode matrix; consuming merge requires EthrexDB v6 | Completed contiguous eras from genesis | Splits historical execution across separate datadirs; requires boundary checkpoints, trusted starting headers, independently trusted end hashes, and a merge |

Full sync uses `--syncmode full --archive`.
Its trust inputs are the genesis configuration and the consensus-validated canonical chain;
it does not import an external state checkpoint.

SnapSync uses `--storage-backend ethrexdb --syncmode snap --archive`.
Before activating SnapSync pivot `P`, it hashes the staged Format v6 state against
`header(P).state_root`; after canonical publication succeeds, pivot completion records
`pivot_base = (P, block_hash, state_root)` (and installs a verified depth-3 checkpoint
at `P` in `sparse` mode) before retiring the pivot recovery files.
The node then archives executed blocks `P+1..` while validating at tip.
Queries below `P` fail closed until backfill joins; RocksDB archive nodes reject SnapSync at startup.

An offline backfill must cover exactly `0..=P`.
`archive backfill-join` checks the pivot number, hash, and state root; mode, schema/layout,
and sparse stride compatibility; genesis coverage; and that every history key has block `<= P`.
Sparse joins also check the pivot root summary.
The command imports blocks, receipts, transaction locations, and bytecodes, including
CRC32C- and Keccak-checked `CodeSlab` entries, before publishing expanded archive coverage.
The final synced metadata update exposes genesis coverage and marks blocks `<= P` irreversible.

These join checks do not constitute an exhaustive proof check of every imported historical value.
Before joining a third-party backfill, run `archive verify --full-trie` against it.
Use `--sample 0` to check every block; `plain` still cannot provide historical trie authentication.

Era-parallel import is optional. Its manual workflow uses `archive export-checkpoint`,
`archive import-era`, and `archive merge-eras`.
`archive import-parallel` orchestrates multiple `import-era` processes on one machine,
then merges their databases and runs sampled verification unless `--skip-verify` is set.
Adjacent eras share boundary state: `[0..=E1]`, `[E1..=E2]`, and subsequent ranges.

Every non-genesis era trusts its starting header `(from, block_hash, state_root)`.
The orchestrator requires an independently trusted `--era ...:<expected_end_hash>` anchor
for every era, including the genesis era.
For separately launched `import-era` commands, supply that anchor through `--expected-end-hash`;
the CLI requires it when using `--erae-dir`.
Parent-hash linkage ties the executed range to the chosen end hash.
`--era1.accumulators` supplies additional checks against trusted roots for `.era1` files.
Post-Merge `.erae` files have no proof-of-work accumulator.

Checkpoint installation hashes every account, storage slot, and bytecode before installing state.
The reconstructed root must equal the starting header's `state_root`; a root mismatch leaves
the destination state untouched.
[`bootstrap_refuses_tampered_account_storage_or_code`](tests/era_checkpoint.rs)
checks rejection of altered checkpoint contents.
Every block in `(from+1)..=to` executes through the EVM.
An end-hash mismatch prevents publication of `era_done.rlp`, as asserted by
[`an_era_not_ending_at_the_expected_block_writes_no_manifest`](tests/era_import.rs).

Merge validates contiguous `era_done.rlp` manifests, boundary hashes and roots against
canonical headers, durable endpoints, history ranges, and mode/layout/stride compatibility.
For native sparse archives, `verify_native_sparse_coverage_with_headers` authenticates
checkpoint commitments against canonical headers and checks root-summary and dirty-prefix coverage.
Both merge paths perform these checks; consuming merge validates source data before reclaiming eras.
These checks establish consistency with the supplied chain anchors, not independent consensus canonicality.
Non-genesis sparse eras must start at a multiple of `--archive.trie-stride`.

## What changes when you turn it on

The standard L1 release binaries and Docker images include archive support. From source, build
with `--features archive`; add `ethrexdb` when using that main backend.
Start with a fresh datadir: an existing non-archive database cannot be converted in place.

| Option | Default | Effect |
|---|---|---|
| `--archive` | `false` | Attaches the historical store and enables archive commit hooks |
| `--archive.mode` | `plain` | Selects retained history; immutable after creation |
| `--archive.trie-stride` | `4096` for a new sparse archive | Sparse checkpoint interval in blocks; minimum `1`, immutable after creation, sparse only |
| `--archive.bulk-ingest` | `false` | Writes large archive commits as sorted SST files ingested into RocksDB instead of through its WAL |
| `--archive.datadir` | `<effective-datadir>/archive` | Overrides the archive location |
| `--archive.detach` | `false` | Opens the database of an archive node without `--archive`, which is refused otherwise, and gives its archive up for good |

`--datadir` appends the network name: `--datadir ./archive-data --network sepolia`
uses `./archive-data/sepolia`, with its archive at `./archive-data/sepolia/archive`.
An explicit `--archive.datadir` selects the archive path directly.

When archive activation is false, `open_archive` returns `None`: no archive database opens
and no archive commit hooks execute.
Enabling it adds historical persistence and read paths; mutable execution still requires live state,
as asserted by `every_state_rpc_answers_at_archived_blocks` in [tests/rpc.rs](tests/rpc.rs).
Offline `import-era` commands open their archives directly.

`archive import-parallel` adds these orchestration options:

| Option | Default or requirement | Effect |
|---|---|---|
| `--era <FROM:TO:END_HASH[:CHECKPOINT]>` | Required; at least two contiguous eras, oldest first, starting at `0` | Specifies each range and its independently trusted end hash; a nonzero `FROM` requires a checkpoint directory |
| `--work-dir <DIR>` | Required | Holds isolated `era-0`, `era-1`, and subsequent worker datadirs |
| `--out-datadir <DIR>` | Required; fresh output unless resuming a consuming merge | Appends the network name using the same resolution as `--datadir` |
| `--workers <COUNT>` | `2` | Limits concurrent era processes; effective concurrency is clamped between `1` and the number of eras |
| `--batch-size <BLOCKS>` | `1024` | Sets each worker's import batch size, clamped to `64..=4096` |
| `--ethrexdb-cache-bytes <BYTES>` | `4 GiB` per worker with at least two concurrent workers; `8 GiB` with one | Sets each worker's EthrexDB state cache budget |
| `--cpu-workers <THREADS>` | Available CPUs divided by concurrency, clamped to `2..=4` | Sets each worker's Rayon and EthrexDB CPU worker thread counts |
| `--consume-eras` | `false` | Uses the consuming merge protocol on EthrexDB v6 |
| `--verify-sample <COUNT>` | `32` | Selects the number of post-merge sampled blocks; `0` checks every block |
| `--skip-verify` | `false` | Skips post-merge sampled verification; checkpoint validation, EVM execution, and merge validation remain enabled |

The cache and thread settings are per-worker budgets; they do not impose a total process RSS limit.
Post-merge verification uses `full_trie = false`; run `archive verify --full-trie` separately
when complete state-trie walks are required.

Both `import-era` and `import-parallel` accept these block sources:

| Option | Input |
|---|---|
| `--era1-dir <DIR>` | `.era1` history files, optionally checked with `--era1.accumulators <FILE>` |
| `--erae-dir <DIR>` | Pre- and post-Merge execution blocks in e2store `.erae` files named `<network>-<epoch>-<short-id>.erae` |
| `--blocks-file <PATH>` | Concatenated RLP blocks, or a directory of `.rlp` files read in filename order |
| `--source-datadir <DIR>` | Literal database directory of another stopped node |

At least one block source is required.
`--erae-dir`, `--blocks-file`, and `--source-datadir` are mutually exclusive.
Each can be combined with `--era1-dir`: `.era1` files supply blocks through their last block,
and the other source supplies subsequent blocks.
The sources must include the starting boundary and the ancestors needed to initialize each era.
`import-parallel --source-datadir` requires `--workers 1` because the source opens a writable
database handle that concurrent workers cannot share.

## Results

This pinned comparison covers Sepolia `0..=4,001,792`, crossing Merge at `#1,450,409`
and Shanghai at `#2,990,908`, on an 8C/16T AMD EPYC 4344P (`znver4`), `62 GiB` RAM,
and `1.8 TB` NVMe RAID0.

All runs used EthrexDB Format v6, `--archive.mode sparse`, `--archive.trie-stride 4096`,
`.erae` input through `--erae-dir`, an import batch size of `1024`, and an EthrexDB cache
budget of `8589934592` bytes per import worker.
The parallel runs used `--consume-eras --verify-sample 128`.
The serial baseline used one `import-era` process and no additional verification run.

“Ready-to-serve” below means import execution plus merge, before the separately timed
post-merge verification. The orchestrator returns after verification unless `--skip-verify` is set.
Block files, boundary checkpoints, and independently trusted hashes are prerequisites;
their preparation is outside this comparison.
The commands in [Run it](#run-it) reproduce the ranges and settings.

| Measurement | Serial baseline | Naive block-count split | Gas-balanced split |
|---|---|---|---|
| Era boundaries | `0→4,001,792` | `0→2,502,656→3,301,376→4,001,792` | `0→3,588,096→4,001,792` |
| Concurrent workers | `1` | `2` | `2` |
| Individual era durations | `67.16 min` (`4,029.43 s`) | Era 0: `9.43 min`; Era 1: `19.04 min`; Era 2: `50.39 min` | Era 0: `40.74 min` (`2,444.46 s`); Era 1: `44.09 min` (`2,645.42 s`) |
| Execution wall time | `67.16 min` (`4,029.43 s`) | `59.83 min` (`3,589.54 s`) | **`44.09 min` (`2,645.42 s`), `1.52×` faster than serial** |
| Merge | None | `10.68 min` (`640.95 s`) | `13.43 min` (`805.66 s`) |
| Ready-to-serve | **`67.16 min` (`4,029.43 s`)** | **`70.51 min` (`4,230.49 s`)** | **`57.52 min` (`3,451.08 s`)** |
| Ready-to-serve versus serial | Baseline | **`1.05×` slower** | **`1.17×` faster; `14.4%` less time** |
| Post-merge verification | None | `5.24 min`; `128` blocks, `1,802` proofs, `0` failures | `14.57 min`; `128` blocks, `1,802` proofs, `0` failures |
| Total including reported verification | `67.16 min` | `75.74 min` | `72.09 min` |
| Peak RSS | `21.5 GiB` (`22,016 MB`) | `37.8 GiB` | `39.4 GiB` (`40,343 MB`) |
| Peak disk | `68.42 GB` | `73.78 GB` | `89.30 GB`; `1.51×` the final `59 GB` |

All imports executed their blocks and checked native sparse coverage at era completion.
The parallel runs also performed merge validation and the sampled proof checks shown above.
For the gas-balanced result, an additional full-trie seam check over
`#3,588,094..=#3,588,098` checked `5` blocks, `312/312` proofs, and `73` tries with `0` failures.
At head, the database contained `418,165` codes, and its state root
`0xdafec3e733e0e320cfe150b90e47a25fd1de16e6ebddad9d694ac9acc7a0905a`
was byte-identical to an independent RPC reference.

The naive split lost to serial because post-Shanghai gas density concentrated execution work
in Era 2, leaving worker slot 1 idle for approximately `22 min`.
Its execution saving was smaller than its `640.95 s` merge cost.
The gas-balanced eras finished within `8.2%` of each other and reduced ready-to-serve time
by `18.4%` versus the naive split.

The gas-balanced run required `1.83×` the serial peak RSS and peak disk equal to `1.51×`
its final database size, in addition to the checkpoint and trust prerequisites.
Its `1.17×` speedup applies to execution plus merge.
The reported `72.09 min` total includes verification that the `67.16 min` serial baseline
did not perform; the table does not establish a speedup at equal post-import verification coverage.

## Run it

Run these commands from the repository root.
Connect a consensus node for live sync on the same network using the same JWT secret;
replace `./jwt.hex` with that secret's path.

```sh
cargo build --release --bin ethrex --features archive,ethrexdb
```

For the measured CPU target, build with:

```sh
RUSTFLAGS='-C target-cpu=znver4' cargo build --release --bin ethrex --features archive,ethrexdb
```

Full sync on Sepolia with EthrexDB v6 and a sparse archive:

```sh
./target/release/ethrex --network sepolia --datadir ./archive-data \
  --storage-backend ethrexdb --syncmode full --archive --archive.mode sparse --archive.bulk-ingest \
  --http.addr 0.0.0.0 --http.port 8545 --http.api eth,net,web3,debug \
  --metrics --metrics.port 9090 --authrpc.port 8551 --authrpc.jwtsecret ./jwt.hex
```

With `--metrics`, Prometheus metrics include `ethrex_archive_pivot_block`, which records
the pivot awaiting historical backfill or `0` once genesis-complete, and
`ethrex_archive_fork_info{fork="..."}`, whose active fork series has value `1`.
The Grafana archive dashboard is
[`metrics/provisioning/grafana/dashboards/common_dashboards/archive_dashboard.json`](../../metrics/provisioning/grafana/dashboards/common_dashboards/archive_dashboard.json).

SnapSync on Mainnet with live archiving from the verified pivot:

```sh
./target/release/ethrex --network mainnet --datadir ./live-data \
  --storage-backend ethrexdb --syncmode snap --archive --archive.mode sparse \
  --http.addr 0.0.0.0 --http.port 8545 --http.api eth,net,web3,debug \
  --authrpc.port 8551 --authrpc.jwtsecret ./jwt.hex
```

Stop the node before offline inspection or verification:

```sh
./target/release/ethrex archive stats --datadir ./archive-data --network sepolia --storage-backend ethrexdb
./target/release/ethrex archive verify --datadir ./archive-data --network sepolia --storage-backend ethrexdb --sample 64 --full-trie
```

`stats` reports mode, layout version, stride, archive bounds, pivot metadata when present,
disk edge, head, and column-family sizes.
`verify` defaults to `32` sampled blocks; `--sample 0` selects every block.
`--full-trie` walks each selected block's state trie and the storage tries of touched accounts.
For `plain`, historical checks use flat values; proofs and trie walks run only at the disk edge.

After producing a matching genesis-to-pivot backfill, stop both nodes before joining:

```sh
./target/release/ethrex archive backfill-join --network mainnet --datadir ./live-data \
  --storage-backend ethrexdb --backfill-datadir ./backfill-data
```

Here `./backfill-data` must be the actual directory containing the backfill database.
Unlike `--datadir`, `--backfill-datadir` does not append the network name.
A backfill created with `--datadir ./backfill-data --network mainnet` therefore requires
`--backfill-datadir ./backfill-data/mainnet`.
Use `--backfill-archive-dir` if its archive is outside that directory's `archive` subdirectory.

For the Sepolia comparison, the examples below use `./erae` for the execution history files
and `./source-data/sepolia` for a stopped source database retaining the boundary states.
Set `END_HASH_2502656`, `END_HASH_3301376`, `END_HASH_3588096`, and `END_HASH_4001792`
in the shell to independently trusted block hashes at the named heights.
Use fresh destination directories for each comparison.

Export the checkpoints needed by the two parallel partitions:

```sh
for boundary in 2502656 3301376 3588096; do
  ./target/release/ethrex archive export-checkpoint \
    --network sepolia --datadir ./source-data --storage-backend ethrexdb \
    --block "$boundary" --out "./checkpoints/$boundary"
done
```

Serial baseline, with the batch and cache settings supplied through environment variables
because `import-era` has no `--batch-size` or `--ethrexdb-cache-bytes` option:

```sh
ETHREX_IMPORT_BATCH_SIZE=1024 ETHREXDB_CACHE_BYTES=8589934592 \
  ./target/release/ethrex archive import-era \
    --network sepolia --datadir ./serial-data --storage-backend ethrexdb \
    --archive.mode sparse --archive.trie-stride 4096 \
    --erae-dir ./erae --from 0 --to 4001792 \
    --expected-end-hash "${END_HASH_4001792:?}"
```

Naive three-era partition with two concurrent workers:

```sh
./target/release/ethrex archive import-parallel \
  --network sepolia --storage-backend ethrexdb \
  --archive.mode sparse --archive.trie-stride 4096 \
  --erae-dir ./erae \
  --era "0:2502656:${END_HASH_2502656:?}" \
  --era "2502656:3301376:${END_HASH_3301376:?}:./checkpoints/2502656" \
  --era "3301376:4001792:${END_HASH_4001792:?}:./checkpoints/3301376" \
  --work-dir ./work-naive --out-datadir ./naive-data \
  --workers 2 --batch-size 1024 --ethrexdb-cache-bytes 8589934592 \
  --consume-eras --verify-sample 128
```

Gas-balanced two-era partition:

```sh
./target/release/ethrex archive import-parallel \
  --network sepolia --storage-backend ethrexdb \
  --archive.mode sparse --archive.trie-stride 4096 \
  --erae-dir ./erae \
  --era "0:3588096:${END_HASH_3588096:?}" \
  --era "3588096:4001792:${END_HASH_4001792:?}:./checkpoints/3588096" \
  --work-dir ./work-balanced --out-datadir ./balanced-data \
  --workers 2 --batch-size 1024 --ethrexdb-cache-bytes 8589934592 \
  --consume-eras --verify-sample 128
```

The latter command creates worker databases under `./work-balanced/era-N/sepolia`
and publishes `./balanced-data/sepolia`.
Its consuming-merge staging directory is `./balanced-data/sepolia.merging`.
After a successful consuming merge, `import-parallel` automatically removes empty `era-N/`
wrappers and `.bootstrap.lock` on a best-effort basis.

Run the additional seam check against the stopped merged database:

```sh
./target/release/ethrex archive verify \
  --network sepolia --datadir ./balanced-data --storage-backend ethrexdb \
  --from 3588094 --to 3588098 --sample 0 --full-trie
```

For separately completed eras, stop every process using them before a manual consuming merge:

```sh
./target/release/ethrex archive merge-eras \
  --network sepolia --storage-backend ethrexdb \
  --eras ./era-0/sepolia ./era-1/sepolia \
  --out-datadir ./merged-data/sepolia --consume-eras
```

For `merge-eras`, both `--eras` and `--out-datadir` are literal paths:
neither appends the network name.
Omit `--consume-eras` to retain the source eras and use the copying merge.
Consuming merge requires EthrexDB v6, default `archive` subdirectories, disjoint input/output
paths, and a same-filesystem move of the newest era into staging.
The destination must be new unless a consuming-merge journal identifies an interrupted run.

Rerun the same command with the same paths and era specifications to resume an interrupted
import or consuming merge. Preserve the staging directory and journal: they can contain
the only remaining copy of consumed eras.
`import-parallel` detects a pending consuming merge and skips worker execution.
Once publication and journal cleanup have completed, use `archive verify` to repeat verification
against the existing output.

## How it works

For a target block `T`, the flat-history reader finds a key's first change after `T`, bounded
by the pinned disk edge, and returns the value that change replaced.
If no such change exists, it reads the key from the pinned live snapshot.
Storage-wipe capture enumerates the parent's slots so historical reads retain pre-wipe values.

EthrexDB v6 uses three durable stores: EthrexDB for live state, main RocksDB for canonical
metadata and block payloads, and Archive RocksDB for historical state.
Durable checkpoints run on a background thread that follows forkchoice updates, and also relieve
capacity during block import, serve explicit requests and flushes, and run on shutdown and when
the database is copied. All of them seal through `EthrexDbHybridBackend::seal_durable_head` in
[`crates/storage/backend/ethrexdb_hybrid.rs`](../../crates/storage/backend/ethrexdb_hybrid.rs),
which calls the archive hook in
[`crates/storage/v6_archive.rs`](../../crates/storage/v6_archive.rs) on both sides of the seal:

1. Reserve the canonical target, flush bytecodes, and sync the main RocksDB WAL.
2. Collect the target's contiguous reverse-diff records and persist them to Archive RocksDB with
   synchronous durability. Sparse commits also persist `MERKLE_CHECKPOINTS`,
   `MERKLE_STATE_HISTORY`, `MERKLE_BLOCK_ROOT`, and `MERKLE_DIRTY_PREFIXES`. If this fails, the
   checkpoint fails and EthrexDB's durable head stays where it was.
3. Seal the EthrexDB superblock at the target.
4. Discard the committed speculative records.

A live node keeps the newest 128 blocks above the durable head, across a graceful shutdown too,
so that a shallow reorg stays executable. Block import and archived reads never wait for a
checkpoint.

On reopen, `reconcile_v6_archive_on_startup` reconciles the archive to the actual durable
EthrexDB block and hash, removing unpublished archive entries above it.
Startup can then replay available canonical main-database blocks newer than that durable state.
An archive already missing history below the durable EthrexDB head fails closed.

A superblock error can be indeterminate: a final `sync_data` failure may leave either root
recoverable. The hook fences further checkpoints and preserves the archive suffix
until reopen determines which root survived.
[`v6_sparse_indeterminate_checkpoint_both_reopen_outcomes`](tests/v6_sparse.rs)
exercises both outcomes.

Pivot installation has a separate durability order in `complete_pivot_installation`:
`sync_committed_pivot_wal` syncs main RocksDB first;
`initialize_at_verified_pivot` initializes and syncs Archive RocksDB next;
only then can the backend retire `ethrexdb.pivot_manifest`.
Reopen retains the manifest until archive initialization is durable, including across repeated crashes.

`import-parallel` validates the partition, sparse stride alignment, and checkpoint manifests
before launching workers. Each non-genesis checkpoint must identify the preceding era's
trusted end hash. Workers use isolated databases, bounded concurrency, and a shared
`.bootstrap.lock` to serialize checkpoint bootstrap.
On Linux, when `taskset` and sufficient physical cores are available, worker CPU masks
keep SMT siblings together on disjoint physical cores.
Interrupted imports retain `era_start.rlp`; successful completion writes `era_done.rlp`.

The consuming merge in [src/era_parallel.rs](src/era_parallel.rs) uses this durability protocol:

1. Validate every era before moving source data: contiguous manifests, compatible archive
   mode/layout/stride, canonical boundary headers, durable endpoints, complete history ranges,
   and native sparse coverage through `verify_native_sparse_coverage_with_headers`.
   Reject overlapping paths, symlinked era/archive directory entries, and pre-existing retirement paths.
2. Write and sync `consume_merge_state.rlp` inside the newest era before moving it to
   `<out.db>.merging`. The journal records manifests, resolved input/output paths, remaining eras,
   active retirement ownership, and deferred cleanup state. Sync the source and destination
   parent directories after the move.
3. Prepend older eras newest-to-oldest. Flush imported main history and bytecodes, durably
   commit archive records, and advance the journal before reclaiming a consumed source.
   On resume, reconcile the journal against the staged endpoint, archive bounds, pivot,
   history, and sparse commitments before further cleanup.
4. Before retiring a source, verify its exact `era_done.rlp` bytes and durably record an
   `ActiveRetireRecord` containing the retirement path and directory `(dev, ino)` identity
   on Unix. Rename the directory to `<era.db>.deleting-<hash16>`, fsync its parent before
   recursive deletion, delete it, and fsync the parent again before clearing ownership.
   A retry rejects ambiguous ownership or a different directory identity. If deletion
   already completed, it still fsyncs the parent before clearing the record.
5. If recovery finds an interrupted prepend, persist `deferred_cleanup` before retrying.
   Further source retirement remains deferred across nested interruptions until final
   `0..=end_block` native sparse verification succeeds. Reconcile any active retirement
   record before retiring another directory.
6. Publish genesis history bounds, clear pending join markers, close the stores, and rename
   staging to the output path. Keep `consume_merge_state.rlp` through the rename and parent
   fsync; remove it only afterward. A retry after publication validates the completed output
   before cleaning up a leftover journal.

`import-parallel` also binds consuming-merge recovery to the supplied
`(from, to, expected_end_hash)` specifications.
Changing an end hash on resume fails before source retirement.

## What an answer guarantees

An archived view pins the main snapshot's `disk_edge_block` and pairs it with an archive snapshot
whose recorded edge hash, or verified `pivot_base`, matches `disk_edge_hash`.
It also checks the requested state root and coverage.
A staged reorg or mismatched snapshot pair yields unavailable state; concurrent commits cannot
make an existing view combine values from different database versions.
Equal state roots alone do not establish block identity.

For EthrexDB sparse proofs, `NativeSparseTries` reconstructs changed depth-3 buckets between
the target and nearest checkpoint, authenticating reconstructed shards and buckets against
the requested header's `state_root`.
Storage proofs obtain `storage_root` from the authenticated account trie, not raw `AccountFlat`.
Consistent tampering with both account and storage flat values therefore still fails proof verification.
Ordinary flat reads do not perform a Merkle proof check for each returned value.

Merge coverage validation authenticates native checkpoint commitments and checks the required
per-block records. It does not replace checking historical values through proofs.
Sampled post-merge verification covers its selected blocks; `--full-trie` does not disable sampling.
Use `--sample 0 --full-trie` when every block must receive a state-trie walk.

`NativeMerkleReadCache` admits only verified entries, with these byte budgets:

| Shared cache | Budget | Additional limit |
|---|---|---|
| Verified shards | `4 MiB` | |
| Verified depth-3 buckets | `8 MiB` | |
| Verified storage tries | `8 MiB` | `4 MiB` per trie |

Cache keys include an epoch invalidated on rollback, reconciliation, merge, or backfill join.
These cache budgets do not bound total process memory or transient proof reconstruction memory.

## Testing

```sh
cargo test -p ethrex-archive --lib
cargo test -p ethrex-archive --test v6_archive --test v6_sparse --test rpc --test two_phase_reorg --test storage_wipe
cargo test -p ethrex-archive --test era_checkpoint --test era_import
```

The following executable assertions cover compatibility, corruption, and recovery boundaries:

| Test | Contract exercised |
|---|---|
| [`every_state_rpc_answers_at_archived_blocks`](tests/rpc.rs) | Archived results equal recorded live results; mutable execution rejects historical-only state |
| [`plain_archive_serves_reads_but_not_proofs`](tests/rpc.rs) | Historical flat reads succeed while historical proofs fail |
| [`v6_archive_live_state_root_and_equal_root_block_hash_pinning`](tests/v6_archive.rs) | The disk snapshot retains the exact durable block even when an unsealed block shares its root |
| [`v6_archive_startup_rejects_foreign_fork_without_mutation`](tests/v6_archive.rs) | Startup rejects an incompatible archive fork without modifying it |
| [`v6_archive_reconcile_behind_preserves_pending_reorg`](tests/v6_archive.rs) | A rejected higher disk edge does not erase the pending reorg marker |
| [`v6_crash_reconcile_rolls_back_speculative_archive_and_replays_lag`](tests/v6_archive.rs) | Recovery removes speculative history and rebuilds canonical history through replay |
| [`v6_sparse_planted_corruption_fails_closed`](tests/v6_sparse.rs) | Corrupted native Merkle data cannot produce an accepted proof |
| [`v6_sparse_tampered_account_and_storage_flat_fails_closed`](tests/v6_sparse.rs) | Coordinated flat-account and storage tampering cannot bypass authenticated storage roots |
| [`v6_sparse_pivot_rejects_nonempty_archive_and_backfill_rejects_stray_post_pivot_key`](tests/v6_sparse.rs) | Pivot initialization rejects existing history; backfill rejects keys above the pivot |
| [`v6_sparse_snapsync_crash_before_complete_pivot_recovers_on_reopen`](tests/v6_sparse.rs) | Reopen completes interrupted pivot installation |
| [`v6_sparse_indeterminate_checkpoint_both_reopen_outcomes`](tests/v6_sparse.rs) | Recovery handles either durable root after an ambiguous checkpoint error |
| [`v6_sparse_native_era_parallel_export_bootstrap_run_and_merge`](tests/v6_sparse.rs) | Native sparse checkpoint export, era bootstrap, execution, and merge work together |
| [`bootstrap_refuses_tampered_account_storage_or_code`](tests/era_checkpoint.rs) | Altered accounts, slots, bytecodes, or a mismatched checkpoint header prevent installation |
| [`an_era_not_ending_at_the_expected_block_writes_no_manifest`](tests/era_import.rs) | An incorrect trusted end hash prevents era completion from being published |
| [`v6_sparse_consuming_three_era_merge_and_concurrent_checkpoint_reads`](tests/v6_sparse.rs) | Concurrent checkpoint readers agree; a three-era consuming merge reclaims sources, publishes genesis history bounds, clears pivot/join markers, and passes full-trie verification |
| [`v6_sparse_merge_fails_closed_on_missing_native_dirty_prefix`](tests/v6_sparse.rs) | Both merge paths reject a missing seam dirty-prefix record; consuming merge preserves the source directories |
| [`v6_sparse_consume_merge_rejects_nested_output_and_corrupt_interior_shard`](tests/v6_sparse.rs) | Nested output paths and malformed interior sparse shards are rejected before sources move |
| [`v6_sparse_consume_merge_parent_tail_wrong_commitment_and_resume`](tests/v6_sparse.rs) | Unresolved relative path tails and validly encoded forged commitments fail; staged and post-publication recovery succeed with matching anchors, reject changed anchors, and pass full-trie verification |
| [`consume_merge_state_legacy_and_current_roundtrip`](src/era_parallel.rs) | Current journals preserve retirement identity; legacy two-/four-field journals defer cleanup; legacy active retirement records without directory identity are rejected |
| [`remove_verified_consumed_era_dir_enforces_identity_and_clears_absent_owner`](src/era_parallel.rs) | Ambiguous or changed directory ownership prevents deletion; journal-write failure prevents rename; an absent active owner is reconciled before another era is retired |

[tests/two_phase_reorg.rs](tests/two_phase_reorg.rs) contains 12 crash, reorg, and snapshot tests,
including `a_view_is_not_torn_by_a_reorg_applied_underneath_it` and
`a_snapshot_from_before_a_reorg_is_not_paired_with_the_archive_after_it`.

## Limitations

- Archive mode and sparse stride are creation-time choices; changing either requires another archive.
- SnapSync supplies no pre-pivot historical state until a verified backfill joins.
- Cold native sparse storage proofs rebuild the contract's storage trie from flat slots and reverse
  history. Tries above the `4 MiB` single-entry cap cannot remain in the shared storage-trie cache.
- Joined history at or below the pivot is irreversible; join validation is not a substitute for
  checking an untrusted backfill's historical contents.
- Era-parallel import requires boundary checkpoints and independently trusted chain anchors.
  Block-count partitioning can lose to serial execution when gas density is uneven or merge
  overhead exceeds the execution saving.
- Consuming merge deletes source eras after durable incorporation. It requires EthrexDB v6
  without legacy trie history and the default archive layout. Directory `(dev, ino)` ownership
  checks use Unix filesystem identities.
- Interruptions that defer cleanup can retain additional source directories until final validation.
  Peak disk usage is therefore not bounded by the completed database size.
- Per-worker caches do not bound aggregate RSS. Post-merge verification adds time beyond
  the ready-to-serve figures.
- Do not disable LZ4 compression on archive levels.

## Where things are

Paths below are relative to the repository root.

| Path | Responsibility |
|---|---|
| [tooling/archive/src/store.rs](src/store.rs) | `RocksDbArchiveStore`, commits, reconciliation, pivot initialization, `prepend_verified_backfill`, `prepend_verified_era`, `merge_eras_from`, `verify_native_sparse_coverage_with_headers` |
| [tooling/archive/src/native_merkle.rs](src/native_merkle.rs) | `NativeSparseTries`, depth-3 checkpoints, dirty buckets, `NativeMerkleReadCache` |
| [tooling/archive/src/era_parallel.rs](src/era_parallel.rs) | Checkpoint export, era import, copying merge, consuming-merge journaling and retirement |
| [tooling/archive/src/block_source.rs](src/block_source.rs), [tooling/archive/src/erae.rs](src/erae.rs) | Block-source composition and indexed e2store `.erae` reads |
| [tooling/archive/src/verify.rs](src/verify.rs) | Receipt checks, flat reads, EIP-1186 proofs, and optional trie walks |
| [tooling/archive/src/view.rs](src/view.rs), [tooling/archive/src/lookup.rs](src/lookup.rs) | Pinned historical views and reverse-diff readers |
| [tooling/archive/src/metrics.rs](src/metrics.rs) | Prometheus archive coverage, pivot, fork, storage, and read metrics |
| [crates/storage/store.rs](../../crates/storage/store.rs), [crates/storage/v6_archive.rs](../../crates/storage/v6_archive.rs) | Durable checkpoint coordination, startup reconciliation, checkpoint installation, storage-wipe capture |
| [crates/storage/archive_checkpoint.rs](../../crates/storage/archive_checkpoint.rs) | Checkpoint validation and installation, history import, and history-range verification |
| [crates/storage/backend/ethrexdb_hybrid.rs](../../crates/storage/backend/ethrexdb_hybrid.rs) | Format v6 snapshots, prefix scans, depth-3 anchors, `CodeSlab`, staged pivot activation |
| [cmd/ethrex/archive/mod.rs](../../cmd/ethrex/archive/mod.rs) | Archive CLI commands, single-machine era orchestration, worker budgets, and backend/mode validation |
| [metrics/provisioning/grafana/dashboards/common_dashboards/archive_dashboard.json](../../metrics/provisioning/grafana/dashboards/common_dashboards/archive_dashboard.json) | Grafana archive dashboard |
| [docs/l1/running/archive_node.md](../../docs/l1/running/archive_node.md) | Operator guide for archive modes, sync workflows, trust models, and verification |