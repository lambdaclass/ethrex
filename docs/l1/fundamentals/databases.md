# Databases

Ethrex uses a versioning system to ensure we don't run on invalid data if we restart the node after a breaking change to the DB structure. This system consists of a `STORE_SCHEMA_VERSION` constant, defined in `crates/storage/lib.rs` that must be increased after any breaking change and that is checked every time we start the node.

EthrexDB datadirs have their own version, `ETHREXDB_STORE_SCHEMA_VERSION`, always higher than `STORE_SCHEMA_VERSION`:

| Backend | Schema version | Opened by |
| --- | --- | --- |
| RocksDB | 5 | v36.0.0 and later |
| EthrexDB v6 | 6 | v36.0.0 and later, built with `--features ethrexdb` |

An EthrexDB datadir also contains a RocksDB database, with the chain data but without the state. The higher version makes a binary that only knows RocksDB, such as v34.0.0, refuse the datadir instead of opening it without its state. A new EthrexDB datadir gets version 6 before its state file is created. One written by v35 has version 5, or 4 if a v35.0.0 release candidate wrote it, and changes to 6 once EthrexDB has opened it.

v36.0.0 raised both versions because it keeps receipts and bodies in new tables. Earlier releases do not know them and drop every table they do not know when they open a database, so they have to refuse it. The upgrade only changes the version: no data is rewritten and no resync is needed.

> **Not covered:** v35 accepts version 5 when it is told to use EthrexDB, because that is the version of its own EthrexDB datadirs. Do not run v35 with `--storage-backend ethrexdb` (or `ETHREX_STORAGE_BACKEND=ethrexdb`) on a RocksDB datadir of v36. The node and `ethrex import` refuse it, but `ethrex export` drops the new tables, and the receipts and bodies in them, before it fails.

The two versions are separate sequences: the same number means a different format in each backend. Version 5 is an EthrexDB datadir of v35, or a RocksDB one of v36. EthrexDB opens versions 4 to 6 and refuses any other. A RocksDB datadir with version 6 or higher comes from a later release, so v36 neither opens nor resets it.

## Schema version checks at startup

The version is stored in `metadata.json` inside the datadir and compared with the version of the selected backend before the database is opened:

