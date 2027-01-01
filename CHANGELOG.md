# Ethrex Changelog

## Soundness

See [`soundness/CHANGELOG.md`](./soundness/CHANGELOG.md) for the full detailed soundness changelog, permanent bug-and-audit ledger, invariant history, and verification notes.

### 2026-12-26

- **Wave A Stage 3b — Pure-Rust `EthrexDbPureRust` `SIGKILL`, Differential Equivalence & SST Archival Soundness ([#8105](https://github.com/lambdaclass/ethrex/pull/8105)):** Wired `soundness/backend_equiv/tests/pure_rust_sigkill_and_equiv.rs` into `make -C soundness backend-equiv` & PR CI covering 3-way `RocksDB == EthrexDbHybrid == EthrexDbPureRust` metamorphic equivalence, real OS `SIGKILL` & failpoint `SIGABRT` reorg crash-recovery on the zero-RocksDB pure-Rust stack, and 5k-entry SST archival checkpoint + `ethrex doctor` CRC verification.
- **`ethrexdb 2ad1b338` P0 Formal Soundness Suite ([#8106](https://github.com/lambdaclass/ethrex/pull/8106)):** Bumped `ethrexdb` to `2ad1b338`, pulling in `lambdaclass/ethrexdb#43` (43 Kani MIR proofs, TigerBeetle VOPR liveness, Pebble 7-config metamorphic + shrinker, Jepsen WGL linearizability, `BlockJournal` S8, S10 gas-bomb) verified across `backend_equiv` and `pure_rust_sigkill_and_equiv`.
- **Consensus/Spec Soundness Wave (`P0.C1`–`P0.C5`, `P1.S3`) & Guest v2 ZK-Soundness:**
  - `P0.C1` & `P0.C2` ([#8037](https://github.com/lambdaclass/ethrex/pull/8037)): EF/Hive skip inventory guard, consensus metamorphic & 31-mutation matrix, and `execute_block` body validation fix.
  - `P0.C3` & `P1.S3` ([#8041](https://github.com/lambdaclass/ethrex/pull/8041)): 18-precompile differential verification vs `revm`, EIP-7702 edge cases, and 36M-gas DoS suite.
  - `P0.C4` ([#8045](https://github.com/lambdaclass/ethrex/pull/8045)): Engine API & fork-choice adversarial consensus matrix across RocksDB and EthrexDB v6.
  - `P0.C5` ([#8049](https://github.com/lambdaclass/ethrex/pull/8049), [#8012](https://github.com/lambdaclass/ethrex/pull/8012)): EIP-6110 32-byte ABI validation fix & MPT/roots differential consensus matrix.
  - Guest v2 ZK-Soundness & Parity ([#8053](https://github.com/lambdaclass/ethrex/pull/8053), [#8051](https://github.com/lambdaclass/ethrex/pull/8051)): Fixed `BLOCKHASH` age-256 fixture, added end-to-end Guest v2 ZK-soundness suite, and enforced stateless witness, consensus math, and system-call parity.
- **Engine, P2P, RPC & L2 Defensive Hardening ([#8079](https://github.com/lambdaclass/ethrex/pull/8079), [#8088](https://github.com/lambdaclass/ethrex/pull/8088), [#8013](https://github.com/lambdaclass/ethrex/pull/8013), [#8014](https://github.com/lambdaclass/ethrex/pull/8014), [#7973](https://github.com/lambdaclass/ethrex/pull/7973), [#8074](https://github.com/lambdaclass/ethrex/pull/8074), [#8076](https://github.com/lambdaclass/ethrex/pull/8076), [#8080](https://github.com/lambdaclass/ethrex/pull/8080), [#8043](https://github.com/lambdaclass/ethrex/pull/8043)):** Enforced forkchoice compliance & atomic reorg rollback, hardened tx fees, system calls, RLPx `Ctr128BE` / eth-wire bounds, range-proof bounds, EIP-868 1280-byte discv4 limit, ENR validation, `eth_getProof` storage-key bounds, split `eth/70` receipt continuations, and L2 sequencer P2P signature verification.

### 2026-12-16

- **100% of P0 Soundness (`P0.G1`–`P0.G6`) + `P1.G1` + `P1.G2` merged on `main`:**
  - `P0.G4` ([#7980](https://github.com/lambdaclass/ethrex/pull/7980)): Real hybrid OS `SIGKILL` crash-recovery (`mid-commit`, `mid-reorg` Prague/Amsterdam), corrupt `.lidx`/`.sflt`/`.sflt.tmp` fail-closed verification, and 7-mutation invalid-block parity.
  - `P0.G5` ([#7982](https://github.com/lambdaclass/ethrex/pull/7982)): Real 6-peer RLPx Snap Sync metamorphic equivalence (`Full Sync RocksDB == Full Sync EthrexDB v6 == Snap Sync EthrexDB v6 + .lidx + CodeSlab + healing + cold restart + Block-STM + stateless + deep reorg + Amsterdam BAL Snap/2 + Byzantine proof rejection`).
  - `P0.G6` ([#7985](https://github.com/lambdaclass/ethrex/pull/7985)): Full-block multi-tx (192 Prague+Osaka txs) & 21-case mutated-invalid 6-way differential verification against independent `revm 43.0.3` oracle.
  - `P1.G1` ([#7989](https://github.com/lambdaclass/ethrex/pull/7989)): Bounded arithmetic proofs (`u256_div` Knuth-D witnesses, BN254 Barrett, 3-way `CLZ`/`SDIV`/`SMOD`/`EXP`) + Alive2-style 4-way non-TCO & 3-way TCO LEVM BB-IR translation validation + 5 optional Kani CBMC harnesses + fixed `snap_sync_metamorphic_equiv.rs` RocksDB `open_read_only` CI race.
  - `P1.G2` ([#7996](https://github.com/lambdaclass/ethrex/pull/7996)): 5-phase delta-minimization VOPR shrinker, 6 checked-in deterministic corpus fixtures (`soundness/corpus/vopr/`), parallel multi-seed sweep runner (`make -C soundness vopr-sweep`), and `MC-1` KZG priority fence & Snap Sync Phase 4 live RLPx `InconclusiveAncestry` fault-injection coverage.
- **EIP-8141 `RECEIPTS_V2` deferred-flush codec fix ([#7999](https://github.com/lambdaclass/ethrex/pull/7999)):** Fixed `Store::flush_block_data` to use `Receipt::encode_storage()` instead of `encode_to_vec()` (preserving EIP-8141 frame-receipt top-level success & aggregated logs on deferred flush) with regression test.

### 2026-12-15

- **Permanent Soundness Bug & Audit Ledger (`VOPR-Finding-1` fix, `#7939`, `#7940`, `#7934`, `#7931`, `#7933`):** Fixed `VOPR-Finding-1` in `crates/storage/integrity.rs` so a corrupted canonical header at the tip or during the durable-head walk reports `ProblemKind::CorruptHeader` instead of silently rewinding `durable_head` by 1 (with regression tests and tightened VOPR tip bit-flip probe); logged all bugs found and fixed across our soundness work in [`soundness/CHANGELOG.md`](./soundness/CHANGELOG.md) (merged `#7931` 32-bit/zkVM `RETURNDATACOPY` `checked_add` overflow, merged `#7939` 3 simulated L2 PCT actor concurrency races, merged `#7934` P0 `debug_executionWitnessByBlockHash` validated-block requirement, merged `#7940` Mega-Batch #4 `environment.rs` portable address fix + `-41` net `unsafe` reduction `1,281 → 1,240` + Two-Tier `ConflictCircuitBreaker` + 8 Block-STM adversarial tests in `soundness/Makefile`, and merged `#7933` P0 RocksDB/FCU/Reorg `U1`/`U2`/`U4` + indeterminate-commit + ARM 2 MiB `Box::pin` stack fix).

### 2026-12-14

- **Miri torture suite & P1 `RETURNDATACOPY` fix (`#7931`):** Fixed LEVM `RETURNDATACOPY` `src_offset + len` integer overflow and added Miri torture tests covering `#7919`–`#7926`.
- **Root `soundness/` workspace (`#7930`):** Added standalone zero-leakage `soundness/` workspace (Model–Code Drift Guard, exhaustive `52,214,775`-state `EngineApiAndReorgCoherence.tla` TLC + Rust BFS model, `parallel_equiv` pipeline equivalence & live/RocksDB reorg suite, and 21-mutant planted-bug gate).

## Observability

### 2026-06-03

- Reduce allocations and clones [#6782](https://github.com/lambdaclass/ethrex/pull/6782)

### 2026-05-27

- Add BAL (EIP-7928) Prometheus instruments (`bal_blocks_total`, `bal_size_bytes`, `bal_size_bytes_histogram`, `bal_account_count`, `bal_slot_count`) and a BAL row in the `ethrex_l1_perf` Grafana dashboard [#6678](https://github.com/lambdaclass/ethrex/pull/6678)

## Architecture, Storage & CLI

### 2026-12-26

- **Wave A RocksDB Removal — Stages 2a through 3a (`EthrexDbPureRust` + Disk-Backed Immutable SST Index):**
  - Stage 2a ([#8010](https://github.com/lambdaclass/ethrex/pull/8010)): Elided redundant `ACCOUNT_CODE_METADATA` and `STATE_HISTORY` sidecar traffic.
  - Stage 2b ([#8033](https://github.com/lambdaclass/ethrex/pull/8033)): Added pure-Rust `EthrexDbChainHistory` & `EthrexDbPureRustBackend`.
  - Stage 2c ([#8050](https://github.com/lambdaclass/ethrex/pull/8050)): Shipped opt-in `--storage-backend ethrexdb-pure`, read-only `ethrex doctor` checks, and zero-RocksDB E2E verification.
  - Stage 3a ([#8104](https://github.com/lambdaclass/ethrex/pull/8104)): Added disk-backed immutable SST index (`idx-NNNNNN.sst`, Manifest v3 with v2 backward compatibility, `ethrex doctor` SST CRC verification & reporting, `< 8 KiB` manifest for 20k keys, `0.0%` import regression on `lab1`, zero new `unsafe`).
- **`v35.0.0` Release, EthrexDB Schema Versioning & `ethrexdb 2ad1b338` ([#8096](https://github.com/lambdaclass/ethrex/pull/8096), [#8100](https://github.com/lambdaclass/ethrex/pull/8100), [#8106](https://github.com/lambdaclass/ethrex/pull/8106)):** Preserved existing RocksDB datadirs on upgrade, versioned EthrexDB schema, shipped Linux L1 release binaries with EthrexDB + `io_uring`, bumped version to `35.0.0`, and pinned `ethrexdb 2ad1b338` (bringing in opt-in L2 `BlockJournal`, prepared proofs + hardened `CodeSlab`, `SimulationMerkleArena`, upper state trie caching + SIMD split/leaf proofs + sorted batch reads, and P0 soundness).
- **Flagship Ecosystem Stage 1 Crates Shipped:**
  - **`ethrex fork` & Git-Style Branching ([#8023](https://github.com/lambdaclass/ethrex/pull/8023), [#8047](https://github.com/lambdaclass/ethrex/pull/8047)):** Zero-copy EthrexDB/LEVM Anvil replacement with verified RPC, soundness suite, Git-style branching, and exact cross-branch state diffs (`ethrex_branch*`).
  - **Ethrex Streams Stage 1 & Local Dune Analytics ([#8029](https://github.com/lambdaclass/ethrex/pull/8029), [#8052](https://github.com/lambdaclass/ethrex/pull/8052)):** Out-of-process crash-isolated execution stream + 1-command Local Dune Analytics sink into DuckDB, SQLite, and Parquet.
  - **Instant Sync (`--syncmode witness`) Stage 1 ([#8039](https://github.com/lambdaclass/ethrex/pull/8039)):** Witness-first stateless sync foundation.
  - **`ethrex-rpc-replica` Stage 1 ([#8056](https://github.com/lambdaclass/ethrex/pull/8056)):** Standalone horizontal read-only RPC scaling replica.
  - **`ethrex-verified-rpc` ([#8054](https://github.com/lambdaclass/ethrex/pull/8054)):** Zero-trust cryptographically-verified RPC crate & local LEVM verifier.
  - **`ethrex-archive-lite` ([#8057](https://github.com/lambdaclass/ethrex/pull/8057)):** Reverse state-diff archive engine.
  - **`ethrex-gigagas-bench` ([#8055](https://github.com/lambdaclass/ethrex/pull/8055)):** Reproducible EIP-7928 BAL Gigagas/s benchmark (**10.37 Ggas/s** exec-only / **4.01 Ggas/s** full import on on-disk EthrexDB v6).
- **Typed Config Wave C Steps 2–3, `spawned 0.9.2`, Amsterdam Mainnet & Live Metrics ([#8008](https://github.com/lambdaclass/ethrex/pull/8008), [#8032](https://github.com/lambdaclass/ethrex/pull/8032), [#7922](https://github.com/lambdaclass/ethrex/pull/7922), [#8018](https://github.com/lambdaclass/ethrex/pull/8018), [#8005](https://github.com/lambdaclass/ethrex/pull/8005), [#8036](https://github.com/lambdaclass/ethrex/pull/8036)):** Added typed `[storage.ethrexdb]` & `[storage.self_heal]` sections in `ethrex.toml` + `ethrex doctor` + env-var deprecation warnings, migrated L1/L2 to `spawned 0.9.2`, scheduled Amsterdam on Mainnet, upgraded the landing page with live Mainnet metrics & MPBC dashboard, and published [`docs/research/next_frontier_products.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/next_frontier_products.md).

### 2026-12-16

- **Typed `ethrex.toml` configuration file (`--config`) ([#8002](https://github.com/lambdaclass/ethrex/pull/8002)):** Added validated, `#[serde(deny_unknown_fields)]` typed `EthrexConfig` with 9 sections (`[node]`, `[mempool]`, `[storage]`, `[sync]`, `[p2p]`, `[rpc]`, `[metrics]`, `[builder]`, `[runtime]`), strict `CLI > env > ethrex.toml > default` precedence, drift-proof [`docs/l1/running/ethrex.toml.example`](https://github.com/lambdaclass/ethrex/blob/main/docs/l1/running/ethrex.toml.example), and complete 42-var operational audit (zero new external crates, zero new `unsafe`, zero new env vars).
- **RocksDB removal, stage 1 — `ChainHistoryStore` zero-overhead trait boundary ([#7998](https://github.com/lambdaclass/ethrex/pull/7998)):** Audited & programmatically partitioned all 22 RocksDB sidecar tables in `EthrexDbHybridBackend`, extracted statically-dispatched `ChainHistoryStore` (`#![forbid(unsafe_code)]`), and verified an end-to-end pure-Rust non-RocksDB hybrid backend test preparing for complete Stage 2 RocksDB removal.
- **Roadmap & Architecture Research ([#8000](https://github.com/lambdaclass/ethrex/pull/8000)):** Added research specs [`docs/research/instant_sync_and_local_fork.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/instant_sync_and_local_fork.md) (`ethrex fork --attach`, `ethrex fork --instant`, `ethrex --syncmode witness`) and [`docs/research/ethrex_streams.md`](https://github.com/lambdaclass/ethrex/blob/main/docs/research/ethrex_streams.md) (`Ethrex Streams` out-of-process reorg-aware event/state-diff feed).

## Perf

### 2026-12-31

- **Databases take about a quarter less space ([#8148](https://github.com/lambdaclass/ethrex/pull/8148)):** new state files keep fewer Merkle hashes and fuller pages, bytecode is compressed, and old finalized headers move to compact files while the node runs. No data is dropped. A Mainnet database takes about 125 GiB instead of 168. An existing one opens as it is and moves its headers. `ethrex repack-db` writes a copy with all of the savings. **Going back to an earlier release after the upgrade needs a backup of the datadir from before it, or a new sync.** The earlier release refuses the database with an error and does not change it. See [Compact databases](./docs/l1/fundamentals/databases.md#compact-databases).
- **Blocks run about 2% faster on Mainnet ([#8117](https://github.com/lambdaclass/ethrex/pull/8117)):** the hash of a storage slot is worked out once for its reads and the state root, contracts that are called again (also through an EIP-7702 delegation) share their code without a counter that all threads write, and history checksums take eight bytes at a time. On a node that follows Mainnet, `engine_newPayload` took 2.2% less time (95% interval 0.1% to 4.2%, 2,323 blocks, 36 node starts).
- **Storage healing indexes more contracts at the same time ([#8143](https://github.com/lambdaclass/ethrex/pull/8143)):** when the pivot of a snap sync has to change, the memory for this follows that of the host instead of a fixed limit of four contracts. In two Mainnet syncs that were made to heal, one run each, 25 contracts per second were healed instead of 14, not counting the about 30 largest ones. The whole sync took the same time, as healing was less than a minute of it.

### 2026-12-30

- **Snap sync downloads faster and survives bad peers ([#8138](https://github.com/lambdaclass/ethrex/pull/8138)):** header batches download at the same time, peers are asked as fast as they answer, an aged pivot is kept if storage finishes on it, and checks run beside the download. Headers that do not fit are requested from other peers instead of starting the sync over. Cold Mainnet syncs on 1 Gbps took 1,268 s to 1,308 s, against 1,838 s before.

### 2026-12-29

- **Snap sync overlaps more of its work with the download ([#8116](https://github.com/lambdaclass/ethrex/pull/8116)):** EthrexDB v6 shards are built by byte during bulk storage, the pivot rotates early when storage would outlive it, contract storage and bytecodes download during the state heal, and the header chain is validated beside the final build. Two cold Mainnet syncs on 1 Gbps took 1,815 s and 1,775 s, against 2,085 s and 2,557 s for the base.

### 2026-12-26

- **Snap Sync Phases 4.5 → 6.6 — Streaming Per-Shard EthrexDB v6 Bulk Build & Pipelining ([#8007](https://github.com/lambdaclass/ethrex/pull/8007), [#8009](https://github.com/lambdaclass/ethrex/pull/8009), [#8020](https://github.com/lambdaclass/ethrex/pull/8020), [#8022](https://github.com/lambdaclass/ethrex/pull/8022), [#8026](https://github.com/lambdaclass/ethrex/pull/8026), [#7995](https://github.com/lambdaclass/ethrex/pull/7995)):** Added 90s fresh-head probe + async staging GC + bg post-snap flush (`#8007`), fast-peer 1 MiB storage pipelining + streaming bg bytecodes (`#8009`), streaming per-shard EthrexDB v6 bulk build (`#8020`), single-pass mega-contract clear + 8 bg v6 workers + concurrent `CodeSlab` scrub (`#8022`), deferred proactive pivot refresh + cooperative hard-cancel on stale v6 workers (`#8026`), and `snap/2` stall / pivot retry hardening (`#7995`).
- **EthrexDB v6 Engine, Warm-Start & Checkpointing Overhaul ([#8017](https://github.com/lambdaclass/ethrex/pull/8017), [#8019](https://github.com/lambdaclass/ethrex/pull/8019), [#8025](https://github.com/lambdaclass/ethrex/pull/8025), [#8027](https://github.com/lambdaclass/ethrex/pull/8027), [#8028](https://github.com/lambdaclass/ethrex/pull/8028), [#8038](https://github.com/lambdaclass/ethrex/pull/8038), [#8040](https://github.com/lambdaclass/ethrex/pull/8040), [#8065](https://github.com/lambdaclass/ethrex/pull/8065), [#8106](https://github.com/lambdaclass/ethrex/pull/8106)):** Wired RAM-only `CodeSlab::get_len`, `8 GiB` UTILITY `FlatStateCache` + hot-page rehydration, exact-4 KiB slabs + SIMD Keccak/Split16, periodic `SIGKILL`-safe hot-page hint checkpointing, `-0.66 ms` UTILITY / `-1.23 ms` SIGMA wins (`#8038`), deferred Auth-RPC listen + synchronous `SIGTERM` drain eliminating the 4.18s UTILITY rollout spike (`#8040`), checkpointing/RPC/witness overhaul (`#8065`), and `ethrexdb 2ad1b338` (`#8106`, `-4.5%` on `lab1` A/B import).
- **RPC, Simulation & Witness Acceleration ([#8030](https://github.com/lambdaclass/ethrex/pull/8030), [#8090](https://github.com/lambdaclass/ethrex/pull/8090), [#7863](https://github.com/lambdaclass/ethrex/pull/7863), [#7869](https://github.com/lambdaclass/ethrex/pull/7869)):** Delivered **1.5×–3.9× RPC speedup** via zero-clone RPC context, fast EthrexDB state reads, and `ArcSwap`/hex/blob-fee wins (`#8030`); accelerated `eth_simulateV1` with `SimulationMerkleArena`, persistent EVM, native system contracts, and streaming JSON (`#8090`); isolated block reads from log/fee-history scans (`#7863`); and moved witness precomputation off the payload path (`#7869`).
- **Execution & Allocator Wins ([#8006](https://github.com/lambdaclass/ethrex/pull/8006), [#8031](https://github.com/lambdaclass/ethrex/pull/8031), [#7789](https://github.com/lambdaclass/ethrex/pull/7789), [#7963](https://github.com/lambdaclass/ethrex/pull/7963)):** Eliminated `not_ready` cold head-launch delay & mid-window starvation (`#8006`), parallelized tail-monster sender recovery (`#8031`), enabled jemalloc `metadata_thp:auto` + `thp:always` on Linux (`#7789`), and fixed 64 KiB page builds on `aarch64` Linux (`#7963`).

### 2026-12-16

- **Sub-50-minute Cold Mainnet Snap Sync (`2h 35m` → `49m 48s` @ `4.08 GiB` RAM, `171 GiB` disk):**
  - Phase 3 ([#7974](https://github.com/lambdaclass/ethrex/pull/7974)): Disk-backed sliding-window flat staging + direct 16-shard parallel EthrexDB v6 bulk build → `56m 49s` at `4.32 GiB` peak `VmHWM`.
  - Phase 4 ([#7992](https://github.com/lambdaclass/ethrex/pull/7992)): Unblocked parallel flat storage writers (`2.23M slots/s`, `5m 00s` Accounts, `22s` final healing) + 4 production pivot/publication reliability fixes → **`49m 48s` (`47m 25s` activated, `41m 29s` pure work) at `4.08 GiB` peak snap `VmHWM`**.
  - Pinned `ethrexdb 4b852e2` ([#8003](https://github.com/lambdaclass/ethrex/pull/8003)): Disjoint-prefix batched `verify_inline_merkle_v2` cutting full Mainnet snapshot verification by **`-25.5%` (`64.15s → 47.77s`)**.
- **Execution, EthrexDB v6 & Multi-Core Coordination Sprint (`SIGMA` #1 on Eth PandaOps Labs; `UTILITY` closing to #1):**
  - Wave-1 `always_active` pre-Merkle sink fix ([#7977](https://github.com/lambdaclass/ethrex/pull/7977)): `-1.92%` `ccd16`, `-3.02%` `cold_ccd16`.
  - `prepare_finish` overlap + coalesced waves + archival RocksDB throttle ([#7978](https://github.com/lambdaclass/ethrex/pull/7978)): `16/16` paired wins (`-5.27%` `ccd16`, `-9.17%` `mask6t`, `p99 -6.42 ms`).
  - Seer-Lite + constrained-CPU `AutoUringBuffered` cold-feeder ([#7981](https://github.com/lambdaclass/ethrex/pull/7981)): `-12.21 ms` `SIGMA` `p99`.
  - Pinned `ethrexdb bc4ee89` ([#7986](https://github.com/lambdaclass/ethrex/pull/7986)): On-demand warm Merkle anchors (`100/100` warm skips) + bounded 1 GiB `HotStorageBucketCache` + parallel `verify_inline_merkle_v2` (`5/5` profiles faster: `ccd16 -0.55 ms`, `mask6t -0.91 ms`, `cold_ccd16 p99 -6.53 ms`, `buf_cold_mask6t p95 -9.47 ms`).
  - `UTILITY` `48–64 GiB` cache tier upgrade (`6 → 16 GiB` page cache, `2 → 4 GiB` `FlatStateCache`), `-40` unused RocksDB `io_uring` rings, & `MC-1` `newPayload`-active KZG priority fence ([#7987](https://github.com/lambdaclass/ethrex/pull/7987)) + Two-Stage Warm Head Window & low-core KZG cap ([#7988](https://github.com/lambdaclass/ethrex/pull/7988), `4/4` `mask6t` wins, `-2.37 to -3.93 ms` on `477–526`-tx blocks).
  - Tier-3 `ReadAhead` cold-block discovery tail collapse fix ([#7990](https://github.com/lambdaclass/ethrex/pull/7990)): `0/12` collapses, `SIGMA p99 -8.09 ms`, `-29.6 ms` on `blk 26539896`.
  - SIMD-batched `engine_newPayload` `tx_hash` + `OrderedTrie` leaf/branch hashing ([#7991](https://github.com/lambdaclass/ethrex/pull/7991)): `decode+roots -22%..-35%`, `OrderedTrie::root -48%..-50%` (100% `no_std`).
  - `MC-2` thread-pool consolidation ([#7993](https://github.com/lambdaclass/ethrex/pull/7993)): `-17` threads on 16c (`87 → 70`), `-7` on 6c (`48 → 41`), lazy RocksDB `shard-read` `io_uring` gating; `ccd16 11.67 ms` (`-2.74%`, `4/4w`), `mask6t 17.36 ms` (`-4.26%`), `buf_cold_mask6t p99 -5.55 ms`.
  - `run_merkleization_v2` Core-0 preemption fix + `R4` protected-tier mempool verified-sender promotion + ascending `ecrecover` cursor + multi-chunk parallel tail receipts ([#7997](https://github.com/lambdaclass/ethrex/pull/7997)): `mask6t 6/6w -0.74 ms` (`High-Tx >=350: -0.95 ms`), `ccd16 5/6w -0.31 ms` (`p99 -1.51 ms`), `buf_cold_mask6t p99 -4.03 ms`.
  - `R1` wait-free `NewPayloadPriorityFence` ([#8001](https://github.com/lambdaclass/ethrex/pull/8001)): Lock-free/syscall-free `newPayload` fence coordinating `AutoSfltCoordinator`, FCU pool maintenance, datadir size sampler, and RocksDB metrics collector (`200 ms` anti-starvation cap).

### 2026-12-14

- **Mega-Batch #3 (`#7932`):** SIGMA 32 GiB RAM/thread rebalance, deeper cold `ReadAhead` and warm-chain shadow prewarm, `2×` BN254 `MULMOD` + ADX `g1`, and `O(N)` `OrderedTrie` / `CALL`-`LOG` trim.

### 2026-12-13

- Hash small storage tries on the calling thread during snap/2 reconstruction. Across five local trials per build with synthetic flat state, median reconstruction time fell from 5.650 s to 1.762 s for 250,000 accounts and from 2.806 s to 1.172 s for 100,000 accounts including a 500,000-slot contract. This measures reconstruction through pivot root verification only. [#7923](https://github.com/lambdaclass/ethrex/pull/7923)

- Stream verified snap/1 storage subtrees to disk and overlap account trie construction with storage and bytecode downloads. Across five paired runs on six loopback peers, median state sync time fell from 2.430 s to 0.733 s for 250,000 accounts and from 1.517 s to 0.765 s for a workload with a 500,000-slot contract. These measurements preceded the final scheduling changes and exclude public-network sync and head catch-up. [#7923](https://github.com/lambdaclass/ethrex/pull/7923)

### 2026-12-08

- Reduce LEVM transaction overhead by storing initial warm addresses inline and reusing call frame buffers: 2,000-block warm mainnet replay improves mean block time by 0.34%; paired live mainnet validation with a 31 GiB memory limit improves block time 18.49 → 18.17 ms (−1.75% raw, −2.89% net), with p99 down 13.9%.

- Protect execution state by partitioning the RocksDB block cache and disabling cache fills for snap serving: paired live mainnet block time improves 15.073 → 14.896 ms (−1.18% raw, −3.44% net), with 19.4% fewer NVMe read bytes; block time remains neutral under a 31 GiB memory limit.

- Extend reactive read-ahead to wave-2 and non-publishing prelaunch runs, start the server earlier, and separate reactive triggers from store classification: 5,000-block cold mainnet replay total time −8.72%; paired live mainnet block time 20.64 → 20.47 ms (−0.80%), with p99 down 11.0% under a 31 GiB memory limit.

- Reduce merkle drain by flushing streaming updates based on gas and pending storage writes, batching shard messages, and prefetching while peers finish routing: 2,000-block mainnet replay with 24 threads and warm caches improves block time 13.01 → 12.845 ms (−1.27%); a 375-block paired live mainnet soak on a node limited to 31 GiB RAM improves block time 19.87 → 19.29 ms (−2.91%, 95% CI [−4.02%, −1.83%]), with merkle drain down 9.12% and block-time p99 down 7.82%.

- Reduce LEVM return-data allocation and dispatch overhead by storing returns of up to 64 bytes inline and handling caller-memory `CALLDATACOPY` within TCO: 2,000-block mainnet replay with 24 threads and warm caches improves block time 13.06 → 12.81 ms (−1.91%); paired live mainnet execution improves 11.88 → 11.57 ms (−2.65%, 95% CI [−3.84%, −1.48%]), with block-time p99 down 4.41% on a node limited to 31 GiB RAM.

- Reduce LEVM call and transaction overhead by combining memory expansion with calldata views, reusing callee lookups, skipping disabled-tracer storage allocation and canonical empty-code snapshots, and separating transient-storage undo entries from the main journal: 2,000-block mainnet replay with 24 threads and warm caches improves block time 13.09 → 12.93 ms (−1.18%); a 377-block paired live mainnet soak improves 15.27 → 14.53 ms (−4.85%, 95% CI [−7.40%, −2.18%]), with p99 down 6.32% on a node limited to 31 GiB RAM.

### 2026-12-07

- Keep `STORAGE_FLATKEYVALUE` reads enabled on upgraded legacy unversioned databases (`last_written == [0xff]` without `fkv_wipe_clean_version` and with no active deep-reorg marker) instead of falling back permanently to storage trie walks, while preserving `storage_flat_reads_wipe_safe()` accuracy, deep-reorg invalidation/clean rebuilds, unrecognized-version guards, and opt-in strict mode via `ETHREX_STRICT_FKV_WIPE_CLEAN=1`.

### 2026-12-06

- Allow the publishing first transaction of a split heavy-sender group and prelaunched heavy tail transactions to trigger Wave-1 Tier-3 read-ahead, and raise same-sender chain lookahead from 3 to 5 follow-up transactions.

- Read ahead past guards and along a sender's chain of heavy transactions: a read-ahead now continues after its first round unless zero new keys were found or budgets fell short (partial grant), and after up to three low-yield rounds in which every rerun failed, as up-front discovery does, so a transaction that checks one or two owner or configuration slots against values a rerun cannot make up no longer ends its read-ahead at those slots. A warming run of a sender's whole group now posts each of its heavy transactions for a Wave-1 read-ahead, not only lone ones, and Wave 1's direct read-ahead posts get one block's gas and 16 permits per block (was half a block and 8). Each serviced post that finds a transaction cold then discovers, two rounds each and on the same lane's budgets (refunding unattempted batches on preemption and releasing claims if discovery cannot start), up to three of the same sender's next heavy transactions within 64 positions that are not yet warmed, executed, or claimed by another read-ahead, yielding at once when execution—or Wave 1 on its own lane—posts a transaction.

- Use RocksDB hybrid Ribbon filters on the bottommost level (`L6`, `bloom_before_level = 6`, 10-bit Bloom equivalent) with `optimize_filters_for_memory = true` for `account_trie_nodes`, `storage_trie_nodes`, `account_flatkeyvalue`, and `storage_flatkeyvalue` (opt-out back to plain Bloom via `ETHREX_ROCKSDB_RIBBON_FILTER=0`), trimming L6 filter memory by ~28.6% (~1.5 GiB freed inside the bounded HyperClockCache on 32 GiB mainnet nodes) while keeping L0–L5 and steady-state L0→base drain on fast Bloom and preserving bidirectional Bloom/Ribbon SST compatibility.

- On Linux, lower CPU (`nice +19`) and I/O (`IOPRIO_CLASS_IDLE`) priority on RocksDB's process-wide default `Env` `LOW` background compaction thread pool after opening the database (leaving the `HIGH` memtable-flush pool at normal priority; process-wide opt-out at startup via `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY=0`), so background compactions yield to foreground `newPayload` bursts and cut tail latency across both high-core and low-core hosts.

- Recover a long EIP-7702 authorization list's authorities in parallel before Amsterdam (which charges each authorization's gas as it is applied, so its lists stay recovered one at a time): execution recovers 64 or more on up to eight threads that it works alongside, claiming 16 at a time so a busy host is never slower than one recovery at a time, and a warming run on the rayon pool splits 8 or more over the pool; each authorization is then applied in order exactly as before. The block warmer pre-recovers up to 768 authorizations per block (was 256), a batch of 8 or more in parallel on its pool, and an authorization's signed message is encoded on the stack.

- Give a block's Core-0 read-ahead three times the block's gas limit instead of one (Wave 1 keeps half of one): every discovery rerun reserves its transaction's whole gas limit, so a block holding five to seven heavy transactions ran out after the first few, leaving the rest to read their cold state one key at a time. Discovery fetches now check for cancellation before every chunk of 512 keys (4,096 for bytecodes, which the store reads in parallel only in large batches), a Wave-1 discovery whose fetch was cut short ends instead of warming over unfetched keys, and a discovery view records at most as many misses as a lane may fetch.

- Discovery of cold loops over contract calls: when every slot-answer rerun of a discovery round fails, one of them after missing an account other than the sender and the block's fee recipient, the round makes one more rerun answering the missing accounts other than the sender as callable stubs that return one word, so a loop of calls that require their callee to have code is found in one round instead of one callee per round. On a cache miss the sender and its code are answered as absent; values the cache holds always take precedence. The stub rerun comes after the existing slot-answer reruns, which still run first, and the round keeps the keys of all of them. An up-front discovery also continues after up to three low-yield rounds in which every rerun failed, and may run up to 8 rounds for each eligible transaction and 16 reruns in total per block.

### 2026-12-05

- Replace the state carried from one block's cache to the next with a persistent flat state cache of storage slots and accounts (256 locked shards each, 2-bit SIEVE eviction, allocation held to its byte budget): blocks, the block warmers and the mempool prewarmer read it through their own cache first, which keeps every account and slot it answers, and fill it at the state they run on, each validated block's changes are applied to it in place, written contracts keeping the storage roots merkleization wrote into their leaves, and a cleared account's slots are hidden at once by a fresh wipe generation. It can undo up to its last 64 blocks (fewer when their undo entries pass 32 MiB), so a block forked off one of them runs through a read-only overlay and a shallow reorg moves the cache in place; a deeper reorg empties it, queued blocks included. A slot it misses is read with the cached account's storage root, without looking the account up again. Hosts with 8 to 32 GiB get 2 GiB for it and a 1.25 GiB default bytecode cache, and their RocksDB block cache ceiling drops to 10 GiB, which shrinks the block cache only where 40% of memory exceeds 10 GiB (hosts above 25 GiB); larger hosts get 4 GiB and keep the 12 GiB and 2 GiB defaults; smaller hosts and in-memory stores run without it.

### 2026-12-04

- Bound the RocksDB `io_uring` rings batched reads leave behind under `rocksdb-io-uring`: only a fixed set of long-lived threads runs batched reads, so the process holds at most 113 rings instead of one per short-lived reader thread; flat-table batches, including their trie fallback, read one state that no trie commit can straddle, and fail at a state the disk no longer leads to; and their shards run on persistent threads, 16 keys per shard and at most 16 in flight per batch.
- Heavy-transaction discovery: an eligible single-transaction warming unit with a gas limit above 10M is discovered as warming starts, on a warm store as on a cold one (up to 6 rounds, 10 reruns per block, its reruns, small fetch batches and warming run stopping once execution reaches it), and read-ahead discovery answers the storage the cache lacks along a `1` → every byte set → `0` ladder, so batch claims, mints and payouts over many cold items fetch their state together instead of one key at a time.

### 2026-12-03

- Cold-store classifier hardening, hybrid P-core affinity guard, priority-lane carry + coalesced trie warming, thread-pool consolidation, NUC mid-exec pre-collect deferral, and LEVM `SSTORE`/`CALL` optimizations (pure safe Rust except a Linux-only `!Send` `sched_setaffinity` RAII guard, zero DB schema changes):
  - **Cold-store classifier (`crates/vm/backends/levm/mod.rs`, `crates/vm/levm/src/db/mod.rs`, `crates/storage/store.rs`, `crates/storage/trie.rs`):** removes Tier-3 `ReadAhead` (`FetchSampling::LocalOnly`) from voting in the global cold-store EWMA, counts completed first-pass zero-miss hits only on pre-block carried-cache entries (suppressed whenever any batch, header, bytecode, or Core-0/Wave-1 backing-store read exceeded the disk threshold), scores per-shard FlatKV / trie / bytecode batches by actual backing-store reads with fixed-point ratio preservation (excluding in-memory caches and RLP/jumpdest decode), accumulates whole-block per-source weights (`discovery=12`, `static=8`, `execution=4`, `wave1=4` max steps/block; `<= 4` weight/sample; capped at 24 total steps/block) committed monotonically under one lock after both warming and execution finish, and requires sustained evidence across two distinct blocks before re-entering cold discovery after warm-up.
  - **Linux hybrid P-core pinning (`crates/common/utils.rs`, `crates/blockchain/blockchain.rs`):** adds a `!Send` Linux-only `HybridPCorePinGuard` around sequential `vm.execute_block_pipeline` (gated via `ethrex_vm::backends::levm::will_run_sequential`, after warmer/merkleizer/`receipts-hasher` threads are already spawned) that intersects the current thread affinity mask with `/sys/devices/cpu_core/cpus` and restores it on drop.
  - **Priority-lane `warm-bg` & coalesced trie warming (`crates/vm/backends/levm/mod.rs`, `crates/blockchain/blockchain.rs`):** upgrades `warm-bg` to a bounded two-lane queue (`priority` cap 16 for `CarriedCache`, `best_effort` cap 32 reserving 1 worker for carry), deduplicates and coalesces speculative trie writes per block (`SeededHashSet`, capped at 2,048 slots / 1,024 accounts), flushes at early `wave1_done` and Wave-1 completion, and expires queued trie jobs per block outside the queue lock once merkleization completes.
  - **Thread-pool consolidation & NUC merkle tuning (`cmd/ethrex/ethrex.rs`, `crates/blockchain/prewarm.rs`, `crates/blockchain/blockchain.rs`):** eliminates the dedicated `prewarm-pool` by capping `LEVM::warm_txs_capturing` on the global Rayon pool (reserving `>= 1` Rayon worker for block import, or running inline when `<= 1`), caps `default_tokio_threads` to `(fast_cpus / 2).clamp(2, 8)`, and defers redundant mid-execution Keccak pre-collection on `<= 12`-fast-CPU hosts (`exec_gate.is_some()`) while keeping `flush_storage_buffer` leaf I/O overlapped.
  - **LEVM Core-0 hot paths & RPC cancellation (`crates/vm/levm/src/...`, `crates/networking/rpc/eth/mod.rs`):** adds a pure safe field-splitting resident-slot `SSTORE` fast path (single account + slot lookup), deduplicates `CALL`/`CALLCODE`/`DELEGATECALL`/`STATICCALL` static gas across `check_call_static_gas`, `record_bal_call_touch`, and `call_from_static_cost`, elides frame setup for zero-value empty-code non-precompile calls, and cancels `spawn_rpc_evm_blocking_with_timeout` workers on future drop (`CancelOnDrop`).
  - **Measured on real Ethereum Mainnet:**
    - X3D V-Cache host (`taskset -c 2`, 10 Mainnet blocks, 3 interleaved rounds): LEVM `exec` `121.53 → 120.40 ms` (−0.93% median, −1.66% mean), total `158.41 → 157.12 ms` (`1,848.6 → 1,863.7 Mgas/s`, 3/3 rounds faster).
    - 128-block Mainnet replay (`#26539878`–`#26540005`, 500 GiB RocksDB FlatKV, 3 interleaved rounds vs `origin/main` `2d22ed0`, all 24 runs verified identical canonical block hashes ending `26540005 0xa48abbaffd6dfc57b608c2ba31f0b6d8aaf7b6053bcabbc1c0c2d68b50d48a54`): `ccd1_16` (`taskset -c 8-15,24-31`, pinned single CCD) warm 108-block median `1,866.7 → 1,846.4 ms` (−1.09%, mean −1.50%, `exec` −1.94%, `p50` `16.39 → 15.64 ms` −4.61%, `p99` `35.34 → 34.73 ms` −1.73%, `cold20` −0.61%); `full32` (32T) warm median `1,653.1 → 1,627.0 ms` (−1.58%, mean −1.52%, `exec` −2.57%, `p50` `14.16 → 13.82 ms` −2.40%, `p99` −1.12%, `cold20` −0.86%); P-core-only CPU masks (no physical E-cores): `sigma6p12t` (`taskset -c 0-5,16-21`) warm median `1,950.7 → 1,888.1 ms` (−3.21%, mean −3.37%, `exec` −5.34%, `p50` `17.11 → 16.05 ms` −6.22%, `p95` −3.47%, `p99` −3.30%); `core6` (`taskset -c 0-5`) warm median `2,980.0 → 2,937.7 ms` (−1.42%, mean −0.34%, `exec` −1.74%, `p50` −1.18%, `p99` −1.94%).
    - Live Mainnet tip (Ryzen 9 7950X3D): steady-state thread count drops `109 → 83` (−26 threads) with clean head-following execution and prewarm on the global Rayon pool; eliminates the +20.7% / +24.5% next-block cold-mode regression caused by Tier-3 read-ahead poisoning.
- LEVM interpreter un-bloat, L1 write-only streaming diffs, and bounded block-wide speculative wait budget (100% pure safe Rust, zero DB schema changes):
  - Restores the compact infallible `execute_fused_block` and removes 12 bloated inline opcode arms in `vm.rs`, recovering instruction-cache density while preserving `u256_from_20_be`, the 8 MiB `TL_BB_CACHE`, `take_logs()`, and the `keccak64` / 128-bit fee / single-lookup optimizations (X3D V-Cache host, 10 real Mainnet blocks: LEVM `exec` 130.45 → 122.22 ms, −6.3%; total 167.70 → 159.57 ms / 1,835.1 Mgas/s, −34.3% vs `main` before this series).
  - Fixes a `queue_length` increment-after-send race in `send_state_transitions_tx` and adds L1-only auto-compacting write-only dirty-slot tracking (`MAX_DIRTY_STORAGE_LOG = 4,096`, `MAX_RETAINED_SLOTS_PER_ACCOUNT = 512`) so streaming `get_state_transitions_tx` flushes diff only written slots and keep read-only slots resident across flushes without cloning retained slots on L2 fee-token calls.
  - Adds a 6 ms block-wide cap (`BLOCK_IN_FLIGHT_WAIT_BUDGET`) and 250k gas threshold (`IN_FLIGHT_WAIT_MIN_GAS`) on Core-0 waits in `WarmedTxs::take_or_wait`, using non-blocking `try_lock()` so Core 0 never parks on contended Wave-2 slots.
  - Measured on 128-block real Mainnet replay (500 GiB RocksDB FlatKV DB): stacked on the fast-core thread-pool bounds below, total block time drops 5,471.5 → 5,373.6 ms (−97.9 ms), `p50` drops 15.89 → 15.10 ms (−5.0%), `p90` 35.15 → 33.54 ms (−4.6%), `p95` 54.15 → 51.15 ms (−5.5%), and `ex3` throughput improves −4.2% (1.55 → 1.61 Ggas/s, −19.0% vs `main` before this series); without those bounds `ex3` improves −2.2% (and −2.0% on simulated 12-CPU NUC).
- Bound runtime and warming thread pools to fast/P-core CPUs with affinity-aware hybrid CPU detection:
  - Cap default global Rayon workers (`1..=16`, honoring `RAYON_NUM_THREADS` and legacy `RAYON_RS_NUM_CPUS`) and Tokio multi-thread workers (`2..=16`, honoring `TOKIO_WORKER_THREADS` with startup validation) in `cmd/ethrex/ethrex.rs`.
  - Trim `prewarm-*` (`<= 6` on >12-CPU servers, `<= 3` on `<= 12`-CPU NUCs), `warm-bg-*` (`2..=4`), `warm-rewarm-*` (`1..=3`, unified with `wave2_reserve`), and lazy Amsterdam `bal-warmer-*` (`8..=32`).
  - Intersect `/sys/devices/cpu_core/cpus` with Linux `/proc/thread-self/status` `Cpus_allowed_list` in `effective_fast_cpus()` so E-core-pinned processes keep their full assigned capacity while unpinned hybrid NUCs size worker pools to their allowed P-core budget.
  - Verified on 128-block Ethereum Mainnet replay (`#26539878`–`#26540005`, 500 GiB RocksDB FlatKV, 3 interleaved rounds): `p50` `17.13 → 16.37 ms` (−4.4%), `p90` `36.82 → 33.38 ms` (−9.3%), `p95` `55.23 → 51.96 ms` (−5.9%), 125-block `ex3` total `2,547.5 → 2,448.7 ms` (`1.48 → 1.54 Ggas/s`, −15.3% vs pre-wave `main`), and live Mainnet tip thread count drops `150 → 108` (−28%).

### 2026-12-02

- Pre-slot mempool `WarmedTx` reuse, pooled flat chronological `StateJournal`, concurrent second-wave + split heavy-sender overlay warming, continued zero-alloc `Trie::prefetch_sorted`, immutable `BLOCKHASH` ancestor walk, payload tx-hash seeding, and LEVM hot-path optimizations (pure safe Rust, zero DB schema changes):
  - Replaces per-frame `CallFrameBackup` (2× `SeededHashMap`/`RandomState` per nested `CALL` + O(depth × writes) merge on return + 3× `SeededHashMap` in `PrepareRegionBackupMarker`) with a pooled flat VM-level `StateJournal` with bounded per-frame slot deduplication.
  - Captures byte-bounded (32 MiB / 4,096 entries) `WarmedTx` snapshots during inter-slot mempool prewarming (`prewarm.rs`), guarded by exact parent state, fork, deterministic header fields (`number`, `base_fee_per_gas`, `excess_blob_gas`, effective `base_blob_fee_per_gas`), observed block-env opcodes (`COINBASE`, `TIMESTAMP`, `PREVRANDAO`, `GASLIMIT`), EIP-3651 cold-access OOG isolation, and live `holds(&db)` checks, with generation-guarded Wave-1/Wave-2 slot ownership and payload-pool canonical tx-hash seeding.
  - Deduplicates repeated storage slot writes in `flush_storage_buffer`, skips untouched storage tries on idle pre-collection, and continues batched `Trie::prefetch_sorted` below resolved roots with zero-alloc contiguous subslice traversal (`mk` drain −11.8% on 125-block replay, 172.1 → 153.9 ms).
  - Adds `< 136 B` single-block Keccak-256 fast path, 4× larger atomically bounded quickening cache (256 MiB / 1,024 TLS slots), move-on-return `Bytes` in `CALL`/`CREATE`, and stack-neutral `SLOAD`/`CALLDATALOAD`/`KECCAK256`.
  - Verified on 128-block Mainnet replay (496 GiB RocksDB FlatKV DB, 125 `exKZG` blocks, 100% exact `#26540005` state hash): `p50` improves 16.07 → 15.42 ms (best 14.96 ms), `mk` drain drops 172.1 → 153.9 ms (−11.8%), heavy block `#26539889` drops 126.9 → 119.6 ms (−6.1%); deployed live on Ethereum Mainnet tip (150 warm blocks `#26544751`–`#26544899`): **`p50 = 13.86 ms`**, **`mean = 16.00 ms`**, **`p95 = 28.72 ms`** (`exec = 14.42 ms`, `merkle = 1.27 ms`, **`1.87 Ggas/s`** on that local node window).
- Upgrade speculative block warming and execution reuse: bound heavy-tx discovery passes (`HEAVY_DISCOVERY_PASSES`), wait up to 15 ms for in-flight speculative runs instead of duplicating work, allow replay of EOA coinbase-tip transfers (with nonce-class and intermediate-overflow guards) and balance-floor reuse (`min_balances` / `max_balance_increases`), compile `WarmedTx` read predicates into flat cache-friendly slices, add a versioned `CommittedOverlay` + dedicated small second-wave re-warming pool to re-warm conflicting transactions ahead of execution, and release the concurrent merkleizer immediately on warm stores (`!discover`): on a 128-block Mainnet replay (496 GiB RocksDB FlatKV DB, 125 `exKZG` blocks), warm `exec` improves 2,477–2,582 → 2,117–2,127 ms (1.47–1.53 → 1.78–1.79 Ggas/s, +17–21%; up to 2,045 ms / 1.85 Ggas/s on an idle host), warm total block time improves 2,617–2,722 → 2,335–2,344 ms (+14–17%), worst heavy-tx block `#26539889` (7.7 Mgas) drops 213–239 → 90–104 ms (2.3–2.4× faster), and cold NVMe `exec` improves 5,116–5,247 → 4,763–4,854 ms (+6–8%, `p50` −15%); deployed live on Mainnet tip (~1.9–2.1 Ggas/s, 98–99% merkle overlap)

### 2026-11-30

- Decode engine payload transactions, re-encode them and hash their transactions trie leaves in parallel on a 4-thread pool, and look the payload's block up in the store while it is built: on a 374-block replay of heavy mainnet blocks, newPayload time outside block execution 4.43 → 3.07 ms and −2.3% per block [#7597](https://github.com/lambdaclass/ethrex/pull/7597)
- Resolve each state root's trie layer chain once, enable whole-key memtable bloom filters on the trie-node and flat key-value column families, and use a HyperClockCache for RocksDB's block cache: a 300-block mainnet replay with a warm page cache −5.9% per block (30.4 → 27.6 ms) and a 374-block replay of heavy mainnet blocks −4.4%, plus −2.0% from the HyperClockCache [#7596](https://github.com/lambdaclass/ethrex/pull/7596)

### 2026-11-27

- Warm a block's transactions in execution order with heavy senders split, find their reads in parallel rounds while the store is cold, carry each block's state cache to its child, and take the warmer's result for every transaction whose reads still hold: a 300-block mainnet replay with an empty page cache 14.3 → 7.1 s (2.0x), with a warm page cache −28%, and a live mainnet node's mean block 33.3 → 24.2 ms [#7592](https://github.com/lambdaclass/ethrex/pull/7592)

### 2026-10-22

- Answer MODEXP inversions modulo well-known 256-bit primes (base^(p − 2) mod p for the BN254 base and scalar fields, the secp256k1 and P-256 base fields and group orders, and the BLS12-381 scalar field) with a safegcd inversion, and build the Montgomery constants with 8 squarings instead of 512 doublings: the dominant mainnet MODEXP call 4.09 → 0.73 µs [#7456](https://github.com/lambdaclass/ethrex/pull/7456)

### 2026-10-20

- Warm block access list accounts on a dedicated I/O pool that keeps more reads in flight: on the stateful repricing benchmarks, cold accesses to existing accounts −78% and the 9 account-access tests 47.8 → 16.4 s [#7451](https://github.com/lambdaclass/ethrex/pull/7451)
- Skip rehashing the last touched address in the block access list recorder: SELFBALANCE −29% and IDENTITY calls −16% in loops [#7450](https://github.com/lambdaclass/ethrex/pull/7450)
- Look an already-loaded account up once in `load_account`: a SELFBALANCE loop 21.1 → 17.1 ms (−19%) [#7449](https://github.com/lambdaclass/ethrex/pull/7449)
- Move a precompile's output into the caller's return-data buffer instead of cloning it: IDENTITY calls returning 256 B to 1 KiB −8% to −14% [#7448](https://github.com/lambdaclass/ethrex/pull/7448)
- Skip the code lookup for calls to precompiles and other code-less targets, and keep the empty jump destination bitmap per thread so parallel transactions stop contending on its reference count: IDENTITY calls −21% to −33% and calls to EOAs −13% with 6 threads [#7447](https://github.com/lambdaclass/ethrex/pull/7447)
- Share the Miller loop across pairs in the BLS12-381 pairing check: −8% with 2 pairs up to −23% with 24 [#7446](https://github.com/lambdaclass/ethrex/pull/7446)
- Fixed-width Montgomery MODEXP for odd moduli of up to 128 bytes: a 32-byte inversion 12.5 → 3.4 µs, 64-byte operands −42% and 128-byte operands −15% [#7445](https://github.com/lambdaclass/ethrex/pull/7445)
- Shift and extract bytes limb by limb with constant indexes, and write comparison results to the stack with a single store: SAR −38%, SHL −20%, BYTE −16% and SHR −12% per opcode [#7444](https://github.com/lambdaclass/ethrex/pull/7444)
- Return the popped operand of binary opcodes by reference, so it is no longer copied through a temporary that the next load cannot forward from: EQ −31%, LT, GT and SLT −10% per opcode [#7443](https://github.com/lambdaclass/ethrex/pull/7443)
- Faster DIV, SDIV, MOD, SMOD, ADDMOD, MULMOD, EXP and SIGNEXTEND: Knuth division over fixed-size words with one hardware `div` per digit on x86-64, closed-form EXP powers, and results built limb by limb with constant indexes: DIV 48.0 → 17.2 ns, MOD of a 127-bit value 54.7 → 25.1 ns, ADDMOD 65.3 → 27.6 ns and MULMOD 118.0 → 76.1 ns per opcode [#7442](https://github.com/lambdaclass/ethrex/pull/7442)

### 2026-10-14

- Commit trie layers that are already final without a `STATE_HISTORY` journal entry and without the pre-image read per trie node that entry needs: on an L2 and on a finalizing L1 the journal stays empty and finality pruning writes no range deletes, where before every commit wrote an entry only for the next finality advance to range-delete it [#7377](https://github.com/lambdaclass/ethrex/pull/7377)

### 2026-10-13

- Faster BN254 precompiles: ECADD in affine form with a safegcd inversion, ECMUL with GLV and wNAF (double-and-add for scalars of at most 16 bits), ECPAIRING with a 63-bit G2 subgroup check, its own Miller loop and final exponentiation, and a branch-free field tower on x86-64 CPUs with BMI2 and ADX: ECADD 2.13 → 0.84 µs, full-width ECMUL 47.9 → 20.8 µs, two random pairs 688 → 382 µs, and the 220 BN254 tests of the benchmarkoor compute-repricing suite 125.3 → 57.4 s [#7397](https://github.com/lambdaclass/ethrex/pull/7397)
- Faster keccak on x86-64: `keccak_hash` absorbs one-shot inputs without building the streaming state, and CPUs with AVX-512F and AVX-512VL run a permutation that keeps all 25 lanes in 128-bit registers, picked at runtime: cycles per chained hash −14..−16% on Intel (Emerald Rapids) and −2..−6% on AMD Zen 5, criterion 32 B 198 → 172 ns on Zen 5 [#7398](https://github.com/lambdaclass/ethrex/pull/7398)

### 2026-09-30

- Evict a random bytecode cache entry instead of the least recently used one, and raise the budget to 2 GiB (about 29k contracts of 64 KiB; `--code-cache-size` overrides it): on Plataberget blocks 297947–299844, which keep reusing a growing set of 16k+ distinct 64 KiB contracts, the LRU fell from 87% to 68% hits and blocks with two or more such transactions went from 30 to 44 ms, while with this change they stay at 19–21 ms with every code read hitting the cache, in replay; mainnet is unchanged (-0.29%, no evictions) [#7350](https://github.com/lambdaclass/ethrex/pull/7350)

### 2026-09-29

- Raise the bytecode cache to 1 GiB (about 16k contracts of 64 KiB) and warm block access list accounts and their code in parallel chunks of 64 instead of all states first: Plataberget blocks 294611–294805, which CALL thousands of distinct 64 KiB contracts in sequence, go from 145.3 to 34.2 ms per block in replay [#7346](https://github.com/lambdaclass/ethrex/pull/7346)

### 2026-09-28

- Deserialize `engine_newPayloadV5` params in a single pass: from the borrowed `Value`, with the block access list RLP-decoded once inside serde and hashed from the wire bytes; RPC dispatch to handler 0.39 → 0.34 ms per block on Plataberget [#7301](https://github.com/lambdaclass/ethrex/pull/7301)
- Stop cloning every payload's block before execution; the `debug_getBadBlocks` record is rebuilt from the payload only when execution rejects the block [#7302](https://github.com/lambdaclass/ethrex/pull/7302)
- Run the JUMPDEST analysis on 64-byte blocks without a branch that depends on the bytecode, using 16-lane table lookups (NEON, SSSE3), so it takes the same time on any code: the random-bytecode `test_jumpdest_analysis` blocks of execution-specs#3631 go from 38–54 to 570 MGas/s on Zen 2, and 1573 mainnet contracts are analyzed 6.1x faster [#7311](https://github.com/lambdaclass/ethrex/pull/7311)

### 2026-09-22

- Stop redoing work around the block pipeline on the engine path: the block access list is RLP-encoded once (the size metric used to re-encode and re-sort it) and the parent header the newPayload handler already fetched is passed into the pipeline instead of read again; executor time outside the pipeline timer 0.26 → 0.06 ms per block on Plataberget [#7300](https://github.com/lambdaclass/ethrex/pull/7300)

### 2026-09-14

- Stop copying the stateless input one byte at a time, hash the block access list once instead of twice, and route `validate_public_keys` through the injected `Crypto`: −8.81% guest instructions on mainnet block 25453112 [#7277](https://github.com/lambdaclass/ethrex/pull/7277)

### 2026-09-03

- EIP-8037 (execution-specs#3478, consensus-breaking): when a successful child frame merges, the state-gas reservoir now repays the spill still outstanding in the merged frame back into `gas_remaining`, debiting the reservoir by the same amount. A cross-frame refund can credit the reservoir while the `gas_remaining` that funded the charge stays reduced; the merge is the first point where the claim and the credit share a frame. Billing-neutral by construction — the user total (`gas_limit - gas_remaining - reservoir`) and the EIP-7778 dimensions are unchanged — but it changes how much execution gas a parent frame has after a child returns, so it is consensus-visible. Fixtures move to `tests-glamsterdam-devnet@v8.1.4` [#7250](https://github.com/lambdaclass/ethrex/pull/7250)

### 2026-08-24

- Make `eth_estimateGas`'s plain-transfer short circuit fire. Its condition tested whether the recipient account existed rather than whether it had code, so every transfer to an ordinary funded wallet ran the full binary search instead of returning `TRANSACTION_GAS` at once [#7211](https://github.com/lambdaclass/ethrex/pull/7211)

### 2026-08-03

- Size the default RocksDB shared block cache from the memory the process may actually use — 40% of the smaller of physical memory and the cgroup limit, clamped to 512 MiB..=12 GiB — instead of a flat 12 GiB. The flat default was 71% of a 16 GiB host, leaving no headroom for trie layers, execution and the mempool; `--rocksdb.block-cache-size` still overrides it. Detection reads `/proc`, so outside Linux the default stays at the 12 GiB ceiling; startup logs the detected limit and the resolved size
### 2026-07-29

- Breadth-first batched trie-node prefetch on the merkle storage-root path: one sorted RocksDB `multi_get` per trie level warms the touched nodes into the arena before the serial inserts, on the parallel BAL merkleizer (storage-root recomputation and the Stage C state-trie update) and the streaming (BAL-less / pre-Amsterdam) merkleizer. Warming-only, so the computed roots are byte-identical; large speedup on cold storage-heavy blocks [#6986](https://github.com/lambdaclass/ethrex/pull/6986)
### 2026-08-04

- Cut the cost of a cold contract-code access: store jump destinations as a 1-bit-per-byte bitmap instead of a persisted RLP list of `u32` offsets, count the bytecode in the code cache's byte budget, answer `EXTCODESIZE` from the code-length table instead of materializing the bytecode, and give the account-code column families a bloom filter (4KB data blocks on the blob-backed bytecode CF). Raises the code cache's byte budget from an effective 64 MiB of jump tables to 256 MiB of bytecode, and bumps the store schema version so an older binary warns rather than failing on the new value format. `COLD_ACCOUNT_CODE_ACCESS` drops from 7736 to 4652 gas in the EIP-8038 repricing fit, and `COLD_ACCOUNT_CODE_WRITE` from 10415 to 6355 [#7095](https://github.com/lambdaclass/ethrex/pull/7095)
- Batch and stream the BAL contract-code prefetch: warm accounts and their code in chunks instead of reading every access-list account before the first bytecode, take code hashes from the account read rather than a second lookup per account, and add a batched bytecode read that resolves the buffer and code cache first, then either fans out parallel point gets or shards the remainder across concurrent `multi_get`s, whichever reaches the greater read queue depth for the batch size on this host [#7099](https://github.com/lambdaclass/ethrex/pull/7099)

### 2026-08-07

- Access the EVM memory buffer without `RefCell`'s borrow-flag bookkeeping and round the `MLOAD`/`MSTORE` memory size once instead of twice [#7119](https://github.com/lambdaclass/ethrex/pull/7119)

### 2026-07-22

- Unify full-sync batch import onto the per-block execution pipeline, validating every block's state root and reusing the pipeline's BAL-driven parallel execution instead of the bespoke "execute all, apply once" batch path [#7008](https://github.com/lambdaclass/ethrex/pull/7008)

### 2026-07-16

- Prewarm each sender's ready transaction prefix so successor txs warm against their predecessors' state [#6999](https://github.com/lambdaclass/ethrex/pull/6999)

### 2026-07-08

- Batch BAL prefetch for storage-heavy blocks via sorted, sharded parallel rocksdb `multi_get` reads. The keys are sorted so adjacent entries share data blocks, then split into contiguous shards read concurrently, recovering the cold-read throughput a single serial `multi_get` loses (it runs at queue depth 1 since `async_io` is off). Applied to storage-slot prefetch (flat key-value table), account-state prefetch, and a complementary trie-node prefetch that warms the merkle node CFs concurrently with execution. Each path is gated on the count of missing (cold) slots/accounts (>= 16384, ~34M gas of cold reads), so warm and normal blocks keep the per-slot parallel point-gets while genuinely storage-heavy blocks take the sharded path, which also hardens against storage-bloat DoS [#6980](https://github.com/lambdaclass/ethrex/pull/6980)

### 2026-07-06

- Warm state caches between blocks by speculatively executing top-of-mempool transactions [#6967](https://github.com/lambdaclass/ethrex/pull/6967)

### 2026-07-01

- Precompute the `eth_getLogs` filter's address/topic blooms once instead of re-deriving them per block, removing redundant hashing from the header-bloom prefilter on wide-range queries [#6895](https://github.com/lambdaclass/ethrex/pull/6895)

### 2026-06-29

- Thread `Arc<BlockAccessList>` through the block pipeline to avoid an O(BAL-size) deep clone of the Block Access List (and its validation index) per block on the parallel execution path [#6829](https://github.com/lambdaclass/ethrex/pull/6829)

### 2026-06-19

- Parallelize single-account storage-trie merkleization: shard a hot account's (>=2048 slot updates) storage-root computation across 16 nibble-keyed workers, so one bloated contract no longer serializes its trie inserts on a single thread [#6845](https://github.com/lambdaclass/ethrex/pull/6845)

### 2026-06-18

- In-place top-slot mutation for unary/binary opcodes and `MLOAD`: mutate the top stack slot directly instead of pop-then-push, removing the serial read-modify-write of the stack offset on offset-chain-bound ops. ~2.16x on an ISZERO loop and ~1.63x on `MLOAD` (IPC 2.41 -> 3.45 on a 33M-op loop) [#6865](https://github.com/lambdaclass/ethrex/pull/6865)
- Monomorphize the LEVM opcode dispatch loop over whether a struct-log tracer is active (`run_dispatch::<const TRACED: bool>`), moving the per-opcode trace capture into cold out-of-line helpers. The non-traced path (the common case) drops the per-op tracer load/branches and the capture code's influence on loop codegen: ~36% fewer instructions and ~23% fewer cycles per opcode on a minimal op, lifting all-opcode dispatch throughput [#6847](https://github.com/lambdaclass/ethrex/pull/6847)
- Read a block's receipts in a single bulk read in `eth_getLogs` instead of a point lookup per transaction, ~5–7x faster on mainnet log queries [#6852](https://github.com/lambdaclass/ethrex/pull/6852)
- Skip non-matching blocks in `eth_getLogs` using the per-block header bloom, avoiding body/receipt loads for blocks that provably cannot match [#6813](https://github.com/lambdaclass/ethrex/pull/6813)

### 2026-06-15

- Pad `Code` bytecode with 33 trailing `STOP` bytes so the hot dispatch fetch and `pc` advance drop their bounds checks (~8% fewer instructions, ~13% fewer branches on dispatch). The logical length is tracked separately and `Code` is encapsulated so all consumers read the true length [#6866](https://github.com/lambdaclass/ethrex/pull/6866)

### 2026-06-10

- Route the native P256VERIFY (secp256r1, RIP-7212/EIP-7951) precompile through the `aws-lc-rs` (AWS-LC) backend, replacing the pure-Rust `p256` path on `NativeCrypto`; zkVM guest builds keep the portable backend [#6828](https://github.com/lambdaclass/ethrex/pull/6828)

### 2026-06-05

- Route the native BLS12-381 (EIP-2537) precompiles through the `blst` backend, replacing the pure-Rust path whose Fermat field inversion made `BLS12_G1ADD`/`BLS12_G2ADD` time-per-gas outliers; ~7.7x faster G1ADD, ~5.6x faster G2ADD (zkVM guest builds keep the portable backend) [#6792](https://github.com/lambdaclass/ethrex/pull/6792)

### 2026-06-03

- Short-circuit the `KECCAK256` opcode on zero-length input by returning the precomputed `keccak256("")` constant, skipping the permutation [#6775](https://github.com/lambdaclass/ethrex/pull/6775)

### 2026-05-28

- Batch account-state prefetch via rocksdb `multi_get_cf` on the flat key-value table [#6712](https://github.com/lambdaclass/ethrex/pull/6712)

### 2026-05-27

- Prefetch all BAL storage synchronously before execution [#6732](https://github.com/lambdaclass/ethrex/pull/6732)

### 2026-05-19

- Lazy BAL cursor for per-tx parallel execution [#6669](https://github.com/lambdaclass/ethrex/pull/6669)
- Move per-tx BAL validation into the rayon par_iter closure on the parallel execution path [#6677](https://github.com/lambdaclass/ethrex/pull/6677)

### 2026-05-18

- O(1) BAL recorder checkpoint via journal snapshots [#6667](https://github.com/lambdaclass/ethrex/pull/6667)

### 2026-05-15

- Replace synchronous disk I/O with async operations in snap sync [#6113](https://github.com/lambdaclass/ethrex/pull/6113)

### 2026-05-14

- Skip `vm.run_execution()` for transfers to codeless EOAs [#6570](https://github.com/lambdaclass/ethrex/pull/6570)
- BAL optimistic merkleization: synthesize state deltas from the input Block Access List pre-execution and merkleize in parallel with the EVM on the `engine_newPayload` validation path. Includes a parallel state-trie pre-warm and per-account hashed-key-sorted storage inserts to keep the trie node arena hot for Stage B/C [#6655](https://github.com/lambdaclass/ethrex/pull/6655)

### 2026-05-21

- Two-CF receipts migration: copy old RLP-keyed receipts to `receipts_v2` with fixed-width keys; old CF auto-dropped on restart [#6598](https://github.com/lambdaclass/ethrex/pull/6598)

### 2026-04-27

- Reduce peak disk usage during snap sync by moving SST files into the temp DB instead of copying [#6532](https://github.com/lambdaclass/ethrex/pull/6532)

### 2026-03-30

- Replace per-block thread spawning with persistent thread pool for merkleization [#6344](https://github.com/lambdaclass/ethrex/pull/6344)

### 2026-03-26

- Eliminate stack-frame spill in Stack::push for zero-upper-limb values [#6390](https://github.com/lambdaclass/ethrex/pull/6390)
- Use const-generic big-endian conversion in PUSH opcodes [#6390](https://github.com/lambdaclass/ethrex/pull/6390)

### 2026-03-05

- Doubly pipelined merkleization with self-coordinating shard workers [#6278](https://github.com/lambdaclass/ethrex/pull/6278)
- Switch hot EVM and mempool HashMaps to FxHashMap for faster hashing [#6303](https://github.com/lambdaclass/ethrex/pull/6303)

### 2026-03-02

- SIMD-accelerate trie nibble operations for block execution [#6286](https://github.com/lambdaclass/ethrex/pull/6286)
- Use FxHashMap in call frame backup [#6286](https://github.com/lambdaclass/ethrex/pull/6286)

### 2026-02-27

- Use nested storage originals, FxHashMap call frame backup, and sstore-specific storage access helper [#6265](https://github.com/lambdaclass/ethrex/pull/6265)
- Refactor LEVM opcode handlers to avoid expensive matches [#4791](https://github.com/lambdaclass/ethrex/pull/4791)

### 2026-02-25

- Speed up snap sync validation with parallelism and deduplication [#6191](https://github.com/lambdaclass/ethrex/pull/6191)
- Disable balance check for prewarming to avoid early reverts [#6259](https://github.com/lambdaclass/ethrex/pull/6259)

### 2026-02-24

- Expand fast-path dispatch in LEVM interpreter loop [#6245](https://github.com/lambdaclass/ethrex/pull/6245)

### 2026-02-23

- Check self before parent in Substate warm/cold lookups [#6244](https://github.com/lambdaclass/ethrex/pull/6244)
- Add precompile result cache shared between warmer and executor threads [#6243](https://github.com/lambdaclass/ethrex/pull/6243)

### 2026-02-13

- Optimize storage layer for block execution by reducing lock contention and allocations [#6207](https://github.com/lambdaclass/ethrex/pull/6207)

### 2026-02-06

- Defer KZG blob proof verification from P2P to mempool insertion [#6150](https://github.com/lambdaclass/ethrex/pull/6150)
- Cache ECDSA sender recovery in transaction structs [#6153](https://github.com/lambdaclass/ethrex/pull/6153)

### 2026-01-27

- Optimize prewarmer by grouping transactions by sender [#6047](https://github.com/lambdaclass/ethrex/pull/6047)
- Implement cache for `EXTCODESIZE` [#6034](https://github.com/lambdaclass/ethrex/pull/6034)

### 2026-01-23

- Compute base blob fee once per block [#6006](https://github.com/lambdaclass/ethrex/pull/6006)
- Reuse cache in prewarm workers [#5999](https://github.com/lambdaclass/ethrex/pull/5999)

### 2026-01-21

- Optimize `debug_executionWitness` by pre-serializing RPC format at storage time [#5956](https://github.com/lambdaclass/ethrex/pull/5956)
- Use fastbloom as the bloom filter [#5968](https://github.com/lambdaclass/ethrex/pull/5968)
- Improve snap sync logging with table format and visual progress bars [#5977](https://github.com/lambdaclass/ethrex/pull/5977)

### 2026-01-20

- Remove `ethrex-threadpool` crate and move `ThreadPool` to `ethrex-trie` [#5925](https://github.com/lambdaclass/ethrex/pull/5925)
- Add frame pointers setting to makefiles [#5746](https://github.com/lambdaclass/ethrex/pull/5746)
- Remove `Mutex<Box<_>>` from `DatabaseLogger::store` to reduce contention [#5930](https://github.com/lambdaclass/ethrex/pull/5930)

### 2026-01-19

- Use FxHashset for access lists [#5864](https://github.com/lambdaclass/ethrex/pull/5864)
- Prewarm cache by executing in parallel [#5906](https://github.com/lambdaclass/ethrex/pull/5906)

### 2026-01-15

- Reduce state iterated when calculating partial state transitions [#5864](https://github.com/lambdaclass/ethrex/pull/5864)

### 2026-01-13

- Remove needless allocs in CALLDATACOPY/CODECOPY/EXTCODECOPY [#5810](https://github.com/lambdaclass/ethrex/pull/5810)
- Inline common opcodes [#5761](https://github.com/lambdaclass/ethrex/pull/5761)
- Improve ecrecover precompile by removing heap allocs and conversions [#5709](https://github.com/lambdaclass/ethrex/pull/5709)

### 2026-01-12

- Refactor `ecpairing` using ark [#5792](https://github.com/lambdaclass/ethrex/pull/5792)

### 2025-12-23

- Remove needless allocs on store api [#5709](https://github.com/lambdaclass/ethrex/pull/5709)

### 2025-12-22

- Avoid double parsing and extra clones in doc signature formatting [#9285](https://github.com/starkware-libs/cairo/pull/9285)

### 2025-12-19

- Make HashSet use fxhash in discv4 peer_table [#5688](https://github.com/lambdaclass/ethrex/pull/5688)
- Validate tx blobs after checking if it's already in the mempool [#5686](https://github.com/lambdaclass/ethrex/pull/5686)

### 2025-12-15

- Parallelize storage merkelization [#6079](https://github.com/lambdaclass/ethrex/pull/6079)

### 2025-12-02

- Avoid unnecessary hashing of init codes and already hashed codes [#5397](https://github.com/lambdaclass/ethrex/pull/5397)

### 2025-11-28

- Change some calls from `encode_to_vec().len()` to `.length()` when wanting to get the rlp encoded length [#5374](https://github.com/lambdaclass/ethrex/pull/5374)
- Use our keccak implementation for receipts bloom filter calculation [#5454](https://github.com/lambdaclass/ethrex/pull/5454)

### 2025-11-27

- Use unchecked swap for stack [#5439](https://github.com/lambdaclass/ethrex/pull/5439)

### 2025-11-20

- Improve rlp encoding by avoiding extra loops and remove unneeded array vec, also adding a alloc-less length method the default trait impl [#5350](https://github.com/lambdaclass/ethrex/pull/5350)

### 2025-11-19

- Parallelize merkleization [#5377](https://github.com/lambdaclass/ethrex/pull/5377)

### 2025-11-17

- Avoid temporary allocations when decoding and hashing trie nodes [#5353](https://github.com/lambdaclass/ethrex/pull/5353)

### 2025-11-13

- Use specialized DUP implementation [#5324](https://github.com/lambdaclass/ethrex/pull/5324)
- Avoid recalculating blob base fee while preparing transactions [#5328](https://github.com/lambdaclass/ethrex/pull/5328)
- Use BlobDB for account_codes column family [#5300](https://github.com/lambdaclass/ethrex/pull/5300)

### 2025-11-12

- Only mark individual values as dirty instead of the whole trie [#5282](https://github.com/lambdaclass/ethrex/pull/5282)
- Separate Account and storage Column families in rocksdb [#5055](https://github.com/lambdaclass/ethrex/pull/5055)
- Avoid copying while reading account code [#5289](https://github.com/lambdaclass/ethrex/pull/5289)
- Cache `BLOBBASEFEE` opcode value [#5288](https://github.com/lambdaclass/ethrex/pull/5288)

### 2025-11-11

- Insert instead of merge for bloom rebuilds [#5223](https://github.com/lambdaclass/ethrex/pull/5223)
- Replace sha3 keccak to an assembly version using ffi [#5247](https://github.com/lambdaclass/ethrex/pull/5247)
- Fix `FlatKeyValue` generation on fullsync mode [#5274](https://github.com/lambdaclass/ethrex/pull/5274)

### 2025-11-10

- Disable RocksDB compression [#5223](https://github.com/lambdaclass/ethrex/pull/5223)

### 2025-11-07

- Reuse stack pool in LEVM [#5179](https://github.com/lambdaclass/ethrex/pull/5179)

### 2025-11-05

- Merkelization backpressure and batching [#5200](https://github.com/lambdaclass/ethrex/pull/5200)

### 2025-11-03

- Avoid unnecessary hash validations [#5167](https://github.com/lambdaclass/ethrex/pull/5167)
- Merge execution with some post-execution validations [#5170](https://github.com/lambdaclass/ethrex/pull/5170)

### 2025-10-31

- Reduce overhead of trie opening [#5145](https://github.com/lambdaclass/ethrex/pull/5145)
- Improved discovery and peer initialization [#5147](https://github.com/lambdaclass/ethrex/pull/5147)

### 2025-10-30

- Pipeline Merkleization and Execution [#5084](https://github.com/lambdaclass/ethrex/pull/5084)
- Add bloom filters to snapshot layers [#5112](https://github.com/lambdaclass/ethrex/pull/5112)
- Make trusted setup warmup non blocking [#5124](https://github.com/lambdaclass/ethrex/pull/5124)

### 2025-10-28

- Batch BlobsBundle::validate [#4993](https://github.com/lambdaclass/ethrex/pull/4993)
- Remove latest_block_header lock [#5050](https://github.com/lambdaclass/ethrex/pull/5050)

### 2025-10-27

- Run "engine_newPayload" block execution in a dedicated worker thread. [#5051](https://github.com/lambdaclass/ethrex/pull/5051)
- Reusing FindNode message per lookup loop instead of randomizing the key for each message. [#5047](https://github.com/lambdaclass/ethrex/pull/5047)

### 2025-10-23

- Move trie updates post block execution to a background thread. [#4989](https://github.com/lambdaclass/ethrex/pull/4989).

### 2025-10-21

- Instead of lazy computation of blocklist, do greedy computation of allowlist and store the result, fetch it with the DB. [#4961](https://github.com/lambdaclass/ethrex/pull/4961)

### 2025-10-20

- Remove duplicate subgroup check in ecpairing precompile [#4960](https://github.com/lambdaclass/ethrex/pull/4960)

### 2025-10-17

- Replaces incremental iteration with a one-time precompute method that scans the entire bytecode, building a `BitVec<u8, Msb0>` where bits mark valid `JUMPDEST` positions, skipping `PUSH1..PUSH32` data bytes.
- Updates `is_blacklisted` to O(1) bit lookup.

### 2025-10-14

- Improve get_closest_nodes p2p performance [#4838](https://github.com/lambdaclass/ethrex/pull/4838)

### 2025-10-13

- Remove explicit cache-related options from RocksDB configuration and reverted optimistic transactions to reduce RAM usage [#4853](https://github.com/lambdaclass/ethrex/pull/4853)
- Remove unnecesary mul in ecpairing [#4843](https://github.com/lambdaclass/ethrex/pull/4843)

### 2025-10-06

- Improve block headers vec handling in syncer [#4771](https://github.com/lambdaclass/ethrex/pull/4771)
- Refactor current_step sync metric from a `Mutex<String>` to a simple atomic. [#4772](https://github.com/lambdaclass/ethrex/pull/4772)

### 2025-10-01

- Change remaining_gas to i64, improving performance in gas cost calculations [#4684](https://github.com/lambdaclass/ethrex/pull/4684)

### 2025-09-30

- Downloading all slots of big accounts during the initial leaves download step of snap sync [#4689](https://github.com/lambdaclass/ethrex/pull/4689)
- Downloading and inserting intelligently accounts with the same state root and few (<= slots) [#4689](https://github.com/lambdaclass/ethrex/pull/4689)
- Improving the performance of state trie through an ordered insertion algorithm [#4689](https://github.com/lambdaclass/ethrex/pull/4689)

### 2025-09-29

- Remove `OpcodeResult` to improve tight loops of lightweight opcodes [#4650](https://github.com/lambdaclass/ethrex/pull/4650)

### 2025-09-24

- Avoid dumping empty storage accounts to disk [#4590](https://github.com/lambdaclass/ethrex/pull/4590)

### 2025-09-22

- Improve instruction fetching, dynamic opcode table based on configured fork, specialized push_zero in stack #[4579](https://github.com/lambdaclass/ethrex/pull/4579)

### 2025-09-17

- Refactor `bls12_g1add` to use `lambdaworks` [#4500](https://github.com/lambdaclass/ethrex/pull/4500)
- Refactor `bls12_g2add` to use `lambdaworks` [#4538](https://github.com/lambdaclass/ethrex/pull/4538)

### 2025-09-15

- Fix caching mechanism of the latest block's hash [#4479](https://github.com/lambdaclass/ethrex/pull/4479)
- Add `jemalloc` as an optional global allocator used by default [#4301](https://github.com/lambdaclass/ethrex/pull/4301)

- Improve time when downloading bytecodes from peers [#4487](https://github.com/lambdaclass/ethrex/pull/4487)

### 2025-09-11

- Add `RocksDB` as an optional storage engine [#4272](https://github.com/lambdaclass/ethrex/pull/4272)

### 2025-09-10

- Implement fast partition of `TrieIterator` and use it for quickly responding `GetAccountRanges` and `GetStorageRanges` [#4404](https://github.com/lambdaclass/ethrex/pull/4404)

### 2025-09-09

- Refactor substrate backup mechanism to avoid expensive clones [#4381](https://github.com/lambdaclass/ethrex/pull/4381)

### 2025-09-02

- Use x86-64-v2 cpu target on linux by default, dockerfile will use it too. [#4252](https://github.com/lambdaclass/ethrex/pull/4252)

### 2025-09-01

- Process JUMPDEST gas and pc together with the given JUMP JUMPI opcode, improving performance. #[4220](https://github.com/lambdaclass/ethrex/pull/4220)

### 2025-08-29

- Improve P2P mempool gossip performance [#4205](https://github.com/lambdaclass/ethrex/pull/4205)

### 2025-08-28

- Improve precompiles further: modexp, ecrecover [#4168](https://github.com/lambdaclass/ethrex/pull/4168)

### 2025-08-27

- Improve memory resize performance [#4117](https://github.com/lambdaclass/ethrex/pull/4177)

### 2025-08-25

- Improve calldatacopy opcode further [#4150](https://github.com/lambdaclass/ethrex/pull/4150)

### 2025-08-22

- Improve Memory::load_range by returning a Bytes directly, avoding a vec allocation [#4098](https://github.com/lambdaclass/ethrex/pull/4098)

- Improve ecpairing (bn128) precompile [#4130](https://github.com/lambdaclass/ethrex/pull/4130)

### 2025-08-20

- Improve BLS12 precompile [#4073](https://github.com/lambdaclass/ethrex/pull/4073)

- Improve blobbasefee opcode [#4092](https://github.com/lambdaclass/ethrex/pull/4092)

- Make precompiles use a constant table [#4097](https://github.com/lambdaclass/ethrex/pull/4097)

### 2025-08-19

- Improve addmod and mulmod opcode performance [#4072](https://github.com/lambdaclass/ethrex/pull/4072)

- Improve signextend opcode performance [#4071](https://github.com/lambdaclass/ethrex/pull/4071)

- Improve performance of calldataload, calldatacopy, extcodecopy, codecopy, returndatacopy [#4070](https://github.com/lambdaclass/ethrex/pull/4070)

### 2025-08-14

- Use malachite crate to handle big integers in modexp, improving perfomance [#4045](https://github.com/lambdaclass/ethrex/pull/4045)

### 2025-07-31

- Cache chain config and latest canonical block header [#3878](https://github.com/lambdaclass/ethrex/pull/3878)

- Batching of transaction hashes sent in a single NewPooledTransactionHashes message [#3912](https://github.com/lambdaclass/ethrex/pull/3912)

- Make `JUMPDEST` blacklist lazily generated on-demand [#3812](https://github.com/lambdaclass/ethrex/pull/3812)
- Rewrite Blake2 AVX2 implementation (avoid gather instructions and better loop handling).
- Add Blake2 NEON implementation.

### 2025-07-30

- Add a secondary index keyed by sender+nonce to the mempool to avoid linear lookups [#3865](https://github.com/lambdaclass/ethrex/pull/3865)

### 2025-07-24

- Refactor current callframe to avoid handling avoidable errors, improving performance [#3816](https://github.com/lambdaclass/ethrex/pull/3816)

- Add shortcut to avoid callframe creation on precompile invocations [#3802](https://github.com/lambdaclass/ethrex/pull/3802)

### 2025-07-21

- Use `rayon` to recover the sender address from transactions [#3709](https://github.com/lambdaclass/ethrex/pull/3709)

### 2025-07-18

- Migrate EcAdd and EcMul to Arkworks [#3719](https://github.com/lambdaclass/ethrex/pull/3719)

- Add specialized push1 and pop1 to stack [#3705](https://github.com/lambdaclass/ethrex/pull/3705)

- Improve precompiles by avoiding 0 value transfers [#3715](https://github.com/lambdaclass/ethrex/pull/3715)

- Improve BlobHash [#3704](https://github.com/lambdaclass/ethrex/pull/3704)

  Added push1 and pop1 to avoid using arrays for single variable operations.

  Avoid checking for blob hashes length twice.

### 2025-07-17

- Use a lookup table for opcode execution [#3669](https://github.com/lambdaclass/ethrex/pull/3669)

- Improve CodeCopy perfomance [#3675](https://github.com/lambdaclass/ethrex/pull/3675)

- Improve sstore perfomance further [#3657](https://github.com/lambdaclass/ethrex/pull/3657)

### 2025-07-16

- Improve levm memory model [#3564](https://github.com/lambdaclass/ethrex/pull/3564)

### 2025-07-15

- Add sstore bench [#3552](https://github.com/lambdaclass/ethrex/pull/3552)

### 2025-07-10

- Add AVX256 implementation of BLAKE2 [#3590](https://github.com/lambdaclass/ethrex/pull/3590)

### 2025-07-08

- Improve sstore opcodes [#3555](https://github.com/lambdaclass/ethrex/pull/3555)

### 2025-07-07

- Improve blake2f [#3503](https://github.com/lambdaclass/ethrex/pull/3503)

### 2025-06-30

- Use a stack pool [#3386](https://github.com/lambdaclass/ethrex/pull/3386)

### 2025-06-27

- Reduce handle_debug runtime cost [#3356](https://github.com/lambdaclass/ethrex/pull/3356)
- Improve U256 decoding and PUSHX [#3332](https://github.com/lambdaclass/ethrex/pull/3332)

### 2025-06-26

- Refactor jump opcodes to use a blacklist on invalid targets.

### 2025-06-20

- Use a lookup table for opcode parsing [#3253](https://github.com/lambdaclass/ethrex/pull/3253)
- Use specialized PUSH1 and PUSH2 implementations [#3262](https://github.com/lambdaclass/ethrex/pull/3262)

### 2025-05-27

- Improved the performance of shift instructions. [2933](https://github.com/lambdaclass/ethrex/pull/2933)

- Refactor Patricia Merkle Trie to avoid rehashing the entire path on every insert [2687](https://github.com/lambdaclass/ethrex/pull/2687)

### 2025-05-22

- Add immutable cache to LEVM that stores in memory data read from the Database so that getting account doesn't need to consult the Database again. [2829](https://github.com/lambdaclass/ethrex/pull/2829)

### 2025-05-20

- Reduce account clone overhead when account data is retrieved [2684](https://github.com/lambdaclass/ethrex/pull/2684)

### 2025-04-30

- Reduce transaction clone and Vec grow overhead in mempool [2637](https://github.com/lambdaclass/ethrex/pull/2637)

### 2025-04-28

- Make TrieDb trait use NodeHash as key [2517](https://github.com/lambdaclass/ethrex/pull/2517)

### 2025-04-22

- Avoid calculating state transitions after every block in bulk mode [2519](https://github.com/lambdaclass/ethrex/pull/2519)

- Transform the inlined variant of NodeHash to a constant sized array [2516](https://github.com/lambdaclass/ethrex/pull/2516)

### 2025-04-11

- Removed some unnecessary clones and made some functions const: [2438](https://github.com/lambdaclass/ethrex/pull/2438)

- Asyncify some DB read APIs, as well as its users [#2430](https://github.com/lambdaclass/ethrex/pull/2430)

### 2025-04-09

- Fix an issue where the table was locked for up to 20 sec when performing a ping: [2368](https://github.com/lambdaclass/ethrex/pull/2368)

#### 2025-04-03

- Fix a bug where RLP encoding was being done twice: [#2353](https://github.com/lambdaclass/ethrex/pull/2353), check
  the report under `docs/perf_reports` for more information.

#### 2025-04-01

- Asyncify DB write APIs, as well as its users [#2336](https://github.com/lambdaclass/ethrex/pull/2336)

#### 2025-03-30

- Faster block import, use a slice instead of copy
  [#2097](https://github.com/lambdaclass/ethrex/pull/2097)

#### 2025-02-28

- Don't recompute transaction senders when building blocks [#2097](https://github.com/lambdaclass/ethrex/pull/2097)

#### 2025-03-21

- Process blocks in batches when syncing and importing [#2174](https://github.com/lambdaclass/ethrex/pull/2174)

### 2025-03-27

- Compute tx senders in parallel [#2268](https://github.com/lambdaclass/ethrex/pull/2268)
