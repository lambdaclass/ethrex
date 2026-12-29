# RocksDB Removal Plan — `ChainHistoryStore` Decoupling & Pure-Rust Roadmap

EthrexDB v6 already serves **100% of live Ethereum world state** (accounts, storage slots, inline Merkle trie, 255-block unsealed rollback ring, `.lidx` 1-hop leaf directory, `.sflt` storage slot filter) and, when `CodeSlab` (`ethrexdb.code`) is active, contract bytecode. The remaining role of RocksDB inside `EthrexDbHybridBackend` is an archival sidecar for cold chain history, mutable consensus/sync/pending-block metadata, and bytecode storage when `CodeSlab` is not enabled (or on legacy fallback misses).

This document records the complete surface audit of that sidecar and the staged, zero-regression path to removing RocksDB completely.

---

## Stage 1 (Landed) — `ChainHistoryStore` Zero-Overhead Trait Boundary

`crates/storage/backend/chain_history.rs` introduces the internal `ChainHistoryStore` trait and parameterizes `EthrexDbHybridBackend` via **static dispatch**:

```rust
pub struct EthrexDbHybridBackend<H: ChainHistoryStore = RocksDbChainHistory> {
    history: Arc<H>,
    // ... EthrexDB v6 state store, CodeSlab, publication fence, auto-.lidx/.sflt ...
}
```

### Design Invariants
- **Zero hot-path overhead:** `H` is monomorphized statically — zero trait-object vtable indirection and zero extra boxing on the `newPayload` hot path.
- **Exclusive datadir ownership enforced at construction:** `EthrexDbHybridBackend::<H>::open_with_history(path, block_cache_size)` opens `H` via `ChainHistoryStore::open_archival_sidecar(path, history_cold_cache)` before running pivot crash recovery or staging cleanup.
- **Default RocksDB sidecar layout preserved:** `RocksDbChainHistory = RocksDBBackend` remains the default type parameter, so existing callsites (`EthrexDbHybridBackend::open(...)`) retain the RocksDB sidecar on-disk layout and default `CodeSlab = false` behavior, while the shared generic `EthrexDbHybridBackend<H>` constructor adds `CodeSlab` durability-floor metadata (`ethrexdb_code_slab_floor_v1`), startup floor synchronization, and descriptor/identity validation when `CodeSlab` is active.
- **Zero new `unsafe`, zero new env vars:** `crates/storage/backend/chain_history.rs` carries `#![forbid(unsafe_code)]`.
- **Proven non-RocksDB hybrid routing:** unit tests exercise `EthrexDbHybridBackend` with an injected pure-Rust in-memory `ChainHistoryStore` (live v6 commits, `CodeSlab`, canonical history reads/writes, reorg rollback, fail-closed `sync_wal`-before-`checkpoint_through` ordering proof, `flush_for_shutdown`, and EthrexDB reopen against retained in-memory history with zero RocksDB files created). Persistent pure-Rust sidecar reopen and lock-contention testing arrive with Stage 2's on-disk implementation.

### `ChainHistoryStore` Surface (`StorageBackend` + 8 Portable Hooks + 3 Unix Descriptor-Pinning Hooks)

`ChainHistoryStore` inherits `StorageBackend` (including `sync_wal()`, snapshots, write batches, flushes, and checkpoints) and adds 8 portable sidecar-specific hooks plus 3 Unix-only descriptor-pinning hooks (`pinned_datadir_fd`, `create_staged_checkpoint`, `rebind_checkpoint_metadata_pinned`) required for exclusive datadir ownership, Two-DB crash-recovery reconciliation, missing-half detection, default `CodeSlab` activation, and descriptor-pinned self-contained checkpointing:

