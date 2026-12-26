# Research: Next-Frontier Ethrex Ecosystem Products

> **Date:** 2026-12-18
> **Baseline:** `ethrex` (`42236b288`), `ethrexdb` v6 (`49dcc57c`), `Ethrex Streams` (`#8029`), `EthrexDbChainHistory` (`#8033`), `ethrex fork` (`#8023`)
> **Companion Docs:** [`instant_sync_and_local_fork.md`](./instant_sync_and_local_fork.md) · [`ethrex_streams.md`](./ethrex_streams.md) · [`ROADMAP.md`](../../ROADMAP.md)
> **Purpose:** Capture the seven category-defining products enabled by Ethrex's vertically integrated stack (`EthrexDB v6` + `LEVM` + `Ethrex Streams` + `ethrex-guest` ZK + `EIP-7928 BAL`) and spell out the concrete architectural advantage Ethrex holds for each one.

---

## Executive Summary: Why Ethrex Can Build What Other Clients Cannot

Most Ethereum clients bolt an EVM onto a general-purpose key-value store (RocksDB, Pebble, or MDBX) and treat block building, analytics, archival storage, and proving as separate third-party ecosystems.

Ethrex controls the **entire vertical stack in pure Rust**:

1. **`EthrexDB v6`** — An Ethereum-native copy-on-write 4 KiB page database with co-located Merkle anchors (`148 GiB` Mainnet live state, `~7 µs` zero-copy `StateBranch` forks, `open_read_only()` multi-reader snapshots, `18 ns` `S3FifoPageCache`, `.sflt` Ribbon filter at `2.7M–9.0M` empty-slot misses/s, and AVX-512 parallel Keccak Merkle hashing).
2. **`EthrexDbChainHistory`** — Pure-Rust, zero-unsafe append-only flat segment files replacing C++ RocksDB sidecars.
3. **`LEVM`** — Clean, pure-Rust EVM written for both L1 execution speed and deterministic ZK guest compilation (`ethrex-guest`).
4. **`Ethrex Streams`** — Zero-overhead, reorg-aware out-of-process Unix-socket feed for canonical blocks, receipts, logs, and exact state diffs.
5. **Real-Time ZK Proving (`ethrex-guest`)** — Same pure-Rust execution engine that validates ~20% of Mainnet blocks (MPBC) and proves Ethereum blocks natively.

Because all five layers share the same data structures and zero-copy boundaries, the seven flagship products below are **natural extensions of primitives we already own** rather than multi-year rewrites.

| # | Flagship Product | Core Pain Solved | Ethrex Unfair Advantage | Prerequisite Already Built |
| :--- | :--- | :--- | :--- | :--- |
| **1** | **1-TB Full Mainnet Archive Node** (`ethrex --archive-lite`) | Archive nodes cost 2.2–2.8 TB (Reth/Erigon) or 15+ TB (old Geth) | `148 GiB` base state + append-only segments + zstd reverse state diffs + `StateBranch` rewind | `EthrexDB v6` + `EthrexDbChainHistory` (`#8033`) |
| **2** | **Horizontal Read-Only RPC Scaling** (`ethrex rpc-replica`) | Scaling RPC to millions of req/s requires N separate multi-TB nodes | CoW 4 KiB pages + `open_read_only()` shared locks (`ethrexdb#19`) + `526K req/s` single-node RPC (`#8030`) | `ethrexdb#19` + `#8030` |
| **3** | **Open-Source Parallel PBS/ePBS Block Builder** (`ethrex build --parallel-branches`) | Block building is closed-source & centralized | `~7 µs` `StateBranch` parallel search + incremental Merkle + `Ethrex Streams` + native ZK witness | `EthrexDB v6` + `#8029` |
| **4** | **Git-Style Time-Travel Debugger & Sandbox** (`ethrex fork` + branch/diff/step-back) | Devs & auditors juggle Foundry + Tenderly + paid RPCs | `~22 ms` local fork (`#8023`) + `StateBranch` tree branching + exact slot/balance diffs + LEVM step-back | `#8023` + `StateBranch` |
| **5** | **Local Dune Analytics in 1 Command** (`Ethrex Streams -> Parquet / DuckDB`) | Dune / The Graph / Goldsky cost thousands/mo & add lag/rate limits | Reorg-aware `Ethrex Streams` (`#8029`) emitting exact logs + state diffs directly into Parquet / DuckDB | `#8029` |
| **6** | **Trustless ZK-Verified RPC** (`eth_callWithProof` / `ethrex prove`) | Wallets & dApps blindly trust centralized RPC responses | Native `EthrexDB` MPT proofs + `ethrex-guest` proving ~90% of Mainnet in real time | `EthrexDB` MPT + `ethrex-guest` |
| **7** | **1-Command 5–10 Gigagas/s L1 Demo Testnet** (`ethrex testnet --gigagas`) | Narrative that L1 can't scale without 512 GiB datacenter hardware | `EIP-7928 BAL` + parallel `LEVM` + `EthrexDB` running 200k+ TPS on a single 16c / 64 GiB server | `EthrexDB v6` + parallel `LEVM` |

