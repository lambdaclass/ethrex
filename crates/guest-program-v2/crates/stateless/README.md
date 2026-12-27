# stateless

The guest's entry point: a schema-prefixed stateless input in, the 43-byte
`StatelessValidationResult` out. It runs the spec's stateless procedure
(`stateless_guest.py:run_stateless_guest`) on top of the other crates and turns every failure
into a value: the zero sentinel for an input that does not decode, validity false for any
later failure. No input reaches a panic in this crate; the only halts are the heap running out
and a failed hint check, both below it ([docs/memory-and-errors.md](../../docs/memory-and-errors.md)).

## Overview

`stateless` sits at the top of the crate graph. It depends on `ssz` (decoding, the request
root, the output), `trie` (the witness), `evm` (execution, the state overlay, the block access
list), `crypto` and `primitives`. `bin/zisk` calls it with `crypto::ZiskCrypto`; host callers
and the tests call it with `crypto::HostCrypto`.

| Module | What it does |
|---|---|
| `lib.rs` | `run`: schema id, decoding, root, `validate`, output |
| `schema.rs` | the `Schema` trait: what 0x1501 and 0x1401 select |
| `stage.rs` | `Stage`: the check an input stopped at |
| `header.rs` | the witness header chain |
| `block.rs` | the block the payload implies: roots, block hash, size |
| `header_validation.rs` | the payload's header against its parent |
| `execution.rs` | `apply_body` and the comparisons that end the block |
| `requests.rs` | EIP-7685 deposits and the requests hash |
| `receipts.rs` | receipt encoding and log blooms |
| `payload_check.rs` | the `payload-test` guest's check |

The public API:

- `run(input, crypto) -> [u8; 43]`; `run_with_stage`, which also returns the `Stage` the input
  stopped at; and `run_with_diff`, which also hands a closure the block diff.
- `AMSTERDAM_SCHEMA_ID` (`0x1501`) and `BPO2_SCHEMA_ID` (`0x1401`).
- `Schema`, `Presize`, `Stage`, and the modules above for host callers.
- `check_payload`: the root and block-hash verdict of a 0x1401 input, which the `payload-test`
  ZisK guest (`bin/zisk`, feature `payload-test`) and the host run on the same inputs.

The crate's one feature, `node-index-8`, gives the witness node table 8-byte slots (`trie`'s
feature of the same name).

Where it sits in the whole run: [docs/data-flow.md](../../docs/data-flow.md).

## How to use and test it

1. Depend on it, with the host crypto arm for native runs:

   ```toml
   [dependencies]
   stateless = { path = "crates/stateless" }
   crypto = { path = "crates/crypto", features = ["host"] }
   ```

2. Call it:

   ```rust
   let output: [u8; 43] = stateless::run(&input, &crypto::HostCrypto);
   ```

3. Run the crate's tests:

   ```bash
   cargo test --release -p stateless
   ```

### Example

The `valid-empty` line of `crates/ssz/tests/data/ssz-vectors.tsv` holds a 634-byte input and
the output the spec gives for it. Column 2 is the input and column 3 the expected output:

```rust
use crypto::HostCrypto;
use primitives::hex;

let vectors = std::fs::read_to_string("crates/ssz/tests/data/ssz-vectors.tsv")?;
let line = vectors.lines().find(|line| line.starts_with("valid-empty\t")).unwrap();
let columns: Vec<&str> = line.split('\t').collect();
let input = hex::decode(columns[1]).unwrap();

let (output, stage) = stateless::run_with_stage(&input, &HostCrypto);
assert_eq!(hex::encode(&output), columns[2]);
assert_eq!(stage, stateless::Stage::Headers);
```

Expected output:

```text
9e34f6965c2ff53880623f940bed3c502614f25cc60c2347e8ac83f33e8e8948  root
00                                                                validity: false
0100000000000000                                                  chain id 1
0115                                                              schema id 0x1501
```

