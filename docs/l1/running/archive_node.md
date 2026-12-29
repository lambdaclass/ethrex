# Running an L1 Archive Node

## Overview and requirements

An `ethrex` archive node retains historical Ethereum state for reads, calls, and traces. Choose an archive mode according to whether your applications also need historical Merkle proofs and execution witnesses.

The standard L1 binaries and Docker images include archive support. It stays inactive until you start the node with `--archive` or run an `ethrex archive` command, so there is no separate archive build to install:

| Distribution | Archive support | EthrexDB Format v6 backend (recommended) |
|---|---|---|
| L1 Docker image (Linux x86_64 and aarch64) | Yes | Yes |
| L1 release binary, Linux x86_64 and aarch64 | Yes | Yes |
| L1 release binary, macOS aarch64 | Yes | No, archives use RocksDB |
| L2 images and binaries | No | Not supported on L2 |

Archive support is not a default Cargo feature. To build from source, enable `archive`, and `ethrexdb` for the EthrexDB backend:

```sh
cargo build --release --bin ethrex --features archive,ethrexdb
```

Local Docker builds include both. Pass `--build-arg ARCHIVE_FLAGS=""` to leave archive support out.

For live syncing, connect a consensus client for the same network over the Engine API. Configure both clients with the same JWT secret:

```sh
--authrpc.port 8551 --authrpc.jwtsecret ./jwt.hex
```

The authenticated listener defaults to `127.0.0.1`. See [Connecting to a consensus client](./consensus_client.md) for connection setup. Offline archive imports do not require a running consensus client.

Start with a **fresh datadir**. Enabling `--archive` on an existing non-archive database cannot recover historical state that the node did not retain.

`--datadir` names a base directory; for public networks, `ethrex` appends the network name. For example, `--network mainnet --datadir ./archive-data` uses `./archive-data/mainnet`. The archive defaults to `<effective-datadir>/archive`; `--archive.datadir <PATH>` overrides that location.

Plan for:

