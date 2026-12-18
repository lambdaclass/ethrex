# `ethrex` Local Fork Examples

Runnable walkthroughs demonstrating `ethrex`'s built-in isolated local fork JSON-RPC server (`--fork.enabled`).

## Quick Start

Start `ethrex` with `--fork.enabled` against either a synced datadir or an instant in-memory node:

```sh
# Against a synced Mainnet datadir (zero-copy fork of live Mainnet state):
ethrex --network mainnet --datadir /var/lib/ethrex --fork.enabled --fork.port 8546

# Or instant local in-memory node (zero disk, zero sync):
ethrex --network fixtures/genesis/l1.json --datadir memory --p2p.disabled --fork.enabled --fork.port 8546
```

## Scripts

1. **`curl_walkthrough.sh`** — Pure `curl` + `python3` walkthrough exercising:
   - `eth_chainId` & `eth_blockNumber`
   - `evm_snapshot` (`O(1)` snapshot)
   - `anvil_setBalance` & `anvil_impersonateAccount`
   - `eth_sendTransaction` & `eth_getTransactionReceipt`
   - `evm_increaseTime` & `evm_mine` (multi-block)
   - `evm_revert` (instant rollback)
   - `anvil_reset` (re-pin to canonical head)

   ```sh
   ./examples/fork/curl_walkthrough.sh http://127.0.0.1:8546
   ```

2. **`foundry_fork_demo.sh`** — Foundry `cast` walkthrough showing drop-in Anvil compatibility:

   ```sh
   ./examples/fork/foundry_fork_demo.sh http://127.0.0.1:8546
   ```

See [`docs/l1/running/fork.md`](../../docs/l1/running/fork.md) for the complete cheatcode compatibility matrix and architecture details.
