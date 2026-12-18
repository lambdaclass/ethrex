# `ethrex fork` Examples

Runnable walkthroughs demonstrating `ethrex fork` (zero-copy EthrexDB/LEVM Anvil replacement).

## Quick Start

Start `ethrex fork` in genesis mode, against a quiescent synced datadir, or against a remote RPC:

```sh
# Instant local genesis (zero disk, zero sync):
ethrex fork --port 8545

# Zero-copy read-only mount of a synced datadir (build with `--features ethrexdb` for EthrexDB datadirs):
ethrex fork --datadir /var/lib/ethrex --port 8545

# Cryptographically verified remote RPC fork:
ethrex fork --fork-url https://eth.llamarpc.com --port 8545
```

## Scripts

1. **`curl_walkthrough.sh`** — Pure `curl` + `python3` walkthrough exercising:
   - `eth_chainId` & `eth_blockNumber`
   - `evm_snapshot` (copy-on-write snapshot)
   - `anvil_setBalance` & `anvil_impersonateAccount`
   - `eth_sendTransaction` & `eth_getTransactionReceipt`
   - `evm_increaseTime` & `anvil_mine` (multi-block)
   - `evm_revert` (instant rollback)
   - `anvil_reset` (reset to pinned base)

   ```sh
   ./examples/fork/curl_walkthrough.sh http://127.0.0.1:8545
   ```

2. **`foundry_fork_demo.sh`** — Foundry `cast` walkthrough showing drop-in Anvil compatibility:

   ```sh
   ./examples/fork/foundry_fork_demo.sh http://127.0.0.1:8545
   ```

3. **`branch_diff_demo.sh`** — Isolated Git-style branching & exact state-diff walkthrough (`ethrex_branch*`):
   - Preserves the caller's active branch via an isolated demo base branch and cleans up automatically on exit
   - `ethrex_branchCreate` & `ethrex_branchCheckout` across two parallel scenarios
   - Divergent `anvil_setBalance`, `anvil_setStorageAt`, bytecode upgrade (`anvil_setCode`), and verified contract calls
   - `ethrex_branchList` (active status, `parentBranch`, `dirtyAccounts`, `dirtySlots`)
   - `ethrex_branchDiff` (exact balance, nonce, bytecode, and per-slot storage diffs)
   - `ethrex_branchDelete` (automatic cleanup on exit)

   ```sh
   ./examples/fork/branch_diff_demo.sh http://127.0.0.1:8545
   ```

See `docs/l1/running/fork.md` for the full CLI reference, RPC compatibility highlights, and read-only safety guarantees.
