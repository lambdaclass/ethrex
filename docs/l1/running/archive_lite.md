# `ethrex-archive-lite` — 1-TB Full Mainnet Archive Reverse State-Diff Engine

`ethrex-archive-lite` implements the reverse state-diff segment store and historical `LEVM` rewind engine backing Ethrex's **1-TB Full Mainnet Archive** architecture (`docs/research/next_frontier_products.md`, Idea #1).

Instead of duplicating historical MPT nodes or maintaining multi-TB RocksDB/MDBX history tables with massive LSM compaction overhead, `ethrex-archive-lite` pairs Ethrex's `148 GiB` **`EthrexDB v6`** live tip state with **append-only, CRC32C-checksummed compressed reverse state-diff segments**, per-segment sharded change indexes, and an atomic durable commit manifest.

---

## Architecture

### On-Disk Layout

Inside an archive directory (e.g. `<datadir>/archive-lite/`):

| File | Purpose | Integrity & Durability |
| :--- | :--- | :--- |
| `archive.lock` | Exclusive writer lockfile | Prevents concurrent multi-handle / multi-process writer corruption (canonicalized directory used consistently for locking and all I/O) |
| `manifest.almn` | Atomic durable commit boundary (`generation`, committed tip, active segment length, committed `codes.alcd` length) | Atomic `tmp -> fsync -> rename -> fsync(dir)`; CRC32C-verified; recovers uncommitted append tails and all interrupted rollback windows deterministically on reopen |
| `diff-00000000.alst`, `diff-00000001.alst`, ... | Rotated immutable reverse state-diff segments (Deflate / Snappy / Raw) | Castagnoli CRC32C on segment header, record header, compressed payload, and uncompressed payload; strict `ENDR` trailer; zip-bomb bounded decompression (`64 MiB` cap) + strict Deflate `StreamEnd` and trailing-byte rejection |
| `idx-00000000.alix`, `idx-00000001.alix`, ... | Per-segment sharded Deflate + delta-varint change indexes (`Address -> [blocks]`, `(Address, Slot) -> [blocks]`) | Strictly bounded (`64 MiB` compressed & uncompressed caps enforced symmetrically before allocation on decode and on encode), `O(1)` update cost per append w.r.t. chain length, atomic replacement, CRC32C-verified against segments |
| `codes.alcd` | Content-addressed immutable bytecode archive (`keccak256(code) == code_hash`) | Stream-verified on open (`O(1)` bytecode RAM via `(offset, len)` index + bounded 256-entry LRU cache); CRC32C per record + `keccak256` verification on both archive and live tip reads; preserves bytecode of `SELFDESTRUCT`ed / replaced contracts |

### `O(log changes)` Historical State Rewind

To serve `account_at(H, addr)` or `storage_at(H, addr, slot)` at any past block `H` in `[base_block, tip_block]`:

1. Under a single archive snapshot lock, validate `(live_tip_block, live_tip_hash)` and `generation` (fail closed on mismatch or concurrent reorg).
2. Binary-search (`partition_point`) the sorted change list for `(addr)` or `(addr, slot)` to find the **earliest block `B > H`** that mutated the key.
3. If **no** `B > H` exists (untouched since `H`): read directly from `EthrexDB v6` live tip state with zero segment I/O.
4. If `B > H` exists: seek directly to block `B`'s CRC32C-verified record (backed by a `(block_number, block_hash)`-keyed LRU cache) and return its exact pre-block state (`PrevAccountState::Absent | Present(AccountState)` including exact `storage_root`, or `PrevStorageValue(U256)`).
5. `HistoricalStateView::eth_call_at(H, &header_H, tx)` pins a single archive generation for the entire call, authenticates `header_H` against the canonical block hash, and executes local read-only `LEVM` calls on **post-Merge (`Paris+`) blocks** (state reads `account_at` / `storage_at` work for all archived blocks).

### Atomic Reorg Rollback

On a canonical chain reorg to `ancestor_block`:

- `ArchiveLiteStore::rollback_to(ancestor_block)` publishes the rolled-back `manifest.almn` **first** (atomic commit boundary), atomically replaces the target segment's `idx-XXXXXXXX.alix`, truncates the target segment (`set_len` + `sync_all`), and removes strictly newer segments & indexes.
- If a crash interrupts at any step (before index rewrite, before segment truncation, or mid-recovery), reopening deterministically reconciles against `manifest.almn` while still failing closed on any committed-prefix corruption.
- If a disk write or post-manifest cleanup encounters an I/O error on a live handle, the handle fails closed (`needs_recovery`) until reopened cleanly against `manifest.almn`, preventing offset drift on retry.
- `build_reverse_block_diff` cryptographically verifies `wiped_account_slots` against the exact pre-block `storage_root` (`compute_storage_root`), preventing incomplete or spoofed `SELFDESTRUCT` / `removed_storage` diffs.
- `codes.alcd` is content-addressed and immutable, so reorgs never drop still-referenced bytecodes.

---

## Library Usage

```rust
use std::sync::Arc;
use bytes::Bytes;
use ethrex_archive_lite::{
    ArchiveLiteConfig, ArchiveLiteStore, EthrexStoreTipReader, HistoricalStateView,
    build_reverse_block_diff,
};
use ethrex_common::types::{GenericTransaction, TxKind};

let archive = Arc::new(ArchiveLiteStore::open("./archive-lite", ArchiveLiteConfig::default())?);

// On each canonical block commit (pre_block_reader pinned to block_number - 1 / parent_hash):
let diff = build_reverse_block_diff(
    block_number,
    block_hash,
    parent_hash,
    &pre_block_reader,
    &account_updates,
    &wiped_account_slots,
)?;
archive.append_block(&diff)?;

// On historical query / post-Merge eth_call at any past block H:
let tip_reader = Arc::new(EthrexStoreTipReader::at_block(ethrex_store, tip_block)?);
let view = HistoricalStateView::new(Arc::clone(&archive), tip_reader, chain_config);
let historical_account = view.account_at(block_h, address)?;
let call_out = view.eth_call_at(
    block_h,
    &header_h,
    GenericTransaction {
        to: TxKind::Call(contract),
        input: Bytes::new(),
        ..Default::default()
    },
)?;
```

---

## Testing & Measured Benchmarks (`concrete-ci3`)

Run the full unit, E2E, crash-recovery, exclusive-lock, and 1-bit corruption test suite:

```bash
cargo test --locked -p ethrex-archive-lite -- --nocapture
```

Measured results on `concrete-ci3` (debug build, per-segment sharded indexes + Deflate, `Total Disk` includes `manifest.almn`):

| Workload | Mutations | Uncompressed | Compressed Segments | Sharded Indexes + Codes + Manifest | Total Disk | Compression Ratio | Bytes / Mutation | Rewind / Call Latency |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| 60-block real `EthrexDB v6` + `LEVM` E2E (reorg + `SELFDESTRUCT` + `codes.alcd` fallback + 4 segments) | 290 | 18,925 B | 16,435 B | 4,128 B | 20,563 B | 1.15× | 70.9 B | Point lookup `avg 14.5 µs` (`p99 72 µs`); historical `eth_call` `avg 244.5 µs` (`p99 469 µs`) |
| Synthetic 100-block benchmark (20 accounts + 30 slots/block across 10 contracts, 2 segments) | 5,000 | 215,560 B | 37,825 B | 2,278 B | 40,103 B | **5.70×** | **8.0 B** | Block-25 rewind: **`100 µs` LRU-cold** (empty app cache, OS page-cache warm: segment seek + CRC32C + Deflate) / **`4 µs` LRU-warm** (app LRU hit) |
