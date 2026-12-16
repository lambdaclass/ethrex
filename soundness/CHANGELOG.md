# Ethrex Soundness Changelog

Chronological record of every soundness, formal-verification, memory-safety, consensus, and deterministic-simulation milestone across `ethrex`.

For the living roadmap and invariant registry see [ROADMAP.md](./ROADMAP.md); for research papers backing `ethrex`, `ethrexdb`, and `soundness/` see [PAPERS.md](./PAPERS.md).

---

## Unreleased

### UDP discovery hardening

- Bounded discovery datagram size, retained receive storage and outstanding actor work.
- Required live request and endpoint correlation before processing discv4 and discv5 responses.
- Added canonical source-prefix voting for external address prediction while preserving locally configured and detected private addresses.
- Validated discovery record identities and requested logarithmic distances and enforced per-request packet and record limits.
- Added admission limits per referrer, per source and per advertised location to the connection pool and routing buckets, counting public addresses by network and private ones by host. Entries are protected while their endpoint proof is live, while connected, or if configured.
- Kept the exact signed node record with every pool entry, so neither protocol can roll it back or replace it with a conflicting one, and records are verified and relayed as the bytes their owner signed. A newer record naming no endpoint updates a node already known over either protocol, and never introduces one.
- Kept, with every pool entry, whether its endpoint is only a third party's unsigned claim, so an endpoint the node was seen at stays put however often its routing contact is lost. A record settles it only if it names an endpoint.
- Relayed only records whose every advertised UDP endpoint, in either address family, answered a PING recently in discv5 NODES answers. Every endpoint entry of a record is checked, including those of the address family not in use, and an address without a port gives way to the other family's.
- Changed discv5 session state only after a message authenticated, on both sides of a handshake: the keys of a handshake this node sends become the session once the peer answers under them, and a working session stays in place, and in use, until then. A newer session retires keys still waiting for an answer. Sent random content before a session exists, and checked handshake deadlines at use. Every WHOAREYOU sent counts against the rate limits.
- Classified addresses by the longest matching IANA registry block. Carrier-grade NAT, documentation, benchmarking, translation and reserved space can no longer be discovery endpoints.
- Added deterministic discovery regression tests, allocation ceilings, structural drift guards and isolated planted regressions.
- Verified: `make -C soundness discovery` runs 148 named unit tests, the 4 real-socket saturation tests (also 50 times on an idle host and 50 times under load, without a failure) and 65 external discovery tests, and 256 retained 1280-byte datagrams peak at 393,272 heap bytes against the 524,288-byte ceiling. `drift-guard` runs 8 of 8 tests, all 36 Rust planted mutants are killed (the three TLC mutants need a TLC installation), and `check-all` succeeds.
- Measured in ten alternating release pairs against `7ccdf6f2dc`, on one host with the same compiler and flags, with a harness kept outside the repository whose binaries count every allocation the same way on both sides (medians, base → candidate):
  - Saturated ingress, 20,000 signed PINGs a second for 8 s: peak RSS 73.7 → 6.7 MiB, flat across the flood (6.6 and 6.7 MiB in its two halves, against 43.0 and 74.0 MiB); first answer once it ends 464.5 → 0.17 ms.
  - Admission of one signed record: 28.2 → 27.9 µs into a pool with room, 51.7 → 28.9 µs (p99 55.3 → 30.5 µs) into a full 10,000-entry pool.
  - Mixed discv4 and discv5 requests from 32 bonded peers: at 3,200 requests a second, p50/p95/p99 158/370/497 → 145/354/474 µs; as fast as answered, 25,674 → 28,972 requests a second.
  - Correlated discv5 PONG handling: p50 2.65 → 2.72 µs, p99 4.26 → 4.38 µs.
  - Valid five-packet NODES answers of fifteen records: p50 414 → 456 µs per answer, 35,690 → 32,462 records a second.
  - 16 nodes on loopback with one bootnode, until every node has all 15 others in its discovery pool: both protocols 0.51 → 1.28 s; discv5 only, not within 60 s → 1.51 s; discv4 only, 0.26 → 20.1 s, bounded by the single FindNode per node until its 20-second deadline.
- Allocations in the same pairs (medians of exact counts):
  - Production codec, 1280-byte datagrams handed on at once: 0 → 1 allocation and 0 → 1,280 bytes per datagram, 25.3 → 77.8 ns. With a stalled consumer, 2,000 datagrams leave 131,152,000 bytes retained in 2,000 buffers, against 339,968 bytes in the 256 admitted.
  - Correlated discv5 PONG: 7 → 4 allocations and 1,034 → 760 bytes per PONG.
  - Valid five-packet NODES answer: 643.4 → 396.7 allocations and 61,536 → 55,807 bytes per answer.
  - Signed-record admission: 26.0 → 11.0 allocations and 3,077 → 1,018 bytes per record into a pool with room; 26.0 → 11.0 and 2,997 → 814 bytes into a full pool.

