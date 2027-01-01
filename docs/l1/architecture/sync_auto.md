# How a node chooses its first sync

`--syncmode auto` is the default. A node with a fresh datadir starts from a signed
[clone snapshot](./clone_download.md) if a trusted source is configured and that is clearly faster.
Otherwise it uses snap sync, exactly like `--syncmode snap`. No source is built in, so without
settings nothing changes.

```sh
ethrex --network mainnet --authrpc.jwtsecret jwt.hex \
  --snapshot.url https://snapshots.example.org/mainnet \
  --snapshot.key <64 hexadecimal digits>
```

```toml
[sync.snapshot]
url = "https://snapshots.example.org/mainnet"
key = "<64 hexadecimal digits>"
beacon_urls = []        # optional
max_age_hours = 24      # default
snap_sync_seconds = 900 # optional, instead of the built-in estimate
trustless = false       # true: never start from a snapshot
```

## The decision

Each step can only lead to snap sync or to the next step. The node logs its decision with the reason,
or with the estimate.

1. **A fresh datadir.** It holds nothing but what an operator puts there, such as the node key. A node that has ever
   synced here, also partly, never looks for a snapshot again.
2. **Trust.** `--snapshot.url` and `--snapshot.key` are set, `--trustless` is not.
3. **Preflight.** The newest snapshot with a valid signature by that key is taken if its chain
   configuration (genesis, chain ID, forks) and data epoch fit, its block is final, it is at most
   `--snapshot.max-age` hours old, there is room for it, and the file system can replace the datadir
   in one step. All of this has to be done within ten seconds.
4. **Speed.** For at most four seconds the node downloads chunks as fast as a clone would. It
   compares
   - clone: missing bytes / measured speed + 0.41 s per GB to open and sync the files and to start + 64 ms
     for each block since the snapshot,
   - snap sync: 91 s + 9.2 s per GB of snapshot, or `--snapshot.snap-sync-seconds`.

   It clones if that needs at most 80% of the time of a snap sync.
5. **Download.** The checks of a signed snapshot run at the same time, see [Signed
   snapshots](./clone_download.md#signed-snapshots). Fetching is given up when snap sync would have
   been faster in total.
6. **Start.** The node starts as soon as the files are complete and synced and the state is checked. What else has
   not been checked by then is checked behind the [verification gate](./verification_gate.md): until all checks have passed, the
   node answers `SYNCING` and builds nothing. If one fails, it stops, deletes the data and uses snap sync.

`--instant-boot` is a separate, explicit choice and comes before all this.

Both count until the node follows the chain. The checks that open the gate come on top in either case. The
constants were measured on Mainnet on one machine (32 threads, NVMe, 1 Gbit/s): 78 s from the last chunk of a
191 GB snapshot to a running node with 128 blocks replayed, 64 ms per missing block, and 1,844 s for a snap
sync that its link limited. With compressed snapshots (108 GB), a clone of Mainnet wins at 1 Gbit/s. Snap sync
gains from faster links. Small machines were not measured: they need longer to start and for the checks, and
also for a snap sync. Set `--snapshot.snap-sync-seconds` if you have measured it.

## Meanwhile

The download takes minutes, and a start needs more than the database: a consensus client that is at the head, peers,
and the blocks since the snapshot. None of that needs the state. So a small node in the same process prepares it
(`cmd/ethrex/early_start.rs`). It has the node's key and ports, and in memory the genesis block. It is a node in snap
sync whose sync never begins, so it cannot execute, choose or build a block.

- It opens the engine API, but not the public RPC ports. Well-formed payloads and forkchoice updates are answered with
  `SYNCING`, as by any node in snap sync. With that a consensus client can sync to the head. Of the `eth_`
  methods on that port, only those that need no state are served. `eth_call`, simulations and the like are refused.
- It looks for peers, and keeps those that it found for the start.
- It fetches the blocks between the snapshot and the head that the consensus client has named, and keeps the ones that
  the consensus client sends: together at most 8,192 blocks and 1 GiB as RLP, in memory. What peers send follows from the
  hash of the head, so they cannot send others.

When the datadir is in place, the small node closes its P2P ports. Its engine API stays open until the node has opened
the database and needs the address. Then the node gets the head of the last forkchoice update, and the blocks that lead
to it. Without one, or if a request did not end in time, it gets nothing and waits for the next update. It executes the
blocks like any others, and it vouches for nothing before the [verification gate](./verification_gate.md) opens. If they
do not reach down to the snapshot, it fetches the rest from peers. If anything of this fails, the start only takes longer.

## Finality

`ethrex clone download` asks a beacon node, but at the first start there usually is none that has
synced. So the publisher's statement says whether its own node knew the block to be final, and that
word is enough here. With `--snapshot.beacon-url` all given beacon nodes have to confirm the block
instead. If the block were not on the consensus client's chain, the node could not follow it and would have to be
started again with an empty datadir and `--trustless`.

## Failures and interruptions

Everything happens in `.ethrex-clone-download-<name>` next to the datadir, which only its owner can
enter. The finished database replaces the datadir with one exchange of two directories. The node key
and other files are copied before, and open sockets move after it. The lock file stays the same file,
so the datadir is locked all the time. A node that is told to stop allows no exchange any more, since
its lock ends before its threads do. So at any moment the datadir is either as it was or complete.

| Event | Then |
|---|---|
| The source fails, a chunk is missing or wrong, a check fails, the disk is full, or it takes too long | A warning with the reason. The staging directory is deleted and snap sync starts |
| The process is stopped or killed during the download or the checks | The next start decides again, and what is there already counts. A snapshot that is too old by then is replaced by the newest |
| Killed after the exchange, or after snap sync has begun | The datadir holds a database, so it is used. Leftovers are deleted |
| Restarted with `--trustless`, another `--syncmode` or without a source | Leftovers are deleted |
| A directory of that name was not made by `auto`, or holds anything unknown | It is left alone, and snap sync starts |

The node opens its public RPC ports after a clone, not during it. Health checks need enough time for the download.
