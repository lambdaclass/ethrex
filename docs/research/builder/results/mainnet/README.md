# Mainnet replay and simulation cache comparison

The length index reduced median lookup time in all 30 warm partial-hit cases. The median speedup across cases was **4.39× for lookup alone**. Using the same LEVM executor behind each lookup, median elapsed time for lookup plus suffix execution fell **3.72%**. The execution comparison is the better estimate of what this optimization buys for these workloads.

## What ran

The five [Ethrex replay fixtures](https://github.com/lambdaclass/ethrex/tree/aff30915be23fee314a3f3f86116e75c96095f68/tooling/zkevm_bench/fixtures/blocks) contain 1,067 signed mainnet transactions. The input files are pinned by [SHA-256](../../../../../tooling/lab/builder/fixtures/SHA256SUMS). The chain configuration is the config object from the same revision's [mainnet genesis](https://github.com/lambdaclass/ethrex/blob/aff30915be23fee314a3f3f86116e75c96095f68/cmd/ethrex/networks/mainnet/genesis.json).

| Block | Transactions | Gas used |
|---:|---:|---:|
| 25,087,668 | 4 | 535,994 |
| 25,087,647 | 38 | 4,464,880 |
| 25,087,308 | 123 | 7,824,004 |
| 25,087,554 | 226 | 23,773,174 |
| 25,087,407 | 676 | 56,010,164 |

1. Replay each complete block with Ethrex. Verify the parent state, header and body, gas, receipt root, bloom, requests and final state root against the fixture. This checks fixture consistency. It assumes the pinned headers are canonical.
2. Rebuild the parent from the witness, apply the pre-block system calls once and share that input between engines. For block 25,087,554 REVM also needs a 23-byte EIP-7702 delegation designator. We supply the byte sequence from block 25,087,407, check its Keccak hash, and make it available by hash only. No balances, accounts or slots are imported from the other block.
3. Prepare separate checkpoints halfway through each block and, for blocks over 16 transactions, eight transactions before the end. For each checkpoint resume the next 1, 4, 8 and all remaining transactions, capped at block end and deduplicated. Each benchmark instance has exactly one cached prefix. Queries contain the complete ordered list of transaction hashes up to the selected end.
4. Before timing, check transaction success, gas and logs against the verified receipts for both prefixes and suffixes. Compare suffix gas and the final beneficiary balance between engines. Check those two outputs on every timed iteration. Only the complete canonical LEVM replay computes and validates the final state root.

## Timing

All three arms include prefix lookup, a fresh child execution context, suffix execution, beneficiary balance read and child teardown. Parent loading, sender recovery, bytecode preparation, prefix construction, receipt verification and payload finalization are outside the timed loop. The cache-only columns time separate calls. Columns without a percentile suffix give p50. Times are nanoseconds.

| CSV column | Operation |
|---|---|
| `index_ns` | Lookup in a map grouped by stored prefix lengths. Probe longest eligible lengths first using borrowed order slices. |
| `rb_cache_ns` | Lookup through the [pinned rbuilder SharedSimulationCache](../../../../../tooling/lab/builder/vendor/rbuilder/README.md), including its lock, counters and key allocation. It tests successively shorter keys. |
| `index_levm_ns` | Length index and LEVM using an immutable shared account cache. |
| `rb_cache_levm_ns` | Same LEVM checkpoint selected using the length returned by rbuilder's cache. This isolates the choice of lookup method. |
| `rb_cache_revm_ns` | Upstream cache returning a real REVM 38 BundleState, resumed through this project's read-through adapter and REVM executor. |

The shared LEVM checkpoint retains read accounts as well as changes. REVM's bundle represents changes and falls back to the witness. Different miss costs, VM implementations and adapters all affect the cross-engine result. The custom index is immutable during lookup and omits rbuilder's concurrent write support and statistics. This comparison measures the combined cost of those choices.

## Results

AMD Ryzen 9 9950X, Linux, one logical CPU pinned with taskset, release profile, Rust 1.99.1. No exclusive CPU guarantee. Each of [run 1](run1.csv), [run 2](run2.csv) and [run 3](run3.csv) has 24 rounds per case, rotating through all six arm orders four times. For each case take the median of the three ratios of p50 times. Weight each of the 30 cases equally and take the median percentage change. Cases share transactions, so the counts are descriptive and cannot be treated as independent trials.

| Ethrex length index compared with | Cases faster | Faster in all three runs | Median time change |
|---|---:|---:|---:|
| rbuilder lookup only | 30/30 | 30/30 | −77.21% |
| rbuilder lookup with the same LEVM | 28/30 | 26/30 | −3.72% |
| rbuilder lookup with REVM | 22/30 | 22/30 | −10.72% |

Examples using the median p50 across runs, in microseconds.

| Block | Prefix | Suffix | Index + LEVM | rbuilder cache + LEVM | rbuilder cache + REVM |
|---:|---:|---:|---:|---:|---:|
| 25,087,647 | 19 | 8 | 24.77 | 25.42 | **10.47** |
| 25,087,407 | 668 | 8 | **34.26** | 54.87 | 41.78 |
| 25,087,407 | 338 | 338 | **4,478.65** | 5,159.34 | 5,047.96 |

## More cached lengths and misses

The lookup-only control uses 1, 8, 64 or 256 different prefix lengths spread across the first 338 transactions of block 25,087,407. The two caches carry the same empty bundle payloads and a marker checked on each hit. Each query is timed 100 times with alternating order. The miss swaps the first two hashes in the full query, without executing that changed order. See [scale 1](scale1.csv), [scale 2](scale2.csv) and [scale 3](scale3.csv).

| 256 cached lengths | Index p50 (µs) | rbuilder cache p50 (µs) |
|---|---:|---:|
| Exact hit | 1.473 | 1.523 |
| Four transactions past the longest stored prefix | 1.462 | 6.602 |
| 338 transactions past the longest stored prefix | 1.463 | 641.704 |
| Complete miss | 160.338 | 851.435 |

Long gaps favor the index because it skips lengths missing from the cache. Misses still scale with how many lengths are populated. These stress cases deliberately use long sequences. A real conflict group may be much shorter.

## Reproduce

These measurements use the length index at [c847d1f](https://github.com/lambdaclass/ethrex-builder/commit/c847d1fe5e5f809673688bc5d8530a9bbc0f5606). Check out that revision for this experiment. See [the follow-up](../radix/README.md) for the compressed prefix tree.

From the repository root, with Linux logical CPU 4 available, run the following. Adjust the CPU number for other machines. The fixture script requires curl and sha256sum.

```sh
sh fixtures/fetch.sh
cargo test --release --locked --features replay
cargo build --release --locked --features replay --bin replay
mkdir -p reproduction
for i in 1 2 3; do
  taskset -c 4 target/release/replay 24 > "reproduction/run$i.csv"
  taskset -c 4 target/release/replay cache-scale > "reproduction/scale$i.csv"
done
cp results/mainnet/summarize.py reproduction/
python3 reproduction/summarize.py
```

The replay uses public canonical transactions in their original order. It excludes competing private bundles, arrival times, conflict search, bidding, block delivery and network delay. It establishes no live auction or builder revenue advantage. The next comparison needs the [paired timed order protocol](../../BENCHMARKS.md) and the full builder.
