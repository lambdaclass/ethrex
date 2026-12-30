# ethrex

Ethereum execution client in Rust (L1 node + L2 rollup stack). Keep this file to the
map and the gotchas; details live in `docs/` and in the `CLAUDE.md` of each area.

## Map

- `cmd/ethrex/` — the node binary (the root workspace's only default member).
- `crates/blockchain/` — block execution, fork choice, mempool, payload building.
- `crates/vm/` — `ethrex-vm` wrapper; `crates/vm/levm/` is the EVM (LEVM). See its `CLAUDE.md`.
- `crates/common/` — types, RLP (`rlp/`), Merkle Patricia trie (`trie/`), crypto (`crypto/`).
- `crates/storage/` — store API and backends (RocksDB, in-memory).
- `crates/networking/` — `p2p/` (devp2p, snap sync) and `rpc/` (JSON-RPC, Engine API).
- `crates/l2/` — sequencer, prover client, contracts, L2 SDK. See its `CLAUDE.md`.
- `crates/guest-program/`, `crates/guest-program-v2/`, `crates/prover/` — zkVM guests and prover.
- `test/` — `ethrex-test`: most crates' tests live here, in `test/tests/<area>/`.
- `tooling/` — separate workspace: EF test runners, hive report, load tests, repl, benches.
- `docs/` — mdbook (`docs/SUMMARY.md`). Dev guides in `docs/developers/`, internals in `docs/l1/`, `docs/l2/`, `docs/vm/`.

## Gotchas

- **Many workspaces.** The root `Cargo.toml` excludes `crates/guest-program-v2`, `tooling/zkevm_bench` and
  `crates/vm/levm/bench/revm_comparison`; `tooling/` and each guest bin under `crates/guest-program/` have
  their own workspace and `Cargo.lock`. `cd` into the workspace before running Cargo there.
- **Two toolchains.** Root pins `1.93.0` (`rust-toolchain.toml`); `crates/guest-program-v2` pins `1.97.1`.
- **`cargo check` at the root only checks `cmd/ethrex`** (`default-members`). Use `-p <crate>` or `--workspace`.
- **Features change what compiles.** L2 code needs `--features l2,l2-sql`; some `ethrex-test` files need
  `--features rocksdb`. A green build without the right features may not have compiled your change.
- `zkevm_bench` is x86-64 only. RISC0 guest lockfiles are temporarily skipped (`c-kzg` pin, see `Makefile`).

## Checking a change

Run the narrowest thing that covers the change, then what CI runs for that area:

- Single crate: `cargo test -p <crate>`; tests in `ethrex-test`: `cargo test -p ethrex-test --test ethrex_tests <filter>`.
- L1 lint (CI "Lint"): `cargo check && cargo clippy -- -D warnings && cargo fmt --all -- --check`,
  and the same three with `--workspace --all-targets` inside `tooling/` if you touched it.
- L1 unit tests as CI runs them:
  `cargo test --workspace --features rocksdb --exclude 'ethrex-l2*' --exclude ethrex-prover --exclude ethrex-guest-program`.
  `make test` is not equivalent (no `rocksdb`, only excludes `ethrex-l2`).
- Full lint: `make lint` (`lint-l1` + `lint-l2`, release builds; slow).
- `no_std` crates (`ethrex-rlp`, `ethrex-crypto`, `ethrex-trie`): CI builds them for a zkVM target with a pinned
  nightly; see `.github/workflows/pr_nostd.yaml`. Don't add `std`-only imports there.
- Blockchain EF tests: `make -C tooling/ef_tests/blockchain test` (downloads fixtures on first run).
- Hive: `make run-hive*` targets need Docker; see `docs/developers/l1/testing/hive.md` before picking one.
- Avoid running the whole workspace test suite for a local change: it is slow and needs fixtures.

## Benchmarking performance

Compare against `main` on the same machine and in release builds. A single run proves nothing, so use
`hyperfine` with warmup and several runs. For a long perf session, follow `docs/perf/methodology.md` (written
for Claude) and check `docs/perf/ideas.md` for what was already tried. Its `perf_bench` binary no longer exists; use the commands below.

- **Block execution** (what CI runs on PRs labeled `performance`, `pr_perf_blocks_exec.yaml`): build
  `ethrex` on `main` and on the branch, then
  `hyperfine -w 5 -r 10 -N --setup "<base-bin> removedb" -L bin base,head "./bin/ethrex-{bin} --network fixtures/genesis/perf-ci.json --force import ./fixtures/blockchain/l2-1k-erc20.rlp --removedb"`.
  The `.rlp` fixtures are in Git LFS (`git lfs pull`).
- **Block building:** `cargo bench -p ethrex-benches --bench build_block_benchmark` (criterion; CI compares it against the base branch).
- **LEVM vs REVM:** `make -C crates/vm/levm revm-comparison` (needs `solc` and `hyperfine`).
- **Real blocks with a synced DB:** `tooling/import_benchmark/` (`make run-bench BENCH_ID=1 NETWORK=mainnet`;
  see its README for the DB and `chain.rlp` setup).
- **Load on a running node:** `make start-node-with-flamegraph`, then `make load-test` (or `-erc20`, `-fibonacci`, `-io`).
- **Profiling:** CPU and memory profiling is covered in `docs/developers/l1/profiling.md` (`--features cpu_profiling`).
  EF-test flamegraphs and samply profiles come from `make -C tooling/ef_tests/state flamegraph-run-ef-tests` and `samply-run-ef-tests`.
- PRs labeled `performance` need a `CHANGELOG.md` entry and trigger the CI benchmarks above.

## Files that must be regenerated

- Changing CLI flags: update the help block in `docs/CLI.md` (`cargo run --bin ethrex -- --help`); CI diffs them.
- Changing L2 contracts: see `crates/l2/CLAUDE.md` (`fixtures/genesis/l2.json` must be regenerated).
- Changing dependencies: may touch several `Cargo.lock` files; check with `make check-cargo-lock` and `make deny`.

## PRs and commits

- Title: `<type>(<scope>[,<scope>]): <subject>`; scopes `l1`, `l2`, `levm` (required); subject starts lowercase.
  Types and details in `CONTRIBUTING.md`.
- Commits must be signed.
- PRs labeled `performance` must add a `CHANGELOG.md` entry.