The input decodes but has no witness headers, so it fails the header chain check
(`stateless.py:validate_headers`), and the guest still reports the root, chain id and schema id.
A body of the other schema's shape is the sentinel:

```rust
use ssz::{PayloadFork, encode::Input};

let body = Input::empty(PayloadFork::Gloas).body(); // an Amsterdam body
let input = [&[0x14, 0x01][..], &body].concat(); // under the BPO2 schema id
assert_eq!(stateless::run(&input, &HostCrypto), ssz::SENTINEL);
```

`tests/run.rs` (`outputs_match_the_spec`) checks the guest against every line of that vector
file.

## Design

### Key types

- **`Schema`** (`schema.rs`): a fork (`evm::fork::Fork`) plus what the stateless procedure needs
  of it: its `ID`, the request shape it decodes (`PAYLOAD`), how it presizes the witness tables
  (`presize`) and how its block executes (`execute`, one default method for both). `Amsterdam`
  is `0x1501` with `PayloadFork::Gloas`; `Bpo2` is `0x1401` with `PayloadFork::ElectraFulu`.
- **`Presize`** (`schema.rs`): entries for the read caches (accounts, storage keys) and the
  witness tables' bounds (`trie::WitnessBounds`).
- **`Stage`** (`stage.rs`): 21 stages in the spec's order, from `Decode` to `Bal`.
- **`HeaderChain`** (`header.rs`): the last witness header and the keccak of every raw header,
  oldest first.
- **`BlockOutput`** (`execution.rs`): what `apply_body` leaves for the final comparisons.

### Flow inside the crate

```mermaid
flowchart TD
    run["run / run_with_diff (lib.rs)"] -->|schema id| rs["run_schema::&lt;S, C&gt;"]
    rs -->|ssz::decode_stateless_input_as| v["validate (lib.rs)"]
    rs -->|ssz::new_payload_request_root| out["ValidationResult::encode"]
    v --> h["header::validate_headers"]
    v --> b["block: empty tx, requests hash, rebuilt header, versioned hashes, size"]
    v --> hv["header_validation::validate_header"]
    v --> w["Schema::presize, WitnessIndex, decode_state_trie"]
    v --> ex["Schema::execute"]
    ex --> ab["execution::apply_body"]
    ex --> psr["State::post_state_root"]
    ex --> co["execution::check_outputs"]
    co --> out
```

### Main algorithms

- **The fork is picked once.** `run_with_diff` matches the schema id and calls
  `run_schema::<Amsterdam, C>` or `run_schema::<Bpo2, C>`. Everything below is monomorphized
  per fork, so no hot path checks the fork. The header chain, the rebuilt header, header
  validation, the witness index and the state trie are Amsterdam's procedure for both schema
  ids; only the request shape, the presize and the execution rules differ.
- **Witness headers** (`header.rs`): each decodes as Amsterdam's 23-field header or, failing
  that, BPO5's 21-field one, every field at its type's width (`blocks.py:Header`).
  `validate_headers` hashes every header once and checks that each names the previous one as its
  parent.
- **The block the payload implies** (`block.rs`): the transactions and withdrawals roots stream
  over the SSZ views through `trie::index_root`, a withdrawal's RLP is built in a 49-byte stack
  buffer, and the requests hash runs `sha256_parts` over each list where it lies in the input.
  The header RLP is sized first and written once. The block's RLP size is computed without
  encoding the block.
- **Header validation** (`header_validation.rs`): the parent's unbounded integers are converted
  to 256 bits (a wider one makes the input false, a deliberate divergence listed below), and the
  base fee and excess blob gas formulas run exactly, in 512 bits where the spec's intermediates
  need them (`primitives::uint::Wide`).
- **The witness** (`validate` in `lib.rs`): the witness index is built only after the
  parent-hash check, since no input can fail while it is built, so inputs that fail earlier never
  pay for hashing the witness. The state trie's root is then decoded where the spec's first
  account read decodes it (`WitnessState::decode_state_trie`): a missing root node stops the input
  at `StateRootLookup`. Every other node is checked when a read, a write or a collapse reaches it,
  as execution-specs' `decode_witness_to_mpt` does ([`crates/trie/README.md`](../trie/README.md)).
