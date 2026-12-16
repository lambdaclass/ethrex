# Ethrex Soundness Tracker

Living engineering tracker for eliminating **silent consensus bugs** and **unknown unknowns** across ethrex L1, L2, and ZK stateless validation — from full-block semantic invariants and release-equivalent differential fuzzing up to a coverage-guided deterministic VOPR on `spawned 0.9.2`.

**Companion docs:** [soundness/CHANGELOG.md](./CHANGELOG.md) · [soundness/PAPERS.md](./PAPERS.md) · [soundness/README.md](./README.md) · [Root ROADMAP.md](../ROADMAP.md)

> **Primary objective:** Catch consensus splits, invalid-block acceptance, witness/proof binding mismatches, stale state views, and protocol/coordination races — *before* mainnet or L2 funds are at risk.
>
> **Critical P0 Pillar — Block Production & Stateless Proving Parity:** `ethrex` serves a major live Mainnet stateless proving workload (~20% Mainnet block-proving share reported operationally; auditable public telemetry tracked under `P4.4`). Bit-identical parity across `build_payload ≡ sequential import ≡ parallel BAL/Block-STM ≡ witness generation & guest-program stateless validation` (including competing-payload isolation, mempool eviction of invalid txs, EIP-4844/EIP-7702/system calls/withdrawals, and reorgs) is a non-negotiable P0 requirement.
>
> **Performance invariant (hard merge condition, not a checkbox):**
> Note that `.github/workflows/pr_perf_blocks_exec.yaml` is label-gated (`:20`) and `.github/workflows/pr_perf_build_block_bench.yml` has its `pull_request` trigger commented out (`:7`) — a green PR workflow list does **not** prove zero regression. Every task obeys four rules:
> 1. **Prefer out-of-binary verification:** Default to separate test binaries, external canary processes, `dev-dependencies`, `#[cfg(test)]`, and `#[cfg(spawned_sim)]`.
> 2. **Hands off hot paths:** Never actorize or add indirection/allocations to `levm`, `trie`/`merkle_pool`, `prewarm`, custom `crypto` asm, or RocksDB `io_uring`. Only inline pools under `#[cfg(spawned_sim)]` — and keep a native multi-worker stress lane alongside sim.
> 3. **Verify the default release feature graph:** Every PR touching Cargo manifests or features must verify via `cargo tree` that zero test/sim/failpoint instrumentation leaks transitively into default release builds.
> 4. **Paired benchmark evidence on production-touching PRs:** Any PR modifying production runtime code (e.g., `spawned` upgrade, checked arithmetic, queue bounds, control-plane migration) requires paired base/candidate runs on the rebased perf baseline with identical release features and CPU flags, raw repeat samples, and comparison of **throughput, tail latency, allocations, and peak RSS** on the affected path. Inconclusive measurements block merge.

---

## Baseline & Scoreboard (Checked at `7ccdf6f2`, 2026-12-15)

### Shipped Milestones & 5-Phase Master Execution Roadmap

#### Recently Shipped & In-Flight Milestones
- [x] **Wave 1 root `soundness/` workspace (`#7930`):** Standalone zero-leakage workspace with Model–Code Drift Guard, TLC + Rust BFS `EngineApiAndReorgCoherence.tla` (`52,214,775` distinct states), `parallel_equiv`, and 21-mutant planted-bug gate.
- [x] **Wave 1.5 Miri torture suite & P1 `RETURNDATACOPY` fix (`#7931`):** Fixed LEVM `RETURNDATACOPY` `src_offset + len` overflow and added Miri torture tests covering `#7919`–`#7926`.
- [x] **Mega-Batch #3 (`#7932`):** SIGMA 32 GiB RAM/thread rebalance, deeper cold `ReadAhead` & warm-chain shadow prewarm, `2×` BN254 `MULMOD` + ADX `g1`, and `O(N)` `OrderedTrie` / `CALL`-`LOG` trim.
- [x] **P0 Witness RPC Correctness (`#7934`, merged on `main`):** Requires validated blocks in `debug_executionWitnessByBlockHash` and hardens witness generation/binding correctness.
- [x] **Mega-Batch #4 (`#7940`, merged on `main`):** LEVM Compiled BB-IR + 7 zero-compile TCO fusions + Block-STM speculative reuse + Two-Tier `ConflictCircuitBreaker` + `environment.rs` portable address fix + **`-41` net `unsafe` reduction** (`1,281 → 1,240`) + Miri Tree+Stacked Borrows + 5-way dispatcher parity + 8 Block-STM adversarial tests wired in `soundness/Makefile`.
- [x] **TigerBeetle-Style Deterministic VOPR Foundation (`#7939`, `soundness/vopr/`):** Seeded single-seed reproducible multi-node simulator (`ethrex-vopr` CLI on Tokio + `make -C soundness vopr-sim` under `--cfg spawned_sim --cfg tokio_unstable` with `spawned 0.9.2` PCT/Bounded-DFS/`Watchdog::check_now()` D1–D4/`sometimes!()`) exercising multi-node L1 consensus & real production deep reorgs (`set_commit_threshold_for_test(4)`), competing `build_payload` + `ExecutionWitness` stateless proving parity (`ethrex_guest_program::l1::validate_blocks_statelessly`), fault-injecting volatile page-cache storage & exact partial-WAL/durable power-cut reboots (`check_view` + bit-flip probes), Byzantine P2P sync (incl. real `ethrex_trie::verify_range` proofs), named 4-stage `sometimes!()` coverage registry, continuous invariant checking, fixed-point failure shrinking, and a 5/5 planted-bug mutation gate.
- [x] **EthrexDB v0.5.0 Default Cutover + Snap Sync Phase 1 & 2 (`#7941`, `#7947`, `#7948`, `#7951`, `#7952`, `#7954`, merged on `main`):** `--storage-backend ethrexdb` integrated & promoted to default for Linux L1 `--syncmode snap` (`debian:bookworm-slim` + `--features ethrexdb`, crash-atomic zero-SSH RocksDB ↔ EthrexDB transition/rollback, fail-closed self-heal, automatic Docker seccomp `io_uring` `EPERM`/`ENOSYS` → `PosixFileStore` fallback, `10/10` release `SIGKILL` tests, live Mainnet cutover verified on Eth PandaOps Labs `utility` & 32 GiB `sigma` with `0` OOMs), plus Snap Sync cut **`2h 35m 14s → 1h 33m 01s` (`#7948`, fixing live-caught `O(N²)` mega-shard compaction spiral) → `1h 18m 07s` (`#7954`, `1.99×` faster, `-84 GiB` peak disk, `170 GiB` final)**.
- [x] **Defensive Security, KZG, Ira Arena & Pareto Execution Wins (`#7943`, `#7944`, `#7945`, `#7946`, `#7953`, `#7955`, merged on `main`):** Closed P1 recent-commits & P2P/RPC remote-DoS/OOM findings (`#7943`/`#7944`), switched `0x0a` KZG to `bls_blst` (`47×` faster cold block, `114/114` vectors, `#7945`), shipped `#![forbid(unsafe_code)]` `IraReadArena` + single-flight coalescing + `CodeSlab` `ACCOUNT_CODE_METADATA` + deterministic 3-slot EIP-4788/2935 prefetch (`#7946`, `#7955`, `(0, 0)` pin leaks), and eliminated `<15M gas` sender/receipts stalls (`#7953`).
- [x] **CI Runner Hardening (`#7956`, `#7957`, merged on `main`):** Fixed `ubuntu-22.04-arm` linker OOM (`exit 143`, `#7956`) and macOS XNU `fcntl`+`flock` self-conflict in `acquire_rocksdb_native_lock_guard` (`#7957`).
- [x] **Soundness P0 Gaps `P0.G1` + `P0.G2` (`#7961`, merged on `main`), Perf `#7959`/`#7960`/`#7962` (merged on `main`), and `P0.G3` Optimization-Independence Matrix:** Wired fail-closed `.github/workflows/pr_soundness.yaml` PR CI gate + `ethrexdb` in `soundness/Cargo.toml` + 6-way Cross-Backend Metamorphic Equivalence (`#7961`, passing green on its first CI run), shipped 24 GiB EthrexDB page cache on 128 GiB hosts (`#7959`), Tier-3 Per-Site Stable-Hit Value Oracle (`#7960`), inline single-entry `OverlayHistory`/`SpecSlotWriters` (`#7962`), and added the 6-dimension `P0.G3` Optimization-Independence Correctness Matrix (`soundness/backend_equiv/tests/optimization_independence.rs`) into `make -C soundness backend-equiv` & PR CI.
- [ ] **P0 Consensus & Reorg Soundness (`PR #7933`, open):** RocksDB/FCU/reorg/sync consensus soundness and indeterminate-commit fencing (reorg recovery/overlay/marker fixes `P0.C6`–`P0.C10`, wrong-branch storage regressions `U1`/`U2`/`U4`).

---

### Post-`#7955` Soundness Audit: Closing the Gap to TigerBeetle & FoundationDB

Audited against live `main` (`aea3a3a8`, post-`#7955`). Ethrex already has an unusually strong standalone verification foundation; the highest-leverage remaining work is **integrating it into continuous, mandatory, production-equivalent (EthrexDB + RocksDB) verification** rather than collecting more papers.

#### Current Verification Coverage Snapshot

| Technique | Status |
| :--- | :--- |
| TigerBeetle-style deterministic simulation | Implemented, partially integrated |
| TLA+ model checking | Implemented |
| Planted-bug mutation testing | Implemented |
| LEVM differential testing | Implemented |
| Block-STM parallel execution equivalence | Implemented |
| EthrexDB crash consistency and recovery | Implemented, bounded |
| Full multi-transaction differential testing | Partial |
| Real hybrid EthrexDB crash testing | Incomplete |
| Continuous 24/7 simulation | Planned |
| Formal verification of critical arithmetic | Planned |
| Live Mainnet differential validation | Planned |

#### Three Immediate P0 Gaps (Top Priority)

1. **[x] P0.G1 — Make Core `soundness/Makefile` Gate Mandatory in PR CI (`.github/workflows/pr_soundness.yaml`):**
   - Wired `.github/workflows/pr_soundness.yaml` on `ubuntu-26.04` running two fast parallel deterministic PR jobs (`Soundness (core & equiv)`: `fmt-check`, `clippy`, `drift-guard`, `tla` Rust BFS, `parallel-equiv`, `backend-equiv`, and root `cargo tree` zero-leakage check; `Soundness (VOPR & sim)`: `vopr` + `vopr-sim`), skipping docs/metadata-only (`inert_only`) PRs, plus a nightly/dispatch job running `planted` + `vopr-soak`.
2. **[x] P0.G2 — Enable `ethrexdb` in `soundness/Cargo.toml` + Cross-Backend Metamorphic Equivalence (`soundness/backend_equiv/`):**
   - Enabled `ethrexdb` strictly inside `soundness/Cargo.toml` (zero leakage into root default `Cargo.toml`) and shipped `make -C soundness backend-equiv` verifying `RocksDB == EthrexDB v6 == EthrexDB cold restart == EthrexDB multi-block reorg == build_payload (P1-11 StateBranch + competing candidate isolation) == guest-program stateless validation` (plus `IraReadArena` forced OFF vs ON, `CodeSlab` `ACCOUNT_CODE_METADATA` parity, Amsterdam parallel BAL parity, and corrupted `state_root` rejection). *(Snap Sync leg to be added alongside the Snap Sync harness.)*
