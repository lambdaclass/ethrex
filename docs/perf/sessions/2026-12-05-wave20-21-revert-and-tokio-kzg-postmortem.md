# Session: 2026-12-05 — Wave 20/21 Revert & Tokio/KZG Tail-Latency Postmortem

## Summary

- **Wave 20 ([#7727](https://github.com/lambdaclass/ethrex/pull/7727))** and **Wave 21 ([#7748](https://github.com/lambdaclass/ethrex/pull/7748))** were reverted in **[#7755](https://github.com/lambdaclass/ethrex/pull/7755)** (`400112c`).
- Live `ethPandaOps` matched-block telemetry confirmed two independent issues that overlapped in the same rollout window:
  1. **Wave 20 did not help in production and amplified tail stalls ~5×:** On matched blocks holding Nethermind (`d6d14029`) and Reth (`0f88b685`) constant, Wave 20 produced zero steady-state improvement on `utility` (`trim95(E − NM)` `+1.17 → +1.19 ms`), regressed `utility` `E − NM` mean (`+1.82 → +3.95 ms`) and `p95(E − NM)` (`+9 → +20 ms`), regressed `sigma` `E − NM` (`+9.19 → +10.38 ms`) and `p95(E − NM)` (`+41 → +47 ms`), and multiplied `engine_getBlobs >= 50 ms` stalls ~5× (`0.5% → 2.9%` on `utility`, `0.4% → 2.0%` on `sigma`). Rolling back Wave 20/21 (`400112c`) immediately recovered `utility`'s mean gap to Nethermind (`+3.95 → +1.83 ms`) and cut `utility` stalls from `34 / 1,499` to `5 / 1,057`.
  2. **`tokio 1.51.6` + synchronous C-KZG on Tokio workers caused the remaining 50–180 ms stalls:** PR [#7726](https://github.com/lambdaclass/ethrex/pull/7726) (`b77ec92`) bumped `tokio` `1.51.1 → 1.51.6` (pulling in `tokio#8100`, which reverted stealable LIFO slots back to a private unstealable `core.lifo_slot`). Even after reverting Wave 20/21 (`400112ca`, `n ≈ 2,200` slots), `ethrex` still exhibited `9 / 1,840` (`0.5%`, max `105 ms`) `engine_getBlobs >= 50 ms` stalls on `utility` (vs `0 / 2,395` / `14 ms` max on `372f8f2f`) and `9 / 2,183` `utility` / `31 / 2,277` `sigma` `newPayload` stalls (`>50 ms` slower than both Nethermind and Reth). Fixed in **[#7756](https://github.com/lambdaclass/ethrex/pull/7756)** (`c9f5dbc`) by offloading C-KZG verification to bounded `spawn_blocking` and isolating Auth-RPC on its own 2-worker Tokio runtime.
- **Wave 21 (`PredictedOverlay`, [#7748](https://github.com/lambdaclass/ethrex/pull/7748))** never reached live deployment before `#7755`; its `~0.44 ms` warm AMD replay gain was too small to keep bundled without an isolated physical-Intel-Sigma A/B.
- **Wave 22 `gate8` experiment** (raising the 12-thread Merkle worker cap `6 → 8` on `concrete-ci2` AMD 12t replay) was **discarded** before PR: it won cold 3/3 (`34.42 → 34.08 ms`) but regressed warm 12t full-block p95 (`29.71 → 29.99 ms`, `+0.28 ms`, 1/5 pairs won) because the 2 extra Merkle workers slowed Core-0 `exec` by `+1.37..+1.40 ms` on heavy tail blocks (`26539898`, `26539907`, `26539989`).

## Matched Live `ethPandaOps` Evidence (`eip7870-block-builder`, VALID `engine_newPayload`)

Matched slot-by-slot against identical reference binaries (`Nethermind d6d14029`, `Reth 0f88b685`) before those peers upgraded at slots `15800755` / `15800832` (stalls = ethrex `>50 ms` slower than both Nethermind and Reth on the exact same block):

### `utility`
| Revision | Slots (`n`) | `E` mean / p95 | `E − NM` mean / p95 (`trim95`) | `E − Reth` mean / p95 | `E / Geth` | `newPayload` stalls | `getBlobs >= 50 ms` (max) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `372f8f2f` (pre-Wave 20, `tokio 1.51.1`) | 2,395 | `16.64 / 31` | **`+1.82 / +9`** (`+1.17`) | **`−3.73 / +4`** | **`0.399`** | **`0 / 2,395`** | **`0.0%`** (`14 ms`) |
| `95cdcff7` (Wave 20 + `tokio 1.51.6`) | 1,499 | `20.50 / 48` | `+3.95 / +20` (`+1.19`) | `−3.92 / +21` | `0.477` | `34 / 1,499` | `2.9%` (`127 ms`) |
| `400112ca` (reverted, fixed refs) | 305 | `19.07 / 40` | `+2.14 / +10` (`+1.03`) | `−0.23 / +8` | `0.440` | `5 / 1,057`* | `0.5%` (`105 ms`)* |
| `400112ca` (full window, slots `15800450..15802637`) | 2,183 | `18.20 / 37` | `+2.12` | `−1.74` | — | `9 / 2,183` | `9 / 1,840` (`0.5%`, `105 ms`) |

### `sigma`
| Revision | Slots (`n`) | `E` mean / p95 | `E − NM` mean / p95 (`trim95`) | `E − Reth` mean / p95 | `E / Geth` | `newPayload` stalls | `getBlobs >= 50 ms` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `372f8f2f` (pre-Wave 20, `tokio 1.51.1`) | 2,097 | `29.84 / 62` | `+9.19 / +41` (`+7.06`) | `+6.89 / +38` | **`0.620`** | `20 / 2,097` | `0.1%` |
| `95cdcff7` (Wave 20 + `tokio 1.51.6`) | 1,500 | `33.93 / 75` | `+10.38 / +47` (`+7.40`) | `+5.54 / +44` | `0.690` | `42 / 1,500` | `2.0%` |
| `400112ca` (reverted, fixed refs) | 298 | `31.30 / 72` | `+8.72 / +45` (`+6.45`) | `+8.16 / +44` | `0.680` | `19 / 1,151`* | `0.4%`* |
| `400112ca` (full window, slots `15800356..15802637`) | 2,277 | `31.84 / 70` | `+8.09` | `+7.17` | — | `31 / 2,277` | `6 / 1,925` (`0.3%`, `108 ms`) |

*\*First ~1,050–1,150 rollback slots through 03:41 UTC Dec 5; full ~2,200-slot window shown in the row below.*

## Rules — Do Not Repeat

1. **Never bundle 5–6 unrelated perf changes into one "Wave" PR.** Bundling hybrid P-core/E-core thread pinning, cold merkle overlap, hot-account coalescing, `take_or_wait` tuning, and `OrderedTrie` receipts made attribution impossible when live `p95`/`p99` regressed. Ship one isolated optimization per PR so any gain or regression is unambiguously attributable on `ethPandaOps`.
2. **Never ship Intel hybrid P-core/E-core affinity partitioning validated only on AMD replay.** `HybridCorePartition` / `HybridPCorePinGuard` is a no-op on AMD EPYC (`concrete-ci2`), so AMD replay cannot detect thread-starvation or Tokio-collision regressions that only fire on live Intel hybrid hosts.
3. **Never keep synchronous CPU-heavy FFI (C-KZG, etc.) on Tokio async worker threads or share the Auth-RPC runtime with P2P/public RPC.** Runtime scheduler changes (like `tokio#8100` LIFO slots) turn latent worker blocking directly into 50–180 ms Engine API stalls.
4. **Do not merge micro-wins (`<1%` / `<0.5 ms` on AMD replay) without verifying full-block `p95`/`p99` and same-block stalls** — especially on constrained core counts (`<= 12` threads).
5. **Always compare live `ethPandaOps` slot-by-slot against fixed reference client versions** (not raw averages across different time windows, which mix mainnet block-heaviness shifts and peer upgrades with ethrex changes).
