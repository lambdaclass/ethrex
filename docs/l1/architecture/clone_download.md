# Downloading `ethrex clone` snapshots

Design for bootstrapping an L1 node from a snapshot on Cloudflare R2 or any other
S3-compatible or static HTTP host.

```sh
ethrex clone download https://snapshots.example.org/mainnet ./data/mainnet \
  --network mainnet --beacon-url http://127.0.0.1:5052
ethrex --network mainnet --datadir ./data --authrpc.jwtsecret jwt.hex
```

It builds on the formats in [tooling/clone](../../../tooling/clone/README.md): 8 MiB
chunks named by SHA-256, the version 1 state manifest and the version 3 directory
manifest. Those formats do not change.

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
   slot from the header's timestamp. A timestamp that is not on a slot boundary is refused.
3. It asks the beacon node for the block at that slot. Requirements:
   - the response is marked `finalized: true`;
   - **up to Fulu**: the block's execution payload header has `block_hash == H`, and its
     block number and state root equal the header's;
   - **from Gloas on**: beacon blocks hold only a builder bid. A bid shows the payload was
     promised, not that it was delivered. The client therefore requires the bid's
     `block_hash == H` and also that the next beacon block that exists, itself finalized,
     has a bid with `parent_block_hash == H`.
4. Several `--beacon-url` values may be given. All must confirm. Any error or disagreement
   stops the command.

Up to Fulu the client asks for the blinded block, because some consensus clients drop old
payloads and rebuild them from the execution node, which does not exist yet. It falls back
to the full block endpoint, which is also the one used for Gloas. Mainnet reaches Gloas
with Amsterdam, scheduled in this binary for January 2027, so both paths are needed.

`execution_optimistic: true` is accepted for a finalized block. The node being bootstrapped
is the missing execution client, so the beacon node is necessarily optimistic. Finality
means two thirds of the stake attested to the chain that contains the payload. This is the
same assumption snap sync makes about its pivot.

With `--block-hash`, `H` must equal the operator's value and no beacon node is contacted.
Finality is then the operator's claim.

If the beacon node does not have the block (404, common shortly after checkpoint sync while
it backfills), the command says so and stops before downloading the snapshot.

### What is authenticated, and by what

| Data in the restored node | Source | Authenticated by |
|---|---|---|
| Genesis block, chain configuration | binary or `--network` file | not taken from the snapshot |
| Canonical headers `0..=N` | snapshot | each parent hash, from `H` down to the trusted genesis hash |
| Canonical hashes, block numbers | rebuilt | derived from those headers |
| Accounts and storage slots | snapshot | state root in header `N`, recomputed while building the new state database |
| Merkle nodes and anchors, allocator, page metadata | rebuilt | computed locally from the slots and accounts |
| Contract code | snapshot | `keccak(code) == code_hash` for every code hash in the authenticated accounts |
| Bodies (transactions, ommers, withdrawals) | snapshot | roots in the block's header |
| Receipts | snapshot | receipts root and logs bloom in the block's header |
| Transaction index | rebuilt | derived from the authenticated bodies |
| Head, earliest block, flush markers, schema, code index | rebuilt | written by the normal storage code |
| Node record (`ethrex_storage_meta.json`) | rebuilt | written locally as a `snap` datadir with the trusted chain and genesis |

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
  bytes. Checksums do not help, since an attacker computes them. EthrexDB contains `unsafe`
  code that has not been audited for this. A decoder bug could crash the command or, at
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

## Bucket layout

