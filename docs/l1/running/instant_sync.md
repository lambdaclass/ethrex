# Instant Sync (`--syncmode witness`)

`ethrex` includes **Instant Sync Stage 1** (`--syncmode witness`, or `[sync] mode = "witness"` in `ethrex.toml`): an in-process **stateless witness validation engine** (`WitnessSyncCoordinator`), **read-only fail-closed live head RPC overlay** (`WitnessOverlayVmDb`), and **FCU-serialized verified handoff** to local `EthrexDB` once background Snap Sync finishes.

> **Important (Stage 1 Scope & Trust Boundary):** Automatic external witness ingress (from peers, Engine API extensions, or EIP-7928 BAL streams) is **not yet wired** in Stage 1. In Stage 1, witness-backed live head tracking requires an in-process producer calling `WitnessSyncCoordinator::validate_and_apply_witness_block` (or `validate_and_apply_witness_block_with_policy` for consensus-authorized reselection). Pinning an anchor with `with_trusted_anchor(block_number, block_hash)` constrains only the initial parent block; consensus branch selection (choosing among competing valid children and authorizing reorgs) remains the in-process producer's responsibility in Stage 1. Stage 1 verifies full L1 execution validity and connects blocks to the active head or a retained ancestor (rejecting delayed resubmissions of recently displaced blocks by default rather than silently rewinding a newer head). When started standalone with `--syncmode witness` and no witness producer attached, `ethrex` runs background Snap Sync into local storage and transitions cleanly to full execution upon completion.

## Quick Start

### CLI

```sh
ethrex --syncmode witness \
  --network mainnet \
  --datadir /var/lib/ethrex \
  --authrpc.jwtsecret /path/to/jwt.hex
```

### `ethrex.toml`

```toml
[sync]
mode = "witness"
```

Load with `ethrex --config /path/to/ethrex.toml`. Explicit `--syncmode` CLI flags always override `ethrex.toml`. Under `--dev`, the effective sync mode is always `full` (no witness coordinator is installed).

## Architecture & Safety Invariants

1. **Fast-Path Check When Disabled (`--syncmode snap` / `--syncmode full`):**
   - `WitnessSyncCoordinator` is only instantiated when the effective sync mode is `witness`.
   - Under `--syncmode snap` or `--syncmode full`, `active_witness_sync()` executes a single `OnceLock::get()` check returning `None` — no allocations, no locks, and no behavioral change on `engine_newPayload` or `engine_forkchoiceUpdated`.
2. **Authoritative Local `ChainConfig`, Structural Trie Checks & L1 Consensus-Parity Validation:**
   - Each incoming `(Block, ExecutionWitness)` is validated strictly outside the coordinator write lock against the coordinator's authoritative local `ChainConfig` (never trusting witness-supplied fork schedules):
     - Caller-supplied `Block` inputs are RLP-normalized, any populated cached header hash is checked against the freshly computed hash, and `validate_block_body` executes before any duplicate-block shortcut so retained headers paired with tampered bodies are always rejected.
     - Witness metadata (`first_block_number == block.header.number`) and raw headers are validated to have no duplicate ancestor heights and to lie strictly within the 256-ancestor `BLOCKHASH` window `[block.number - 256 ..= block.number - 1]` before `GuestProgramState::from_witness` populates its header map.
     - Embedded state and storage tries are validated read-only against canonical secured-MPT structural invariants (`Trie::validate_embedded_secured_node`, including bounds-checked canonical inline node hashes) and bounded by `max_total_memory_bytes` before recursive hash-cache clearing (`clear_cached_hashes_recursive`). Rejected malformed witnesses are dismantled iteratively via `Node::dispose_iteratively` (using `Arc::into_inner` so concurrent rejections of cloned malformed trees cannot trigger recursive drops or overflow the call stack).
     - Every witness-supplied pre-state storage trie is authenticated against the verified pre-state `state_trie` (`AccountState::storage_root`) before LEVM execution (rejecting extraneous storage tries for nonexistent or `EMPTY_TRIE_HASH` accounts with `UnauthenticatedStorageTrie`).
     - `execution_witness.chain_config` must match the authoritative local `ChainConfig` exactly.
     - Shared L1 validation (`validate_block_body`, `validate_block_pre_execution`, `validate_l1_transaction_types_for_block`), shared L1 LEVM (`new_l1_evm_with_crypto` with `StatelessExecutor` attached for the LStar `EXECUTE` precompile), `validate_gas_used`, `validate_receipts_root_and_logs_bloom`, `validate_requests_hash`, `validate_burned_fees`, `validate_block_access_list_hash`, and bit-for-bit `post_state_root == block.header.state_root`.
   - Forged, structurally malformed, oversized, or incomplete witnesses are rejected fail-closed without mutating coordinator state or poisoning local `Store` invalid-block caches. Duplicate submissions of currently retained blocks are idempotent after body validation. Recently displaced block hashes are tracked in a bounded FIFO ring (`2 * max_retained_blocks`) and rejected by default (`WitnessIngressPolicy::RejectDisplaced` -> `BlockPreviouslyDisplaced`) rather than silently rewinding a newer branch; explicit consensus-authorized branch reselection (e.g. `A -> B -> A`) is supported via `validate_and_apply_witness_block_with_policy(..., WitnessIngressPolicy::AllowConsensusReselection)`.
