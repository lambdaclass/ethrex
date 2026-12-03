# RPC load tests

`tooling/rpc_bench` is a standalone Rust tool, `ethrex-rpc-bench`, that measures how ethrex serves **read-side JSON-RPC and WebSocket traffic** under load, and whether that load slows down block import. Use it to benchmark one build, or to compare a candidate build against a baseline on the same machine.

> This is distinct from the [load tests](./load-tests.md) under `tooling/load_test`, which exercise the **write path** (submitting transactions, measuring gas/s). Use those for execution throughput; use this page for RPC serving performance.

## Overview

```text
 synced node ──harvest──▶ workload/            (validated requests, one file per target)
                              │
                 ┌────────────┼──────────────┐
                 ▼            ▼              ▼
              bench        bench          ws-bench
           --mode sweep  --mode mix     (subscriptions)
                 │            │              │
                 └─────▶ report.json ◀───────┘
                              │
                 compare base.json candidate.json ──▶ Markdown / JSON table
```

| Subcommand | What it does |
|---|---|
| `harvest` | Samples real chain data from a synced node and keeps only requests the node answers with a usable result. |
| `bench` | Replays the workload **open-loop** over HTTP/1.1, HTTP/2 (cleartext) or a Unix socket, as a per-target rate sweep or a weighted production mix, while watching the node's Engine API latency. |
| `ws-bench` | Measures `newHeads` / `newPendingTransactions` fan-out across many WebSocket subscribers, and head-of-line blocking when slow calls share a subscribed connection. |
| `compare` | Puts two reports side by side with percentage deltas. |

The tool is its own Cargo workspace with its own `Cargo.lock`; it shares no code with the node and talks to it only over the wire.

## Build

```bash
cargo build --release --manifest-path tooling/rpc_bench/Cargo.toml
# binary: tooling/rpc_bench/target/release/ethrex-rpc-bench
```

## Running a benchmark

Start the node with the namespaces and transports you want to measure; tracing needs `debug`, subscriptions need WebSockets, and the interference monitor needs metrics:

```bash
ethrex --network mainnet ... \
  --http.api eth,net,web3,debug \
  --ws.enabled --ws.addr 127.0.0.1 --ws.port 8546 \
  --metrics --metrics.port 3701
```

Wait until the node is synced and settled (background compaction quiet, caches warm), then:

```bash
B=tooling/rpc_bench/target/release/ethrex-rpc-bench

# 1. Harvest a validated workload (about a minute).
$B harvest --url http://127.0.0.1:8545 --out ./workload --window-blocks 20000

# 2. Sweep every target through the rates of its class (default 15 s per step).
$B bench --workload ./workload --mode sweep \
  --metrics-url http://127.0.0.1:3701/metrics --idle-window 60s \
  --report ./results/sweep.json

# 3. The builder/relay production mix at 200 and 500 requests/s.
$B bench --workload ./workload --mode mix --rate 200,500 --duration 60s \
  --metrics-url http://127.0.0.1:3701/metrics --report ./results/mix.json

# 4. WebSocket fan-out with 50 subscribers, one of them also sending slow calls.
$B ws-bench --url ws://127.0.0.1:8546 --subscribers 50 --duration 60s \
  --hol-connections 1 --hol-rate 10 --hol-workload ./workload \
  --metrics-url http://127.0.0.1:3701/metrics --report ./results/ws.json
```

Each command prints a Markdown summary and writes a JSON report. A sweep step reads like this (latencies in ms, from the intended send time):

```text
| Target | Rate | RPS | OK | RPC err | Other err | Timeout/conn | Unsent | p50 ms | p99 ms | p99.9 ms | max ms | svc p50 | svc p99 | MB/s |
| **eth_getBlockByNumber** | 500 | 500 | 7500 | 0 | 0 | 0 | 0 | 0.41 | 2.10 | 6.33 | 11.02 | 0.39 | 1.95 | 61.2 |
|   eth_getBlockByNumber:hashes | 500 | 167 | 2500 | 0 | 0 | 0 | 0 | 0.22 | 0.71 | 1.20 | 3.05 | 0.21 | 0.66 | 1.4 |
```

