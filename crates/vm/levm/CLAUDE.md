# LEVM

The EVM (`ethrex-levm`). Entry point `src/vm.rs`; opcodes in `src/opcode_handlers/`, gas in
`src/gas_cost.rs`, precompiles in `src/precompiles.rs`, L1/L2 behaviour differences in `src/hooks/`
(`default_hook.rs` vs `l2_hook.rs`). Background docs: `docs/vm/levm/`.

## Testing a change

- Unit tests of the crate: `cargo test -p ethrex-levm` (what CI's LEVM "Test" job runs via `make test`).
- Most LEVM tests live in `ethrex-test`: `cargo test -p ethrex-test --test ethrex_tests levm::`
  (narrow with a module, e.g. `levm::eip7702_tests`). Add new tests there, in `test/tests/levm/`.
- EF state tests, as CI runs them (fixtures downloaded on first run):
  `make -C tooling/ef_tests/state download-evm-ef-tests run-evm-ef-tests-ci`.
  Pass a subset with `make -C tooling/ef_tests/state run-evm-ef-tests flags="..."`.
- If you touched crypto or precompiles: `make -C tooling/ef_tests/state test-levm-nostd-crypto`.
- Blockchain EF tests also exercise LEVM: `make -C tooling/ef_tests/blockchain test`.
- Lint: `cargo clippy -p ethrex-levm --all-targets -- -D warnings`, plus the root L1 lint.

## Gotchas

- Code here also runs inside the zkVM guest (`crates/guest-program` depends on it), so changes reach the guest ELFs.
- The differential fuzzer (`crates/guest-program-v2/fuzz-diff`, its own workspace and toolchain) keeps
  planted-bug patches against LEVM in `fuzz-diff/planted/`. If you move the code they patch, CI fails until
  they are regenerated; check with `git apply --check crates/guest-program-v2/fuzz-diff/planted/*.patch`.
- Performance matters: CI benchmarks LEVM against REVM on PRs that touch LEVM (`make revm-comparison`, needs `solc`
  and `hyperfine`). PRs labeled `performance` need a `CHANGELOG.md` entry.
- New fork behaviour is gated by fork; see `docs/vm/levm/forks.md`.