3. **Conservative Coordinator Byte Accounting & Read-Only Lookups:**
   - Retained history stores compact post-state diffs (not full historical MPTs). Before publication, the coordinator conservatively accounts for retained allocations using allocator-rounded estimators (`alloc_size_bound`, `code_heap_bytes`, `hash_map_table_bytes`, `bytes_heap_bytes`, peak-capacity tracking across hashbrown evictions until explicit compaction, empty-after-deletion `BTreeMap` root release, and 11-slot `BTreeMap` leaf/internal bounds) covering `state_trie` and every `storage_tries` entry via `Trie::estimated_bytes_bounded` (including `dirty`/`pending_removal` hash sets, nibble buffers, and backing `TrieDB` overhead), bytecodes (padded bytecode, `Bytes` control blocks, `Code::jumpdests_size_bound()`, and lazy wrapper bytes), decoded witness headers including `extra_data`, receipts including `frame_receipts` and log capacities, compact history and displaced-hash ring backing capacities, block-hash window, and overlay capacities against `max_total_memory_bytes` (default `128 MiB`). Commit-time budget validation checks minimal post-commit bytes strictly before mutating live deques, so any over-budget publication is rejected (`MemoryBudgetExceeded`) with prior coordinator state and backing capacities left untouched.
   - **Accounting scope:** `max_total_memory_bytes` bounds the active coordinator's tracked retained state (not transient validation scratch allocations such as RLP decoding or LEVM execution buffers). Outstanding `Arc<WitnessHeadSnapshot>` clones held by in-flight RPC readers remain live until those requests complete, and total process RSS during concurrent Snap Sync also depends on Snap Sync and storage cache configuration.
   - Retained witness bytecodes eagerly materialize their JUMPDEST bitmaps (`code.jumpdests()`) before publication so concurrent `eth_call` RPCs do not lazily populate shared `OnceLock` caches at read time.
   - Generation-tagged FIFO eviction ensures refreshed hot accounts are not prematurely evicted through stale queue entries, and cleared storage maps release allocated capacity immediately.
   - Snapshot preparation, reorg overlay reconstruction, and displaced allocation drops run strictly outside the coordinator write lock. Reorgs within the retained window preserve surviving common-ancestor `BLOCKHASH` entries (up to 256 ancestors plus head).
   - `WitnessOverlayVmDb` performs strictly read-only, cache-neutral lookups (`get_account_state_readonly` / `get_storage_slot_readonly`) on the head `GuestProgramStateWrapper` (zero write locks, zero cache growth on account/storage RPC lookups, and account existence verified before reading any storage trie so deleted accounts never expose pre-deletion storage) before falling back to the cumulative verified overlay. Unproven accounts, storage slots, or bytecodes always fail closed (`Err`), never fabricating zeroes.
