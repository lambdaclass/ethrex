# primitives

The building blocks every other guest crate shares: 256-bit integers and the spec's unbounded
integers, fixed-size byte strings, strict RLP, a hash table whose worst case does not depend on
how its keys were chosen, a never-reallocating chunked stack, the arithmetic of the ZisK heap,
and hex for tests. It has no dependencies.

## Overview

`primitives` sits at the bottom of the crate graph. Every guest crate depends on it, and it
depends on nothing. It is `no_std` with `alloc`.

| Module | What it does |
|---|---|
| `u256` | `U256`: four little-endian `u64` limbs with the EVM's arithmetic |
| `uint` | `Uint`: an RLP integer of any width; `Wide`: 512-bit arithmetic |
| `fixed_bytes` | `B256` (8-aligned) and `Address` |
| `rlp` | strict RLP decoding and size-then-write encoding |
| `hash_table` | `HashTable`: open addressing with a probe cap and an ordered overflow |
| `avl` | the hash table's overflow: an AVL tree in reused chunks (private) |
| `chunks` | `Chunks`: a never-reallocating stack of fixed-size chunks |
| `heap` | `bump` and `dirty`: the ZisK allocator's arithmetic, testable on the host |
| `hex` | hex for tests and vector files |
| `testing` | a counting allocator for other crates' tests (feature `test-support`) |

`lib.rs` also defines `Aligned<T>`, a wrapper that puts a constant on an 8-byte boundary.

The main entry points:

- `U256`: `from_be_bytes`, `to_be_bytes`, `overflowing_add`, `checked_add`, `wrapping_mul`,
  `div_rem`, `signed_div`, `add_mod`, `mul_mod`, `wrapping_pow`, `sign_extend`, `byte_at`,
  shifts and comparisons. Division by zero gives zero, as the EVM defines it.
- `Wide`: `from_u256`, `product`, `product_u64` (a 256-bit value times a 64-bit one),
  `checked_add`, `checked_sub`, `checked_div`, `to_u256`.
- `rlp::Decoder`: `new`, `list`, `bytes`, `fixed_bytes::<N>`, `u64`, `u256`, `skip`, `finish`;
  `rlp::validate`; `rlp::*_len` and `rlp::write_*`.
- `HashTable<K, V, S = u64>`: `with_capacity`, `fixed`, `get`, `get_mut`, `insert`,
  `get_or_insert_with`, `insert_if_absent`, `find` and the hinted forms (`get_hinted`,
  `get_with_hint`, `get_or_insert_with_hint`), `appending` and `place` for bulk building,
  `clear`, `iter`.
- `Chunks<T>`: `push`, `push_with` (the item built where it is stored, not copied in whole),
  `pop`, `get`, `extend_from_slice`, `copy_to`, `slice` (items that lie in one chunk, where they
  lie), `iter`.
- `heap::bump(cursor, size, align, top)` and `heap::dirty(start, size, high)`.

## How to use and test it

1. Depend on it: `primitives = { path = "crates/primitives" }`. Tests in other crates that
   count allocations enable `test-support`.
2. Run its tests:

   ```bash
   cargo test --release -p primitives
   ```

   This runs the unit tests of every module and `tests/u256_vectors.rs`, which checks `U256`
   against `tests/data/u256.json`: every EVM arithmetic, bitwise and comparison operation on
   values around the limb and sign boundaries, with results computed by Python's
   arbitrary-precision integers.

### Example