- **Same version**: the node starts normally.
- **RocksDB database older than the binary**: the pending migrations run automatically, one version at a time, and `metadata.json` is updated after each step. Migrations are forward-only, and only go from RocksDB to RocksDB: they never convert a RocksDB datadir to EthrexDB, which needs a [new sync](../running/configuration.md#upgrading-from-v34).
- **Database newer than the binary**: the node refuses to start with an `Incompatible DB Version` error and leaves the database untouched. There is no downgrade path, but nothing needs to be erased: start an ethrex build that supports the database's schema version (the one that wrote it, or newer) and the node resumes where it left off. `ethrex removedb` is only needed if you intend to abandon the database and resync from scratch.
- **EthrexDB datadir older than the binary**: versions 4 and 5 open in place. An earlier one keeps its state in RocksDB and is refused when opened with the EthrexDB backend.
- **No version file next to an existing database**: the database predates versioning and cannot be migrated; a resync (`ethrex removedb`) is required.

The newer-database case is easy to reach when the same datadir is shared by binaries built from different branches (for example, an image built from `main` and one built from a devnet branch): the first newer binary that opens the datadir stamps its own version, and the older one then refuses to open it.

## Checking a database offline

`ethrex check-db` recomputes the state from what is stored and compares it with the chain, like geth's `snapshot verify-state` or reth's `db checksum`. It opens the database read-only: nothing is written, no column family is created or dropped, no migration runs, and a database of another schema version is refused. Run it on a stopped node or on a checkpoint copy of its datadir. On a running node it sees the database as of the moment it opened it, without the newest state the node keeps in memory, so it can report problems that are not there.

```sh
ethrex --network mainnet --datadir <DATADIR> check-db
```

It runs three checks against one snapshot and exits non-zero when any finds a problem, printing the first `--max-problems` with their path and hashes:

- **Chain**: judges the head the way startup does. The head is clamped to the flushed-blocks marker and walked down to a header on disk; from there every canonical number maps to a header that hashes to its key, with the right number, parent link and `block_numbers` entry. The state on disk must belong to a canonical block at or below that head (ethrex keeps the newest layers in memory, so this is normally a few blocks behind), whose descendants up to the head have bodies that decode, or to a journaled block above it whose headers chain back to the head (an interrupted full-sync batch, which startup adopts), or to the old chain's block named by a deep-reorg marker (a deep reorg interrupted before its reconciliation commit, which startup unwinds to the pivot with the journal; reported as a note when the marker checks out). Every state-history journal entry must decode and name a block of the height it is filed under. Gaps above the durable head, which startup discards, and safe or finalized blocks above it are printed as notes, not problems.
- **Trie**: walks the account trie from the state root and every storage trie, checking each stored node hashes to its parent's reference and reporting references to nodes that are not stored. Each code hash must resolve to stored bytecode, and every stored bytecode, referenced or not, must hash to its key and carry the JUMPDEST bitmap its bytes yield. Each trie leaf is also matched against its flat key-value entry, and keys that are not valid keys of their table are reported.
- **Flat**: rebuilds every storage root and the state root from the flat key-value tables alone and compares them.

Deleting an account, or clearing its storage, leaves its storage trie nodes and flat storage rows on disk, and removing a key leaves the nodes under the branch it collapses; reads never reach them, so the checker counts them in a note. A flat storage row under an account with a live storage trie that the trie does not hold is reported (`StaleFlatStorage`), because reads serve it.

`--accounts-only` skips storage, `--account-start`/`--account-end` restrict the trie walk to a range of hashed addresses, `--skip-trie`, `--skip-flat` and `--skip-chain` drop a check, and `--chain-from` starts the chain scan at a given block. The same checks are available to tests as `Store::check_integrity` (`ethrex_storage::integrity`). `TABLE_COVERAGE` in that module lists, for every table, whether it is checked and how, or why not.

Mainnet cost is estimated, not measured. The trie walk reads every state node once by point lookup and scans the trie-node, flat and bytecode tables alongside; the flat rebuild is one sequential scan of the flat tables. A 1M-account database (2.7M trie nodes) took 5.4 s cold with 6 workers, which scaled to mainnet's few billion trie nodes suggests a few hours on NVMe, bound by random reads. Memory stays bounded: one root-to-leaf path per worker, a cache of 256 Ki bytecode hashes and the kept problems. `--skip-trie` gives the faster flat-only check, and `--account-start`/`--account-end` split the walk across runs.

## Crash recovery and what is tested

Every write to the database is one atomic RocksDB batch: the block-data flush (headers, bodies, receipts, transaction lookups, codes and the flushed-blocks marker), the trie commit (trie nodes, flat key-value entries and state-history journal entries), the forkchoice update (canonical hashes, head, safe, finalized and journal pruning) and the flat key-value generator's chunks. On start, the node re-anchors the head to the highest block whose data is on disk, adopts an interrupted full-sync batch whose state is on disk, unwinds the state of a deep reorg interrupted before its reconciliation commit to the pivot, and replays the blocks between the state on disk and the head.

`cmd/ethrex/tests/storage_crash_matrix.rs` aborts the process right before or right after each of those writes, during live import, a deep reorg, a full-sync batch, flat key-value generation and the startup recovery itself, and checks that only the crashed write is on disk, that the offline checker finds the database consistent, that startup reaches the expected head with the expected state, safe and finalized blocks, receipts and transaction lookups, and that the node imports the next blocks. Crash points are defined in `ethrex_storage::failpoint` and compiled only into tests and the `testing` feature.

These are process crashes (a kill, an out-of-memory kill, an abort), not power loss. The node writes with RocksDB's default `sync = false` and `use_fsync = false`: a write that returned is in the operating system's page cache, which outlives the process but not the machine. After a power loss, RocksDB's point-in-time recovery drops the unsynced tail of the write-ahead log, so the database should come back as it was at some earlier write, but no test cuts power or drops page-cache writes to check that. Not covered either: genesis initialization, `add_blocks` without execution, snap-sync checkpoints and pivot publication, trie healing, and the L2 SQL store.