4. **Live Head RPC Routing While Witness Mode Is Active:**
   - While in `StatelessLive` phase with a validated witness head, queries to:
     - `eth_blockNumber`
     - `eth_getBalance`
     - `eth_getCode` (raw & typed)
     - `eth_getStorageAt` (raw & typed)
     - `eth_getTransactionCount` (returns the verified witness nonce directly without mixing in local-store mempool state)
     - `eth_call` (with `StateOverride`, `BlockOverride`, and `rpc_gas_cap` enforcement)
     serve verified state from the witness-backed head overlay when queried at `latest`, `pending` (mapped to the witness head while local mempool block building is inactive during Snap Sync), or the exact witness head block number/hash.
   - Historical queries below the witness head fall through cleanly to the local store.
5. **FCU-Serialized Handoff to Local `EthrexDB`:**
   - Background Snap Sync uses the same datadir identity (`snap`) as `--syncmode snap`, so switching between `--syncmode witness` and `--syncmode snap` reuses the existing datadir without a mismatch reset.
   - All Snap-to-Full completion paths route through `complete_snap_to_full_transition`, which arms `handoff_pending` atomically and wakes `SyncManager`'s async watcher (`handoff_notify`); deferred canonical WAL finalization also re-notifies after `pending_canonical_wal_sync` clears so an earlier wakeup cannot strand handoff.
   - The sole public handoff entry point (`WitnessSyncCoordinator::complete_handoff_to_local_store`) acquires `Store::lock_fcu().await` directly on the target `Store`, executes backend lookups and phase cutover on Tokio's blocking pool (verifying persisted canonical hashes via `get_canonical_block_hash_no_cache`, `store.has_state_root`, `!is_fcu_state_indeterminate()`, `!is_canonical_wal_sync_pending()`, `!is_snap_sync_active()`, and `!is_snap_recovery_in_progress()`, and revalidating canonical generation and witness head under the coordinator write lock with zero DB I/O inside the lock), and releases the FCU lock before dropping displaced witness allocations. Deadline-sensitive RPC forkchoice updates never block on an extra FCU lock acquisition; they issue a non-blocking wakeup to the watcher. `SyncManager`'s watcher is cancellation-aware even while waiting on `Store::lock_fcu().await`.
   - If local storage is still behind the witness head, in recovery, or diverged, witness mode stays active and `handoff_pending` remains armed for subsequent local canonical commits (`Store::canonical_commit_changes()`) as well as witness-side branch convergence (`validate_and_apply_witness_block` notifies `handoff_notify` whenever `handoff_pending` is armed). Transient store or concurrent-change handoff errors retry with bounded exponential backoff (`250 ms` to `5 s`) so the watcher cannot strand after a temporary backend failure. Upon handoff, all coordinator witness state is released outside both locks.

## Stage 1 vs. Stage 2 Scope

| Capability | Stage 1 (This Release) | Stage 2 (Planned) |
| --- | --- | --- |
| `--syncmode witness` CLI & `[sync] mode = "witness"` in `ethrex.toml` | Implemented | — |
| Authoritative local `ChainConfig` + structural secured-MPT checks + L1-parity stateless verification (`WitnessSyncCoordinator`) | Implemented | — |
| Read-only, cache-neutral fail-closed live head overlay (`WitnessOverlayVmDb`) | Implemented | — |
| Live head RPCs (`eth_blockNumber`, `eth_getBalance`, `eth_getCode`, `eth_getStorageAt`, `eth_getTransactionCount`, `eth_call`) | Implemented | Extend to full log/receipt/filter queries |
| Conservative coordinator byte budget + eager JUMPDEST materialization + compact reorg rollback + FCU-serialized deferred handoff | Implemented | — |
| Background Snap Sync coexistence + centralized completion transition + Engine API guards | Implemented | — |
| Automatic network witness ingress & consensus-driven branch selection (Engine API witness payloads, trusted peer `debug_executionWitness` fetcher, or EIP-7928 BAL witness stream) | **Not yet wired** (requires an in-process producer calling `validate_and_apply_witness_block`; standalone `--syncmode witness` runs background Snap Sync and transitions cleanly to full execution) | Wired automatically during live Engine API / P2P sync |

## Related Reading

- [Sync Modes](../fundamentals/sync_modes.md)
- [Configuration](./configuration.md)
- [Snap Sync Internals](../fundamentals/snap_sync.md)