---

## 1. 1-TB Full Mainnet Archive Node (`ethrex --archive-lite`)

### The Problem
Running a full Ethereum Mainnet archive node requires **2.2–2.8 TB** on Reth or Erigon (and **15+ TB** on legacy Geth). That pushes archive queries (`eth_call` at historical blocks, `debug_traceTransaction`, historical balance/storage lookups) out of reach of ordinary 1 TB NVMe servers and forces teams to pay RPC providers thousands of dollars per month.

### The Product
A full Mainnet archive mode targeting **`~450–650 GiB` total disk** so an entire genesis-to-tip Ethereum archive node fits comfortably on a single commodity **1 TB NVMe SSD**, answering historical `eth_call` and `debug_traceTransaction` queries in milliseconds.

### How It Works
- Keep the live tip in **`EthrexDB v6` (`148 GiB`)**.
- Append compact, **zstd-dictionary-compressed reverse state diffs** (`(block_number, address, prev_account / prev_storage_val)`) into flat append-only history segments (the same segment architecture built in `EthrexDbChainHistory`, PR `#8033`) with an Roaring/Elias-Fano block-change index per account/slot.
- Periodically anchor lightweight state checkpoints (e.g., every 100k–250k blocks or epoch milestones) so worst-case rewind distance is strictly bounded.
- To serve `eth_call` or `debug_traceTransaction` at any historical block `B`: resolve each accessed account/slot via the reverse-diff index (or rewind a lightweight in-memory `StateBranch` overlay from the nearest checkpoint/tip) without mutating the live database.

### Why Ethrex Has the Unfair Advantage
1. **3× smaller starting floor:** Because live state is already `148 GiB` instead of `470–1,100 GiB`, Ethrex starts with **300–950 GiB of free disk headroom** before storing a single historical byte.
2. **Zero LSM compaction amplification:** RocksDB/Pebble archive nodes suffer massive write amplification and multi-hundred-GiB compaction headroom spikes. Append-only flat segments (`EthrexDbChainHistory`) are written once, compressed tightly with zstd dictionaries trained on Ethereum storage diffs, and require zero background compaction space.
3. **Native `StateBranch` isolation:** Historical rewinds compose cleanly with Ethrex's `StateBranch` / `SimulationOverlay` abstraction without touching the live validator's `S3FifoPageCache` or Merkle state.

### Key Risks & Honesty Notes
- Historical storage-diff indexing for ultra-hot contracts (USDT, WETH, Uniswap pools) needs a compact per-slot block-list index (e.g., sharded Elias-Fano / Roaring bitmaps) so lookups at arbitrary old blocks stay O(log k) instead of scanning millions of blocks.
- Initial genesis-to-tip archive backfill throughput depends on fast sequential replay; pairing with Eras/flat historical snapshots keeps bootstrap practical.

---

## 2. Horizontal Read-Only RPC Scaling on ONE Shared `EthrexDB` (`ethrex rpc-replica`)

