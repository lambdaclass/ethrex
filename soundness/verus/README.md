# `soundness/verus/` — Verus Linear-Type SMT Systems Proofs (Milestone 2)

Planned Verus verification crate targeting crash-safety and resource-coherence invariants on ethrex's live storage & concurrency primitives (`../../crates/storage/` and `../../crates/blockchain/`):

- `Store` / `BlockDataBuffer` / `PendingTrieRoots` staging, rollback, and gated-snapshot coherence (`crates/storage/store.rs`)
- Deep-reorg overlay, durable marker, and `anchor_to_durable_head` crash linearizability (`crates/storage/store.rs`, `crates/blockchain/fork_choice.rs`)
- `FlatStateCache` seqlock epoch, wipe-generation, and SIEVE slab/table bounds (`crates/blockchain/flat_state_cache.rs`)
- Storage binary key/value codecs and future custom storage-engine structures (WAL/superblock/page codecs if introduced)

Verus proofs live outside the root Cargo workspace so zero SMT annotations or proof dependencies enter production builds.
