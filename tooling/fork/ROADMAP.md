# Roadmap — `ethrex fork`

> See [`SOUNDNESS.md`](./SOUNDNESS.md) for the formal threat model, safety invariant registry (`I-1`–`I-19`), hard resource cap ledger, adversarial attack-kill matrix, and single-command verification gates.

This roadmap tracks the completed MVP foundation, immediate follow-ups to reach 100% ecosystem parity and upstream merge readiness, and post-Wave-A moonshots.

---

## Completed Foundation (2026-12-17)

- [x] **Phase 1 — Zero-Write Read-Only Storage Mount (`ethrexdb` + `ethrex-storage`)**
  - `O_RDONLY` + `flock(LOCK_SH | LOCK_NB)` on `ethrexdb.dat` and `ethrexdb.code`
  - `Database::open_read_only`, `CodeSlab::open_read_only`, `Store::open_read_only`
  - Concurrent multi-process `LOCK_SH` mounts + fail-closed `LOCK_EX` writer exclusion
  - Preserves 14/14 `ethrexdb` TLA+ `soundness_drift_guard` tests
- [x] **Phase 2 — Core Fork Engine, O(1) State DAG & Verified Backends (`tooling/fork`)**
  - `GenesisBase`, `LocalStoreBase` (EthrexDB + RocksDB), `VerifiedRpcBase` (`eth_getProof` MPT verifier + persistent NVMe cache)
  - Exact Hardhat/Anvil BIP-39 + BIP-32 account derivation
  - Immutable `Arc<ForkStateLayer>` DAG + `ethrexdb::StateBranch` inline Merkle roots & post-mutation `eth_getProof`
- [x] **Phase 3 — Hardened HTTP/WS Server & Anvil/Hardhat/Foundry RPC Parity**
  - Complete `eth_*`, `net_*`, `web3_*`, `txpool_*`, `debug_trace*`, `anvil_*`, `evm_*`, `hardhat_*`, WebSocket `eth_subscribe`
  - Nuclear security defaults: loopback-only, Bearer auth for remote bind, DNS-rebinding `Host` guard, strict CORS, `anvil_reset` SSRF guard, `#![forbid(unsafe_code)]`
- [x] **Phase 4 — Ethrex Superpowers & `ethrex fork` CLI**
  - `anvil_dealERC20`, `ethrex_profileCall`, `ethrex_simulateBranches`, `ethrex_createBranch` / `switchBranch` / `listBranches`, Amsterdam EIP-7928 BALs
  - Default-enabled `ethrex fork` subcommand in `cmd/ethrex` with Anvil-compatible CLI flags and startup banner
- [x] **Phase 5 — Foundry Integration, Security Torture Suite & Benchmarks vs. Anvil**
  - See `CHANGELOG.md` and benchmark table below.

---

## Next Up — Upstream Merge & Polish (Short-Term)

1. **Upstream `ethrexdb` Companion PR (`feat/read-only-shared-lock`):**
   - Branch currently at `lambdaclass/ethrexdb (merged PR #19, rev f218a824)` (`87a21c8`, based on `4b852e2`).
   - Open PR against `lambdaclass/ethrexdb`, then replace the local `[patch."https://github.com/lambdaclass/ethrexdb.git"]` entry in `Cargo.toml` with the merged git rev in `crates/storage/Cargo.toml`.
2. **Remaining Ecosystem RPCs & Edge Cases:**
   - `eth_simulateV1` & `eth_callBundle` wired directly onto `ForkVmDb` / `ForkWorldState` (reusing `crates/blockchain/simulate.rs`).
   - `eth_signTypedData_v4` (EIP-712 structured data signing for dev accounts).
   - `debug_traceBlockByNumber` / `debug_traceBlockByHash` and `trace_transaction` / `trace_call` (Parity/Erigon `trace_*` namespace for Tenderly/Otterscan compatibility).
   - `debug_executionWitness` on forked & post-cheatcode blocks (native ZK guest proving & EIP-8025 stateless validation directly from a dev fork!).
   - `anvil_mineDetailed`, `anvil_setLoggingEnabled`, `anvil_enableTraces`, `anvil_removePoolTransactions`, `anvil_setRpcUrl`, `eth_sendUnsignedTransaction`.
   - `eth_getStorageValues` & coalesced batched `eth_getProof` prefetching on `VerifiedRpcBase` (fetch multiple cold slots in one HTTP round-trip during `eth_call` / `forge test`).
   - Pre-deploy `Multicall3` (`0xcA11bde05977b3631167028862bE2a173976CA11`), `Permit2`, and ERC-4337 `EntryPoint` v0.7 alongside Arachnid CREATE2 in Genesis mode.
