# Instant Boot for Linux L1

Instant Boot runs a **non-producing follower** while downloading a signed
EthrexDB v6 checkpoint. Use the default Linux build with EthrexDB, the managed
code slab, and an independent, finalized execution checkpoint. The node uses
full sync and creates its own disposable data directory. Keep the work path
on a private local filesystem separate from live databases and published files.

**Keep validators and production traffic off this follower.** The publisher
authenticates the pages. Before the local audit, an execution result depends on
that publisher's honesty. So the follower executes blocks and follows the head,
but answers SYNCING to the consensus client. Ordinary reads and
state queries are provisional. A bad signature or checkpoint prevents startup.
Execution failures that could be caused by a bad parent state trigger shutdown
without recording the block as invalid. Use a trusted consensus source.

## Publish

Stop the source writer. Use the network directory containing ethrexdb.dat.
Keep the unencrypted Ed25519 signing key offline and outside the objects
directory. Reuse the same key for subsequent releases.

```sh
umask 077
openssl genpkey -algorithm ed25519 -out /private/publisher.pem
ethrex clone pack-instant /data/mainnet /exports/objects --signing-key /private/publisher.pem
```

Distribute the printed public key and manifest ID through a trusted channel.
Serve the objects unchanged from an absolute local directory or over HTTPS.
The server must support byte ranges on .pack files and return 206. Redirects
are disabled. The key signs the manifest ID, chain configuration, data epoch
and first available history block. BLAKE3 authenticates the manifest, maps of
up to 1,024 entries and each compressed and decoded 64 KiB chunk. Each final
chunk can be shorter. Code lookups also check Keccak against the requested hash.

## Follow

Create a settings file using your own values. The manifest and public key
are lowercase hex without a prefix. Obtain the block hash and state root
independently of the publisher. The genesis hash and checkpoint hashes use
0x-prefixed lowercase hex. Set history_from to the earliest block whose
body and receipts you require through the checkpoint. Zero requests all history.
max_bytes limits the sum of uncompressed files. Budget additional space for
the moving fork, a second history and code copy, and a full rebuilt database
with indexes. The cache remains after publication.

```json
{
  "source": "https://snapshots.example.org/objects",
  "work": "/data/instant",
  "manifest": "<64 hex digits>",
  "trusted_key": "<64 hex digits>",
  "anchor": {
    "chain_id": 1,
    "genesis_hash": "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3",
    "checkpoint": {
      "block_number": 26723627,
      "block_hash": "0x<64 hex digits>",
      "state_root": "0x<64 hex digits>"
    }
  },
  "history_from": 0,
  "max_bytes": 4000000000000
}
```

Set ETHREX_DATA_EPOCH to the signed epoch when present. Leave the environment
and storage.self_heal.data_epoch unset for snapshots without an epoch.

```sh
ethrex --network mainnet --instant-boot settings.json --authrpc.jwtsecret jwt.hex
```

The follower loads the checkpoint and up to 256 ancestors, then reads through
EthrexDB's PageStore. Older history may be unavailable during hydration.
Reorgs above the checkpoint use a private overlay. Restarting loses that fork
and starts from the pinned checkpoint. If the checkpoint itself is no longer
canonical, stop and select a new trusted checkpoint.

## Check progress and cut over

Query eth_instantBootStatus over JSON-RPC with no arguments. It reports
phase, checkedChunks, totalChunks, downloadedBytes, failures, error and
productionAllowed. With metrics enabled, use ethrex_instant_boot_phase,
ethrex_instant_boot_checked_chunks, ethrex_instant_boot_total_chunks,
ethrex_instant_boot_downloaded_bytes and ethrex_instant_boot_failures.

| Phase | Gauge | Meaning |
| --- | ---: | --- |
| Hydrating | 1 | Signed chunks are being checked and synced in groups. |
| Verifying | 2 | Local audit, canonical history import and native database rebuild are in progress. |
| Verified | 3 | The audited checkpoint is ready for a separate start. |
| Failed | 4 | Check the reported integrity failure and the trusted inputs before restarting. |

Transient failures retry with a delay up to 60 seconds. Restore missing objects
or free space without deleting the cache. Restarting reauthenticates even a
cached manifest. A bitmap or phase file alone never authorizes production.
While following, forkchoice still applies valid heads with payload attributes
before rejecting the build. Payload retrieval, building, bundle quotes and
eth_simulateV1 remain disabled even when the phase reaches Verified.

The audit checks the downloaded state root and allocator, validates canonical
history and code, rebuilds the native database, scrubs the result against the
trusted checkpoint and syncs it before a no-replace rename. Before that rename,
the node writes a fresh Instant Boot verification record next to the native
database. No follower checks carry over. The native rebuild does not run
`audit_merkle`, so the restarted node must complete all four checks of the
[verification gate](verification_gate.md), including State. The hydration
phase `Verified` alone never enables block production.

Stop the follower, then start from the published directory using the same
network and epoch.
If interrupted just after the rename, Instant Boot refuses a second publication.
Use only the published directory. Never start from a hidden scratch directory.

```sh
ethrex --network mainnet --datadir "/data/instant/$MANIFEST/verified" --authrpc.jwtsecret jwt.hex
```

Wait for the new node to catch up and the verification gate to open before
resuming validator duties. Keep the checkpoint recent to minimize replay time.

## Supervising a follower from auto sync

The typed API is available for integration. Auto selection remains separate.
Call `instant::prepare_candidate` on a blocking thread after applying local
trust, freshness and download policy. Pass the selected header, the exact
epoch allowed for that snapshot, the manifest digest and publisher key.
The reader checks the signature and manifest again, including when offline.
The publisher's finality flag is selection evidence only.

Use `Session::directory` and `Session::follower` together. Subscribe with
`Session::status` and copy the current value before waiting for changes.
The watch channel retains the latest status. It can coalesce events, so
the foreground failure counter and latest foreground issue survive progress
by the background worker. Use `Status::issue_after` with the local verification
budget. Slow verification alone does not indicate source failure.

- A source error can be temporary. Apply a stall budget before falling back.
- Preserve the cache on local resource errors. Restarting with the same
  manifest rechecks each chunk before reuse.
- A rejected candidate failed a trust or policy check. A corrupt signed image
  must never be reused as a trusted fallback.
- To abandon a session, stop admitting work, request cancellation, drain
  the node and drop all follower handles. Call `join` on a blocking thread.
  Active database checks must return before the worker can exit. Dropping the
  session alone does not wait for completion.
- Check the join result before switching. A rename can win the race with
  cancellation. An error means the caller cannot assume a clean handoff.
  Even a verified directory needs separate consensus and production checks.
