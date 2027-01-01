# Databases

Ethrex uses a versioning system to ensure we don't run on invalid data if we restart the node after a breaking change to the DB structure. This system consists of a `STORE_SCHEMA_VERSION` constant, defined in `crates/storage/lib.rs` that must be increased after any breaking change and that is checked every time we start the node.

EthrexDB datadirs have their own version, `ETHREXDB_STORE_SCHEMA_VERSION`, now 6. It is higher than the 4 of RocksDB datadirs, so that a binary that only knows RocksDB, such as v34.0.0, refuses an EthrexDB datadir. Version 5 opens too, see below.

## Compact databases

Version 6 marks a compact database. It holds the same data as one of version 5 in less space: a Mainnet database takes about 125 GiB instead of about 168. Nothing is dropped.

- **State:** fuller pages, and stored Merkle hashes for 64 rows or more instead of 16 or 20. The other hashes are computed when they are needed.
- **Bytecode:** compressed.
- **Headers:** those older than the latest 1,024 blocks and finalized are in compact files (`chain_history/idx-*.sst`), with their numbers and hashes.

| Datadir | What happens |
| --- | --- |
| New, or synced again | It is compact from the start. |
| From an earlier release (version 5) | It opens as it is. A few minutes after the start the node moves the old headers to compact files, and block processing goes on meanwhile. The state and bytecode files keep their format. This saves about 7 GiB on Mainnet. |
| From an earlier release, all of the savings | Stop the node and run `ethrex repack-db <NEW_DATADIR>`, which writes a compact copy (Linux only), or sync again. |

> [!WARNING]
> **There is no way back to an earlier release once a database is compact, and an upgraded node makes its database compact within minutes.** An earlier release then refuses to start with an error and changes nothing in it. Recent ones say `Incompatible DB Version: found v6, expected v5`, v35.0.0 says `invalid persisted storage backend`. To go back, use a backup of the datadir from before the upgrade, or sync again in an empty datadir. If you may want to go back, make that backup before you upgrade.

