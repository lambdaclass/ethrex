# Downloading `ethrex clone` snapshots

Design for bootstrapping an L1 node from a snapshot on Cloudflare R2 or any other host that
serves files over HTTP.

```sh
ethrex clone download https://snapshots.example.org/mainnet ./data/mainnet \
  --network mainnet --beacon-url https://beacon.example.net
ethrex --network mainnet --datadir ./data --authrpc.jwtsecret jwt.hex
```

It builds on the formats in [tooling/clone](../../../tooling/clone/README.md): 8 MiB
chunks named by SHA-256, the version 1 state manifest and the version 3 directory
manifest. Those formats do not change.

## Decisions

1. **The snapshot is an archive of candidate records, never a database the node opens.**
   The client reads raw records from the downloaded files, authenticates each one against
   one trusted block hash, and writes them into new databases that it builds itself. Only
   those new databases are published.
2. **Only consensus data crosses over, as raw bytes.** Anything cached or derived (header
   hashes, jump destinations, storage roots, indexes) is computed again. The archive reader
   does not expose such fields, so the importer cannot use one by mistake.
3. **The only trust anchor is a finalized execution block hash** from a synced consensus
   node, or typed in by the operator. Everything else is derived from it or from the genesis
   built into the binary.
4. **An interrupted download is finished before a newer snapshot is considered.**
5. **Version 1 publishes full daily snapshots and keeps the latest three.** No deltas.
6. **The source is an interface with one operation, "get this object, at most this many
   bytes".** Version 1 has one implementation, anonymous HTTP.

Decision 1 is the important one. The existing `restore-dir` checks a directory and then
uses it. That suits a trusted local capture, but its documented gaps (receipts, history
metadata, stored Merkle anchors) would be open doors when the bytes come from a stranger.
Checking every field of a hostile database is a list that is never finished. Rebuilding
needs only a list of what is copied.

## Trust model

### Parties

| Party | Trusted for |
|---|---|
| ethrex binary | Everything, including genesis and the fork schedule of named networks |
| Consensus node at `--beacon-url` | Which execution blocks are finalized. Its own checkpoint sync is subject to weak subjectivity |
| Operator, when passing `--block-hash` | That this hash is a finalized block of the right chain |
| Snapshot publisher, bucket, CDN, network path | Nothing |

HTTPS to the snapshot host protects privacy. Integrity does not depend on it. The beacon
connection does carry trust, so `--beacon-url` accepts plain HTTP only for loopback
addresses unless `--allow-insecure-beacon` is given.

### Obtaining the anchor

Snapshots are hours old, so the client must ask about a specific past block, not the
latest finalized one. The bucket says which block to ask about and at which slot. That is a
question, not an answer: a lie produces a "no".

1. The index entry carries the RLP header of the snapshot block and a beacon slot. The
   client computes `H = keccak(header)`. Number, state root, receipts root and timestamp are
   read from that header, and are exactly as trustworthy as `H`.
2. It asks the beacon node for the block at that slot and requires all of the following. No
   slot arithmetic is needed, because only a match with `H` counts.
   - The response has `finalized: true`. A missing field counts as false.
   - **Up to Fulu**, the execution payload header has `block_hash == H`, and its block number
     and state root equal the header's.
   - **From Gloas on**, beacon blocks hold only a builder bid. A bid shows the payload was
     promised, not that it was delivered. The client requires the bid's `block_hash == H`
     and then walks forward to the next beacon block that exists. That block must be
     finalized and its bid must have `parent_block_hash == H`.
3. Several `--beacon-url` values may be given. All must confirm.

The fork schedule in the binary, applied to the header's timestamp, selects the rule, and
the response's `version` must agree. Up to Fulu the client asks for the blinded block, because
some consensus clients drop old payloads and rebuild them from the execution node. It falls
back to the full block endpoint, which is also the one used for Gloas. Mainnet reaches Gloas
with Amsterdam, scheduled in this binary for January 2027, so both rules are needed.

