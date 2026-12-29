# What would a sub-100 GiB ethrex full node have to store?

29 December 2026 · Mainnet · file lengths unless marked allocated · 1 GiB = 2³⁰ bytes

**Recommendation.** Keep all headers and current verification. Build a read-only prototype of sealed, hash-ordered state ranges plus a bounded writable overlay. Start with full slot hashes used at least four times in a shared dictionary, independent frames of up to 1,024 slot values and short references into the immutable code index. Retain the threshold-64 Merkle summaries until replay shows how much hashing cold lookups can afford.

**94.84 GiB at this height is a design budget.** A larger dictionary prices at 93.05 GiB. Neither is a working node. A plausible adverse case costs 100.73 GiB even with the larger dictionary. More importantly, this budget includes only a snap node's short body and receipt tail. Continuous growth can consume the margin in days.

## Two observations that must stay separate

| Slurm job | Backend and measurement boundary | State | Other | Total |
|---|---|---:|---:|---:|
| 1045, lab2, main `f21ae3f4a1` | Hybrid, RocksDB, no code slab at open. Snap 26,738,558, stopped at 26,738,648. `du -sb` including directories | 142.461 | 27.740 | **170.201** |
| 335, retained `174b3f636` | Pure, durable state 26,723,499, head 26,723,627. Regular files inside the network dir | 142.420 | 36.224 | **178.643** |

1045 recorded 182,751,663,004 bytes including a 152,966,115,328-byte state file. Its engine verifier passed, with 37,345,241 tree pages, two roots, no free pages and 85.2% mean fill. Its harness deleted the directory. It cannot tell us the RocksDB column family sizes. The published ~170 GiB total and ~142 GiB state are consistent with this run.

I scanned the retained pure datadir through a private read-only bind mount on lab1. No engine open, writable copy, replay directory or online identity was needed. Counts below include stale files inside the datadir, exclude the binary, external replay blocks, logs and directories, and reconcile to **191,816,960,111 bytes**. Allocated file blocks were 191,820,959,744 bytes (+3,999,633). The original sync checked the state and followed the chain. The scanners check layout and byte conservation. They assume an already verified snapshot.

## Exact census

| Physical region | Bytes | GiB |
|---|---:|---:|
| Account suffixes | 12,363,200,729 | 11.514 |
| Account flags, nonce, balance | 3,110,439,059 | 2.897 |
| Account code hashes | 3,096,767,040 | 2.884 |
| Account storage roots | 940,085,280 | 0.876 |
| Storage key cells | 53,389,322,747 | 49.723 |
| Storage value cells, including trailing-zero counts | 19,210,024,619 | 17.891 |
| Account Merkle anchors, keys and values | 9,900,942,715 | 9.221 |
| Storage Merkle anchors, keys and values | 15,787,258,722 | 14.703 |
| Leaf directory slots | 6,814,431,552 | 6.346 |
| Leaf headers, prefixes, owners, column info and row generations | 4,675,463,307 | 4.354 |
| Leaf gaps | 22,540,306,662 | 20.992 |
| Branches and fanout, including 130,533,283 unused bytes | 1,027,145,728 | 0.957 |
| Two root slots, 85 list pages and 16,192 free or quarantined pages | 66,678,784 | 0.062 |
| **State subtotal** | **152,922,066,944** | **142.420** |
| Code payload | 18,259,274,767 | 17.005 |
| Record and file headers, code index | 273,854,380 | 0.255 |
| Leaf index, storage filter and hot pages | 490,277,277 | 0.457 |
| RLP headers plus segment framing | 15,371,928,847 | 14.316 |
| Header locations, canonical hashes and reverse numbers | 4,401,403,326 | 4.099 |
| Bodies including table overhead | 27,748,174 | 0.026 |
| Receipts including table overhead | 27,477,883 | 0.026 |
| Transaction locations | 3,417,099 | 0.003 |
| 26 SSTs outside the checkpoint manifest | 39,273,331 | 0.037 |
| Chain, misc, pending, fixed manifest, durable marker and format | 237,374 | <0.001 |
| Node metadata, configuration, identity and empty locks | 709 | <0.001 |
| **Total** | **191,816,960,111** | **178.643** |