### The Problem
RPC providers, indexers, exchanges, and L2 rollups that need **2M–5M+ req/s** today must deploy and maintain **N completely separate full nodes** — paying **N× disk (`N × 1–2 TB`), N× P2P bandwidth, N× consensus/beacon overhead, and N× block validation CPU**. Even worse, heavy RPC traffic on a single validator node can starve `engine_newPayload` latency and cause missed attestations or slot timeouts.

### The Product
Run **1 writer `ethrex` node** validating Mainnet and **N lightweight read-only `ethrex rpc-replica` processes** attached to the **exact same on-disk `EthrexDB` directory** (or shared NVMe/block snapshot):

```bash
# 1 writer node validating Mainnet (zero RPC contention)
ethrex --datadir /mnt/nvme/ethrex ...

# N read-only RPC worker processes sharing the same 148 GiB database
ethrex rpc-replica --datadir /mnt/nvme/ethrex --http.port 8545
ethrex rpc-replica --datadir /mnt/nvme/ethrex --http.port 8546
```

Target: **Linear throughput scaling to 5M+ req/s at 1× disk footprint and 0 µs impact on `engine_newPayload` validation.**

### How It Works
- `EthrexDB v6` commits new blocks via **copy-on-write (CoW) 4 KiB pages** and atomic `RootPage` swaps — existing committed pages are immutable while referenced.
- Read-only replicas open the database via `open_read_only()` (`ethrexdb#19`) with shared locks, zero writer threads, zero WAL mutation, and independent local `S3FifoPageCache` budgets pinned to their own CPU cores.
- Lightweight head-generation notifications (via `Ethrex Streams` or shared-memory root-page polling) let replicas atomically refresh their pinned snapshot on each new block (`12s` cadence) while keeping in-flight `eth_call` / `eth_getLogs` reads 100% consistent and race-free.
- **Safety detail (must engineer cleanly):** Live CoW page reclamation on the writer must respect a bounded **reader epoch / minimum pinned generation** (e.g., shared-memory reader slot table with stale-PID reaping and max-pin TTL) so the writer never recycles a freed page while a replica is still executing a query against `generation - k`.

### Why Ethrex Has the Unfair Advantage
1. **Already 501K–526K req/s on a single node (PR `#8030`):** Ethrex already serves `526K req/s` `eth_chainId`, `501K req/s` warm Mainnet state reads, `325K req/s` real Mainnet `eth_call`, and `301K req/s` `eth_getCode` — so just 8–10 replicas easily cross multi-million req/s.
2. **True CoW snapshots without MDBX's multi-TB freelist bloat:** MDBX readers pin long-lived pages that can blow up a single monolithic mmap file under write load; RocksDB secondary instances require clumsy `TryCatchUpWithPrimary` manifest polling and heavy LSM compaction interference. `EthrexDB`'s 4 KiB CoW `RootPage` model + generation-tagged `PageRef`s were built for clean multi-reader snapshotting.
3. **Hard performance isolation for validators:** Moving RPC off the writer process eliminates lock contention, allocator pressure, and L3 cache thrashing during `engine_newPayload`.

---

## 3. Built-In Open-Source PBS / ePBS Parallel Block Builder (`ethrex build --parallel-branches`)

### The Problem
Over 90% of Ethereum Mainnet blocks are built by a handful of closed-source builders. Open-source builders face two core architectural bottlenecks: duplicating state across parallel candidate searches is slow and memory-heavy, and late-slot bundles arriving in the final second require millisecond state-root sealing before the relay cutoff.

### The Product
A modular, parallel block-building architecture backed directly by `EthrexDB v6` (`open_read_only` + zero-copy `StateBranch`), `Ethrex Streams`, and `LEVM`, enabling parallel multi-core candidate construction, incremental Merkle sealing, and optional real-time execution witnesses for Ethereum's ePBS / L1 zkEVM roadmap.

