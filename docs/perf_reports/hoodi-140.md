# Hoodi blocks 1–140, December 28, 2026

Slurm job 655 ran on lab1 with four logical CPUs (12–13 and 28–29), 3 GiB of RAM and other jobs on the host. The [raw runs](hoodi-140.json) include the paired Blood measurements, client order, shutdown statuses and binary hashes. Each Ethrex cell represents one fresh import per build and mode. The Blood column is the median of its four runs in that mode. Host load and Python HTTP client overhead affect the comparison. Small differences and isolated p95 changes need repeated, exclusive runs to establish a speedup.

The [driver](../../scripts/hoodi_compare.py) imports the upstream Python harness from a local checkout of `ivanmetrikin/blood-eth` at `344030c72a`. It runs two clients, checking all 140 canonical hashes and roots plus both Engine statuses. The throughput denominator for 611,447,841 gas is the sum of Engine request pairs. The separate canonical checks are outside those samples. Empty means 115 zero-gas blocks. Heavy means 18 blocks above 30 million gas. The two stage medians need not sum to the combined median.

RPC latencies use HTTP keep-alive. Original queries use 20 warmups and 200 samples. Extra probes use 20 warmups and 100 samples, checking every result. The beacon roots contract reads block 140's parent beacon root by timestamp. Point evaluation uses official cases `1_5` (the exact infinity proof in Blood's CLI) and `2_5` (nonzero proof). Throughput counts successful requests over two seconds per concurrency. Restart measures process launch to the correct latest hash, with the OS page cache intact. Peak is VmHWM during import. Idle is VmRSS three seconds after restart, before any cell proof production.

## Findings

ThinLTO without PGO recorded a lower Engine p95 than its paired Blood run in both modes (6.37 vs 6.50 ms with networking, 6.29 vs 7.26 ms without). The pairing and infinity paths also beat Blood directly and over RPC. Blood retained a lower median import cost, higher throughput and smaller footprint. No Ethrex build reached the 66 ms restart goal. Default-P2P peak RSS rose by 5.1 MiB while post-restart idle RSS fell by 113.1 MiB. PGO improved import throughput with P2P disabled and reduced it with P2P enabled. These measurements do not establish an across-the-board win.

## Default P2P

| Metric | Blood median | Before | After | After without LTO | After with PGO |
|---|---:|---:|---:|---:|---:|
| Engine median, ms | 0.356 | 0.767 | 0.619 | 0.822 | 0.631 |
| Engine p95, ms | 7.621 | 8.207 | 6.372 | 8.822 | 7.448 |
| Engine total, ms | 184.9 | 249.5 | 191.2 | 267.2 | 215.0 |
| Mgas/s | 3,309.1 | 2,450.4 | 3,197.8 | 2,288.8 | 2,844.4 |
| Empty newPayload, ms | 0.222 | 0.482 | 0.375 | 0.512 | 0.379 |
| Empty forkchoice, ms | 0.119 | 0.262 | 0.231 | 0.288 | 0.232 |
| Heavy newPayload, ms | 6.908 | 6.854 | 5.574 | 7.659 | 6.609 |
| Heavy forkchoice, ms | 0.149 | 0.654 | 0.395 | 0.628 | 0.525 |
| Block number, µs | 89.9 | 123.0 | 112.6 | 122.7 | 107.1 |
| Latest block, µs | 97.2 | 137.3 | 106.7 | 138.7 | 124.1 |
| Balance, µs | 87.6 | 122.3 | 104.4 | 106.0 | 97.0 |
| Original call, µs | 85.2 | 168.9 | 153.4 | 169.8 | 141.2 |
| Beacon roots call, µs | 102.3 | 142.7 | 127.5 | 133.1 | 132.5 |
| Infinity proof via RPC, µs | 372.9 | 449.4 | 204.3 | 212.3 | 203.8 |
| Full pairing via RPC, µs | 2,834.2 | 1,058.9 | 841.3 | 897.7 | 862.2 |
| Balance, 1 conn, req/s | 14,449 | 11,745 | 13,266 | 12,847 | 12,939 |
| Balance, 4 conn, req/s | 11,650 | 9,716 | 10,014 | 9,419 | 10,202 |
| Original call, 1 conn, req/s | 14,018 | 8,331 | 9,160 | 7,697 | 9,010 |
| Original call, 4 conn, req/s | 11,702 | 9,032 | 9,426 | 8,766 | 9,012 |
| Beacon roots, 1 conn, req/s | 13,338 | 7,595 | 8,462 | 7,435 | 8,663 |
| Beacon roots, 4 conn, req/s | 11,506 | 9,031 | 9,308 | 8,640 | 9,038 |
| Restart to head, ms | 43.5 | 146.8 | 145.0 | 208.9 | 147.8 |
| Import peak, MiB | 34.0 | 262.2 | 267.3 | 267.4 | 242.8 |
| Idle after restart, MiB | 31.6 | 363.1 | 250.0 | 255.8 | 255.2 |

## P2P disabled