```rust
use primitives::{B256, HashTable, U256, heap, rlp};

// Strict RLP: the list ["cat", 5].
let mut outer = rlp::Decoder::new(&[0xc5, 0x83, b'c', b'a', b't', 0x05]);
let mut list = outer.list()?;
assert_eq!(list.bytes()?, b"cat");
assert_eq!(list.u64()?, 5);
list.finish()?;
outer.finish()?;

// Non-canonical encodings fail as the spec's decoder fails them.
assert_eq!(rlp::Decoder::new(&[0x81, 0x05]).bytes(), Err(rlp::DecodeError::SingleByteWrapped));
assert_eq!(rlp::Decoder::new(&[0x82, 0x00, 0x01]).u64(), Err(rlp::DecodeError::IntegerLeadingZero));

// Size, then write.
let mut out = Vec::with_capacity(rlp::u64_len(1024)); // 3
rlp::write_u64(&mut out, 1024); // 82 04 00

// EVM arithmetic wraps.
assert_eq!(U256::MAX.wrapping_add(U256::from_u64(7)), U256::from_u64(6));
assert_eq!(U256::MAX.checked_add(U256::ONE), None);

// A table that holds 4 keys at load 1/2 without growing.
let mut table: HashTable<B256, u64> = HashTable::with_capacity(4);
table.insert(B256([1; 32]), 10);
assert_eq!(table.get(&B256([1; 32])), Some(&10));
assert_eq!(table.capacity(), 4);

// The allocator's arithmetic: 16 bytes, 8-aligned, from cursor 0x1001 under top 0x2000.
assert_eq!(heap::bump(0x1001, 16, 8, 0x2000), Some((0x1008, 0x1018)));
assert_eq!(heap::bump(0x1ff8, 9, 8, 0x2000), None); // past the top: the out-of-memory panic
assert_eq!(heap::dirty(0x1f80, 0x100, 0x2000), 0x80); // bytes below the high-water mark
```

## Design

### Key types

- **`U256`** (`u256.rs`): `[u64; 4]`, limb 0 the least significant. This is the plain-limb
  arithmetic the host and the spec-shaped code use. On ZisK the EVM's hot opcodes run on ZisK's
  inline u256 zkvmcalls and 256-bit syscalls instead, in `crates/evm/src/arith.rs`.
- **`Uint<'a>`** (`uint.rs`): the big-endian digits of a canonical RLP integer of any width, as
  the spec's unbounded header fields decode. `to_u256` is `None` when it needs more than 256
  bits, and a `None` where a value is needed makes the input invalid. This is a deliberate
  divergence from the spec, whose integers are unbounded: only a prover-chosen parent header
  or account can carry a field that wide, and no real chain or test fixture has one.
- **`Wide`** (`uint.rs`): 512-bit arithmetic for the base fee and blob gas formulas, whose
  intermediates the spec computes unbounded, and for the transaction fees. Every operation that
  could pass 512 bits says so. `product_u64` multiplies by a 64-bit factor with four 64-bit
  multiplications, where `product` makes sixteen; each of a transaction's fee products (the max
  fee and blob fee bounds, the gas and blob fees taken, the refund, the priority fee) has a gas
  amount as one factor, so they all take the short form.
- **`B256`** (`fixed_bytes.rs`): 32 bytes, `#[repr(C, align(8))]`, so hashing and table lookups
  read it with aligned word loads and it can be handed to a ZisK syscall directly.

### Strict RLP

`rlp.rs` accepts exactly what the spec's `ethereum-rlp` 0.1.6 accepts. The `Decoder` walks a
list's items one at a time and checks each header as it reads it; a typed decoder reads every
field and then calls `finish`, which fails on trailing items. An item that is not read field by
field goes through `skip` or `validate`, which check everything nested in it, because the spec
checks the whole tree before any field is used. Nesting stops at `MAX_DEPTH` (1,024), which no
item of at most 1 KiB (a witness node or a header) can reach. Encoding is size-then-write: the
`*_len` functions give the exact size, so a buffer is reserved once and never reallocated.

Decoding runs where its caller runs, because the guest decodes every witness node and every
transaction:

- **The header parse is inlined.** `split_item` has one arm per header class and returns the
  item, its whole encoding and the rest as a `Split` in registers. An out-of-line call would
  return its result through memory, and moving it would cost as much as the parse. A one- or
  two-byte long-form length that is valid (`long_payload_len`) is read inline, which covers
  every witness node, since all are under 64 KiB. Every other long form, and every failure, goes
  to `long_payload_len_checked` (`#[cold]`), which keeps the spec's error order and checks that
  the payload fits the input before any length is added, so no length can wrap.
