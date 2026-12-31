# Ethrex Clone

Clone an offline EthrexDB v6 database into a **new** local directory, or pack
it into reusable content-addressed objects. Or build a new datadir from a
snapshot on an untrusted host. Stop the writer before capture. Use a local
filesystem and paths you control.

For a non-producing follower during download, see [Instant Boot](../../docs/l1/architecture/instant_boot.md).

## Download a snapshot (Linux)

```sh
ethrex clone download https://snapshots.example.org/mainnet ./data/mainnet \
  --network mainnet --beacon-url https://my-synced-beacon-node.example.org
ethrex --network mainnet --datadir ./data --authrpc.jwtsecret jwt.hex
```

No public snapshots exist yet. The address stands for any static web host, public
R2 or S3 bucket, or private bucket that holds `index.json` and the objects.

The host is not trusted. The only trust anchor is a finalized execution block
hash, from beacon nodes you trust (`--beacon-url`, repeatable) or from
`--block-hash`. The beacon node must already be synced, so the one you are about
to pair with this new node will usually not do. Clone downloads the files as raw
material, checks every record against that hash, and builds new databases from
them. The [design](../../docs/l1/architecture/clone_download.md) lists what is
authenticated, what is not, and what an attacker can do.

The result is what snap sync would have left behind: all headers, the state at
the snapshot's block, and as many recent bodies and receipts as the snapshot
holds. The command prints the first such block. The node then fetches and
executes the missing blocks from peers by itself.

Expect to need free space for a bit more than twice the snapshot. Interrupted
downloads continue when the same command is run again. Other options: `--jobs`,
`--max-age-days`, `--max-size-gb`, `--require-history-from` and `--manifest`.
A snapshot that fails a check is deleted and skipped from then on.
`--discard-partial` forgets that, deletes any unfinished download and starts again.

For a private bucket set `ETHREX_CLONE_S3_ACCESS_KEY_ID` and
`ETHREX_CLONE_S3_SECRET_ACCESS_KEY`, and if needed `ETHREX_CLONE_S3_SESSION_TOKEN`
and `ETHREX_CLONE_S3_REGION` (default `auto`, as R2 expects). The address is then
`https://<account>.r2.cloudflarestorage.com/<bucket>/<prefix>`. Read access to
objects is enough.

