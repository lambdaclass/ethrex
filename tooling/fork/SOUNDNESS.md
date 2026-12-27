# `ethrex fork` Nuclear & Aerospace Soundness Specification (`SOUNDNESS.md`)

This document specifies the **security invariants, threat model, cryptographic verification guarantees, storage-immutability contract, resource-exhaustion bounds, adversarial kill matrix, and explicit trust boundaries** of `ethrex fork` (`tooling/fork`, `cmd/ethrex/fork`, `crates/storage` read-only mounts, and companion `lambdaclass/ethrexdb` `feat/read-only-shared-lock`).

It follows the same engineering standard as `lambdaclass/ethrexdb`'s `soundness/` suite: every claimed invariant is anchored to concrete code locations and coupled to an automated test or compiler gate, and every assumption or out-of-scope boundary is stated plainly.

---

## 1. Single-Command Soundness Verification

Run all soundness gates across `ethrexdb`, `ethrex-storage`, and `ethrex-fork`:

```bash
# Gate 1: Zero unsafe code in tooling/fork (compiler-enforced #![forbid(unsafe_code)])
test -z "$(grep -L '^#!\[forbid(unsafe_code)\]' tooling/fork/src/*.rs tooling/fork/tests/*.rs)"

# Gate 2: Zero clippy warnings (including disallowed panicking methods like U256::as_u64)
cargo clippy -p ethrex-fork --all-targets --no-deps -- -D warnings

# Gate 3: Companion ethrexdb read-only LOCK_SH guards + 14/14 TLA+ Model-Code Drift Guard
cargo test --manifest-path ../ethrexdb/Cargo.toml \
    --test read_only_shared_lock --test soundness_drift_guard

# Gate 4: Storage read-only mount isolation (zero disk writes, live-writer LOCK_EX rejection)
cargo test -p ethrex-storage --features ethrexdb --test read_only_fork_mount

# Gate 5: Unit KATs (SSRF, MPT caps, EIP-712 cycle/overflow, BIP-39/32, pinned predeploy hashes)
#       + Branching/Diff suite + E2E parity + EthrexDB post-mutation/post-reset MPT proofs & witnesses
cargo test -p ethrex-fork --features ethrexdb

# Gate 6: Production-node isolation check (zero changes to production RPC, VM, P2P, Blockchain)
git diff --stat 596d1b7fc..HEAD -- crates/networking/ crates/vm/ crates/blockchain/
```

| Gate | Target | Required Result |
|---|---|---|
| 1. `unsafe` boundary | `tooling/fork/src/*.rs`, `tests/*.rs` | `0` files missing `#![forbid(unsafe_code)]`, `0` `unsafe` blocks |
| 2. Static analysis | `cargo clippy -p ethrex-fork --all-targets --no-deps -- -D warnings` | `0` errors, `0` warnings |
| 3. `ethrexdb` RO + TLA+ | `read_only_shared_lock` + `soundness_drift_guard` | `2/2` + `14/14` PASS |
| 4. `ethrex-storage` RO | `read_only_fork_mount` | `1/1` PASS |
| 5. `ethrex-fork` full | `--lib` + `soundness_drift_guard` + `branching_and_diff` + `fork_e2e_and_security` (`--features ethrexdb`) | `8/8` unit + `4/4` drift guard + `10/10` branching/diff + `4/4` E2E/adversarial PASS |
| 6. Prod isolation | `crates/{networking,vm,blockchain}` | Empty diff (`0` lines modified) |

---

## 2. Threat Model & Trust Boundaries

### 2.1 Adversary Classes Considered