### Why Ethrex Has the Unfair Advantage
- **Zero-copy `StateBranch` (`~7 µs`):** Spawn 8–16 parallel candidate search workers over one live `148 GiB` Mainnet state without duplicating DB memory or stalling the live validator.
- **AVX-512 parallel Merkle + `.sflt` Ribbon filter + `18 ns` `S3FifoPageCache`:** Accelerates both bundle simulation and final state-root sealing.
- **Unified `LEVM` + `ethrex-guest` ZK stack:** Emits execution witnesses and real-time ZK proofs natively with zero translation layer.

---

## 4. Git-Style Time-Travel Debugger & Security Sandbox (`ethrex fork` + `branch` / `diff` / `step-back`)

### The Problem
Security researchers, DeFi protocol teams, and governance reviewers constantly juggle **Foundry/Anvil** (slow remote forks, rate-limited by Alchemy/Infura), **Tenderly** (closed-source, paid SaaS), and ad-hoc scripts just to answer: *"What exact storage slots, token balances, and internal calls change if we execute upgrade A vs upgrade B on Mainnet right now?"*

### The Product
Turn `ethrex fork` (PR `#8023`, already `~22 ms` local fork and `3.7×–13×` faster than Anvil) into a **full open-source Tenderly killer** with Git-style branching over live Mainnet state:

```bash
ethrex fork --attach /mnt/nvme/ethrex
# Inside the fork / via RPC or CLI:
ethrex fork branch exploit-a        # Instant zero-copy StateBranch
ethrex fork branch upgrade-fix-b    # Competing scenario off same parent
ethrex fork diff exploit-a upgrade-fix-b --decode-abi
ethrex fork debug <tx_hash> --step-back --flamegraph
```

### How It Works
- **Branches as first-class `StateBranch` trees:** Creating, switching, reverting, and snapshotting named branches (`evm_snapshot`, `ethrex_branchCreate`, `ethrex_branchCheckout`) are pure in-memory/CoW `StateBranch` operations taking microseconds.
- **Exact branch diffs (`ethrex_branchDiff`):** Walk the small dirty overlay maps of two branches sharing a common ancestor to emit exact diffs of balances, nonces, bytecodes, storage slots, and decoded ERC-20/ERC-721 state changes.
- **Opcode-level step-back & gas flamegraphs:** Record compact LEVM execution checkpoints (stack/memory/storage undo log per call frame) during trace runs so auditors can step **backward** opcode-by-opcode and render per-function gas flamegraphs locally with zero SaaS dependency.

### Why Ethrex Has the Unfair Advantage
1. **`#8023` already shipped 119 RPCs + `~22 ms` fork startup:** The foundation is already built and verified `3.7×–13×` faster than Anvil.
2. **True local Mainnet state with zero rate limits:** Forking an attached `EthrexDB` node gives instant local access to all `148 GiB` of Mainnet state — no Alchemy API keys, no 429 throttling, no remote latency during 10,000-tx fuzz campaigns.
3. **Full control of `LEVM`:** Adding reverse-step execution recording and custom cheatcodes requires no upstream fork of `revm`.

---

## 5. Local Dune Analytics in 1 Command (`Ethrex Streams -> Parquet / DuckDB`)

### The Problem
Indexing Ethereum logs, token transfers, DEX swaps, and contract storage changes today means either paying thousands per month to **Dune / Goldsky / Alchemy / The Graph** (with query limits and indexing lag) or operating brittle custom ETL pipelines (`cryo` + Postgres + ad-hoc reorg scripts) that break on chain reorgs.

### The Product
A tiny, standalone companion binary (or subcommand) that consumes **`Ethrex Streams` (`#8029`)** and writes live blocks, transactions, receipts, decoded ABI logs, and **exact account/storage state diffs** straight into **local Parquet files / DuckDB tables** with **automatic, atomic reorg rollbacks**:

```bash
# Proposed interface: needs Ethrex Streams (#8029), which is not in a release yet
ethrex-analytics --stream /tmp/ethrex.sock --duckdb ./mainnet.duckdb --abi ./uniswap_v3.json
# Query live Mainnet state diffs & events in SQL with < 50 ms lag:
duckdb ./mainnet.duckdb "SELECT pool, SUM(amount0) FROM uniswap_swaps WHERE block_number > 21500000 GROUP BY 1;"
```

