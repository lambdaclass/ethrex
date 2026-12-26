# Quick starter guide to sync tooling

The targets provided by the makefile aim towards making starting a sync or running a benchmark on Ethrex much simpler. This readme will provide a quick explanation to get you started.

## Environment variables

The commands use a number of environment variables, which can be easily passed alongside the `make` command to provide some settings to the target being run. Many of the commands *will not run* if requisite environment variables aren't set. These variables are:

- `NETWORK`: network on which to sync (at the moment, only mainnet, sepolia, holesky and hoodi are supported as options). If this variable is not set `mainnet` will be used by default.

- `EVM`: the EVM which will be used. `levm` is the default, but it can be set to `revm` as well.

- `LOGNAME`: used in the flamegraph commands to append a custom naming to the default name scheme, and in the tailing commands to select the log file to tail.

- `SYNC_BLOCK_NUM`: block number on which to start the sync. Required by both the `sync` and `flamegraph` commands. All the commands which use this variable require it to be set by the user.

- `EXECUTE_BATCH_SIZE`: the amount of blocks to execute in batch during full sync. Optional.

- `BRANCH`: required by the `flamegraph-branch` command. Branch on which to run.

- `GRAPHNAME`: used by the `copy-flamegraph` command to provide a custom name to the flamegraph being copied.

## Logs

All logs are output to the `logs` folder in `tooling/sync`. The sync logs follow the naming convention `ethrex-sync-NETWORK-EVM.log` (replacing NETWORK and EVM with the network and evm being used), whereas all the flamegraph logs follow the naming convention `ethrex-NETWORK-EVM-flamegraph-CURRENT_DATETIME-BRANCH-block-BLOCK_NUM-LOGNAME.log`, with CURRENT_DATETIME being the date and time the run was started in in the format YY.MM.DD-HH.MM.SS, BRANCH being the ethrex repository branch the run was done on, and SYNC_BLOCK_NUM being the block the sync was started on.

## Database location

The databases are stored in the `~/.local/share/` folder in Linux, and `~/Library/Application Support` in Mac. For each network, a NETWORK_data folder is created. Inside this folder is the jwt our command creates, and an `ethrex` folder; which will contain one EVM folder for each evm ethrex was ran with on the network that corresponds to the current path (so, for example, if a sync was run with levm on hoodi, a `~/.local/share/hoodi_data/ethrex/levm` folder will be present. Then, if another sync in hoodi is run with revm, a `~/.local/share/hoodi_data/ethrex/revm` will be created).

## Running a sync

Lighthouse must be running for the sync to work. Aditionally, a jwt has to be provided too. The SYNC_BLOCK_NUM also has to be one a batch ended on for that network and evm. *The sync will not work if not started from a block number like such*, so it's important to check the numebr carefully.

## Running flamegraphs

You will first need to install flamegraph by running:

```=bash
cargo install flamegraph
```

It's advisable to only run flamegraphs on blocks that have already been synced, so that the overhead of retrieving the headers and bodies from the network doesn't distort the measurements. The generated flamegraphs are stored by default in the ethrex root folder. You can run the flamegraph using the provided commands. The run has to be stopped manually interrupting it with `ctrl + c`. Afterwards, a script starts that creates a flamegraph from the gathered data. Once this script finishes, the flamegraph should be ready.

## Commands

- `make gen_jwt` generates the jwt to use to connect to the network. `NETWORK` must be provided. 

- `make sync` can be used to start a sync. `NETWORK` and `SYNC_BLOCK_NUM` must be provided, `EVM` can be optionally provided too.

- `make flamegraph-main` and `make flamegraph-branch` can be used to run benchmarks on the main branch of the repo or a custom branch, respectively; generating both a flamegraph and logs of the run. `NETWORK` and `SYNC_BLOCK_NUM` must be provided, `EVM` can be optionally provided too. `BRANCH` must be provided for `flamegraph-branch` as well. `make flamegraph` can also be used as a branch agnostic option.

