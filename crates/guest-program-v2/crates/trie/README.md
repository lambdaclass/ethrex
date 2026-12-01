# trie

The Merkle Patricia tries of the stateless guest: the witness's node and code tables, the
decoded tries, reads of the pre-state, the post-state root after the block, and the root builder
for the tries the guest builds from scratch (transactions, receipts, withdrawals).

The crate follows execution-specs at `tests-zkevm@v21.0.7`
(`src/ethereum/forks/amsterdam/witness_state.py`, `incremental_mpt.py` and
`src/ethereum/merkle_patricia_trie.py`) and makes the same accept and reject decision on every
witness. [`docs/zisk-cost-model.md`](../../docs/zisk-cost-model.md) explains what ZisK charges and
why that shapes the code.

## 1. Overview

### What it does

A stateless input carries the pre-state as a witness: a list of RLP trie nodes and a list of
contract codes, in any order, with duplicates allowed. The spec turns those lists into two
hash-keyed databases, starts a trie from the parent's state root, answers the EVM's account,
storage and code reads from it, checking each node when a read or a write first reaches it, and
at the end applies the block's writes and computes the new state root. This crate does the same,
at the same decode points and with the same checks, in a layout built for ZisK's costs.

### Where it sits

```text
stateless (crates/stateless)
  WitnessIndex::build_within(witness.state, witness.codes, bounds)   hash every entry once
  WitnessState::with_capacity(index, parent.state_root, ...)
  decode_state_trie()                                                the root node only
        |
evm (crates/evm): State<WitnessState> overlay
  every overlay miss -> WitnessState::account / storage / code     nodes checked as reached
  end of block       -> WitnessState::post_state_root(&diff)
        |
stateless compares the root with the block header's state_root
```

[`docs/data-flow.md`](../../docs/data-flow.md) has the whole run from input to output.

### Public API

| Item | What it does | Spec |
|---|---|---|
| `WitnessIndex`, `WitnessBounds` | The node table and the code table, each keyed by keccak, presized within a bound | `build_node_db`, `build_code_db` |
| `Tries`, `TrieKind` | The tries decoded from the index, their reads, and the root after writes; secured (64-nibble keys, depth rules) or plain | `decode_witness_to_mpt`, `mpt_get`, `IncrementalMPT.secured` |
| `Arena`, `Node`, `NodeKind`, `Child`, `Nibbles` | Views of the decoded nodes | `MutableLeafNode`, `MutableExtensionNode`, `MutableBranchNode`, `HashedNode` |
| `WitnessState`, `Account`, `StateError` | Account, storage and code reads with the spec's caches; the post-state root | `WitnessState`, `get_account_optional`, `get_storage`, `get_code`, `compute_state_root` |
| `BlockDiff` | The trait the EVM's overlay implements for the post-state root | `extract_block_diff` |
| `decode_account`, `decode_storage_value`, `compact_to_nibbles` | Leaf and path decoders | `_decode_account_from_leaf`, `rlp.decode_to(U256)`, `compact_to_nibbles` |
| `root`, `index_root`, `IndexLeaves`, `EMPTY_TRIE_ROOT` | The root of a trie built from scratch | `merkle_patricia_trie.root` |

The crate is `no_std` with `alloc`. It depends only on `primitives` (RLP, `B256`, the hash table,
`Chunks`) and `crypto` (keccak through the `Crypto` trait). Two features exist: `test-hooks`
exposes the reference decoder and the forced post-state paths to tests (never in a guest build),
and `node-index-8` widens the node table's slots from 4 to 8 bytes.

## 2. How to use and test it

### Steps

1. Build the index from the witness's two lists:
   `WitnessIndex::build_within(state_entries, codes, bounds, &crypto)`. `bounds` caps how many
   entries each table is presized for (`WitnessBounds::NONE` for no cap).
2. Wrap it with the parent's state root:
   `WitnessState::with_capacity(index, state_root, accounts, slots)`.
3. Call `decode_state_trie()` where the spec's first account read would happen. A missing or
   malformed root node fails here.
4. Read with `account`, `storage`, `storage_root` and `code`. Each returns a `StateError` when the
   witness cannot answer, including when the read reaches a malformed node.