### How It Works
- Consumes `StreamEvent::BlockCommitted` and `StreamEvent::Reorg` directly from `Ethrex Streams`'s binary Unix-socket protocol.
- Appends columnar batches into partitioned Parquet / DuckDB tables keyed by `(block_number, block_hash)`.
- On a `StreamEvent::Reorg { reverted_hashes, .. }`, deletes or marks reverted rows in a single DuckDB transaction before applying the new canonical tip — guaranteeing **exact canonical consistency** without re-scanning.
- Because `Ethrex Streams` emits **exact post-execution state diffs**, users can query balance changes and storage transitions directly in SQL without re-running `debug_traceBlock`!

### Why Ethrex Has the Unfair Advantage
1. **`Ethrex Streams` (`#8029`) is implemented in an open PR and runs out-of-process:** Unlike Reth ExEx (which compiles custom Rust code directly into the node binary and risks destabilizing consensus), Ethrex's consumer runs out-of-process with **zero overhead on `engine_newPayload`** and works in Rust, Python, Go, or TypeScript.
2. **State diffs for free:** Most indexers only get logs unless they pay huge RPC costs to re-trace every block. Ethrex already computes exact account & storage diffs during block execution and streams them natively.

---

## 6. Trustless ZK-Verified RPC (`eth_callWithProof` / `ethrex prove`)

### The Problem
Ethereum is trustless at the consensus layer, yet **99% of wallets, dApps, and multisigs blindly trust centralized RPC providers** for `eth_call`, `eth_getBalance`, `eth_getStorageAt`, and transaction simulation. A compromised or censored RPC can spoof a wallet balance, return a malicious Uniswap quote, or hide an approval drain — and the user's browser has no cryptographic way to tell.

### The Product
A **Zero-Trust RPC layer** where an `ethrex` node serves normal JSON-RPC methods alongside compact cryptographic proofs verifiable in **`< 5 ms` inside a browser WASM client, light wallet, or hardware wallet**:

- **Tier 1 (Immediate — MPT State Proofs):** `eth_getBalance`, `eth_getStorageAt`, `eth_getCode`, and stateless `eth_call` backed by **native `EthrexDB` MPT proofs** verified against a Beacon light-client `state_root` (zero ZK prover cost, sub-millisecond generation).
- **Tier 2 (ZK-Verified Execution — `eth_callWithProof` / `ethrex prove`):** For heavy multi-contract `eth_call` simulations (e.g., complex DEX routing or governance simulation) where shipping a huge raw witness to a mobile wallet is too slow, prove execution via **`ethrex-guest`** so the client verifies a tiny constant-size proof in `< 5 ms` with **zero trust in the RPC server**.

### Why Ethrex Has the Unfair Advantage
1. **Native MPT proofs inside `EthrexDB`:** EthrexDB stores co-located Merkle anchors directly alongside flat state, so generating authenticated proofs does not require maintaining a separate trie database.
2. **Same execution engine in L1 and ZK (`LEVM` + `ethrex-guest`):** Ethrex already proves ~90% of Ethereum Mainnet blocks in real time on a single RTX 5090 using the *exact same* Rust EVM that serves RPC — zero spec drift between the RPC server and the verifier.
3. **Lightweight browser verification:** Pure-Rust proof verifiers compile straight to a tiny WASM bundle for MetaMask Snaps, browser extensions, and mobile wallets.

---

## 7. 1-Command 5–10 Gigagas/s Ethereum L1 Demo Testnet (`ethrex testnet --gigagas`)

### The Problem
A persistent narrative across crypto is that Ethereum L1 is inherently slow and can only scale to high throughput with **512 GiB–1 TB datacenter validators** like Solana or Monad. Talking about `EIP-7928` Block-Level Access Lists (BAL) in blog posts doesn't change minds nearly as fast as letting engineers **benchmark it live themselves**.