[State counters](state.tsv) split each byte class by root. Areas 1–5 are roots, allocator lists, free or quarantined extents, physical tree and upper Merkle tree. The 150,294,405,120-byte physical tree contains 440,755,215 accounts and 1,714,729,770 storage rows. The 2,560,983,040-byte upper tree has only summaries and their indexing. T4 and T5 include both trees. There is no additional full RLP trie to remove. Each live directory pointer, owner dictionary and shared prefix is charged once. Scanning all leaf-shaped pages would include retired rows. Counting only the Clone encoder's successful transformations misses its 96,132 raw fallback leaves. This scan traversed both roots, excluded the free extents, and covered all 37,334,489 pages without fallback.

[History counters](history.tsv) cover all 17 table IDs, including the empty ones. Each table gets its manifest rows and run descriptors, manifest-listed SST data blocks, filters, sparse indexes, footers and segment records. Record counts are physical, including superseded entries. `inline` is a diagnostic subset of manifest and parsed SST entries, already charged. The 153,422-byte v4 manifest contains 316 fixed bytes. The WAL is empty, the durable marker is 32 bytes and the format file is 12. There is no separate checkpoint copy here. Files outside the manifest are counted separately, with no claim they are safe to unlink. Each non-header segment location is resolved from the manifest or SST, with matching length and stored CRC field. The remaining 26,723,630 records match header RLP shape and the earlier independent full header count. The header payload is 15,051,245,287 bytes, of which 6,841,249,280 are bloom bytes. Those fields overlap the table above.

## Ranked implementation plan

Savings are marginal within the indicated comparison. Existing trials share a repack baseline. The cold-state components below replace that entire state file, so their gross deltas must never be added to the total a second time.

| Priority | Change and evidence | GiB saved | newPayload and RPC | Main risk and engineering estimate |
|---|---|---:|---|---|
| 1 | Carry the existing denser build, dictionary-compressed code and fewer anchors into direct sync. Job 957 reached 156.50, job 917 reached 132.20 from 178.64 | 22.14 then 24.31 measured | Less I/O, more hashing on partial updates and proofs. Check the tail against current main | High for threshold changes. Persist thresholds, cap per-bucket work, verify every root. 2–5 engineer-weeks beyond existing trials |
| 2 | Seal old canonical headers and their indexes in the existing compact format. Job 1052 reached 149.13 from the 156.50 repack | 7.37 measured | Recent tail unchanged, old lookups decode and verify. Speed job 1053 pending at measurement | Medium. Preserve forks, deletes, range seeks and hash checks. 2–4 weeks for online sealing |
| 3 | Replace the threshold-64 state file with range files and an overlay, costed below | 29.98–31.77 projected | Dictionary and value misses are the key risk to execution, proof RPC and range serving. Sorted scans should improve | High. New routing, checkpoint, merging and recovery logic. 8–16 weeks for a prototype with replay and fault testing |
| 4 | Group similar cold contracts into bounded frames while continuing to use existing v2 for new code | ~0.76 projected versus v2 | Slower isolated cold code reads. Only pursue if repeated contracts amortize decode | Medium. Full code validation and atomic remap. 2–4 weeks |
| 5 | Bound future body, receipt and transaction history where the advertised service allows it | 0 budgeted today | Recent queries stay local. Pruned history becomes unavailable | High service risk. 3–6 weeks plus policy and interoperability tests |

