# Time to a paying payload

The [deadline runs](deadlines.csv) ask whether the builder has a validated payload with a positive fee recipient balance change ready by a given cutoff. A valid empty fallback and a missed deadline both score zero here. The CSV distinguishes them with a completion time or `miss`.

| Input and policy | Positive by 10 ms | Positive by 20 ms | Mean mETH at 20 ms | Mean mETH at 100 ms |
| --- | ---: | ---: | ---: | ---: |
| Public, original | 6/36 | 8/36 | 0.4021 | 5.1197 |
| Public, fork only | 9/36 | 32/36 | 3.8282 | 5.1205 |
| Public, early | 36/36 | 36/36 | 3.8785 | 5.1202 |
| Pooled, original | 0/20 | 4/20 | 0.4112 | 4.1653 |
| Pooled, fork only | 8/20 | 16/20 | 2.6833 | 4.1653 |
| Pooled, early | 18/20 | 20/20 | 2.8721 | 4.1653 |

**Read the denominators carefully.** These are four repetitions of nine public traces and five reconstructed order sets. The sets overlap in blocks. Block 25087668 has no matched public orders. Its four runs per policy are retained in the CSV and excluded from this table. Traces are filtered by eventual inclusion. The pooled inputs deliberately create conflicts. We tuned this policy on these same inputs.

We pinned each run to logical CPUs 4 and 5 on a Ryzen 9 9950X, alternating forward and reverse order. The host was shared. The timer starts with the authenticated parent, recovered senders and verifier prepared. It includes worker startup, selection, payload construction, validation, REVM checks and Engine request serialization. It excludes setup, disk output, relay delivery and signed proposer payment. Five milliseconds remains unreliable. The early policy missed the 5 ms cutoff entirely in four pooled runs and two public runs.

## What changed

The original at `c172df6` reconstructed and hashed the witness separately for building and validating every payload. In a diagnostic pass those two opens took 448 ms of 542 ms across 20 builds. The fork-only variant authenticates the parent once, shares immutable trie nodes and bytecode, and creates separate roots, storage tries and mutable bookkeeping for each build and each validation. System calls still run on both paths. The timed policy is unchanged from the original within each set, using `parallel` for public traces and `conflict` for pooled traces.

The early policy runs two workers. One builds an empty fallback, then considers the 16 highest-tip visible orders until a whole order leaves a positive balance change. With up to 16 visible orders it continues into the greedy policies while the other worker searches conflicts. With more orders the other worker runs tip and arrival search directly. This avoids spending the first few milliseconds probing a large conflict graph. Every reported result must pass fresh payload validation and still reference active revisions at the cutoff.

## Order selection against rbuilder

The separate [selection comparison](paired.jsonl) freezes the visible orders at time zero. Each builder receives the same signed orders. We compare the highest verified gross value across four Ethrex policies with the highest across three pinned Flashbots rbuilder algorithms. Runtime is excluded. This is an offline comparison across policies. It gives neither builder credit for a live bid.

| Input | Completed | Ethrex higher | Same value | rbuilder higher | Incomplete |
| --- | ---: | ---: | ---: | ---: | ---: |
| Public first sightings | 8 | 0 | 8 | 0 | 1 |
| Reconstructed pools | 4 | 1 | 3 | 0 | 1 |

The one difference was pooled block 25087416, where Ethrex found 7.4100 mETH and rbuilder found 1.9017 mETH. All three rbuilder algorithms reported five order simulation errors on this input. This case needs investigation before attributing the difference to search. On two public traces conflict search alone found less value than the greedy policies. The best-of-policy table masks that difference.

The public and pooled cases for 25087407 both requested storage paths absent from the witness during rbuilder simulation. We excluded them from scoring. Block 25087668 was skipped for the public comparison because its public trace was empty.

The [adapter](../../../../../tooling/lab/builder/tools/witness-control.rs) connects rbuilder's IPC provider to a local, read-only [witness server](../../../../../tooling/lab/builder/src/bin/ethrex-builder/orders/provider.rs). Each builder applies the block-start calls to the pre-block state. The server verifies 256 ancestor hashes against the pinned parent. Strict orders are atomic bundles, including singletons. Revert-permitted public transactions use rbuilder's mempool path. The driver uses test payout accounts, a mock root and the fixture fee recipient. Ethrex matches returned orders to complete active revisions, reconstructs the candidate without the synthetic payout and checks the reported gross amount against LEVM and REVM. These controls test selection, without validating rbuilder's final block or its delivery time.

## Reproduce

Build the [public replay binary](../../../../../tooling/lab/builder/README.md#quickstart), fetch all witnesses with `sh fixtures/fetch.sh`, and generate the [historical traces](../orders/README.md#reproduce) and [reconstructed cases](../conflicts/README.md#reproduce). Set `traces` and `cases` to the two directories. Use a separate build directory for the original executable. Its original manifest references a private dependency. The following commands reuse the current public manifest to compile the old replay source without the private experiments.

```sh
set -eu
tmp=$(mktemp -d)
mkdir "$tmp/base"
git archive c172df6 | tar -x -C "$tmp/base"
cp Cargo.toml Cargo.lock "$tmp/base/"
cp fixtures/*.json.gz "$tmp/base/fixtures/"
CARGO_TARGET_DIR="$tmp/base-target" cargo build --release --locked \
  --manifest-path "$tmp/base/Cargo.toml" --features replay --bin replay
taskset -c 4,5 python3 tools/first_value.py "$tmp/base-target/release/replay" \
  "$bin" "$cases" "$traces" > "$tmp/deadlines.csv"
```

For the selection comparison, use Linux with the [rbuilder build prerequisites](../orders/README.md#reproduce). The header fetcher uses a public Ethereum RPC. The driver runs locally over a temporary Unix socket. Each invocation stops on an unverifiable result. Retain failures when collecting results.

```sh
git clone https://github.com/flashbots/rbuilder.git "$tmp/rbuilder"
git -C "$tmp/rbuilder" checkout --detach 6037fa728b13bf1806e16fff2586414216f6b8fa
cp tools/witness-control.rs "$tmp/rbuilder/crates/rbuilder/src/bin/"
CARGO_TARGET_DIR="$tmp/rbtarget" CARGO_PROFILE_DEV_DEBUG=0 \
  cargo build --locked --manifest-path "$tmp/rbuilder/Cargo.toml" -p rbuilder --bin witness-control
python3 tools/ancestors.py "$tmp/headers"
for trace in "$cases"/*-pooled.json "$traces"/*.json; do
  python3 tools/paired_builders.py "$bin" "$tmp/rbtarget/debug/witness-control" \
    "$tmp/rbuilder/examples/config/rbuilder/config-backtest-example.toml" \
    "$tmp/headers" "$trace" >> "$tmp/paired.jsonl" || echo "Incomplete $trace" >&2
done
```
