# conformance

The host conformance runner. It runs the guest library natively over a directory of fixture
inputs and judges each output against the fixture's expected bytes, so the guest can be checked
against the execution specs' fixtures without building or emulating the ZisK ELF. It also runs
EEST state tests, blockchain tests and engine payloads through the same code paths the ZisK test
guests use, and writes the vectors those guests read.

It is a host-only binary: nothing in `bin/zisk` depends on it, so none of it reaches the ELF.

## Overview

| Subcommand | What it does | Module |
|---|---|---|
| (default) | each `<name>.bin` through `stateless::run`, compared with `<name>.out` | `main.rs`, `compare.rs` |
| `witness-reads` | reads listed accounts and slots from each input's witness | `witness_reads.rs` |
| `statetest` | state tests through `evm::test_vector::run` | `statetest.rs` |
| `blocktest` | blockchain tests on a full in-memory state | `blocktest.rs`, `chain.rs` |
| `payloadtest` | the BPO2 header rebuilt from each engine payload | `payloadtest.rs` |
| `emit-vectors` | vectors for the `evm-test`, `payload-test` and `heap-test` ZisK guests | `emit_vectors.rs`, `bpo2_stateless.rs`, `heap_test.rs` |

Every subcommand that reads inputs takes them the same way:

- `--inputs <dir>`: a directory, used as given.
- `--set <name>`: the directory `<name>` inside `$CONFORMANCE_SETS_DIR`. A name with a slash is a
  path, used as given. A bare name without `CONFORMANCE_SETS_DIR` set is an error.

Every runner prints one line per input, in name order, then a `summary` line. It exits 0 when
the run passes, 1 when it fails, and 2 on bad arguments or an unreadable input directory.

## Getting the inputs

### Stateless inputs (the default mode)

The fixtures are the execution specs' `tests-zkevm@v21.0.7` release. Its `fixtures_zkevm.tar.gz`
asset holds EEST blockchain tests whose blocks carry the guest's input and expected output as
hex: `statelessInputBytes` and `statelessOutputBytes`. In `blockchain_tests_engine/` they sit in
each test's `engineNewPayloads[i]`, and in `blockchain_tests/` in each test's `blocks[i]`.

1. Download and extract the release asset:

   ```bash
   curl -LO https://github.com/ethereum/execution-specs/releases/download/tests-zkevm%40v21.0.7/fixtures_zkevm.tar.gz
   mkdir fixtures-zkevm && tar -xzf fixtures_zkevm.tar.gz -C fixtures-zkevm
   ```

2. Write each block's bytes, unchanged, as `<name>.bin` and `<name>.out`. This script (Python 3,
   standard library only) does it for a fixture directory:

   ```python
   # extract.py <fixture-dir> <out-dir>
   import hashlib, json, pathlib, re, sys

   root, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
   out.mkdir(parents=True, exist_ok=True)
   for path in sorted(root.rglob("*.json")):
       for test, body in json.loads(path.read_text()).items():
           for key in ("engineNewPayloads", "blocks"):
               for index, block in enumerate(body.get(key, [])):
                   if "statelessInputBytes" not in block:
                       continue
                   identity = f"{path.relative_to(root)}::{test}::{key}::{index}"
                   digest = hashlib.sha256(identity.encode()).hexdigest()[:12]
                   name = re.sub(r"[^A-Za-z0-9_.-]+", "_", f"{test}__{key}{index}")[:160]
                   for field, suffix in (("statelessInputBytes", "bin"), ("statelessOutputBytes", "out")):
                       data = bytes.fromhex(block[field].removeprefix("0x"))
                       (out / f"{name}_{digest}.{suffix}").write_bytes(data)
   ```

   ```bash
   python3 extract.py fixtures-zkevm/fixtures/blockchain_tests_engine inputs/engine
   ```

   The digest keeps two inputs from sharing a name when their test names are long. The bytes
   must stay as the fixture gives them: the output is compared byte for byte.

3. Point the runner at the directory, either directly or as a named set:

   ```bash
   cargo run --release -p conformance -- --inputs inputs/engine --compare full
   CONFORMANCE_SETS_DIR=$PWD/inputs cargo run --release -p conformance -- --set engine
   ```

Any other source of stateless inputs works the same way, as long as each `<name>.bin` is a
schema-prefixed input and `<name>.out` its 43-byte expected output. Fixtures from another
release carry that release's outputs; check them with `--compare none`.

### The other subcommands