Databases with RocksDB files cannot be opened. That includes those of earlier releases with the state in EthrexDB and the chain history in RocksDB. An L1 node moves or deletes them at startup and does a [new sync](../running/configuration.md#upgrading-from-v34).

## Schema version checks at startup

The version is stored in `metadata.json` inside the datadir and compared with the version of the selected backend before the database is opened:

- **Same version**: the node starts normally.
- **Database newer than the binary**: the node refuses to start with an `Incompatible DB Version` error and leaves the database untouched. There is no downgrade path, but nothing needs to be erased: start an ethrex build that supports the database's schema version (the one that wrote it, or newer) and the node resumes where it left off. To stay on the older binary, use a backup from before the upgrade or sync again in an empty datadir. The error says so. `ethrex removedb` is only needed if you intend to abandon the database and resync from scratch.
- **Version 5**: the database opens and becomes version 6 when something in it becomes [compact](#compact-databases).
- **No version file next to an existing database**: the database predates versioning and cannot be migrated; a resync (`ethrex removedb`) is required.

The newer-database case is easy to reach when the same datadir is shared by binaries built from different branches (for example, an image built from `main` and one built from a devnet branch): the first newer binary that opens the datadir stamps its own version, at once or when it first writes a new format, and the older one then refuses to open it.

## Checking a database offline

`ethrex check-db` recomputes the state from what is stored and compares it with the chain, like geth's `snapshot verify-state` or reth's `db checksum`. It opens the database read-only: no data is changed and no migration runs. It only creates the lock file of the datadir if that is missing. A database of a newer schema version is refused. Run it on a stopped node or on a checkpoint copy of its datadir. It takes a shared lock on the datadir, so it stops with an error while a node is running on it.

```sh
ethrex --network mainnet --datadir <DATADIR> check-db
```

It runs three checks against one snapshot and exits non-zero when any finds a problem, printing the first `--max-problems` with their path and hashes:

- **Chain**: judges the head the way startup does. The head is clamped to the flushed-blocks marker and walked down to a header on disk; from there every canonical number maps to a header that hashes to its key, with the right number, parent link and `block_numbers` entry. The state on disk must belong to a canonical block at or below that head (ethrex keeps the newest layers in memory, so this is normally a few blocks behind), whose descendants up to the head have the bodies their headers commit to, or to a journaled block above it whose headers chain back to the head (an interrupted full-sync batch, which startup adopts), or to the old chain's block named by a deep-reorg marker (a deep reorg interrupted before its reconciliation commit, which startup unwinds to the pivot with the journal; reported as a note when the marker checks out). On EthrexDB the state names its block by number and hash, and exactly that block must be stored and be canonical, or be on a fork that startup can go back to; every block after it is checked, also an empty one. Every state-history journal entry must decode and name a block of the height it is filed under. Gaps above the durable head, which startup discards, and safe or finalized blocks above it are printed as notes, not problems.
- **Trie**: walks the account trie from the state root and every storage trie, checking each stored node hashes to its parent's reference and reporting references to nodes that are not stored. Each code hash must resolve to stored bytecode, and every stored bytecode, referenced or not, must hash to its key and carry the JUMPDEST bitmap its bytes yield. Each trie leaf is also matched against its flat key-value entry, and keys that are not valid keys of their table are reported.
- **Flat**: rebuilds every storage root and the state root from the flat key-value tables alone and compares them.

Deleting an account, or clearing its storage, leaves its storage trie nodes and flat storage rows on disk, and removing a key leaves the nodes under the branch it collapses; reads never reach them, so the checker counts them in a note. A flat storage row under an account with a live storage trie that the trie does not hold is reported (`StaleFlatStorage`), because reads serve it.

`--accounts-only` skips storage, `--account-start`/`--account-end` restrict the trie walk to a range of hashed addresses, `--skip-trie`, `--skip-flat` and `--skip-chain` drop a check, and `--chain-from` starts the chain scan at a given block. On EthrexDB the state checks also read every page of the state file and check that each one is in use exactly once or free. `--deep` also recomputes the state root from accounts and slots alone and compares every subtree hash stored next to them, and checks the checksums of every index block and record of the chain history. The same checks are available to tests as `Store::check_integrity` (`ethrex_storage::integrity`). `TABLE_COVERAGE` in that module lists, for every table, whether it is checked and how, or why not.

Mainnet cost is estimated, not measured. The trie walk reads every state node once by point lookup and scans the trie-node, flat and bytecode tables alongside; the flat rebuild is one sequential scan of the flat tables. A 1M-account database (2.7M trie nodes) took 5.4 s cold with 6 workers, which scaled to mainnet's few billion trie nodes suggests a few hours on NVMe, bound by random reads. Memory stays bounded: one root-to-leaf path per worker, a cache of 256 Ki bytecode hashes and the kept problems. On EthrexDB the state audit also keeps one hash per distinct contract code in memory, so it grows with the number of those and not with accounts or slots. `--skip-trie` gives the faster flat-only check, and `--account-start`/`--account-end` split the walk across runs.

## Crash recovery and what is tested

The chain history takes every write as one atomic batch in its write-ahead log: the block-data flush (headers, bodies, receipts, transaction lookups, codes and the flushed-blocks marker), the trie commit (trie nodes, flat key-value entries and state-history journal entries, on backends that keep the state in tables), the forkchoice update (canonical hashes, head, safe, finalized and journal pruning) and the flat key-value generator's chunks. EthrexDB keeps the state in a file of its own and moves it forward with checkpoints: the newest blocks stay in memory, and a checkpoint writes the state of an older canonical block. On start, the node re-anchors the head to the highest block whose data is on disk, adopts an interrupted full-sync batch whose state is on disk, unwinds the state of a deep reorg interrupted before its reconciliation commit to the pivot, and replays the blocks between the state on disk and the head.

`cmd/ethrex/tests/storage_crash_matrix.rs` aborts the process right before or right after each of those writes, during live import, a deep reorg, a full-sync batch, flat key-value generation and the startup recovery itself, and checks that only the crashed write is on disk, that the offline checker finds the database consistent, that startup reaches the expected head with the expected state, safe and finalized blocks, receipts and transaction lookups, and that the node imports the next blocks. Crash points are defined in `ethrex_storage::failpoint` and compiled only into tests and the `testing` feature.

These are process crashes (a kill, an out-of-memory kill, an abort), not power loss. A write to the chain history that returned is in the operating system's page cache, which outlives the process but not the machine. Before each checkpoint of the state, the node syncs the bytecodes and the chain history to disk, so that after a power loss the state is not ahead of the chain. Recovery drops an incomplete tail of the write-ahead log, but refuses to open when a part that was synced is damaged. `make -C soundness history-power-loss` tests the chain history with simulated images that keep what was synced and lose some or all of the last write. The tests of `ethrex-storage` damage synced parts. No test cuts the power of a machine or controls the write cache of a disk. Not covered either: genesis initialization, `add_blocks` without execution, snap-sync checkpoints and pivot publication, trie healing, and the L2 SQL store.