- **The typed readers are inlined too.** `Decoder`'s `bytes`, `list`, `fixed_bytes`, `u64`,
  `u256` and `integer`, and `Uint::decode`, are `#[inline(always)]`, so a caller keeps the
  cursor and each field in registers. Out of line, every call would store the cursor, return
  its result through memory and save the return address, which costs more than the header it
  parses (a transfer makes about 18 such calls). With only some of them inlined, LLVM may move
  the rest out of line again, so all of them are forced.

### The hash table

Keys are prover-chosen: storage slots, addresses, witness hashes. A fixed public hash function
can be ground until every key lands in one probe cluster, which would make lookups quadratic.
So the bound comes from the structure (`hash_table.rs`, module documentation):

1. A key is folded to 64 bits and mixed by a fixed bijection (a shift and XOR, one multiply by
   an odd constant, a half rotation) only to pick its home slot. A key that is already a keccak
   output may use its own first word instead (`TableKey::home`). Equality is always on the full
   key.
2. Linear probing stops after `MAX_PROBES` (32) slots.
3. A key whose 32-slot window is full goes to an ordered overflow map, an AVL tree (`avl.rs`),
   whose paths stay within 1.44 log2(n) nodes.

Every operation costs at most 32 probes plus one O(log n) overflow operation, and the overflow
is consulted only when the window is full and the map is not empty. The mix affects only the
common case: on natural keys the overflow stays empty and an operation takes one or two probes.

The entries live densely in `Chunks` (or in a store sized up front, `chunks::Presized`), in
insertion order, and never move. A slot holds an entry's index plus one: `u64` slots (the
default) also keep half of the key's mix, so a probe past another key loads nothing; `u32` slots
keep only the index, half the memory, and load the entry to compare. Hints (`get_hinted`,
`get_with_hint`, `get_or_insert_with_hint`) remember an entry index, which stays valid because
entries never move. Any hint is safe: a hint past the end or naming another key's entry only
costs the probe.

Three forms exist for what the hot callers do most:

- **`get_with_hint`** checks the hinted entry inline and, on a miss, probes out of line
  (`get_past_hint`) and leaves the entry it found in the hint; an absent key leaves the hint as
  it was. `get_hinted` never moves its hint. The EVM's state finds a slot's account through it,
  so a run of SLOADs and SSTOREs to one contract probes the account table once.
- **`insert_if_absent`** adds a key whose probe finds a vacant slot inline, where
  `get_or_insert_with` goes out of line for every new key and saves its registers there; a full
  window still goes out of line. Tables whose keys are mostly new, such as the witness tables,
  are built with it.
- **`appending`** (and `appending_in_place`) builds a table in two loops: the items are
  appended first, then `Appended::place` places them as `insert_if_absent` would, dropping
  duplicates. Each loop keeps its own state in registers, where one loop that both makes an item
  (hashing a witness entry, say) and places it keeps both in memory across the making's calls.

```mermaid
flowchart LR
    key["key"] -->|fold to 64 bits, mix| home["home slot"]
    home -->|up to 32 probes| slots["slots: entry index + 1"]
    slots --> entries["dense entries in Chunks"]
    home -->|window full| avl["AVL overflow of entry indexes"]
    avl --> entries
```

### Why ZisK shaped it

- **The allocator never frees.** ZisK's bump allocator never gives memory back
  ([docs/memory-and-errors.md](../../docs/memory-and-errors.md)). So a vector grown by doubling
  spends about twice its final size, and a table that doubles leaves its old slot array behind.
  Hence `Chunks`: fixed-size chunks (256 items, the first starting at 8 and doubling) that are
  never reallocated and are kept when popped. Hence index tables: when a table grows it leaves
  behind only a slot's width per dead slot, never an entry. Hence the AVL overflow in reused
  chunks instead of a `BTreeMap`, which would allocate new nodes for every transaction's keys.
- **A rare path out of line, so the common one saves no registers.** `Chunks::push` stores,
  bumps the length and returns when the chunk has room. Opening a chunk or growing the first
  one, about once every 256 pushes, is `push_growing`, `#[cold]` and `#[inline(never)]`.
  Inlined, its allocation would make every hot caller save callee-saved registers on entry, on
  every push. The callers inline the push itself. `HashTable` follows the same rule:
  `get_past_hint`, `get_or_insert_past_hint` and `get_or_insert_past_slots` are out of line, and
  so is `grow` (`#[cold]`), which a table reaches only at a doubling of its keys: inlined into
  `add`, its loop would make every insert save registers for it.