### Comparing two builds

Run the same commands against the baseline and the candidate, one node at a time on the same machine and datadir, then:

```bash
$B compare --base ./base/sweep.json --candidate ./cand/sweep.json --out sweep-compare.md
```

The table shows p50 / p99 / p99.9, achieved throughput, error rate and the delta of each, plus the Engine API latency of both runs side by side.

## Targets

| Class | Targets | Default sweep rates (req/s) |
|---|---|---|
| cheap | `eth_syncing`, `eth_chainId`, `eth_blockNumber`, `eth_gasPrice`, `eth_getTransactionCount`, `eth_getBalance` | 100, 1000, 5000, 10000 |
| medium | `eth_call` (token balances and supplies, pair reserves, pool prices), `eth_getTransactionReceipt`, `eth_getBlockByNumber` (hash-only, hydrated, `latest`), `eth_getBlockByHash` (hash-only, hydrated), `eth_getBlockReceipts` | 50, 500, 2000 |
| batch | `batch10`, `batch50` (balances, nonces, mixed reads) | 20, 100, 500 |
| heavy | `eth_simulateV1` (1 and 3 blocks, with and without state overrides), `eth_callBundle`, `debug_traceBlockByNumber` (`callTracer`, `prestateTracer` in diff mode), `debug_traceBlockByHash` | 5, 20, 100 |

Override rates with `--rates-cheap`, `--rates-medium`, `--rates-batch`, `--rates-heavy`, and pick targets with `--targets` or `--classes`. A target's variants share its rate equally and are reported on their own rows.

The default mix (`--mode mix`) follows the call volume of a block builder and relay: `eth_simulateV1` 18%, `eth_getTransactionCount` 16%, `eth_getBalance` 15%, `eth_callBundle` 10%, `eth_syncing` 9%, `eth_getBlockByNumber` 7%, `eth_chainId` 6%, `eth_getTransactionReceipt` 5%, `eth_blockNumber` 4%, `eth_gasPrice` 3%, `eth_getBlockByHash` 3%, `eth_call` 2.5%, `eth_getBlockReceipts` 1%, `debug_traceBlockByNumber` 0.5%. Pass `--weights mix.json` with an object such as `{"eth_call": 10, "eth_getBlockByNumber:full": 2}` to use another one; a key names a target or `target:variant`.

## Methodology