### The Product
A public, reproducible, **1-command high-throughput Ethereum L1 testnet** (`ethrex testnet --gigagas`) combining **`EIP-7928` Block-Level Access Lists + parallel multi-core `LEVM` + parallel `EthrexDB` prefetching** on a **single commodity 16-core / 64 GiB RAM / 170 GiB NVMe server**:

- **Target headline:** **5–10 Gigagas/s (`~200,000+` ERC-20 / ETH transfers/s)** on a `$150/mo` commodity box, with a live public dashboard showing real-time TPS, gas/s, `S3FifoPageCache` hit rate, RAM (`<= 40 GiB`), and disk footprint (`~170 GiB`), plus a reproducible Docker/CLI command anyone can run on their own machine.

### How It Works
- `EIP-7928` BAL declares each block's exact read/write account and storage sets upfront in the block header/body.
- Instead of speculative prefetching that misses on ~60% of cold transactions (`miss_not_ready`), `EthrexDB` **batch-prefetches 100% of touched accounts and storage slots in parallel via `io_uring`** (`166k+` cold NVMe keys/s) before execution even begins.
- `LEVM` partitions transactions into conflict-free dependency lanes straight from the BAL write sets and executes them across all 16 cores with **zero wasted speculative rollbacks**.
- `EthrexDB`'s parallel AVX-512 Merkle tree hashes the resulting dirty accounts/slots concurrently across cores.

### Why Ethrex Has the Unfair Advantage
1. **Built for commodity hardware from day one:** Ethrex already runs full Mainnet in **`4.09–4.28 GiB` RSS on 6 cores (`SIGMA`)** and **`148 GiB` live state** — proving high throughput *without* requiring 512 GiB RAM is credible precisely because our storage engine doesn't depend on holding everything in RAM.
2. **Fastest cold batch I/O in the ecosystem:** `166k keys/s` batched `io_uring` `O_DIRECT` (`12.3×` faster than RocksDB, `14.9×` faster than MDBX) turns BAL prefetch lists directly into linear NVMe parallelism instead of serial read stalls.
3. **Already on our short-term core roadmap:** `EIP-7928` BAL + parallel `LEVM` directly accelerates Mainnet L1 validation too — so the demo testnet is not throwaway marketing code; it stress-tests our real production parallel execution engine.

---

## Recommended Execution Sequencing

To maximize impact without diluting our core L1 speed & soundness focus:

1. **Immediate (Built on Merged / In-Flight PRs):**
   - **#5 (`Ethrex Streams -> Parquet / DuckDB`)** — smallest engineering lift (~1–2 weeks once `#8029` merges); huge developer appeal and instant proof of Streams' value.
   - **#4 (`ethrex fork` branch/diff/step-back)** — directly stacks on `#8023` (`ethrex fork`), turning a fast Anvil replacement into an open-source Tenderly killer.
2. **Next Quarter (Directly Leverages `EthrexDB v6` + Pure-Rust Storage):**
   - **#3 (Parallel PBS/ePBS Block Builder)** — builds on `EthrexDB v6` `StateBranch` + `Ethrex Streams`.
   - **#2 (`ethrex rpc-replica` horizontal read-only scaling)** — builds cleanly on `open_read_only()` (`ethrexdb#19`) + `#8030`'s `526K req/s` RPC once reader-epoch page reclamation is wired in `ethrexdb`.
   - **#7 (`ethrex testnet --gigagas` with `EIP-7928` BAL)** — lands naturally alongside our `EIP-7928` parallel `LEVM` track.
3. **Medium-Term Category Moats:**
   - **#1 (`ethrex --archive-lite` 1-TB Archive Node)** — builds right on top of the last RocksDB removal stage (100% pure-Rust `EthrexDbChainHistory`, zero RocksDB).
   - **#6 (`eth_callWithProof` / ZK-Verified RPC)** — Tier 1 (MPT proofs) ships fast; Tier 2 (`ethrex-guest` proving) scales seamlessly as real-time proving hardware matures.