| Hook | Purpose | Stage 2b Pure-Rust Implementation (`EthrexDbChainHistory`) |
| --- | --- | --- |
| `open_archival_sidecar(dir, block_cache_size)` | Opens the sidecar bound exclusively to `dir` (holding an exclusive process lock before pivot recovery or staging cleanup runs). | Acquires directory-inode `flock` + RocksDB-compatible `<datadir>/LOCK` via `acquire_rocksdb_native_lock_guard` (`O_NOFOLLOW` + `fstat` + `fcntl(F_SETLK)` + Linux `flock` + shared process-wide datadir and `LOCK` inode registry with `RocksDBBackend`, zero `unsafe`). Symlinked datadir root aliases resolve to the canonical datadir inode and share mutual exclusion, while symlinked/non-regular internal storage entries (`LOCK`, `chain_history/`, segments, WALs, manifests) and mixed RocksDB datadirs (`CURRENT` / `MANIFEST-*`) or missing-history existing `ethrexdb.dat` datadirs fail closed. Verifies `format.id` + `manifest.bin` + `durable.bin` (including exact frame boundary, `durable_seq`, and `WAL_OP_SYNC_BARRIER`) + segment extents/inodes, and replays `wal-*.log` with strict sequence continuity. |
| `sync_wal(&self)` *(inherited from `StorageBackend`)* | Fsyncs sidecar durability log **before** EthrexDB advances its durable base or deletes `ethrexdb.pivot_manifest` / `ethrexdb.dat.prev` recovery files. | Verifies lock/directory attachment and exact active segment/WAL extents, fsyncs all dirty `seg-*.dat` cold segments and directory metadata strictly before appending a `WAL_OP_SYNC_BARRIER` frame, fsyncs `wal-*.log`, and atomically publishes `durable.bin` while holding the temporary file descriptor open across `renameat`. |
| `drop_obsolete_cfs(&self, dir)` | Drops legacy pre-v2 `receipts` CF on RocksDB startup. | Default no-op. |
| `has_legacy_state_trie(&self)` | Refuses fresh hybrid open over an unmigrated legacy RocksDB state datadir (`ACCOUNT_TRIE_NODES` empty root key present while `ethrexdb.dat` is absent). | Returns `Ok(false)` (pure-Rust datadirs never store legacy state trie nodes). |
| `has_existing_chain_history(&self)` | Refuses fresh genesis `ethrexdb.dat` creation alongside existing populated chain history when `ethrexdb.dat` is missing. | Returns `Ok(true)` if any persistent table is non-empty. |
| `default_code_slab_enabled()` | Whether genuinely fresh datadirs enable `CodeSlab` (`ethrexdb.code`) when `ETHREXDB_CODE_SLAB` is unset. | Returns `true` on `EthrexDbChainHistory` (`false` default preserved on `RocksDbChainHistory`; gated on `!existed` so existing disabled datadirs never silently switch mode). |
| `requires_fresh_checkpoint_dir()` | Whether `EthrexDbHybridBackend::create_checkpoint` stages the full checkpoint privately and atomically renames into a fresh/empty non-aliased destination root. | Returns `true` on `EthrexDbChainHistory` (`false` default preserved on `RocksDbChainHistory`). |
| `rebind_checkpoint_metadata(ckpt_dir, table, key, value)` | Reopens an existing checkpoint and durably rebinds metadata (e.g., `MISC_VALUES/ethrexdb_code_slab_path_v1` to `@checkpoint/code.slab`). | Existing-only descriptor-pinned update of `chain_history/` (`manifest.bin` + `durable.bin` + rotated empty WAL); fails closed if `chain_history/` does not exist. |
| `read_metadata_value_readonly(datadir, table, key)` | Best-effort pre-open read-only probe of persisted external `CodeSlab` path during datadir inspection/cleanup (used via `configured_external_code_slab_paths_for::<H>`). | Lock-free, strictly read-only recovery of `chain_history/` with manifest-fingerprint validation and bounded retry (up to 3 attempts) under concurrent rotation; `Ok(None)` if `chain_history/` is absent. |
| `pinned_datadir_fd(&self)` *(Unix-only)* | Exposes the kernel-pinned datadir descriptor held by the sidecar's exclusive writer lock guard so `EthrexDbHybridBackend` binds pivot recovery, staging cleanup, `ethrexdb.dat`, and managed `ethrexdb.code` operations to the exact locked directory inode. | Returns `Some(self.inner._lock_guard.datadir_fd())` (also implemented on `RocksDbChainHistory`). |
| `create_staged_checkpoint(&self, session, inner_name)` *(Unix-only)* | Creates the sidecar checkpoint directly inside the caller's private staging session and returns an opaque `StagedHistoryCheckpoint` capability holding an exclusive directory `flock` until publication. | Creates empty verified `ckpt/` and `ckpt/chain_history/` subdirectories via `PrivateStagingDir` (registering them for rollback cleanup immediately before population), acquires an exclusive directory `flock` on `ckpt/`, populates & verifies all files strictly via pinned descriptors, and returns the locked opaque handle. |
| `rebind_checkpoint_metadata_pinned(staged, ckpt_dir, table, key, value)` *(Unix-only)* | Rebinds checkpoint metadata directly through `staged`'s exclusively locked pinned descriptors without reopening an unverified staging pathname. | Operates directly on `staged.nested_subdir`'s pinned `chain_history/` descriptor with existing-only semantics while `staged.ckpt_fd` holds exclusive `flock` ownership through publication. |