To publish, add `--index` to `pack-dir`. It checks what clients will import and
lists the newest three snapshots (`--keep`) in `objects/index.json`. Then use
[`clone publish`](#publishing-on-a-schedule).

### Signed snapshots

If you trust the publisher, give their public key with `--trusted-key`. Clone then uses the
downloaded files as the new datadir instead of building new databases from them. This takes a
fraction of the time and half the disk space.

```sh
ethrex clone download https://snapshots.example.org/mainnet ./data/mainnet \
  --network mainnet --beacon-url https://my-synced-beacon-node.example.org \
  --trusted-key <64 hexadecimal digits>
```

Clone checks the signature and the hash of every chunk, that the accounts and slots have the state
root of the finalized block, the page allocation, all headers, the stored bodies, the bytecode of
every account, and the receipts from the block that the command prints on. The publisher alone
vouches for the Merkle nodes stored next to the accounts, transaction lookups, older receipts, and the
blocks above the finalized one, up to 128, which the node executes when it starts. Whoever holds the
signing key can therefore still stop such a node. `--deep-verify` also checks the structure of the
stored Merkle nodes, which takes several minutes more and 43 GB of memory on Mainnet.

Snapshots without a valid signature, or made with another chain configuration or data epoch, are
skipped. Clone never falls back to building the databases.

A publisher creates a key once and signs while packing. `pack-dir` prints the public key.

```sh
(umask 077; openssl genpkey -algorithm ed25519 -out clone-key.pem)
ethrex clone pack-dir "$SOURCE_DIR" ./objects --index --signing-key clone-key.pem
```

The signature is the object `<manifest ID>.sig`. Keep the private key off the snapshot host.

### Publishing on a schedule

`clone publish` uploads the newest snapshot of a `pack-dir --index` directory.

```sh
export ETHREX_CLONE_S3_ACCESS_KEY_ID=... ETHREX_CLONE_S3_SECRET_ACCESS_KEY=...
ethrex clone publish ./objects https://<account>.r2.cloudflarestorage.com/<bucket>/mainnet --dry-run
```

1. It checks that the signature is complete and about this snapshot, and with `--trusted-key`, which is
   recommended, also that clients with that key accept it. Then it uploads the chunks and manifests
   that the bucket does not hold yet, and the signature.
2. It lists the bucket again and stops if anything of the snapshot is missing.
3. It replaces `index.json`, which is what clients read to find the latest snapshots. It lists the
   newest `--keep` (default 3).
4. It deletes objects that no listed snapshot uses. A snapshot that left the index keeps its objects
   for `--grace-hours` (default 24), so that running downloads can finish. `retired.json` records
   when it left. Unknown objects also stay that long. Other names are never touched. If any
   manifest in use cannot be read, nothing is deleted.

An interruption at any point leaves the listed snapshots complete, and the next run continues.
`--dry-run` only reports. With a snapshot every 12 hours and the defaults, the bucket holds five to
seven snapshots, and shared chunks only once. The token needs to read, write, list and delete objects.
Never let two publishers use one address, and use an address without other data. Snapshots of
another chain are refused. If `index.json` or `retired.json` disappeared, nothing is deleted for
one grace period.

[`publish.sh`](publish.sh) does a whole run: stop the node, repack its database into a copy, start
the node, pack and sign the copy, publish. Always publish from a repacked database: its state file is
in key order, which lets clients compute hashes instead of downloading them. Other databases can be
packed and cloned too, but the download is larger. The node is down while repacking, about 40 minutes
for a Mainnet database of 191 GB. The work directory needs room for the copy and the snapshot.
[`systemd/`](systemd) has a service, a timer for every 12 hours and an example of the settings file.
Adjust the paths, copy the settings to `/etc/ethrex-snapshot.env` with mode 0600, and run
`systemctl enable --now ethrex-snapshot.timer`. The script needs `bash`, `flock` and the `ethrex`
binary.

Objects are uploaded with `Cache-Control: public, max-age=31536000, immutable`, the index and
signatures with `public, max-age=60`. Publish to the S3 address, not to a CDN in front of it.

## Local directory clone (Linux)

Build `cargo build --locked -p ethrex --features ethrexdb` from the workspace
root. The directory commands support the pure-Rust EthrexDB backend used by
`ethrex fork --datadir` in this checkout. Point `SOURCE_DIR` at the effective
network directory containing `ethrexdb.dat`, `metadata.json`, `chain_history/`
and `.ethrex_datadir.lock`. External code slabs, legacy RocksDB datadirs,
interrupted transitions or datadir migrations and unresolved pivot
installations are rejected.
Use the original hybrid checkout for version 2 bundles. This branch does
not migrate history between storage backends.
Directory snapshots support L1 execution stores. A sequencer journal or
`rollup_store` can contain additional durable state, so capture rejects those
layouts instead of silently dropping that state.
Use an existing parent directory outside the source for all outputs.

Run `ethrex clone inspect "$SOURCE_DIR"` to see the durable checkpoint.
The last imported block can be newer. EthrexDB deliberately retains a
replayable tail for reorgs (up to 128 blocks by default). Use the reported
height to look up an independent header. Both inspect and verify-dir print
`checkpoint` (durable state) and `history_tip` (the last persisted canonical
header). Every directory command reports the duration of each phase on stderr.
Inspect scans history, accounts and bytecode. It does not establish
trust or recompute the state root.

Supply a trusted genesis JSON file for the complete chain configuration.
If history is ahead, local clone and restore rewind the private staged copy
to the durable anchor by default. They reopen and audit it after that, before publication.
The source stays read-only. To retain a replay tail, independently authenticate
its tip and supply `--replay-tip-hash`. A wrong hash fails closed. Verifying a
directory that still has a replay tail also requires this hash. A rewind changes
history bytes, so the original manifest only matches an unrewound restore.
Use `verify-dir` with the durable anchor alone after a default rewind.

Supply the chain ID and genesis hash, plus the number, hash and state root
of the durable execution block, from an independent trusted source. Use decimal
numbers and lowercase 0x-prefixed 32-byte hashes. For example, in Bash

```bash
ETHREX=./target/debug/ethrex
anchor=(--genesis-file "$GENESIS_FILE" --chain-id "$CHAIN_ID" --genesis-hash "$GENESIS_HASH"
        --block-number "$BLOCK_NUMBER" --block-hash "$BLOCK_HASH"
        --state-root "$STATE_ROOT")
if [[ -n ${REPLAY_TIP_HASH:-} ]]; then
    anchor+=(--replay-tip-hash "$REPLAY_TIP_HASH")
fi

"$ETHREX" clone local "$SOURCE_DIR" ./sandbox "${anchor[@]}"
"$ETHREX" clone verify-dir ./sandbox "${anchor[@]}"
"$ETHREX" fork --datadir ./sandbox --port 8545
```

The direct path takes one state snapshot and copies database sidecars while
holding a shared read-only mount. It hashes both sides of each sidecar copy
and verifies the state snapshot independently. It requires room for one copy. The output
has independent files, with no hard links to the original. The final rename
uses Linux `RENAME_NOREPLACE`. The tool does not copy node keys, JWT secrets,
configuration, cache indexes, crash counters or the contents of lock files.
It does copy `ethrex_storage_meta.json`, the node's record of the sync mode and
data epoch, after checking it against the database. A clone of a full-sync
directory therefore stays protected from automatic resets. If the source has
no such record, neither does the clone. In that case, first boot a clone that
you want to keep with `--syncmode full`. Like any raw
database export, the files may contain unused data. Keep them private.

## Reusable directory bundles

```bash
ID=$("$ETHREX" clone pack-dir "$SOURCE_DIR" ./objects)
"$ETHREX" clone restore-dir ./objects "$ID" ./restored "${anchor[@]}"
"$ETHREX" clone verify-dir ./restored --objects ./objects --manifest "$ID" "${anchor[@]}"
```

Chunks are stored compressed unless `--format raw` is given. `columns`, the default, makes a Mainnet
snapshot a little over half its size and needs 14 GB of memory for that. `zstd` takes little memory
and gives about two thirds. Every command that reads a snapshot recognizes the format. See
[smaller objects](../../docs/l1/architecture/clone_download.md#smaller-objects).

Keep the manifest ID from your trusted local pack. The directory
manifest, version 3 for raw and 4 for compressed chunks, references a version 1 state manifest and an ordered list of
database files with their sizes and SHA-256 chunk IDs. Native history includes
the format identifier, manifest, durability marker, segments, WALs and SSTs.
Temporary history files are excluded. Unknown history entries, links and
noncanonical names fail capture. Pack may temporarily
require a full state copy in addition to the unique objects. Restore verifies
each chunk while assembling the new database. Both directory paths reopen
the candidate using the strict read-only Store, check its canonical header
and genesis, audit the state allocator, recompute the execution state root
and scrub the managed code slab when present. They publish only after these
checks succeed. A failed pack may leave reusable unreferenced objects.

The execution root authenticates logical state. Clone checks each distinct
account code hash, the saved slab floor, page structure, native SSTs and
indexed segment records without the diagnostic 256 MiB cap. It checks every
canonical header and parent link back to genesis. For each stored non-genesis
body it checks the transaction, ommer and withdrawal commitments. All replay
bodies and those within the retained history range must be present.
This requires complete canonical headers and can be expensive on long chains.
A node killed under load can fail with incomplete history. Start it on the
source, let it reconcile, stop it cleanly, then retry. The same applies when
capture reports an unfinished sync publication or L2 rewind. A snap-synced node whose
earliest block was recorded wrongly fails with a missing body. It corrects this
only after reaching the head, so run it with a consensus client until then.
The directory commands do not re-execute all historical blocks, compare receipts
to their roots, authenticate all history metadata, or independently validate every
stored Merkle anchor. That is why they are only for captures you trust.
`download` closes these gaps except re-execution. The full slab digest check runs during offline snapshot
verification. Ordinary read-only mounts check the saved size and count floors.

Use `--objects` and `--manifest` together for byte comparison against a
trusted pack before starting a writer. This compares the managed sidecars
and every captured chunk of state and history. Uncaptured cache files such
as `.sflt`, `.lidx` and `.cidx` are outside this comparison. Without these options,
verify-dir checks database integrity and the supplied trust inputs only.
Neither mode establishes consensus finality. Use only trusted local captures.
If a process is killed, check for leftover `.ethrex-clone-pack-*` or
`.ethrex-clone-restore-*` directories before retrying. Confirm the creating
process has stopped before removing any leftovers.

## Instant Sync, Fork and Streams

Mount the result with Fork while the writer is stopped. For a local analytics
example, follow the [branch comparison instructions](../../examples/streams/duckdb/README.md#compare-two-local-fork-branches)
using a disposable fork. Fork changes stay isolated from canonical events.

A restored directory is a starting point for catch-up. It does not replace
the running node's store. The normal witness coordinator still checks local
canonical continuity before switching from witness validation to stateful
execution. The [integration test](../../cmd/ethrex/tests/clone_handoff.rs)
replays the unsealed history after restoration, then exercises this boundary
with a locally generated witness and the real Streams
dispatcher. Live network witness acquisition and automatic store replacement
are outside this tool.

```sh
cargo test --locked -p ethrex --features ethrexdb --test clone_download
cargo test --locked -p ethrex --features ethrexdb --test clone_handoff
cargo test --locked -p ethrex-clone --features datadir
```

To time the commands on a larger generated chain, see
[clone_scale.rs](../../cmd/ethrex/tests/clone_scale.rs).

## State-file-only mode

The lightweight standalone `ethrex-clone` binary also works without the
directory feature. Its `pack`, `restore` and `verify` commands handle only
`ethrexdb.dat`. This file alone cannot bootstrap a node.

From the workspace root, point `SOURCE` at a stopped node's `ethrexdb.dat`.
Use an object directory outside the node datadir, on a local filesystem you
control. The source is opened read-only under a shared file lock. Packing
needs room for a temporary database snapshot plus the new chunks, up to
roughly twice the snapshot size. Restore needs another snapshot's worth of
space while the objects remain on disk.

```sh
cargo build --locked -p ethrex-clone
CLONE=./target/debug/ethrex-clone
ID=$("$CLONE" pack "$SOURCE" ./objects)
cat "./objects/$ID"
```

Obtain the **same block's** execution block number, hash and state root from
an independently authenticated header. Use decimal for the number and
lowercase `0x`-prefixed, 32-byte hex values for both hashes. Set
`BLOCK_NUMBER`, `BLOCK_HASH` and `STATE_ROOT` accordingly. Copying these
values from the manifest would only check internal consistency.

```sh
"$CLONE" restore ./objects "$ID" ./restored.dat \
  --block-number "$BLOCK_NUMBER" --block-hash "$BLOCK_HASH" --state-root "$STATE_ROOT"

"$CLONE" verify ./restored.dat \
  --block-number "$BLOCK_NUMBER" --block-hash "$BLOCK_HASH" --state-root "$STATE_ROOT"
```

## What gets checked

- Pack snapshots the durable head with EthrexDB's snapshot API, audits the
  allocator, and recomputes the Ethereum state root from disk before publishing.
  `ethrex clone` on Linux also compares the hashes that the database stores next
  to accounts and slots. A wrong one leaves the state root as it is and spoils
  the roots of later blocks. The standalone build does not look at them, and
  says so: check its files with `ethrex clone verify` before a node uses them.
- Version 1 stores ordered 8 MiB chunks with a possibly shorter final chunk.
  Each file is named by its lowercase SHA-256 digest, including the JSON
  manifest. Pack checks existing objects before reusing them. The manifest is
  published last. Interrupted packs can leave reusable, unreferenced chunks.
- Restore checks the manifest digest, version, checkpoint, lengths and every
  chunk digest. It audits and recomputes the root again on the assembled
  temporary file before publishing it without overwriting an existing path.
- The caller supplies the trusted header. The tool does not follow consensus,
  authenticate all physical database metadata, or verify historical execution.
  Use only locally controlled object stores and trusted manifest IDs. Raw
  database pages can include unused bytes. Do not publish them as public
  snapshots without a separate review.

Run the focused tests with `cargo test --locked -p ethrex-clone`.