- **Execution** (`execution.rs`): system calls at index 0, transactions at `i + 1`, withdrawals
  and requests at `n + 1`, then the block access list on Amsterdam. Withdrawals are incorporated
  one at a time, so the journal holds one withdrawal's changes. Each receipt is encoded into one
  reused buffer and hashed into its trie leaf at once. The three bloom bits of each log's address
  and of each topic are set in the receipt's bloom and in the block's as they are found
  (`receipts::logs_bloom_into`): a log sets the same bits in both, so the block's bloom is the
  union of the receipts'. Deposits are parsed from each transaction's logs as it runs; a
  malformed one is remembered and reported where the spec would find it, so a later transaction's
  failure keeps its own stage (`requests.rs`).
- **Final comparisons** (`execution::check_outputs`): gas used, state root, receipts root, bloom,
  blob gas used, requests hash, and on Amsterdam the access list's bytes.

### Why ZisK shaped it

- ZisK's allocator never frees (see [docs/memory-and-errors.md](../../docs/memory-and-errors.md)),
  and the payload's lists have no count limit. So nothing here keeps anything per transaction or
  per withdrawal before execution, and every buffer is allocated once at its final size, never
  grown. The heap spent before execution is a constant: about 4.7 KiB of node buffer and 25 KiB
  of stacks per root, under 1 KiB for the rebuilt header (`block.rs` module docs). The trade is
  two passes over every transaction. The versioned-hash check
  (`block::transactions_match_versioned_hashes`) runs `evm::transaction::decode_blob_hashes`,
  which shares one `#[inline(always)]` body with `decode_transaction`, so it makes every check of
  the full decode and refuses the same bytes, but keeps only the blob versioned hashes and builds
  no other field. Execution then decodes each transaction in full. On a legacy transfer the first
  pass takes about 210 ZisK steps against about 470 for the full decode.
- The block's bloom is built as the receipts' bits are found. ORing every receipt's 256-byte bloom
  into the block's, byte by byte, would cost every transaction the same whether it logged or not;
  this way a receipt without logs costs the block's bloom nothing.
- The witness tables and read caches are presized from a bound that duplicate witness entries
  cannot raise (13 node entries a trie path, one code each 2,000 gas), so a crafted witness
  cannot make the guest reserve memory before it pays any gas (`schema.rs`,
  `tests/witness_presize.rs`). Each witness table is reserved once at the smaller of its list's
  length and that bound, with no counting pass over the list (`trie::WitnessIndex::build_within`).
- A BPO2 payload names none of the state its block touches, so its state tables and read caches
  start at 2,048 accounts and 8,192 slots (`BPO2_ACCOUNTS`, `BPO2_SLOTS` in `schema.rs`), past
  what a mainnet block usually touches, whatever the payload claims: 4,096 and 16,384 table slots
  of 8 bytes, 32 KiB and 128 KiB a table. A table that fills grows by placing every entry again
  at each doubling, which the presize spares; a block that touches more still grows past it, and
  the answer never depends on it. `tests/witness_presize.rs` pins the constants.
- The deposit buffer is sized for the payload's deposits but never for more than the block's gas
  could log (`requests.rs`).
- The input is never copied: decoding hands out views, and the header chain, the roots and the
  requests hash read the input in place.

### Trade-offs

- A second pass over each transaction costs steps but keeps the heap flat for blocks of any
  transaction count. Keeping each decoded transaction from the versioned-hash check for
  execution would save that pass, but the payload's list has no count limit and the allocator
  never frees, so the first pass is made cheap instead of cached.
- Checks run in the spec's order even though any order gives the same output bytes, so the
  reported stage matches the exception the spec raises for the input.
