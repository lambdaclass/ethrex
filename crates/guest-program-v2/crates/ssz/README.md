# ssz

The stateless input's SSZ: a zero-copy decoder of `StatelessInput` in both request shapes, the
`hash_tree_root` of its `NewPayloadRequest`, and the 43-byte `StatelessValidationResult`. It
also has an encoder, the decoder's inverse, which tests use to build inputs.

## Overview

`ssz` is the first thing the guest runs on an input body and the last thing it runs before
writing the output. It depends on `primitives` (fixed bytes, `U256`) and `crypto` (the SHA-256
pair hash, profiling tags). Only `stateless` depends on it.

| Module | What it does |
|---|---|
| `decode.rs` | checked views of `StatelessInput` into the input bytes |
| `merkle.rs` | `new_payload_request_root`: the request's `hash_tree_root` |
| `output.rs` | `ValidationResult::encode`, `OUTPUT_SIZE`, `SENTINEL` |
| `encode.rs` | `Input`: values to canonical bytes, for the host |

The public API:

- `decode_stateless_input(body)` decodes an Amsterdam (0x1501) body;
  `decode_stateless_input_as(body, PayloadFork)` decodes either shape. Both return a
  `StatelessInput<'_>` of views, or a `DecodeError`.
- The views: `NewPayloadRequest`, `ExecutionPayload`, `ExecutionRequests`, `ExecutionWitness`,
  `VarList` (variable-size elements) and `FixedList<N>` (fixed-size elements). `VarList`'s
  iterator is an `ExactSizeIterator`, so the witness tables are presized from the lists' lengths
  without a counting pass.
- `new_payload_request_root(request, crypto) -> B256`.
- `ValidationResult { new_payload_request_root, successful_validation, chain_id, schema_id }`
  and its `encode() -> [u8; 43]`; `SENTINEL`, 43 zero bytes.
- `encode::Input`: `empty(fork)`, `from_view(&input)` and `body()`, so that
  `Input::from_view(&decode_stateless_input_as(body, fork)?).body() == body` for every body the
  decoder accepts.

Where it sits in the whole run: the decoding, request-root and output steps of
[docs/data-flow.md](../../docs/data-flow.md).

## How to use and test it

1. Decode a body (the input after its 2-byte schema id) and read the views:

   ```rust
   let input = ssz::decode_stateless_input_as(body, ssz::PayloadFork::Gloas)?;
   let payload = &input.new_payload_request.execution_payload;
   for transaction in payload.transactions.iter() { /* &[u8] into the body */ }
   ```

2. Compute the root and encode the output:

   ```rust
   let root = ssz::new_payload_request_root(&input.new_payload_request, &crypto::HostCrypto);
   let output = ssz::ValidationResult {
       new_payload_request_root: root,
       successful_validation: false,
       chain_id: input.chain_id,
       schema_id: 0x1501,
   }
   .encode();
   ```

3. Run the crate's tests:

   ```bash
   cargo test --release -p ssz
   ```

   This runs the unit tests of each module and three test targets: `tests/decode.rs`, one test
   per decoding rule and the spec's verdicts on `tests/data/ssz-vectors.tsv`; `tests/root.rs`,
   the spec's roots on the same vectors; and `tests/schema_crate.rs`, which checks the 0x1401
   shape against eth-act's schema crate, a git dev-dependency and the only definition of that
   format.

### Example

Decoding the body of the `valid-empty` vector (`crates/ssz/tests/data/ssz-vectors.tsv`, its
input after the first two bytes) gives:

| Field | Value |
|---|---|
| `chain_id` | 1 |
| `block_number`, `gas_limit` | 1, 30,000,000 |
| transactions, withdrawals | 0, 0 |
| witness headers, nodes, codes | 0, 0, 0 |
| root | `9e34f6965c2ff53880623f940bed3c502614f25cc60c2347e8ac83f33e8e8948` |

The root is the one the spec computes for that input at `tests-zkevm@v21.0.7`;
`crates/stateless/tests/run.rs` (`outputs_match_the_spec`) checks it through the full entry
point. The same body fails three ways:

| Call | Result |
|---|---|
| `decode_stateless_input(&[])` | `Err(Truncated)`: shorter than the 16-byte fixed part |
| `decode_stateless_input(&body[..15])` | `Err(Truncated)` |
| `decode_stateless_input_as(body, PayloadFork::ElectraFulu)` | `Err(FirstOffset)`: the payload's first offset is 540, not V3's 528 |

And the output layout:

```rust
let result = ssz::ValidationResult {
    new_payload_request_root: primitives::B256([0xab; 32]),
    successful_validation: true,
    chain_id: 1,
    schema_id: 0x1401,
};
// ab × 32, then 01, then 0100000000000000, then 0114
assert_eq!(result.encode()[32..], [1, 1, 0, 0, 0, 0, 0, 0, 0, 0x01, 0x14]);
```

