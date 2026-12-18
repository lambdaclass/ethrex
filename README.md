<p align="center">
  <img src="assets/ethrex_banner.jpeg" alt="ethrex banner">
</p>

# ethrex

A minimalist, fast, formally verified, and ZK-native Ethereum client written in Rust.

[![Telegram Chat][tg-badge]][tg-url]
[![Live Mainnet Metrics](https://img.shields.io/badge/mainnet-live%20metrics-2ea44f)](https://docs.ethrex.xyz/live_metrics.html)
[![EthrexDB Benchmarks](https://img.shields.io/badge/ethrexdb-benchmarks-0969da)](https://lambdaclass.github.io/ethrexdb/)
[![license](https://img.shields.io/github/license/lambdaclass/ethrex)](/LICENSE)

[tg-badge]: https://img.shields.io/endpoint?url=https%3A%2F%2Ftg.sumanjay.workers.dev%2Fethrex_client%2F&logo=telegram&label=chat&color=neon
[tg-url]: https://t.me/ethrex_client

[Fast Client](#1-fast-execution--rpc) · [Soundness](#2-soundness--formal-verification) · [EthrexDB](#3-ethrexdb--a-database-built-for-ethereum) · [Ethrex Streams](#4-ethrex-streams) · [Ethrex Fork](#5-ethrex-fork) · [Fast & Instant Sync](#6-fast-snap-sync--instant-sync-next) · [L1, L2 & ZK](#l1-l2--zk-native-proving) · [Getting Started](#getting-started)

---

## What makes ethrex different?

Most Ethereum clients trade away simplicity, disk space, or developer ergonomics as they grow. **ethrex** is built from scratch in Rust around six core strengths:

1. **Built for speed** — Top-tier Mainnet block validation on modest hardware, **100% of MPBC blocks** (~17–19% of Ethereum Mainnet), and **500K+ req/s** JSON-RPC.
2. **Engineered for soundness** — Verified with Lean 4 proofs, TLA+ model checking, deterministic crash simulation, differential fuzzing against `revm`, and real `SIGKILL` crash tests.
3. **Powered by [EthrexDB](https://github.com/lambdaclass/ethrexdb)** — An Ethereum-native Rust database using **68% less disk** than RocksDB (~172 GiB full Mainnet node), **4–8 GiB RAM**, and **12×–15× faster cold disk batches** than RocksDB and MDBX.
4. **Ethrex Streams** — Stream live blocks, receipts, logs, exact state diffs, and reorgs over a local Unix socket in any language — no Rust recompilation required.
5. **Ethrex Fork** — A drop-in local fork & Anvil replacement: fork your synced Mainnet node in **~22 ms** with zero remote RPC calls, **3.7×–13× faster than Anvil**.
6. **Sub-hour Snap Sync — and Instant Sync next** — Sync Mainnet from scratch in **under an hour** at **< 5 GiB RAM**, with **~15-second Instant Sync** coming next.

---

## 1. Fast Execution & RPC

ethrex is built to stay fast on ordinary home and cloud hardware (6–16 cores), especially when Mainnet blocks get heavy:

- **Live on Ethereum Mainnet:** Tracked continuously on [Eth PandaOps Labs](https://lab.ethpandaops.io/) and our [Live Mainnet Dashboard](https://docs.ethrex.xyz/live_metrics.html). ethrex leads on 6-core reference hardware, delivers industry-leading tail latency (P95) across the reference fleet, and runs 20–40%+ faster than Reth, Erigon, Besu, and Geth.
- **Battle-tested in block production:** ethrex validates **100% of [MPBC](https://docs.blockspace.forum/mpbc/live-metrics#overview) blocks** included on Ethereum Mainnet — roughly **17–19% of all Ethereum blocks**.
- **High-throughput JSON-RPC:** Benchmarked against a full Mainnet EthrexDB node on a single 16-core machine:
  - **520K+ req/s** on `eth_blockNumber` / `eth_chainId`
  - **490K–500K req/s** on `eth_getBalance`, `eth_getStorageAt`, and `eth_getTransactionCount`
  - **320K+ req/s** on real Mainnet `eth_call` (ERC-20 & Uniswap views)
  - **300K+ req/s** on `eth_getCode` and **440K+ req/s** on `eth_getTransactionReceipt`

---

## 2. Soundness & Formal Verification

Fast execution is worthless if a client accepts an invalid block or corrupts its database when power goes out. Every change in ethrex is checked by a layered soundness pipeline ([`soundness/README.md`](./soundness/README.md) · [`soundness/ROADMAP.md`](./soundness/ROADMAP.md)):

- **Mathematical proofs & model checking:** **Lean 4** proofs and **TLA+ models** (tens of millions of states checked) verify checkpoint atomicity, reorg ordering, and state-transition rules.
- **Deterministic simulation testing:** Inspired by TigerBeetle's VOPR, we inject simulated disk errors, torn writes, reorgs, and crashes across hundreds of seeded runs so rare failure modes are caught and replayed deterministically.
- **Cross-client differential testing:** Real and adversarial multi-transaction blocks are executed and compared bit-for-bit against `revm`, official Ethereum Foundation spec tests, `goevmlab`, and Hive.
- **Real `SIGKILL` crash & Snap Sync checks:** Automated tests kill live nodes with `SIGKILL` mid-commit to verify clean recovery, and verify that Snap-synced nodes match full-synced state bit-for-bit.
- **Planted-bug tests & `unsafe` guards:** CI intentionally injects real bugs to prove our test suite catches **100%** of them, and locks the repository's `unsafe` count so unreviewed unsafe code cannot slip in.

---

## 3. EthrexDB — A Database Built for Ethereum

Generic databases like RocksDB and MDBX don't understand Ethereum accounts, storage slots, or Merkle tries — so clients end up duplicating keys, storing separate flat and trie tables, and burning hundreds of gigabytes of disk.

We built **[EthrexDB](https://github.com/lambdaclass/ethrexdb)** in pure Rust specifically for Ethereum:

- **68% smaller live state:** Smart 4 KiB pages share contract prefixes across slots, shrinking live Mainnet state from **470 GiB (RocksDB) down to 148 GiB** (**~172 GiB** total full node today, heading toward ~130 GiB as we remove the last RocksDB history tables).
- **Low, predictable RAM:** Runs comfortably in **4–8 GiB RAM** on a 6-core node, using exact-4 KiB slab frames to eliminate allocator memory waste (**−25%** page-cache RAM).
- **Skips unnecessary disk reads:** An in-RAM storage filter rejects missing slots at millions of ops/sec without touching disk, while a compact leaf index jumps directly to the right 4 KiB page in one read.
- **12×–15× faster cold disk batches:** In reproducible benchmarks against RocksDB, MDBX, and redb, EthrexDB hits **166,000 keys/s** on cold 64-key NVMe batches while computing full Ethereum Merkle roots.
- **Near-instant restarts:** Crash-safe hot-page hints warm the cache back up in a fraction of a second after a restart.

👉 **[EthrexDB Repository](https://github.com/lambdaclass/ethrexdb)** · **[Interactive Benchmarks (EthrexDB vs RocksDB vs MDBX vs redb)](https://lambdaclass.github.io/ethrexdb/)**

---

## 4. Ethrex Streams

If you build an indexer, MEV bot, or wallet backend, you normally face a bad choice: poll slow JSON-RPC endpoints (and fight reorg edge cases), or embed custom Rust code directly inside your node (like Reth ExEx, where a plugin bug can crash the node).

**Ethrex Streams** gives you the best of both worlds. Turn on `--stream.enabled` and ethrex opens a local Unix socket streaming every new canonical block — including **headers, receipts, logs, exact account/storage state diffs, and explicit reorg events**:

- **Write consumers in any language** (Python, Go, TypeScript, Rust) and restart them independently with zero node recompilation.
- **Built-in reorg & replay support:** Clear `chain_committed` and `chain_reorged` events, plus `from_block` replay from an in-memory buffer.
- **Zero risk to block validation:** Zero overhead when disabled, and slow or hung consumers are cleanly disconnected instead of stalling your node.

```bash
# Start ethrex with the local event stream enabled
ethrex --network mainnet --stream.enabled
```

```python
# Subscribe to live blocks, state diffs, and reorgs in 10 lines of standard Python
import json, socket

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect("/path/to/datadir/ethrex-stream.sock")
sock.sendall((json.dumps({
    "includeReceipts": True, "includeLogs": True, "includeStateDiffs": True
}) + "\n").encode())

for line in sock.makefile("r"):
    event = json.loads(line)
    if event["type"] == "chain_committed":
        print(f"Block #{event['block']['number']} — {len(event.get('stateDiffs') or [])} accounts updated")
    elif event["type"] == "chain_reorged":
        print(f"Reorg: reverted {len(event['reverted'])}, applied {len(event['applied'])}")
```

---

## 5. Ethrex Fork

**`ethrex fork`** is a fast, drop-in local Ethereum fork and testing node (replacing Anvil/Hardhat) powered directly by EthrexDB and LEVM:

- **Fork Mainnet locally in ~22 ms:** Point it at your synced EthrexDB folder to fork full Mainnet state via zero-copy snapshots — **no Alchemy/Infura rate limits, no copying 170 GiB of disk, and zero changes to your real node**.
- **Or fork from any remote RPC (`--fork-url`):** Fetches state on demand with cryptographic Merkle proof verification (`eth_getProof`) and local caching.
- **3.7×–13× faster than Anvil:** Supports 119 Anvil/Hardhat/Ethereum RPC methods (`~10 µs` snapshot/revert, impersonation, `dealERC20`, `debug_trace*`, WebSockets, Unix IPC) plus named branches and parallel branch simulation.

```bash
# Fork your local synced Mainnet node in ~22 ms
ethrex fork --datadir ~/.local/share/ethrex

# Or fork from a remote RPC with verified state proofs
ethrex fork --fork-url https://eth.llamarpc.com
```

---

## 6. Fast Snap Sync — and Instant Sync Next

- **Sub-hour Snap Sync today:** Sync Ethereum Mainnet from scratch in **under an hour** (~50 min verified cold baseline) while using **less than 5 GiB of RAM**. Shards are built and verified in parallel as they download, cutting final database handoff from over 2 minutes down to milliseconds.
- **Instant Sync coming next (`--syncmode witness`):** Boot a brand-new node onto the live Mainnet head in **~15 seconds** using execution witnesses (and EIP-7928 Block-Level Access Lists) while Snap Sync downloads and verifies the full local state quietly in the background — finishing with a seamless swap to a 100% full node.

---

## Getting Started

For installation, `ethrex.toml` configuration, `ethrex doctor` health checks, and running ethrex L1 or L2, see the **[Getting Started guide](https://docs.ethrex.xyz/getting-started/index.html)** and **[Configuration docs](./docs/l1/running/configuration.md)**.

## L1, L2 & ZK-Native Proving

ethrex runs in two modes from the same clean codebase:

* **ethrex L1** — High-performance Ethereum Mainnet execution client.
* **ethrex L2** — Multi-prover ZK-Rollup (SP1, RISC Zero, ZisK, OpenVM, and TEEs), settling proven execution directly to L1, with based sequencing in progress.

ethrex was designed from day one for zero-knowledge proving:
- **Real-time Mainnet proving:** `ethrex-guest v2` is the fastest, cheapest ZisK guest program — proving **~90% of Mainnet blocks in real time on a single RTX 5090**, and **100% on two RTX 5090s**.
- **Multi-prover out of the box:** Integrates SP1, RISC Zero, ZisK, OpenVM, and [Aligned Layer](https://alignedlayer.com/) proof aggregation.

See the [zkVM integrations documentation](https://docs.ethrex.xyz/zkvm-integrations.html) for details.

## Philosophy & Design Principles

Long-established clients accumulate complexity over time. Our philosophy is rooted in simplicity — minimal code, clear abstractions, and vertical integration — so we can ship top performance and formal soundness without bloat. Read more [on the LambdaClass blog](https://blog.lambdaclass.com/lambdas-engineering-philosophy/).

- Effortless setup and clean configuration (`ethrex.toml`, `ethrex doctor`, pure-Rust storage).
- Vertically integrated with minimal external dependencies.
- Structured so rollups, VMs, and developer tools (`ethrex fork`, `ethrex --stream.enabled`) build cleanly on top.
- Simple types, readable code, and concurrency only where it genuinely matters.

<img width="100%" alt="Lines of Code comparison chart for Ethereum clients" src="https://github.com/user-attachments/assets/ebf83d67-7150-44ba-a8d8-f0e657d4a19d" />

_(Data from main branch of each project at 2025/10/08)_

## 🗺️ Roadmap & Documentation

- **[Roadmap](./ROADMAP.md)** — Full L1, L2, EthrexDB, EIP-7928 BAL, and Instant Sync plans.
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
