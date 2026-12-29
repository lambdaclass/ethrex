# EthrexDB Sub-100 GiB Structural Disk Reduction Study

- **Branch:** `research/ethrexdb-disk-neon`
- **Date:** 2026-12-29
- **Units:** Binary **GiB** (`1 GiB = 1,073,741,824 B`) throughout, matching Federico's standard.
- **Measured Real Mainnet Datadirs:**
  - **Pure EthrexDB (`26723627-174b3f6`, `lab1`, read-only):** `178.647 GiB` (`191.821 GB`) allocated across `1,344` files (`ethrexdb.dat` `142.420 GiB`, `ethrexdb.code+.cidx` `17.260 GiB`, `chain_history/` `18.510 GiB`, sidecars `0.457 GiB`). Audited byte-for-byte with **0 bytes unaccounted** in Slurm **job 1090** (`research/ethrexdb-disk-proto/results/job-1090-report.txt`).
  - **Main Hybrid RocksDB (`main` @ `f21ae3f`, Slurm job 1045 on `lab2`):** `170.201 GiB` (`182.752 GB`) final (`ethrexdb.dat` `142.461 GiB` + RocksDB LZ4 code/history `27.740 GiB`), `127.43 GiB` network RX, **`741.52 GiB` disk written** (`4.36×` write amplification), **`~266–275 GiB` peak disk space** during sync.
  - **In-Flight Incremental Work (PRs #44/#45/#46 + compact headers, Slurm job 1052):** `149.142 GiB` (`160.140 GB`) via offline `repack-db` (`fill=95%` + `CodeSlab v2` + uncompressed compact headers).
- **Prototype Code & Reproducibility:** Standalone zero-unsafe Rust crate at [`research/ethrexdb-disk-proto/`](ethrexdb-disk-proto/) executed read-only on `lab1` (Slurm **jobs 1090 & 1092**). All three top structural proposals were prototyped end-to-end with **0 roundtrip / Keccak verification errors** on real mainnet data.

---

## Executive Summary

| Path / Milestone | State + Sidecars (GiB) | Code (GiB) | History (GiB) | **Total (GiB)** | Peak Sync Disk (GiB) |
|---|---:|---:|---:|---:|---:|
| Current `ethrexdb-pure` (`26723627-174b3f6`) | 142.88 | 17.26 | 18.51 | **178.65** | ~275–285 |
| Current `main` hybrid (job 1045) | 142.86 | *(in RocksDB)* | *(27.34 comb.)* | **170.20** | ~266–275 |
| In-flight `repack-db` + compact headers (job 1052) | 131.56 | 6.48 | 11.10 | **149.14** | ~315–325 *(repack)* |
| **Target Architecture — 100% Lossless (all 26.72M headers)** | **71.88** | **5.08** | **10.29** | **87.25** | **~115–120** |
| **Target Architecture — EIP-4444 Post-Merge Headers (11.2M)** | **71.88** | **5.08** | **4.63** | **81.59** | **~110–115** |
| **Target Architecture — EIP-4444 Rolling 90k Window** | **71.88** | **5.08** | **0.05** *(~5–6 steady)* | **77.01** *(~82–83 steady)* | **~105–110** |

**Key structural finding:** Incremental tuning of EthrexDB's monolithic mutable 4 KiB CoW B+ tree (`repack-95`, `CodeSlab v2`, compact headers) hits a hard wall around `~130–149 GiB` and suffers long-term Yao fill decay back toward `69.3%`. Breaking **well below 100 GiB** (`87.25 GiB` even while keeping all `26.72M` headers losslessly; `77.01 GiB` with EIP-4444 rolling headers) comes from **four big structural shifts**, validated by our real-data prototypes on `lab1`:

1. **Decouple Flat State from Stored MPT Anchors (`-34.00 GiB`):** `23.95 GiB` sits in stored `T4`/`T5` anchors, and `99.9991%` of pure-storage row leaves (`18,504,257` leaves, `1.084B` rows, `9.62 GiB` slack) are blocked from columnar packing solely by co-located `T5` anchors. Raising split thresholds from `16/20` to `256` eliminates `100%` of `D=6` state anchors (`max=126`, `mean=26.27` accounts across all `16.77M` buckets) and cuts `T5` anchors from `14.59 GiB -> 1.11 GiB`.
2. **Cold Immutable Packed Columnar State Tier (`16–32 KiB` blocks) + Small Hot 4 KiB CoW Overlay (`-25.26 GiB`):** `>99.5%` of mainnet state is cold. Moving cold state out of the mutable 4 KiB CoW B+ tree eliminates `21.0 GiB` of leaf slack permanently (zero Yao decay), eliminates `6.35 GiB` of 4-byte slot directories, packs accounts (`SlimAccountV2` + `CodeDict(64K)`), and compresses only the value column with `zstd-3 + 64 KiB dict` (`0.24 µs` p50 on negative misses with zero decompression; `4.25 µs` p50 on positive hits).
3. **Preimage-Free Hashed Key Compression (`-11.74 GiB` measured held-out; `-14.2 GiB` full-DB `SlotDict`):** Contrary to the assumption that Keccak-256 storage keys (`49.73 GiB`) are incompressible without preimages, cross-contract Solidity mapping layouts (`keccak256(addr || slot)`) cause **`37.7%`** of all `1.715B` slots to repeat a `SlotHash` across contracts, and **`5.29%`** are `keccak256(be32(n))` for `n < 262,144` (`0 B` dict). Combining `keccak(n)` + a `3.7M`-entry `SlotDict` (`0.110 GiB`) + 2-bit mini-block front-coding shrinks packed flat state (accounts + storage + dicts) to **`67.84 GiB`** (measured, `0` errors across `5.87M` accounts and `20,000` storage probes).
4. **Similarity-Clustered Cold `CodeSlab v3` (`-12.18 GiB`) + Columnar Zstd Headers / EIP-4444 (`-8.22` to `-18.46 GiB`) + Direct-to-Cold-Shard Streaming Snap Sync (`-155 GiB` peak sync disk, `-560 GiB` sync write amp).**

---

## 1. Exact Byte Breakdown of a Real Synced Mainnet Datadir

Measured by `ethrexdb-disk-proto audit` (Slurm **job 1090**, reading 100% of all `37,334,489` 4 KiB pages, all `3,260,170` contracts, all `1,270` history SSTs, and all `58` history segments in `/var/lib/t3-agents/datasets/ethrex-mainnet/26723627-174b3f6/db/mainnet`, `diff = 0 B`).

### 1.1 Full Datadir Breakdown by Table & Structure (`178.647 GiB` Pure / `170.201 GiB` Hybrid)

| Component / Structure | Exact Bytes (`pure`) | **GiB (`pure`)** | Share | Exact Counts & Structural Notes |
|---|---:|---:|---:|---|
| **A. `ethrexdb.dat` — State & Inline Trie** | **152,922,066,944** | **142.420** | **79.72%** | **`37,334,489` × 4 KiB pages (`diff = 0 B`)** |
| ↳ Storage slot keys (hashed) | 53,393,325,414 | **49.726** | 27.84% | `1,714,857,832` rows (`31.14 B/slot` avg; `496.7M` col + `1,218.2M` row) |
| ↳ Storage slot values (leading-0 & TZ trimmed) | 19,211,873,454 | **17.893** | 10.02% | `11.20 B/slot` avg; `8.64%` (`148.1M`) TZ-trimmed |
| ↳ Account keys (hashed) | 12,364,470,224 | **11.515** | 6.45% | `440,800,417` rows (`28.05 B/acct` avg after prefix/owner dedup) |
| ↳ Account payloads (`SlimAccount`) | 7,148,809,736 | **6.658** | 3.73% | `code_hash` `2.882` (`96.7M`), `bal` `1.266` (`100.00% <=15B`), `SlimHdr` `1.232`, `sroot` `0.876` (`29.4M`), `nonce` `0.399` (`99.75% <=1B`) |
| ↳ Co-located `T5` storage anchors (`physical_root`) | 14,306,350,704 | **13.324** | 7.46% | `24,660,891` anchors (`580.1 B` avg) — **blocks columnar on `1.084B` rows!** |
| ↳ Co-located `T4` state anchors (`physical_root`) | 9,268,030,700 | **8.632** | 4.83% | `16,409,002` `D=6` anchors (`564.8 B` avg; `mean=26.27` accts/bucket) |
| ↳ Upper `merkle_root` anchors (`T4` + `T5`) | 2,138,350,280 | **1.992** | 1.11% | `1,135,995` `T4` (`D=3..5`) + `2,588,641` `T5` on `626,449` leaves |
| ↳ Leaf free space / slack (all `37.08M` leaves) | 22,545,868,524 | **20.998** | 11.75% | `9.615` blocked stor-row + `7.113` mixed + `3.709` col + `0.335` upper + `0.227` acct-only (`85.26%` fill) |
| ↳ Leaf slot directories (`4 B/row` non-col) | 6,815,208,188 | **6.347** | 3.55% | `~4.04 GiB` paid solely by `1.084B` storage rows blocked by `T5` |
| ↳ Leaf page headers (`64 B` × `37.08M`) | 2,372,935,808 | **2.210** | 1.24% | `64 B/page` |
| ↳ Leaf prefixes, owner dicts & columnar meta | 2,302,669,380 | **2.145** | 1.20% | `0.850` prefix + `0.846` owner dict + `0.449` col meta |
| ↳ Inner `BranchV3` (`257,019` pages) | 1,052,749,824 | **0.980** | 0.55% | `0.853 GiB` payload+hdr + `0.127 GiB` branch slack (`87.0%` fill) |
| ↳ `FreeList` (`339`), `FanOut` (`7`), `RootPage` (`2`) | 1,425,408 | **0.001** | 0.00% | Free extents `~0.062 GiB` inside leaf/branch pages on free list |
| **B. Bytecode (`ethrexdb.code` + `.cidx`)** | **18,533,128,455** | **17.260** | **9.66%** | `3,260,170` contracts (`17.005` raw + `0.122` 40B hdrs + `0.134` `.cidx`) |
| **C. `chain_history/` — Segments & SSTs** | **19,871,139,081** | **18.510** | **10.36%** | **99.7% is pre-pivot headers!** |
| ↳ `seg-*.dat`: `26,723,630` RLP headers | 15,051,286,784 | **14.018** | 7.85% | `563.2 B/hdr` avg (`logs_bloom` `6.37 GiB`, redundant `parent_hash` `0.80 GiB`) |
| ↳ `seg-*.dat`: Bodies & Receipts (`157` blocks) | 52,567,887 | **0.049** | 0.03% | `25,656` records (`50.13 MiB`) for post-pivot blocks `26,723,471..627` |
| ↳ `seg-*.dat`: `EDBH` record framing (`12 B/rec`) | 320,991,432 | **0.299** | 0.17% | `26,749,286` × `12 B` |
| ↳ `idx-*.sst`: `[0] HEADERS` (`412` SSTs) | 1,608,476,972 | **1.498** | 0.84% | `26,723,418` rows (`1.444` data + `51.0 MiB` bloom + `4.4 MiB` idx) |
| ↳ `idx-*.sst`: `[3] CANONICAL_BLOCK_HASHES` (`410`) | 1,391,948,696 | **1.296** | 0.73% | `26,723,418` rows (`u64 -> H256`, `52.1 B/row` vs `32 B` dense) |
| ↳ `idx-*.sst`: `[4] BLOCK_NUMBERS` (`424`) | 1,435,021,228 | **1.337** | 0.75% | `27,509,850` rows incl. orphan SSTs (`H256 -> u64`) |
| ↳ `idx-*.sst`: `[2] RECEIPTS_V2` + `[5] TX_LOCS` (`24`) | 11,081,066 | **0.010** | 0.01% | `148,232` rows (157 blocks only) |
| **D. State Sidecars & Metadata** | **490,625,631** | **0.457** | **0.26%** | `.lidx` `0.386`, `.sflt` `0.063`, `.hotpages` `0.008`, `meta+wal` `0.0002` |
| **TOTAL (`ethrexdb-pure`, allocated)** | **191,820,521,472** | **178.647** | **100.00%** | *(Apparent: `178.644 GiB`. `main` hybrid job 1045: `170.201 GiB` via RocksDB LZ4 on B+C)* |

### 1.2 Exact Anchor-Threshold Curve (Measured on All 16.77M `D=6` Buckets & 1.84M Storage Contracts)

From **job 1090** (`audit` Sections 2d–2e):
- **All `16,777,216` `D=6` state buckets** (`440,800,417` accounts): `mean = 26.27`, **`max = 126`**.
- **Storage `T5` anchors** (`1,117,632` contracts with `>20` slots):

| Split Threshold (`rows`) | `D=6` State Anchors | `D=6` GiB | `D=3..5` State GiB | Storage `T5` Anchors | `T5` GiB | **Total Anchor GiB** |
|---:|---:|---:|---:|---:|---:|---:|
| **16 / 20 (Current v6)** | 16,407,280 | 8.710 | 0.604 | 27,249,531 | 14.592 | **23.906** |
| 32 | 1,921,147 | 1.020 | 0.604 | 16,948,497 | 9.076 | **10.700** |
| 64 *(PR #45 trial)* | 213 | 0.000 | 0.604 | 8,434,770 | 4.517 | **5.121** |
| 128 | **0** | **0.000** | 0.604 | 4,191,433 | 2.245 | **2.849** |
| **256 (Recommended)** | **0** | **0.000** | 0.604 | 2,080,288 | 1.114 | **1.718** |
| 512 | **0** | **0.000** | 0.604 | 1,029,506 | 0.551 | **1.155** |
| 1024 | **0** | **0.000** | 0.604 | 507,656 | 0.272 | **0.876** |

### 1.3 Write Amplification & Peak Disk Space During Snap Sync

Measured directly from **Slurm job 1045** (`main` hybrid, `rx_rss.txt` + `sync-ethrex.log`) and `26723627-174b3f6` (`summary.txt`):

| Sync Phase (`job 1045`, `2,076 s`) | Elapsed | Net RX (GiB) | Disk Written (GiB) | Write Amp vs RX | What Causes the Writes |
|---|---:|---:|---:|---:|---|
| Account ranges + early headers/storage | 0–421 s | +30.94 | **+114.18** | 3.69× | `snap1_flat_staging` account shard flushes + RocksDB header WAL/SSTs |
| Headers finish + bulk storage/code | 421–862 s | +43.94 | **+105.87** | 2.41× | `snap1_flat_staging` storage runs + RocksDB code blobs/SSTs |
| Bulk storage finish + shard compaction | 862–1504 s | +51.44 | **+312.74** | **6.08×** | Multi-pass size-tiered compaction across 16 `snap1_flat_staging` shards (`<=48` runs/shard) + RocksDB compaction |
| Healing + v6 bulk-load + `.lidx` + activate | 1504–2031 s | +1.03 | **+206.92** | — | Full `ethrexdb.dat.staging` (`142.46 GiB`) + `.lidx` (`0.39 GiB`) + healing/final shard compaction (`~64 GiB`) |
| Tip catchup + cleanup | 2031–2076 s | +0.08 | +1.80 | — | 90 live blocks + RocksDB CF flush; `snap1_flat_staging` deleted *after* activation |
| **TOTAL (`main` hybrid / `ethrexdb-pure`)** | **34m36s** | **127.43 / 124.45** | **741.52 / 774.71** | **5.82× / 6.23×** | **`4.36×` / `4.34×` final DB size!** |

- **Peak disk during snap sync:** At `t = 2,031 s`, `snap1_flat_staging` (`~95–100 GiB` of `compact_v3` flat shards), `ethrexdb.dat.staging` (`142.46 GiB`), and history/code (`27.7 GiB` hybrid / `35.8 GiB` pure) **all coexist on disk simultaneously** -> **`~266–275 GiB` peak (`main`)** and **`~275–285 GiB` peak (`ethrexdb-pure`)**.
- **Peak disk during offline `repack-db`:** Writes a full repacked copy alongside the source -> **`~315–325 GiB` peak**.
- **Steady-state live write amplification:** Each 4 KiB CoW update writes `1` dirty leaf + `4` ancestor `BranchV3`/`FanOut` pages + dirty `merkle_root` pages per checkpoint; without batching, a single 32 B slot update writes `>= 20 KiB` (`640×` logical), amortized by `checkpoint_lag = 255` blocks (~15–25× per-checkpoint amplification).

---

## 2. Comparison Against Theoretical Minimum & Other Ethereum Clients

### 2.1 Theoretical Information-Theoretic Minima (Zero Overhead, Lossless)

| Data Class | Current EthrexDB (GiB) | **Snap-Sync Floor (Hashed Keys, GiB)** | **Plain-Key Floor (Preimages Known, GiB)** | Derivation / Source |
|---|---:|---:|---:|---|
| Account keys (`440.8M`) | 11.52 | **11.71** *(228.7 b/key)* | **8.21** *(20 B addr)* | $\log_2 \binom{2^{256}}{440.8\text{M}} = 228.7\text{ b/acct}$ (hashed); `20 B × 440.8M` (plain) |
| Storage keys (`1,714.9M`) | 49.73 | **35.5–38.5** *(dedup+EF)* | **~24–28** *(zero-prefix + mapping hashes)* | `dups.jsonl`: `37.7%` cross-contract dup (`-14.2 GiB`) + `log2(N)` sortedness (`-2 GiB`). Plain keys compress non-mapping slots (`0..N`) to 1–4 B, while Solidity mappings remain 32 B hashes |
| Storage values (`1,714.9M`) | 17.89 | **8.67** | **8.67** | Exact `full.jsonl` zstd-19 across 100% of mainnet (`0.485×`) |
| Account payloads (`440.8M`) | 6.66 | **2.39** | **2.39** | Exact `full.jsonl` zstd-19 (`0.362×`: `CodeHash` `2.88 -> 0.41 GiB`) |
| Merkle trie / anchors | 23.95 | **0.00** *(recomputable)* | **0.00** *(recomputable)* | Every intermediate MPT hash is 100% deterministically derivable from flat leaves |
| Contract bytecode (`3.26M`) | 17.26 | **3.39** | **3.39** | Exact `codes.jsonl` similarity-clustered + EVM-split zstd-19 (`5.05×`) |
| **Subtotal: Live State + Code** | **160.14** *(incl. slack/framing)* | **~61.7–64.7 GiB** | **~46.7–50.7 GiB** | **Hard zero-overhead floor** |
| All `26.72M` headers | 18.51 *(w/ SSTs)* | **8.83** *(+`0.80` hash arr)* | **8.83** | Exact `full.jsonl` (`logs_bloom` alone is `4.75 GiB` even at zstd-19!) |
| **Subtotal: 100% Lossless Total** | **178.65** | **~70.5–73.5 GiB** | **~55.5–59.5 GiB** | **Why `87.25 GiB` (lossless) & `77.01 GiB` (rolling) are within ~18% of the snap-sync Shannon floor!** |

> **Protocol Boundary (`snap/1` vs Genesis/Torrent):** Because Ethereum's `snap/1` protocol serves `GetAccountRange`/`GetStorageRanges` strictly by `keccak256(address)` and `keccak256(slot)` without preimages, a snap-synced node **cannot** reach the `~47–51 GiB` plain-key floor unless preimages are shipped out-of-band (e.g., Erigon 3 snapshots or an extended Ethrex Clone snapshot). Within `snap/1`, **cross-contract `SlotHash` interning + `keccak(n)` recognition + sorted-key front-coding** is the *only* lossless way to crack the `61.2 GiB` hashed-key wall.

### 2.2 Client-by-Client Architectural & Disk Footprint Comparison (Mainnet Full Node, GiB)

| Component | **EthrexDB Today** (`pure` / `main`) | **EthrexDB Proposed** (Cold Tier + `v3` + ColHdr) | **Geth PBSS** (Pebble + Freezer) | **Reth** (Storage V2 / `--minimal`) | **Erigon 3** (`.kv` Domains + `.bt` EF) | **Nethermind** (Half-Path / Flat DB / Paprika) |
|---|---|---|---|---|---|---|
| **Key Representation** | Hashed 32B (`snap/1`) | Hashed 32B + `SlotDict` + `keccak(n)` + FC (`snap/1`) | Hashed 32B (`snap/1`) | Plain (`Hashed*` in V2 for trie) | **Plain 20B addr + 32B slot** (prefix+dict) | Hashed 32B (`snap/1`) |
| **Flat State (Accts + Storage)** | **85.8 GiB** raw + `31.7 GiB` slack/framing | **67.8 GiB** packed + `2.1 GiB` hot/idx (**70.0 GiB**) | `~109–140 GiB` (`AccountSnapshot` `~14` + `StorageSnapshot` `~95–125`) | `~120–180 GiB` (V2 `HashedAccounts` + `HashedStorages` in MDBX, ~50% fill overhead) | **`~35–55 GiB`** (`accounts.kv` `~5` + `storage.kv` `~30–45` + `.bt` EF `~2–4`, plain keys!) | Flat DB `~130–160 GiB` (RocksDB); Paprika `~160–200 GiB` (4 KiB CoW + NibblePath) |
| **Trie / Commitment Nodes** | **`23.95 GiB`** (`T4`/`T5` anchors) | **`1.90 GiB`** (upper `th=256` only) | **`~227–300+ GiB`** (`AccountTrie` `~47` + `StorageTrie` `~180–250+` full path MPT!) | `~100–180 GiB` (`AccountsTrie` `~13` + `StoragesTrie` `~90–170`) | **`~20–35 GiB`** (`commitment.kv` branch nodes only, no leaf dup) | Half-Path `~250–320 GiB`; Flat DB + trie `~283 GiB` total state; Paprika recomputes bottom trie levels |
| **Contract Bytecode** | `17.26 GiB` (`~10 GiB` LZ4 on `main`) | **`5.08 GiB`** (`128K` sim-clustered `evm-split` zstd6) | `~10–14 GiB` (Snappy/Pebble) | `~10–12 GiB` (MDBX/static) | `~6–8 GiB` (`code.kv` compressed) | `~8.0 GiB` (`code` RocksDB LZ4/Zstd) |
| **Headers (+ Hash/Num Idx)** | `18.51 GiB` (`~10–12 GiB` on `main`) | **`10.29 GiB`** lossless / **`4.63`** post-merge / **`0.05`** rolling | `~11–13 GiB` (Freezer Snappy + `0.9 GiB` hash->num) | `~10–12 GiB` (NippyJar static zstd) | `~9–11 GiB` (`.seg` compressed) | `~11.2 GiB` (`headers` RocksDB) |
| **Bodies + Receipts (Post-Pivot / Pruned)** | `0.05 GiB` (157 blks fresh) | `0.05 GiB` fresh (`~5–6 GiB` rolling 90k steady) | `~550 GiB` full / `~180–250 GiB` post-merge EIP-4444 | `~450–800 GiB` full / `~60–100 GiB` `--minimal` | `~450+ GiB` default full / `~100–150 GiB` pruned | `~180 GiB` (`107` blocks + `73` receipts w/ ancient barrier) |
| **Total State + Code + Headers (Apples-to-Apples Fresh Snap)** | **`178.65` / `170.20 GiB`** | **`87.25 GiB`** (lossless) / **`77.01 GiB`** (rolling) | **`~360–465 GiB`** | **`~220–380 GiB`** (`--minimal` ~224 GiB) | **`~80–110 GiB`** *(with plain keys!)* | **`~300–320 GiB`** |

**Why EthrexDB can beat Geth PBSS (`~400 GiB`), Nethermind Flat (`~300 GiB`), and Reth (`~224 GiB` minimal) by 2.5×–4.5× and match Erigon 3's plain-key footprint *while staying 100% `snap/1` compatible*:**
- Geth PBSS and Reth store **both** flat state **and** a massive full MPT trie (`100–300 GiB` of intermediate branch/leaf nodes!). EthrexDB's biggest architectural edge is already having inline-Merkle recomputation — pushing anchor thresholds to `256` drops trie storage to **`1.9 GiB`** (100× smaller than Geth PBSS!).
- Unlike Paprika (archived Sep 2026) and current EthrexDB, which force 100% of cold historical state into mutable 4 KiB CoW B+ tree pages (paying 15–30% permanent slack + 4 KiB framing), separating a **Cold Immutable Packed Columnar Tier (`16–32 KiB` blocks)** from a **2 GiB Hot 4 KiB CoW Overlay** captures Erigon 3's immutable `.kv` density while keeping EthrexDB's fast 4 KiB CoW execution path!

---

## 3. Ranked Structural Plan (Zero Double-Counting, GiB Reconciled)

Starting from `178.65 GiB` (`ethrexdb-pure`; `170.20 GiB` on `main` hybrid):

| Rank | Structural Change | GiB Saved | Cumul. GiB | `engine_newPayload` & RPC Impact | Soundness / Verification Risk | Effort |
|---:|---|---:|---:|---|---|---|
| **1** | **Anchor-Free Leaves + Sparse Upper Commitment Tree (`th = 256`) + 100% Columnar Leaves** | **-34.00** | **144.65** | **Net Neutral/Faster:** `+0.11 ms` acct + `~0.8–1.2 ms` stor AVX-512 Keccak (overlapped with exec), repaid by `-22%` fewer state pages -> fewer `130 µs` cold NVMe reads & zero leaf-anchor CoW writes. `eth_getProof` leaf rehash `~2–4 µs` (same page). | **Soundness WIN:** Removes 93% of persisted anchors (cannot drift if not stored). Remaining `1.9 GiB` upper tree easily verified 100% by `check-db` (closes Audit Blind Spot **B1**). Gate via `RootPage.required_features` + Clone `requires`. | **Medium** (2–3 wks) |
| **2** | **Cold Immutable Packed Columnar Tier (`16–32 KiB` blocks, 1-hop fence index) + Hot 4 KiB CoW Overlay (`2 GiB`) + `SlimAccountV2` + `CodeDict(64K)` + Value-Column `zstd-3`+dict** | **-25.26** | **119.39** | **Neutral / Slightly Faster:** Hot writes & hot reads hit existing 4 KiB CoW overlay (`0` cold write amp, eliminates Yao 69.3% fill decay!). Cold misses check raw keys (`0.24 µs`, **0 ns zstd!**); cold hits decompress values in **`4.25 µs`** (3% of `130 µs` NVMe seek). Smaller file boosts OS page-cache hit rate ~2×. | **Medium (manageable):** Cold tier is immutable (CRC32C per block, atomic generation manifest); Hot CoW overlay keeps existing `ReorgRing` + crash safety. Background merge builds new cold shard + fsync + atomic swap (never mutates in place). Dicts frozen with compile-time CRC32C + `required_features`. | **High** (6–8 wks) |
| **3** | **Preimage-Free Key Compression: `keccak(0..262K)` + Global `SlotDict` (`4M–16M` shared slot hashes) + 2-Bit Mini-Block Front-Coding** | **-11.74** *(meas. 3.7M)* / **-14.2** *(16M)* | **107.65** *(105.2)* | **Neutral:** `SlotDict` (`110–512 MiB`) pinned in RAM/mmap -> 1 array lookup (`~15 ns`) during binary search; measured **`0.24 µs` miss / `4.25 µs` hit** across 16-entry restart mini-blocks. New post-sync unknown slots stored literally in Hot overlay until periodic cold merge. | **Low:** Self-contained immutable `SlotDict` bound to DB generation via SHA-256/CRC32C in `RootPage`/manifest (no cross-file dependency with `ethrexdb.code`). Full 32 B `SlotHash` recovered bit-exactly (`0/20,000` errors in Prototype 2). | **Medium** (3–4 wks) |
| **4** | **Similarity-Clustered Cold `CodeSlab v3` (`128 KiB` `evm-split` `zstd-6` blocks + hot `v2` tail)** | **-12.18** *(-1.40 vs PR #44)* | **95.47** | **Neutral:** `2 GiB` SIEVE RAM cache serves >99% of hot contracts at `0 ns`; rare cold miss pays **`54.2 µs` p50** (`28.8 µs` at `64 KiB` = `5.68 GiB`) vs `130 µs` NVMe seek. Live deploys append to existing crash-safe `v2` tail. | **Low:** Immutable cold blocks with CRC32C + `keccak256` verification on read & parallel scrub (`0/10,000` Keccak errors in Prototype 3). | **Low–Med** (2 wks) |
| **5a** | **Lossless Columnar Zstd Header Archive (`256`-hdr chunks, `parent_hash` elided) + Flat `canonical_hashes` + 9B `hash->num`** | **-8.22** | **87.25** | **Faster:** `O(1)` `pread` for `canonical[num]` & `hash->num` (vs multi-level SST); single-header decode **`55.1 µs` p50** (`0` impact on `engine_newPayload`, unfinalized 1,024-block tail stays in WAL/memtable). | **Low:** Only finalized headers (`<= finalized - 128`) frozen into immutable chunks; `header[N].parent_hash` verified against `canonical[N-1]` and block hash checked on read (`0/4.66M` errors in Prototype 3). | **Low–Med** (2–3 wks; builds on job 1052) |
| **5b** | *(Alt Policy)* **EIP-4444 Post-Merge Headers (`11.2M` hdrs) OR Rolling `90k` Headers + Rolling Bodies/Receipts Pruning** | **-13.88** *(post-merge)* / **-18.46** *(rolling)* | **81.59** / **77.01** *(~82–83 steady)* | **Neutral/Faster:** Keeps genesis + `90k` rolling window (~12.5 days, 350× `BLOCKHASH` window) + prunes old bodies/receipts & drops recomputable receipt `logs_bloom` so long-running nodes stay `< 85 GiB` permanently instead of growing `+140 GiB/yr`. | **Low:** Always retain block `0` (genesis) + `earliest..=latest` canonical linkage; return standard EIP-4444 pruned-history RPC error for expired blocks (matches Geth/Nethermind/Reth). | **Low–Med** (2–3 wks) |
| **6** | **Direct-to-Cold-Shard Streaming Snap Sync** *(peak space & write-amp fix)* | **0.00** *(final)* | **87.25** / **77.01** | **Faster Sync:** Cuts snap sync disk writes from **`741–775 GiB -> ~180–210 GiB`** (3.7× less SSD wear!) and **peak disk from `~275 GiB -> ~115–120 GiB`** (no offline `repack-db` copy needed!). | **Low–Med:** Stream each verified byte-shard directly into final immutable cold shard file, fsync + verify shard subtree root, then retire that shard's staging runs; keep resumable shard manifest. | **Medium** (3–4 wks) |

### Ideas Evaluated & Explicitly Rejected (or Deferred)
- **Replacing `code_hash` with a `u32` index into `ethrexdb.code`:** Saves only `+0.12 GiB` over a self-contained `2 MiB` `CodeDict(64K)` inside state, while creating a catastrophic two-file soundness/crash coupling between state-root calculation and `ethrexdb.code`. **Rejected.**
- **Eliding inline `storage_root` (`29.4M` accounts = `0.88 GiB`):** Once `D=6` anchors are removed, rehashing a dirty `D=6` state bucket would have to fetch sibling contracts' storage slots to reconstruct their `storage_root`, risking extra `130 µs` cross-page NVMe reads on `engine_newPayload`. **Rejected.**
- **16 KiB mutable CoW pages (without Hot/Cold split):** Causes 4× `S3FifoPageCache` slot collapse and 4× CoW write amp on hot pages. **Replaced by Rank 2 (Hot 4 KiB CoW + Cold 16–32 KiB Immutable).**

---

## 4. Prototype Validation on Real Mainnet Data (Slurm Jobs 1090 & 1092)

All prototypes ran strictly read-only on `lab1` against `/var/lib/t3-agents/datasets/ethrex-mainnet/26723627-174b3f6/db/mainnet`:

### Prototype 1 — Anchor Threshold Sweep & Real MPT Keccak Recompute (`job 1090`)
Tested real RLP-encoded MPT `tiny-keccak` hashing on `442K` real accounts and `1.99M` real storage slots from shard `0x80` (`250` dirty account buckets + `400` dirty storage buckets/block):

| Bucket Size (`N`) | Account `p50` (µs) | Storage `p50` (µs) | 8-Core Scalar Block (ms) | AVX-512 8-Lane Est. (ms/blk) | Remaining Total Anchors (GiB) |
|---:|---:|---:|---:|---:|---:|
| 16 | 8.54 | 8.81 | 2.05 | 0.18 | 23.91 *(baseline)* |
| 64 | 33.48 | 32.16 | 5.30 | 0.67 | 5.12 |
| 128 | 65.06 | 63.64 | 10.25 | 1.31 | 2.85 |
| **256** | **129.26** | **125.54** | **19.76** | **2.58** *(~0.9–1.2 avg bucket)* | **1.72** |
| 512 | 257.31 | 247.91 | 37.98 | 5.12 | 1.16 |

*Key nuance:* At threshold `256`, the **average** dirty `D=6` state bucket has only **`26.27`** accounts (`0.11 ms` AVX-512) and the average dirty storage bucket has `~80–120` slots (`~0.6–0.8 ms` AVX-512), while worst-case adversarial gas-bomb buckets stay strictly capped at `<= 256` entries (`~32 µs` AVX-512).

### Prototype 2 — Cold Immutable Columnar State Blocks + `SlotDict`/`CodeDict` + Value Zstd (`job 1092`)
Trained `SlotDict` (`3.70M` entries, count `>=2`) & `CodeDict` (`64K`) strictly on shards `0x00..=0x0F` (1/16th of mainnet), trained 64 KiB zstd value dict on shard `0x81`, and evaluated **strictly held-out** on 4 stratified shards (`0x37, 0x77, 0xB7, 0xF7`: `5,865,001` real accounts + `19,666,754` real slots), normalized to exact mainnet totals (`440.80M` accounts, `1,714.86M` slots):

- **Held-out key hit rates:** `keccak(0..262K)` = **`5.29%`** (`0 B` dict, saves `2.37 GiB`); `SlotDict(3.7M)` = **`18.08%`** (`0.110 GiB` dict, saves `8.11 GiB` net; combined **`23.37%`**!). Full-DB `16M` `SlotDict` (`dups.jsonl`) hits `~26.5%+` (extra `~2.5 GiB` saved).
- **Columnar Accounts (`0` roundtrip errors across `5.87M` accounts):** Keys `12.35 GiB` + Payloads `6.66 -> 3.31 GiB` (`SlimAccountV2 + CodeDict(64K)`) `-> 2.95 GiB` (`+zstd-3`) = **`15.29 GiB`** total!
- **Real Binary Cold Storage Blocks (`0` errors across 20,000 random probes per mode):**

| Cold Block Configuration | Storage (GiB) | +Dicts (GiB) | **Total Flat State (GiB)** | Point Hit `p50` (µs) | Point Miss `p50` (µs) | Roundtrip Errs |
|---|---:|---:|---:|---:|---:|---:|
| `4K` columnar raw (no dicts, no zstd) | 76.57 | 76.57 | **91.87** | 0.86 | 0.17 | 0 |
| `16K` columnar raw | 76.29 | 76.30 | **91.59** | 1.05 | 0.20 | 0 |
| `4K` col + `ValZstd3+dict` (no `SlotDict`) | 65.36 | 65.36 | **80.66** | 1.79 | 0.19 | 0 |
| `16K` col + `ValZstd3+dict` (no `SlotDict`) | 64.28 | 64.28 | **79.58** | 4.05 | 0.22 | 0 |
| `16K` col + `kn` + `SlotDict(3.7M)` + `ValZstd3` | 53.33 | 53.44 | **68.74** | 4.15 | 0.22 | 0 |
| **`16K` col + `kn` + `SlotDict(3.7M)` + FC + `Zstd3`** | **52.43** | **52.55** | **67.84** | **4.25** | **0.24** | **0** |
| `32K` col + `kn` + `SlotDict(3.7M)` + FC + `Zstd6` | 51.61 | 51.72 | **67.01** | 7.33 | 0.25 | 0 |
| `64K` col + `kn` + `SlotDict(3.7M)` + FC + `Zstd6` | 51.29 | 51.40 | **66.69** | 10.82 | 0.27 | 0 |

### Prototype 3 — Similarity-Clustered `CodeSlab v3` & Columnar Zstd Headers (`job 1090`)
- **`CodeSlab v3` (all `3.26M` contracts similarity-sorted by `(len/64, first_96_opcodes_hash)`, evaluated on `815,104` clustered contracts, `0/10,000` Keccak errors):**
  - `64 KiB` raw `zstd-6`: **`5.68 GiB`** (incl. `.cidx`), cold read **`p50 = 28.8 µs`**, `p95 = 45.3 µs` (`3.07×`).
  - **`128 KiB` `evm-split` `zstd-6`**: **`5.08 GiB`** (incl. `.cidx`), cold read **`p50 = 54.2 µs`**, `p95 = 94.2 µs` (`3.44×`).
  - `256 KiB` `evm-split` `zstd-6`: **`4.77 GiB`** (incl. `.cidx`), cold read `p50 = 87.8 µs`, `p95 = 141.7 µs` (`3.66×`).
- **256-Header Columnar Zstd Chunks (`4,665,521` real headers across 10 stratified segments, `0` roundtrip errors):**
  - **`256`-hdr `zstd-3` + flat `canonical_hashes` (`0.80 GiB`) + 9B `hash->num` (`0.22 GiB`)**: **`10.32 GiB`** total (`9.30` headers + `1.02` flat idx), single-header decode **`p50 = 55.1 µs`**, `p95 = 111.7 µs`.
  - **`256`-hdr `zstd-6` + flat idx**: **`10.29 GiB`** total (`-8.22 GiB` vs `18.51 GiB` baseline, 100% lossless).

---

## 5. Measured vs. Estimated Summary

| Item | Status | Basis |
|---|---|---|
| Full `178.647 GiB` byte breakdown (`ethrexdb.dat`, `.code`, `chain_history/`, sidecars) | **100% Measured** | Slurm job 1090 (`audit`, `diff = 0 B`, all `37.33M` pages + `1,270` SSTs + `58` segs) |
| Sync write amp (`741.5 / 774.7 GiB`) & `D=6` / `T5` anchor threshold curves | **100% Measured** | Slurm job 1045 (`rx_rss.txt`) + job 1090 (all `16.77M` `D=6` buckets & `1/16` exact storage contracts) |
| Cold columnar flat state (`67.84 GiB`), `SlimAccountV2+CodeDict`, `SlotDict(3.7M)`, `keccak(n)`, front-coding, `ValZstd3`, lookup latency (`4.25 / 0.24 µs`) | **Measured (Prototyped)** | Slurm job 1092 (`proto-cold-tier`, strictly held-out 4 stratified shards, `0` roundtrip errors) |
| `CodeSlab v3` (`5.08 GiB`, `54.2 µs`) & 256-hdr Columnar Zstd (`10.29 GiB`, `55.1 µs`) | **Measured (Prototyped)** | Slurm job 1090 (`proto-code-headers`, `0` Keccak/RLP errors) |
| Scalar MPT bucket rehash latency (`8.5–257 µs`) | **Measured (Prototyped)** | Slurm job 1090 (`proto-anchors`, real mainnet buckets + `tiny-keccak`) |
| AVX-512 8-lane block merkle delta (`~0.9–1.2 ms`), `2.0 GiB` Hot CoW overlay + `0.14 GiB` fence index + `1.90 GiB` upper tree framing, full-DB `16M` `SlotDict` extra `-2.5 GiB`, peak sync disk (`~115–120 GiB`) | **Estimated** | Grounded in measured job 1090/1092 curves, `dups.jsonl` full-DB scan, and `flat_staging.rs` architecture; needs end-to-end `engine_newPayload` replay validation once implemented |
| Other clients' disk footprints (Geth PBSS, Reth V2, Erigon 3, Nethermind Flat/Paprika) | **Published / Literature** | Client docs & mainnet `db inspect` / `db stats` benchmarks (ranges reflect pruning & chain-height variance) |
