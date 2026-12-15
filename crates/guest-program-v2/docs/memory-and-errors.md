# Memory and errors

How the guest uses ZisK's memory, which inputs it is designed to fit, what happens when one does
not, and how every run ends: valid, validity false, the zero sentinel, or a halt with no output.

## Overview

ZisK gives the guest a fixed memory map, and its allocator never frees. So the guest plans its
memory per block: each consumer's bound is derived from gas or from a fixed budget, so that every
valid block up to 200M gas fits with a margin. An input that does not fit is outside the valid
class, and it halts before it writes anything. The same rule covers every other panic: there is
no output and no proof, never a wrong output.

| Outcome | Output | Who can cause it |
|---|---|---|
| Valid | root, `01`, chain id, schema id | a block the spec accepts |
| Validity false | root, `00`, chain id, schema id | any failure after decoding |
| Sentinel | 43 zero bytes | an input that does not decode |
| Halt | none | heap exhaustion outside the valid class, a failed hint check |

Where each check sits in the run: [data-flow.md](data-flow.md). The hints: [hints.md](hints.md).

## The memory map

ZisK 1.4.0-alpha's map (`ziskbuild/zisk_linker_script.ld` and `core/src/mem.rs` in ZisK):

| Region | Range | Notes |
|---|---|---|
| Input | 2 GiB from `0x1000_0000`, read-only | read in place |
| ROM | 128 MiB from `0x9000_0000` | code and read-only data |
| Stack | 4 MiB, `0xA000_0000` to `0xA040_0000` | grows down from the top |
| Statics | from `0xA043_0000` | `.data`, then `.bss` |
| Heap | `_heap_bottom` to `_heap_top` (`0xBFFC_0000`) | about 507 MiB |

Below the stack is an unmapped guard, so a stack overflow panics the emulator. Between the stack
and the statics ZisK reserves 192 KiB for its registers and the output. Above the heap it
reserves 192 KiB of scratch for its library routines and 64 KiB for float emulation.

The heap runs from `_heap_bottom`, the end of `.bss`, to `_heap_top`. Its exact size depends on
the ELF's statics, so read both symbols from the ELF rather than assume a size. ziskemu's command
line caps the input at 128 MiB unless it is run with `--max-input-mem`.

**The stack.** The EVM never recurses for a CALL or CREATE. Frames live in an explicit stack on
the heap, and the interpreter loop returns to dispatch (`crates/evm/src/frames.rs`). Depth 1,024
over 4 MiB would leave 4 KiB a level, which a recursive interpreter cannot promise. Code that
walks nested data carries a depth bound: RLP nesting stops at `primitives::rlp::MAX_DEPTH`, and
a trie write descends at most one node per nibble of a 64-nibble key. So no input can reach the
stack's end.

**The heap.** `bin/zisk` supplies the global allocator (`mod heap` in `bin/zisk/src/main.rs`;
see [bin/zisk/README.md](../bin/zisk/README.md)):

- It bumps a cursor and never frees. `dealloc` does nothing and `realloc` always copies.
- A mark and a release can take the cursor back, so that memory is reused. Only the `heap-test`
  guest compiles them; the release guest never takes memory back. Released memory is dirty, so
  `alloc_zeroed` zeroes the part of a block below the high-water mark. Memory above it is fresh,
  reads zero, and costs no fill.
- `ZISK_BUMP_HEAP_POS` always holds the highest address handed out. ziskemu reads it once at the
  end of the run and reports the bytes from `_heap_bottom` up to it as `RAM USAGE`, so the
  reported peak is the true peak.
- When the heap is spent, `alloc`, `alloc_zeroed` and `realloc` all panic with "OOM limit of
  heap", and the panic hook halts. None returns null, which would abort without the hook.

## Planning memory per block

A never-freeing allocator makes every growth permanent. The guest's rule is that what the heap
holds for a valid block is bounded by gas, not by how the block is cut into transactions:

- **Pools** are sized by one transaction (at most 2^24 gas, EIP-7825) or a fixed budget, and
  reused by the next. The frame-memory pool holds 603,612 words, 19.3 MB: the most live frame
  memory one transaction can hold (`FRAME_POOL_WORDS`, `crates/evm/src/memory.rs`). The
  transient-storage table holds 2^17 keys in 262,144 slots, 2 MiB (`TRANSIENT_KEYS`,
  `crates/evm/src/state.rs`). The code cache holds 32 MiB (`CODE_CACHE_BUDGET`,
  `crates/evm/src/code.rs`).
- **Accumulators** keep what each transaction adds and are paid for by gas: cold reads, writes,
  receipts, deposits, the block access list.
- **Tables** are index tables over dense entries (`primitives::HashTable`), so a table that
  doubles leaves a slot's width behind for each dead slot, never an entry.
