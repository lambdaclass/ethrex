# Ethrex Soundness Changelog

Chronological record of every soundness, formal-verification, memory-safety, consensus, and deterministic-simulation milestone across `ethrex`.

For the living roadmap and invariant registry see [ROADMAP.md](./ROADMAP.md); for research papers backing `ethrex`, `ethrexdb`, and `soundness/` see [PAPERS.md](./PAPERS.md).

---

## Unreleased (Branch: `feat/soundness-vopr-and-roadmap`)

### Wave 2/3 — TigerBeetle-Style Deterministic VOPR (`soundness/vopr/`), `spawned 0.9.2` Toolkit & Block-Production/Proving Parity
- **Multi-node deterministic VOPR (`ethrex-vopr`):** Seeded single-seed (`SEED=0x...`) deterministic simulator strictly inside root `soundness/` (zero production crate or release-graph leakage) exercising:
  - `N = 3..=5` real `ethrex` `Blockchain`/`Store` nodes (`set_commit_threshold_for_test(4)`) over volatile page-cache `FaultInjectingStorage` with OS-scheduler-independent WAL frame coalescing (`coalesce_volatile_since`), exact partial-WAL (`KeepVolatilePrefix`) + `DropAllUnsynced` recovery verification, production `ethrex_storage::integrity::check_view`, and active `check_view` bit-flip corruption probes.
  - Real competing-payload block production (`Blockchain::build_payload` / `build_payload_with_transactions` with exact `MempoolError::TxIntrinsicGasCostAboveLimitError` rejection, queued future-nonce non-inclusion & retention checks, and zero cross-candidate state leakage) + production `ExecutionWitness` generation (`generate_witness_for_blocks`) + stateless validation via `ethrex_guest_program::l1::validate_blocks_statelessly` (including post-reorg tips and exact `ExecutionError::InvalidFinalStateTrie` negative sensitivity probes).
  - Byzantine P2P sync & hard-partition convergence (`StalePivot` with recipient-relative orphan generation & canonical-head switch verification, `TruncatedHeaderChain`, and real `ethrex_trie::verify_range` `MalformedProof`), unbounded raw-backend persisted canonical lineage checks bypassing `Store` in-memory caches, `FlatStateCache::for_each_entry` tip & slot checks, and leaf-by-leaf MPT reconstruction.
  - **`spawned 0.9.2` full deterministic actor toolkit (`make -C soundness vopr-sim` under `--cfg spawned_sim --cfg tokio_unstable`):** `ChaosL1Actor`, `L1WatcherActor`, `L1CommitterActor`, and independent concurrent L1 clients verified via PCT priority-bounded scheduling (`explore = "pct:d=3", iterations = 48`), bounded DFS (`explore = "dfs:bound=2,depth=32", iterations = 24`), `Watchdog::manual` + `check_now()` out-of-band stall detectors (`D1–D4`, with direct `Detector::LongTurn` D2 sensitivity proof), virtual-time progress deadlines, independent seal-timing/root-chain oracle, and unfiltered concurrent overlapping Porcupine linearizability (`spawned_test::linearizability::check` + 15 illegal-history checks across 14 numbered cases (including Ethereum sender-nonce reuse, future-nonce gaps, and post-admission mined-nonce corruption), asserting cross-client & write-write interval overlap and distinct deterministic `observer_heights` serialization-order witnesses).
  - **Named 4-stage `sometimes!()` coverage registry** (`attempted` / `entered` / `completed` / `independently_verified`) enforced on CI sweeps (`--count >= 10`) and `#[sim_test(..., sometimes = [...])]` so silent domain skips fail closed.
  - **5/5 planted-bug mutation gate** + fixed-point 1-minimal failure shrinking minimizer + real bug logged (`VOPR-Finding-1` in `crates/storage/integrity.rs:779,854`).
- **Drift Guard rebase & semantic lock (`soundness/drift_guard/`):** Rebased cleanly onto `origin/main` (`#7790` `not_executed_payload_status` + `#7761` `EvmError::is_local_failure()` / `ChainError::is_invalid_block()`), locking both the 7-arm `classify_execution` AST and runtime semantics of `ChainError::is_invalid_block()` and `EvmError::is_local_failure()`.
- **Documentation & Governance:** Added [soundness/PAPERS.md](./PAPERS.md), [soundness/CHANGELOG.md](./CHANGELOG.md), executive root [ROADMAP.md](../ROADMAP.md) restructure with Deletions & Cleanup Waves A–C, and elevated **Block Production & Stateless Proving Parity** (live Mainnet stateless proving workload — public proving metrics tracked in `P4.4`) to an explicit P0 pillar.

