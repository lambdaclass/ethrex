# The ZisK cost model and how it shaped the code

The guest is optimized for one number: the cost ZisK's emulator reports for a run, `ziskemu -X`'s
`TOTAL`, lower being better. This page explains what ZisK 1.4.0-alpha charges for, with the
prices from its source, and how each charge shaped the code.

The prices come from ZisK `v1.4.0-alpha`: `core/src/zisk_ops_costs.rs` (operations,
precompiles, DMA), `emulator/src/emu_costs.rs` (memory, steps, the base) and
`core/src/frops_regions.rs` (free operations).

## Overview

A ZisK run's cost:

```text
TOTAL       = BASE + MAIN + OPCODES + PRECOMPILES + MEMORY
BASE        = 285,212,672        a constant for every run (ROM_COST + TABLES_COST)
MAIN        = steps × 62         most RISC-V instructions are one step
OPCODES     the per-instruction cost of the operation each step runs
PRECOMPILES the fixed cost of each accelerator call
MEMORY      every memory access, priced by width and alignment, plus image init
VARIABLE    = TOTAL - BASE       what the report prints beside TOTAL
```

BASE is the same for every run, so TOTAL and VARIABLE move together: VARIABLE is TOTAL less the
constant BASE.

Six mechanisms decide where the cost goes:

| Mechanism | What it charges | Section |
|---|---|---|
| Steps | 62 a step plus the operation's cost | [Steps](#steps-and-operations) |
| Precompile syscalls | a fixed cost a call, plus its memory | [Precompiles](#precompile-syscalls) |
| DMA | `memcpy`, `memcmp`, `memset` as accelerated operations | [DMA](#dma) |
| Memory | aligned 8-byte accesses cheap, narrow and crossing ones dear | [Memory](#memory-accesses) |
| FROPS | some operations free, depending on their operand values | [FROPS](#frops) |
| pc-relative constants | an `auipc` + `addi` pair free or paid, depending on layout | [pc-relative](#pc-relative-constants-and-the-12-bit-offset) |

## How to measure

1. Build the release ELF as [bin/zisk/README.md](../bin/zisk/README.md#build) shows. Two sets
   of flags shape it. `.cargo/config.toml` sets, for the ZisK target,
   `-C target-feature=+unaligned-scalar-mem` ([Memory](#memory-accesses)) and a set of LLVM
   inlining and scan thresholds. The build recipe's `RUSTFLAGS` also disable LLVM's tail
   merging (`-C llvm-args=-enable-tail-merge=false`, [Steps](#steps-and-operations)).

2. Frame the input (a little-endian u64 length, then the bytes, then zero padding to a multiple
   of 8) and run it with the full report:

   ```bash
   ziskemu -e <elf> -i <framed input> -X
   ```

   The report has STEPS, the cost distribution (MAIN, OPCODES, PRECOMPILES, MEMORY, VARIABLE,
   BASE, TOTAL), FROPS, RAM and ROM usage, cost by opcode and by precompile, and the top
   functions. Add `--mem-full-stats` for memory cost by access type, or `--log-costly-unaligned`
   for every word-crossing access with its pc. An input over 128 MiB needs a larger
   `--max-input-mem`, in bytes.

3. To see which parts of the guest cost what, build `bin/zisk` with `--features profiling`. It
   adds ziskos profile tags around each stage of the run and each precompile, which the `-X`
   report aggregates. Such an ELF cannot be proved.

ziskemu runs on Linux x86-64 only.

### Example

The prices below are enough to cost small operations by hand. With aligned memory at 11 a read
and 18 a write, and 62 a step:

| Operation | Computation | Cost |
|---|---|---|
| One keccak-f permutation | 41,513 + 25 × 11 + 25 × 18 + 62 | 42,300 |
| One `arith256_mod` | 864 + 21 × 11 + 4 × 18 + 62 | 1,229, plus writing its parameter block |
| A 1 KiB aligned copy by DMA | 63 + 16 × 67 + 128 × (11 + 18) | 4,847, plus the call's few steps |

The keccak-f figure is about 311 per input byte of keccak256 from the permutation alone (136
bytes a block), which is why the guest keeps a memo of short hashes (see
[Precompiles](#precompile-syscalls)). The DMA copy is under 5 a byte. A copy loop pays at least
a step (62) for each load, store and branch it runs, so copying word by word costs several times
as much, and byte by byte dozens of times as much.

## Steps and operations

Each ZisK instruction is a step, 62 in MAIN, plus its operation's cost. Most RISC-V instructions
become one ZisK instruction. A CSR read-modify-write and the DMA and JUMPDEST call patterns
expand to a few.

| Operation class | Examples | Cost |
|---|---|---|
| Internal | moves, `ld`, `lbu`, `lhu`, `lwu`, every store | 0 |
| Add | `add`, `addi` | 21, or 12 in an `add_hi` shape |
| Binary | compares, branches, `and`, `or`, `xor`, `sub`, `addw`, `sh1add`..`sh3add` | 55 |
| Extension | shifts, sign extension (so `lb`, `lh`, `lw` add 55), `clz`, rotates | 55 |
| Arith | `mul`, `div`, `rem` | 97 |

An `add_hi` shape is an `add` whose first operand and result fit in 32 bits and whose second
operand's high half is all zeros or all ones (`BINARY_ADD_HI_COST`). A pc-relative add has that
shape. Registers are free. So the lever is RISC-V instructions per EVM opcode, and loads and
stores are cheaper than arithmetic once their memory access is aligned. A compare and branch
costs a step and an operation, 117.

How it shaped the code:

- **Threaded dispatch** (`crates/evm/src/interpreter/threaded.rs`). There is one handler per
  hot opcode and per frequent opcode pair. Each ends by handing over to the next handler,
  looked up in a 65,536-entry table keyed by the next two code bytes. The interpreter's state
  stays in argument registers (a0 to a6). On ZisK the hand-off is `become`, a guaranteed tail
  call: a jump, so a run of any length takes no stack and no shared dispatch block.
- **No branch per constant-cost opcode.** A constant gas cost is subtracted, and its sign is
  tested only at the next checkpoint (a jump, a variable-cost opcode, STOP), so the hot arms do
  not branch.
- **Tail merging off.** LLVM folds identical tails of different blocks into one shared block,
  which costs a jump where they join. In the interpreter it folds the opcode arms' tails, which
  adds steps to the hottest opcodes. The build disables it for the whole ELF, at the price of a
  larger `.text`.
- **Rare paths out of line, so the hot path saves no registers.** A function saves each
  callee-saved register it uses with a store on entry and a load on exit, on every call, even
  when only a rare branch needs it. So rare work lives in `#[cold]` functions. For example,
  `primitives::chunks::Chunks::push` allocates a new chunk in its own `push_growing`.
- **The borrow after the dispatch.** `KeccakMemo::hash` (`crates/crypto/src/keccak_memo.rs`)
  looks at the input's length before it borrows the memo, and each memo length has its own
  `#[inline(never)]` function. Most inputs (witness nodes, codes) have lengths the memo never
  holds, and they pay neither the borrow nor a lookup's frame.
- **Small readers in line.** An out-of-line RLP reader stores its cursor, returns its result
  through memory and saves the return address, which can cost more than the parse around it.
  `primitives::rlp`'s readers are `#[inline(always)]`.
- **Bookkeeping written out.** secp256k1 recovery's `double_mul`
  (`crates/crypto/src/secp256k1.rs`) writes its positions out, one block each. A position costs
  a doubling, one load of both table entries and a branch, without a loop's flag, bitmap and
  counter.
- **Zero-extending loads.** An `lb` costs an extension operation (55) more than an `lbu`.
  secp256k1 recovery's schedule holds `u64` entries and `i64` digits, loaded as whole words.

## Precompile syscalls

An accelerator call costs one step, a fixed operation cost, and its memory traffic billed as
aligned 8-byte accesses:

| Syscall | Fixed cost |
|---|---|
| `keccak_f` (one permutation) | 41,513 |
| `sha256_f` (one compression) | 8,784 |
| `arith256`, `arith256_mod` | 864 |
| secp256k1 add and double | 1,152 |
| secp256r1 add and double | 1,440 |
| BN254 curve and Fp2 operations | 1,248 |
| `arith384_mod`, BLS12-381 curve and Fp2 operations | 1,920 |
| `blake2b` (one round) | 1,864 |
| `add256` | 104 |
| JUMPDEST bitmap | 33 per 8 bytes of code |

The fixed cost is paid whatever surrounds the call, so the wins are in the glue: the parameter
blocks, the copies and the format conversions around each call. ziskos's `zkvm_*` wrappers are
general and copy, so the guest calls the raw syscalls where the glue dominates. ZisK 1.4.0 also
has a library of assembly routines (`ziskasm/zisklib`) and inline u256 zkvmcalls with less glue
than ziskos's Rust exports. The guest runs them where they cost less, and only those that ask no
hint: a library routine that ends the run normally after a failed hint check is not used
([hints.md](hints.md)).

How it shaped the code:

- **keccak256 on the guest's own sponge below 192 bytes** (`crates/crypto/src/parts.rs`). The
  first block is copied into the zero state in one DMA operation instead of 17 loads, XORs and
  stores. A later block that is not 8-aligned is copied to an aligned buffer before its words
  are read. The padded last block XORs only the words up to its padding byte. The block loop is
  out of line, so a message shorter than a block does not pay for its registers. A memo in front
  answers repeated 20-, 32- and 64-byte inputs, after comparing every word: keys and salts are
  prover-chosen, so a memo keyed on anything less could be made to answer with the wrong hash.
- **keccak256 from 192 bytes on ZisK's routine** (`KECCAK_ROUTINE_MIN_LEN` in
  `crates/crypto/src/zisk.rs`). zisklib's `zkvm_keccak256` XORs each block after the first in
  two steps a word, where the sponge loads, XORs and stores. Its setup costs more, so the sponge
  keeps every message under one block and a 56-byte tail. A message that does not start on a
  word (most witness nodes, hashed in place) is first copied to an aligned buffer with one DMA
  copy, which costs less than the routine's misaligned reads.
- **SHA-256 on ZisK's routine at every length.** zisklib's `zkvm_sha256` sets up for less than
  ziskos's Rust export and copies each block with DMA.
- **SSZ nodes as one 64-byte block.** `sha256_pair` hashes two sibling nodes where they lie: two
  compressions and no copies, instead of `zkvm_sha256`'s padding and copies
  ([crates/ssz/README.md](../crates/ssz/README.md)).
- **MODEXP on the modular syscalls.** A modulus below 2^384 takes one `arith256_mod` or
  `arith384_mod` per square or multiply (`crates/crypto/src/modexp384.rs`). A longer one takes
  `arith256`, `add256` and a checked division hint (`crates/crypto/src/modexp_long.rs`), with
  every buffer in a scratch kept from call to call, so nothing is allocated per call.
- **Pairings and KZG on in-place Fp2 operations.** The guest runs its own Miller loops and final
  exponentiations over the field syscalls, with checked inverse hints ([hints.md](hints.md)).
  KZG's two G2 points are constants, so their Miller-loop lines are precomputed tables
  (`crates/crypto/src/kzg_lines.rs`).
- **1.4.0's own primitives.** BLAKE2F's rounds run as one chained syscall that passes the state
  between rounds without memory (`syscall_blake2b_rounds_chain`). The hot 256-bit opcodes run on
  the inline u256 zkvmcalls, written in place over the stack slot. ECADD, ECMUL, G1ADD and G1MSM
  run on zisklib's routines. See [crates/crypto/README.md](../crates/crypto/README.md) and
  [crates/evm/README.md](../crates/evm/README.md).

## DMA

`memcpy`, `memmove`, `memcmp` and `memset` are strong symbols in ziskos that call ZisK's DMA
operations, so every compiler-generated copy, compare and fill is accelerated:

| Operation | Fixed | Loop, same alignment | Loop, different alignment |
|---|---|---|---|
| `memcpy` | 63, plus 104 a partial word | 67 per 8 words | 42 a word |
| `memcmp` | 63, plus 104 a partial word | 50 per 4 words | 42 a word |
| `memset` | 63, plus 104 a partial word | 35 per 8 words | none |
| input copy | 63, plus 104 a partial word | 77 per 4 words | none |

"Same alignment" means the two pointers have the same offset within a word
(`core/src/operations/dma_memcpy.rs`). Memory traffic comes on top. Below about 16 bytes the
fixed cost can exceed a few inline loads and stores.

How it shaped the code:

- **No zeroing of what is written anyway.** Zeroing a buffer is a DMA `memset`, so buffers that
  are written before they are read stay uninitialized. Examples are the SSZ merkleizer's
  frontier (`crates/ssz/src/merkle.rs`), secp256k1 recovery's R tables, and the output of the
  keccak and SHA-256 routines. Each is a `MaybeUninit` with an argument that every read is of a
  written value.
- **Fresh zeroed memory is free.** ZisK's RAM starts zeroed, and the bump allocator's
  `alloc_zeroed` clears only memory below its high-water mark. So an allocation that lowers to
  `alloc_zeroed` costs no fill. `vec![0; n]` does; `vec![[0u64; N]; n]` does only for arrays of
  at most 16 elements, which the keccak memo's tables assert.
- **Aligned sources.** Destinations are usually 8-aligned, so a copy or compare from a source
  that does not start on a word runs the different-alignment loop, 42 a word against 67 per 8
  words. So the constants hot paths copy or compare live in an `Aligned<T>` static
  (`crates/primitives/src/lib.rs`).
- **Bytecode is copied once** into an 8-aligned, padded buffer per executed code per block. The
  interpreter's word reads are then aligned, and the JUMPDEST syscall, which needs 8-aligned
  buffers, can run on it.

## Memory accesses

Every access is priced by width and alignment. The table follows from `emu_costs.rs`: an aligned
read costs 11 and an aligned write 18, and narrow or crossing accesses add a fixed alignment cost
and the extra word accesses they need.

| Access | Read | Write |
|---|---|---|
| 8 bytes, aligned | 11 | 18 |
| 1 byte | 36 | 61 |
| 2 or 4 bytes inside one word | 111 | 179 |
| 2, 4 or 8 bytes crossing a word | 172 | 308 |

Reads from the input region cost 29 for an aligned word, and from ROM 11. ZisK counts every
access narrower than 8 bytes as "unaligned", even an aligned `u32` load. Against an aligned read,
a narrow read costs 10 times as much and a crossing one 15.6 times.

How it shaped the code:

- **`+unaligned-scalar-mem` is mandatory.** Without it the compiler turns every
  `u64::from_le_bytes` over a byte slice into eight byte loads, 288 against one access of 11 to
  172. `.cargo/config.toml` sets it for the ZisK target.
- **8-aligned hot types.** `B256` is `#[repr(C, align(8))]`, and hash-table entries put the key
  first, so hashes are read with aligned word loads
  ([crates/primitives/README.md](../crates/primitives/README.md)).
- **Word-sized tables.** secp256k1 recovery's schedule holds a position's two R-table entries in
  one `u64` and u1's digits as `i64`.
- **Byte loads for short immediates.** PUSH1 to PUSH4 assemble their limbs with byte loads,
  while wider PUSHes read whole words. A byte read costs 36 where a word-crossing word read costs
  172, and PUSH1 is the most frequent opcode.

## FROPS

Some operations are free. When an operation's operands fall in fixed lookup tables, ZisK charges
the step but not the operation's cost, and reports the operation separately as a FROP, outside
`TOTAL`. The tables are in ZisK's `core/src/frops_regions.rs`.

The case that matters most for the guest is `add`. An `add` is free when:

- its first operand is 8-aligned in `[0xA03F1000, 0xA03FF000)`, 4 KiB to 60 KiB below the
  stack's top (`0xA0400000`), and its second is below 2,113;
- its first operand is 8-aligned in `[0xA042F000, 0xA0431000)`, and its second is from 40 to
  216. This window spans the end of ZisK's reserved output area and the first 4 KiB of the
  guest's statics (`.data` starts at `0xA0430000`);
- its first operand is 8-aligned in `[0xBFFEF000, 0xBFFF0000)` and its second is 8;
- or its first operand is below 4,013 and its second below 69.

Stack-pointer-relative address computations near the stack's top are free. So the cost of a hot
function depends on how deep in the stack it runs, and a change to one function's frame size can
move the cost of everything it calls. Which statics land in the statics window depends on the
layout.

Other operations have small-value tables too. For example, `srl` is free when its first operand
is below 24,576 and its second below 64. So shifting a small masked value can be free where the
same shift of a full hash word is paid, at the same instruction count.

The guest never pads code or frames to land in a window. Where a cost depends on layout, the fix
is to remove the dependence, as the next section shows, or to accept the drift.

## pc-relative constants and the 12-bit offset

A `static`, or a `const` with an address, is reached with `auipc` (the pc's upper bits) and
`addi` (the low 12 bits). ZisK runs an `addi` whose immediate is zero as a free copy, and any
other as an add (21, or 12 in an `add_hi` shape). The immediate is zero only when the target's
low 12 bits equal the `auipc`'s own pc's. So whether a hot constant costs anything depends on
where the linker happens to put code and data. Aligning the constant to 4,096 bytes does not
help, since the pc's low bits move too.

A pair that reaches a static has a second lottery, from the statics window of [FROPS](#frops).
The pair's add is free when its first operand, the `auipc`'s result, is 8-aligned in the window
and its second, the `addi`'s immediate, is from 40 to 216. Otherwise it costs 12. The `auipc`'s
result keeps the pc's low bits, and the immediate is the target less that result, so both halves
move with the code. A change anywhere that moves a hot pair moves its cost.

How it shaped the code: hot constants are read through a register the code already holds, one
`addi` from a struct, or through a constant slot, never pc-relative.

- `evm::state::State` holds references to the empty code hash and the empty account, both in
  one static (`EMPTY_ACCOUNT_HOME`). Calls and frame setup compare with them through `State`.
- `trie::Tries` keeps its own copy of the empty-trie root (`empty_root`), which every decode
  and storage read compares with.
- The SHA-256 constants reach the SSZ merkleizer through a field (`Merkleizer::sha256` in
  `crates/ssz/src/merkle.rs`).
- The EVM division hint's block, MOD's and SMOD's `arith256_mod` block, and MODEXP's long-path
  scratch are reached through their addresses in constant slots: `HINT_ADDRESS` and
  `REDUCE_ADDRESS` in `crates/evm/src/arith.rs`, `LONG_MODEXP_ADDRESS` in
  `crates/crypto/src/zisk.rs`. An `auipc` and an `ld` cost the same wherever the code sits. The
  division hint's product block is then a fixed offset from the loaded address.
- secp256k1 recovery's `double_mul` takes the G-table addresses once a recovery, through
  `core::hint::black_box`, instead of forming them at every use.

The same rule has a second half. A RISC-V load or store reaches 2,047 bytes from its base
register, and a field past that costs an extra instruction to form its address. So:

- Hot structs keep their hot fields within 2,047 bytes, and `const` asserts check it: the
  merkleizer's `sha256` field in `crates/ssz/src/merkle.rs`, and `WitnessState::EMPTY_ROOT_END`
  in `crates/trie/src/state.rs`, which `crates/evm/src/state.rs` asserts against its own layout.
- Large or rarely used fields are boxed to stay out of the way: the hash table's spare value
  (`Option<Box<V>>`) and the witness state's root (`Box<B256>`).

## Design decisions

- **Cost-driven paths never change outputs.** They give the same outputs and stages as their
  tested reference paths.
- **ZisK-only mechanisms are fair game, behind a boundary.** Everything ZisK-specific is behind
  the `Crypto` trait or a ZisK `cfg`, with a host arm tested against it, so another zkVM gets its
  own arm.
- **No tuning to a layout lottery.** Where a cost depends on layout (pc-relative sites, FROPS),
  the fix is to remove the dependence (a register-reachable home or a constant slot) or to accept
  the drift. The guest never pads code until the layout happens to win.

## Invariants

- The threaded interpreter's hand-offs are `become` on ZisK, so a handler cannot turn into a
  call that grows the stack.
- The ZisK arms of `crypto` and of `evm`'s `arith` also compile on the host under `cfg(test)`,
  against models of the syscalls, so the tests check that both arms agree.
- `bin/zisk`'s `guest_zisk_jump_dest` refuses buffers that are not 8-aligned, since the emulator
  only debug-asserts the alignment and a misaligned call cannot be proved.

## References

- ZisK at `v1.4.0-alpha`: `core/src/zisk_ops_costs.rs`, `core/src/zisk_ops.rs`,
  `emulator/src/emu_costs.rs`, `emulator/src/stats/mem_operations_stats.rs`,
  `core/src/frops_regions.rs`, `state-machines/binary/src/binary_basic_frops.rs`,
  `ziskbuild/zisk_linker_script.ld`.
- Code: `crates/evm/src/interpreter/threaded.rs`, `crates/evm/src/arith.rs`,
  `crates/crypto/src/{zisk,parts,keccak_memo,secp256k1,modexp384,modexp_long,kzg_lines}.rs`,
  `crates/ssz/src/merkle.rs`, `crates/primitives/src/{lib,chunks,hash_table}.rs`,
  `crates/trie/src/{decode,state}.rs`, `.cargo/config.toml`.
- Docs: [hints.md](hints.md), [memory-and-errors.md](memory-and-errors.md), [README.md](README.md).