| Adversary | Capabilities | Primary Defenses |
|---|---|---|
| **A1. Malicious Browser / Drive-by Website** | Can send cross-origin HTTP POST / WebSocket upgrade requests to `http://127.0.0.1:8545` or trigger DNS rebinding (`attacker.com` → `127.0.0.1`). | Strict `Host` allowlist (rejects missing/duplicate/non-UTF-8 `Host`), strict default-deny `Origin` CORS check on both HTTP and WS upgrades, loopback-only default bind. |
| **A2. Malicious / Compromised Upstream `--fork-url` RPC** | Can serve forged account balances/nonces/storage, forged contract bytecodes, omitted MPT proof nodes, 100k-node proof chains, forged block headers, `302` redirects to internal metadata/Engine API endpoints, or multi-GB HTTP bodies. | Default-ON `eth_getProof` MPT verification (`verify.rs`), `keccak256(code)` verification, block header hash verification, `MAX_MPT_PROOF_NODES = 128` & `MAX_MPT_NODE_BYTES = 4096`, `Policy::none()` redirects, 64 MiB upstream body cap, DNS-pinned SSRF blocklist. |
| **A3. Untrusted / Hostile RPC Client (Local or Authenticated Remote)** | Can submit gzip bombs to `anvil_loadState`, `anvil_mine(u64::MAX)`, cyclic EIP-712 graphs, `U256::MAX` gas prices, `anvil_reset` SSRF pivots (`::ffff:169.254.169.254`, `100.64.0.1`, `*.nip.io`), 100k WS subscriptions, or slow-consumer floods. | Hard resource caps across every state/compute surface, 64 MiB gzip decompression cap, EIP-712 depth/cycle guards, `call_timeout` enforcement, default-disabled dynamic `anvil_reset` + DNS-pinned SSRF filter, fixed-length SHA-256 constant-time Bearer auth, WS/IPC semaphores. |
| **A4. Co-Resident Local User (Multi-User Host)** | Can inspect `/proc/<pid>/cmdline`, probe Unix socket paths, attempt `bind→chmod` races on `--ipc`, or plant symlinks/files at socket or cache paths. | `ETHREX_FORK_AUTH_TOKEN` / `--auth-token-file` / `ETHREX_FORK_MNEMONIC` env/file inputs, `0600` IPC socket + kernel `SO_PEERCRED` UID verification, socket-only `symlink_metadata` unlink check, `0700`/`0600` UID-verified atomic disk cache, `Zeroize` + redacting `Debug`. |
| **A5. Accidental Live-Node Corruption (Operator Hazard)** | Mounting the same `--datadir` used by a live syncing/validating `ethrex` node, or invoking mutating storage APIs through a fork handle. | Kernel `O_RDONLY` + `flock(LOCK_SH | LOCK_NB)` on `ethrexdb.dat` and `ethrexdb.code` (fails closed against `LOCK_EX` writers), `ensure_writable()` on every `ethrexdb::Database` and `CodeSlab` mutator, zero bytes ever written to datadir. |

### 2.2 Trusted Computing Base (TCB) & Explicit Non-Goals

To avoid false assurance, the following components are **explicitly assumed** rather than proven by `ethrex-fork`:

1. **OS Kernel & Filesystem Semantics:** Linux/POSIX enforcement of `O_RDONLY`, `flock(LOCK_SH | LOCK_NB)` vs `LOCK_EX`, `0600` permissions, and `SO_PEERCRED` peer credentials.
2. **Cryptographic Primitives & Shared Keccak Library:** Correctness of `ethrex-crypto` (`keccak_hash`), `k256` (secp256k1 ECDSA), `sha2` (SHA-256/SHA-512), `hmac`, `pbkdf2`, and `ethrex-trie` (`Node::decode`, `Trie::from_nodes`, `get_slice`). Note: `verify.rs` and `ethrex-trie` share `ethrex-crypto::keccak::keccak_hash`.
3. **Same-UID Local Root/User Compromise:** An attacker already running as the same UID (or `root`) can read process memory or tamper with `~/.cache/ethrex/fork/` files owned by that UID. On `--fork-url` reloads, `DiskRpcCache` re-verifies bytecode hashes (`verify_bytecode`) and rejects symlinks / wrong-UID / oversized files, but trusts previously verified account/storage cache entries written by the same UID unless `--no-storage-caching` is passed.
4. **Explicit Unsafe Opt-Outs:** Passing `--no-verify-rpc`, `--insecure-allow-remote`, `--allow-dynamic-fork-url`, or `--cors-origin "*"` explicitly relaxes the corresponding security invariant at the operator's request.
5. **Development Simulator Scope:** `ethrex fork` is a local/CI Ethereum simulator and debugger — it intentionally exposes cheatcodes (`anvil_impersonateAccount`, `anvil_setBalance`, `anvil_setStorageAt`, `anvil_setCode`) and deterministic test keys when running in fork mode. It is **strictly isolated** from production `ethrex` node RPC/consensus paths.

---

## 3. Formal Safety Invariant Registry

Every safety invariant below is enforced by code and verified by an automated test or compiler gate.

### 3.1 Storage Immutability & Production Isolation

