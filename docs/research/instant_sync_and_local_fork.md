# Research: Local Mainnet Forking (`ethrex fork`) & Instant Witness-First Sync (`--syncmode witness`)

> **Date:** 2026-12-16  
> **Codebase Audited:** `ethrex` (`0e0580fa` + `#7998` `ChainHistoryStore`), `ethrexdb` (`59c0b0e` / pinned `bc4ee891`)  
> **Status:** Architecture reviewed (source-level Codex audit) & sequenced in [`ROADMAP.md`](../../ROADMAP.md)  
> **Explicitly Deferred / Dropped:** Browser WASM/OPFS (`ethrex-in-a-Tab`) is out of scope to keep engineering focus on L1 execution dominance, sub-25m Snap Sync, Wave A RocksDB removal, and developer tooling.

---

## Executive Verdict

1. **Build `ethrex fork --attach` (P1) — high feasibility, massive competitive advantage.** Most of the database and simulation machinery **already exists** in `ethrexdb` (`StateBranch`) and `ethrex` (`SimulationOverlay`, `eth_simulateV1`, `call_bundle`, `tracing`). A warm `~50 ms` local authenticated Mainnet fork off an already-running (or offline) `ethrex` node is immediately credible.
2. **Build `ethrex fork --instant` (P2) — best zero-consensus-risk bridge to remote verified state.** A developer fork has a fixed parent, no 12-second slot deadline, no fork-choice risk, and infinite local proof memoization. Starting with verified `eth_getProof` + `eth_getCode` (later P2P witnesses) creates a commercially valuable Anvil/Foundry killer while validating the hardest parts of instant sync safely.
3. **Prototype `ethrex --syncmode witness` (P3) — witness-first stateless live execution + background Snap Sync (NOT physical `.dat` page-faulting).** Raw P2P demand-paging of `ethrexdb.dat` fights `EthrexDB v6`'s physical storage model (`PageRef { id, birth_generation }`). Instead, leverage `ethrex`'s existing stateless block validator (`verify_stateless_block`, `ExecutionWitness`, native v6 witness construction) to execute live tip statelessly while Snap Sync builds `EthrexDB v6` in the background and activates atomically.

| Priority | Product | Feasibility | Realistic Effort (Experienced Eng-Weeks) | Strategic Fit |
| :--- | :--- | :--- | :--- | :--- |
| **P1** | **`ethrex fork --attach`** | **High** | 2–3w PoC · 14–23w full Anvil-grade product | DeFi devs, auditors, MEV/solver teams, live war-room sims |
| **P2** | **`ethrex fork --instant`** | **High** | +5–9w on top of P1 | Zero-sync verified Mainnet forks (`forge test --fork-url`, CI) |
| **P3** | **`ethrex --syncmode witness`** | **Medium–High** | 41–75+w full production (12–24w separate if embedded CL) | Fast pod recovery / devnets (Eth PandaOps), BAL-native stateless-to-stateful sync |

---

## 1. Why Raw P2P Demand-Paging of `ethrexdb.dat` Fails — & Why Witness-First Wins

### 1.1 The Fundamental Storage Mismatch in `EthrexDB v6`
A naive `--syncmode instant` design assumes Ethereum's `state_root` directly authenticates individual 4 KiB pages of `ethrexdb.dat`. In reality, `EthrexDB v6` separates consensus commitment (`state_root`) from local physical allocation:

```text
RootPage
 ├── state_root       (Ethereum consensus commitment)
 ├── physical_root    (local CoW tree: FlatAccountRow, FlatStorageRow, co-located anchors)
 ├── merkle_root      (local compact anchor tree)
 ├── free_list_head
 ├── generation
 └── next_id

CodeSlab              (separate file with exclusive flock)
.lidx / .sflt         (derived local leaf directory & storage filter)
```

Page references are local physical `PageRef { id: PageId, birth_generation: u64 }`. Two independently synced `ethrex` nodes with **identical Ethereum `state_root`s** have completely different page IDs, allocation histories, occupancy, split boundaries, `CodeSlab` offsets, and generations. **You cannot authenticate an arbitrary 4 KiB `ethrexdb.dat` page from an Ethereum parent hash.**

