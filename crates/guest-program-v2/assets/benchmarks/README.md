# Benchmark provenance

These three figures adapt the static SVGs in the **V3.11 editorial package**. They retain the original chart geometry and measured values. Changes add light/dark palettes, method notes, accessible descriptions and the experimental candidate identity to each figure.

## Snapshot and source

- Source archive: `ethrex-guest-v3.11-editorial.zip`.
- Archive SHA-256: `f1ceb7d03d61e948412cb8338f7d68fd8b9e158b2c1fad4c09f3938aab5f99ed`.
- Experimental source candidate: **`c006b4c`**.
- Benchmark ELF SHA-256: **`e489fcb811abbfdcd3bb66ba374115ae8fdb7548a77c98facb24551ff00327c2`**.
- ZisK: **v1.4.0-alpha**; cost-model emulator: **`ziskemu 1.4.0-alpha (64a1f16)`**.
- The GPU report describes a build with byte-identical `.text` and identical emulator cost to the benchmark ELF. That is not a full-ELF identity claim.
- [PR #7609](https://github.com/lambdaclass/ethrex/pull/7609) merged as `54c63dcbdc9954a81be3d46407d17ea81a9bf60b`. The benchmark evidence does **not** establish results for that merged revision.

The archive's `research/` directory is internal source material, not part of this repository copy set. The checks below recompute published aggregates from that supplied package; they do not represent a new benchmark run.

## Figure sources and methods

### GPU proving distribution

`proving-distribution.{light,dark}.svg` derives from `figures/01-proving-distribution.svg`.

The source is `research/gpu-proving-zisk-1.4.0/package/data/mainnet_ours_blocks.csv`, checked against `proving-distribution-data.json` in the same research directory. There are 99 Mainnet blocks sampled on November 25, 2026, between heights 26,488,953 and 26,494,891. The median of `e2e_wall_s` is 8.047 s (displayed as 8.05 s), the maximum is 14.299 s (14.30 s), 81 are below 10 s and 95 are below 12 s. The source reports P90 as 11.481 s (11.48 s). All 99 rows have successful verification and matching proof outputs.

Hardware: one RTX 5090 (32 GB), 32 CPU cores, 60 GB RAM. Persistent ZisK prover with its published proving key: `zisk-coordinator`, one `zisk-worker`, and `cargo-zisk remote prove`, one block at a time. Timing starts at prepared input submission and ends at proof receipt. It excludes input preparation, one-time ROM setup and subsequent verification. Each histogram bin is one second wide, starting at 4 s; counts are `4, 4, 18, 20, 20, 15, 5, 9, 2, 1, 1`.

### Six-way common-set TOTAL cost

`relative-total-cost.{light,dark}.svg` derives from `figures/07-performance-highlights.svg`.

Source: `research/six-way-v21.0.7/package/data/workloads.csv`, with aggregates cross-checked against `research/common-set-summary.json`. The fixture release is `tests-zkevm-benchmark@v21.0.7`, schema `0x1501`, at 60M, 100M, 150M and 200M gas. A workload is a fixture at one gas limit; 4,891 workloads comprise 1,217, 1,222, 1,226 and 1,226 at those limits.

The new guest validates all 4,891. Keep only rows where **all six** validation flags are 1: 4,769 rows. For each guest, sum its TOTAL cost over those rows, then divide by the new guest's sum. This is a ratio of sums, not the mean of per-workload ratios. Outputs were checked in full against the expected 43-byte fixture output.

The compared builds and normalized costs are:

- **ethrex-guest:** candidate `c006b4c`, ELF `e489fcb811abbfdc`, **1.00×**.
- **Nethermind:** master as of 2026-11-30, commit `fa90074ab1b500b26bf6d2417bf9c51e43c05cb0`, ELF `be99b8f6b2a5bcbc`, **1.32×**.
- **zesu:** `tests@v21.0.7`, commit `3bf2f36868d6bb73ea531aea6115525a3b8f21b0`, ELF `6e67bf396612e8b6`, **1.83×**.
- **Previous ethrex:** `guest-program` v33.0.0, commit `11c42e2d1a0a23bee601f949a3ce3e5ed58d8bbe`, ELF `3ab89a4b64ef3b91`, **2.52×**.
- **reth:** `reth-guest-v0.1.0-rc.9`, commit `b7c14668085547113a2715979fc20300d26cdb3f`, ELF `10b4304a015af83d`, **2.69×**.
- **Nimbus:** `v0.4.0-alpha`, commit `fc83ce5d30293f34a7ddaab1d7e04e8a23ad8280`, ELF `4a283b8ba0417225`, **7.12×**.

ELF identifiers in this list are SHA-256 prefixes. Nimbus is included when forming the common set and calculating its cost; only its bar is omitted to keep the other bars readable. ZisK TOTAL models proving work and is not elapsed GPU proving time. The comparison contains no GPU latency measurements for competing guests.

### Memory headroom

`memory-headroom.{light,dark}.svg` derives from `figures/05-memory-headroom.svg`.

Sources: `research/six-way-v21.0.7/package/data/peak_ram.csv` and `failures.csv`, with failure classification documented in that package's README. Heap utilization is the maximum reported on **each guest's successful workloads**, not on the six-way common subset. Different inputs can produce the maxima. The source heap is approximately 507 MiB.

At 60M / 100M / 150M / 200M gas:

- ethrex-guest peak utilization: **16.0 / 16.0 / 17.9 / 20.3%**; heap exhaustion failures: **0 / 0 / 0 / 0**.
- reth peak utilization: **63.5 / 86.2 / 87.2 / 93.4%**; heap exhaustion failures: **14 / 17 / 23 / 27**.
- Previous ethrex peak utilization: **78.3 / 87.4 / 90.2 / 99.0%**; heap exhaustion failures: **1 / 4 / 26 / 31**.

The candidate's observed maximum at 200M is 107,841,536 bytes. Nethermind, zesu and Nimbus do not expose comparable heap metrics in these builds. Nimbus's 1 / 4 / 5 / 5 failures are **step-limit** failures, not heap exhaustion, and are not represented as heap failures. Guest heap measurements are not GPU VRAM measurements and do not establish an upper bound for unseen workloads.

## Display

The main README uses GitHub-compatible `<picture>` markup with `prefers-color-scheme` and relative asset paths. Each chart has light and dark SVGs, an opaque background, embedded labels and no scripts or external fonts. The light PNG is the fallback; PNG exports for both palettes are available. The charts appear once each in the main README.
