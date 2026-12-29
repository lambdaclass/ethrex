# Synthetic prefix reuse on a single CPU

These measurements cover the execution and scoring of a fixed set of alternatives on an AMD Ryzen 9 9950X, Linux, Rust 1.99.1, release build. To reproduce on a machine where logical CPU 4 is available, run from the project root.

```sh
cargo build --release --locked
for run in 1 2 3; do
  taskset -c 4 target/release/ethrex-builder > "run${run}.csv"
done
```

The table shows the median of three per-run medians for each time column. The speedup range uses the individual rounds of the executable in [run 1](run1.csv), [run 2](run2.csv) and [run 3](run3.csv). Each invocation measures 40 pairs per case with alternating execution order. The CPU was pinned, with no isolation guarantee.

| Prefix | Candidates | Suffix | Full replay p50 (µs) | Shared p50 (µs) | Speedup range |
|---:|---:|---:|---:|---:|---:|
| 0 | 16 | 4 | 71.12 | 71.04 | 1.00× |
| 64 | 1 | 4 | 87.41 | 108.97 | 0.80–0.81× |
| 8 | 16 | 4 | 194.93 | 87.85 | 2.20–2.23× |
| 64 | 16 | 4 | 1071.42 | 173.64 | 6.17–6.27× |
| 128 | 32 | 8 | 4207.48 | 431.79 | 9.68–9.82× |

## Interpretation

One sender calls a counter contract that reads, updates, logs and returns a storage word. The prefix cycles over 32 slots. Alternatives start at the same nonce with different increments and priority fees. Both paths know the boundary in advance and evaluate all candidates in the same order. A 64-transaction prefix with 16 four-transaction alternatives takes 1,088 transaction executions with full replay and 128 with sharing. For a single alternative the extra checkpoint costs time without avoiding any execution.

The clock includes prefix execution, checkpoint construction, all suffixes, scoring by gross beneficiary balance and freezing the winner. The fixture beneficiary starts at zero and receives only transaction tips. Equal scores retain the earliest candidate. Before timing, every candidate is checked against uninterrupted execution for matching gas, reports and rebuilt state roots. After each pair both winners are checked against a reference outside the timing window.

Both paths use the same LEVM and state adapter. They can share implementation errors. This benchmark excludes real order arrivals, signature recovery, locating shared prefixes, disk I/O, full block finalization, independent consensus validation and relay latency. It does not measure affordable proposer payments, live auction wins or relative performance against rbuilder, which already has a [simulation prefix cache](https://github.com/flashbots/rbuilder/blob/develop/crates/rbuilder/src/building/builders/parallel_builder/simulation_cache.rs).
