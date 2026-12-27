# `soundness/vopr/` — TigerBeetle-Style Deterministic VOPR (`ethrex-vopr` + `--cfg spawned_sim`)

Single-seed deterministic multi-node fault-injection simulator for `ethrex` built strictly inside the standalone `soundness/` workspace (zero production binary or feature-graph leakage; `ethrex-storage/testing` and `ethrex-guest-program` are enabled ONLY on `soundness/vopr/Cargo.toml`).

## Architecture

Every run is driven by a single 64-bit `SEED` that derives a normalized TigerBeetle-style `SwarmConfig` (honest node count `3..=5`, Byzantine peer count `1..=2`, reorg depth `1..=16`, payload cadence, and normalized non-starving fault weights) and orchestrates four fault domains from the same deterministic PRNG & action tape (Domains 1, 2, and 4 execute directly over the live multi-node `ethrex` L1 cluster; Domain 3 drives an isolated `spawned 0.9.2` L2 sequencer↔simulated-L1 actor triad from the same deterministic seed and action schedule):

1. **Multi-Node L1 Consensus, Real Deep-Reorg & Block-Production/Proving Chaos (`src/corpus.rs`, `src/engine.rs`, `src/fault_storage.rs`):**
   - `N = 3..=5` real `ethrex` nodes backed by real `ethrex_storage::Store::from_backend_for_test` + `Store::set_commit_threshold_for_test(4)` + `ethrex_blockchain::Blockchain` (with `FlatStateCache`) running over a **Volatile Page-Cache Fault-Injecting `StorageBackend`**.
   - With `VOPR_COMMIT_THRESHOLD = 4`, reorgs deeper than 4 blocks genuinely cross the committed disk trie root, forcing real production `Store::stash_accepted_block` + `apply_fork_choice_with_deep_reorg` (`reorg_apply_deep`) + `Overlay::from_journal` + `DEEP_REORG_MARKER_KEY` (tracked separately as `stashed_branch_reorgs` and `journal_overlay_reorgs`).
   - `FaultInjectingStorage` models separate `durable` (fsynced) and `volatile` (unsynced logical WAL frames coalesced deterministically per FCU/import window via `coalesce_volatile_since` so OS thread scheduling cannot perturb surviving WAL prefixes), WAL-prefix and all-volatile drops on power cut, atomic retryable transient write I/O errors (`arm_next_write_error`), raw-backend persisted canonical chain snapshots (`read_persisted_canonical_chain` bypassing `Store` caches), and armed read bit-flip probes verified directly through production `ethrex_storage::integrity::check_view`.
   - Chaos CL issues `add_block_pipeline` + `apply_fork_choice_with_deep_reorg` sequences, shallow (`1..=3`) and deep (`4..=16`) reorgs, missed slots, competing `build_payload` / `build_payload_with_transactions` pairs (verifying competing-payload isolation, exact `MempoolError::TxIntrinsicGasCostAboveLimitError` rejection, queued future-nonce non-inclusion & retention, and real `generate_witness_for_blocks` + `ethrex_guest_program::l1::validate_blocks_statelessly` stateless proving parity, including post-reorg tips and exact `ExecutionError::InvalidFinalStateTrie` negative sensitivity probes), and 5 invalid-block mutation classes (`CorruptStateRoot`, `CorruptReceiptsRoot`, `CorruptLogsBloom`, `CorruptTransactionsRoot`, `ExcessGasUsed`), requiring the exact nested `ChainError::InvalidBlock` variant (`StateRootMismatch`, `ReceiptsRootMismatch`, `LogsBloomMismatch`, `InvalidBody(TransactionsRootNotMatch)`, `InvalidHeader(GasUsedGreaterThanGasLimit)`) on every rejection.
