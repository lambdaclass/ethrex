# Downloading `ethrex clone` snapshots

Design for bootstrapping an L1 node from a snapshot on Cloudflare R2 or any other
S3-compatible or static HTTP host.

```sh
ethrex clone download https://snapshots.example.org/mainnet ./data/mainnet \
  --network mainnet --beacon-url https://my-synced-beacon-node.example.org
ethrex --network mainnet --datadir ./data --authrpc.jwtsecret jwt.hex
```

It builds on the formats in [tooling/clone](../../../tooling/clone/README.md): 8 MiB
chunks named by SHA-256, the version 1 state manifest and the version 3 directory
manifest. Version 4 of the directory manifest adds [smaller objects](#smaller-objects).

## Decisions

1. **The snapshot is an archive of candidate records, never a database the node opens.**
   The client reads the downloaded files with a read-only parser, authenticates each record
   against one trusted block hash, and writes the authenticated records into new databases
   that it builds itself. Only those new databases are published.
2. **The only trust anchor is a finalized execution block hash** from the operator's
   consensus node, or typed in by the operator. Everything else is derived from it or from
   the genesis built into the binary.
3. **Version 1 publishes full daily snapshots and keeps the latest three.** No deltas.
4. **The source is an interface with one operation, "get this object, at most this many
   bytes".** HTTP and S3 are the only implementations.

5. **An operator may trust a publisher instead** (`--trusted-key`). Decision 1 then does not
   apply. See [Signed snapshots](#signed-snapshots).

Decision 1 is the important one. The existing `restore-dir` checks a directory and then
uses it. That suits a trusted local capture, but its documented gaps (receipts, history
metadata, stored Merkle anchors) would be open doors when the bytes come from a stranger.
Checking every field of a hostile database is a list that is never finished. Rebuilding
needs only a list of what is copied.

One rule follows from it: **only the exact bytes that a hash commits to cross over.** Any
value stored next to them for speed is recomputed. Examples are the jump destination bitmap
stored with bytecode, the hash cached in a decoded header, and storage roots in account rows.

## Trust model

### Parties

| Party | Trusted for |
|---|---|
| ethrex binary | Everything, including genesis and the fork schedule of named networks |
| Consensus node at `--beacon-url` | Which execution blocks are finalized. This is the trust the operator already places in it to run a node. Its own checkpoint sync is subject to weak subjectivity |
| Operator, when passing `--block-hash` | That this hash is a finalized block of the right chain |
| Snapshot publisher, bucket, CDN, network path | Nothing |

HTTPS to the snapshot host protects privacy and any S3 credentials. Integrity does not
depend on it. The beacon connection does carry trust, so `--beacon-url` accepts plain HTTP
only for loopback addresses unless `--allow-insecure-beacon` is given.

### Obtaining the anchor

Snapshots are hours old, so the client must ask about a specific past block, not the
latest finalized one. The bucket says which block to ask about. That is a question, not an
answer: a lie produces a "no".

1. The index entry carries the RLP header of the snapshot block. The client computes
   `H = keccak(header)`. Number, state root, receipts root and timestamp are read from that
   header, and are exactly as trustworthy as `H`.
2. The client reads genesis time and slot duration from the beacon node and computes the
   slot from the header's timestamp with checked arithmetic. It accepts `SLOT_DURATION_MS`
   or the older `SECONDS_PER_SLOT`, and refuses if both are present and disagree. A timestamp
   that is not on a slot boundary is refused. A future change of slot length would lead to
   the wrong slot and so to a refusal, never to a false confirmation.
3. It asks the beacon node for the block at that slot. Requirements:
   - the response is marked `finalized: true`. A missing field counts as false;
   - **up to Fulu**: the block's execution payload header has `block_hash == H`, and its
     block number and state root equal the header's;
   - **from Gloas on**: beacon blocks hold only a builder bid. A bid shows the payload was
     promised, not that it was delivered. The client therefore requires the bid's
     `block_hash == H` and also that the next beacon block that exists, itself finalized,
     has a bid with `parent_block_hash == H`.
4. Several `--beacon-url` values may be given. All must confirm.

Beacon responses are limited to 64 MiB. The outcome for an index entry is one of:

| Beacon answer | Outcome |
|---|---|
| Confirmed by all | Use this entry |
| Block present but not finalized | Try the next older entry |
| Block present, different hash, or not on the finalized chain | Report the entry as wrong, try the next |
| No block at that slot (404) | Unknown: either a lie about the slot or history the beacon node lacks. Report both, try the next |
| Connection error, malformed answer, or nodes that disagree | Stop |

If no entry is confirmed the command stops, before downloading any chunk.

Up to Fulu the client asks for the blinded block, because some consensus clients drop old
payloads and rebuild them from the execution node, which does not exist yet. It falls back
to the full block endpoint, which is also the one used for Gloas. Mainnet reaches Gloas
with Amsterdam, scheduled in this binary for January 2027, so both paths are needed.

`execution_optimistic: true` is accepted for a finalized block. Finality
means two thirds of the stake attested to the chain that contains the payload. This is the
same assumption snap sync makes about its pivot.

With `--block-hash`, `H` must equal the operator's value and no beacon node is contacted.
Finality is then the operator's claim.

**Which beacon node.** Use one that is already synced: another node of the operator, or a
provider they trust, over HTTPS. A brand new beacon node paired with the execution client
being bootstrapped may not work. Lighthouse, for one, pauses syncing while no execution
client answers, so it may never obtain block `N`. Without a synced beacon node, take the
finalized block hash from sources the operator trusts and pass `--block-hash`. Both
failures are safe: the command refuses, and nothing is downloaded.

### What is authenticated, and by what

| Data in the restored node | Source | Authenticated by |
|---|---|---|
| Genesis block, chain configuration | binary or `--network` file | not taken from the snapshot |
| Canonical headers `0..=N` | snapshot | each parent hash, from `H` down to the trusted genesis hash |
| Canonical hashes, block numbers | rebuilt | derived from those headers |
| Accounts and storage slots | snapshot | state root in header `N`, recomputed while building the new state database |
| Merkle nodes and anchors, allocator, page metadata | rebuilt | computed locally from the slots and accounts |
| Contract code | snapshot, raw bytecode only | `keccak(code) == code_hash` for every code hash in the authenticated accounts |
| Jump destinations, code lengths | rebuilt | computed from that bytecode |
| Bodies (transactions, ommers, withdrawals) | snapshot | roots in the block's header |
| Receipts | snapshot | receipts root and logs bloom in the block's header |
| Transaction index | rebuilt | derived from the authenticated bodies |
| Head, earliest block, flush markers, schema, code index | rebuilt | written by the normal storage code |
| Node record (`ethrex_storage_meta.json`) | rebuilt | written locally: mode `snap`, trusted chain and genesis, and the data epoch a new node would get from the current settings |

The record says `snap` even if the publisher ran a full-sync node. The copy holds what a
snap-synced node holds and can be fetched again, so automatic resets may treat it like one.
An operator who wants it protected boots it once with `--syncmode full`.

Not carried over, whatever the snapshot contains: blocks above `N`, side-chain blocks,
invalid-block records, bad blocks, pending blocks, snap sync progress, execution witnesses,
block access lists, fork-choice pointers, database identifiers, free pages, stale rows,
WAL contents, cache files. Several of these could harm a node. A forged invalid-block
record, for example, would make it reject a valid chain.

### Remaining gaps

- **Omission.** History is authenticated for what is present, not for completeness. A
  snapshot can start its bodies and receipts at any block. The client requires them for
  block `N`, reports the first block it has, and `--require-history-from <block>` turns a
  shortfall into an error. State and headers cannot be incomplete without failing.
- **Freshness.** An old finalized snapshot is valid. The client refuses an anchor more
  than 7 days old by its timestamp unless `--max-age-days` is raised. The local clock is
  used, so a wrong clock weakens only this check.
- **Hostile parser input.** The archive's page, SST and WAL decoders read attacker-chosen
  bytes. Checksums do not help, since an attacker computes them. The history decoders forbid
  `unsafe`. EthrexDB's `unsafe` code is mostly in its io_uring layer, which the client does
  not use for the archive: it reads through plain file I/O. What remains has not been
  audited for hostile input. A decoder bug could crash or stall the command or, at
  worst, run code as the user running it. Decoding happens in the short-lived `clone`
  process, not in the node, and only after the anchor is confirmed. Operators should run it
  as an unprivileged user. A later logical format (sorted accounts and slots, length-prefixed
  records) would remove this exposure.
- **Frame transaction receipts** (EIP-8141, on no scheduled network) hold fields that the
  receipts root does not obviously cover. A block containing one ends the usable history
  range instead of being imported.
- **Execution is not repeated.** The client does not re-execute blocks up to `N`. Like snap
  sync, it relies on consensus having finalized a valid chain.

### What an attacker can do

| Controls | Can | Cannot |
|---|---|---|
| Bucket, index and manifests | Refuse service. Serve old, slow or useless data. Waste bandwidth and disk up to the announced size, which the client limits before downloading. Leave out old bodies and receipts. See client addresses. Try to exploit a decoder bug | Change state, code, headers, bodies, receipts or lookups in the published node. Choose the anchor. Set node configuration or peers. Make the node reject valid blocks through planted records. Write outside the staging directory |
| Network path to the bucket | The same, if HTTPS is off or broken | The same |
| Consensus node | Make the client accept a chain of the attacker's making. Proof-of-stake headers carry no proof of their own | |

A pinned `--manifest <id>` from a channel the operator trusts limits decoder exposure to
that publisher's bytes. It is optional and does not replace the anchor.

### Signed snapshots

Rebuilding a Mainnet snapshot costs about as much as everything else together. An operator who
trusts the publisher can skip it. `pack-dir --signing-key` signs a statement with Ed25519. It holds
the ID of the directory manifest, whose hashes fix every byte of every file, the first block with
checked body and receipts, the chain configuration, and the data epoch of the publisher's node
record. It also says whether the publisher's node knew the block to be final, which only
`--syncmode auto` relies on. The signed text is `ethrex clone snapshot v2`, a line break and the statement's JSON.
`pack-dir` signs only after all its checks of the source passed.

With `--trusted-key` the client

1. skips index entries without a valid signature by that key, or with another chain configuration
   or data epoch than its own, and never falls back to rebuilding. The new datadir records the
   publisher's epoch. Nodes that were started with an explicit `--storage-backend`, or in full
   sync, have none. That is accepted unless `ETHREX_DATA_EPOCH` or the settings file asks for
   an epoch,
2. still requires the block to be finalized and recent. The age is measured against the local clock
   or the newest finalized slot, whichever is later. At least one beacon node has to report that
   slot. With `--block-hash` there is only the local clock. An older signed snapshot within
   `--max-age-days` can still be served by a hostile host. The command prints the age,
3. downloads and hashes the files as usual, and removes any other file from the directory,
4. goes through the accounts and slots in the order of their keys. From them alone it computes the state
   root, all storage roots and every other Merkle hash in the file, see [below](#hashes-that-the-client-computes).
   The same pass checks that every page has one use, that every key is where the pages above it say, and that
   every entry is in the tree where the engine looks for it,
5. at the same time checks the files as `pack-dir` does: checksums of the history, every header back to
   genesis, stored bodies, the bytecode file and the bytecode of every account, no unfinished
   rewind or publication. It also checks the receipts as far back as the publisher claims,
6. deletes and remembers the snapshot only for a clear contradiction to the block or the
   statement. Other failures of these checks can have local causes, so the download is kept,
7. writes its own node record, syncs all files and renames the directory into place.

Steps 4 and 5 begin while the files are still being downloaded. A check that needs a chunk waits until it has
arrived, and the download fetches that chunk next. The check of the state asks for chunks all the time, while those
of the bytecode and the history begin when their files are complete. So a third of the workers fetch these files
first, the bytecode before the history, whatever the state needs. They are about a quarter of a Mainnet snapshot,
so they are complete well before the state. Chunks of the history are written by then. Those of the state can still be in memory. Nothing
is written that does not have the hash in the manifest. The bytecode that accounts have is collected on the way
through the state.

The client also makes the index of the bytecode file as soon as that is complete. Without it, everyone who opens
the database reads the whole file first. It takes one pass over the file, which is only read: several threads check
the length, the checksum and the hash of every record, and the last one has to end where the file does. Otherwise the
file is refused.

If a check fails, it is done once more on the complete files. That is the same check, not a weaker one. The
node's verification gate and `check-db --deep` use the same code for the state, `ethrex_storage::state_walk`, but the
gate checks the use of pages by itself, since a running node changes it.

`ethrex clone download` waits for all of them. A node that starts with `--syncmode auto` always waits for the check of
the state, as it executes nothing on a state that was not checked. If that check fails for a local reason, it is done
once more on the complete files, and without success there is a snap sync instead. Once the files are also complete, belong to the
trusted block, have a replay tail that it can execute, and are synced to disk, it gives the other checks 30
more seconds. What is not done then it does behind the [verification gate](./verification_gate.md).

`--deep-verify` also decodes everything stored next to the accounts and slots and checks its
structure. It takes several minutes more.

| | Default | `--trusted-key` |
|---|---|---|
| Accounts and slots | finalized block | finalized block |
| Headers, bodies and claimed receipts | finalized block | finalized block |
| Contract code | finalized block | finalized block |
| Page allocator | built locally | checked |
| Stored Merkle nodes | built locally | computed, or compared with the computed ones. `--deep-verify` also checks their structure |
| Transaction lookups, receipts older than claimed, side records | built locally or left out | publisher |
| Blocks above the snapshot's block (up to 128) | left out | publisher, then executed by the node when it starts |

A stolen signing key can thus make a node that trusts it compute wrong roots later and stop, or answer
some RPC requests wrongly. It cannot plant wrong balances, storage or bytecode. There is no
revocation: operators stop passing the key.

## Bucket layout

```text
<base>/index.json        mutable, small, Cache-Control: public, max-age=60
<base>/<sha256>          immutable: chunks, state manifests, directory manifests
                         Cache-Control: public, max-age=31536000, immutable
<base>/<sha256>.sig      optional signature of a directory manifest: 128 hexadecimal
                         digits on one line, and the signed statement as JSON on the next
```

Object names stay flat so `pack-dir` output can be uploaded unchanged.

```json
{"version": 1,
 "snapshots": [{"manifest": "<sha256>", "header": "0x<rlp>", "bytes": 183000000000}]}
```

The index is a discovery hint. Unknown fields are rejected, the file is limited to 1 MiB
and 64 entries. `bytes` is shown to the user and never relied on.

The client orders entries by header number, newest first, and takes the first one that the
anchor source confirms. An entry that is not yet finalized is skipped. An entry on a
different chain is reported and skipped. `--manifest` selects one entry.

### Smaller objects

By default a snapshot does not hold its chunks as they are. The directory manifest then has version 4
and one more field, `packing`, the ID of an object that says what is stored instead:

```json
{"version": 1,
 "slots_bytes": 907000000, "slots": ["<sha256>", "..."],
 "state": [["<sha256>", 4600000], "..."],
 "files": [[["<sha256>", 4900000], "..."], "..."]}
```

`state` and `files` name one object and its size for each chunk, in the order of the manifests.
The manifests still hold the SHA-256 of every plain chunk. The signature covers all of this
through the ID of the directory manifest. A client

1. checks the hash of an object before it looks inside,
2. decodes it, which can only give a chunk of the expected length,
3. checks the hash of the chunk before writing it.

Resuming, repairing and every later check work on plain chunks and do not know about objects. Each
object stands alone, except for the table below, so fetching, decoding and writing overlap in
every worker.

The first byte of an object names its coding:

| Coding | Contents |
|---|---|
| 0 | the chunk itself |
| 1 | one zstd frame, used where it is smaller than the chunk |
| 2 | pages of the state file as columns |
| 3 | records of a history segment as columns |
| 4 | like 2, without the Merkle hashes of some pages |
| 5 | the hashes that belong to an object with coding 4 |

Columns put values of one kind next to each other, each column in its own zstd frame, or plain if
that is not longer. What
follows from the rest is left out: checksums, page numbers, offsets, padding, and the parent hash in a
header that follows its parent. `packing/pages.rs` and `packing/headers.rs` hold the exact order. Both
keep whatever they do not recognize as it is, page by page and record by record. So another
layout of pages or records makes objects larger but not wrong. Bytecode is not looked into at all, as the
database may compress it itself.

More than a third of all storage slots on Mainnet have the same hash as a slot of another
contract. `slots` is a table of the hashes that occur at least four times. Pages refer to it by number.
A client fetches it first and holds it in memory, 0.9 GB for Mainnet.

The publisher decodes every object again before it stores it. A new coding gets a new
number, and any other change of the packing a new `version`. Old clients stop at both, keep the download
and ask for an update.

#### Hashes that the client computes

The state file has Merkle hashes next to its accounts and slots: the root of each contract's storage, and
summaries of parts of the trie, so that a block only has to hash what it changed. They follow from the accounts
and slots, but do not compress. They are about a fifth of a snapshot. Since a client computes all of them to check
them, it need not download them.

`pack-dir` puts them into objects of their own. `packing` then has one more field, with one of these objects for
each in `state`:

```json
"state_hashes": [["<sha256>", 900000], "..."]
```

Clients from before this field refuse such a snapshot before they download chunks. An object with coding 4 says
for each page whether its hashes are missing. The publisher only leaves them out where its own pass over the
state came to the same ones. Leftovers of destroyed contracts have hashes that nothing follows from.

This is for downloads with `--trusted-key` and automatic starts from a signed snapshot. Without a key, and with
`--deep-verify`, all hashes are downloaded.

A client fetches the object for a chunk, and keeps the chunk in memory. When its pass over the state has
computed all missing hashes of the chunk, it puts them in, and has the engine's rules checked on each page. Then
the chunk has to have the hash in the manifest, like any other, before it is written. So the result is the same file,
byte for byte, and a mistake in this cannot get into a database.

Chunks may take a quarter of the free memory and at most 8 GiB. The limit of a container or service counts. If
there is no room, chunks are fetched together with their hashes. This also happens on a link that is faster than the
hashing, and to the last chunks if the pass has to stop. Then the stored hashes are compared with the computed ones.
The first chunk of the file always comes with its hashes.

`pack-dir --format` selects `columns`, `zstd` (codings 0 and 1, level 3, no table) or `raw` (version 3 of
the directory manifest). Clients read all three.

The decoders see bytes that a stranger may have made when a snapshot is not signed. They are safe
Rust, check every length against what is there, and limit the columns of a chunk to about twice its
size before unpacking them. The table is limited to 4 GiB.

### What the files need

Clone passes database files on and does not look at their own formats. If a file has a format that not
every client can read, the directory manifest names it in one more field:

```json
"requires": ["code-slab-2"]
```

A client that does not know a name stops before it downloads any chunk and asks for an update. A
node that starts with `--syncmode auto` uses snap sync. A `clone publish` that is too old neither
publishes nor replaces such a snapshot, and deletes nothing while one is listed or left the index
recently. An old `pack-dir --index` can still replace its entry in a local `index.json`. Clients from before this field refuse every manifest that has it.

The manifest of Instant Boot has the same field with the same meaning. When it stops, its cache
directory may be there already, without any pages.

So far there are two names:

| Name | Meaning |
|---|---|
| `code-slab-2` | `ethrexdb.code` has version 2 and holds compressed bytecode |
| `history-5` | `chain_history/` has version 5 and holds old headers in compact files |

The publisher reads the versions from the files. A snapshot without such files has no field, and the
same ID as before.

### Publishing

`pack-dir --index` writes `index.json` next to the objects and keeps the newest three
entries. It first runs the client's own checks on bodies and receipts, and reports the first
block of the range that clients will be able to use. The source node must be stopped, or a copy
taken, while packing.

`clone publish` uploads what the bucket lacks, by listing it and comparing names and sizes. Each
upload carries its SHA-256, which the server checks. It then lists the bucket again and
replaces `index.json` only if every object of the snapshot is there. The order of writes is:
objects, signature, `retired.json`, `index.json`, `retired.json`, deletions, and
`retired.json` again if entries expired. Listed snapshots of
another chain or genesis stop it before the first write.

`retired.json` maps each manifest that left the index to the time it left. Before the index changes,
everything listed so far is added to it without a time. The time is taken after the new index is in
place, or by the next run if this one stops in between. If the index or `retired.json` is gone but
objects are there, `uncertain_since` is set, and nothing is deleted for one grace period. An object is deleted only if

- its name is a SHA-256, with or without `.sig`,
- no listed snapshot uses it, nor one that left the index within the grace period, and
- it was last written before the grace period, which protects unfinished uploads.

The manifests in use are read back from the bucket and checked. If one cannot be read, nothing is
deleted. All of this assumes one publisher per address. S3 has no lock that every provider
supports, so the command only notices a changed index before it writes and before it deletes.

Chunks are shared between snapshots whenever 8 MiB of file content is identical. Sealed
history files should share well. The state file may not, since updates touch pages all over
it. This needs measurement before anyone counts on savings.

### Cost and hosting

At published R2 rates (checked 2026-12-27): storage is $0.015 per GB-month for existing
subscriptions and $0.0185 for new ones from 2027, reads are $0.36 per million, writes are
$4.50 per million, egress is free. For a snapshot of 171 GiB (184 GB), the disk use measured
after a Mainnet snap sync on the older storage layout:

| Item | Amount |
|---|---|
| Three snapshots, no sharing | about 551 GB, $8.30 to $10.20 per month |
| One download | about 21,900 reads, under $0.01 |
| One upload | about 21,900 writes, about $0.10 |

`r2.dev` addresses are rate limited and meant for development. Production needs a custom
domain. Cloudflare does not cache objects without a file extension by default, so caching
needs an explicit rule for the object paths that excludes `index.json`.

## Client

### Source interface

```rust
trait Source: Sync {
    /// Read one object. Fail rather than return more than `limit` bytes.
    fn get(&self, name: &str, limit: u64) -> Result<Vec<u8>, FetchError>;
}
```

`FetchError` says whether a retry can help and carries a server-requested delay. Names are
either `index.json` or 64 lowercase hex digits. The caller checks hashes, so a BitTorrent,
peer-to-peer or multi-mirror source can be added without touching verification.

The HTTP source sends `GET <base>/<name>`. If `ETHREX_CLONE_S3_ACCESS_KEY_ID` and
`ETHREX_CLONE_S3_SECRET_ACCESS_KEY` are set, it signs requests with AWS Signature Version 4
(`ETHREX_CLONE_S3_SESSION_TOKEN` optional, `ETHREX_CLONE_S3_REGION` defaults to `auto`, R2's
region). Credentials are read from the environment only, never printed, and refused over
plain HTTP except to loopback. Redirects are not followed. A proxy set in the environment is
used, except for loopback addresses. Text from the host is escaped before it is printed.

### Steps

```text
index -> pick entry -> confirm anchor -> manifests -> limits and disk space
      -> parallel chunk download, resumable -> open archive read-only
      -> rebuild history, code and state -> compare with anchor -> publish directory
```

1. **Index and anchor.** As above. Nothing large is fetched before the anchor is confirmed.
2. **Manifests.** Fetched by hash, at most 16 MiB each. The directory manifest must be
   version 3 or 4 and its block number, hash, state root, chain ID and genesis hash must equal
   the trusted ones. File names must pass the existing allowlist and be unique. At most
   65,536 files. Chunk counts must match file lengths. The sum of all lengths is computed
   with overflow checks and must not exceed `--max-size-gb`, 1024 by default.
3. **Disk space.** The rebuilt databases exist beside the archive for a while. The client
   requires free space for the bytes still to download, plus the size of the archive again,
   plus 5 percent and 1 GiB. It checks before downloading and again before rebuilding.
   Running out later is an ordinary error that leaves the archive for a retry.
4. **Download.** 16 workers by default (`--jobs`, at most 64), each holding one chunk in
   memory. A worker fetches a chunk, or the object for it, checks length and SHA-256, decodes it,
   and writes the chunk at its offset in the archive file. Nothing unverified reaches the disk.
   Written data is synced all the time, so that little of it is left at the end.
5. **Rebuild**, described below.
6. **Publish.** Sync files and directories, reopen the result with the strict read-only
   mount and compare its head with the anchor, then rename it to the destination with
   `RENAME_NOREPLACE`. The archive is deleted afterwards.

### Resuming

The staging directory sits next to the destination as `.ethrex-clone-download-<name>`, where
`<name>` is the destination's name. It is mode 0700 and holds a lock file that allows one
process at a time, and a file naming the manifest. After taking the lock the client checks
that the lock file on disk is still the one it opened.

On restart the client looks there **before** choosing an entry. If the recorded manifest is
still in the index, confirmed and young enough, it continues that one even when a newer
snapshot exists. Otherwise it says why and stops. `--discard-partial` always deletes the old archive, forgets
rejected snapshots and starts with the newest entry. A daily publication therefore
never throws away a day of downloading, and old archives do not pile up.

To continue, the client hashes each chunk range already in the archive and fetches
only those that do not match. There is no separate progress file to trust or repair. The
cost is reading the archive once, a few minutes for a Mainnet snapshot.

Files are opened without following links, and an existing staging path that is not a
directory owned by the user is refused. The rebuilt database is always started afresh. If a
crash hits between publishing and deleting the archive, the next run finds the destination in
place and only removes the leftovers. A marker written before publishing holds the identity of
the new directory, so another directory at the destination is never mistaken for it.

### Failures

| Event | Response |
|---|---|
| Timeout, connection error, 408, 429, 5xx | Retry the chunk up to 8 times. Exponential delay with jitter from 0.5 s to 30 s. `Retry-After` is honoured up to 60 s |
| Wrong length or hash | Same, since a cache or proxy may be at fault. Reported as corruption |
| Slow transfer | Allowed. A request fails after 30 s without data, or when its average falls below 16 KiB/s after the first 30 s |
| 401, 403, 404, other 4xx, redirects | Stop at once with the object name |
| An object with the right hash that does not decode to its chunk | The snapshot is bad: delete it and record it as rejected |
| One chunk out of attempts | Stop all workers, keep the archive, explain how to resume |
| Snapshot removed during a long download | 404 on a chunk. Re-running explains that the snapshot is gone and offers `--discard-partial` |
| Authenticated records missing, or any mismatch with the anchor | Hash the archive again. If a chunk no longer matches, the local disk is at fault: keep the archive so that a retry repairs it. If all match, the snapshot is bad: delete the archive, say which check failed, and record the manifest as rejected so that the next run skips it. The rebuild is tried twice before that, since a passing shortage of memory or file handles can look the same |
| Any other failure while rebuilding, such as a full disk | Keep the archive. Only errors from reading or checking the archive's contents reject it |
| A setting that would place bytecode outside the new datadir (`ETHREXDB_CODE_SLAB_PATH`) | Refuse before contacting anyone |
| Interrupted by a signal or crash | Destination untouched, archive kept |

Connecting may take 10 s. The rate floor means a stalling server holds a worker for at most
about nine minutes per attempt, while a slow but honest link still finishes. At the default
16 workers the floor is about 2 Mbit/s in total. Slower links need a lower `--jobs`.

### Rebuilding

The archive must first pass the existing layout checks (known files only, no links, no
external code path) and its durable block must be `N`. The archive is never opened as a node
store. Its three parts are read separately: the state file, the history files, the code slab.
Before anything walks the state tree, EthrexDB's allocator audit runs. It proves that every
page has exactly one owner, so a crafted tree cannot make a small file take forever to visit.

A fresh pure EthrexDB store is created in `build/` and initialised from the trusted genesis.

- **Headers.** The archive's canonical hashes are loaded into memory, 32 bytes per block, and
  the first and last are replaced by the trusted genesis hash and `H`. Then all headers are
  read in the order they are stored, in parallel. A header is kept if the hash computed from
  its contents is the entry for its number, and its parent hash is the entry before that. If
  one is kept for every number, `H` vouches for them all. The client marks each number it has
  seen and refuses a repeat, because a count alone would let a repeated header stand in for a
  missing one. Anything else in the table is ignored.

  A crafted index file can hold rows out of order, or name the same block of rows thousands of
  times. The ordinary readers do not check for that. The client opens the files in a strict
  mode that does: blocks must follow each other without overlap, hold at most 1 MiB, and
  every row, deleted ones included, must sort after the one before. Looking headers up one by one gave the same guarantee but took six times longer,
  because each lookup
  decodes a block of the index. Checking a trusted capture uses the same scan. The storage getters fill a header's cached
  hash from the database key, so that cached value is never used.
- **Bodies and receipts.** Walk down from `N` while both are present and valid. The first
  block where either is missing or invalid ends the range, and the client reports it. This
  gives an attacker nothing beyond the omission they can already cause, and one damaged old
  receipt does not void a snapshot. Block `N` itself must be complete. The range is written through the function that historical backfill uses, which
  also creates the transaction index and sets the earliest block.
- **State.** The archive's accounts and slots are streamed, sorted and in parallel by
  first byte, into the bulk loader that snap sync uses for its final build. The loader
  ignores the storage roots it is given and computes them, rejects duplicate or unsorted
  keys, resets storage generations, and compares the state root with the header's before it
  writes a valid superblock. It then verifies the written pages.

  This needs a reader that does not exist yet. For each of 256 shards it must offer an
  account iterator and a slot iterator that can be reopened, since the loader reads large
  contracts up to three times. It scans the state tree in bounded key ranges and halves a
  range that spans too many pages. It drops slots whose storage generation differs from the
  account's, because those are leftovers of a destroyed contract.
- **Code.** For every distinct code hash in the accounts, the raw bytecode is read from the
  archive and hashed, and a new code entry is built from those bytes alone.
- **Head.** Mainnet has more than 26 million canonical blocks, and one history transaction
  holds at most a million rows, so the call snap sync uses cannot be reused here. A new storage
  function for unpublished stores writes the canonical rows in bounded batches together with
  the headers. A last small transaction then sets the head and flush marker to `N`, after
  checking that EthrexDB holds exactly that block and root. The store is closed and reopened
  before use, so no cached head survives.

Memory stays bounded: a header record may have 64 KiB, a body 16 MiB and any other record 32 MiB,
checked before loading. The number of transactions in a body and the size of a block's receipts
are held against the gas in the authenticated header before anything is decoded. Write-ahead
logs, which are replayed into memory, may have 512 MiB in total. Batches have fixed sizes, large contracts are streamed, and a crowded
range of accounts is read in several steps. Anyone can create accounts whose hashes are close
together, so crowding must not count against a snapshot. Two structures
grow with the chain: the canonical hashes, about 850 MB for Mainnet, and the set of distinct
code hashes, about 100 MB.

The result is what snap sync would have left behind at pivot `N`. That is deliberate. No
later code path has to know that the data came from a snapshot.

### Catching up

The node starts normally. With a head above genesis it switches from snap to full sync by
itself. The first fork-choice update from the consensus client gives the target, and it
downloads and executes blocks `N+1` onwards from peers, checking each state root. A daily
snapshot leaves about 7,200 blocks plus publishing delay.

If the snapshot is so old that peers no longer serve the bodies, full sync cannot finish.
The age limit guards against this. Witness sync could serve the live head during catch-up
once it has a network source. That is separate work.

## Tests

- Unit: signing against published vectors, manifest limits, retry classification, anchor
  confirmation for Fulu and Gloas responses including missed slots and undelivered payloads.
- A hostile HTTP server: wrong bytes, truncation, oversize, endless and stalled bodies,
  redirects, 429, 5xx, 404, connection resets.
- Hostile snapshots with valid chunks and manifests: changed slot, account, code, header,
  body, receipt; removed records; planted invalid-block, side-chain and tail records;
  external code path. Each must fail, or be absent from the result.
- Resume after a kill at several points, and with a corrupted partial archive.
- Forged jump destinations, and more than a million headers. Pages shared by many branches are
  left to the tests of EthrexDB's allocator audit.
- Crafted index files that hide a missing header or never seem to end.
- Local faults, which must not condemn a good snapshot.
- Signed snapshots: missing, foreign and valid signatures, a signed wrong state, a signed
  unfinished rewind, a leaked page, damaged bytecode, a wrong header or receipt, another
  configuration or data epoch, leftovers of an earlier attempt, and a node that catches up from the result.
- A real node that starts from the result with default settings and catches up from a second
  node over devp2p.
- Publishing against a small S3 server: shared chunks, cleanup over many rounds, a stop after every
  possible write, unreadable indexes and manifests, dry runs.
- Outside this repository's tests: end to end through a local S3 server with signed requests.
- Timing on the generated chain, and on a Mainnet database when one is available.

## Later work

Deltas between snapshots, a logical archive format, several mirrors, BitTorrent and peer
sources, streaming the rebuild while downloading to avoid holding two copies, and Beacon light-client verification that removes trust in a remote beacon node.

## Review record

An independent review of the first draft (2026-12-27) found one blocker, three high, six
medium and nine low issues. All were accepted and are reflected above, except one:

- *Defer S3 request signing* (low): kept. It is about a hundred lines behind the source
  interface, public buckets do not need it, and it lets a publisher test a private bucket
  before opening it. Without it, a real R2 test would require public data.

The suggestion to refuse unknown slot schedules was narrowed. The client cannot recognise a
schedule it does not know, but a wrong slot can only lead to a refusal.

An independent review of signed snapshots and publishing (2026-12-28) found five medium and seven
low issues, most of them reproduced. All were accepted and fixed. A review of the whole branch by a
different model (2026-12-28) found two high, three medium and one low issue, which are fixed as
well: following links in a resumed directory, loading all receipts of a block before measuring
them, two ways to shorten the grace period, and a finished download that was reported as a success
for a request with other options.

An independent review of the implementation (2026-12-27) found one blocker, one high, two
medium and four low issues, most of them reproduced. All were accepted and fixed. The blocker
was a header count that a repeated row could satisfy in place of a missing header. The
published node then lacked a header and refused valid blocks. A recheck closed
it and found two medium and three low issues in the new limits. Those were fixed without
another review. The tests in
`cmd/ethrex/tests/clone_download.rs` replay the reviewer's attacks.