5. After execution, call `post_state_root(&diff, &crypto)` with a `BlockDiff` in the spec's replay
   order, and compare the result with the header's `state_root`.

In the guest, `crates/stateless/src/lib.rs` (`validate`) does steps 1 to 3 and the EVM's overlay
does steps 4 and 5 ([`crates/evm/README.md`](../evm/README.md)).

### Run the tests

```bash
cargo test --release -p trie
```

| Test target | What it checks |
|---|---|
| `spec_vectors` | Decoding and reads against vectors computed with execution-specs (`tests/data/spec-decode-read.json`): the spec's own decode and read cases, node shapes, leniencies |
| `post_state` | Writes and roots against the spec's vectors (`tests/data/spec-mutation-root.json`, `sharing.json`), one test per child-reference case and per shared-node case |
| `batch_differential` | The batch root against one write at a time on random partial tries, with placeholders, inline nodes, shared nodes and lenient encodings |
| `batch_dispatch` | When the dispatcher must replay the writes one at a time |
| `splice_frames`, `lean_resume` | The lean pass's splice frames and resumed hashes against the general walk |
| `reuse` | Which nodes the batch hashes after equal and changed values |
| `witness_index` | Two databases, duplicates, shared nodes, a 10,000-level chain in a plain trie, the secured depth bound |
| `memory_bound` | Heap spent stays linear in the witness, whatever its shape |
| `roots` | The root builder against `merkle_patricia_trie.root` (`tests/data/roots.json`) |

The unit tests in `src/` add the reference decoder's differentials (`src/decode.rs`), the node
checks' fast path against the general parse (`src/node.rs`), and the table and encoder edge cases.

### A working example

This program builds a one-leaf secured trie, decodes it from a witness, reads it, writes to it,
and checks the new root against a trie of the final pairs built from scratch. It runs from a
scratch crate that depends on `trie`, `primitives` and `crypto` with the `host` feature (the host
keccak):

```rust
use crypto::{Crypto, HostCrypto};
use primitives::rlp::{write_bytes, write_list_header};
use trie::{TrieKind, Tries, WitnessIndex, root};

fn main() {
    let crypto = HostCrypto;
    // A secured trie holding one leaf: key keccak("a"), value "v1". The leaf's path is the whole
    // key, hex-prefix encoded (0x20: an even leaf).
    let key = crypto.keccak256(b"a");
    let mut path = vec![0x20];
    path.extend_from_slice(&key.0);
    let mut items = Vec::new();
    write_bytes(&mut items, &path);
    write_bytes(&mut items, b"v1");
    let mut leaf = Vec::new();
    write_list_header(&mut leaf, items.len());
    leaf.extend(items);
    let pre_root = crypto.keccak256(&leaf);

    // The witness is the leaf alone; decode the trie from its root and read the key.
    let witness = [leaf.as_slice()];
    let index = WitnessIndex::build(witness.iter().copied(), [].iter().copied(), &crypto);
    let mut tries = Tries::new(index, TrieKind::Secured);
    let decoded = tries.decode(&pre_root).unwrap();
    println!("read a: {:?}", tries.get(decoded, &key.0));

    // Update "a" and insert "b", then compare with the trie of the final pairs built from scratch.
    let writes: [(&[u8], &[u8]); 2] = [(b"a", b"v2"), (b"b", b"v3")];
    let post_root = tries.root_after_writes(&pre_root, true, &writes, &crypto);
    let mut fresh = [
        (crypto.keccak256(b"a").0, &b"v2"[..]),
        (crypto.keccak256(b"b").0, &b"v3"[..]),
    ];
    println!(
        "post-state root matches a fresh build: {}",
        post_root.ok() == root(&mut fresh, &crypto)
    );

    // Without the leaf the root cannot be decoded.
    let empty = WitnessIndex::build([].iter().copied(), [].iter().copied(), &crypto);
    println!("empty witness: {:?}", Tries::new(empty, TrieKind::Secured).decode(&pre_root));
}
```

Expected output (`[118, 49]` is `"v1"`):

```text
read a: Ok(Some([118, 49]))
post-state root matches a fresh build: true
empty witness: Err(MissingRoot)
```

`root_after_writes` is the path the post-state root takes for each trie (decode, stage,
dispatch); `WitnessState::post_state_root` adds the spec's replay order on top.

