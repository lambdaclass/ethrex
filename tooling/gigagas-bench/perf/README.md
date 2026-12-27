# Execution and import measurement

From a clean repository root on an isolated x86-64 Linux host, use a fresh output directory
and a target directory specific to the revision. The locked Nix shell provides the pinned
Rust nightly, LLVM 20 BOLT and FlameGraph. The release profile uses thin LTO.
No external state, RPC, client process or network is required once dependencies are cached.

```sh
export LAB_RESULTS=$(mktemp -d)
export CARGO_TARGET_DIR=$(mktemp -d)
SAMPLE=1 nix develop .#perf --no-write-lock-file -c bash tooling/gigagas-bench/perf/run.sh
```

Omit SAMPLE to skip CPU sampling. The separate cpu-profile build adds frame
pointers while retaining workspace target and curve25519 flags. It uses pprof
at 499 Hz during measured parallel imports, including FCU, final drain and
checkpoint. It excludes corpus generation, warmup, post-run verification and
the execution-only pass. To reduce signal-handler reentrancy risk, samples in
libc, libgcc, libpthread and the vDSO are excluded. The SVG, folded stacks and
leaf counts describe sampled user CPU, so blocked I/O time is absent. Keep CPU
samples out of throughput figures. Use a new output directory for each run.

The default is 100 measured Amsterdam blocks, five warmups, 1024 signed transactions
per block, 16 Rayon threads, seed 2026, mixed-defi, 25% contention and warm senders.
Set BLOCKS, TXS, THREADS or WORKLOAD to vary the run. For precompile timing choose
`WORKLOAD=sha256` (416 distinct-input bytes per call to address 2). This opt-in case
is separate from the original `all` suite. Mixed-defi has no precompile traffic.
Both storage enum names EthrexDbHybrid and EthrexDbPureRust open the same pure
backend on this branch. The runner requires EthrexDB and rejects RocksDB dependencies.

## Reading results

- Throughput uses ordinary imports with asynchronous persistence. Execution-only runs
  against a separately advanced store. Import combines the same block's pipeline and
  fork choice. Durable Mgas/s adds the final worker drain and checkpoint to the denominator.
  There is no fabricated per-block share of the final checkpoint.
- The optional Cargo feature `bench-profile` instruments one serial stream of imports
  in an isolated process. It forces an idle barrier after each measured fork choice
  to attribute the worker's most recent completion. This changes overlap. Use
  `import_drained` for those percentiles and the ordinary build for throughput.
- VM wall time uses the pipeline's VM bounds (execution window fallback). Read and
  precompile times sum worker durations at StoreVmDatabase account, slot and code calls
  and the LEVM precompile dispatcher. Reads include cache hits and locks, exclude trie
  internals, and may exceed wall time. Trie lifetime includes waiting for updates.
  Trie drain is only the portion after execution. Store enqueue, worker time and
  residual wait overlap. Absent worker samples are excluded and counts are reported.
  No phase times should be summed to reconstruct a block.
- `python3 tooling/gigagas-bench/perf/report.py run1.json run2.json` pools repeats,
  checks hardware, settings, gas, state and receipt roots, and uses nearest-rank
  percentiles and total gas divided by total time. For A/B, alternate binaries in
  one exclusive allocation. Summarize each arm separately and run the command over
  both sets to verify matching inputs and outputs. Add `--per-run` to see each
  process's percentiles for pipeline, fork choice and their per-block sum. For
  Amsterdam only, use `--compare-sequential` to cross-check BAL and sequential execution.
- The default build uses the system allocator and the stable dispatcher. Add
  `--features ethrexdb,jemalloc,nightly-tco` for the allocator and dispatcher of the default
  node. The node also exports its own jemalloc tuning (`MALLOC_CONF_STR` in
  `cmd/ethrex/ethrex.rs`). On Linux, run with
  `MALLOC_CONF=background_thread:true,dirty_decay_ms:30000,muzzy_decay_ms:30000,metadata_thp:auto,thp:always`
  to match it before attributing a small difference to production.
- The Criterion build_block benchmark measures payload construction. The import-bench
  workflow needs a synchronized database and matching chain.rlp. LEVM contract
  microbenchmarks and node pprof target different boundaries. None is interchangeable
  with Mainnet engine_newPayload.

## External reference, independent of the local run

With Node 24+, curl and GNU coreutils, run the pinned ethPandaOps Labs model over
complete UTC days. The script verifies the GitHub source hashes before evaluating
its pure TypeScript functions and retains the raw daily fits.