| ID | Invariant | Code Anchor | Enforcement | Coupled Verifier |
|---|---|---|---|---|
| **I-1** | **Zero `unsafe` in Fork Crate:** No `unsafe` block, trait impl, or FFI call may exist anywhere in `ethrex-fork`. | `#![forbid(unsafe_code)]` in `tooling/fork/src/*.rs`, `tests/*.rs` | Compile-time hard error | `cargo test -p ethrex-fork` + Gate 1 |
| **I-2** | **Zero Production Contamination:** Fork cheatcodes, impersonation, and deterministic dev keys never compile into or alter production `ethrex-rpc`, `ethrex-vm`, `ethrex-p2p`, or `ethrex-blockchain`. | `cmd/ethrex/cli.rs` (isolated `Subcommand::Fork` only) | Structural crate boundary | Gate 6 (`git diff --stat`) |
| **I-3** | **Zero-Write Datadir Mount:** Mounting `--datadir` (`EthrexDB` or `RocksDB`) never mutates, truncates, or fsyncs any database, history, or sidecar file in the datadir; `Store::open_read_only` sets `read_only = true`, spawns zero background writer threads (`flatkeyvalue_generator` / `persist_worker`), and suppresses opportunistic read-path write backfills and shutdown flushes; DB bytes before mount equal DB bytes after unmount bit-for-bit. | `ethrexdb/src/io/{posix,uring}.rs:open_read_only_shared_lock`, `ethrexdb/src/db.rs:open_read_only`, `ethrexdb/src/code_slab.rs:open_read_only`, `crates/storage/store.rs:open_read_only_with_config`, `crates/storage/backend/read_only.rs:ReadOnlyBackend` | Kernel `O_RDONLY` + `ReadOnlyBackend` + `read_only = true` + zero writer threads | `ethrexdb::read_only_shared_lock`, `ethrex_storage::read_only_fork_mount`, `ethrex_fork::ethrexdb_zero_copy_mount_computes_real_state_roots_and_verified_mpt_proofs` |
| **I-4** | **Mutual Exclusion With Live Writer:** Unlimited concurrent read-only mounts (`LOCK_SH`) are permitted on a quiescent datadir, while any concurrent participating writer (`Store::new` / CLI `DatadirLock`) or startup self-heal/migration (`LOCK_EX` on `.ethrex_datadir.lock` and `ethrexdb.dat`/`ethrexdb.code`) fails closed immediately across both EthrexDB and legacy RocksDB datadirs, preventing page reclamation or datadir wipe races against external readers. | `crates/storage/store.rs:ReadOnlyDatadirLock`, `ethrexdb/src/io/posix.rs:lock_shared`, `crates/storage/backend/ethrexdb_hybrid.rs:open_read_only` | Kernel `flock(LOCK_SH \| LOCK_NB)` on `.ethrex_datadir.lock` + `ethrexdb.dat`/`ethrexdb.code` vs `LOCK_EX` | `ethrexdb::read_only_shared_lock`, `ethrex_storage::read_only_fork_mount` |
| **I-5** | **Read-Only API Surface Closure:** Every mutating or sidecar-writing method on `Store` / `ReadOnlyBackend` (`begin_write`, `clear_table`, `flush*`, `sync_wal`, `compact_all_cfs`, `create_checkpoint`, `commit_flat_v2_block`, `begin_inline_merkle_v2_session`, `rollback*`, `save_hot_pages_cancellable`, etc.), read-only `ethrexdb::Database`, and `CodeSlab` fails closed with an error. | `crates/storage/backend/read_only.rs:ReadOnlyBackend`, `crates/storage/backend/ethrexdb_hybrid.rs:ensure_writable`, `ethrexdb/src/db.rs:ensure_writable`, `ethrexdb/src/code_slab.rs` | Fail-closed `ReadOnlyBackend` wrapper + runtime guards + `O_RDONLY` | `ethrex_storage::backend::read_only::tests::*`, `ethrexdb::read_only_db_blocks_v2_session_compaction_and_sidecar_saves`, `ethrex_storage::read_only_fork_mount` |

### 3.2 Cryptographic Verification & Integrity