## 3. Design

### Read, update, root

```mermaid
flowchart TD
    subgraph R["Read"]
        R1["WitnessIndex: keccak of every entry, once"] --> R2["Tries::decode(root): the root node, checked at depth 0"]
        R2 --> R3["Arena::get: walk the key's nibbles, checking each node as it is reached"]
        R3 -->|"placeholder or malformed node"| RF["StateError: block invalid"]
    end
    subgraph U["Update"]
        U1["BlockDiff in the spec's replay order"] --> U2["Mutation::stage: one write per key, storage inserts before deletions"]
        U2 --> U3{"order_matters, or a key staged twice?"}
    end
    subgraph T["Root"]
        U3 -->|"no"| T1["batch_root: one sorted walk, each new node encoded once and hashed at most once"]
        U3 -->|"yes"| T2["apply_staged: copy-on-write writes in replay order, then root"]
        T1 --> T3["root of this trie"]
        T2 --> T3
        T3 -->|"each storage trie, then the state trie"| T4["post-state root"]
    end
    R3 --> U1
```

### The witness index

`WitnessIndex` (`src/witness.rs`) holds two tables, as the spec holds two databases: state entries
by keccak and codes by keccak. A trie reference resolves only against the node table and a code
hash only against the code table. Every non-empty entry is hashed once; the empty entry is keyed
by `keccak("")` without hashing. An entry stays where it lies in the input: the table stores a
slice and never copies it.

- **Keys.** The tables are `primitives::HashTable` index tables over dense entries, whose worst
  case does not depend on which keys a prover picks. The node table's key is `KeccakKey`, a hash
  homed on its own first little-endian word with no mix: a keccak output is uniform already, and
  a prover can grind the raw word as easily as a mixed one. A reference is compared where it lies
  in its parent's encoding, never copied into a key unless the probe window is full, and the
  whole hash decides.
- **Slots.** The node table's slot is a 4-byte entry index (`NodeSlot`), half the width of the
  code table's: the bump allocator never frees, so a grown table leaves its old slot array behind.
- **Presizing.** The guest passes a `WitnessBounds` computed from the block, which duplicate
  entries cannot raise (`crates/stateless/src/schema.rs`). Each `VarList` element carries its own
  bytes, so a presize from the entries counted alone would let copies of one entry reserve a slot
  each. Under a bound, a table is presized for the list's length (the SSZ view knows it) capped
  by the bound, so the entries are walked once. Without a bound, only entries of 32 bytes or more
  count. A duplicate keeps the first entry, whose bytes are the same.
- **Kept sponge states.** For each witness entry of a full branch's length (532 bytes: header
  `f9 02 11`, 16 references and the empty value), the index keeps the keccak sponge state after
  each of its three whole 136-byte blocks, for up to 13,500 entries (under 8 MiB with the slot
  map), in zeroed allocations that cost no fill on ZisK. The post-state root re-hashes a written
  branch from the state its unchanged leading blocks left (`WitnessIndex::keccak256_edited`).

### Decoding, lazily

`Tries::decode` (`src/decode.rs`) is `decode_witness_to_mpt` and the root's `_resolve(root, 0)`:
it checks the root node alone, at depth 0, and returns `Child::Empty` for the empty-trie root,
which needs no witness node. Every node below is checked when a read, a write or a collapse first
reaches it (`Arena::reach_child`, `Arena::reach_extension_child`), at the depth of that reach, as
the spec's `_resolve` and `_resolve_extension_child` do. A malformed node no operation reaches has
no effect. The decode points are the spec's: the state root at the first account read, a storage
root at the first storage read of an account with that root, and each written storage trie's root
for the post-state root.

A node is a view on its witness entry's bytes. Its check keeps only a 64-bit summary, in its
entry of the node table: the kind, the offsets of a leaf's or extension's items, and for a branch
the slots holding a 32-byte reference, the slots holding an inline child, whether it has a value
and whether every slot is `0x80` or `0xa0` and 32 bytes (`shaped`). Inline children get entries
of their own in an inline table (ids from `INLINE` up), so a parent's view of them can be read
before a reach checks them.

