# CLI Commands

## ethrex

<!-- BEGIN_CLI_HELP -->
```text
ethrex Execution client

Usage: ethrex [OPTIONS] [COMMAND]

Commands:
  removedb            Remove the database
  import              Import blocks to the database
  import-bench        Import blocks to the database for benchmarking
  export              Export blocks in the current chain into a file in rlp encoding
  compute-state-root  Compute the state root from a genesis file
  check-db            Check the database for consistency (run it on a stopped node)
  repack-db           Write a smaller copy of the database to a new directory
  repl                Interactive REPL for Ethereum JSON-RPC
  doctor              Run read-only host, storage, and configuration health diagnostics
  fork                Zero-copy, cryptographically verified Ethereum fork & local simulator (drop-in Anvil replacement)
  clone               Pack, verify or restore an offline EthrexDB snapshot
  help                Print this message or the help of the given subcommand(s)

Options:
      --instant-boot <SETTINGS_JSON>
          Follow from a signed snapshot without enabling payload production (Linux)

  -h, --help
          Print help (see a summary with '-h')

  -V, --version
          Print version

Node options:
      --config <CONFIG_FILE_PATH>
          Path to a TOML configuration file (ethrex.toml). Explicit CLI flags and ETHREX_* environment variables take precedence over values in this file.

      --network <GENESIS_FILE_PATH>
          Alternatively, the name of a known network can be provided instead to use its preset genesis file and include its preset bootnodes. The networks currently supported include sepolia, hoodi, plataberget and mainnet. If not specified, defaults to mainnet.
          
          [env: ETHREX_NETWORK=]

      --datadir <DATABASE_DIRECTORY>
          Base directory for the database. For public networks a subdirectory named after the network is appended (e.g. ~/.local/share/ethrex/mainnet). If the value is `memory`, the InMemory Engine is used instead.
          
          [env: ETHREX_DATADIR=]
          [default: /home/runner/.local/share/ethrex]

      --force
          Delete the database without confirmation.

      --metrics.addr <ADDRESS>
          [env: ETHREX_METRICS_ADDR=]
          [default: 0.0.0.0]

      --metrics.port <PROMETHEUS_METRICS_PORT>
          [env: ETHREX_METRICS_PORT=]
          [default: 9090]

      --metrics
          Enable metrics collection and exposition
          
          [env: ETHREX_METRICS=]

      --metrics.profiling
          Also time every state read during block execution (`function_duration_seconds` for Account read, Storage read, ...). Adds work to each read, so it is off by default; block-level timings come with --metrics alone.
          
          [env: ETHREX_METRICS_PROFILING=]

      --dev
          If set it will be considered as `true`. If `--network` is not specified, it will default to a custom local devnet. The Binary has to be built with the `dev` feature enabled.
          
          [env: ETHREX_DEV=]

      --log.level <LOG_LEVEL>
          Possible values: info, debug, trace, warn, error
          
          [env: ETHREX_LOG_LEVEL=]
          [default: INFO]

      --log.color <LOG_COLOR>
          Possible values: auto, always, never
          
          [env: ETHREX_LOG_COLOR=]
          [default: auto]

      --no-migrate
          Do not migrate an existing database to the network-specific subdirectory.
          
          [env: ETHREX_NO_MIGRATE=]

      --skip-genesis-validation
          Trust a pre-existing datadir's genesis instead of recomputing the genesis state root from the genesis alloc. Use only when booting against a database produced out-of-band (e.g. by a state generator) whose state root you vouch for; has no effect on a fresh datadir.
          
          [env: ETHREX_SKIP_GENESIS_VALIDATION=]

      --verify-database
          Verify a database that was synced before ethrex did this by itself: the state root from accounts and slots alone, all stored hashes, history and bytecode, 64 more blocks, and finality. Until that is done, once, the node answers SYNCING, so a validator on it does not attest. Nothing is deleted: if a check fails, the node stops and does not use the database again. Downloaded databases are always verified.
          
          [env: ETHREX_VERIFY_DATABASE=]

      --no-precompile-cache
          Disable the per-block precompile result cache (benchmarking only).
          
          [env: ETHREX_NO_PRECOMPILE_CACHE=]

      --no-bal-parallel-exec
          Disable BAL-driven parallel transaction execution on Amsterdam+ blocks (falls back to sequential).
          
          [env: ETHREX_NO_BAL_PARALLEL_EXEC=]

      --no-bal-prefetch
          Disable the BAL-driven state prefetch warmer thread on Amsterdam+ blocks.
          
          [env: ETHREX_NO_BAL_PREFETCH=]

      --no-bal-parallel-trie
          Disable BAL-driven optimistic trie merkleization on Amsterdam+ blocks (falls back to streaming AccountUpdates from the executor).
          
          [env: ETHREX_NO_BAL_PARALLEL_TRIE=]

      --log.dir <LOG_DIR>
          Directory to store log files.
          
          [env: ETHREX_LOG_DIR=]

      --mempool.maxsize <MEMPOOL_MAX_SIZE>
          Maximum size of the mempool in number of transactions
          
          [env: ETHREX_MEMPOOL_MAX_SIZE=]
          [default: 10000]

      --mempool.min-tip <MIN_TIP_WEI>
          Minimum priority-fee cap (in wei) required for a transaction to be admitted into the mempool. Compared against the raw tip cap: `max_priority_fee_per_gas` for typed transactions, `gas_price` for legacy transactions (independent of current base fee, so admission stays stable as base fee oscillates). Set to 0 to disable the floor.
          
          [env: ETHREX_MEMPOOL_MIN_TIP=]
          [default: 1]

      --mempool.private
          Node-level config (not a protocol/EIP behavior): keep RPC-submitted transactions private. They enter the mempool and may be included in blocks built locally, but are not propagated to peers. P2P-received transactions are unaffected.
          
          [env: ETHREX_MEMPOOL_PRIVATE=]

      --mempool.price-bump <PERCENT>
          Minimum fee bump (in percent) required to replace a non-blob pooled transaction at the same (sender, nonce).
          
          [env: ETHREX_MEMPOOL_PRICE_BUMP=]
          [default: 10]

      --mempool.blob-price-bump <PERCENT>
          Minimum fee bump (in percent) required to replace an EIP-4844 blob pooled transaction.
          
          [env: ETHREX_MEMPOOL_BLOB_PRICE_BUMP=]
          [default: 100]

      --mempool.gap-admit-occupancy-threshold <PERCENTAGE>
          Mempool occupancy percentage (0-100) at or above which incoming transactions with a nonce gap relative to the sender's on-chain nonce are rejected. Setting to 100 disables the check.
          
          [env: ETHREX_MEMPOOL_GAP_ADMIT_OCCUPANCY_THRESHOLD=]
          [default: 90]

      --mempool.max-queued-txs-per-account <MAX_QUEUED_TXS_PER_ACCOUNT>
          Maximum number of queued (future/nonce-gapped) transactions a single sender may hold in the mempool. Executable (contiguous-nonce) txs are not capped (geth AccountQueue-style).
          
          [env: ETHREX_MEMPOOL_MAX_QUEUED_TXS_PER_ACCOUNT=]
          [default: 64]

      --precompute-witnesses
          Once synced, computes execution witnesses upon receiving newPayload messages and stores them in local storage
          
          [env: ETHREX_PRECOMPUTE_WITNESSES=]

      --max-reorg-depth <MAX_REORG_DEPTH>
          Optional operator override for the maximum reorg depth. Omit for finality-bounded cap. Set to 0 to disable deep reorgs entirely. Set to d to reject reorgs of depth > d.
          
          [env: ETHREX_MAX_REORG_DEPTH=]

P2P options:
      --bootnodes <BOOTNODE_LIST>...
          Comma separated enode URLs for P2P discovery bootstrap.
          
          [env: ETHREX_BOOTNODES=]

      --syncmode <SYNC_MODE>
          Can be "auto", "full", "snap", or "witness" (Instant Sync: stateless witness validation + background snap sync), with "auto" as default value. "auto" starts a fresh node from a signed snapshot if --snapshot.url and --snapshot.key are set and that is clearly faster, and is "snap" otherwise.

          [env: ETHREX_SYNCMODE=]
          [default: auto]

      --snap-version <SNAP_VERSION>
          One of "auto" (default), "1" or "2". "auto" uses snap/2 once Amsterdam is active and a snap/2 peer connects, and snap/1 otherwise (on `ethrexdb-pure`, "auto" constrains to snap/1 and explicit "2" is rejected). "1" always uses snap/1 with trie healing, even after Amsterdam. "2" always uses snap/2 and fails the sync cycle, to be retried, instead of falling back to snap/1. Applies to sync negotiation with --syncmode snap and --syncmode witness (except explicit "2" rejection on `ethrexdb-pure`).
          
          [env: ETHREX_SNAP_VERSION=]
          [default: auto]

      --history.chain <HISTORY_CHAIN>
          Optionally backfill historical block bodies and receipts after snap sync so the node can serve historical block, transaction, receipt and log queries. One of "off" (default: headers-only below the pivot), "postmerge" (backfill down to the merge block), "all" (as far back as receipts are decodable — down to the Byzantium block, not genesis — best-effort as many peers no longer serve pre-merge history), or an explicit BLOCK NUMBER to backfill down to only that block — use this to keep a recent slice of history instead of everything back to the merge. A block number below the merge block is honoured but is best-effort like "all", and anything below Byzantium is clamped up to it. Enabling this adds substantial disk usage. It does not enable historical state queries (this is not an archive node).

          [env: ETHREX_HISTORY_CHAIN=]
          [default: off]

      --history.transactions <BLOCKS>
          Blocks of backfilled history to keep the transaction index for (0 = the entire backfilled range).

          [env: ETHREX_HISTORY_TRANSACTIONS=]
          [default: 0]

      --p2p.disabled
          [env: ETHREX_P2P_DISABLED=]

      --p2p.addr <ADDRESS>
          The address to bind P2P sockets to. Defaults to the local IP. Use 0.0.0.0 (IPv4) or :: (IPv6) to listen on all interfaces. See also --nat.extip to announce a different external address.

          [env: ETHREX_P2P_ADDR=]

      --nat.extip <IP>
          The IP address advertised to other nodes via discovery and ENR. Use this when the node is behind NAT and --p2p.addr is a private/unspecified address. Defaults to the value of --p2p.addr (or the auto-detected local IP if neither is set).

          [env: ETHREX_P2P_NAT_EXTIP=]

      --p2p.port <PORT>
          TCP port for the P2P protocol.

          [env: ETHREX_P2P_PORT=]
          [default: 30303]

      --discovery.port <PORT>
          UDP port for P2P discovery.

          [env: ETHREX_P2P_DISCOVERY_PORT=]
          [default: 30303]

      --p2p.discv4 <DISCV4_ENABLED>
          Enable discv4 discovery.

          [default: true]
          [possible values: true, false]

      --p2p.discv5 <DISCV5_ENABLED>
          Enable discv5 discovery.

          [default: true]
          [possible values: true, false]

      --p2p.tx-broadcasting-interval <INTERVAL_MS>
          Transaction Broadcasting Time Interval (ms) for batching transactions before broadcasting them.

          [env: ETHREX_P2P_TX_BROADCASTING_INTERVAL=]
          [default: 1000]

      --p2p.target-peers <MAX_PEERS>
          Max amount of connected peers.

          [env: ETHREX_P2P_TARGET_PEERS=]
          [default: 100]

      --p2p.lookup-interval <INITIAL_LOOKUP_INTERVAL>
          Initial time interval (ms) between RLPx connection attempts. Widens towards 600ms as the target peer count is approached.

          [env: ETHREX_P2P_LOOKUP_INTERVAL=]
          [default: 100]

      --blob-sampling
          Enable EIP-8070 PeerDAS blob sampling (sampler/provider state machine). Disabled by default; when off the node always acts as provider (p=1.0).

          [env: ETHREX_BLOB_SAMPLING=]

      --blob-eager-provider
          EIP-8070: always act as provider (p=1.0) for every blob tx, bypassing the pseudo-random role decision. Implies --blob-sampling. Not needed for validators: eager mode latches on permanently the first time the CL requests a payload build.

          [env: ETHREX_BLOB_EAGER_PROVIDER=]

Storage options:
      --storage-backend <BACKEND>
          Use ethrexdb-pure (default) for EthrexDB v6 and pure-Rust chain history. The ethrexdb alias selects the same format. Legacy datadirs require a fresh sync.
          
          [env: ETHREX_STORAGE_BACKEND=]
          [possible values: ethrexdb, ethrexdb-pure]

      --history.cache-size <BYTES>
          Chain history cache budget in bytes (default 32 MiB, SST blocks capped at 16 MiB).

          [env: ETHREX_HISTORY_CACHE_SIZE=]

      --code-cache-size <BYTES>
          Byte budget of the in-memory bytecode cache. Defaults to 2 GiB, which holds ~29k max-size contracts, or 1.25 GiB when the memory available to the process is 8 to 32 GiB; the cache only grows with code that blocks actually load. Lower it on memory-constrained hosts, or raise it for workloads that keep reusing more distinct contracts than that.

          [env: ETHREX_CODE_CACHE_SIZE=]

Snapshot options:
      --snapshot.url <URL>
          Address of signed snapshots, as `ethrex clone publish` makes them. A fresh node with `--syncmode auto` starts from one if that is clearly faster than snap sync. Needs `--snapshot.key`
          
          [env: ETHREX_SNAPSHOT_URL=]

      --snapshot.key <KEY>
          Ed25519 public key of the snapshots' publisher, 64 hexadecimal digits. The publisher is trusted for what the node cannot check itself
          
          [env: ETHREX_SNAPSHOT_KEY=]

      --snapshot.beacon-url <URL>
          Synced beacon node that has to confirm the snapshot's block as final. Can be repeated. Without any, the publisher's signed word counts
          
          [env: ETHREX_SNAPSHOT_BEACON_URL=]

      --snapshot.max-age <HOURS>
          Oldest snapshot to use, in hours [default: 24]
          
          [env: ETHREX_SNAPSHOT_MAX_AGE=]

      --snapshot.snap-sync-seconds <SECONDS>
          Seconds that a snap sync takes on this machine and network, if you know it better than the built-in estimate
          
          [env: ETHREX_SNAPSHOT_SNAP_SYNC_SECONDS=]

      --trustless [<snapshot_trustless>]
          Never start from a snapshot
          
          [env: ETHREX_TRUSTLESS=]
          [possible values: true, false]

Stream options:
      --stream.enabled
          Enable the out-of-process Ethrex Streams NDJSON Unix domain socket server (no stream allocations or locks when disabled).

      --stream.socket <SOCKET_PATH>
          Unix domain socket path for Ethrex Streams (defaults to <datadir>/ethrex-stream.sock; required when --datadir memory).

      --stream.buffer-blocks <BLOCKS>
          Number of recent canonical blocks retained in the in-memory replay ring buffer (1..=4096).

          [default: 256]

      --stream.max-subscribers <SUBSCRIBERS>
          Maximum concurrent Ethrex Streams subscribers (1..=1024).

          [default: 64]

RPC options:
      --http.addr <ADDRESS>
          Listening address for the HTTP JSON-RPC server. Defaults to 127.0.0.1 so the endpoint is only reachable from localhost; pass 0.0.0.0 to bind on all interfaces (only recommended when the node sits behind a trusted firewall or reverse proxy).

          [env: ETHREX_HTTP_ADDR=]
          [default: 127.0.0.1]

      --http.port <PORT>
          Listening port for the http rpc server.

          [env: ETHREX_HTTP_PORT=]
          [default: 8545]

      --http.api <NAMESPACES>
          Comma-separated list of JSON-RPC namespaces exposed on the public HTTP and WebSocket endpoints. Defaults to `eth,net,web3`. Enable `admin`, `debug`, `txpool` or `testing` only when needed; the `engine` namespace is served on the authenticated RPC port and cannot be toggled here.

          [env: ETHREX_HTTP_API=]
          [default: eth,net,web3]

      --rpc.gascap <GAS>
          Upper bound on the gas a simulation RPC (eth_call, eth_estimateGas, eth_createAccessList, debug_traceCall) runs with, whatever the request asks for. The memory a call can use grows with its gas, so the cap bounds what one request can make the node allocate. 0 disables the cap.
          
          [env: ETHREX_RPC_GAS_CAP=]
          [default: 50000000]

      --ws.enabled
          Enable websocket rpc server. Disabled by default.
          
          [env: ETHREX_ENABLE_WS=]

      --ws.addr <ADDRESS>
          Listening address for the WebSocket JSON-RPC server. When unset it inherits `--http.addr` (loopback by default). Set it equal to the HTTP address to serve HTTP and WebSocket on a single listener.
          
          [env: ETHREX_WS_ADDR=]

      --ws.port <PORT>
          Listening port for the WebSocket JSON-RPC server. When unset it inherits `--http.port`, so an enabled WebSocket shares the HTTP listener unless a different port is given.
          
          [env: ETHREX_WS_PORT=]

      --ipcpath <PATH>
          Also serve the JSON-RPC API, `eth_subscribe` included, on a Unix domain socket at this path, readable and writable only by the node's user. It serves the namespaces `--http.api` enables. A stale socket file left at the path is replaced; the file is removed on shutdown. Off unless set.
          
          [env: ETHREX_IPCPATH=]

      --rpc.max-blocks-per-filter <BLOCKS>
          Maximum block range (toBlock - fromBlock) of an eth_getLogs query or log filter poll. A wider query fails with error -32602 before any block is read; a wider poll reports the first part of its range and leaves the rest to the next poll. 0 means no limit.
          
          [env: ETHREX_RPC_MAX_BLOCKS_PER_FILTER=]
          [default: 100000]

      --rpc.max-logs-per-response <LOGS>
          Maximum logs returned by an eth_getLogs query or log filter poll. A query that matches more fails with error -32602 naming the range to retry with; a poll that matches more reports the blocks before the one that goes over and leaves the rest to the next poll. Queries for a single block, and the first block of a poll, are exempt. 0 means no limit.
          
          [env: ETHREX_RPC_MAX_LOGS_PER_RESPONSE=]
          [default: 20000]

      --rpc.max-log-query-work <UNITS>
          Maximum scan work of an eth_getLogs query or log filter poll, estimated as the blocks in its range x the addresses in its filter x the alternatives in its largest topic OR-set, each at least 1. A query with no address and no topic filter reads every block in full and counts 100 per block. A query over it fails with error -32005 before any block is read; a poll over it reports the first part of its range that fits and leaves the rest to the next poll. 0 means no limit.
          
          [env: ETHREX_RPC_MAX_LOG_QUERY_WORK=]
          [default: 10000000]

      --rpc.log-query-work-budget <UNITS>
          Total scan work (see --rpc.max-log-query-work) of the eth_getLogs queries and log filter polls running at once. A query that does not fit fails at once with error -32005. Queries of at most 10000 units do not count against it.
          
          [env: ETHREX_RPC_LOG_QUERY_WORK_BUDGET=]
          [default: 40000000]

      --authrpc.addr <ADDRESS>
          Listening address for the authenticated rpc server.
          
          [env: ETHREX_AUTHRPC_ADDR=]
          [default: 127.0.0.1]

      --authrpc.port <PORT>
          Listening port for the authenticated rpc server.
          
          [env: ETHREX_AUTHRPC_PORT=]
          [default: 8551]

      --authrpc.jwtsecret <JWTSECRET_PATH>
          Receives the jwt secret used for authenticated rpc requests.
          
          [env: ETHREX_AUTHRPC_JWTSECRET_PATH=]
          [default: jwt.hex]

      --authrpc.max-inflight-body-size <BYTES>
          Maximum request body bytes the authenticated rpc server holds at once, across all connections. It counts body bytes, not all the memory a request takes: parsing one uses about as much again. A request whose Content-Length does not fit waits up to 8 seconds for other requests to finish, and is then rejected with HTTP 503 before its body is read. A chunked body is counted as its chunks arrive, and gets the same 503 if a chunk finds no room within 8 seconds. Each request body is also capped at 128 MiB, and a larger one is rejected with HTTP 413. Must be at least that cap, 134217728.
          
          [env: ETHREX_AUTHRPC_MAX_INFLIGHT_BODY_SIZE=]
          [default: 536870912]

Block building options:
      --builder.extra-data <EXTRA_DATA>
          Block extra data message.
          
          [env: ETHREX_BUILDER_EXTRA_DATA=]
          [default: "ethrex 35.0.0"]

      --builder.gas-limit <GAS_LIMIT>
          Target block gas limit.
          
          [env: ETHREX_BUILDER_GAS_LIMIT=]
          [default: 60000000]

      --builder.max-blobs <MAX_BLOBS>
          EIP-7872: Maximum blobs per block for local building. Minimum of 1. Defaults to protocol max.
          
          [env: ETHREX_BUILDER_MAX_BLOBS=]
```
<!-- END_CLI_HELP -->

