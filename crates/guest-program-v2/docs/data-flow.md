# Data flow: from `read_input` to `write_output`

One run of the guest takes one stateless input and writes one 43-byte result, or halts with no
output. This page follows an input through every step. It names the function and file of each
step, and says what makes the result false and what makes it the zero sentinel.

The same code runs on the host (the tests) and inside ZisK. Only two things differ: the `Crypto`
implementation (`crypto::HostCrypto` or `crypto::ZiskCrypto`) and the platform glue in
`bin/zisk`.

## Overview

The guest implements the execution specs' stateless guest at `tests-zkevm@v21.0.7`
(`src/ethereum/forks/amsterdam/stateless_guest.py:run_stateless_guest`). The input is a 2-byte
big-endian schema id followed by an SSZ `StatelessInput`: the `NewPayloadRequest`, the execution
witness (trie nodes, codes, ancestor headers) and the chain id.

There are three possible outputs and one halt:

| Outcome | Byte 32 | Other bytes | When |
|---|---|---|---|
| Valid | `01` | root, chain id, schema id | every check passes |
| Validity false | `00` | root, chain id, schema id | a check after decoding fails |
| Sentinel | `00` | all zero | the input does not decode |
| Halt | none | none | a panic: out of memory or a failed hint check |

The output layout is the request root (32 bytes), validity (1), chain id (u64 little-endian, 8)
and schema id (u16 little-endian, 2). A valid mainnet block under schema `0x1401` ends in
`01 | 01 00 00 00 00 00 00 00 | 01 14`. The halt is covered in
[memory-and-errors.md](memory-and-errors.md).

## How to run it

1. Run the end-to-end tests of the entry point on the host. They feed `stateless::run` the
   spec's own vectors and mutated inputs:

   ```bash
   cargo test --release -p stateless --test run
   ```

2. Run one input yourself. From any crate that depends on `stateless` and on `crypto` with its
   `host` feature:

   ```rust
   use crypto::HostCrypto;

   let (output, stage) = stateless::run_with_stage(&input, &HostCrypto);
   ```

   `stateless::run` returns only the 43 bytes. `run_with_stage` also returns the
   `stateless::Stage` the input stopped at: the stage a false input failed at, or the last stage
   for a true one.

3. Run the same input under ZisK's emulator. Build the ELF as
   [bin/zisk/README.md](../bin/zisk/README.md#build) shows, frame the input (a little-endian u64
   length, then the bytes, then zero padding to a multiple of 8), and run
   `ziskemu -e <elf> -i <framed input>`.

### Example

Take the `valid-empty` line of `crates/ssz/tests/data/ssz-vectors.tsv`. It is a 634-byte input
under schema `0x1501`, generated with the spec: chain id 1, a 30,000,000 gas limit, no
transactions and an empty witness. Its expected output, also generated with the spec, is in the
same line.

| Input | Output | Stage |
|---|---|---|
| `valid-empty` | root, `00`, chain id 1, `01 15` | `Headers` |
| `15` (1 byte) | 43 zero bytes | `Decode` |
| `15 01` (no body) | 43 zero bytes | `Decode` |
| `16 01 00 00` | 43 zero bytes | `Decode` |

The root of `valid-empty` is
`9e34f6965c2ff53880623f940bed3c502614f25cc60c2347e8ac83f33e8e8948`. The input decodes, so the
guest reports its root, chain id 1 and schema id `01 15`. It is false because its witness has no
headers, and `validate_headers` rejects an empty header list. The other three inputs are too
short, have no body, or carry an unknown schema id, so they give the sentinel.
`crates/stateless/tests/run.rs` (`outputs_match_the_spec`) holds the guest to the spec's bytes.

## The sequence

```mermaid
sequenceDiagram
    participant Z as bin/zisk main
    participant S as stateless
    participant D as ssz
    participant T as trie
    participant E as evm
    participant C as crypto
    Z->>Z: install_halting_panic_hook
    Z->>Z: read_input (zero copy)
    Z->>S: run(input, ZiskCrypto)
    S->>S: schema id selects Amsterdam or BPO2
    S->>D: decode_stateless_input_as(body, shape)
    D-->>S: views into the input, or DecodeError (sentinel)
    S->>D: new_payload_request_root
    D->>C: sha256_pair per node
    S->>S: header chain, block hash, versioned hashes, size, header rules, parent hash
    S->>T: WitnessIndex::build_within (keccak of every node and code)
    S->>T: WitnessState::decode_state_trie (root node only)
    S->>E: apply_body: system calls, transactions, withdrawals, requests
    E->>T: account and storage reads, each node checked when first reached
    E->>C: signatures, precompiles, keccak
    S->>E: block_access_list (Amsterdam)
    S->>E: post_state_root
    E->>T: post-state root from the block diff
    S->>S: check_outputs
    S->>D: ValidationResult::encode
    S-->>Z: 43 bytes
    Z->>Z: write_output
```