| ID | Invariant | Code Anchor | Enforcement | Coupled Verifier |
|---|---|---|---|---|
| **I-6** | **Cryptographic MPT Account & Storage Soundness:** With RPC proof verification enabled by default (disable only via `--no-verify-rpc`), every remote account and storage slot is proven via `eth_getProof` against `base_header.state_root` and `account.storage_root`. Missing child nodes return `Err(RpcIntegrity)` (never `Ok(None)`), empty proofs are rejected for non-empty roots, and proof arrays are hard-capped at `128` nodes × `4096 B` to prevent recursive `Trie::from_nodes` stack overflow. | `tooling/fork/src/verify.rs:verify_account_proof`, `verify_storage_proof`, `verify_mpt_proof` | Keccak-256 MPT reconstruction + bounds check | `verify::tests::verifies_valid_account_and_storage_proofs_and_rejects_tampering`, `verify::tests::rejects_oversized_mpt_proof_count_and_node_bytes` |
| **I-7** | **Bytecode & Block Header Integrity:** Remote contract bytecodes must satisfy `keccak256(code) == account.code_hash` (`EMPTY_KECCAK_HASH` requires empty bytes). Remote `eth_getBlockByNumber` (on connect) and `eth_getBlockByHash` headers must hash to the claimed/requested block hash. | `tooling/fork/src/verify.rs:verify_bytecode`, `tooling/fork/src/backend.rs:VerifiedRpcBase::{connect,get_block_by_hash}` | Keccak-256 equality check | `verify::tests::*` |
| **I-8** | **Post-Mutation Real Merkle Roots & Proofs (EthrexDB):** On EthrexDB mounts (`--datadir`), cheatcodes and mined blocks advance an immutable private `ethrexdb::StateBranch` (`7.5 ns` CoW fork), yielding real inline Merkle `stateRoot`s, verifiable `eth_getProof` witnesses, and real RLP MPT `debug_executionWitness` proofs without touching disk. | `tooling/fork/src/state.rs:apply_updates_to_ethrexdb_branch`, `tooling/fork/src/engine.rs:{get_proof,execution_witness}` | Inline Merkle computation + `verify_account_proof` / `verify_storage_proof` | `fork_e2e_and_security::ethrexdb_zero_copy_mount_computes_real_state_roots_and_verified_mpt_proofs` |
| **I-9** | **Canonical Predeploy Checksum Pinning:** All Genesis predeploys (`CREATE2`, `Multicall3`, `EIP-4788`, `EIP-2935`) are pinned to exact byte lengths and `keccak256` digests in CI. | `tooling/fork/src/predeploys.rs` | Exact `keccak256` KATs | `predeploys::tests::canonical_predeploy_bytecodes_match_pinned_keccak256_digests` |
| **I-10** | **EIP-712 Structural Termination & Type Safety:** `eth_signTypedData_v4` enforces `MAX_EIP712_DEPTH = 32`, active-struct cycle detection, `MAX_EIP712_ARRAY_LEN = 10_000`, fixed-array length checks, `bytesN` upper bounds, signed/unsigned integer bit-width bounds, and overflow-free two's complement (`"-0"` safe). | `tooling/fork/src/accounts.rs:eip712_hash_typed_data` | Bounded recursion + cycle stack + checked math | `accounts::tests::eip712_sign_typed_data_v4_recovers_exact_signer`, `accounts::tests::eip712_blocks_cycles_negative_zero_panic_and_bad_types`, `nuclear_security_adversarial_regression_suite` |

### 3.3 Network, HTTP, WebSocket, & Unix IPC Perimeter