```text
<base>/index.json        mutable, small, Cache-Control: no-cache
<base>/<sha256>          immutable: chunks, state manifests, directory manifests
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

### Publishing (not built here)

`pack-dir --index` writes `index.json` next to the objects and keeps the newest three
entries. A publisher then uploads objects first, the index last, with any S3 tool. Objects
that no indexed manifest references can be deleted after 48 hours, which leaves running
downloads time to finish. The source node must be stopped, or a copy taken, while packing.

Chunks are shared between snapshots whenever 8 MiB of file content is identical. Sealed
history files should share well. The state file may not, since updates touch pages all over
it. This needs measurement before anyone counts on savings.

### Cost and hosting

At published R2 rates (checked 2026-12-27): storage is $0.015 per GB-month for existing
subscriptions and $0.0185 for new ones from 2027, reads are $0.36 per million, writes are
$4.50 per million, egress is free. For a 171 GB snapshot, the disk use measured after a
Mainnet snap sync on the older storage layout:

| Item | Amount |
|---|---|
| Three snapshots, no sharing | about 513 GB, $7.70 to $9.50 per month |
| One download | about 20,400 reads, under $0.01 |
| One upload | about 20,400 writes, about $0.09 |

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
plain HTTP except to loopback. Redirects are not followed, response decompression is off,
and other hosts are never contacted.

### Steps

```text
index -> pick entry -> confirm anchor -> manifests -> limits and disk space
      -> parallel chunk download, resumable -> open archive read-only
      -> rebuild history, code and state -> compare with anchor -> publish directory
```

1. **Index and anchor.** As above. Nothing large is fetched before the anchor is confirmed.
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
   mount and compare its head with the anchor, then rename it to the destination with
   `RENAME_NOREPLACE`. The archive is deleted afterwards.

### Resuming

The staging directory sits next to the destination as `.ethrex-clone-download-<manifest>`,
mode 0700, with a lock file that allows one process at a time. On restart the client
repeats the anchor check, then hashes each chunk range already in the archive and fetches
only those that do not match. There is no separate progress file to trust or repair. The
cost is reading the archive once, a few minutes for a Mainnet snapshot.

Files are opened without following links, and an existing staging path that is not a
directory owned by the user is refused. The rebuilt database is always started afresh.

### Failures

| Event | Response |
|---|---|
| Timeout, connection error, 408, 429, 5xx | Retry the chunk up to 8 times. Exponential delay with jitter from 0.5 s to 30 s. `Retry-After` is honoured up to 60 s |
| Wrong length or hash | Same, since a cache or proxy may be at fault. Reported as corruption |
| 401, 403, 404, other 4xx, redirects | Stop at once with the object name |
| One chunk out of attempts | Stop all workers, keep the archive, explain how to resume |
| Snapshot removed during a long download | 404 on a chunk. Re-running picks a newer snapshot. Shared chunks are not reused across staging directories in version 1 |
| Authenticated records missing, or any mismatch with the anchor | The chunks matched the manifest, so the snapshot itself is bad. Delete staging and say which check failed |
| Interrupted by a signal or crash | Destination untouched, archive kept |

Connecting may take 10 s and a chunk 120 s, so a stalled server cannot hold a worker
forever.

### Rebuilding

The archive must first pass the existing layout checks (known files only, no links, no
external code path, no unfinished migration or rewind) and its durable block must be `N`.
A fresh pure EthrexDB store is created in `build/` and initialised from the trusted genesis.

- **Headers.** Read in canonical order in batches. Each batch checks numbers, hashes and
  parent links in parallel. The batches must join, start at the trusted genesis hash and
  end at `H`. A wrong header is only certain to be caught at the end of the walk, which is
  fine because the store is private and discarded on failure.
- **Bodies and receipts.** Walk down from `N` while both are present and valid. The first
  block that lacks either ends the range. If a present record is *invalid*, the snapshot is
  rejected. The range is written through the function that historical backfill uses, which
  also creates the transaction index and sets the earliest block.
- **State.** The archive's flat accounts and slots are streamed, sorted and in parallel by
  first byte, into the bulk loader that snap sync uses for its final build. The loader
  computes every storage root and the state root, compares the result with the header's
  state root before it writes a valid superblock, and then verifies the written pages.
- **Code.** Every distinct code hash in the accounts is read from the archive, hashed and
  stored.
- **Head.** Block `N` becomes canonical through the call that snap sync uses to publish its
  pivot.

Memory stays bounded: batches have fixed sizes, large contracts are streamed, and a key
range that holds implausibly many accounts is an error instead of a large allocation.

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
- End to end through a local S3-compatible server, with signed requests, followed by a real
  node that catches up from a second node over devp2p.
- Timing on the generated chain, and on a Mainnet database when one is available.

## Later work

Deltas between snapshots, a logical archive format, several mirrors, BitTorrent and peer
sources, streaming the rebuild while downloading to avoid holding two copies, a publishing
job, and Beacon light-client verification that removes trust in a remote beacon node.