- **Memos.** Each checked branch has a memo: the children its reaches resolved and the depth they
  were checked at. The memos live in one zeroed array, room for one per witness entry as long as a
  branch up to 65,536 memos (68 bytes each, 4.25 MiB), with chunks past it. A second read through
  a branch at the same depth reads the memo, not the encoding.
- **Depths.** In a secured trie, a node's depth rules (`_check_secured_path`) hold at the depth it
  is reached at. A node reached again at a depth its memo was not written at is checked again at
  that depth, inline nodes below inline nodes included, because the spec resolves every position
  afresh. A plain trie has no depth rule.
- **Full branches.** A full branch, the most common node near a trie's top, is read at fixed
  offsets (`full_branch`): an encoding of 532 bytes with header `f9 02 11`, slots starting with
  `0xa0` at `3 + 33k` and last byte `0x80` parses only that way. Any other node takes the general
  check, out of line.
- **Poisoning.** A reach that finds a malformed node makes the input false, so every later decode
  of the same `Tries` fails too.
- **No recursion over the input.** Reads and checks walk iteratively; nothing recurses once per
  witness level, so no witness depth can reach ZisK's 4 MiB stack. A secured trie's paths end by
  nibble 64; a plain trie's run to any depth (`tests/witness_index.rs` walks 10,000 levels).

`src/decode/frames.rs` (test builds and `test-hooks` only) is an independent reference: the spec's
node and depth rules ported from its text and applied at every position below a root.
`Tries::resolve_all` reaches every position the same way, and the tests require the two to give
the same verdict and every node the same view (`check_views`), on the spec's vectors, on seeded
random secured witnesses whose entries are shared at random depths, and on one-byte mutations.

### Reads

`Arena::get` (`src/node.rs`) is `mpt_get`: it walks the key's nibbles from the root, checking each
node as it is reached. A leaf matches only when its path is exactly the rest of the key; an
extension that does not prefix the key means absent; a branch reached with the key exhausted
returns its value if non-empty; a placeholder on the walk fails the read with
`ReadError::Placeholder`, a malformed node with `ReadError::Malformed`. Paths are compared as whole
bytes where their nibbles align with the key's, and shared prefixes are found eight bytes at a
time.

`WitnessState` (`src/state.rs`) adds the spec's caches:

- Accounts are cached per address with their storage root and their secured key
  (`keccak(address)`), as `get_account_optional` caches the root.
- Each slot's secured key (`keccak(slot)`) is cached per slot.
- A storage trie is decoded on the first storage read of an account with that non-empty storage
  root; the empty-trie root reads zero without a walk.
- `account_uncached` reads past the cache and stores nothing, for a read the EVM makes before a
  charge that may fail, so a failed access leaves no entry behind.

`decode_account` is as lenient as the spec's: leading zeros in the nonce and balance, and an empty
string or empty list as a field's default.

### The post-state root

`WitnessState::post_state_root` is `compute_state_root`:

1. For each address with storage changes: decode its old storage trie (or start from empty if the
   block cleared it), stage every non-zero value, then every zero (a deletion), each in replay
   order, and compute the trie's root.
2. Stage the new storage root of every account the diff does not change but whose storage it does.
3. Stage the diff's accounts in replay order, `None` deleting.
4. Compute the state trie's root.

The spec reads an account here only where its `get_account_optional` does, and so does this code.

Every trie goes through one dispatcher, `Mutation::staged_root` (`src/post_state.rs`), which
picks one of two paths.

**The batch.** When each key is staged once and no deletion of a key the trie holds comes before
an insert (`order_matters`), the writes are sorted by key and merged with the decoded trie in one
post-order walk (`batch_root`). At a branch, the sorted writes split into one contiguous run per
nibble. A slot with no writes is copied into the branch's encoding from where its bytes lie; a
slot with writes recurses. A collapse is decided once, on the branch's final children. No decoded
node is copied, each new node is encoded once, and a node is hashed at most once. This gives the
spec's root: any order of successful writes ends at the same trie, a decoded node is re-encoded
exactly when some write's key runs through its position, and in a run of deletions a branch
collapses once, on its final count, onto the same survivor. It also fails where the spec fails: a
write reaches a placeholder exactly when its key runs through the placeholder's position, in any
order.

- **Sorting.** Each staged write's index goes into one `u64` under its key's first four bytes,
  read big-endian (`key_prefix`). The `u64`s sort as integers, and only writes whose keys share
  those four bytes are then sorted by full key.
