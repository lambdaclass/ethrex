# Warm replay with a compressed prefix tree

The optimized builder reduced median time for checkpoint lookup plus suffix execution by **40.32%** against a fresh run of [our previous version](https://github.com/lambdaclass/ethrex-builder/commit/c847d1fe5e5f809673688bc5d8530a9bbc0f5606). In block 25,087,647, replaying eight transactions after transaction 19 took 5.65 µs, down from 25.07 µs. The pinned rbuilder cache with our REVM adapter took 7.46 µs in that case.

These are repeated, warm continuations in canonical transaction order. Faster replay can leave time for more candidate evaluations. Whether that improves proposer payments requires [timestamped order flow, competing candidates and a payload deadline](../../BENCHMARKS.md).

## How much each change helped

| Original five blocks, 30 cases | Cases faster | Faster in every run | Median time change |
|---|---:|---:|---:|
| All changes vs previous | 30 | 29 | −40.32% |
| New index and LEVM changes, parent cache disabled, vs previous | 29 | 29 | −28.60% |
| All changes vs same code with parent cache disabled | 30 | 29 | −17.42% |
| New vs previous index, lookup alone | 28 | 27 | −74.97% |

The percentages use different denominators and cannot be added.

* The [index](../../../../../tooling/lab/builder/src/bin/ethrex-builder/index.rs) stores shared runs of order IDs once. A lookup compares the full IDs along one path, returning the deepest checkpoint before a mismatch. Only diverging orders split an edge. The tree is single-writer and scoped to one fixed parent and environment. Its lookup omits the upstream cache's locking and statistics.
* The [LEVM loop](../../../../../tooling/lab/builder/src/bin/ethrex-builder/branch.rs) reuses scratch buffers across transactions and candidate attempts. Each attempt starts with private state. [Transaction environments](../../../../../tooling/lab/builder/src/bin/ethrex-builder/prepared.rs) are prepared outside the timer, as REVM transaction inputs already were. The prepared path is limited to these L1 Osaka-family fixtures.
* Both engines share [read-through caches](../../../../../tooling/lab/builder/src/bin/ethrex-builder/parent.rs) for the same immutable post-system-call witness. They admit successful reads, including absence, up to 16,384 accounts and 65,536 storage slots per block. Prefix and child writes remain separate. The cap is on entries. This experiment did not measure peak memory or cold first-touch latency.

## Comparing the execution paths

The control uses the [pinned Flashbots cache](../../../../../tooling/lab/builder/vendor/rbuilder/README.md). One arm uses its matched prefix length and our LEVM checkpoint. Another resumes its REVM bundle through our adapter. The latter combines differences in lookup, engine, state representation and executor lifecycle. It does not run the full rbuilder search, bidding or relay pipeline.

| Optimized index + LEVM compared with | Cases faster | Faster in every run | Median time change | Change in sum of case p50s |
|---|---:|---:|---:|---:|
| Original set, rbuilder cache + LEVM | 29/30 | 27/30 | −11.27% | −9.77% |
| Original set, rbuilder cache + REVM | 30/30 | 30/30 | −39.27% | −27.56% |
| Additional set, rbuilder cache + LEVM | 30/30 | 26/30 | −14.92% | −0.87% |
| Additional set, rbuilder cache + REVM | 30/30 | 30/30 | −36.61% | −27.66% |

The original builder won 22 of the original 30 cases against the REVM arm in this rerun. The extra five blocks were added after tuning. On these heavier blocks the median sum of the 30 p50s was 66.91 ms for the new path, 67.50 ms for the upstream lookup with LEVM and 92.76 ms with REVM. That small same-engine difference is a reason to profile execution before further index tuning. The sums are descriptive and are not block latencies.

### Lookup stress test

For 256 nested checkpoints on block 25,087,407, the median of three lookup p50s in nanoseconds was as follows.

| Query | Previous | New | rbuilder cache |
|---|---:|---:|---:|
| Exact 338-order hit | 1,463 | 211 | 1,533 |
| Four orders past the prefix | 1,463 | 210 | 6,622 |
| 338 orders past the prefix | 1,472 | 240 | 641,555 |
| First order differs | 159,947 | 20 | 860,633 |

The last query swaps the first two IDs. The new lookup exits at the root, near the timer floor. These are deliberately long, nested paths with empty bundle payloads. The execution tests use one cached prefix per case. Neither benchmark captures realistic branch frequencies or concurrent updates.

## Validation and timing

The [original five blocks](../mainnet/README.md) contain 1,067 transactions. Blocks 25,087,416, 25,087,563, 25,087,666, 25,087,667 and 25,100,902 add 1,100. All ten [pinned witnesses](../../../../../tooling/lab/builder/fixtures/SHA256SUMS) undergo complete canonical Ethrex replay, including receipts, gas, requests and state-root verification. We then start a fresh parent, apply pre-block system calls once and check prefix and suffix success, gas and logs against the canonical receipts. Every timed attempt must match suffix gas and final beneficiary balance. Only full canonical replay verifies the final state root.

The minimal LEVM witnesses omit some bytecode REVM looks up. The [supplement](../../../../../tooling/lab/builder/fixtures/code-preimages.txt) records block, Keccak hash and bytecode. The first three preimages come from fixture 25,087,407, the fourth from public Ethereum RPC `eth_getCode` for `0x4d2fb5f8ec243fde4df1a9678b82238570c7e0e4` at latest, and the last from 25,087,554. Each must hash to the specified digest before insertion into the content-addressed code table. The historical account selects the code by hash. No account or storage values are imported. Reproduction requires no RPC.

The [original method and CSV columns](../mainnet/README.md) apply with the index and execution changes above. Each process ran on logical CPU 4 of a Ryzen 9 9950X on Linux with Rust 1.99.1 in release mode. CPU use was not exclusive. Each case cycles through all six arm orders four times. Each lookup stress test uses 100 alternating rounds. Three independent processes per configuration ran serially in the orders listed below. Take the median of three ratios of p50 times for each case, then the median across cases. For the last column sum the case p50s in each run before taking the ratio, then take the median ratio. Cases overlap, and the counts are descriptive.

## Reproduce

Run `python3 results/radix/summarize.py` to check the saved CSVs. To repeat the measurements, build the previous revision in a separate checkout, run its fixture fetch script and set `BASE` to the absolute path to its release replay binary. Keep the checkout in place since each binary reads its own fixtures.

```sh
set -eu
sh fixtures/fetch.sh
cargo test --release --all-features --locked
cargo build --release --locked --features replay --bin replay
mkdir -p reproduction
for i in 1 2 3; do
  case $i in
    1) sequence="base run uncached held before_scale scale" ;;
    2) sequence="held uncached run base scale before_scale" ;;
    3) sequence="uncached base held run before_scale scale" ;;
  esac
  for arm in $sequence; do
    case $arm in
      base) set -- "$BASE" 24 ;;
      run) set -- target/release/replay 24 ;;
      uncached) set -- target/release/replay --uncached-parent 24 ;;
      held) set -- target/release/replay 24 25087416 25087563 25087666 25087667 25100902 ;;
      before_scale) set -- "$BASE" cache-scale ;;
      scale) set -- target/release/replay cache-scale ;;
    esac
    taskset -c 4 "$@" > "reproduction/$arm$i.csv"
  done
done
cp results/radix/summarize.py reproduction/
python3 reproduction/summarize.py
```
