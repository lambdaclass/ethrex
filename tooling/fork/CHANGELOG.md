# Changelog — `ethrex fork` (`ethrex-fork`)

All notable changes to `ethrex fork` and its companion read-only storage primitives in `ethrexdb` and `ethrex-storage` are documented in this file.

## [Unreleased — V2.1 Nuclear & Aerospace Security Hardening] — 2026-12-17

### Security Hardening (All 18 Audit Findings + 2 `U256::as_u64` Panics Remediated)
- **Storage Isolation (`lambdaclass/ethrexdb` commit `3559530` + `crates/storage`):**
  - Added `ensure_writable()?` guards to `Database::commit_flat_v2_inner`, `begin_v2_block_session`, `begin_v2_block_session_owned`, `compact_underfilled_pages`, `save_storage_filter`, and `save_leaf_directory` (verified in `tests/read_only_shared_lock.rs` + 14/14 TLA+ `soundness_drift_guard`).
- **Decompression Bomb & DoS Protection (`state.rs`, `engine.rs`, `rpc.rs`):**
  - `anvil_loadState` capped via `GzDecoder::take(64 MiB + 1)` + account (`100k`) & slot (`500k`) caps.
  - Enforced `SecurityConfig::call_timeout` (30 s default) via `tokio::time::timeout` on blocking RPCs.
  - Hard resource caps on `anvil_mine` (`100_000`/req), `eth_simulateV1` (`1_024` calls), `ethrex_simulateBranches` (`256` bundles × `128` txs), `snapshots` (`10_000`), `branches` (`1_024`), `filters` (`1_024`), `pending_txs` (`10_000`), `impersonated_accounts` (`10_000`), `num_accounts` (`10_000`), and `VerifiedRpcBase` caches.
  - Fixed two `U256::as_u64()` overflow panics in `eth_sendTransaction` and `eth_simulateV1`.
- **SSRF & Upstream Integrity (`security.rs`, `backend.rs`, `verify.rs`):**
  - Disabled HTTP redirects (`Policy::none()`), added DNS-resolution + `reqwest` IP pinning (`resolve_to_addrs`) to defeat DNS-rebinding TOCTOU, blocked IPv4-mapped IPv6 (`::ffff:127.0.0.1`, `::ffff:169.254.169.254`), CGNAT, multicast, and reserved ranges.
  - Capped upstream RPC response reads at 64 MiB (`Read::take`).
  - Verified `raw_block["hash"] == base_header.hash()` on connect and `header.hash() == block_hash` in `get_block_by_hash` when `--verify-rpc` is active.
  - Capped `verify_mpt_proof` at `128` nodes × `4096 B` to prevent recursive `Trie::from_nodes` stack overflow / OOM.
  - Hardened `DiskRpcCache` with `0700` dir, `0600` unique PID+seq `create_new` atomic temp files, symlink refusal, 256 MiB cap, and Unix UID ownership verification.
- **HTTP, WebSocket, & Unix IPC Perimeter (`security.rs`, `rpc.rs`):**
  - Strict `Host`/`Origin` enforcement rejecting missing, duplicate, and non-UTF-8 headers.
  - Constant-time fixed-length SHA-256 Bearer token comparison (eliminates length-timing oracle).
  - Unix IPC (`--ipc`) refuses to unlink non-socket files/symlinks, fails closed if `0600` chmod fails, enforces kernel `SO_PEERCRED` UID match (`cred.uid() == euid`), and caps concurrent IPC (`64`) and WebSocket (`128` conns, `64` subs/conn, bounded frame/message size).
- **Secrets Hygiene & Correctness (`accounts.rs`, `engine.rs`, `predeploys.rs`, `cmd/ethrex/fork/mod.rs`):**
  - `Zeroize` on `DevAccount::drop` and BIP-39/BIP-32 intermediates; redacting `Debug` on `DevAccount`, `SecurityConfig`, `ForkConfig`; `redact_url` in logs/errors/`anvil_nodeInfo`; `ETHREX_FORK_AUTH_TOKEN`, `ETHREX_FORK_MNEMONIC`, and `--auth-token-file` CLI support.
  - EIP-712 recursion depth (`<= 32`), active-struct cycle detection, array/bit-width bounds, and `"-0"` panic fix.
  - Two-point sentinel probe in `anvil_dealERC20` preventing zero-delta proxy/admin slot corruption; lock-free `eth_getLogs` historical scan; pinned canonical `keccak256` digests for all 4 predeploys; `cargo clippy -p ethrex-fork --all-targets --no-deps -- -D warnings` passes with 0 warnings.

---

## [V2 Upgrade] — 2026-12-17

