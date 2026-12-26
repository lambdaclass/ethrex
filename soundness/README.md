# `soundness/` — Zero-Drift Formal Verification, Equivalence & Chaos Suite

`soundness/` is ethrex's standalone verification workspace. It lives at the repository root, is **strictly excluded from the root `/Cargo.toml` workspace and `Dockerfile`** (zero binary-size, compile-time, or feature-graph impact on production releases), and imports live `../crates/*` types directly so shipped Milestone 1 formal models, equivalence oracles, and protocol guards stay locked against live production interfaces.

See [ROADMAP.md](./ROADMAP.md) for the full soundness roadmap and Invariant Registry, [CHANGELOG.md](./CHANGELOG.md) for chronological soundness milestones, and [PAPERS.md](./PAPERS.md) for research foundations across `ethrex`, `ethrexdb`, and `soundness/`.

---

## Pure-Rust storage recovery

Run these commands from the repository root on a Linux test worker.

- `make -C soundness backend-equiv` runs the serial MPT reference, native disk and restart comparisons, snap metamorphic tests, process-kill tests, a 16-image torn-WAL check and a three-seed VOPR disk replay. The compatibility alias uses the same sidecar and does not count as an independent reference.
- `make -C soundness history-power-loss` runs 1,000 simulated lost-write images and 1,000 real SIGKILL cycles. Each image retains a synced prefix and some or all of the next WAL frame. Reopen twice, check the body, marker and deletion together, then commit and reopen a third batch. The process test races a second write after the first sync. Neither test controls a physical device write cache or emulates arbitrary sector reordering.
- `cargo test --locked -p ethrex --test storage_crash_matrix` exercises 19 crash points and workloads, including repeat crashes during recovery, plus a rejected reorg below the rollback floor. Use `CRASH_MATRIX_ONLY=short/canonical-before-block-data` to isolate a row.
- `cargo test --locked -p ethrex-l2 --lib l2_journal_replays_signed_blocks` covers signed blocks, fee configurations, database identity and replay after checkpointing. The separate journal kill test in `backend-equiv` interrupts the writer after journal sync and before publication.

## Architecture Overview

