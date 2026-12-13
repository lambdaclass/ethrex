# Streaming snap/1 storage ranges on fede

The comparison uses the local main branch at `edb5c7a5`. Both builds have
the same ignored benchmark and test-only peer selection counter. The
candidate includes the [previous pipeline changes](2026-12-13-snap-pipeline.md).
The timings below compare the combined changes directly with main.

## Paired runs

Each row lists five elapsed times in milliseconds for each build. The
order across each set of ten processes was AB, BA, AB, BA, AB, with A
as main. Throughput ratios divide the main median by the candidate median.

| Fixture | Main (ms) | Candidate (ms) | Median (ms) | Time saved | Throughput |
| --- | --- | --- | --- | ---: | ---: |
| Large contract | 1516, 1517, 1572, 1577, 1447 | 765, 763, 797, 915, 755 | 1517 → 765 | 49.6% | 1.98× |
| Original | 2210, 2430, 2255, 2688, 2489 | 728, 697, 822, 907, 733 | 2430 → 733 | 69.8% | 3.32× |

The large-contract fixture has 100,000 accounts, 700,000 slots including
one 500,000-slot contract, and 50,001 distinct bytecodes. The original
fixture has 250,000 accounts, 520,000 slots including one 20,000-slot
contract, and 65 distinct bytecodes.

Each process uses six established RLPx peers on loopback, one in-memory
provider, a preloaded pivot header and a fresh RocksDB client. Timing
starts at the state sync call and ends when it returns. Every run checks
the canonical head, state trie, storage tries and bytecode availability
after the timer stops.

The candidate took less time in all ten pairs. All twenty runs passed
validation. The roots matched across both builds for each fixture.

- Large contract `0x0467d96ab81e9eb13aeff67613b152a854d6ac8e154c934d4707d51bb8d36594`
- Original `0x82df71940d3c50515e43ed936e28c0b197679db6ae4ed0328de9d53d7c79c85a`

These tests exclude discovery, header sync, public network latency, pivot
rotation and catching up to head. The fixtures have a different distribution
of storage and much smaller code than mainnet. The ratios cannot predict
the duration of a two-hour mainnet sync.

## Storage changes

The verifier now emits authenticated trie nodes while checking the range
proof. The client writes subtrees fully covered by that response in the
existing bounded writer. It avoids sorting slots into temporary files,
ingesting them into a second database and rebuilding the same trie. The
range-specific encoder omits flat lookup rows generated later by the store.
Each worker hashes its own range without starting a nested parallel job
per contract. The original fixture contains 125,000 four-slot contracts,
so it particularly benefits from reducing the overhead per contract.
Bytecode requests share the peer table with storage on a fresh single pivot.

The important constraint is that healing assumes an existing parent
implies a complete subtree. The client invalidates boundary paths and
defers those parent writes until all intervals for that contract finish on
one pivot. The writer preserves fragment order within each account.
The boundary cache holds at most 131,072 entries between responses.
Pivot changes, discarded boundaries and proof-only replies leave gaps for
storage healing. The final healing pass still runs.

## Reproduction

These measurements preceded the rebase onto upstream main. To recreate
the tested sources, start separate checkouts at `aff30915`. The local
baseline differed from that revision only by an unrelated Markdown file.
Cherry-pick the benchmark commit `3424fc4d` on both. On the candidate,
also cherry-pick `25891924`, `20c7f242` and `660cbdba` in that order. Copy
the candidate's `crates/networking/p2p/sync/snap_bench.rs` to the baseline
for the large-contract fixture. Build both with the pinned nightly compiler
and the same overrides.

```sh
export CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
export SNAP_BENCH_SKEWED=1 SNAP_BENCH_ACCOUNTS=100000
cargo test --release --locked -p ethrex-p2p --features rocksdb,test-utils \
  --lib snap_loopback -- --ignored --nocapture
unset SNAP_BENCH_SKEWED
export SNAP_BENCH_ACCOUNTS=250000
cargo test --release --locked -p ethrex-p2p --features rocksdb,test-utils \
  --lib snap_loopback -- --ignored --nocapture
```

Record `sync_ms` from the validated result in each run. The Rust harness's
elapsed time also includes fixture construction and full validation.
