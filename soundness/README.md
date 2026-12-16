# `soundness/` — Zero-Drift Formal Verification, Equivalence & Chaos Suite

`soundness/` is ethrex's standalone verification workspace. It lives at the repository root, is **strictly excluded from the root `/Cargo.toml` workspace and `Dockerfile`** (zero binary-size, compile-time, or feature-graph impact on production releases), and imports live `../crates/*` types directly so shipped Wave 1 formal models, equivalence oracles, and protocol guards stay locked against live production interfaces.

See [ROADMAP.md](./ROADMAP.md) for the full multi-wave soundness roadmap and Invariant Registry, [CHANGELOG.md](./CHANGELOG.md) for chronological soundness milestones, and [PAPERS.md](./PAPERS.md) for research foundations across `ethrex`, `ethrexdb`, and `soundness/`.

---

## Architecture Overview

| Directory | Wave | Status | Purpose |
| :--- | :--- | :--- | :--- |
| `drift_guard/` | Wave 1 | **Shipped** | **Model–Code Drift Guard:** compile-time wildcard-free `match` locks (with non-coercing exact field-type locks) on consensus & Engine API enums (`Fork`, `TxType`, `EnvelopeTxType`, `PayloadValidationStatus`, `PayloadStatus`, `SyncMode`, `Opcode`, `InvalidBlockError`, `ChainError`, `ForkChoiceElement`, `InvalidForkChoice`, `EvmError`), bytewise FNV-1a protocol & LEVM constant fingerprints (including LEVM's independent blob-gas copies), 8 `syn`-parsed AST-structural unique-function, single-expression closure-body (both enclosing `std::thread::scope` and inner replay/commit closures), non-shadowing `result`-identity, terminal-match/expression, `syn::Pat::Ident` panic-resuming scoped-spawn, positional-argument & error-propagating (`?` / `.await?` / combinator-free terminal calls / whitelisted method chains / `flushed` `record_flush_error` branch), complete ordered **7-arm** signature & body (`classify_execution`) plus live `ChainError::is_invalid_block()` / `EvmError::is_local_failure()` runtime predicate locks, known-header predicate & response-exit (`try_execute_payload`), and direct-unconditional top-level statement checks (zero `.find()` substring searches; across `add_block_pipeline_inner`, `PostValidCleanup`, `store_block_with_depth_and_parent_root`, `store_block_arc_with_depth_and_parent_root`, `Store::apply_updates`, `Store::store_single_block_updates_arc_with_parent_state_root`, `Store::apply_updates_inner`, `from_backend_inner_with_options`, `start_block_executor_inner`, `try_execute_payload`, `LeaderClassifierGuard`, `run_detached_classifier`, `classify_execution`, and `reorg_apply_deep`), single-pass string-aware bidirectional `.tla`/`.cfg`/Rust registry lock, `.github/unsafe-inventory.txt` verification, and token-level `unsafe` checks on untracked non-ignored `crates/**/*.rs` files. |
| `tla/` | Wave 1 | **Shipped** | **TLA+ / TLC Formal Model + Rust BFS & Trace Validator:** `EngineApiAndReorgCoherence.tla` (30 actions / 54 grounded instances, 46 TLA+ vars / 48 Rust fields packed in 114 bits, `52,214,775` distinct reachable states, `356,156,654` TLC generated states, `312,996,243` Rust BFS transitions incl. `Init`, exact BFS diameter `103` with `Init = 1` at `MAX_EPOCH = 1`) modeling `newPayload` (`VALID`/`INVALID`/`ACCEPTED`/`SYNCING`, `activeSubmitted` submission provenance across early flushes, explicit pending-parent/payload wait barriers, `HasBlockData(b)` on both existing-block `VALID` paths requiring live re-execution of evicted canonical blocks when their parent is executable while immediately short-circuiting already-materialized+validated blocks, buffered-parent recognition on `ACCEPTED` stash per `store.rs:3558-3576`, and separate live `liveStashed` vs. durable `stashedMarkers` suppressing renewed markers on already-validated/canonical-mapped blocks) → execution & `state_root` verification → `PendingTrieRoots` / `BlockDataBuffer` staging & exact `stagingAddedBuf` rollback (allowing re-execution of buffered blocks) → phased single-threaded `PersistWorker` (`PersistInstallLayer` → `PersistFlushHeaders` / `PersistFlushFail`, maintaining exact insertion-ordered `layerOrder` so `CommitPrune` retains all newer layers incl. siblings while pruning older detached layers per `layering.rs:1420,1523-1539`, populating `TrieLayerCache.validated_blocks` in phase 1, snapshotting all buffered entries incl. `stagingInFlight`, clearing `liveStashed` in phase 1 and durable `stashedMarkers` post-flush, deferred `flushErrPending`, separate durable `flushedUpto` vs. in-memory `bufFlushedUpto`) and single-root on-disk trie commit → canonical-map-driven link-block shallow `forkchoiceUpdated` (sharing `ShallowFcuReady` with `DeepReorgStart`, enforcing `Materialized(link)` & `link \notin pendingTrie`, consulting `liveStashed`, and deriving branch writes & pivots strictly from `canonical` per `store.rs:5087-5106` & `fork_choice.rs:286-310,543-566,629-648,693`) and incremental non-rendezvous direct stashed-branch replay (`StashReplayStart` with independent `reorgIsOverlay`/`stashPivot` working even while an older `DeepReorgMarker`/overlay remains active, preserving existing markers on `None` FCU completion, and allowing independent abort preserving `flushErrPending`) → step-by-step deep reorg (dispatched strictly on `~ShallowFcuReady(t)` with `HasBlockData` ancestors, canonical-map `DeepReorgPivot` + `edge >= to_block` + exact `JournalMatchesCanonical` permitting `canonical[Height[k]] \in {0, k}`, separate volatile `reorgPivot` vs. durable `markerPivot`/`markerOldTip`, worker rendezvous on start & abort resetting `validatedLive` on cache swap under the safe `P0.C6`/`P0.C8` contracts, async replay persistence, pending-layer `DeepReorgComplete` pinning `flushedUpto >= Height[reorgPivot]` under the safe `P0.C10` contract, durable `DeepReorgMarker`, strictly mutually exclusive layer-backed `ReconcileReorgMarker` under the safe `P0.C9` contract, persistence-gated `RegenerateCanonicalLayer`) → pinned-view `FlatStateCache` with independent slot value, non-redundant `pendingFillEpoch` check, and saturation-only `pendingFillValid` ABA guard → `SIGKILL` crash (independent relational crash-time recovery oracle + `Recover` running `store.rs:12301-12316`'s walk, seeding `bufFlushedUpto`, rewriting durable `flushedUpto`, verifying `markerOldTip = diskTrieRoot` to restore `reorgOverlayActive`/`reorgPivot` from durable `reorgMarkerActive`/`markerPivot`, and pruning stale canonical entries above `recHead` under the safe `P0.C7` contract before hydrating `liveStashed`). Proves 6 independent safety invariants, non-vacuous state-changing non-crash successor existence on every live state, and 2 temporal liveness properties with real TLC + an exact distinct-state parity exhaustive Rust BFS & trace validator. |
| `parallel_equiv/` | Wave 1 | **Shipped** | **`Optimized ≡ Naive Serial` Production Oracle + Live Reorg Suite:** executes deterministic multi-tx, multi-block (`N` and `N+1`, imported back-to-back) workloads through both cold naive serial `Blockchain::add_block` and the optimized production pipeline (`add_block_pipeline` + `FlatStateCache`, and Amsterdam `add_block_pipeline_bal` with forced-sequential control, warm-cache checks, required supplied BAL on both positive and corrupted-root rejection paths, and strict-order-validated BAL equality), draining `Store::wait_for_persistence_idle()`, verifying raw backend-table `HEADERS` & `BODIES` RLP structural equality (bypassing in-memory header/buffer caches), and independently reconstructing full account & storage MPT roots leaf-by-leaf. Also verifies 1-block live reorg (inspected with projected TLA+ trace & `read_flushed_upto()` cross-checks + untouched-cache control), multi-block reorg (`A1..A3 -> B1..B4 -> B5`), and disk-backed RocksDB 1-block reorg + shutdown + raw backend pre-regen checks + reopen + `N+2_b`. Note: `soundness/parallel_equiv` builds `ethrex-blockchain` with `nightly-tco`, `rayon`, and `secp256k1` (without the full production binary's `metrics`/`c-kzg` feature additions). |
| `backend_equiv/` | Wave 1 | **Shipped** | **6-Way Cross-Backend Metamorphic Equivalence (`P0.G2`):** enables `ethrexdb` strictly inside `soundness/Cargo.toml` (zero leakage into root default `Cargo.toml`) and verifies bit-identical consensus equivalence across `RocksDB == EthrexDB v6 == EthrexDB cold restart == EthrexDB multi-block reorg == build_payload (P1-11 StateBranch + competing candidate isolation) == guest-program stateless validation` (with negative 1-bit `state_root` mutation sensitivity), plus `IraReadArena` forced OFF vs ON + `CodeSlab` `ACCOUNT_CODE_METADATA` parity, Amsterdam parallel BAL parity, and corrupted `state_root` rejection. |
| `planted/` | Wave 1 | **Shipped** | **Planted-Bug Mutation Gate ("tests that test the tests"):** runs 4 passing controls (exact named tests + anchored TLC counts) inside an isolated temporary workspace with a private `flock`-serialized target subdirectory (per-run fallback when `flock` is absent), then injects 21 controlled regressions (ordering, conditional rollback, closure-hidden rollback, `ParentStateNotFound` precedence, missing TLA+ invariant, TLA+ submission/layer proof omission in Rust & TLC, separate epoch-only & saturation-only delayed-fill omissions, split completion/recovery overlay omissions, non-circular wrong recovery head & omitted durable watermark rewrite, real upstream defects `P0.C6`/`P0.C7`/`P0.C8`/`P0.C9`/`P0.C10`, isolated TLC fairness omissions, and real production `crates/blockchain/flat_state_cache.rs` slot corruption) and asserts every mutant is killed with the exact test name and diagnostic. |
| `lean/` | Wave 2 | Planned | Standalone Lean 4 Lake project with Aeneas / hax extraction from `../../crates/*` (EIP-8037 2D gas, EIP-7928 BAL, RLP/SSZ canonical bijectivity, u256/field arithmetic, MPT). |
| `verus/` | Wave 2 | Planned | Verus linear-type SMT crash-safety proofs on live Rust storage/concurrency primitives (`Store`, `FlatStateCache`, reorg overlay/recovery). |
| `kani/` | Wave 2 | Planned | Bounded pure-Rust Kani model checking (RLP/SSZ/BAL parsers, gas formulas, LEVM stack/memory bounds, pure-Rust fast-vs-reference equivalence). |
| `sim/` | Wave 2 | Planned | `spawned 0.9.2` deterministic actor simulations (`--cfg spawned_sim`, `sometimes()` coverage assertions, coverage-guided schedule/fault RNG). |
| `vopr/` | Wave 3 | **Shipped (Foundation)** | **TigerBeetle-Style Deterministic VOPR (`ethrex-vopr` + `--cfg spawned_sim`):** single-seed deterministic multi-node simulator (`N = 3..=5` real `ethrex` `Blockchain`/`Store` nodes with `set_commit_threshold_for_test(4)` over volatile page-cache `FaultInjectingStorage` + competing `build_payload` & `ethrex_guest_program` stateless witness proving + hard-partitioned P2P peer sync + Byzantine peers incl. real `ethrex_trie::verify_range` proofs + `spawned 0.9.2` L2 sequencer↔Chaos L1 actors with PCT/Bounded-DFS/`Watchdog::check_now()` D1–D4/`sometimes!()` & unfiltered block-level `spawned_test::linearizability`), continuous invariant checker against raw persisted KV tables + isolated naive-serial reference + pure-Rust `IndependentSlotModel` + `FlatStateCache::for_each_entry` + `ethrex_storage::integrity::check_view`, named 4-stage `sometimes!()` coverage gate, fixed-point shrinking minimizer, and 5/5 planted-bug mutation gate. |
| `chaos/` | Wave 4 | Planned | Real-hardware `SIGKILL` / `dm-flakey` power-cut loops, `ENOSPC` drills, swap-off cgroup RAM-cap soaks, and 5-CL live fleet verification. |

Discovery coverage spans three of these directories:

- `drift_guard/` also pins every discovery ingress, correlation, handshake, response-budget and admission constant to its declaration and to the function that consumes it, and the order of each discovery guard (size → permit → copy, correlation → voting and refresh, request → budgets → signatures → admission, authentication → session state, quotas → mutation). Its separate `discovery_memory` binary measures the production decoder with a counting allocator of its own.
- `planted/` adds 2 controls and 18 discovery regressions, one production rule of `crates/networking/p2p/` each, to those listed above: 6 controls and 39 regressions in total.
- `make -C soundness discovery` runs the unit, real-socket and external discovery suites of the root workspace by exact name or count.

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

# 2. Model-Code Drift Guard (8 named tests enforced)
make -C soundness drift-guard

# 2b. Discovery suites (148 named unit tests, 4 real-socket tests, 65 external tests) + allocation ceiling
make -C soundness discovery

# 3. TLA+ exhaustive Rust BFS + trace validation + real TLC (exact 52,214,775-state parity)
REQUIRE_TLC=1 make -C soundness tla

# 4. Optimized pipeline vs Naive Serial equivalence oracle & live reorg suite (7 + 9 named tests enforced)
make -C soundness parallel-equiv

# 5. 6-way Cross-Backend Metamorphic Equivalence (RocksDB == EthrexDB v6 == restart == reorg == build_payload == stateless guest)
make -C soundness backend-equiv

# 6. TigerBeetle-style deterministic VOPR (17 integration tests, 6 --cfg spawned_sim PCT/DFS/schedule-gate tests, 200-seed release soak)
make -C soundness vopr
make -C soundness vopr-sim
make -C soundness vopr-soak

# 7. Planted-bug mutation gate (6 controls, then all 39 mutants must be killed in an isolated temp workspace)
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
