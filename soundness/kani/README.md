# `soundness/kani/` — Bounded Pure-Rust Kani Model Checking (Wave 2)

Planned bounded model checking harnesses (`cargo kani`) strictly for **pure-Rust** consensus-critical invariants with explicit verified unwind bounds:

- RLP / SSZ length, bounds, and canonical-encoding parsers
- EIP-7928 BAL ordering and item-cap validators
- EIP-8037 / EIP-7918 gas and blob-fee formulas (overflow-freedom and monotonicity)
- LEVM `Stack` / `Memory` growth bounds
- Pure-Rust fast-path vs reference-routine equivalence

Inline assembly and zkVM syscalls are explicitly excluded from Kani stubbing and are planned to be covered by the P0.B1 native release ISA and actual zkVM ELF differential lanes instead.
