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
| **1. Storage & EthrexDB v6 Rollout** | **LIVE on Eth PandaOps Labs** (`SIGMA` 6c/32 GiB & `UTILITY` 16c/64 GiB k3s pod running `ethrexdb v6 + .lidx + .sflt` at **`171–174 GiB`** total Mainnet datadir, `0` OOMs; `UTILITY` upgraded to `16 GiB` page cache + `4 GiB` `FlatStateCache` + `-40` RocksDB `io_uring` rings in `#7987`; `ethrexdb bc4ee89` warm anchor skips + 1 GiB bucket cache in `#7986`; `ethrexdb 4b852e2` `-25.5%` snapshot verify merged in `#8003`). **Next:** Close the remaining warm Merkle drain (`2.35 → <1.3 ms` via `ethrexdb#8` early storage rows + generic dirty-slot large-subtree parallelism) + **Wave A complete RocksDB removal** (`ChainHistoryStore` Stage 1 merged in `#7998` → Stage 2 pure-Rust static files, `~130 GiB`, single-DB atomic `RootPage`). | `lambdaclass/ethrexdb` `ROADMAP.md`, [`docs/research/instant_sync_and_local_fork.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/instant_sync_and_local_fork.md) |
| **2. Speculative Parallel Execution, Pure-Rust LEVM & Multi-Core Coordination** | **Live Labs (`0e0580fa` `MC-2`):** **`SIGMA` dominates #1** (`-2.0 to -6.5 ms` faster than Nethermind, `55–73%` W+T vs NM, `71–85%` W+T vs Reth); **`UTILITY` rolled onto `MC-2` at `01:01Z`** (already `+0.96 ms` & #1 on `p95` on prior `42651668`), with `7656214b` (`#7997` Core-0 yield + `R4` + `#8001` `R1`) building right behind. **In flight:** `not_ready` exec misses (`16–21%` of txs eating `85–90%` of Core-0 `exec_ms`!) → **EIP-7928 BAL Whole-Block Planner** (`~3–5 ms` / `5–10+ Ggas/s`). | [5-Phase Execution Plan](#5-phase-execution-plan) |
| **3. Block Production & Stateless Proving Parity (P0 Pillar)** | Live Mainnet stateless proving workload (~20% Mainnet block-proving share reported operationally; auditable public telemetry tracked in `P4.4`). Maintain bit-identical **P0 parity** across `build_payload ≡ sequential import ≡ parallel BAL/Block-STM ≡ witness generation & guest-program stateless validation`, including competing-payload isolation, invalid-tx mempool eviction, EIP-4844/EIP-7702/system calls/withdrawals, and reorgs. | [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) (`P0.A5`, `P0.A8`, `P3.2-vopr`) |
| **4. Soundness, Formal Verification & VOPR** | **100% of P0 (`P0.G1`–`P0.G6`) + `P1.G1` + `P1.G2` MERGED on `main`** (`#7966`, `#7976`, `#7980`, `#7982`, `#7985`, `#7989`, `#7996`: mandatory PR CI, cross-backend metamorphic, 6-dim optimization independence, real OS `SIGKILL` crash-recovery, 6-peer RLPx Snap Sync metamorphic, 6-way multi-tx & mutated-invalid diff vs `revm`, bounded arithmetic + Alive2-style BB-IR/TCO translation validation, and 5-phase VOPR delta-shrinker + parallel seed-sweep corpus + `MC-1`/Snap fault-injection). **Next:** Live Mainnet shadow-diff canary + hardware power-loss chaos. | [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md), [`soundness/CHANGELOG.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/CHANGELOG.md) |
| **5. Sub-25m Snap Sync, `ethrex fork` & Instant Witness Sync** | Cold Mainnet Snap Sync driven from **`2h 35m` → `56m 49s` (`#7974`) → `49m 48s` (`47m 25s` activated, `4.08 GiB` `VmHWM`, `171 GiB` disk, `#7992` merged!)** — **3.1× faster!** **In flight:** Phase 4.5 (`#4g` targeting `~40–42 min` via async `flush_all_cfs` `-1m 23s` + `T+0..5m` peer ramp) → **Phase 5 (`~20–25 min`:** `150–200` pipelined snap peers, overlapped bytecodes, pipelined per-shard EthrexDB v6 build + `ethrexdb#5` `-25.5%` verify). **Post-Wave-A Flagships:** `ethrex fork --attach` → `ethrex fork --instant` → `ethrex --syncmode witness` + Single-Binary Pi/Laptop Mainnet. | [5-Phase Execution Plan](#5-phase-execution-plan), [`docs/research/instant_sync_and_local_fork.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/instant_sync_and_local_fork.md) |

### Recently Shipped Milestones & In-Flight Work (Updated at `7656214b`, 2026-12-16)
- [x] **Wave 1–1.5 Soundness & Mega-Batch #3/#4 (`#7930`–`#7940`):** Standalone `soundness/` workspace, TLC + Rust BFS (`52.2M` states), Miri torture + `RETURNDATACOPY` fix, Witness RPC hardening (`#7934`), TigerBeetle-style deterministic VOPR (`#7939`), LEVM Compiled BB-IR + TCO fusions + Block-STM speculative reuse + `-41` net `unsafe` (`#7940`).
- [x] **EthrexDB v6 + `.lidx` + `.sflt` Production Rollout & Execution Sprint (`#7946`–`#8003`):**
  - Default EthrexDB v6 backend live on **both** Eth PandaOps Labs tiers (`SIGMA` 6c/32 GiB & `UTILITY` 16c/64 GiB pod, `171–174 GiB` total Mainnet DB, `0` OOMs).
  - Pinned **`ethrexdb bc4ee89`** (`#7986`: `100/100` warm Merkle anchor skips + bounded 1 GiB `HotStorageBucketCache` + parallel `verify_inline_merkle_v2`) & **`ethrexdb 4b852e2`** (`#8003`: `-25.5%` snapshot verification `64.15 → 47.77s`), and pruned **29 experimental `ETHREXDB_*` env vars** (`42 → 13`, `#7968`).
  - Shipped **`IraReadArena`** + single-flight (`#7946`, `#7955`), Tier-3 SiteOracle (`#7960`), `OverlayDb` zero-atomic `same_store_as_weak` (`#7965`), doubled OOM-safe `FlatStateCache` (`#7967`), Wave-1 `always_active` pre-Merkle fix (`#7977`), pre-gate `prepare_finish` overlap + coalesced wave dispatch + archival RocksDB throttle (`#7978`), Seer-Lite + constrained-CPU `AutoUringBuffered` cold-feeder (`#7981`), **`UTILITY` `16 GiB` page cache + `4 GiB` `FlatStateCache` + `-40` RocksDB `io_uring` rings + `MC-1` `newPayload` KZG priority fence (`#7987`)**, **Two-Stage Warm Head Window + low-core KZG cap (`#7988`)**, **Tier-3 cold-block discovery collapse fix (`#7990`)**, **SIMD `newPayload` `tx_hash` + `OrderedTrie` (`#7991`)**, **`MC-2` thread-pool consolidation (`#7993`, `-17`/`-7` threads, `ccd16 11.67 ms`, `mask6t 17.36 ms`)**, **`run_merkleization_v2` Core-0 preemption fix + `R4` protected-tier mempool sender reuse + parallel tail receipts (`#7997`, `mask6t 6/6w -0.74 ms`, `ccd16 5/6w -0.31 ms`)**, **`R1` wait-free `NewPayloadPriorityFence` (`#8001`)**, **Wave A Stage 1 `ChainHistoryStore` (`#7998`)**, **EIP-8141 `RECEIPTS_V2` deferred-flush fix (`#7999`)**, and **Wave C Step 1 typed `ethrex.toml` `--config` (`#8002`)**.
- [x] **Sub-50-Minute Cold Mainnet Snap Sync (`#7969` → `#7974` → `#7992` Phase 4 + `#8003` verify, merged):** Disk-backed sliding-window flat staging + direct 16-shard parallel EthrexDB v6 bulk build (`2.23M slots/s`) + batched parallel `verify_inline_merkle_v2` + 4 pivot/publication reliability fixes → **`49m 48s` (`47m 25s` activated, `41m 29s` pure work, `3.1×` faster than `2h 35m` baseline) at `4.08 GiB` peak snap `VmHWM` and `171 GiB` disk**.
- [x] **Soundness P0 (`P0.G1`–`P0.G6`) + `P1.G1` + `P1.G2` (`#7966`, `#7976`, `#7980`, `#7982`, `#7985`, `#7989`, `#7996`, ALL MERGED):**
  - `P0.G1`–`P0.G5`: Mandatory PR CI, cross-backend EthrexDB metamorphic, 6-dim optimization-independence matrix, real OS `SIGKILL` crash-recovery + corrupt sidecar fail-closed, 6-peer RLPx Snap Sync metamorphic equivalence.
  - `P0.G6` (`#7985`): Full-block multi-tx (192 Prague+Osaka txs) & 21-case mutated-invalid 6-way differential verification vs **`revm 43.0.3`**.
  - `P1.G1` (`#7989`): Bounded arithmetic proofs (`u256_div`, Knuth-D witnesses, BN254 Barrett, 3-way `CLZ`/`SDIV`/`SMOD`/`EXP`) + Alive2-style 4-way non-TCO / 3-way TCO LEVM BB-IR translation validation + 5 optional Kani CBMC harnesses.
  - `P1.G2` (`#7996`): 5-phase delta-minimization VOPR auto-shrinker + 6 checked-in deterministic corpus fixtures + parallel multi-seed sweep runner + `MC-1` KZG priority fence & Snap Sync Phase 4 fault-injection coverage.
- [ ] **In Flight (Active Sprints):**
  - **`not_ready` execution misses (`ba9aee4e`):** Dissecting & eliminating the `16–21%` `not_ready` txs responsible for **`85–90%` of ALL Core-0 `exec_ms`**.
  - **Snap Sync Phase 4.5 Stopwatch `#4g` (`2bfa7183`):** Async `flush_all_cfs()` (`-1m 23s`) + fast `T+0..5m` peer ramp targeting **`~40–42 min`**, followed by **Phase 5 (`~20–25 min`)**.
  - **Wave C Step 2 + `ethrex doctor` (`6b029657`):** Migrating the remaining 13 `ETHREXDB_*` + 4 self-heal vars into typed `[storage.ethrexdb]` & `[storage.self_heal]` sections of `ethrex.toml` + non-destructive `ethrex doctor` CLI.
  - **EthrexDB `< 1.3 ms` warm 16-core drain (Astra Codex):** `ethrexdb#8` early known-generation storage row build + generic dirty-slot-based large-subtree parallelism (zero contract-specific logic!).

### Active Performance Backlog: Closing the Final `+2.0 ms` on `UTILITY` & Dominating `SIGMA`

#### 1. EthrexDB `B1–B5` (Active in `lambdaclass/ethrexdb` — Closing Remaining `2.35 → <1.5 ms` Warm Drain + `-25.5%` Verify)
- [x] **B1 (`#7986`, `ethrexdb bc4ee89`):** On-demand warm Merkle anchor resolution (`warm_pref_skip 0/100 → 100/100`, anchor prep `412 → 0 µs`, anchor wave `723 → 0 µs`, co-location `262 → 0 µs`).
- [x] **B4 (`#7986`, `ethrexdb bc4ee89`):** Bounded `64 MiB` `HotStorageBucketCache` on 1 GiB budgets (`0` net RSS increase).
- [x] **B5 (`ethrexdb bc4ee89` + `4b852e2` `#5`):** Parallelized `verify_inline_merkle_v2()` (`130.8s → 64.15s → 47.77s`, `-63%` total!).
- [ ] **B2/B3 (`ethrexdb#7` `perf/incremental-index`, active):** Eliminate the `819 µs` pre-Merkle serial barrier inside `finish()` (`589 µs` shard dispatch/indexing/replies + `230 µs` parent lookup/overlay setup) + cross-owner SIMD batching of small v6 contracts + speculative child reuse to drive 16c warm drain `< 1.5 ms`.

#### 2. Live Labs Forensic Gaps `A–D` & `not_ready` Execution Misses
- [x] **Gap B (`#7990`, merged):** Eliminated the `+30–50 ms` Tier-3 `ReadAhead` cold-block discovery tail collapse (`0/12` collapses, `SIGMA p99 -8.09 ms`, `-29.6 ms` on `blk 26539896`).
- [x] **Gap D (`#7987` + `#7988`, merged):** `MC-1` `newPayload`-active priority fence on `KzgVerifyLimiter` + low-core KZG cap (`1` permit on 6c `SIGMA`) + `UTILITY` `16 GiB` page cache / `4 GiB` `FlatStateCache` / `-40` RocksDB `io_uring` rings.
- [x] **Gap A Part 1 (`#7988`, `#7991`, `#7997`):** Two-Stage Warm Head Window, SIMD `newPayload` `tx_hash` + `OrderedTrie` (`-22%..-50%`), `run_merkleization_v2` Core-0 preemption fix (`-0.74 ms` `mask6t`, `-0.95 ms` high-tx), `R4` protected-tier mempool sender promotion, parallel tail receipts.
- [ ] **Gap A/C Part 2 (`not_ready` Execution Misses — ACTIVE):** Mainnet 128-block forensics on `0e0580fa` proved `reused` hits (`72–76%` of txs) cost only `0.68–1.25 ms/blk`, while **`not_ready` (`16–21%` of txs) consumes `85–90%` of ALL Core-0 `exec_ms`!** Dissecting and eliminating the top `not_ready` root causes directly closes the `50–60M` gas full-block gap.

#### 3. Multi-Core Pool Consolidation & `spawned` Control-Plane Coordination Sprint
- [x] **MC-1 (`#7987`, `#7996`, merged):** `newPayload`-active priority fence on `KzgVerifyLimiter` (`200 ms` anti-starvation cap, unwind-safe RAII, fault-injection verified).
- [x] **MC-2 (`#7993`, merged):** Consolidated overlapping execution/VM Rayon pools (`-17` threads on 16c `UTILITY`, `-7` on 6c `SIGMA`, dead EthrexDB `merkle-worker-*` removed, `receipts-par-*` → single lazy parked `receipts-helper`, lazy RocksDB `shard-read` `io_uring` gating; **`ccd16 11.67 ms` `4/4w`, `mask6t 17.36 ms`, `buf_cold_mask6t p99 -5.55 ms`**).
- [x] **MC-3 / MC-4 (Audited & Core-0 Yield Shipped in `#7993` + `#7997`):** Explicit spin-loops verified bounded (`64` iters / `5 µs`); `run_merkleization_v2` Core-0 preemption exclusion captured in `#7997`.

#### 4. Post-Concurrency Research Queue (Honest Empirical Verdicts + Active Items)
1. **[x] `R1` (`#8001`, merged) — Wait-Free `NewPayloadPriorityFence`:** Extended `MC-1`'s `new_payload_active` fence (`fetch_add`/`fetch_sub`, `0` locks/syscalls on `newPayload`) to `AutoSfltCoordinator`, FCU pool maintenance, datadir size sampler, and RocksDB metrics collector (`200 ms` anti-starvation cap) + fixed pre-existing `RECEIPTS_V2` deferred-flush `encode_storage()` bug (`#7999`).
2. **[x] `R4` (`#7997`, merged) — Mempool Protected-Tier Verified-Sender Reuse + Ascending `ecrecover`:** Shipped in `#7997` (`0 P0 / 0 P1 / 0 P2`); evaluate Montgomery batch `secp256k1` only if uncached builder-bundle `ecrecover` remains measurable.
3. **[Active] `not_ready` Execution Miss Elimination (`R2` successor):** Attack the `16–21%` `not_ready` txs responsible for `85–90%` of Core-0 `exec_ms` (note: naive single-contract Wave-1 skipping was honestly ablated & rejected because Wave-1 prefetches disjoint `balances[sender_i]` slots in parallel).
4. **[Retired / Empirically Disproven] `R3` (`KECCAK256` Runahead Prefetch) & `R5` (Commutative Delta Writes):** Real 128-block Mainnet forensics proved `99.0–99.4%` of `KECCAK256 -> SLOAD` pairs execute `< 5 µs` apart (`0.03–0.08 ms/blk` lead time) and pure monotonic additive storage slots cap at `< 0.15–0.20 ms/blk` (`coinbase`/ETH balances are already `0` conflicts). Both discarded cleanly with zero code bloat.

#### 5. Concrete Ordered Execution Sequence
1. **[Active] Hit #1 / 90% Winrate on BOTH Labs Tiers (`SIGMA` & `UTILITY`):** Roll out `42651668` (`#7990`–`#7992`), `0e0580fa` (`#7993` `MC-2`), `#7997` (`merkle-coord` Core-0 yield + `R4`), `not_ready` miss elimination, `R1` background fence, and Astra's `ethrexdb#7` (`< 1.5 ms` warm 16c drain).
2. **[Active] Drive Cold Mainnet Snap Sync to `~20–25 min`:** Finish Phase 4.5 (`#4g`, `~40–42 min`: async `flush_all_cfs` `-1m 23s` + `T+0..5m` peer ramp) + pin `ethrexdb 4b852e2` (`-25.5%` verify) → **Phase 5 (`~20–25 min`, 2× faster:** `150–200` pipelined snap peers, overlapped bytecodes during Storage, pipelined per-shard EthrexDB v6 build).
3. **[Active] Wave C (`ethrex.toml` `--config`, Env-Var Cleanup & `ethrex doctor`):** Land Step 1 typed `ethrex.toml` (`#8002`) → Step 2 migrate remaining 13 `ETHREXDB_*` + 4 self-heal env vars into typed TOML sections → ship one-command **`ethrex doctor`** (checks NVMe IOPS, `io_uring`, cgroup RAM/CPU, FDs, DB integrity, and generates a tuned `ethrex.toml` + JWT).
4. **[Active → Next] Wave A (Complete RocksDB Removal → Pure-Rust `~130 GiB` Single Binary) & Public Live Website Scoreboard:** Land Stage 1 `ChainHistoryStore` (`#7998`) → Stage 2 pure-Rust static history files + metadata KV → delete RocksDB C++ dependency completely → unlocks **Single-Binary Mainnet on Mini-PC / Raspberry Pi 5 (`< 4 GiB` RAM, `~130 GiB` NVMe, ~20m sync)** + launch the **Public Live `ethrex` Website Scoreboard** powered by real-time APIs:
   - **MPBC Builder Pipeline Showcase** ([live metrics](https://docs.blockspace.forum/mpbc/live-metrics#overview)): live 24h/30d Mainnet share (`~17–20%` of all Ethereum blocks validated `100%` by `ethrex`), cumulative blocks validated, and builder→MPBC→Mainnet pipeline diagram.
   - **Real-Time Eth PandaOps Labs Graphs (`SIGMA` & `UTILITY`):** live rolling 24h `ethrex` vs Nethermind/Reth/Geth/Besu (`mean`, `p50`, `p95`, `getBlobs`, Gigagas/s, winrate %).
   - **Real-Time ZK Proving (`ethrex-guest v2`):** live ZisK/SP1/OpenVM proving latency & cost (~90% Mainnet real-time on 1× RTX 5090, 100% on 2× RTX 5090s).
   - **Footprint, RPC & Snap Sync Card:** `171 → 130 GiB` disk (`6–8×` smaller), `4–8 GiB` RAM, `49m → ~20m` cold Snap Sync, `v34.0.0` fast RPC.
   - **Live Soundness & Formal Verification Status:** Lean 4 proofs, TLA+ `52.2M` states, nightly VOPR seeds run (`0` failures), 6-way `revm` diff, `unsafe` budget lock.
5. **[Post-Wave-A Flagship P1] `ethrex fork --attach`:** `~50 ms` zero-copy local authenticated Mainnet fork off an in-process running (or offline) `ethrex` node via `EthrexDB`'s existing `StateBranch` + `SimulationOverlay` + `ChainHistoryStore`, with `anvil_*`/`evm_*` drop-in Foundry RPCs & `ethrex profile <tx>` (see [`docs/research/instant_sync_and_local_fork.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/instant_sync_and_local_fork.md)).
6. **[Post-Wave-A Flagship P2] `ethrex fork --instant` & `Ethrex Streams` (`--stream`):** Zero-sync verified remote Mainnet forks (`eth_getProof` + `eth_getCode` → later P2P witnesses) + out-of-process, crash-isolated, reorg-aware binary block/receipt/log/state-diff streaming over Unix socket in any language (see [`docs/research/ethrex_streams.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/ethrex_streams.md)).
7. **[Post-Wave-A / BAL Flagship P3] `ethrex --syncmode witness`, EIP-7928 BAL Whole-Block Planner & Gigagas Testnet:** Witness-first stateless live execution + background Snap Sync → atomic EthrexDB v6 activation (shadow-verified on Mainnet first), paired with EIP-7928 BAL Whole-Block Planner (`~3–5 ms` / `5–10+ Ggas/s`), a public reproducible Gigagas BAL testnet, and Wave B pre-BAL heuristic deletion.

### Next Highest-ROI Soundness Milestones (Post-`P1.G2`)
See [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) for the full TigerBeetle / Jepsen / CockroachDB parity scorecard and [`soundness/PAPERS.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/PAPERS.md) for the bibliography:
1. **[x] 100% of P0 (`P0.G1`–`P0.G6`) + `P1.G1` + `P1.G2` — ALL MERGED (`#7966`, `#7976`, `#7980`, `#7982`, `#7985`, `#7989`, `#7996`).**
2. **[Next] Live Mainnet Shadow-Diff Canary & 24/7 Nightly VOPR Seed Daemon:** Run `10,000+` VOPR seeds/night auto-shrinking failures into `soundness/corpus/vopr/` + live Mainnet shadow-diff asserting `serial == Block-STM == guest-program stateless == geth/reth`.
3. **[Post-Wave-A] Hardware Power-Loss Chaos (`1,000`-cycle `SIGKILL` / `dm-flakey`)** on the single-DB pure-Rust storage stack.

- **Codex Perf-Papers Soundness & Mainnet-ROI Decision (external audit):**
  - **SHIPPED (#1):** **Ira Shared Physical Read Arena** (*Ira*, USENIX Security '26) on EthrexDB v6 (`#7946`, `#7955`, `#7981`) + execution/duplicate-page attribution telemetry.
  - **SKIP / REJECT for L1:** Coroutine-interleaved EVM (CoroBase VLDB '21 — keep LEVM synchronous; only borrow AMAC PVLDB '15 lookup interleaving inside `ethrexdb`), Whole-contract Register-IR LEVM (VEE '05 — unsafe/DoS-prone on untrusted bytecode & hurts L1i/ITTAGE), General Forerunner trace specialization (SOSP '21 — defer, telemetry only), and QMDB live-state redesign (`arXiv:2501.05262` — incompatible with Hexary MPT & `.lidx` is already `394 MiB` vs QMDB's `4.6 GiB`).

### 5-Phase Execution Plan

| Phase | Track | Status & Targets |
| :--- | :--- | :--- |
| **Phase 1** | Storage Rollout, 100% P0 + `P1.G1`/`P1.G2` Soundness & Sub-50m Snap Sync | **DONE!** EthrexDB v6 live on Labs (`171–174 GiB`, `0` OOMs) + 100% P0 (`P0.G1`–`P0.G6`) & `P1.G1`/`P1.G2` merged (`#7966`–`#7996`) + Snap Sync Phase 4 **`49m 48s` @ `4.08 GiB`** (`#7992`) + `MC-1`/`MC-2` merged (`#7987`, `#7993`). |
| **Phase 2** | Dominant #1 / 90% Labs Winrate (`SIGMA` & `UTILITY`) | **IN FLIGHT!** `SIGMA` already #1 (`-1.31 ms` vs NM, `54.3%` W+T); `UTILITY` closed to `+0.67 ms` (`p95 39 vs 40 ms` beating NM!). Landing `#7993` `MC-2`, `#7997` Core-0 yield + `R4`, `not_ready` miss elimination, `R1` background fence, and `ethrexdb#7` `< 1.5 ms` warm drain. |
| **Phase 3** | Sub-25m Snap Sync (Phase 4.5 → Phase 5) & `Wave C` `ethrex.toml` | **IN FLIGHT!** Phase 4.5 (`#4g` targeting `~40–42 min`) + `ethrexdb#5` (`-25.5%` verify) → **Phase 5 (`~20–25 min`:** `150–200` pipelined snap peers, overlapped bytecodes, pipelined shard build) + validated typed **`ethrex.toml` (`--config`)**. |
| **Phase 4** | Pure-Rust Storage Engine (Wave A RocksDB Removal) & Single-Binary Mainnet | Stage 1 `ChainHistoryStore` open (`#7998`) → Stage 2 pure-Rust static files + metadata KV → complete RocksDB removal (`~130 GiB`, single-DB atomic `RootPage`, **Single-Binary Mainnet on Mini-PC / Pi 5 `< 4 GiB` RAM**) + `1,000`-cycle hardware power-loss chaos. |
| **Phase 5** | Flagship Developer, Streaming & Stateless Products + EIP-7928 BAL | **`P1: ethrex fork --attach`** (`~50 ms` local authenticated fork off `StateBranch` + `SimulationOverlay` + Anvil/Foundry RPCs & `ethrex profile`) → **`P2: ethrex fork --instant` & `Ethrex Streams` (`--stream`)** (zero-sync verified remote fork + out-of-process reorg-aware Unix-socket event/diff feed) → **`P3: ethrex --syncmode witness`**, **EIP-7928 BAL Whole-Block Planner** (`~3–5 ms` / `5–10+ Ggas/s`), **Public Gigagas BAL Testnet**, and **Wave B Post-BAL Cleanup**. *(See [`docs/research/instant_sync_and_local_fork.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/instant_sync_and_local_fork.md) & [`docs/research/ethrex_streams.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/ethrex_streams.md).)* |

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