Jobs 917 and 1052 changed different regions. Their additive **124.82 GiB** estimate is 132.195 + 149.129 − 156.503, using unrounded inputs. No combined-run claim. The [existing engine work](https://github.com/lambdaclass/ethrexdb/pull/44), [threshold trial](https://github.com/lambdaclass/ethrexdb/pull/45) and [parallel scrub](https://github.com/lambdaclass/ethrexdb/pull/46) are prior art. Parallel verification gets zero space credit. The compact history conversion retained two mixed segments. The fresh and post-replay checks, 421-block replay and tamper stage passed on 1052.

Job 918 compared threshold 64 with the original baseline. Over six paired runs of 293 blocks, pooled execution pipeline mean went from 23.00 to 23.15 ms and p99 from 67.01 to 68.64 ms. Paired mean +0.7% (95% interval −1.3 to +2.7%), p99 +5.7% (−2.7 to +15.5%). That leaves room for a material regression against a faster current build. None of these times measures end-to-end RPC or the new layout.

## Pricing a replacement state file

Use an immutable base pinned by generation. Route accounts by their first 24 hash bits and store the remaining 29 bytes. Store slot spans in account order, using a bitmap for owners and cumulative ends. Split large owners into ordered slot ranges with full fences. Each frame has its own length, decoded bound, generation and checksum. Keep independently searchable keys separate from compressed values. Batch cold reads and prefetch fences, dictionaries and values in parallel. Keep the active overlay, tombstones and generation changes in the existing transactional path. Seal adjacent ranges under a hard byte budget, merging just the covered delta. Preserve owner incarnation across removal and recreation.

| Term | GiB | Derivation |
|---|---:|---|
| Accounts and row generations | 15.799 | 29 bytes per account plus current flags, nonces, balances, storage roots and generation bytes, with ranked code references |
| Slot keys including dictionary | 36.952 or 38.735 | Minimum use 2 or 4. Full literal fallback, one bit per slot, four bytes per hit, 32 bytes per dictionary member |
| Slot values including length tags | 11.195 | Full real-data frame test. Layout changes can change this ratio |
| Anchors | 5.468 | Rounded threshold-64 T4 and T5 from job 997. Retain a separate bounded hot cache |
| Routing and framing | 2.000 | Assumption. Includes 0.063 for 32-bit bucket ends, ~0.161 for owner bitmap and ends, ~0.10 for a full code rank map, generation flags, restart offsets, frame indexes, checksums, fences and alignment |
| Delta, stale ranges and split reserve | 4.000 | Assumed cap, requires sustained compaction at ingestion rate |
| All non-state files | 17.641 | Combined projection less the 107.181 GiB state file from job 997. Includes v2 code, full compact headers and history tail |
| **Total** | **93.055 or 94.838** | [Recompute with model.py](model.py). Minimum use 8 gives 96.687 |

A useful reality check is to hold job 1045's 27.740 GiB outside state constant. Replacing **only** its state with the 75.414 GiB two-use model gives **103.15 GiB**. It also requires at least 3.16 GiB of net savings outside state to cross 100. The pure backend's code and history sizes cannot simply be subtracted from hybrid main.

The model deliberately keeps storage roots. Recomputing every contract's storage trie for a possible 0.876 GiB would make cold account reads and proofs expensive. Moving every remaining intermediate hash to RAM could remove at most another ~5.47 GiB of persisted anchors at threshold 64, at the cost of cold reconstruction and restart work. Keep adaptive splitting for skewed paths. Raising the allowance for stale data by 4 GiB, metadata by 2 GiB and value sizes by 15% takes the two-use case to **100.73 GiB**, before future growth.

## Prototype evidence and practical limits

1. **Repeated slot keys.** The new stratum selects all occurrences whose full slot hash ends in five zero bits, reconstructing shifted odd-nibble prefixes. Of 51,588,116 sampled slots, 18,457,260 share 2,812,377 distinct repeated keys. At four uses there are 14,117,596 hits across 886,418 keys. Popular individual keys make a single stratum noisy. For pricing, use the earlier full Clone scan (685), whose reversible leaves produced 653,210,402 hits for 90,025,859 dictionary entries at two uses, or 514,356,720 for 28,363,957 at four uses. All remaining slots pay 32 bytes. The modeled key stream saves **12.77 or 10.99 GiB** versus physical key cells, with the owner map charged separately. Only the four-use Clone output was compared against source after normalizing free pages. Clone's bulk wire size says little about point reads.

   Start with the 0.845 GiB four-use table pinned or paged by prefix. The two-use table costs 2.683 GiB. Sort the full hashes, use stable ordinals for one base generation, and binary search full fences. Inside a frame a bitmap with rank checkpoints locates the reference or literal. Verify full equality on every hit. Use full literal inserts in the delta. New generations must retain their predecessors' dictionaries until all referencing ranges and readers retire. Budget any double residency. Training requires a frequency pass or a trusted-by-content, independently validated existing dictionary. Count in RAM or spill partitioned candidates in bounded batches, with literal fallback if a build is incomplete.

2. **Storage values.** Job 1079 took every slot in physical scan order, separating groups at 1,024 rows and 8 MiB input boundaries. One length/zero-trimming tag per row precedes five payload streams by length (1–8, 9–19, 20, 21–31, 32). Independent zstd level 3 frames with raw fallback round-tripped byte for byte. Job 1089 repeated the complete scan, checked every tag and value after restoring row order, and reproduced the counts. In-memory frame decompression p50/p99 was 8.26/26.91 µs, excluding I/O and row reconstruction. Across 1,683,606 frames, tagged input 20,924,754,389 bytes became 12,020,436,482. Against the **existing** 19,210,024,619 value bytes that saves **6.70 GiB**, excluding routing. Counting the new length stream as old bytes would overstate savings. A cold miss can require an extra frame read, a tag scan and decompression. Use smaller blocks for frequently read ranges. Reordering by owner and range, tags for non-default generations, checksums and alignment all require testing in the real writer.

3. **Code references and bytecode.** Across 96,773,970 references to 3,260,122 full hashes, one-byte ranks 0–254 and an escape plus 24-bit rank took **131,048,460 bytes** by exact frequency weighting. The rank codec was checked for every distinct rank. Saving **2.76 GiB gross** still requires a full-hash map (~0.10 GiB if duplicated), generation-safe IDs and an escape path for future growth. Keep the canonical full hash for account RLP and verify code bytes before use. Never infer that an unreferenced slab record is safe to discard from one head.

   Job 1082 grouped 3,260,170 code records by the minimum mixed eight-byte window, with code length and offset as tie breakers. It compared original order and grouped order under identical 64 KiB input caps, without splitting contracts. Zstd level 3 round-tripped all frames. The sketch only orders records, never determines equality. [Code results](code.tsv) give order, contracts, frames, payload bytes after raw fallback, modeled stored bytes, and p50/p99 nanoseconds of in-memory decompression. The index budget is 44 bytes per contract, 24 per frame and a 64-byte header. Original order costs 8.165 GiB, grouped order 5.72 GiB. Grouped p50/p99 were 25.7/68.2 µs on shared lab hardware, excluding reads, hash validation and EVM work. Compare against **6.48 GiB** for the existing repacked v2 slab plus index, which uses a fixed zstd dictionary and per-contract access. A cold frame may be much more expensive than a single contract. This optional change is outside the headline budget.

## What can be derived, and what other clients keep

There is no single data-independent byte minimum for a given chain. The useful comparisons are conditional information bounds, observed encodings and the cost of the requested query.

| Data | Lower bound or reference cost |
|---|---|
| Accounts | Independent uniform hashed keys cost 13.14 GiB uncompressed. If sorted and unique, log₂ of the binomial coefficient choosing 440,755,215 keys out of 2²⁵⁶ is about 11.74 GiB. The visible suffixes alone exclude shared owner and prefix bytes. Snap provides no general address preimages. |
| Slots | 51.10 GiB for 32-byte keys alone. With known multiplicities and owner groups, repeated hashes need only one full literal plus position information. For independent unique sets within each owner the comparable bound is the sum over owners of log₂ choose(2²⁵⁶, slot count), divided by eight. Cross-owner repeats violate that independence. Prefix coding alone cannot capture them. |
| Balances, nonces, values, code | Leading zeros and defaults are already cheap. Non-default values need a lossless encoding with boundaries. The measured 11.19 GiB for values and 5.72 GiB code scenario are achievable codec references, not entropy bounds. Code is already shared by hash. |
| Trie and indexes | With ordered complete state, storage roots, intermediate summaries, filters and routing indexes require zero additional semantic bytes if arbitrary recomputation is allowed. Rebuilding the trie for a proof or every block is impractical. Keep bounded summaries and preserve crash recovery metadata. |
| Headers | Number and canonical parent are derivable with boundaries and fork exceptions. Retained headers still need their commitments and bloom or sufficient underlying receipts. A bare dense height-to-hash array alone costs ~0.80 GiB. 1052 used ~11.10 GiB for all history and indexes. |
| Bodies and receipts | Transaction bytes cannot be recovered from a header. Receipt recomputation needs complete execution inputs and prior state or sufficient history. With no history service, historical indexes can be dropped in principle. Required rollback, recovery, serving and validation windows remain. |
| Free space, WAL, checkpoints | Zero idle slack is a theoretical immutable-file limit. A live writer needs a durability boundary, safe old generations and headroom. At most 0.062 GiB is in extents here. Most physical waste is inside live pages. |

The following sources are pinned to the inspected revisions. These are format comparisons for equivalent data. No same-height disk measurements for other clients were available, and archive sizes would conflate very different retention policies.

| Implementation | Leaves, state tree and code | History, indexes, writes and reclamation |
|---|---|---|
| [Erigon domains](https://github.com/erigontech/erigon/blob/2994b8ab114becf61414690225bd9032c8ea5c85/db/state/statecfg/state_schema.go) | Separate flat account, storage, code and commitment domains. Storage key compression, code value compression and incremental commitments. | [MDBX and immutable segments](https://github.com/erigontech/erigon/blob/2994b8ab114becf61414690225bd9032c8ea5c85/docs/site/docs/fundamentals/architecture.md) with accessors and history indexes. Merge generations cost temporary space. [Pruning modes](https://github.com/erigontech/erigon/blob/2994b8ab114becf61414690225bd9032c8ea5c85/docs/site/docs/fundamentals/pruning-modes.md) can regenerate receipts within retained state history. |
| [Reth tables](https://github.com/paradigmxyz/reth/blob/91bbabac3567e34a3722ee7b9ff20f41d388d2db/crates/storage/db-api/src/tables/mod.rs) | Schema exposes plain and hashed views, compact branch records, hashed owner plus slot subkeys, code by hash. V2 packs trie paths. Do not charge both state views without checking configuration. | [V2 migration](https://github.com/paradigmxyz/reth/blob/91bbabac3567e34a3722ee7b9ff20f41d388d2db/crates/cli/commands/src/db/migrate_v2.rs) moves receipt and change sets to static files and indexes to RocksDB. [Static segments](https://github.com/paradigmxyz/reth/blob/91bbabac3567e34a3722ee7b9ff20f41d388d2db/crates/static-file/types/src/segment.rs) include headers and transactions. MDBX space and LSM compaction remain separate costs. |
| [Nethermind HalfPath](https://github.com/NethermindEth/nethermind/blob/28eac35680baa4a43cc8acaaccb7f199a5b9d32f/src/Nethermind/Nethermind.Trie/NodeStorage.cs) | Trie-node keys retain a hash, eight path bytes, path length and a tag, plus owner for storage. 42/74-byte keys before backend compression. [EOA encoding](https://github.com/NethermindEth/nethermind/blob/28eac35680baa4a43cc8acaaccb7f199a5b9d32f/src/Nethermind/Nethermind.Trie/EOACompressingNodeStorage.cs) elides defaults. | [Separate databases](https://github.com/NethermindEth/nethermind/blob/28eac35680baa4a43cc8acaaccb7f199a5b9d32f/src/Nethermind/Nethermind.Db/IDbProvider.cs) for code, headers, bodies, numbers, metadata and receipt columns. Old keyed nodes need pruning and physical reclamation. This comparison concerns HalfPath specifically. |
| [Paprika design](https://github.com/NethermindEth/Paprika/blob/9307ae3d4d2845e55dfe68e35519b99ce0057748/docs/design.md) | Separate state-engine design. Compact non-RLP data, [contract IDs](https://github.com/NethermindEth/Paprika/blob/9307ae3d4d2845e55dfe68e35519b99ce0057748/src/Paprika/Store/RootPage.cs) for storage and [Merkle memoization](https://github.com/NethermindEth/Paprika/blob/9307ae3d4d2845e55dfe68e35519b99ce0057748/src/Paprika/Merkle/Memoization.cs). | Recent block layers above 4 KiB copy-on-write pages, root publishing and abandoned pages. Whole-node code and history must be costed separately. |
| [Geth pathdb](https://github.com/ethereum/go-ethereum/blob/3c308e7c515e72f6494fba4326a60fa1e440f7c5/triedb/pathdb/database.go) | [Schema](https://github.com/ethereum/go-ethereum/blob/3c308e7c515e72f6494fba4326a60fa1e440f7c5/core/rawdb/schema.go) has account paths, owner plus storage paths, flat snapshot rows and code by hash. One persistent base plus recent diffs and reverse history. | Hot header, body, receipt and lookup keys with older canonical data in the [freezer](https://github.com/ethereum/go-ethereum/blob/3c308e7c515e72f6494fba4326a60fa1e440f7c5/core/rawdb/chain_freezer.go). Overwrites reduce stale trie versions, still paying for history and backend compaction. |

## Writes, peak space and staying below budget

[Sync counters](sync.tsv) use the same device statistic as both harnesses, the change in Linux diskstats sectors written times 512. They stop at sync completion. The denominator is the later stopped datadir. Job 335 wrote 831,843,037,184 bytes (774.714 GiB, **4.337×**). Job 1045 wrote 796,201,558,016 bytes (741.520 GiB, **4.357×**). These are device writes per retained byte. They include Lighthouse and other writes on that device and exclude subsequent follow and verification. Neither true device-to-logical-mutation amplification nor per-table writes can be recovered. The sampled 1045 counter was 574,819,426,304 bytes at +1,614 s and 794,265,489,408 at +2,031 s. That is **204.38 GiB** around the final ingestion window, which also overlaps other work.

[Snap ingestion](../../crates/networking/p2p/sync/snap_sync.rs) samples the apparent staging size before finishing the state build. Job 1045 logged 130.344 GiB then retired staging after verification. Simultaneous retention of that sample and the final datadir would use **300.54 GiB**. Job 335 gives 308.96 GiB on the same assumptions. These are scenarios, not measured high-water marks or upper bounds. Offline repacking the retained source alongside job 957's new output alone takes 335.15 GiB before temporary space.

Build sealed ranges directly during snap. Verify proofs and completeness, keep a durable journal of ranges, fsync data and directory changes before publishing a generation, and reread completed ranges during healing. Only reclaim staging after its replacement can support recovery, a pivot change and full independent root recomputation. Finish by validating the entire state against the authorized pivot before activation. Bound in-flight sorted runs, old segments, dictionary construction and compaction separately. For example, a 94.84 GiB base budget plus two 2 GiB scratch ranges leaves only 1.16 GiB for everything else during sync. A literal first pass and global rewrite could erase the peak-space improvement. Measure actual overlap before promising a capacity requirement.

[History backfill](../../cmd/ethrex/cli.rs) defaults to off under the pivot. A transaction backfill limit does not prune forward history. This snapshot holds bodies from 26,723,471 through 26,723,627. The 58,643,156 bytes of bodies, receipts and transaction tables over 157 heights would add **~2.50 GiB/day** at 7,200 blocks/day if representative. That short interval includes physical index costs, so it is a sensitivity calculation, not a forecast. At this rate, 94.84 GiB has about two days of margin even without state growth. Measure a week of actual growth and apply the required retention window before claiming a durable target.

Preserve all canonical header lookups, forks within the supported window, finality and forkchoice metadata, all bodies needed to recover the durable head (128 blocks here), configured reorg capacity, active snapshots and every promised history, receipt, log, proof, sync and transaction lookup range. Keep explicit opt-in backfill intact. Any future rolling policy must respect network obligations, advertise accurate serve ranges, advance the pruned frontier atomically with indexes and return the existing pruned-history errors. Never substitute empty receipts or omit verification. If those windows do not fit, report the larger requirement. A fixed 100 GiB limit cannot accommodate unlimited live state and history.

## Validation and reproduction

For an engine trial, require exact decoded rows, generation and ordering checks, byte-identical header and receipt encodings, code hash verification, trie rebuild and comparison against the authorized root independent of cached summaries. Keep full scrubs, corruption injection, wrong-block rejection, reorg, long-reader, crash and restart tests. A missing or corrupt dictionary must fail closed. Bind all files to versioned manifests, reject unsupported clients before open or Clone download, publish atomically and retain rollback generations. Never trust partial hashes as identities. Hold RAM constant and measure paired current-main and candidate newPayload p50, p95, p99, RPC reads, proofs and ranges, cold restart, disk writes, peak space and compaction stalls through churn.

Run at the repository root with the frozen dataset available on the selected Slurm node. These programs are standalone experiments outside Cargo. The data scanners use the snapshot's v6 pages, v1 slab and v4 history manifest. The history reader is specific to the retained pure-backend revision. No results require network service, secret material or mutation of the database.

```sh
lab submit --untracked --cpus 6 --mem 14G --time 00:12:00 -- bash research/disk/run.sh state
lab submit --untracked --cpus 1 --mem 3G --time 00:06:00 -- bash research/disk/run.sh history
lab submit --untracked --cpus 4 --mem 24G --time 00:10:00 -- bash research/disk/run.sh code
python3 research/disk/model.py
```

The first three commands write TSV results to the Slurm result directory. The last reads the small checked-in counters and asserts the totals. State jobs 1079 and 1089, history job 1081 and code job 1082 ran on lab1. The inventory check compares file paths, lengths, allocated blocks, mode and timestamps before and after. Code grouping can differ slightly with the worker count. CPU times vary with contention. Prior jobs 685, 917, 918, 957, 997 and 1052 supplied comparison points, without rerunning their conversions.

For the next isolated sync, run `python3 research/disk/observe.py DATADIR ETHREX_PID` inside the allocation, redirecting output outside the datadir. It samples apparent and allocated regular files once per inode, free filesystem bytes and Linux process I/O counters. Deleted-open files and between-sample peaks may be missed. Also instrument each writer's logical input and output bytes, staging lifetime, fsync and compaction, and keep consensus-client writes on a separate device for attribution.