3. **[x] P0.G3 — Explicit Optimization-Independence Correctness Invariant (`soundness/backend_equiv/tests/optimization_independence.rs`):**
   - Wired 6 deterministic tests in `soundness/backend_equiv/tests/optimization_independence.rs`, `ethrex-storage`'s deterministic `ira_arena_singleflight_coalesces_publishes_and_never_deadlocks` (`wait_bounded` / `waiters_entered` coalescing, timeout, cancellation, and panic-unwind proof), AND `ethrex-vm`'s `site_oracle_ignores_varying_linked_list_pointers` + `site_observations_state_machine_and_self_pointer_guard` (`Varying` rejection & self-pointer guard) into `make -C soundness backend-equiv` & `Soundness (core & equiv)` PR CI systematically verifying bit-identical consensus outputs across `IraReadArena` + single-flight (`#7946`, `#7955`), `CodeSlab` metadata (`#7955`), Tier-3 Per-Site Stable-Hit Value Oracle (`#7960`), inline-1 `OverlayHistory`/`SpecSlotWriters` (`#7962`), `Block-STM` / `WarmedTxs` / `StreamingReceiptsHasher` (`#7940`, `#7953`), `FlatStateCache`, and Amsterdam BAL toggles under:
     - Missing (`spawn_warmer = false`), wrong/bogus `IraReadArena` hints, stale competing-fork `PrewarmedTxMap` captures (with target-specific `6..7` compatible control `reused_holds_passed() == 1`, env-mismatch rejection, and divergent-state `reused_holds_passed() == 0` rejection), genuine `results = Some(&warmed)` Tier-3 upfront discovery (asserting all 28 remaining cold guarded slots `4..32` are extrapolated in a single SiteOracle batch round with `0` uncached point reads after 2-item bootstrap seeding), plus `ethrex-vm`'s direct `Varying` & self-pointer guard unit tests.
     - Effective worker counts (`1` vs `2` vs `4` via `1/3/5`-thread Rayon pools with `reused_holds_passed() > 0` and non-optional `StreamingReceiptsHasher`), sender-group permutations, end-to-end concurrent `IraReadArena` producer/point-reader/deactivation fallback, plus `ethrex-storage`'s deterministic `wait_bounded` single-flight coalescing/timeout/cancel/panic-unwind test.
     - Cold/disabled (`0` budget), partial (verified hit+miss residency), warm, and cold-reopened caches (`FlatStateCache`, `CodeSlab`, `IraReadArena`, 512-byte SHA-256 `precompile_cache_enabled`, and Amsterdam BAL toggles across EthrexDB and RocksDB with persisted `get_block_access_list` verification).
     - Pre-cancelled (`0` warmed), deterministic read-gated mid-flight `warm_block` cancel (`0 < partial < total`), single-threaded per-JUMP `vm_should_stop` cancel (prefix captured, interrupted tx excluded), and `IraReadArena::cancel_ira_arena()`.
     - Live multi-block reorgs overlapping an unwind-safe `BoundedPauseGate`-held `A2` speculative warmer, pinned `A2` `IraReadArena` (verified snapshot-isolated post-reorg), and stale `FlatStateView::try_fill_storage(..., &|| false)` (`WarmFillOutcome::Stale`), audited via `assert_flat_cache_matches_store_non_vacuously`.
     - Targeted `BATCH_CLAIM_ADDR` storage-slot read faults (`ChainError::EvmError(EvmError::DB(..))` containing our fault marker, `is_local_failure() == true`, `!is_invalid_block()`) vs consensus-invalid corrupted `state_root` (`StateRootMismatch`, `is_invalid_block() == true`), and clean recovery on retry.

#### Ultimate Soundness Priority Matrix (`P0`–`P2`)

