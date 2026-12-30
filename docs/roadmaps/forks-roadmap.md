# Forks Team Roadmap - ethrex

Next fork: **Glamsterdam** (CL Gloas, EL Amsterdam). Mainnet activation: 2027-01-26 14:40:23 UTC (epoch 505600, `amsterdamTime` 1800974423).

| Acronym | Meaning |
|---------|---------|
| **SFI** | Scheduled for Inclusion - will be in the fork |
| **CFI** | Considered for Inclusion - likely, under discussion |
| **PFI** | Proposed for Inclusion - proposed |
| **DFI** | Declined for Inclusion - won't be included |
| **BAL** | Block-Level Access Lists (EIP-7928) |

---

## Current Devnet

**glamsterdam-devnet-8**

- Spec baseline: [`devnets/glamsterdam/8`](https://github.com/ethereum/execution-specs/tree/devnets/glamsterdam/8)
- Fixtures: [`tests@v21.0.2`](https://github.com/ethereum/execution-specs/releases/tag/tests@v21.0.2), a patch follow-up to `tests@v21.0.0`, the first mainnet bundle to carry Amsterdam, which is why there is no longer a separate devnet pin
- EELS simulator image tag: `v21.0.2`
- Status: 🟢 aligned, blockchain, state and engine ef-tests green on the v21.0.2 bundle
- Tracking: [#6583]

**Bumping to a new bundle:** run `.github/scripts/bump-fixtures.sh <release> --zkevm <zkEVM release>`, with the zkEVM release that is filled from the new one, which moves `tooling/ef_tests/.fixtures_url`, `tag` in `.github/config/hive/pins.yaml` and the lines above together, since grading one release's client against another's bundle fails every fixture the releases disagree on (`make check-fixture-pins` fails in CI when they differ), then re-run the three ef-test suites and hive `eels/consume-enginex`. The overlay file that used to add the devnet bundle on top of the mainnet one is gone: v21.0.0 ships more Amsterdam fixtures than the last devnet release did (`for_amsterdam` 3277 against 3118, `for_bpo2toamsterdamattime15k` 58 against 41), so an overlay would now downgrade coverage instead of adding to it.

v8.1.1 was announced as coverage-only, which holds for the numbers: the amsterdam fork
diff is a `Uint` -> `ExecutionGas` type-wrapper refactor with every value unchanged. One
behaviour did change — `calculate_excess_blob_gas` now reads the blob fields from a
`PreviousHeader` as well as a `Header` ([specs#3352]), so accumulated excess blob gas
survives a fork transition instead of resetting to zero at the fork block. ethrex already
matched, since `calc_excess_blob_gas` reads the parent unconditionally.

## Next up

| Item | Why it matters |
|------|----------------|
| **EIP-8070 (eth/72)** | Mandatory for all ELs on devnet-8. In review at [#6776]. Ships no fixtures and hive covers it execute-only ([hive#1365]), so the bundle gives it zero coverage either way — needs an `execute` sim wired up. |
| **`debug_getRawBlockAccessList`** | Protocol-side requirement per [execution-apis#851](https://github.com/ethereum/execution-apis/pull/851) (merged), along with `-32001`/`4444` for the BAL getters. Implemented by [#7069]. |
| **EIP-8038 spec text** | The v8.0.0 access-list repricing landed in the tests ahead of its EIPs PR. Confirm the EIP matches once that merges. |
| **`eth_simulateV1`** | Implemented ([#6212]): multi-block simulation with state/block overrides, `validation`, `traceTransfers` and `returnFullTransactions`, spec error codes (-38010..-38026). Engine in `crates/blockchain/simulate.rs`, handler in `crates/networking/rpc/eth/simulate.rs`. A simulated Amsterdam block models EIP-8037 two-dimensional gas and commits to its EIP-7928 Block Access List, and `movePrecompileToAddress` is applied rather than only validated. One known divergence, pinned by tests: `maxUsedGas` omits the EIP-7623 calldata-floor term that geth and reth both apply, so a calldata-heavy call that also earns a refund reports more gas than they do. The hive `rpc-compat` pin predates the `eth_simulateV1` test corpus, so CI does not exercise it yet; conformance is covered by ported `.io` scenarios in the RPC crate's tests. |
| **EIP-8189 (snap/2)** | BAL-based state healing, newly listed in [EIP-7773]. Not evaluated. |
| **EIP-7904** | Informational compute-gas analysis; only a Nethermind draft ([#9619]) exists. Revisit if it reaches SFI. |

---

## Implementation Status

### Amsterdam EL — devnet-8 scope (16 EIPs per [EIP-7773])

15 implemented, EIP-8070 in review. The gas EIPs repriced in v8.0.0:

| EIP | Title | devnet-8 pricing | Owner |
|-----|-------|------------------|-------|
| **2780** | Resource-based Intrinsic Transaction Gas | transfer log cost folded into a flat `TX_VALUE_COST` of 6000; a creation carrying value pays no value charge | Edgar |
| **8038** | State-Access Gas Cost Update | access-list entries cost the cold access minus `WARM_ACCESS` (2900), so prepaying is gas neutral | Edgar |
| **8037** | State Creation Gas Cost (2D gas) | flat two-dimensional inclusion gate; only the execution dimension is capped at `TX_MAX_GAS_LIMIT` | Edgar |
| **7928** | Block-Level Access Lists | unchanged in v8.0.0 | Edgar |

Also implemented and passing: **7708** ETH transfers emit logs (Edgar), **7778** block gas
accounting without refunds (Edgar), **7843** SLOTNUM (Esteve), **8024**
DUPN/SWAPN/EXCHANGE (Esteve), **7976** calldata floor cost, **7981** access list cost,
**7954** max contract size (24→32 KiB), **7610** revert creation on non-empty storage,
**8246** remove SELFDESTRUCT burn, **8282** builder execution requests, **7997**
deterministic factory (genesis predeploy, no client code).

Outside the devnet-8 set: **8159** eth/71 BAL exchange, **7975** eth/70 partial receipt
lists, **7872** max blob flag (PFI), **8025** optional execution proofs ([#6361], #6516,
#6549, #6560 — Hegotá PFI per [EIP-8081], may end up Hegotá-only).

### Not implemented — EL candidates

| EIP | Title | Stage |
|-----|-------|-------|
| **7904** | Compute Gas Cost Analysis | CFI (Informational) |
| **7979** | Call/Return Opcodes | PFI |
| **8163** | Reserve Opcode | PFI |
| **8189** | snap/2 BAL-Based State Healing | listed in [EIP-7773], not evaluated |

### CL-side

No EL work; tracked so ACDE outcomes are visible. **7732** ePBS (SFI, CL headliner),
**7688** forward-compatible consensus structures, **8045** exclude slashed validators from
proposing, **8061** exit/consolidation churn, **8080** exits via the consolidation queue,
**8136** cell-level deltas for data column broadcast.

Glamsterdam declined 47 EIPs per [EIP-7773], including EIP-7692 (EOF) and EIP-7937
(64-bit EVM). EIP-7805 (FOCIL) was re-targeted at Hegotá.

### Would reopen if re-proposed

- **Deferred-on-success state-gas charging** for `CREATE`/`CREATE2`/`CALL*` — misilva73
  audit point #3 in [specs#2804](https://github.com/ethereum/execution-specs/issues/2804),
  declined for the BAL devnets.
- **Debug receipt fields** — extending `debug_getBlockReceipts` with `regularGasUsed` /
  `stateGasCharged` / `stateGasRefunded` / `cumulative*`
  ([PM #2033](https://github.com/ethereum/pm/issues/2033#issuecomment-4397074196)). A
  cross-client debug aid, not fork scope.

---

## Fork Infrastructure

The fork enum lives in `crates/common/types/genesis.rs`, ending at `Amsterdam`;
activation timestamps are `ChainConfig` fields, with `bpo1_time`..`bpo5_time` already
defined for the BPOs and Hegotá. Amsterdam is scheduled on Sepolia (`amsterdamTime`
1791294816, 2026-10-06 13:53:36 UTC, epoch 353024; ethereum/pm#2205, EIP-7773) and Hoodi
(`amsterdamTime` 1797361944, 2026-12-15 19:12:24 UTC, epoch 143616; ethereum/pm#2305,
eth-clients/hoodi#35) and mainnet (`amsterdamTime` 1800974423, 2027-01-26 14:40:23 UTC,
epoch 505600; ethereum/pm#2322, ethereum/consensus-specs#6010, eth-clients/mainnet#20) in
their genesis files under `cmd/ethrex/networks/`. Hoodi's earlier 2026-10-26 activation was
unscheduled (eth-clients/hoodi#33) before its current date was set.

---

## Next Fork: Hegotá (H2 2026)

CL = **Heka**, EL = **Bogotá**; primary source [EIP-8081].

- **SFI:** **7805** FOCIL — headliner, promoted after being declined from Glamsterdam.
- **CFI:** **8141** Frame Transaction (account abstraction) — lost the headliner debate,
  retained as a non-headliner.
- **PFI:** **4758** deactivate `SELFDESTRUCT`, **7709** read `BLOCKHASH` from storage,
  **7716** anti-correlation attestation penalties, **8025** optional execution proofs,
  **8188** state tiering by write age, **8205** withdrawal credentials preregistration,
  **8253** bump nonce of zero-nonce storage accounts.

---

## Meetings

- **ACDE** — Thursdays. Attend live, or review the recording and transcript afterwards for
  CFI/SFI status changes.
- **ACDT** (testing) — Mondays, followed by Edgar.

Agendas and notes for both: [ethereum/pm](https://github.com/ethereum/pm).

## Links

- [EIP-7773 Meta Glamsterdam][EIP-7773] · [EIP-8081 Meta Hegotá][EIP-8081]
- [Upstream tracker — execution-specs#2804](https://github.com/ethereum/execution-specs/issues/2804)
- [Reth Amsterdam tracking issue](https://github.com/paradigmxyz/reth/issues/18783)
- [ethrex docs/eip.md](../eip.md) — EIP tracking
- [ethrex ROADMAP.md](../../ROADMAP.md) — general roadmap

[#9619]: https://github.com/NethermindEth/nethermind/pull/9619
[hive#1365]: https://github.com/ethereum/hive/pull/1365
[specs#3352]: https://github.com/ethereum/execution-specs/pull/3352
[#6212]: https://github.com/lambdaclass/ethrex/issues/6212
[#6361]: https://github.com/lambdaclass/ethrex/pull/6361
[#6583]: https://github.com/lambdaclass/ethrex/issues/6583
[#6776]: https://github.com/lambdaclass/ethrex/pull/6776
[#7069]: https://github.com/lambdaclass/ethrex/pull/7069
[EIP-7773]: https://eips.ethereum.org/EIPS/eip-7773
[EIP-8081]: https://eips.ethereum.org/EIPS/eip-8081
