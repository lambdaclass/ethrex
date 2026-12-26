# Sharing Merkle work across signed continuations

On eight blocks with a shared prefix, reusing its Merkle overlay reduced median batch time by **37.03%** relative to applying all edits afresh for each candidate. Both strategies execute the common LEVM prefix only once. Computing a root only for the winner was usually faster still.

## Results

Three processes each measured 24 rounds per block on one logical CPU of a Ryzen 9 9950X, Linux, Rust 1.99.1 release. Each row below compares batch p50 times. A negative delta means the first policy took less time.

| Policies | Median paired delta | Change in summed times | Faster in all three runs |
|---|---:|---:|---:|
| Hybrid vs merged | −37.03% | −34.15% | 8 of 8 blocks |
| Native vs merged | −35.12% | −33.41% | 8 of 8 |
| Native vs hybrid | +1.29% | +0.83% | 0 of 8 |
| Hybrid vs deferred | +3.76% | +3.28% | 0 of 8 |

For example, block 25087407 has 668 shared transactions and nine candidates. Median batch times were 43.234 ms merged, 25.945 ms hybrid, 26.309 ms native and 26.259 ms deferred. Across blocks hybrid beat deferred on one of eight by median paired ratio. In the two zero-prefix controls merged and hybrid do the same work, with a median difference of 0.24%. Native took 16.57% longer than merged in those controls.

Take the median of the three paired p50 ratios per block and then the median across blocks. For the summed column, sum each arm's p50s over the eight blocks per run, divide the sums, then take the median across runs. The three processes repeat the same ten fixtures. Small differences need more data.

## What each policy does

| Policy | Suffix reads | Root work |
|---|---|---|
| Merged | LEVM memory checkpoint | Combine prefix and suffix edits and apply to the parent for every candidate |
| Hybrid | LEVM memory checkpoint | Compute one prefix root, then apply each suffix to its private fork |
| Native | ethrexdb prefix snapshot for accounts and slots | Same incremental roots as hybrid |
| Deferred | LEVM memory checkpoint | Score every candidate, apply combined edits only for the highest beneficiary balance, keep earliest tie |

The ten canonical fixtures contain 2,167 signed transactions. Use all but the last eight transactions as the shared prefix, or an empty prefix on smaller blocks. Each nonempty continuation of the final window is a candidate. Where possible add one full-length alternative by swapping adjacent successful 21,000-gas transactions from distinct senders and rechecking receipts. This gives 68 candidates with shared prefixes and seven without, including four reordered alternatives overall.

## Correctness and timing boundaries

1. Verify the canonical block separately. Replay each whole alternative uninterrupted in LEVM. Collect the parent account and slot reads after block-start operations, including known absences. Build a separate in-memory Format v6 database over that working set. Its reader rejects unknown accounts and slots. Code and header lookups still use the witness plus newly deployed prefix code.
2. Check the projected parent and candidate roots with independent Ethrex trie rebuilds. Check receipt status, gas and logs in untimed runs. Every timed result must match gas, beneficiary balance, winning index and the roots requested by its policy. Verify that the database head and published overlay count stayed unchanged.
3. Time prefix execution, checkpoint creation, suffix executions, scoring and root work together. Rotate the four policies across positions and predecessor pairs. Exclude fixture loading, transaction preparation, building the projection, reference runs and result validation. The CSV contains per-block batch p50 and p95 in nanoseconds and zero-based winner indices.

**These projected roots cannot be used as mainnet payload roots.** The partial trie omits unrelated state. This warm, in-memory experiment excludes full-database I/O, checkpoint contention, order arrival, post-block operations, payment construction, delivery and relay validation. Gross beneficiary balance is a test score. This benchmark cannot establish an advantage over rbuilder or predict bid revenue.

The next experiment should compare keeping one eligible fallback plus a challenger with both eager and deferred finalization on complete state under timed replacements and cancellations. See the [roadmap](../../ROADMAP.md).

## Reproduce

From the repository root with Git access to the pinned [ethrexdb branch](https://github.com/lambdaclass/ethrexdb/pull/1), Linux taskset and Python 3.10 or newer, select an available logical CPU. The example writes fresh results to a temporary directory.

```sh
set -eu
sh fixtures/fetch.sh
cargo build --release --locked --manifest-path integration/Cargo.toml --bin replay-db
out=$(mktemp -d)
cp results/branches/summarize.py "$out"
for i in 1 2 3; do
  taskset -c 4 "${CARGO_TARGET_DIR:-integration/target}/release/replay-db" candidates 24 \
    25087668 25087647 25087308 25087554 25087407 \
    25087416 25087563 25087666 25087667 25100902 > "$out/run$i.csv"
done
python3 "$out/summarize.py"
```

Run `python3 results/branches/summarize.py` to reproduce the table from [run 1](run1.csv), [run 2](run2.csv) and [run 3](run3.csv).