## Step by step

| Step | Function | File | Stage on failure |
|---|---|---|---|
| 1. Panic hook | `install_halting_panic_hook` | `main.rs` | none |
| 2. Read input | `read_input` | `main.rs` | none |
| 3. Schema id | `run_with_diff` | `lib.rs` | sentinel |
| 4. SSZ decode | `decode_stateless_input_as` | `ssz/decode.rs` | sentinel |
| 5. Request root | `new_payload_request_root` | `ssz/merkle.rs` | cannot fail |
| 6. Header chain | `validate_headers` | `header.rs` | `Headers` |
| 7. Empty transaction | `has_empty_transaction` | `block.rs` | `EmptyTransaction` |
| 8. Requests hash | `requests_hash` | `block.rs` | cannot fail |
| 9. Block hash | `rebuild_header_with`, keccak | `block.rs`, `lib.rs` | `BlockHash` |
| 10. Versioned hashes | `transactions_match_versioned_hashes` | `block.rs` | `VersionedHashes` |
| 11. Block size | `block_fits` | `block.rs` | `BlockSize` |
| 12. Header rules | `Parent::of`, `validate_header` | `header_validation.rs` | `HeaderValidation` |
| 13. Parent link | `HeaderChain::parent_hash` | `lib.rs` | `ParentHash` |
| 14. Witness index | `Schema::presize`, `WitnessIndex::build_within` | `schema.rs`, `trie/witness.rs` | cannot fail |
| 15. State trie root | `WitnessState::decode_state_trie` | `trie/state.rs` | `StateRootLookup`, `TrieDecode` |
| 16. Execution | `Schema::execute`, `apply_body` | `schema.rs`, `execution.rs` | `Execution`, `TrieDecode` |
| 17. Access list | `State::block_access_list` | `evm/state.rs` | `Execution` |
| 18. Post-state root | `State::post_state_root` | `evm/state.rs` | `PostStateRoot` |
| 19. Comparisons | `check_outputs` | `execution.rs` | `GasUsed` to `Bal` |
| 20. Encode | `ValidationResult::encode` | `ssz/output.rs` | none |
| 21. Write | `write_output` | `main.rs` | none |

`main.rs` is `bin/zisk/src/main.rs`. `ssz/`, `trie/` and `evm/` stand for `crates/<name>/src/`.
The other files are in `crates/stateless/src/`. The stages are the variants of
`stateless::Stage` (`crates/stateless/src/stage.rs`), listed in the spec's order.

### 1-2. Entry

`main` installs the panic hook before anything else, so any later panic halts the machine
instead of falling through (see [memory-and-errors.md](memory-and-errors.md)). `read_input` asks
ziskos for the input through the zkvm-standards IO call and gets a pointer and a length into the
read-only input region. The guest never copies the input: every later step reads it in place. A
null pointer becomes an empty slice, which gives the sentinel.

### 3-4. Schema id and decoding

`run_with_diff` splits off the first two bytes and reads them big-endian:

- `0x1501` runs `run_schema::<Amsterdam, C>`. It decodes the body as Amsterdam's request
  (`PayloadFork::Gloas`: `ExecutionPayloadV4` and five request lists).
- `0x1401` runs `run_schema::<Bpo2, C>`. It decodes the body as eth-act's Electra/Fulu request
  (`PayloadFork::ElectraFulu`: `ExecutionPayloadV3` and three request lists). This schema is an
  extension beyond the spec, which defines only Amsterdam's. The guest takes eth-act's
  Electra/Fulu layout and validates the block with the spec's BPO2 state transition
  (`src/ethereum/forks/bpo2/fork.py:state_transition`) over the same witness state.
- Anything else, or fewer than two bytes, is the sentinel.

