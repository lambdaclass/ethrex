# Ethrex Roadmap

## Current Active Roadmap & Architecture

This top section is the **source of truth** for active `ethrex` execution, storage, block-production/stateless-proving, sync, and soundness priorities. Historical issue-tracking tables are preserved cleanly below under [Historical Backlog & Tracking Archive](#historical-backlog--tracking-archive).

**Companion trackers:**
- Soundness Roadmap & Invariant Registry: [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md)
- Soundness Changelog: [`soundness/CHANGELOG.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/CHANGELOG.md)
- Research Papers & Technical Foundations: [`soundness/PAPERS.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/PAPERS.md)
- Storage Engine Roadmap: `lambdaclass/ethrexdb` `ROADMAP.md`

### 5 Active Strategic Tracks

| Track | Current Focus & Target | Primary Tracker |
| :--- | :--- | :--- |
| **1. Storage & EthrexDB Rollout** | Roll out `--storage-backend ethrexdb` on Eth PandaOps Labs (fresh Snap Sync, no migrator blocker); live Mainnet `ethrex + ethrexdb v6` cold sync already achieved **`2h 35m`** & **`170 GiB`** disk (`2.93×` smaller than `498 GiB` RocksDB). Advance to Milestone 60 (sub-1 ms Merkle drain) and Stage 2 complete RocksDB removal (`~130 GiB`, single-DB atomic `RootPage`). | `lambdaclass/ethrexdb` `ROADMAP.md` |
| **2. Speculative Parallel Execution & Pure-Rust LEVM** | Ship **Block-STM Commit-Verified Speculative Parallel EVM** for current pre-BAL Mainnet (`UTILITY ~6–8 ms` / `SIGMA ~10–12 ms`), Ira Block-Local Arena & Forerunner mempool pre-execution, and Pure-Rust LEVM Fused Bytecode IR (zero JIT); transition to **EIP-7928 BAL Whole-Block Planner** (`~3–5 ms` blocks / `5–10+ Gigagas/s`) once BAL activates. | [5-Phase Execution Plan](#5-phase-execution-plan) |
| **3. Block Production & Stateless Proving Parity (P0 Pillar)** | Live Mainnet stateless proving workload (~20% Mainnet block-proving share reported operationally; auditable public telemetry tracked in `P4.4`). Maintain bit-identical **P0 parity** across `build_payload ≡ sequential import ≡ parallel BAL/Block-STM ≡ witness generation & guest-program stateless validation`, including competing-payload isolation, invalid-tx mempool eviction, EIP-4844/EIP-7702/system calls/withdrawals, and reorgs. | [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) (`P0.A5`, `P0.A8`, `P3.2-vopr`) |
| **4. Soundness, Formal Verification & VOPR** | Land P0 Consensus/Reorg (`PR #7933`, open; `#7934` & `#7940` merged); wire `soundness/` gates into required PR CI; expand `soundness/vopr/` (`ethrex-vopr` + `spawned 0.9.2` `--cfg spawned_sim` PCT/Bounded-DFS/Watchdog/`sometimes!()`), multi-tx/invalid-block `fuzz-diff`, bounded pure-Rust Kani/SMT proofs, and Phase 4 hardware power-loss chaos. | [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md), [`soundness/CHANGELOG.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/CHANGELOG.md) |
| **5. Snap Sync & EIP-7928 BAL** | Snap Sync Fast Sprint (`2h 35m → ~60–75 min`) → Sub-40-Min Snap Sync (`#1c` Account→Storage pipelining + `#3` kill `231 GiB` RocksDB staging & scale parallel v6 bulk build `26m → ~6–8m`) → EIP-7928 BAL Whole-Block Planner on Mainnet. | [5-Phase Execution Plan](#5-phase-execution-plan) |

### Recently Shipped Milestones & In-Flight Verification Work
- [x] **Wave 1 root `soundness/` workspace (`#7930`):** Standalone `soundness/` Cargo workspace (zero production binary/feature leakage) with Model–Code Drift Guard, exhaustive TLC + Rust BFS `EngineApiAndReorgCoherence.tla` (`52,214,775` distinct states), `parallel_equiv` (`Optimized ≡ Naive Serial` + live/RocksDB reorgs), and 21-mutant planted-bug gate.
- [x] **Wave 1.5 Miri torture suite & P1 `RETURNDATACOPY` fix (`#7931`):** Fixed `RETURNDATACOPY` `src_offset + len` overflow in LEVM and added Miri torture coverage for `#7919`–`#7926`.
- [x] **Mega-Batch #3 (`#7932`):** SIGMA 32 GiB RAM/thread rebalance, deeper cold `ReadAhead` and warm-chain shadow prewarm, `2×` BN254 `MULMOD` + ADX `g1`, and `O(N)` `OrderedTrie` / `CALL`-`LOG` trim.
- [x] **External `ethrex + ethrexdb v6` Live Mainnet Sync & Replay Milestones (external storage repo/branch; Phase 1 rollout target):** Full cold Snap Sync to verified Mainnet tip completed in **`2h 35m`** using **`170 GiB`** total disk (**`2.93×` smaller** than `498 GiB` RocksDB), with `16`-shard parallel v6 bulk build (`117m → 26m 24s`), automatic `.lidx` build (`1.63s`), and parallel `MultiGetCF` canonicalization (`32m 29s → 3m 36s`). In external real-Mainnet `AB/BA` replay runs, **`EthrexDB v0.5.0` (`5df2a4aa`)** delivered **`-4.82%` Merkle drain** and **`-4.71%` p99** on 6-core SIGMA across **`4,096/4,096` bit-identical blocks**; external **`v0.4.0` `prepare_reads` direct-`StateView`** cold-NVMe measurements reached **`10.25×` at 1 pass**, guiding our **Phase 5 EIP-7928 BAL Whole-Block Planner** I/O architecture. *(Current `main` exposes `InMemory` and `RocksDB` `EngineType`s; `--storage-backend ethrexdb` lands in Phase 1.)*
- [ ] **P0 Consensus & Reorg Soundness (`PR #7933`, open — ready for merge):** RocksDB/FCU/reorg/sync consensus soundness and indeterminate-commit fencing (reorg recovery/overlay/marker fixes `P0.C6`–`P0.C10`, wrong-branch storage regressions `U1`/`U2`/`U4`). *(Note: `InvalidForkChoice::StoreError` is already mapped to internal RPC error at `crates/networking/rpc/engine/fork_choice.rs:964-966`, and `#7761` landed `EvmError::is_local_failure()` on `main`.)*
- [x] **P0 Witness RPC Correctness (`#7934`, merged on `main`):** Requires validated blocks in `debug_executionWitnessByBlockHash` and hardens witness generation/binding correctness.
- [x] **Mega-Batch #4 (`#7940`, merged on `main`):** LEVM Compiled BB-IR + 7 zero-compile TCO fusions + Block-STM speculative reuse + Two-Tier `ConflictCircuitBreaker` + `environment.rs` portable address fix + `-41` net `unsafe` reduction (`1,281 → 1,240`) + Miri Tree+Stacked Borrows + 5-way dispatcher parity + 8 Block-STM adversarial tests wired in `soundness/Makefile`.
- [x] **Deterministic Multi-Node VOPR Foundation (`#7939`, `soundness/vopr/`):** Seeded TigerBeetle-style deterministic simulator (`ethrex-vopr` + `make -C soundness vopr-sim` under `--cfg spawned_sim --cfg tokio_unstable` with `spawned 0.9.2` PCT/Bounded-DFS/Watchdog D1–D4/`sometimes!()`) exercising multi-node L1 consensus & real production deep reorgs (`set_commit_threshold_for_test(4)`), competing `build_payload` + `ExecutionWitness` stateless proving parity (`ethrex_guest_program::l1::validate_blocks_statelessly`), volatile page-cache power-cut reboots (`check_view` + exact partial-WAL/durable checkpoint + bit-flip probes), Byzantine P2P sync (incl. real `ethrex_trie::verify_range` proofs), L2 sequencer↔L1 actor chaos, named 4-stage `sometimes!()` coverage registry, fixed-point failure shrinking, and a 5/5 planted-bug mutation gate.

### Next 5 Highest-ROI Soundness Test Milestones & Perf-Paper Decisions
See [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) for the full TigerBeetle / Jepsen / CockroachDB parity scorecard and invariant registry, and [`soundness/PAPERS.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/PAPERS.md) for the unified bibliography:
1. **Multi-Tx & Invalid-Block Differential Fuzzer (P0):** Upgrade `fuzz-diff` from 1-tx to multi-tx + mutated invalid full blocks comparing `serial LEVM == Block-STM == build_payload == guest-program-v2 stateless == revm / geth / execution-specs` on full MPT `state_root`, `receipts_root`, `logs_bloom`, `requests_hash`, BAL, and exact `VALID` / `INVALID` verdicts.
2. **Unified Metamorphic Equivalence + Real Process-Crash Hybrid Matrix (P0):** `Full Sync == Snap Sync` (incl. full contract bytecode completeness), `clean canonical == reorged to same chain`, `cold == prewarmed == prepared_reads`, `build_payload == subsequent newPayload`, and `continuous execution == OS SIGKILL/restart + Two-DB reconciliation`.
3. **Required PR GitHub Actions CI for `soundness/check-all` (P0):** Wire `drift-guard`, `parallel-equiv` (incl. Block-STM), `vopr`, and `vopr-sim` directly into required PR CI checks.
4. **Alive2-Style Bounded SMT Translation Validation (P1):** Z3/Kani proofs for LEVM Compiled Basic-Block IR peepholes (`basic_block.rs`: ordered stack semantics, exact gas, peak stack, bailout parity) + custom arithmetic (`u256_div.rs`, `bn254` Barrett).
5. **24/7 Nightly VOPR Seed Sweeps + Live Mainnet Shadow-Diff Canary (P1):** 10,000+ seeds/night auto-saving shrunk failing seeds as regression tests + live Mainnet Shadow-Diff Canary (`serial == Block-STM == guest-program-v2 stateless == geth/reth`).

- **Codex Perf-Papers Soundness & Mainnet-ROI Decision (external audit):**
  - **BUILD NOW (#1):** **Ira Shared Physical Read Arena** (inspired by *Ira*, USENIX Security '26) on `EthrexDB v0.5.0` (`prepare_reads` deduplicating physical 4 KiB page fetches & decoding across EVM execution, validation, and Merkle workers — zero interpreter rewrite, zero disk-format change, expands natively under EIP-7928 BAL) + lightweight execution/duplicate-page attribution telemetry.
  - **SKIP / REJECT for L1:** Coroutine-interleaved EVM (CoroBase VLDB '21 — keep LEVM synchronous; only borrow AMAC PVLDB '15 lookup interleaving inside `ethrexdb`), Whole-contract Register-IR LEVM (VEE '05 — unsafe/DoS-prone on untrusted bytecode & hurts L1i/ITTAGE), General Forerunner trace specialization (SOSP '21 — defer, telemetry only), and QMDB live-state redesign (`arXiv:2501.05262` — incompatible with Hexary MPT & `.lidx` is already `~400 MiB` vs QMDB's `4.6 GiB`; revisit sequential append-only only for Stage 2 cold archive history).

### 5-Phase Execution Plan

| Phase | Track | Milestones & Targets |
| :--- | :--- | :--- |
| **Phase 1** | Storage Rollout, P0 Soundness & Snap Fast Sprint | Eth PandaOps Labs `--storage-backend ethrexdb` rollout (fresh Snap Sync, no migrator blocker) + remaining P0 Soundness (`PR #7933` open; `#7934` & `#7940` merged; Block Production & Stateless Proving Parity P0 pillar; Wave 1/VOPR CI wiring) + Snap Sync Fast Sprint (`→ ~60–75 min`). |
| **Phase 2** | Speculative Parallel EVM & Sub-1ms Merkle Drain | **BUILD NOW (#1): Ira Shared Physical Read Arena** (USENIX Security '26) on `EthrexDB v0.5.0` (`prepare_reads` deduplicating physical 4 KiB page fetches & decoding across EVM execution, validation, and Merkle workers — zero interpreter rewrite, zero disk-format change, expands natively under EIP-7928 BAL) + lightweight execution/duplicate-page attribution telemetry + **Block-STM Commit-Verified Speculative Parallel EVM** (`UTILITY ~6–8 ms` / `SIGMA ~10–12 ms`) + `ethrexdb` Milestone 60 (sub-1 ms Merkle drain). |
| **Phase 3** | Sub-40-Min Snap Sync, Fused LEVM IR & Soundness Wave 2 | Sub-40-Min Snap Sync (`#1c` Account→Storage pipelining + `#3` eliminate `231 GiB` RocksDB staging & scale parallel v6 bulk build `26m → ~6–8m`) + Pure-Rust LEVM Fused Bytecode IR (zero JIT) + Soundness Wave 2 (multi-tx/invalid-block `fuzz-diff`, bounded pure-Rust Kani/SMT proofs, `spawned 0.9.2` production stall watchdog). |
| **Phase 4** | Pure-Rust Storage Engine & Hardware Power-Loss Chaos | Complete RocksDB removal (`ethrexdb` Stage 2 pure-Rust static files + EIP-4444 + compressed `CodeSlab` → `~130 GiB` disk + single-DB atomic `RootPage`) + S2–S5 `1,000`-cycle real power-loss chaos rig (`SIGKILL` / `dm-flakey`) + **Wave A Deletions & Cleanup**. |
| **Phase 5** | EIP-7928 Whole-Block Planner & 24/7 VOPR | **EIP-7928 BAL Whole-Block Planner** (`~3–5 ms` blocks / `5–10+ Gigagas/s`, backed by `v0.4.0` `prepare_reads` direct-`StateView` `10.25×` 1-pass cold NVMe finding) + **Full `ethrex` TigerBeetle-Style VOPR (`--cfg spawned_sim` 24/7)**. |
| **Phase 5b** | Post-BAL Mainnet Cleanup | **Wave B Deletions & Cleanup** (only *after* EIP-7928 BAL is live and finalized on Mainnet with production evidence): collapse live-head execution onto ONE deterministic BAL Whole-Block Physical Planner + Ira Block-Local Memory Arena. |

---

## Deletions & Cleanup Roadmap

Complexity compounds into both latency and soundness risk. Every temporary migration safeguard, pre-BAL heuristic, and A/B experiment has an explicit sunset gate:

### Wave A — Post-EthrexDB-Rollout Cleanup *(2–4 weeks after live EthrexDB stability)*
- **Delete:**
  - `rocksdb` backend & Cargo dependency, `ETHREX_ROCKSDB_*` env flags, dual-DB build paths, and the `231 GiB` RocksDB Snap Sync staging once direct-to-EthrexDB staging lands.
  - Temporary Zero-SSH migration safeguards **(1) Two-DB Startup Head Reconciler** and **(2) RocksDB↔EthrexDB Backend-Switch Auto-Reset** once single-DB atomic `RootPage` lands and `rocksdb` is removed.
- **Keep permanently:**
  - **(3) Graceful `SIGTERM` checkpoint flush**, **(4) Cgroup-aware RAM budgeting**, and **(5) strictly opt-in `ETHREX_AUTO_RESET_*` / `ETHREX_DATA_EPOCH`** escape hatch (default `OFF` for normal operators).

### Wave B — Post-BAL (EIP-7928) Mainnet Cleanup *(only after BAL is live on Mainnet with production evidence)*
- **Delete on the live-head hot path:**
  - Pre-BAL read-ahead & speculative discovery heuristics (`ReadAhead` Tier-1/2/3 loops, `shadow_prewarm`, heavy/monster-sender chain lookahead, previous-block prediction heuristics).
  - Pre-BAL optimistic conflict-retry scaffolding on post-BAL forks.
- **Replace with:**
  - ONE clean deterministic **EIP-7928 BAL Whole-Block Physical Planner + Ira Block-Local Memory Arena** (retaining inter-slot Forerunner mempool pre-execution where it still helps, plus minimal sequential fallback strictly for historical pre-BAL replay).

### Wave C — Post-Graduation Experimental Flag Hygiene
- Remove temporary A/B environment toggles (`ETHREX_BLOCK_STM_*`, `ETHREX_PREPARED_READS_*`, `ETHREX_BB_IR_*`, etc.) promptly once each feature either graduates to default-on or is retired if discarded.

---

## Historical Backlog & Tracking Archive

The tables below preserve historical short- to mid-term work items and prior measurement notes (`Priority` reflects relative urgency, not effort).

### Priority Legend

| Priority | Meaning |
|---------:|---------|
| 0 | Highest priority, low effort with potential win |
| 1 | High. Should be addressed soon |
| 2 | Medium. Important but not blocking |
| 3 | Low. Useful improvement |
| 4 | Very low. Nice to have |
| 5 | Deprioritized for now |
| 6 | Long tail / hygiene |
| — | Not yet prioritized |

---

## Execution

| Item | Issue | Priority | Status | Description |
|------|-------|----------|--------|-------------|
| Replace BTreeMap with FxHashMap | #5757 | 0 | Discarded (small regression) | Replace BTreeMap/BTreeSet with FxHashMap/FxHashSet|
| Use FxHashset for access lists | #5800 | 0 | Done (8% improvement) | Replace HashSet with FxHashset |
| Skip Zero-Initialization in Memory Resize | #5755 | 0 | Measure #5774 | Use unsafe set_len (EVM spec says expanded memory is zero) |
| Remove RefCell from Memory  | #5756 | 0 | Measure #5793 | Consider using UnsafeCell with manual safety guarantees, or restructure to avoid shared ownership. |
| Try out PEVM | | 0 | Done. Simple integration caused regression. | Benchmark again against pevm |
| Inline Hot Opcodes | #5752 | 0 | Done. 0 to 20% speedup depending on the time. | Opcodes call a function in a jump table when some of the most used ones could perform better being inlined instead |
| Test ECPairing libraries | #5758 | 0 | Done (#5792). Used Arkworks. 2x speedup on those specific operations. | Benchmark arkworks pairing in levm|
| PGO/BOLT | #5759 | 0 | In progress (#5775, profiling `ethrex-wave54` on Mainnet replay) | Try out both [PGO](https://doc.rust-lang.org/beta/rustc/profile-guided-optimization.html) and [BOLT](https://github.com/llvm/llvm-project/tree/main/bolt) to see if we can improve perf |
| Use an arena allocator for substate tracking | #5754 | 0 | Discarded (#5791). Regression of 10% in mainnet. | Substates are currently a linked list allocated through boxing. Consider using an arena allocator (e.g. bumpalo) for them |
| ruint  | #5760 | 0 | Discarded simple approach. Regression. | Try out [ruint](https://github.com/recmo/uint) as the `U256` library to see if it improves performance. Part of SIMD initiative |
| Speculative warmer reuse + Wave-2 overlay re-warming | | 0 | Done (merged in #7618) | Bounded heavy discovery, in-flight wait, coinbase-tip & balance-floor reuse, compiled `WarmedTx` checks, versioned `CommittedOverlay` + dedicated Wave-2 re-warming pool, read-only `holds()`, streaming receipts root: +29.4% warm exec (1.93 Ggas/s), 1.8–2.6× on heavy block `#26539889`, +7.8% cold NVMe |
| Pre-slot mempool `WarmedTx` reuse + flat `StateJournal` + continued trie prefetch | | 0 | Done (Wave 8A+8B, live on Mainnet tip; PR pending) | Byte-bounded inter-slot mempool `WarmedTx` capture/seeding with EIP-3651/block-env guards, pooled flat chronological `StateJournal` replacing per-frame `CallFrameBackup` HashMaps, immutable `BLOCKHASH` walk, payload tx-hash seeding, continued zero-alloc `Trie::prefetch_sorted`, and LEVM hot-path wins: live Mainnet tip `13.86 ms p50 / 16.00 ms mean / 28.72 ms p95` (`1.87 Ggas/s`), surpassing #1 Nethermind |
| Nibbles | #5801 | 1 | Measure #5912 and #5932 | Nibbles are currently stored as a byte (`u8`), when they could be stored compactly as actual nibbles in memory and reduce by half their representation size. Also we may stack-allocate their buffers instead of heap-allocated vecs. |
| RLP Duplication | #5949 | 1 | Done (merged in #7615) | Zero-alloc MPT/RLP encoding and slice cursors |
| Object pooling | #5934 | 2 | Done (merged in #7617) | Reuse EVM stack, memory, initcode, Substate, and StateJournal buffers across transactions in a block |
| Avoid clones in hot path | #5753 | 2 | Measure #5809 on mainnet | Avoid Clone on Account Load and check rest of the hot path |
| SIMD Everywhere | | 2 | Done (merged in #7615) | AVX-512 / AVX2 batched Keccak-256 for MPT hashing and log blooms |
| EXTCODESIZE without full bytecode | | 1 | Done (#6034). Improvement of 25%. | EXTCODESIZE loads entire bytecode just to get length. Add `get_account_code_size()` or store code length alongside code (`crates/vm/levm/src/opcode_handlers/environment.rs:260-274`) |
| TransactionQueue data structure | | 1 | Discarded. It is not significant within the critical path. | `TransactionQueue` uses `Vec` with `remove(0)` which is O(n). Replace with `BinaryHeap`/`BTreeSet` or `VecDeque` for O(log n) or O(1) operations (`crates/blockchain/payload.rs:708-820`) |

---

## IO

| Item | Issue | Priority | Status | Description |
|------|-------|----------|--------|-------------|
| Add Block Cache (RocksDB) | #5935 | 0 | Discarded. Did not improve (#6195). | Currently there is no explicit block cache, relying on OS page cache. Also try row cache |
| Use Two-Level Index (RocksDB) | #5936 | 0 | Discarded. Performance regressed by two orders of magnitude on both throughput and latency (#6196). | Use Two-Level Index with Partitioned Filters |
| Enable unordered writes for State (RocksDB) | #5937 | 0 | Pending | For `ACCOUNT_TRIE_NODES, STORAGE_TRIE_NODES cf_opts.set_unordered_write(true);` Faster writes when we don't need strict ordering|
| Increase Bloom Filter (RocksDB) | #5938 | 0 | Pending | Change and benchmark higher bits per key for state tables |
| Consider LZ4 for State Tables (RocksDB) | #5939 | 0 | Pending | Trades CPU for smaller DB and potentially better cache utilization |
| Page caching + readahead | #5940 | 0 | Pending | Use for trie iteration, sync operations |
| Optimize for Point Lookups (RocksDB) | #5941 | 0 | Pending | Adds hash index inside FlatKeyValue for faster point lookups |
| Modify block size (RocksDB) | #5942 | 0 | Pending | Benchmark different block size configurations |
| Memory-Mapped Reads (RocksDB) | #5943 | 0 | Pending | Can be an improvement on high-RAM systems |
| Increase layers commit threshold | #5944 | 0 | Pending | For read-heavy workloads with plenty of RAM |
| Remove locks | #5945 | 1 | Pending | Check if there are still some unnecessary locks, e.g. in the VM we have one |
| Benchmark bloom filter | #5946 | 1 | Pending | Review trie layer's bloom filter, remove it or test other libraries/configurations |
| Use multiget on trie traversal | #4949 | 1 | Pending | Using multiget on trie traversal might reduce read time |
| Bulk reads for block bodies | | 1 | Pending | Implement `multi_get` for `get_block_bodies` and `get_block_bodies_by_hash` which currently loop over per-key reads (`crates/storage/store.rs:388-454`) |
| Canonical tx index | | 1 | Pending | Transaction location lookup does O(k) prefix scans. Add a canonical-tx index table or DUPSORT layout for O(1) lookups (`crates/storage/store.rs:562-606`) |
| Reduce trie cache Mutex contention | | 1 | Pending | `trie_cache` is behind `Arc<Mutex<Arc<TrieLayerCache>>>`. Use `ArcSwap` or `RwLock` for lock-free reads (`crates/storage/store.rs:159,1360`) |
| Reduce LatestBlockHeaderCache contention | | 1 | Pending | `LatestBlockHeaderCache` uses Mutex for every read. Use `ArcSwap` for atomic pointer swaps (`crates/storage/store.rs:2880-2894`) |
| Use Bytes/Arc in trie layer cache | | 2 | Pending | Trie layer cache clones `Vec<u8>` values on every read. Use `Bytes` or `Arc<[u8]>` to reduce allocations (`crates/storage/layering.rs:57,63`) |
| Split hot vs cold data | | 2 | Pending | Geth "freezer/ancients" pattern: store recent state in fast KV store, push old bodies/receipts to append-only ancient store to reduce compaction pressure |
| Configurable cache budgets | | 2 | Pending | Expose cache split for DB/trie/snapshot as runtime config. Currently hardcoded in ethrex |
| Toggle compaction during sync | | 2 | Pending | Disable RocksDB compaction during snap sync for higher write throughput, then compact after (Nethermind pattern). Wire `disable_compaction/enable_compaction` into sync stages |
| Spawned | #5947 | 3 | Pending | [*Spawnify*](https://github.com/lambdaclass/spawned) io intensive components/flows. Mempool and Snapsync are top priorities |

---

## RPC

| Item | Priority | Status | Description |
|-----|----------|--------|-------------|
| Parallel tx decoding | 0 | Discarded | Use rayon to decode transactions in parallel. Currently sequential at ~5-10μs per tx |
| simd-json | 0 | Discarded | Replace serde_json with simd-json for SIMD-accelerated JSON parsing |
| Remove payload.clone() | 0 | Pending | Avoid cloning `ExecutionPayload` in `get_block_from_payload` (`crates/networking/rpc/engine/payload.rs:674`). Use references or owned values directly |
| Remove params.clone() | 0 | Pending | Avoid cloning params before `serde_json::from_value()`. Use references instead of `params[i].clone()` in RPC handlers (`crates/networking/rpc/engine/payload.rs`) |
| Use Bytes instead of String | 0 | Pending | Change HTTP body extraction from `String` to `Bytes` and use `serde_json::from_slice()` instead of `from_str()` to avoid UTF-8 validation overhead (`crates/networking/rpc/rpc.rs:536,563`) |
| RawValue for params | 1 | Pending | Use `Option<Vec<serde_json::value::RawValue>>` instead of `Option<Vec<Value>>` in `RpcRequest` to defer parsing until needed (`crates/networking/rpc/utils.rs:242`) |
| Parallel tx root | 1 | Pending | Parallelize `compute_transactions_root` which computes ~400 keccak256 hashes for 200 txs (`crates/blockchain/payload.rs:671`) |
| phf method routing | 2 | Pending | Replace match statements with `phf::Map` for O(1) RPC method dispatch instead of O(n) string comparisons (`crates/networking/rpc/rpc.rs:652-765`) |
| Pre-create JWT decoder | 2 | Pending | Cache `DecodingKey` and `Validation` at startup instead of creating them on every auth request (`crates/networking/rpc/authentication.rs:43-46`) |
| HTTP/2 support | 3 | Pending | Add HTTP/2 support for reduced latency through multiplexing |
| Direct response serialization | 3 | Pending | Serialize responses directly to the output buffer instead of intermediate Value |
| TCP tuning | 3 | Pending | Tune TCP settings (nodelay, buffer sizes) for lower latency |


---


## ZK + L2

| Item | Priority | Status | Description |
|-----|----------|--------|-------------|
| ZK API | 1 | Pending | Improve prover API to unify multiple backends |
| Native Rollups | 2 | Pending | Add EXEC Precompile POC |
| Based Rollups | 2 | Pending | [Based Rollups Roadmap](https://docs.ethrex.xyz/l2/roadmap.html) |
| Zisk | 2 | In Progress | Integrate full Zisk Proving on the L2 |
| zkVMs | 2 | In Progress | Make GuestProgramState more strict when information is missing |



---

## SnapSync

| Item | Priority | Status | Description |
|-----|----------|--------|-------------|
| Download receipts and blocks | 1 | Pending | After snap sync is finished and the node is executing blocks, it should download all historical blocks and receipts in the background |
| Download headers in background (no rewrite) | 1 | Pending | Download headers in background |
| Avoid copying trie leaves when inserting (no rewrite) | 1 | Pending | Avoid copying trie leaves when inserting |
| Rewrite snapsync | 4 | Pending | Use Spawned for snapsync |

---

## UX / DX

| Item | Priority | Status | Description |
|-----|----------|--------|-------------|
| Improve internal documentation | 0 | In Progress | Improve internal docs for developers, add architecture |
| geth db migration tooling | 0 | In Progress | As we don't support pre-merge blocks we need a tool to migrate other client's DB to ours at a specific block |
| Add MIT License | 0 | Pending | Add dual license |
| Add Tests | 1 | In Progress | Improve coverage |
| Add Fuzzing | 1 | In Progress | Add basic fuzzing scenarios |
| Add Prop test | 1 | In Progress | Add basic property testing scenarios |
| Add security runs to CI | 1 | In Progress | Add fuzzing and every security tool we have to the CI |
| CLI Documentation| 1 | Pending | Review CLI docs and flags |
| API Documentation| 1 | Pending | Add API documentation to docs. Add compliance matrix |
| IPv6 support | 1 | Pending | IPv6 is not fully supported |
| P2P leechers | 1 | Pending |  Improve scoring heuristic and kick leechers |
| Custom Deterministic Benchmark | 1 | In Progress | We have a tool to run certain mainnet blocks, integrate that tool into our pipeline for benchmarking (not easy with DB changes) |
| Benchmark contract call & simple transfers | 1 | Pending | Create a new benchmark with contract call & simple transfers |
| Improve Error handling | 1 | In Progress | Avoid panic, unwrap and expect |
| Websocket subscriptions | 2 | Pending | Add subscription support for websocket |
| Not allow empty blocks in dev mode | 2 | Pending | For L2 development it's useful not to have empty blocks |
| P2P rate limiting | 3 | Pending | Improve scoring heuristic and DDoS protection |
| Migrations | 4 | Pending | Add DB Migration mechanism for ethrex upgrades |
| No STD | 5 | Pending | Support WASM target for some crates related to proving and execution. Useful for dApp builders and light clients |

---

## New Features

| Item | Priority | Status | Description |
|-----|----------|--------|-------------|
| Block-Level Access Lists | 2 | Done | Implement [EIP-7928](https://eips.ethereum.org/EIPS/eip-7928) |
| Disc V5 | 2 | In Progress | Add discV5 Support |
| Sparse Blobpool  | — | Pending | Implement [EIP-8070](https://eips.ethereum.org/EIPS/eip-8070) |
| Pre merge blocks | — | Pending | Be able to process pre merge blocks |
| Archive node | — | Pending | Allow archive node mode |
