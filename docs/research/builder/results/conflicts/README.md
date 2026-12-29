# Landed MEV-Share replay and conflict search

Run conflict search early when the budget allows it. In five reconstructed order sets it found more beneficiary value by 100 ms than the existing parallel policy in both rounds. All four policies missed 10 ms on every set. The next experiment should reduce time to the first valid paying candidate and test held-out, timestamped order flow.

The historical and reconstructed inputs serve different purposes. Only the first experiment can identify a real landed backrun. Only the second compares strategies. Neither measures a relay win or a proposer bid. This experiment has no rbuilder arm.

## Landed sequences

[Flashbots MEV-Share records](https://flashbots-data.s3.us-east-2.amazonaws.com/protect/mevshare/2026-03/2026-03-24.csv) link user transactions, backruns and refunds. We used the first five rows in file order. The importer pins the archive checksum, requires all three hashes to appear consecutively in the specified block and downloads the block, receipts and prestate traces. The [output](landed.jsonl) contains only public identifiers and replay measurements.

| Block | Zero-based indices | Gas used across all three | Observed outcome |
| --- | --- | ---: | --- |
| 24730572 | 272–274 | 223,095 | All succeeded |
| 24730568 | 44–46 | 852,230 | User reverted, backrun and refund succeeded |
| 24730536 | 3–5 | 2,072,975 | All succeeded |
| 24730527 | 49–51 | 469,028 | All succeeded |
| 24730366 | 1512–1514 | 689,840 | All succeeded |

Ethrex recomputed each header hash, transaction root, withdrawals root, receipts root and logs bloom. LEVM recovered the three senders and executed the signed transactions in sequence. Gas, status and logs matched for all 15. Reversing the declared order, changing a receipt status, changing a signed transaction, removing the user account or changing the header caused rejection in local checks.

The RPC provides unauthenticated prestates. The adapter retains the earliest observation for each account and storage key and preserves VM writes between transactions. It rejects missing account, slot, code and ancestor reads. It cannot prove historical state, reproduce an arbitrary prefix, or supply a post-state root. A refund is a separate observed transaction. Its presence does not establish the original bundle's payment or revert policy. The CSV supplies no rejected alternatives or submission times.

## Search on reconstructed orders

We scanned 2,167 transactions in ten witness-backed mainnet blocks. For each successful transaction emitting at least two recognized swap events, we picked the most recent previous slot writer that also emitted a swap for a matching pool. Pool identity uses the emitting address for V2/V3-style logs and includes the pool ID for V4-style logs. The detector uses event signatures and storage access, so coincidences are possible. It found 24 pairs. We provided earlier transactions from their senders as separate nonce prerequisites. Everything arrives at time zero. All orders reject reverts.

Each pair A, B produced three cases. We also combined the standalone-first cases within each block, deduplicated identical orders and kept the five sets with more than five orders. The cases overlap. Do not sum their values or treat them as independent slots. The detector uses canonical execution only to construct test inputs. The search receives signed transaction hashes and order metadata.

[Offline results](offline.jsonl) include plan indices, event revisions, payload digests and signed beneficiary deltas. Each policy's final plan goes through fresh authenticated payload construction, RLP validation and REVM receipt and balance checks. A missing witness path can make an attempted order unavailable. Seven cases produced only empty plans.

| Case | Sets | Higher than both tip and arrival | Higher than all three greedy policies | Lower than best greedy |
| --- | ---: | ---: | ---: | ---: |
| A then atomic [A, B] | 24 | 14 | 3 | 0 |
| Atomic [A, B] then A | 24 | 0 | 0 | 0 |
| Separate A and B | 24 | 1 | 1 | 0 |
| Combined within block | 5 | 5 | 4 | 0 |

The third greedy policy breaks equal maximum-tip ties by preferring longer bundles. That cheap change erased 11 of 15 improvements on individual pairs. In block 25087668 the tie-break alone defers the bundle behind an unmet sender nonce, then consumes its shared transaction before retry. Trying the alternative after the prerequisite gained 0.036276857817446196 ETH in this constructed case. In 25087554 the singletons alone allowed a different ordering that gained 36,227,587,576,435 wei.

The conflict policy simulates whole orders against the parent to group shared senders and storage read/write or write/write overlaps. Probes can miss account effects and state-dependent accesses. Every append re-executes against its selected prefix. A failed or disallowed transaction discards the whole tentative order. Up to five active orders, the search explores all executable subsets and permutations including empty, subject to witness availability. Above five, it considers up to 256 orders, visits connected components in first-seen order and searches windows of five with a total limit of 2,048 attempted appends after probing. This is a heuristic. The output's bounded flag identifies these larger cases. The offline cutoff controls input visibility only.

## Deadline experiment

[Raw rows](deadlines.csv) cover five combined sets of 6–12 orders, two rounds in opposite policy orders, on an AMD Ryzen 9 9950X. This is a local pilot with no CPU isolation. Timing starts after witness loading and verifier preparation. It includes search, candidate verification and Engine request serialization. It excludes network delivery, sidecars, proposer payment and relay acceptance. The timer measures when a verified result was ready. An in-progress operation can finish past a deadline and receives no credit at that deadline. Every policy constructs an empty fallback concurrently and retains only eligible revisions.

| Command | Candidate order | 50 ms mean mETH | 100 ms mean mETH |
| --- | --- | ---: | ---: |
| parallel | Tip, arrival | 1.5055 | 1.6612 |
| longer | Longer tie-break, tip, arrival | 1.9693 | 2.3193 |
| conflict-late | Longer tie-break, tip, arrival, conflict | 1.9693 | 2.3210 |
| conflict | Conflict, longer tie-break, tip, arrival | 2.6833 | 4.1653 |

Means use the fee recipient's execution balance change before withdrawals, with misses scored as zero. Each policy missed 10/10 at 5 and 10 ms, 4/10 at 20 ms, 2/10 at 50 ms and 0/10 at 100 ms. The conflict-first policy had one positive result at 20 ms. The other five completed results were empty. At 100 ms it beat parallel on 10/10 runs, beat longer on 8/10 and tied on two. No finalized candidate failed validation. The small, deliberately overlapping workload favors search. We chose the tie-break and schedule after inspecting the same cases.

## Reproduce

The historical importer requires a public RPC supporting block receipts and the prestate tracer. It uses the pinned March CSV and stores raw responses in a temporary directory. The rest can run offline after fetching the signed fixtures and dependencies.

```sh
set -eu
cargo build --locked --release --features replay --bin replay
bin="${CARGO_TARGET_DIR:-target}/release/replay"
out=$(mktemp -d)
for i in 0 1 2 3 4; do
    python3 tools/mevshare.py --row "$i" "$out/$i.json"
    "$bin" landed "$out/$i.json"
done > "$out/landed.jsonl"
cmp results/conflicts/landed.jsonl "$out/landed.jsonl"

sh fixtures/fetch.sh
for file in fixtures/*.json.gz; do
    name=${file##*/}
    "$bin" interactions "${name%%.*}"
done > "$out/interactions.jsonl"
python3 tools/conflicts.py "$out/interactions.jsonl" "$out/cases"
python3 tools/compare_conflicts.py "$bin" "$out/cases" > "$out/offline.jsonl"
cmp results/conflicts/offline.jsonl "$out/offline.jsonl"
sh tools/timed_conflicts.sh "$bin" "$out/cases" > "$out/deadlines.csv"
```

Use `replay orders compare TRACE.json [visible_us]` for one offline comparison. The default visibility cutoff is 100,000 microseconds. Timed modes accept an optional output file for the best eligible Engine request at 100 ms.