The schema id picks one monomorphized instance of the whole pipeline, so no later step checks
the fork. The decoder accepts exactly the canonical encodings the spec accepts. It returns views
into the input, never copies. A body of the other schema's shape fails at the payload's fixed
part (528 bytes against 540), so it is the sentinel too. See
[crates/ssz/README.md](../crates/ssz/README.md).

### 5. The request root

The `hash_tree_root` of the `NewPayloadRequest` is computed right after decoding. It is reported
whatever happens next, and it cannot fail on a decoded input. Under `0x1501` the request is a
progressive container and its versioned hashes a `List[Bytes32, 4096]`, as at v21.0.7
(`stateless.py:compute_new_payload_request_root`). Under `0x1401` it is eth-act's container.

### 6-13. Checks before execution

`validate` (`crates/stateless/src/lib.rs`) runs the checks of the spec's
`verify_stateless_new_payload` in the spec's order:

- **Header chain** (`stateless.py:validate_headers`). Every witness header must decode, as
  Amsterdam's 23 fields or BPO5's 21, each field at its type's width. Each header must name the
  one before it as its parent, and the list must not be empty. Each raw header is hashed once,
  and the hashes serve BLOCKHASH later.
- **Empty transaction.** No payload transaction may be zero bytes.
- **Block hash** (`new_payload.py:is_valid_block_hash`). The guest rebuilds the header the
  payload implies: the transactions root, the withdrawals root, the payload's requests hash and,
  on Amsterdam, the hash of the payload's block access list. It compares that header's keccak
  with `block_hash`.
- **Versioned hashes** (`new_payload.py:is_valid_versioned_hashes`). Every transaction must
  decode, and the blob hashes of the blob transactions, in order, must equal the request's
  versioned hashes. This pass runs `evm::transaction::decode_blob_hashes`, which makes every
  check of the full decode but keeps only the blob hashes.
- **Block size.** The RLP of the block the payload implies must fit `MAX_RLP_BLOCK_SIZE`
  (`fork.py:execute_block`). `block_rlp_len` computes its length without encoding the block.
- **Header rules** (`fork.py:validate_header`). The parent's integer fields must fit 256 bits.
  This is a deliberate divergence: the spec's `Uint` fields are unbounded, and only a
  prover-chosen parent can carry a wider one. Then come `validate_header`'s rules: number,
  excess blob gas, gas used against gas limit, the gas limit's move and the base fee, timestamp,
  extra data length. A block built from a payload has no ommers and the right difficulty, nonce
  and ommers hash by construction.
- **Parent link.** The payload's `parent_hash` must equal the hash of the last witness header.

### 14-15. Witness to state

`Schema::presize` decides how large to make the witness tables and the read caches, from bounds
the witness cannot raise. On both schemas a trie path the block walks may add 13 node entries,
and the code table holds one code for each 2,000 gas:

- **Amsterdam:** the read caches are sized for the accounts and the storage keys the payload's
  block access list names (`block::access_list_counts`), each count capped at `gas_limit / 2000`
  and at 2^16. The node table is sized for 13 entries per item, the items being those counts
  together, capped at `gas_limit / 2000`.
- **BPO2:** the payload names no state, so the state's tables and the read caches are presized
  for 2,048 accounts and 8,192 slots whatever the payload claims (`BPO2_ACCOUNTS`,
  `BPO2_SLOTS`). A block that touches more grows its tables past them. The node table is sized
  for 13 entries per path the block's gas could read, `gas_limit × 5/4 / 2000` paths.

`WitnessIndex::build_within` hashes every witness node and code once and indexes it by its
keccak, as the spec's `witness_state.py:build_node_db` and `build_code_db` do. Each table is
reserved once, at the smaller of its list's length and the presize's bound. Duplicates and extra
entries are accepted. For a full branch (532 bytes) it also keeps the sponge state after each
whole 136-byte block, so the post-state root can rehash an edited branch from its first changed
block.

`WitnessState::with_capacity` wraps the index with the parent's state root, and
`decode_state_trie` decodes that root. Decoding follows the spec's decode points at v21.0.7
(`incremental_mpt.py:decode_witness_to_mpt`, `_resolve`, `_resolve_extension_child`): it checks
the root node alone. Each node below is checked when a read, a write or a collapse first reaches
it, at the depth of that reach. A malformed node no operation reaches has no effect, as in the
spec. A missing root node is `StateRootLookup`. A malformed node is `TrieDecode`, whether it is
the root or a node a read reaches later. After one, every later decode fails too. Each storage
trie is decoded the same way at the first read of an account with that storage root, during
execution. See [crates/trie/README.md](../crates/trie/README.md).