---

## Complete Storage Table Surface Inventory (22 Active + 1 Legacy)

Every table in `crates/storage/api/tables.rs` (`TABLES`, 22 active tables) is partitioned cleanly and verified without overlap by `chain_history_table_partition_accounts_for_every_storage_table_without_overlap`:

### Native EthrexDB v6 Live State (`ETHREXDB_STATE_TABLES` — 4 tables, 0 live sidecar traffic)

| Table | Live Owner | Sidecar Touchpoints |
| --- | --- | --- |
| `account_flatkeyvalue` | EthrexDB v6 (`ethrexdb.dat`) | None (100% intercepted by EthrexDB). |
| `storage_flatkeyvalue` | EthrexDB v6 (`ethrexdb.dat`) | None (100% intercepted by EthrexDB). |
| `account_trie_nodes` | EthrexDB v6 inline Merkle | Startup guard only (`has_legacy_state_trie()` when `ethrexdb.dat` is absent). |
| `storage_trie_nodes` | EthrexDB v6 inline Merkle | None (100% intercepted by EthrexDB). |

### Bytecode (`CODE_TABLES_WITH_LEGACY_FALLBACK` — 2 tables)

| Table | Live Owner | Sidecar Touchpoints |
| --- | --- | --- |
| `account_codes` | EthrexDB `CodeSlab` (`ethrexdb.code`) when enabled (`ETHREXDB_CODE_SLAB=1`, existing slab, or fresh `EthrexDbPureRustBackend` datadir via `default_code_slab_enabled()`) | Primary bytecode store on fresh RocksDB hybrid datadirs when `ETHREXDB_CODE_SLAB` is unset/`0` and no slab exists (or when explicitly disabled); fallback read on `CodeSlab` miss for upgraded datadirs. |
| `account_code_metadata` | Synthesized from `CodeSlab` across backend pinned reads AND read/snapshot views (`get`, `get_pinned_with`, `multi_get`, `multi_get_pinned_with`, content-addressed symmetrically with `ACCOUNT_CODES`); write batches elide sidecar puts and empty sidecar commits for `CodeSlab`-owned codes; no-cache lookups short-circuit `CodeSlab`-owned hashes via `slab.contains` | Fallback read, no-cache integrity check, and legacy backfill write only for pre-`CodeSlab` codes absent from `CodeSlab` (and separate metadata-before-code batches if written before code insertion) (Stage 2a landed). |

### Category 1 — Cold Chain History (`CHAIN_HISTORY_TABLES` — 8 tables)

Targeted for **pure-Rust flat static files + per-table index/merge/pruning handlers** in Stage 2:

| Table | Physical Key → Value Contract | Access / Mutation Pattern |
| --- | --- | --- |
| `headers` | `RLP(block_hash) → RLP(BlockHeader)` | Write once per block, deletable during block/range pruning (`store.rs`); point reads for RPC, sync, validation. |
| `bodies` | `RLP(block_hash) → RLP(BlockBody)` | Write once per block, deletable during block/range pruning (`store.rs`); sequential / point reads for RPC & P2P serving. |
| `receipts_v2` | `block_hash[32] \|\| tx_index_be[8] → Receipt::encode_storage()` | One receipt per key (`encode_storage`/`decode_storage`, preserving EIP-8141 frame-receipt metadata, including deferred `flush_block_data` fixed in #7999); prefix-iterated per block hash for RPC & receipt/log serving. |
| `canonical_block_hashes` | `block_number (u64 LE) → RLP(block_hash)` | Append-mostly, overwritten on reorg, and deleted on rewinds/pruning (`store.rs`); read on startup reconciliation & RPC. |
| `block_numbers` | `RLP(block_hash) → u64 LE` | Write once per block, deletable during block/range pruning (`store.rs`); reverse lookup for RPC. |
| `transaction_locations` | `tx_hash → RLP(Vec<(block_number, block_hash, tx_index)>)` | Associative merge operator appending locations across forks/reorgs, deduplicated and filtered canonically on read. |
| `block_access_lists` | `block_hash → RLP(BlockAccessList)` | Write once per block (EIP-7928 / Amsterdam); optional RPC/validation reads. |
| `execution_witnesses` | `block_number_be[8] \|\| block_hash[32] → JSON(RpcExecutionWitness)` | Ordered by big-endian block number for retention pruning and RPC witness queries. |

### Category 2 — Mutable Consensus, Sync, Pending-Block & Operational Metadata (`SIDECAR_METADATA_TABLES` — 7 tables)

Targeted for a **pure-Rust transactional key-value/auxiliary store** (with durable `sync_wal` barrier) in Stage 2:

| Table (`api::tables` physical name) | Contents & Access Pattern |
| --- | --- |
| `chain_data` | `ChainDataIndex` keys (`ChainConfig` JSON, `EarliestBlockNumber`, `LatestBlockNumber`, `FinalizedBlockNumber`, `SafeBlockNumber`, `PendingBlockNumber`, `TxIndexFloor`, `HistoryBoundsReconciled`). Updated every block / FCU. |
| `misc_values` | Operational & recovery keys including `bodies_flushed_upto`, `ethrexdb_code_slab_path_v1`, per-block stash markers, deep-reorg recovery markers, and execution-witness bookkeeping (not size-bounded to 1 KB). |
| `snap_state` | Active key `HeaderDownloadCheckpoint` (`SnapStateIndex` declares healing/rebuild variants that are currently unused; Snap recovery marker lives in `misc_values`). |
| `fullsync_headers` | Downloaded headers queue populated via batch inserts, point-read during full sync, and cleared wholesale on completion. |
| `pending_blocks` | Full RLP-encoded pending blocks (including blocks awaiting missing parents) for Engine API / fork choice. |
| `invalid_ancestors` (`INVALID_CHAINS`) | Cached invalid ancestor block hashes for Engine API validation (no enforced entry cap). |
| `bad_blocks` | Recently rejected bad blocks retained for diagnostics. |

### Category 3 — Legacy State Journal (`LEGACY_JOURNAL_TABLES` — 1 active + 1 obsolete)

| Table | Status on EthrexDB v6 |
| --- | --- |
| `state_history` | **Gated off on `is_inline_merkle_v2()` (Stage 2a landed):** per-block journal writes, finality advancement pruning (`store.rs`), Snap recovery invalidation (`store.rs`), journal readers (`highest/lowest_state_history_block_number`, `get_state_history_block_hash`), `refresh_journal_length_metric` (`fork_choice.rs`), and integrity checks (`Store::check_integrity` and `integrity::check_view` via `StorageReadView::is_inline_merkle_v2()`, with unexpected legacy `DeepReorgMarker`s failing closed without reading `STATE_HISTORY`) are all skipped on v2. EthrexDB v6 uses its own in-memory 255-block unsealed rollback ring. |
| `receipts` *(legacy, not in `TABLES`)* | Pre-v2 per-tx receipt CF; dropped on startup by `RocksDBBackend::drop_obsolete_cfs`. |

---

## Flagged Dead / Redundant Sidecar Paths (Audit Findings — Stages 2a & 2b Progress)

The Phase 1 audit identified five non-blocking cleanup opportunities. Items **#1**, **#3**, **#4**, **#5**, and the fresh-datadir opt-in half of **#2** are landed across **Stage 2a** (#8010) and **Stage 2b** (`EthrexDbChainHistory`); skipping the legacy `CodeSlab`-miss fallback probe on pure-Rust datadirs remains for Stage 3:

1. **[LANDED — Stage 2a] Symmetric `ACCOUNT_CODE_METADATA` handling when `CodeSlab` is active:**
   `EthrexDbHybridBackend::get_pinned_with` and `EthrexDbHybridReadView::{get, get_pinned_with, multi_get, multi_get_pinned_with}` all synthesize `ACCOUNT_CODE_METADATA` directly from `CodeSlab` (matching `ACCOUNT_CODES` content-addressed visibility) with legacy sidecar fallback on miss; `get_pinned_no_cache_with` short-circuits `CodeSlab`-owned hashes via `slab.contains` (zero cache pollution, zero sidecar read, preventing shadowed corrupt legacy metadata from blocking post-repair `verify_account_code_integrity`). `EthrexDbHybridWriteBatch::{put, put_batch}` skips sidecar `ACCOUNT_CODE_METADATA` writes (and empty sidecar commits) for `CodeSlab`-owned bytecodes in same-batch (either ordering) and code-first separate batches while preserving legacy RocksDB metadata backfill and `delete`/`delete_range` semantics for pre-`CodeSlab` bytecodes absent from `CodeSlab`.
2. **[PARTIAL — Stage 2b default opt-in landed; miss-probe skip in Stage 3] Default `CodeSlab` opt-in for fresh pure-Rust datadirs:**
   `ChainHistoryStore::default_code_slab_enabled()` returns `true` for `EthrexDbChainHistory` on genuinely fresh datadirs (`!existed && !explicit_disable_code_slab`, preserving `false` for `RocksDbChainHistory` and preserving disabled mode on reopen of existing explicitly disabled datadirs), activating native `ethrexdb.code` automatically without requiring `ETHREXDB_CODE_SLAB=1`. The fallback sidecar miss probe for upgraded datadirs remains intact until Stage 3 removes legacy sidecar code tables.
3. **[LANDED — Stage 2a] Skip redundant `STATE_HISTORY` sidecar queries/pruning on `is_inline_merkle_v2()`:**
   Finality advancement (`store.rs`), Snap recovery invalidation (`store.rs`), journal readers (`highest_state_history_block_number`, `lowest_state_history_block_number`, `get_state_history_block_hash`), `refresh_journal_length_metric` (`fork_choice.rs`, also eliminating an unnecessary `spawn_blocking` per FCU), and integrity checks (`Store::check_integrity` and `integrity::check_view` via `StorageReadView::is_inline_merkle_v2()`, with unexpected legacy `DeepReorgMarker`s failing closed without reading `STATE_HISTORY`) are all gated cleanly on `!is_inline_merkle_v2()` — preserving exact empty-table / no-op semantics on EthrexDB v6 with zero normal sidecar traffic and zero behavior change on RocksDB or non-v2 backends.
4. **[LANDED — Stage 2b] Eliminate unused state & journal column families in pure-Rust sidecar:**
   `EthrexDbChainHistory` provides 17 persistent table slots — the 15 core active tables (8 `CHAIN_HISTORY_TABLES` + 7 `SIDECAR_METADATA_TABLES`) plus the 2 `CODE_TABLES_WITH_LEGACY_FALLBACK` slots (`account_codes` and `account_code_metadata`, used when `CodeSlab` is disabled, on pre-`CodeSlab` fallback reads, or when `ACCOUNT_CODE_METADATA` is written before its corresponding `ACCOUNT_CODES` entry) — and treats the 4 `ETHREXDB_STATE_TABLES` and `STATE_HISTORY` as clean empty-table no-ops (`has_legacy_state_trie() -> Ok(false)`).
5. **[LANDED — Stage 2b] Clean no-op compaction & stats hooks:**
   `EthrexDbChainHistory` inherits the default `StorageBackend` no-op `compact_all_cfs()` and `db_stats() -> None`, with automatic WAL-to-`manifest.bin` compaction on `flush()`, `create_checkpoint()`, and 32 MiB WAL threshold.

---

## Staged Removal Roadmap

- **Stage 1 (Landed — #7998):** Extract `ChainHistoryStore` trait (`#![forbid(unsafe_code)]`) with exclusive datadir ownership (`open_archival_sidecar`), parameterize `EthrexDbHybridBackend<H: ChainHistoryStore = RocksDbChainHistory>` via zero-overhead static dispatch, verify 100% table partition coverage, and prove non-RocksDB hybrid routing & fail-closed `sync_wal` barrier ordering in unit tests.
- **Stage 2a (Landed — #8010):** Eliminate redundant RocksDB sidecar traffic for `ACCOUNT_CODE_METADATA` (symmetric `CodeSlab` reads + write-batch elision with legacy fallback) and `STATE_HISTORY` (all finality/Snap/reader/integrity/metrics touchpoints gated on `!is_inline_merkle_v2()`), narrowing the active Stage 2b pure-Rust `EthrexDbChainHistory` surface to the 8 `CHAIN_HISTORY_TABLES` + 7 `SIDECAR_METADATA_TABLES`.
- **Stage 2b (Landed — #8033):** Implement opt-in pure-Rust on-disk `EthrexDbChainHistory` (`crates/storage/backend/pure_rust_history.rs`, `#![forbid(unsafe_code)]`, zero new external crates, zero new `unsafe`, zero new production env vars) and export `EthrexDbPureRustBackend = EthrexDbHybridBackend<EthrexDbChainHistory>` (runtime sidecar independence — zero RocksDB files created or C++ sidecar calls executed — while the Cargo `ethrexdb` feature still enables `rocksdb` until Stage 3 decouples the build dependency and switches the default `EthrexDbHybridBackend<RocksDbChainHistory>`):
  - Append-only CRC32C-checksummed cold segments (`seg-NNNNNN.dat`, rotated at 256 MiB) with 20-byte `ValueLoc` pointers (binding `seg_id`, `offset`, `len`, and expected `crc32c`), a strictly byte-bounded LRU value cache (`<= 32 MiB`), bounded segment FD LRU (`<= 64` FDs), and snapshot-safe reclamation of unreferenced sealed segments on compaction.
  - Crash-safe atomic `WAL1` commit frames (`wal-NNNNNN.log`) with strict `seq == expected_seq` continuity, segment+dir-before-WAL `sync_wal()` with `WAL_OP_SYNC_BARRIER` framing and atomic `durable.bin` boundary tracking, streamed atomic `manifest.bin` compaction (preparing & fsyncing the next empty WAL before descriptor-verified manifest publication), `format.id` initialization guard, clean truncation of incomplete/partial uncommitted trailing WAL frames past `durable.bin` (plus torn active-segment tail reclamation), fail-closed rejection on corruption within the durable prefix or full-length CRC-corrupt WAL frames anywhere in the log, missing manifests/WALs/referenced segments, sequence gaps, hard-linked mutable files, or live segment substitution (with identical-length offline sealed-segment content substitution caught on read via per-record CRC32C verification).
  - Shared process-wide datadir & `LOCK` inode registry + RocksDB-compatible `<datadir>/LOCK` via `acquire_rocksdb_native_lock_guard` (same-process and cross-process mutual exclusion + mixed-datadir refusal across `CURRENT`/`MANIFEST-*` and `chain_history/`), MVCC `Arc<BTreeMap>` snapshots retaining datadir ownership, associative `TRANSACTION_LOCATIONS` merge across forks/reorgs, `RECEIPTS_V2` prefix iteration, `EXECUTION_WITNESSES` 40-byte composite range pruning, staging-based atomic checkpoints + metadata rebinding (enforcing fresh/empty destination roots), and lock-free read-only metadata probing with bounded retry under concurrent rotation.
  - *Memory-model & capacity scope note:* Cold payloads (`> 64 B`) stay out of the in-memory table index and live on disk in `seg-*.dat` (transiently read into heap buffers on lookup and cached in a strictly byte-bounded `<= 32 MiB` LRU), while Stage 2b keeps per-table key-to-`ValueLoc` indexes in memory (`Arc<BTreeMap>`) and enforces an identical **512 MiB** write/read safety cap on individual WAL and `manifest.bin` files (and 64 MiB per record value); disk-backed/partitioned persistent indexes removing both the RAM index footprint and the 512 MiB manifest ceiling for billion-key full-archival history are tracked for Stage 3 prior to switching the production default.
- **Stage 2c (Landed — #8050):** Wire opt-in pure-Rust zero-RocksDB selection end-to-end through `Store` (`EngineType::EthrexDbPureRust`), CLI (`--storage-backend ethrexdb-pure`), `ethrex.toml` (`[storage] backend = "ethrexdb-pure"`), `labs_self_heal` datadir detection & wipe safety, offline commands (`import`, `import-bench`, `export`, `removedb`), and strictly read-only `ethrex doctor` (`chain_history/` manifest/WAL/segment/durable inspection without expecting RocksDB `CURRENT`), with zero new env vars, zero new `unsafe`, default `ethrexdb` hybrid backend untouched, `snap/1` pinning (explicit `--snap-version 2` rejected while `snap/2` still stages in RocksDB), and a real-binary E2E subprocess test proving `import`, live JSON-RPC serving, clean `SIGTERM` + abrupt `SIGKILL` recovery, `ethrex doctor`, and `ethrex export` create **zero** RocksDB files on disk.
- **Stage 3a (Landed — Disk-Backed Immutable SST Index):** Replace the unbounded in-memory `BTreeMap` table index and 512 MiB `manifest.bin` ceiling in `EthrexDbChainHistory` (`crates/storage/backend/pure_rust_index.rs` + `pure_rust_history.rs`, `#![forbid(unsafe_code)]`, zero new external crates, zero new `unsafe`, zero new production env vars):
  - **2-tier `TableIndex` (`mem` + `range_deletes` + immutable `idx-NNNNNN.sst`):** When a table's memtable reaches `4,096` entries (or during `flush()`/compaction), entries flush to immutable, CRC32C-checksummed, 16 KiB block-indexed `idx-NNNNNN.sst` files equipped with per-SST Bloom filters (`10 bits/key`, `k = 7` in version 1), sparse block indexes, and an 80-byte `EDBI` footer.
  - **Bounded memory & tiny `manifest.bin` v3:** `manifest.bin` v3 persists only small unflushed deltas, active `range_deletes`, and compact `SstMeta` descriptors (`min_key`, `max_key`, `file_len`, `footer_crc32c`, `seg_extents`), keeping `manifest.bin` in the low kilobytes even at archival scale while remaining 100% backward-compatible with `manifest.bin` v2 datadirs. Reads use a bounded `SstReaderPool` (`<= 64` open SST FDs, `<= 16 MiB` decoded block LRU) and streaming k-way `SstMergeIter` (with O(1)-block `table_last_live_key` and tombstone-stripping L0 -> 64 MiB non-overlapping base SST compaction).
  - **Crash safety, MVCC, checkpoints & `ethrex doctor`:** All newly written `idx-*.sst` files are fsynced and directory-fsynced strictly before `manifest.bin` publication (and unlinked on pre-publish error); obsolete compacted SSTs and sealed segments are reclaimed only when `active_snapshots == 0`; checkpoints hard-link/copy and descriptor-verify every required SST alongside segments; and strictly read-only `ethrex doctor` (`inspect_pure_rust_history_readonly`) verifies every SST footer, Bloom filter, sparse index, and data block CRC32C and reports `ssts=N [size]`.
- **Stage 3a follow-up (Tiered Runs & Unbounded Publications):**
  - `manifest.bin` v4 groups the SSTs of a table into sorted runs with levels. Four runs of a level merge into one of the next, in steps of about 65,536 rows, and the manifest records how far each merge got. A row is rewritten once per level. What a commit merges follows from the rows flushed, the number of levels and the merges that are behind, not from the size of the table. v2 and v3 manifests open and are upgraded by the next flush. New SST files have version 2, whose Bloom filters use 16 bits per key and independent hashes, because a lookup now asks every run. Version 1 files stay readable until a merge replaces them. Binaries that only know v3 refuse a v4 directory.
  - `manifest.bin` v5 is v4 with header archives, and only written when there is one (`crates/storage/backend/header_archive`). An archive holds the canonical headers of consecutive blocks, their hashes and their numbers in one immutable `idx-NNNNNN.sst` file, which is the oldest run of `HEADERS`, `BLOCK_NUMBERS` and `CANONICAL_BLOCK_HASHES`. Newer rows and deletions hide what it holds. A header read from it is compared with its hash. On Mainnet it takes 0.43 KB per block, where the three tables took 0.74 KB. `ethrex repack-db` makes one of all blocks but the last 1,024. Binaries that only know v4 refuse a v5 directory.
  - Header batches and canonical publications of any size go in batches of up to 100,000 rows. Canonical rows above the head are written first under the `canonical_staging_v1` marker in `misc_values`, and a last batch moves the head and deletes the marker. Startup deletes rows left by an interrupted publication before anything reads the chain. A cold snap sync stages the rows along with the headers it downloads, and its publication reuses them if they are part of the published chain. Canonical reads stop at the head meanwhile.
- **Stage 3b (Burn-In, Cutover & Remove RocksDB Dependency):**
  1. Run the `soundness/backend_equiv` (`SIGKILL` crash-recovery, differential equivalence) suite and 48-hour live mainnet Snap Sync + `SIGMA`/`UTILITY` burn-in against `ethrexdb-pure`.
  2. Switch `EthrexDbHybridBackend` default `H` to `EthrexDbChainHistory`, decouple the `ethrexdb` Cargo feature from `rocksdb`, deprecate standalone `rocksdb` backend, and remove the C++ `rocksdb` / `librocksdb-sys` dependency tree.