| Metric | Blood median | Before | After | After without LTO | After with PGO |
|---|---:|---:|---:|---:|---:|
| Engine median, ms | 0.358 | 0.771 | 0.652 | 0.864 | 0.595 |
| Engine p95, ms | 7.564 | 9.849 | 6.290 | 9.006 | 6.716 |
| Engine total, ms | 184.3 | 321.4 | 202.7 | 277.9 | 195.6 |
| Mgas/s | 3,333.9 | 1,902.7 | 3,017.2 | 2,200.2 | 3,126.2 |
| Empty newPayload, ms | 0.224 | 0.482 | 0.393 | 0.541 | 0.355 |
| Empty forkchoice, ms | 0.116 | 0.254 | 0.240 | 0.299 | 0.225 |
| Heavy newPayload, ms | 6.801 | 6.287 | 5.682 | 7.736 | 5.569 |
| Heavy forkchoice, ms | 0.149 | 0.634 | 0.478 | 0.757 | 0.480 |
| Block number, µs | 87.6 | 116.4 | 115.1 | 120.3 | 86.2 |
| Latest block, µs | 96.9 | 132.6 | 128.8 | 136.5 | 105.8 |
| Balance, µs | 88.4 | 120.2 | 92.5 | 130.1 | 103.3 |
| Original call, µs | 87.7 | 156.7 | 142.0 | 167.5 | 141.6 |
| Beacon roots call, µs | 82.5 | 162.0 | 156.5 | 161.1 | 143.5 |
| Infinity proof via RPC, µs | 356.4 | 447.1 | 246.1 | 255.9 | 215.4 |
| Full pairing via RPC, µs | 2,842.8 | 1,032.3 | 862.1 | 914.3 | 846.9 |
| Balance, 1 conn, req/s | 15,042 | 11,249 | 12,012 | 11,977 | 13,314 |
| Balance, 4 conn, req/s | 11,892 | 9,991 | 10,173 | 9,680 | 10,504 |
| Original call, 1 conn, req/s | 15,018 | 8,515 | 8,891 | 7,701 | 9,705 |
| Original call, 4 conn, req/s | 11,886 | 9,317 | 9,270 | 8,838 | 9,851 |
| Beacon roots, 1 conn, req/s | 14,740 | 8,135 | 8,740 | 7,594 | 9,782 |
| Beacon roots, 4 conn, req/s | 11,635 | 9,150 | 9,159 | 8,719 | 9,782 |
| Restart to head, ms | 43.9 | 276.5 | 177.9 | 167.8 | 146.0 |
| Import peak, MiB | 34.0 | 269.7 | 248.6 | 268.1 | 258.9 |
| Idle after restart, MiB | 31.6 | 350.3 | 250.7 | 255.2 | 252.4 |

## Reproduction and interpretation

- Before uses `3a8e9dd28`. Production edits end at `425f56ea1`. Test and harness changes continue through `41ca9bd5c`. Build with the pinned Rust nightly, default features, x86-64-v3, release profile, one codegen unit and ThinLTO. The no-LTO variant sets `CARGO_PROFILE_RELEASE_LTO=false`. The PGO variant keeps ThinLTO and uses the repository's seed/train workflow with `fixtures/pgo/genesis.json` and `fixtures/pgo/chain.rlp`, merging only train profiles. Training preceded the final changes to table warm-up and heap policy. Both fixture hashes matched the Dockerfile. No Hoodi responses were used to train Ethrex.
- Blood was rebuilt with Blood 0.0.25, optimization level 3, full LTO and PGO from `import-hoodi`. The binary has a local library search path for OpenSSL and secp256k1. Its hash differs from the published binary. Blood special-cases the original call and balance query, serves a reduced block object and does less forkchoice and durability work. Ethrex executes both calls, persists history and retains reorg support.
- For each build run `python3 scripts/hoodi_compare.py /path/to/blood-eth /path/to/ethrex --p2p`, then run with `--ethrex-first` in place of `--p2p`. Job 655 ran default P2P in baseline, ThinLTO, PGO, no-LTO order and reversed that order with networking disabled. Changing order with mode confounds comparisons between modes.
- A separate local diagnostic on the baseline with kernel-default THP showed the durable state at height 12 and canonical history at 140. Replaying those 128 blocks took 130 ms. For 104 empty replay blocks the median execution and Merkle drain times were 0.05 and 0.15 ms. Across all 18 heavy blocks they were 3.04 and 1.13 ms. Regeneration, forkchoice checks and storage barriers remain enabled.
- The first call that needs FK20 proof production starts background precomputation. Generation and recovery can proceed with compact c-kzg settings until the larger tables are ready. Nodes that produce cell proofs will use more memory than the idle measurements. Small-state replay does not establish mainnet performance.

## Direct point evaluation

Job 659 used one logical CPU and 1 GiB on lab1. Each entry is the median of three 1,000-iteration means in microseconds, after one untimed warm-up. The Ethrex driver called LEVM's `execute_precompile` for Cancun with 50,000 gas, NativeCrypto and no result cache. Both Ethrex libraries used release optimization, 16 codegen units and LTO off. Blood used its `kzg-bench` loop. For the real proof only, a second Blood build substituted the four fields of official vector `2_5` in that loop, retaining the same PGO profile. The HTTP tests always used unmodified Blood code.

| Proof | Blood | Before | After | Ethrex time saved |
|---|---:|---:|---:|---:|
| Infinity | 258.379 | 273.732 | 81.096 | 70.4% |
| Full pairing | 2,643.881 | 859.982 | 715.974 | 16.7% |

After scalar bounds, decoding and subgroup validation, bilinearity moves multiplication by z to the G1 proof. Both G2 inputs are then fixed, so both Miller line sets can be reused. A 4-bit table multiplies the G1 generator by the public y. An infinity proof still requires C = [y]G1.

## Regression checks

The affected crypto, VM, blockchain, storage and RPC suites passed 2,002 tests with five ignored. Another 13 blob bundle and two EthrexDB subprocess tests passed, including forced termination and recovery. The EF state runner reported 79,377/79,377 and the blockchain runner passed 14,917 fixture files, using the repository's pinned vectors and standard exclusions. Running the EF workspace required Cargo to refresh an unrelated missing tempfile dependency entry in its lockfile. That local refresh was discarded after testing.