| Directory | Milestone | Status | Purpose |
| :--- | :--- | :--- | :--- |
| `drift_guard/` | Milestone 1 | **Shipped** | **Model–Code Drift Guard:** compile-time wildcard-free `match` locks (with non-coercing exact field-type locks) on consensus & Engine API enums (`Fork`, `TxType`, `EnvelopeTxType`, `PayloadValidationStatus`, `PayloadStatus`, `SyncMode`, `Opcode`, `InvalidBlockError`, `ChainError`, `ForkChoiceElement`, `InvalidForkChoice`, `EvmError`), bytewise FNV-1a protocol & LEVM constant fingerprints (including LEVM's independent blob-gas copies), 8 `syn`-parsed AST-structural unique-function, single-expression closure-body (both enclosing `std::thread::scope` and inner replay/commit closures), non-shadowing `result`-identity, terminal-match/expression, `syn::Pat::Ident` panic-resuming scoped-spawn, positional-argument & error-propagating (`?` / `.await?` / combinator-free terminal calls / whitelisted method chains / `flushed` `record_flush_error` branch), complete ordered **7-arm** signature & body (`classify_execution`) plus live `ChainError::is_invalid_block()` / `EvmError::is_local_failure()` runtime predicate locks, known-header predicate & response-exit (`try_execute_payload`), and direct-unconditional top-level statement checks (zero `.find()` substring searches; across `add_block_pipeline_inner`, `PostValidCleanup`, `store_block_with_depth_and_parent_root`, `store_block_arc_with_depth_and_parent_root`, `Store::apply_updates`, `Store::store_single_block_updates_arc_with_parent_state_root`, `Store::apply_updates_inner`, `from_backend_inner_with_options`, `start_block_executor_inner`, `try_execute_payload`, `LeaderClassifierGuard`, `run_detached_classifier`, `classify_execution`, and `reorg_apply_deep`), single-pass string-aware bidirectional `.tla`/`.cfg`/Rust registry lock, `.github/unsafe-inventory.txt` verification, and token-level `unsafe` checks on untracked non-ignored `crates/**/*.rs` files. |
| `tla/` | Milestone 1 | **Shipped** | **TLA+ / TLC Formal Model + Rust BFS & Trace Validator:** `EngineApiAndReorgCoherence.tla` (30 actions / 54 grounded instances, 46 TLA+ vars / 48 Rust fields packed in 114 bits, `52,214,775` distinct reachable states, `356,156,654` TLC generated states, `312,996,243` Rust BFS transitions incl. `Init`, exact BFS diameter `103` with `Init = 1` at `MAX_EPOCH = 1`) modeling `newPayload` (`VALID`/`INVALID`/`ACCEPTED`/`SYNCING`, `activeSubmitted` submission provenance across early flushes, explicit pending-parent/payload wait barriers, `HasBlockData(b)` on both existing-block `VALID` paths requiring live re-execution of evicted canonical blocks when their parent is executable while immediately short-circuiting already-materialized+validated blocks, buffered-parent recognition on `ACCEPTED` stash per `store.rs:3558-3576`, and separate live `liveStashed` vs. durable `stashedMarkers` suppressing renewed markers on already-validated/canonical-mapped blocks) → execution & `state_root` verification → `PendingTrieRoots` / `BlockDataBuffer` staging & exact `stagingAddedBuf` rollback (allowing re-execution of buffered blocks) → phased single-threaded `PersistWorker` (`PersistInstallLayer` → `PersistFlushHeaders` / `PersistFlushFail`, maintaining exact insertion-ordered `layerOrder` so `CommitPrune` retains all newer layers incl. siblings while pruning older detached layers per `layering.rs:1420,1523-1539`, populating `TrieLayerCache.validated_blocks` in phase 1, snapshotting all buffered entries incl. `stagingInFlight`, clearing `liveStashed` in phase 1 and durable `stashedMarkers` post-flush, deferred `flushErrPending`, separate durable `flushedUpto` vs. in-memory `bufFlushedUpto`) and single-root on-disk trie commit → canonical-map-driven link-block shallow `forkchoiceUpdated` (sharing `ShallowFcuReady` with `DeepReorgStart`, enforcing `Materialized(link)` & `link \notin pendingTrie`, consulting `liveStashed`, and deriving branch writes & pivots strictly from `canonical` per `store.rs:5087-5106` & `fork_choice.rs:286-310,543-566,629-648,693`) and incremental non-rendezvous direct stashed-branch replay (`StashReplayStart` with independent `reorgIsOverlay`/`stashPivot` working even while an older `DeepReorgMarker`/overlay remains active, preserving existing markers on `None` FCU completion, and allowing independent abort preserving `flushErrPending`) → step-by-step deep reorg (dispatched strictly on `~ShallowFcuReady(t)` with `HasBlockData` ancestors, canonical-map `DeepReorgPivot` + `edge >= to_block` + exact `JournalMatchesCanonical` permitting `canonical[Height[k]] \in {0, k}`, separate volatile `reorgPivot` vs. durable `markerPivot`/`markerOldTip`, worker rendezvous on start & abort resetting `validatedLive` on cache swap under the safe `P0.C6`/`P0.C8` contracts, async replay persistence, pending-layer `DeepReorgComplete` pinning `flushedUpto >= Height[reorgPivot]` under the safe `P0.C10` contract, durable `DeepReorgMarker`, strictly mutually exclusive layer-backed `ReconcileReorgMarker` under the safe `P0.C9` contract, persistence-gated `RegenerateCanonicalLayer`) → pinned-view `FlatStateCache` with independent slot value, non-redundant `pendingFillEpoch` check, and saturation-only `pendingFillValid` ABA guard → `SIGKILL` crash (independent relational crash-time recovery oracle + `Recover` running `store.rs:12301-12316`'s walk, seeding `bufFlushedUpto`, rewriting durable `flushedUpto`, verifying `markerOldTip = diskTrieRoot` to restore `reorgOverlayActive`/`reorgPivot` from durable `reorgMarkerActive`/`markerPivot`, and pruning stale canonical entries above `recHead` under the safe `P0.C7` contract before hydrating `liveStashed`). Proves 6 independent safety invariants, non-vacuous state-changing non-crash successor existence on every live state, and 2 temporal liveness properties with real TLC + an exact distinct-state parity exhaustive Rust BFS & trace validator. |
| `parallel_equiv/` | Milestone 1 | **Shipped** | **`Optimized ≡ Naive Serial` Production Oracle + Live Reorg Suite:** executes deterministic multi-tx, multi-block (`N` and `N+1`, imported back-to-back) workloads through both cold naive serial `Blockchain::add_block` and the optimized production pipeline (`add_block_pipeline` + `FlatStateCache`, and Amsterdam `add_block_pipeline_bal` with forced-sequential control, warm-cache checks, required supplied BAL on both positive and corrupted-root rejection paths, and strict-order-validated BAL equality), draining `Store::wait_for_persistence_idle()`, verifying raw backend-table `HEADERS` & `BODIES` RLP structural equality (bypassing in-memory header/buffer caches), and independently reconstructing full account & storage MPT roots leaf-by-leaf. Also verifies 1-block live reorg (inspected with projected TLA+ trace & `read_flushed_upto()` cross-checks + untouched-cache control), multi-block reorg (`A1..A3 -> B1..B4 -> B5`), and disk-backed EthrexDB 1-block reorg + shutdown + raw backend pre-regen checks + reopen + `N+2_b`. Note: `soundness/parallel_equiv` builds `ethrex-blockchain` with `nightly-tco`, `rayon`, and `secp256k1` (without the full production binary's `metrics`/`c-kzg` feature additions). |
| `backend_equiv/` | Milestone 1 | **Shipped** | **6-Way Cross-Backend Metamorphic Equivalence (`P0.G2`):** verifies bit-identical consensus equivalence across `in-memory MPT == EthrexDB v6 == EthrexDB cold restart == EthrexDB multi-block reorg == build_payload (StateBranch + competing candidate isolation) == guest-program stateless validation` (with negative 1-bit `state_root` mutation sensitivity), plus `IraReadArena` forced OFF vs ON + `CodeSlab` `ACCOUNT_CODE_METADATA` parity, Amsterdam parallel BAL parity, and corrupted `state_root` rejection. |
| `planted/` | Milestone 1 | **Shipped** | **Planted-Bug Mutation Gate ("tests that test the tests"):** runs 9 passing controls (exact named tests + anchored TLC counts) inside an isolated temporary workspace with a private `flock`-serialized target subdirectory (per-run fallback when `flock` is absent), then injects 31 controlled regressions (ordering, conditional rollback, closure-hidden rollback, `ParentStateNotFound` precedence, missing TLA+ invariant, TLA+ submission/layer proof omission in Rust & TLC, separate epoch-only & saturation-only delayed-fill omissions, split completion/recovery overlay omissions, non-circular wrong recovery head & omitted durable watermark rewrite, model mutants of the reorg defects `P0.C6`/`P0.C7`/`P0.C8`/`P0.C9`/`P0.C10` (production status in [ROADMAP.md](./ROADMAP.md)), isolated TLC fairness omissions, real production `crates/blockchain/flat_state_cache.rs` slot corruption, EIP-6110 deposit offset/size words checked on their low 4 bytes only in `crates/common/types/requests.rs`, a finalized block placed on a replayed chain by its height alone, the slot number and the blob base fee of system calls, gas limits past 2^63 - 1, double-counted access list items, unchecked guest witness headers, the EIP-7918 reserve price past 256 bits, and LEVM transactions and `BLOBBASEFEE` in blocks whose blob base fee is past 256 bits) and asserts every mutant is killed with the exact test name and diagnostic. |
| `lean/` | Milestone 2 | Planned | Standalone Lean 4 Lake project with Aeneas / hax extraction from `../../crates/*` (EIP-8037 2D gas, EIP-7928 BAL, RLP/SSZ canonical bijectivity, u256/field arithmetic, MPT). |
| `verus/` | Milestone 2 | Planned | Verus linear-type SMT crash-safety proofs on live Rust storage/concurrency primitives (`Store`, `FlatStateCache`, reorg overlay/recovery). |
| `kani/` | Milestone 2 | Planned | Bounded pure-Rust Kani model checking (RLP/SSZ/BAL parsers, gas formulas, LEVM stack/memory bounds, pure-Rust fast-vs-reference equivalence). |
| `sim/` | Milestone 2 | Planned | `spawned 0.9.2` deterministic actor simulations (`--cfg spawned_sim`, `sometimes()` coverage assertions, coverage-guided schedule/fault RNG). |
| `vopr/` | Milestone 3 | **Shipped (Foundation)** | **TigerBeetle-Style Deterministic VOPR (`ethrex-vopr` + `--cfg spawned_sim`):** single-seed deterministic multi-node simulator (`N = 3..=5` real `ethrex` `Blockchain`/`Store` nodes with `set_commit_threshold_for_test(4)` over volatile page-cache `FaultInjectingStorage` + competing `build_payload` & `ethrex_guest_program` stateless witness proving + hard-partitioned P2P peer sync + Byzantine peers incl. real `ethrex_trie::verify_range` proofs + `spawned 0.9.2` L2 sequencer↔Chaos L1 actors with PCT/Bounded-DFS/`Watchdog::check_now()` D1–D4/`sometimes!()` & unfiltered block-level `spawned_test::linearizability`), continuous invariant checker against raw persisted KV tables + isolated naive-serial reference + pure-Rust `IndependentSlotModel` + `FlatStateCache::for_each_entry` + `ethrex_storage::integrity::check_view`, named 4-stage `sometimes!()` coverage gate, fixed-point shrinking minimizer, and 5/5 planted-bug mutation gate. |
| `chaos/` | Milestone 4 | Planned | Real-hardware `SIGKILL` / `dm-flakey` power-cut loops, `ENOSPC` drills, swap-off cgroup RAM-cap soaks, and 5-CL live fleet verification. |

---

## Quick Start

Run the full verification suite locally from the repository root (set `REQUIRE_TLC=1` to fail closed if TLC is not installed; PR CI automatically enforces the core deterministic suite via `.github/workflows/pr_soundness.yaml`):

```bash
REQUIRE_TLC=1 make -C soundness check-all
```

Or run individual gates:

```bash
# 1. Formatting check
make -C soundness fmt-check

# 2. Model-Code Drift Guard (6 named tests enforced)
make -C soundness drift-guard

# 3. TLA+ exhaustive Rust BFS + trace validation + real TLC (exact 52,214,775-state parity)
REQUIRE_TLC=1 make -C soundness tla

# 4. Optimized pipeline vs Naive Serial equivalence oracle & live reorg suite (7 + 9 named tests enforced)
make -C soundness parallel-equiv

# 5. 6-way Cross-Backend Metamorphic Equivalence (in-memory MPT == EthrexDB v6 == restart == reorg == build_payload == stateless guest)
make -C soundness backend-equiv

# 6. TigerBeetle-style deterministic VOPR (17 integration tests, 6 --cfg spawned_sim PCT/DFS/schedule-gate tests, 200-seed release soak)
make -C soundness vopr
make -C soundness vopr-sim
make -C soundness vopr-soak

# 7. Planted-bug mutation gate (verifies 9 controls pass & all 31 mutants are killed in an isolated temp workspace)
REQUIRE_TLC=1 make -C soundness planted

# 8. Clippy lints (-D warnings, unwrap_used = deny)
make -C soundness clippy

# 9. Existing repository safety hooks wired into soundness/Makefile
make -C soundness unsafe-inventory
make -C soundness miri
ALLOW_IN_PLACE_MUTATION=1 make -C soundness fuzz-diff   # opt-in; delegates to upstream in-place script
```

## Zero-Leakage Guarantee

Verify that `soundness/` adds zero packages or feature flags to the production root workspace:

```bash
cargo tree --manifest-path Cargo.toml -p ethrex
```
