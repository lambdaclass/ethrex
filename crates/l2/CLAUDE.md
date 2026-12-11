# ethrex L2

Rollup stack (`ethrex-l2`). Sequencer in `sequencer/` (block producer, L1 committer, watcher, proof
coordinator/sender), Solidity contracts in `contracts/src/`, SDK in `sdk/`, storage in `storage/`,
TEE in `tee/`, based rollup in `based/`. Docs: `docs/l2/` and `docs/developers/l2/`.

## Building and checking

- Always build with the L2 features: `cargo check --workspace --features l2,l2-sql` (from the repo root).
- CI "Lint L2": `cargo clippy --workspace --features l2,l2-sql -- -D warnings`, `make lint`, `cargo fmt --all -- --check`.
  It needs RISC0 installed and a placeholder SP1 ELF; locally, create it with
  `mkdir -p crates/guest-program/bin/sp1/out && touch crates/guest-program/bin/sp1/out/riscv32im-succinct-zkvm-elf`.
- Unit and integration tests CI runs without a live stack:
  - `cargo test -p ethrex-l2 --lib native_rollup`
  - `cargo test -p ethrex-test --features l2 --test ethrex_tests l2::<module>` (e.g. `l2::p2p_block_import`,
    `l2::native_rollup_sol_offsets`, `l2::ssz_round_trip`).
- `make test` here (`crates/l2/Makefile`) is the full integration suite. It needs an L1, an L2 and a prover
  already running (`make init` in another terminal); see `docs/developers/l2/integration-tests.md`.
  The root `make test` excludes `ethrex-l2` for this reason.

## Files that must be regenerated

- **Contracts → genesis.** After changing `contracts/src/`, run
  `COMPILE_CONTRACTS=1 cargo build --release --features l2 --bin ethrex` (needs `solc`) and commit the
  updated `fixtures/genesis/l2.json`. CI fails if it differs.
- **Genesis → blob fixtures.** CI runs `make validate-blobs` (in this directory). If it fails, follow
  `docs/workflows/regenerate-blobs.md`.
- `NativeRollup.sol` is immutable once deployed: its byte offsets are pinned by `l2::native_rollup_sol_offsets`.
  Don't "fix" that test by updating constants without understanding the deployed layout.
