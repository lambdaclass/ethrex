# `soundness/planted/` — Planted-Bug Mutation Gate

"Tests that test the tests." Every soundness verification engine must prove it actively kills real regressions rather than passing vacuously.

`check_planted.sh` first runs **6 controls** (asserting exact executed test names, counts, and anchored TLC state counts) inside an isolated temporary workspace backed by a private `flock`-serialized target subdirectory (falling back to a unique per-run temp target directory if `flock` is unavailable — never modifying the git working tree, symlinking `.git`, or mutating an inherited caller `CARGO_TARGET_DIR` root), then injects **39 controlled regressions** in fresh isolated temporary copies and asserts that each mutant fails with the exact expected test name, failure count, and assertion-specific diagnostic:

| Check | Scope / Injected Bug | Expected Outcome & Diagnostic |
| :--- | :--- | :--- |
| **Controls 1–4** | Unmodified isolated workspace (`drift_guard` 2 named tests, Rust TLA+ full suite 7 named tests, `parallel_equiv` Prague 1 named test, and real TLC asserting 0 errors + anchored `^356156654 states generated, 52214775 distinct states found, 0 states left on queue\.$`) | Must PASS with exact named tests & anchored TLC counts |
| **Controls 5–6** | Unmodified isolated workspace (`drift_guard` discovery bounds + ordering locks, 2 named tests; `ethrex-p2p` discovery regressions, 16 named tests) | Must succeed with exact named tests |
| **Mutant 1a** | Swap `set_latest_valid_ancestor` / `add_bad_block` inside the `InvalidBlock` arm of `crates/networking/rpc/engine/payload.rs::classify_execution` | `protocol_ordering_anchors_new_payload_persistence_and_reorg` FAILED (`DRIFT DETECTED (ORDERING VIOLATION)` + `classify_execution`) |
| **Mutant 1b** | Wrap `self.pending_trie_roots.clear(last_state_root)` after the returned-job rollback in `if tracked { ... }` inside `crates/storage/store.rs::apply_updates_inner` (`!wait_for_flush`) | `protocol_ordering_anchors_new_payload_persistence_and_reorg` FAILED (`DRIFT DETECTED (MISSING/CONDITIONAL/DEFERRED ANCHOR)` + `apply_updates_inner`) |
| **Mutant 1c** | Wrap `b.rollback_staged(&returned_job.staged_entries)` in `if tracked { ... }` inside the `mutate_block_buffer` closure in `crates/storage/store.rs::apply_updates_inner` | `protocol_ordering_anchors_new_payload_persistence_and_reorg` FAILED (`DRIFT DETECTED (MISSING/CONDITIONAL/DEFERRED ANCHOR)` + `mutate_block_buffer`) |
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
| **Mutant D01** | Raise `MAX_DISCOVERY_PACKET_SIZE` in `crates/networking/p2p/discovery/mod.rs` | `discovery_protocol_bounds_lock` FAILED (`DRIFT DETECTED (DISCOVERY_SIZE_BOUND)` + `discovery/mod.rs::MAX_DISCOVERY_PACKET_SIZE`) |
| **Mutant D02** | Copy the datagram before taking its ingress permit in `DiscriminatingCodec::decode` | `discovery_protocol_ordering_lock` FAILED (`DRIFT DETECTED (ORDERING VIOLATION)` + `DISCOVERY_ADMISSION_ORDER`) |
| **Mutant D03** | Split the receive buffer instead of copying the datagram (`src.split().freeze()`) | `discovery::codec::tests::ingress_owns_tight_payload` FAILED (`INGRESS_STORAGE_ALIAS`) |
| **Mutant D04** | Drop the ingress permit before `route_packet(...).await` in `DiscoveryServer::handle_ingress_datagram` | `discovery::server::tests::ingress_holds_permit` FAILED (`INGRESS_PERMIT_LIFETIME`) |
| **Mutant D05** | Widen the IPv4 voting prefix from `/24` to `/32` | `discovery::ip_predictor::tests::ipv4_prefix_votes_once` FAILED (`IP_VOTE_V4_PREFIX`) |
| **Mutant D06** | Widen the IPv6 voting prefix from `/48` to `/64` | `discovery::ip_predictor::tests::ipv6_prefix_votes_once` FAILED (`IP_VOTE_V6_PREFIX`) |
| **Mutant D07** | Lower `IP_VOTE_THRESHOLD` from 10 to 3 | `discovery::ip_predictor::tests::three_votes_cannot_finalize` FAILED (`IP_VOTE_QUORUM`) |
| **Mutant D08** | Ignore the PING token when matching a PONG in `Contact::accept_pong` | `peer_table::tests::v4_pong_requires_hash` FAILED (`V4_PONG_HASH`) |
| **Mutant D09** | Ignore the PONG source socket in `Contact::accept_pong` | `peer_table::tests::v5_pong_requires_endpoint` FAILED (`V5_PONG_ENDPOINT`) |
| **Mutant D10** | Treat any record as the responder's own when distance 0 was requested | `discv5::server::tests::nodes_zero_requires_sender` FAILED (`NODES_ZERO_IDENTITY`) |
| **Mutant D11** | Drop the requested-distance membership check for NODES records | `discv5::server::tests::nodes_require_requested_distance` FAILED (`NODES_DISTANCE`) |
| **Mutant D12** | Stop capping the NODES packet budget at `MAX_NODES_RESPONSES` | `discv5::server::tests::nodes_packet_budget` FAILED (`NODES_PACKET_BUDGET`) |
| **Mutant D13** | Quadruple the NODES record budget | `discv5::server::tests::nodes_record_budget` FAILED (`NODES_RECORD_BUDGET`) |
| **Mutant D14** | Raise `MAX_NEIGHBORS_RESPONSES` from 2 to 3 | `discv4::server::tests::neighbors_packet_budget` FAILED (`V4_NEIGHBORS_BUDGET`) |
| **Mutant D15** | Ignore the request hash when accepting a discv4 ENRResponse | `peer_table::tests::enr_response_requires_request` FAILED (`V4_ENR_CORRELATION`) |
| **Mutant D16** | Drop the per-referrer pool quota in `PoolCounters::check` | `peer_table::tests::pool_limits_referrer` FAILED (`POOL_REFERRER_LIMIT`) |
| **Mutant D17** | Drop the per-network bucket quota in `KBucket::admits` | `peer_table::tests::bucket_limits_prefix` FAILED (`BUCKET_PREFIX_LIMIT`) |
| **Mutant D18** | Stop protecting endpoint-verified pool entries from eviction | `peer_table::tests::pool_preserves_verified_entries` FAILED (`POOL_VERIFIED_EVICTION`) |

Each discovery mutant changes exactly one production rule in a materialized copy inside its own temporary workspace (the script refuses a target that resolves outside it). D03–D18 run the `ethrex-p2p` unit tests and require `Compiling ethrex-p2p` in the mutant log; the shared `ethrex-p2p` build artifacts are invalidated between workspaces, so no mutant can reuse another's build. D01 and D02 are caught by the drift guard, which reads the mutated source: they require its structural diagnostic and the location it names instead. The script counts kills and fails unless all 36 Rust mutants (39 with TLC) are killed.

## Running

```bash
REQUIRE_TLC=1 bash soundness/planted/check_planted.sh
# or:
REQUIRE_TLC=1 make -C soundness planted
```
