# `soundness/planted/` — Planted-Bug Mutation Gate

"Tests that test the tests." Every soundness verification engine must prove it actively kills real regressions rather than passing vacuously.

`check_planted.sh` first runs **5 passing controls** (asserting exact executed test names, counts, and anchored TLC state counts) inside an isolated temporary workspace backed by a private `flock`-serialized target subdirectory (falling back to a unique per-run temp target directory if `flock` is unavailable — never modifying the git working tree, symlinking `.git`, or mutating an inherited caller `CARGO_TARGET_DIR` root), then injects **22 controlled regressions** in fresh isolated temporary copies and asserts that each mutant fails with the exact expected test name, failure count, and assertion-specific diagnostic:

| Check | Scope / Injected Bug | Expected Outcome & Diagnostic |
| :--- | :--- | :--- |
| **Controls 1–5** | Unmodified isolated workspace (`drift_guard` 2 named tests, Rust TLA+ full suite 7 named tests, `parallel_equiv` Prague 1 named test, real TLC asserting 0 errors + anchored `^356156654 states generated, 52214775 distinct states found, 0 states left on queue\.$`, and `ethrex-common` EIP-6110 deposit offset/size word test 1 named test) | Must PASS with exact named tests & anchored TLC counts |
| **Mutant 1a** | Swap `set_latest_valid_ancestor` / `add_bad_block` inside the `InvalidBlock` arm of `crates/networking/rpc/engine/payload.rs::classify_execution` | `protocol_ordering_anchors_new_payload_persistence_and_reorg` FAILED (`DRIFT DETECTED (ORDERING VIOLATION)` + `classify_execution`) |
| **Mutant 1b** | Wrap `self.pending_trie_roots.clear(last_state_root)` in `if tracked { ... }` inside `crates/storage/store.rs::apply_updates_inner` (`!wait_for_flush`) | `protocol_ordering_anchors_new_payload_persistence_and_reorg` FAILED (`DRIFT DETECTED (MISSING/CONDITIONAL/DEFERRED ANCHOR)` + `apply_updates_inner`) |
| **Mutant 1c** | Wrap `b.rollback_staged(&staged_entries)` in `if tracked { ... }` inside the `mutate_block_buffer` closure in `crates/storage/store.rs::apply_updates_inner` | `protocol_ordering_anchors_new_payload_persistence_and_reorg` FAILED (`DRIFT DETECTED (MISSING/CONDITIONAL/DEFERRED ANCHOR)` + `mutate_block_buffer`) |
| **Mutant 1d** | Reverse `if reexecuting_canonical_block` and `if storage.get_block_header_by_hash(...)` precedence inside `classify_execution`'s `ParentStateNotFound` arm | `protocol_ordering_anchors_new_payload_persistence_and_reorg` FAILED (`DRIFT DETECTED (ORDERING VIOLATION)` + `ParentStateNotFound precedence`) |
| **Mutant 2** | Drop `NeverValidBeforeVerifiedRoot` from `soundness/tla/EngineApiAndReorgCoherence.cfg` | `bidirectional_tla_spec_and_rust_registry_lock` FAILED (`DRIFT DETECTED: INVARIANT set`) |
| **Mutant 3a / 3b** | Drop ONLY the submission/layer provenance prerequisite from `ReturnValid` in `soundness/tla/src/lib.rs` and `EngineApiAndReorgCoherence.tla` | Rust TLA+ BFS (`INVARIANT VIOLATION (NeverValidBeforeVerifiedRoot)`) + real TLC (`Invariant NeverValidBeforeVerifiedRoot is violated`) |
| **Mutant 3c** | Isolate ONLY `ReorgAlwaysCompletesOrRecovers` in `.cfg` and drop `WF_vars(DeepReorgComplete)` from `Fairness` | Real TLC (`Temporal properties were violated` + `reorgInProgress = TRUE`) |
| **Mutant 3d** | Isolate ONLY `CrashAlwaysRecovers` in `.cfg` and drop `WF_vars(Recover)` from `Fairness` | Real TLC (`Temporal properties were violated` + `crashed = TRUE`) |
| **Mutant 3e-1** | Drop ONLY `pending_fill_epoch == cache_epoch` from `FinishCacheFill` (keeping `pending_fill_valid`) | Rust TLA+ BFS (`INVARIANT VIOLATION (ReorgNeverLeaksStaleState)` + `after FinishCacheFill`) |
| **Mutant 3e-2** | Drop ONLY saturation ABA guard `pending_fill_valid` from `FinishCacheFill` (keeping `pending_fill_epoch == cache_epoch`) | Rust TLA+ BFS (`INVARIANT VIOLATION (ReorgNeverLeaksStaleState)` + `after FinishCacheFill`) |
| **Mutant 3f-1** | Set `reorg_overlay_active = false` ONLY in `DeepReorgComplete` in `soundness/tla/src/lib.rs` | Rust TLA+ BFS (`INVARIANT VIOLATION (HeadAlwaysReadable)` + `after DeepReorgComplete`) |
| **Mutant 3f-2** | Set `reorg_overlay_active = false` ONLY in `Recover` in `soundness/tla/src/lib.rs` | Rust TLA+ BFS (`INVARIANT VIOLATION (HeadAlwaysReadable)` + `after Recover`) |
| **Mutant 3g** | Select `self.disk_trie_root` instead of `self.walk_durable_head()` in `Recover` | Rust TLA+ BFS (`INVARIANT VIOLATION (CrashRecoversExactLastDurableHead)` + `after Recover`) |
| **Mutant 3h** | Omit durable `flushed_upto` rewrite (`next.flushed_upto = self.flushed_upto`) in `Recover` | Rust TLA+ BFS (`INVARIANT VIOLATION (CrashRecoversExactLastDurableHead)` + `after Recover`) |
| **Mutant 3i** | Skip ONLY the `TrieLayerCache` wipe (`reorg_overlay_active`, `reorg_pivot`, `layer_order`, `layer_len`, `validated_live`) inside the overlay branch of `DeepReorgAbortOnFlushError` while still clearing `FlatStateCache` (exact `crates/storage/store.rs:11652` + `fork_choice.rs:1057-1060` defect!) | Rust TLA+ BFS (`INVARIANT VIOLATION (HeadAlwaysReadable)` + `after Recover`) |
| **Mutant 3j** | Omit deleting stale `canonical` entries above `rec_head` in `Recover` (exact `crates/storage/store.rs:12294-12348` + `fork_choice.rs:18-24, 171, 286-309, 429-459` defect `P0.C7`!) | Rust TLA+ BFS (`INVARIANT VIOLATION (HeadNeverAdvancesPastUnverifiedBlock)` + `after ForkchoiceUpdate(3)`) |
| **Mutant 3k** | Unconditionally wipe `reorg_overlay_active = false, reorg_pivot = 0` inside `DeepReorgAbort` (exact `crates/storage/layering.rs:2244-2258` + `fork_choice.rs:809-822` + `store.rs:11644-11661` defect `P0.C8`!) | Rust TLA+ BFS (`INVARIANT VIOLATION (HeadAlwaysReadable)` + `after DeepReorgAbort`) |
| **Mutant 3l** | Delete `DEEP_REORG_MARKER_KEY` (`reorg_marker_active`/`marker_pivot`/`marker_old_tip`) in `ReconcileReorgMarker` ONLY when `reorg_overlay_active` is true (exact `crates/storage/store.rs:15771-15777, 15934-15935, 16444-16450` + `reorg_marker.rs:144-150` defect `P0.C9`!) | Rust TLA+ BFS (`INVARIANT VIOLATION (CrashRecoversExactLastDurableHead)` + `after Recover`) |
| **Mutant 3m** | Omit pinning `flushed_upto >= Height[reorg_pivot]` when writing `DEEP_REORG_MARKER_KEY` in `DeepReorgComplete` (exact `crates/storage/store.rs:5250-5261, 12337` defect `P0.C10`!) | Rust TLA+ BFS (`INVARIANT VIOLATION (HeadAlwaysReadable)` + `after Recover`) |
| **Mutant 4** | Flip 1 bit of storage slot values in `apply_slots` inside production `crates/blockchain/flat_state_cache.rs` (bypasses Block N's trie `validate_state_root` and corrupts Block N+1 execution!) | `prague_optimized_pipeline_matches_naive_serial_across_block_n_and_n_plus_1` FAILED (`optimized add_block_pipeline N+1 failed` + `World State Root does not match`) |
| **Mutant 5** | Compare only the low 4 bytes of each EIP-6110 deposit offset/size word in `crates/common/types/requests.rs::Deposit::from_abi_byte_array` (the 28 high bytes of each 32-byte word go unchecked) | `types::requests::tests::deposit_event_with_any_bit_flipped_in_an_offset_or_size_word_is_rejected` FAILED (`field 0: offset word with bit 0 flipped` + `crates/common/types/requests.rs`) |

## Running

```bash
REQUIRE_TLC=1 bash soundness/planted/check_planted.sh
# or:
REQUIRE_TLC=1 make -C soundness planted
```