### Fixed (Correctness & Compatibility)
- **Strict automine transaction validation:** `eth_sendTransaction` / `eth_sendRawTransaction` in automine mode now fail immediately with `-32003` (`TxRejected`) on invalid nonce, insufficient funds, or invalid transaction parameters instead of silently skipping the tx and mining an empty block.
- **Impersonated & post-cheatcode transaction tracing:**
  - `ForkBlockRecord` now snapshots exact `pre_state` (capturing any cheatcodes applied right before the block) and `senders: Vec<Address>`.
  - `EIP1559Transaction::sender_cache` is pre-populated for impersonated transactions so `debug_traceTransaction` and `debug_traceBlockByNumber`/`ByHash` replay impersonated txs identically without failing ECDSA recovery.
  - `callTracer` now unwraps to a single Geth/Anvil-compatible top-level `CallFrame` JSON object (and tracks block-absolute `log_index_base` across multi-tx blocks).
- **Pre-fork historical `eth_getLogs`:** `eth_getLogs` now queries local historical block receipts (`LocalStoreBase::get_receipts_by_block_hash` via `Store::get_receipts_for_block_sync`) for blocks below `fork_block_number` before merging with mined fork blocks.
- **EIP-4788 & EIP-2935 system calls:** Mined blocks (`count <= 16`) now run `evm.apply_system_calls(&header)` against predeployed EIP-4788 Beacon Roots (`0x000F3df6D732807Ef1319fB7B8bB8522d0Beac02`) and EIP-2935 History Storage (`0x0000F90827F1C53a10cb7A02335B175320002935`) contracts, keeping ring buffers live for Cancun/Prague/Osaka/Amsterdam contracts.
- **Monotonic EthrexDB `StateBranch` labels & warnings:** Replaced static `candidate_label` with a monotonic counter and explicit `warn!` logging on branch errors.
- **EIP-2930 `accessList` & EIP-7702 `authorizationList`:** Full parsing in `rpc.rs` (`parse_generic_tx`) and propagation through `eth_call`, `eth_estimateGas`, and `eth_sendTransaction`.

### Performance (Clean Sweep vs `anvil 1.5.1 maxperf`)
- **Zero-thread-hop inline fast-path:** O(1) read & snapshot RPCs (`eth_chainId`, `eth_blockNumber`, `eth_accounts`, `eth_getBalance`, `eth_getStorageAt`, `eth_getCode`, `evm_snapshot`, `evm_revert`, `anvil_set*`, `anvil_impersonate*`, etc.) now execute directly without `tokio::task::spawn_blocking` thread-hop overhead.
- **`TCP_NODELAY` listener (`TcpNoDelayListener`):** Eliminates 40 ms Nagle/delayed-ACK stalls on loopback HTTP JSON-RPC.
- **`Arc`-wrapped `ForkWorldState` history maps:** `blocks_by_number`, `mined_block_hashes`, `block_number_by_hash`, and `tx_index` are `Arc`-wrapped (`Arc::make_mut` copy-on-write on mutation), turning `evm_snapshot` / `evm_revert` and block reads into true O(1) pointer clones regardless of chain length.
- **Shared `Arc<dyn Crypto>`, pooled LEVM (`Evm::new_for_l1_pooled`), and lock-free `ForkVmDb`:** Eliminates per-call `NativeCrypto` allocations and skips `observed_code_owners` mutex locking on `GenesisBase` and `LocalStoreBase`.
- **Keep-alive pooled `reqwest::Client` (`pool_max_idle_per_host(32)`, `tcp_nodelay(true)`)** for `VerifiedRpcBase`.
- **Unix Domain Socket IPC (`--ipc <PATH>`, mode `0600`, streaming JSON framing):** Compatible with Alloy, Foundry `cast --rpc-url <ipc>`, Geth, and ethers. Achieves **11.1 µs/pair** (`89.8k pairs/s`) on `evm_snapshot+revert` and **9,607–10,933 blocks/s** (`91–104 µs/block`) on automined transactions (**1.73–1.94× faster than `anvil --ipc`**).

