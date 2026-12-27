# Ethrex Streams (Out-of-Process Execution Stream)

`Ethrex Streams` is a **reorg-aware, out-of-process execution stream** built into `ethrex` (with zero allocations, clones, locks, or witness/BAL changes on the hot path when disabled) — an out-of-process alternative to Reth ExEx that lets indexers, MEV monitors, bridges, analytics pipelines, and custom services consume live canonical blocks, receipts, logs, and exact post-execution `AccountUpdate` state diffs over a local Unix domain socket **without linking into `ethrex`, without blocking `engine_newPayload` / `forkchoice_update`, and in any programming language**.

---

## Quick Start

### 1. Enable the stream server on `ethrex`

**Via CLI flags:**

```sh
ethrex \
  --network mainnet \
  --datadir /var/lib/ethrex \
  --stream.enabled \
  --stream.socket /var/lib/ethrex/mainnet/ethrex-stream.sock
```

If `--stream.socket` is omitted on a persistent datadir, it defaults to `<effective_datadir>/ethrex-stream.sock`. (When using `--datadir memory`, pass `--stream.socket <PATH>` explicitly.)

**Or via `ethrex.toml`:**

```toml
[stream]
enabled = true
socket = "/var/lib/ethrex/mainnet/ethrex-stream.sock"
buffer_blocks = 256
max_subscribers = 64
```

```sh
ethrex --config /path/to/ethrex.toml
```

### 2. Connect a consumer

Run the stdlib-only Python3 consumer in `examples/streams/subscribe.py`:

```sh
python3 examples/streams/subscribe.py \
  --socket /var/lib/ethrex/mainnet/ethrex-stream.sock
```

Or replay recent blocks from a specific block number inside the ring buffer:

```sh
python3 examples/streams/subscribe.py \
  --socket /var/lib/ethrex/mainnet/ethrex-stream.sock \
  --from-block 21000000
```

---

## CLI & `ethrex.toml` Options

| CLI Flag | `ethrex.toml` Key | Default | Description |
| --- | --- | --- | --- |
| `--stream.enabled` | `stream.enabled` | `false` | Enable the Ethrex Streams Unix domain socket server (no stream allocations, clones, or locks when disabled). |
| `--stream.socket` | `stream.socket` | `<datadir>/ethrex-stream.sock` | Unix domain socket path (created with `0600` owner-only permissions; stale sockets are cleaned up safely while live sockets fail closed). |
| `--stream.buffer-blocks` | `stream.buffer_blocks` | `256` | Number of recent canonical blocks retained in the in-memory replay ring buffer (`1..=4096`). |
| `--stream.max-subscribers` | `stream.max_subscribers` | `64` | Maximum concurrent connected stream subscribers (`1..=1024`). |

Precedence follows standard `ethrex` rules: **explicit CLI flags > `ethrex.toml` > typed defaults**.

---

## NDJSON Wire Protocol (v1)

Communication uses newline-delimited JSON (`NDJSON`) over the Unix domain socket.

### 1. Client Handshake (single NDJSON line, `<= 16 KiB`, `5 s` timeout)

Each message MUST be serialized on a single line terminated by `\n`:

```json
{"type":"subscribe","fromBlock":21000000,"includeReceipts":true,"includeLogs":true,"includeStateDiffs":true}
```

- `fromBlock` (optional): replay buffered canonical events starting from this block number, then seamlessly continue with live events (zero dropped reorgs, zero gap, zero duplicate `seq`). Passing `fromBlock == headBlockNumber + 1` starts live-only streaming from the next block (`replayedEvents: 0`, skipping retained historical/shortening-reorg events because the consumer already holds canonical state through `headBlockNumber`). Omit or set `null` for live-only streaming. Values older than `earliestBufferedBlock` or strictly greater than `headBlockNumber + 1` fail closed with `from_block_out_of_range`.
- `includeReceipts`, `includeLogs`, `includeStateDiffs` (optional, default `true`): toggle payload sections per subscriber to control bandwidth.

### 2. Server Acknowledgement

```json
{
  "type": "subscribed",
  "version": 1,
  "chainId": 1,
  "subscriberId": 1,
  "headBlockNumber": 21000005,
  "bufferBlocks": 256,
  "replayedEvents": 6
}
```

If `fromBlock` is outside the retained replay window (evicted or `> head + 1`), the server fails closed and closes the connection:

```json
{
  "type": "error",
  "code": "from_block_out_of_range",
  "message": "requested fromBlock 20999000 is outside retained replay buffer",
  "earliestBufferedBlock": 20999750,
  "headBlockNumber": 21000005
}
```

### 3. Canonical Commit Event (`chain_committed`)

Emitted after canonical fork-choice persistence succeeds with `reorg_depth == 0` (each NDJSON event frame is streamed directly through a reusable `64 KiB` per-connection chunk buffer with incremental `64 MiB` frame size enforcement and a `10 s` end-to-end encode + write + flush deadline):