## Design

### Layout

Every container is a fixed part (fixed-size fields and 4-byte offsets) followed by its
variable-size fields. The fixed-part sizes the decoder requires:

| Container | 0x1501 (Amsterdam) | 0x1401 (BPO2) |
|---|---|---|
| `StatelessInput` | 16 | 16 |
| `NewPayloadRequest` | 44 | 44 |
| `ExecutionPayload` | 540 (V4, 19 fields) | 528 (V3, 17 fields) |
| `ExecutionRequests` | 20 (5 lists) | 12 (3 lists) |
| `ExecutionWitness` | 12 | 12 |

V3 is V4 without `block_access_list` and `slot_number`, so the shared fields sit at the same
offsets. Under 0x1401 the decoder fills the missing fields with empty lists and zero. The 0x1401
shape is eth-act's `StatelessInputElectraFulu` (`stateless-validator-common` v0.18.1, in
`ere-guests`); the execution specs define only Amsterdam's.

### Canonical decoding

The spec decodes with remerkleable and then requires the value to re-encode to the same bytes
(`ethereum/utils/ssz.py:SszContainer.decode_bytes`), so it accepts exactly the canonical
encodings. `decode.rs` accepts the same set directly, without building values:

- **Containers** (`container`): the first offset must equal the fixed-part size, and each
  variable field runs from its offset to the next one, the last to the end of its scope (the
  byte range the enclosing container gives it). An offset below the previous one or past the
  scope fails.
- **Lists of variable-size elements** (`VarList::decode`): the first offset is the offset
  table's size, so it must be a nonzero multiple of 4; it gives the count, and every element
  must be within its limit.
- **Lists of fixed-size elements** (`FixedList::decode`): a whole number of elements.
- **Limits**: at most 256 witness headers of at most 1 KiB, nodes of at most 1 KiB, codes of at
  most 64 KiB, extra data of at most 32 bytes, and under 0x1501 at most 4,096 versioned hashes
  (`MAX_BLOB_COMMITMENTS_PER_BLOCK`, a `List[Bytes32, 4096]` in the spec). Transactions and
  withdrawals have no count limit: they are progressive lists (EIP-7916), bounded only by the
  32-bit offsets, as are 0x1401's versioned hashes.

Every view is checked when it is built, so reading one never fails afterwards. Bytes after the
body extend the last witness header instead of being rejected, because the last field of each
container runs to the end of its scope. The spec decodes them the same way, so such an input
gives `successful_validation = false`, not the sentinel, unless the extended header then
exceeds 1 KiB, or the header list was empty and the bytes do not form a valid list.

### Merkleization

`ExecutionPayload` and `ExecutionRequests` are progressive containers (EIP-7495) and every list
in them is a progressive list (EIP-7916): chunks fill subtrees of 1, 4, 16, ... leaves, and the
length or the active-field bitvector is mixed in at the top. Amsterdam's `NewPayloadRequest`
(0x1501) is a progressive container too, and its versioned hashes a `List[Bytes32, 4096]`,
merkleized at the depth of its limit (12 levels) with the count mixed in
(`a_list_is_merkleized_at_its_limits_depth`). The 0x1401 request is eth-act's
`NewPayloadRequestElectraFulu`, a plain container whose versioned hashes are a progressive list,
over the first 17 payload fields and the first 3 request lists.

`Merkleizer` hashes up to 16 chunks of a byte list in one buffer on the stack, filled by one
copy from the input. Each level's pairs sit side by side as 8-aligned 64-byte blocks,
`Crypto::sha256_pair` hashes them in place, and each parent is written over the buffer's front;
an odd last node is paired with its level's zero subtree. A deeper byte tree, and every list of
roots, is built left to right over a frontier of at most 66 nodes: the roots of the complete
subtrees so far, the last two side by side as one block when they are siblings. A deeper byte
tree takes its chunks 16 at a time, each group a flat subtree whose root joins the frontier at
level 4 (`deep_byte_subtree`, out of line so the shallow trees' callers carry no frontier in
their frame). The frontier's nodes are left uninitialized and written only below its length. A
progressive byte list folds its levels from the last, each level's root hashed with the root of
everything after it in one block. Zero-subtree roots are computed on demand and cached.

### Why ZisK shaped it

- **Zero copy.** The views point into ziskos's read-only input region. A copy of the whole input
  would pay back only after several aligned passes, and decoding reads each byte about once
  ([docs/zisk-cost-model.md](../../docs/zisk-cost-model.md)).
