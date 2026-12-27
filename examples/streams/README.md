# `Ethrex Streams` Example Consumers

Runnable, zero-dependency consumers for `ethrex`'s out-of-process execution stream (`--stream.enabled`).

## Quick Start

1. Start `ethrex` with `--stream.enabled`:

   ```sh
   # Against a local dev node (1-second dev blocks):
   ethrex --dev --datadir memory --stream.enabled --stream.socket /tmp/ethrex-stream.sock

   # Or alongside a synced Mainnet / testnet node (socket defaults to <effective_datadir>/ethrex-stream.sock):
   ethrex --network mainnet --datadir /var/lib/ethrex --stream.enabled
   ```

2. Connect the stdlib-only Python 3 subscriber (use `/var/lib/ethrex/mainnet/ethrex-stream.sock` for the Mainnet command above):

   ```sh
   python3 examples/streams/subscribe.py --socket /tmp/ethrex-stream.sock
   ```

3. Optional filters and replay:

   ```sh
   # Replay from block 100 and stream only logs (omit receipts and state diffs):
   python3 examples/streams/subscribe.py \
     --socket /tmp/ethrex-stream.sock \
     --from-block 100 \
     --no-receipts \
     --no-state-diffs
   ```

See `docs/l1/running/streams.md` for the full NDJSON v1 wire protocol specification and safety guarantees.