### Added (Developer Experience & Superpowers)
- **Canonical Predeploys:** `Multicall3` (`0xcA11bde05977b3631167028862bE2a173976CA11`), EIP-4788 Beacon Roots (`0x000F3df6D732807Ef1319fB7B8bB8522d0Beac02`), and EIP-2935 History Storage (`0x0000F90827F1C53a10cb7A02335B175320002935`) predeployed in Genesis mode alongside Arachnid CREATE2 (`0x4e59b44847b379578588920cA78FbF26c0B4956C`).
- **`eth_simulateV1`:** Multi-block atomic simulation with per-block header/state overrides, `validation`, and `traceTransfers` synthetic ERC-20 `Transfer` logs.
- **Pure-Rust EIP-712 `eth_signTypedData_v4`:** Complete struct-hash & domain-separator encoder/signer matching MetaMask/viem/Foundry.
- **Block Tracing & Stateless Witness:** `debug_traceBlockByNumber`, `debug_traceBlockByHash`, and `debug_executionWitness` (returning real RLP-encoded EthrexDB MPT `state` nodes, accessed `codes`, and RLP `headers`).
- **Branch State Diffing:** `ethrex_diffBranch(branchA, branchB)` returning structured account/balance/nonce/code/storage diffs across any two named branches.
- **Additional Anvil/Foundry Parity:** `eth_sendUnsignedTransaction`, `anvil_mineDetailed`, `anvil_removePoolTransactions`, `anvil_setLoggingEnabled`, concise live tx terminal logs (`Tx 0x... | Block #N | Gas: ... | Status: OK/REVERT`), actionable `--no-verify-rpc` & retained-head hints, and graceful `SIGINT`/`SIGTERM` shutdown with automatic IPC socket cleanup.

### Benchmarks (V2 Release vs `anvil 1.5.1 maxperf`, 2026-12-17, `ethrex-office-2` Debian 13 x86_64)

| Benchmark | `anvil 1.5.1 (maxperf)` | `ethrex fork V1` | `ethrex fork V2` | V2 vs Anvil |
|---|---:|---:|---:|---:|
| Cold boot → first RPC (median of 7) | 19.59 ms | 8.93 ms | **8.97 ms** | **2.19× faster** |
| Heavy `eth_call` 1T (~1.2 Mgas) | 907.7 MGas/s | 1,648.6 MGas/s | **1,826.4 MGas/s** | **2.01× faster** |
| Heavy `eth_call` 16T concurrent | 4,485.4 MGas/s | 5,391.3 MGas/s | **6,809.1 MGas/s** | **1.52× faster** |
| Automine `sendTx` HTTP (200 blocks) | 4,439.1 tx/s | 3,595.6 tx/s | **5,083.0 tx/s** | **1.15× faster** |
| Automine `sendTx` IPC (300 blocks) | 5,542.8 tx/s | N/A | **9,607.3 tx/s** | **1.73× faster** |
| `evm_snapshot` + tx + `evm_revert` | 0.54 ms/cycle | 0.64 ms/cycle | **0.36 ms/cycle** | **1.50× faster** |
| Pure `evm_snapshot` + `evm_revert` HTTP | 0.139 ms/pair | 0.202 ms/pair | **0.132 ms/pair** | **1.06× faster** |
| Pure `evm_snapshot` + `evm_revert` IPC | 0.0125 ms/pair | N/A | **0.0111 ms/pair** | **1.12× faster** |
| `anvil_mine(5000)` fast-forward | 722.47 ms | 8.65 ms | **8.27 ms** | **87.34× faster** |
| `[Ethrex-only]` `ethrex_simulateBranches` (16×) | N/A | 13,740.7 MGas/s | **18,160.3 MGas/s** | **18.16 GGas/s** |

---

## [V1 Initial Release] — 2026-12-17

### Added

#### Phase 1: Zero-Write Read-Only Storage Mount (`ethrexdb` + `ethrex-storage`)
- **`lambdaclass/ethrexdb` companion branch (`feat/read-only-shared-lock` in `lambdaclass/ethrexdb (merged PR #19, rev f218a824)`, base `4b852e2`):**
  - `PosixFileStore::open_read_only_shared_lock` (`src/io/posix.rs`): opens `ethrexdb.dat` with `O_RDONLY` and non-blocking `flock(LOCK_SH | LOCK_NB)`.
  - `IoUringDirectStore::open_read_only_shared_lock` (`src/io/uring.rs`): Linux `io_uring` `O_RDONLY` + `flock(LOCK_SH | LOCK_NB)`.
  - `Database::open_read_only` (`src/db.rs`): validates both `RootPage` slots, `physical_root`, `merkle_root`, and auto-loads `.lidx` with **zero writes**, zero `fdatasync`s, zero free-list scans, zero background checkpoint threads, and `PermissionDenied` fail-closed guards on all mutating methods. Supports `begin_read` and `begin_branch` (`7.5 ns` private CoW forks with real inline Merkle roots).
  - `CodeSlab::open_read_only` (`src/code_slab.rs`) & `EthrexStateStore::attach_code_slab_read_only` (`src/ethrex_adapter.rs`): `O_RDONLY` + `LOCK_SH | LOCK_NB` bytecode slab mount without ever creating, truncating, or writing `.cidx`.
  - Integration test `tests/read_only_shared_lock.rs` verifying concurrent `LOCK_SH` readers, live-writer `LOCK_EX` fail-closed contention, `StateBranch` root updates on read-only DBs, and byte-identical disk checksums (all 14/14 TLA+ `soundness_drift_guard` tests remain green).