- `make start-lighthouse` can be used to start lighthouse. `NETWORK` must be provided or else mainnet will be used as default.

- `make backup-db` can be used to create a backup of the database. `NETWORK` must be provided, and `EVM` should be provided too. Backups are stored in `~/.local/share/ethrex_db_backups` in Linux and `~/Library/Application Support/ethrex_db_backups` folder in MacOS. The logs up to that point are also backed up in the same folder.

- `make tail-syncing-logs` can be used to easily tail the syncing information in any given log. `LOGNAME` must be provided to indicate the log file to tail.

- `make tail-metrics-logs` can be used to easily tail the metrics information in any given log (how long batches are taking to process). `LOGNAME` must be provided to indicate the log file to tail.

- `make copy-flamegraph` can be used to quickly copy the flamegraph generated by the flamegraph commands from the `ethrex` repo folder to the `tooling/sync/flamegraphs` folder so it isn't overwritten by future flamegraph runs. `GRAPHNAME` can be provided to give the file a custom name.

- `make import-with-metrics` can be used to import blocks from an RLP file with metrics enabled, specially useful for a block processing profile. The path to the rlp file can be passed with the `RLP_FILE` environment variable, while the network can be provided with the `NETWORK` variable.

## Multi-Network Parallel Snapsync

This feature allows running multiple Ethrex nodes in parallel (hoodi, sepolia, mainnet) via Docker Compose, with automated monitoring, Slack notifications, and a history log of runs.

### Overview

The parallel snapsync system:
- Spawns multiple networks simultaneously via Docker Compose
- Monitors snapsync progress with configurable timeout (default 8 hours)
- Verifies block processing after sync completion (default 22 minutes)
- Sends Slack notifications on success/failure
- Maintains a history log of all runs
- On success: restarts containers and begins a new sync cycle
- On failure: keeps containers running for debugging

### Auto-Update Mode with State Trie Validation

The `multisync-loop-auto` target provides continuous integration testing by:
1. **Pulling latest code** from a configured branch before each run
2. **Building Docker image** with configurable Cargo profile
3. **Running state trie validation** when using `release-with-debug-assertions` profile
4. **Looping continuously** on success, stopping on failure for inspection

State trie validation (enabled with `release-with-debug-assertions` profile) verifies:
- **State root**: Traverses entire account trie, validates all node hashes
- **Storage roots**: Validates each account's storage trie (parallelized)
- **Bytecodes**: Verifies code exists for all accounts with code

This mirrors the daily snapsync CI checks but runs continuously on your own infrastructure.

**Quick Start:**

```bash
# Run with validation on current branch
make multisync-loop-auto

# Run on specific branch
make multisync-loop-auto MULTISYNC_BRANCH=main

# Run without validation (faster builds)
make multisync-loop-auto MULTISYNC_BUILD_PROFILE=release
```

**Configuration (in `.env` or as make variables):**

| Variable | Default | Description |
|----------|---------|-------------|
| `MULTISYNC_BRANCH` | current branch | Git branch to track |
| `MULTISYNC_BUILD_PROFILE` | `release-with-debug-assertions` | Cargo build profile |
| `MULTISYNC_LOCAL_IMAGE` | `ethrex-local:multisync` | Docker image tag |
| `MULTISYNC_NETWORKS` | `hoodi,sepolia,mainnet` | Networks to sync |
| `ETHLAMBDA_IMAGE` | `ghcr.io/lambdaclass/ethlambda:latest` | Consensus client image for every network |
| `ETHLAMBDA_PULL_POLICY` | `always` | Pull policy for the consensus client image |

`ETHLAMBDA_IMAGE` and `ETHLAMBDA_PULL_POLICY` have their defaults in `docker-compose.multisync.yaml`, not the Makefile. Set them in one place only. `docker_monitor.py` loads `.env` over its environment, so a value in `.env` overrides one given on the make command line for every cycle the monitor starts.

To pair the ethrex under test with a specific ethlambda release or release candidate:

```bash
make multisync-loop-auto MULTISYNC_BRANCH=release/vX.Y.Z ETHLAMBDA_IMAGE=ghcr.io/lambdaclass/ethlambda:A.B.C-rc.N
```

**Run count persistence:** The run count is persisted across restarts by reading from the history log. If run #5 fails and you restart, the next run will be #6.

### Requirements

- Docker and Docker Compose
- Python 3 with the `requests` library (`pip install requests`)
- (Optional) Slack webhook URLs for notifications

### Quick Start

```bash
# Start a continuous monitoring loop (recommended for servers)
make multisync-loop

# Or run a single sync cycle
make multisync-run
```

### Docker Compose Setup

The `docker-compose.multisync.yaml` file defines services for each network with isolated volumes. Every network uses [ethlambda](https://github.com/lambdaclass/ethlambda) (`ethlambda beacon`) as the consensus client, with checkpoint sync and the network selected by its built-in `--network` name. The image is `ETHLAMBDA_IMAGE` (default `ghcr.io/lambdaclass/ethlambda:latest`).

Host port mapping:
- **hoodi**: `localhost:8545`
- **sepolia**: `localhost:8546`
- **mainnet**: `localhost:8547`
- **hoodi-2**: `localhost:8548` (for additional testing)
- **plataberget**: `localhost:8549`

#### Platåberget

[Platåberget](https://plataberget.dev/) is the public Glamsterdam testnet, run on the glamsterdam-devnet-8 spec. ethlambda ships its config built in (`--network plataberget`), so its services look like those of the named networks.

The instance snap-syncs like the rest of the matrix (multisync validates snap sync; full-sync coverage belongs to the fullsync-bench tooling). It is not in the default network set; opt in explicitly:

```bash
make multisync-loop MULTISYNC_NETWORKS=plataberget
```

Note the network's config is compiled into the ethlambda image; after a respin or a move to a newer devnet spec, a failing plataberget matrix entry can mean that config is out of date, not that ethrex regressed.

### Environment Variables

Create a `.env` file in `tooling/sync/` with:

```bash
# Slack notifications (optional)
SLACK_WEBHOOK_URL_SUCCESS=https://hooks.slack.com/services/...
SLACK_WEBHOOK_URL_FAILED=https://hooks.slack.com/services/...

# Monitoring timeouts (optional - values shown are defaults)
SYNC_TIMEOUT=480                  # Sync timeout in minutes (default: 8 hours)
BLOCK_PROCESSING_DURATION=1320    # Block processing verification in seconds (default: 22 minutes)
BLOCK_STALL_TIMEOUT=600           # Fail if no new block for this many seconds (default: 10 minutes)
NODE_UNRESPONSIVE_TIMEOUT=300     # Fail if node unresponsive for this many seconds (default: 5 minutes)
CHECK_INTERVAL=10                 # How often to check node status in seconds
STATUS_PRINT_INTERVAL=30          # How often to print status in seconds
```

The `MULTISYNC_NETWORKS` variable controls which networks to sync (default: `hoodi,sepolia,mainnet`):

```bash
# Sync only hoodi and sepolia
make multisync-loop MULTISYNC_NETWORKS=hoodi,sepolia
```

### Monitoring Behavior

The `docker_monitor.py` script manages the sync lifecycle:

1. **Waiting**: Node container starting up
2. **Syncing**: Snapsync in progress
3. **Block Processing**: Sync complete, verifying block processing
4. **Success**: Network synced and processing blocks
5. **Failed**: Timeout, stall, or error detected

The monitor checks for:
- Sync timeout (default 8 hours, configurable via `SYNC_TIMEOUT`)
- Block processing stall (default 10 minutes without new blocks, configurable via `BLOCK_STALL_TIMEOUT`)
- Node unresponsiveness (default 5 minutes, configurable via `NODE_UNRESPONSIVE_TIMEOUT`)

### Logs and History

Logs are saved to `tooling/sync/multisync_logs/`:

```
multisync_logs/
├── run_history.log          # Append-only history of all runs
└── run_YYYYMMDD_HHMMSS/     # Per-run folder
    ├── summary.txt          # Run summary
    ├── ethrex-hoodi.log     # Ethrex logs per network
    ├── consensus-hoodi.log  # ethlambda logs per network
    └── ...
```

### Commands

**Starting and Stopping:**

- `make multisync-up` starts all networks via Docker Compose.
- `make multisync-down` stops and removes containers (preserves volumes).
- `make multisync-clean` stops containers and removes volumes (full reset).
- `make multisync-restart` restarts the cycle (clean volumes + start fresh).

**Monitoring:**

- `make multisync-loop` runs continuous sync cycles (recommended for servers). On success, restarts and syncs again. On failure, stops for debugging.
- `make multisync-run` runs a single sync cycle and exits on completion.
- `make multisync-monitor` monitors already-running containers (one-shot).

**Logs:**

- `make multisync-logs` tails logs from all networks.
- `make multisync-logs-hoodi` tails logs for a specific network.
- `make multisync-logs-ethrex-hoodi` tails only ethrex logs for a network.
- `make multisync-logs-consensus-hoodi` tails only consensus logs for a network.
- `make multisync-history` views the run history log.
- `make multisync-list-logs` lists all saved run logs.

### Slack Notifications

When configured, notifications are sent:
- On **success**: All networks synced and processing blocks
- On **failure**: Any network failed (timeout, stall, or error)

Notifications include:
- Run ID and count
- Host, branch, and commit info
- Per-network status with sync time and blocks processed
- Link to the commit on GitHub

## Archive Snapshot Multisync

`archive_snapshot_multisync.py` restores an archive node from a published snapshot, follows the chain with it, checks what it serves, and starts over. `make archive-multisync-run` does one cycle, `make archive-multisync-loop` repeats it, and `make archive-multisync-validate` only checks a node that is already running.

| Variable | Default | Description |
|----------|---------|-------------|
| `MULTISYNC_DATADIR` | `./archive_multisync_data/el` | Datadir of the node under test. **Everything in it is deleted at the start of every cycle** |
| `SNAPSHOT_MANIFEST_URL` | none, required | `manifest.json` of the snapshot |
| `ARCHIVE_REFERENCE_RPC` | none | Independent archive RPC to compare with |

Every balance, nonce, bytecode and storage slot it reads is compared with what `ARCHIVE_REFERENCE_RPC` answers. Without one, it is compared with an `eth_getProof` at the same block, which a sparse archive has to rebuild a trie for. An answer that is not a number, or a check that is due and does not run, fails the cycle.

Because the datadir is wiped, the script is strict about which directory it takes:

- It wipes only a directory that holds a `.ethrex_multisync_disposable` file. It creates that file itself, but only in a directory that is new or empty, and never deletes it. A directory with anything else in it and no such file is refused and left as it is. To hand over a datadir of an earlier version of the script, check that everything in it can go, and create the file: `touch <datadir>/.ethrex_multisync_disposable`.
- `/`, the home directory, directories close to the root, and symlinks are refused.
- One loop at a time can use a directory, and a directory is not wiped while a node runs on it, such as one that a failed cycle left running for inspection. Either ends the loop. With `--continue-on-failure`, no node is left running.
- `ARCHIVE_DATADIR`, the publisher's node, is never used for it.

`make archive-multisync-selftest` runs offline.

## Archive Snapshot Publisher

`publish_archive_snapshot.py` extends the catalog that `ethrex archive snapshot-sync` restores from (`<network>/v1/manifest.json`) to a newer block. It exports only what is missing, and it never changes an object that is already published.

| Mode | Publishes | Refuses when |
|------|-----------|--------------|
| `full` (default) | Chain history up to the target, state, bytecode, bootstrap sidecar, and the archive segment that follows the last published one | The target is not past the published state |
| `history-only` | Chain history up to the target | The target is not past the published history |

### Requirements

- `rclone`, `zstd` and Python 3.9 or newer.
- An `ethrex` binary with archive support and EthrexDB: a standard Linux L1 release binary, or a build with `--features archive,ethrexdb`.
- For `full` mode, a node that runs with `code_slab = true` under `[storage.ethrexdb]` in `ethrex.toml`, and an archive that starts at the block where the last published segment ends (see step 5).
- `R2_ENDPOINT_URL`, `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY` and `R2_BUCKET`, in the environment or in a file passed with `--r2-env`.
- Free space in `--work-dir` for the compressed exports. `--preflight` checks it.

### Publishing

Set `ARCHIVE_REFERENCE_RPC` whenever possible: `export ARCHIVE_REFERENCE_RPC=https://...`. It is the only check that the target block is finalized, and published history cannot be changed later. The URL often holds an API key, so leave it in the environment: `--rpc-url` and `make ARCHIVE_REFERENCE_RPC=...` work too, but show it in the process list.

1. Check that the disks have room, and stop the node. The publisher takes its datadir lock and refuses to run while the node holds it. The check changes nothing and works while the node is running:

   ```bash
   python3 publish_archive_snapshot.py --preflight --anchor-next --ethrex-bin /path/to/ethrex \
       --datadir /data --r2-env /path/to/r2.env
   ```

   It counts the state, the bytecode and the archive at the size they have on disk, since nobody knows beforehand how well they compress, and estimates the rest from the last publish.
2. Check the plan:

   ```bash
   make archive-snapshot-publish-dry-run ETHREX_BIN=/path/to/ethrex ARCHIVE_DATADIR=/data \
       R2_ENV=/path/to/r2.env
   ```

   ```text
   live catalog: state at 26675588, history to 26675588
   plan: full publish at block 26703112
   plan: history 26675589..=26703112 in 1 segments
   plan: archive segment 26675588..=26703112, state, bootstrap
   dry run: nothing was exported, uploaded or deleted
   ```

3. Publish:

   ```bash
   python3 publish_archive_snapshot.py --ethrex-bin /path/to/ethrex --datadir /data \
       --r2-env /path/to/r2.env --gc
   ```

4. If a run fails, run the same command again before you start the node. It reuses the exports in `--work-dir` that were already complete.
5. After a `full` publish, the next archive segment must start before the node does. Add `--anchor-next` to the command in step 3 to do it in the same run: it builds and checks an archive that starts at the published block, puts it in place of `<datadir>/<network>/archive` as soon as the new manifest is in the bucket, and keeps the current one as `archive.published-<block>`. To do it by hand, move the archive away and run `ethrex archive anchor-pivot`. Without this step, the next `full` publish is refused.

After `--anchor-next`, the node serves historical state only from the published block on, so publish from a node dedicated to it.

### What stays on disk

- `archive.published-<block>` is the local copy of the last archive segment that was published. The next publish with `--anchor-next` deletes it once its own archive has taken over. It deletes only directories with exactly such a name, and only if a segment in the live manifest ends at that block.
- `archive.next` is the next archive before it is put in place. What a failed run leaves is built again.
- `--work-dir` holds the exports of the block being published. A `full` run first deletes what earlier runs left for blocks that no later run can publish. `--keep-work` keeps the exports of its run for good.

### Publish order

| Step | Effect if the run stops here |
|------|------------------------------|
| Validate the live manifest, export, check ranges, seams, sizes and digests | Nothing was uploaded |
| Upload the new objects, then check each one through `--public-base-url` | Unreferenced objects stay in the bucket; the next run reuses them |
| With `--anchor-next`, build the next archive beside the current one | The catalog and the node's archive are unchanged |
| Copy the live manifest to `<network>/v1/manifests/` | The catalog is unchanged |
| Replace `manifest.json` with a single PUT and read it back from the bucket | The new catalog is live, and the node keeps its current archive |
| With `--anchor-next`, put the next archive in place of the current one | The new catalog is live, and the next publish can follow |
| Delete local files, read `manifest.json` through `--public-base-url`, collect garbage | The same |

A failure in the last row still fails the run, but nothing depends on it: the next publish works as usual. If the upload of `manifest.json` reports an error, the bucket decides whether it counts. If the bucket cannot be read either, the run fails with `cannot tell whether manifest.json WAS replaced`.

A run that stops after the manifest was replaced and before the next archive is in place has to be finished before the node starts, because the node moves on to new blocks and its archive then no longer ends where the catalog does. Run the same command again, with `--mode full --anchor-next`: if the node is still at the published block, and its hash, its state root and the blocks in the archive are the ones in the live manifest, the run puts the next archive in place, repeats the last row, and stops there, since the node has nothing newer to publish. Anything else is refused and nothing is changed. If the node has already moved on, restore it from the catalog into an empty datadir with `ethrex archive snapshot-sync --state-only`; its archive then starts at the published block.

To roll back, copy the manifest from `<network>/v1/manifests/` over `manifest.json`. This works while the objects it lists still exist.

### Garbage collection

`--gc` runs after a successful publish. It deletes an object only if it was uploaded more than `--gc-grace-hours` ago (default 24, minimum 6) and none of these list it: the live manifest, a manifest replaced within that period, or another catalog of the same network. The grace period keeps running downloads alive, because a client uses the manifest it read when it started.

### Slack

Set `SLACK_WEBHOOK_URL`, or pass `--slack-webhook`, to get a message when a run ends: the network, the published block, the bytes uploaded and the time taken, or the reason it failed. Prefer the variable, because options show in the process list. A run that is ended by `SIGTERM`, as at the service's time limit, is reported too. Credentials, the webhook and the RPC URL are removed from everything the publisher prints or posts. A message that cannot be posted is only logged: it changes neither the published catalog nor the exit code.

### Weekly publishing

`systemd/` holds a timer for Sundays at 03:00 UTC and the service it starts. The service checks the disk space with `--preflight`, stops `ethrex-archive.service`, runs a `full` publish with `--anchor-next` and `--gc`, and starts the node again however the publish ends. If there is not enough space, the node keeps running and nothing is published.

1. Have the node run as `ethrex-archive.service`, with its own `Restart=` policy and enabled at boot. The templates expect its user to be `ethrex` and this repository in `/opt/ethrex`; edit `User=`, `ExecStartPre=` and `ExecStart=` if yours differ.
2. Publish once by hand with `--anchor-next`, so that the node's archive starts where the catalog ends.
3. Install the settings, readable by root only, and fill them in:

   ```bash
   sudo install -d /etc/ethrex
   sudo install -m 600 systemd/archive-snapshot-publish.env.example /etc/ethrex/archive-snapshot-publish.env
   sudoedit /etc/ethrex/archive-snapshot-publish.env
   ```

4. Create `ARCHIVE_PUBLISH_WORK_DIR`, owned by the node's user.
5. Install the units and enable the timer:

   ```bash
   sudo cp systemd/ethrex-archive-snapshot-publish.{service,timer} /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable --now ethrex-archive-snapshot-publish.timer
   ```

`systemctl list-timers ethrex-archive-snapshot-publish.timer` shows the next run. `sudo systemctl start ethrex-archive-snapshot-publish.service` publishes now, and `journalctl -u ethrex-archive-snapshot-publish.service` shows the log. The node is down for the whole run, which is ended after 12 hours (`TimeoutStartSec=`). When the publisher is told to stop while it replaces the manifest and the archive, it finishes that first, for which it has 10 minutes (`TimeoutStopSec=`). If it is killed right then all the same, the node starts with its old archive and moves on; [Publish order](#publish-order) says what to do.

If the host goes down in the instant when the archives are swapped, `<datadir>/<network>/archive` is missing and `archive.next` is there, and the node does not start. Start `ethrex-archive-snapshot-publish.service`, which finishes the swap. If the node tried to start before that, the empty archive it created is moved to `archive.unused-<block>`, which can be deleted.

### Tests

`make archive-snapshot-publish-self-test` runs offline and needs no credentials.