3. **Live Syncing Node CoW Snapshot Handoff (Zero-Downtime Fork from Running Node):**
   - Today, if a live `ethrex` node holds `LOCK_EX` on `--datadir`, `ethrex fork` safely fails closed (`LOCK_SH` contention) to prevent racing against `EpochAllocator` page reclamation.
   - Add an authenticated local Unix IPC admin RPC (`admin_createForkSnapshot`) on the live `ethrex` node that briefly holds `v2_branch_lock` + `pub_fence(exclusive)` (~2 ms) and uses `ioctl(FICLONE)` on XFS/Btrfs/APFS to clone `ethrexdb.dat` + `ethrexdb.code` + hardlinked RocksDB SSTs in ~15 ms and 0 disk bytes!
   - Also expose an optional in-process `--enable-fork-ipc` mode that calls `db.begin_branch(At::Head)` directly in **7.5 nanoseconds** (pinning `EpochAllocator` `safe_floor` in-process).
4. **CLI Polish & Terminal UX:**
   - `ethrex fork profile <TX_HASH_OR_CALL>` subcommand outputting interactive ANSI gas/cold-storage tables and writing `.speedscope.json` files directly to disk.
   - Unix Domain Socket IPC server (`--ipc <PATH>`) for `< 50 µs` RPC round-trips from local `forge` / `cast` / MEV bots.
   - Auto-detect `ethrex.toml` / `foundry.toml` RPC settings.
5. **Genesis-Mode Real MPT `stateRoot` & `eth_getProof`:**
   - Today, EthrexDB mounts (`--datadir`) compute real inline Merkle `stateRoot`s and valid `eth_getProof` witnesses via `ethrexdb::StateBranch`. Extend `GenesisBase` with an optional in-memory `ethrex-trie` / in-memory `ethrexdb::Database` (`MemoryStore`) so `--compute-state-root` gives valid `eth_getProof` even in pure Genesis mode!

---

## Post-Wave-A Moonshots (Connecting Idea 1 + Idea 2 + Idea 3)

Once Wave A (RocksDB removal) makes `ethrexdb.dat` the sole state store:

1. **`ethrex fork --instant` (Zero-Sync, Zero-API-Key, Trustless Mainnet Fork in ~5 Seconds):**
   - Plugs **Idea 1 (Content-Addressed P2P Demand-Paged Sparse `ethrexdb.dat`)** directly into `ForkBaseState`!
   - Connects to CL weak-subjectivity checkpoint → pulls top 2–3 trie levels (~30–50 MB) from Mainnet `ethrex` P2P peers (with automatic `snap/1` fallback) → demand-pages missing 4–64 KiB Merkle-verified chunks straight into a local sparse `ethrexdb.dat`.
   - Zero Alchemy/Infura API keys, zero rate limits, cryptographically verified against the CL checkpoint, and every touched slot stays cached permanently on NVMe!
2. **`ethrex-in-a-Tab` (WASM + OPFS Browser Fork):**
   - Compiles the exact same `ethrex-fork` + sparse `ethrexdb` + pure-Rust LEVM engine (`#![forbid(unsafe_code)]`) to `wasm32` backed by browser OPFS for instant zero-backend Solidity playgrounds and transaction debuggers.

---

## Important Paths & Continuation Notes on `ethrex-office-2`

- **Main `ethrex` fork repo:** `<repo-root>` (branch `feat/ethrex-fork`, base `596d1b7fc`)
- **Companion `ethrexdb` repo:** `lambdaclass/ethrexdb (merged PR #19, rev f218a824)` (branch `feat/read-only-shared-lock`, base `4b852e2`, commit `87a21c8`)
- **Cargo patch link:** `<repo-root>/Cargo.toml` patches `https://github.com/lambdaclass/ethrexdb.git` → `lambdaclass/ethrexdb (merged PR #19, rev f218a824)`
- **Build release binary with EthrexDB + Fork:**
  ```bash
  cd <repo-root>
  cargo build --release --bin ethrex --features ethrexdb
  ```
- **Run all fork tests:**
  ```bash
  cargo test -p ethrexdb --manifest-path ../ethrexdb/Cargo.toml --test read_only_shared_lock --test soundness_drift_guard
  cargo test -p ethrex-storage --features ethrexdb --test read_only_fork_mount
  cargo test -p ethrex-fork
  ```