- **`crates/storage` (`feat/ethrex-fork` in `<repo-root>`):**
  - `EthrexDbHybridBackend::open_read_only` (`crates/storage/backend/ethrexdb_hybrid.rs`) and `StorageBackend::ethrexdb_database` (`crates/storage/api/mod.rs`).
  - `RocksDBBackend::open_read_only` hardened with `max_open_files(-1)` to keep opened SST file descriptors pinned.
  - `Store::open_read_only` & `Store::open_read_only_with_config` (`crates/storage/store.rs`): auto-detects `EthrexDbHybrid` vs. legacy `RocksDB`, hydrates in-memory `ChainConfig` and `latest_block_header` strictly read-only with zero disk writes.
  - Integration test `crates/storage/tests/read_only_fork_mount.rs`.

#### Phase 2 & 3: `tooling/fork` (`ethrex-fork`, `#![forbid(unsafe_code)]`)
- **Unified `ForkBaseState` backends (`tooling/fork/src/backend.rs`):**
  - `GenesisBase`: `< 5 ms` clean devnet with pre-funded deterministic accounts and Arachnid CREATE2 deployment proxy (`0x4e59b44847b379578588920cA78FbF26c0B4956C`).
  - `LocalStoreBase`: `< 50 ms` zero-copy read-only mount of local EthrexDB Hybrid or RocksDB datadirs (`O_RDONLY` + `LOCK_SH`).
  - `VerifiedRpcBase`: remote `--fork-url` backend with **cryptographic `eth_getProof` MPT account & storage verification + `keccak256(code)` verification** (`--verify-rpc` default ON) and persistent on-disk JSON cache (`~/.cache/ethrex/fork/<chain_id>/<block_hash>.json`).
- **Exact Anvil / Hardhat HD Wallet Parity (`tooling/fork/src/accounts.rs`):**
  - Pure-Rust BIP-39 (`PBKDF2-HMAC-SHA512`) + BIP-32 (`k256`) derivation matching `test test test test test test test test test test test junk` (`m/44'/60'/0'/0/i`) bit-for-bit (`#0 = 0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266`), plus EIP-1559 tx signing and EIP-191 `eth_sign` / `personal_sign`.
- **O(1) Copy-on-Write Persistent State DAG (`tooling/fork/src/state.rs`):**
  - Immutable `Arc<ForkStateLayer>` DAG with automatic compaction at depth 64, O(1) `evm_snapshot` / `evm_revert`, non-destructive Git-like named branches (`ethrex_createBranch`, `ethrex_switchBranch`, `ethrex_listBranches`), gzipped `anvil_dumpState` / `anvil_loadState`, and `ethrexdb::StateBranch` shadow tracking for real inline Merkle `stateRoot`s and valid post-mutation `eth_getProof` witnesses.
- **Full Drop-In Anvil / Hardhat / Foundry JSON-RPC & WebSocket Server (`tooling/fork/src/rpc.rs`, `engine.rs`):**
  - HTTP POST (single + batch up to 1,024) + WebSocket `eth_subscribe` (`newHeads`, `logs`, `newPendingTransactions`) + `eth_unsubscribe`.
  - Complete `eth_*`, `net_*`, `web3_*`, `txpool_*`, `debug_traceCall`, `debug_traceTransaction`, `eth_getBlockAccessList` (EIP-7928), plus full `anvil_*`, `evm_*`, and `hardhat_*` cheatcode alias coverage.
- **Nuclear Security Middleware (`tooling/fork/src/security.rs`):**
  - Loopback-only default bind (`127.0.0.1`); non-loopback refuses to start without `--auth-token` (constant-time `subtle::ConstantTimeEq` Bearer auth) or `--insecure-allow-remote`.
  - `Host` header allowlist blocking DNS rebinding (`403 Forbidden`).
  - Strict CORS blocking cross-origin browser `Origin` requests by default (`403 Forbidden`).
  - SSRF guard on `anvil_reset` / `hardhat_reset` blocking runtime URL switching by default and blocking cloud metadata / loopback / RFC1918 / `file://` pivots (`-32001`).
  - Complete binary/crate isolation: zero cheatcode or impersonation logic in `crates/networking/rpc` or production node paths.