---

## Unreleased (Branch: `fix/vopr-finding-1-integrity-corrupted-tip`)

### Real Bug Fix — `VOPR-Finding-1` Corrupted Canonical Tip Header (`crates/storage/integrity.rs:779,854` on `6cd68dff`)
- **Bug found by VOPR active `check_view` bit-flip probe (`#7939`), fixed & Codex-audited here:** In `crates/storage/integrity.rs` (at `6cd68dff:779,854`), `canonical_header()` previously collapsed `stored_header()`'s `Some(Err(hash_mismatch_or_decode_err))` to `None`. When `FLUSHED_UPTO_KEY` (`bodies_flushed_upto`) was present and the latest canonical header on disk was corrupted, `check_head` mistook the hash mismatch for an absent unflushed header and silently rewound `durable` by 1 — reporting `total_problems == 0` (`is_consistent() == true`) instead of corruption!
- **Fix:** Replaced `canonical_header`'s `Option<BlockHeader>` with an explicit `CanonicalHeader::{Missing, Corrupt { hash, detail }, Valid(Box<BlockHeader>)}` enum so `check_head` stops immediately on any corrupted header at the tip or during the durable-head walk, preserves `summary.durable_head = Some(durable)`, and reports `ProblemKind::CorruptHeader` across durable-head, `safe`/`finalized`, ancestor state-root walk, and `check_journal` (including intermediate journal parents, with O(1) pointer deduplication and non-aborting canonical-hash decode fallback).
- **Regression tests & tightened VOPR probe:** Added unit regression tests in `crates/storage/integrity.rs` (corrupted tip header, corrupted header reached during durable walk, and corrupted intermediate journal parent with shared state root) and integration regression tests in `crates/storage/tests/integrity.rs`, and tightened `soundness/vopr/src/engine.rs`'s post-reboot bit-flip probe to corrupt `recovered_latest` directly while requiring `Ok(report)` with `total_problems == 1`, `ProblemKind::CorruptHeader`, and `durable_head == Some(recovered_latest)`.
- **Unified Soundness Bibliography & Roadmap Updates:** Added 6 research foundations (`DQP` SIGMOD '24, F\* MPT 2021, CrashMonkey OSDI '18, TLA+ Trace Validation 2024, Ethereum RLP in ACL2 2020, Verified Authenticated Data Structures 2025) to [PAPERS.md](./PAPERS.md), added the **TigerBeetle / Jepsen / CockroachDB Parity Scorecard & Closing Gaps** and the 5 next highest-ROI soundness test milestones to [ROADMAP.md](./ROADMAP.md) & root [../ROADMAP.md](../ROADMAP.md), and consolidated the complete permanent bug-and-soundness ledger below.

---

## Permanent Bug & Soundness Audit Ledger (Found, Fixed & Codex-Audited)

