# fuzz-diff

The differential fuzzer. It generates transactions with pre-states around them, runs each on the
guest's EVM and on three independent EVMs, and reports every case where an oracle disagrees with
the guest. When the oracles disagree among themselves, the execution specs' own t8n decides.

It is a host-only crate: nothing in `bin/zisk` depends on it, and its oracle crates are declared
for non-zkVM targets only, so no guest build can link them.

## Overview

A case is a pre-state, a block environment and one signed transaction (`case.rs`). Each case runs
on:

| Executor | What runs | How |
|---|---|---|
| `ours` | the guest's EVM: `evm::execution::process_transaction` | in process (`oracle/ours.rs`) |
| `levm` | ethrex's LEVM at tag v29.0.0 | in process (`oracle/levm.rs`) |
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

Every target also varies the transaction: all five types, chain ids, signatures broken on
purpose, access lists, blobs, authorizations, and gas limits around the intrinsic cost, the
calldata floor and the charges the code meets.

## How disagreement is judged

`run::evaluate` gives each oracle one verdict per case:

- **Agrees**: every field it reports equals the guest's.
- **Excluded**: it differs only on shapes an exclusion of that oracle covers.
- **Disagrees**: any other difference.
- **Unsupported**: it cannot run the case (revm takes the sender as given, so it does not run a
  case whose signature is broken on purpose).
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
| `zero-price-coinbase-bal` | levm | leaves the coinbase out of the block access list of a transaction priced at zero |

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
not run by revm: 31 cases (a broken transaction signature on purpose)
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
crashers. None of them needs geth or the spec's Python.

## References

- [ethereum/execution-specs](https://github.com/ethereum/execution-specs) at `tests-zkevm@v21.0.7`:
  `src/ethereum/forks/amsterdam/` (the rules every executor is judged by) and
  `packages/testing` (`execution_testing`, the t8n the adjudicator runs).
- [lambdaclass/ethrex](https://github.com/lambdaclass/ethrex) `v29.0.0`: LEVM.
- [bluealloy/revm](https://github.com/bluealloy/revm) `43.0.1`.
- [ethereum/go-ethereum](https://github.com/ethereum/go-ethereum) `v1.17.8`: `evm t8n`.
- EIP-3155 (the trace summary line the adjudicator reads), EIP-7928 (block access lists).
