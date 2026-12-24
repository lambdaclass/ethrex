# Snap/1 state sync over loopback

Median elapsed time fell from 2,471 ms to 2,166 ms across five interleaved
pairs on 2026-12-13. That saves 12.3% of elapsed time on this fixture. All
ten runs checked the same state root, every storage trie, and bytecode
availability. The root was
`0x82df71940d3c50515e43ed936e28c0b197679db6ae4ed0328de9d53d7c79c85a`.

## Scope

The timed call starts with a known pivot header and six connected ethrex
peers on loopback. It includes range download over RLPx, verification,
RocksDB writes, healing, bytecode download, pivot body retrieval and the
forkchoice update. Fixture creation, peer setup and the full validation
walks run outside the timer. The peers share an in-memory store. Each
client starts with a fresh RocksDB database.

The synthetic fixture has 250,000 accounts. Half have four slots each.
One additional account has 20,000 slots to exercise partial responses.
The benchmark omits historical header download, public network latency,
pivot moves, reorgs and execution to catch up to head. These numbers
cannot predict the duration of a 120-minute mainnet sync.

## Results

The phase columns give elapsed milliseconds from the start of the call
until the monitor observed that phase. The monitor polls every 2 ms.
Total elapsed time is measured directly. Peer selections count calls to
the peer table's single-peer selection handler.

| Run | Build | Storage download starts (ms) | Storage insertion starts (ms) | Peer selections | Total (ms) |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | Baseline | 738 | 1680 | 19353 | 2388 |
| 2 | Optimized | 707 | 2010 | 1387 | 2080 |
| 3 | Optimized | 794 | 2090 | 1397 | 2166 |
| 4 | Baseline | 760 | 1714 | 23469 | 2484 |
| 5 | Baseline | 724 | 1694 | 17314 | 2395 |
| 6 | Optimized | 726 | 2022 | 1365 | 2106 |
| 7 | Optimized | 783 | 2139 | 1334 | 2256 |
| 8 | Baseline | 778 | 1764 | 28934 | 2512 |
| 9 | Baseline | 765 | 1751 | 15477 | 2471 |
| 10 | Optimized | 820 | 2211 | 1399 | 2300 |

The median interval from the start of storage download through completion
fell from 1,706 ms to 1,380 ms. The optimized client writes complete
storage tries while ranges arrive. As a result, more time is charged to
download and less to insertion. The median time remaining at the start
of storage insertion fell from 720 ms to 84 ms.

An earlier three-run comparison on the same fixture isolated the change
that stops asking the Spawned peer-table actor for permits while the queue
is empty. Baseline totals were 2,342, 2,343 and 2,161 ms. Scheduling alone
took 2,290, 2,291 and 2,366 ms. Median selections fell from 18,111 to 1,413.
The timing ranges overlap, so there is little evidence for optimizing the
actor runtime itself from these runs. Both builds use Spawned 0.8.0.

## Reproduction

To reproduce the pre-rebase comparison, start both builds at `aff30915`
and cherry-pick the benchmark-only commit `3424fc4d` (originally `8cec51b3`).
For the candidate also cherry-pick `25891924`. Run the following for each build
with the repository's pinned nightly toolchain. The server used the same
release overrides for both builds to shorten compilation.

```sh
export CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
export SNAP_BENCH_ACCOUNTS=250000
cargo test --locked --release -p ethrex-p2p --features rocksdb,test-utils \
  --lib snap_loopback -- --ignored --nocapture
```

Read `sync_ms` from the validated result. The test harness's own time
also includes setup and validation. Run one build at a time, using the
order in the table to alternate which build goes first in each pair.