| ID / PR | Status | Bug / Soundness Finding | Root Cause & Fix | Verification |
| :--- | :--- | :--- | :--- | :--- |
| **`VOPR-Finding-1`** (`fix/vopr-finding-1-integrity-corrupted-tip`) | **Fixed (PR pending)** | Corrupted latest canonical header silently passed `integrity::check_view` by rewinding `durable_head` by 1 | `crates/storage/integrity.rs:779,854` (on `6cd68dff`) collapsed `stored_header()`'s `Some(Err(_))` to `None`; fixed via explicit `CanonicalHeader::{Missing, Corrupt, Valid(Box<BlockHeader>)}` distinguishing corruption from absent buffered headers across `check_head` & `check_journal` (incl. journal parents) | Unit + integration regression tests (`crates/storage/{integrity.rs,tests/integrity.rs}`), tightened VOPR tip bit-flip probe (`soundness/vopr/src/engine.rs`), Codex `0.177.4` read-only audit |
| **32-bit/zkVM `RETURNDATACOPY` overflow (`#7931`)** | **Merged on `main`** | P1 integer overflow on `src_offset + len` in LEVM `RETURNDATACOPY` (reachable on 32-bit / zkVM targets) | Replaced unchecked `usize` addition with `checked_add` so out-of-bounds copy ranges fail cleanly with out-of-bounds error instead of wrapping | Wave 1.5 Miri torture suite (Stacked + Tree Borrows) covering `#7919`–`#7926`, Codex audit |
| **3 L2 PCT concurrency races (`#7939`)** | **Merged on `main`** | 3 L2 sequencer ↔ Chaos L1 simulated-actor interleaving/reorg races uncovered during `spawned 0.9.2` `--cfg spawned_sim` PCT (`d=3`) & Bounded-DFS exploration (test-only actor protocol; `#7939` made zero production-crate changes) | Hardened simulated L2 watcher/committer cursor coordination, reorg rollback/watermark monotonicity, and concurrent overlapping client serialization in `soundness/vopr/src/l2_sim.rs` | `make -C soundness vopr-sim` (PCT `d=3` ×48 + Bounded DFS `bound=2,depth=32` ×24 + unfiltered Porcupine linearizability + `12/12` `sometimes!()` + `5/5` planted kills), Codex audit |
| **P0 `debug_executionWitnessByBlockHash` unvalidated-block bug (`#7934`)** | **Merged on `main`** | `debug_executionWitnessByBlockHash` could generate/serve witnesses from unvalidated or misbound blocks under reorgs / non-canonical queries | Require validated blocks and harden witness generation/binding across RPC & blockchain entry points | Dedicated witness RPC regression tests, Codex audit |
| **P0 RocksDB/FCU/Reorg `U1`/`U2`/`U4` + indeterminate-commit + ARM 2 MiB `Box::pin` stack fix (`#7933`)** | **Open (PR `#7933`)** | 5 TLA+-discovered reorg/crash defects (`P0.C6`–`P0.C10`), wrong-branch storage bugs `U1`/`U2`/`U4`, indeterminate-commit fencing gaps, and ARM 2 MiB async future stack overflow | Fixed `Store::abort_reorg` cache reset (`P0.C6`), atomic stale `CANONICAL_BLOCK_HASHES` pruning on recovery (`P0.C7`), nested overlay preservation (`P0.C8`), post-abort `DEEP_REORG_MARKER_KEY` cleanup (`P0.C9`), `FLUSHED_UPTO_KEY` floor pinning (`P0.C10`), indeterminate-commit fencing, un-ignored `U1`/`U2`/`U4`, and heap-boxed large futures via `Box::pin` for ARM 2 MiB stacks | Exhaustive `52,214,775`-state TLA+ + Rust BFS, `store_reorg_known_bugs_tests.rs`, crash-matrix & ARM stack verification, Codex audit |
| **`environment.rs` portable address fix & `-41` `unsafe` reduction (`#7940`)** | **Merged on `main`** | Non-portable address conversion edge case in LEVM `environment.rs` + unnecessary `unsafe` blocks across Mega-Batch #4 | Fixed `environment.rs` portable address handling and eliminated 41 `unsafe` tokens (`-41` net reduction `1,281 → 1,240` in `.github/unsafe-inventory.txt`) while shipping LEVM Compiled BB-IR, 7 zero-compile TCO fusions, Block-STM + Two-Tier `ConflictCircuitBreaker`, 5-way dispatcher parity, and 8 Block-STM adversarial tests in `soundness/Makefile` | Miri (Tree + Stacked Borrows) + `check_unsafe_inventory.py` + `parallel_equiv` + 8 Block-STM adversarial tests, Codex audit |

---

## Shipped on `main`

### 2026-12-15 — Mega-Batch #4 (`#7940`) & P0 Witness RPC Correctness (`#7934`)
- **`#7940`:** Shipped LEVM Compiled BB-IR + 7 zero-compile TCO fusions + Block-STM speculative reuse + Two-Tier `ConflictCircuitBreaker`, fixed portable address handling in `environment.rs`, achieved a **`-41` net `unsafe` reduction** (`1,281 → 1,240`), verified under Miri (Tree + Stacked Borrows) and 5-way dispatcher parity, and wired 8 Block-STM adversarial equivalence tests into `soundness/Makefile`.
- **`#7934`:** Required validated blocks in `debug_executionWitnessByBlockHash` and hardened execution witness generation/binding under reorgs and non-canonical queries.

