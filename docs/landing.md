# ethrex

**ethrex** is a minimalist, high-performance, ZK-native Ethereum execution client written in Rust, backed by formal storage & consensus-boundary verification. Designed from the ground up for predictable tail latency, tiny disk & memory footprint, and real-time zero-knowledge proving, ethrex powers production Mainnet block validation, L1 full nodes, and L2 rollups from a single clean codebase.

> [!TIP]
> See real-time Mainnet `engine_newPayload` latency from Eth PandaOps Labs, MPBC builder telemetry, footprint charts, and formal-verification milestones on **[Live Mainnet Metrics & Benchmarks](./live_metrics.md)**.

---

## Production Mainnet Impact — MPBC Block Validation

ethrex validates **100% of MPBC blocks** included in Ethereum Mainnet (**~19.3%** of Mainnet blocks over 24h / **~17.0%** over 30d), serving latency-critical block-building pipelines where millisecond tail latency and zero GC pauses directly decide slot inclusion.

```mermaid
flowchart LR
    B["Builders & Orderflow"] --> V["MPBC Validation (100% ethrex)"]
    V --> R["Relays & Ethereum Mainnet (~19.3% 24h / ~17.0% 30d)"]
    V -. "Optional Stateless Witness" .-> Z["ethrex-guest v2 (Real-Time ZK Proving)"]
```

- [MPBC Live Metrics](https://docs.blockspace.forum/mpbc/live-metrics#overview) — Live Mainnet block share & inclusion telemetry
- [MPBC Operator Requirements](https://docs.blockspace.forum/mpbc/mpbc-upgrade/#operator-requirements) — Production builder & operator specifications

---

## Performance, Footprint & Soundness at a Glance

| Dimension | ethrex Today | Notes |
| --- | --- | --- |
| **Live Mainnet Execution Speed** | **#1 on `SIGMA`** (6c / 32 GiB), **top-tier / tied #1 p50 on `UTILITY`** (16c / 64 GiB) | `~2.8–3.1 Gigagas/s` pre-BAL today (targeting `5–10+ Gigagas/s` with EIP-7928 BAL). [See live telemetry](./live_metrics.md). |
| **Mainnet Disk & RAM (`EthrexDB v6`)** | **`171 GiB` full Mainnet disk** (`6–8×` smaller), **`4–8 GiB` steady RAM** | Pure-Rust `io_uring` storage engine with zero GC pauses and 1-hop `.lidx` / L3-hot `.sflt` accelerators. |
| **Cold Mainnet Snap Sync** | **`49m 48s`** (`47m 25s` activated) at **`4.08 GiB` peak RAM** | Verified end-to-end Mainnet cold sync with bounded memory footprint. |
| **Real-Time ZK Proving (`ethrex-guest v2`)** | **~90% of Mainnet blocks on 1× RTX 5090**, **100% on 2× RTX 5090s** | Fastest & cheapest ZisK Ethereum guest program; supports multi-prover L1/L2 execution. |
| **Fast RPC & Typed Config** | Ground-up RPC rework + fail-closed `ethrex.toml` (`--config`) | Parallel response builders, bounded query budgets, and strict TOML validation (`v33`→`v34` rollout). |
| **Formal Verification & Soundness** | **Lean 4 + TLA+ (`52.2M` states) + VOPR + 6-way `revm` diff** | Machine-checked CoW crash-recovery proofs, 5-phase auto-shrinking VOPR corpus, real OS `SIGKILL` recovery, and 6-peer Snap Sync metamorphic equivalence. |

---

## zkVM Integrations

ethrex integrates natively with multiple zero-knowledge virtual machines and TEEs, giving operators and rollups multi-prover redundancy from the same execution engine:

| zkVM | Organization | L1 Proving | L2 Prover | Status |
| --- | --- | --- | --- | --- |
| **ZisK (`ethrex-guest v2`)** | Polygon | ✓ | Planned | **Real-Time Mainnet L1** (~90% on 1× RTX 5090, 100% on 2× RTX 5090s) |
| **SP1** | Succinct | ✓ | ✓ | Production |
| **RISC Zero** | RISC Zero | ✓ | ✓ | Production |
| **OpenVM** | Axiom | ✓ | Planned | Active L1 |
| **TEE (TDX)** | Intel | — | ✓ | Production |

> [!TIP]
> For L2 deployments, you can run multiple provers simultaneously for redundancy. See [multi-prover deployment](./l2/deployment/prover/multi-prover.md).

---

## Quick Start

**Run an L1 Mainnet node (CLI):**

```bash
# Install ethrex
cargo install ethrex

# Sync Ethereum Mainnet (snap sync by default)
ethrex --network mainnet
```

**Run with a typed, fail-closed `ethrex.toml` (`--config`):**

```bash
# Start with validated TOML configuration (see docs/l1/running/configuration.md)
ethrex --config /etc/ethrex/ethrex.toml
```

See [Connecting to a Consensus Client](./l1/running/consensus_client.md) (required to sync Mainnet via Engine API), [Node Configuration](./l1/running/configuration.md) for the full `ethrex.toml` schema and precedence rules, or [Deploy an L2](./l2/deployment/overview.md) to launch an ethrex rollup.

---

## Architecture Highlights

- **Minimalist, auditable Rust** — Clean modular architecture across L1 execution, networking, storage, and L2 rollups.
- **`EthrexDB v6` live state engine** — Inline-Merkle CoW page store over `io_uring`, `CodeSlab` bytecode storage, `.lidx` 1-hop leaf directory, and `.sflt` storage slot filters.
- **Modular VM (`LEVM`)** — Fast synchronous EVM with compiled basic-block IR, Block-STM parallel execution, and zkVM-friendly precompile patches.
- **Stateless execution (`ethrex-guest v2`)** — Compact `ExecutionWitness` verification designed from day one for minimal zkVM cycle counts.

---

## Learn More

- **[Live Mainnet Metrics & Benchmarks](./live_metrics.md)** — Live Eth PandaOps Labs `SIGMA` & `UTILITY` latency, MPBC telemetry, footprint & soundness matrix
- [Node Configuration (`ethrex.toml`)](./l1/running/configuration.md) — Typed configuration file, flags, and defaults
- [zkVM Integrations](./zkvm-integrations.md) — Detailed guide to supported proving backends
- [Benchmark Comparisons](./l2/bench/zkvm_comparison.md) — Performance comparisons across proving backends
- [Case Studies](./case-studies.md) — How teams run ethrex in production
- [Architecture Overview](./l1/architecture/overview.md) — Deep dive into ethrex internals
- [Soundness Roadmap](https://github.com/lambdaclass/ethrex/blob/main/soundness/ROADMAP.md) & [Soundness Changelog](https://github.com/lambdaclass/ethrex/blob/main/soundness/CHANGELOG.md) — Formal verification, VOPR, and differential testing records

## Get Involved

- [GitHub](https://github.com/lambdaclass/ethrex) — Star the repo, open issues, and contribute
- [Telegram](https://t.me/ethrex_client) — Join the community chat
- [Blog](https://blog.lambdaclass.com/) — Technical deep dives and release engineering notes