- **The lean pass.** A branch decoded in the writer's shape with no value (`shaped`) is not walked
  slot by slot: its witness encoding is copied into a splice frame at the first slot that changes,
  and each touched child's 33-byte reference is written over its slot (`open_frame`, `splice`).
  The copy is, byte for byte, what the writer writes for the branch as decoded, so the spliced
  frame is the writer's encoding of the dirty branch. A single write's path runs in two loops,
  down and up, instead of a call per branch (`eval_one`). On that path a full branch copies only
  the 136-byte blocks from its first change on, and its hash resumes from the sponge state the
  index kept for the unchanged blocks. A child that does not fit a 33-byte slot, an emptied or
  filled slot and a new value leave the branch to the general walk.
- **The general walk.** `finish_branch` first tries `patched_branch` (the witness encoding copied
  whole, each touched slot's reference written over it) where that gives the bytes the
  slot-by-slot writer gives, and otherwise `written_branch` writes the branch slot by slot.

**One write at a time.** Otherwise the staged writes run in replay order on a copy-on-write arena
(`apply_staged`). A write never changes a decoded node: it copies every node on its path first,
because a decoded node may be shared by two parents or two tries, and the spec, which decodes a
tree, never lets a write under one parent change the other. The arena is emptied before each trie
and keeps its chunks.

Storage tries always take the batch: their inserts are staged before their deletions, so
`order_matters` reads nothing. The state trie falls back only when a deletion of an account the
trie holds comes before an insert and could leave its branch one child that does not resolve
(`Arena::loses_child_safely`): the spec then collapses the branch onto that child, which the batch
never reaches.

### Re-encoding

Every node a write walks is re-encoded, whatever the value, as the spec's `_invalidate_hash` does
on every node it descends. A child of a re-encoded node is referenced by its own encoded size
(`_encode_mutable_node_to_extended`):

| Child | Referenced as |
|---|---|
| Decoded node no write, delete or collapse passed through, encoding of 32 bytes or more | Its witness hash, already in the index |
| Decoded node no write, delete or collapse passed through, under 32 bytes | Its witness bytes, inline, however leniently they encode it |
| Placeholder | Its 32 bytes, read from the parent's encoding |
| Node a write or delete passed through, or a collapse made | Re-encoded canonically, then inline or hashed by size |

A collapse onto a leaf or an extension makes a new node from its fields (the last row); one onto a
branch keeps the branch's witness form. So an equal-value write over a leniently encoded node (a
nonce `00 01`, ignored hex-prefix bits) changes the root, as it does in the spec.

**Equal-value writes.** A block writes many values back unchanged. The nodes above such a write
re-encode to their witness bytes, and the batch then takes the node's entry hash instead of hashing
it, since equal bytes have an equal keccak. The compare runs only where it can succeed: a written
value is compared with the decoded one only when the caller's `maybe_same` hint allows it, and a
branch is compared with its witness bytes only when no write under it changed a value or a shape
(`Mutation::changes`).

Every node is written into one node buffer: the references that take work first, in nibble order,
then the payload in one pass, then the list header into a reserved gap before it. A payload of 256
bytes or more starts 8-aligned, so ZisK's keccak does not copy it first.

### The root builder

`src/root_builder.rs` computes the root of a trie built from scratch without general inserts: the
spec's `patricialize` over pairs in key order, on an explicit task stack, so no key length can
reach the stack. `index_root` serves the transactions and withdrawals tries (keys
`rlp(0)..rlp(n-1)`, whose order is known, so nothing is stored), and `IndexLeaves` the receipts,
each hashed into its leaf as it arrives, keeping 35 bytes per entry. Values over 4 KiB
(`STREAMED_VALUE`) are hashed where they lie with `keccak256_parts` instead of copied. `root` takes
arbitrary keys and sorts them once. Every buffer is allocated once at its largest size.

### What ZisK shaped

- **The bump allocator never frees.** Tables are presized from bounds the input cannot inflate,
  buffers are allocated once at their final size, the post-state arena is reused across tries,
  and large zeroed arrays (memos, kept states) are allocated with `vec!` of zeros, which ZisK
  gives without a fill.