| ID | Invariant | Code Anchor | Enforcement | Coupled Verifier |
|---|---|---|---|---|
| **I-11** | **Fail-Closed Remote Binding & Constant-Time Auth:** Non-loopback bind refuses startup without a non-empty `--auth-token` (or explicit `--insecure-allow-remote`). Bearer tokens are compared via fixed-size SHA-256 digests (`subtle::ConstantTimeEq`) eliminating length-timing side channels; duplicate `Authorization` headers are rejected. | `tooling/fork/src/security.rs:SecurityConfig::{validate_startup,check_bearer_auth}` | Startup fail-closed + SHA-256 `ct_eq` | `security::tests::refuses_unauthenticated_non_loopback_bind` |
| **I-12** | **DNS Rebinding & Localhost CSRF Defense:** Every HTTP and WebSocket request must carry a single valid UTF-8 `Host` in the allowlist (missing, duplicate, whitespace/`@`, or non-UTF-8 `Host` → `400`/`403`). Any `Origin` header (single or duplicate, or non-UTF-8) not explicitly allowlisted is rejected (`403`). | `tooling/fork/src/security.rs:security_middleware` | Axum middleware before routing/upgrade | `security::tests::blocks_dns_rebinding_and_ssrf_pivots`, `e2e_anvil_parity_superpowers_and_security_gates`, `nuclear_security_adversarial_regression_suite` |
| **I-13** | **Redirect-Free, DNS-Pinned SSRF Barrier:** Dynamic `anvil_reset` URL switching is disabled by default (`-32001`). Even with `--allow-dynamic-fork-url`, all HTTP redirects are disabled (`Policy::none()`), hostnames are DNS-resolved and validated against IPv4/IPv6/IPv4-mapped IPv6 (`::ffff:x.x.x.x`)/CGNAT/metadata/multicast/reserved blocklists, and validated `SocketAddr`s are pinned into `reqwest` (`resolve_to_addrs`) to defeat DNS-rebinding TOCTOU. | `tooling/fork/src/security.rs:{validate_reset_fork_url,validate_public_ssrf_target,is_restricted_ssrf_ip}`, `tooling/fork/src/backend.rs:VerifiedRpcBase::connect` | Policy + DNS resolution + `resolve_to_addrs` + `Policy::none()` | `security::tests::blocks_dns_rebinding_and_ssrf_pivots`, `nuclear_security_adversarial_regression_suite` |
| **I-14** | **Unix IPC Zero-TOCTOU Access Control:** `--ipc <PATH>` refuses to unlink any existing non-socket file or symlink (`symlink_metadata`), fails closed if `0600` permission assignment fails, enforces kernel `SO_PEERCRED` peer UID equality (`cred.uid() == euid`) on every accepted connection (closing the `bind→chmod` window), and caps concurrent connections (`64`) and frame buffers (`16 MiB`). | `tooling/fork/src/rpc.rs:start_unix_ipc_server` | `symlink_metadata` + `0600` + `peer_cred()` + `Semaphore(64)` | `v2_correctness_multicall3_simulate_eip712_tracing_diff_and_ipc`, `nuclear_security_adversarial_regression_suite` |
| **I-15** | **Secret Hygiene & Memory Zeroization:** `DevAccount::private_key` and all BIP-39/BIP-32 intermediates (`seed`, `salt`, `base_key`, `child_key`, HMAC outputs) are zeroized via `zeroize::Zeroize`; `DevAccount`, `SecurityConfig`, and `ForkConfig` redact secrets in `fmt::Debug`; `redact_url` strips API keys/credentials from logs, errors, and `anvil_nodeInfo`; `--auth-token` and `--mnemonic` accept env vars and `--auth-token-file` to stay out of `/proc/<pid>/cmdline`. | `tooling/fork/src/accounts.rs`, `security.rs:redact_url`, `engine.rs`, `cmd/ethrex/fork/mod.rs` | `Drop::zeroize` + custom `Debug` + URL redactor | `accounts::tests::default_mnemonic_matches_anvil_and_hardhat_exact_keys`, `security::tests::refuses_unauthenticated_non_loopback_bind`, `security::tests::blocks_dns_rebinding_and_ssrf_pivots` |

### 3.4 Resource Exhaustion, State Isolation, & Execution Correctness

| ID | Invariant | Code Anchor | Enforcement | Coupled Verifier |
|---|---|---|---|---|
| **I-16** | **Bounded Decompression, Compute, & Memory:** Hard ceilings enforced on every attacker-controlled dimension (see §4 table below). No unbounded gzip decompression, unbounded block mining, unbounded batch/call/branch fan-out, or panicking `U256::as_u64()` casts. | `state.rs:load_state_gz`, `engine.rs`, `rpc.rs`, `backend.rs` | `Read::take`, `tokio::time::timeout`, `Semaphore`, hard constants, `u64::try_from` | `nuclear_security_adversarial_regression_suite`, `cargo clippy -- -D warnings` |
| **I-17** | **Non-Mutating Speculative Execution:** `eth_call`, `eth_estimateGas`, `eth_createAccessList`, `eth_simulateV1`, `ethrex_profileCall`, `ethrex_simulateBranches`, and `debug_trace*` execute strictly against immutable `Arc<ForkStateLayer>` snapshots and can never leak mutations into live head state. | `tooling/fork/src/state.rs:ForkStateLayer`, `engine.rs` | Immutable `Arc` DAG (zero `&mut` access to `world.state`) | `v2_correctness_multicall3_simulate_eip712_tracing_diff_and_ipc`, `e2e_anvil_parity_superpowers_and_security_gates` |
| **I-18** | **Two-Point Sentinel Storage Slot Verification (`anvil_dealERC20`):** Automatic ERC-20 balance slot discovery probes every candidate slot with BOTH a distinct sentinel (`amount ^ 0x0013_37ca_febe_ef42`) and the target `amount` before mutating state, preventing zero-delta (`amount == prev_balance`) corruption of proxy/admin storage slots. | `tooling/fork/src/engine.rs:deal_erc20` | Dual-point differential override check | `nuclear_security_adversarial_regression_suite` |
| **I-19** | **Strict Automine Validation & Exact Trace Replay:** Automined transactions reject invalid nonces/funds immediately (`-32003`) without advancing block height; `ForkBlockRecord` snapshots exact `pre_state` and `senders` with pre-populated `sender_cache` so impersonated and post-cheatcode `debug_traceTransaction` / `debug_traceBlock*` replay identically. | `tooling/fork/src/engine.rs:{mine_one_block_locked,trace_transaction,trace_block}` | `fail_on_tx_error = true` + `pre_state` snapshot + `sender_cache` | `v2_correctness_multicall3_simulate_eip712_tracing_diff_and_ipc` |

