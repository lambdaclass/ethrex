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
| **1. Storage & EthrexDB v6 Rollout** | **LIVE on Eth PandaOps Labs** (`SIGMA` 6c/32 GiB & `UTILITY` 16c/128 GiB running `ethrexdb v6 + .lidx + .sflt` at **`171–174 GiB`** total Mainnet datadir: `142–143 GiB` `ethrexdb.dat` + `394 MiB` `.lidx` + `64 MiB` `.sflt` + `~29–30 GiB` archival RocksDB sidecar, `0` OOMs). **Next:** Close the remaining `~1.9 ms` warm Merkle drain gap (`B1–B4` in `lambdaclass/ethrexdb`) + Stage 2 complete RocksDB removal (`~130 GiB`, single-DB atomic `RootPage`). | `lambdaclass/ethrexdb` `ROADMAP.md` |
| **2. Speculative Parallel Execution, Pure-Rust LEVM & Multi-Core Coordination** | **Live Labs (`4d1e88e6`):** `SIGMA` **already beats Nethermind** (`20.5 ms` avg / `36 ms` p95 vs NM `23.1 / 40 ms`, `50%` vs NM); `UTILITY` at `14.7 ms` vs NM `12.7 ms` (`+2.0 ms`, `compute >= 40%` blocks already `-2.46 ms` faster than NM; `0–15M` gas `-1.96 ms` faster; `getBlobs` `2–3 ms` p50). **Next:** Crush Labs gaps `A–D` (high-tx/single-contract burst cliff, giant single-tx cold reads, DeFi `TLOAD`/`RETURNDATACOPY`, `SIGMA` `11+`-blob KZG contention) + **Post-`B1–B5` Multi-Core Pool Consolidation & `spawned` Control-Plane Coordination Sprint** → transition to **EIP-7928 BAL Whole-Block Planner** (`~3–5 ms` / `5–10+ Ggas/s`). | [5-Phase Execution Plan](#5-phase-execution-plan) |
| **3. Block Production & Stateless Proving Parity (P0 Pillar)** | Live Mainnet stateless proving workload (~20% Mainnet block-proving share reported operationally; auditable public telemetry tracked in `P4.4`). Maintain bit-identical **P0 parity** across `build_payload ≡ sequential import ≡ parallel BAL/Block-STM ≡ witness generation & guest-program stateless validation`, including competing-payload isolation, invalid-tx mempool eviction, EIP-4844/EIP-7702/system calls/withdrawals, and reorgs. | [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) (`P0.A5`, `P0.A8`, `P3.2-vopr`) |
| **4. Soundness, Formal Verification & VOPR** | **`P0.G1`–`P0.G5` MERGED on `main`** (`#7966`, `#7976`, `#7980`, `#7982`: mandatory `pr_soundness.yaml` PR CI, cross-backend `RocksDB == EthrexDB v6 == restart == reorg == Snap Sync == build_payload == stateless`, 6-dimension optimization-independence matrix, real OS `SIGKILL` crash-recovery & corrupt sidecar fail-closed suite). **In flight:** Final P0 pillar **`P0.G6`** (full-block multi-tx & mutated-invalid differential verification vs `revm`), then P1 (24/7 VOPR + Alive2/Kani bounded SMT proofs + live Mainnet shadow-diff canary). | [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md), [`soundness/CHANGELOG.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/CHANGELOG.md) |
| **5. Sub-30m Snap Sync & EIP-7928 BAL** | Cold Mainnet Snap Sync driven from **`2h 35m` → `1h 19m 49s` @ `4.23 GiB` (`#7969`) → `56m 49s` (`55m 45s` to verified pivot) @ `4.32 GiB` (`#7974`, merged)**! **In flight:** Phase 4c (`sub-40m` `ethrex`-only: unblocked `ParallelFlatStorageWriters`, dual signed EIP-1459 DNS peer ramp + `224` bulk workers, parallel giant-contract healing, bulk buffer restore) + `ethrexdb` `B5` parallel `verify_inline_merkle_v2()` (`130.8s → ~15–20s`) → target **`~25–35 min`** at `<= 5.2 GiB` peak `VmHWM`. | [5-Phase Execution Plan](#5-phase-execution-plan) |

### Recently Shipped Milestones & In-Flight Work (Updated at `66ed30e9`, 2026-12-16)
- [x] **Wave 1–1.5 Soundness & Mega-Batch #3/#4 (`#7930`–`#7940`):** Standalone `soundness/` workspace, TLC + Rust BFS (`52.2M` states), Miri torture + `RETURNDATACOPY` fix, Witness RPC hardening (`#7934`), TigerBeetle-style deterministic VOPR (`#7939`), LEVM Compiled BB-IR + TCO fusions + Block-STM speculative reuse + `-41` net `unsafe` (`#7940`).
- [x] **EthrexDB v6 + `.lidx` + `.sflt` Production Rollout & Ira Shared Physical Read Arena (`#7946`, `#7955`, `#7960`, `#7962`, `#7964`–`#7968`, `#7977`–`#7979`, `#7981`):**
  - Default EthrexDB v6 backend live on **both** Eth PandaOps Labs tiers (`SIGMA` 6c/32 GiB & `UTILITY` 16c/128 GiB, `171–174 GiB` total Mainnet DB, `0` OOMs, `<= 7 GiB` `SIGMA` steady-state RSS).
  - Pinned **`ethrexdb 8b5fddc`** (parallel POSIX reads, non-blocking `.sflt` build+save outside `checkpoint_lock`, compact v6 branches in place, dead experimental flags retired) and pruned **29 experimental `ETHREXDB_*` env vars** (`42 → 13`, `#7968`).
  - Shipped **`IraReadArena`** + single-flight (`#7946`, `#7955`), Tier-3 SiteOracle (`#7960`), `OverlayDb` zero-atomic `same_store_as_weak` (`#7965`), doubled OOM-safe `FlatStateCache` (`#7967`), Wave-1 `always_active` pre-Merkle fix (`#7977`), pre-gate `prepare_finish` overlap + coalesced wave dispatch + archival RocksDB sidecar throttle (`#7978`, **16/16 paired wins: `-5.27%` `ccd16`, `-9.17%` `mask6t`, `p99 -6.42 ms`**), and **Seer-Lite + constrained-CPU `AutoUringBuffered` cold-feeder (`#7981`, `-12.21 ms` `SIGMA` `p99`)**.
  - **Live Labs impact (`4d1e88e6`):** `SIGMA` already beats Nethermind (`20.5 ms` avg / `36 ms` p95 vs NM `23.1 / 40 ms`, `50%` vs NM); `UTILITY` down to `14.7 ms` avg / `13 ms` p50 vs NM `12.7 / 12 ms` (`+2.0 ms` gap).
- [x] **Sub-1-Hour Cold Mainnet Snap Sync (`#7969` Phase 2.5 & `#7974` Phase 3, merged):** Eliminated RocksDB staging & mega-contract escalations with disk-backed sliding-window flat staging + direct 16-shard parallel EthrexDB v6 bulk build + `.lidx` → **`56m 49s` total (`55m 45s` to verified pivot, `2.73×` faster than `2h 35m` baseline) at `4.32 GiB` peak snap `VmHWM` (`-57%` vs Phase 2)**, `176/176` live tip `VALID`.
- [x] **Soundness P0 Sprint (`P0.G1`–`P0.G5`, `#7966`, `#7976`, `#7980`, `#7982`, merged):**
  - `P0.G1`: Mandatory `pr_soundness.yaml` PR CI (`45m` job budget).
  - `P0.G2`: `ethrexdb` enabled inside `soundness/Cargo.toml` + cross-backend metamorphic suite (`RocksDB == EthrexDB v6 == restart == reorg == build_payload == stateless`).
  - `P0.G3` (`#7966`): 6-dimension optimization-independence correctness matrix (faulty/stale hints, concurrency/single-flight, cache states, cancellation, reorgs, local I/O fault vs consensus-invalid distinction).
  - `P0.G4` (`#7980`): Real hybrid OS `SIGKILL` crash-recovery (`mid-commit`, `mid-reorg` Prague/Amsterdam), corrupt `.lidx`/`.sflt`/`.sflt.tmp` fail-closed verification, and 7-mutation invalid-block parity.
  - `P0.G5` (`#7982`): Real production 6-peer RLPx Snap Sync metamorphic equivalence (`Full Sync RocksDB == Full Sync EthrexDB v6 == Snap Sync EthrexDB v6 + .lidx + CodeSlab + healing + cold restart + Block-STM + stateless + deep reorg + Amsterdam BAL Snap/2 + Byzantine proof rejection`, `7.0s` runtime).
- [ ] **In Flight — Final Soundness P0 (`P0.G6`) & Legacy Reorg PR (`#7933`):** `P0.G6` full-block multi-tx & mutated-invalid differential verification against independent `revm` oracle (`serial LEVM == EthrexDB v6 == Block-STM == build_payload == stateless == revm`), plus closing remaining RocksDB/FCU items from `PR #7933`.

### Active Performance Backlog: Closing the Final `+2.0 ms` on `UTILITY` & Dominating `SIGMA`

#### 1. EthrexDB `B1–B5` (Active in `lambdaclass/ethrexdb` — `-1.5 to -2.5 ms` warm Merkle drain + `-110s` Snap Sync)
- [ ] **B1 (`-0.8 to -1.2 ms`):** Fix dead `warm_pref_skip` (`0/100` warm blocks because `WARM_LOW_MISS_MAX_PAGES = 12` trips on OS page-cache hits `leaf_io_pg ~ 573`, paying `coloc_us + stor_p_us = 0.91–1.16 ms` / `p95 2.7–4.1 ms` on every warm block) — gate on actual I/O latency / slow-read rate.
- [ ] **B2 (`-0.3 to -0.6 ms`):** Optimize `collect_l3_overrides` (`#1` hottest function on `merkle-coord` at `16.2%` cycles + `1.8%` Core-0 `drop_slow`) via scratch-buffer reuse and eliminating redundant allocs/clones.
- [ ] **B3 (`-0.4 to -0.8 ms`):** Cut `v4p_us` (`478 µs`) + `PreIndexedBlockUpdate` (`403 µs`) RAM shuffling and route more Keccaks from `hash_single_v4` (`16.6%` cycles) into AVX2/AVX-512 `hash_batch_v4` (`1.2%`; diagnose `stor_d3_splits = 0`).
- [ ] **B4 (`-0.8 to -1.5 ms` on 1–4 GiB budgets):** Carve a bounded `HotStorageBucketCache` (`~64 MiB` inside existing budget, `0` net RSS increase) instead of `0 MB` on 1 GiB caches (`~44 MiB` yields `510–570` hot hits/block).
- [ ] **B5 (Snap Sync `-110s`):** Parallelize `verify_inline_merkle_v2()` across worker threads (`130.8s → ~15–20s` with identical verification invariants).

#### 2. Live Labs Forensic Gaps `A–D` (Active `ethrex`-Side Perf Sprint on `concrete-ci2`)
- [ ] **Gap A — High Tx-Count & Single-Contract Burst Cliff (`NON_OPCODE_GAS +1.52 ms` vs NM `0.00 ms`):** On `SIGMA`, `0–350` txs beats NM by `-1.45 ms`, while `500+` txs loses by `+2.81 ms` (`+4.3 ms` swing); on `UTILITY`, `45M+` gas loses by `+3.82 ms` (e.g., `1,100+`-tx blocks with `700+` txs hitting one contract). Attack per-tx setup/validation/`ecrecover`/receipt overhead and Warmer/Block-STM conflict thrashing on single-contract bursts.
- [ ] **Gap B — Giant Sequential Single-Tx Cold-Read Outliers:** Eliminate tail blowups on multi-million-gas sequential txs (e.g., `blk 26644246`: `2` txs = `10.7M` gas, `70 ms` vs NM `19 ms` / Reth `18 ms`) caused by Warmer/main-thread collision, duplicated execution, or unbatched cold `SLOAD` stalls (`SLOAD` NNLS `+3.36 ms`).
- [ ] **Gap C — DeFi Callback / Uniswap-v4 Chains (`TLOAD +1.11 ms`, `RETURNDATACOPY +0.68 ms`, `CALL +0.20 ms`):** Profile and optimize deep sequential `CALL -> TLOAD -> SLOAD -> SSTORE -> RETURNDATACOPY` callback paths in LEVM & Warmer.
- [ ] **Gap D — High Blob-Count Contention on `SIGMA` (`11+` blobs `+2.46 ms` vs `-0.90 ms` on `1–5` blobs):** `kzg_verify_limiter()` (`crates/blockchain/blockchain.rs:356`) allows `(effective_fast_cpus() / 2).clamp(1, 4)` = **3 of 6 cores (50%!)** on `SIGMA` to run background P2P C-KZG FFI verification concurrently with `engine_newPayload` with zero pause gate.

#### 3. Multi-Core Pool Consolidation & `spawned` Control-Plane Coordination Sprint *(Execute right after `B1–B5` + `A–C` land; strictly `AB/BA`-measured step-by-step on `concrete-ci2` + Labs!)*
Today `ethrex` spawns **6+ separate, uncoordinated thread pools** (`global` Rayon, `read-ahead`, `wave2`, `bal-warm`, `background-io`, `ethrexdb` Merkle workers, Tokio multi-thread + `spawn_blocking`, `KzgVerifyLimiter`, RocksDB sidecar, `AutoSfltCoordinator` — `~25–35` runnable threads on 6c `SIGMA`, `~45–60` on 16c `UTILITY`). **Architectural boundary (per `soundness/ROADMAP.md` Rule 2):** keep the `15 ms` hot execution path completely actor-free and direct, while coordinating all control-plane & background work via `spawned`.
- [ ] **MC-1 — `newPayload`-Active Priority Fence & `spawned` Background Coordination (Highest ROI, zero risk):** Introduce a lightweight `AtomicBool`/`Notify` `new_payload_active` gate so `KzgVerifyLimiter`, `AutoSfltCoordinator`, P2P/RPC background tasks, and archival maintenance (coordinated cleanly via `spawned` — also expanding deterministic `#[cfg(spawned_sim)]` VOPR coverage!) automatically yield starting new heavy CPU bursts during the `~15 ms` `newPayload` window (`0.12%` of a 12s slot).
- [ ] **MC-2 — Consolidate Overlapping Execution/VM Rayon Pools into a Phase-Aware Worker Budget:** Collapse the 5+ separate Rayon pools (`global`, `read-ahead`, `wave2`, `bal-warm`, `background-io`) into a single core-budgeted worker architecture (never oversubscribing physical cores) with clean **Phase 1 (`Execution/Warmer`) → Phase 2 (`100% Merkle Drain`)** handoff, cutting CFS context switches, L1/L2/L3 thrashing, and per-thread stack/jemalloc-arena RSS.
- [ ] **MC-3 — `sched_getaffinity`-Safe L3/CCD Locality & Non-SMT Physical-Core Separation:** Strictly respecting container `cpuset` (`sched_getaffinity`), keep `block_executor` and `merkle-coord` on **distinct physical cores** (never SMT siblings) within the **same L3 cache / CCD** alongside Warmer workers so `WarmedTxs`, `FlatStateCache`, and `AccountUpdate` handoffs stay in shared L3 (`~10 ns`) instead of crossing CCDs (`~100 ns`). Ship only if paired `AB/BA` wins cleanly on both `ccd16` and `mask6t`.
- [ ] **MC-4 — Bounded Hot-Worker Active-Block Spin (`~100–200 µs`):** Strictly while `new_payload_active` is set, allow Merkle/execution workers a tiny bounded spin before sleeping into kernel `futex_wait` to eliminate `30–100+ µs` wakeup jitter at `session.finish()` without burning idle CPU between blocks.

#### 4. Post-Concurrency Research Queue *(Execute AFTER `MC-1..MC-4` clean Rayon / `spawned` boundary; every item strictly `AB/BA`-measured)*
1. **[ ] `R1` — Caladan (OSDI '20) / Shenango (NSDI '19) Cooperative Latency-vs-Batch Scheduling:** Extend `MC-1` into microsecond-level core borrowing between latency-critical `engine_newPayload` (`15 ms`) and batch background tenants (`KzgVerifyLimiter`, P2P/RPC, `.sflt`, compaction) via one unified scheduler/fence instead of Linux CFS time-slicing.
2. **[ ] `R2` — Block-STM v2 Push-Based Dependency Validation + Conflict-Chain Partitioning (Aria VLDB '20 / Bohm SIGMOD '15):** Directly attacks Gap A (`700+` txs hitting one hot contract): pipeline same-recipient conflict chains onto 1 dedicated worker with push-based dependency tracking while keeping all remaining cores executing independent txs with zero wasted aborts.
3. **[ ] `R3` — Runahead Execution (HPCA '03) → `KECCAK256`-Triggered Async Storage Prefetch:** Directly attacks Gap B (giant single-tx cold `SLOAD` stalls like `blk 26644246`): speculatively feed 64-byte `KECCAK256(key || base_slot)` mapping-key outputs into async `io_uring` `IraReadArena` prefetches ahead of `SLOAD` — zero JIT, zero coroutines, zero hardcoded addresses.
4. **[ ] `R4` — Mempool Verified-Sender Reuse + Batch `secp256k1` Recovery (Montgomery's Trick):** Directly attacks `NON_OPCODE_GAS` (`+1.52 ms` on `500–1,185`-tx blocks): reuse cryptographically verified `(tx_hash -> recovered_sender)` from mempool on `newPayload` (eliminating ~60–85% of redundant `ecrecover`s) and batch field inversions via Montgomery's trick for uncached builder bundles.
5. **[ ] `R5` — Deferred Commutative Delta Writes (Aptos Aggregators / Silo SOSP '13):** Model pure additive accumulators (`coinbase.balance`, fee collectors, gas refunds) as deferred deltas to eliminate false write-write conflicts across parallel txs.

#### 5. Concrete Ordered Execution Sequence
1. **[In Flight] Land `ethrexdb` `B1–B5` (Astra) + `ethrex` Labs Gaps `A–C` (`6b029657`)** → pin, `AB/BA`-verify on `concrete-ci2`, ship to Labs to flip `UTILITY` to `#1` (`65–75%+` winrate alongside `SIGMA`).
2. **[In Flight] Land Snap Sync Phase 4c (`2bfa7183`, sub-40m) + `ethrexdb` `B5` (`-110s`)** → drive cold Mainnet Snap Sync toward `~25–35 min` at `<= 5.2 GiB` peak `VmHWM`.
3. **[In Flight] Land Soundness `P0.G6` (`f936cfe8`, `revm` multi-tx & invalid-block diff)** → completes **100% of P0 Soundness**.
4. **[Next] Ship `MC-1`: `newPayload`-Active Priority Fence & `spawned` Background Coordination** (immediately fixes Gap D `SIGMA` `11+`-blob KZG core theft).
5. **[Next] Ship `MC-2`: Consolidate the 5+ Overlapping Rayon/VM Pools** into a single core-budgeted, phase-aware `Execution/Warmer -> Merkle Drain` pool (keeping the hot path actor-free).
6. **[Next] Measure & Ship `MC-3` (L3/CCD non-SMT locality) & `MC-4` (`~150 µs` active-block spin)** — keep only what wins cleanly on paired `AB/BA` (`ccd16` & `mask6t`).
7. **[After Concurrency Boundary] Execute Research Queue `R4` (mempool sender reuse + batch `secp256k1`) → `R2` (Block-STM v2 / conflict-chain partitioning) → `R3` (`KECCAK256` runahead prefetch) → `R5` (commutative deltas) → `R1` (Caladan microsecond core borrowing)**, strictly `AB/BA`-gated.
8. **[Hygiene / Config] Typed `ethrex.toml` Config File (`--config`) & Final Env-Var Elimination (`Wave C`)** — replace remaining operational/tuning env vars with a single validated, documented TOML config file (keeping only standard CLI flags + emergency escape hatches).
9. **[Parallel P1 Soundness]** Alive2/Kani bounded SMT proofs (`basic_block.rs`, `u256_div.rs`, `bn254`) + 24/7 VOPR seed daemon + live Mainnet shadow-diff canary (`geth`/`reth`).
10. **[Stage 2 / Post-BAL]** Complete RocksDB removal (`Wave A`, `~130 GiB`, single-DB atomic `RootPage`) → EIP-7928 BAL Whole-Block Planner & `Wave B` pre-BAL heuristic deletion.

### Next Highest-ROI Soundness Milestones (Post-`P0.G5`)
See [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) for the full TigerBeetle / Jepsen / CockroachDB parity scorecard and [`soundness/PAPERS.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/PAPERS.md) for the bibliography:
1. **[x] Required PR CI (`P0.G1`), EthrexDB Cross-Backend Metamorphic (`P0.G2`), 6-Dim Optimization Independence (`P0.G3`), Real OS `SIGKILL` Crash-Recovery (`P0.G4`), Snap Sync Metamorphic (`P0.G5`) — ALL MERGED.**
2. **[In Flight] `P0.G6` Multi-Tx & Mutated-Invalid Full-Block Differential Verification vs `revm` (Final P0):** `serial LEVM == EthrexDB v6 == Block-STM == build_payload == guest-program stateless == revm` on multi-tx state dependencies & invalid-block rejections.
3. **[P1] Alive2-Style Bounded SMT Translation Validation:** Z3/Kani proofs for LEVM Compiled Basic-Block IR peepholes (`basic_block.rs`: ordered stack semantics, exact gas, peak stack, bailout parity) + custom arithmetic (`u256_div.rs`, `bn254` Barrett).
4. **[P1] 24/7 Nightly VOPR Seed Sweeps + Live Mainnet Shadow-Diff Canary:** 10,000+ seeds/night VOPR sweeps auto-saving shrunk failing seeds as permanent regression tests (expanding `spawned_sim` coverage alongside `MC-1` control-plane coordination) + live Mainnet Shadow-Diff Canary (`serial == Block-STM == guest-program-v2 stateless == geth/reth`).

- **Codex Perf-Papers Soundness & Mainnet-ROI Decision (external audit):**
  - **SHIPPED (#1):** **Ira Shared Physical Read Arena** (*Ira*, USENIX Security '26) on EthrexDB v6 (`#7946`, `#7955`, `#7981`) + execution/duplicate-page attribution telemetry.
  - **SKIP / REJECT for L1:** Coroutine-interleaved EVM (CoroBase VLDB '21 — keep LEVM synchronous; only borrow AMAC PVLDB '15 lookup interleaving inside `ethrexdb`), Whole-contract Register-IR LEVM (VEE '05 — unsafe/DoS-prone on untrusted bytecode & hurts L1i/ITTAGE), General Forerunner trace specialization (SOSP '21 — defer, telemetry only), and QMDB live-state redesign (`arXiv:2501.05262` — incompatible with Hexary MPT & `.lidx` is already `394 MiB` vs QMDB's `4.6 GiB`).

### 5-Phase Execution Plan

| Phase | Track | Status & Targets |
| :--- | :--- | :--- |
| **Phase 1** | Storage Rollout, P0 Soundness & Sub-1h Snap Sync | **DONE!** EthrexDB v6 live on Labs (`SIGMA` & `UTILITY`, `171–174 GiB`, `0` OOMs) + Soundness `P0.G1`–`P0.G5` merged (`#7966`, `#7976`, `#7980`, `#7982`) + Snap Sync Phase 3 **`56m 49s` @ `4.32 GiB`** (`#7974`). |
| **Phase 2** | Dominant #1 Labs Winrate (`B1–B4` + Gaps `A–D` + Multi-Core Coordination) | **IN FLIGHT!** `SIGMA` already #1 vs NM (`20.5 vs 23.1 ms`); close final `+2.0 ms` on `UTILITY` via `ethrexdb` `B1–B4` (`-1.5 to -2.5 ms`), `ethrex` Gaps `A–D` (`500+` txs, giant single-tx, DeFi, KZG), and **Multi-Core Sprint `MC-1..MC-4`** (pool consolidation + `spawned` control-plane coordination + `newPayload` fence) → target **`65–80%+` #1 winrate on BOTH `SIGMA` & `UTILITY`**. |
| **Phase 3** | Sub-30m Snap Sync (`Phase 4c` + `B5`) & Soundness `P0.G6` / P1 | **IN FLIGHT!** Live Stopwatch #4c (`8535448`) targeting **sub-40m** `ethrex`-only (`<= 5.2 GiB` `VmHWM`) + `ethrexdb` `B5` parallel `verify_inline_merkle_v2()` (`-110s`) → **`~25–35 min`** cold Mainnet + Soundness `P0.G6` (`revm` multi-tx/invalid diff) + P1 Kani/SMT proofs & `spawned` watchdog. |
| **Phase 4** | Pure-Rust Storage Engine & Hardware Power-Loss Chaos | Complete RocksDB removal (`ethrexdb` Stage 2 pure-Rust static files + EIP-4444 + compressed `CodeSlab` → `~130 GiB` disk + single-DB atomic `RootPage`) + `1,000`-cycle real power-loss chaos (`SIGKILL` / `dm-flakey`) + **Wave A Deletions & Cleanup**. |
| **Phase 5** | EIP-7928 Whole-Block Planner & 24/7 VOPR | **EIP-7928 BAL Whole-Block Planner** (`~3–5 ms` blocks / `5–10+ Gigagas/s`, backed by `prepare_reads` direct-`StateView`) + **24/7 `ethrex` TigerBeetle-Style VOPR (`--cfg spawned_sim`)** + **Wave B Post-BAL Cleanup**. |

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

### Wave C — Typed Config File (`ethrex.toml`) & Final Env-Var Elimination
- Already pruned **29 experimental `ETHREXDB_*` env vars** (`42 → 13`, `#7968`).
- **Next:** Replace the remaining operational and tuning environment variables (`ETHREX_*`, `ETHREXDB_*`, cache/pool/I/O knobs) with a single validated, typed **`ethrex.toml` config file (`--config`)** with clean sane defaults (auto-tuned from cgroup RAM & `effective_fast_cpus()`), removing temporary A/B toggles promptly once graduated or retired so operators never have to manage a zoo of env vars.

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