| Priority | Initiative | Inspiration |
| :---: | :--- | :--- |
| **P0** | Mandatory soundness CI (`make -C soundness check-all` merge gate) | TigerBeetle |
| **P0** | Full-block differential execution, including invalid blocks | [Ethereum Execution Specs](https://github.com/ethereum/execution-specs) |
| **P0** | Cross-backend metamorphic testing (`RocksDB == EthrexDB == restart == reorg == Snap Sync == ref`) | [CockroachDB Metamorphic Testing](https://www.cockroachlabs.com/blog/metamorphic-testing-the-database/) |
| **P0** | Real hybrid process-crash and power-loss testing (`ethrex` + `RocksDB` + `EthrexDB`) | [CrashMonkey (OSDI '18)](https://www.usenix.org/conference/osdi18/presentation/mohan) |
| **P0** | Optimization independence testing (faulty hints, concurrency, cancel, reorg, recovery) | Differential execution |
| **P1** | Continuous deterministic simulation with automatic failure minimization (24/7 VOPR) | [TigerBeetle — Simulation Testing for Liveness](https://tigerbeetle.com/blog/2023-07-06-simulation-testing-for-liveness/) |
| **P1** | Live Mainnet shadow validation against independent clients (`geth`, `reth`, `nethermind`) | Ethereum client diversity |
| **P1** | Bounded mathematical equivalence proofs (LEVM BB-IR peepholes, `u256_div`, `bn254`, RLP/SSZ) | Alive2, Kani, Lean |
| **P1** | Actual ZK proof generation and verification parity (`guest-program` / `guest-program-v2`) | Stateless validation |
| **P2** | Independent formal specification of critical consensus components | Formal methods |

#### Release Evidence Standard (Non-Negotiable Bar for Every Release)

Every release should carry reproducible verification evidence that:
- [ ] Valid blocks are accepted.
- [ ] Invalid blocks are rejected correctly (never silently accepted or misclassified as local I/O failures).
- [ ] Every execution strategy produces bit-identical consensus outputs (`state_root`, `receipts_root`, `logs_bloom`, `requests_hash`, gas, receipts, BAL).
- [ ] Every recoverable crash eventually permits continued operation without silent corruption or data loss.
- [ ] Every optimization can be disabled (via kill-switch / baseline path) without changing consensus behavior.
- [ ] Every discovered correctness bug becomes a permanent regression test in the suite.

#### Absolute Best Possible Soundness Pillars (TigerBeetle / Antithesis / FoundationDB / Jepsen / CockroachDB)
1. **24/7 Continuous VOPR Seed Daemon:** Dedicated cores running `100,000+` seeds/week continuously, automatically shrinking any failing seed to a 1-minimal action tape and saving it as a permanent regression test.
2. **Full Deterministic L1 `spawned_sim` Scheduling + Multi-Process OS-Level Jepsen/Nemesis Chaos Cluster:** Close the L1-Tokio vs L2-`spawned_sim` scheduling gap under `--cfg spawned_sim`, paired with real OS-level `SIGKILL`, `CrashMonkey`/`PoWER` volatile write-order recovery, network partitions, Byzantine snap peers, corrupt sidecars, and live shadow-diffing against `geth`/`reth`.
3. **Multi-Tx & Invalid-Block Full-Block Differential Fuzzing + `soundness/check-all` Required PR CI + Alive2-Style Bounded SMT:** Full-block multi-tx & mutated-invalid differential fuzzing across all oracles, required PR CI enforcement of `make -C soundness check-all` (incl. `drift-guard`, `parallel-equiv` + Block-STM, `vopr`, `vopr-sim`), and Alive2-style Z3/Kani bounded translation validation for LEVM Compiled BB-IR peepholes (`basic_block.rs`) & custom arithmetic (`u256_div.rs`, `bn254` Barrett).

#### Next 5 Highest-ROI Soundness Test Milestones
1. **Multi-Tx & Invalid-Block Differential Fuzzer (P0):** Upgrade `fuzz-diff` from 1-tx to multi-tx + mutated invalid full blocks comparing `serial LEVM == Block-STM == build_payload == guest-program-v2 stateless == revm / geth / execution-specs` on full MPT `state_root`, `receipts_root`, `logs_bloom`, `requests_hash`, BAL, and exact `VALID` / `INVALID` verdicts.
2. **Unified Metamorphic Equivalence + Real Process-Crash Hybrid Matrix (P0):** Continuous metamorphic and real-process crash verification across `Full Sync == Snap Sync` (incl. full contract bytecode completeness), `clean canonical == reorged to same chain`, `cold == prewarmed == prepared_reads`, `build_payload == subsequent newPayload`, and `continuous execution == OS SIGKILL/restart + Two-DB reconciliation`.
3. **Wire `soundness/check-all` Directly Into Required PR GitHub Actions CI (P0):** Gate every PR on `drift-guard`, `parallel-equiv` (incl. Block-STM), `vopr`, and `vopr-sim` so zero soundness tests sit local-only.
4. **Alive2-Style Bounded SMT Translation Validation (P1):** Z3/Kani bounded equivalence proofs for LEVM Compiled Basic-Block IR peepholes (`basic_block.rs`: ordered stack semantics, exact gas, peak stack, bailout parity) + custom arithmetic (`u256_div.rs`, `bn254` Barrett).
5. **24/7 Nightly VOPR Seed Sweeps + Live Mainnet Shadow-Diff Canary (P1):** Continuous 10,000+ seeds/night VOPR sweeps auto-saving shrunk failing seeds as regression tests, paired with a live Mainnet Shadow-Diff Canary asserting `serial == Block-STM == guest-program-v2 stateless == geth/reth`.

#### TigerBeetle / Jepsen / CockroachDB Parity Scorecard & Closing Gaps

| Benchmark Bar | What We Have Today | Closing Gaps |
| :--- | :--- | :--- |
| **TigerBeetle (`VOPR`)** | `soundness/vopr/` (`ethrex-vopr`), `spawned 0.9.2` `--cfg spawned_sim`, `12/12` named `sometimes!()` reachability domains, `5/5` planted-bug kills, and fixed-point 1-minimal failure shrinking. | **(1)** 24/7 continuous sweeps (`10,000+` seeds/night auto-saving shrunk failing seeds as regression tests) + **(2)** full deterministic L1 scheduler control under `--cfg spawned_sim` (closing the gap where L2 runs on `spawned_sim` while L1 still uses real Tokio workers). |
| **Jepsen (`nemesis` + `Elle`)** | `cmd/ethrex/tests/storage_crash_matrix.rs`, `ethrexdb` `soundness_fortress.rs`, unfiltered Porcupine L2 linearizability (`spawned_test::linearizability`), and `52,214,775`-state Engine API TLA+ model. | **(3)** Real hybrid OS-process crash & nemesis matrix across live `ethrex + RocksDB + ethrexdb` (`CrashMonkey`/`PoWER` write-order recovery + purpose-built L1 RPC / Engine API concurrent history checker, expanding toward Elle once the history model matures). |
| **CockroachDB (`roachtest` + Metamorphic + Differential)** | `soundness/parallel_equiv/` + 8 Block-STM tests, `fuzz-diff` 1-tx differential harness (`guest-v2` + `levm`/`revm`/`geth` adjudicated by `execution-specs`), `drift-guard`, and Codex's `DQP` Merkle pilot. | **(4)** Multi-Tx + Invalid-Block full-block differential fuzzer + unified metamorphic suite (`Full Sync == Snap Sync` incl. full contract bytecode completeness, `clean == reorged`, `cold == prewarmed == prepared_reads == Block-STM == build_payload == stateless guest`) + wiring `soundness/check-all` into required PR GitHub Actions CI + Alive2-style bounded SMT for LEVM BB-IR & `u256_div`/`bn254` Barrett. |

#### Next-2-Weeks Priority Allocation & Verification Maturity Table
- **Engineering focus balance (next 2 weeks):** **40%** hybrid EthrexDB + Snap Sync soundness · **35%** execution equivalence & Block Production / Stateless Proving parity · **15%** VOPR & `spawned_sim` hardening · **10%** targeted pure-Rust SMT/Kani proofs.

| Workstream / Gate | Modeled | Implemented | Regression-Tested | In CI | In Release Image |
| :--- | :---: | :---: | :---: | :---: | :---: |
| Wave 1 Drift Guard + TLA+ (`#7930`, `#7961`) | Yes | Yes | Yes (21 mutants) | Yes (`pr_soundness.yaml` PR + nightly `planted`) | N/A (out-of-binary) |
| Wave 1.5 Miri + `RETURNDATACOPY` (`#7931`) | N/A | Yes | Yes | Yes (`miri.sh`) | Yes (fix only) |
| `EvmError::is_local_failure()` (`#7761`) & `StoreError` FCU mapping (`fork_choice.rs:964-966`) | Yes | Yes | Yes | Yes | Yes |
| P0 Reorg/Crash Fixes (`P0.C6`–`P0.C10`, `U1`/`U2`/`U4` in `PR #7933`) | Yes | Yes (PR open) | Yes (PR open) | Pending merge | Pending merge |
| P0 `debug_executionWitnessByBlockHash` (`#7934`) | N/A | Yes | Yes | Yes | Yes |
| Mega-Batch #4 LEVM BB-IR + Block-STM + `-41` `unsafe` (`#7940`, `#7961`) | N/A | Yes | Yes (9 Block-STM adversarial + 5-way parity + Miri) | Yes (`pr_soundness.yaml` + Miri CI) | Yes |
| `soundness/vopr/` (L1 Multi-Node + Competing `build_payload` + Stateless Proving + `spawned 0.9.2` PCT/DFS/Watchdog/`sometimes!()`) | Partial (`L2LedgerModel`) | Yes | Yes (17 Tokio + 6 `spawned_sim` + 200-seed soak + 5/5 mutants) | Yes (`pr_soundness.yaml` `vopr` + `vopr-sim` PR + nightly `vopr-soak`) | N/A (out-of-binary) |
| EthrexDB v6 Default Cutover + Snap Sync Phase 1 & 2 (`#7941`, `#7948`, `#7952`, `#7954`, `#7961`) | Partial | Yes | Yes (`14/14` self-heal, `10/10` release `SIGKILL`, `10k`-flush skew test, 6-way `backend_equiv`, live Labs `utility` + 32 GiB `sigma`) | Yes (`pr_soundness.yaml` `backend-equiv` + L1 CI) | Yes (default Linux L1 snap) |
| Optimization-Independence Parity (`#7946`, `#7953`, `#7955`, `#7960`, `#7962`, `P0.G3`) | N/A | Yes | Yes (`128/128` AB/BA, 6-dim `optimization_independence` matrix, BAL equivalence, panic/cancel/unwind tests, `(0, 0)` pin leaks) | Yes (`pr_soundness.yaml` `backend-equiv` + L1 CI) | Yes |

#### Explicitly Deferred / Non-Goals (Avoid Premature Effort)
- **General transactional Jepsen Elle:** Deferred; bounded Porcupine linearizability (`spawned_test::linearizability`) covers current L2/Engine API state machines without unnecessary graph-inference complexity.
- **Full-node exhaustive syscall replay:** Deferred; prefer targeted volatile-WAL fault storage in VOPR (`soundness/vopr/`) plus real Linux `SIGKILL` / `dm-flakey` hardware chaos in Phase 4.
- **Full Lean 4 formalization of LEVM:** Deferred; keep Lean/Kani targeted strictly at bounded pure-Rust protocol math/parsers (EIP-8037 2D gas, BAL ordering, RLP/SSZ, pure-Rust u256/field helpers).
- **Whole-program concurrent Kani:** Deferred; Kani is scoped to bounded sequential pure-Rust functions with verified unwind bounds (never stubbed inline assembly or whole-node concurrency).
- **LibAFL coverage-guided fuzzing before multi-tx oracle:** Deferred until P0.A's multi-tx / invalid-block differential oracle lands.
- **Post-BAL cleanup (Wave B):** Strictly gated behind live Mainnet EIP-7928 BAL activation and production evidence (never remove pre-BAL read-ahead/speculative paths prematurely).

#### 5-Phase Master Execution Roadmap & Cleanup Waves
- [ ] **Phase 1 — Eth PandaOps Rollout, P0 Soundness & Snap Sync Fast Sprint:** Roll out `--storage-backend ethrexdb` on Eth PandaOps Labs (fresh Snap Sync, no migrator blocker) + land remaining P0 Soundness (`PR #7933` open; `#7934` & `#7940` merged; Block Production & Stateless Proving Parity P0 pillar; CI wiring) + Snap Sync Fast Sprint (`→ ~60–75 min`).
- [ ] **Phase 2 — Block-STM Parallel EVM & Sub-1ms Merkle Drain:** **Block-STM Commit-Verified Speculative Parallel EVM** on current Mainnet (zero BAL required; target `UTILITY ~6–8 ms` / `SIGMA ~10–12 ms`) + `ethrexdb` Milestone 60 (sub-1 ms Merkle drain) + Ira Block-Local Arena / Forerunner speculative pre-execution. *(Every new Block-STM adversarial test must be explicitly wired into `soundness/Makefile` and CI so nothing sits unrun.)*
- [ ] **Phase 3 — Sub-40-Min Snap Sync, Pure-Rust Fused LEVM IR & Soundness Wave 2:** Sub-40-Min Snap Sync (`#1c` Account→Storage pipelining + `#3` kill `231 GiB` RocksDB staging & scale parallel v6 bulk build `26m → ~6–8m`) + Pure-Rust LEVM Fused Bytecode IR (zero JIT) + Soundness Wave 2 (multi-tx/invalid-block `fuzz-diff`, bounded pure-Rust Kani/SMT proofs, `spawned 0.9.2` production watchdog).
- [ ] **Phase 4 — Complete RocksDB Removal & `1,000`-Cycle Hardware Power-Loss Chaos (Cleanup Wave A):** `ethrexdb` Stage 2 pure-Rust static files + EIP-4444 + compressed `CodeSlab` (`→ ~130 GiB` disk + single-DB atomic `RootPage`) + S2–S5 `1,000`-cycle real power-loss chaos (`SIGKILL` / `dm-flakey`). **Cleanup Wave A (2–4 weeks post-stability):** **delete** `rocksdb` dependency/flags/staging and temporary safeguards (1) Two-DB Startup Head Reconciler & (2) RocksDB↔EthrexDB Backend-Switch Reset; **keep** (3) Graceful `SIGTERM` Flush, (4) Cgroup-Aware RAM Budget, and (5) strictly opt-in `ETHREX_AUTO_RESET_*` / `ETHREX_DATA_EPOCH` escape hatch (default `OFF`).
- [ ] **Phase 5 — EIP-7928 BAL Whole-Block Planner & 24/7 VOPR:** **EIP-7928 BAL Whole-Block Planner (`~3–5 ms` blocks / `5–10+ Gigagas/s`)** + **Full `ethrex` TigerBeetle-Style VOPR (`--cfg spawned_sim` 24/7)**.
- [ ] **Phase 5b — Post-BAL Mainnet Cleanup (Cleanup Wave B & Wave C):** Only *after* EIP-7928 BAL is live and finalized on Mainnet with production evidence, delete pre-BAL heuristic access predictors, speculative Tier-3 `ReadAhead` / `shadow_prewarm` / monster-sender heuristics, and pre-BAL optimistic conflict-retry scaffolding on the live-head hot path, collapsing execution onto ONE deterministic BAL Whole-Block Physical Planner + Ira Block-Local Memory Arena (retaining minimal sequential fallback for historical pre-BAL replay). In parallel (**Wave C**), retire temporary A/B env flags (`ETHREX_BLOCK_STM_*`, `ETHREX_PREPARED_READS_*`, `ETHREX_BB_IR_*`) after graduation or discard.

---

Track actual denominators — **a skipped/unsupported oracle must never inflate agreement rates.**

### 1. Semantic & Oracle Coverage
| Surface | Current Baseline | Target |
| :--- | :--- | :--- |
| **`fuzz-diff` scope** (`crates/guest-program-v2/fuzz-diff/`) | 1-tx (rejection, revert, halt, success); checks receipt fields, gas, logs, post-state, Amsterdam BAL (import-produced); runs `guest-v2`, `levm` (serial + builder per-tx + parallel BAL), `revm`, `geth`, `spec` (`3,600s` nightly + `planted/check.sh`). Rejects Hegota/frame (`oracle/levm.rs:81`); filters system-contract effects from tx diff. | Full multi-tx & multi-block valid + invalid corpus across **Amsterdam, BPO2, and Hegota**; full block roots + independently supplied adversarial BALs + system-phase outputs + complete witness/proof runs. |
| **Per-oracle accounting** | Reports agrees/excluded/disagrees/unsupported/failed (`outcome.rs:92`, `run.rs:85`). | Track `Compared`, `Mismatch`, `Excluded`, `Unsupported`, `Timeout`, `HarnessError` independently per `(fork × entry_point × oracle)` with pinned oracle commit/version & reported field set. |
| **State-view parity** | Offline `crates/storage/integrity.rs` (snapshot only, omits in-memory layers); Snap2 pivot root check (`snap2/generate.rs:38`). | Next-block execution & read parity across trie-only, partial flat gen, flat-only, `FlatStateCache` warm/reorg, and reopened DB. |
| **L2 Rust ↔ Guest ↔ Solidity** | Unit tests (incl. chain-ID regression `guest-program/src/l2/output.rs:78`); no continuous 3-way differential harness. | Continuous 3-way differential verification of guest journal bytes vs `OnChainProposer.sol` (single + aggregated) & `CommonBridge.sol`, plus separate real-proof verification lane. |

### 2. Sensitivity, Safety & Tooling Coverage
| Metric | Current Baseline | Target |
| :--- | :--- | :--- |
| **`unsafe` inventory** (`.github/unsafe-inventory.txt`) | **1,240 tokens / 68 files** (reduced `-41` net in `#7940` from `1,281` / 69 files): Miri-tagged pure-Rust unsafe + exempt mixed/FFI/target-only/test files. Keyword counts ≠ executed branches. | Track **executable unsafe coverage by `(crate × target × feature × named test)`**; cover every Miri-reachable pure-Rust path in `levm` & `guest-program-v2`, and explicitly pair every Miri-unreachable path (TCO `become`/`rust-preserve-none`, SIMD/asm, ZisK syscalls) with native ISA/ELF differential tests. |
| **Planted-bug mutation gates** | `fuzz/` decoder mutants (`pr-daily_fuzz.yaml:217`) + `fuzz-diff` 1-tx mutants (`daily_difffuzz_levm.yaml:110`: missing BAL, BAL order, receipt success, block gas). | Track **mutants killed by expected assertion**, **survivors**, **excluded/unreported fields**, and **oldest unresolved disagreement** across every P0–P3 invariant below. |
| **Sanitizers & checked profiles** | `release-fast` test profile arms `debug-assertions` + `overflow-checks` (`Cargo.toml:71`); default `release` disables both (`Cargo.toml:58`); no Rust ASan/TSan or C/C++ UBSan CI lanes. | Nightly Rust ASan + TSan lane + C/C++ UBSan lane (FFI); paired `release-fast` vs production `release` replay; cold consensus math checked with zero hot-path regression. |

### 3. Replay, Exploration & Performance Gates
| Metric | Current Baseline | Target |
| :--- | :--- | :--- |
| **Deterministic sim (`spawned`)** | Root `Cargo.toml` still on `0.8.0` (`Cargo.toml:152`); `soundness/vopr/` now ships `spawned-concurrency`/`spawned-rt`/`spawned-test` `0.9.2` with `--cfg spawned_sim` L2↔L1 actor sim + linearizability checker + multi-node VOPR (`ethrex-vopr`) & 5/5 planted-bug gate. | Upgrade production workspace to `0.9.2` + `spawned-test` in test consumers' `[dev-dependencies]`; 100% strict replay pass rate; report unique failure signatures, serial/native-parallel hit counts, native ISA & actual ZisK runs, DFS bounds, PCT params, explored schedules, pending ops, and inconclusive histories. |
| **Native vs sim fidelity** | No dedicated native multi-worker schedule-stress lane. | Native multi-worker schedule-stress & ISA differential lanes paired with `spawned_sim` (so inlining pools in sim never hides real OS-thread races). |
| **Perf & resource ceilings** | `pr_perf_blocks_exec` label-gated; `pr_perf_build_block_bench` PR trigger commented out; `GlobalAlloc` memory bounds only in `guest-program-v2`. | Paired base/candidate perf artifacts on every production-touching PR + release `cargo tree` feature check + separate adversarial memory-ceiling binaries (reporting input class, bound, peak RSS, native vs sim). |

---

## Verification Contract (Required for Every Task Below)

No task is "Done" on `"CI green"` alone. Every completed invariant must record a row in the [Invariant Registry](#invariant-registry) with:
- **Invariant** (exact property & expected verdict: valid, specific rejection error, or internal invariant panic)
- **Production entry point** (exact symbol/path — never a test-only copy)
- **Fork / target / ISA** (e.g. Amsterdam / BPO2 / Hegota; `x86_64` AVX-512 vs scalar; actual ZisK ELF)
- **Independent oracle** (e.g. `geth`, `revm`, `execution-specs`, `guest-v2` vs `levm` — noting where code is shared, e.g. `guest-v1` shares host validator code)
- **Minimum cases / exploration bounds**
- **Planted failure** (unmutated control passes; planted mutation reaches the intended validator and fails with the *expected* assertion)
- **Replay bundle** (inputs + scheduling tape + fault log + oracle commit/version + ISA/provider + build flags)
- **CI job & owner**

---

## P0 — Consensus Invariants, Release Differential Fuzzing & Attainable Safety Lanes

Run **P0.A, P0.B, and P0.C in parallel** — all three target silent consensus splits directly without touching hot-path performance.

### P0.A — Deterministic Full-Block Acceptance, Witness/Proof Binding & State-View Corpus

Start with a small, deterministic corpus of signed fixed-body blocks and short multi-block forks executed through real production entry points (`build_payload_with_transactions` at `crates/blockchain/payload.rs:2501`, serial import, **native** parallel BAL import, and stateless guest validators).

- [ ] **P0.A1 — EIP-7928 (BAL) 3-Property & Adversarial Supplied-BAL Suite**
  - Entry points: `crates/common/validation.rs:272,352` (BAL hash & size validation), `crates/vm/backends/levm/mod.rs:13522` (parallel BAL execution), `levm/mod.rs:13244` (`validate_bal_covers`), `levm/mod.rs:13104` (`bal_to_account_updates`).
  - Verify three distinct properties: (1) canonical wire bytes & commitment, (2) exact per-index observations (`0` pre-exec, txs `1..=n`, `n+1` withdrawals — including read-only accesses, writes restored to original value, code set-then-cleared), and (3) serial ≡ **native** parallel state roots, receipts, and persisted updates.
  - **Mutation discipline:** For every semantic BAL mutation (missing/extra/swapped index/wrong value), **recompute the BAL commitment and enclosing block hash** so the test actually reaches `levm/mod.rs:13244,13522` instead of failing early at header-hash check.
- [ ] **P0.A2 — EIP-8037 Multi-Transaction 2D Gas Accounting**
  - Entry points: `crates/blockchain/payload.rs:3349-3358` (block finalize 2D gas accounting), `payload.rs:3510-3551` (post-exec 2D block gas overflow check), `crates/guest-program-v2/crates/stateless/src/execution.rs:378` (guest output checks).
  - Test multi-tx blocks where *different transactions dominate regular vs state gas* (a 1-tx test cannot distinguish `max(sum_regular, sum_state)` from `sum(max(reg_i, state_i))`), exact-limit vs `+1` rejection, and reverts restoring the state-gas reservoir.
  - Run identical signed bodies across `build_payload_with_transactions`, serial import, native parallel import, and Amsterdam guest stateless execution.
- [ ] **P0.A3 — EIP-7702 & Dedicated Hegota / EIP-8141 Frame-Tx Lane**
  - **7702:** Cold vs speculative authority recovery (`crates/vm/levm/src/utils.rs`), repeated authorities across txs, delegation set/clear, and authorization-state survival vs rollback at exact failure phases (`crates/vm/levm/src/vm.rs`).
  - **8141 (dedicated Hegota lane — `fuzz-diff` currently rejects Hegota at `oracle/levm.rs:81` and `guest-v2` only dispatches Amsterdam/BPO2):** Frame approval, payer & nonce effects, per-frame rollback/logs (`crates/vm/levm/src/vm.rs`), plus mempool reservation conservation under expiry, replacement, and FCU revalidation (`crates/blockchain/mempool.rs`, `crates/blockchain/blockchain.rs:9038-9042`). Keep mempool policy rejection strictly distinct from block invalidity.
- [ ] **P0.A4 — Full Block Commitments, System-Phase Outputs & Fork-Boundary Chains**
  - Track **system-phase outputs** (`EIP-4788`, `EIP-2935`, `EIP-7002`, `EIP-7251`, `EIP-8282`, withdrawals, `requests_hash`) separately from normalized tx comparisons.
  - Compare full MPT `state_root`, `receipts_root`, `logs_bloom`, `transactions_root`, `withdrawals_root`, `requests_hash`, and `block_access_list_hash` across multi-block chains (`2..=16` blocks) crossing fork activations (`Fork N → Fork N+1`) and `BLOCKHASH` windows.
- [ ] **P0.A5 — EIP-8025, Guest v1 vs v2 vs Actual ZisK ELF & Native `EXECUTE` Precompile**
  - Entry points: `crates/guest-program/stateless-validator/src/lib.rs:3` (v1), `crates/guest-program-v2/crates/stateless/src/lib.rs:55` (v2 dispatch), `crates/common/types/block_execution_witness.rs:463` (witness header validation), `crates/guest-program-v2/bin/zisk/src/main.rs:49` (actual ZisK entry), `crates/vm/levm/src/execute_precompile.rs:42` (native `EXECUTE`).
  - Feed identical schema-prefixed bytes into v1 host, v1 guest, v2 native, and **actual ZisK ELF** where schemas overlap (note v1 shares host validator code, so v2/spec carry true independence). Check exact output bytes + verifier binding of `(input, output, expected_program_id)`.
  - Corrupt witness coverage, ancestor linkage, code preimages, and commitments independently — assert stage-specific verdicts distinguishing *missing state* from *invalid state*.
  - Test native `EXECUTE` separately for `CALL` failure vs returned unsuccessful validation + exact gas charge.
- [ ] **P0.A6 — Trie, Flat-KV & `FlatStateCache` Epoch Parity (Next-Block Reads!)**
  - Entry points: `crates/blockchain/flat_state_cache.rs:1608` (cached fill & generation), `:2077` (enqueue entry; generation checks at `:2083,2100,2161`), `crates/storage/store.rs` (flat storage-root), `crates/networking/p2p/sync/snap2/generate.rs:38` (Snap2 root check), `crates/storage/integrity.rs:415`.
  - A matching root at handoff does not rule out stale reads on block $N+1$. Compare account, code, and slot reads **and the next block's execution output** across trie-only, partial flat generation, flat-only, warm cache, and reopened DB under wipe/recreate, zero-vs-absent, delayed fill across reorgs, generation-marker boundaries, and stale Snap2 pivots attempting to publish into a new epoch.
- [ ] **P0.A7 — L2 Bridge & Proving Commitment Binding (Promoted to P0)**
  - Entry points: `crates/guest-program/src/l2/program.rs:18` (guest execution & blob binding), `l2/output.rs:78` (chain-ID regression), `crates/l2/contracts/src/l1/OnChainProposer.sol:604` (public input reconstruction) & `:452` (aggregated verification), `crates/l2/contracts/src/l1/CommonBridge.sol:647` (bridge consumption).
  - Compare actual guest journal bytes against Solidity reconstruction for single and aggregated verification; verify binding of prior verified root & blob commitment; assert failed verification leaves verified tip and withdrawal eligibility unchanged.
  - Keep **actual proof verification** in a distinct lane from fast in-process (`revm`) contract-plumbing differential tests.
- [ ] **P0.A8 — Block Production Soundness & CL/MEV Oracle Suite (5 Oracles)**
  - Entry points: `crates/blockchain/payload.rs` (`build_payload`, `build_payload_with_transactions`), `crates/blockchain/mempool.rs`, `crates/common/types/blobs_bundle.rs`, `crates/networking/rpc/engine/{fork_choice,payload}.rs`.
  - Five CI-only zero-runtime-overhead oracles inside root `soundness/`:
    1. **Cross-client Engine round trip:** Drive real `FCU → getPayload` JSON at each fork boundary (incl. V6 for Amsterdam), import on an independent EL seeded with the exact parent, require `VALID` + matching hash, and independently replay withdrawals & EIP-7685 requests.
    2. **CL KZG blob oracle on returned JSON:** Flatten versioned hashes in tx order, recompute commitments, verify the full fork-appropriate KZG proof batch (`BlobsBundleV1` blob proofs pre-Osaka vs `BlobsBundleV2` 128 cell proofs Osaka+), and derive `blobGasUsed` from the body across full, reconstructed `eth/72`, mixed-ingress, and fork-transition bundles.
    3. **Rejected-transaction erasure:** From the same parent & accepted prefix, compare a build that attempts a rejected tx with one that omits it, replay the identical suffix, and assert bit-identical state, receipts, BAL bytes/indices, both EIP-8037 gas counters, blob bundle, and `blockValue` (incl. 7702 auths & 8141 payers; valid EVM `REVERT` stays included; injected rollback failure aborts publication).
    4. **Independent block-budget model:** Independently verify gas reservations, both EIP-8037 2D gas dimensions, post-refund receipt sums, blob count, finalized BAL item cap, and exact final `block.length() <= MAX_RLP_BLOCK_SIZE` across RLP prefix-width boundaries.
    5. **Reorg, mempool & deadline state machine:** Two same-height parents + fake clock + controlled worker stalls interleaving FCU, freeze, eviction, and concurrent replacement; assert retained IDs replay on their own parent, frozen entries never mutate, monotone `blockValue`, nonce/8141 reservation conservation, and ready fallback before deadline.

### P0.B — Production-Equivalent Release Differential & Coverage-Guided Semantic Fuzzing

Exercises native codegen, accelerated ISAs, real parallel threads, and dark parser/execution branches that neither Miri nor `spawned_sim` can see.

- [ ] **P0.B1 — Release ISA/Crypto & Native-Parallel Differential Lanes**
  - Compare **production release binaries** across portable vs accelerated crypto/ISA paths (`crates/common/crypto/`: `u256_div.rs`, `bn254/fields.rs`, `blake2f/x86_64.rs`, `keccak/avx512vl.rs`, `simd_batch.rs`, `kzg.rs:82`; `crates/vm/levm/src/precompiles.rs:713,1173,1646`) and across host C (`blst`/KZG) vs guest providers on **both valid inputs and rejection behavior**, including single-vs-batch APIs and limb boundaries (`0`, `1`, `p-1`, `p`, `2^256-1`).
  - Run a **native multi-worker schedule-stress lane** comparing serial vs native parallel execution, prewarm, and merkleization (compensating for single-threaded `spawned_sim`).
  - Preserve provider, ISA, and compiler flags in every replay artifact.
- [ ] **P0.B2 — Ingress Canonical-Encoding & Commitment Fuzzing (RLP / SSZ / KZG)**
  - Entry points: `fuzz/Cargo.toml:39`, `crates/common/types/stateless_ssz.rs:206` (progressive SSZ root) & `:402` (public input), `crates/common/crypto/kzg.rs:82`.
  - Test **acceptance at each actual ingress** and **canonical byte uniqueness** for every commitment-bearing encoding (round-trip tests alone allow two bugs to silently normalize bad bytes). Separate blob sidecar verification, block versioned hashes, and point-evaluation precompile semantics; apply KZG proof mutations at interfaces that actually receive proofs.
- [ ] **P0.B3 — Coverage-Guided Semantic Differential Fuzzing & 24/7 Runner**
  - Extend `fuzz/` (`libFuzzer` / `LibAFL`) from decoder-only fuzzing into **coverage-guided semantic differential fuzzing** at fast in-process boundaries (`levm`, `guest-v2`, `revm`, RLP/SSZ/BAL parsers), promoting interesting/disagreeing seeds to slower external oracles (`geth`, `execution-specs`) and full block/proof runs.
  - **Invalid-Block Mutation Differential Fuzzing:** Systematically mutate valid multi-tx blocks — off-by-1 header fields, EIP-7918 reserve-price / excess-blob-gas edges, non-canonical RLP, trailing bytes, KZG proof edges, EIP-7702/8141 edges, and 1-entry mutated BALs with recomputed BAL/block hashes — and assert **100% `VALID` vs `INVALID` agreement** against `geth`, `reth`, and `execution-specs`.
  - Pin every oracle's revision, fork, supported tx types, and reported fields; enforce strict accounting (`Compared`, `Mismatch`, `Excluded`, `Unsupported`, `Timeout`, `HarnessError`).
  - Move long campaigns off `1h/day` GHA onto a dedicated 24/7 runner with persistent corpora and automatic crasher minimization.
  - *Deferred behind Kani / Aeneas / Verus:* out-of-binary **SymCC** (USENIX Security '20) concolic seed generation for tight Z3 branch guards (EIP-8037 2D gas boundaries, nested `CALL` stipends, BAL/RLP length guards).

### P0.C — Attainable Memory Safety, Bounded Formal Checks & Checked Arithmetic

- [ ] **P0.C1 — Miri Onboarding for `levm` & `guest-program-v2` (With Explicit Fidelity Limits)**
  - First smoke-test the pinned Miri nightly (`.github/scripts/miri.sh`) against `crates/vm/levm/src/tco_dispatch.rs:109,129` (`become` + `rust-preserve-none` ABI) and reached intrinsics; document any unsupported codegen paths explicitly and cover them via P0.B1 release differential tests.
  - Feed minimized in-process fixtures/crashers into Miri (keep subprocess spec calls outside Miri) under both Stacked and Tree Borrows; refactor `.github/unsafe-inventory.txt` tracking so we measure **executed unsafe paths by `(crate × target × feature × test)`**, not just raw keyword counts.
- [ ] **P0.C2 — Bounded Pure-Rust Kani Proofs (Not Fake Stubs Over Asm)**
  - Use Kani strictly for **bounded pure-Rust invariants** with explicit verified unwind bounds (e.g., RLP/SSZ length/bounds parsers, BAL ordering/cap validators, EIP-8037/7918 fee/gas formulas, `u256`/field pure-Rust reference routines).
  - Do **not** stub out inline assembly or ZisK syscalls (`modexp384.rs`) and call it verified — cover shipped asm/syscall paths via P0.B1 native ISA & actual ZisK ELF differential tests (plus instruction-level SMT only where an explicit ISA model exists).
- [ ] **P0.C3 — Nightly Sanitizers (Rust ASan/TSan + C/C++ UBSan)**
  - Add nightly Rust **ASan** and **TSan** jobs over multi-threaded runtime suites (`storage`, `blockchain`, `trie`, `p2p`), and a separate native **C/C++ UBSan** lane for FFI dependencies (RocksDB/`blst`/C bindings). Record instrumented crates and unsupported paths per run.
- [ ] **P0.C4 — Cold-Path Checked Arithmetic & Strict Lints (Paired With Release Replay)**
  - Keep `release-fast` (`overflow-checks = true`, `debug-assertions = true`) paired with **production `release`** replay on the P0.A/P0.B corpora, classifying every arithmetic edge case as *protocol wrap*, *rejected input*, or *violated internal invariant*.
  - Deny `clippy::arithmetic_side_effects`, `unwrap_used`, `expect_used`, and untrusted `indexing_slicing` on cold consensus/control-plane boundaries (header/gas/blob-fee/BAL/L2 accounting) — never regressing hot EVM/trie loops (verified with paired perf evidence).
- [x] **P0.C5 — Model–Code Drift Guard & `EngineApiAndReorgCoherence.tla` (Wave 1, local gate; CI wiring pending follow-up PR)**
  - Maintain a **zero-runtime-overhead compile-time & test-only Drift Guard** (`soundness/drift_guard/`) so edits to critical consensus/Engine-API surfaces require updating the corresponding formal model and soundness tests in the same PR:
    - Exhaustive wildcard-free locks (with non-coercing exact field-type bindings) on `Fork`, `TxType`, `EnvelopeTxType`, `PayloadValidationStatus`, `PayloadStatus`, `SyncMode`, `Opcode`, `InvalidBlockError`, `ChainError`, `ForkChoiceElement`, `InvalidForkChoice`, `EvmError`, gas-schedule/block-size constants (including LEVM's independent blob-gas copies), and bytewise FNV-1a protocol fingerprints.
    - Formal TLC-checked TLA+ spec (`soundness/tla/EngineApiAndReorgCoherence.tla`, 30 actions / 54 grounded instances, 46 TLA+ vars / 48 Rust fields packed in 114 bits, `52,214,775` distinct reachable states, `356,156,654` TLC generated states, `312,996,243` Rust BFS transitions incl. `Init`, exact BFS diameter `103` with `Init = 1` at `MAX_EPOCH = 1`) modeling `newPayload` (`VALID`/`INVALID`/`ACCEPTED`/`SYNCING`, `activeSubmitted` provenance across early flushes, explicit pending-parent/payload wait barriers, `HasBlockData(b)` on both existing-block `VALID` paths requiring live re-execution of evicted canonical blocks when their parent is executable while immediately short-circuiting already-materialized+validated blocks, buffered-parent recognition on `ACCEPTED` stash per `store.rs:3558-3576`, and separate live `liveStashed` vs. durable `stashedMarkers` suppressing renewed markers on already-validated/canonical-mapped blocks) → execution & `state_root` verification → `PendingTrieRoots` / `BlockDataBuffer` staging & exact `stagingAddedBuf` rollback (allowing re-execution of buffered blocks) → phased single-threaded `PersistWorker` (`PersistInstallLayer` → `PersistFlushHeaders` / `PersistFlushFail`, maintaining exact insertion-ordered `layerOrder` so `CommitPrune` retains all newer layers incl. siblings while pruning older detached layers per `layering.rs:1420,1523-1539`, populating `TrieLayerCache.validated_blocks` in phase 1, snapshotting all buffered entries incl. `stagingInFlight`, clearing `liveStashed` in phase 1 and durable `stashedMarkers` post-flush, deferred `flushErrPending`, tracking durable `flushedUpto` vs. in-memory `bufFlushedUpto`) and single-root disk trie commit → canonical-map-driven link-block shallow `forkchoiceUpdated` (sharing `ShallowFcuReady` with `DeepReorgStart`, deriving `IsCanonical`/`FcuLinkBlock`/`FcuBranchSet`/`UpdateCanonical`/`DeepReorgPivot` from `canonical`, enforcing `Materialized(link)` & `link \notin pendingTrie`, consulting `liveStashed`) and incremental non-rendezvous direct stashed-branch replay (`StashReplayStart` with independent `reorgIsOverlay`/`stashPivot` running even while an older `DeepReorgMarker`/overlay remains active, preserving existing markers on `None` FCU completion, and allowing independent abort preserving `flushErrPending`) → step-by-step deep reorg (dispatched strictly on `~ShallowFcuReady(t)` with `HasBlockData` ancestors, canonical-map `DeepReorgPivot` + `edge >= to_block` + exact `JournalMatchesCanonical` permitting `canonical[Height[k]] \in {0, k}`, separate volatile `reorgPivot` vs. durable `markerPivot`/`markerOldTip`, worker rendezvous on start & abort resetting `validatedLive` on cache swap under the safe `P0.C6`/`P0.C8` contracts, async replay persistence, pending-layer `DeepReorgComplete` pinning `flushedUpto >= Height[reorgPivot]` under the safe `P0.C10` contract, durable `DeepReorgMarker`, strictly mutually exclusive layer-backed `ReconcileReorgMarker` under the safe `P0.C9` contract, persistence-gated `RegenerateCanonicalLayer`) → pinned-view `FlatStateCache` independent slot value, non-redundant `pendingFillEpoch` check, and saturation-only `pendingFillValid` ABA guard → `SIGKILL` crash (independent relational crash-time oracle + `Recover` running `store.rs:12301-12316`'s walk, seeding `bufFlushedUpto`, rewriting durable `flushedUpto`, verifying `markerOldTip = diskTrieRoot` to restore `reorgOverlayActive`/`reorgPivot` from durable `reorgMarkerActive`/`markerPivot`, and pruning stale canonical entries above `recHead` under the safe `P0.C7` contract before hydrating `liveStashed`), proving 6 independent safety invariants, non-vacuous state-changing non-crash successor existence on every live state, and 2 temporal liveness properties.
    - Bidirectional `.tla` ↔ `.cfg` ↔ Rust BFS ↔ trace validator registry lock (arity/domains/constants/fairness/duplicates) + 8 `syn`-parsed unique-function & direct-unconditional statement checks + `.github/unsafe-inventory.txt` lock (currently enforced locally via `REQUIRE_TLC=1 make -C soundness check-all`; dedicated GitHub Actions CI job pending follow-up PR).
- [ ] **P0.C6 — Reorg & Engine-API Known Blind Spots (P0 Audit Findings — open in `PR #7933`; `#7761` landed `EvmError::is_local_failure()` and `InvalidForkChoice::StoreError` is already mapped to internal RPC error at `crates/networking/rpc/engine/fork_choice.rs:964-966`)**
  - **`InvalidForkChoice::StoreError` status (already fixed on `main`):** `crates/networking/rpc/engine/fork_choice.rs:964-966` maps `InvalidForkChoice::StoreError` to `Err(RpcErr::Internal(_))` so transient storage/IO errors never return `INVALID`.
  - **`Store::abort_reorg()` early-return on deferred `Ping` flush error (`crates/storage/store.rs`, `crates/blockchain/fork_choice.rs`):** discovered during Wave 1 TLA+ formal modeling (proven unsafe by planted Mutant 3i!; fixed in `PR #7933`): if a deep-reorg replay step encounters a deferred `flush_block_data` error, `abort_reorg()`'s `rendezvous_persist_worker` receives that error from `Ping` and returns `Err` *before* replacing `TrieLayerCache` (while `AbortReorgGuard::drop` still calls `clear_flat_state_cache()`). The unmarkered volatile pivot overlay and replay layer stay installed, letting a subsequent shallow FCU canonicalize the side-chain block without writing `DEEP_REORG_MARKER_KEY`; a crash afterward leaves an unreadable canonical head (`HeadAlwaysReadable` violated). Fix in `PR #7933`: always clear `TrieLayerCache` after the worker acknowledges `Ping` (re-recording any deferred flush error without skipping the cache reset).
  - **`P0.C7` — Stale `CANONICAL_BLOCK_HASHES` retention on crash recovery (`crates/storage/store.rs:12763-12820` `anchor_to_durable_head`, `crates/blockchain/fork_choice.rs`):** discovered during Wave 1 TLA+ formal modeling + Round-8 audit (proven unsafe by planted Mutant 3j!; fixed in `PR #7933`): `Store::anchor_to_durable_head` re-anchors `LatestBlockNumber` down to `head < latest` on crash recovery *without* deleting `CANONICAL_BLOCK_HASHES[(head+1)..=latest]`, and `is_canonical(store, n, hash)` does not bound `n <= latest`. Fix in `PR #7933`: atomically delete `CANONICAL_BLOCK_HASHES[(head+1)..=latest]` inside `anchor_to_durable_head` BEFORE hydrating `stashed_accepted_blocks`, AND bound `is_canonical` to `block_number <= latest`.
  - **`P0.C8` — Nested deep-reorg abort destroys prior overlay required by live `CanonHead` (`crates/storage/layering.rs`, `crates/blockchain/fork_choice.rs`, `crates/storage/store.rs`):** discovered during Wave 1 TLA+ formal modeling + Round-11 audit (proven unsafe by planted Mutant 3k & `regression_p0_c8_nested_overlay_abort_preserves_head_readability`!; fixed in `PR #7933`): after a deep rewind leaves `CanonHead` readable only through the active overlay, a nested deep reorg that aborts clears `TrieLayerCache` to `overlay = None` and strands live `CanonHead`. Fix in `PR #7933`: restore any active `DEEP_REORG_MARKER_KEY` overlay in `Store::abort_reorg()` (or reject overwriting an active overlay required by `CanonHead`).
  - **`P0.C9` — Post-abort ordinary disk-rooted commit leaves stale `DEEP_REORG_MARKER_KEY`, bricking restart recovery (`crates/storage/store.rs`, `crates/storage/reorg_marker.rs`):** discovered during Wave 1 TLA+ formal modeling + Round-11 audit (proven unsafe by planted Mutant 3l & `regression_p0_c9_post_abort_commit_clears_stale_marker`!; fixed in `PR #7933`): once `abort_reorg()` clears `trie.overlay()` to `None` while durable `DEEP_REORG_MARKER_KEY` remains on disk, a subsequent ordinary disk-rooted commit skips deleting `DEEP_REORG_MARKER_KEY` and fails restart recovery. Fix in `PR #7933`: delete `DEEP_REORG_MARKER_KEY` inside `commit_to_disk_with_fkv_trust` whenever `deep_reorg_marker_active` is set on any disk-rooted commit.
  - **`P0.C10` — `DEEP_REORG_MARKER_KEY` written while `FLUSHED_UPTO_KEY < pivot_number` breaks restart recovery (`crates/storage/store.rs`, `crates/storage/reorg_marker.rs`, `crates/blockchain/fork_choice.rs`):** discovered during Wave 1 TLA+ formal modeling + Round-12 audit (proven unsafe by planted Mutant 3m & `regression_p0_c10_deep_reorg_marker_pins_flushed_upto_floor`!; fixed in `PR #7933`): writing `DEEP_REORG_MARKER_KEY` without raising `FLUSHED_UPTO_KEY = max(flushed_upto, marker.pivot_number)` breaks restart recovery after a crash. Fix in `PR #7933`: atomically raise `FLUSHED_UPTO_KEY` when writing `DEEP_REORG_MARKER_KEY`.
  - **CRC32C checksums + paired write/read boundary `assert!`s on persisted recovery metadata (`crates/storage/journal.rs`, `crates/storage/reorg_marker.rs`):** While RocksDB remains active, protect persisted `JournalEntry` and `DeepReorgMarker` records with CRC32C checksums and paired write/read boundary `assert!`s so silent torn writes or corruption fail closed at the storage boundary instead of poisoning crash recovery.
  - **Wrong-branch storage bugs (`U1` / `U2` / `U4` in `crates/storage/store_reorg_known_bugs_tests.rs`):** fixed and un-ignored in `PR #7933` (enforced in CI upon merge).
  - **Dual FCU / FullSync reorg ownership:** unify or strictly serialize reorg ownership between Engine API FCU and FullSync so concurrent branch switches cannot race on canonical pointers, `TrieLayerCache`, or `FlatStateCache`.

---

## P1 — Prove `spawned 0.9.2` Simulation on ONE High-Value State Machine First

Do **not** broadly migrate P2P or Storage until a single consensus-critical state machine proves end-to-end replay, shrinking, and bug-finding power.

- [ ] **P1.1 — Isolated `spawned 0.9.2` Upgrade & Feature-Graph Audit**
  - Upgrade `spawned-concurrency` and `spawned-rt` from `0.8.0` → `0.9.2` in `Cargo.toml` in a standalone PR; add `spawned-test = "0.9.2"` only to test consumers' `[dev-dependencies]` (optionally version-pinned in `[workspace.dependencies]`).
  - Run paired base/candidate perf benchmarks + `cargo tree` release feature-graph check to confirm zero transitive test/sim bloat and zero regression.
  - Test `spawned 0.9.2`'s native stall `Watchdog` (`D1–D4`) in a dedicated native liveness test (noting D3 starvation probe lives outside `spawned_sim` and `check_now()` only inspects snapshots; use explicit **simulated progress deadlines** inside `spawned_sim`).
- [ ] **P1.2 — First Consensus State-Machine Sim: Engine API Publication OR L2 Watcher/Submission**
  - Pick **one** first (then do the second):
    - **Target A — Engine API (`crates/networking/rpc/engine/in_flight.rs:142,161`, `payload.rs:2454`, `fork_choice.rs`):** Interleave duplicate `newPayload`, `forkchoiceUpdated`, canceled builds, raw V5 fast path vs standard handler, and parent-state availability flips. Assert via `spawned_test::linearizability` (bounded sequential spec) + temporal invariants: no terminal `VALID` before validation, no permanent invalid-ancestor taint on temporary state absence, no stale head publication after a newer FCU.
    - **Target B — L2 Watcher Cursor & Batch Submission (`crates/l2/sequencer/l1_watcher.rs`, `l1_committer.rs`, `crates/l2/sequencer/mod.rs`, `crates/l2/sequencer/utils.rs`, `crates/l2/sequencer/block_producer/payload_builder.rs`):** Model L1 branch replacements both **within** and **beyond** the configured confirmation delay, declaring exact protocol recovery guarantees at each depth. Assert **temporal safety + eventual convergence after faults stop** (canonical message identity, once-only consumption, no double-commit, convergence after restart/retries). Once the 3 remaining raw `tokio` sites (`crates/l2/sequencer/mod.rs:183`, `crates/l2/sequencer/utils.rs:24`, `crates/l2/sequencer/block_producer/payload_builder.rs:30`) are migrated to `spawned_rt`, lock `crates/l2/sequencer/` with `clippy.toml` `disallowed-methods` banning raw `tokio::spawn` / `tokio::time` so future PRs can never silently break `--cfg spawned_sim` determinism.
  - **Done criteria:** Normal and planted-failure runs replay the exact semantic trace from a complete replay bundle (`SPAWNED_SIM_TAPE` + inputs + fault decisions + oracle/build metadata); minimized tapes reproduce the exact assertion; **every race/reorg/recovery path is gated by `spawned_concurrency::sometimes(cond, "label")` / `#[sim_test(sometimes = [...])]`** so CI fails on vacuous passes that never reach the target race; harness reports DFS bounds, PCT settings, explored schedules, pending ops, and inconclusive histories.
- [ ] **P1.3 — Production Stall Watchdog (`spawned 0.9.2` D1–D4)**
  - Wire `spawned 0.9.2`'s dedicated OS-thread stall `Watchdog` (`introspection` feature: D1 long poll, D2 long actor turn/hook, D3 starved async runtime, D4 mailbox hysteresis) into production `ethrex` nodes with structured `spawned::stall` WARN logs, `spawned_watchdog_*_total` Prometheus metrics, and bounded JSON snapshot dumps (newest 16 kept) — staying responsive even when every async worker is deadlocked.
  - Gate merge on paired base/candidate release benchmarks proving zero hot-path latency/RSS regression.

---

## P2 — Live Shadow-Diff Canaries & Historical/Devnet Replay

Keep applicability rules explicit across **historical replay**, **upcoming-fork fixtures**, and **live supported-network canaries**.

- [ ] **P2.1 — External L1 Shadow-Diff Canary**
  - Run an external / opt-in canary process (zero overhead in default release nodes) on Mainnet + Sepolia/Hoodi + upcoming-fork devnets executing every live block through `build_payload_with_transactions` (fixed-body), serial import, native parallel BAL import, and `guest-program-v2` stateless validator, diffing commitments, receipts, BALs, and `requests_hash` against a co-located `geth`/`reth` node.
  - **Done when:** Canary running continuously with 1-bit divergence alerting and automated capture of minimal replay bundles.

---

## P3 — Targeted Control-Plane Simulation & Full ethrex VOPR

Expand `spawned_sim` migration only where a concrete consensus invariant demands it — keeping native multi-worker stress lanes alongside sim.

- [ ] **P3.1 — Sync Verdict Parity (Full Sync ≡ Snap2 ≡ Healing)**
  - Migrate the remaining sync control loops (`crates/networking/p2p/sync_manager.rs`, `crates/networking/p2p/peer_handler.rs`, `crates/networking/p2p/sync/full.rs`, `sync/snap2/`, `sync/healing/`) behind simulated peer/transport boundaries as needed to compare Full Sync, Snap2, and Healing at the exact same materialized checkpoint under moving pivots and Byzantine peers.
- [x] **P3.2 — Multi-Node Coverage-Guided ethrex VOPR (Foundation shipped in `soundness/vopr/`; 24/7 coverage-guided expansion in Phase 5)**
  - Shipped in `soundness/vopr/` (`ethrex-vopr` binary + integration & `--cfg spawned_sim` tests): single-seed deterministic multi-node simulator with TigerBeetle-style swarm config randomization, failure shrinking minimizer, 4 coupled chaos fault domains (multi-node L1 consensus & deep reorgs `1..=16` over a volatile page-cache fault-injecting `StorageBackend`, Byzantine P2P sync & partitions, `spawned 0.9.2` L2 sequencer↔Chaos L1 actor sim with `spawned_test::linearizability` + watchdog liveness, and continuous invariant checking against an independent `BTreeMap` oracle + `ethrex_storage::integrity::check_view`), and a 5/5 planted-bug mutation gate.
  - **Phase 5 expansion (24/7 Antithesis-Style DST):** Feed branch/edge coverage and `sometimes()` novelty feedback directly into `spawned 0.9.2`'s schedule + fault-injection RNG while streaming emitted state-transition traces into live **TLA+ trace validation** (Kuppe ’24) and coupling P0.A's full multi-tx/invalid-block corpus and P3.1's live sync engine (`Full ≡ Snap2 ≡ Healing`).
- [ ] **P3.3 — Adversarial Memory & Resource Ceiling Binaries**
  - Extend `guest-program-v2`'s `GlobalAlloc` `memory_bound.rs` pattern into **separate adversarial test binaries** covering LEVM, RLP/SSZ/P2P decoding, Snap2, and RPC — reporting `(input_class, bound, measured_peak, native_or_sim)`.
  - Any production channel/queue-bound change requires its own correctness + paired performance review.

---

## P4 — Institutional Staker Readiness: Hardware Chaos, Multi-CL Fleet & Public Soundness Dashboard

Built to eliminate the operational reasons institutional stakers (Lido, Coinbase, Kiln, solo stakers) hesitate to run a newer client: silent DB corruption on power loss, OOM kills, disk exhaustion, upgrade regressions, and opaque actor stalls. Every item stays out of hot paths (external harnesses, dedicated soak hosts, or zero-regression OS-thread telemetry).

- [ ] **P4.1 — Real-Hardware Power-Cut & `SIGKILL` Mainnet Chaos Rig ("Jepsen for Mainnet")**
  - Run a dedicated Mainnet chaos node hit randomly every 10–30 minutes with **real OS `SIGKILL` (`kill -9`)** AND **Linux `dm-flakey` / `dm-dust` drop-writes** simulating sudden power loss mid-block, mid-checkpoint, mid-compaction, mid-snap-sync, and mid-reorg.
  - After every single crash, automatically: (1) restart `ethrex`, (2) run a full cryptographic storage/CRC/allocator integrity verification, and (3) cross-check canonical `state_root`, `receipts_root`, and random `eth_getProof`s against an independent reference client (`geth` / `nethermind`).
  - **Done when:** `>= 1,000` real crash/power-loss cycles completed on live Mainnet state with `0` corruptions, `0` root mismatches, and bounded recovery time.
- [ ] **P4.2 — Hard cgroup RAM-Cap (`16/32/64 GiB`, Swap Off) & `ENOSPC` Fail-Closed Soaks**
  - Run continuous 7+ day live Mainnet soaks inside strict **`16 GiB`, `32 GiB`, and `64 GiB` cgroups with swap disabled**, verifying flat RSS, zero OOM kills, and bounded steady disk footprint (no offline pruning downtime).
  - Automate an **`ENOSPC` (100% full disk) chaos drill**: fill the data partition during active block import, assert fail-closed tainting with zero corruption of the last durable canonical head, free disk space, restart, and verify clean catch-up with zero data loss.
- [ ] **P4.3 — Multi-CL Live Mainnet Matrix & Zero-Resync Upgrade/Rollback Drills**
  - Pair `ethrex` continuously on Mainnet + Hoodi/Sepolia against **all 5 major consensus clients** (**Lighthouse, Prysm, Teku, Nimbus, Lodestar**), tracking `0` invalid `VALID`, `0` false `SYNCING` stalls, `0` missed slots, `0` `spawned` watchdog stalls, and 100% block-by-block commitment & `eth_getProof` parity vs reference `geth`/`nethermind`.
  - Automate release upgrade (`vN → vN+1`) and rollback (`vN+1 → vN`) drills on full Mainnet state proving zero resync and zero state-root drift across restarts.
- [ ] **P4.4 — Public, Auto-Updated Soundness & Reliability Dashboard (`soundness.ethrex.xyz`)**
  - Publish live, machine-generated telemetry directly from CI, 24/7 fuzz/VOPR runners, the P4.1 Chaos Rig, and the P4.3 Multi-CL fleet (no static marketing claims):
    - **Formal Verification:** TLA+ specs, TLC states verified per commit, **Model–Code Drift Guard** pass/fail status.
    - **Deterministic Simulation:** cumulative VOPR & `spawned 0.9.2` actor-sim seeds, reorgs, injected faults, and `sometimes()` race coverage (`100%` hit, `0` failures).
    - **Memory & Consensus Safety:** Miri (Tree + Stacked Borrows) UB count (`0`), cumulative LEVM vs REVM/Geth differential fuzz runs (`0` divergences), `unsafe` coverage ratio.
    - **Hardware Chaos:** cumulative real Mainnet `SIGKILL` & `dm-flakey` power-cut cycles (`0` corruptions, median restart latency).
    - **Stateless Proving Share & Parity:** rolling 7-day Ethereum Mainnet block-proving share (`ethrex` proven blocks / total Mainnet blocks from public proving trackers such as `ethproofs.org`), paired with witness-generation & guest-program stateless validation parity (`0` divergences).
    - **Live Multi-CL Fleet:** consecutive verified Mainnet blocks per CL, `spawned` watchdog stall count (`0`), and 30-day RSS & disk-usage curves.

---

## Root `soundness/` Architecture & Zero-Drift Sync Contract

All formal models, Lean 4 proofs, Verus proofs, Kani harnesses, deterministic simulations, VOPR, planted-bug gates, and chaos rigs live under a dedicated top-level **`soundness/`** directory — **strictly excluded from the root Cargo `[workspace]` and `Dockerfile`** (zero impact on production binary size, compile time, or Docker build layers) while importing live `../crates/*` types directly so shipped verification gates stay locked against live production interfaces.

```text
soundness/
├── README.md                 # Architecture overview & quick-start entry point
├── ROADMAP.md                # Living Soundness Roadmap & Invariant Registry
├── Makefile                  # `make drift-guard`, `make tla`, `make parallel-equiv`, `make planted`, `make check-all`
├── Cargo.toml                # Standalone Rust workspace referencing ../crates/* (0 release-graph leakage)
├── drift_guard/              # Model–Code Drift Guard (enum locks, constant fingerprints, AST protocol-ordering & TLA+ registry checks)
├── tla/                      # TLA+ / TLC specs + Rust BFS & trace-validation runner
│   └── EngineApiAndReorgCoherence.{tla,cfg}
├── lean/                     # Standalone Lean 4 Lake project (Aeneas/hax extraction directly from ../crates/* -> Lean 4: EIP-8037 2D gas, EIP-7928 BAL, RLP/SSZ bijectivity, u256/field math, MPT)
├── verus/                    # Verus linear-type SMT crash-safety proofs on real Rust systems code (WAL/superblock/allocator/page codecs)
├── kani/                     # Bounded pure-Rust Kani proofs (RLP/SSZ/BAL parsers, gas formulas, Stack/Memory bounds, fast-vs-reference equivalence)
├── sim/                      # spawned 0.9.2 deterministic actor sims (--cfg spawned_sim + sometimes() + coverage-guided schedule/fault RNG)
├── parallel_equiv/           # Optimized pipeline (`add_block_pipeline` / `add_block_pipeline_bal` + `FlatStateCache`) ≡ Naive Serial oracle (incl. block N+1 reads & InMemory/RocksDB reorgs; mempool prewarmer & >32-slot sharding tracked in P0.B1)
├── vopr/                     # Coverage-guided multi-node deterministic VOPR + TLA+ trace validation + minimal replay bundles
├── planted/                  # Isolated planted-bug mutation checks ("tests that test the tests")
└── chaos/                    # Real-hardware SIGKILL / dm-flakey / ENOSPC / 5-CL fleet scripts
```

### Zero-Drift Enforcement Rules (Wave 1 Shipped + Wave 2–4 Targets)
1. **Single Drift Guard (`soundness/drift_guard/` — Shipped in Wave 1):** Locks consensus & Engine API enums (`Fork`, `Opcode`, `TxType`, `EnvelopeTxType`, `PayloadValidationStatus`, `PayloadStatus`, `SyncMode`, `InvalidBlockError`, `ChainError`, `ForkChoiceElement`, `InvalidForkChoice`, `EvmError`) with wildcard-free `match`es and non-coercing exact field-type bindings, pins protocol & LEVM constant bytewise FNV-1a fingerprints in Wave 1 (with cross-manifest `soundness/lean/` and `soundness/kani/` constant bindings planned for Wave 2), and enforces 8 `syn`-parsed unique-function & direct-unconditional top-level statement checks covering the distinct ordered stages on the live `newPayload`, persistence, and deep-reorg paths (`validate_state_root`, `pending_trie_roots.register` BEFORE `BlockDataBuffer::insert`, `mutate_block_buffer` & `persist_tx.send` unconditional rollbacks, `apply_trie_phase1` → `flush_block_data` → `commit_trie_if_due`, `classify_execution` across `ParentStateNotFound`/`InvalidBlock`/`EvmError`/`Ok`, and `reorg_apply_deep`).
2. **Trace Validation Over Production Code (Wave 1 projected trace; Wave 2–3 live RPC/Lean):** Wave 1 validates projected reorg traces anchored to `Store::wait_for_persistence_idle()`, `Store::read_flushed_upto()`, and FCU checkpoints against `EngineApiAndReorgCoherence.tla`; Wave 2–3 expands this to direct RPC/actor trace capture (`soundness/sim/`, `soundness/vopr/`) and executable Lean spec validation (`soundness/lean/`).
3. **Planted-Bug + `sometimes()` Gates:** Wave 1 ships 4 passing controls + 21 isolated mutation checks in `soundness/planted/check_planted.sh` covering `drift_guard` (ordering, conditional rollback, closure-hidden rollback, `ParentStateNotFound` precedence), `tla` (Rust BFS + real TLC safety, separate epoch-only & saturation-only delayed-fill invalidation, split completion/recovery overlay restoration, non-circular recovery head & durable watermark rewrite, real upstream defects `P0.C6`/`P0.C7`/`P0.C8`/`P0.C9`/`P0.C10`, and isolated fairness), and `parallel_equiv` (real production `FlatStateCache` slot mutation); Wave 2 adds `sometimes()` coverage labels for concurrency/reorg simulations.
4. **In-Crate `unsafe` Coupling & Upstream Harness Hooks:** Private `unsafe` Miri tests (e.g., `crates/vm/levm/src/memory/miri_growth_tests.rs`) stay inside their crate for private-field access, while Wave 1 `soundness/drift_guard/` enforces `.github/unsafe-inventory.txt` parity and scans untracked non-ignored `crates/**/*.rs` files (`git ls-files --others --exclude-standard`) for `unsafe` keyword tokens (executable `unsafe` coverage tracking lands in Wave 3 under `P0.C1`). Existing `.github/scripts/miri.sh` and opt-in `crates/guest-program-v2/fuzz-diff/planted/check.sh` are wired into `soundness/Makefile` (general `fuzz/` integration lands in Wave 3 under `P0.B3`).

### Rollout Waves
- **Wave 1 (Shipped — Foundation & Perf-PR Shield, `#7930`):** Root `soundness/` standalone workspace (`soundness/ROADMAP.md`), `soundness/drift_guard/`, `soundness/parallel_equiv/` (Prague, Amsterdam parallel BAL + warm-cache/forced-sequential controls, 1-block/multi-block/RocksDB reorgs, full leaf-by-leaf MPT reconstruction), `soundness/tla/EngineApiAndReorgCoherence.tla` + real TLC + Rust BFS/trace validation, and `soundness/planted/` mutation gate.
- **Wave 1.5 (Shipped `#7931`; `PR #7933` Open):** P1 LEVM `RETURNDATACOPY` overflow fix + Miri torture suite for `#7919`–`#7926` (merged in `#7931`), plus P0 RocksDB/FCU/reorg/sync consensus soundness & indeterminate-commit fencing (open in `PR #7933`).
- **Wave 2 (Planned — Formal Math, Systems Proofs & Production Actor Sim):** CI workflow wiring for `soundness/`, `soundness/sim/` (`spawned 0.9.2` production workspace upgrade + `sometimes()` + live TLA+ trace validation + production Stall Watchdog D1–D4), `soundness/lean/` (Aeneas/hax-extracted real Rust → Lean 4 proofs), `soundness/verus/` (Verus crash-safety/systems proofs), `soundness/kani/`, and expanded `soundness/planted/`.
- **Wave 3 (Foundation Shipped — Multi-Node VOPR; Memory Safety, Sanitizers & 24/7 Fuzzing Planned):** `soundness/vopr/` (seeded multi-node deterministic VOPR with 4 coupled chaos domains, volatile page-cache fault-injecting `StorageBackend`, `spawned 0.9.2` `--cfg spawned_sim` L2↔L1 actor sim, shrinking minimizer, and 5/5 planted-bug gate — shipped!); remaining Wave 3 items: executable `unsafe` coverage, nightly Rust ASan/TSan + C/C++ UBSan, multi-tx/multi-block + Hegota + L2 3-way `fuzz-diff` + `fuzz/` integration on a 24/7 runner, cold-path strict lints (`P0.C4`), and `GlobalAlloc` memory-ceiling binaries (`P3.3`).
- **Wave 4 (Planned — Real-Hardware Chaos & Public Proof):** `soundness/chaos/` (`>= 1,000` live Mainnet `SIGKILL`/`dm-flakey` cycles, `ENOSPC`, 7-day swap-off cgroups, 5-CL matrix), external Shadow-Diff canary (`P2.1`), and auto-updated Public Soundness Dashboard (`soundness.ethrex.xyz`).

### Mandatory Performance-Track Guardrails (Codex 6.3 Audit)
Every performance-track optimization landing on `main` must enforce these non-negotiable soundness and resource bounds (verified via paired base/candidate benchmarks + adversarial memory/equivalence suites):
- **Track 1 (Snap Sync):** Authenticated reuse tuple `(genesis_hash, account_hash, storage_root, staging_generation, complete, durable_manifest_generation)`; aggregate memory caps across encoded+decoded responses (`<= 512 MiB`), staging writers (`<= 256 MiB`), and prep scratch (`<= 512 MiB`); next-block execution parity test after Snap activation (matching activation root alone is insufficient).
- **Track 2 (Speculative Parallel EVM & Conflict Chains):** Compact `O(A log K)` last-writer chains only (NO pairwise conflict graph), `<= 32 MiB` dependency metadata, `<= 128 MiB` total speculative state, `<= 3` conflict re-warms/tx, `<= 128` lookahead, exact canonical `apply(W_i, S_i) == execute(T_i, S_i, H, F)` equivalence (incl. EIP-3651/2929 implicit env observations), preserving fork eligibility gates until independently diff-tested.
- **Track 3 (Overlapped Incremental Merkle & Drain):** Key speculative Merkle results by `(parent_block_id, parent_incarnation, physical_root, session_generation, trie_kind, owner_and_storage_generation, prefix, wipe_epoch, exact_normalized_mutations)`; cap dynamic straggler splitting at `<= 256` split jobs/block and `<= 2` recomputations per prefix generation with `O(U log U + 64*(U+B))` canonical fallback.
- **Track 4 (Pure-Rust LEVM Specialization & Compact IR):** Strict gas+stack envelope (`gas_remaining >= G`, `stack >= min_stack`, `stack + max_growth <= 1024`) with canonical original-PC fallback; gas-observing / dynamic-gas / state-mutating / exceptional ops are hard fusion boundaries; `O(L)` analysis bounds (`<= 16 B` IR/byte, `<= 2 MiB` scratch/worker, `<= 64 MiB` newly analyzed code/block, `<= 512 MiB` aggregate specialization memory) falling back cleanly to canonical interpretation when exhausted.
- **Cross-Track Global Memory Envelope:** Reserve optional-work bytes before admission so `resident_required + db_caches + optional_work + retained_generations + allocator <= node_memory_envelope` (with canonical execution & recovery always taking priority over speculation).

---

## Invariant Registry

Add one row per shipped verification gate:

| ID | Invariant | Entry Point | Fork / Target | Oracle | Min Cases / Bounds | Planted Failure | Replay Artifact | CI Job | Owner | Status |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `P0.C5` | Model–Code Drift Guard + `EngineApiAndReorgCoherence.tla` safety (`TypeOK`, `NeverValidBeforeVerifiedRoot`, `HeadNeverAdvancesPastUnverifiedBlock`, `HeadAlwaysReadable`, `ReorgNeverLeaksStaleState`, `CrashRecoversExactLastDurableHead`) & liveness (`ReorgAlwaysCompletesOrRecovers`, `CrashAlwaysRecovers`) | `soundness/drift_guard/`, `soundness/tla/` | All forks (Frontier..LStar) / host | Real TLC + exact distinct-state parity Rust BFS (`52,214,775` distinct states) + compile-time surface lock | Exhaustive TLC + Rust BFS (30 actions / 54 grounded instances, 46 TLA+ vars / 48 Rust fields in 114 bits, `52,214,775` distinct states, `356,156,654` TLC generated / `312,996,243` Rust transitions incl. `Init`, exact BFS diameter `103` with `Init = 1`) + 8 `syn`-parsed AST-structural unique-function, single-expression closure-body, non-shadowing `result`-identity, terminal-match/expression, `syn::Pat::Ident` panic-resuming scoped-spawn, positional-argument & error-propagating checks, complete ordered **7-arm** signature & body (`classify_execution`) + live `ChainError::is_invalid_block()` / `EvmError::is_local_failure()` runtime predicate locks, known-header predicate & response-exit (`try_execute_payload`), and direct-unconditional statement checks (zero `.find()` substring searches!) | `soundness/planted/check_planted.sh` (4 controls + 21 mutants incl. closure control-flow, precedence, separate epoch-only & saturation-only fills, split overlays, recovery head + watermark rewrite, real upstream defects `P0.C6`/`P0.C7`/`P0.C8`/`P0.C9`/`P0.C10` & isolated fairness) | Deterministic TLA+ spec & trace tests | Local (`REQUIRE_TLC=1 make -C soundness check-all`; CI workflow pending follow-up PR) | Soundness | `[x]` |
| `P0.B1-equiv` | Optimized pipeline (`add_block_pipeline` / `add_block_pipeline_bal` + in-block warmer + `FlatStateCache` under `nightly-tco`/`rayon`/`secp256k1` harness features; mempool prewarmer, >32-slot sharding stress, `metrics`/`c-kzg` full-binary features, and TCO vs non-TCO release binary comparison tracked in `P0.B1`) ≡ Naive Serial (`add_block`), incl. Block `N+1` reads & InMemory/RocksDB live reorgs | `Blockchain::add_block` vs `add_block_pipeline` / `add_block_pipeline_bal` | Prague & Amsterdam / host | Cold naive serial `Blockchain::add_block` + full leaf-by-leaf MPT/receipt/order-validated BAL reconstruction post-`wait_for_persistence_idle()` | Multi-tx + multi-block (N & N+1 back-to-back) state/receipt/storage/TSTORE/CALL/revert/EIP-6780 SELFDESTRUCT corpus + forced-sequential & warm-cache Amsterdam controls + 1-block (inspected + untouched), multi-block, and RocksDB reopen reorgs | `soundness/planted/check_planted.sh` (real `FlatStateCache` slot mutation breaking Block N+1 execution) | Deterministic genesis + fixed signing keys + projected TLA+ trace | Local (`make -C soundness parallel-equiv`; CI workflow pending follow-up PR) | Soundness | `[x]` |
| `P3.2-vopr` | Multi-node L1 consensus & real production deep-reorg (`1..=16`, `set_commit_threshold_for_test(4)` exercising `stash_accepted_block` + `reorg_apply_deep` + journal overlay), competing `build_payload` isolation + exact `MempoolError::TxIntrinsicGasCostAboveLimitError` admission rejection & future-nonce retention + production `ExecutionWitness` stateless proving parity (`validate_blocks_statelessly`), unbounded raw-backend persisted canonical lineage & pairwise convergence, `FlatStateCache` tip & resident consistency, exact-nested-variant invalid-block universal rejection, volatile page-cache power-cut recovery (exact `DropAllUnsynced` & partial-WAL `KeepVolatilePrefix` checkpoints + `ethrex_storage::integrity::check_view` + active bit-flip probe), Byzantine P2P peer rejection (incl. recipient-relative stale pivots, higher-side-branch non-switch, and real `ethrex_trie::verify_range`), named 4-stage `sometimes!()` reachability gate, and `spawned 0.9.2` `--cfg spawned_sim` PCT/Bounded-DFS L2 sequencer↔Chaos L1 actor sim (`Watchdog::check_now()` D1–D4, independent L2 transition/seal-timing/watermark oracle, true Ethereum sender-nonce progression, and unfiltered concurrent overlapping Porcupine linearizability) | `Blockchain::add_block_pipeline`, `Blockchain::build_payload`, `Blockchain::build_payload_with_transactions`, `Blockchain::generate_witness_for_blocks`, `ethrex_guest_program::l1::validate_blocks_statelessly`, `apply_fork_choice_with_deep_reorg`, `Store::from_backend_for_test`, `Store::set_commit_threshold_for_test`, `Store::stash_accepted_block`, `ethrex_trie::verify_range`, `ethrex_storage::integrity::check_view`, `soundness/vopr/` (`ethrex-vopr`) | Prague / host (`ethrex-vopr` Tokio) + `--cfg spawned_sim` (`vopr-sim` virtual-time actors) | Isolated naive-serial `ethrex` reference + pure-Rust `IndependentSlotModel` (zero shared EVM code) + raw backend KV snapshot + leaf-by-leaf MPT reconstruction + `ethrex_guest_program` stateless guest + `spawned_test::linearizability` block-level sequential spec | `make -C soundness vopr` (17 named tests), `make -C soundness vopr-sim` (6 named `#[sim_test]` / `explore()` targets: PCT `d=3` ×48 + `sometimes!()`, Bounded DFS `bound=2,depth=32` ×24, non-overridable schedule-count/overlap/serialization-witness gate, plus planted/direct-watchdog-D2/finality-reorg tests), and `make -C soundness vopr-soak` (200-seed sweep enforcing all 12 named `sometimes!()` domains) | 5/5 planted bugs killed (`SkippedReorgRollback` → `FlatStateCacheMismatch`, `AcceptInvalidReceiptsRoot` → `InvalidBlockAccepted`, `DropDurableWriteOnPowerCut` → `PostRebootIntegrityFailure`/`DurableCheckpointLost`, `AcceptByzantineStalePivot` → `ByzantinePayloadAccepted`, `L2DoubleCommitOnL1Reorg` → `L2DoubleCommit`) + direct `Watchdog::check_now()` D2 `LongTurn` mutant + 15 illegal-history linearizability checks (incl. nonce reuse, future-nonce gaps, and mined-nonce corruption) + negative corrupted-root `InvalidFinalStateTrie` stateless witness probe + passing clean control | Single 64-bit `SEED` + fixed-point minimized action tape (`ethrex-vopr --seed 0x... --minimize`) | Local (`make -C soundness vopr`, `vopr-sim`, `vopr-soak`) | Soundness | `[x]` |
| `P0.A1` | | | | | | | | | | `[ ]` |

---

## Graduation & Archive (Do Not Silently Lose Decisions)

- [x] **DONE.1 — Graduate permanent records into `soundness/ROADMAP.md`**
  - Exclusions, unsupported forks, Miri/Kani target-only caveats, replay instructions, and the decisions log remain essential whenever a future fork or perf optimization changes coverage.
  - Graduated into `soundness/ROADMAP.md` alongside the Wave 1 root `soundness/` workspace.

---

## Bugs Found, Exclusions & Decisions Log

| Date | ID | Finding / Exclusion / Tradeoff | Replay Bundle / PR |
| :--- | :--- | :--- | :--- |
| 2026-12-13 | `Wave-1` | Root `soundness/` is a standalone Cargo workspace (`resolver = "2"`, excluded from root `/Cargo.toml` and `Dockerfile`) importing `../crates/*` directly: zero bytes and zero build dependencies added to production release builds. | `feat/soundness-wave1-root-drift-guard-tla` |
| 2026-12-14 | `Wave-3-VOPR` | `soundness/vopr/` (`ethrex-soundness-vopr`) pins `spawned-concurrency`/`spawned-rt`/`spawned-test` `0.9.2` exclusively inside the standalone `soundness/` workspace and enables `ethrex-storage/testing` ONLY on `soundness/vopr/Cargo.toml` (leaving root `/Cargo.toml`, production release feature graphs, and existing `soundness/` crates untouched). | `feat/soundness-vopr-and-roadmap` |
| 2026-12-14 | `VOPR-Finding-1` | **FIXED (PR pending) — Real bug surfaced by VOPR active `check_view` bit-flip probe:** in `crates/storage/integrity.rs:779,854` (on `6cd68dff`), `canonical_header()` previously collapsed `stored_header()`'s `Some(Err(hash_mismatch))` to `None`, so when a bit-flip corrupted the latest canonical header (`recovered_latest >= 1`) while `flushed_upto` was set, `check_head` mistook the hash mismatch for an absent buffered header and silently rewound `durable` by 1 instead of reporting corruption. Fixed via explicit `CanonicalHeader::{Missing, Corrupt, Valid(Box<BlockHeader>)}` across `check_head` & `check_journal` (incl. journal parents), unit + integration regression tests (`crates/storage/{integrity.rs,tests/integrity.rs}`), and tightened VOPR post-reboot tip bit-flip probe (`soundness/vopr/src/engine.rs`). | `fix/vopr-finding-1-integrity-corrupted-tip` (surfaced in `#7939`) |