```json
{
  "type": "chain_committed",
  "seq": 42,
  "blocks": [
    {
      "number": 21000006,
      "hash": "0x...",
      "parentHash": "0x...",
      "stateRoot": "0x...",
      "receiptsRoot": "0x...",
      "timestamp": 1730000012,
      "gasLimit": 30000000,
      "gasUsed": 15000000,
      "baseFeePerGas": 1000000000,
      "coinbase": "0x...",
      "transactionCount": 1,
      "transactionHashes": ["0x..."],
      "receipts": [
        {
          "txIndex": 0,
          "txHash": "0x...",
          "succeeded": true,
          "cumulativeGasUsed": 21000,
          "logCount": 1
        }
      ],
      "logs": [
        {
          "txIndex": 0,
          "txHash": "0x...",
          "logIndex": 0,
          "address": "0x...",
          "topics": ["0x..."],
          "data": "0x..."
        }
      ],
      "stateDiffs": [
        {
          "address": "0x...",
          "removed": false,
          "removedStorage": false,
          "nonce": 5,
          "balance": "0x...",
          "codeHash": "0x...",
          "code": "0x6080...",
          "storage": {
            "0x0000000000000000000000000000000000000000000000000000000000000001": "0x2a"
          }
        }
      ]
    }
  ]
}
```

**`stateDiffs` availability contract:** Locally executed blocks whose staged/cached diffs are retained emit exact post-execution `AccountUpdate` arrays (`[...]` — empty array `[]` when a block had no state changes). Optional fields such as `code` are emitted only when present (for example, contract deployment). When a block's execution diffs were evicted from the bounded in-memory caches or the block is reconstructed from cold `Store` fallback (for example, reverting a historical block committed before a restart), `stateDiffs` is explicitly `null` rather than `[]` so consumers never confuse unavailable diffs with zero state changes.

**External canonical updates & fail-closed resync:** If canonical state jumps via full sync, snap sync, an indeterminate commit, or missing historical block data, Streams clears its replay ring and emits `lagged` to all connected subscribers so consumers resynchronize cleanly.

### 4. Canonical Reorg Event (`chain_reorged`)

Emitted after canonical fork-choice persistence succeeds across a branch switch (`reorg_depth > 0`):

```json
{
  "type": "chain_reorged",
  "seq": 43,
  "commonAncestorNumber": 21000004,
  "commonAncestorHash": "0x...",
  "reverted": [ "... descending: [old_tip ..= common_ancestor + 1] ..." ],
  "committed": [ "... ascending: [common_ancestor + 1 ..= new_tip] ..." ]
}
```

Consumers unwind `reverted` in order and then apply `committed` in order.

### 5. Slow Subscriber Backpressure (`lagged`)

```json
{
  "type": "lagged",
  "reason": "subscriber fell behind bounded event queue or replay continuity reset; reconnect and resync",
  "headBlockNumber": 21000010
}
```

`headBlockNumber` is nullable (`u64 | null`, for example `null` if storage entered an indeterminate state). Delivery of the `lagged` notice is best-effort under the per-frame write timeout if the subscriber's socket buffer is stalled or already closed; incremental chunked streaming can also close the socket mid-frame on timeout or frame-size overflow, so consumers MUST discard any unterminated trailing line without a `\n` delimiter and treat both `lagged` and unexpected EOF as a signal to reconnect and resync.

---

## Safety & Performance Guarantees

1. **Minimal disabled-path cost:** `Blockchain` stores `OnceLock<Arc<StreamHub>>`. When `--stream.enabled` is `false` (default), `engine_newPayload` and `forkchoice_update` execute only `OnceLock::get()` branch checks with zero stream allocations, zero stream clones, zero stream locks, zero channel operations, and unchanged witness/BAL behavior.
2. **Decoupled bounded publisher:** Confirmed FCU transitions are enqueued from inside `Store`'s cancellation-safe commit callback via O(1) non-blocking `try_send` into a bounded ingestion queue. A dedicated background dispatcher resolves block data off the async executor and fans out via bounded per-subscriber event and byte queues (`try_send`), marking slow subscribers `lagged` and disconnecting them without stalling FCU.
3. **Bounded memory & chunked streaming:** Staging cache, canonical cache, replay ring, and per-subscriber queues enforce strict count and conservative byte budgets. Each connection streams JSON directly through a single reusable `<= 64 KiB` chunk buffer with incremental `64 MiB` per-frame size enforcement and cooperative runtime yielding — zero whole-frame allocations, zero blocking encoder pools, and complete isolation so stalled subscribers cannot starve healthy subscribers.
4. **Socket hygiene:** The Unix socket acquires a non-blocking exclusive sibling lockfile (`.<socket>.lock`, `0600`) to serialize concurrent startups on fresh or stale paths, is staged inside a private `0700` directory, `chmod 0600` before exposure, refuses symlinks, non-socket files, or live listeners (bounded 500 ms probe), validates `sun_path` length, and unlinks only its own `(dev, ino)` inode on shutdown before releasing its lock.