- The witness index is built only after the parent-hash check: no input can fail there, so
  inputs that fail early never pay for hashing the witness.

## Invariants and soundness

- **No panic on any input.** The crate is `no_std`, and input-derived indexes and arithmetic go
  through `get` and checked operations; no lint enforces it, the tests do. Pinned by
  `tests/no_panic.rs` (byte flips and truncations past decoding, mutated witness entries),
  `tests/run.rs` (`no_panic_on_truncated_or_corrupted_inputs`) and `tests/bpo2.rs`.
- **Two failure classes.** Only a decode failure gives the sentinel (`run_schema` in `lib.rs`);
  every later failure is `successful_validation = false` with the real root, chain id and schema
  id (`tests/run.rs`, `decoded_input_gives_root_false_chain_id_and_schema_id` among them).
- **Spec outputs.** `tests/run.rs` (`outputs_match_the_spec`) runs the spec's vectors of
  `crates/ssz/tests/data/ssz-vectors.tsv`.
- **Spec order.** `tests/block.rs`, `headers.rs`, `pre_state.rs` and `bpo2.rs` break one check at
  a time and assert the stage.
- **Both transaction passes decide alike.** `tests/transactions.rs`
  (`transactions_decode_exactly_when_the_spec_decodes_them`) runs the spec's verdict vectors
  through `decode_transaction` and `decode_blob_hashes`, and
  `the_blob_hash_pass_decides_every_input_as_decode_transaction_does` (in `evm`'s
  `transaction.rs`) compares the two over generated transactions of every type, most of them
  edited.
- **The block's bloom.** `receipt_blooms_add_up_to_the_bloom_of_all_logs` (`receipts.rs`): each
  receipt's bloom is its logs' bloom, the block's ends as the bloom of all logs, and a receipt
  without logs leaves it unchanged.
- **Bounded heap.** `tests/memory_bound.rs` (constant heap before execution, whatever the counts
  and sizes) and `tests/witness_presize.rs`.
- **Hints.** This crate takes none. The ones the guest uses live in `crypto` and `bin/zisk`
  ([docs/hints.md](../../docs/hints.md)).
- **Deliberate differences from the spec.**
  - On chain id 11155111 (Sepolia) the deposit contract is Sepolia's,
    `0x7f02c3e3c98b133055b8b348b2ac625669ed295d`, where `requests.py` names the mainnet address
    for every chain (`requests::deposit_contract_address`).
  - A parent header integer wider than 256 bits makes the input false, where the spec's `Uint`
    is unbounded (`header_validation::Parent::of`). It needs a prover-chosen parent; no real chain
    has one.
  - Schema 0x1401, which the spec does not define, decodes eth-act's
    `StatelessInputElectraFulu` and runs the spec's BPO2 state transition over Amsterdam's
    witness procedure, with no fork-activation timestamp check: the consumer of the output checks
    that the committed timestamp is in BPO2's range.

## References

- Execution specs at `tests-zkevm@v21.0.7`: `stateless_guest.py`, `stateless.py`
  (`verify_stateless_new_payload`, `validate_headers`), `execution_engine/new_payload.py`,
  `execution_engine/validation_helpers.py`, `fork.py` (`execute_block`, `apply_body`,
  `validate_header`, `process_withdrawals`, `process_general_purpose_requests`), `requests.py`,
  `bloom.py`, `bpo2/fork.py:state_transition`, `witness_state.py`.
- eth-act's `StatelessInputElectraFulu` (`ere-guests`, `stateless-validator-common`): the 0x1401
  input schema.
- EIPs: 2935, 4788, 4844, 6110, 7002, 7251, 7685, 7928, 8282.
- Docs: [docs/data-flow.md](../../docs/data-flow.md),
  [docs/memory-and-errors.md](../../docs/memory-and-errors.md), [docs/README.md](../../docs/README.md),
  [crates/trie/README.md](../trie/README.md), [crates/evm/README.md](../evm/README.md).