- **One SHA-256 block per node.** On ZisK, `sha256_pair` is two `sha256_f` compressions, the
  pair and a constant padding block, with no copies. Hashing each node through ziskos's
  `zkvm_sha256` would pad and copy every 64-byte message, glue that costs about as much as the
  compressions themselves.
- **Frontier nodes left uninitialized.** `Frontier.nodes` is `[MaybeUninit<Node>; 66]`, written
  only below `len`. Zeroed, every new frontier would cost 66 DMA memsets of 32 bytes, and each
  transaction's bytes make at least one frontier. Its two reads of written nodes are `unsafe`;
  see the invariants below.
- **A flat buffer for the shallow levels.** Through the frontier alone, a transfer's
  `hash_tree_root` would spend more on glue than on its 16 SHA-256 compressions: the progressive
  levels recursing, each hash copying two `B256` into a block, and every subtree going through
  the frontier's put, join and level bookkeeping. One DMA copy of up to 512 bytes into a stack
  buffer costs less, and folding the progressive levels in one block needs no recursion. The
  compressions are the same ones either way.
- **A constant reached through a register.** The SHA-256 initial state and padding block live in
  a `static` (`SHA256_PAIR`) that the merkleizer reaches through a field within 2,047 bytes of
  `self`, checked by a `const` assert. A pc-relative load of the same constant costs a step or
  not depending on where the linker puts it.

### Trade-offs

- The views keep the input's lifetime: everything downstream borrows from the input, which is
  why the guest can never free or move it.
- The decoder is hand-written instead of generated, so every rule is explicit code with a test,
  and the 0x1401 shape is checked against eth-act's schema crate rather than trusted.

## Invariants and soundness

- **Exactly the spec's accepted set.** Each decoding rule has a test in `tests/decode.rs` (the
  two schema-id rules are `stateless`'s, in its `tests/run.rs`), and `spec_verdicts_match` runs
  the decoder over the 107 spec-generated lines of `ssz-vectors.tsv`.
  `crates/stateless/tests/run.rs` (`outputs_match_the_spec`) runs the same lines through the
  full entry point.
- **Every decode failure is the sentinel.** `DecodeError` variants only say which rule caught
  the body; `stateless` maps all of them to `SENTINEL`.
- **No panic.** Offsets are read with `get` and checked before slicing; the root has no failure
  path, so a decoded input cannot make the merkleizer fail. (The spec computes the root outside
  its validation `try` block, where an exception would give the sentinel; here none can occur.)
- **Three unsafe reads or writes in the merkleizer, each into memory it owns.**
  - `Frontier::first` and `Merkleizer::join` read nodes below `len`, which `put` and `join`
    always write first. `join` reads the last two as one `[u64; 8]` block: two adjacent
    `MaybeUninit<Node>` have its size and alignment.
  - `flat_byte_subtree` copies the input's bytes through a byte view of its zeroed `[u64; 64]`
    buffer. The view covers exactly that buffer and ends before the words are read.
  - The recursive reference in `merkle.rs`'s tests pins all three:
    `byte_subtrees_match_the_recursive_merkleization` (every length up to 700 bytes),
    `deep_byte_subtrees_match_the_recursive_merkleization` (lengths past 16 chunks, up to 12,800
    bytes), `the_frontier_matches_the_recursive_merkleization`, and
    `a_frontier_pending_at_every_level_matches_the_recursive_merkleization` (2^k - 1 leaves up to
    k = 15, which leave a node pending at every level below k, padded to depths up to 64).
- **Disjoint schemas.** A body of one shape never decodes as the other: the payload's first
  offset differs (540 against 528). Tested in `crates/stateless/tests/bpo2.rs`.
- **Hints.** None.

## References

- Execution specs at `tests-zkevm@v21.0.7`: `stateless.py` (`StatelessInput`,
  `compute_new_payload_request_root`), `stateless_guest.py` (`deserialize_stateless_input`,
  `serialize_stateless_output`, `_default_failed_stateless_output`, `run_stateless_guest`),
  `execution_engine/types.py` (`NewPayloadRequest`, `MAX_BLOB_COMMITMENTS_PER_BLOCK`),
  `execution_engine/requests.py`, `ethereum/utils/ssz.py` (`SszContainer.decode_bytes`,
  `ProgressiveSszContainer`); remerkleable 0.1.31.
- EIPs: 7495 (progressive containers), 7916 (progressive lists).
- eth-act's schema crate: `stateless-validator-common` v0.18.1 in
  [`ere-guests`](https://github.com/eth-act/ere-guests), pinned by `rev` in `Cargo.toml`.
- Docs: [docs/data-flow.md](../../docs/data-flow.md), [docs/README.md](../../docs/README.md).
