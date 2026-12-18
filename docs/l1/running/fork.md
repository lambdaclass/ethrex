# Local Fork Mode (`ethrex fork`)

`ethrex` includes a built-in, zero-copy, isolated **in-process local fork JSON-RPC server** that lets you fork a synced local node (Mainnet, testnet, or local genesis) using an `O(1)` pinned `StateBranch` handle clone (sub-millisecond session creation and `evm_snapshot`/`evm_revert` handle swaps on local test fixtures, targeting `< 50 ms` on synced nodes without copying state; discarding snapshots releases their retained overlays/indexes) supporting the core Stage 1 Anvil/Hardhat cheatcodes listed below — **without remote RPC rate limits, without duplicating terabytes of state, and without ever mutating your canonical node**.

---

## 10-Second Anvil Migration Guide

### 1. Start `ethrex` with the isolated fork listener enabled

**Alongside a synced Mainnet node (recommended — zero-copy Mainnet fork):**

```sh
ethrex \
  --network mainnet \
  --datadir /var/lib/ethrex \
  --fork.enabled \
  --fork.addr 127.0.0.1 \
  --fork.port 8546
```

**Or try it immediately with an in-memory local genesis (zero disk, zero sync):**

```sh
ethrex \
  --network fixtures/genesis/l1.json \
  --datadir memory \
  --p2p.disabled \
  --fork.enabled \
  --fork.port 8546
```

**Or configure it in `ethrex.toml`:**

```toml
[fork]
enabled = true
addr = "127.0.0.1"
port = 8546
auto_impersonate = false
```

```sh
ethrex --config /path/to/ethrex.toml
```

### 2. Point Foundry (`forge` / `cast`) or Hardhat straight at `http://127.0.0.1:8546`

**Foundry `forge test`:**

```sh
forge test --fork-url http://127.0.0.1:8546
```

**Foundry `cast`:**

```sh
export ETH_RPC_URL=http://127.0.0.1:8546

# Snapshot current fork state in O(1)
SNAP=$(cast rpc evm_snapshot | tr -d '"')

# Fund & impersonate any address on the fork branch
cast rpc anvil_setBalance 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045 0x56bc75e2d63100000
cast rpc anvil_impersonateAccount 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045

# Send an unsigned impersonated transaction (auto-mined on the fork branch)
cast send --unlocked \
  --from 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045 \
  0x000000000000000000000000000000000000dEaD \
  --value 1ether

# Advance time by 1 hour and mine 5 blocks
cast rpc evm_increaseTime 3600
cast rpc evm_mine '{"blocks": 5, "interval": 12}'

# Roll back instantaneously to the snapshot
cast rpc evm_revert "$SNAP"

# Re-pin to the canonical node's latest synced head
cast rpc anvil_reset
```

**Hardhat (`hardhat.config.ts`):**

```ts
networks: {
  ethrexFork: {
    url: "http://127.0.0.1:8546",
  },
}
```