- **Narrow and misaligned accesses cost more.** ZisK charges an aligned 8-byte read far less
  than one that crosses a word ([docs/zisk-cost-model.md](../../docs/zisk-cost-model.md)).
  Hence 8-aligned `B256`, keys placed first in each entry so a hash in an entry of 8-aligned
  fields is 8-aligned, and `Aligned<T>` for constants that hot paths copy or compare by DMA.
- **The 12-bit offset.** A `HashTable` boxes its spare value so that every table is the same
  size: tables sit inside the EVM's `State`, whose hot fields must stay within the 2,047 bytes a
  RISC-V load reaches from one base register.
- **The heap's arithmetic lives here** (`heap.rs`) so the host can test it; `bin/zisk`'s global
  allocator runs it.

### Trade-offs

- The probe cap and overflow cost a few instructions on every lookup that a plain table would
  not have; in exchange no block can make the guest's lookups quadratic.
- `u32` slots save memory but load every entry they pass; `u64` slots are the default.
- `U256` here is portable plain code; the ZisK speed comes from the EVM's syscall paths.

## Invariants and soundness

| Invariant | Test |
|---|---|
| Colliding keys cost at most the probe cap | `hash_table_keys_colliding_under_the_mix_cost_at_most_the_probe_cap` |
| Equal folds keep their own values (equality on the full key) | `hash_table_keys_with_equal_folds_keep_their_own_values` |
| Growth keeps every entry and the overflow invariant | `hash_table_growth_keeps_every_entry_and_the_overflow_invariant` |
| A grown table leaves only a slot's width per dead slot | `index_table_leaves_its_slot_width_a_dead_slot_with_*` |
| A read through a hint leaves the found entry in it, and any stale hint is safe | `hash_table_a_read_through_a_hint_leaves_the_found_entry_in_it` |
| `insert_if_absent` keeps the first value through growth and the overflow | `hash_table_insert_if_absent_keeps_the_first_value_through_growth_and_overflow` |
| Pushes and pops around a chunk's edges read back as a vector | `pushes_and_pops_around_chunk_edges_read_back_as_a_vector` |
| A slice is given only within one chunk | `a_slice_is_given_only_within_one_chunk` |
| `product_u64` is `product` with a 64-bit factor | `a_product_with_a_64_bit_factor_is_the_full_product` |
| The AVL matches an ordered map and stays balanced | `the_tree_matches_an_ordered_map_and_stays_balanced` (`avl.rs`) |
| RLP accepts and rejects what the spec does | `rlp_rejects_what_the_spec_rejects`, `rlp_accepts_what_the_spec_accepts` |
| RLP item splitting agrees with a reference on a million inputs | `rlp_split_item_agrees_with_the_reference_on_a_million_inputs` |
| `U256` matches Python integers | `u256_matches_python_big_integer_vectors` (`tests/u256_vectors.rs`) |
| The heap's blocks stay under the top and are aligned | `heap.rs` tests |

No function here panics on input: lookups return `Option`, decoding returns `Result`, and
`HashTable` puts a value it cannot index (past `u32::MAX - 1` entries, more than the heap can
hold) in its spare instead of panicking. There are no hints in this crate.

## References

- Execution specs: `ethereum_rlp/rlp.py` (`ethereum-rlp` 0.1.6), `ethereum_types.numeric.Uint`,
  the EVM's `vm/instructions/{arithmetic,bitwise,comparison}.py`.
- RLP test vectors: ethereum/tests `RLPTests/rlptest.json` and `RLPTests/invalidRLPTest.json`.
- Knuth, *The Art of Computer Programming*, vol. 2, 4.3.1 (algorithm D, used by `U256::div_rem`).
- Docs: [docs/zisk-cost-model.md](../../docs/zisk-cost-model.md),
  [docs/memory-and-errors.md](../../docs/memory-and-errors.md), [docs/README.md](../../docs/README.md).