- **Presizes** come from bounds the input cannot inflate. The witness tables are reserved at the
  smaller of their list's length and a bound of 13 node entries a trie path and one code each
  2,000 gas, so the entries a prover adds cannot raise them. The sponge states the witness index
  keeps for full branches are capped at 13,500 entries, under 8 MiB an input.

The EVM's own buffers hold at most about 171.5 MB for a valid 60,000,000-gas block: memory 19,
frames 17, return data 12, code cache 34, indexes 5, scratch 57, transient storage 19.5 and logs 8
(MB). A crafted 200,000,000-gas block can make them hold about 230.5 MB: memory 58, frames 18,
return data 16, code cache 34, indexes 10, scratch 67, transient storage 19.5 and logs 8. The
transient figure is the 2 MiB table plus one transaction's keys, at most 167,773 at 104 bytes
each. The module documentation of `crates/evm/src/frames.rs` derives each of these bounds. See
[crates/evm/README.md](../crates/evm/README.md).

For a valid 60,000,000-gas block, the module documentation of `crates/stateless/src/execution.rs`
adds up those buffers (171.5 MB) and the block's reads, change records (12 MB), the access list
(4.5 MB), receipts (8.6 MB), deposits (2.2 MB), the block diff (2 MB) and the post-state root
(13 MB), out of a heap of about 531 MB. At 200M gas these consumers compete for the same gas, so
a sum of their bounds overstates what one block can hold.

On ZisK, `ZiskCrypto` also allocates two keccak memos when it is built
(`crates/crypto/src/keccak_memo.rs`): 1,703,936 bytes for 20- and 64-byte inputs and 33,554,432
bytes for 32-byte inputs, 35,258,368 bytes in all. The host arm has no memo, so a host run's heap
is that much smaller than the same input's under ZisK.

## The guarantee

**What fits.** Every valid input runs to its output with about 77.75 MiB (81,525,568 bytes) of
the heap to spare, under both schema ids. Valid means all of:

- the spec accepts it;
- its gas limit is at most 200,000,000 (Sepolia's is 199,804,308);
- it has at most 16 withdrawals, the consensus layer's `MAX_WITHDRAWALS_PER_PAYLOAD`
  (withdrawals cost no gas);
- every pre-state code is at most the fork's `MAX_CODE_SIZE`;
- its witness is canonical: the nodes the block's reads and writes walk and the post-state
  root's collapses need, the codes it reads, and the headers BLOCKHASH and the parent link need,
  with duplicates allowed;
- its tries hold secured keys, no node is referenced from two positions of one trie, and every
  path the block walks holds at most 12 nodes;
- its system contracts are the canonical ones.

**What may halt.** An input outside that class gives the spec's 43 bytes when the guest can run
it, and otherwise halts on the out-of-memory panic before `write_output`. It never gives any
other output.

### How to check it

1. The constant-heap tests before execution, on the host:

   ```bash
   cargo test --release -p stateless --test memory_bound
   ```

   They count what the bump allocator would spend on crafted inputs, and they assert it stays
   constant whatever the number and size of transactions, withdrawals and requests. A passing
   run prints `test result: ok. 12 passed`.

2. On ZisK, `ziskemu -X` prints `RAM USAGE` for any input: the bytes from `_heap_bottom` to the
   highest address the allocator handed out. Free heap is the heap's size
   (`_heap_top - _heap_bottom`, both read from the ELF) less that figure.

3. The out-of-memory halt, on ZisK. Build `bin/zisk` with `--features heap-test` (see
   [bin/zisk/README.md](../bin/zisk/README.md#build)) and run it on a one-byte input of `01`,
   `02` or `03`, framed like any other input. Each asks `alloc`, `alloc_zeroed` or `realloc` for
   1 GiB, more than the heap, and each must end in the halt with no output.

## An entry only when the cold charge is paid

A cold account or storage access warms its address or slot, which creates an entry in the state
overlay and the witness caches. If a frame that could not pay the cold charge still left that
entry behind when it failed, a valid 200M-gas block could make over a million such entries at
330 to 600 bytes each with a few gas per child call, none of them paid for.

So an entry that only warms an address or a slot is made only by a frame that holds the access's
cold cost, which it then pays or, if the charge fails, burns. The rule is stated in the module
documentation of `crates/stateless/src/execution.rs`. The thresholds:

| Access | Cold cost a frame must hold |
|---|---|
| Storage slot (SLOAD) | 2,100 |
| Account, BPO2 | 2,600 |
| Account, Amsterdam | 3,000 |
| SSTORE | 2,301, its stipend sentry |

A frame short of the threshold learns whether the access is cold from lookups that add nothing
(`Host::slot_is_warm`, `Host::is_account_warm`), and then fails as out of gas. SSTORE fails
before its lookup (`crates/evm/src/storage.rs`). BPO2 reads some state before its charge: SSTORE
reads the original and current values, and the CALL family and SELFDESTRUCT read their targets,
before the gas and static checks (`forks/bpo2/vm/instructions/storage.py:sstore` and
`system.py` in the spec). Those reads go through `read_before_charge`
(`crates/evm/src/system.rs`), which uses `State::account_uncached` and keeps nothing.

**Why this is the spec's behavior.** The spec adds to the accessed sets before `charge_gas`, and
a failed charge drops them with the child frame: a child's warmed access sets reach its parent
only when it succeeds (the child incorporation in `vm/__init__.py`). So warming only after a
successful charge is unobservable. BPO2's reads before the charge keep their place in the read
order.

**What it guarantees.** A block makes at most one entry for each 2,100 gas its transactions spend
before refunds. That is `g / 2,100` on Amsterdam, whose block gas counts gas before refunds
(EIP-7778), and `1.25 g / 2,100` on BPO2, whose block gas counts it after refunds, each refund at
most a fifth of a transaction's gas.

Pinned by `an_access_whose_charge_fails_leaves_no_entry` (`crates/evm/src/frames.rs`),
`an_access_whose_charge_fails_leaves_the_block_unchanged` (`crates/evm/tests/execution.rs`),
the BPO2 one-gas-short tests in `frames.rs`, and the read-order tests in
`crates/evm/tests/read_order.rs`.

## The panic policy

- **No reachable panic.** Arithmetic and indexing on every input-derived value are checked, and
  recursion has explicit depth bounds. A decode error returns the sentinel; a validation error
  returns false. `crates/stateless/tests/no_panic.rs`,
  `run.rs` and `bpo2.rs` mutate and truncate inputs and assert a result every time.
- **Two deliberate halts.** A failed hint check, which only a dishonest prover reaches
  ([hints.md](hints.md)), and heap exhaustion, which only an input outside the valid class
  reaches. Neither is ever turned into validity false: a false would let a prover prove a valid
  block invalid.
- **The hook halts.** ZisK's default panic path does not halt reliably and the exit code is not
  proven, so `bin/zisk` installs a hook that prints the message and executes ZisK's halt
  (`.word 0xFFFFFFFF`). Only the halt makes a run unprovable. ziskemu reports the halted run as
  failed and exits with a nonzero status. The `panic-test` feature builds a guest that panics on
  every input, to check the hook under ziskemu.
- **Nothing allocates after the output starts.** The 43 bytes are encoded on the stack and written
  once, so an out-of-memory halt can never cut an output short.
- **Emulator panics are avoided, not relied on.** A stack overflow, a misaligned syscall
  parameter block or an fcall past its limits panics ziskemu instead of halting the guest. The
  guest bounds recursion, passes only 8-aligned buffers to syscalls, checks JUMPDEST buffers'
  alignment itself, and refuses MODEXP operands longer than 1,024 bytes before any call.

## Design decisions

- **Bound each block instead of freeing.** A freeing allocator would remove every doubling leftover
  at once. But it costs more per allocation, makes the peak depend on allocation order, and does
  not shrink a pool while it is live. The guest keeps the bump allocator and designs each
  consumer's bound instead.
- **Fixed pools at derived bounds.** The frame pool is sized from the spec's memory cost and the
  63/64 rule for one transaction under EIP-7825's cap, never from a transaction's gas limit. So a
  ladder of cheap transactions with rising limits cannot leave a buffer per rung.
- **A margin, not a fit.** The worst valid block leaves about 77.75 MiB of heap free, a margin
  for what the derived bounds do not cover.
- **A release mechanism kept tested.** The allocator's mark and release could take back what a
  ziskos call allocates inside it, when the call writes its result into a buffer allocated before
  the mark. No path of the release guest needs it, and the `heap-test` guest keeps it tested.

## References

- Spec at `tests-zkevm@v21.0.7`: `vm/__init__.py` (child incorporation), `vm/gas.py:charge_gas`,
  `forks/bpo2/vm/instructions/storage.py:sstore`, `forks/bpo2/vm/instructions/system.py`.
- ZisK at `v1.4.0-alpha`: `ziskbuild/zisk_linker_script.ld`, `core/src/mem.rs`.
- Code: `bin/zisk/src/main.rs` (`mod heap`, the panic hook, the `heap-test` guest),
  `crates/primitives/src/heap.rs`, `crates/stateless/src/execution.rs`,
  `crates/stateless/tests/memory_bound.rs`, `crates/evm/src/{storage,system,frames,memory}.rs`,
  `crates/crypto/src/keccak_memo.rs`, `crates/trie/src/witness.rs`.
- EIPs: 7825 (transaction gas cap), 7778 (block gas before refunds), 2929 (cold access costs),
  2200 (SSTORE's stipend sentry).
- Docs: [bin/zisk/README.md](../bin/zisk/README.md), [data-flow.md](data-flow.md),
  [hints.md](hints.md), [README.md](README.md).
