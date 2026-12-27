# Local EthrexDB v6 snapshots

`ethrex-clone` is a standalone offline prototype for the execution state file.
It does not package contract bytecode in `ethrexdb.code`, chain history, or
consensus data. Keep the result in a staging directory. It cannot bootstrap
a node on its own.

## Round trip

From the workspace root, point `SOURCE` at a stopped node's `ethrexdb.dat`.
Use an object directory outside the node datadir, on a local filesystem you
control. The source is opened read-only under a shared file lock. Packing
needs room for a temporary database snapshot plus the new chunks, up to
roughly twice the snapshot size. Restore needs another snapshot's worth of
space while the objects remain on disk.

```sh
cargo build --locked -p ethrex-clone
CLONE=./target/debug/ethrex-clone
ID=$("$CLONE" pack "$SOURCE" ./objects)
cat "./objects/$ID"
```

Obtain the **same block's** execution block number, hash and state root from
an independently authenticated header. Use decimal for the number and
lowercase `0x`-prefixed, 32-byte hex values for both hashes. Set
`BLOCK_NUMBER`, `BLOCK_HASH` and `STATE_ROOT` accordingly. Copying these
values from the manifest would only check internal consistency.

```sh
"$CLONE" restore ./objects "$ID" ./restored.dat \
  --block-number "$BLOCK_NUMBER" --block-hash "$BLOCK_HASH" --state-root "$STATE_ROOT"

"$CLONE" verify ./restored.dat \
  --block-number "$BLOCK_NUMBER" --block-hash "$BLOCK_HASH" --state-root "$STATE_ROOT"
```

## What gets checked

- Pack snapshots the durable head with EthrexDB's snapshot API, audits the
  allocator, and recomputes the Ethereum state root from disk before publishing.
- Version 1 stores ordered 8 MiB chunks with a possibly shorter final chunk.
  Each file is named by its lowercase SHA-256 digest, including the JSON
  manifest. Pack checks existing objects before reusing them. The manifest is
  published last. Interrupted packs can leave reusable, unreferenced chunks.
- Restore checks the manifest digest, version, checkpoint, lengths and every
  chunk digest. It audits and recomputes the root again on the assembled
  temporary file before publishing it without overwriting an existing path.
- The caller supplies the trusted header. The tool does not follow consensus,
  authenticate all physical database metadata, or verify historical execution.
  Use only locally controlled object stores and trusted manifest IDs. Raw
  database pages can include unused bytes. Do not publish them as public
  snapshots without a separate review.

Run the focused tests with `cargo test --locked -p ethrex-clone`.
