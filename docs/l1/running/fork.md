# Local Fork Mode (`ethrex fork`)

`ethrex fork` is a built-in, zero-copy, cryptographically verified Ethereum fork and local development simulator (drop-in Anvil/Hardhat replacement) powered by **EthrexDB** and **LEVM**.

- **Zero-copy local datadir mounts (`--datadir`):** Mounts an existing quiescent `EthrexDB` or `RocksDB` datadir strictly read-only (`O_RDONLY` + shared `flock(LOCK_SH | LOCK_NB)` on `.ethrex_datadir.lock` and `ethrexdb.dat`/`ethrexdb.code`) with zero bytes copied and zero mutations to disk. On EthrexDB, private copy-on-write `StateBranch` forks compute real inline Merkle `stateRoot`s and verifiable `eth_getProof` witnesses.
- **Cryptographically verified remote RPC forks (`--fork-url`):** Verifies remote account and storage state via `eth_getProof` MPT proofs against the pinned block's `stateRoot` (plus `keccak256` bytecode verification and persistent NVMe caching).
- **Instant genesis mode:** Starts immediately with 10 deterministic pre-funded accounts (standard Hardhat/Anvil mnemonic), `Multicall3` + `CREATE2` + EIP-4788/2935 predeploys, copy-on-write snapshot DAG, and named branches.

---

## Quick Start

### 1. Start `ethrex fork`

**Instant local dev chain (zero disk, zero sync):**

```sh
ethrex fork --port 8545
```

**Zero-copy fork of a synced local datadir (strictly read-only):**

> Note: Mounting an EthrexDB datadir (`ethrexdb.dat`) requires building `ethrex` with `--features ethrexdb` (e.g. `cargo build --release -p ethrex --features ethrexdb`). RocksDB datadirs work with default features.
>
> An EthrexDB datadir holds the state of its durable head only, up to 128 blocks below the canonical head of the node that wrote it. The fork starts at the durable head, the one block `--fork-block-number` accepts with such a datadir.

```sh
ethrex fork --datadir /var/lib/ethrex --port 8545
```

**Cryptographically verified remote RPC fork:**

```sh
ethrex fork --fork-url https://eth.llamarpc.com --port 8545
```

**Pin to a specific historical block and also expose a local Unix IPC socket (mode `0600`):**

```sh
ethrex fork \
  --fork-url https://eth.llamarpc.com \
  --fork-block-number 22000000 \
  --ipc /tmp/ethrex-fork.ipc
```

### 2. Point Foundry (`forge` / `cast`) or Hardhat at `http://127.0.0.1:8545`

**Foundry `forge test`:**

```sh
forge test --fork-url http://127.0.0.1:8545
```

**Foundry `cast`:**

```sh
export ETH_RPC_URL=http://127.0.0.1:8545

# Snapshot current fork state (copy-on-write)
SNAP=$(cast rpc evm_snapshot | tr -d '"')

# Fund & impersonate any address on the fork branch
cast rpc anvil_setBalance 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045 0x56bc75e2d63100000
cast rpc anvil_impersonateAccount 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045

# Send an unsigned impersonated transaction (auto-mined on the fork)
cast send --unlocked \
  --from 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045 \
  0x000000000000000000000000000000000000dEaD \
  --value 1ether

# Advance time by 1 hour and mine 5 blocks
cast rpc evm_increaseTime 3600
cast rpc anvil_mine 5 12

# Roll back instantaneously to the snapshot
cast rpc evm_revert "$SNAP"

# Reset fork state (re-pins to the configured block, or resolves latest if unpinned on --fork-url)
cast rpc anvil_reset
```

**Hardhat (`hardhat.config.ts`):**

```ts
networks: {
  ethrexFork: {
    url: "http://127.0.0.1:8545",
  },
}
```

See runnable scripts in `examples/fork/`.

---

## Common CLI Options

