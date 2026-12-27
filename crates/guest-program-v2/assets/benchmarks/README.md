# Benchmark methodology

The three figures in the main README report measurements of one build of this guest. This page gives
each figure's builds, inputs, method and values.

## Build measured

- Source: experimental candidate **`c006b4c`**.
- Benchmark ELF SHA-256: **`e489fcb811abbfdcd3bb66ba374115ae8fdb7548a77c98facb24551ff00327c2`**.
- ZisK **v1.4.0-alpha**. The cost-model emulator is **`ziskemu 1.4.0-alpha (64a1f16)`**.
- The GPU runs used a build with byte-identical `.text` and identical emulator cost to the benchmark
  ELF. That is not a full-ELF identity claim.
- [PR #7609](https://github.com/lambdaclass/ethrex/pull/7609) merged as
  `54c63dcbdc9954a81be3d46407d17ea81a9bf60b`. These measurements do **not** establish results for that
  merged revision.

## GPU proving distribution

Figure: `proving-distribution.{light,dark}.svg`.

**Inputs.** 99 Ethereum Mainnet blocks sampled on November 25, 2026, between heights 26,488,953 and
26,494,891.

**Results.**

| Statistic | Value |
|---|---|
| Median | 8.047 s (shown as 8.05 s) |
| P90 | 11.481 s |
| Maximum | 14.299 s |
| Under 10 s | 81 of 99 |
| Under 12 s | 95 of 99 |

Every proof verified, and every public output matched the block's expected output.

**Setup.**
- One RTX 5090 (32 GB), 32 CPU cores and 60 GB RAM.
- ZisK's persistent prover with its published proving key: `zisk-coordinator`, one `zisk-worker` and
  `cargo-zisk remote prove`, proving one block at a time.

**What the time covers.** Timing starts when the prepared input is submitted and ends when the proof is
received. It excludes input preparation, the one-time ROM setup and the later verification.

**Histogram.** Each bin is one second wide, starting at 4 s. The counts are
`4, 4, 18, 20, 20, 15, 5, 9, 2, 1, 1`.

## Six-way common-set TOTAL cost

Figure: `relative-total-cost.{light,dark}.svg`.

**Inputs.** `tests-zkevm-benchmark@v21.0.7`, schema `0x1501`, at 60M, 100M, 150M and 200M gas. A
workload is one fixture at one gas limit. There are 4,891 workloads: 1,217, 1,222, 1,226 and 1,226 at
those limits.

**Method.**
- The new guest validates all 4,891 workloads.
- The comparison keeps only the 4,769 workloads that **all six** guests validated. Every output was
  checked in full against the fixture's expected 43 bytes.
- Each guest's TOTAL cost is summed over those workloads and divided by the new guest's sum. This is a
  ratio of sums, not a mean of per-workload ratios.

**Builds and normalized costs.** ELF identifiers are SHA-256 prefixes.

| Guest | Version | Commit | ELF | Cost |
|---|---|---|---|---|
| ethrex-guest | candidate `c006b4c` | — | `e489fcb811abbfdc` | **1.00×** |
| Nethermind | master as of 2026-11-30 | `fa90074ab1b500b26bf6d2417bf9c51e43c05cb0` | `be99b8f6b2a5bcbc` | **1.32×** |
| zesu | `tests@v21.0.7` | `3bf2f36868d6bb73ea531aea6115525a3b8f21b0` | `6e67bf396612e8b6` | **1.83×** |
| Previous ethrex | `guest-program` v33.0.0 | `11c42e2d1a0a23bee601f949a3ce3e5ed58d8bbe` | `3ab89a4b64ef3b91` | **2.52×** |
| reth | `reth-guest-v0.1.0-rc.9` | `b7c14668085547113a2715979fc20300d26cdb3f` | `10b4304a015af83d` | **2.69×** |
| Nimbus | `v0.4.0-alpha` | `fc83ce5d30293f34a7ddaab1d7e04e8a23ad8280` | `4a283b8ba0417225` | **7.12×** |

Nimbus counts when forming the common set and in its cost. Only its bar is omitted, to keep the other
bars readable.

ZisK TOTAL models proving work; it is not elapsed GPU proving time. This comparison has no GPU latency
measurements for the other guests.

## Memory headroom

Figure: `memory-headroom.{light,dark}.svg`.

**Method.** Heap utilization is the maximum reported over **each guest's successful workloads**, not
over the six-way common set, so the maxima can come from different inputs. ZisK's guest heap is about
507 MiB.

**Results at 60M / 100M / 150M / 200M gas:**

| Guest | Peak heap utilization | Heap exhaustion failures |
|---|---|---|
| ethrex-guest | **16.0 / 16.0 / 17.9 / 20.3%** | **0 / 0 / 0 / 0** |
| reth | **63.5 / 86.2 / 87.2 / 93.4%** | **14 / 17 / 23 / 27** |
| Previous ethrex | **78.3 / 87.4 / 90.2 / 99.0%** | **1 / 4 / 26 / 31** |

**What the figure leaves out.**
- The candidate's maximum at 200M is 107,841,536 bytes.
- Nethermind, zesu and Nimbus do not expose comparable heap metrics in these builds.
- Nimbus's failures (1 / 4 / 5 / 5) are **step-limit** failures, not heap exhaustion, so they are not
  shown as heap failures.

Guest heap use is not GPU VRAM use, and these maxima do not bound unseen workloads.

## Display

The main README uses GitHub's `<picture>` markup with `prefers-color-scheme` and relative asset paths.
Each chart has a light and a dark SVG with an opaque background, embedded labels, no scripts and no
external fonts. The light SVG is the default image.