Only the default mode runs on downloaded fixtures. `statetest`, `blocktest`, `payloadtest`,
`witness-reads`, `--diff` and `emit-vectors bpo2-stateless` read layouts that their Rust readers
define, and no converter that writes them ships here. The layouts below are the
specifications for anyone writing one. The tests they would come from are in the execution specs'
EEST release `tests@v21.0.0` (asset `fixtures.tar.gz`): `state_tests/`, `blockchain_tests/` and
`blockchain_tests_engine/`.

| Input | Layout | Source |
|---|---|---|
| `statetest` `.bin` and `.out` | `evm::test_vector`, kind 1 (`encode_state_test` writes it) | `state_tests/for_amsterdam`, `for_osaka` |
| `blocktest` `.bin` and `.out` | kind 3, `parse_test` and `parse_end` in `blocktest.rs` | `blockchain_tests/for_osaka`, `for_bpo2toamsterdamattime15k`, `for_bpo2tobpo3attime15k` |
| `payloadtest` `.bin` and `.out` | `read_payload` in `payloadtest.rs` | the engine payloads of the same networks |
| `witness-reads` `.reads` | the module docs of `witness_reads.rs` | single-block fixtures of `fixtures_zkevm.tar.gz` |
| `--diff` `.diff` files | `diff_text` in `compare.rs` | the spec's `BlockDiff` of each input |
| `emit-vectors bpo2-stateless` set | the module docs of `bpo2_stateless.rs`: `manifest.tsv`, `tests/` (`read_test`) and the gas-limit mutants in `mutants/` | a `payloadtest` set, with each test's chain id, genesis header and pre-state |

## Subcommands and flags

### Default: stateless inputs

```text
conformance --inputs <dir> | --set <name> [--compare full|identity|none] [--filter S]
            [--stages <file.tsv>] [--min-tests N] [--expect-false K] [--diff [<dir>]]
```

| Flag | Meaning |
|---|---|
| `--compare full` | all 43 output bytes must equal the `.out` (default) |
| `--compare identity` | every byte but the validity byte (byte 32): root, chain id and schema id |
| `--compare none` | only that the guest returned 43 bytes without a panic |
| `--filter S` | only the inputs whose name contains `S` |
| `--stages <file>` | writes `<name>\t<stage>` per input: the `stateless::Stage` a false input failed at, or the last one a true input passed; `panic` or `unreadable` when the guest gave no result |
| `--min-tests N` | fails when fewer than N inputs ran |
| `--expect-false K` | fails unless exactly K inputs expect validity false (`.out` byte 32 is 0) |
| `--diff [<dir>]` | also compares the guest's block diff with `<dir>/<name>.diff` (default: the input directory); `--min-tests` then counts only the inputs with a `.diff` |

Output: `PASS <name>` or `FAIL <name> <reason>` per input, then `summary passed=<n> failed=<m>
total=<t>`, and with `--diff`, `diffs compared=<c>`. An expected output of another size than 43
bytes is compared whole.

### `witness-reads`

```text
conformance witness-reads --expected <dir>
```

For each `<name>.bin` with a `<name>.reads`, reads every listed account and slot from the input's
witness through the guest's witness index, decoder and reads. One read per line, lowercase hex:
`account <address> absent`, `account <address> <nonce> <balance> <code hash>`, or `slot <address>
<slot> <value>`. Output: `PASS` or `FAIL` per input and `summary passed= failed= total= reads=`.
It passes when no input fails and at least one ran.

### `statetest`

```text
conformance statetest --set <name> | --inputs <dir> [--expect-all-blocked | --require-unblocked]
                      [--min-tests N] [--outputs <dir>]
```

An executed test passes when its output equals the `.out` byte for byte: status, post-state
root, logs hash and whether the transaction was rejected. A test that reaches what the runner
cannot run is `BLOCKED`, and still has its pre-state root checked when the `.out` expects a
rejection. `--require-unblocked` fails on any blocked test, `--expect-all-blocked` on any test
that is not blocked. `--outputs <dir>` writes each test's output to `<dir>/<name>.out`, to compare
with the `evm-test` ZisK guest's. Output: `PASS`, `FAIL` or `BLOCKED <name> <feature>` per test,
then `summary passed= failed= blocked= total=`.

### `blocktest`

```text
conformance blocktest --set <name> | --inputs <dir> [--require-unblocked] [--min-tests N]
                      [--min-blocks B]
```

