# Ethereum foundation tests

These are the official execution spec tests. There are two kinds: `state tests` and `blockchain tests`, you can execute them with:

The state and blockchain Makefile targets below use the base `tests@v21.0.2` fixtures pinned in `tooling/ef_tests/.fixtures_url`, with `tests-hegota-devnet@v1.0.0` from `tooling/ef_tests/.fixtures_url_hegota` overlaid only for Hegota. The engine Makefile uses the same pins. See [Hegota EF tests](../../../hegota-devnet-1.md#ef-tests) for the extracted subtrees and verified results.

### State tests

The state tests are individual transactions not related one to each other that test particular behavior of the EVM. Tests are usually run for multiple forks and the result of execution may vary between forks.
See [docs](https://specs.ethereum.foundation/docs/execution-specs/running_tests/test_formats/state_test/).

To run the test first:

```sh
cd tooling/ef_tests/state
```

then download the test vectors:

```sh
make download-evm-ef-tests
```

then run the tests:

```sh
make run-evm-ef-tests
```

### Transaction tests

A transaction test is one encoded transaction and what it is on its own, whatever the block and the state are: its hash, sender and intrinsic gas, or the exception that makes it invalid. `make download-evm-ef-tests` also extracts the transaction tests of Hegota's frame transactions (EIP-8141) into `tooling/ef_tests/state/vectors_transaction`. From `tooling/ef_tests/state`:

```sh
make test-transactions
```

An invalid transaction must fail to decode, or fail both `FrameTransaction::validate_static_constraints` and execution, for an exception the fixture lists.

### Blockchain tests


The blockchain tests test block validation and the consensus rules of the Ethereum blockchain. Tests are usually run for multiple forks.
See [docs](https://specs.ethereum.foundation/docs/execution-specs/running_tests/test_formats/blockchain_test/).

To run the tests first:

```sh
cd tooling/ef_tests/blockchain
```

then run the tests:

```sh
make test-levm
```

#### Flat state cache

A node keeps a flat state cache of accounts and storage slots across blocks (`FlatStateCache` in `crates/blockchain/flat_state_cache.rs`), sized to the host's memory. The tests run on an in-memory store, whose default budget is zero, so `make test-levm` runs every block without it. `EF_TESTS_FLAT_STATE_CACHE` gives each fixture's blockchain a cache:

| Value | Cache |
|---|---|
| unset or empty | none (default) |
| `tiny` | one storage slot and one account in each of the cache's 256 shards, so a second key landing in a shard evicts the first and nearly every block evicts |
| `SLOT_BYTES,ACCOUNT_BYTES` | that byte budget for each kind |

```sh
make test-flat-state-cache   # EF_TESTS_FLAT_STATE_CACHE=tiny, after test-levm
```

With a cache, the runner also checks after each fixture's blocks that the cache followed them (it is at a block the store has) and that every account and slot it holds equals the store's at that block. A value the runner cannot parse, or one too small to hold an entry, panics rather than running without the cache. `blocktest` reads the variable too.
#### Store modes

A node reads state through its in-memory layer cache and then the flat key-value tables, which a background generator builds from the trie. Until the generator has reached a key, reads of that key walk the trie. The blockchain tests can set up the store in four ways, chosen with `EF_TESTS_STORE_MODE`:

| Mode | Store before the first block | What it exercises |
|---|---|---|
| `flat` (default) | The node's generator has built the flat tables from the genesis state | Layer cache, then flat tables, as on a synced node |
| `flat-partial` | The generator stopped at the median genesis account | Flat account reads up to the frontier, trie walks past it; storage walks the trie until generation finishes, as on the node |
| `flat-commit` | As `flat`, and each block's layer is committed to disk once the next block is canonical | Layer cache over the flat rows that commits write |
| `trie` | No flat tables | Every read walks the trie |

```sh
EF_TESTS_STORE_MODE=flat-commit cargo test --profile release-fast --test all
make test-store-modes   # flat-partial and flat-commit, after test-levm
```

The store is set up with the node's own generator and commit path; the runner only stops the generator early (`flat-partial`) or lowers the commit threshold to one block (`flat-commit`). The runner panics if a mode does not leave the flat tables as the table says, and a unit test in `test_runner.rs` checks each mode's setup and that `flat` is the default.

### Standalone runners

`blocktest` and `enginetest` run fixtures from any directory and print one result per fixture, which is how EELS `consume direct` calls them. From `tooling/`:

```sh
cargo run --profile release-fast -p ef_tests-runners --bin blocktest -- <path>... [--workers N] [--run REGEX] [--json] [--bal-sequential] [--bal-withhold] [--no-precompile-cache] [--bal-report] [--store-mode MODE]
cargo run --profile release-fast -p ef_tests-runners --bin enginetest -- <path>... [same flags, without --store-mode]
```

`--store-mode` is `blocktest`'s only: `enginetest` builds its own store, without flat key-value tables.

- Each `<path>` is a fixture file or a directory searched recursively for `.json` files; all of them run in one process and print one set of results. `-p/--path <path>` still works and may repeat. Both runners exit 0 when every fixture ran and passed, 1 when every fixture ran and at least one failed, and 2 when they could not run all of their input: a path that does not exist, or a file or directory that cannot be read, whether named or found under a directory (reported on stderr before any fixture runs), or a fixture file that does not parse (reported on stderr and left out of the results; the other files still run and are reported).
- `blocktest` imports each `blockchain_test` block through the blockchain ef_tests harness, handing it the fixture's `blockAccessList` (or `rlp_decoded.blockAccessList` for a block expected to be invalid) when the keccak of its RLP, in the order given, equals `blockAccessListHash`. A list that does not match or does not parse is dropped, as full sync drops a peer's, and the block runs without it.
- `enginetest` sends each `blockchain_test_engine` payload and forkchoice update to ethrex's own `engine_newPayloadV<n>` and `engine_forkchoiceUpdatedV<n>` handlers, in process. After the last payload, the chain's head must be the fixture's `lastblockhash`.
- Each `blocktest` and `enginetest` result lists the blocks or payloads ethrex rejected in `rejections`, `[]` when none: `{"index":0,"hash":"0x…","error":"…"}`, where `index` is the position in `blocks` or `engineNewPayloads` and `error` is ethrex's error as given. A block that does not decode has the decoder's error and no hash; a payload rejected with a JSON-RPC error has `<code>: <message>` (plus `: <data>` when the error has data) and no hash. The runners never compare these errors with the fixture's expected exception: a fixture passes when what it expects to be rejected is rejected, whatever the reason, and a harness reading the results can check the reasons with EEST's mapping. `enginetest` does compare a JSON-RPC error's code with the payload's `errorCode`. `ETHREX_ENGINE_STRICT_EXCEPTIONS` applies to the cargo engine harness only.
- ethrex's `statetest` is `ef_tests-statev2 statetest` (see `tooling/ef_tests/state_v2`). `ethrex-evm statetest` runs the same cases with geth's `evm statetest` command line and output, for goevmlab; see `tooling/ethrex-evm/README.md`.
- `--version` prints one line naming the client and the tool, `ethrex-blocktest <version>`, `ethrex-enginetest <version>`, or `ethrex-statetest <version>` for `ef_tests-statev2 statetest --version`, where the version is the tooling workspace's; harnesses identify a runner by it.
- `blocktest --store-mode` sets up each fixture's store in one of the store modes above (default `flat`).
- `--bal-sequential` runs every block on the sequential executor, like the node's `--no-bal-parallel-exec`.
- `--no-precompile-cache` (or `ETHREX_NO_PRECOMPILE_CACHE`) runs every block without the per-block precompile result cache, like the node flag of the same name.
- `blocktest --bal-withhold` never delivers the fixture's access list, so every block runs without one and ethrex checks the list it builds against the header, as for a block received without its list.
- With `--bal-report`, `blocktest` and `enginetest` print the executor chosen for each block as one JSON line on stderr, for example `{"event":"balExecution","block":1,"hash":"0x…","path":"sequential","reason":"disabled"}`. `reason` is `bad-access-list` when the runner dropped the block's delivered list and `withheld` when `--bal-withhold` kept back the list the block has, whatever ran the block; a block without a list keeps its own reason under `--bal-withhold`. Otherwise it is empty for `parallel`, and for `sequential` the first condition that ruled parallel out: `no-access-list`, `pre-amsterdam`, `disabled` or `no-rayon`. A list over the EIP-7928 item cap shows as `no-access-list`, because the node drops it before the executor. Without the flag these lines are off. stdout carries only the results.