---

## In-Flight P0 Production Soundness PRs (Open / Ready for Merge)

- **P0 Consensus & Reorg Soundness (`PR #7933`, open):** RocksDB/FCU/reorg/sync consensus soundness and indeterminate-commit fencing — fixes `Store::abort_reorg` cache reset (`P0.C6`), crash-recovery stale `CANONICAL_BLOCK_HASHES` pruning (`P0.C7`), nested deep-reorg overlay preservation (`P0.C8`), post-abort `DEEP_REORG_MARKER_KEY` cleanup (`P0.C9`), `FLUSHED_UPTO_KEY` floor pinning (`P0.C10`), and un-ignores wrong-branch storage regression tests `U1`/`U2`/`U4` in `crates/storage/store_reorg_known_bugs_tests.rs`.
- **P0 Witness RPC Correctness (`PR #7934`, open):** Fixes `debug_executionWitnessByBlockHash` witness generation/binding correctness so stateless proving RPC endpoints remain sound under reorgs and non-canonical queries.

---

## Shipped on `main`

### 2026-12-14 — Upstream Consensus & Storage Hardening (`#7761`, `#7836`, `#7747`, `#7762`, `#7790`)
- **`#7761`:** Separated local node/DB/internal EVM failures (`EvmError::Internal`, `EvmError::MissingState`, `EvmError::is_local_failure()`, `ChainError::is_invalid_block()`) from protocol block invalidity so local storage/thread failures never poison Engine API fork-choice with `INVALID`.
- **`#7790`:** Unified unexecuted payload status reporting (`not_executed_payload_status`) when parent state is absent.
- **`#7836` / `#7747` / `#7762`:** Storage, reorg, and Engine API correctness hardening landed on `main` (including `InvalidForkChoice::StoreError` mapped to internal RPC error at `crates/networking/rpc/engine/fork_choice.rs:927`).

### 2026-12-14 — Mega-Batch #3 (`#7932`)
- SIGMA 32 GiB RAM/thread rebalance, deeper cold `ReadAhead` and warm-chain shadow prewarm, `2×` BN254 `MULMOD` + ADX `g1`, and `O(N)` `OrderedTrie` / `CALL`-`LOG` trim — validated against Wave 1 equivalence & drift-guard suites.

### 2026-12-14 — Wave 1.5: Miri Torture Suite & P1 `RETURNDATACOPY` Fix (`#7931`)
- Fixed P1 LEVM `RETURNDATACOPY` `src_offset + len` integer-overflow bug.
- Added dedicated Miri torture test coverage for memory/buffer/slice optimizations `#7919`–`#7926`.

### 2026-12-14 — Wave 1: Root `soundness/` Standalone Workspace (`#7930`)
- Created zero-leakage standalone `soundness/` workspace (excluded from root `Cargo.toml` and `Dockerfile`):
  - **`soundness/drift_guard/`:** Wildcard-free enum locks, bytewise FNV-1a constant fingerprints, 8 `syn`-parsed AST protocol-ordering guards, bidirectional `.tla`/`.cfg`/Rust registry lock, and `.github/unsafe-inventory.txt` enforcement.
  - **`soundness/tla/`:** Exhaustive TLC + exact distinct-state parity Rust BFS (`52,214,775` distinct states, diameter `103`) for `EngineApiAndReorgCoherence.tla` uncovering 5 real upstream reorg/crash defects (`P0.C6`–`P0.C10`).
  - **`soundness/parallel_equiv/`:** `Optimized ≡ Naive Serial` multi-tx/multi-block Prague + Amsterdam BAL oracle with leaf-by-leaf MPT reconstruction and live/RocksDB reorg suites.
  - **`soundness/planted/`:** Isolated 4-control + 21-mutant planted-bug gate (`check_planted.sh`) proving every guard and formal invariant catches its target regression.
