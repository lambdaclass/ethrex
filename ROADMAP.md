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
| **1. Pure-Rust Storage & EthrexDB v6 (`2ad1b338`)** | **`v35.0.0` default cutover LIVE (`#8096`, `#8100`) & pinned to `ethrexdb 2ad1b338` (`#8106`)** — pulling in `ethrexdb#23` (`BlockJournal`), `#39` (prepared proofs + `CodeSlab` hardening), `#40` (`SimulationMerkleArena`), `#42` (upper state trie cache + SIMD split/leaf proofs + sorted batch reads), and **`#43` P0 formal soundness suite**. **Wave A RocksDB Removal Stages 1–3b ALL MERGED** (`#7998`, `#8010`, `#8033`, `#8050`, `#8104` disk-backed immutable SST index + Manifest v3, `#8105` pure-Rust `SIGKILL`/equiv/SST soundness). **Next:** **Wave A Stage 3c** (48h live Mainnet Snap Sync + Labs burn-in on `--storage-backend ethrexdb-pure`, decouple `ethrexdb` feature from `rocksdb`/`librocksdb-sys`, flip default sidecar, delete RocksDB) + wire `ethrexdb 2ad1b338` fast proof/read paths into RPC & L2 `BlockJournal`. | `lambdaclass/ethrexdb` `ROADMAP.md`, [`docs/research/instant_sync_and_local_fork.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/instant_sync_and_local_fork.md) |
| **2. Speculative Parallel Execution, Fast RPC & EIP-7928 BAL** | **Amsterdam scheduled on Mainnet (`#8018`)**; `not_ready` launch/mid-window starvation fixed (`#8006`), tail-monster sender recovery parallelized (`#8031`), rollout spike eliminated (`#8040`), jemalloc THP enabled (`#7789`), **`1.5×–3.9×` RPC speedup (`#8030`)**, `eth_simulateV1` accelerated via `SimulationMerkleArena` (`#8090`), and reproducible **`ethrex-gigagas-bench` merged (`#8055`:** **10.37 Ggas/s** exec-only / **4.01 Ggas/s** full import on on-disk EthrexDB v6). **Next:** Wire remaining `ethrexdb 2ad1b338` fast proof/read paths (`eth_getProof`, `eth_call`, batch reads) + graduate `ethrex-gigagas-bench` into the deterministic **EIP-7928 BAL Whole-Block Planner** & public Gigagas testnet. | [5-Phase Execution Plan](#5-phase-execution-plan), [`docs/research/next_frontier_products.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/next_frontier_products.md) |
| **3. Block Production & Stateless Proving Parity (P0 Pillar)** | Live Mainnet stateless proving workload (~20% Mainnet block-proving share reported operationally; live MPBC/Labs dashboard shipped in `#8005`). Maintain bit-identical **P0 parity** across `build_payload ≡ sequential import ≡ parallel BAL/Block-STM ≡ witness generation & guest-program stateless validation`, now reinforced by Guest v2 `BLOCKHASH` age-256 E2E ZK-soundness (`#8053`) and stateless witness/system-call parity hardening (`#8051`). | [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) (`P0.A5`, `P0.A8`, `P3.2-vopr`) |
| **4. Soundness, Formal Verification & VOPR** | **100% of `P0.G1`–`P0.G6` + `P1.G1`/`P1.G2` + `P0.C1`–`P0.C5` + `P1.S3` + Guest v2 ZK-soundness + Wave A Stage 3b (`EthrexDbPureRust` `SIGKILL`/equiv/SST) + upstream `ethrexdb#43` P0 formal suite ALL MERGED** (`#7966`–`#7996`, `#8037`, `#8041`, `#8045`, `#8049`, `#8053`, `#8105`, `#8106`). **Next:** Extend `ethrexdb-pure` into `P0.G5` Snap Sync metamorphic + `1,000`-cycle `dm-flakey`/`SIGKILL` hardware power-loss chaos, 24/7 nightly VOPR seed daemon (`10k+` seeds/night), live Mainnet shadow-diff canary, and CI flake zeroing (macOS wall-clock tolerances & Miri `crossbeam-epoch`). | [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md), [`soundness/CHANGELOG.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/CHANGELOG.md) |
| **5. Fast Sync, `ethrex clone` & Flagship Ecosystem Products** | **Snap Sync Phases 4.5 → 6.6 MERGED** (`#8007`, `#8009`, `#8020`, `#8022`, `#8026`: streaming per-shard EthrexDB v6 bulk build, 1 MiB storage pipelining, bg bytecodes, 8 v6 workers, proactive pivot refresh) + **All 7 Flagship Stage 1 Products MERGED:** `ethrex fork` + Git-style branching (`#8023`, `#8047`), **Ethrex Streams + Local Dune Analytics** (`#8029`, `#8052`), **Instant Sync `--syncmode witness`** (`#8039`), **`ethrex-rpc-replica`** (`#8056`), **`ethrex-verified-rpc`** (`#8054`), **`ethrex-archive-lite`** (`#8057`), and **`ethrex-gigagas-bench`** (`#8055`). **Next:** **`ethrex clone`** (content-addressed verifiable snapshots — 100% verified Mainnet node in ~2–3 min on 10 Gbps with zero node DoS surface) + **Stage 2 production rollouts** for Witness Sync, RPC Replica, Streams, Archive-Lite × Fork, and Verified RPC. | [5-Phase Execution Plan](#5-phase-execution-plan), [`docs/research/next_frontier_products.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/next_frontier_products.md), [`docs/research/instant_sync_and_local_fork.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/instant_sync_and_local_fork.md), [`docs/research/ethrex_streams.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/ethrex_streams.md) |

### Recently Shipped Milestones & Next Priorities (Updated at `c26017af1`, 2026-12-26)
- [x] **Wave A RocksDB Removal — Stages 1 through 3b (`#7998`, `#8010`, `#8033`, `#8050`, `#8104`, `#8105`):** Extracted zero-overhead `ChainHistoryStore` (`#7998`), elided redundant `ACCOUNT_CODE_METADATA` & `STATE_HISTORY` sidecar writes (`#8010`), built pure-Rust `EthrexDbChainHistory` & `EthrexDbPureRustBackend` (`#8033`), shipped opt-in `--storage-backend ethrexdb-pure` + read-only `ethrex doctor` + zero-RocksDB E2E (`#8050`), added **Stage 3a disk-backed immutable SST index** (`idx-NNNNNN.sst`, Manifest v3 with v2 backward compat, `ethrex doctor` SST CRC verification, `< 8 KiB` manifest for 20k keys, `0.0%` import regression on `lab1`, `#8104`), and shipped **Stage 3b pure-Rust `SIGKILL` / failpoint `SIGABRT` reorg / 3-way equiv / 5k-entry SST archival soundness suite** in PR CI (`#8105`).
- [x] **`v35.0.0` EthrexDB Default Cutover & `ethrexdb 2ad1b338` (`#8017`–`#8040`, `#8065`, `#8096`, `#8100`, `#8106`):** Shipped `v35.0.0` with versioned EthrexDB schema, legacy RocksDB datadir preservation, and Linux L1 release binaries with EthrexDB + `io_uring` (`#8096`, `#8100`); exact-4 KiB slabs, RAM-only `CodeSlab::get_len`, `8 GiB` UTILITY `FlatStateCache`, periodic `SIGKILL`-safe hot-page hint checkpointing, and deferred Auth-RPC listen eliminating the 4.18s UTILITY rollout spike (`#8017`, `#8019`, `#8025`, `#8027`, `#8028`, `#8038`, `#8040`); and bumped **`ethrexdb` to `2ad1b338` (`#8106`)** pulling in `ethrexdb#23` (opt-in L2 `BlockJournal`), `#39` (prepared proofs + hardened `CodeSlab`), `#40` (`SimulationMerkleArena`), `#42` (upper state trie cache + SIMD split/leaf proofs + sorted batch reads), and **`#43` P0 formal soundness suite** (43 Kani MIR proofs, TigerBeetle VOPR liveness, Pebble 7-config metamorphic + shrinker, Jepsen WGL linearizability, S10 gas-bomb).
- [x] **Snap Sync Phases 4.5 → 6.6 (`#8007`, `#8009`, `#8020`, `#8022`, `#8026`, `#7995`):** Shipped 90s fresh-head probe + async staging GC + bg post-snap flush (`#8007`), fast-peer 1 MiB storage pipelining + streaming bg bytecodes (`#8009`), streaming per-shard EthrexDB v6 bulk build (`#8020`), single-pass mega-contract clear + 8 bg v6 workers + concurrent `CodeSlab` scrub (`#8022`), and deferred proactive pivot refresh + cooperative hard-cancel on stale v6 workers (`#8026`).
- [x] **All 7 Flagship Ecosystem Stage 1 Crates Shipped (`#8023`, `#8029`, `#8039`, `#8047`, `#8052`, `#8054`–`#8057`):**
  - **`ethrex fork`** (`#8023`, `#8047`): zero-copy EthrexDB/LEVM Anvil replacement + Git-style branching & exact cross-branch state diffs (`ethrex_branch*`).
  - **Ethrex Streams Stage 1 + Local Dune Analytics** (`#8029`, `#8052`): out-of-process crash-isolated execution stream + 1-command DuckDB / SQLite / Parquet analytics.
  - **Instant Sync (`--syncmode witness`) Stage 1** (`#8039`): witness-first stateless sync foundation.
  - **`ethrex-rpc-replica` Stage 1** (`#8056`): standalone horizontal read-only RPC replica.
  - **`ethrex-verified-rpc`** (`#8054`): zero-trust cryptographically-verified RPC crate & local LEVM verifier.
  - **`ethrex-archive-lite`** (`#8057`): reverse state-diff archive engine.
  - **`ethrex-gigagas-bench`** (`#8055`): reproducible EIP-7928 BAL Gigagas/s benchmark (**10.37 Ggas/s** exec-only / **4.01 Ggas/s** full import on on-disk EthrexDB v6).
- [x] **Execution, RPC, Runtime & Config (`#7789`, `#7922`, `#8005`–`#8008`, `#8018`, `#8030`–`#8032`, `#8090`):** Eliminated `not_ready` cold head-launch delay & mid-window starvation (`#8006`), parallelized tail-monster sender recovery (`#8031`), delivered **1.5×–3.9× RPC speedup** (`#8030`) + accelerated `eth_simulateV1` via `SimulationMerkleArena` (`#8090`), enabled jemalloc THP on Linux (`#7789`), migrated L1/L2 to **`spawned 0.9.2`** (`#7922`), scheduled **Amsterdam on Mainnet** (`#8018`), completed Wave C Steps 2–3 typed `ethrex.toml` storage sections + `ethrex doctor` + env-var deprecation hints (`#8008`, `#8032`), and launched the live Mainnet metrics & MPBC dashboard (`#8005`).
- [x] **Soundness Consensus Wave (`P0.C1`–`P0.C5`, `P1.S3`, Guest v2 & Wave A Stage 3b: `#8037`, `#8041`, `#8045`, `#8049`, `#8051`, `#8053`, `#8079`, `#8088`, `#8105`, `#8106`):** Added EF/Hive skip inventory guard (`P0.C1`), 31-mutation consensus metamorphic matrix (`P0.C2`), 18-precompile `revm` diff + EIP-7702 + 36M-gas DoS suite (`P0.C3`/`P1.S3`), Engine API & fork-choice adversarial matrix across RocksDB & EthrexDB v6 (`P0.C4`), EIP-6110 ABI validation fix + MPT/roots differential matrix (`P0.C5`), Guest v2 `BLOCKHASH` age-256 E2E ZK-soundness (`#8053`), atomic reorg rollback & P2P/RLPx/RPC bounds hardening (`#8079`, `#8088`), pure-Rust `EthrexDbPureRust` `SIGKILL` & SST soundness (`#8105`), and upstream `ethrexdb#43` P0 formal soundness (`#8106`).
- [ ] **Next Wave (Active Priorities):**
  - **1. Wave A Stage 3c — Complete RocksDB Removal:** 48h live Mainnet Snap Sync + Labs burn-in on `--storage-backend ethrexdb-pure`, decouple the `ethrexdb` Cargo feature from `rocksdb`/`librocksdb-sys` (zero C++ build), flip default sidecar to `EthrexDbChainHistory`, wire `ethrexdb-pure` into `P0.G5` Snap Sync metamorphic + `P0.G6` + VOPR, and delete `rocksdb`.
  - **2. Wire `ethrexdb 2ad1b338` Fast Paths + L2 `BlockJournal`:** Connect `eth_getProof`, `eth_call`, `eth_simulateV1`, and batch RPC reads to `ethrexdb` `#39`/`#40`/`#42` primitives (prepared/SIMD proofs, upper state trie cache, sorted batch reads) + wire optional L2 `BlockJournal` (`ethrexdb#23`) for deterministic L2 sequencer durability/replay.
  - **3. `ethrex clone` — Content-Addressed Verifiable Snapshots ("Git Clone for Ethereum Mainnet"):** Epoch-anchored, chunked, content-addressed `ethrexdb-pure` snapshots + binary delta patches over static HTTP/CDN/S3/R2/BitTorrent (**zero node DoS surface**), verified locally against a Beacon light-client `state_root` via `ethrexdb-verify` (`~47s`) → 100% cryptographically verified full Mainnet node in **~2–3 minutes** on 10 Gbps + tiny epoch delta syncs across fleets.
  - **4. Flagship Ecosystem Stage 2s:** Live P2P witness ingestion + background Snap Sync backfill for `--syncmode witness`; live immutable-segment/SST streaming replication for `ethrex-rpc-replica`; reverse-diff time-travel forks (`ethrex fork --block <N>`) uniting `ethrex-archive-lite` × `ethrex fork`; WebSocket/gRPC/Kafka sinks & reorg-aware incremental DuckDB/Parquet pipelines for `Ethrex Streams`; drop-in zero-trust light-client RPC proxy + `ethrex fork --instant` for `ethrex-verified-rpc`.
  - **5. Soundness Next Wave & CI Flake Zeroing:** `ethrexdb-pure` in `P0.G5` + 1,000-cycle `dm-flakey`/`SIGKILL` hardware power-loss chaos, 24/7 nightly VOPR seed daemon (`10k+` seeds/night), live Mainnet shadow-diff canary (`serial == Block-STM == guest-v2 == geth/reth`), and fixing remaining CI timing/toolchain flakes (macOS wall-clock tolerances in `flat_state_cache` & `new_payload_priority_fence`, Miri `crossbeam-epoch`).
  - **6. EIP-7928 BAL Whole-Block Planner & Public Gigagas Testnet:** Graduate `ethrex-gigagas-bench` into the deterministic BAL Whole-Block Physical Planner (`5–10+ Ggas/s`) + post-BAL heuristic deletion.

### Active Performance Backlog: Closing the Final `+2.0 ms` on `UTILITY`, RPC Acceleration & Pure-Rust Burn-In

#### 1. EthrexDB Engine & Integration (`ethrexdb 2ad1b338` Pin Active)
- [x] **B1 / B4 / B5 (`#7986`, `#8003`, `#8017`, `#8025`, `#8028`, `#8038`):** On-demand warm Merkle anchors (`100/100`), bounded `HotStorageBucketCache`, parallel `verify_inline_merkle_v2` (`130.8s → 47.77s`), RAM-only `CodeSlab::get_len`, exact-4 KiB slabs, fast search/SIMD Keccak/Split16, and `-0.66 ms` UTILITY / `-1.23 ms` SIGMA wins.
- [x] **Upstream `ethrexdb 2ad1b338` (`#8106`):** Landed `BlockJournal` (`#23`), prepared proofs + `CodeSlab` hardening (`#39`), `SimulationMerkleArena` (`#40`), upper state trie cache + SIMD split/leaf proofs + sorted batch reads (`#42`), and P0 soundness (`#43`, `-4.5%` on `lab1` A/B import).
- [ ] **Wire `ethrexdb 2ad1b338` RPC & Simulation Fast Paths + Remaining Warm Drain (`< 1.3 ms`):** Connect `eth_getProof`, `eth_call`, and batch RPC reads to `#39`/`#42` prepared/SIMD proofs, upper trie cache, and sorted batch reads; wire optional L2 `BlockJournal` (`#23`); continue eliminating the remaining pre-Merkle serial barrier on 16c warm drain.

#### 2. Live Labs Forensic Gaps `A–D` & `not_ready` Execution Misses
- [x] **Gap B (`#7990`), Gap D (`#7987`, `#7988`), Gap A (`#7988`, `#7991`, `#7997`, `#8006`, `#8031`, `#8040`):** Eliminated Tier-3 discovery tail collapse (`#7990`), shipped `MC-1` KZG priority fence & `UTILITY` cache tiers (`#7987`/`#7988`/`#8019`), SIMD `newPayload` hashing (`#7991`), Core-0 yield + `R4` (`#7997`), `not_ready` cold head-launch & mid-window starvation fix (`#8006`), parallel tail-monster sender recovery (`#8031`), and deferred Auth-RPC rollout-spike fix (`#8040`).
- [ ] **EIP-7928 BAL Whole-Block Physical Planner:** Replace pre-BAL speculative heuristics on post-BAL forks with deterministic BAL whole-block scheduling building directly on `ethrex-gigagas-bench` (`#8055`: **10.37 Ggas/s** exec-only / **4.01 Ggas/s** import).

#### 3. Multi-Core Pool Consolidation & `spawned 0.9.2` Control-Plane Coordination
- [x] **MC-1 (`#7987`, `#7996`), MC-2 (`#7993`), MC-3/MC-4 (`#7993`, `#7997`), `R1` (`#8001`), `spawned 0.9.2` (`#7922`):** Wait-free `NewPayloadPriorityFence` across KZG + background coordinators, consolidated execution/VM Rayon pools (`-17` threads on 16c, `-7` on 6c), Core-0 yield, and full L1/L2 `spawned 0.9.2` migration.

#### 4. Post-Concurrency Research Queue (Honest Empirical Verdicts)
1. **[x] `R1` (`#8001`), `R4` (`#7997`), `not_ready` launch/tail-monster fixes (`#8006`, `#8031`):** All shipped and verified on `main`.
2. **[Retired / Empirically Disproven] `R3` (`KECCAK256` Runahead Prefetch) & `R5` (Commutative Delta Writes):** Real 128-block Mainnet forensics proved `99.0–99.4%` of `KECCAK256 -> SLOAD` pairs execute `< 5 µs` apart (`0.03–0.08 ms/blk` lead time) and pure monotonic additive storage slots cap at `< 0.15–0.20 ms/blk` (`coinbase`/ETH balances are already `0` conflicts). Both discarded cleanly with zero code bloat.

#### 5. Concrete Ordered Execution Sequence
1. **[Active — Priority 1] Complete Wave A Stage 3c (Zero-RocksDB Pure-Rust Single Binary):** Run 48h live Mainnet Snap Sync + Labs burn-in on `--storage-backend ethrexdb-pure` (with Stage 3a SST index), decouple `ethrexdb` Cargo feature from `rocksdb`/`librocksdb-sys`, flip default sidecar to `EthrexDbChainHistory`, wire `ethrexdb-pure` into `P0.G5`/`P0.G6`/VOPR, and delete `rocksdb` → unlocks **Single-Binary Mainnet on Mini-PC / Raspberry Pi 5 (`< 4 GiB` RAM, `~130 GiB` NVMe, zero C++ build)**.
2. **[Active — Priority 2] Wire `ethrexdb 2ad1b338` Fast Paths into RPC/Simulation & L2 `BlockJournal`:** Land fast prepared/SIMD `eth_getProof`, upper trie cache & sorted batch reads across RPC (`eth_call`, `eth_getLogs`, `eth_simulateV1`) and integrate optional L2 `BlockJournal` (`ethrexdb#23`).
3. **[Next — Priority 3] Ship `ethrex clone` (Content-Addressed Verifiable Mainnet Snapshots):** Publish epoch-anchored, chunked, content-addressed `ethrexdb-pure` snapshots + binary epoch deltas over static CDN / S3 / R2 / BitTorrent (zero DoS surface on live P2P nodes), verified locally against a Beacon light-client `state_root` (`ethrexdb-verify` `~47s`) for **~2–3 min 100%-verified full Mainnet bootstrap on 10 Gbps** and tiny delta fleet upgrades.
4. **[Next — Priority 4] Flagship Ecosystem Stage 2s (Production Hardening):**
   - **`--syncmode witness` Stage 2:** live P2P witness ingestion + background Snap Sync backfill → atomic `EthrexDB v6` activation (building on `#8039`).
   - **`ethrex-rpc-replica` Stage 2:** live streaming replication off `ethrexdb-pure` immutable segments/SSTs + read-only failover (building on `#8056`).
   - **`ethrex-archive-lite` × `ethrex fork`:** reverse-diff time-travel forks (`ethrex fork --block <N>`) & fast historical state RPCs (building on `#8023`, `#8047`, `#8057`).
   - **`Ethrex Streams` Stage 2:** WebSocket / gRPC / Kafka sinks + reorg-aware incremental DuckDB/Parquet pipelines (building on `#8029`, `#8052`).
   - **`ethrex-verified-rpc` Stage 2:** drop-in zero-trust light-client RPC proxy + `ethrex fork --instant` (building on `#8054`).
5. **[Next — Priority 5] Soundness Next Wave & CI Flake Zeroing:** `ethrexdb-pure` in `P0.G5` Snap Sync metamorphic + `1,000`-cycle `dm-flakey`/`SIGKILL` hardware power-loss chaos, 24/7 nightly VOPR seed daemon (`10k+` seeds/night auto-shrinking into `soundness/corpus/vopr/`), live Mainnet shadow-diff canary, and fixing remaining CI timing/toolchain flakes (macOS wall-clock tolerances & Miri `crossbeam-epoch`).
6. **[Next — Priority 6] EIP-7928 BAL Whole-Block Planner, Public Gigagas Testnet & Post-BAL Cleanup:** Graduate `ethrex-gigagas-bench` (`#8055`) into the deterministic BAL Whole-Block Physical Planner (`~3–5 ms` / `5–10+ Ggas/s`), launch a public reproducible Gigagas BAL testnet, and delete pre-BAL speculative heuristics once BAL is live on Mainnet.

### Next Highest-ROI Soundness Milestones (Post-`P0.C5` / Wave A Stage 3b / `ethrexdb#43`)
See [`soundness/ROADMAP.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) for the full TigerBeetle / Jepsen / CockroachDB parity scorecard and [`soundness/PAPERS.md`](https://github.com/lambdaclass/ethrex/blob/main/soundness/PAPERS.md) for the bibliography:
1. **[x] 100% of `P0.G1`–`P0.G6` + `P1.G1`/`P1.G2` + `P0.C1`–`P0.C5` + `P1.S3` + Guest v2 ZK-soundness + Wave A Stage 3b (`EthrexDbPureRust`) + `ethrexdb#43` P0 Formal Suite — ALL MERGED (`#7966`–`#7996`, `#8037`, `#8041`, `#8045`, `#8049`, `#8053`, `#8105`, `#8106`).**
2. **[Next] `ethrexdb-pure` Full Coverage & Hardware Power-Loss Chaos:** Wire `ethrexdb-pure` into `P0.G5` Snap Sync metamorphic + `P0.G6` + VOPR and run `1,000`-cycle `SIGKILL` / `dm-flakey` power-loss chaos on the single-DB pure-Rust stack.
3. **[Next] Live Mainnet Shadow-Diff Canary, 24/7 Nightly VOPR Seed Daemon & Zero-Flake CI:** Run `10,000+` VOPR seeds/night auto-shrinking into `soundness/corpus/vopr/`, live Mainnet shadow-diff asserting `serial == Block-STM == guest-v2 == geth/reth`, and eliminate remaining CI timing/Miri flakes.

- **Perf-Papers Soundness & Mainnet-ROI Decision:**
  - **SHIPPED (#1):** **Ira Shared Physical Read Arena** (*Ira*, USENIX Security '26) on EthrexDB v6 (`#7946`, `#7955`, `#7981`) + execution/duplicate-page attribution telemetry.
  - **SKIP / REJECT for L1:** Coroutine-interleaved EVM (CoroBase VLDB '21 — keep LEVM synchronous; only borrow AMAC PVLDB '15 lookup interleaving inside `ethrexdb`), Whole-contract Register-IR LEVM (VEE '05 — unsafe/DoS-prone on untrusted bytecode & hurts L1i/ITTAGE), General Forerunner trace specialization (SOSP '21 — defer, telemetry only), and QMDB live-state redesign (`arXiv:2501.05262` — incompatible with Hexary MPT & `.lidx` is already `394 MiB` vs QMDB's `4.6 GiB`).

### 5-Phase Execution Plan

| Phase | Track | Status & Targets |
| :--- | :--- | :--- |
| **Phase 1** | Storage Rollout (`v35.0.0`), P0/P1 Soundness (`P0.G1`–`G6`, `P0.C1`–`C5`, `ethrexdb#43`) & Snap Sync Phases 4–6.6 | **DONE!** `v35.0.0` EthrexDB v6 default cutover + `ethrexdb 2ad1b338` (`#8096`, `#8100`, `#8106`), complete P0/consensus/Guest-v2/pure-Rust soundness gates, and Snap Sync Phases 4–6.6 (`#7992`–`#8026`) all merged on `main`. |
| **Phase 2** | Typed `ethrex.toml`, Fast RPC (`1.5×–3.9×`) & All 7 Flagship Stage 1 Crates | **DONE!** Wave C `ethrex.toml` + `ethrex doctor` (`#8002`, `#8008`, `#8032`), fast RPC + `eth_simulateV1` (`#8030`, `#8090`), `spawned 0.9.2` (`#7922`), jemalloc THP (`#7789`), Amsterdam mainnet schedule (`#8018`), and Stage 1 of `ethrex fork`, `Ethrex Streams` + Local Dune, `--syncmode witness`, `ethrex-rpc-replica`, `ethrex-verified-rpc`, `ethrex-archive-lite`, and `ethrex-gigagas-bench` (`#8023`–`#8057`) all merged! |
| **Phase 3** | Pure-Rust Storage Engine (Wave A Stage 3c — Complete RocksDB Removal) & `ethrexdb 2ad1b338` Fast Paths | **IN FLIGHT!** Stages 1–3b DONE (`#7998`–`#8105`). Next: 48h Mainnet Snap Sync + Labs burn-in on `ethrexdb-pure`, decouple `ethrexdb` feature from `rocksdb`, delete RocksDB (`~130 GiB`, zero-C++ single binary for Mini-PC / Pi 5 `< 4 GiB` RAM), wire `ethrexdb 2ad1b338` proof/read fast paths + L2 `BlockJournal`, and run `1,000`-cycle power-loss chaos. |
| **Phase 4** | `ethrex clone` & Flagship Ecosystem Stage 2s | **NEXT!** Ship **`ethrex clone`** (content-addressed verifiable Mainnet snapshots + binary epoch deltas over CDN/S3/R2/BitTorrent → ~2–3 min verified full node on 10 Gbps with zero node DoS) + Stage 2 production rollouts for `--syncmode witness`, `ethrex-rpc-replica`, `ethrex-archive-lite` × `ethrex fork` time-travel, `Ethrex Streams` (WS/gRPC/Kafka), and `ethrex-verified-rpc` proxy. |
| **Phase 5** | EIP-7928 BAL Whole-Block Planner, Public Gigagas Testnet & Continuous Soundness | **NEXT!** Graduate `ethrex-gigagas-bench` (`10.37 Ggas/s` exec / `4.01 Ggas/s` import) into the deterministic **EIP-7928 BAL Whole-Block Physical Planner** + public Gigagas BAL testnet + post-BAL heuristic deletion, alongside 24/7 nightly VOPR (`10k+` seeds/night) and live Mainnet shadow-diff canary. *(See [`docs/research/next_frontier_products.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/next_frontier_products.md), [`docs/research/instant_sync_and_local_fork.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/instant_sync_and_local_fork.md), & [`docs/research/ethrex_streams.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/ethrex_streams.md).)* |

---

## Deletions & Cleanup Roadmap

Complexity compounds into both latency and soundness risk. Every temporary migration safeguard, pre-BAL heuristic, and A/B experiment has an explicit sunset gate:

### Post-EthrexDB-Rollout Cleanup *(2–4 weeks after live EthrexDB stability)*
- **Delete:**
  - `rocksdb` backend & Cargo dependency, `ETHREX_ROCKSDB_*` env flags, dual-DB build paths, and the `231 GiB` RocksDB Snap Sync staging once direct-to-EthrexDB staging lands.
  - Temporary Zero-SSH migration safeguards **(1) Two-DB Startup Head Reconciler** and **(2) RocksDB↔EthrexDB Backend-Switch Auto-Reset** once single-DB atomic `RootPage` lands and `rocksdb` is removed.
- **Keep permanently:**
  - **(3) Graceful `SIGTERM` checkpoint flush**, **(4) Cgroup-aware RAM budgeting**, and **(5) strictly opt-in `ETHREX_AUTO_RESET_*` / `ETHREX_DATA_EPOCH`** escape hatch (default `OFF` for normal operators).

### Post-BAL (EIP-7928) Mainnet Cleanup *(only after BAL is live on Mainnet with production evidence)*
- **Delete on the live-head hot path:**
  - Pre-BAL read-ahead & speculative discovery heuristics (`ReadAhead` Tier-1/2/3 loops, `shadow_prewarm`, heavy/monster-sender chain lookahead, previous-block prediction heuristics).
  - Pre-BAL optimistic conflict-retry scaffolding on post-BAL forks.
- **Replace with:**
  - ONE clean deterministic **EIP-7928 BAL Whole-Block Physical Planner + Ira Block-Local Memory Arena** (retaining inter-slot Forerunner mempool pre-execution where it still helps, plus minimal sequential fallback strictly for historical pre-BAL replay).

### Typed Config File (`ethrex.toml`) & Final Env-Var Elimination
- Pruned **29 experimental `ETHREXDB_*` env vars** (`42 → 13`, `#7968`) and shipped **Wave C Steps 1–3** (`#8002`, `#8008`, `#8032`): validated typed **`ethrex.toml` (`--config`)**, `[storage.ethrexdb]` & `[storage.self_heal]` sections, `ethrex doctor`, and startup deprecation warnings with migration hints.
- **Next:** Remove deprecated `ETHREX_*`/`ETHREXDB_*` legacy env vars after the deprecation window and remove temporary A/B toggles promptly once graduated or retired so operators rely solely on clean sane defaults (auto-tuned from cgroup RAM & `effective_fast_cpus()`) and `ethrex.toml`.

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
| Pre-slot mempool `WarmedTx` reuse + flat `StateJournal` + continued trie prefetch | | 0 | Done (live on Mainnet tip; PR pending) | Byte-bounded inter-slot mempool `WarmedTx` capture/seeding with EIP-3651/block-env guards, pooled flat chronological `StateJournal` replacing per-frame `CallFrameBackup` HashMaps, immutable `BLOCKHASH` walk, payload tx-hash seeding, continued zero-alloc `Trie::prefetch_sorted`, and LEVM hot-path wins: live Mainnet tip `13.86 ms p50 / 16.00 ms mean / 28.72 ms p95` (`1.87 Ggas/s`), surpassing #1 Nethermind |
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