```sh
LAB_RESULTS=$(mktemp -d) bash tooling/gigagas-bench/perf/opcodes.sh 2026-12-{19..25}
```

The CSV covers all 32 [upstream opcode groups](https://github.com/ethpandaops/lab/blob/4e91417e3464d4076d142260738878bcf995bddb/src/pages/ethereum/execution/performance/utils/opcode-costs.ts).
These are fitted costs, with 5th–95th percentile intervals from resampling days.
The last column weights each median difference by the model's average gas share
and gas per operation for a hypothetical 30 Mgas block. It helps rank investigation
targets. Correlated operations, mixed versions and fixed overhead limit causal inference.

For endpoint latency, pass saved pages from the Mainnet int_engine_new_payload API
(see docs/live_metrics.md) to `python3 tooling/gigagas-bench/perf/labs.py page*.json`.
It matches VALID payloads by tier, slot and block hash and collapses duplicate timings
with a median. The API reports elapsed milliseconds, including Engine API overhead.

## Pre-Amsterdam execution

Use an explicit Osaka workload. For example, inside the perf shell on an
exclusive worker with an empty results directory, run

```sh
WORKLOAD=osaka-mixed BLOCKS=60 TXS=1024 THREADS=16 SAMPLE=1 bash tooling/gigagas-bench/perf/run.sh
```

The harness retains the Osaka fork schedule through the end of each run. It
rejects a generated BAL or header commitment and passes no BAL to the importer.
The execution-only pass uses sequential LEVM. Before opening each subsequent
parent view, it waits for the persistence worker to acknowledge the previous
advance. The wait is outside the timer. The hardware metadata marks this as
`exec_persistence_isolated`, so `report.py` rejects mixing older runs with these.
This barrier covers only the block-data worker. Flat-cache and checkpoint workers
may still overlap. The default checkpoint lag is 128 blocks, subject to the backend
rollback window and capacity pressure. A periodic FCU spike alone does not identify
a durable checkpoint. Osaka rejects `--compare-sequential` because both passes
would use the same execution path.

Execution-only omits the cross-block flat cache. Advancing the store by importing
each block outside the timer can populate the slot digest table for the next block.
This favors fixed keys. Always give full import results alongside execution-only.
Full import uses the standard pre-Amsterdam pipeline, including parallel warming. Use separate runs for
profiling and throughput. Each probe includes system operations and real
signed transactions. The workload names describe synthetic blocks.

| Workload | Transaction body | Suggested transactions per block |
|---|---|---:|
| `osaka-mixed` | ETH, ERC-20 and contended AMM swaps | 1024 |
| `osaka-cold` | 16 distinct SSTORE keys per sender, updated each block | 256 |
| `osaka-churn` | Eight new keys per sender and deletion of the previous eight | 128 |
| `osaka-dirty` | 128 SSTOREs to one key, ending at 128 with no net change after warmup | 512 |
| `osaka-jump-static` | 10,000 countdown iterations with PUSH1 + JUMPI | 512 |
| `osaka-jump-computed` | Same loop with a destination computed by ADD | 512 |
| `osaka-calls` | 32 CALL and 32 CALLCODE operations into STOP | 512 |
| `osaka-delegate-once` | One delegated CALL per transaction, distinct authority and code hash per index, checked return word | 512 |
| `osaka-delegated` | Same 64 calls via a preinstalled EIP-7702 delegation to STOP | 512 |
| `osaka-nested` | Eight calls into a mapping increment, four reverting after SSTORE | 512 |

Use five warmups to measure updates to existing keys. The churn probe uses
a fresh block-number namespace each time, so only its deletion keys repeat. EIP-2929 cold means
first access within a transaction. The value may already reside in memory.
Keep the default account count to avoid reusing senders in a block. Compare
matching workloads across builds with `report.py`. Opcode workload Mgas/s
depends on gas pricing and cannot be compared across rows as a speed ratio.

The in-memory generator supplies expected roots independently of the EthrexDB
digest table. Import checks the computed state root and gas against the header.
Reading the header after the drain checks persistence only. The harness recomputes
receipts roots and bloom from stored receipts and independently from execution-only
receipts. Both paths share LEVM. A/B equality does not replace spec tests.

For a large working set use `osaka-cold` with 1,280 transactions and at least
2,560 accounts (20,480 distinct keys). Keep the account count identical across arms.
