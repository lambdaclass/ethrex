<p align="center">
  <img src="assets/ethrex_banner.jpeg" alt="ethrex banner">
</p>

# ethrex

Minimalist, fast, formally verified, and ZK-native implementation of the Ethereum protocol in Rust.

[![Telegram Chat][tg-badge]][tg-url]
[![Live Mainnet Metrics](https://img.shields.io/badge/mainnet-live%20metrics-2ea44f)](https://docs.ethrex.xyz/live_metrics.html)
[![EthrexDB Benchmarks](https://img.shields.io/badge/ethrexdb-benchmarks-0969da)](https://lambdaclass.github.io/ethrexdb/)
[![license](https://img.shields.io/github/license/lambdaclass/ethrex)](/LICENSE)

[tg-badge]: https://img.shields.io/endpoint?url=https%3A%2F%2Ftg.sumanjay.workers.dev%2Fethrex_client%2F&logo=telegram&label=chat&color=neon
[tg-url]: https://t.me/ethrex_client

[Fastest Execution Client](#1-fastest-execution-client) · [Soundness & Formal Verification](#2-soundness--formal-verification) · [EthrexDB](#3-ethrexdb--built-for-ethereum) · [Ethrex Streams](#4-ethrex-streams) · [Ethrex Fork](#5-ethrex-fork) · [Fast & Instant Snap Sync](#6-fast-snap-sync--instant-sync-next) · [ZK-Native & L2](#l1-l2--zk-native-proving) · [Getting Started](#getting-started)

---

## Why ethrex?

| Pillar | What you get |
| --- | --- |
| **1. Production Speed** | Top-tier Mainnet `engine_newPayload` latency on [Eth PandaOps Labs](https://lab.ethpandaops.io/) (#1 on 6-core `SIGMA`, #1 P95 across EIP-7870 nodes), **100% of MPBC blocks** validated (~17–19% of Ethereum Mainnet), and **526K req/s** JSON-RPC (`325K req/s` Mainnet `eth_call`). |
| **2. Soundness Engineering** | Lean 4 proofs, TLA+ models (`52.2M` states), TigerBeetle-style deterministic VOPR fault injection, 6-way differential fuzzing against `revm`, `SIGKILL` crash tests, planted-bug mutation kills, and CI `unsafe` locks. |
| **3. [EthrexDB](https://github.com/lambdaclass/ethrexdb)** | Pure-Rust Ethereum-native storage: **148.29 GiB** live Mainnet state (**−68.5%** vs RocksDB's 470 GiB), **~172 GiB** full node, **4–8 GiB** RAM, **166k keys/s** cold NVMe batch reads (**12.3×** RocksDB, **14.9×** MDBX). |
| **4. Ethrex Streams** | Out-of-process, reorg-aware Unix-socket feed for blocks, receipts, logs, and exact state diffs — write indexers in Python, Go, TS, or Rust without recompiling the node. |
| **5. Ethrex Fork** | Zero-copy local Mainnet fork & drop-in Anvil replacement (`~22 ms` boot, `~10 µs` snapshot/revert, **3.7×–13×** faster than Anvil, plus verified `--fork-url` & parallel branch simulation). |
| **6. Fast & Instant Sync** | Sub-hour cold Mainnet Snap Sync (`49m 48s` baseline, **14.7–56 ms** finalization at `<= 4.9 GiB` RAM) — with **Instant Sync (`--syncmode witness`)** coming next for ~15-second node boot. |

---

## 1. Fastest Execution Client

ethrex is engineered to validate Ethereum Mainnet blocks at the front of the pack on modest hardware — not giant datacenter machines — while keeping tail latencies tight under heavy Mainnet bursts.

- **Live Ethereum Mainnet ([Eth PandaOps Labs](https://lab.ethpandaops.io/) & [Live Dashboard](https://docs.ethrex.xyz/live_metrics.html)):**
  - Across the EIP-7870 reference hardware cohort (`SIGMA`: 6 cores / 32 GiB RAM; `UTILITY`: 16 cores / 64 GiB RAM), ethrex leads **#1 on `SIGMA`** (`21.0–23.5 ms` avg vs Nethermind `22.0–27.9 ms` and Reth `24.6–33.9 ms`), holds **#1 P95 (`42–46 ms`)**, and beats Nethermind by **−6.6 to −14.0 ms** (`84–90%` win+tie) on the heaviest Mainnet blocks (`> 40 ms`), while running **20–40%+ faster** than Reth, Erigon, Besu, and Geth.
  - Controlled 128-block Mainnet replay runs at **10.46 ms** (16c warm) and **14.05 ms** (6c warm) with **100% matching state roots**.
- **Production Mainnet Builder Pipeline ([MPBC](https://docs.blockspace.forum/mpbc/live-metrics#overview)):**
  - ethrex validates **100% of MPBC blocks** included on Ethereum Mainnet — accounting for **~17–19% of all Ethereum blocks**.
- **High-Throughput JSON-RPC (`496 GiB` Mainnet EthrexDB v6, 16 threads, Ryzen 9 7950X3D):**
  - **`521K–526K req/s`** `eth_blockNumber` / `eth_chainId` (`p50 19.5 µs` at `c=1`)
  - **`491K–501K req/s`** `eth_getBalance` / `eth_getStorageAt` / `eth_getTransactionCount`
  - **`320K–325K req/s`** real Mainnet `eth_call` (`WETH`, `USDC`, `USDT`, `Uniswap V2/V3`)
  - **`301K req/s`** `eth_getCode` (`3.6 GB/s`), **`441K req/s`** `eth_getTransactionReceipt`, and **`12.6–13.2 GB/s`** (~100+ Gbps wire-speed) on `eth_getBlockReceipts` / full blocks.

---

## 2. Soundness & Formal Verification

Speed only counts if a node never accepts an invalid block, never disagrees on a state root, and never corrupts its database on a crash. ethrex treats **soundness as a first-class CI gate** (see [`soundness/README.md`](./soundness/README.md) and [`soundness/ROADMAP.md`](./soundness/ROADMAP.md)):

- **Formal proofs & model checking:** **Lean 4** proofs and **TLA+ specifications** (`52.2M` states explored) verify core protocol ordering, checkpoint atomicity, and state-transition invariants.
- **Deterministic simulation testing (VOPR):** TigerBeetle-style fault injection simulates torn writes, disk stalls, reorgs, and crashes across hundreds of randomized seeds (`340/340` async swarm soak in EthrexDB) so rare edge cases reproduce deterministically.
- **6-way differential execution testing:** Real and adversarial multi-transaction blocks are executed and checked bit-for-bit against independent references (`revm`, official Ethereum Foundation `execution-spec-tests`, `goevmlab`, and Hive).
- **Real `SIGKILL` crash & Snap Sync equivalence matrices:** Automated tests kill live nodes with `SIGKILL` mid-commit and verify clean recovery, and check that Snap-synced databases match full-synced state bit-for-bit.
- **Planted-bug mutation kills & `unsafe` inventory locks:** CI deliberately injects invariant-breaking bugs to prove our test suite catches **100%** of them, and locks the exact repository `unsafe` count so no unreviewed `unsafe` code can sneak in.

---

## 3. EthrexDB — Built for Ethereum

Most clients bolt Ethereum's Merkle Patricia Trie (MPT) onto a generic key-value store like RocksDB or MDBX, paying heavy disk bloat, redundant key serialization, and compaction overhead.

ethrex runs on **[EthrexDB](https://github.com/lambdaclass/ethrexdb)** — our own pure-Rust database designed specifically for Ethereum accounts, storage slots, bytecode, and inline MPT hashing:

- **68.5% smaller live state:** Packing slots from the same contract onto 4 KiB pages with shared owner prefixes cuts live Mainnet state from **470.11 GiB (RocksDB) → 148.29 GiB** (`~172 GiB` total full Mainnet node today, heading toward `~130 GiB` as we remove the last C++ RocksDB sidecar tables).
- **Predictable, low RAM:** Exact-4 KiB contiguous slab frames eliminate allocator rounding waste (**−25%** page-cache RSS — saving **−3.79 GiB** on a 16 GiB cache), keeping a full Mainnet node comfortably inside **4–8 GiB RAM** on 6-core hardware.
- **Skip disk reads:** A compact Ribbon storage filter (`.sflt`) answers empty-slot lookups in RAM at **2.7M–9.0M ops/s**, and a leaf directory (`.lidx`) jumps straight to the target 4 KiB page in a single I/O.
- **12×–15× faster cold NVMe batches:** In our reproducible 8.4M-key multi-engine benchmark (`mincore(2)`-verified cold eviction, full-byte Keccak parity), EthrexDB hits **166,121 keys/s** on 64-key cold batches (**12.3×** RocksDB, **14.9×** MDBX, **16.8×** redb) while maintaining the full authenticated MPT.
- **Instant restart recovery:** Atomic `SIGKILL`-safe hot-page hint persistence rehydrates warm caches in **143–167 ms** (`48–56×` faster than cold boot).

👉 **[Explore the EthrexDB Repository](https://github.com/lambdaclass/ethrexdb)** · **[Interactive Multi-Engine Benchmarks (EthrexDB vs RocksDB vs MDBX vs redb)](https://lambdaclass.github.io/ethrexdb/)**

---

## 4. Ethrex Streams

Need real-time blocks, receipts, logs, exact state diffs, and reorg notifications for an indexer, MEV pipeline, or wallet backend — **without** polling JSON-RPC or compiling Rust plugins inside your node binary (like Reth ExEx)?

**Ethrex Streams** (`--stream.enabled`) exposes a local Unix domain socket (`<datadir>/ethrex-stream.sock`) that pushes a structured, reorg-aware NDJSON stream directly from canonical forkchoice updates:

- **Any language, zero node recompilation:** Consume events from Python, Go, TypeScript, or Rust and restart your indexer without ever touching the Ethereum node.
- **Explicit reorg handling + replay:** Emits `chain_committed` and `chain_reorged` (reverted blocks + new canonical blocks) with optional receipts, logs, and exact post-execution `stateDiffs`, plus `from_block` replay from an in-memory ring buffer.
- **Zero cost & zero risk to validation:** Single `OnceLock::get()` check when disabled; non-blocking bounded queues when enabled so a slow or stalled consumer can never block `engine_newPayload` or OOM the node.

```bash
# 1. Enable streaming on your ethrex node
ethrex --network mainnet --stream.enabled
```

```python
# 2. Consume live canonical blocks, state diffs & reorgs in ~10 lines of stdlib Python
import json, socket

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect("/path/to/datadir/ethrex-stream.sock")
sock.sendall((json.dumps({
    "includeReceipts": True, "includeLogs": True, "includeStateDiffs": True
}) + "\n").encode())

for line in sock.makefile("r"):
    event = json.loads(line)
    if event["type"] == "chain_committed":
        print(f"Block #{event['block']['number']} ({len(event.get('stateDiffs') or [])} touched accounts)")
    elif event["type"] == "chain_reorged":
        print(f"Reorg: reverted {len(event['reverted'])} -> applied {len(event['applied'])}")
```

---

## 5. Ethrex Fork

**`ethrex fork`** is a drop-in local Ethereum fork and testing node powered directly by **EthrexDB + LEVM** — built to replace Anvil/Hardhat without RPC rate limits:

- **Zero-copy local Mainnet fork (`~22 ms` boot):** Point `ethrex fork --datadir /path/to/ethrex` at your synced EthrexDB datadir to fork live Mainnet state via copy-on-write `StateBranch` snapshots — **zero disk copies, zero Alchemy/Infura calls, zero mutation of canonical state**.
- **Verified remote fork (`--fork-url`):** Don't have a local node? Fork any remote RPC with **cryptographic `eth_getProof` MPT verification** and local disk caching.
- **3.7×–13× faster than Anvil + `ethrex_*` superpowers:** Ships 119 Anvil/Hardhat/Ethereum RPC methods (`~10 µs` `evm_snapshot`/`evm_revert`, `10.7k tx/s`, `anvil_impersonateAccount`, `anvil_dealERC20`, `debug_trace*`, WebSocket `eth_subscribe`, Unix IPC) plus named state branches, parallel `ethrex_simulateBranches`, `ethrex_diffBranch`, and `ethrex_profileCall`.

```bash
# Fork your local synced Mainnet EthrexDB in ~22 ms (zero remote RPC calls!)
ethrex fork --datadir ~/.local/share/ethrex

# Or fork from a remote RPC with cryptographic MPT proof verification
ethrex fork --fork-url https://eth.llamarpc.com
```

---

## 6. Fast Snap Sync — and Instant Sync Next

- **Fast, low-RAM Cold Mainnet Snap Sync (Today):**
  - Syncs Mainnet from scratch in **under an hour** (`49m 48s` verified cold Mainnet baseline) while staying strictly under **4.9 GiB peak RAM**.
  - Streaming per-shard EthrexDB v6 bulk builds (`V6ShardedBulkSession`) verify shards concurrently during download, cutting final handoff from **130.4 s → 14.7–56.2 ms** (**2,300–8,870×** faster) with **~172 GiB** final disk.
- **Instant Sync (`--syncmode witness` — On the Roadmap):**
  - Instead of waiting ~40–50 minutes before validating the tip, **Instant Sync** will verify the live Mainnet head in **~15 seconds** using compact execution witnesses (supercharged by EIP-7928 Block-Level Access Lists), while Snap Sync quietly downloads and verifies the full local EthrexDB in the background — finishing with a ~50 ms atomic swap to a 100% sovereign full node.

---

## Getting Started

For installation, `ethrex.toml` configuration, `ethrex doctor` preflight checks, and running ethrex L1 or L2, see the **[Getting Started documentation](https://docs.ethrex.xyz/getting-started/index.html)** and **[Configuration Guide](./docs/l1/running/configuration.md)**.

## L1, L2 & ZK-Native Proving

ethrex supports running in two modes from the same minimalist codebase:

* **ethrex L1** — A high-performance Ethereum Mainnet execution client.
* **ethrex L2** — A multi-prover ZK-Rollup (supporting SP1, RISC Zero, ZisK, OpenVM, and TEEs), where block execution is proven and settled on L1, with based sequencing in progress.

ethrex was designed from day one for zero-knowledge proving:
- **Real-time L1 proving (`ethrex-guest v2`):** Fastest and cheapest ZisK guest program — achieves real-time proving for **~90% of Ethereum Mainnet blocks on a single RTX 5090**, and **100% on two RTX 5090s**.
- **Multi-prover support:** Integrates SP1, RISC Zero, ZisK, OpenVM, and [Aligned Layer](https://alignedlayer.com/) proof aggregation out of the box.

See the [zkVM integrations documentation](https://docs.ethrex.xyz/zkvm-integrations.html) for details.

## Philosophy & Design Principles

Many long-established clients accumulate bloat over time. Our philosophy is rooted in simplicity — minimal code, clear abstractions, and vertical integration — so we can ship both top performance and formal soundness without unnecessary complexity. Read more [on the LambdaClass blog](https://blog.lambdaclass.com/lambdas-engineering-philosophy/).

- Ensure effortless setup and execution across all target environments (`ethrex.toml`, `ethrex doctor`, pure-Rust storage).
- Be vertically integrated with minimal external dependencies.
- Keep the codebase structured so rollups, VMs, and developer tools (`ethrex fork`, `ethrex --stream.enabled`) build cleanly on top.
- Avoid unnecessary generics and premature abstractions; isolate concurrency strictly where it matters.

<img width="100%" alt="Lines of Code comparison chart for Ethereum clients" src="https://github.com/user-attachments/assets/ebf83d67-7150-44ba-a8d8-f0e657d4a19d" />

_(Data from main branch of each project at 2025/10/08)_

## 🗺️ Roadmap & Documentation

- **[Roadmap](./ROADMAP.md)** — Full L1, L2, EthrexDB, EIP-7928 BAL, and Instant Sync roadmap.
- **[Soundness Roadmap](./soundness/ROADMAP.md)** — Formal verification, VOPR, and differential testing gates.
- **[Documentation](https://docs.ethrex.xyz/)** — Hosted [L1](https://docs.ethrex.xyz/l1/index.html), [L2](https://docs.ethrex.xyz/l2/index.html), and [Live Mainnet Metrics](https://docs.ethrex.xyz/live_metrics.html) docs (source in [`docs/`](./docs/)).

## 📚 References and Acknowledgements

The following links, repos, companies, and projects have been important in the development of this repo, we have learned a lot from them and want to thank and acknowledge them.

- [Ethereum](https://ethereum.org/en/)
- [Starkware](https://starkware.co/)
- [Polygon](https://polygon.technology/)
- [Optimism](https://www.optimism.io/)
- [Arbitrum](https://arbitrum.io/)
- [ZKsync](https://zksync.io/)
- [Geth](https://github.com/ethereum/go-ethereum)
- [Taiko](https://taiko.xyz/)
- [RISC Zero](https://risczero.com/)
- [SP1](https://github.com/succinctlabs/sp1)
- [Nethermind](https://www.nethermind.io/)
- [Gattaca](https://www.gattaca.com)
- [Spire](https://www.spire.dev/)
- [Commonware](https://commonware.xyz/)
- [Gravity](https://docs.gravity.xyz/research/litepaper)

If we forgot to include anyone, please file an issue so we can add you.

## Security

We take security seriously. If you discover a vulnerability in this project, please report it responsibly:

- Report directly via the **[GitHub "Report a Vulnerability" feature](../../security/advisories/new)**, or
- Email **[security@lambdaclass.com](mailto:security@lambdaclass.com)**.

See our [Security Policy](./.github/SECURITY.md) for details.

## Contributing

We welcome contributions! Check out [CONTRIBUTING.md](CONTRIBUTING.md) for setup instructions and PR guidelines.
