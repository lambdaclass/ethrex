# Databases

Ethrex uses a versioning system to ensure we don't run on invalid data if we restart the node after a breaking change to the DB structure. This system consists of a `STORE_SCHEMA_VERSION` constant, defined in `crates/storage/lib.rs` that must be increased after any breaking change and that is checked every time we start the node.

## Schema version checks at startup

The version is stored in `metadata.json` inside the datadir and compared with the binary's `STORE_SCHEMA_VERSION` before the database is opened:

- **Same version**: the node starts normally.
- **Database older than the binary**: the pending migrations run automatically, one version at a time, and `metadata.json` is updated after each step. Migrations are forward-only.
- **Database newer than the binary**: the node refuses to start with an `Incompatible DB Version` error and leaves the database untouched. There is no downgrade path, but nothing needs to be erased: start an ethrex build that supports the database's schema version (the one that wrote it, or newer) and the node resumes where it left off. `ethrex removedb` is only needed if you intend to abandon the database and resync from scratch.
- **No version file next to an existing database**: the database predates versioning and cannot be migrated; a resync (`ethrex removedb`) is required.

The newer-database case is easy to reach when the same datadir is shared by binaries built from different branches (for example, an image built from `main` and one built from a devnet branch): the first newer binary that opens the datadir stamps its own version, and the older one then refuses to open it.

## Checking a database offline

`ethrex check-db` recomputes the state from what is stored and compares it with the chain, like geth's `snapshot verify-state` or reth's `db checksum`. Run it on a stopped node (RocksDB is single-process) or on a checkpoint copy of its datadir; it refuses a database of another schema version instead of migrating it.

```sh
ethrex --network mainnet --datadir <DATADIR> check-db
```

It runs three checks against one snapshot and exits non-zero when any finds a problem, printing the first `--max-problems` with their path and hashes:

- **Chain**: the head pointers (latest, safe, finalized, earliest) are ordered and resolve to headers; every canonical number maps to a header that hashes to its key, with the right number, parent link and `block_numbers` entry; and the state on disk belongs to a canonical block at or below the head (ethrex keeps the newest layers in memory, so this is normally a few blocks behind), whose descendants up to the head have bodies to re-execute.
- **Trie**: walks the account trie from the state root and every storage trie, checking each stored node hashes to its parent's reference, reporting references to nodes that are not stored, and checking each code hash resolves to bytecode that hashes back to it. Each trie leaf is also matched against its flat key-value entry.
- **Flat**: rebuilds every storage root and the state root from the flat key-value tables alone and compares them.

`--accounts-only` skips storage, `--account-start`/`--account-end` restrict the trie walk to a range of hashed addresses, `--skip-trie`, `--skip-flat` and `--skip-chain` drop a check, and `--chain-from` starts the chain scan at a given block. The same checks are available to tests as `Store::check_integrity` (`ethrex_storage::integrity`). `TABLE_COVERAGE` in that module lists, for every table, whether it is checked and how, or why not.