---

## 4. Hard Resource Limit Ledger

Unless noted otherwise, limits return structured JSON-RPC `-32005` (`ForkError::ResourceLimit`) or HTTP `413`/`503` on breach:

| Surface | Constant / Symbol | Hard Limit | Code Anchor |
|---|---|---:|---|
| HTTP JSON-RPC request body | `DEFAULT_MAX_BODY_BYTES` | `32 MiB` | `security.rs` / `rpc.rs::build_router` |
| JSON-RPC batch size & shared deadline | `dispatch_json_payload` | `1,024` reqs / single `call_timeout` deadline | `rpc.rs::dispatch_json_payload` |
| Per-request blocking RPC timeout | `DEFAULT_CALL_TIMEOUT_SECS` | `30 s` | `security.rs` / `rpc.rs::dispatch_single_request_with_timeout` |
| Per-call / simulation / block gas ceiling | `MAX_SIMULATION_GAS` | `500,000,000` gas | `engine.rs::validate_simulation_gas`, `set_block_gas_limit` |
| Unix IPC buffer / conns / write timeout | `MAX_IPC_BUF` / `Semaphore` / `SOCKET_WRITE_TIMEOUT` | `16 MiB` / `64` conns / `10 s` write | `rpc.rs::start_unix_ipc_server` |
| WebSocket frame / conns / subs / write timeout | `MAX_WS_*` / `SOCKET_WRITE_TIMEOUT` | `32 MiB` / `128` conns / `64` subs / `10 s` write | `rpc.rs::ws_handler`, `handle_ws_connection` |
| `anvil_setCode` single bytecode / overlay budget | `MAX_SET_CODE_BYTES` / `DEFAULT_MAX_OVERLAY_BYTES` | `2 MiB` / `4 GiB` cumulative | `engine.rs::set_code`, `load_state` |
| `anvil_loadState` decompressed size / counts | `MAX_LOAD_STATE_{BYTES,ACCOUNTS,SLOTS}` | `64 MiB` / `100,000` accts / `500,000` slots | `state.rs::load_state_gz` |
| `anvil_mine` per call / cumulative history | `MAX_MINE_BLOCKS` / `MAX_MINED_BLOCKS_HISTORY` | `100,000` / `1,000,000` blocks | `engine.rs::mine_blocks_detailed` |
| `eth_getLogs` block span | `get_logs` | `10,000` blocks (lock-free scan) | `engine.rs::get_logs` |
| `eth_simulateV1` blocks / total calls | `MAX_SIMULATE_V1_TOTAL_CALLS` | `256` blocks / `1,024` calls | `engine.rs::eth_simulate_v1` |
| `ethrex_simulateBranches` bundles / txs | `MAX_SIMULATE_BRANCHES` / `MAX_TXS_PER_BRANCH` | `256` bundles × `128` txs | `engine.rs::simulate_branches_parallel` |
| Active snapshots / branches / filters / per-branch pool / impersonations | `MAX_{SNAPSHOTS,BRANCHES,FILTERS,PENDING_TXS,IMPERSONATED_ACCOUNTS}` | `10k` / `64` / `1,024` / `10k` per branch / `10k` | `engine.rs` |
| Branch state diff response bounds (`ethrex_branchDiff` sets `truncated: true`; legacy `ethrex_diffBranch` fails closed with `-32005`) | `MAX_DIFF_{ACCOUNTS,SLOTS_PER_ACCOUNT,TOTAL_SLOTS}` | `4,096` accts / `16,384` per-acct / `65,536` total slots | `state.rs::detailed_diff_against_with_limits` |
| Startup dev accounts | `MAX_DEV_ACCOUNTS` | `10,000` | `accounts.rs::derive_dev_accounts` |
| EIP-712 depth / array / types / fields | `MAX_EIP712_{DEPTH,ARRAY_LEN,TYPES,FIELDS_PER_TYPE}` | `32` / `10,000` / `256` / `256` | `accounts.rs::eip712_hash_typed_data` |
| Upstream MPT proof nodes / node bytes | `MAX_MPT_PROOF_NODES` / `MAX_MPT_NODE_BYTES` | `128` nodes × `4,096 B` | `verify.rs::verify_mpt_proof` |
| Upstream RPC response body / disk cache file | `MAX_UPSTREAM_RPC_RESPONSE_BYTES` / `MAX_DISK_CACHE_BYTES` | `64 MiB` / `256 MiB` | `backend.rs` |
| `VerifiedRpcBase` in-memory caches | `MAX_RPC_CACHE_*` | `200k` accts / `1M` slots / `50k` codes / `100k` hashes | `backend.rs::VerifiedRpcBase` |