### 16-17. Execution

`Schema::execute` builds the block environment and the state overlay (`evm::state::State`) over
the witness state. It then calls `execution::apply_body`, which runs the block in the spec's
order:

1. The block access list's item limit is set: `gas_limit / 2000` on Amsterdam, none on BPO2.
2. At access index 0 come two system calls whose outcome does not fail the block. A witness read
   they cannot make still does. They are EIP-4788's beacon roots contract with
   `parent_beacon_block_root`, and EIP-2935's history contract with the parent hash.
3. Transaction `i`, at index `i + 1`, is decoded again, in full, and run by
   `evm::execution::process_transaction` (sender recovery, admission, execution, commit). Its
   logs' bloom bits are set in its receipt's bloom and in the block's. Its receipt is encoded
   into one reused buffer and hashed into its leaf of the receipts trie at once. Its deposit
   logs are collected.
4. At index `n + 1`, the withdrawals are credited one at a time. Then come the requests: the
   deposits found in the logs, then a checked system call per request contract (withdrawal and
   consolidation requests; on Amsterdam also EIP-8282's builder deposits and exits). A request
   contract with no code, or whose call fails, fails the block.
5. On Amsterdam, `State::block_access_list` encodes the block access list once and counts its
   items. More than `gas_limit / 2000` items fails the block.

A failed read maps to a stage by `fatal_stage` (`crates/stateless/src/execution.rs`). A storage
trie with a missing root, or a malformed node in any trie, is `TrieDecode`. A missing state root
is `StateRootLookup`. Every other failure is `Execution`: an invalid transaction, a node the
witness lacks on a read path, missing code, or the item limit. See
[crates/evm/README.md](../crates/evm/README.md).

### 18. Post-state root

`State::post_state_root` computes the root from the block diff over the pre-state tries (the
spec's `compute_state_root(extract_block_diff(...))`). A write never changes a decoded node: it
copies the nodes on its path and re-encodes the copies. A node no write, delete or collapse
passed through keeps its witness form, as the spec's `_encode_mutable_node_to_extended` does. A
write or a collapse that needs a node the witness does not hold, or reaches a malformed one,
fails as `PostStateRoot`. The `on_diff` argument of `run_with_diff` hands the diff to a caller
that wants it. `run` and `run_with_stage` pass a closure that does nothing.

### 19-21. Comparisons and output

`check_outputs` compares, in the spec's order: gas used, state root, receipts root, logs bloom,
blob gas used, the executed requests' hash against the payload's and, on Amsterdam, the block
access list's bytes against the payload's. The transactions and withdrawals roots are not
compared again. The rebuilt header's roots already come from the payload's own bytes, and the
spec rebuilds the same tries from the same bytes.

`ValidationResult::encode` writes the 43 bytes on the stack, and `write_output` publishes them
once. Nothing allocates after that, so an out-of-memory halt can never cut an output short.

## What gives the sentinel

Only a failure before or during decoding (`run_with_diff` and `run_schema` in
`crates/stateless/src/lib.rs`):

| Cause | Spec | Example |
|---|---|---|
| Input shorter than 2 bytes | `deserialize_stateless_input` | `15` |
| Unknown schema id | `deserialize_stateless_input` | `16 01`, `01 15` (byte-swapped) |
| Body not canonical SSZ for that schema | `SszContainer.decode_bytes` | a truncated body, a wrong first offset |
| More than 4,096 versioned hashes under `0x1501` | `List[Bytes32, 4096]` | 4,097 hashes |
| The other schema's body | fixed part 528 against 540 | an Amsterdam body under `0x1401` |

`SszContainer.decode_bytes` is in `ethereum/utils/ssz.py`. It enforces every list and byte-list
bound (a node at most 1 KiB, a code at most 64 KiB, a header at most 1 KiB, extra data at most
32 bytes, at most 256 headers), and it rejects any non-canonical offset. Bytes after the body are
not a decode error: the last variable-size field runs to the end of its container, so they
extend the last witness header. Such an input is false at `Headers`, unless that header then
passes 1 KiB (`crates/ssz/tests/decode.rs`, `trailing_bytes_extend_the_last_header`).

Nothing after decoding gives the sentinel. The spec turns an exception while computing the root
into the sentinel too, but that cannot happen on a decoded input, and the guest's root has no
failure path.

## What makes validity false

Every `Err(Stage)` of `validate`. The output then carries the real root, chain id and schema id
with validity `00`.

| Stage | Spec check |
|---|---|
| `Headers` | `validate_headers` |
| `EmptyTransaction` | `b"" in transactions` |
| `BlockHash` | `is_valid_block_hash` |
| `VersionedHashes` | `is_valid_versioned_hashes` |
| `BlockSize` | `MAX_RLP_BLOCK_SIZE` |
| `HeaderValidation` | `validate_header` but the last rule; a parent field over 256 bits |
| `ParentHash` | `validate_header`'s parent link |
| `StateRootLookup` | state root node in the witness |
| `TrieDecode` | every node an operation reaches is well formed |
| `Execution` | `apply_body`, the request calls, the item limit |
| `PostStateRoot` | `compute_state_root` |
| `GasUsed` to `Bal` | the comparisons ending `execute_block` |

A true input reports `Stage::Bal`, the last stage, under both schemas. `Stage::TransactionsRoot`
and `Stage::WithdrawalsRoot` are in the list so that it matches the spec's order, but no code
path returns them (see the comparisons above).

## Design decisions

- **The fork is chosen once.** The schema id picks a monomorphized `run_schema::<S, C>`, so hot
  code sees its fork's constants inlined and never branches on the fork. The cost is a second
  copy of the interpreter in the ELF, far below ZisK's ROM limit.
- **Zero copy.** The input stays where ziskos put it. A whole-input copy pays back only after
  several aligned passes, and decoding touches each byte about once
  ([zisk-cost-model.md](zisk-cost-model.md)).
- **Spec order, though any order gives the same bytes.** Every post-decode failure produces the
  same output, so the guest could reorder checks freely. It keeps the spec's order so the
  reported stage is the check the spec stops at.
- **Nothing kept per item before execution.** The payload's lists have no count limit, and ZisK's
  allocator never frees. So the roots stream over the payload, the versioned-hash check keeps
  only each transaction's blob hashes, execution decodes each transaction again in full, and
  every buffer is allocated once at its final size. The trade is CPU (two passes over each
  transaction) for heap that stays constant before execution
  (`crates/stateless/tests/memory_bound.rs`).
- **The witness index is built late.** The spec builds both witness databases first, but no
  input can fail there, so the guest builds them only for inputs that pass the cheap checks.
- **Trie nodes are checked where the spec checks them.** At v21.0.7 the spec decodes a node when
  an operation first reaches it. The guest does the same, so it rejects exactly the malformed
  nodes the spec rejects and does no work on the nodes a block never reaches.
- **Comparisons by bytes.** The block access list is compared as bytes, not hashes: equal
  preimages give equal hashes. The transactions and withdrawals roots are computed once.

## Invariants and the tests that pin them

| Invariant | Test |
|---|---|
| No input reaches a panic | `crates/stateless/tests/no_panic.rs`, `run.rs`, `bpo2.rs` |
| Outputs equal the spec's on its vectors | `crates/stateless/tests/run.rs` (`outputs_match_the_spec`) |
| Each check stops at its stage, in spec order | `crates/stateless/tests/block.rs`, `headers.rs`, `pre_state.rs` |
| Heap before execution is a constant | `crates/stateless/tests/memory_bound.rs` |

## References

- Spec at `tests-zkevm@v21.0.7`: `stateless_guest.py:run_stateless_guest`,
  `stateless.py:verify_stateless_new_payload`, `execution_engine/new_payload.py`,
  `fork.py:execute_block`, `fork.py:apply_body`, `incremental_mpt.py:decode_witness_to_mpt`,
  `witness_state.py:compute_state_root`, `bpo2/fork.py:state_transition`,
  `ethereum/utils/ssz.py`.
- EIPs: 4788 (beacon roots), 2935 (history), 7685 (requests), 7928 (block access list), 8282
  (builder requests), 4844 (versioned hashes).
- Code: `bin/zisk/src/main.rs`, `crates/stateless/src/{lib,schema,header,block,
  header_validation,execution,stage}.rs`, `crates/ssz/src/{decode,merkle,output}.rs`,
  `crates/trie/src/{witness,state,decode}.rs`.
- Related pages: [crates/stateless/README.md](../crates/stateless/README.md),
  [memory-and-errors.md](memory-and-errors.md), [hints.md](hints.md),
  [README.md](README.md).
