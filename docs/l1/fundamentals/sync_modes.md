# Sync Modes

## Auto (default)

A fresh node starts from a signed snapshot if `--snapshot.url` and `--snapshot.key` are set and that
is clearly faster than snap sync. In every other case, `auto` is snap sync. See [How a node chooses
its first sync](../architecture/sync_auto.md).

## Full sync

Full syncing works by downloading and executing every block from genesis. This means that full syncing will only work for networks that started after [The Merge](https://ethereum.org/en/roadmap/merge/), as ethrex only supports post merge execution.

## Snap sync

For snap sync, you can view the [main document here](./snap_sync.md).

### snap/2 (EIP-8189)

ethrex advertises `snap/2` alongside `snap/1` unless its own state sync still
depends on `GetTrieNodes`, which snap/2 removes; the version is negotiated
per-peer at handshake.

On a post-Amsterdam chain with a `snap/2` peer available, state sync downloads
flat key-value state, patches it with the block access lists of the blocks that
passed while it downloaded, then rebuilds every trie locally and verifies the
result against the pivot's state root. There is no trie healing at all.

It falls back to `snap/1` when no `snap/2` peer is available, when the pivot is
pre-Amsterdam, or when BAL validation fails.

Implementation notes and known gaps are in
[snap/2 internals](../../internal/l1/snap_v2.md).

## Witness sync (Instant Sync Stage 1)

Witness mode (`--syncmode witness`) enables the Stage 1 stateless witness verification coordinator alongside background Snap Sync and coherent handoff to local storage. Stage 1 requires an in-process witness producer (`WitnessSyncCoordinator::validate_and_apply_witness_block`); standalone `--syncmode witness` without an attached witness producer operates through background Snap Sync until automatic network witness ingress lands in Stage 2. See [Instant Sync](../running/instant_sync.md) for details.

## Historical chain backfill

A snap-synced node keeps only block **headers** below the sync pivot, so
historical RPC queries for pre-pivot blocks (`eth_getBlockByNumber`,
`eth_getBlockReceipts`, `eth_getTransactionByHash`, `eth_getLogs`, …) return
empty. Historical chain backfill is an **opt-in** background process
(`--history.chain postmerge`) that downloads and validates the missing bodies and
receipts after snap sync completes, so the node can serve those queries.

See [Historical chain backfill](./history_backfill.md) for the flags, how it
works, durability across restarts, and its limitations.