### 2026-12-15 — Wave 2/3: TigerBeetle-Style Deterministic VOPR (`soundness/vopr/`), `spawned 0.9.2` Toolkit & 5-Phase Roadmap (`#7939`)
- **Multi-node deterministic VOPR (`ethrex-vopr`):** Seeded single-seed (`SEED=0x...`) deterministic simulator strictly inside root `soundness/` (zero production crate or release-graph leakage) exercising:
  - `N = 3..=5` real `ethrex` `Blockchain`/`Store` nodes (`set_commit_threshold_for_test(4)`) over volatile page-cache `FaultInjectingStorage` with OS-scheduler-independent WAL frame coalescing (`coalesce_volatile_since`), exact partial-WAL (`KeepVolatilePrefix`) + `DropAllUnsynced` recovery verification, production `ethrex_storage::integrity::check_view`, and active `check_view` bit-flip corruption probes.
  - Real competing-payload block production (`Blockchain::build_payload` / `build_payload_with_transactions` with exact `MempoolError::TxIntrinsicGasCostAboveLimitError` rejection, queued future-nonce non-inclusion & retention checks, and zero cross-candidate state leakage) + production `ExecutionWitness` generation (`generate_witness_for_blocks`) + stateless validation via `ethrex_guest_program::l1::validate_blocks_statelessly` (including post-reorg tips and exact `ExecutionError::InvalidFinalStateTrie` negative sensitivity probes).
  - Byzantine P2P sync & hard-partition convergence (`StalePivot` with recipient-relative orphan generation & canonical-head switch verification, `TruncatedHeaderChain`, and real `ethrex_trie::verify_range` `MalformedProof`), unbounded raw-backend persisted canonical lineage checks bypassing `Store` in-memory caches, `FlatStateCache::for_each_entry` tip & slot checks, and leaf-by-leaf MPT reconstruction.
  - **`spawned 0.9.2` full deterministic actor toolkit (`make -C soundness vopr-sim` under `--cfg spawned_sim --cfg tokio_unstable`):** `ChaosL1Actor`, `L1WatcherActor`, `L1CommitterActor`, and independent concurrent L1 clients verified via PCT priority-bounded scheduling (`explore = "pct:d=3", iterations = 48`), bounded DFS (`explore = "dfs:bound=2,depth=32", iterations = 24`), `Watchdog::manual` + `check_now()` out-of-band stall detectors (`D1–D4`, with direct `Detector::LongTurn` D2 sensitivity proof), virtual-time progress deadlines, independent seal-timing/root-chain oracle, and unfiltered concurrent overlapping Porcupine linearizability (`spawned_test::linearizability::check` + 15 illegal-history checks across 14 numbered cases (including Ethereum sender-nonce reuse, future-nonce gaps, and post-admission mined-nonce corruption), asserting cross-client & write-write interval overlap and distinct deterministic `observer_heights` serialization-order witnesses). Caught & fixed **3 L2 PCT concurrency races**.
  - **Named 4-stage `sometimes!()` coverage registry** (`attempted` / `entered` / `completed` / `independently_verified`) enforced on local soak sweeps (`make -C soundness vopr-soak`, `--count >= 10`) and `#[sim_test(..., sometimes = [...])]` so silent domain skips fail closed.
  - **5/5 planted-bug mutation gate** + fixed-point 1-minimal failure shrinking minimizer + real bug surfaced (`VOPR-Finding-1` in `crates/storage/integrity.rs:779,854`).
- **Drift Guard rebase & semantic lock (`soundness/drift_guard/`):** Rebased cleanly onto `origin/main` (`#7790` `not_executed_payload_status` + `#7761` `EvmError::is_local_failure()` / `ChainError::is_invalid_block()`), locking both the 7-arm `classify_execution` AST and runtime semantics of `ChainError::is_invalid_block()` and `EvmError::is_local_failure()`.
- **Documentation & Governance:** Added [soundness/PAPERS.md](./PAPERS.md), [soundness/CHANGELOG.md](./CHANGELOG.md), executive root [ROADMAP.md](../ROADMAP.md) restructure with Deletions & Cleanup Waves A–C, and elevated **Block Production & Stateless Proving Parity** (live Mainnet stateless proving workload — public proving metrics tracked in `P4.4`) to an explicit P0 pillar.

### 2026-12-14 — Upstream Consensus & Storage Hardening (`#7761`, `#7836`, `#7747`, `#7762`, `#7790`)
- **`#7761`:** Separated local node/DB/internal EVM failures (`EvmError::Internal`, `EvmError::MissingState`, `EvmError::is_local_failure()`, `ChainError::is_invalid_block()`) from protocol block invalidity so local storage/thread failures never poison Engine API fork-choice with `INVALID`.
- **`#7790`:** Unified unexecuted payload status reporting (`not_executed_payload_status`) when parent state is absent.
- **`#7836` / `#7747` / `#7762`:** Storage, reorg, and Engine API correctness hardening landed on `main` (including `InvalidForkChoice::StoreError` mapped to internal RPC error at `crates/networking/rpc/engine/fork_choice.rs:964-966`).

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
