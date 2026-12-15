# evm

The EVM of the stateless guest: the interpreter for one frame, the frame stack that runs a
transaction's calls and creates, the state overlay over the witness, gas, the precompiles' routing
into `crypto`, and the block access list (EIP-7928). It runs two forks, Amsterdam and BPO2.

Sections 1 to 3 describe the crate and its design. Section 4 states what the crate guarantees,
where each guarantee is enforced, and which tests pin it.
[`docs/zisk-cost-model.md`](../../docs/zisk-cost-model.md) explains what ZisK charges and why that
shapes the code.

## 1. Overview

### What it does

The crate follows the execution specs' Amsterdam fork at `tests-zkevm@v21.0.7`
(`src/ethereum/forks/amsterdam/`: `fork.py`, `vm/interpreter.py`, `vm/instructions/`,
`vm/gas.py`, `state_tracker.py`, `block_access_lists.py`) and, for mainnet, the BPO2 fork
(`src/ethereum/forks/bpo2/`). Given a transaction and the state, it decides admission, runs the
transaction's frames, settles gas and commits the result into an overlay. At the end of the block
the overlay gives the block diff, which `trie` turns into the post-state root, and the block access
list.

Every opcode keeps its spec function's order of pops, checks, state reads and charges. The order
matters: the witness must hold exactly the reads the spec makes, and the block access list records
them.

### Where it sits

```text
stateless (crates/stateless)
  State::new(WitnessState, accounts, slots)           the overlay over the witness
  per system call:  process_system_transaction
  per transaction:  process_transaction(raw, index)
        |
evm
  execution.rs   admission, top frame, settlement
  frames.rs      the frame stack: one loop runs every frame of the transaction
  interpreter    one frame's opcodes (threaded handlers)
  state.rs       accounts, slots, journal, transient storage, diff, BAL records
        |   overlay misses                     precompiles
trie: WitnessState                         crypto: Crypto trait
        |
end of block: State::post_state_root, State::block_access_list
```

[`docs/data-flow.md`](../../docs/data-flow.md) has the whole run from input to output.

### Modules

| Module | What it holds | Spec |
|---|---|---|
| `execution` | Transaction admission, top frame, settlement, system calls | `fork.py`, `transactions.py`, `vm/interpreter.py` |
| `frames` | The frame stack, calls made in place | `vm/interpreter.py` `process_call`, `process_create` |
| `interpreter` | One frame: `Frame`, `Host`, `Halt`, the threaded handlers | `vm/interpreter.py` loop, `vm/instructions/` |
| `arith`, `bitwise`, `memory`, `code` | Word arithmetic, shifts, frame memory, code and JUMPDEST bitmap | `vm/instructions/`, `vm/memory.py`, `vm/runtime.py` |
| `environment`, `storage`, `system`, `logs` | Environment, storage, call and log opcodes | `vm/instructions/` |
| `gas` | The frame's gas meter, intrinsic cost, settlement | `vm/gas.py`, `transactions.py` |
| `state` | The overlay, journal, block diff and BAL records | `state_tracker.py` |
| `bal`, `bal_order` | The block access list's encoding and ordering | `block_access_lists.py` |
| `precompiles` | The 18 precompiles' gas, checks and outputs | `vm/precompiled_contracts/` |
| `delegation`, `transaction` | EIP-7702 delegations; transaction decoding and signers | `vm/eoa_delegation.py`, `transactions.py` |
| `fork` | `Fork`, `Amsterdam`, `Bpo2`, test-only `Osaka` | per-fork constants |
| `test_vector` | The evm-test vector format (state tests and bare frames) | none |

`frames`, `bitwise`, `system` and `bal_order` are private. The crate is `no_std` with `alloc`. It
depends on `primitives`, `crypto` and `trie`.

Features:

- `add256-inplace`: ADD and SUB on ZisK's inline u256 zkvmcalls, written over the result's stack
  slot, instead of plain limbs. `bin/zisk` turns it on by default.
