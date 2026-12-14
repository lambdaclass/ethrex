# ethrex-evm

`ethrex-evm` is ethrex's counterpart of geth's `evm` tool. It runs transactions through LEVM,
the EVM the node uses, and has two subcommands:

- `t8n`: a geth-compatible state transition tool, used by execution-spec-tests to fill fixtures
  with ethrex (`ethrex-evm t8n --help`).
- `statetest`: a geth-compatible state-test runner with EIP-3155 tracing, used by differential
  fuzzers such as [goevmlab](https://github.com/holiman/goevmlab).

Build it from `tooling/`:

```sh
cargo build --release -p ethrex-evm   # target/release/ethrex-evm
```

## `statetest`

```text
ethrex-evm statetest [--trace] [--trace.format=json] [--trace.nomemory=<bool>]
                     [--trace.nostack=<bool>] [--trace.noreturndata=<bool>] [--json]
                     [--statetest.fork <fork>] [--statetest.index <n>] [<path>]
```

`<path>` is a state-test fixture, or a directory searched for `.json` fixtures. Without it,
`statetest` reads fixture paths from stdin, one per line, runs each as it arrives and prints its
results before reading the next (batch mode); an empty line or the end of input stops it.

Each `(fork, post index)` case of a fixture is loaded by `ef_tests-statev2`, the runner behind
ethrex's state-test suite, and its transaction runs through LEVM's transaction entry points
(`VM::new` and `execute`), which block execution also calls for each transaction. The blob
schedule comes from the fork's chain config, as in block execution (Amsterdam inherits BPO2's).
It is a state test, not a block, as in geth: BLOCKHASH follows the state-test convention, and
there are no system calls, withdrawals or block-level gas accounting. A transaction that fails
validation is not executed and leaves the pre-state, as in geth. Without a `secretKey`, the
transaction runs unsigned from `sender`, built from the `transaction` fields as geth builds its
message; `txbytes`, when present, are only decoded to recover and check the sender. A missing
`currentBaseFee` is 0x0a, geth's default. Only forks from the Merge on run; a fixture with no
case for such a fork is an error, and so is one that lists a fork under two names (`Paris` and
`Merge`). `--statetest.index` counts across the test's whole post list, as geth's does, so it
names the same case in both only in single-fork fixtures (goevmlab-check splits them so).
Symlinked directories are not descended into, as with geth's `filepath.Walk`.

Output, as geth prints it:

- stderr, per case: with `--trace` (or the older `--json`), one EIP-3155 JSON line per opcode and
  a `{"output":…,"gasUsed":…,"error":…}` line for the transaction; then always
  `{"stateRoot": "0x…"}`.
- stdout: a JSON array of results, one per case:
  `{"name":…,"pass":…,"stateRoot":…,"fork":…,"error":…}`, with geth's error messages for a
  root or logs mismatch and for expected or unexpected exceptions. In batch mode, one array per
  fixture.
- exit status 0 whether cases pass or fail; 1 when a fixture cannot be read or run.