| Flag | Default | Description |
| --- | --- | --- |
| `-p, --port <PORT>` | `8545` | HTTP/WebSocket JSON-RPC listen port. |
| `--host <IP>` | `127.0.0.1` | Bind IP address (non-loopback binds require `--auth-token` / `--auth-token-file` unless `--insecure-allow-remote` is explicitly passed). |
| `--datadir <PATH>` | — | Mount an existing EthrexDB or RocksDB datadir strictly read-only (`O_RDONLY` + `LOCK_SH`). |
| `-f, --fork-url <URL>` | — | Fork remote state over Ethereum JSON-RPC (with `eth_getProof` MPT verification enabled by default). |
| `--fork-block-number <BLOCK>` | latest | Pin the fork to a specific block number. |
| `--no-verify-rpc` | `false` | Disable cryptographic `eth_getProof` verification on `--fork-url` (unsafe; only for broken upstream RPCs). |
| `--hardfork <NAME>` | `osaka` | EVM hardfork (`london`, `paris`, `shanghai`, `cancun`, `prague`, `osaka`, `amsterdam`, `latest`). |
| `--chain-id <ID>` | `31337` / inherited | Chain ID override (`31337` in genesis mode, or inherited from datadir/RPC). |
| `-a, --accounts <N>` | `10` | Number of deterministic pre-funded dev accounts. |
| `--balance <ETH>` | `10000` | Initial ETH balance per dev account. |
| `-b, --block-time <SECS>` | automine | Interval mining period in seconds. |
| `--no-mining` | `false` | Disable automining on startup (mine explicitly via `evm_mine` / `anvil_mine`). |
| `--ipc <PATH>` | — | Also expose JSON-RPC over a local Unix Domain Socket (`0600`). |
| `--auth-token-file <FILE>` | — | Require `Authorization: Bearer <TOKEN>` loaded from a secret file (keeps secrets out of process argv). |

Run `ethrex fork --help` for the complete flag list and defaults.

---

## RPC & Cheatcode Highlights

- **Standard Ethereum RPC:** `eth_chainId`, `eth_blockNumber`, `eth_getBalance`, `eth_getStorageAt`, `eth_getCode`, `eth_getTransactionCount`, `eth_getProof`, `eth_call`, `eth_estimateGas`, `eth_createAccessList`, `eth_simulateV1`, `eth_sendRawTransaction`, `eth_sendTransaction`, `eth_sendUnsignedTransaction`, `eth_sign`, `eth_signTypedData_v4`, `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getBlockReceipts`, `eth_getTransactionByHash`, `eth_getTransactionReceipt`, `eth_getLogs`, `eth_subscribe` / `eth_unsubscribe`, `debug_traceTransaction`, `debug_traceCall`, `debug_executionWitness`.
- **Anvil / Hardhat / EVM Cheatcodes:** `evm_snapshot`, `evm_revert`, `evm_mine`, `anvil_mine`, `hardhat_mine`, `evm_increaseTime`, `evm_setNextBlockTimestamp`, `anvil_setTime`, `evm_setAutomine`, `evm_setIntervalMining`, `anvil_impersonateAccount`, `anvil_stopImpersonatingAccount`, `anvil_autoImpersonateAccount`, `anvil_setBalance`, `anvil_setStorageAt`, `anvil_setCode`, `anvil_setNonce`, `anvil_setNextBlockBaseFeePerGas`, `evm_setBlockGasLimit`, `anvil_setCoinbase`, `anvil_setPrevRandao`, `anvil_setChainId`, `anvil_reset`, `anvil_dumpState`, `anvil_loadState`, `anvil_dealERC20`.
- **Ethrex-Native Extensions:** `ethrex_createBranch`, `ethrex_switchBranch`, `ethrex_listBranches`, `ethrex_profileCall`, `ethrex_simulateBranches`.

---

## Read-Only Datadir & Security Guarantees

1. **Zero-write datadir mount:** `Store::open_read_only` wraps the backend in a fail-closed `ReadOnlyBackend`, sets `read_only = true`, spawns zero background writer threads (`flatkeyvalue_generator` / `persist_worker`), suppresses read-path write backfills and shutdown flushes, and opens EthrexDB files strictly `O_RDONLY`. Existing `.ethrex_datadir.lock` files are opened strictly `O_RDONLY` (writable legacy datadirs that lack `.ethrex_datadir.lock` initialize the 0-byte coordination file without modifying any DB file; non-writable directories lacking `.ethrex_datadir.lock` fail closed).
2. **Live-writer mutual exclusion:** `Store::open_read_only` acquires a shared OS lock (`LOCK_SH`) on `.ethrex_datadir.lock` (plus `ethrexdb.dat` and `ethrexdb.code` on EthrexDB) and keeps it held until the store and all escaping read views drop. Unlimited concurrent `ethrex fork --datadir` mounts succeed simultaneously, while any concurrent participating `ethrex` writer, direct `Store::new`, or startup self-heal/migration (`LOCK_EX`) fails closed immediately. *(If mounting a legacy RocksDB datadir previously opened by an older binary that only held RocksDB's native `LOCK` file, stop that writer before mounting.)*
3. **Hardened RPC perimeter:** Binds strictly to `127.0.0.1` by default, rejects non-loopback binds without Bearer authentication (unless `--insecure-allow-remote` is explicitly passed), enforces `Host` header DNS-rebinding protection and strict CORS rejection by default, and protects `--fork-url` against SSRF.