*(A 148.29 GiB DB has 38.87M 4 KiB pages → a `4.63 MiB` presence bitmap is tiny, but authenticating physical pages requires a separate publisher-signed physical Merkle tree — breaking trustless P2P equivalence with Ethereum's state root.)*

### 1.2 Operational & Consensus Constraints
- **CL Checkpoint Catch-Up:** A Consensus Layer checkpoint is typically 32–64 slots behind live head. Sequential catch-up across 64 blocks (e.g., at 250 ms–1 s/block, or downloading 64 witnesses) is a real startup cost that must be measured honestly alongside checkpoint sync.
- **Engine API & Fork Choice:** `crates/networking/rpc/engine/payload.rs` currently returns `PayloadStatus::syncing()` while `SyncMode::Snap` is active. Any instant execution mode must independently track: trusted checkpoint, consensus-selected head, last validated block, locally complete state frontier, and missing-state vs consensus-invalid classification (an unavailable proof must **never** poison the invalid-block cache).
- **Embedded Beacon Light Client:** `ethrex` currently has no embedded Altair/Capella sync-committee light client. Use an external CL (Lighthouse / Prysm / Grandine) for MVP; treat an embedded light client as a separate 12–24 eng-week project.

### 1.3 Recommended Architecture: Witness-First Stateless Execution + Background Snap Sync
`ethrex` **already has** almost the entire stateless execution foundation:
- `ExecutionWitness`, `RpcExecutionWitness`, `ExtWitness` (`crates/common/types/block_execution_witness.rs`)
- `GuestProgramStateWrapper` (`crates/vm/witness_db.rs`)
- `verify_stateless_block()` (`crates/guest-program/src/l1/program.rs`) & `verify_stateless_new_payload()` (`crates/blockchain/stateless.rs`)
- Native `EthrexDB v6` witness construction (`crates/blockchain/blockchain.rs`) & `debug_executionWitnessByHash` (`crates/networking/rpc/debug/execution_witness_by_hash.rs`)

```text
Consensus Client (Checkpoint Sync)
        │ Authenticated EL headers
        ▼
Block + Precomputed Witness  (GetBlockWitness / GetProofs / GetByteCodes)
        │
        ▼
Stateless LEVM Verifier  ──►  Verified Execution Result + Recent State Deltas
                                   ├── Proof-backed RPC reads
                                   └── Background Snap Sync -> Staged EthrexDB v6
                                            -> Verify + Catch Up -> Atomic Activation
```

- **DoS Protection:** Serving peers must serve **precomputed, retained witnesses** for recent canonical blocks (never generate arbitrary witnesses on demand from untrusted inbound requests).
- **EIP-7928 BAL Synergy:** BAL provides the exact read/write access list up front, enabling a single clean logical read planner above **local `Ira` + `EthrexDB v6`** OR **remote proofs/witnesses**, instead of polluting `Ira`'s physical page machinery with P2P logic.
- **Value for Eth PandaOps Labs & Devnets:** Does *not* replace steady-state full-node execution for `int_engine_new_payload` latency leaderboards (local `EthrexDB v6` is always faster at steady state), **but** dramatically accelerates zero-downtime pod provisioning, post-wipe recovery, ephemeral devnets (`fusaka`/`amsterdam`/`bogota`), and EIP-7928 stateless/witness testing on Labs/Kurtosis/Assertoor.

---

## 2. `ethrex fork` (`--attach` & `--instant`) — Architecture & Real Codebase Traps

### 2.1 Existing Building Blocks Already in `ethrexdb` + `ethrex`
1. **`EthrexDB` Private Authenticated Branches (`StateBranch`):**
   - `StateBranch(Arc<BranchState>)` (`ethrexdb/src/db/branch.rs`) already implements `db.begin_branch(At::BlockHash(parent), BranchLimits::default())` and `base.fork().apply(&delta)` with `O(1)` handle cloning (`~7 ns` refcount), immutable parent branches, concurrent candidate execution, authenticated `state_root`, reorg-safe snapshots, and isolation from canonical publication (already used by `preview_flat_v2_state_root()` in `crates/storage/backend/ethrexdb_hybrid.rs`).
   - *Honest limit:* Default `BranchLimits` are `max_depth: 32`, `max_overlay_bytes: 64 MiB`. Handle cloning is `O(1)`; mining blocks and arbitrary-depth execution require explicit overlay consolidation and memory/generation-pin accounting.
2. **`ethrex` Simulation Engine:**
   - `SimulationOverlay` & `SimulationVmDatabase` (`crates/blockchain/vm.rs`), `simulate.rs` (`eth_simulateV1`, EIP-4788 system calls, simulated roots), `call_bundle.rs`, `tracing.rs`, and `synthetic_code()` already handle account deletion/recreation, storage wipes, and synthetic bytecode.

### 2.2 Critical Traps to Avoid (Caught in Source Audit)
1. **No Cross-Process Mounting of a Live Writer's `ethrexdb.dat` Today:**
   - `EthrexDB` uses two alternating durable root slots and exclusive `flock` on both `ethrexdb.dat` and `CodeSlab`. Opening from a separate OS process while a live writer checkpoints/reclaims pages is unsafe without a cross-process snapshot coordination protocol.
   - **Design Fix:** Build **`ethrex fork --attach`** as an **in-process isolated fork-session service** inside the running node (bound strictly to loopback / Unix domain socket — never connected to canonical mempool/gossip), plus offline read-only mounting of a stopped `.dat`.
2. **Retention Window (Not Full Archive):**
   - Live hybrid storage keeps a bounded recent ring (`256` entries / default FCU lag `16`). Do not advertise arbitrary historical `--fork-block-number N` purely locally; use `ethrex fork --instant` (remote verified proofs) for arbitrary historical blocks.
3. **`CodeSlab`, `BLOCKHASH`, `EIP-4788` & History Pinning:**
   - `EthrexStateView::new(snapshot)` does **not** attach `CodeSlab` by default — fork views must preserve `CodeSlab` + legacy `ACCOUNT_CODES` fallback + override/deployed bytecode + EIP-7702 delegation semantics.
   - Preserve `StoreVmDatabase::get_block_hash()`'s immutable parent-chain walk overlaid with synthetic blocks (`BLOCKHASH` 256-block window).
   - Pin parent history through the **`ChainHistoryStore`** boundary (`#7998`) and maintain private synthetic headers, bodies, receipts, logs, and tx-location indexes above the fork point.
4. **Never Share the Mutable Canonical `FlatStateCache`:**
   - `FlatStateCache` (`crates/blockchain/flat_state_cache.rs`) assumes canonical parent advancement and undo-ring traversal. Fork sessions must use a read-only pinned base + private overlay cache with conservative `Unverified` root provenance until authenticated via `StateBranch`.
5. **Drop-In Developer Surface (Anvil/Foundry Parity):**
   - Support persistent fork sessions (`evm_snapshot` / `evm_revert` handle swaps with deferred drop of large abandoned branches), `anvil_impersonateAccount` / `autoImpersonateAccount`, `anvil_setBalance` / `setStorageAt` / `setCode` / `setNonce`, `evm_mine`, `evm_increaseTime`, `anvil_reset`, `debug_traceCall`, and `ethrex profile <tx>` so `forge test --fork-url http://127.0.0.1:8545` works out of the box at NVMe/RAM speed.

---

## 3. Recommended Build Sequence

1. **Protect & Complete Wave A (RocksDB Removal):** Coordinate all fork snapshot/history interfaces with `ChainHistoryStore` (`#7998`) so zero new direct RocksDB coupling is introduced before Stage 2 native static files land.
2. **Ship P1 — `ethrex fork --attach`:** Start with a 2–3 week in-process PoC over `StateBranch` + `SimulationOverlay` + `ChainHistoryStore`, then expand to persistent sessions, mutation/mining RPCs, and Foundry/Anvil compatibility tests.
3. **Ship P2 — `ethrex fork --instant`:** Add a verified remote provider (`eth_getProof` + `eth_getCode` + independently authenticated parent header) with persistent local proof memoization — delivering zero-sync, rate-limit-free developer forks while proving out witness/proof caching with zero consensus risk.
4. **Prototype P3 — `ethrex --syncmode witness` (Shadow Mode → BAL-Native):** Run shadow stateless execution against live Mainnet blocks using precomputed witnesses; gate production promotion on sustained differential parity (`state_root`, `receipts_root`, reorg safety, withholding-peer resilience, and p95/p99 latency).
