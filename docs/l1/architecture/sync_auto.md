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
   - clone: missing bytes / measured speed + 1.5 s per GB and 18.7 s per GB divided by the threads for checks and
     opening (2 s per GB with 32 threads) + 64 ms for each
     block since the snapshot,
   - snap sync: 91 s + 9.2 s per GB of snapshot, or `--snapshot.snap-sync-seconds`.

   It clones if that needs at most 80% of the time of a snap sync.
5. **Download.** The checks of a signed snapshot run at the same time, see [Signed
   snapshots](./clone_download.md#signed-snapshots). Fetching is given up when snap sync would have
   been faster in total.
6. **Start.** The node starts as soon as the files are complete and synced. What has not been checked by then
   is checked behind the [verification gate](./verification_gate.md): until all checks have passed, the
   node answers `SYNCING` and builds nothing. If one fails, it stops, deletes the data and uses snap sync.

`--instant-boot` is a separate, explicit choice and comes before all this.

The constants were measured on Mainnet on one machine (32 threads, NVMe, 1 Gbit/s): 434 s for a
signed download of 191 GB of which 103 s were the transfer from the same machine, 60 s to open it and
replay 128 blocks, 64 ms per missing block, and 1,844 s for a snap sync that its link limited. The
checks of the snapshot took 331 s there and 1,115 s on another machine with 4 threads, and the estimate
goes by the number of threads that the node may use for them (`RAYON_NUM_THREADS`). With compressed snapshots (108 GB) and 32 threads, a clone of Mainnet
wins at 1 Gbit/s. With 4 threads the checks alone take too long. Snap sync gains from faster links and
loses on small machines too, which the estimate does not know. Set `--snapshot.snap-sync-seconds` if you
have measured it.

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

The node opens its RPC and P2P ports after a clone, not during it. A consensus client keeps trying to
connect. Health checks need enough time for the download.
