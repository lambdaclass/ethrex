# Public order replay and transfer selection

**In 28 small transfer cases our sender-prefix optimizer tied the best recorded rbuilder gross fees in every case.** This tests transaction selection. The deadline experiment below measures Ethrex alone. Neither experiment establishes a live auction advantage.

## Inputs and controls

We rebuilt the ten signed mainnet fixtures byte for byte, including 2,167 transactions. [Canonical results](canonical.csv) include checksums of the generated traces. The [Flashbots mempool archive](https://github.com/flashbots/mempool-dumpster) for May 13 and 15, 2026 provided 1,057 public first sightings matched by hash to those blocks. We filtered by eventual inclusion to stay within the signed witness data. This creates selection bias. Missing transactions, private bundles, competing unlanded orders and historical cancellations cannot be inferred from these files.

The [paired test](paired.csv) takes only orders visible at the block timestamp. It admits simple, positive-tip, 21,000-gas transactions between code-free accounts with no direct beneficiary or precompile interaction. Seven blocks had eligible orders, totaling 211. For each, we allowed 1, 4, 8 or 16 transfers and gave rbuilder one extra 21,000-gas slot for payout.

The [driver](../../../../../tooling/lab/builder/tools/transfer-control.rs) runs the [pinned Flashbots backtesting code](https://github.com/flashbots/rbuilder/tree/6037fa728b13bf1806e16fff2586414216f6b8fa) with its max-profit, gas-price and parallel algorithms. It loads sender and recipient balances and nonces into a temporary Reth test database, uses block one over that genesis and supplies the recorded timestamp and base fee. Its signer, fee recipient, parent hash and state outside these accounts are synthetic. The original signed transfers cannot inspect that environment. The test builder handles its own payout. We replay each returned order on the actual authenticated mainnet parent and check that the beneficiary increase equals the reported gross profit. The bid column is a diagnostic from the synthetic builder. Ethrex has no corresponding signed payout here. No runtime comparison is drawn from the debug rbuilder binary.

Our greedy selector tied the two ordering algorithms in every case. Against parallel it won six, tied 21 and lost one. At block 25,087,308 with 16 slots, indices 108 and 109 form a nonce chain. The first transaction offered just 100,000 wei per gas and unlocked a second offering 2,000,000,000. Choosing them together improved gross fees from 456,416,091,642,000 to 496,509,118,518,000 wei, **8.78% in that case**. This example informed the optimizer, so these results are in-sample.

The [optimizer](../../../../../tooling/lab/builder/src/bin/ethrex-builder/orders/packages.rs) uses dynamic programming over each sender's contiguous nonce prefixes and the remaining slots. The resulting fee sum is an upper bound if funding also depends on ordering. We only report a solution after serializing and replaying an order that attains the bound. [All 28 results](optima.csv) passed. This bound is restricted to this set of uniform-gas transfers, with one transaction per sender nonce. The general search still uses heuristics for arbitrary bundles.

In a [shadow experiment](../../../../../tooling/lab/builder/src/bin/ethrex-builder/orders/shadow.rs) inspired by [Forerunner](https://www.microsoft.com/en-us/research/wp-content/uploads/2021/09/Forerunner_final_full.pdf), we removed the first sender and replayed all remaining transfers. At capacity 16, 95 of 105 retained transfers had identical sender and recipient inputs. Each matched on the checked account outputs, fee delta, gas, success and logs. We always executed them. Contract calls, storage dependencies, reverted reads and actual reuse remain open.

## Deadline experiment

Each [slot run](slots.csv) starts a timer after fixture verification, sender recovery, transaction preparation and loading the immutable parent. First sightings use absolute milliseconds relative to the block timestamp. We release orders only at or after arrival. A new revision replaces the same order ID. An empty revision cancels it. A bundle enters atomically, with a private execution journal, a shared gas and blob budget and an explicit revert policy. Sender nonce gaps are retried after progress. Search tries tip order and arrival order and retains completed alternatives.

The serial policy builds the empty fallback first. The parallel policy starts it on a separate worker while the main thread starts search. Both charge planning, payload construction, validation, Engine JSON serialization and thread startup where applicable. An attempt can finish after a cutoff. It cannot count for that cutoff. The output reconstructs the best eligible completed candidate at each deadline. It excludes network, submission, disk output and bid policy. Gross wei means beneficiary balance change before withdrawals. The fallback is a valid empty execution block with system operations and withdrawals. It has no commercial bid.

Four runs per block alternate policy order on logical CPUs 4 and 5 of a Ryzen 9 9950X, Linux, Rust 1.99.1. These are repeats of ten slots. Each column below counts observations out of 40. A ready result can be empty.

| Deadline | Serial ready | Parallel ready | Serial nonempty | Parallel nonempty |
|---|---:|---:|---:|---:|
| 5 ms | 12 | 11 | 3 | 4 |
| 10 ms | 16 | 15 | 4 | 7 |
| 20 ms | 32 | 30 | 8 | 8 |
| 50 ms | 40 | 39 | 26 | 28 |
| 100 ms | 40 | 40 | 32 | 36 |

All four additional nonempty results at 100 ms came from block 25,087,416. Parallel scheduling got 131 transactions ready in 64–83 ms on this block, while serial returned the empty fallback in all four runs. Block 25,087,668 had no matched public orders. The parallel policy missed a 50 ms cutoff that serial met. Keep both modes available until we test held-out slots.

## Validation boundaries

The [payload builder](../../../../../tooling/lab/builder/src/bin/ethrex-builder/payload.rs) preserves the fixed execution environment and withdrawals, recomputes transaction, receipt, request and state commitments and serializes a block. A fresh LEVM replay decodes the RLP, checks the header, order and body, and recomputes the state root. Separate REVM execution checks per-transaction gas, success, logs and the beneficiary balance from the post-system-call parent. REVM does not independently derive the final trie root. Witnesses carry authenticated untouched subtrees. These are full Ethereum roots for supported accesses. Unknown paths fail. No new proposer payment, blob sidecar sourcing, relay submission or live bidding is included.

The `full` command separately uses a pinned Format v6 ethrexdb parent and code slab. We tested opening, closing and replaying a small on-disk database with a newly rooted fixture parent. The 496 GiB benchmark host has a different parent range and shared working files. That dataset was not run here.

## Reproduce

Use Python 3.11 or newer with DuckDB 1.4.4 and the repository Rust toolchain. Use a temporary path outside Git for all raw orders and generated requests.

```sh
set -eu
sh fixtures/fetch.sh
cargo build --release --locked --features replay --bin replay
replay="${CARGO_TARGET_DIR:-target}/release/replay"
tmp=$(mktemp -d)
for day in 13 15; do
  curl -fLsS "https://mempool-dumpster.flashbots.net/ethereum/mainnet/2026-05/2026-05-$day.parquet" -o "$tmp/2026-05-$day.parquet"
done
python3 tools/mempool.py "$tmp" "$tmp/traces"
taskset -c 4,5 python3 tools/slots.py "$replay" "$tmp/traces" "$tmp/results" --runs 4
```

To reproduce the selection comparison, add the adapter as one binary to a disposable checkout. The pinned workspace needs OpenSSL development files, libclang, CMake, protobuf and a C++ compiler. With CMake 4 we used `CMAKE_POLICY_VERSION_MINIMUM=3.5`.

```sh
git clone https://github.com/flashbots/rbuilder.git "$tmp/rbuilder"
git -C "$tmp/rbuilder" checkout --detach 6037fa728b13bf1806e16fff2586414216f6b8fa
cp tools/transfer-control.rs "$tmp/rbuilder/crates/rbuilder/src/bin/"
CARGO_TARGET_DIR="$tmp/rbtarget" CARGO_PROFILE_DEV_DEBUG=0 cargo build --locked --manifest-path "$tmp/rbuilder/Cargo.toml" -p rbuilder --bin transfer-control
python3 tools/compare.py "$replay" "$tmp/rbtarget/debug/transfer-control" \
  "$tmp/rbuilder/examples/config/rbuilder/config-backtest-example.toml" "$tmp/traces" \
  25087308 25087407 25087416 25087554 25087563 25087666 25087667 > "$tmp/results/paired.csv"
python3 tools/oracle.py "$replay" "$tmp/traces" "$tmp/results/paired.csv" > "$tmp/results/optima.csv"
cp results/orders/summarize.py "$tmp/results/"
python3 "$tmp/results/summarize.py"
```

Run `python3 results/orders/summarize.py` to check the committed CSVs. The parallel solver and wall times may vary between runs.