Each entry has one of three outcomes:

| Outcome | Causes | Response |
|---|---|---|
| Confirmed | All beacon nodes meet every requirement | Use this entry |
| Not usable | Not finalized yet, another block at that slot, or a Gloas payload that was never delivered | Report it and try the next entry |
| Unknown | 404 (missed slot, or the node lacks the block), timeout, server error, malformed or oversized response, or beacon nodes that disagree | Stop and explain. Never treated as a "no" |

Beacon responses are limited to 64 MiB and 30 s. The walk for the next Gloas block covers at
most 64 slots, treats a 404 as a missed slot, and ends as unknown if it finds nothing. A
404 there cannot create a false confirmation, since a matching bid is still required.

`execution_optimistic: true` is accepted for a finalized block. Finality means two thirds of
the stake attested to the chain that contains the payload. This is the same assumption snap
sync makes about its pivot.

With `--block-hash`, the client uses the entry whose `H` equals the operator's value and
contacts no beacon node. Finality is then the operator's claim.

### Which beacon node to use

The beacon node must already be synced and must serve the block at the snapshot's slot. A
new consensus client is usually **not** suitable. Lighthouse, for example, stops processing
range sync while its execution client is offline and backfills old blocks only once it
counts as synced. Paired with an execution client that is still being bootstrapped, it may
never obtain the block. The documented choices, in order:

1. a synced beacon node that the operator runs or already trusts, for example the provider
   used for checkpoint sync, if it serves blocks by slot;
2. two or more independent public beacon APIs, all of which must agree;
3. `--block-hash`, copied from a source the operator trusts.

The command confirms the anchor before any large download, so a wrong choice costs seconds.
Documentation may name a consensus client as working without an execution client only after
a test has shown it.

### What is authenticated, and by what

