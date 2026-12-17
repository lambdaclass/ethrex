# Soundness Roadmap

## Enforced Milestones

### M1: `KECCAKF1600` (`0x21`) Crypto, LEVM & TCO Invariants
- Independent FIPS 202 pure-Rust reference (2D state, Algorithm 5 LFSR round constants, Algorithm 2 rotation offsets) and `BigUint` unbounded EVM gas oracle.
- Four-way differential cross-check against `ethereum/EthLib` (`EthLib/Cryptography/Exports/Keccak.lean`, `eth_keccak_f1600`).
- Fork isolation across all 28 `Fork` variants on canonical, fast, and `nightly-tco` dispatch loops.
- Stack underflow precedence, exact static and memory-expansion gas (linear + quadratic), OOG memory atomicity, overflow error classification (`OutOfGas`), explicit little-endian decode/encode, exact 200-byte write footprint at arbitrary byte offsets, `STATICCALL` and EIP-8141 `VERIFY` execution, custom `Crypto` provider fidelity and unwind rollback.
- Deterministic planted-bug kill matrix covering all 12 registered invariants (100% semantic kill rate, rejecting compile-failure false kills).

## Queued Follow-Ups
- **M2 — EIP-8141 `PROOF` Pure-Context Admission:** Pending upstream specification decision in EIPs#12961 on whether `0x21` is admitted into EIP-8141 `PROOF` pure-context frames (`crates/vm/levm/src/opcodes.rs`).
- **M3 — `guest-program-v2` Hegotá Interpreter & zkVM Differential Fuzzing:** Extend `crates/guest-program-v2` beyond Amsterdam to Hegotá and remove `0x21` from `NOT_FUZZED`.
- **M4 — Multi-Architecture CI Matrix:** Run native ABI/canary and Miri checks across x86-64 (scalar + AVX-512VL), ARM64 Linux (scalar + SHA3-CE), ARM64 macOS (scalar + SHA3-CE), and big-endian portable targets.