---
### Completed V2 Upgrades (2026-12-17)
- [x] Strict automine transaction rejection (`-32003`) instead of silent empty blocks
- [x] Impersonated + post-cheatcode `debug_traceTransaction` & `debug_traceBlockByNumber`/`ByHash` (Geth single-`CallFrame` format + `log_index_base`)
- [x] Pre-fork historical `eth_getLogs` on local datadirs (`LocalStoreBase`)
- [x] Predeployed `Multicall3` (`0xcA11...`), EIP-4788 Beacon Roots, EIP-2935 History Storage + live system calls on mined blocks
- [x] `eth_simulateV1` (multi-block atomic simulation, state overrides, `traceTransfers`)
- [x] Pure-Rust EIP-712 `eth_signTypedData_v4`, EIP-2930 `accessList`, EIP-7702 `authorizationList`
- [x] `debug_executionWitness` (RLP EthrexDB MPT `state` nodes + `codes` + RLP `headers`) & `ethrex_diffBranch`
- [x] `eth_sendUnsignedTransaction`, `anvil_mineDetailed`, `anvil_removePoolTransactions`, `anvil_setLoggingEnabled`, live tx logs, `SIGTERM` graceful shutdown
- [x] Unix Domain Socket `--ipc <PATH>` (`0600` owner-only, streaming JSON framing verified with Foundry `cast --rpc-url <ipc>`)
- [x] Inline O(1) RPC fast-path, `TCP_NODELAY`, `Arc`-wrapped `ForkWorldState` history, shared `Arc<dyn Crypto>`, pooled LEVM, lock-free `ForkVmDb`, keep-alive `reqwest`

### Measured Benchmarks & Verification (V2 — 2026-12-17, `ethrex-office-2` Debian 13 x86_64)

#### Head-to-Head vs. Foundry `anvil 1.5.1-stable` (`maxperf` build)
Run via `python3 tooling/fork/bench/bench_vs_anvil.py` against `target/release/ethrex fork` (`--features ethrexdb`):

| Benchmark | `anvil 1.5.1 (maxperf)` | `ethrex fork V2 (release)` | Speedup |
|---|---:|---:|---:|
| Cold boot → first RPC (median of 7) | 19.59 ms | **8.97 ms** | **2.19× faster** |
| Heavy `eth_call` 1T (~1.2 Mgas Keccak+ALU) | 907.7 MGas/s | **1,826.4 MGas/s** | **2.01× faster** |
| Heavy `eth_call` 16T concurrent | 4,485.4 MGas/s | **6,809.1 MGas/s** | **1.52× faster** |
| Automine `sendTx` HTTP (200 blocks) | 4,439.1 tx/s | **5,083.0 tx/s** | **1.15× faster** |
| Automine `sendTx` IPC (300 blocks) | 5,542.8 tx/s | **9,607.3 tx/s** | **1.73× faster** |
| `evm_snapshot` + tx + `evm_revert` (100×) | 0.54 ms/cycle | **0.36 ms/cycle** | **1.50× faster** |
| Pure `evm_snapshot` + `evm_revert` HTTP | 0.139 ms/pair | **0.132 ms/pair** | **1.06× faster** |
| Pure `evm_snapshot` + `evm_revert` IPC | 0.0125 ms/pair | **0.0111 ms/pair** | **1.12× faster** |
| `anvil_mine(5000)` fast-forward | 722.47 ms | **8.27 ms** | **87.34× faster** |
| `[Ethrex-only]` `ethrex_simulateBranches` (16× Rayon) | N/A | **18,160.3 MGas/s** (1.06 ms/wave) | **18.16 GGas/s** |

#### Verification Suite Status
- `ethrexdb` (`lambdaclass/ethrexdb#19`, `feat/read-only-shared-lock`):
  - `tests/read_only_shared_lock.rs`: **2/2 PASS** (`0.01s`)
  - `tests/soundness_drift_guard.rs` (TLA+ model-code drift guard): **14/14 PASS** (`0.13s`)
- `ethrex-storage` (`--features ethrexdb`):
  - `tests/read_only_fork_mount.rs`: **1/1 PASS** (`0.67s`)
- `ethrex-fork` (zero compiler/manifest warnings):
  - Unit tests (`accounts`, EIP-712, `verify`, `security`, `predeploys`): **8/8 PASS** (`0.02s`)
  - E2E + V2 parity + EthrexDB post-mutation MPT `eth_getProof` + `debug_executionWitness` + Unix IPC `0600`/`SO_PEERCRED` + Nuclear Adversarial Regression Suite (`tests/fork_e2e_and_security.rs`): **4/4 PASS** (`0.86s`), `cargo clippy -- -D warnings`: **0 warnings**
- Foundry `1.5.1-stable` drop-in compatibility (`cast` HTTP + IPC + `Multicall3` + `forge create` + `forge test --fork-url` + `SIGTERM` cleanup): **ALL PASS**.