- **RAM:** 64 GiB recommended; 32 GiB minimum. See [Memory](#memory) for what a node takes of it.
- **Storage:** NVMe SSD capacity for the network, archive mode, and growth headroom. Plan at least 2 TB for Sepolia or 4 TB for Mainnet, depending on mode and growth. These are planning baselines, not guarantees of sufficient capacity.
- **Temporary space:** additional capacity for downloaded history, checkpoints, backfill databases, and merged output when using those workflows.

Run commands from the repository root. Replace angle-bracket placeholders before execution. CLI block numbers below use decimal; JSON-RPC block quantities use hexadecimal.

## Choosing an archive mode and storage backend

Select the main storage engine with `--storage-backend` and historical representation with `--archive.mode`. The archive database itself uses RocksDB with either main backend.

| Mode | Supported backends | Historical data retained | RPC coverage | Storage and latency |
| --- | --- | --- | --- | --- |
| `plain` **(default)** | `ethrexdb`, `rocksdb` | Flat account/storage reverse diffs and reverse index | Historical state, calls, simulations, and traces; proofs/witnesses require retained tip state | Smallest archive footprint and fastest ingest |
| `sparse` | `ethrexdb`, `rocksdb` | Flat reverse diffs and periodic Merkle checkpoints | Every historical RPC, including verified proofs and execution witnesses | Slightly more disk than `plain`; higher cold-proof latency than `full` |
| `full` | `rocksdb` only | Per-block trie-node reverse diffs alongside flat diffs | Every historical RPC, including proofs and execution witnesses | Highest disk footprint; lowest cold historical proof latency |

All modes support historical `eth_getBalance`, `eth_getStorageAt`, `eth_getStorageValues`, `eth_getCode`, and `eth_getTransactionCount`.

They also support historical `eth_call`, `eth_estimateGas`, `eth_createAccessList`, `eth_simulateV1`, and `debug_trace*`. Enable the `debug` namespace with `--http.api eth,net,web3,debug` when using debug methods.

In `plain` mode, `eth_getProof` and `debug_executionWitness` work only when their required state remains available in live or retained tip layers. Requests needing archived trie state **fail closed**; the node does not fabricate proofs from unauthenticated flat values.

In `sparse` mode, `--archive.trie-stride` controls checkpoint spacing and defaults to **4096 blocks** for a new archive.

With EthrexDB v6, sparse archives retain depth-3 Merkle checkpoint commitments, per-block depth-1 root summaries, and dirty depth-3 bucket sets. On demand, reconstruction uses the nearest checkpoint and rebuilds the dirty buckets needed between that checkpoint and the requested block.

Account proofs authenticate against the block header's `state_root`. Storage proofs authenticate against storage roots committed by those accounts. A byte-bounded cache retains verified shards, buckets, and storage tries. Large contract storage tries can make a first proof request expensive.

RocksDB sparse archives retain checkpoint trie-node history and reconstruct intervening tries from flat changes. Both backends avoid storing every block's trie-node reverse diffs in sparse mode.

**Mode and stride cannot change after archive creation.** Keep the same settings across restarts, imports, and backfill construction.

Recommended configurations:

- Use `--storage-backend ethrexdb --archive.mode sparse` when historical proofs or witnesses are required.
- Use `--storage-backend ethrexdb --archive.mode plain` for historical state reads, calls, and traces.
- Use `--storage-backend rocksdb --archive.mode full` when cold historical proof latency justifies the disk cost. `full` with `ethrexdb` is rejected.

## Choosing a sync strategy

| Strategy | Execution and trust | Availability | Main tradeoff |
| --- | --- | --- | --- |
| **A. Full sync from genesis** | Initialize the configured genesis and execute all subsequent blocks locally | Contiguous history grows from block 0; tip service waits for catch-up | Simplest workflow; longest wait before serving tip traffic |
| **B. SnapSync plus backfill join** | Verify pivot state against its header, execute subsequent blocks, then join matching historical backfill | Recent state becomes available first; pre-pivot history follows | EthrexDB only; separate backfill and offline join |
| **C. Optional era-parallel sync** | Verify boundary checkpoints against trusted headers and execute disjoint historical ranges | Assemble the finished ranges before running the resulting node | Concurrent execution with more RAM, temporary storage, and coordination |

### Strategy A: full sync from genesis

Use `--syncmode full --archive` to build the archive through local execution from genesis to head. Genesis supplies block 0's initial state; the EVM verifies every subsequent state transition.

The trust model requires the network genesis configuration and the consensus client's canonical chain. No external state checkpoint is required. Coverage remains contiguous from `0..=current sync head` throughout ingestion.

Mainnet:

```sh
./target/release/ethrex --network mainnet --datadir ./archive-data \
  --storage-backend ethrexdb --syncmode full \
  --archive --archive.mode sparse --archive.bulk-ingest \
  --http.addr 127.0.0.1 --http.port 8545 --http.api eth,net,web3,debug \
  --authrpc.port 8551 --authrpc.jwtsecret ./jwt.hex
```

Sepolia:

```sh
./target/release/ethrex --network sepolia --datadir ./archive-data \
  --storage-backend ethrexdb --syncmode full \
  --archive --archive.mode sparse --archive.bulk-ingest \
  --http.addr 127.0.0.1 --http.port 8545 --http.api eth,net,web3,debug \
  --authrpc.port 8551 --authrpc.jwtsecret ./jwt.hex
```

Replace `sparse` with `plain` before creating the database if proofs are unnecessary. This strategy also works with `--storage-backend rocksdb`.

`--archive.bulk-ingest` writes large archive commits as sorted SST files for ingestion instead of routing those commits through the archive write-ahead log. It defaults to disabled.

The advantage is a single node command and no checkpoint management. The limitation is that the node cannot validate or serve current tip traffic until execution catches up.

For faster offline pre-Merge ingestion, import local `.era1` files first:

```sh
./target/release/ethrex archive import-era1 <ERA1_DIR> \
  --network mainnet --datadir ./archive-data --storage-backend ethrexdb \
  --archive.mode sparse --era1.accumulators <FILE>
```

The accumulator file contains one trusted hexadecimal root per line, in epoch order. The importer checks each file against its expected accumulator and executes its blocks. Obtain these roots from a trusted source independently of untrusted history files.

The importer enables archive bulk ingestion itself. It resumes from the database head; `--max-block <NUMBER>` limits ingestion. After import, start the live full-sync command with the same datadir, backend, mode, and stride.

### Strategy B: SnapSync pivot archiving and verified backfill join

This strategy requires **EthrexDB** and supports `plain` or `sparse`.

1. Start a fresh live node:

   ```sh
   ./target/release/ethrex --network mainnet --datadir ./live-data \
     --storage-backend ethrexdb --syncmode snap \
     --archive --archive.mode sparse \
     --http.addr 127.0.0.1 --http.port 8545 --http.api eth,net,web3,debug \
     --authrpc.port 8551 --authrpc.jwtsecret ./jwt.hex
   ```

2. SnapSync downloads the complete state at a recent pivot block `P`, verifies it against `header(P).state_root`, and installs it atomically. It records `pivot_base = (P, block_hash, state_root)`. Sparse mode also records a verified depth-3 Merkle checkpoint at `P`. The node then executes toward tip and archives `P+1..`.

3. While the live node runs, build a separate genesis-to-`P` database and archive, locally or on another machine. Use the same backend, archive mode, layout, and trie stride. Full sync, `import-era1`, or era-parallel execution can supply the history. The completed backfill must end **exactly at `P`**, including its durable state and archive coverage. A bounded `import-era --from 0 --to <P>` can enforce that endpoint when the required block sources are available.

4. Stop both nodes and join their databases:

   ```sh
   ./target/release/ethrex archive backfill-join \
     --network mainnet \
     --datadir ./live-data \
     --storage-backend ethrexdb \
     --backfill-datadir ./backfill-data/mainnet
   ```

Unlike `--datadir`, **`--backfill-datadir` is a literal database path**. The example assumes construction with `--datadir ./backfill-data --network mainnet`. Use `--backfill-archive-dir <PATH>` if its archive lives elsewhere.

The live pivot state is cryptographically verified against the consensus-attested pivot header's `state_root`. This verifies the downloaded state commitment without executing all earlier transitions.

During `backfill-join`, `ethrex`:

- Checks the exact pivot identity `(P, block_hash, state_root)` against the live archive's `pivot_base`.
- Requires matching mode/layout/stride, exact `0..=P` backfill bounds, and no pending reorgs.
- Verifies historical headers, parent links, body commitments, receipt completeness and roots, and transaction index entries across `0..=P` before importing history.
- Decodes each streamed archive key and rejects heights above `P`; sparse mode also checks pivot Merkle-root summary continuity.
- Imports pre-pivot headers, bodies, receipts, transaction locations, and verified bytecodes, including CRC32C- and Keccak-checked `CodeSlab` entries.
- Makes imported data durable before atomically publishing genesis-to-head archive coverage, marking blocks `<= P` irreversible and clearing `pivot_base`.

The join checks chain history, compatibility, and the pivot boundary; it does not re-execute the backfill. For an untrusted third-party backfill, run verification **before joining**:

```sh
./target/release/ethrex archive verify \
  --network mainnet --datadir ./backfill-data --storage-backend ethrexdb \
  --from 0 --to <P> --sample 0 --full-trie
```

`--sample 0` checks every height. In `plain` mode, `--full-trie` cannot authenticate historical flat state because historical tries are absent. Build that history through your own execution when you need that assurance.

The benefit is early tip availability and recent state coverage `P..=head`, followed by complete genesis history. Queries below `P` remain unavailable until the join completes. Re-executing block `P` itself also needs its pre-pivot parent state.

Plan downtime for the offline join and its data copy; duration depends on backfill size and storage throughput. Restart the live node with its original archive settings afterward.

### Strategy C: optional advanced era-parallel sync

Era-parallel sync is an optional workflow for executing disjoint historical ranges and assembling one archive node. Run the eras across multiple machines or drives with `export-checkpoint`, `import-era`, and `merge-eras`, or use `import-parallel` to coordinate workers on one machine.

Both workflows support EthrexDB (`plain` and `sparse`) and RocksDB. Use matching backend, mode, layout, and stride across the eras. The optional `--consume-eras` merge requires EthrexDB v6.

#### Manual execution across machines

1. Export a boundary checkpoint from a stopped source node. For a sparse era boundary, **`B` must be a multiple of `--archive.trie-stride`**:

   ```sh
   ./target/release/ethrex archive export-checkpoint \
     --network mainnet --datadir ./source-data --storage-backend ethrexdb \
     --block <B> --out ./ckpt-<B>
   ```

   The source must retain state at `B`. Checkpoint installation during import performs the complete cryptographic validation described below.

2. Execute each era independently. `--from 0` starts at genesis; a nonzero start requires a checkpoint of that boundary:

   ```sh
   # Era 0: genesis state, then execute blocks 1..=B.
   ./target/release/ethrex archive import-era \
     --network mainnet --datadir ./era-0 --storage-backend ethrexdb \
     --archive.mode sparse --from 0 --to <B> \
     --era1-dir ./era1 --era1.accumulators ./accumulators.txt \
     --expected-end-hash <END_HASH_0>

   # Era 1: install state at B, then execute blocks (B+1)..=C.
   ./target/release/ethrex archive import-era \
     --network mainnet --datadir ./era-1 --storage-backend ethrexdb \
     --archive.mode sparse --from <B> --to <C> \
     --checkpoint ./ckpt-<B> \
     --era1-dir ./era1 --era1.accumulators ./accumulators.txt \
     --blocks-file ./postmerge.rlp --expected-end-hash <END_HASH_1>
   ```

   Choose `B` within the supplied era1 history for the first example. Add another block source if that range extends beyond those files.

   `--blocks-file` accepts concatenated RLP blocks or a directory of `.rlp` files read in filename order. Alternatively, use `--source-datadir ./source-data/mainnet`, pointing to the literal database directory of a stopped node. These two options are mutually exclusive.

   With `--era1-dir` and another source together, era1 supplies blocks through its last block; the other source supplies subsequent blocks. Include the starting boundary and the ancestor blocks needed to initialize non-genesis eras.

   A native e2store `.erae` directory can supply both pre-Merge and post-Merge blocks through `--erae-dir <DIR>`. It is mutually exclusive with `--blocks-file` and `--source-datadir`. `import-era --erae-dir` requires `--expected-end-hash`.

3. Once both eras finish, merge them oldest first into a new output directory:

   ```sh
   ./target/release/ethrex archive merge-eras \
     --network mainnet --storage-backend ethrexdb \
     --eras ./era-0/mainnet ./era-1/mainnet \
     --out-datadir ./merged-data/mainnet
   ```

   **Standalone `merge-eras --eras` and `--out-datadir` use literal paths**, without automatic network suffixes. The output directory must not exist. This layout lets you inspect and start the result using `--network mainnet --datadir ./merged-data`. Keep era archives in their default `archive` subdirectories for this command.

The trust boundaries are:

- **Inside each era:** every block in `(from+1)..=to` executes through the EVM and is checked against its header, including state root, receipts root, gas, and parent linkage.
- **At a non-genesis start:** trust the boundary header `(from, block_hash, state_root)` from the block source. Anchor the history with trusted `--era1.accumulators` and/or `--expected-end-hash` values. An expected end hash ties the linked era to that chosen chain.
- **Checkpoint contents:** `import-era` rebuilds commitments from every checkpoint account and storage slot and verifies bytecode hashes. It refuses installation unless the resulting root equals `header(from).state_root`.
- **At merge:** `merge-eras` checks adjacent `era_done.rlp` manifests and boundary headers for contiguous heights, matching block hashes and state roots, and mode/layout/stride compatibility. It copies blocks, receipts, transaction locations, and verified bytecodes; the final era supplies the resulting live state.

Interrupted imports retain `era_start.rlp`; rerun the same command to resume. Successful completion writes `era_done.rlp`.

#### Single-machine import-parallel

`ethrex archive import-parallel` launches isolated `import-era` processes, merges their completed databases, and runs post-merge verification. It requires at least two contiguous eras, listed oldest first:

- `--era <FROM:TO:END_HASH>` for the genesis era, with `FROM=0`.
- `--era <FROM:TO:END_HASH>:<CHECKPOINT_DIR>` for each non-genesis era.

Each era executes `(FROM+1)..=TO`; the next era's `FROM` must equal the preceding era's `TO`. Every end hash is required and must come from a source you trust for the canonical chain. Hashes contain 32 bytes in hexadecimal, with or without `0x`.

For sparse archives, non-genesis starts must be multiples of `--archive.trie-stride`. Before launching workers, the command checks that each checkpoint manifest names the requested boundary block and the preceding era's expected end hash. Each worker verifies the checkpoint contents during installation.

| Option | Behavior |
| --- | --- |
| `--work-dir <DIR>` | Holds per-era base directories `era-0`, `era-1`, and so on. Each worker appends the network suffix to its datadir. |
| `--out-datadir <DIR>` | Base directory for the assembled node; **appends the network name** through effective datadir resolution. The effective output must not exist for a new run. |
| `--erae-dir <DIR>` | Native e2store `.erae` files covering pre-Merge and post-Merge execution blocks. |
| `--era1-dir <DIR>` | `.era1` history files; may be combined with another source for blocks after the last era1 block. |
| `--era1.accumulators <FILE>` | Optional trusted era1 accumulator roots, one hexadecimal root per line in epoch order. |
| `--blocks-file <PATH>` | Concatenated RLP blocks, or a directory of `.rlp` files read in filename order. |
| `--source-datadir <DIR>` | Literal datadir of another stopped node. Use **`--workers 1`** because workers cannot share its writable database handle. |
| `--workers <COUNT>` | Maximum concurrent era processes; default **`2`**. Effective concurrency is clamped to `1..=number of eras`. |
| `--batch-size <BLOCKS>` | Import pipeline batch size; default **`1024`**, clamped to `64..=4096`. |
| `--ethrexdb-cache-bytes <BYTES>` | Per-worker EthrexDB state cache budget; default **4 GiB** (`4294967296`) with two or more workers, **8 GiB** (`8589934592`) with one worker. |
| `--cpu-workers <THREADS>` | Per-worker Rayon and EthrexDB CPU thread cap; default **`clamp(avail_cpus / workers, 2, 4)`**, using effective concurrency and the process's available CPU count. |
| `--consume-eras` | Consume source era databases during merge; requires EthrexDB v6 and the same filesystem for era databases and output. |
| `--verify-sample <COUNT>` | Post-merge verification sample; default **`32`**. `0` checks every block. |
| `--skip-verify` | Disable the additional post-merge `archive verify` step. Merge integrity checks still run. |

Supply at least one block source. `--erae-dir`, `--blocks-file`, and `--source-datadir` are mutually exclusive. `--era1-dir` may accompany one of them; era1 supplies blocks through its last block, and the other source supplies the remainder. Sources must also include the boundary and ancestor blocks needed for checkpoint bootstrap.

The work directory contains `.bootstrap.lock`, an OS file lock shared by the worker processes to serialize checkpoint bootstrap on the machine. On Linux, with multiple workers, available `taskset`, and sufficient detected physical cores, the command assigns disjoint CPU masks while keeping SMT siblings together and respecting the process's allowed CPU set. Otherwise, workers run without explicit pinning.

Workers run with the `[storage.ethrexdb]` settings of the configuration file and with the environment of the command. `cache_bytes`, `workers` and `flat_cache_mib` can lower a worker's share of the host but not raise it, and `code_slab_path` is not passed on, because only one database may use that file: each era keeps its bytecode in its own `ethrexdb.code`, unless `code_slab = false`. The merge, `merge-eras`, `backfill-join`, `--source-datadir`, `export-checkpoint`, `export-history`, `build-tx-locator`, `stats`, `verify` and `ethrex export` likewise read every database's bytecode from where that database keeps it.

Cache budgets are not total RSS limits. Allow additional RAM for flat caches, archive storage, execution, and checkpoint bootstrap.

**Path distinction:** with `--network sepolia`, `import-parallel --out-datadir ./merged-data` produces `./merged-data/sepolia`. Standalone `merge-eras` would need `--out-datadir ./merged-data/sepolia` to produce that same layout. Passing the suffixed path to `import-parallel` would append `sepolia` again.

For a two-era Sepolia import, export the checkpoint at block `3588096` into `./ckpt-3588096`. Set shell variables `END_HASH_0` and `END_HASH_1` to independently trusted canonical hashes at blocks `3588096` and `4001792`, respectively. Place the required `.erae` files in `./erae`:

```sh
./target/release/ethrex archive import-parallel \
  --network sepolia --storage-backend ethrexdb \
  --archive.mode sparse --archive.trie-stride 4096 \
  --era "0:3588096:${END_HASH_0:?Set END_HASH_0}" \
  --era "3588096:4001792:${END_HASH_1:?Set END_HASH_1}:./ckpt-3588096" \
  --erae-dir ./erae \
  --work-dir ./parallel-work --out-datadir ./merged-data \
  --workers 2 --batch-size 1024 \
  --ethrexdb-cache-bytes 8589934592 \
  --consume-eras --verify-sample 128
```

This example assigns an 8 GiB state cache to each worker, above the two-worker default. Its worker databases are `./parallel-work/era-0/sepolia` and `./parallel-work/era-1/sepolia`. Start the completed node with `--network sepolia --datadir ./merged-data` and the same backend, archive mode, and stride.

#### Consuming merge and recovery

`--consume-eras` avoids copying the newest era's live state and code files into a second database. It requires EthrexDB v6, the default `<datadir>/archive` layout, and era databases and output on the same filesystem. Keep output and staging paths separate from all source era directories.

The consuming merge:

1. Checks era manifests, boundary identities, durable endpoints, canonical headers, history ranges, and native sparse coverage where applicable.
2. Moves the newest era into `<out.db>.merging`, where `out.db` is the effective output datadir. In the example above, staging is `./merged-data/sepolia.merging`.
3. Prepends older eras newest-to-oldest. It reclaims each source era after its imported history and archive records are durable and verified.
4. Publishes the assembled database at the final output path. `import-parallel` removes empty `era-N/` wrappers and `.bootstrap.lock` after the consuming merge succeeds.

The crash-resumable journal is `consume_merge_state.rlp`. It binds the merge to its source and output paths and records the exact directory identity `(dev, ino)` before retiring a source. Parent-directory fsyncs make renames, deletions, and final publication durable. Recovery retains sources when an interrupted prepend requires deferred cleanup.

**Resume an interrupted consuming merge by rerunning the same command**, with the same era specifications, hashes, checkpoints, and paths. Leave staging directories and the journal in place. The command detects a pending consuming merge and resumes it without recreating consumed workers.

After merge, `import-parallel` runs the ordinary `archive verify` checks over the assembled range with `--verify-sample`; it does not enable `--full-trie`. If the merge has completed and only post-merge verification was interrupted or failed, run `archive verify` against the final datadir. A completed output without a pending merge journal is not overwritten by another `import-parallel` run.

Omitting `--consume-eras` retains the source databases and uses the ordinary merge, requiring space for the source eras and assembled output.

`SIGTERM` and Ctrl-C stop `import-parallel` with an error. The era workers and the verification end at once, and a merge before it opens its next era, which can take long. An ordinary merge that was stopped leaves an incomplete output datadir: delete it before running the command again.

#### Partition by cumulative gas

Equal block counts do not imply equal execution work. Empty or light pre-Merge blocks can occupy a long range, while a shorter post-Shanghai range contains most of the gas. A block-count split can leave one worker executing heavy blocks after the others finish. Merge overhead can then make parallel import slower than serial import.

Choose boundaries near equal shares of cumulative block `gas_used`, then adjust sparse boundaries to multiples of the trie stride. Gas is a workload estimate; state access and storage throughput also affect execution time. Keep eras long enough to amortize checkpoint bootstrap, typically at least 250,000 blocks, with 1 million or more where the workload permits.

The following measurements cover the pinned Sepolia range `0..=4,001,792` on an **8-core/16-thread machine with 62 GiB RAM and 1.8 TB NVMe RAID0**. All runs used EthrexDB v6, `sparse`, stride `4096`, `.erae` block sources, 1024-block batches, and an 8 GiB state cache per worker. For `import-parallel`, these settings are `--erae-dir`, `--batch-size 1024`, and `--ethrexdb-cache-bytes 8589934592`. Standalone `import-era` uses `ETHREX_IMPORT_BATCH_SIZE=1024` and `ETHREXDB_CACHE_BYTES=8589934592` for the corresponding resource settings.

| Run | Import or execution + merge | Total including post-merge verification | Peak RSS | Peak disk |
| --- | --- | --- | --- | --- |
| Serial `import-era`, 1 worker | **67.16 min** (`4,029.43 s`), ready to serve | 67.16 min; no post-merge verification | 21.5 GiB | 68.42 GB |
| Naive 3-era block-count split, 2 workers, `--consume-eras` | **70.51 min** (`4,230.49 s`); `1.05×` slower than serial | 75.74 min, including 5.24 min with `--verify-sample 128` | 37.8 GiB | 73.78 GB |
| Gas-balanced 2-era split, `0 → 3,588,096 → 4,001,792`, 2 workers, `--consume-eras` | **57.52 min** (`3,451.08 s`); `1.17×` faster, or `14.4%` less time than serial | 72.09 min, including 14.57 min with `--verify-sample 128` | 39.4 GiB | 89.30 GB |

In the naive split, Era 2 took **50.39 min**, while worker slot 1 sat idle for about **22 min**.

In the gas-balanced split, Era 0 took **40.74 min** and Era 1 took **44.09 min**, an **8.2%** spread. Execution alone achieved a **1.52× speedup**; merge work reduced the execution-plus-merge speedup to `1.17×`. Peak disk was **1.51×** the final **59 GB** database.

The gas-balanced run's `--verify-sample 128` checked **128 blocks and 1,802 proofs with 0 failures**. A separate `--full-trie` check across the seam at **`#3,588,094..=#3,588,098`** passed **312/312 proofs**.

These timings separate execution and merge from verification. The gas-balanced run took less time before verification, but its **72.09 min** total with verification exceeded the serial baseline's **67.16 min** without verification. Compare equivalent verification work when estimating time to service. Budget checkpoint preparation and history downloads separately. These fixed-range disk measurements do not size an archive at the current network head.

### Strategy D: restore a published snapshot

`ethrex archive snapshot-sync` downloads a published archive, the state at its last block and, with `--history`, block bodies and receipts, instead of executing them:

```sh
./target/release/ethrex archive snapshot-sync \
  --network mainnet --storage-backend ethrexdb --datadir ./data \
  --manifest-url https://<host>/mainnet/v1/manifest.json
```

- **Destination.** It needs a data directory without a database. It stops, changing nothing, when a node is running on the directory or when it finds any part of a database there, its archive or its `chain_history/`. Keys and the JWT secret may already be there.
- **Interruptions.** Run the same command again to go on. It keeps to the block it started with, even if a newer snapshot was published meanwhile. The directory `.snapshot_sync/` exists for as long as the restore is not complete, and until then nothing else opens the data directory: the node, `ethrex import` and the other `ethrex archive` commands refuse to, and no automatic reset deletes it. To give up on a restore, run `ethrex removedb` and delete the archive directory.
- **Where it downloads from.** Every artifact must be on the manifest's own origin (scheme, host and port), or, for a `file://` manifest, in its directory. A manifest that names anything else is refused before anything is written, and a redirect that leaves the origin of the request fails it.
- **Bytecode.** It goes to `ethrexdb.code` in the data directory, and the node reads it from there. The command refuses to start with `code_slab_path` or `code_slab = false` under `[storage.ethrexdb]`, or their environment variables: remove them for the node too.
- **What is checked.** Every artifact against its SHA-256, every header from genesis to the restored block by hash and parent, the bodies of the last 256 blocks and the receipts of the last 64 against their headers, and the state root against the header. With `--archive.mode plain`, which keeps no trie, the state root is not computed again, and the command says so. Pass `--expected-hash` to pin the block to one you got elsewhere. Accounts and storage slots are not hashed one by one: `ethrex archive verify --full-trie` does that.

`ethrex archive prune-history` deletes the restored bodies and receipts below a retention window, one file at a time. Try it with `--dry-run` first, which reports exactly what would be deleted. Requests for the deleted blocks then fail with error `4444`; the genesis block is always kept.

Decompressed bodies and receipts read from these files are cached in memory, up to 256 MiB for all of them together. Set `ETHREX_HISTORY_FRAME_CACHE_BYTES` to change that, or to `0` to cache none.

### Trust model and tradeoffs

| Strategy | Trust model | Advantages | Costs and reasons to choose another strategy |
| --- | --- | --- | --- |
| **Genesis FullSync** | Trust the configured genesis and consensus canonical chain; execute subsequent state transitions locally. No external state checkpoint. | One node workflow, contiguous history, no boundary checkpoint management. | Tip service waits for catch-up; historical execution is serial within the node. |
| **SnapSync + Backfill** | Authenticate downloaded pivot state against the consensus-attested header; execute after the pivot. Establish earlier history through your own execution or verification of supplied backfill. The join does not re-execute it. | Serve recent state and tip traffic before historical backfill finishes. | EthrexDB only; separate backfill storage, an exact pivot endpoint, and downtime for the join. |
| **Optional Era-Parallel** | Trust canonical boundary headers and end hashes. Verify checkpoint contents against those roots, execute each era, and verify boundaries and assembled history during merge. | Distribute execution across machines or bounded workers on one host. Gas-balanced partitions can reduce execution time. | Manage checkpoints, hashes, sources, and multiple databases. Bootstrap, merge, and verification add time; concurrent workers increase RAM and temporary disk use. |

Prefer full sync for simplicity. Prefer SnapSync plus backfill when early tip availability matters most.

**Do not use era-parallel sync if you do not want to manage and trust boundary checkpoints and end hashes, or if host RAM or temporary disk is tight.** Consuming merge reduces copying but still requires capacity for concurrent era databases, checkpoints, merge writes, and compaction.

## Inspecting, verifying, and querying your archive

### Live RPC smoke tests

Check the head first. The historical examples use block `0x100000`; replace it with a height inside your archive's available range. Before a backfill join, choose a height at or above `P`.

```sh
curl -sS http://127.0.0.1:8545 -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}'

curl -sS http://127.0.0.1:8545 -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":2,"method":"eth_getBalance","params":["0x0000000000000000000000000000000000000000","0x100000"]}'

curl -sS http://127.0.0.1:8545 -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":3,"method":"eth_getProof","params":["0x0000000000000000000000000000000000000000",[],"0x100000"]}'

curl -sS http://127.0.0.1:8545 -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":4,"method":"eth_call","params":[{"to":"0x0000000000000000000000000000000000000000","data":"0x"},"0x100000"]}'
```

Successful requests return a JSON-RPC `result`. The proof request requires `sparse` or `full` for archived state. The empty call checks historical execution access; substitute a deployed contract and its calldata to exercise application behavior.

### Offline statistics

Stop the node before inspection. Substitute your datadir, network, and backend:

```sh
./target/release/ethrex archive stats \
  --network mainnet --datadir ./archive-data --storage-backend ethrexdb
```

| Output field | Meaning |
| --- | --- |
| `mode` | Persisted archive mode |
| `layout version` | Archive history encoding version, distinct from EthrexDB Format v6 |
| `trie stride` | Checkpoint spacing; printed for sparse archives |
| `archived blocks` | Recorded archive bounds, or the earliest served block before any diff has been archived |
| `pivot base` | Pending SnapSync boundary number, hash, and state root; absent after a successful join |
| `disk edge block` | Durable state boundary available offline |
| `head block` | Latest recorded canonical block; blocks above the disk edge need re-execution at startup |
| `column families` | Per-CF SST bytes, estimated key counts, and memtable bytes where present |

The reported total covers archive column families, not the entire node's storage footprint.

### Offline verification

Run verification after `merge-eras` or `backfill-join` to check the assembled historical state and payloads against stored canonical headers. `import-parallel` runs these checks after merge unless `--skip-verify` is set.

```sh
./target/release/ethrex archive verify \
  --network mainnet --datadir ./archive-data --storage-backend ethrexdb \
  --sample 32
```

| Option | Behavior |
| --- | --- |
| `--sample <COUNT>` | Default `32`; spreads checks across the range. `0` checks every block; `1` checks only the first |
| `--from <NUMBER>` | First checked block; defaults to the archive's oldest served block |
| `--to <NUMBER>` | Last checked block; defaults to the disk edge |
| `--full-trie` | Walks each selected block's complete state trie and storage tries for the checked accounts, verifying node hashes |
| `--state-only` | Omits bodies and receipts; checks accounts and slots drawn from archive history against Merkle proofs |

The command limits the requested range to available offline state. Ordinary verification checks canonical header identity, body availability, receipt count/root, historical state access, and selected account values against proofs where supported. `--state-only` omits body and receipt checks and additionally verifies canonical parent-hash linkage alongside historical state proofs.

`--full-trie` does **not** disable sampling. Full trie walks can be expensive on large states. With `--state-only`, it walks the state trie alone.

Plain historical archives support flat-value checks but lack historical proof and trie-walk verification. `--state-only` fails for historical plain state that cannot be proven.

Verification checks consistency against stored headers; it does not repeat EVM execution or independently establish consensus canonicality. Investigate reported failures before serving the assembled archive.

## Monitoring with Prometheus and Grafana

Enable the node's Prometheus endpoint by adding:

```sh
--metrics --metrics.addr <ADDR> --metrics.port 9090
```

`--metrics` enables collection and exposition. The address defaults to `0.0.0.0` and the port to `9090`. Set `<ADDR>` to the interface reachable by your scraper, such as `127.0.0.1` for a local collector. Scrape `/metrics` on that address and port.

Import the bundled **Ethrex Archive Node** Grafana dashboard from [metrics/provisioning/grafana/dashboards/common_dashboards/archive_dashboard.json](../../../metrics/provisioning/grafana/dashboards/common_dashboards/archive_dashboard.json), select its Prometheus data source, and choose the node's `instance`.

| Metric | Meaning |
| --- | --- |
| `ethrex_archive_lowest_block` | Lowest block whose state the archive serves. A positive value identifies a gap below that height. |
| `ethrex_archive_highest_block` | Highest archived block. |
| `ethrex_archive_span_blocks` | Covered state range: `highest - lowest + 1`, or `0` when empty. |
| `ethrex_archive_pivot_block` | Active SnapSync pivot height awaiting historical backfill. Becomes `0` after a successful `backfill-join` clears the pivot and completes genesis coverage. |
| `ethrex_db_backfill_frontier_block` | Lowest block with full chain bodies and receipts in the main database. Moves down toward `0` during history backfill; a completed `backfill-join` publishes a frontier of `0`. |
| `ethrex_archive_fork_info{fork="<name>"}` | Value `1` for the active fork at the archived head. |

The **SnapSync Pivot & Archive Backfill** row contains archive backfill status, genesis coverage percentage, the pre-pivot archive gap, the history backfill frontier, and five-minute backfill speed.

The genesis coverage panel uses:

```promql
clamp_max(
  100 * ethrex_archive_span_blocks{instance=~"$instance"}
  / clamp_min(ethrex_archive_highest_block{instance=~"$instance"} + 1, 1),
  100
)
```

This percentage measures coverage from genesis through the archived head. It does not measure progress toward the network tip.

The backfill speed panel uses:

```promql
clamp_min(
  -deriv(ethrex_db_backfill_frontier_block{instance=~"$instance"}[5m]),
  0
)
```

Positive values indicate a descending frontier, in blocks per second.

The row's status panel derives its status from `ethrex_archive_lowest_block` and `ethrex_archive_highest_block`; the exported `ethrex_archive_pivot_block` gauge has no dedicated panel in the bundled dashboard. Archive bounds and **Current Fork** appear in the **Overview** row, where the fork panel uses `ethrex_archive_fork_info`.

Archive state coverage and chain-history availability are separate: downloading bodies and receipts does not reconstruct historical state. Monitor both the archive bounds and the main database frontier. Since `backfill-join` runs offline, observe its completed coverage and frontier changes after restarting the node.

## Operational notes and Linux tuning

v36.0.0 raises the database schema version to 6, and that of EthrexDB datadirs to 7. Existing databases are upgraded when they are opened, without a resync, but earlier versions of `ethrex` refuse to open them afterwards: they do not know the tables receipts and bodies are now in, and would delete them. Keep a copy of the data directory if you may need to go back.

Stop every process using the relevant databases before offline `ethrex archive` commands, including `stats`, `verify`, `export-checkpoint`, `backfill-join`, and `merge-eras`. Imports also require exclusive access to their destination; database block sources must be stopped.

Continue using `--archive` and the original mode when restarting the live node. Supply the same `--archive.datadir` override to commands that open a relocated archive.

The database of an archive node remembers that it has an archive. Without `--archive`, the node, `ethrex import` and `ethrex import-bench` refuse to open it, and nothing changes: blocks executed without the archive would be missing from it for good. To keep the database and give the archive up, start once with `--archive.detach`. The archive cannot be attached again afterwards. Commands that execute no block, such as `ethrex export`, open the database either way.

With EthrexDB v6, archive RocksDB commits become durable **before EthrexDB's superblock advances**. Startup rolls back speculative archive suffixes, replays available canonical blocks when durable state lags the recorded head, and reconciles interrupted SnapSync pivot installations without manual database edits.

An archive missing history below the already durable state boundary, or belonging to a different block identity, fails closed. Crash recovery cannot reconstruct history that was never archived. Back up the main database, bytecodes, and archive together while stopped.

Optional Linux tuning, applied before launch:

```sh
export MALLOC_CONF='background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000,metadata_thp:auto,percpu_arena:percpu'
```

For the NVMe device holding the databases, replace `nvme0n1` with the correct device:

```sh
echo 16 | sudo tee /sys/block/nvme0n1/queue/read_ahead_kb
sudo sysctl -w vm.swappiness=1
```

These device and sysctl changes are runtime settings; persist them through your system configuration if appropriate.

Archives work with or without the `rocksdb-io-uring` Cargo feature, which the Docker images enable. Keep archive compression enabled: the implementation uses LZ4 for upper levels and bulk history SSTs, with Zstd for bottommost compaction.

Monitor free disk space and growth throughout ingestion and operation. Reserve capacity for ongoing writes and compaction as well as future archive growth.

### Memory

With EthrexDB, the default caches leave room for the archive and for a consensus client on the same host:

| Host memory | EthrexDB page cache | Flat state cache | Bytecode cache |
| --- | --- | --- | --- |
| Under 48 GiB | Half of what a node without an archive gets | Half | Half |
| 48 GiB to 112 GiB | 8 GiB | 2 GiB | 1 GiB |
| 112 GiB or more | 30 GiB | 8 GiB | 2 GiB |

On a 64 GiB host, everything the node sets a default size for takes less than 24 GiB in total, and less than 28 GiB with `--archive.bulk-ingest`. Set `cache_bytes` and `flat_cache_mib` under `[storage.ethrexdb]` in the configuration file, and `--code-cache-size`, to change the caches; the `ethrex archive` commands use the same settings.

Until a checkpoint writes them to the archive, the previous values of what recent blocks changed are held in memory, up to 512 MiB, or 1 GiB with `--archive.bulk-ingest` on a host with 48 GiB or more. Blocks that change a lot reach that long before a checkpoint is due, and the node then takes one early. Set `ETHREX_ARCHIVE_BUFFER_BYTES` to change the limit.
