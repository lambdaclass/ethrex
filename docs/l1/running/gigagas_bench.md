# EIP-7928 BAL Gigagas/s Benchmark (`ethrex-gigagas-bench`)

`ethrex-gigagas-bench` is a standalone, self-contained, reproducible multi-core Ethereum L1 benchmark that exercises **real `EIP-7928` Block Access List (BAL) parallel execution, full Ethereum MPT state-root computation, fork-choice updates, and durable `EthrexDB v6` checkpointing**.

Every generated block is a **cryptographically valid Amsterdam (`EIP-7928`) block**:

- Every transaction is a real ECDSA-signed EIP-1559 transaction.
- Every block carries an exact canonical `BlockAccessList` (`block_access_list_hash` verified against the block header and ordering-validated).
- Every block runs full header/body/receipts/logs-bloom/gas-used/requests validation and computes the exact Ethereum Merkle Patricia Trie `state_root` via `EthrexDB v6` inline Merkle v2.
- Every end-to-end pass drains asynchronous persistence (`wait_for_persistence_idle_since`), forces a durable on-disk state checkpoint (`flush_all_cfs()`), verifies `inline_merkle_v2_durable_head_block()` matches the final measured block, and recomputes `receipts_root` and `logs_bloom` from stored receipts.
- Optional `--compare-sequential` runs a forced-sequential baseline on a separate fresh `EthrexDB v6` store and asserts **100% bit-identical `state_root`, `receipts_root`, `gas_used`, and rebuilt `BlockAccessList`** on every measured block.

> **Sender-cache scope (`sender_cache=warm-in-process`):** Because corpus generation builds and validates the signed blocks in the same process before timing starts, `ethrex`'s process-wide ECDSA signer cache is warm during timed passes (mirroring mempool-warmed live blocks where senders are recovered at gossip ingress). Reported numbers therefore reflect warm-sender execution rather than cold secp256k1 recovery.

## Quick Start (1-Command Reproduction)

Run each workload in its own process for independent peak RSS (`VmHWM`) and clean cross-workload isolation:

```bash
cargo run --release --locked -p ethrex-gigagas-bench --features ethrexdb -- \
  --workload eth-transfers \
  --blocks 5 \
  --warmup-blocks 1 \
  --txs-per-block 8000 \
  --threads 16 \
  --compare-sequential
```

Or run all three workloads sequentially with machine-readable JSON output:

```bash
cargo run --release --locked -p ethrex-gigagas-bench --features ethrexdb -- \
  --workload all \
  --blocks 5 \
  --warmup-blocks 1 \
  --txs-per-block 8000 \
  --threads 16 \
  --compare-sequential \
  --json > gigagas_report.json
```

> **Storage & feature notes:** Build with `--features ethrexdb` to benchmark real on-disk `EthrexDB v6` (`EngineType::EthrexDbHybrid`). On nightly Rust, you can additionally pass `--features ethrexdb,nightly-tco`. Without `--features ethrexdb`, the binary runs against `EngineType::InMemory` without touching the filesystem and reports `storage=in-memory`. With `--no-default-features`, Rayon BAL parallelism is disabled and the binary runs cleanly in sequential-only mode (`bal_parallel=false`, speedup ratios omitted). To protect live nodes, `--features ethrexdb` refuses to start if `ETHREXDB_CODE_SLAB_PATH` or `ETHREXDB_SFLT_PATH` is set in the environment.

## Workloads

| Workload | Description | Default `--conflict-ratio` |
| --- | --- | --- |
| `eth-transfers` | Disjoint EOA-to-EOA native ETH transfers (`21,000` gas each). Hot-target fraction routes to a dedicated treasury account (requires `--accounts >= 3`). | `0.00` |
| `erc20-transfers` | Real deployed ERC-20 `transfer(address,uint256)` (`0xa9059cbb`) bytecode (`2× KECCAK256`, `2× SLOAD`, `2× SSTORE` on pre-seeded balances, `LOG3 Transfer`, ABI `bool(true)` return). Hot-target fraction transfers to a dedicated treasury account (requires `--accounts >= 3`). | `0.00` |
| `mixed-defi` | Synthetic constant-product AMM `swap(uint256,uint256)` (`0xd96073cf`) calls across 4 hot liquidity pools (invariant-preserving `amount_out = floor(r1 * amount_in / (r0 + amount_in))`, reserve `SLOAD`/`SSTORE`, per-caller accumulated output slot update, `LOG2 Swap`, without external ERC-20 input debit) mixed with disjoint ERC-20 transfers and native ETH transfers. | `0.25` |

All accounts and pre-seeded storage slots are deterministically derived from `--seed` (default `2026`). Every transaction in every generated block is verified to succeed (`receipt.succeeded == true`) during corpus generation. Realized `unique_senders`, `sender_reuse_txs`, and `hot_target_txs` per block are reported alongside the requested `--conflict-ratio`.

## Measurement Methodology

Each pass opens a fresh isolated `EthrexDB v6` store (when `--datadir` is supplied, each pass creates a unique `TempDir` inside it and never deletes pre-existing user files):