Runs each test's blocks on a full in-memory state, each through the guest's payload path,
header validation and execution, with no witness. Osaka tests run every block under the
test-only Osaka instantiation. BPO2 transition tests run the blocks before the transition
under BPO2's rules. A block passes when the chain accepts it exactly when the fixture expects
it valid, and a rejected block leaves the chain at its parent. When the `.out` asks for it, the
chain's end must then be the fixture's: the head's hash its `lastblockhash`, the state its
`postState`. Output: as `statetest`, with `blocks=` in the summary; `--min-blocks` fails when
fewer blocks ran.

### `payloadtest`

```text
conformance payloadtest --set <name> | --inputs <dir> [--min-tests N]
                        [--expect-match M --expect-mismatch K]
```

Encodes each payload as a 0x1401 input with an empty witness, runs `stateless::check_payload`
(the guest's decoder and BPO2 header rebuild, the `payload-test` guest's code), and passes it
when the rebuilt header hashes to `block_hash` exactly when the `.out` byte says the spec's
rebuild does. `--expect-match M --expect-mismatch K` fails unless exactly M `.out` bytes are 1
and K are 0. Output: `PASS` or `FAIL` per payload, then `summary passed= failed= total=` and
`verdicts match= mismatch=`, the counts of `.out` bytes 1 and 0.

### `emit-vectors`

```text
conformance emit-vectors opcodes | deep-call --out <dir>
conformance emit-vectors bpo2-payloads [--set <name>] [--random N --seed S] --out <dir>
conformance emit-vectors bpo2-stateless --set <name> --out <dir>
conformance emit-vectors heap-test --out <dir>
```

Each writes `<name>.bin`, `<name>.out` and a `manifest.tsv` into `--out`, replacing the files of
those kinds already there, and prints `wrote <n> vectors`.

| Kind | Vectors |
|---|---|
| `opcodes` | bare frames for the `evm-test` guest: `check` vectors whose ZisK output must equal the host's, and `measure`/`baseline` pairs that differ only in one opcode, for per-opcode costs |
| `deep-call` | state tests that nest frames as deep as their gas allows |
| `bpo2-payloads` | the `payload-test` guest's inputs: the set's payloads and N random Electra/Fulu requests from seed S |
| `bpo2-stateless` | 0x1401 stateless inputs built with eth-act's schema crate, plus derived negatives with their expected stages in `expected-stages.tsv` |
| `heap-test` | the `heap-test` guest's four cases |

## How results are judged

- **The fixture is the oracle.** Every expected output was computed by the execution specs. The
  runner never computes an expectation itself, except `emit-vectors`, which writes the host's
  output for the ZisK guest to match.
- **Counts guard the run.** `--min-tests`, `--min-blocks`, `--expect-false`, `--expect-match` and
  `--expect-mismatch` fail a run that read fewer inputs, or another mix of expected verdicts, than
  the caller knows the set holds. An empty or truncated directory cannot pass by accident.
- **A panic is a failure.** The default mode catches a panic and reports it as `FAIL <name> the
  guest panicked`, since the guest must turn every failure into a value.

## Example

With the engine set of `tests-zkevm@v21.0.7` extracted as above (33,864 inputs, about 536 MB):

```bash
cargo run --release -p conformance -- --inputs inputs/engine --compare full --stages stages.tsv
```

```text
...
PASS tests_tangerine_whistle_eip150_operation_gas_costs_test_eip150_selfdestruct.py_test_selfdestruct_to_system_contract_fork_Amsterdam-system_contract_0x000f3df6d73_d28339a4c79a
summary passed=33864 failed=0 total=33864
```

The run exits 0. `stages.tsv` names, per input, the stage it stopped at or the last stage it
passed.

## Tests

```bash
cargo test --release -p conformance
```

The unit tests cover argument parsing, each runner's count and exit rules on small generated
inputs, the comparison modes, and the vector builders.

## References

- [ethereum/execution-specs](https://github.com/ethereum/execution-specs) releases
  `tests-zkevm@v21.0.7` (`fixtures_zkevm.tar.gz`) and `tests@v21.0.0` (`fixtures.tar.gz`).
- `src/ethereum/forks/amsterdam/stateless_guest.py` at `tests-zkevm@v21.0.7`: the output the
  `.out` files hold.
- [eth-act/ere-guests](https://github.com/eth-act/ere-guests): the schema crate
  (`stateless-validator-common`) that `emit-vectors bpo2-stateless` encodes with.
- [crates/stateless](../crates/stateless/README.md) and [crates/evm](../crates/evm/README.md):
  the entry points the runners call.