| Data in the restored node | Source | Authenticated by |
|---|---|---|
| Genesis block, chain configuration | binary or `--network` file | not taken from the snapshot |
| Canonical headers `0..=N` | snapshot | hash of the raw bytes and each parent link, from the trusted genesis hash up to `H` |
| Canonical hashes, block numbers | rebuilt | derived from those headers |
| Accounts and storage slots | snapshot | state root in header `N`, recomputed while building the new state database |
| Storage roots, Merkle nodes and anchors, allocator, page metadata | rebuilt | computed locally from the slots and accounts |
| Contract bytecode | snapshot | `keccak(code) == code_hash` for every code hash in the rebuilt accounts |
| Jump destinations, code length | rebuilt | computed from the bytecode |
| Bodies (transactions, ommers, withdrawals) | snapshot | roots in the block's header |
| Receipts | snapshot | receipts root and logs bloom in the block's header |
| Transaction index | rebuilt | derived from the authenticated bodies |
| Head, earliest block, flush markers, schema, code index | rebuilt | written by storage code |
| Node record (`ethrex_storage_meta.json`) | rebuilt | written locally, see [Node record](#node-record) |

Jump destinations show why decision 2 matters. Without a code slab, a code row holds the
bytecode followed by a precomputed bitmap that `code_hash` does not cover. A forged bitmap
beside genuine bytecode passes a hash check and makes the node execute that contract
wrongly. Stored header hashes are similar: the usual getters fill a header's cached hash from
the database key, so comparing it with that key proves nothing.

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
  bytes. Checksums do not help, since an attacker computes them. The chain history parsers
  forbid `unsafe` code. EthrexDB contains some, mostly in its `io_uring` layer, which the
  client avoids by reading the archive with ordinary POSIX I/O. The rest has not been audited
  for this use. A decoder bug could crash the command or, at worst, run code as the user
  running it. Decoding happens in the short-lived `clone` process, not in the node, and only
  after the anchor is confirmed. Operators should run it as an unprivileged user. A later
  logical format (sorted accounts and slots, length-prefixed records) would remove most of
  this exposure.
- **Frame transaction receipts** (EIP-8141, on no scheduled network) hold fields that the
  receipts root does not cover. A block containing one ends the usable history range
  instead of being imported.
- **Execution is not repeated.** The client does not re-execute blocks up to `N`. Like snap
  sync, it relies on consensus having finalized a valid chain.

### What an attacker can do

| Controls | Can | Cannot |
|---|---|---|
| Bucket, index and manifests | Refuse service. Serve old, slow or useless data. Waste bandwidth, time and disk up to the announced size, which the client limits before downloading. Leave out old bodies and receipts. See client addresses. Try to exploit a decoder bug | Change state, code, headers, bodies, receipts or lookups in the published node. Choose the anchor. Set node configuration or peers. Make the node reject valid blocks through planted records. Write outside the staging directory |
| Network path to the bucket | The same, if HTTPS is off or broken | The same |
| Consensus node | Make the client accept a chain of the attacker's making. Proof-of-stake headers carry no proof of their own | |

A pinned `--manifest <id>` from a channel the operator trusts limits decoder exposure to
that publisher's bytes. It is optional and does not replace the anchor.

## Bucket layout

```text
<base>/index.json        mutable, small, Cache-Control: no-cache
<base>/<sha256>          immutable: chunks, state manifests, directory manifests
```

Object names stay flat so `pack-dir` output can be uploaded unchanged.

```json
{"version": 1,
 "snapshots": [{"manifest": "<sha256>", "header": "0x<rlp>", "slot": 16000000,
                "bytes": 183600000000, "history_from": 24000000}]}
```

The index is a discovery hint. Unknown fields are rejected, the file is limited to 1 MiB
and 64 entries. `bytes` and `history_from` are shown to the user and never relied on.
Entries are tried by header number, newest first. `--manifest` selects one entry.

### Publishing

Uploading is left to any S3 tool. Two commands prepare the files:

- `pack-dir --entry <file>` also writes the header, manifest ID, size and first usable
  history block. To find that block it runs the same body and receipt checks as the client,
  so a source with a bad old receipt is described correctly instead of failing later.
- `ethrex clone index <index.json> <entry> --beacon-url <url>` finds the slot, confirms the
  anchor with the client's own code, adds the entry and keeps the newest three. It refuses a
  block that is not finalized, and can simply be run again later.

The order is: upload objects, check that every object of the new manifest exists, then upload
the index. The source node must be stopped, or a copy taken, while packing.

An object may be deleted 48 hours after the last index that referenced it was replaced, not
48 hours after it was uploaded. A publisher skips uploading chunks that already exist, so
cleanup and publication must not run at the same time. Otherwise cleanup could delete an old
chunk that the new snapshot has just reused.

Chunks are shared between snapshots whenever 8 MiB of file content is identical. Sealed
history files should share well. The state file may not, since updates touch pages all over
it. This needs measurement before anyone counts on savings.

### Cost and hosting

At published R2 rates (checked 2026-12-27): storage is $0.015 per GB-month for existing
subscriptions and $0.0185 for new ones from 2027, reads are $0.36 per million, writes are
$4.50 per million, egress is free. The example uses 171 GiB (about 184 GB), the disk use
measured after a Mainnet snap sync on the older storage layout:

| Item | Amount |
|---|---|
| Three snapshots, no sharing | about 551 GB, $8.26 to $10.19 per month |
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
either `index.json` or 64 lowercase hex digits. The caller checks hashes, so a signed S3,
BitTorrent, peer-to-peer or multi-mirror source can be added without touching verification.

The HTTP source sends `GET <base>/<name>` without credentials. Redirects are not followed,
response decompression is off, and other hosts are never contacted. This covers R2 and other
S3-compatible buckets with public read access. Private buckets need request signing, which
is left for later.

### Steps

```text
partial download or index -> pick entry -> confirm anchor -> manifests
      -> limits and disk space -> parallel chunk download, resumable
      -> open archive read-only -> rebuild headers, state, code, bodies and receipts
      -> commit head -> reopen and compare with anchor -> publish directory
```

1. **Choose a snapshot.** A partial download comes first, see [Resuming](#resuming).
   Otherwise the index is read. Nothing large is fetched before the anchor is confirmed.
2. **Manifests.** Fetched by hash, at most 16 MiB each. The directory manifest must be
   version 3 and its block number, hash, state root, chain ID and genesis hash must equal
   the trusted ones. File names must pass the existing allowlist and be unique. At most
   65,536 files. Chunk counts must match file lengths. The sum of all lengths is computed
   with overflow checks and must not exceed `--max-size-gb`, 1024 by default.
3. **Disk space.** The rebuilt databases exist beside the archive for a while. The client
   requires free space for the bytes still to download, plus the size of the archive again,
   plus 5 percent and 1 GiB. It checks before downloading and again before rebuilding.
   Running out later is an ordinary error that leaves the archive for a retry.
4. **Download.** 16 workers by default (`--jobs`, at most 64), each holding one chunk in
   memory. A worker fetches a chunk, checks length and SHA-256, and writes it at its offset
   in the archive file. Nothing unverified reaches the disk.
5. **Rebuild**, described below.
6. **Publish.** Sync files and directories, reopen the result with the strict read-only
   mount and compare its head and genesis with the trusted ones, then rename it to the
   destination with `RENAME_NOREPLACE`. The archive is deleted afterwards.

### Resuming

The staging directory sits next to the destination as `.ethrex-clone-download-<manifest>`,
mode 0700. It holds a lock file, a copy of the index entry, the archive and `build/`.

A new run looks for staging directories before it reads the index. If there is one that is
not marked as rejected, it continues that snapshot, provided the anchor is confirmed again
and is within the age limit.
The snapshot need not be in the index any more, since its objects outlive the entry by 48
hours. Without this rule, a snapshot published between two runs would restart a download of
184 GB from zero.

If the partial download can no longer be used, the client says why and stops.
`--discard-partial` deletes it and starts with the newest snapshot. If there are several,
`--manifest` selects one. Nothing is deleted without being asked for.

The client then hashes each chunk range already in the archive and fetches only those that do
not match. There is no separate progress file to trust or repair. The cost is reading the
archive once, a few minutes for a Mainnet snapshot. The rebuilt database is always started
afresh.

Files are opened without following links, and an existing staging path that is not a
directory owned by the user is refused. After taking the lock, the client checks that the
locked file is still the one at that path, since another process may have finished and
removed the directory in between. A crash after the final rename can leave the archive
behind. The next run finds that the destination exists, stops, and names the leftover.

### Failures

| Event | Response |
|---|---|
| Timeout, connection error, 408, 429, 5xx | Retry the chunk up to 8 times. Exponential delay with jitter from 0.5 s to 30 s. `Retry-After` is honoured up to 60 s |
| Wrong length or hash | Same, since a cache or proxy may be at fault. Reported as corruption |
| 401, 403, 404, other 4xx, redirects | Stop at once with the object name |
| One chunk out of attempts | Stop all workers, keep the archive, explain how to resume |
| Snapshot removed during a long download | 404 on a chunk. Keep the archive and point to `--discard-partial`. Shared chunks are not reused across staging directories in version 1 |
| Required record missing or invalid, or any mismatch with the anchor | Hash the archive again. See below |
| Interrupted by a signal or crash | Destination untouched, archive kept |

A failed authentication has two possible causes, and hashing the archive again separates
them. If a chunk no longer matches, the local disk is at fault: keep the archive, and the
next run repairs it. If every chunk matches, the snapshot itself is bad: delete the archive
but leave a `rejected` file with the reason, so that later runs skip this manifest instead
of downloading it again.

**Timeouts** are based on progress, not on total time, so slow links work. Connecting may
take 10 s. A transfer fails after 30 s without a byte, or if it averages less than 8 KiB/s
over a minute. After a timeout the client halves the number of active workers, down to one,
and adds one back after every 32 successful chunks. The command shows its rate and estimated
time left, so the operator can give up on a host that is merely slow.

### Rebuilding

The archive must first pass the existing layout checks (known files only, no links, no
external code path, no unfinished migration or rewind). It is then opened by a reader that
returns raw bytes, not by `Store`. The allocator audit runs before anything walks the state
tree. It proves that no page is reachable twice. Without it, a small file whose branches
share children could keep the client busy practically forever. The archive's durable block
must be `N`.

A fresh pure EthrexDB store is created in `build/` and initialised from the trusted genesis.
The steps run in this order, so that later ones can rely on authenticated data:

1. **Headers.** Read in canonical order in batches of at most 10,000 headers or 64 MiB. For
   each header the client hashes the raw bytes and checks number and parent link. Batches are
   checked in parallel but written in order. They must join, start at the trusted genesis
   hash and end at `H`. Each batch also writes its canonical hash rows, so no list of all
   hashes is held in memory. A wrong header is only certain to be caught at the end of the
   walk, which is fine because the store is private and discarded on failure.
2. **State.** Flat accounts and slots are streamed, sorted and in parallel by first byte,
   into the sharded bulk loader that snap sync uses for its final build. Slots from an older
   incarnation of an account are skipped. The loader computes every storage root and the
   state root, compares the result with header `N` before it writes a valid superblock, and
   verifies the written pages.
3. **Code.** Code hashes are listed from the *rebuilt* state, so their number is that of the
   real chain and not of the attacker's choosing. For each one the client reads the bytecode,
   checks its hash and stores a `Code` built from those bytes.
4. **Bodies and receipts.** Walk down from `N`. The first block that lacks either, or holds
   an invalid or undecodable one, ends the range. An invalid old record is no worse than a
   missing one, which a publisher could always arrange, so it does not reject the snapshot.
   Block `N` itself must be complete and valid. The range is written through the function
   that historical backfill uses, which also creates the transaction index and sets the
   earliest block.
5. **Head.** One small transaction makes `N` the head, see below.

Memory stays bounded: batches have fixed sizes, large contracts are streamed, and a key
range that holds implausibly many accounts is an error instead of a large allocation. The
largest remaining structures are the set of distinct code hashes and the audit's page
bitmap, one bit per 4 KiB page.

The result is what snap sync would have left behind at pivot `N`. That is deliberate. No
later code path has to know that the data came from a snapshot.

### Committing the head

The call that snap sync uses to publish its pivot cannot be used here. It writes every
canonical hash since genesis in one transaction, and the pure-Rust history store refuses
more than 1,000,000 operations per batch. On a generated chain it succeeds with 1,000 blocks
and fails with 1,000,100. Mainnet has more than 26 million.

Atomicity over all rows is not needed, because canonical rows above the recorded head are
ignored. The import therefore writes the rows with the headers, while the head is still
genesis, and finishes with a new storage function that commits a fixed number of
operations. It checks that:

- the store has no head above genesis;
- the canonical row for `N` holds `H`, and the stored header hashes to `H`;
- the durable EthrexDB block is `N`, `H` with the header's state root;
- the body of `N` is present, since startup rewinds a head without one.

It then writes the latest block number and the flush marker together. Safe and finalized
pointers stay unset, as after snap sync, until the consensus client supplies them. The caller
syncs the history WAL and only then completes the pivot installation, in the same order as
snap sync.

A probe of this sequence with 1,000,100 blocks passed the strict read-only mount, the full
history check and startup reconciliation, which reported the head in sync.

The function is for private stores that no node has opened. Some readers in a running node do
not apply the head bound, so snap sync cannot adopt the same split without checking them.

### Node record

The record decides whether a later start keeps, refuses or resets the directory, so it must
be what the node itself would have written:

- **Epoch.** Resolved by the node's own storage policy code, from `ETHREX_DATA_EPOCH`, the
  configuration file or the compiled default, in that order. The `ethrex` binary passes the
  result to the clone library.
- **Mode.** `snap`, since the directory lacks historical state like any snap-synced one.
  Automatic resets that apply to snap datadirs therefore apply here too, even if the
  publisher's node was a full-sync one. The command prints this when it finishes.
- **Chain ID and genesis hash.** The trusted ones.

### Catching up

The node starts normally. With a head above genesis it switches from snap to full sync by
itself. The first fork-choice update from the consensus client gives the target, and it
downloads and executes blocks `N+1` onwards from peers, checking each state root. A daily
snapshot leaves about 7,200 blocks plus publishing delay.

If the snapshot is so old that peers no longer serve the bodies, full sync cannot finish.
The age limit guards against this. Witness sync could serve the live head during catch-up
once it has a network source. That is separate work.

## New code outside the clone tool

The rebuild needs three additions. They should be built and measured first, since the rest
depends on them.

1. **Range visitor in EthrexDB.** The existing streaming visitors push entries for a whole
   tree or subtree. The bulk loader pulls accounts by shard and may open the slots of a large
   contract up to three times. A version that takes a key range, skips subtrees outside it
   and lets the callback stop early covers both, with a bounded channel between the visitor
   and the loader. `migrate_to_v6` already joins the two in this way, but it collects all
   slots of a contract in memory, which a hostile archive could exploit.
2. **Raw archive reader in `ethrex-storage`.** It returns canonical hashes, header, body and
   receipt bytes, bytecode without its bitmap, and flat accounts and slots. It opens history
   through the existing read-only snapshot and state with POSIX I/O.
3. **Import writers in `ethrex-storage`.** The header batch with canonical rows, and the
   final head commit.

## Tests

- Unit: manifest limits, retry classification, worker reduction, and every row of the anchor
  outcome table for Fulu and Gloas responses, including missed slots, undelivered payloads
  and a missing `finalized` field.
- A hostile HTTP server: wrong bytes, truncation, oversize, endless and stalled bodies, a
  slow but steady body that must succeed, redirects, 429, 5xx, 404, connection resets.
- Hostile snapshots with valid chunks and manifests: changed slot, account, code, header,
  body, receipt; a forged jump destination bitmap beside genuine bytecode; a header stored
  under another hash; a state tree with shared pages; removed records; planted invalid-block,
  side-chain and tail records; external code path. Each must fail, or be absent from the
  result. An invalid old receipt must only shorten the history.
- **More than 1,000,000 headers**, through publication and node startup. A small chain does
  not exercise the batch limit.
- Resume after a kill at several points, with a corrupted partial archive, and with a newer
  snapshot published in between.
- A rejected snapshot is not downloaded twice. A damaged local archive is repaired.
- Node record: first start with the default epoch, with `ETHREX_DATA_EPOCH` set, and with
  automatic reset enabled must keep the directory.
- Anchor confirmation against each major consensus client, synced and freshly
  checkpoint-synced, before the documentation recommends any of them.
- End to end through a local HTTP server, followed by a real node that catches up from a
  second node over devp2p.
- Timing and peak memory on the generated chain, and on a Mainnet database when one is
  available.

## Later work

- S3 request signing for private buckets.
- Accepting a beacon node that has only its latest finalized block, as after checkpoint
  sync, by linking that block back to `N` through headers from peers. Headers are
  hash-linked, so their source needs no trust.
- Beacon light-client verification, which removes trust in a remote beacon node.
- Deltas between snapshots, a logical archive format, several mirrors, BitTorrent and peer
  sources, and a publishing job.
- Streaming the rebuild while downloading, to avoid holding two copies.