- `profiling`: ZisK profile tags per component and per precompile (`crypto`'s `profiling`).

## 2. How to use and test it

### Steps

To run one frame of bytecode with no state around it:

1. Prepare the code: `Code::new(&bytes)` copies it into a padded buffer and builds its JUMPDEST
   bitmap.
2. Take buffers from a pool: `Pool::default().take()`.
3. Make the frame: `Frame::new(&code, gas, buffers)`.
4. Run it under a fork: `frame.run::<Amsterdam>()` returns a `Halt`. Read `frame.stack()`,
   `frame.gas_left()` and `frame.output()`.

To run transactions, `crates/stateless/src/execution.rs` builds a `State` over the witness, calls
`process_system_transaction` and `process_transaction` for each, then
`State::block_access_list` and `State::post_state_root`
([`crates/stateless/README.md`](../stateless/README.md)).

### Run the tests

```bash
cargo test --release -p evm
```

To run one area at a time:

| Command | What it checks |
|---|---|
| `cargo test --release -p evm --test opcodes` | Every arithmetic, comparison and bitwise opcode on big-integer vectors; stack, memory and flow opcodes |
| `cargo test --release -p evm --test calls` | Gas a child gets, return data, deployments, self-destructs, static frames |
| `cargo test --release -p evm --test read_order` | Where SSTORE, the CALL family and SELFDESTRUCT read state, per fork |
| `cargo test --release -p evm --test execution` | State tests run to the fixture's root, logs hash and rejected flag; SLOAD and SSTORE read points |
| `cargo test --release -p evm --test fixture_vectors` | `test_vector::run` on state-test inputs against the roots their fixtures commit to |
| `cargo test --release -p evm --test environment` | Environment, block, KECCAK256 and LOG opcodes on a frame with state |
| `cargo test --release -p evm --test system_calls` | The warm sets a system call starts with, per fork |
| `cargo test --release -p evm --test precompiles` | Every precompile vector's output, exception and charge against the spec |
| `cargo test --release -p evm --test memory_bound` | Transient storage, call chains and creates spend bounded heap |
| `cargo test --release -p evm threaded` | The threaded handlers against the reference loop |
| `cargo test --release -p evm --lib arith` | Both arms of the word arithmetic against the spec over either operand, a lying division hint, EXP's series |

`tests/opcodes.rs` reads its vectors from `crates/primitives/tests/data/u256.json`.

### A working example

This program runs `PUSH1 1, PUSH1 2, ADD, STOP` (9 gas) on a bare frame, once with ample gas and
once with 8. It runs from a scratch crate that depends on `evm`:

```rust
use evm::code::Code;
use evm::fork::Amsterdam;
use evm::interpreter::{Frame, Pool};

fn main() {
    // PUSH1 1, PUSH1 2, ADD, STOP: 3 + 3 + 3 + 0 gas.
    let code = Code::new(&[0x60, 0x01, 0x60, 0x02, 0x01, 0x00]);
    let mut pool = Pool::default();
    for gas in [100, 8] {
        let mut frame = Frame::new(&code, gas, pool.take());
        let halt = frame.run::<Amsterdam>();
        println!(
            "gas {gas}: {halt:?}, stack {:?}, gas left {}",
            frame.stack(),
            frame.gas_left()
        );
        pool.give(frame.into_buffers());
    }
}
```

Run with `cargo run --release`, it prints:

```text
gas 100: Stop, stack [[3, 0, 0, 0]], gas left 91
gas 8: Exception(OutOfGas), stack [[3, 0, 0, 0]], gas left 0
```

A stack word is four `u64` limbs, the least significant first. The second run shows the deferred
gas check (section 3, "Gas"): ADD's constant cost is subtracted without a test, which leaves the
counter at -1. Nothing between ADD and STOP is a checkpoint, so ADD's body runs in debt and the
frame halts as out of gas at STOP's checkpoint. The `[3, 0, 0, 0]` left on this bare frame's stack
is the dead frame's: inside a transaction, the frame stack settles an exceptional halt by consuming
all the frame's gas and returning no output (`settle` in `src/frames.rs`), so the caller and the
transaction see only `OutOfGas` and empty return data.

## 3. Design

### One transaction's path

```mermaid
sequenceDiagram
    participant SL as stateless
    participant EX as execution.rs
    participant FR as frames.rs
    participant IN as interpreter
    participant ST as State overlay
    participant WS as trie WitnessState
    participant CR as crypto
    SL->>EX: process_transaction for raw transaction i
    EX->>EX: decode, chain id, check_transaction
    EX->>ST: update_sender_state, nonce and prepaid gas
    EX->>FR: process_top_level, then frames run
    FR->>IN: run_with on the top frame's slot
    loop every opcode
        IN->>IN: handler hands over to the next handler
    end
    IN->>ST: SLOAD in line, SSTORE and BALANCE through the cold table
    ST->>WS: first read of an account or a slot
    IN->>CR: precompile call made in place by the CALL handler
    IN-->>FR: Halt Child, for a child that runs code
    FR->>IN: the child runs in the next depth's slot
    IN-->>FR: Stop, Return, Revert or an exception
    FR-->>EX: settled meter and halt
    EX->>ST: settle gas, pay the fee recipient, delete scheduled accounts
    EX->>ST: commit_transaction, one journal walk: BAL records and diff order
```

`process_transaction` (`src/execution.rs`) rejects a transaction before its first write, so a
rejected transaction leaves the state as it found it.

Each transaction's bytes are decoded twice. `stateless` first checks the payload's blob versioned
hashes with `decode_blob_hashes`, then `process_transaction` decodes the transaction with
`decode_transaction` (both in `src/transaction.rs`). Both run one `#[inline(always)]` body,
`decode`, so they accept and refuse the same bytes. The first keeps only the blob hashes, and
inlined there the decoder never builds the other fields; `decode_transaction` stays out of line.
`the_blob_hash_pass_decides_every_input_as_decode_transaction_does` pins the two against each
other on generated transactions.

### The interpreter: threaded dispatch

One handler per hot opcode, each a function of its own, ends by dispatching the next opcode itself
(`src/interpreter/threaded.rs`). There is no shared dispatch loop.

- **The run's state lives in seven argument registers** (RISC-V `a0` to `a6`): the frame, `ip` at
  the opcode, `top` at the top stack item, the signed gas counter, the stack's first and last slots,
  and the handler table. The frame's host and code start are fields `drive` sets, so they take no
  register.
- **The dispatch key is two bytes**: the opcode and the byte after it, read as one little-endian
  `u16` (`pair_at`; an `lhu` on ZisK). The key indexes a table of 65,536 handlers per fork and host
  (`Table::OPS`). Dispatch is four instructions: `lhu`, `sh3add`, `ld`, `jr`.
- **The hand-off is a guaranteed tail call.** On ZisK a handler ends with `become`, a jump, so a run
  of any length takes no stack. The host builds on stable Rust, which has no `become`: there a
  handler returns the next handler and `Frame::drive` loops over them (a trampoline). The two
  differ only in the `tail!` and `halt!` macros.
- **One text, two loops.** Every in-line opcode's body is written once, as an `op!` arm of
  `define_ops!` (`src/interpreter.rs`). The threaded handlers expand it, and so does a reference
  `match` loop (`run_dispatch`, test-only) that the tests compare the handlers with.

Why: with one loop and one dispatch block, LLVM allocates registers for every arm at once, so a
call site in one arm (DIV's, MOD's) makes every arm shuffle registers around it, and adding or
removing an arm moves the cost of unrelated ones. A function per handler is allocated for its own
body alone.

### Fused pairs

About 300 frequent opcode pairs have a handler of their own that runs both opcodes' arms in
sequence: their key's entry in the table points at the pair handler instead of the first opcode's.
None starts with PUSH1, whose followers the PUSH shapes handle (below). Some of them continue in a
loop while the same opcode, or the same two in turn, follow (`after!`, for example DUP2 SLT). Pairs
that involve environment opcodes, which run in line only on a host with state, exist only there.

A fused handler runs the same instructions as its two opcodes one after the other, so gas, each
opcode's own stack checks, every exception and the `pc` of a fault in the second opcode are what
they would be unfused. What it saves is one dispatch per pair.

### PUSH shapes

A PUSH1 or PUSH2 tests the opcodes after its immediate for a few short shapes and runs them with the
pushed value kept out of the stack: PUSHn dest JUMP and PUSHn dest JUMPI; the gas test PUSH2 x GAS
LT PUSH1 y JUMPI; PUSH2 x POP PUSH1 y JUMP; and a few comparison, arithmetic, shift and memory
shapes. A shape charges its opcodes' gas in the same order, halts where they would halt, and leaves
the stack and `ip` as they leave them; it runs only from a stack and a gas counter on which none of
its opcodes can halt before its jump's own test. Each test costs every PUSH that runs alone after
it, so a handler tests only for the shapes that its followers commonly form. A gas-burning loop (the
gas test, then `PUSH1 1 ADD PUSH2 z POP PUSH1 L JUMP` back to the test) runs whole iterations at a
time while none can halt and the loop does not exit, then finishes opcode by opcode (`gas_loop!`).

### Fast, grow and full handlers

The handler arguments are caller-saved registers. A handler that calls a function must save them
for the call, on every path, which would cost every execution of the opcode. So the handlers in the
table keep calls off their common paths; KECCAK256's and SLOAD's are the exceptions, since the hash
and the host's slot lookup are calls on every path they run in line. The in-line opcodes that
sometimes must call (MLOAD, MSTORE, MSTORE8, CALLDATACOPY, CODECOPY, RETURNDATACOPY and MCOPY, to
grow memory) do it by starting over in another handler:

| Handler | Runs | On the hard case |
|---|---|---|
| fast (in the table) | The common case in line: an access inside memory | Jumps to the grow or full handler |
| grow (`op_*_grow`) | Grows memory in line while the buffer has room (`Memory::grow_within`) | Jumps to the full handler |
| full (`op_*_full`) | The whole arm, saving the registers in the frame around each call | Nothing left |

An opcode that may escape records its entry registers first (`begin!`), and nothing is written
before an escape point, so the handler it jumps to starts the opcode over with its whole effect. A
case an in-line arm leaves entirely (CALLDATALOAD of a word that straddles the calldata's end, a
copy of 2^32 bytes or more, a RETURNDATACOPY range past the return data) starts over in the
opcode's cold handler (`slow!`).

DIV, SDIV, MOD and SMOD reach ZisK through CSR writes on static parameter blocks, with no call, so
their fast handlers run every case ("Word arithmetic on ZisK", below).

### Cold handlers

Every other byte has its own instance of `Frame::op_cold::<OP>`: a gas checkpoint, the registers
saved into the frame, a call to the opcode's out-of-line handler from a per-fork table, and the
registers reloaded. The cold table (`cold_table`, `src/interpreter.rs`) holds:

- `InvalidOpcode` for every byte the fork does not define;
- `Unsupported` for a state opcode on a host without state (a bare frame);
- the state, account-reading, call, create and log opcodes, BLOCKHASH, EXP, RETURN and REVERT,
  and the slow bodies of the in-line opcodes.

**Fast paths in the out-of-line handlers.** The out-of-line handlers of KECCAK256, RETURN and
REVERT, the three copies, CALLDATALOAD, MSTORE8 and MCOPY first try a fast path on the frame
(`Frame::fast_*`) and fall back to the general body (`*_slow`, `#[cold]` and `#[inline(never)]`)
only when it declines: a size or offset at or past 2^32, a charge the gas does not cover, a return
data range past its end, a CALLDATALOAD word not wholly inside the calldata, an MSTORE8 past the
memory's end. The fast path is safe Rust over disjoint borrows of the frame's fields, and keeping
the general bodies out of line keeps their registers out of it. A copy picks its source by a
`CopySource` tag after the memory grows, since calldata that lies in the caller's memory moves
when that buffer is reallocated. MSTORE8, the copies, CALLDATALOAD, MCOPY and KECCAK256 also run
in line, and leave to the out-of-line handler only the cases its fast path declines; RETURN and
REVERT take their fast paths on every execution.

### Opcodes run in line

STOP, arithmetic but EXP (SIGNEXTEND included), comparisons, bitwise and shift opcodes, CLZ,
PUSH0 to PUSH32, DUP, SWAP, DUPN, SWAPN and EXCHANGE (Amsterdam), POP, MLOAD, MSTORE, MSTORE8,
JUMP, JUMPI, PC, MSIZE, GAS, JUMPDEST, the size opcodes, the three copies and MCOPY
(`Table::SINGLE`). On a host with state, also KECCAK256, ADDRESS, ORIGIN, CALLER, CALLVALUE,
CALLDATALOAD, GASPRICE, COINBASE, TIMESTAMP, NUMBER, PREVRANDAO, GASLIMIT, CHAINID, SELFBALANCE,
BASEFEE, BLOBHASH, BLOBBASEFEE, SLOTNUM (Amsterdam), TLOAD, TSTORE and SLOAD. A trip through the
cold table saves and reloads the registers and makes a call, which costs more than these opcodes'
bodies.

- **BLOBBASEFEE** charges, prices the blob gas, then pushes, in `environment.py`'s order: a blob
  gas price past 2^256 makes the block invalid only after a gas checkpoint, so a frame short of the
  2 gas is out of gas instead, and before the push, so a full stack does not turn it into a stack
  overflow.
- **MCOPY** copies with `core::ptr::copy` on ranges it checks lie in the memory, not with
  `copy_within`, which stays an out-of-line call and would make the handler save its registers on
  every path, a copy of size 0 included.
- **KECCAK256** hashes an empty range, at any offset, or one that already lies inside the memory,
  after a tested charge, and leaves a range that grows the memory and operands past 64 bits to the
  cold handler. The empty range's hash is a constant (`KECCAK_EMPTY_WORD`), pushed without a call.
  The host's `keccak256` goes through `Crypto::keccak256_opcode`, which the ZisK backend memoizes
  for short inputs ([`crates/crypto/README.md`](../crypto/README.md)).
- **SLOAD.** A frame that holds a cold access's 2,100 gas looks the slot up once with `Host::slot`.
  A slot the host answers as warm in the running transaction and read before
  (`Host::warm_storage_at`; for the state, `State::warm_storage_at`) costs the warm charge and its
  value, with no other host call: its warmth and read flag need no change and no item is counted.
  Any other slot goes through `storage::load_slot`, the accesses `storage::sload` makes after its
  lookup, in line: the warmth test, the cold slot warmed before the cold charge or the warm charge,
  then the read, a failed one halting as `Abort`. A frame short of the cold access, one in debt
  included, runs the cold handler, which tells a warm slot without adding an entry (below,
  "Accesses whose charge fails").
- **MLOAD and MSTORE** keep an access in line when its high limbs are zero and the memory's length
  less 32 is at least its offset: one subtraction and two compares (`word_at!`). A grow handler is
  entered only after its fast handler found the access past the end, so its `word_at!` goes
  straight to the range check and the expansion.
- **PUSH1 to PUSH4** read their immediates byte by byte, and wider PUSHes read whole words: on ZisK
  a misaligned word load costs far more than a byte load.

### Word arithmetic on ZisK

`arith.rs` and `bitwise.rs` each have a ZisK arm and a host arm on `primitives::U256`; the ZisK
arm also compiles on the host under `cfg(test)`, against models of ZisK's operations, so the
tests run both arms. On ZisK the in-line arms below (all but EXP's) write their result straight
into the stack slot it goes to, and none makes a call, which would make its threaded handler save
its registers on every path.

- **Inline u256 zkvmcalls.** ADD, SUB, MUL, ADDMOD, MULMOD, SIGNEXTEND, SGT, BYTE, SHL and SHR each
  run one routine of ZisK's little-endian U256 library (`ziskasm/zisklib/zkvm/u256_le.zisk`), named
  by a `csrs` sequence the transpiler expands into the routine's body where it stands (`zkvmcall`
  in `src/arith.rs`): no call, no argument moves, and no registers to save, since a body writes
  only memory and ZisK's scratch registers. Each body reads its operands before it writes its
  result, so the result may go over an operand's slot. ADDMOD and MULMOD give 0 for a zero
  modulus, as the spec does. ADD and SUB take theirs only with `add256-inplace`. SAR, AND, OR, XOR,
  LT, GT, SLT, EQ, ISZERO and NOT stay on Rust limbs, which cost no more than the routines.
- **MOD and SMOD** are one `arith256_mod`, `(a * 1 + 0) mod b`, fired in line on a static
  parameter block whose 1 and 0 are preset (`reduce`): three pointer stores and one `csrs`. ZisK's
  own `zkvm_u256_le_mod` and `_smod` are thunk zkvmcalls, which are calls, so the guest fires their
  routine's one precompile itself. `arith256_mod` proves its own result, so nothing is hinted.
  SMOD makes each negative operand its magnitude where it lies with the `sub` zkvmcall, and
  negates the remainder the same way for a negative dividend. The block's address is loaded from a
  constant slot (`REDUCE_ADDRESS`), so reaching it costs the same wherever the code sits
  ([`docs/zisk-cost-model.md`](../../docs/zisk-cost-model.md#pc-relative-constants-and-the-12-bit-offset)).
- **DIV and SDIV** ask the executor for the quotient and remainder in line (`division_hint`) and
  use the quotient only after checking it in line (`check_division`; section 4, "Hints"). SDIV
  makes each negative operand its magnitude where it lies with the `sub` zkvmcall, divides, and
  negates the quotient the same way. The answer and the product's parameters share one static
  block, `HINT`, whose address the handler loads from a constant slot (`HINT_ADDRESS`).
- **One limb and a zero divisor.** DIV and SDIV divide operands of one limb natively, and a zero
  divisor gives 0 (`div_rem_native`), before any ZisK operation. MOD and SMOD test the divisor's
  width first (`remainder_into`): a divisor wider than one limb is not zero and has no native
  path, so it goes to `arith256_mod` at once; a one-limb divisor then gives 0 when it is zero and,
  with a one-limb dividend, the native remainder.
- **EXP** runs from the cold table (`exp`). A zero exponent, a zero base, a power of two (built
  limb by limb, since a general shift zeroes a word first, a DMA memset on ZisK), -1 and an even
  base with an exponent of 256 or more (a multiple of 2^256, so 0) have closed forms. An odd base
  with an exponent past 27 bits takes `odd_power`. Anything else is square-and-multiply from the
  top set bit, each step one `arith256` on one of two parameter blocks built once, its product
  written over its own factor: `arith256` reads all its operands before it writes, so nothing is
  copied or zeroed per bit.
- **EXP's odd bases.** For odd `b`, `b^(2^27) = 1 + d` with `d` a multiple of 2^29 (lifting the
  exponent: `v2(b^(2^k) - 1) = v2(b - 1) + v2(b + 1) + k - 1`). With `m = e >> 27`,
  `b^e = b^(e mod 2^27) · (1 + d)^m`, and in `(1 + d)^m = Σ C(m, j) d^j` every term from `j = 9`
  on is a multiple of 2^261, so 0 mod 2^256. `odd_power` takes the low power and `b^(2^27)` in 27
  squarings (`split_powers`) and sums the terms up to `j = 8` in Horner form (`binomial`), dividing
  by each `i` through a shift and a multiplication by its odd part's inverse mod 2^256
  (`DIVISORS`). An odd base thus squares 27 times, not once per exponent bit. It is out of line
  and `#[cold]`, so the other cases do not save the registers it needs. Section 4 has why the sum
  is exact.

### Code

`Code::new` copies a code once into an 8-aligned buffer with 8 zero bytes before it and 34 after
(`src/code.rs`): the 32 immediate bytes of a PUSH32 at the last code byte, the STOP after them, and
the byte after that STOP, which the pair dispatch reads with it. So the interpreter reads the code
with no bounds checks, and running off the end reads STOP, as `pc >= len(code)` stops in the spec.
The JUMPDEST bitmap comes from ZisK's `jump_dest` syscall, with a software walk on the host and as
the fallback. A JUMP or JUMPI that lands on a JUMPDEST charges its 1 gas and continues past it, so
a JUMPDEST at a jump target never goes through dispatch.

A block keeps prepared codes in a cache of at most 32 MiB (`CODE_CACHE_BUDGET`); a code it has no
room for is prepared for its frame alone and dropped when the frame ends.

### Gas

Gas is a signed `i64` counter in a register. An opcode of constant cost only subtracts it
(`charge_deferred!`), and the sign is tested where a frame in debt could be observed:

- STOP, explicit or past the end of the code;
- every cold handler, before it runs (`cold!`);
- a taken JUMP or JUMPI (`charge_jump!`), so no frame in debt loops backward;
- before memory grows and before a copy moves a byte, before GAS pushes the counter, before
  SELFBALANCE reads the account, and at TSTORE.

Between checkpoints only the stack, arithmetic, the frame's calldata and environment, transient
storage reads and memory already paid for are touched, all of which the exceptional halt
discards; no witness state is read in debt. The code pointer only moves forward until a
checkpoint, so one is always reached, with a debt of at most a few gas per byte of code. A fault
met in debt is reported as out of gas (`fail!`), because the frame ran out of gas at the opcode
that went into debt.

Outside the loop, `GasMeter` (`src/gas.rs`) is EIP-8037's two-pool meter: execution gas and a
state-gas reservoir, which state charges draw first and then spill into execution gas. Under BPO2
every state-gas constant is zero, so the same meter runs with no reservoir. `gas.rs` also holds the
transaction's intrinsic cost (calldata zero bytes are counted eight at a time), the split of its gas
into an execution grant and a reservoir, and its settlement (EIP-7778's block gas before refunds on
Amsterdam).

A transaction's five fee products each multiply a 256-bit price by a 64-bit gas amount: the max
fee and blob fee bounds (`check_transaction`), the gas and blob fees taken
(`update_sender_state`), and the refund and the priority fee (`disburse_gas_fees`). They use
`primitives`' `Wide::product_u64`, four 64-bit multiplications instead of the sixteen of a full
256-by-256 product.

### Frames and calls

All frames of a transaction run from one loop, `run_frames` (`src/frames.rs`). A CALL or CREATE
whose child runs code leaves its request in the frame and returns `Halt::Child`. The loop begins the
child in the next depth's slot, runs it, settles it, and resumes the caller after the opcode. So
call depth costs heap, never the 4 MiB native stack.

**Frames in place.** The first time a block reaches depth 1, the frame stack reserves a slot for
every depth, 1,025 slots, once, so slots never move and never leave a smaller copy behind
(`enter`). Each slot keeps its frame and its 1,024-word stack for the next frame at that depth, so
a call writes its frame's fields where they will stay instead of moving them through temporaries.
A frame's code is a raw view (`RawCode`) made anew from its code reference before each of its runs,
because the caches change between runs.

**Shared buffers.** The memories of a transaction's frames share one buffer: a frame's memory runs
from its base to the end, its caller's lies below it, and a frame that ends gives its words back by
truncation (`src/memory.rs`). Return data is one buffer, held by the running frame. Logs are one
buffer per transaction, truncated back to a failed frame's mark. One journal serves the
transaction: a failed frame goes back to the journal length it took at its start.

**Calls made in place.** A call whose child runs no code (a precompile, a delegation that leads to
a precompile and so runs nothing, or an account without code) needs no frame. The CALL handler
offers it to the host after one comparison, the child's code hash against the empty code's
(`generic_call`, `src/system.rs`), so a call into code pays nothing for the check. `call_in_place`
(`src/frames.rs`) then does what the frame lifecycle does, in the same order: the snapshot, the
value moved (with its EIP-7708 log on Amsterdam), the precompile on the child's gas, a failure's
changes and logs undone and its gas consumed, the output as return data, and the caller resumed. It
never leaves the interpreter loop.

**Depth.** `STACK_DEPTH_LIMIT` is 1,024. A CALL or CREATE at the limit spawns nothing: it gives the
child's gas back and pushes 0, as `generic_call` and `generic_create` do.

**Return data.** Every CALL and CREATE empties the caller's return data first. A child's output
becomes it when the child ends, except a successful create's, which gives none.

### State and its overlay

`State` (`src/state.rs`) is the spec's `state_tracker`: one table of accounts by address and one of
slots by (address, slot), over a read-only source (`trie::WitnessState`) that a miss reaches once.
The spec layers three dictionaries and copies the transaction's on every frame snapshot. Here each
entry holds its current value and its value at the start of the transaction, and a journal of
reversible changes undoes a frame: a snapshot is the journal's length.

- **Commit.** `commit_transaction` takes the journal out of the state and walks it once
  (`fold_journal`): each account and slot change makes its BAL record when the block builds one,
  takes its place in the block diff's order (`record_slot_order`), then becomes the value the next
  transaction starts from (`incorporate_tx_into_block`). The walk has one instance for a block with
  a list and one without, and reads each key in place in the journal. The clear counts move only
  after the walk, so every change reads the transaction's start count. Each journaled change names
  its key's entry in the account or slot table, which never moves, so neither a commit nor a revert
  looks a key up again.
- **Storage clears.** A clear cannot enumerate the slots it hides, so it bumps the account's clear
  count. A slot write is live only while it carries the current count, and once the count is not
  zero the source's slots read as zero.
- **Warm and cold.** Warm marks carry the number of the transaction that set them, so a new
  transaction starts with everything cold without touching an entry. `created_accounts` is never
  journaled: the spec does not roll it back on a revert.
- **One slot lookup per SLOAD and SSTORE.** `State::slot`, reached through `Host::slot`, finds or
  adds the slot's entry once and returns a `SlotRef` with the entry's index and the account's clear
  counts. Every later access of the same opcode (warmth, original value, current value, write) uses
  it without a probe. Its account lookup leaves the account's entry in the hint
  (`HashTable::get_with_hint`), so a run of accesses to one contract's storage finds the account
  without a probe.
- **Reads in the spec's places.** Account, storage and code reads go through the spec's functions
  (`get_account_optional`, `get_pre_state_account_optional`, `get_storage`, `get_code`), and the
  first read of an entry flags it read for the block access list.

**Accesses whose charge fails keep no entry.** An overlay entry is made only by a frame that holds
the access's cold cost: 2,100 gas for a slot, 3,000 for an account on Amsterdam and 2,600 on BPO2,
and SSTORE's stipend sentry of 2,301. Such a frame either pays for the access or halts burning at
least that much, so every entry is paid for by gas, and a block's overlay is bounded by its gas. A
frame below the line tells warm from cold without the lookup that would add an entry (`cold_slot`,
`src/storage.rs`; `access`, `src/system.rs`), and where BPO2 reads before its charge, it reads
uncached (`cold_call_short_of_gas`, `src/system.rs`; `account_uncached`, `src/state.rs`). Without
this, a block could make millions of cold accesses that each fail their charge and leave an entry
of hundreds of bytes. Section 4 has why this is invisible to the spec.

**Transient storage.** One table of `TRANSIENT_KEYS` = 2^17 keys (262,144 slots, 2 MiB), made at
the block's first TSTORE and emptied at each transaction's start. A transaction under EIP-7825's
gas cap stores at most 167,773 keys, which fill the slots to under two-thirds, so only keys folded
into one probe window reach the overflow. The table is never sized from a gas limit: a table per
gas limit would leave one behind for each rung of a ladder of cheap transactions. TSTORE makes one
probe.

**Kept environment words.** ADDRESS, ORIGIN, CALLER, COINBASE and PREVRANDAO push a word converted
from bytes at its first use in a run, kept in the frame (`EnvWords`): the frame's message and the
block do not change while it runs, and the byte swap costs more than the push. SELFBALANCE's word
is kept too, read at its first use (`read_own_balance`). Only a child moves the frame's balance
while it runs: a child with a frame leaves the run first, SELFDESTRUCT ends the frame, and a call
made in place forgets the kept word before it is offered (`forget_own_balance`). The six words fit
in the size of five `Option`s; each flag is a whole 8-byte word, since a narrower load costs ZisK
one more memory operation, and an address word's flag lives in its top limb, which an address
never uses. The words are cleared at each run's start.

**12-bit reach.** RISC-V loads and stores reach 2,047 bytes past a base register. A const assert
(`within_reach!`, `src/state.rs`) holds every field the hot paths touch within that reach; a field
past it costs every function that touches it a second base register. To make room, `State` boxes
its rarely used code buffer, and the empty code hash and the empty account are read through
pointers held in `State` rather than as constants, whose address materialization on ZisK costs
more or less depending on where code and data land.

### Precompile routing

`F::precompile(address)` finds a precompile (`Precompile::at`, `src/precompiles.rs`): 0x01 to 0x11
and P256VERIFY at 0x100, the same 18 on both forks. `precompiles::run` charges the spec's gas,
reads the input as `buffer_read` does (zeros past the end), and calls the `Crypto` trait of
`crates/crypto` for the cryptography ([`crates/crypto/README.md`](../crypto/README.md)): on ZisK
its accelerators, ZisK's library routines and checked hints, on the host reference libraries. The
output goes into one block-wide buffer of `OUTPUT_MAX` bytes, except IDENTITY's, which is its
input. Nothing in this module allocates.

A precompile runs in place of a frame's code. A call to it is made in place (above). A transaction
whose target is a precompile runs it as the top frame (`run_precompile`, `src/frames.rs`). Each
failure raises the exception class the spec raises, and ECRECOVER and P256VERIFY fail softly
(success with no output).

### The block access list (EIP-7928)

Recording is spread over the block; building happens once at its end.

- **Reads.** Each account passed to `get_account_optional` or `get_pre_state_account_optional`, and
  each slot passed to `get_storage`, is flagged read on its entry. Reads survive reverts. Each new
  read counts an item; once the count passes the block's limit (`gas_limit / 2000`,
  `validate_block_access_list_gas_limit`), the block is invalid at once
  (`Fatal::AccessListItems`).
- **Changes.** `commit_transaction` compares each account and slot the transaction wrote with its
  value when its block access index began and records the difference, one record per index and key
  (`record_account_change`, `record_slot_change`). A later incorporation at the same index that
  undoes a change clears its field. An account the journal names several times is diffed once a
  commit: the walk notes where the commit's records start, and an account whose latest record is
  past that point has nothing new (a transfer changes its sender several times). A record reads a
  start value only at its key's first change at the index, before that key's value moves. Each
  account record keeps its entry in the account table, the id the list's ordering gives that
  account, so `ranked_lists` takes it without looking the address up.
- **Building.** `State::block_access_list` gathers the lists with `ranked_lists` and encodes them
  with `bal::encode_counted`. `stateless` compares the bytes with the payload's block access list
  and checks the item count.

The list must be sorted (`block_access_lists.py`): accounts by address, slot changes by slot then
index, reads by slot without the changed slots, account changes by address then index. Sorting
the elements themselves would compare them with ZisK's DMA memcmp and move them with its DMA
memcpy at every step. `ranked_lists` sorts no element:

- each address gets an id from its entry in the account table, at no lookup cost, and only the ids
  in use are ranked;
- each list is grouped by its address's rank with a stable counting sort, which keeps each key's
  records in index order;
- within an address, slots are ordered on big-endian 64-bit words (`bal_order::sort_indices`):
  insertion up to 12, an 8-bit radix pass from 32, a sort of (32-bit window, index) words between,
  and the whole slot only where windows tie;
- a merge per rank drops the reads of changed slots.

Ids, ranks, positions and counts are machine words, because ZisK prices an aligned 8-byte access
far below a 4-byte one ([docs/zisk-cost-model.md](../../docs/zisk-cost-model.md)). The direct gathering, `sorted_lists`, stays as the fallback
past `u32::MAX - 1` addresses and as the test oracle. BPO2 blocks build no list.

### The two forks

A fork is a zero-sized type implementing `Fork` (`src/fork.rs`): its opcode set, every gas
constant, size limits, the blob schedule and seven flags. The interpreter, gas and transaction
code are generic over it, so a hot path sees its fork's constants inlined and never checks the fork
at run time. The cost is a second copy of the interpreter in the ELF.

| Fork | Schema id | Type | Notes |
|---|---|---|---|
| Amsterdam | `0x1501` | `Amsterdam` | 153 opcodes, EIP-8037 state gas, EIP-7928 BAL |
| BPO2 (mainnet) | `0x1401` | `Bpo2 = OsakaRules<14, 21, 11_684_671>` | 149 opcodes: no SLOTNUM, DUPN, SWAPN, EXCHANGE |
| Osaka | none | `Osaka` | Test-only: BPO2's rules with Osaka's blob schedule, to run Osaka's tests as BPO2's oracle |

How the code gates them:

- **Opcodes.** `F::OPCODES` decides `InvalidOpcode` in the cold table and whether DUPN, SWAPN and
  EXCHANGE get in-line handlers.
- **Flags.** `TOP_FRAME_CHARGES` (EIP-2780: state-dependent intrinsic costs move to the top frame),
  `BLOCK_GAS_BEFORE_REFUNDS` (EIP-7778), `TRANSFER_LOGS` (EIP-7708), `BLOCK_ACCESS_LIST` (EIP-7928),
  `BUILDER_REQUESTS` (EIP-8282), `SELFDESTRUCT_BURNS` (before EIP-8246) and `READS_BEFORE_CHECKS`.
- **Read order.** With `READS_BEFORE_CHECKS` (BPO2's `vm/instructions/storage.py` and
  `system.py`), the cold table installs the `*_reading_first` handlers: SSTORE reads its slot after
  the stipend sentry and before its charge and static check; the CALL family and SELFDESTRUCT read
  their target (and a delegated target's delegate) before any gas check.
- **Selection.** `stateless` picks the instantiation once, from the schema id
  (`crates/stateless/src/lib.rs`).

## 4. Invariants and soundness

### Hints

The crate's one hint is the division of DIV and SDIV. `division_hint` (`src/arith.rs`) asks the
executor for `a / b` and `a % b` (`FCALL_UINT256_DIV`, with `a` and `b` as its two 4-word
parameters), copies the 8-word answer into the first 64 bytes of one static block with one input
copy, and fires `arith256` on the parameters the same block holds, preset to compute `q * b + r`
into its next two words as a low and a high half. That is the fcall and the `arith256` ziskos's
`div_rem256_c` asks, in the same order, so a hints stream carries the same words.
`check_division` then requires the low half to equal `a`, the high half to be zero, so that a
quotient whose product wraps past 2^256 fails, and `r < b`. Euclidean division has exactly one
such pair, so only the true quotient and remainder pass. A failed check is an `assert!`, which on
ZisK ends in the guest's halting panic hook: no output and no proof, never a normal end and never
an EVM outcome. The quotient is used only after the check. An honest answer always passes. The
hint is asked only for a nonzero divisor with an operand wider than one limb; the rest are computed
natively (`div_rem_native`).

MOD and SMOD ask nothing: their one `arith256_mod` proves its own result. Neither do the u256
zkvmcalls, whose routines ask no fcall. The JUMPDEST bitmap comes from a syscall, not a hint. The
precompiles' hints live in `crypto` ([`docs/hints.md`](../../docs/hints.md),
[`crates/crypto/README.md`](../crypto/README.md)).

Tests (`src/arith.rs`): `a_lying_division_hint_halts_before_any_output` feeds six lies (a quotient
or a remainder one too large, `q - 1` with `r + b`, a quotient whose product wraps past 2^256, a
4-word answer, an answer shifted by a length word) to DIV, to DIV written over its divisor's slot
and to SDIV, and checks that each halts before the quotient is written.
`a_quotient_one_too_large_halts`, `a_remainder_not_below_the_divisor_halts`,
`a_product_that_wraps_past_2_256_halts` and `a_swapped_quotient_and_remainder_halts` run
`check_division` on wrong answers. `div_and_sdiv_follow_the_spec_over_either_operand` and
`mod_and_smod_follow_the_spec_over_either_operand` run both arms against the spec's `div`, `sdiv`,
`mod` and `smod`, written over either operand.

### EXP's binomial split is exact

`odd_power` gives exactly `b^e mod 2^256` for an odd `b`:

1. `d = b^(2^27) - 1` is a multiple of 2^29 (section 3, "Word arithmetic on ZisK"). With
   `m = e >> 27`, every term `C(m, j) d^j` of `(1 + d)^m` past `j = 8` is a multiple of 2^261, so
   0 mod 2^256. A const assert holds `(TERMS + 1) * (LOW_BITS + 2) >= 256`.
2. The Horner form `1 + x_1 (1 + x_2 (... (1 + x_8)))` with `x_i = (m - i + 1) d / i` never
   forms `C(m, j)`: `x_1 ... x_j = C(m, j) d^j` in the 2-adic integers, and reducing mod 2^256
   keeps sums and products.
3. Each `i` is `2^s o` with `s <= 3` and `o` odd. Multiplying by `o`'s inverse mod 2^256 is exact.
   The shift by `s` drops the quotient's top `s` bits, which changes `x_i` by a multiple of
   2^(256 - s). Every `x_i` with `i >= 2` enters the sum only multiplied by `x_1 = m d`, which has
   no division and is a multiple of 2^29, so the error vanishes mod 2^256.
4. For `m <= 7` the numerator `(m - i + 1) d` is 0 at `i = m + 1`, so that bracket is 1 and every
   deeper term, wrapped below zero or not, is multiplied by 0, as `C(m, j)` is 0 for `j > m`.

Tests (`src/arith.rs`): `exp_is_exact_across_the_split`, `the_series_divisors_are_exact`,
`exp_matches_the_host_arm_on_a_million_random_cases`, `exp_answers_the_edge_cases`,
`exp_matches_the_host_arm_on_every_kind_of_base` and `exp_follows_the_benchmark_chains`, each
running the ZisK arm on the host's models of `arith256`.

### State reads at the spec's points

The witness must hold exactly the reads the spec makes: a guest that read elsewhere would accept a
witness the spec rejects, or reject one it accepts. So every handler keeps its spec function's order
of pops, static check, gas checks, reads and charges, Amsterdam's and BPO2's each.

- BALANCE, EXTCODESIZE, EXTCODECOPY, EXTCODEHASH and SELFBALANCE read the account only after their
  charge.
- SLOAD reads after its access charge. SSTORE reads after its static check and the stipend sentry
  (Amsterdam), or after the sentry but before its charge and static check (BPO2). SLOAD's in-line
  arm keeps that order: a slot it answers from the state was read before and is read no more, and
  every other slot takes `storage::load_slot`, the accesses `storage::sload` makes, in their order.
- Amsterdam's CALL family checks it can pay the access, the transfer and the memory before reading
  the target; BPO2's reads the target, and a delegated target's delegate, first.
- No state is read in debt: every cold handler starts with a checkpoint, and SELFBALANCE charges
  before it reads.

Tests: `tests/read_order.rs` (each case with a pre-state that records every read reaching it),
`tests/environment.rs` (`account_reads_come_after_the_charge`,
`selfbalance_after_a_debt_reads_nothing`), `tests/execution.rs`
(`sload_charges_cold_then_warm_and_reads_after_the_charge`,
`sstore_checks_the_stipend_sentry_before_reading_the_slot`), `src/interpreter.rs`
(`a_debt_halts_at_the_next_checkpoint`, `a_fault_in_debt_is_out_of_gas`,
`memory_written_in_debt_is_never_returned`, `gas_never_pushes_a_debt`, and
`inline_sload_matches_its_general_body`: SLOAD's arm against `storage::sload` at gas around the
warm and the cold charge and in debt, on cold slots, warm slots answered and not, and failing
reads, with the same halt, gas, stack and host calls), `src/state.rs`
(`warm_storage_at_answers_as_the_whole_sload_and_changes_nothing`: two states on one random run of
storage reads, writes, clears, reverts and transactions, one answering through `warm_storage_at`,
end alike). Both sides of `inline_sload_matches_its_general_body` run `storage::load_slot`, so a
fault in it is caught by `sload_charges_cold_then_warm_and_reads_after_the_charge` and the
fixture tests (`executed_state_tests_match_the_fixture_outputs`) instead.

### A failed charge's missing entry is invisible to the spec

The spec adds an address or slot to the accessed sets before `charge_gas`, and a failed charge
drops them with the failed frame (`incorporate_child_on_error`). So whether a frame that cannot pay
warms an entry first is unobservable: keeping no entry changes no warm set a surviving frame sees.
Where the spec reads state before the charge (BPO2's `access_delegation` and `is_account_alive`),
the read still happens and still needs the witness; it only leaves no cache entry. On Amsterdam the
reads come after the charge, so a frame that cannot pay reads nothing and the block access list
records nothing.

Tests: `src/frames.rs` (`an_access_whose_charge_fails_leaves_no_entry`,
`a_bpo2_access_one_gas_short_of_its_cold_cost_leaves_no_entry`,
`a_bpo2_call_short_of_its_delegates_cold_access_leaves_no_delegate_entry`), `tests/execution.rs`
(`an_access_whose_charge_fails_leaves_the_block_unchanged`), `src/state.rs`
(`an_uncached_read_adds_no_entry_and_counts_no_item`).

### The fast interpreter equals the reference

- Every fused pair runs as its two opcodes in sequence, on both forks, and every fast path matches
  its general body: `every_pair_runs_as_its_two_opcodes_in_sequence` and its `_on_bpo2` twin,
  `every_fast_path_matches_its_general_body`, `inline_copies_match_their_general_bodies`,
  `inline_calldataload_matches_its_general_body` (`src/interpreter.rs`).
- The gas-burning loop runs as its opcodes alone, on both forks, at gas around zero and around one
  and two iterations, with the counter carrying through every limb and stacks at the limits:
  `the_gas_loop_runs_as_its_opcodes_alone` (`src/interpreter.rs`).
- Long runs end as on the reference loop: `long_loops_end_as_on_the_reference_loop`,
  `mstore8_ends_as_on_the_reference_loop_on_every_growth_path` (`src/interpreter/threaded.rs`).
- The ZisK arms of the word arithmetic agree with the host arms and the spec, written over either
  operand: `both_arms_agree_on_random_operands`, `in_place_forms_write_over_any_operand` and the
  `*_follow_the_spec_over_either_operand` tests (`src/arith.rs`), and
  `in_place_forms_match_over_either_operand` (`src/bitwise.rs`). On the host the zkvmcalls and
  syscalls are models that read every operand before they write, as ZisK's routines do.
- Calls made in place leave what a frame would:
  `precompile_calls_in_place_leave_what_their_frames_left_*` and
  `calls_without_code_in_place_leave_what_their_frames_left_*` (`src/frames.rs`), each under both
  forks.

### Unsafe code

The threaded interpreter works on raw pointers. Each handler relies on invariants its caller keeps
(the docs of the `handlers!` macro, `src/interpreter/threaded.rs`): `ip` points into the padded code
buffer; `top` is inside the stack buffer whenever an item is read or written (`need!` and `room!`
come before every pop and push); the table holds 65,536 handlers; the frame's host and code start
are the run's. The padding makes every byte a handler reads after `ip` part of the buffer.

The ZisK arm of `arith` writes through raw pointers into stack slots, and each form reads every
operand before it writes, so its result may be an operand's slot. MOD's `arith256_mod` block and
the division hint's block (its answer, the product's halves and the product's parameters) are
statics behind `UnsafeCell`, made `Sync` because the guest runs on one thread and only `reduce`
and `division_hint` touch them. Each block's address is a static of its own, `Sync` because it is
a constant only read; `reduce` reads MOD's with a volatile load, and `division_hint` reads the hint
block's the same way and takes the product's parameters at a field of the block it names. The
`csrs` sequences that fire the blocks are `asm!` blocks that name only those blocks and the
operands' words.

MCOPY's in-line arm moves its bytes with `core::ptr::copy` (an overlapping copy) after checking that
both ranges lie in the memory. The memory has just been grown to the farther range's end, so the
check cannot fail. If it did, the arm would skip the copy rather than halt, as the in-line
CALLDATACOPY, CODECOPY and RETURNDATACOPY skip theirs when the destination is not in the memory.
KECCAK256's in-line arm makes a slice from the memory's pointer only after checking that a
nonempty range lies in the memory, and an empty range pushes its constant hash without making a
slice, so an offset past the memory is never added to the pointer.

A frame's raw code view stays valid while it runs: its code was prepared before its children's
marks, so no child's end truncates the cache below it, and the cache never moves a chunk at or below
the one being filled. Test and debug builds snapshot both caches' generation counters before each
run and assert them after (`src/frames.rs`). Tests:
`the_frame_stack_keeps_a_slot_a_depth_reserved_once_for_the_block`,
`a_frame_runs_its_own_code_after_children_that_prepare_and_drop_codes`.

### Failures and panics

- A state read the witness cannot answer ends the frame with `Halt::Abort(Fatal)`, and the block is
  invalid (`Fatal`, `src/state.rs`): a trie error, a balance or nonce past its range, a BLOCKHASH
  ancestor the block lacks, or the BAL item limit.
- An opcode the fork defines but this host cannot run is `Halt::Unsupported`: an evm-test vector
  reports it as `Outcome::Blocked`, and `stateless` would fail the block. With a state host every opcode of
  either fork has a handler (`cold_table` and the threaded table), so a guest run never meets it.
- Every exceptional halt consumes the frame's gas, so the order in which an opcode checks its stack
  and its gas changes only which exception it reports; the arms keep the spec's order, which fixes
  that exception.
- The non-test source has no `unwrap`, `expect` or `panic!`. Its `assert!`s are compile-time const
  asserts, assertions in the host's models of the ZisK syscalls (test only), the generation check
  above (test and debug builds only), and `check_division`'s three in the ZisK arm, which halt the
  guest on a wrong division hint ("Hints", above).

### Memory

ZisK's allocator never frees, so each buffer is allocated once and reused across frames and
transactions, and none is sized from a gas limit a ladder of transactions could raise. The module
docs of `src/frames.rs` derive every worst case; the main ones:

| Buffer | Bound |
|---|---|
| Frame memory | One shared pool of about 603,600 words (19.3 MB), the most live memory a 2^24-gas transaction can pay for |
| Frame slots and stacks | 1,025 slots, at most 33.6 MB of stacks |
| Code cache and scratch | 32 MiB of cache; scratch holds only live frames' codes |
| Transient storage | One table of 2^17 keys (2 MiB) and one transaction's keys, about 19.5 MB |
| Overlay entries | Each paid for by at least a cold access's gas |

Together the EVM holds at most about 230.5 MB for a crafted 200M-gas block and about 171.5 MB for
a valid 60M-gas one, whose system calls run small known code. Tests: `tests/memory_bound.rs`
(`transient_storage_spends_one_transaction_table_per_block`,
`a_deep_call_chain_spends_a_stack_a_level`,
`creating_and_reverting_again_and_again_reuses_the_same_memory`,
`a_block_of_cold_calls_to_distinct_codes_holds_the_code_cache_to_its_budget`).
[`docs/memory-and-errors.md`](../../docs/memory-and-errors.md) has the block-level budget.

### The block access list

`ranked_lists` must give exactly what sorting gives. Its orders rest on two facts the tests pin:
an entry is added exactly when its key is first touched, and change records are pushed at
nondecreasing block access indices, one per key and index. Tests:
`ranked_lists_are_the_sorted_lists` (random blocks),
`the_tables_hold_the_touched_keys_in_order`, `change_records_come_in_index_order_once_per_key`
(`src/state.rs`), and the `bal_order` unit tests (`indices_come_out_in_stable_key_order`,
`merging_finds_exactly_the_changed_keys`).

## 5. References

- Execution specs, `tests-zkevm@v21.0.7`: `src/ethereum/forks/amsterdam/` (`fork.py`,
  `transactions.py`, `vm/interpreter.py`, `vm/instructions/`, `vm/gas.py`, `vm/memory.py`,
  `vm/eoa_delegation.py`, `vm/precompiled_contracts/`, `state_tracker.py`,
  `block_access_lists.py`) and `src/ethereum/forks/bpo2/` (`vm/instructions/storage.py`,
  `vm/instructions/system.py`, `fork.py`).
- EIPs: 150 (63/64), 1153 (transient storage), 2200 and 2929 (storage and access costs), 2780,
  3529 (refunds), 3541, 4844, 7623, 7702, 7708, 7778, 7825, 7928, 8024 (DUPN, SWAPN, EXCHANGE),
  8037 (state gas), 8038, 8246, 8282.
- ZisK: `ziskasm/zisklib/zkvm/u256_le.zisk` (the U256 routines and the parameter blocks `reduce`
  and `division_hint` copy), `definitions/src/zkvmcall.rs` (the zkvmcall ids), and ziskos's
  `div_rem256_c` (the division hint's fcall).
- Other pages: [`docs/README.md`](../../docs/README.md),
  [`docs/data-flow.md`](../../docs/data-flow.md),
  [`docs/zisk-cost-model.md`](../../docs/zisk-cost-model.md),
  [`docs/hints.md`](../../docs/hints.md),
  [`docs/memory-and-errors.md`](../../docs/memory-and-errors.md),
  [`crates/trie/README.md`](../trie/README.md),
  [`crates/crypto/README.md`](../crypto/README.md),
  [`crates/stateless/README.md`](../stateless/README.md).