- **Keccak is a precompile over 8-byte words.** Node buffers start 8-aligned, entry hashes are
  reused wherever the bytes are the witness's, and full branches resume from kept sponge states.
- **The stack is 4 MiB.** No walk recurses once per witness level; the post-state recursion is
  bounded by `MAX_DEPTH` (128), past the deepest path a write can take.
- **Byte compares are cheap, wide stores and calls are not.** The node check reads its first
  bytes to classify a node and keeps rare paths `#[inline(never)]`; a full branch is read at fixed
  offsets; a branch's slots are copied with one block copy and patched in place.
- **Constants through a struct field.** The empty-trie root, which every decode and storage read
  compares with, is a field (`Tries::empty_root`): a constant's address takes an `auipc` and an
  `addi` whose cost on ZisK depends on where code and data land, while a field is one `addi` from
  the struct. For the same reason `WitnessState` boxes its state root, so the EVM's `State` that
  embeds it keeps its hot fields within a 12-bit load offset.

## 4. Invariants and soundness

### No hints

The crate makes no hint (fcall) and trusts no value from outside the input. Every hash it relies on
is computed with keccak over bytes it holds. [`docs/hints.md`](../../docs/hints.md) lists the hints
the guest does use, all outside this crate.

### Malformed and insufficient witnesses

Every failure makes the block invalid (`successful_validation = false`); none panics.

| Witness defect | Error |
|---|---|
| State root node absent (and the root is not the empty-trie root) | `DecodeError::MissingRoot`, then `StateError::MissingStateRoot` |
| Storage root node absent, at the account's first storage read | `StateError::MissingStorageRoot` |
| A node a read, a write or a collapse reaches breaks a node rule or, in a secured trie, a depth rule | `DecodeError::Malformed` or `ReadError::Malformed`, then `StateError::MalformedNode` |
| A read walks into a placeholder, absence proofs included | `StateError::Placeholder` |
| A write walks into a placeholder, no-op writes and absent-key deletes included | `StateError::Placeholder` |
| A collapse must resolve a sibling the witness lacks | `StateError::Placeholder` |
| Account leaf does not decode | `StateError::MalformedAccount` |
| Storage leaf is not a canonical integer of at most 32 bytes | `StateError::MalformedStorage` |
| A code hash has no witness code | `StateError::MissingCode` |

The node rules (`_decode_witness_node`, `_decode_child_ref`, `_resolve`,
`_resolve_extension_child`, `_check_secured_path`), each checked when the node is reached:

- The whole node is one strict RLP list, every list nested in an inline child included; a string
  fails. The empty-trie root decodes without a node.
- A list has 2 or 17 items. A 2-item node's first item is a hex-prefix path of at least one byte,
  whose ignored flag bits and padding nibble pass (`compact_to_nibbles`). The nibble path may be
  empty for a leaf, never for an extension.
- A leaf's value is a byte string, and so is a branch's 17th item: a list there fails.
- A child reference is the empty string, exactly 32 bytes, or an inline list whose encoding is
  shorter than 32 bytes; any other length, or a longer list, fails. An extension's child is not
  the empty string, and must be a branch.
- A branch has at least two occupied entries: every reference other than the empty string, an
  inline `c0` included (which then fails when reached, as a list of no items), and a non-empty
  value.
- Below the root, a 32-byte reference names an entry of at least 32 bytes, so a reference to the
  entry `0x80`, to the empty entry or to any short node fails; only a root may be short.
- In a secured trie, at depth `d` nibbles: a leaf's path is exactly `64 - d` nibbles, an
  extension's is shorter, and a branch needs `d < 64` and an empty value. A node reached at
  several depths fits each.
- No reference cycle can be built: it would need a keccak fixed point.

Tests: `tests/spec_vectors.rs`, `tests/post_state.rs`, the decode tests in `src/decode.rs` and
`src/node.rs`, and `crates/stateless/tests/no_panic.rs`.

### The batch fails exactly where the spec fails

A write fails when its walk reaches a placeholder or a collapse must resolve one. Inserts reach a
placeholder exactly when their key runs through its position, which no write moves, so the
outcome does not depend on order. Deletions after the inserts collapse a branch only on its final
count, onto the same survivor. The one order that can differ, a deletion of a held key before an
insert, goes to the one-write-at-a-time path whenever the collapse it could cause might fail or
re-encode a lenient child. Tests: `tests/batch_differential.rs`, `tests/batch_dispatch.rs`.

