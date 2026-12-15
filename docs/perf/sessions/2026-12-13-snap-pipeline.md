# Snap/1 throughput and the 20-minute target

The combined changes reduced median time on the original loopback fixture
from **2,424 ms to 1,557 ms** (35.8%). Full mainnet timing still requires
a fresh run on a machine with space for the live state and temporary files.

## What a full sync spends time on

A historical mainnet run on concrete-ci2 reported **1 h 40 min 21 s** on
2026-12-02. The ethrex log identified the build as v33.0.0 local-all12,
14b7aef5. This is a separate run from the reported 120-minute baseline.
The following estimates use times between logged phase transitions, sampled
roughly every ten seconds. Repeated phases are summed.

| Work | Elapsed | Scope |
| --- | ---: | --- |
| Startup and discovery | 2m 12s | Until the first header phase |
| Headers | 10m 10s | 26,603,516 headers reported |
| Account ranges | 7m 10s | 435,590,320 accounts |
| Account insertion | 11m 00s | Counter stayed at zero for the first two minutes |
| Storage ranges | 25m 20s | 1,703,086,389 slots reported |
| Storage insertion | 32m 30s | 29.7M slots inserted after 6m 10s |
| Healing | 4m 00s | Three state passes and one storage pass |
| Bytecodes and finalization | 7m 03s | 3,074,303 codes, through the long sync cycle's return |
| Catch-up and reporting | 56s | Through the completion banner |

These stages used to run largely in series. Fully hiding account insertion
and bytecodes on that schedule would save up to about 18 minutes before
allowing for resource contention, changes in pivot timing or new code found
during healing. This calculation only describes those two overlaps.
It excludes gains from streaming complete storage tries during download.

## Changes under test

- Collect storage roots and code hashes from proof-verified accounts. Bound
  outstanding account snapshot writes to two. Stream the sorted account data
  through a single temporary RocksDB instance.
- Start storage downloads alongside account construction when all responses
  used one fresh pivot. A pivot change during account download requires
  healing before storage download. Join both operations before changing
  pivot or healing. Keep the final healing pass.
- Download bytecodes while building the remaining storage tries. Deduplicate
  across spill files and the final healing pass. Each request carries up to
  100 hashes, with an independent retry range for partial replies.
- Reuse hash and encoding buffers, move trie values and branch nodes, and
  write borrowed keys and values directly to the backend transaction. Report
  failed background and final flushes before accepting the computed root.

## Experiments on fede

Use the [original six-peer benchmark](2026-12-13-snap-loopback.md) with
the same release flags, fresh RocksDB client and post-timing validation.
Each row gives five timings per build in milliseconds, in the order
measured for that build. The run order alternated AB, BA, AB, BA, AB.

| Comparison | Earlier build | Later build | Median change |
| --- | --- | --- | --- |
| Account overlap vs 8053c722 | 2186, 2120, 2355, 2174, 2014 | 1782, 1747, 1820, 1937, 1615 | 2174 to 1782, 18.0% less time |
| Add bytecode overlap and batching | 1304, 1292, 1288, 1265, 1394 | 1244, 1293, 1131, 1269, 1365 | 1292 to 1269, 1.8% less time |
| Add trie buffer and write changes | 1280, 1217, 1274, 1248, 1358 | 1149, 1105, 1197, 1343, 1352 | 1274 to 1197, 6.0% less time |
| All changes vs 8cec51b3 | 2464, 2485, 2424, 2302, 2172 | 1575, 1557, 1525, 1575, 1544 | 2424 to 1557, 35.8% less time |

The account comparison used the original 250,000-account fixture. Storage
download started at a median 309 ms, down from 784 ms. The next two
comparisons used a second fixture with 100,000 accounts, a 500,000-slot
contract, 200,000 other slots and 50,001 distinct eight-byte codes.
These small samples have overlapping ranges. Bytecode timings in particular
are sensitive to noise. Do not add the percentages from different runs.

The combined comparison returned to the original fixture. All ten runs
validated the same pivot, account trie, every storage trie and bytecode
availability. The median start of storage downloads moved from 739 ms
to 261 ms. Median single-peer selections fell from 25,046 to 1,274.
The comparison includes the scheduling and storage changes in 8053c722.
An additional run of the second fixture at 250,000 accounts completed in
2,184 ms and validated 125,001 codes, exercising both a spill file and the
remaining in-memory hashes. It had no paired baseline.

To reproduce the second fixture, set both environment variables before
launching the same test command.

```sh
export SNAP_BENCH_ACCOUNTS=100000 SNAP_BENCH_SKEWED=1
cargo test --locked --release -p ethrex-p2p --features rocksdb,test-utils \
  --lib snap_loopback -- --ignored --nocapture
```

## What would have to change for 20 minutes

An example budget leaves two minutes to acquire a pivot, fifteen minutes
to stream and persist state with header sync running concurrently, and
three minutes for healing, verification and catch-up. At the measured
mainnet counts this requires sustained aggregate progress of at least
484k accounts/s, 1.89M slots/s, 3.42k codes/s and 29.6k headers/s
during that middle window. Work that starts late must run faster.
These are logical records, including shared storage, so they do not
determine a wire bandwidth requirement.

1. Start from a recent pivot anchored to the consensus head. Overlap the
   historical header download with state. Require a connected, validated
   header chain before committing forkchoice. Test interrupted downloads,
   reorgs and pivots on the wrong chain.
2. Feed storage work from verified account batches. Split large contracts by
   trie prefix, finish fully covered subtrees during download, and reconcile
   boundary proofs and roots before publishing. Keep ranges from different
   pivots separate. Measure time to the last durable storage write.
3. Measure verified slots per peer, request latency, queue occupancy, disk
   write stalls and compaction. Adapt request sizes and concurrency to the
   limiting resource. Rerun with moving pivots and public peers, starting
   from an empty data directory and timing through head catch-up.

On the historical run the storage range phase alone averaged about
1.12M slots/s. Its insertion phase averaged 0.87M slots/s. Even perfect
overlap at those rates would miss the target. No public-network speedup
is established by the loopback measurements.