2. **Byzantine-Peer Sync & Hard-Partition Convergence Chaos (`src/network.rs`):**
   - Deterministic virtual-tick P2P network with hard partitions (checked at both enqueue and delivery time), delayed/reordered envelopes, and real peer-to-peer block sync (`NetMessage::SyncBlockBatch` exported strictly from healthy honest peers' `Store`s — zero oracle block injection into nodes!).
   - Byzantine peers actively inject:
     - `StalePivot` (real orphaned competing-fork block — actively synthesized when no prior reorg has occurred — checked by a real peer pivot validator and enforced to reject unconditionally),
     - `TruncatedHeaderChain` (orphan block verified to fail with `ParentNotFound`/`ParentStateNotFound`),
     - `MalformedProof` (real snap-sync Merkle-Patricia account range proof with 1-bit leaf/edge corruption verified by production `ethrex_trie::verify_range`).
3. **L2 Sequencer ↔ Simulated Chaos L1 (`src/l2_sim.rs` — `spawned 0.9.2` Full Toolkit + `--cfg spawned_sim`):**
   - Real `spawned-concurrency = "0.9.2"` actors (`ChaosL1Actor`, `L1WatcherActor`, `L1CommitterActor`) under L1 reorgs (within confirmation depth `K = 2`, plus an explicit beyond-`K` finality-reorg detection test), dropped/delayed txs, gas spikes, and stale RPC views.
   - `make -C soundness vopr-sim` runs 6 named `--cfg spawned_sim --cfg tokio_unstable` targets under deterministic single-threaded virtual-time scheduling, using **PCT priority-bounded exploration** (`explore = "pct:d=3", iterations = 48`) with built-in **`sometimes = [...]` reachability assertions**, **bounded DFS exploration** (`explore = "dfs:bound=2,depth=32", iterations = 24`), and an explicit non-overridable `spawned_rt::tasks::sim::explore` schedule-count & diversity gate.
   - Verifies zero duplicate commits, independent driver-owned L2 transition, stale-RPC monotonicity & seal-timing oracle (exact per-seal `tx_nonce`, `tx_salt`, deposits, `prev_state_root`, `new_state_root`, `l2_state_root`, observed-head watermark, and 2-batch outstanding limit), exact ordered equality between canonical confirmed L1 deposits, watcher history, and committed L1 batch deposits (enforced on every settlement poll with zero premature consumption), unfiltered concurrent overlapping Porcupine linearizability recorded at independent Herlihy-Wing client RPC boundaries (`spawned_test::linearizability::check` with true Ethereum per-sender monotonic account nonces, explicit mined `(batch, nonce)` pairs, `OnChainProposer` contiguity guard, and 15 illegal-history checks across 14 numbered cases, asserting cross-client & write-write interval overlap and distinct deterministic `observer_heights` serialization-order witnesses across fixed-seed DFS schedules), and actor liveness via out-of-band **`Watchdog::manual` + `check_now()`** (`Detector::LongTurn` D2 directly proven sensitive!) + virtual-time progress deadlines (`spawned_rt::tasks::timeout`) + `introspection::info`.
4. **Continuous Invariant Checker, Named `sometimes!()` Coverage Gate & Fixed-Point Failure Minimizer (`src/engine.rs`):**
   - Reference oracle combines an **isolated naive-serial `ethrex` reference** (for full gas/balance/receipt/MPT parity) with a **pure-Rust `IndependentSlotModel`** (zero shared EVM code) that independently computes contract storage transitions from raw transaction intent.
   - Checked on every tick across all connected honest nodes (and on all nodes after final partition heal): pairwise honest-node convergence checked FIRST (`HonestNodeDivergence`) over raw backend persisted canonical tables (`CHAIN_DATA`, `CANONICAL_BLOCK_HASHES`, `HEADERS`), full canonical lineage `0..=tip` vs `oracle.canonical`, header commitments, persisted receipts, watched accounts/slots, `FlatStateCache::for_each_entry` tip & resident consistency, and periodic full leaf-by-leaf MPT reconstruction (every 5th tick + final convergence).
   - After every simulated power-cut reboot (BEFORE any peer catch-up): derives the exact expected post-crash canonical chain independently from `DurableCheckpoint` (`DropAllUnsynced`) or `volatile_checkpoints[k - 1]` (`KeepVolatilePrefix(k)`), verifies production `ethrex_storage::integrity::check_view` (`chain: true`, `0` problems), verifies active `check_view` read bit-flip detection, and runs per-block deterministically drained tail state regeneration.
   - Tracks 4-stage FoundationDB/Antithesis-style **`SometimesCoverageRegistry`** (`attempted` / `entered` / `completed` / `independently_verified`) across 12 named domains (including competing `build_payload` + stateless witness proving & post-reorg witness proving) and fails CI sweeps (`--count >= 10`) if any required domain goes unreached.
   - Fixed-point shrinking minimizer reduces any failing seed's action tape to a 1-minimal trace preserving the exact structured `ViolationSignature` (`kind_tag`, `reason`, `node_id`, `mutation`).

## Planted-Bug Mutation Gate (5/5 Killed + Watchdog & Illegal-History Negative Tests)

`ethrex-vopr --verify-planted` (and `make -C soundness vopr`) proves the clean control passes and all 5 realistic planted bugs are killed by independent invariants:

| Mutant | Simulated Bug | Caught By Independent Invariant |
| :--- | :--- | :--- |
| `SkippedReorgRollback` | Publishes reorged head while retaining the real pre-reorg losing-branch slot value in `FlatStateCache` | `FlatStateCacheMismatch` |
| `AcceptInvalidReceiptsRoot` | `PayloadAdmissionAdapter` misclassifies `ReceiptsRootMismatch` as `Valid` | `InvalidBlockAccepted` |
| `DropDurableWriteOnPowerCut` | Removes a verified fsynced durable canonical header on power loss (asserts `targeted_durable_removed`) | `PostRebootIntegrityFailure` / `DurableCheckpointLost` |
| `AcceptByzantineStalePivot` | Pivot validator skips height/ancestry checks and accepts/switches onto stale pivot | `ByzantinePayloadAccepted` |
| `L2DoubleCommitOnL1Reorg` | `L1CommitterActor` re-commits an already-committed batch upon an actual L1 reorg | `L2DoubleCommit` / `L2LinearizabilityViolation` |

## Usage

```bash
# Run all 17 named integration tests (Tokio runtime)
make -C soundness vopr

# Run all 6 named deterministic virtual-time actor tests under --cfg spawned_sim (PCT + Bounded DFS + schedule-count gate + Watchdog D2 + sometimes!)
make -C soundness vopr-sim

# Run the full 200-seed release soak + planted-bug + determinism + sometimes!() reachability gate
make -C soundness vopr-soak

# Run the ethrex-vopr CLI directly
cargo run --manifest-path soundness/Cargo.toml --release -p ethrex-soundness-vopr --bin ethrex-vopr -- --seed 0x51a7_cafe --steps 40
cargo run --manifest-path soundness/Cargo.toml --release -p ethrex-soundness-vopr --bin ethrex-vopr -- --sweep 1 --count 200 --steps 24
cargo run --manifest-path soundness/Cargo.toml --release -p ethrex-soundness-vopr --bin ethrex-vopr -- --verify-planted
cargo run --manifest-path soundness/Cargo.toml --release -p ethrex-soundness-vopr --bin ethrex-vopr -- --verify-determinism --seed 0xdead_beef --steps 32
```