### Shared nodes are never written

A decoded node can have several parents. The batch never mutates a decoded node: it emits new
encodings, and a patched or spliced branch is a copy in `Mutation`'s own buffers. The
one-write-at-a-time path copies a node before changing it. Tests:
`writes_never_change_the_decoded_trie` and the `sharing_` tests in `tests/post_state.rs`, and
`a_write_copies_its_path_and_leaves_the_decoded_nodes_alone` in `src/post_state.rs`.

### No panics, bounded work

- Every lookup is checked. A state the code cannot reach on a trie it built (a missing node, a
  branch left with nothing) returns `StateError::MalformedNode`: the block is invalid, never a
  crash.
- Recursion in the post-state root is bounded by `MAX_DEPTH = 128`. Reads and node checks do not
  recurse over the witness.
- A node is encoded into a fixed buffer (`PAYLOAD_MAX`, 4 KiB); a payload past it fails instead of
  growing.

### Memory

ZisK's allocator never frees, so every structure must be paid for by the input's own bytes:

- The index and the decoded arena grow linearly in the witness: empty and duplicate entries add
  nothing, no entry is copied, and a deep reference chain costs a fixed amount per level.
- A node table entry is 24 bytes, its 8-byte check summary included; a checked branch adds a
  68-byte memo.
- The post-state root's arena and stacks are emptied before each trie and keep their chunks, so
  the run holds the largest trie's work, not the sum. A write copies at most the nodes on its path
  and adds at most four nodes; writes scattered through 8 levels of full branches cost about 420
  bytes each.

Tests: `tests/memory_bound.rs` (duplicates of one node, millions of empty and one-byte entries, a
10,000-level plain chain beside secured chains of 64 and 65 levels, entries reached at many
depths, writes through 64 shared branches and through 8 full branch levels), the presize tests in
`src/witness.rs`, and `crates/stateless/tests/witness_presize.rs`.
[`docs/memory-and-errors.md`](../../docs/memory-and-errors.md) has the block-level heap budget.

### Divergence from the spec

| Spec | This crate |
|---|---|
| An account nonce is unbounded | A nonce past 256 bits fails the leaf decode |

It changes no `tests-zkevm@v21.0.7` result and needs a prover-chosen parent state.

## 5. References

- execution-specs at `tests-zkevm@v21.0.7`, `src/ethereum/forks/amsterdam/`:
  `witness_state.py` (`build_node_db`, `build_code_db`, `get_account_optional`, `get_storage`,
  `get_code`, `compute_state_root`), `incremental_mpt.py` (`decode_witness_to_mpt`,
  `_decode_witness_node`, `_decode_child_ref`, `_resolve`, `_resolve_extension_child`,
  `_check_secured_path`, `compact_to_nibbles`, `mpt_get`, `mpt_set`, `mpt_set_storage_slots`,
  `_mpt_insert_node`, `_mpt_delete_node`, `_collapse_branch`, `_encode_mutable_node_to_extended`,
  `mpt_root`), and `src/ethereum/merkle_patricia_trie.py` (`root`, `patricialize`).
- The Ethereum Yellow Paper, Appendix D (modified Merkle Patricia trie) and Appendix C (hex-prefix
  encoding).
- ZisK: [documentation](https://0xpolygonhermez.github.io/zisk/) and the `ziskos` crate.
- Code: `src/witness.rs`, `src/decode.rs`, `src/decode/frames.rs` (test builds and `test-hooks`),
  `src/node.rs`, `src/state.rs`, `src/post_state.rs`, `src/root_builder.rs`.
- Other pages: [`docs/README.md`](../../docs/README.md),
  [`docs/data-flow.md`](../../docs/data-flow.md),
  [`docs/zisk-cost-model.md`](../../docs/zisk-cost-model.md),
  [`docs/memory-and-errors.md`](../../docs/memory-and-errors.md),
  [`crates/evm/README.md`](../evm/README.md),
  [`crates/primitives/README.md`](../primitives/README.md),
  [`crates/stateless/README.md`](../stateless/README.md).
