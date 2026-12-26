# `soundness/lean/` — Lean 4 Formal Proofs (Milestone 2)

Planned standalone Lean 4 Lake project targeting machine-checked mathematical proofs extracted from live Rust production code in `../../crates/*` (relative to `soundness/lean/`) via **Aeneas** / **hax**:

- **EIP-8037 2D gas accounting** (regular vs state-gas reservoir conservation and revert restoration)
- **EIP-7928 Block Access List** canonical ordering, uniqueness, and cap soundness
- **RLP & progressive SSZ** encode/decode canonical bijectivity
- **Pure-Rust `u256` & field arithmetic** reference equivalence
- **Merkle Patricia Trie** key-update commutativity and canonical root uniqueness (modulo Keccak-256 collision resistance)

Planned Milestone 2 integration: executable Lean specs will validate traces emitted by Rust tests, and `soundness/drift_guard/` will cross-fingerprint shared constants against Lean definitions.