The flags take the values geth's do: memory and return data are left out of the trace unless
`--trace.nomemory=false` or `--trace.noreturndata=false`. `--trace.format` accepts only `json`.
Results name each case's fork as its fixture does (`Paris` or `Merge` for the Merge), and
`--statetest.fork` selects by that name; for the Merge either name works (geth takes only the
fixture's).

### Differences from geth's output

goevmlab compares `depth`, `pc`, `gas`, `op` and the top six stack items of each step, and the
state root. These match geth's. The differences below are in fields goevmlab ignores; they are
deliberate or harmless:

| Field | geth | ethrex |
|---|---|---|
| `returnData` | left out when disabled | always present, `0x` when disabled (EIP-3155 requires it) |
| `memory` (with `--trace.nomemory=false`) | one hex string | an array of 32-byte words (EIP-3155) |
| `opName` of `0x44` | `DIFFICULTY` | `PREVRANDAO` |
| `error` | geth's messages, and a faulting step printed twice (goevmlab merges them) | LEVM's messages, printed once |
| `gasCost` of a faulting step | the cost the opcode would have charged | the gas actually taken, often 0 |
| `gasCost` on Amsterdam when state gas spills into regular gas | the regular cost only | all gas taken from `gas` |
| end line `gasUsed` | gas used by the call frame | gas used by the transaction (EIP-3155) |
| end lines | one per call frame | one per transaction |
| `--run`, `--dump`, `--bench`, `--human` | supported | not supported |

## Running goevmlab against ethrex

goevmlab drives each client through an adapter in its `evms/` package. Until an `ethrex` adapter
is upstream, drive `ethrex-evm` with goevmlab's geth adapters, whose command line and output it
follows: pass its path to `--geth` (one process per test) or `--gethbatch` (batch mode).

```sh
git clone https://github.com/holiman/goevmlab && cd goevmlab
go build -o . ./cmd/generic-fuzzer ./cmd/runtest

# Fuzz geth against ethrex. --fork takes Merge or later.
./generic-fuzzer --geth /path/to/geth/evm --gethbatch /path/to/ethrex-evm \
  --fork Osaka --parallel 4 --outdir /tmp/fuzz

# Compare clients on existing tests.
./runtest --geth /path/to/geth/evm --geth /path/to/ethrex-evm '/path/to/tests/*.json'
```

With an `ethrex` adapter in goevmlab, the flags are `--ethrex` and `--ethrexbatch`.

On a consensus difference the fuzzer stops, keeps the test in `--outdir`, and prints each client's
normalised trace file and a `tracediff` command to inspect them. To look at one test by hand:

```sh
ethrex-evm statetest --trace /tmp/fuzz/<test>.json
evm statetest --trace --trace.format=json /tmp/fuzz/<test>.json
```

geth's `evm` comes from a go-ethereum release (the alltools archive) or
`go install github.com/ethereum/go-ethereum/cmd/evm@<version>`.

## Trace compatibility check (CI)

`goevmlab-check/` keeps ethrex usable by goevmlab as ethrex changes. `goevmlab-check/run.sh` runs
the state tests pinned in `goevmlab-check/state-tests.txt` through geth's `evm statetest` and
`ethrex-evm statetest`, each test split into one file per `(fork, index)`, and compares them with
goevmlab's own geth adapters (single and batch) and `CompareFiles`: the normalised traces must be
equal line by line and the state roots must agree, traced and untraced (the untraced batch roots
come from a batch process of their own). Each client gets a minute per test, so one that never
prints a state root fails the check instead of stalling it. It fails on any difference, so a
change to LEVM's execution or tracing that goevmlab can no longer consume fails the
`goevmlab trace compatibility` job of the L1 workflow.

The pinned fixtures are one per test directory of the Merge, Shanghai, Cancun, Prague, Osaka and
Amsterdam trees of the release (see the header of `state-tests.txt`). `goevmlab-check/cases/`
holds hand-written tests for bugs found outside the fixtures, such as `BLOBBASEFEE` under
Amsterdam's blob schedule and a transaction given by its sender alone; they run too.

```sh
tooling/ethrex-evm/goevmlab-check/run.sh
```

It needs Go and downloads what it lacks: geth's `evm` at the release fuzz-diff pins (`1.17.8`,
checked against its sha256) and the pinned fixtures from the execution-specs release in
`tooling/ef_tests/.fixtures_url` (its archive checked against the SHA-256 in `run.sh`, which
refuses to run when `.fixtures_url` names another release). `GETH_EVM`, `ETHREX_EVM` and `FIXTURES_DIR` point it at local
copies instead; `PER_FILE` sets how many subtests of each fixture run (default 2). goevmlab itself
is pinned to a commit in `goevmlab-check/go.mod`.

**Fork coverage rule.** The pinned tests cover every fork ethrex runs: Merge, Shanghai, Cancun,
Prague, Osaka and Amsterdam. When a new fork lands, or `.fixtures_url` moves to a release with a
new `for_<fork>` tree, add the first fixture of each of its directories to `state-tests.txt` (the
header of that file has the command), update the fixtures URL and SHA-256 in `run.sh`, and move
the geth pin to a release that runs the fork.