---

## 5. Adversarial Attack-Kill Matrix

Every attack class below has a dedicated negative/adversarial test that fails CI if the defense regresses:

| # | Attack Class | Concrete Exploit Vector Tested | Expected Outcome | Verifying Test |
|---|---|---|---|---|
| 1 | Gzip Decompression Bomb | 70 MiB of whitespace compressed to <128 KiB sent to `anvil_loadState` | `-32005` (`ResourceLimit`), zero OOM | `nuclear_security_adversarial_regression_suite` |
| 2 | HTTP `302` SSRF Redirect | Local server returns `302 Location: http://127.0.0.1:...` to `VerifiedRpcBase::connect` | Rejected (`Policy::none()`), redirect never followed | `nuclear_security_adversarial_regression_suite` |
| 3 | IPv4-Mapped IPv6 & CGNAT SSRF | `anvil_reset` to `[::ffff:169.254.169.254]`, `[::ffff:127.0.0.1]`, `100.64.0.1`, `metadata.google.internal`, `file:///etc/passwd` | `-32001` (`SecurityBlocked`) | `security::tests::blocks_dns_rebinding_and_ssrf_pivots`, `nuclear_security_adversarial_regression_suite` |
| 4 | DNS Rebinding & Header Smuggling | Raw HTTP/1.1 missing `Host`, duplicate `Host: 127.0.0.1` + `Host: evil.com`, `Host: evil.attacker.com`, `127.0.0.1@evil.com` | HTTP `400` / `403` | `e2e_anvil_parity_superpowers_and_security_gates`, `nuclear_security_adversarial_regression_suite` |
| 5 | Browser Localhost CSRF | Request carrying `Origin: https://evil-dapp.example` | HTTP `403` | `e2e_anvil_parity_superpowers_and_security_gates` |
| 6 | Unauthenticated Non-Loopback Bind | `bind_addr = 0.0.0.0:8545` without `auth_token` | Startup refused (`SecurityBlocked`) | `security::tests::refuses_unauthenticated_non_loopback_bind` |
| 7 | EIP-712 Cyclic Type Stack Overflow | `Cycle { selfRef: Cycle }` sent over `eth_signTypedData_v4` RPC + `"-0"` / negative `uint256` / bad `T[N]` | `-32602` (`InvalidParams`), server alive | `accounts::tests::eip712_blocks_cycles_negative_zero_panic_and_bad_types`, `nuclear_security_adversarial_regression_suite` |
| 8 | Oversized MPT Proof Chain | `129` MPT proof nodes or `4097`-byte node passed to `verify_account_proof` | `Err(RpcIntegrity)` before `Trie::from_nodes` | `verify::tests::rejects_oversized_mpt_proof_count_and_node_bytes` |
| 9 | Tampered MPT Proof / Bytecode | Bit-flipped storage proof node, wrong `state_root`, modified contract bytecode | `Err(RpcIntegrity)` | `verify::tests::verifies_valid_account_and_storage_proofs_and_rejects_tampering` |
| 10 | Permanent Write-Lock Mine Bomb | `anvil_mine(["0xffffffffffffffff"])` | `-32005` (`ResourceLimit`) in <1 ms; node responsive | `nuclear_security_adversarial_regression_suite` |
| 11 | Unix IPC Arbitrary File Unlink | `--ipc` pointed at existing regular file `do-not-delete.txt` | Startup refused (`SecurityBlocked`), file untouched | `nuclear_security_adversarial_regression_suite` |
| 12 | Zero-Delta `dealERC20` Proxy Corruption | Contract SLOADs admin slot `0` (`0xdeadbeef`) before balance mapping; call `anvil_dealERC20(tok, holder, 0)` | Balance dealt; slot `0` remains `0xdeadbeef` | `nuclear_security_adversarial_regression_suite` |
| 13 | Secret Leak in `Debug` / URL Redaction | `format!("{:?}", DevAccount / SecurityConfig)` and `redact_url("https://user:pass@host/v2/SECRET")` | `[REDACTED]`, zero raw key/token/API-key bytes | `accounts::tests::*`, `security::tests::*` |
| 14 | Read-Only `ethrexdb` Write Bypass | Calling `begin_v2_block_session*`, `compact_underfilled_pages`, `save_storage_filter`, `save_leaf_directory` on `Database::open_read_only` | `Err(PermissionDenied)`, zero sidecar files created, zero disk bytes modified | `ethrexdb::read_only_db_blocks_v2_session_compaction_and_sidecar_saves`, `ethrex_storage::read_only_fork_mount` |
| 15 | Blocking-Pool Gas Bomb (`u64::MAX`) | `eth_call(gas=u64::MAX)` & `anvil_setBlockGasLimit(u64::MAX)` | `-32005` (`ResourceLimit`) in <1 ms; zero leaked worker threads | `nuclear_security_adversarial_regression_suite` |
| 16 | `anvil_setTime` Overflow Panic | `anvil_setTime(["0xffffffffffffffff"])` & `"0x8000000000000000"` | Clamped `i128` delta, zero arithmetic panic | `nuclear_security_adversarial_regression_suite` |
| 17 | Omitted Upstream Block `"hash"` | Upstream RPC omits `"hash"` in `eth_getBlockByNumber` | `Err(RpcIntegrity)` fail-closed when `verify_rpc=true` | `nuclear_security_adversarial_regression_suite` |
| 18 | Oversized `anvil_setCode` Bytecode | 2+ MiB bytecode sent to `anvil_setCode` | `-32005` (`ResourceLimit`) | `nuclear_security_adversarial_regression_suite` |
| 19 | Silent Cap/Attribute/Predeploy Drift | Removing `#![forbid(unsafe_code)]`, adding `#[ignore]`, lifting any §4 cap, or modifying predeploys | Compile/test failure in drift guard | `tests/soundness_drift_guard.rs` (4/4) |