## ethrex l2

```
Usage: ethrex l2 [OPTIONS]
       ethrex l2 <COMMAND>

Commands:
  prover        Initialize an ethrex prover [aliases: p]
  removedb      Remove the database [aliases: rm, clean]
  blobs-saver   Launch a server that listens for Blobs submissions and saves them offline.
  reconstruct   Reconstructs the L2 state from L1 blobs.
  revert-batch  Reverts unverified batches.
  pause         Pause L1 contracts
  unpause       Unpause L1 contracts
  deploy        Deploy in L1 all contracts needed by an L2.
  help          Print this message or the help of the given subcommand(s)

Options:
      --osaka-activation-time <UINT64>
          Block timestamp at which the Osaka fork is activated on L1. If not set, it will assume Osaka is already active.

          [env: ETHREX_OSAKA_ACTIVATION_TIME=]

  -t, --tick-rate <TICK_RATE>
          time in ms between two ticks

          [default: 1000]

      --batch-widget-height <BATCH_WIDGET_HEIGHT>


  -h, --help
          Print help (see a summary with '-h')

Node options:
      --network <GENESIS_FILE_PATH>
          Alternatively, the name of a known network can be provided instead to use its preset genesis file and include its preset bootnodes. The networks currently supported include sepolia, hoodi, plataberget and mainnet. If not specified, defaults to mainnet.

          [env: ETHREX_NETWORK=]

      --datadir <DATABASE_DIRECTORY>
          If the datadir is the word `memory`, ethrex will use the `InMemory Engine`.

          [env: ETHREX_DATADIR=]
          [default: "/home/runner/.local/share/ethrex"]

      --force
          Delete the database without confirmation.

      --metrics.addr <ADDRESS>
          [env: ETHREX_METRICS_ADDR=]
          [default: 0.0.0.0]

      --metrics.port <PROMETHEUS_METRICS_PORT>
          [env: ETHREX_METRICS_PORT=]
          [default: 9090]

      --metrics
          Enable metrics collection and exposition

          [env: ETHREX_METRICS=]

      --dev
          If set it will be considered as `true`. If `--network` is not specified, it will default to a custom local devnet. The Binary has to be built with the `dev` feature enabled.

          [env: ETHREX_DEV=]

      --log.level <LOG_LEVEL>
          Possible values: info, debug, trace, warn, error

          [env: ETHREX_LOG_LEVEL=]
          [default: INFO]

      --log.color <LOG_COLOR>
          Possible values: auto, always, never

          [env: ETHREX_LOG_COLOR=]
          [default: auto]

      --mempool.maxsize <MEMPOOL_MAX_SIZE>
          Maximum size of the mempool in number of transactions

          [env: ETHREX_MEMPOOL_MAX_SIZE=]
          [default: 10000]

      --mempool.gap-admit-occupancy-threshold <PERCENTAGE>
          Mempool occupancy percentage (0-100) at or above which incoming transactions with a nonce gap relative to the sender's on-chain nonce are rejected. Setting to 100 disables the check.

          [env: ETHREX_MEMPOOL_GAP_ADMIT_OCCUPANCY_THRESHOLD=]
          [default: 90]

P2P options:
      --bootnodes <BOOTNODE_LIST>...
          Comma separated enode URLs for P2P discovery bootstrap.

          [env: ETHREX_BOOTNODES=]

      --syncmode <SYNC_MODE>
          Can be "auto", "full", "snap", or "witness" (Instant Sync: stateless witness validation + background snap sync), with "auto" as default value. "auto" starts a fresh node from a signed snapshot if --snapshot.url and --snapshot.key are set and that is clearly faster, and is "snap" otherwise.

          [env: ETHREX_SYNCMODE=]
          [default: auto]

      --snap-version <SNAP_VERSION>
          One of "auto" (default), "1" or "2". "auto" uses snap/2 once Amsterdam is active and a snap/2 peer connects, and snap/1 otherwise (on `ethrexdb-pure`, "auto" constrains to snap/1 and explicit "2" is rejected). "1" always uses snap/1 with trie healing, even after Amsterdam. "2" always uses snap/2 and fails the sync cycle, to be retried, instead of falling back to snap/1. Applies to sync negotiation with --syncmode snap and --syncmode witness (except explicit "2" rejection on `ethrexdb-pure`).

          [env: ETHREX_SNAP_VERSION=]
          [default: auto]

      --p2p.disabled

          [env: ETHREX_P2P_DISABLED=]

      --p2p.addr <ADDRESS>
          The address to bind P2P sockets to. Defaults to the local IP. Use 0.0.0.0 (IPv4) or :: (IPv6) to listen on all interfaces. See also --nat.extip to announce a different external address.

          [env: ETHREX_P2P_ADDR=]

      --nat.extip <IP>
          The IP address advertised to other nodes via discovery and ENR. Use this when the node is behind NAT and --p2p.addr is a private/unspecified address. Defaults to the value of --p2p.addr (or the auto-detected local IP if neither is set).

          [env: ETHREX_P2P_NAT_EXTIP=]

      --p2p.port <PORT>
          TCP port for the P2P protocol.

          [env: ETHREX_P2P_PORT=]
          [default: 30303]

      --discovery.port <PORT>
          UDP port for P2P discovery.

          [env: ETHREX_P2P_DISCOVERY_PORT=]
          [default: 30303]

      --p2p.tx-broadcasting-interval <INTERVAL_MS>
          Transaction Broadcasting Time Interval (ms) for batching transactions before broadcasting them.

          [env: ETHREX_P2P_TX_BROADCASTING_INTERVAL=]
          [default: 1000]

      --target.peers <MAX_PEERS>
          Max amount of connected peers.

          [env: ETHREX_P2P_TARGET_PEERS=]
          [default: 100]

Snapshot options:
      --snapshot.url <URL>
          Address of signed snapshots, as `ethrex clone publish` makes them. A fresh node with `--syncmode auto` starts from one if that is clearly faster than snap sync. Needs `--snapshot.key`
          
          [env: ETHREX_SNAPSHOT_URL=]

      --snapshot.key <KEY>
          Ed25519 public key of the snapshots' publisher, 64 hexadecimal digits. The publisher is trusted for what the node cannot check itself
          
          [env: ETHREX_SNAPSHOT_KEY=]

      --snapshot.beacon-url <URL>
          Synced beacon node that has to confirm the snapshot's block as final. Can be repeated. Without any, the publisher's signed word counts
          
          [env: ETHREX_SNAPSHOT_BEACON_URL=]

      --snapshot.max-age <HOURS>
          Oldest snapshot to use, in hours [default: 24]
          
          [env: ETHREX_SNAPSHOT_MAX_AGE=]

      --snapshot.snap-sync-seconds <SECONDS>
          Seconds that a snap sync takes on this machine and network, if you know it better than the built-in estimate
          
          [env: ETHREX_SNAPSHOT_SNAP_SYNC_SECONDS=]

      --trustless [<snapshot_trustless>]
          Never start from a snapshot
          
          [env: ETHREX_TRUSTLESS=]
          [possible values: true, false]

RPC options:
      --http.addr <ADDRESS>
          Listening address for the HTTP JSON-RPC server. Defaults to 127.0.0.1 so the endpoint is only reachable from localhost; pass 0.0.0.0 to bind on all interfaces (only recommended when the node sits behind a trusted firewall or reverse proxy).

          [env: ETHREX_HTTP_ADDR=]
          [default: 127.0.0.1]

      --http.port <PORT>
          Listening port for the http rpc server.

          [env: ETHREX_HTTP_PORT=]
          [default: 8545]

      --http.api <NAMESPACES>
          Comma-separated list of JSON-RPC namespaces exposed on the public HTTP and WebSocket endpoints. Defaults to `eth,net,web3`. Enable `admin`, `debug`, `txpool` or `testing` only when needed; the `engine` namespace is served on the authenticated RPC port and cannot be toggled here.

          [env: ETHREX_HTTP_API=]
          [default: eth,net,web3]

      --rpc.gascap <GAS>
          Upper bound on the gas a simulation RPC (eth_call, eth_estimateGas, eth_createAccessList, debug_traceCall) runs with, whatever the request asks for. The memory a call can use grows with its gas, so the cap bounds what one request can make the node allocate. 0 disables the cap.
          
          [env: ETHREX_RPC_GAS_CAP=]
          [default: 50000000]

      --ws.enabled
          Enable websocket rpc server. Disabled by default.

          [env: ETHREX_ENABLE_WS=]

      --ws.addr <ADDRESS>
          Listening address for the WebSocket JSON-RPC server. When unset it inherits `--http.addr` (loopback by default). Set it equal to the HTTP address to serve HTTP and WebSocket on a single listener.

          [env: ETHREX_WS_ADDR=]

      --ws.port <PORT>
          Listening port for the WebSocket JSON-RPC server. When unset it inherits `--http.port`, so an enabled WebSocket shares the HTTP listener unless a different port is given.

          [env: ETHREX_WS_PORT=]

      --rpc.max-blocks-per-filter <BLOCKS>
          Maximum block range (toBlock - fromBlock) of an eth_getLogs query or log filter poll. A wider query fails with error -32602 before any block is read; a wider poll reports the first part of its range and leaves the rest to the next poll. 0 means no limit.

          [env: ETHREX_RPC_MAX_BLOCKS_PER_FILTER=]
          [default: 100000]

      --rpc.max-logs-per-response <LOGS>
          Maximum logs returned by an eth_getLogs query or log filter poll. A query that matches more fails with error -32602 naming the range to retry with; a poll that matches more reports the blocks before the one that goes over and leaves the rest to the next poll. Queries for a single block, and the first block of a poll, are exempt. 0 means no limit.

          [env: ETHREX_RPC_MAX_LOGS_PER_RESPONSE=]
          [default: 20000]

      --rpc.max-log-query-work <UNITS>
          Maximum scan work of an eth_getLogs query or log filter poll, estimated as the blocks in its range x the addresses in its filter x the alternatives in its largest topic OR-set, each at least 1. A query with no address and no topic filter reads every block in full and counts 100 per block. A query over it fails with error -32005 before any block is read; a poll over it reports the first part of its range that fits and leaves the rest to the next poll. 0 means no limit.

          [env: ETHREX_RPC_MAX_LOG_QUERY_WORK=]
          [default: 10000000]

      --rpc.log-query-work-budget <UNITS>
          Total scan work (see --rpc.max-log-query-work) of the eth_getLogs queries and log filter polls running at once. A query that does not fit fails at once with error -32005. Queries of at most 10000 units do not count against it.

          [env: ETHREX_RPC_LOG_QUERY_WORK_BUDGET=]
          [default: 40000000]

      --authrpc.addr <ADDRESS>
          Listening address for the authenticated rpc server.

          [env: ETHREX_AUTHRPC_ADDR=]
          [default: 127.0.0.1]

      --authrpc.port <PORT>
          Listening port for the authenticated rpc server.

          [env: ETHREX_AUTHRPC_PORT=]
          [default: 8551]

      --authrpc.jwtsecret <JWTSECRET_PATH>
          Receives the jwt secret used for authenticated rpc requests.

          [env: ETHREX_AUTHRPC_JWTSECRET_PATH=]
          [default: jwt.hex]

      --authrpc.max-inflight-body-size <BYTES>
          Maximum request body bytes the authenticated rpc server holds at once, across all connections. It counts body bytes, not all the memory a request takes: parsing one uses about as much again. A request whose Content-Length does not fit waits up to 8 seconds for other requests to finish, and is then rejected with HTTP 503 before its body is read. A chunked body is counted as its chunks arrive, and gets the same 503 if a chunk finds no room within 8 seconds. Each request body is also capped at 128 MiB, and a larger one is rejected with HTTP 413. Must be at least that cap, 134217728.

          [env: ETHREX_AUTHRPC_MAX_INFLIGHT_BODY_SIZE=]
          [default: 536870912]

Block building options:
      --builder.extra-data <EXTRA_DATA>
          Block extra data message.

          [env: ETHREX_BUILDER_EXTRA_DATA=]
          [default: "ethrex 35.0.0"]

      --builder.gas-limit <GAS_LIMIT>
          Target block gas limit.

          [env: ETHREX_BUILDER_GAS_LIMIT=]
          [default: 60000000]

Eth options:
      --eth.rpc-url <RPC_URL>...
          List of rpc urls to use.

          [env: ETHREX_ETH_RPC_URL=]

      --eth.maximum-allowed-max-fee-per-gas <UINT64>
          [env: ETHREX_MAXIMUM_ALLOWED_MAX_FEE_PER_GAS=]
          [default: 10000000000]

      --eth.maximum-allowed-max-fee-per-blob-gas <UINT64>
          [env: ETHREX_MAXIMUM_ALLOWED_MAX_FEE_PER_BLOB_GAS=]
          [default: 10000000000]

      --eth.max-number-of-retries <UINT64>
          [env: ETHREX_MAX_NUMBER_OF_RETRIES=]
          [default: 10]

      --eth.backoff-factor <UINT64>
          [env: ETHREX_BACKOFF_FACTOR=]
          [default: 2]

      --eth.min-retry-delay <UINT64>
          [env: ETHREX_MIN_RETRY_DELAY=]
          [default: 96]

      --eth.max-retry-delay <UINT64>
          [env: ETHREX_MAX_RETRY_DELAY=]
          [default: 1800]

L1 Watcher options:
      --l1.bridge-address <ADDRESS>
          [env: ETHREX_WATCHER_BRIDGE_ADDRESS=]

      --watcher.watch-interval <UINT64>
          How often the L1 watcher checks for new blocks in milliseconds.

          [env: ETHREX_WATCHER_WATCH_INTERVAL=]
          [default: 12000]

      --watcher.max-block-step <UINT64>
          [env: ETHREX_WATCHER_MAX_BLOCK_STEP=]
          [default: 5000]

      --watcher.block-delay <UINT64>
          Number of blocks the L1 watcher waits before trusting an L1 block.

          [env: ETHREX_WATCHER_BLOCK_DELAY=]
          [default: 10]

Block producer options:
      --watcher.l1-fee-update-interval-ms <ADDRESS>
          [env: ETHREX_WATCHER_L1_FEE_UPDATE_INTERVAL_MS=]
          [default: 60000]

      --block-producer.block-time <UINT64>
          How often does the sequencer produce new blocks to the L1 in milliseconds.

          [env: ETHREX_BLOCK_PRODUCER_BLOCK_TIME=]
          [default: 5000]

      --block-producer.coinbase-address <ADDRESS>
          [env: ETHREX_BLOCK_PRODUCER_COINBASE_ADDRESS=]

      --block-producer.base-fee-vault-address <ADDRESS>
          [env: ETHREX_BLOCK_PRODUCER_BASE_FEE_VAULT_ADDRESS=]

      --block-producer.operator-fee-vault-address <ADDRESS>
          [env: ETHREX_BLOCK_PRODUCER_OPERATOR_FEE_VAULT_ADDRESS=]

      --block-producer.operator-fee-per-gas <UINT64>
          Fee that the operator will receive for each unit of gas consumed in a block.

          [env: ETHREX_BLOCK_PRODUCER_OPERATOR_FEE_PER_GAS=]

      --block-producer.l1-fee-vault-address <ADDRESS>
          [env: ETHREX_BLOCK_PRODUCER_L1_FEE_VAULT_ADDRESS=]

Proposer options:
      --elasticity-multiplier <UINT64>
          [env: ETHREX_PROPOSER_ELASTICITY_MULTIPLIER=]
          [default: 2]

L1 Committer options:
      --committer.l1-private-key <PRIVATE_KEY>
          Private key of a funded account that the sequencer will use to send commit txs to the L1.

          [env: ETHREX_COMMITTER_L1_PRIVATE_KEY=]

      --committer.remote-signer-url <URL>
          URL of a Web3Signer-compatible server to remote sign instead of a local private key.

          [env: ETHREX_COMMITTER_REMOTE_SIGNER_URL=]

      --committer.remote-signer-public-key <PUBLIC_KEY>
          Public key to request the remote signature from.

          [env: ETHREX_COMMITTER_REMOTE_SIGNER_PUBLIC_KEY=]

      --l1.on-chain-proposer-address <ADDRESS>
          [env: ETHREX_COMMITTER_ON_CHAIN_PROPOSER_ADDRESS=]

      --committer.commit-time <UINT64>
          How often does the sequencer commit new blocks to the L1 in milliseconds.

          [env: ETHREX_COMMITTER_COMMIT_TIME=]
          [default: 60000]

      --committer.batch-gas-limit <UINT64>
          Maximum gas limit for the batch

          [env: ETHREX_COMMITTER_BATCH_GAS_LIMIT=]

      --committer.first-wake-up-time <UINT64>
          Time to wait before the sequencer seals a batch when started. After committing the first batch, `committer.commit-time` will be used.

          [env: ETHREX_COMMITTER_FIRST_WAKE_UP_TIME=]

      --committer.arbitrary-base-blob-gas-price <UINT64>
          [env: ETHREX_COMMITTER_ARBITRARY_BASE_BLOB_GAS_PRICE=]
          [default: 1000000000]

Proof coordinator options:
      --proof-coordinator.l1-private-key <PRIVATE_KEY>
          Private key of a funded account that the sequencer will use to send verify txs to the L1. Has to be a different account than --committer-l1-private-key.

          [env: ETHREX_PROOF_COORDINATOR_L1_PRIVATE_KEY=]

      --proof-coordinator.tdx-private-key <PRIVATE_KEY>
          Private key of a funded account that the TDX tool will use to send the tdx attestation to L1.

          [env: ETHREX_PROOF_COORDINATOR_TDX_PRIVATE_KEY=]

      --proof-coordinator.qpl-tool-path <QPL_TOOL_PATH>
          Path to the QPL tool that will be used to generate TDX quotes.

          [env: ETHREX_PROOF_COORDINATOR_QPL_TOOL_PATH=]
          [default: ./tee/contracts/automata-dcap-qpl/automata-dcap-qpl-tool/target/release/automata-dcap-qpl-tool]

      --proof-coordinator.remote-signer-url <URL>
          URL of a Web3Signer-compatible server to remote sign instead of a local private key.

          [env: ETHREX_PROOF_COORDINATOR_REMOTE_SIGNER_URL=]

      --proof-coordinator.remote-signer-public-key <PUBLIC_KEY>
          Public key to request the remote signature from.

          [env: ETHREX_PROOF_COORDINATOR_REMOTE_SIGNER_PUBLIC_KEY=]

      --proof-coordinator.addr <IP_ADDRESS>
          Set it to 0.0.0.0 to allow connections from other machines.

          [env: ETHREX_PROOF_COORDINATOR_LISTEN_ADDRESS=]
          [default: 127.0.0.1]

      --proof-coordinator.port <UINT16>
          [env: ETHREX_PROOF_COORDINATOR_LISTEN_PORT=]
          [default: 3900]

      --proof-coordinator.send-interval <UINT64>
          How often does the proof coordinator send proofs to the L1 in milliseconds.

          [env: ETHREX_PROOF_COORDINATOR_SEND_INTERVAL=]
          [default: 5000]

Based options:
      --state-updater.sequencer-registry <ADDRESS>
          [env: ETHREX_STATE_UPDATER_SEQUENCER_REGISTRY=]

      --state-updater.check-interval <UINT64>
          [env: ETHREX_STATE_UPDATER_CHECK_INTERVAL=]
          [default: 1000]

      --block-fetcher.fetch_interval_ms <UINT64>
          [env: ETHREX_BLOCK_FETCHER_FETCH_INTERVAL_MS=]
          [default: 5000]

      --fetch-block-step <UINT64>
          [env: ETHREX_BLOCK_FETCHER_FETCH_BLOCK_STEP=]
          [default: 5000]

      --based
          [env: ETHREX_BASED=]

Aligned options:
      --aligned
          [env: ETHREX_ALIGNED_MODE=]

      --aligned-verifier-interval-ms <ETHREX_ALIGNED_VERIFIER_INTERVAL_MS>
          [env: ETHREX_ALIGNED_VERIFIER_INTERVAL_MS=]
          [default: 5000]

      --aligned.beacon-url <BEACON_URL>...
          List of beacon urls to use.

          [env: ETHREX_ALIGNED_BEACON_URL=]

      --aligned-network <ETHREX_ALIGNED_NETWORK>
          L1 network name for Aligned sdk

          [env: ETHREX_ALIGNED_NETWORK=]
          [default: devnet]

      --aligned.from-block <BLOCK_NUMBER>
          Starting L1 block number for proof aggregation search. Helps avoid scanning blocks from before proofs were being sent.

          [env: ETHREX_ALIGNED_FROM_BLOCK=]

      --aligned.resubmission-timeout <SECONDS>
          Timeout in seconds before resending a proof not yet verified on-chain. Required when --aligned is enabled. Aligned typically aggregates once per day, so this value should be set accordingly (e.g. 86400 for 24h).

          [env: ETHREX_ALIGNED_RESUBMISSION_TIMEOUT_SECS=]

      --aligned.fee-estimate <FEE_ESTIMATE>
          Fee estimate for Aligned sdk

          [env: ETHREX_ALIGNED_FEE_ESTIMATE=]
          [default: instant]

Admin server options:
      --admin-server.addr <IP_ADDRESS>
          [env: ETHREX_ADMIN_SERVER_LISTEN_ADDRESS=]
          [default: 127.0.0.1]

      --admin-server.port <UINT16>
          [env: ETHREX_ADMIN_SERVER_LISTEN_PORT=]
          [default: 5555]

L2 options:
      --validium
          If true, L2 will run on validium mode as opposed to the default rollup mode, meaning it will not publish blobs to the L1.

          [env: ETHREX_L2_VALIDIUM=]

      --sponsorable-addresses <SPONSORABLE_ADDRESSES_PATH>
          Path to a file containing addresses of contracts to which ethrex_SendTransaction should sponsor txs

          [env: ETHREX_SPONSORABLE_ADDRESSES_PATH=]

      --sponsor-private-key <SPONSOR_PRIVATE_KEY>
          The private key of ethrex L2 transactions sponsor.

          [env: SPONSOR_PRIVATE_KEY=]
          [default: 0xffd790338a2798b648806fc8635ac7bf14af15425fed0c8f25bcc5febaa9b192]

      --sponsored-gas-limit <GAS_LIMIT>
          Maximum gas limit for sponsored transactions. Transactions that estimate more gas than this will be rejected.

          [env: ETHREX_SPONSORED_GAS_LIMIT=]
          [default: 500000]

      --http.api.ethrex <BOOLEAN>
          Expose L2-specific ethrex_* RPC methods over HTTP/WS. Enabled by default for L2 nodes.

          [env: ETHREX_HTTP_API_ETHREX=]
          [default: true]

Monitor options:
      --no-monitor
          [env: ETHREX_NO_MONITOR=]
```

## ethrex l2 prover

```
Initialize an ethrex prover

Usage: ethrex l2 prover [OPTIONS] --proof-coordinators <URL>...

Options:
  -h, --help
          Print help (see a summary with '-h')

Prover client options:
      --backend <BACKEND>
          [env: PROVER_CLIENT_BACKEND=]
          [default: exec]
          [possible values: exec, sp1, risc0]

      --proof-coordinators <URL>...
          URLs of all the sequencers' proof coordinator

          [env: PROVER_CLIENT_PROOF_COORDINATOR_URL=]

      --proving-time <PROVING_TIME>
          Time to wait before requesting new data to prove

          [env: PROVER_CLIENT_PROVING_TIME=]
          [default: 5000]

      --log.level <LOG_LEVEL>
          Possible values: info, debug, trace, warn, error

          [env: PROVER_CLIENT_LOG_LEVEL=]
          [default: INFO]

      --sp1-server <URL>
          Ignored: SP1 6 proves on the local sp1-gpu-server and has no remote prover server

          [env: ETHREX_SP1_SERVER=]
```