#### Phase 4: Ethrex-Exclusive Developer Superpowers & CLI (`cmd/ethrex/fork/mod.rs`)
- **`anvil_dealERC20` / `ethrex_dealERC20`:** Automatic ERC-20 balance slot discovery via SLOAD-recording LEVM `balanceOf` execution + trial verification + commit (works across standard Solidity, Vyper, and proxy implementations without manual slot lookup).
- **`ethrex_profileCall`:** Opcode gas histogram, wall-clock MGas/s throughput, cold-storage slot X-ray, `callTracer` JSON, Speedscope folded flamegraph stacks, and EIP-7928 Block Access List.
- **`ethrex_simulateBranches`:** Rayon parallel multi-branch transaction bundle execution over shared O(1) snapshots.
- **First-class `ethrex fork` CLI subcommand** enabled by default in `cmd/ethrex/Cargo.toml` (`fork` feature) with drop-in Anvil flags (`-p`, `--host`, `-f`/`--fork-url`, `--fork-block-number`, `-b`/`--block-time`, `-a`/`--accounts`, `--balance`, `-m`/`--mnemonic`, `--chain-id`, `--gas-limit`, `--hardfork`, `--no-mining`, `--silent`, `--datadir`) and Anvil-compatible startup banner.

#### Phase 5: Testing & Benchmarks
- Added unit tests (`accounts`, `verify`, `security`) and end-to-end integration + EthrexDB proof + security torture tests (`tooling/fork/tests/fork_e2e_and_security.rs`).
### Measured Benchmarks & Verification (2026-12-17, `ethrex-office-2` Debian 13 x86_64)

#### Head-to-Head vs. Foundry `anvil 1.5.1-stable` (`maxperf` build)
Run via `python3 tooling/fork/bench/bench_vs_anvil.py` against `target/release/ethrex fork` (`--features ethrexdb`):

| Benchmark | `anvil 1.5.1 (maxperf)` | `ethrex fork (release)` | Ratio |
|---|---:|---:|---:|
| Cold boot → first RPC (median of 7) | 21.80 ms | **8.93 ms** | **2.44× faster** |
| Heavy `eth_call` 1T (~1.2 Mgas Keccak+ALU) | 894.14 MGas/s (1.34 ms) | **1,648.60 MGas/s** (0.73 ms) | **1.84× faster** |
| Heavy `eth_call` 16T concurrent | 3,922.01 MGas/s | **5,391.29 MGas/s** | **1.37× faster** |
| Automine `eth_sendTransaction` (200 blocks) | 3,865.21 tx/s (0.26 ms/blk) | **3,595.62 tx/s** (0.28 ms/blk) | 0.93× (sync receipt) |
| `evm_snapshot` + tx + `evm_revert` (100×) | 0.61 ms/cycle | **0.64 ms/cycle** | 0.94× |
| Pure `evm_snapshot` + `evm_revert` (200×) | 0.202 ms/pair | **0.202 ms/pair** | 1.00× (HTTP RTT floor) |
| `anvil_mine(5000)` fast-forward | 815.60 ms | **8.65 ms** | **94.32× faster** |
| `[Ethrex-only]` `ethrex_simulateBranches` (16× Rayon) | N/A | **13,740.67 MGas/s** (1.40 ms/wave) | **13.74 Ggas/s** |

#### Verification Suite Status
- `ethrexdb` (`lambdaclass/ethrexdb#19`, `feat/read-only-shared-lock`):
  - `tests/read_only_shared_lock.rs`: **1/1 PASS** (`0.01s`)
  - `tests/soundness_drift_guard.rs` (TLA+ model-code drift guard): **14/14 PASS** (`0.13s`)
- `ethrex-storage` (`--features ethrexdb`):
  - `tests/read_only_fork_mount.rs`: **1/1 PASS** (`0.67s`)
- `ethrex-fork`:
  - Unit tests (`accounts`, `verify`, `security`): **4/4 PASS** (`0.02s`)
  - E2E + EthrexDB post-mutation MPT `eth_getProof` + security tests (`tests/fork_e2e_and_security.rs`): **2/2 PASS** (`0.19s`)
- Foundry `1.5.1-stable` drop-in compatibility (`cast` + `forge create` + `forge test --fork-url`):
  - `cast chain-id`, `cast balance`, `cast send --private-key`, `evm_snapshot`, `anvil_mine`, `evm_revert`, `forge create --broadcast` (exact `0xe7f1725E...` nonce-1 address), `anvil_dealERC20` on Solc 0.8.33 contract, `ethrex_profileCall`, and `forge test --fork-url` (**2/2 PASS in 2.44 ms**).