- **Real, recent, validated data.** Pruned and snap-synced nodes keep bodies and receipts only for a recent window; requests outside it return errors with HTTP 200, so a naive benchmark measures error paths. `harvest` binary-searches the oldest block with a body and samples historical reads inside that window (cap it with `--window-blocks`, and use the same value for both sides of a comparison). Addresses, tokens, pools and call shapes come from the transactions and logs of the last `--harvest-blocks` blocks. Every candidate is sent once and kept only if the node returns a non-null result without error; calls, simulations and bundles must also execute successfully.
- **Open-loop load.** Each request's send time is fixed in advance (constant spacing, or `--arrival poisson`), independently of how fast the server answers. Latency is measured from that intended time to the end of the response, so a stall delays every request scheduled during it instead of pausing the client (coordinated omission). The service time, measured from the write, is reported next to it. With HTTP/1.1 and IPC each connection carries one request at a time; requests wait in a queue when all connections are busy, and that wait counts. The scheduler's own lag is reported so an overloaded generator is visible; keep `--threads` small when the tool shares a machine with the node.
- **Semantic checks on every response.** A response counts as OK only if its top-level members hold a non-null `result` and no `error`. Nested `error` fields inside results (call traces, simulated calls) do not count as errors. HTTP 200 with an `error` member, null results, malformed bodies, HTTP errors, timeouts, connection failures and requests left unsent at the end are counted apart. Only OK responses enter the latency histograms; timeouts and unsent requests are added to the corrected histogram at the time they had waited, and such rows are marked `≥` because their upper percentiles are lower bounds.
- **Parity.** Blocks, receipts and transactions by number or hash never change, so `harvest` fingerprints their results (keys sorted, then hashed). `bench --verify-parity` compares every such response with its fingerprint and reports mismatches.
- **Head-relative targets.** `eth_callBundle` replays the first transactions of a recent block on its parent state, and tracing re-executes a block on its parent state. ethrex serves state for about the last 128 blocks, so these requests are pinned to blocks a few dozen below the head and `bench` re-pins them just before each run, at the same depths and bundle sizes (drawn from the workload seed). Two runs at different heads therefore trace different blocks of the same depth; their results are not parity-checked.
- **Engine API interference.** With `--metrics-url`, every step scrapes the node's Prometheus endpoint before and after, and reports the `engine_newPayload*` and `engine_forkchoiceUpdated*` calls it served meanwhile (count, mean, and p50/p99 interpolated within the node's histogram buckets), blocks imported, resident memory and RPC errors. `--idle-window` measures the same numbers with no load first, as a control.
- **Health gate.** A step starts only when `eth_syncing` is false and the latest block is fresh (`--max-head-age`); otherwise the tool waits up to `--health-wait` and then skips the step. A target's higher rates are skipped once a step fails more than `--max-error-rate` of its requests.
- **One node at a time, same hardware.** Compare builds on the same machine, one after the other, each synced to its own head with the same harvest parameters. Running several nodes on one box distorts every result.

### WebSocket benchmark

`ws-bench` connects `--subscribers` clients (a list runs once per count, e.g. `1,50,200`); each subscribes to `newHeads` and to `newPendingTransactions` as hashes, full transactions or both (`--pending`). It reports:

- **newHeads fan-out**: per block, the spread between the first and last subscriber to receive it, the first arrival relative to the block timestamp (which includes the block's propagation to the node and its import), and blocks a subscriber missed;
- **pending transactions**: transactions per second, the share each subscriber received, and the lag of each delivery behind the first one;
- **head-of-line interference**: the first `--hol-connections` clients also send slow calls (`--hol-targets`, by default receipts, simulations and calls from the workload) at `--hol-rate` per second on their subscribed connection. Their notifications are compared with the other clients' to show how long a slow call holds notifications back, and how many it drops.

### IPC

`bench --transport ipc --ipc /path/to/node.ipc` sends JSON-RPC over a Unix domain socket: each request is written as JSON text and each response is read back as one complete JSON value. Use it against nodes that expose an IPC endpoint.

## Output

`bench` reports hold, per step, the counters (`scheduled`, `sent`, `jsonrpc_ok`, `jsonrpc_err`, `jsonrpc_null`, `malformed`, `http_err`, `timeout_err`, `transport_err`, `unfinished`, `parity_mismatch`), achieved and OK throughput, bytes per second, corrected and service latency (`count`, `mean`, `p50`, `p90`, `p95`, `p99`, `p999`, `max`, in microseconds), scheduler lag, error samples, the pinned block range of head-relative targets, and the Engine API delta. `ws-bench` reports hold the fan-out, pending-transaction and head-of-line sections above. `compare --json` writes the comparison rows.

## References

- [Coordinated omission](https://www.scylladb.com/2021/04/22/on-coordinated-omission/) and why open-loop load generators record latency from the intended send time.
- [HdrHistogram](https://github.com/HdrHistogram/HdrHistogram_rust), used for the latency percentiles.
- [Ethereum JSON-RPC specification](https://ethereum.github.io/execution-apis/api-documentation/).
- [Prometheus histogram quantiles](https://prometheus.io/docs/practices/histograms/#quantiles), the interpolation used for Engine API percentiles.
