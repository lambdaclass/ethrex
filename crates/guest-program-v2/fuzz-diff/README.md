# fuzz-diff

The differential fuzzer. It generates transactions with pre-states around them, runs each on the
guest's EVM, on ethrex's own LEVM (the node's, built from this tree) and on two independent EVMs,
and reports every case where one of them disagrees with the guest. When they disagree among
themselves, the execution specs' own t8n decides.

It is a host-only crate: nothing in `bin/zisk` depends on it, and its oracle crates are declared
for non-zkVM targets only, so no guest build can link them.

## Overview

A case is a pre-state, a block environment and one signed transaction (`case.rs`). Each case runs
on:

| Executor | What runs | How |
|---|---|---|
| `ours` | the guest's EVM: `evm::execution::process_transaction` | in process (`oracle/ours.rs`) |
| `levm` | the node's LEVM (`crates/vm/levm`, this tree) through block execution | in process (`oracle/levm.rs`) |
| `revm` | revm `43.0.1` (`REVM_VERSION`) | in process (`oracle/revm.rs`) |
| `geth` | geth's `evm t8n` at `v1.17.8` (`GETH_VERSION`) | subprocess (`oracle/geth.rs`) |
| `spec` | the execution specs' t8n at `tests-zkevm@v21.0.7` | subprocess, adjudicator only (`oracle/spec.rs`) |

The fields compared (`outcome.rs`): the status with the halt kind, gas used, the block gas and
its regular and state dimensions, return data, logs in order, the post-state of every account,
and the block access list on Amsterdam. An executor that cannot report a field (t8n reports no
halt kind, no return data and no gas split) is not compared on it.

| Module | What it does |
|---|---|
| `generate.rs` | the generators: programs built from snippets, transaction shapes, pre-states |
| `precompile_inputs.rs` | call data at the edges of the 18 precompiles |
| `case.rs` | the case, transaction signing and encoding, t8n's JSON layouts |
| `oracle/` | the executors behind one `Oracle` trait |
| `outcome.rs`, `bal.rs` | what an executor reports, and the field-by-field comparison |
| `exclusions.rs` | known oracle deviations from the spec, each with its evidence |
| `run.rs` | one case through every executor, and the verdict on each oracle |
| `minimize.rs` | deterministic shrinking of a disagreeing case |
| `crasher.rs` | the crasher file |
| `rng.rs`, `json.rs` | the seeded generator, and a small JSON reader and writer |

## Setup

LEVM and revm build with the crate. geth's `evm` and the spec's Python are installed separately.

### geth's `evm`

The fuzzer refuses any `evm` whose `evm --version` does not name `1.17.8`. On Linux x86-64, the
release's alltools archive has it:

```bash
curl -LO https://gethstore.blob.core.windows.net/builds/geth-alltools-linux-amd64-1.17.8-a5790770.tar.gz
echo "3bcf870a525c815e20713aea238982db6c18ac53d4e8bdcb79109c11b430f911  geth-alltools-linux-amd64-1.17.8-a5790770.tar.gz" | sha256sum -c
tar -xzf geth-alltools-linux-amd64-1.17.8-a5790770.tar.gz
./geth-alltools-linux-amd64-1.17.8-a5790770/evm --version   # evm version 1.17.8-stable-a5790770
```

Give its path with `--geth-evm <path>` or `FUZZ_DIFF_GETH_EVM`. Without either, the fuzzer runs
`evm` from `PATH`.

### The spec's Python

The adjudicator runs `python -c "... execution_testing.evm_tools ..." t8n ...`, so it needs a
Python whose environment has [ethereum/execution-specs](https://github.com/ethereum/execution-specs)
at `tests-zkevm@v21.0.7` installed, with its `execution_testing` package. execution-specs pins
its dependencies in its own `uv.lock`, and that tag needs `uv` 0.13.4 or newer:

```bash
git clone https://github.com/ethereum/execution-specs
cd execution-specs
git checkout tests-zkevm@v21.0.7
uv sync --frozen
.venv/bin/python -c "import execution_testing.evm_tools"   # no output: ready
```

Give that interpreter, `<execution-specs>/.venv/bin/python`, with `--spec-python <path>` or `FUZZ_DIFF_SPEC_PYTHON`. Without either, the fuzzer runs `python3` from `PATH`.

The spec runs only to adjudicate, to report a crasher, or to replay one, so most cases never call
it. When it cannot run, the case it was asked about stays open and the run fails: a missing
spec never lets a disagreement pass.

## Usage

```text
fuzz-diff --target <storage|calls|precompiles|arithmetic|evm|all> --iterations N --seed S
          [--fork amsterdam|bpo2|all] [--threads N] [--crashers DIR] [--minimize-budget N]
          [--geth-evm PATH] [--spec-python PATH]
fuzz-diff --replay <crasher.json> [--spec] [--geth-evm PATH] [--spec-python PATH]
```

| Flag | Meaning |
|---|---|
| `--target T` | the generator to run; `all` shares the iterations round-robin among the five |
| `--iterations N` | how many cases to run |
| `--seed S` | the run's seed; case `i` of a target is a function of `(S, target, i)` alone |
| `--fork F` | `amsterdam` (default), `bpo2`, or `all`, which alternates them per target |
| `--threads N` | worker threads (default: the available parallelism) |
| `--crashers DIR` | where crasher files go (default: `target/fuzz-diff/crashers` in the workspace) |
| `--minimize-budget N` | the most shrinking attempts per crasher (default 1,500) |
| `--geth-evm PATH` | geth's `evm` (else `$FUZZ_DIFF_GETH_EVM`, else `evm` on `PATH`) |
| `--spec-python PATH` | the spec's Python (else `$FUZZ_DIFF_SPEC_PYTHON`, else `python3` on `PATH`) |
| `--replay FILE` | runs one crasher file's minimized case again on every executor |
| `--spec` | with `--replay`, also prints the spec's verdict on the case |

| Target | What its cases stress |
|---|---|
| `storage` | SLOAD, SSTORE, TLOAD and TSTORE in every original/current/new combination, refunds, and SSTOREs left exactly around EIP-2200's 2,300-gas sentry |
| `calls` | the CALL family, CREATE and CREATE2 (collisions, code limits), SELFDESTRUCT, return data, and neighbour contracts that call back, revert or recurse |
| `precompiles` | all 18 precompiles, called directly and through every call opcode, with inputs at their length, encoding, field and subgroup edges, and gas at their charge |
| `arithmetic` | arithmetic, bitwise and stack opcodes over 256-bit edge operands |
| `evm` | a mix of every opcode, the bytes the fork leaves undefined, and runnable random bytes |

### ethrex's LEVM

`levm` is the node's LEVM as built from this tree, so the fuzzer tests the EVM ethrex ships, not
only the guest's. It is called only through the entry points block execution uses, never a test
shortcut or a copy of their logic, so an API change in ethrex breaks this crate's build:

- **import**: `validate_block_pre_execution` against a parent header built for the case, then
  `Evm::new_for_l1`, `execute_block` and `get_state_transitions`. The receipt's own success bit,
  cumulative gas and logs, and the import's own `block_gas_used` (what the node checks against
  the header) are what is reported, never rebuilt from the per-transaction gas breakdown; the
  breakdown only tells a revert from a halt and must agree with the receipt.
- **block access list** (Amsterdam): the import must produce one, and none before Amsterdam. It
  is taken as a peer receives it, encoded and decoded by the node's RLP, and must pass the checks
  the node runs on a list it is handed (`validate_supplied_block_access_list`: canonical order,
  code sizes, the commitment) and on the one it computes (`validate_block_access_list_hash`:
  indices, size, the header's hash). It is compared in the order it arrives, so a list out of
  EIP-7928's order is a difference (`bal:order`), not something sorting hides.
- **build**: `apply_system_calls`, then `Evm::execute_tx`, as the payload builder does, with the
  builder's block gas accounting. This gives the halt kind and the return data, and must agree
  with import on every field, block gas and the receipt's success bit included.
- **parallel import** (Amsterdam): `execute_block_pipeline` with the list as received and parallel
  execution enabled. Its receipts must equal import's, field for field, as must its
  `block_gas_used` and post-state.

The system contracts (EIP-7002, EIP-7251, EIP-8282) are in the pre-state, as geth's t8n has them;
their accounts are left out of the comparison. LEVM declines a case only for two header shapes
no chain has, each counted under its reason and bounded by the quick test (at most 5% of cases):

- *no parent header reaches the case's excess blob gas*: the parent search runs the node's own
  `calculate_base_fee_per_gas` and `calc_excess_blob_gas` over every blob count a parent can
  carry, under both of EIP-7918's updates, at the case's base fee and at the least and greatest
  parent fees that lead to it (the parent's fee decides which update applies). What is left are
  headers whose execution base fee forces the reserve-price update while their excess is below
  what that update gives from any parent: about 0.7% of cases.
- *the system calls' block access list entries exceed EIP-7928's cap at this gas limit*: the
  case's own entries fit the cap, and the system accounts' entries are exactly what the system
  calls put there in the same block without the transaction. An entry more on a system account
  is not excused: the block is then judged rejected, against every other executor.

`levm` was ethrex's LEVM pinned at tag v29.0.0. That pin and the live LEVM cannot link into one
binary (both `ethrex-crypto`s define the same assembly symbols, `KeccakF1600` and `_blake2b_f`),
so the live LEVM took its place. Comparing every executor against the guest's EVM on the same
case still checks LEVM against revm, geth and the spec on every field. The one v29 exclusion
today's LEVM no longer needs (`zero-price-coinbase-bal`) is gone, and its test now checks that
LEVM lists the coinbase.

Every target also varies the transaction: all five types, chain ids, signatures broken on
purpose, access lists, blobs, authorizations, and gas limits around the intrinsic cost, the
calldata floor and the charges the code meets.

## How disagreement is judged

`run::evaluate` gives each oracle one verdict per case:

- **Agrees**: every field it reports equals the guest's.
- **Excluded**: it differs only on shapes an exclusion of that oracle covers.
- **Disagrees**: any other difference.
- **Unsupported**: it cannot run the case, with the reason counted in the summary (revm takes
  the sender as given, so it does not run a case whose signature is broken on purpose; LEVM's
  two header shapes are above).
- **Failed**: it crashed, timed out, or wrote output that could not be read.

A case is **open** when an oracle disagrees or fails, or when the guest's EVM fails. The run
fails when any case is open, when a case reaches an opcode the guest's EVM does not run
(`BLOCKED`, a generator bug), or when an oracle failed.

### Exclusions

`exclusions.rs` lists the shapes where an oracle is wrong per the spec, each with the spec's
evidence, which the run prints whenever the exclusion was used. An exclusion is narrow by
construction:

- It drops one oracle's disagreement on one shape and nothing else. With two differences, each
  must have an exclusion of that oracle.
- It stands only when another oracle that reports the excluded fields agrees with the guest's
  EVM outright, or else when the spec does, on that very case. So it cannot hide a mistake of the
  guest's EVM.
- Each is counted in the run's summary and unit-tested against the real oracle
  (`each_exclusion_matches_what_its_oracle_still_does`), so it fails once the oracle changes.

| Exclusion | Oracle | The oracle's deviation |
|---|---|---|
| `underflow-before-gas-kind` | levm, revm | charges gas before it pops, so reports OutOfGas where the spec raises StackUnderflowError |
| `memory-offset-past-64-bits-kind` | levm | names the out-of-gas halt for a huge memory offset VeryLargeNumber or OutOfBounds |
| `dup-underflow-kind` | revm | reports a DUP on too few items as StackOverflow |
| `dupn-swapn-exchange-invalid-immediate-kind` | levm, revm | names a forbidden DUPN, SWAPN or EXCHANGE immediate InvalidOpcode, not InvalidParameter |
| `returndatacopy-out-of-bounds-kind` | levm | names OutOfBoundsRead OutOfBounds |
| `returndatacopy-bound-before-gas-kind` | revm | checks RETURNDATACOPY's bound before its charge |
| `precompile-length-before-gas-kind` | revm | charges a precompile before it checks the input length |
| `not-activated-opcode-kind` | revm | names an Amsterdam opcode under BPO2 NotActivated, or charges for it first |

### Crashers

The first three open cases of each kind (oracles and field kinds that disagree) are minimized,
judged by the spec, and written to `--crashers` as `<target>-s<seed>-i<index>.json`, the index
zero-padded to six digits (`storage-s1-i000063.json`). Shrinking
(`minimize.rs`) drops authorizations, access-list entries, blobs, calldata, value, accounts,
slots and code bytes, and lowers the gas limit, keeping each step only while the case still
disagrees the same way. A crasher file holds the minimized case, every executor's report, the
differences, the spec's verdict, and the case as generated. In the verdict, `ours` is the guest's
EVM: `ours and every oracle`, `ours (<oracle> wrong)`, `the oracles: ours is wrong`, or
`neither: ...`.

`fuzz-diff --replay <file>` runs a crasher's case again; it reads only the file's `case`.
Crashers kept as regression tests live in `tests/crashers/`, trimmed to `id`, `fork`, a `checks`
note on the rule the case pins, and `case`. `tests/crashers.rs` replays each on the guest's EVM,
LEVM and revm in `cargo test`, without geth or the spec.

## Example

```bash
cargo run --release -p fuzz-diff -- --target all --fork all --iterations 2000 --seed 1 \
  --geth-evm ./geth-alltools-linux-amd64-1.17.8-a5790770/evm --spec-python <execution-specs>/.venv/bin/python
```

```text
fuzz-diff: targets storage,calls,precompiles,arithmetic,evm | 2000 iterations | seed 1 | fork amsterdam,bpo2 | ...
target        cases success revert   halt rejected agree-all   open blocked
storage         400      79     21    182      118       339      0       0
calls           400      99     10    174      117       341      0       0
precompiles     400     203     12     76      109       391      0       0
arithmetic      400     132     27    134      107       353      0       0
evm             400      64      6    192      138       308      0       0
executed/rejected by transaction type: type 0 188/58, type 1 180/58, type 2 620/231, type 3 128/95, type 4 295/147
excluded: dup-underflow-kind (revm): 18 cases
...
not run by revm: 31 cases (revm takes the sender as given and cannot judge a transaction signature)
...
2000 cases in ... s (... cases/s evaluating, ... s in total); open crashers: 0, blocked: 0, oracle failures: 0
fuzz-diff: PASS
```

The table counts each target's cases by how the guest's EVM ended them, and how many every
oracle agreed with outright. A case is a function of its seed, target and index alone, so the same command
gives the same counts on any machine and thread count. The lines after the table list the
exclusions used, the cases an oracle could not run, and any open crasher.

Replaying a kept crasher through every executor and the spec:

```bash
cargo run --release -p fuzz-diff -- --replay fuzz-diff/tests/crashers/0002-jump-with-only-its-own-gas.json \
  --spec --geth-evm ./geth-alltools-linux-amd64-1.17.8-a5790770/evm --spec-python <execution-specs>/.venv/bin/python
```

```text
replay fuzz-diff/tests/crashers/0002-jump-with-only-its-own-gas.json: agrees
  ours: halt(InvalidJumpDest) gas 25191 output 0x
  levm: Agrees
  revm: Agrees
  geth: Agrees
  spec: ours and every oracle
```

With a Python that cannot run the spec's t8n, the last line reads `spec: unavailable`. The run exits 0 on `PASS` and 1 on `FAIL`; bad arguments, or a geth `evm`
that is missing or of another release, exit 2.

## Tests

```bash
cargo test --release -p fuzz-diff
```

The unit tests pin the generators' shapes, signing and encoding, each oracle adapter's
translation of halts, each exclusion against the real oracle, the comparison rules, the
minimizer's determinism, and the JSON round trips. `tests/crashers.rs` replays the kept
crashers. None of them needs geth or the spec's Python; the quick run below needs the spec
(`FUZZ_DIFF_SPEC_PYTHON`).

The generator must keep up with LEVM.
`the_generator_covers_every_instruction_and_transaction_type_levm_runs` (`oracle/levm.rs`) takes
LEVM's forks from the node's own schedule (`ChainConfig::next_fork`, through the latest), each
fork's instructions from the table LEVM dispatches on (`ethrex_levm::opcodes::is_instruction`),
and the transaction types from LEVM's `TxType`. On every fork the fuzzer runs, each instruction
must be executed, as LEVM's opcode tracer (`Evm::trace_block_opcodes`) sees it, in a generated
transaction the node accepts, and each type the fuzzer runs must be accepted. Code that is never
reached, and rejected transactions, count for nothing. On every fork LEVM has, the latest
included, what the table enables beyond that must be exactly `levm::NOT_FUZZED`: today the six
EIP-8141 frame instructions of Hegota, past where the guest's EVM and the pinned spec stop. The
frame transaction type is turned away by `fuzzed_tx_type` with the same reason. The adapter maps
LEVM's `Fork`, `TxType`, halts and errors with `match`es that have no wildcard arm. A new
instruction, transaction type, fork or error variant in LEVM therefore fails this crate's tests
or build until the fuzzer covers it or says why not.

### The quick and long runs

`tests/difffuzz_levm.rs` runs the fuzzer inside `cargo test`, on the guest's EVM, LEVM and revm,
plus geth's `evm` when `FUZZ_DIFF_GETH_EVM` names it, with the spec adjudicating as in the
binary's runs: an exclusion that no other executor vouches for stands only if the spec confirms
it on that case. The spec is required (`FUZZ_DIFF_SPEC_PYTHON`, see Setup); CI installs it with
`.github/scripts/setup-fuzz-diff-spec.sh`. Any open case fails the test. So does a blocked case,
an unknown LEVM `Unsupported` reason, LEVM being judged on under 95% of cases, or a case that
outruns its time bound (600 s, the spec's t8n 300 s of it), which also stops the run: a stuck
case cannot hold a run past its deadline. The failure prints each open case's id, what each
failed executor said, and for the first three where LEVM's gas differs, the first instruction
LEVM's trace and the spec's charge differently (`diagnose.rs`).
`fuzz-diff --target all --fork all --seed S --iterations <id + 1>` replays and minimizes a case.

```bash
# Quick: seed 1, 30,000 cases; the PR checks run it (`difffuzz-levm` in pr-main_l1.yaml).
cargo test --release -p fuzz-diff --test difffuzz_levm difffuzz_levm_quick
# Long: until DIFFFUZZ_SECS (default 600) runs out; the nightly job runs it for an hour.
DIFFFUZZ_SECS=3600 DIFFFUZZ_SEED=7 cargo test --release -p fuzz-diff --test difffuzz_levm \
  difffuzz_levm_long -- --ignored --nocapture
```

`DIFFFUZZ_THREADS` sets the thread count (default: every core).

### Planted bugs

`planted/*.patch` each plant one small bug, and open with an `Expect:` line, the text the quick
run must print when it catches that bug, so it is caught for its own reason and not any:

| Patch | The bug | What the quick run must report |
|---|---|---|
| `levm-mulmod-gas-off-by-one.patch` | LEVM charges MULMOD 9 gas, not 8 | `first gas divergence: MULMOD (0x09)` |
| `levm-called-delegate-code.patch` | a call that is first to load an EIP-7702 delegate's code runs nothing | `levm PUSH0 at pc 43 depth 1, spec PUSH32 at pc 0 depth 2` |
| `levm-import-block-gas.patch` | sequential import reports one more block gas | `build and import differ on block_gas` |
| `levm-import-receipt-success.patch` | sequential import's receipt says a halted transaction succeeded | `the receipt's success bit` |
| `levm-import-no-bal.patch` | sequential import drops its block access list | `produced no block access list` |
| `levm-bal-encoding-order.patch` | the list's RLP puts accounts in descending order | `block access list as received` |
| `guest-dup-underflow-before-gas.patch` | the guest's EVM checks DUP's stack before its charge | `status halt(StackUnderflow)/halt(OutOfGas)` |

The last is caught only through the spec: LEVM and revm each disagree with the guest's EVM under
an exclusion of their own, and nothing else on the case reports a halt kind.

- The PR checks run `git apply --check` on every patch and require its `Expect:` line, so a patch
  that stops applying fails the PR that moved the code. That PR regenerates the patch (apply it
  by hand where it still fits, then `git diff` under the same header).
- The nightly workflow (`daily_difffuzz_levm.yaml`, `planted`) runs `planted/check.sh`: for each
  patch it applies it, requires the quick run to build, fail and print the `Expect:` line,
  reverts it, and last requires the quick run to pass. A patch that still applies but no longer
  plants its bug (a handler that stopped using the constant it edits) fails there.

```bash
FUZZ_DIFF_SPEC_PYTHON=<execution-specs>/.venv/bin/python \
  crates/guest-program-v2/fuzz-diff/planted/check.sh   # every patch; or name some
```

## References

- [ethereum/execution-specs](https://github.com/ethereum/execution-specs) at `tests-zkevm@v21.0.7`:
  `src/ethereum/forks/amsterdam/` (the rules every executor is judged by) and
  `packages/testing` (`execution_testing`, the t8n the adjudicator runs).
- [lambdaclass/ethrex](https://github.com/lambdaclass/ethrex): LEVM, from this tree.
- [bluealloy/revm](https://github.com/bluealloy/revm) `43.0.1`.
- [ethereum/go-ethereum](https://github.com/ethereum/go-ethereum) `v1.17.8`: `evm t8n`.
- EIP-3155 (the trace summary line the adjudicator reads), EIP-7928 (block access lists).