See runnable scripts in [`examples/fork/`](https://github.com/lambdaclass/ethrex/tree/main/examples/fork).

---

## CLI & `ethrex.toml` Options

| CLI Flag | `ethrex.toml` Key | Default | Description |
| --- | --- | --- | --- |
| `--fork.enabled` | `fork.enabled` | `false` | Enable the isolated in-process fork JSON-RPC listener. **Zero overhead when disabled.** |
| `--fork.addr` | `fork.addr` | `127.0.0.1` | Bind address for the fork JSON-RPC server (strictly loopback by default; warns loudly if non-loopback since cheatcodes are unauthenticated). |
| `--fork.port` | `fork.port` | `8546` | Listen port for the fork JSON-RPC server. Must not collide with `--http.port`, `--authrpc.port`, or `--ws.port`. |
| `--fork.auto-impersonate` | `fork.auto_impersonate` | `false` | Automatically impersonate all senders on fork `eth_sendTransaction` calls without requiring `anvil_impersonateAccount` first (requires `--fork.enabled`). |

Precedence follows standard `ethrex` configuration rules: **explicit CLI flags > `ethrex.toml` > typed defaults**.

---

## RPC & Cheatcode Compatibility Matrix (Stage 1)

### Fork Cheatcodes (`evm_*`, `anvil_*`, `hardhat_*`)

| Method | Aliases | Behavior |
| --- | --- | --- |
| `evm_snapshot` | — | Captures a copy-on-write (`Arc`-backed) snapshot of the fork branch (overlay, synthetic chain index, impersonation set, and `EthrexDB::StateBranch` handle clone) and returns a hex snapshot ID (up to `1,024` live snapshots). |
| `evm_revert` | — | Restores a snapshot via `Arc` handle swaps, returning `true` (or `false` if unknown) and discarding newer nested snapshots (matching Anvil/Hardhat/Ganache). |
| `evm_mine` | `anvil_mine`, `hardhat_mine` | Mines 1 or `N` blocks locally on the fork branch with full LEVM execution, EIP-4788/2935 system calls, receipts, logs, blooms, and authenticated state roots. Supports `[]`, `[timestamp]`, `[{ "blocks": N, "interval": S }]`, and `[blocks, interval]` (for `anvil_mine`/`hardhat_mine`). |
| `evm_increaseTime` | — | Adds `seconds` (hex or integer) to the next mined block's timestamp offset. |
| `evm_setNextBlockTimestamp` | — | Sets the exact Unix timestamp (`> parent.timestamp`) for the next mined block. |
| `anvil_impersonateAccount` | `hardhat_impersonateAccount` | Authorizes unsigned `eth_sendTransaction` calls from `address` on the fork branch. |
| `anvil_stopImpersonatingAccount` | `hardhat_stopImpersonatingAccount` | Revokes impersonation for `address`. |
| `anvil_autoImpersonateAccount` | — | Toggles global auto-impersonation (`true` / `false`) on the fork branch. |
| `anvil_setBalance` | `hardhat_setBalance` | Overrides an account's ETH balance (wei) on the fork branch immediately. |
| `anvil_setStorageAt` | `hardhat_setStorageAt` | Overrides a storage slot on the fork branch immediately (accepts both 32-byte `H256` and short hex quantity keys/values). |
| `anvil_setCode` | `hardhat_setCode` | Replaces contract bytecode on the fork branch immediately (`0x` clears code). |
| `anvil_setNonce` | `hardhat_setNonce` | Overrides an account's nonce on the fork branch immediately. |
| `anvil_reset` | `hardhat_reset` | Atomically re-pins the fork branch to the node's latest canonical head (or `{ "forking": { "blockNumber": N } }` / `N` for a specific locally available block), clearing all synthetic blocks, overlays, and snapshots. If the target block is unavailable, the active fork session is left untouched. |

### Standard Ethereum RPC Methods (Routed Through the Fork Branch)

| Method | Fork Behavior |
| --- | --- |
| `eth_chainId`, `net_version`, `web3_clientVersion` | Reports the forked network's chain ID and client version. |
| `eth_blockNumber` | Returns the current fork head block number (canonical base + mined synthetic blocks). |
| `eth_gasPrice`, `eth_maxPriorityFeePerGas` | Returns fork-head EIP-1559 fee hints. |
| `eth_getBalance`, `eth_getStorageAt`, `eth_getCode`, `eth_getTransactionCount` | Reads through the fork overlay at `latest`/synthetic heights (including live `anvil_set*` mutations) and historical canonical state `<= fork_base_number`. |
| `eth_call`, `eth_estimateGas` | Executes via LEVM against the resolved fork block (including optional 3rd/4th param State & Block Override Sets) without mutating fork or canonical state. |
| `eth_sendTransaction` | Executes and auto-mines an impersonated transaction on the fork branch (auto-filling nonce, EIP-1559 fees, and gas estimate when omitted). |
| `eth_sendRawTransaction` | Verifies the signature and auto-mines a signed RLP transaction on the fork branch. **Never touches canonical mempool or P2P gossip.** |
| `eth_getTransactionReceipt`, `eth_getTransactionByHash` | Resolves synthetic fork transactions first, falling back to canonical history strictly `<= fork_base_number`. |
| `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getBlockReceipts` | Serves synthetic mined blocks and canonical blocks strictly `<= fork_base_number` (never leaking post-fork canonical blocks). |
| `eth_getLogs` | Filters logs across synthetic mined blocks and canonical history up to the fork head (bounded by `--rpc.max-blocks-per-filter` / `--rpc.max-logs-per-response`). |

---

## Architecture & Canonical Safety Guarantees

Stage 1 enforces strict isolation between the live canonical node and the local fork sandbox:

1. **In-process pinned snapshot (never cross-process DB mounting):** Opening a live writable `ethrexdb.dat` or RocksDB directory from a second OS process risks lock conflicts and file corruption. Running the fork listener in-process shares the read-only snapshot layer safely with zero data duplication.
2. **Zero canonical mutation:** `ForkSession` holds strictly read-only views into `Store` (`Store::state_view_no_cache`, `Store::get_account_code_no_cache`, `Store::get_code_metadata_no_cache`) and `Blockchain` (`new_evm` / `new_overlaid_evm`). It never calls any `Store` write/commit/FCU/backfill API, never mutates canonical `FlatStateCache`, `HeadStateReads`, or code/metadata caches, never submits transactions to the canonical mempool, and never broadcasts over P2P.
3. **Native `EthrexDB::StateBranch` with automatic depth compaction:** On `EthrexDB` (Format v2/v6), each fork session opens a private `EthrexDB::StateBranch` pinned at the fork block. `evm_snapshot` and `evm_revert` clone/swap `Arc`-backed branch handles, and mining past 64 blocks transparently rebases onto the pinned base branch so there is no depth limit even when the live canonical node advances or reorgs.
4. **Deterministic `BLOCKHASH`, pinned ancestry, & `CodeSlab` parity:** Bytecode lookups check fork-deployed/overridden code first and fall back to immutable content-addressed `CodeSlab` + `ACCOUNT_CODES` without populating canonical caches or triggering legacy backfills. Historical RPC reads and `BLOCKHASH` walk a fork-private immutable `parent_hash` ancestry chain anchored at the pinned fork block, so concurrent canonical reorgs below the fork point never divert fork queries onto a replacement chain.
5. **Zero overhead when disabled:** When `--fork.enabled` is `false` (the default), no fork listener is bound, no fork session is created, and `engine_newPayload` executes with zero additional checks or allocations.

> **Roadmap (Stage 2):** A lightweight `ethrex fork --attach <IPC_PATH>` client will connect over a local Unix control socket to spawn and manage multiple isolated fork sessions inside an already-running `ethrex` node without restarting it.