1. **`BAL Parallel Import` (Block Import Pipeline)**: Times `Blockchain::add_block_pipeline_bal(block, Some(bal))` (input block cloned before starting the timer). Note that `add_block_pipeline_bal` performs full `BodyCheck::Verify` and excludes Engine API HTTP/JSON decoding, unlike production `engine_newPayload` (`add_block_pipeline_from_payload`).
2. **`BAL Parallel Durable` (`Import + FCU + Drain + Checkpoint`)**: Combines `BAL Parallel Import` + `apply_fork_choice` (`fcu`) + `wait_for_persistence_idle_since` (`drn`, checking deferred worker errors) + `flush_all_cfs()` (`ck`, forcing a durable on-disk `EthrexDB v6` state checkpoint and asserting `inline_merkle_v2_durable_head_block` equals the final block).
3. **`BAL Parallel Exec-Only`**: Opens a fresh `EthrexDB v6` store, warms and measures `Evm::execute_block_pipeline(..., merkleizer=None, bal_parallel_exec_enabled=true)` against `StoreVmDatabase::new_with_state_view` + `CachingDatabase` (per-block read cache without cross-block `FlatStateCache`), and asserts exact `gas_used`, `receipts_root`, and `logs_bloom`.
4. **`Sequential` Baseline (`--compare-sequential`)**: Runs forced-sequential execution (`bal_parallel_exec_enabled=false`, `bal_prefetch_enabled=false`, `bal_parallel_trie_enabled=false`) for import/durable and `Evm::execute_block` for exec-only on fresh `EthrexDB v6` stores, asserting exact rebuilt-BAL and bit-identical `state_root` / `receipts_root` / `gas_used` parity on every measured block.

## Preliminary Reference Measurement (`AMD Ryzen 9 7950X3D`, 16 Threads, `EthrexDB v6`)

Measured as three independent per-workload processes on `AMD Ryzen 9 7950X3D 16-Core Processor` (Linux, shared CI host at `nice -n 15`, `--release --features ethrexdb`, `--blocks 5 --warmup-blocks 1 --txs-per-block 8000 --threads 16 --compare-sequential`, `sender_cache=warm-in-process`):

| Workload | Gas / Block | BAL Exec-Only | BAL Import (Exec + Merkle) | BAL Durable (`+FCU+Drain+Ckpt`) | Seq Exec-Only | Seq Durable | Process Peak RSS (`VmHWM`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `eth-transfers` (`8,000` uniq, `0` hot-target) | `168.00 Mgas` | **`4.36 Ggas/s`** (`207,395 TPS`, `38.57 ms`) | **`2.31 Ggas/s`** (`110,082 TPS`, `72.67 ms`) | **`1.01 Ggas/s`** (`48,225 TPS`, `165.89 ms`) | `3.40 Ggas/s` (`1.28×`) | `0.96 Ggas/s` (`1.06×`) | `692.5 MiB` |
| `erc20-transfers` (`8,000` uniq, `0` hot-target) | `336.14 Mgas` | **`6.45 Ggas/s`** (`153,589 TPS`, `52.09 ms`) | **`3.04 Ggas/s`** (`72,284 TPS`, `110.67 ms`) | **`1.38 Ggas/s`** (`32,945 TPS`, `242.83 ms`) | `4.56 Ggas/s` (`1.42×`) | `1.27 Ggas/s` (`1.09×`) | `768.6 MiB` |
| `mixed-defi` (`8,000` uniq, `1,996` hot-target) | `296.97 Mgas` | **`7.94 Ggas/s`** (`213,874 TPS`, `37.41 ms`) | **`3.31 Ggas/s`** (`89,111 TPS`, `89.78 ms`) | **`1.52 Ggas/s`** (`40,962 TPS`, `195.31 ms`) | `4.59 Ggas/s` (`1.73×`) | `0.84 Ggas/s` (`1.81×`) | `709.3 MiB` |

All three runs verified `state_roots=true`, `receipts=true`, `drained=true`, `durable_ckpt=true`, and `seq_parity=true`. Because these preliminary runs were captured on a shared CI host at `nice -n 15` (with fixed pass ordering and warm in-process sender cache), use dedicated quiet hardware with repeated trials for formal comparative scaling studies.

## CLI Options

| Flag | Default | Description |
| --- | --- | --- |
| `--workload` | `all` | `eth-transfers`, `erc20-transfers`, `mixed-defi`, or `all`. |
| `--blocks` | `5` | Number of measured blocks per workload (`1..=1000` total with warmup; `total_blocks * txs_per_block <= 250000`). |
| `--warmup-blocks` | `1` | Number of untimed warmup blocks before measurement. |
| `--txs-per-block` | `4000` | Signed EIP-1559 transactions per Amsterdam block (capped per workload to stay within the 8 MiB Osaka RLP block limit: `50000` for `eth-transfers`, `35000` for `erc20-transfers`/`mixed-defi`). |
| `--accounts` | `max(2 * txs-per-block + 1, 1024)` | Total pre-funded benchmark accounts (`2..=250000`; final account reserved as hot treasury when `>= 3`). |
| `--conflict-ratio` | workload default | Fraction in `[0.0, 1.0]` of hot-target transactions. |
| `--threads` | host logical CPUs | Rayon execution worker thread count (`>= 1`). |
| `--compare-sequential` | `false` | Run forced-sequential baseline, verify state-root & BAL parity, and print speedup (when `rayon` is enabled). |
| `--seed` | `2026` | Deterministic seed for account derivation and tx selection. |
| `--cache-mib` | `512` | `EthrexDB` page cache budget in MiB. |
| `--flat-cache-mib` | `256` | `FlatStateCache` budget in MiB. |
| `--datadir` | system temp dir | Optional base directory for isolated per-pass `TempDir` datadirs (never deletes pre-existing files). |
| `--json` | `false` | Emit structured JSON on stdout. |
