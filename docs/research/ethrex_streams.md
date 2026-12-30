# Research: `Ethrex Streams` — Out-of-Process, Reorg-Aware Execution Event Feed

> **Date:** 2026-12-16  
> **Codebase Audited:** `ethrex` (`0e0580fa` + `#7998` `ChainHistoryStore`)  
> **Status:** Architecture reviewed at source level & sequenced in [`ROADMAP.md`](../../ROADMAP.md)

---

## Executive Verdict

**Build `Ethrex Streams v1` — narrow v1 cleanly so it requires zero hot-path `engine_newPayload` changes, then layer post-state diffs and durable history in v2/v3.**

> *"Run a stock execution client, open one local socket, and build a reorg-aware indexer in any language without maintaining a custom client build."*

Unlike Reth ExEx (which requires writing Rust, linking against internal crate APIs, recompiling the node on every upgrade, and sharing process/memory fate with the EL), `Ethrex Streams` exposes a clean, opt-in, crash-isolated binary feed over a local Unix domain socket (configured via `--stream` / `ethrex.toml [stream]`, **disabled by default**).

---

## 1. What Already Exists on `origin/main` (`0e0580fa`)

| Capability | Codebase Reality | Effort |
| :--- | :--- | :--- |
| **Canonical commit notification** | `Store::canonical_commit_changes() -> tokio::sync::watch::Receiver<u64>` & `canonical_head_snapshot()` (`crates/storage/store.rs:7174, 7589`), published *after* FCU DB commit lands (`store.rs:13003`) | Low |
| **Headers, transactions, withdrawals** | Stored and indexed canonically in `Store` | Low |
| **Receipts & logs** | Computed and stored (`RECEIPTS_V2`) | Low |
| **Reorg detection** | Existing ancestry traversal + WS subscription logic | Medium |
| **Safe & finalized pointers** | Stored; need consistent atomic snapshots | Medium |
| **Live post-state diffs** | `AccountUpdate` (`crates/common/types/account_update.rs:31`) + contiguous `CompactAccountUpdateBatch` / `FrozenAccountUpdateBatch` | Medium |
| **Complete pre/post diffs** | `AccountUpdate` holds **POST-values only**; no previous balance/nonce/code/storage | High |
| **Durable historical state-diff replay** | **Not present today** (`EthrexDB v6` bypasses legacy `STATE_HISTORY`; hybrid 256-entry ring & 64-block `FlatStateCache` undo ring are not durable replay APIs) | High |
| **Internal call traces / ETH transfers** | Not recorded during normal `newPayload`; requires off-path re-execution | High |

---

## 2. Critical Traps Caught in Source Audit

1. **Zero Hot-Path Regressions for v1:** By subscribing to `Store::canonical_commit_changes()`, `Ethrex Streams v1` touches **zero** lines of `engine_newPayload`, LEVM, merkleization, or FCU. Note that `tokio::sync::watch` coalesces rapid updates (`A -> B -> C` may notify once at `C`), so the stream service reconstructs canonical deltas from the last emitted `(number, hash)` cursor via `Store` ancestry traversal.
2. **Never Convert `FrozenAccountUpdateBatch` Back Into `Vec<AccountUpdate>` on Core 0:** When adding live post-state diffs in v2, hand off frozen/compact batches off-path and prove zero latency/RSS regression via paired `AB/BA` on both `SIGMA` (6c / 32 GiB) and `UTILITY` (16c / 64 GiB).
3. **Prevent 32 GiB `SIGMA` OOM via Strict Byte Budgets:** Bounding channels by *block count* is unsafe (256 blocks × 8 MiB = 2 GiB before serialization overhead). Bound consumer queues strictly by **bytes**, disconnect slow consumers aggressively, and emit explicit cursor-gap errors so an indexer can never stall or OOM the EL.
4. **Do Not Build a Throwaway RocksDB Diff Journal:** Wait for **RocksDB removal** (`ChainHistoryStore` Stage 2 pure-Rust storage) before persisting durable logical state-diff history; reserve an optional hash-keyed execution-artifact interface in that storage design.
5. **EIP-7928 BAL Synergy:** Once Amsterdam BAL activates, `bal_to_account_updates_compact()` provides sparse post-state diffs directly from stored BALs without re-execution (for post-Amsterdam blocks).

---

## 3. Phased Architecture & Realistic Effort

| Stage | Scope | Estimated Effort | Hot-Path Impact |
| :--- | :--- |---:| :--- |
| **Streams v1 (MVP)** | Canonical blocks, txs, withdrawals, receipts, logs, ordered reorg reverts/commits, safe/finalized updates; local Unix socket + stable binary schema (Protobuf); hash-aware cursor resume within available history; strict byte limits & explicit gap reporting | **5–9 eng-weeks** *(1–2w PoC)* | **0.00 ms** (zero edits to `newPayload`/LEVM/merkle/FCU) |
| **Streams v2** | Opt-in live post-state diffs (`FrozenAccountUpdateBatch` / EIP-7928 BAL) | **+4–7 eng-weeks** | Strictly `AB/BA`-gated on `SIGMA` & `UTILITY` |
| **Streams v3 (after RocksDB removal)** | Durable bounded diff retention, optional pre-values, async off-path call tracing, gRPC/SDKs | **+14–25 eng-weeks** | Off-path isolated |

### Honest Positioning vs Reth ExEx
- **`Ethrex Streams` wins on:** Stock binary (`--stream` / `ethrex.toml`), any language (TypeScript, Go, Python, Rust, Kafka/ClickHouse), crash isolation, zero custom-node maintenance across upgrades, aggressive slow-consumer isolation.
- **Reth ExEx still wins on:** In-process zero-serialization Rust access to full internal execution bundles and built-in historical backfill machinery.

---

## 4. Recommended Sequencing

1. **Now (P0):** Protect execution performance (90% Labs winrate), Soundness, and Sub-25m Snap Sync.
2. **Parallel with typed config & RocksDB removal (P1):** Add `[stream]` disabled-by-default section in `ethrex.toml`; prototype **Streams v1** purely on `Store::canonical_commit_changes()` (no need to wait for full RocksDB removal for v1!).
3. **After RocksDB removal (P2–P4):** Ship production **Streams v1** alongside **`ethrex fork --attach`** (sharing local Unix-socket IPC & byte-accounting primitives without coupling lifecycles) → **Streams v2** (live post-state diffs) → **Streams v3** (durable diff retention & off-path tracing on native pure-Rust storage).