---

## 6. Roadmap to Tier-3 Formal Verification (Next Soundness Milestones)

Inspired directly by `ethrexdb/soundness/`, the following next-stage verifiers are planned in `tooling/fork/ROADMAP.md`:

1. **[DONE] Fork Soundness Drift Guard (`tests/soundness_drift_guard.rs`, 4/4 PASS):** Automated meta-test asserting every `.rs` file in `tooling/fork/` begins with `#![forbid(unsafe_code)]`, every hard cap constant in §4 stays within audited bounds, no `#[ignore]` disables a security test, and all 4 predeploy digests remain pinned.
2. **TLA+ Model of the `ForkStateLayer` CoW DAG & Compaction (`specs/ForkStateDag.tla`):** Exhaustive TLC verification that layer compaction at `depth >= 64`, `evm_snapshot` / `evm_revert`, named branch switching, and `merge_account_update` (specifically `removed` → recreate → `removed_storage` transitions) refine a flat reference map across all interleavings.
3. **Differential Fuzzing (`proptest` / `cargo-fuzz`):** Differential testing of `ForkStateLayer` DAG vs. naive flat `HashMap` across randomized sequences of `setCode` / `setStorageAt` / `SELFDESTRUCT` / `snapshot` / `revert` / `createBranch` / `switchBranch` / `compact`, plus fuzzing `parse_generic_tx`, `eip712_hash_typed_data`, `decode_revert_reason`, and `load_state_gz`.
4. **Independent MPT Proof Verification Oracle:** Cross-check `verify.rs` against a minimal independent Yellow Paper RLP/MPT verifier so proof verification does not rely exclusively on `ethrex-trie`.
