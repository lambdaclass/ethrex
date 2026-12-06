//! The interpreter loop (`vm/interpreter.py:process_call`'s `while` loop) for one frame, generic
//! over the [`Fork`].
//!
//! Each hot opcode has a handler of its own that ends by dispatching the next, with the code
//! pointer, the stack pointer and gas in its arguments (`threaded`); cold ones go out of line
//! through a per-fork function table; every handler returns a small `Copy` status. Gas is a signed
//! counter. An opcode of constant cost only subtracts it, and the sign is tested where a frame in
//! debt could be observed: when a jump is taken, at STOP, before every out-of-line handler (RETURN,
//! REVERT and every witness state opcode but SELFBALANCE), before memory grows or a copy moves a
//! byte, before GAS pushes the counter or SELFBALANCE reads the account, and at TSTORE. In between
//! only the stack, arithmetic, the calldata, the environment, transient reads and memory already
//! paid for are touched, all of which the exceptional halt discards. The code pointer only moves
//! forward until one of the tests, so one is always reached, with a debt of at most a few gas per
//! byte of code. The stack is a pooled, 8-aligned buffer of 1,024 four-limb words (limb 0 least
//! significant). The code is the zero-padded copy of [`Code`], so immediates and the implicit STOP
//! past the end need no bounds checks, and PUSH1..PUSH4 read their immediates byte by byte while
//! wider PUSHes read whole words. A JUMP or JUMPI that lands on its JUMPDEST charges the JUMPDEST's
//! gas and continues past it.
//!
//! Every exceptional halt consumes the frame's gas, so the order in which an opcode checks its
//! stack and its gas changes nothing but which exception it reports. The arms keep their spec
//! function's order, which fixes that exception. A frame in debt ran out of gas at the opcode that
//! went into it, so any exception it meets later is reported as out of gas.
//!
//! The state, environment, block, KECCAK256, LOG and system opcodes reach what lies outside the
//! frame (the running transaction's overlay, its block and transaction, its logs and the crypto)
//! through a [`Host`], a type parameter like the fork, so no call goes through a `dyn`. A bare
//! frame runs with [`NoState`], whose table leaves them unsupported.
//!
//! The loop never runs another frame. A CALL or CREATE that spawns a child leaves its request in
//! the frame and returns [`Halt::Child`]; `crate::frames` runs the child from its own loop and
//! resumes the caller, so call depth costs heap, not the 4 MiB stack. A call whose child runs no
//! code the host makes from the handler ([`Host::call_in_place`]).

use alloc::vec::Vec;
use core::marker::PhantomData;

use primitives::{Address, B256, U256};

use crate::arith;
use crate::bitwise;
use crate::code::{Code, CodeView, RawCode};
use crate::environment::{self, BlockEnv, TxEnv};
use crate::fork::Fork;
use crate::gas::{GasMeter, OutOfGas};
use crate::logs;
use crate::memory::{self, Memory};
use crate::state::{Account, EMPTY_ACCOUNT, Fatal};
use crate::storage;
use crate::system::{self, Pending};

/// A stack item: four little-endian limbs, limb 0 the least significant.
pub type Word = [u64; 4];

/// `vm/stack.py`: 1,024 items.
pub const STACK_LIMIT: usize = 1024;

/// Gas is a signed 64-bit counter in the loop. No frame a block runs comes near it: a
/// transaction's execution gas is at most 2^24.
pub const MAX_FRAME_GAS: u64 = i64::MAX as u64;

/// `vm/exceptions.py`'s exceptional halts that the opcodes and the precompiles raise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exception {
    OutOfGas,
    StackUnderflow,
    StackOverflow,
    InvalidJumpDest,
    InvalidOpcode,
    InvalidParameter,
    WriteInStaticContext,
    /// RETURNDATACOPY past the end of the return data.
    OutOfBoundsRead,
    /// A deployed code that starts with 0xEF (EIP-3541).
    InvalidContractPrefix,
    /// A contract-creation transaction to an account with code or a nonce.
    AddressCollision,
    /// POINT_EVALUATION's failures.
    KzgProofError,
    /// The base class itself, which MODEXP raises for an operand longer than EIP-7823's 1,024
    /// bytes.
    ExceptionalHalt,
}

/// Why a frame stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Halt {
    /// STOP, or `pc` past the end of the code.
    Stop,
    // Right after `Stop`: STOP's checkpoint sets the tag with one shift of the gas sign, at the
    // price of one more instruction in the callers' `Stop | Return` test.
    Exception(Exception),
    Return,
    Revert,
    /// An opcode the fork defines that this interpreter does not run yet.
    Unsupported(u8),
    /// The block is invalid whatever the frame does: a state read failed.
    Abort(Fatal),
    /// A CALL or CREATE left its child in [`Frame::pending`]; the frame resumes after the
    /// opcode once the child ends.
    Child,
}

/// `Ok` to continue with the next opcode.
pub(crate) type Step = Result<(), Halt>;

pub(crate) const OUT_OF_GAS: Halt = Halt::Exception(Exception::OutOfGas);
const UNDERFLOW: Halt = Halt::Exception(Exception::StackUnderflow);
const OVERFLOW: Halt = Halt::Exception(Exception::StackOverflow);

/// What the opcodes reach outside the frame: the running transaction's state (its storage,
/// transient storage, accounts, code and accessed addresses and storage keys), its block and
/// transaction environments, its logs, and keccak256.
pub trait Host {
    /// Whether the opcodes that need more than the frame run. Without state they stay
    /// unsupported.
    const STATE: bool;

    /// A storage slot as [`Host::slot`] looked it up.
    type Slot;

    /// Looks up the slot of `address` at `key` for the accesses of one SLOAD or SSTORE that
    /// follow, so that only this lookup searches the host's tables. Reads no state.
    fn slot(&mut self, address: &Address, key: &B256) -> Self::Slot;
    fn is_slot_warm(&mut self, slot: &Self::Slot) -> bool;
    /// [`Host::is_slot_warm`] without the lookup, which adds the slot's entry: for an access
    /// whose frame cannot pay a cold one.
    fn slot_is_warm(&self, address: &Address, key: &B256) -> bool;
    /// Whether `address` is in the accessed addresses; the precompiles are the caller's to
    /// count as warm.
    fn is_account_warm(&self, address: &Address) -> bool;
    /// Adds the slot to the accessed storage keys; reads no state.
    fn warm_slot(&mut self, slot: &Self::Slot);
    /// The value an SLOAD of a slot [`Host::slot`] looked up reads when it needs nothing else
    /// from the host: the slot is warm in the running transaction and was read before, so the
    /// access warms, records and reads nothing more. `None` sends the SLOAD down its whole path;
    /// a host without such slots answers `None` always.
    fn warm_storage_at(&mut self, _slot: &Self::Slot) -> Option<U256> {
        None
    }
    /// `get_storage`.
    fn storage(&mut self, slot: &Self::Slot) -> Result<U256, Fatal>;
    /// `get_storage_original`.
    fn storage_original(&mut self, slot: &Self::Slot) -> Result<U256, Fatal>;
    fn set_storage(&mut self, slot: &Self::Slot, value: U256);
    fn transient(&mut self, address: &Address, key: &B256) -> U256;
    fn set_transient(&mut self, address: &Address, key: &B256, value: U256);
    /// Adds `address` to the accessed addresses; whether it was cold. Reads no state. The
    /// precompiles, always warm, are the caller's to leave out.
    fn warm_account(&mut self, address: &Address) -> bool;
    /// `get_account`: [`EMPTY_ACCOUNT`] for an absent account.
    fn account(&mut self, address: &Address) -> Result<Account, Fatal>;
    /// [`Host::account`] that keeps nothing of the read, for a read before a charge its frame
    /// cannot pay.
    fn account_uncached(&mut self, address: &Address) -> Result<Account, Fatal> {
        self.account(address)
    }
    /// `get_code`.
    fn code(&mut self, code_hash: &B256) -> Result<&[u8], Fatal>;
    /// `increment_nonce`.
    fn increment_nonce(&mut self, address: &Address) -> Result<(), Fatal>;
    /// `move_ether`.
    fn transfer(&mut self, from: &Address, to: &Address, amount: U256) -> Result<(), Fatal>;
    /// `emit_transfer_log` (EIP-7708): nothing for a zero amount.
    fn transfer_log(&mut self, from: &Address, to: &Address, amount: &U256);
    /// `set_account_balance`.
    fn set_balance(&mut self, address: &Address, amount: U256) -> Result<(), Fatal>;
    /// Whether `address` is in `created_accounts`.
    fn is_created(&self, address: &Address) -> bool;
    /// Adds `address` to the running frame's `accounts_to_delete`.
    fn schedule_deletion(&mut self, address: &Address);
    fn keccak256(&self, data: &[u8]) -> B256;
    /// Appends a log of the running transaction.
    fn log(&mut self, address: &Address, topics: &[B256], data: &[u8]);
    fn block(&self) -> &BlockEnv<'_>;
    fn tx(&self) -> &TxEnv<'_>;
    /// Makes the call in [`Frame::pending`] where the frame stands if its child runs no code (a
    /// precompile or an account without code) and returns how the frame goes on, or `None` to
    /// leave the request to a frame of its own. The CALL handler asks, so that such a call costs
    /// no exit from the loop and no re-entry into it.
    fn call_in_place<F: Fork>(&mut self, _frame: &mut Frame<'_>) -> Option<Step> {
        None
    }
    /// Whether `code_hash` is the empty code's.
    fn is_empty_code(&self, code_hash: &B256) -> bool {
        *code_hash == crypto::KECCAK_EMPTY
    }
}

/// No state: a bare frame's host. Its table never calls these.
pub struct NoState;

impl Host for NoState {
    const STATE: bool = false;

    type Slot = ();

    fn slot(&mut self, _: &Address, _: &B256) {}

    fn is_slot_warm(&mut self, _: &()) -> bool {
        false
    }

    fn slot_is_warm(&self, _: &Address, _: &B256) -> bool {
        false
    }

    fn is_account_warm(&self, _: &Address) -> bool {
        false
    }

    fn warm_slot(&mut self, _: &()) {}

    fn storage(&mut self, _: &()) -> Result<U256, Fatal> {
        Ok(U256::ZERO)
    }

    fn storage_original(&mut self, _: &()) -> Result<U256, Fatal> {
        Ok(U256::ZERO)
    }

    fn set_storage(&mut self, _: &(), _: U256) {}

    fn transient(&mut self, _: &Address, _: &B256) -> U256 {
        U256::ZERO
    }

    fn set_transient(&mut self, _: &Address, _: &B256, _: U256) {}

    fn warm_account(&mut self, _: &Address) -> bool {
        false
    }

    fn account(&mut self, _: &Address) -> Result<Account, Fatal> {
        Ok(EMPTY_ACCOUNT)
    }

    fn code(&mut self, _: &B256) -> Result<&[u8], Fatal> {
        Ok(&[])
    }

    fn increment_nonce(&mut self, _: &Address) -> Result<(), Fatal> {
        Ok(())
    }

    fn transfer(&mut self, _: &Address, _: &Address, _: U256) -> Result<(), Fatal> {
        Ok(())
    }

    fn transfer_log(&mut self, _: &Address, _: &Address, _: &U256) {}

    fn set_balance(&mut self, _: &Address, _: U256) -> Result<(), Fatal> {
        Ok(())
    }

    fn is_created(&self, _: &Address) -> bool {
        false
    }

    fn schedule_deletion(&mut self, _: &Address) {}

    fn keccak256(&self, _: &[u8]) -> B256 {
        B256::ZERO
    }

    fn log(&mut self, _: &Address, _: &[B256], _: &[u8]) {}

    fn block(&self) -> &BlockEnv<'_> {
        &environment::NO_BLOCK
    }

    fn tx(&self) -> &TxEnv<'_> {
        &environment::NO_TX
    }
}

/// A frame's stack and memory, taken from a [`Pool`] and given back when the frame ends.
pub struct FrameBuffers {
    /// Always `STACK_LIMIT` words long; the frame's height says how many are live.
    stack: Vec<Word>,
    memory: Memory,
    /// The ended frame's RETURN or REVERT data in `memory`: offset and length.
    output: (usize, usize),
}

/// Frame buffers reused across frames and transactions: ZisK's allocator never frees, so each
/// buffer is allocated once and kept. A block's transactions share one pool.
#[derive(Default)]
pub struct Pool {
    free: Vec<FrameBuffers>,
    /// The output [`Pool::last_output`] reads.
    pub(crate) output: Vec<u8>,
    /// What the frame stack of a transaction reuses.
    pub(crate) calls: crate::frames::Buffers,
}

impl Pool {
    pub fn take(&mut self) -> FrameBuffers {
        self.free.pop().unwrap_or_else(|| FrameBuffers {
            stack: alloc::vec![[0; 4]; STACK_LIMIT],
            memory: Memory::default(),
            output: (0, 0),
        })
    }

    pub fn give(&mut self, buffers: FrameBuffers) {
        let (offset, len) = buffers.output;
        let output = buffers
            .memory
            .bytes()
            .get(offset..offset.saturating_add(len))
            .unwrap_or_default();
        self.output.clear();
        self.output.extend_from_slice(output);
        self.free.push(buffers);
    }

    /// The RETURN or REVERT data of the top frame of the last transaction this pool ran, or
    /// of the frame whose buffers came back last, whichever ended later: empty after an
    /// exceptional halt, when the top frame ran no code, or when no frame ended yet.
    pub fn last_output(&self) -> &[u8] {
        &self.output
    }
}

/// The call a frame runs (`vm/__init__.py:Message`, the fields the frame reads).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message<'c> {
    pub caller: Address,
    /// `current_target`: the account whose storage, balance and logs the frame's are.
    pub target: Address,
    pub value: U256,
    pub data: &'c [u8],
    pub is_static: bool,
}

/// A frame's calldata: the transaction's data, or a range of its caller's memory, which does
/// not change while the frame runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Calldata<'c> {
    Slice(&'c [u8]),
    /// Bytes `start .. start + len` of the shared memory buffer, below the frame's own memory.
    Caller {
        start: usize,
        len: usize,
    },
}

/// [`Calldata`] as a frame keeps it: the transaction's data as a raw slice, so that a frame of
/// the frame stack, which lives for the block (`crate::frames`), keeps no borrow of a
/// transaction.
#[derive(Clone, Copy)]
enum RawCalldata {
    Slice(*const u8, usize),
    Caller { start: usize, len: usize },
}

impl RawCalldata {
    fn of(calldata: Calldata<'_>) -> Self {
        match calldata {
            Calldata::Slice(data) => Self::Slice(data.as_ptr(), data.len()),
            Calldata::Caller { start, len } => Self::Caller { start, len },
        }
    }

    /// The calldata this was made from.
    ///
    /// # Safety
    ///
    /// The bytes a `Slice` was made from are still allocated and unchanged.
    unsafe fn get<'a>(self) -> Calldata<'a> {
        match self {
            // SAFETY: the caller's; the slice held these bytes when it was made.
            Self::Slice(data, len) => {
                Calldata::Slice(unsafe { core::slice::from_raw_parts(data, len) })
            }
            Self::Caller { start, len } => Calldata::Caller { start, len },
        }
    }
}

/// The words ADDRESS, ORIGIN, CALLER, COINBASE and PREVRANDAO push, each converted from its bytes
/// at its first use in a [`Frame::run_with`]: the frame's message and the host's environments do
/// not change while it runs, and the byte swap costs more than the push. SELFBALANCE's word too,
/// read from state at its first use: only a child moves the frame's balance while it runs, and a
/// call made where the frame stands forgets the word ([`Frame::forget_own_balance`]), any other
/// child leaves the loop first, and SELFDESTRUCT ends the frame.
///
/// The six words fit the size of five `Option`s, so the frame, which the frame stack moves on
/// every call, does not grow; every flag is a whole 8-byte word, since a narrower load costs a
/// ZisK memory operation more, and zero when unset, which clearing stores from the zero
/// register. An address word's top limb is zero, so the kept word's holds its flag and the
/// pushed word's is zero again; PREVRANDAO's and SELFBALANCE's flags are in `set`.
struct EnvWords {
    address: Word,
    origin: Word,
    caller: Word,
    coinbase: Word,
    prev_randao: Word,
    balance: Word,
    /// [`EnvWords::PREV_RANDAO`], the sign bit, which one branch tests, and
    /// [`EnvWords::BALANCE`].
    set: u64,
}

impl EnvWords {
    const PREV_RANDAO: u64 = 1 << 63;
    const BALANCE: u64 = 1;
    /// The top limb of a kept address word.
    const ADDRESS_SET: u64 = 1;

    const NONE: Self = Self {
        address: [0; 4],
        origin: [0; 4],
        caller: [0; 4],
        coinbase: [0; 4],
        prev_randao: [0; 4],
        balance: [0; 4],
        set: 0,
    };

    /// One store a flag: assigning [`EnvWords::NONE`] whole is a block copy, whose pointer
    /// into the frame the interpreter loop then keeps in a register of its own.
    fn clear(&mut self) {
        self.address[3] = 0;
        self.origin[3] = 0;
        self.caller[3] = 0;
        self.coinbase[3] = 0;
        self.set = 0;
    }
}

pub struct Frame<'c> {
    /// A [`Code`] a constructor borrowed for `'c`; in the frame stack, the view of a code of the
    /// block's caches [`Frame::set_code`] made for the run going on, which no run mutates
    /// (`crate::frames`), and the empty code between runs.
    code: RawCode,
    stack: Vec<Word>,
    height: usize,
    memory: Memory,
    pub(crate) pc: usize,
    /// The meter's execution gas, which the loop keeps here.
    gas: i64,
    /// The rest of the meter; its `gas_left` is stale while the frame runs.
    meter: GasMeter,
    /// `current_target`: the account whose storage the frame reads and writes.
    pub(crate) address: Address,
    pub(crate) caller: Address,
    pub(crate) value: U256,
    /// As `code`: the message's data, borrowed for `'c`, or the transaction's, which outlives
    /// every run of its frames.
    calldata: RawCalldata,
    pub(crate) is_static: bool,
    /// The top frame is at depth 0.
    pub(crate) depth: usize,
    /// The output of the last child the frame spawned, empty until one ends and from the next
    /// CALL or CREATE on. A suspended frame's is empty, so the frames of a transaction share
    /// one buffer, which the running frame holds.
    pub(crate) return_data: Vec<u8>,
    /// The child a CALL or CREATE set up, for the frame stack to run.
    pub(crate) pending: Option<Pending>,
    /// The RETURN or REVERT data: offset and length in memory.
    output: (usize, usize),
    words: EnvWords,
    /// The host of the run in progress, which [`Frame::drive`] sets and its handlers read: kept
    /// here, it takes no argument register of its own. Valid only during that run.
    host: *mut (),
    /// The code's first byte, which [`Frame::drive`] sets for the handlers that need it (the
    /// jumps, PC and the exits), so it takes no argument register either.
    code_start: *const u8,
    /// What `code` and `calldata` were borrowed for.
    _borrows: PhantomData<&'c [u8]>,
}

/// The call parameters a frame starts with (`vm/__init__.py:Evm`'s), besides its code and
/// calldata. The addresses and the value are read where the request holds them, so each is
/// copied once, into the frame, instead of into this first.
pub(crate) struct Start<'s> {
    pub meter: GasMeter,
    pub address: &'s Address,
    pub caller: &'s Address,
    pub value: &'s U256,
    pub is_static: bool,
    pub depth: usize,
}

/// The dispatch key of opcode `OP` followed by the byte `NEXT`: the two bytes at `ip` read as
/// one little-endian `u16`, so a fused pair is one key and a single opcode the 256 keys of
/// [`any_next!`].
#[cfg(test)]
struct Pair<const OP: u8, const NEXT: u8>;

#[cfg(test)]
impl<const OP: u8, const NEXT: u8> Pair<OP, NEXT> {
    const KEY: u16 = OP as u16 | (NEXT as u16) << 8;
}

/// The 256 keys of opcode `$op` followed by any byte, as one or-pattern. Every key is matched
/// by some arm, so LLVM lowers the dispatch to one dense jump table indexed by the key.
#[cfg(test)]
macro_rules! any_next {
    ($op:literal) => {
        any_next!(@ $op;
            0x00 0x01 0x02 0x03 0x04 0x05 0x06 0x07 0x08 0x09 0x0a 0x0b 0x0c 0x0d 0x0e 0x0f
            0x10 0x11 0x12 0x13 0x14 0x15 0x16 0x17 0x18 0x19 0x1a 0x1b 0x1c 0x1d 0x1e 0x1f
            0x20 0x21 0x22 0x23 0x24 0x25 0x26 0x27 0x28 0x29 0x2a 0x2b 0x2c 0x2d 0x2e 0x2f
            0x30 0x31 0x32 0x33 0x34 0x35 0x36 0x37 0x38 0x39 0x3a 0x3b 0x3c 0x3d 0x3e 0x3f
            0x40 0x41 0x42 0x43 0x44 0x45 0x46 0x47 0x48 0x49 0x4a 0x4b 0x4c 0x4d 0x4e 0x4f
            0x50 0x51 0x52 0x53 0x54 0x55 0x56 0x57 0x58 0x59 0x5a 0x5b 0x5c 0x5d 0x5e 0x5f
            0x60 0x61 0x62 0x63 0x64 0x65 0x66 0x67 0x68 0x69 0x6a 0x6b 0x6c 0x6d 0x6e 0x6f
            0x70 0x71 0x72 0x73 0x74 0x75 0x76 0x77 0x78 0x79 0x7a 0x7b 0x7c 0x7d 0x7e 0x7f
            0x80 0x81 0x82 0x83 0x84 0x85 0x86 0x87 0x88 0x89 0x8a 0x8b 0x8c 0x8d 0x8e 0x8f
            0x90 0x91 0x92 0x93 0x94 0x95 0x96 0x97 0x98 0x99 0x9a 0x9b 0x9c 0x9d 0x9e 0x9f
            0xa0 0xa1 0xa2 0xa3 0xa4 0xa5 0xa6 0xa7 0xa8 0xa9 0xaa 0xab 0xac 0xad 0xae 0xaf
            0xb0 0xb1 0xb2 0xb3 0xb4 0xb5 0xb6 0xb7 0xb8 0xb9 0xba 0xbb 0xbc 0xbd 0xbe 0xbf
            0xc0 0xc1 0xc2 0xc3 0xc4 0xc5 0xc6 0xc7 0xc8 0xc9 0xca 0xcb 0xcc 0xcd 0xce 0xcf
            0xd0 0xd1 0xd2 0xd3 0xd4 0xd5 0xd6 0xd7 0xd8 0xd9 0xda 0xdb 0xdc 0xdd 0xde 0xdf
            0xe0 0xe1 0xe2 0xe3 0xe4 0xe5 0xe6 0xe7 0xe8 0xe9 0xea 0xeb 0xec 0xed 0xee 0xef
            0xf0 0xf1 0xf2 0xf3 0xf4 0xf5 0xf6 0xf7 0xf8 0xf9 0xfa 0xfb 0xfc 0xfd 0xfe 0xff
        )
    };
    (@ $op:literal; $($next:literal)*) => {
        $(Pair::<$op, $next>::KEY)|*
    };
}

impl<'c> Frame<'c> {
    /// A bare frame at `pc` 0 with an empty stack and memory, no state gas, no calldata and
    /// the zero address. Gas above [`MAX_FRAME_GAS`] counts as `MAX_FRAME_GAS`.
    pub fn new(code: &'c Code, gas: u64, buffers: FrameBuffers) -> Self {
        let message = Message {
            caller: Address::ZERO,
            target: Address::ZERO,
            value: U256::ZERO,
            data: &[],
            is_static: false,
        };
        Self::for_message(code, GasMeter::new(gas, 0), message, buffers)
    }

    /// A frame that runs `code` for `message` on `meter`, at depth 0.
    pub fn for_message(
        code: &'c Code,
        meter: GasMeter,
        message: Message<'c>,
        buffers: FrameBuffers,
    ) -> Self {
        let FrameBuffers {
            mut stack,
            mut memory,
            ..
        } = buffers;
        memory.reset(meter.gas_left.min(MAX_FRAME_GAS));
        stack.resize(STACK_LIMIT, [0; 4]);
        let mut frame = Self {
            code: RawCode::of(code.view()),
            stack,
            height: 0,
            memory,
            pc: 0,
            gas: 0,
            meter,
            address: Address::ZERO,
            caller: Address::ZERO,
            value: U256::ZERO,
            calldata: RawCalldata::of(Calldata::Slice(message.data)),
            is_static: false,
            depth: 0,
            return_data: Vec::new(),
            pending: None,
            output: (0, 0),
            words: EnvWords::NONE,
            host: core::ptr::null_mut(),
            code_start: core::ptr::null(),
            _borrows: PhantomData,
        };
        frame.start(Start {
            meter,
            address: &message.target,
            caller: &message.caller,
            value: &message.value,
            is_static: message.is_static,
            depth: 0,
        });
        frame
    }

    /// A frame of the frame stack (`crate::frames`), which keeps it for each frame at its depth:
    /// no code, no calldata, a stack of `STACK_LIMIT` words and no memory or return data of its
    /// own, which the running frame holds.
    pub(crate) fn stacked() -> Frame<'static> {
        Frame {
            code: RawCode::of(CodeView::EMPTY),
            stack: alloc::vec![[0; 4]; STACK_LIMIT],
            height: 0,
            memory: Memory::default(),
            pc: 0,
            gas: 0,
            meter: GasMeter::default(),
            address: Address::ZERO,
            caller: Address::ZERO,
            value: U256::ZERO,
            calldata: RawCalldata::Caller { start: 0, len: 0 },
            is_static: false,
            depth: 0,
            return_data: Vec::new(),
            pending: None,
            output: (0, 0),
            words: EnvWords::NONE,
            host: core::ptr::null_mut(),
            code_start: core::ptr::null(),
            _borrows: PhantomData,
        }
    }

    /// Starts the frame over at `pc` 0 with an empty stack, keeping its buffers.
    fn start(&mut self, start: Start<'_>) {
        self.height = 0;
        self.pc = 0;
        self.gas = start.meter.gas_left.min(MAX_FRAME_GAS) as i64;
        self.meter = start.meter;
        self.address = *start.address;
        self.caller = *start.caller;
        self.value = *start.value;
        self.is_static = start.is_static;
        self.depth = start.depth;
        self.pending = None;
        self.output = (0, 0);
    }

    /// Starts a frame of the frame stack over as a new frame on `calldata`, its stack buffer
    /// kept. Its code is set before each run ([`Frame::set_code`]); until then it is the empty
    /// code, never the last frame's at this depth, whose words a later code may have taken.
    ///
    /// # Safety
    ///
    /// A `Slice` calldata stays allocated and unchanged until the frame is started over: the
    /// frame stack's is the transaction's data, which outlives every run of its frames.
    pub(crate) unsafe fn restart(&mut self, start: Start<'_>, calldata: Calldata<'_>) {
        self.code = RawCode::of(CodeView::EMPTY);
        self.calldata = RawCalldata::of(calldata);
        self.start(start);
    }

    /// The code the frame's next run runs.
    ///
    /// # Safety
    ///
    /// `code`'s words stay allocated and unchanged until the run returns: the frame stack sets
    /// a code of the block's caches before each run, and no run mutates them.
    pub(crate) unsafe fn set_code(&mut self, code: CodeView<'_>) {
        self.code = RawCode::of(code);
    }

    /// Ends a run of the frame stack's top frame: the memory and the return data go back to
    /// `memory` and `return_data`, for the next transaction, and the code's view goes with the
    /// run ([`Frame::forget_code`]).
    pub(crate) fn suspend(&mut self, memory: &mut Memory, return_data: &mut Vec<u8>) {
        self.forget_code();
        hand_over(&mut self.memory, memory);
        hand_over(&mut self.return_data, return_data);
    }

    /// Ends a run of a frame of the frame stack: the code's view, made for the run, goes with
    /// it, since the caches change before the next.
    pub(crate) fn forget_code(&mut self) {
        self.code = RawCode::of(CodeView::EMPTY);
    }

    /// Gives the frame about to run the memory and the return data.
    pub(crate) fn give_buffers(&mut self, memory: &mut Memory, return_data: &mut Vec<u8>) {
        hand_over(memory, &mut self.memory);
        hand_over(return_data, &mut self.return_data);
    }

    /// Gives `next`, the frame that runs next (a child this frame spawned, or the caller this
    /// frame returns to), the memory and the return data this frame holds: one move each,
    /// where a pass through the frame stack's own buffers took two.
    pub(crate) fn hand_buffers_to(&mut self, next: &mut Frame<'_>) {
        hand_over(&mut self.memory, &mut next.memory);
        hand_over(&mut self.return_data, &mut next.return_data);
    }

    /// The memory and the return data at once: an ending frame's output, read from the one,
    /// becomes the other.
    pub(crate) fn memory_and_return_data_mut(&mut self) -> (&mut Memory, &mut Vec<u8>) {
        (&mut self.memory, &mut self.return_data)
    }

    /// The RETURN or REVERT data that ended the frame: offset and length in its memory.
    pub(crate) fn output_range(&self) -> (usize, usize) {
        self.output
    }

    /// Sets the calldata, borrowed for the frame's life.
    #[cfg(test)]
    pub(crate) fn set_calldata(&mut self, calldata: Calldata<'c>) {
        self.calldata = RawCalldata::of(calldata);
    }

    /// The code the frame runs.
    pub(crate) fn code(&self) -> CodeView<'_> {
        // SAFETY: the `code` field is a borrowed code, the static empty code, or a view whose
        // words no one changes until the run it was made for ends, when the frame forgets it.
        unsafe { self.code.view() }
    }

    /// The frame's calldata, as kept.
    fn calldata_source(&self) -> Calldata<'_> {
        // SAFETY: as for the code (the `calldata` field).
        unsafe { self.calldata.get() }
    }

    /// The gas left; after an exceptional halt the caller forfeits it (`forfeit_remaining_gas`).
    pub fn gas_left(&self) -> u64 {
        self.gas.max(0) as u64
    }

    /// The frame's gas meter, execution gas included.
    pub fn meter(&self) -> GasMeter {
        GasMeter {
            gas_left: self.gas_left(),
            ..self.meter
        }
    }

    pub(crate) fn set_meter(&mut self, meter: GasMeter) {
        self.gas = meter.gas_left.min(MAX_FRAME_GAS) as i64;
        self.meter = meter;
    }

    /// Runs `change` on the frame's meter, the execution gas included.
    pub(crate) fn with_meter<T>(&mut self, change: impl FnOnce(&mut GasMeter) -> T) -> T {
        let mut meter = self.meter();
        let result = change(&mut meter);
        self.set_meter(meter);
        result
    }

    /// `charge_state_gas`.
    pub(crate) fn charge_state_gas(&mut self, amount: u64) -> Step {
        self.with_meter(|meter| meter.charge_state_gas(amount))
            .map_err(|OutOfGas| OUT_OF_GAS)
    }

    /// `check_gas`: out of gas unless `amount` is left, charging nothing.
    pub(crate) fn check_gas(&self, amount: u64) -> Step {
        if amount > self.gas_left() {
            return Err(OUT_OF_GAS);
        }
        Ok(())
    }

    /// The frame's calldata.
    pub(crate) fn calldata(&self) -> &[u8] {
        match self.calldata_source() {
            Calldata::Slice(data) => data,
            Calldata::Caller { start, len } => self.memory.below(start, len),
        }
    }

    /// [`Frame::calldata`]'s length without reading the range: a call grows its caller's memory
    /// over the input range before the child starts (`system::ranges`), so a range below the
    /// frame's memory is always whole, and an empty one is empty wherever it starts.
    #[inline(always)]
    pub(crate) fn calldata_len(&self) -> usize {
        match self.calldata {
            RawCalldata::Slice(_, len) | RawCalldata::Caller { len, .. } => len,
        }
    }

    /// The calldata and the frame's memory at once, for a copy from one to the other.
    pub(crate) fn calldata_and_memory_mut(&mut self) -> (&[u8], &mut [u8]) {
        // SAFETY: as for the code (the `calldata` field).
        match unsafe { self.calldata.get() } {
            Calldata::Slice(data) => (data, self.memory.bytes_mut()),
            Calldata::Caller { start, len } => {
                let (below, memory) = self.memory.split();
                let data = below
                    .get(start..start.saturating_add(len))
                    .unwrap_or_default();
                (data, memory)
            }
        }
    }

    /// The code and the frame's memory at once, for a copy from one to the other.
    pub(crate) fn code_and_memory_mut(&mut self) -> (&[u8], &mut [u8]) {
        // SAFETY: as in `Frame::code`.
        (unsafe { self.code.view() }.bytes(), self.memory.bytes_mut())
    }

    /// The return data and the frame's memory at once, for a copy from one to the other.
    pub(crate) fn return_data_and_memory_mut(&mut self) -> (&[u8], &mut [u8]) {
        (&self.return_data, self.memory.bytes_mut())
    }

    pub(crate) fn memory_ref(&self) -> &Memory {
        &self.memory
    }

    pub(crate) fn memory_mut_ref(&mut self) -> &mut Memory {
        &mut self.memory
    }

    /// Ends a precompile's frame with `bytes` as its output, at the start of its memory, which
    /// nothing else of the frame uses. The memory grows past what gas paid for by the output
    /// alone, at most `precompiles::OUTPUT_MAX` bytes.
    pub(crate) fn return_bytes(&mut self, bytes: &[u8]) -> Halt {
        self.memory.grow(bytes.len() as u64);
        let Some(slot) = self.memory.bytes_mut().get_mut(..bytes.len()) else {
            return OUT_OF_GAS;
        };
        slot.copy_from_slice(bytes);
        self.output = (0, bytes.len());
        Halt::Return
    }

    /// Ends IDENTITY's frame with its call data as its output, copied as [`Frame::return_bytes`]
    /// copies an output: a range of the caller's memory or the transaction's data, both paid for.
    pub(crate) fn return_calldata(&mut self) -> Halt {
        let len = self.calldata().len();
        self.memory.grow(len as u64);
        let (calldata, memory) = self.calldata_and_memory_mut();
        let Some(slot) = memory.get_mut(..calldata.len()) else {
            return OUT_OF_GAS;
        };
        slot.copy_from_slice(calldata);
        self.output = (0, len);
        Halt::Return
    }

    /// Makes bytes `offset .. offset + len` of the frame's memory its return data, empty past
    /// its end: what a call into IDENTITY on them returns.
    pub(crate) fn return_memory(&mut self, offset: usize, len: usize) {
        self.return_data.clear();
        self.return_data.extend_from_slice(
            self.memory
                .bytes()
                .get(offset..offset.saturating_add(len))
                .unwrap_or_default(),
        );
    }

    /// The live stack, bottom first.
    pub fn stack(&self) -> &[Word] {
        self.stack.get(..self.height).unwrap_or_default()
    }

    pub fn memory(&self) -> &[u8] {
        self.memory.bytes()
    }

    /// The data of the RETURN or REVERT that ended the frame; empty otherwise.
    pub fn output(&self) -> &[u8] {
        let (offset, len) = self.output;
        self.memory
            .bytes()
            .get(offset..offset.saturating_add(len))
            .unwrap_or_default()
    }

    pub fn into_buffers(self) -> FrameBuffers {
        FrameBuffers {
            stack: self.stack,
            memory: self.memory,
            output: self.output,
        }
    }

    /// `get_account(evm.message.current_target).balance`, for SELFBALANCE's arm of the loop: read
    /// at its first use in the run and then kept with the environment's words, which the arm
    /// pushes from. Out of line, and given the frame rather than the address: inlined, the
    /// overlay's read takes registers the loop keeps its own values in, and given the address,
    /// the loop keeps that pointer into the frame in one more. The arm tests the kept word
    /// itself, so a SELFBALANCE after the first pays no call and none of this read's register
    /// saves.
    #[inline(never)]
    fn read_own_balance<H: Host>(&mut self, host: &mut H) -> Result<(), Fatal> {
        self.words.balance = host.account(&self.address)?.balance.0;
        self.words.set |= EnvWords::BALANCE;
        Ok(())
    }

    /// Drops SELFBALANCE's kept word: a call about to be made where the frame stands may move
    /// its balance without leaving the loop. PREVRANDAO's goes with it, converted again at its
    /// next use, so this is one store rather than a read, a mask and a store on every such call.
    #[inline(always)]
    pub(crate) fn forget_own_balance(&mut self) {
        self.words.set = 0;
    }

    /// Runs a bare frame until it halts.
    pub fn run<F: Fork>(&mut self) -> Halt {
        self.run_with::<F, NoState>(&mut NoState)
    }

    /// Runs the frame until it halts, its state opcodes on `host`.
    pub fn run_with<F: Fork, H: Host>(&mut self, host: &mut H) -> Halt {
        self.drive::<F, H>(host)
    }
}

/// The arms of the opcodes the interpreter runs in line, `op!`, and the macros they are written
/// in, defined in a function whose locals carry the given names: each threaded handler, and the
/// reference loop the tests compare it with. `$d` is a literal `$`, for the defined macros' own
/// arguments; `$ret` names the macro that ends the run with a halt once the locals are saved.
/// keccak256 of nothing (`crypto::KECCAK_EMPTY`) as a stack word, which KECCAK256's in-line arm
/// pushes for an empty range without a call.
const KECCAK_EMPTY_WORD: Word = [
    0x7bfa_d804_5d85_a470,
    0xe500_b653_ca82_273b,
    0x927e_7db2_dcc7_03c0,
    0xc5d2_4601_86f7_233c,
];

macro_rules! define_ops {
    ($d:tt $this:ident, $host:ident, $ip:ident, $top:ident, $gas:ident, $base:ident,
     $last:ident, $code_start:expr, $jump_dests:expr, $ret:ident) => {
        // Saves the locals and ends the run with `$halt`.
        macro_rules! exit {
            ($d halt:expr) => {{
                $this.pc = ($ip as usize).wrapping_sub($code_start as usize);
                $this.height = ($top as usize).wrapping_add(32).wrapping_sub($base as usize) / 32;
                $this.gas = $gas;
                $ret!($d halt);
            }};
        }
        macro_rules! fail {
            ($d exception:ident) => {
                exit!(if $gas < 0 {
                    OUT_OF_GAS
                } else {
                    Halt::Exception(Exception::$d exception)
                })
            };
        }
        macro_rules! checkpoint {
            () => {
                if $gas < 0 {
                    exit!(OUT_OF_GAS);
                }
            };
        }
        // Only for a constant cost: the debt it may leave halts at the next checkpoint.
        macro_rules! charge_deferred {
            ($d cost:expr) => {
                $gas -= ($d cost) as i64;
            };
        }
        macro_rules! charge {
            ($d cost:expr) => {
                charge_deferred!($d cost);
                checkpoint!();
            };
        }
        // At least `$n` items on the stack.
        macro_rules! need {
            ($d n:expr) => {
                if ($top as usize) < ($base as usize) + 32 * ($d n - 1) {
                    fail!(StackUnderflow);
                }
            };
        }
        // Room for one more item.
        macro_rules! room {
            () => {
                if $top == $last {
                    fail!(StackOverflow);
                }
            };
        }
        // Charges opcode `$op`'s expansion to `$end` bytes and grows the memory.
        macro_rules! expand {
            ($d op:tt, $d end:expr) => {{
                let end = $d end;
                let cost = match $this.memory.expansion_cost(end, F::GAS_MEMORY_PER_WORD) {
                    Ok(cost) => cost,
                    Err(halt) => exit!(halt),
                };
                // Tested on the sign, so a frame in debt never grows its memory. The cost is
                // at most `MAX_WORDS`' price, far inside `i64`.
                charge!(cost);
                grow_memory!($d op, end);
            }};
        }
        // The memory growth itself, a call. A threaded handler grows in line within the
        // buffer's room and leaves taking more to `$op`'s full handler, which saves its
        // registers in the frame around the call.
        macro_rules! grow_memory {
            ($d op:tt, $d end:expr) => {
                $this.memory.grow($d end)
            };
        }
        // Where an in-line arm that may call out starts: MLOAD and MSTORE among others. A threaded
        // handler notes its registers there, to start the opcode over from them.
        macro_rules! begin {
            () => {};
        }
        // Grows the memory for opcode `$op`'s 32-byte access at `$offset`, past its end.
        macro_rules! grow_to_word {
            ($d op:tt, $d offset:expr) => {
                match memory::range_end(&$d offset, &[32, 0, 0, 0]) {
                    Ok(end) => expand!($d op, end),
                    Err(halt) => exit!(halt),
                }
            };
        }
        // The memory offset of a 32-byte access at `$offset`, after any expansion it needs.
        macro_rules! word_at {
            ($d op:tt, $d offset:expr) => {{
                let offset: Word = $d offset;
                let memory_len = $this.memory.len() as u64;
                // Inside when the word starts at least 32 bytes before the end, which needs a
                // memory of at least one word: one subtraction and two compares.
                let inside = offset[1] | offset[2] | offset[3] == 0
                    && memory_len
                        .checked_sub(32)
                        .is_some_and(|last| offset[0] <= last);
                if !inside {
                    grow_to_word!($d op, offset)
                }
                offset[0] as usize
            }};
        }
        // Grows the memory for opcode `$op`'s 1-byte access at `$offset`, past its end.
        macro_rules! grow_to_byte {
            ($d op:tt, $d offset:expr) => {
                match memory::range_end(&$d offset, &[1, 0, 0, 0]) {
                    Ok(end) => expand!($d op, end),
                    Err(halt) => exit!(halt),
                }
            };
        }
        // The memory offset of a 1-byte access at `$offset`, after any expansion it needs.
        macro_rules! byte_at {
            ($d op:tt, $d offset:expr) => {{
                let offset: Word = $d offset;
                if offset[1] | offset[2] | offset[3] != 0
                    || offset[0] >= $this.memory.len() as u64
                {
                    grow_to_byte!($d op, offset)
                }
                offset[0] as usize
            }};
        }
        // Whether `$dest` is a JUMPDEST of the code. The bitmap ends at the code's zero `FRONT`
        // word, so a word below `code_start` is either the bitmap's or that one, and no bit past
        // the end of the code is set; bounding by `code_start` keeps the code's length out of
        // the loop.
        macro_rules! is_jump_dest {
            ($d dest:expr) => {{
                let dest: Word = $d dest;
                let target = dest[0];
                let word = $jump_dests.wrapping_add((target / 64) as usize);
                dest[1] | dest[2] | dest[3] == 0
                    && (word as usize) < ($code_start as usize)
                    && (*word >> (target % 64)) & 1 != 0
            }};
        }
        // Continues at the JUMPDEST `$dest` and past it.
        macro_rules! jump {
            ($d dest:expr) => {{
                let dest: Word = $d dest;
                if !is_jump_dest!(dest) {
                    fail!(InvalidJumpDest);
                }
                $ip = $code_start.add(dest[0] as usize + 1);
            }};
        }
        // The jump's own `$cost` and its landing JUMPDEST's, charged at once. The spec charges
        // the jump, checks `$dest`, and charges the JUMPDEST where it lands, so a destination
        // that is no JUMPDEST halts as such when only the JUMPDEST's gas is missing. A debt
        // from before the jump leaves even its own `$cost` unpaid, so the test is also the
        // jump's checkpoint.
        macro_rules! charge_jump {
            ($d cost:expr, $d dest:expr) => {
                $gas -= ($d cost + F::GAS_JUMPDEST) as i64;
                if $gas < 0 {
                    // Not `fail!`: the counter is negative only by the JUMPDEST's gas, which
                    // the spec charges after it checks the destination.
                    if $gas + F::GAS_JUMPDEST as i64 >= 0 && !is_jump_dest!($d dest) {
                        exit!(Halt::Exception(Exception::InvalidJumpDest));
                    }
                    exit!(OUT_OF_GAS);
                }
            };
        }
        macro_rules! push {
            ($d value:expr, $d immediate:expr) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                room!();
                $top = $top.add(1);
                put($top, $d value);
                $ip = $ip.add(1 + $d immediate);
            }};
        }
        macro_rules! push_small {
            ($d n:literal) => {
                push!([immediate_bytes::<$d n>($ip), 0, 0, 0], $d n)
            };
        }
        macro_rules! push_wide {
            ($d n:literal) => {
                push!(immediate_words::<$d n>($ip), $d n)
            };
        }
        // Whether a 32-byte word is nonzero, its low limb first: a JUMPI condition is most
        // often 0 or 1.
        macro_rules! nonzero {
            ($d word:expr) => {{
                let word: &Word = $d word;
                word[0] != 0 || word[1] | word[2] | word[3] != 0
            }};
        }
        // Leaves `$place` where it is, as the value the code after works from: on ZisK an empty
        // `asm!` reading and writing its register. LLVM then neither folds a later offset into
        // the value before (which keeps that value alive, a copy on every path) nor moves code
        // across, so a PUSH that runs alone pays only for its shape tests.
        macro_rules! settle {
            ($d place:expr) => {
                #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
                core::arch::asm!(
                    "/* {0} */",
                    inout(reg) $d place,
                    options(pure, nomem, nostack, preserves_flags)
                );
            };
        }
        // Counts shape `$shape` in the tests.
        macro_rules! shape_ran {
            ($d shape:literal) => {
                #[cfg(test)]
                note_shape($d shape);
            };
        }
        // The rest of a gas-burning loop, from right after the gas test's JUMPI is not taken:
        // PUSH1 1 ADD PUSH2 z POP PUSH1 L JUMP, back to the JUMPDEST at L, 9 bytes before the
        // PUSH1 1, that starts the test PUSH2 x GAS LT PUSH1 e JUMPI. Its code is checked once
        // (code does not change while it runs, and L must be a JUMPDEST); then whole iterations
        // run one at a time, each the eleven opcodes from the PUSH1 1 through the next JUMPI,
        // while none of them can halt and the JUMPI is not taken: the gas left covers the whole
        // iteration's fixed cost and, after the opcodes before GAS, is at least `x`, so GAS
        // pushes at least `x`, LT pushes 0 and the JUMPI falls through. Each iteration charges
        // its opcodes' gas and adds 1 to the counter with ADD's carry; POP and the pushes leave
        // the stack as it was, and the stack, checked once, holds the counter and room for the
        // two items an iteration pushes. Then the opcodes run alone from the PUSH1 1, as without
        // this, so the iteration that would halt or leave the loop runs as they run it.
        macro_rules! gas_loop {
            ($d bound:expr) => {{
                let at = $ip;
                let landing = at.wrapping_sub(9);
                if (landing as usize) >= ($code_start as usize)
                    && *at == 0x60
                    && *at.add(1) == 0x01
                    && *at.add(2) == 0x01
                    && *at.add(3) == 0x61
                    && *at.add(6) == 0x50
                    && *at.add(7) == 0x60
                    && *at.add(9) == 0x56
                    && *landing == 0x5b
                    && usize::from(*at.add(8))
                        == (landing as usize).wrapping_sub($code_start as usize)
                    && is_jump_dest!([u64::from(*at.add(8)), 0, 0, 0])
                    && ($top as usize) >= ($base as usize)
                    && ($top as usize) + 64 <= ($last as usize)
                {
                    // PUSH1 1, ADD, PUSH2 z, POP, PUSH1 L, JUMP, L's JUMPDEST, PUSH2 x and GAS:
                    // what is charged before GAS pushes the gas left.
                    let before_test = (5 * F::GAS_VERY_LOW
                        + 2 * F::GAS_BASE
                        + F::GAS_MID
                        + F::GAS_JUMPDEST) as i64;
                    // Then LT, PUSH1 e and the JUMPI not taken.
                    let iteration = before_test + (2 * F::GAS_VERY_LOW + F::GAS_HIGH) as i64;
                    let bound = $d bound as i64;
                    while $gas >= iteration && $gas - before_test >= bound {
                        shape_ran!(13);
                        $gas -= iteration;
                        let item = &mut *$top;
                        item[0] = item[0].wrapping_add(1);
                        if item[0] == 0 {
                            // The carry, into the limbs above until one does not wrap.
                            for limb in &mut item[1..] {
                                *limb = limb.wrapping_add(1);
                                if *limb != 0 {
                                    break;
                                }
                            }
                        }
                    }
                }
            }};
        }
        // PUSH1 or PUSH2 (`$n` immediate bytes) by the opcode after its immediate. A shape runs
        // the opcodes' arms with the pushed value kept out of the stack: their gas in the same
        // order, each halt where the opcodes alone halt (only a jump's own test can halt in a
        // shape), the stack and `ip` as they leave them. A shape runs only from a stack and a
        // gas counter on which none of its opcodes can halt before that test; a JUMPI with no
        // condition under the destination underflows as it does after the PUSH alone. Before
        // any other opcode the PUSH runs alone, and reads its next dispatch key after the tests
        // to hand it to `dispatch_key!`.
        //
        // - PUSHn dest JUMP and PUSHn dest JUMPI: a jump to the immediate, the JUMPI's condition
        //   the item under it.
        // - With `$gas`, PUSH2 x GAS LT PUSH1 y JUMPI, the gas test: a jump to `y` when the gas
        //   left after GAS is below `x`, with nothing pushed.
        // - With `$gas`, PUSH2 x POP PUSH1 y JUMP: a jump to `y`, with nothing pushed. Gas-burning
        //   loops jump back this way; compilers do not emit it, so elsewhere it costs only one
        //   more byte test on the lone PUSH2s that reach it.
        //
        // Each test costs every PUSH that runs alone after it, so a handler tests only where it
        // pays: in compiled contract code a PUSH2 often feeds a jump and a PUSH1 almost never,
        // so every PUSH2 tests for the jumps (except after MSTORE or PUSH0, where it rarely
        // does); a PUSH2 run alone tests for the gas test too; and PUSH1 tests for the jumps only
        // after POP, where gas-burning loops jump back. Other code that reaches those last two
        // tests pays one byte compare each (a PUSH2 before GAS, a PUSH1 after POP).
        macro_rules! push_shapes {
            ($d n:literal, $d gas:expr) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                room!();
                settle!($gas);
                let value = immediate_bytes::<$d n>($ip);
                $ip = $ip.add(1 + $d n);
                settle!($ip);
                // The tests read single bytes: ZisK proves a compare or mask of a byte from its
                // frequent-operation table at no cost, but pays for one of the 16-bit dispatch
                // key, and a byte read costs a third of the key's. Only a PUSH that runs alone
                // reads the key, after its tests.
                let follower = *$ip;
                let class = follower & 0xfe;
                // The gas left after GAS's charge, when the gas test's last condition is reached.
                #[allow(unused_mut)] // `settle!` writes it on ZisK only.
                let mut gas_after: i64;
                if class == 0x56 {
                    #[allow(unused_mut)] // `settle!` writes it on ZisK only.
                    let mut target = value;
                    if $d n == 1 {
                        // A PUSH1 destination's known range below 256 would make LLVM address
                        // its bitmap word with a zero-extending `sh3add.uw`, which ZisK runs as
                        // an extra paid `and`.
                        settle!(target);
                    }
                    let dest: Word = [target, 0, 0, 0];
                    if follower & 1 == 0 {
                        shape_ran!(0);
                        charge_jump!(F::GAS_MID, dest);
                        jump!(dest);
                    } else if ($top as usize) < ($base as usize) {
                        $top = $top.add(1);
                        put($top, dest);
                        fail!(StackUnderflow);
                    } else {
                        shape_ran!(1);
                        let taken = nonzero!(&*$top);
                        $top = $top.sub(1);
                        if taken {
                            charge_jump!(F::GAS_HIGH, dest);
                            jump!(dest);
                        } else {
                            charge_deferred!(F::GAS_HIGH);
                            $ip = $ip.add(1);
                        }
                    }
                } else if $d gas
                    && follower == 0x5a
                    && *$ip.add(1) == 0x10
                    && *$ip.add(2) == 0x60
                    && *$ip.add(4) == 0x57
                    // Each test its own branch: the empty `asm!` keeps LLVM from joining the
                    // last ones into one condition, whose setting compares ZisK pays for.
                    && {
                        #[allow(unused_mut)] // `settle!` writes it on ZisK only.
                        let mut next = $top.add(1);
                        settle!(next);
                        next != $last
                    }
                    && {
                        gas_after = $gas - F::GAS_BASE as i64;
                        settle!(gas_after);
                        gas_after >= 0
                    }
                {
                    shape_ran!(2);
                    // GAS's tested charge, which this gas passes: GAS pushes what is left after
                    // it, and LT compares that with `x`.
                    $gas = gas_after;
                    let below = ($gas as u64) < value;
                    // LT and PUSH1 y.
                    charge_deferred!(F::GAS_VERY_LOW + F::GAS_VERY_LOW);
                    let dest: Word = [u64::from(*$ip.add(3)), 0, 0, 0];
                    $ip = $ip.add(4);
                    if below {
                        charge_jump!(F::GAS_HIGH, dest);
                        jump!(dest);
                    } else {
                        charge_deferred!(F::GAS_HIGH);
                        $ip = $ip.add(1);
                        gas_loop!(value);
                    }
                } else if $d gas
                    && follower == 0x50
                    && *$ip.add(1) == 0x60
                    && *$ip.add(3) == 0x56
                {
                    shape_ran!(5);
                    // POP takes the pushed `x` back and PUSH1 y takes its slot, which the
                    // PUSH's room test found free: neither can halt, and both charge deferred.
                    charge_deferred!(F::GAS_BASE + F::GAS_VERY_LOW);
                    #[allow(unused_mut)] // `settle!` writes it on ZisK only.
                    let mut target = u64::from(*$ip.add(2));
                    // As for a PUSH1 jump above: a plain `sh3add` for the bitmap word.
                    settle!(target);
                    let dest: Word = [target, 0, 0, 0];
                    // At the JUMP, as POP PUSH1 leaves `ip` for it.
                    $ip = $ip.add(3);
                    charge_jump!(F::GAS_MID, dest);
                    jump!(dest);
                } else {
                    let key = pair_at($ip);
                    $top = $top.add(1);
                    put($top, [value, 0, 0, 0]);
                    dispatch_key!(key);
                }
            }};
        }
        // PUSH2 run alone and PUSH1 after POP, the handlers with shapes of their own; a fused
        // pair's PUSH2 is `op!(0x61)`.
        macro_rules! push2_alone {
            () => {
                if fused!() {
                    push_shapes!(2, true)
                } else {
                    push_small!(2)
                }
            };
        }
        macro_rules! push1_jumps {
            () => {
                if fused!() {
                    push_shapes!(1, false)
                } else {
                    push_small!(1)
                }
            };
        }
        // PUSH1 1 ADD, the increment compilers emit for counters: the top item plus one, written
        // over it with nothing pushed, when the invoker's `fused!()` is true and the stack holds
        // an item, so neither opcode can halt (PUSH1's room is tested first, and both charge
        // their gas deferred, as they do alone); else PUSH1 alone, reading the next dispatch key
        // to hand it to `dispatch_key!`, so a lone ADD underflows as it does after the PUSH. Only the
        // dispatch key of PUSH1 with immediate 1 runs this, so no other PUSH1 pays the test.
        //
        // With `fused!()`, a PUSH1 1 before PUSH1 goes on to `masks!`, the invoker's way to run
        // `push1_mask!`: solc's mask PUSH1 1 PUSH1 1 PUSH1 n SHL SUB (type(uint160).max and the
        // like).
        macro_rules! increment {
            () => {{
                charge_deferred!(F::GAS_VERY_LOW);
                room!();
                settle!($gas);
                $ip = $ip.add(2);
                settle!($ip);
                // PUSH1 1 alone: the item pushed, and the next dispatch key read and dispatched.
                macro_rules! alone {
                    () => {{
                        let key = pair_at($ip);
                        $top = $top.add(1);
                        put($top, [1, 0, 0, 0]);
                        dispatch_key!(key);
                    }};
                }
                // The follower alone, one byte, as in `push_shapes!`: a test on the 16-bit key
                // would cost ZisK a paid mask where a byte's compare is free.
                if fused!() && *$ip == 0x01 {
                    // The stack's test after the follower's, so a PUSH1 1 before any other
                    // opcode pays only for the follower's: the empty `asm!` keeps LLVM from
                    // folding both into one branch.
                    settle!($top);
                    if ($top as usize) >= ($base as usize) {
                        shape_ran!(4);
                        // ADD's.
                        charge_deferred!(F::GAS_VERY_LOW);
                        let item = &mut *$top;
                        item[0] = item[0].wrapping_add(1);
                        if item[0] == 0 {
                            // The carry, into the limbs above until one does not wrap.
                            for limb in &mut item[1..] {
                                *limb = limb.wrapping_add(1);
                                if *limb != 0 {
                                    break;
                                }
                            }
                        }
                        $ip = $ip.add(1);
                    } else {
                        alone!()
                    }
                } else if fused!() && *$ip == 0x60 {
                    masks!()
                } else {
                    alone!()
                }
            }};
        }
        // PUSH1 `$imm` by the opcode after it, for the immediates whose followers solc emits
        // most: 0x20 before ADD (a pointer stepped by a word) and MSTORE, 0x40, the free memory
        // pointer's slot, before MLOAD and MSTORE, and every other immediate given a handler of
        // its own before SHL and SHR, a shift by a constant (0xe0 SHR, the selector's, 0xa0 SHL,
        // an address's, and the like). With the invoker's `fused!()`, a shape runs where none of
        // its opcodes can halt: the ADD, the MSTORE and the shifts with an item under the pushed
        // one, the memory accesses within the memory as it is, so that neither grows it. Each
        // opcode charges its gas deferred, as it does alone. Else PUSH1 alone, reading the next
        // dispatch key to hand it to `dispatch_key!`. Only the dispatch keys of these immediates
        // run this, so no other PUSH1 pays the tests.
        macro_rules! push1_led {
            ($d imm:literal) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                room!();
                settle!($gas);
                $ip = $ip.add(2);
                settle!($ip);
                let follower = *$ip;
                if fused!()
                    && $d imm == 0x20
                    && follower == 0x01
                    && ($top as usize) >= ($base as usize)
                {
                    shape_ran!(7);
                    // ADD's.
                    charge_deferred!(F::GAS_VERY_LOW);
                    let item = &mut *$top;
                    let (low, carry) = item[0].overflowing_add($d imm);
                    item[0] = low;
                    if carry {
                        // The carry, into the limbs above until one does not wrap.
                        for limb in &mut item[1..] {
                            *limb = limb.wrapping_add(1);
                            if *limb != 0 {
                                break;
                            }
                        }
                    }
                    $ip = $ip.add(1);
                } else if fused!()
                    && $d imm == 0x40
                    && follower == 0x51
                    && $this.memory.len() >= 0x60
                {
                    shape_ran!(8);
                    // MLOAD's.
                    charge_deferred!(F::GAS_VERY_LOW);
                    $top = $top.add(1);
                    put($top, load_word($this.memory.bytes().as_ptr().add($d imm)));
                    $ip = $ip.add(1);
                } else if fused!()
                    && ($d imm == 0x20 || $d imm == 0x40)
                    && follower == 0x52
                    && ($top as usize) >= ($base as usize)
                    && $this.memory.len() >= $d imm + 32
                {
                    shape_ran!(9);
                    // MSTORE's.
                    charge_deferred!(F::GAS_VERY_LOW);
                    store_word($this.memory.bytes_mut().as_mut_ptr().add($d imm), &*$top);
                    $top = $top.sub(1);
                    $ip = $ip.add(1);
                } else if fused!()
                    && $d imm != 0x20
                    && follower == 0x1b
                    && ($top as usize) >= ($base as usize)
                {
                    shape_ran!(10);
                    // SHL's, the item shifted by the constant where it lies.
                    charge_deferred!(F::GAS_VERY_LOW);
                    put($top, crate::bitwise::shl(&[$d imm, 0, 0, 0], &*$top));
                    $ip = $ip.add(1);
                } else if fused!()
                    && $d imm != 0x20
                    && follower == 0x1c
                    && ($top as usize) >= ($base as usize)
                {
                    shape_ran!(11);
                    // SHR's.
                    charge_deferred!(F::GAS_VERY_LOW);
                    put($top, crate::bitwise::shr(&[$d imm, 0, 0, 0], &*$top));
                    $ip = $ip.add(1);
                } else {
                    let key = pair_at($ip);
                    $top = $top.add(1);
                    put($top, [$d imm, 0, 0, 0]);
                    dispatch_key!(key);
                }
            }};
        }
        // solc's mask PUSH1 1 PUSH1 1 PUSH1 n SHL SUB, the constant (1 << n) - 1, after a PUSH1 1
        // that `increment!` charged and found room for, with `ip` at the PUSH1 after it: pushed,
        // where none of its opcodes can halt, with room for its three pushes. Each opcode charges
        // its gas deferred, as it does alone. Else PUSH1 1 alone: its item pushed, `ip` at the
        // next opcode.
        macro_rules! push1_mask {
            () => {{
                if *$ip.add(1) == 0x01
                    && *$ip.add(2) == 0x60
                    && *$ip.add(4) == 0x1b
                    && *$ip.add(5) == 0x03
                    && ($top as usize) + 64 < ($last as usize)
                {
                    shape_ran!(6);
                    // PUSH1 1, PUSH1 n, SHL and SUB's.
                    charge_deferred!(4 * F::GAS_VERY_LOW);
                    let shift = *$ip.add(3);
                    let (full, partial) = (usize::from(shift / 64), shift % 64);
                    let ones = (1u64 << partial).wrapping_sub(1);
                    let mask: Word = core::array::from_fn(|index| {
                        if index < full {
                            u64::MAX
                        } else if index == full {
                            ones
                        } else {
                            0
                        }
                    });
                    $top = $top.add(1);
                    put($top, mask);
                    $ip = $ip.add(6);
                } else {
                    $top = $top.add(1);
                    put($top, [1, 0, 0, 0]);
                }
            }};
        }
        // GAS LT PUSH1 y JUMPI, a gas test (`x` on the stack, most often from a PUSH2): a jump to
        // `y` when the gas left after GAS is below `x`, with `x` popped and nothing pushed,
        // when the invoker's `fused!()` is true and neither GAS nor LT can halt; else GAS and LT
        // alone. Tested in the GAS LT pair, for an `x` the lone PUSH2's test did not take.
        macro_rules! gas_test {
            () => {{
                if fused!()
                    && *$ip.add(2) == 0x60
                    && *$ip.add(4) == 0x57
                    && ($top as usize) >= ($base as usize)
                    && $top != $last
                    && $gas >= F::GAS_BASE as i64
                {
                    shape_ran!(2);
                    // GAS's tested charge, which this gas passes; LT compares the gas left with
                    // `x`.
                    $gas -= F::GAS_BASE as i64;
                    let x = &*$top;
                    let below = x[1] | x[2] | x[3] != 0 || ($gas as u64) < x[0];
                    $top = $top.sub(1);
                    // LT and PUSH1 y.
                    charge_deferred!(F::GAS_VERY_LOW + F::GAS_VERY_LOW);
                    let dest: Word = [u64::from(*$ip.add(3)), 0, 0, 0];
                    $ip = $ip.add(4);
                    if below {
                        charge_jump!(F::GAS_HIGH, dest);
                        jump!(dest);
                    } else {
                        charge_deferred!(F::GAS_HIGH);
                        $ip = $ip.add(1);
                    }
                } else {
                    op!(0x5a);
                    op!(0x10);
                }
            }};
        }
        // DUP1 PUSH4 x EQ PUSH2 y JUMPI, a selector test: a jump to `y` when the top item is
        // `x`, with nothing pushed, when the invoker's `fused!()` is true and none of the five
        // can halt before the JUMPI's own test; else DUP1 and PUSH4 alone, PUSH4 handing its
        // next dispatch key to `dispatch_key!`.
        macro_rules! selector {
            () => {{
                let key = pair_at($ip.add(6));
                if fused!()
                    && key == 0x14 | 0x61 << 8
                    && *$ip.add(10) == 0x57
                    && ($top as usize) >= ($base as usize)
                    && ($last as usize) - ($top as usize) >= 64
                {
                    shape_ran!(3);
                    // DUP1, PUSH4, EQ and PUSH2, all deferred.
                    charge_deferred!(4 * F::GAS_VERY_LOW);
                    let selector = immediate_bytes::<4>($ip.add(1));
                    let item = &*$top;
                    let equal = item[0] == selector && item[1] | item[2] | item[3] == 0;
                    let dest: Word = [immediate_bytes::<2>($ip.add(7)), 0, 0, 0];
                    $ip = $ip.add(10);
                    if equal {
                        charge_jump!(F::GAS_HIGH, dest);
                        jump!(dest);
                    } else {
                        charge_deferred!(F::GAS_HIGH);
                        $ip = $ip.add(1);
                    }
                } else {
                    op!(0x80);
                    op!(0x63);
                    dispatch_key!(key);
                }
            }};
        }
        // `stack.py` `dup_n` and `swap_n` charge before they check the stack. DUP's copy is one
        // DMA copy (`copy_word`). `dup_kept!` writes it limb by limb instead, for the pairs where
        // that costs less than the DMA copy: DUP2 AND, OR and XOR, and the DUP2 SLT and DUP2 SAR
        // cycles, whose next arm reads the copy at once, from the limbs already in registers.
        macro_rules! dup {
            ($d n:literal) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                need!($d n);
                room!();
                copy_word($top.add(1), $top.sub($d n - 1));
                $top = $top.add(1);
                $ip = $ip.add(1);
            }};
        }
        // Used by the threaded handlers' pairs; the reference loop runs every DUP through `dup!`,
        // which leaves the same stack.
        #[allow(unused_macros)]
        macro_rules! dup_kept {
            ($d n:literal) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                need!($d n);
                room!();
                put($top.add(1), *$top.sub($d n - 1));
                $top = $top.add(1);
                $ip = $ip.add(1);
            }};
        }
        // The deeper item comes up by one DMA copy (`copy_word`), and the top goes down by four
        // stores of the limbs read before it. `swap_kept!` moves both items limb by limb instead,
        // for the pairs of one SWAP twice, where LLVM reuses the first SWAP's limbs for the second
        // and the copies cost more than the loads they save.
        macro_rules! swap {
            ($d n:literal) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                need!($d n + 1);
                let first = *$top;
                copy_word($top, $top.sub($d n));
                put($top.sub($d n), first);
                $ip = $ip.add(1);
            }};
        }
        // SAR computed in line on the stack words (`bitwise::sar`), for the DUP2 SAR pair's
        // cycle, where it costs less than the zkvmcall `op!(0x1d)` runs. The reference loop runs
        // every SAR through `op!(0x1d)`, which gives the same word.
        #[allow(unused_macros)]
        macro_rules! sar_kept {
            () => {
                binary!(F::GAS_VERY_LOW, |s, x| bitwise::sar(s, x))
            };
        }
        // Used by the threaded handlers' pairs; the reference loop runs every SWAP through
        // `swap!`, which leaves the same stack.
        #[allow(unused_macros)]
        macro_rules! swap_kept {
            ($d n:literal) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                need!($d n + 1);
                let first = *$top;
                put($top, *$top.sub($d n));
                put($top.sub($d n), first);
                $ip = $ip.add(1);
            }};
        }
        // `second = f(top, second)`, one item popped.
        macro_rules! binary {
            ($d cost:expr, |$d a:ident, $d b:ident| $d result:expr) => {{
                need!(2);
                charge_deferred!($d cost);
                let $d a = &*$top;
                let $d b = &*$top.sub(1);
                let result: Word = $d result;
                $top = $top.sub(1);
                put($top, result);
                $ip = $ip.add(1);
            }};
        }
        macro_rules! compare {
            (|$d a:ident, $d b:ident| $d condition:expr) => {
                binary!(F::GAS_VERY_LOW, |$d a, $d b| [u64::from($d condition), 0, 0, 0])
            };
        }
        // `second = f(top, second)` written in place by `f`, which reads both first: a result
        // returned by value would go through a stack temporary.
        macro_rules! binary_into {
            ($d cost:expr, $d f:path) => {{
                need!(2);
                charge_deferred!($d cost);
                $d f($top, $top.sub(1), $top.sub(1));
                $top = $top.sub(1);
                $ip = $ip.add(1);
            }};
        }
        // `third = f(top, second, third)` written in place, two items popped, as `binary_into!`.
        macro_rules! ternary_into {
            ($d cost:expr, $d f:path) => {{
                need!(3);
                charge_deferred!($d cost);
                $d f($top, $top.sub(1), $top.sub(2), $top.sub(2));
                $top = $top.sub(2);
                $ip = $ip.add(1);
            }};
        }
        macro_rules! unary {
            ($d cost:expr, |$d a:ident| $d result:expr) => {{
                need!(1);
                charge_deferred!($d cost);
                let $d a = &*$top;
                let result: Word = $d result;
                put($top, result);
                $ip = $ip.add(1);
            }};
        }
        // Pushes `$value`, a value with no immediate.
        macro_rules! push_value {
            ($d cost:expr, $d value:expr) => {{
                charge_deferred!($d cost);
                room!();
                $top = $top.add(1);
                put($top, $d value);
                $ip = $ip.add(1);
            }};
        }
        // Pushes the address word `self.words.$slot`, converted from `$address` at its first
        // use.
        macro_rules! push_env {
            ($d slot:ident, $d address:expr) => {
                push_value!(
                    F::GAS_BASE,
                    if $this.words.$d slot[3] != 0 {
                        let [low, middle, high, _] = $this.words.$d slot;
                        [low, middle, high, 0]
                    } else {
                        let [low, middle, high, _] = environment::address_word($d address);
                        $this.words.$d slot = [low, middle, high, EnvWords::ADDRESS_SET];
                        [low, middle, high, 0]
                    }
                )
            };
        }
        // Saves the locals, runs the out-of-line handler of `$op` and takes the locals back.
        // The checkpoint comes first: `Frame::charge` lets a zero cost through on a negative
        // counter (RETURN and REVERT within memory), some handlers read state before they
        // charge, and an invalid opcode would report its own exception.
        macro_rules! cold {
            ($d op:expr) => {{
                checkpoint!();
                $this.pc = ($ip as usize).wrapping_sub($code_start as usize);
                $this.height = ($top as usize).wrapping_add(32).wrapping_sub($base as usize) / 32;
                $this.gas = $gas;
                let handler = Cold::<F, H>::TABLE[usize::from($d op)];
                if let Err(halt) = handler($this, $host) {
                    $ret!(halt);
                }
                // The handler borrowed the stack, so pointers into it are taken anew.
                $base = $this.stack.as_mut_ptr();
                $last = $base.wrapping_add($this.stack.len().wrapping_sub(1));
                $ip = $code_start.add($this.pc);
                $top = $base.add($this.height).wrapping_sub(1);
                $gas = $this.gas;
            }};
        }

        // Runs opcode `$op` through its out-of-line handler, for the cases its in-line arm
        // leaves: here a call; a threaded handler starts the opcode over in its cold handler.
        macro_rules! slow {
            ($d op:tt) => {
                cold!($d op as u8)
            };
        }
        // Grows the memory for opcode `$op`'s copy to `$end` bytes, past its end.
        macro_rules! grow_to_range {
            ($d op:tt, $d end:expr) => {
                expand!($d op, $d end)
            };
        }
        // CALLDATACOPY, CODECOPY and RETURNDATACOPY (`environment.py`) of fewer than 2^32
        // bytes, to an offset below 2^32 (any offset when empty), from a return data range
        // inside the return data. The copy and its expansion are charged as one before any
        // byte moves, and bytes past the source's end are zeros. Every other case runs whole in
        // the out-of-line handler, which halts on a return data range past its end only after
        // both charges.
        macro_rules! copy {
            ($d op:tt) => {{
                begin!();
                need!(3);
                let dest = *$top;
                let start = *$top.sub(1);
                let size = *$top.sub(2);
                let in_range = size[1] | size[2] | size[3] == 0
                    && size[0] < 1 << 32
                    && (size[0] == 0 || dest[1] | dest[2] | dest[3] == 0 && dest[0] < 1 << 32);
                let in_source = $d op != 0x3e
                    || start[1] | start[2] | start[3] == 0
                        && start[0]
                            .checked_add(size[0])
                            .is_some_and(|end| end <= $this.return_data.len() as u64);
                if !(in_range && in_source) {
                    slow!($d op)
                } else {
                    let size = size[0];
                    charge_deferred!(F::GAS_VERY_LOW + F::GAS_COPY_PER_WORD * size.div_ceil(32));
                    let end = dest[0] + size;
                    if size > 0 && end > $this.memory.len() as u64 {
                        grow_to_range!($d op, end)
                    } else {
                        checkpoint!();
                    }
                    if size > 0 {
                        let (data, memory) = match $d op {
                            0x37 => $this.calldata_and_memory_mut(),
                            0x39 => $this.code_and_memory_mut(),
                            _ => $this.return_data_and_memory_mut(),
                        };
                        let from = match start {
                            [low, 0, 0, 0] => usize::try_from(low).unwrap_or(usize::MAX),
                            _ => usize::MAX,
                        };
                        let available = data.get(from..).unwrap_or_default();
                        let at = dest[0] as usize;
                        if let Some(destination) = memory.get_mut(at..at + size as usize) {
                            let copied = available.len().min(destination.len());
                            let (head, tail) = destination.split_at_mut(copied);
                            head.copy_from_slice(available.get(..copied).unwrap_or_default());
                            if !tail.is_empty() {
                                tail.fill(0);
                            }
                        }
                    }
                    $top = $top.sub(3);
                    $ip = $ip.add(1);
                }
            }};
        }

        // The arm of each opcode run in line, with `ip` at the opcode: a threaded handler's
        // body, and in the reference loop the whole arm of a single opcode or each half of a
        // fused pair's.
        #[cfg(not(feature = "add256-inplace"))]
        macro_rules! add_sub {
            (0x01) => {
                binary!(F::GAS_VERY_LOW, |a, b| U256(*a).wrapping_add(U256(*b)).0)
            };
            (0x03) => {
                binary!(F::GAS_VERY_LOW, |a, b| U256(*a).wrapping_sub(U256(*b)).0)
            };
        }
        #[cfg(feature = "add256-inplace")]
        macro_rules! add_sub {
            (0x01) => {{
                need!(2);
                charge_deferred!(F::GAS_VERY_LOW);
                arith::add_sub_in_place($top, $top.sub(1), false);
                $top = $top.sub(1);
                $ip = $ip.add(1);
            }};
            (0x03) => {{
                need!(2);
                charge_deferred!(F::GAS_VERY_LOW);
                arith::add_sub_in_place($top, $top.sub(1), true);
                $top = $top.sub(1);
                $ip = $ip.add(1);
            }};
        }
        macro_rules! op {
            (0x00) => {{
                checkpoint!();
                exit!(Halt::Stop)
            }};
            (0x01) => {
                add_sub!(0x01)
            };
            (0x02) => {
                binary_into!(F::GAS_LOW, arith::mul_into)
            };
            (0x03) => {
                add_sub!(0x03)
            };
            (0x04) => {
                binary_into!(F::GAS_LOW, arith::div_into)
            };
            (0x05) => {{
                need!(2);
                charge_deferred!(F::GAS_LOW);
                arith::signed_div_in_place($top, $top.sub(1));
                $top = $top.sub(1);
                $ip = $ip.add(1);
            }};
            (0x06) => {
                binary_into!(F::GAS_LOW, arith::rem_into)
            };
            (0x07) => {{
                need!(2);
                charge_deferred!(F::GAS_LOW);
                arith::signed_rem_in_place($top, $top.sub(1));
                $top = $top.sub(1);
                $ip = $ip.add(1);
            }};
            (0x08) => {
                ternary_into!(F::GAS_MID, arith::add_mod_into)
            };
            (0x09) => {
                ternary_into!(F::GAS_MID, arith::mul_mod_into)
            };
            (0x0b) => {
                binary_into!(F::GAS_LOW, arith::sign_extend_into)
            };
            (0x10) => {
                compare!(|a, b| U256(*a) < U256(*b))
            };
            (0x11) => {
                compare!(|a, b| U256(*a) > U256(*b))
            };
            (0x12) => {
                compare!(|a, b| U256(*a).signed_cmp(&U256(*b)).is_lt())
            };
            (0x13) => {
                binary_into!(F::GAS_VERY_LOW, arith::signed_greater_into)
            };
            (0x14) => {
                compare!(|a, b| a == b)
            };
            (0x15) => {
                unary!(F::GAS_VERY_LOW, |a| [
                    u64::from(a[0] | a[1] | a[2] | a[3] == 0),
                    0,
                    0,
                    0
                ])
            };
            (0x16) => {
                binary!(F::GAS_VERY_LOW, |a, b| (U256(*a) & U256(*b)).0)
            };
            (0x17) => {
                binary!(F::GAS_VERY_LOW, |a, b| (U256(*a) | U256(*b)).0)
            };
            (0x18) => {
                binary!(F::GAS_VERY_LOW, |a, b| (U256(*a) ^ U256(*b)).0)
            };
            (0x19) => {
                unary!(F::GAS_VERY_LOW, |a| (!U256(*a)).0)
            };
            (0x1a) => {
                binary_into!(F::GAS_VERY_LOW, bitwise::byte_into)
            };
            (0x1b) => {
                binary_into!(F::GAS_VERY_LOW, bitwise::shl_into)
            };
            (0x1c) => {
                binary_into!(F::GAS_VERY_LOW, bitwise::shr_into)
            };
            (0x1d) => {
                binary_into!(F::GAS_VERY_LOW, bitwise::sar_into)
            };
            (0x1e) => {
                unary!(F::GAS_LOW, |a| [
                    u64::from(U256(*a).leading_zeros()),
                    0,
                    0,
                    0
                ])
            };
            // `keccak.py` `keccak` of an empty range (any offset) or of one inside the memory, so
            // of fewer than 2^25 bytes (`memory::MAX_WORDS`): 30 gas and 6 a word, charged before
            // the memory is read. A range that grows the memory and every other case run whole
            // in the out-of-line handler. The empty range stays here too and pushes its constant
            // hash without a call: the handler saves its registers for the hash on every path, so
            // a trip to the cold handler would cost an empty hash more than that constant.
            (0x20) => {{
                begin!();
                need!(2);
                let offset = *$top;
                let size = *$top.sub(1);
                let memory_len = $this.memory.len() as u64;
                if size[1] | size[2] | size[3] != 0
                    || size[0] != 0
                        && (offset[1] | offset[2] | offset[3] != 0
                            || offset[0] > memory_len
                            || memory_len - offset[0] < size[0])
                {
                    slow!(0x20)
                } else {
                    let size = size[0];
                    charge!(F::GAS_KECCAK256 + F::GAS_KECCAK256_PER_WORD * size.div_ceil(32));
                    $top = $top.sub(1);
                    // An empty range reads nothing, and its hash is a constant.
                    if size == 0 {
                        put($top, KECCAK_EMPTY_WORD);
                    } else {
                        // SAFETY: the range was checked above to lie in the memory, which
                        // nothing writes or moves until the hash returns.
                        let data = core::slice::from_raw_parts(
                            $this.memory.bytes().as_ptr().add(offset[0] as usize),
                            size as usize,
                        );
                        let hash = $host.keccak256(data);
                        put($top, U256::from_be_bytes(&hash.0).0);
                    }
                    $ip = $ip.add(1);
                }
            }};
            // `storage.py` `sload` once its slot is looked up: a slot the host answers, warm and
            // read before ([`Host::warm_storage_at`]), for 100 gas and its value; any other through
            // [`storage::load_slot`], the out-of-line handler's own accesses. A frame short of a
            // cold access (one in debt too) runs whole in the out-of-line handler, which tells a
            // warm slot without adding an entry.
            (0x54) => {{
                begin!();
                need!(1);
                if $gas < F::GAS_COLD_STORAGE_ACCESS as i64 {
                    slow!(0x54)
                } else {
                    let key = B256(U256(*$top).to_be_bytes());
                    let slot = $host.slot(&$this.address, &key);
                    let value = match $host.warm_storage_at(&slot) {
                        Some(value) => {
                            charge!(F::GAS_WARM_ACCESS);
                            value
                        }
                        None => {
                            let read = storage::load_slot::<F, H>($host, &slot, |cost| {
                                $gas -= cost as i64;
                                if $gas < 0 { Err(OUT_OF_GAS) } else { Ok(()) }
                            });
                            match read {
                                Ok(value) => value,
                                Err(halt) => exit!(halt),
                            }
                        }
                    };
                    put($top, value.0);
                    $ip = $ip.add(1);
                }
            }};
            // `sstore` in a frame that is not static and holds the gas of the dearest SSTORE, a
            // cold slot set from zero: no stipend sentry or charge can halt it, so its host calls,
            // its refunds and its charges run in its out-of-line handler's order with no halt
            // between them but a failed read's. BPO2's ([`storage::sstore_reading_first`]) reads
            // the slot before it warms it; the others' ([`storage::sstore`]) warm it first and
            // charge state gas too, from the reservoir and then from the gas left. Every other
            // case runs whole in the out-of-line handler.
            (0x55) => {{
                begin!();
                let dearest = if F::READS_BEFORE_CHECKS {
                    F::GAS_COLD_STORAGE_ACCESS
                        + F::GAS_STORAGE_SET
                            .max(
                                F::GAS_COLD_STORAGE_WRITE
                                    .saturating_sub(F::GAS_COLD_STORAGE_ACCESS),
                            )
                            .max(F::GAS_WARM_ACCESS)
                } else {
                    F::GAS_COLD_STORAGE_ACCESS + F::GAS_STORAGE_WRITE + F::STATE_GAS_STORAGE_SET
                }
                .max(F::GAS_CALL_STIPEND + 1);
                // The static check first: `storage::sstore` makes it before its pops. In the
                // reference loop `slow!` returns, so each case is an arm of its own.
                if $this.is_static {
                    slow!(0x55)
                } else {
                    need!(2);
                    if $gas < dearest as i64 {
                        slow!(0x55)
                    } else if F::READS_BEFORE_CHECKS {
                        shape_ran!(12);
                        let key = B256(U256(*$top).to_be_bytes());
                        let new_value = U256(*$top.sub(1));
                        let slot = $host.slot(&$this.address, &key);
                        let original = match $host.storage_original(&slot) {
                            Ok(value) => value,
                            Err(fatal) => exit!(Halt::Abort(fatal)),
                        };
                        let current = match $host.storage(&slot) {
                            Ok(value) => value,
                            Err(fatal) => exit!(Halt::Abort(fatal)),
                        };
                        let mut gas_cost = 0;
                        if !$host.is_slot_warm(&slot) {
                            $host.warm_slot(&slot);
                            gas_cost += F::GAS_COLD_STORAGE_ACCESS;
                        }
                        if original == current && current != new_value {
                            gas_cost += if original.is_zero() {
                                F::GAS_STORAGE_SET
                            } else {
                                F::GAS_COLD_STORAGE_WRITE
                                    .saturating_sub(F::GAS_COLD_STORAGE_ACCESS)
                            };
                        } else {
                            gas_cost += F::GAS_WARM_ACCESS;
                        }
                        if current != new_value {
                            let refunds = &mut $this.meter.refund_counter;
                            if !original.is_zero() && !current.is_zero() && new_value.is_zero() {
                                *refunds = refunds.saturating_add(F::REFUND_STORAGE_CLEAR);
                            }
                            if !original.is_zero() && current.is_zero() {
                                *refunds = refunds.saturating_sub(F::REFUND_STORAGE_CLEAR);
                            }
                            if original == new_value {
                                let restored = if original.is_zero() {
                                    F::GAS_STORAGE_SET.saturating_sub(F::GAS_WARM_ACCESS)
                                } else {
                                    F::GAS_COLD_STORAGE_WRITE
                                        .saturating_sub(F::GAS_COLD_STORAGE_ACCESS)
                                        .saturating_sub(F::GAS_WARM_ACCESS)
                                };
                                *refunds = refunds.saturating_add(restored as i64);
                            }
                        }
                        // At most `dearest`, which the frame holds.
                        charge_deferred!(gas_cost);
                        $host.set_storage(&slot, new_value);
                        $top = $top.sub(2);
                        $ip = $ip.add(1);
                    } else {
                        shape_ran!(12);
                        let key = B256(U256(*$top).to_be_bytes());
                        let new_value = U256(*$top.sub(1));
                        let slot = $host.slot(&$this.address, &key);
                        let is_cold = !$host.is_slot_warm(&slot);
                        let mut gas_cost = if is_cold {
                            F::GAS_COLD_STORAGE_ACCESS
                        } else {
                            F::GAS_WARM_ACCESS
                        };
                        if is_cold {
                            $host.warm_slot(&slot);
                        }
                        let original = match $host.storage_original(&slot) {
                            Ok(value) => value,
                            Err(fatal) => exit!(Halt::Abort(fatal)),
                        };
                        let current = match $host.storage(&slot) {
                            Ok(value) => value,
                            Err(fatal) => exit!(Halt::Abort(fatal)),
                        };
                        // `Frame::meter`, with the gas this handler holds.
                        let mut meter = GasMeter {
                            gas_left: $gas.max(0) as u64,
                            ..$this.meter
                        };
                        let moved_from_original = original == current && current != new_value;
                        if moved_from_original {
                            gas_cost += F::GAS_STORAGE_WRITE;
                        }
                        if current != new_value {
                            let refunds = &mut meter.refund_counter;
                            if !original.is_zero() && !current.is_zero() && new_value.is_zero() {
                                *refunds = refunds.saturating_add(F::REFUND_STORAGE_CLEAR);
                            }
                            if !original.is_zero() && current.is_zero() {
                                *refunds = refunds.saturating_sub(F::REFUND_STORAGE_CLEAR);
                            }
                            if original == new_value {
                                *refunds = refunds.saturating_add(F::GAS_STORAGE_WRITE as i64);
                            }
                        }
                        let state_gas = if moved_from_original && original.is_zero() {
                            F::STATE_GAS_STORAGE_SET
                        } else {
                            0
                        };
                        if current != new_value && original == new_value && original.is_zero() {
                            meter.credit_state_gas_refund(F::STATE_GAS_STORAGE_SET);
                        }
                        let charged = meter
                            .charge_gas(gas_cost)
                            .and_then(|()| meter.charge_state_gas(state_gas));
                        // `Frame::set_meter`.
                        $gas = meter.gas_left.min(MAX_FRAME_GAS) as i64;
                        $this.meter = meter;
                        if charged.is_err() {
                            exit!(OUT_OF_GAS);
                        }
                        $host.set_storage(&slot, new_value);
                        $top = $top.sub(2);
                        $ip = $ip.add(1);
                    }
                }
            }};
            (0x30) => {
                push_env!(address, &$this.address)
            };
            (0x32) => {
                push_env!(origin, &$host.tx().origin)
            };
            (0x33) => {
                push_env!(caller, &$this.caller)
            };
            (0x34) => {
                push_value!(F::GAS_BASE, $this.value.0)
            };
            // `calldataload` of a word inside the calldata or wholly past its end; one that
            // straddles the end, read zero-padded, runs in the out-of-line handler.
            // The calldata is read where it lies, with no lookup: a caller's range is whole below
            // the frame's memory while the frame runs ([`Frame::calldata_len`]), so
            // [`Memory::below`]'s bounds tests always pass, and its first byte is `start` past the
            // shared buffer's. A word is read only where 32 bytes of the calldata hold it.
            (0x35) => {{
                begin!();
                need!(1);
                let (data, len) = match $this.calldata {
                    RawCalldata::Slice(data, len) => (data, len),
                    RawCalldata::Caller { start, len } => {
                        debug_assert!(start.saturating_add(len) <= $this.memory.base_offset());
                        ($this.memory.buffer().wrapping_add(start), len)
                    }
                };
                let available = match *$top {
                    [low, 0, 0, 0] => (len as u64).saturating_sub(low),
                    _ => 0,
                };
                if (1..32).contains(&available) {
                    slow!(0x35)
                } else {
                    let word = if available == 0 {
                        [0; 4]
                    } else {
                        load_word(data.add((*$top)[0] as usize))
                    };
                    charge_deferred!(F::GAS_VERY_LOW);
                    put($top, word);
                    $ip = $ip.add(1);
                }
            }};
            (0x36) => {
                push_value!(F::GAS_BASE, [$this.calldata_len() as u64, 0, 0, 0])
            };
            (0x38) => {
                push_value!(F::GAS_BASE, [$this.code().len() as u64, 0, 0, 0])
            };
            (0x3d) => {
                push_value!(F::GAS_BASE, [$this.return_data.len() as u64, 0, 0, 0])
            };
            (0x3a) => {
                push_value!(F::GAS_BASE, $host.tx().gas_price.0)
            };
            (0x37) => {
                copy!(0x37)
            };
            (0x39) => {
                copy!(0x39)
            };
            (0x3e) => {
                copy!(0x3e)
            };
            (0x41) => {
                push_env!(coinbase, &$host.block().coinbase)
            };
            (0x42) => {
                push_value!(F::GAS_BASE, [$host.block().timestamp, 0, 0, 0])
            };
            (0x43) => {
                push_value!(F::GAS_BASE, [$host.block().number, 0, 0, 0])
            };
            (0x44) => {
                push_value!(
                    F::GAS_BASE,
                    if $this.words.set & EnvWords::PREV_RANDAO != 0 {
                        $this.words.prev_randao
                    } else {
                        let word = U256::from_be_bytes(&$host.block().prev_randao.0).0;
                        $this.words.prev_randao = word;
                        $this.words.set |= EnvWords::PREV_RANDAO;
                        word
                    }
                )
            };
            (0x45) => {
                push_value!(F::GAS_BASE, [$host.block().gas_limit, 0, 0, 0])
            };
            (0x46) => {
                push_value!(F::GAS_BASE, $host.block().chain_id.0)
            };
            // `self_balance` reads the account after its charge and before the push can
            // overflow, so a full stack still makes the account a read of the list.
            (0x47) => {{
                charge!(F::GAS_LOW);
                if $this.words.set & EnvWords::BALANCE == 0 {
                    if let Err(fatal) = $this.read_own_balance($host) {
                        exit!(Halt::Abort(fatal));
                    }
                }
                room!();
                $top = $top.add(1);
                put($top, $this.words.balance);
                $ip = $ip.add(1);
            }};
            (0x48) => {
                push_value!(F::GAS_BASE, $host.block().base_fee_per_gas.0)
            };
            // `blob_hash` pops its index before it charges.
            (0x49) => {{
                need!(1);
                charge_deferred!(F::GAS_VERY_LOW);
                let hash = match *$top {
                    [index, 0, 0, 0] => usize::try_from(index)
                        .ok()
                        .and_then(|index| $host.tx().blob_hashes.hash_at(index))
                        .map_or([0; 4], |hash| U256::from_be_bytes(hash).0),
                    _ => [0; 4],
                };
                put($top, hash);
                $ip = $ip.add(1);
            }};
            // `blob_base_fee` prices the blob gas after its charge, and a price past 2^256 raises
            // there, before the push could overflow the stack.
            (0x4a) => {{
                charge_deferred!(F::GAS_BASE);
                let Some(fee) = $host.block().blob_base_fee else {
                    checkpoint!();
                    exit!(Halt::Abort(Fatal::Arithmetic))
                };
                room!();
                $top = $top.add(1);
                put($top, fee.0);
                $ip = $ip.add(1);
            }};
            (0x4b) => {
                push_value!(F::GAS_BASE, [$host.block().slot_number, 0, 0, 0])
            };
            (0x50) => {{
                need!(1);
                charge_deferred!(F::GAS_BASE);
                $top = $top.sub(1);
                $ip = $ip.add(1);
            }};
            (0x51) => {{
                begin!();
                need!(1);
                charge_deferred!(F::GAS_VERY_LOW);
                let at = word_at!(0x51, *$top);
                put($top, load_word($this.memory.bytes().as_ptr().add(at)));
                $ip = $ip.add(1);
            }};
            (0x52) => {{
                begin!();
                need!(2);
                charge_deferred!(F::GAS_VERY_LOW);
                let at = word_at!(0x52, *$top);
                store_word($this.memory.bytes_mut().as_mut_ptr().add(at), &*$top.sub(1));
                $top = $top.sub(2);
                $ip = $ip.add(1);
            }};
            // `memory.py` `mstore8` pops both items before it charges.
            (0x53) => {{
                begin!();
                need!(2);
                charge_deferred!(F::GAS_VERY_LOW);
                let at = byte_at!(0x53, *$top);
                *$this.memory.bytes_mut().as_mut_ptr().add(at) = (*$top.sub(1))[0] as u8;
                $top = $top.sub(2);
                $ip = $ip.add(1);
            }};
            (0x56) => {{
                need!(1);
                let dest = *$top;
                $top = $top.sub(1);
                charge_jump!(F::GAS_MID, dest);
                jump!(dest);
            }};
            (0x57) => {{
                need!(2);
                let condition = &*$top.sub(1);
                let dest = $top;
                $top = $top.sub(2);
                // A condition is most often 0 or 1, so its low limb decides first.
                if condition[0] != 0 || condition[1] | condition[2] | condition[3] != 0 {
                    charge_jump!(F::GAS_HIGH, *dest);
                    jump!(*dest);
                } else {
                    charge_deferred!(F::GAS_HIGH);
                    $ip = $ip.add(1);
                }
            }};
            (0x58) => {
                push_value!(
                    F::GAS_BASE,
                    [($ip as u64).wrapping_sub($code_start as u64), 0, 0, 0]
                )
            };
            (0x59) => {
                push_value!(F::GAS_BASE, [$this.memory.len() as u64, 0, 0, 0])
            };
            // The value is read after the tested charge: GAS reports what is left after
            // its own 2, and never the counter of a frame in debt.
            (0x5a) => {{
                charge!(F::GAS_BASE);
                room!();
                $top = $top.add(1);
                put($top, [$gas as u64, 0, 0, 0]);
                $ip = $ip.add(1);
            }};
            (0x5b) => {{
                charge_deferred!(F::GAS_JUMPDEST);
                $ip = $ip.add(1);
            }};
            // `tload` pops its key before it charges; the read changes nothing.
            (0x5c) => {{
                need!(1);
                charge_deferred!(F::GAS_TLOAD);
                let key = B256(U256(*$top).to_be_bytes());
                put($top, $host.transient(&$this.address, &key).0);
                $ip = $ip.add(1);
            }};
            // `tstore` checks the static flag before its pops, and charges before the write.
            (0x5d) => {{
                if $this.is_static {
                    fail!(WriteInStaticContext);
                }
                need!(2);
                charge!(F::GAS_TSTORE);
                let key = B256(U256(*$top).to_be_bytes());
                $host.set_transient(&$this.address, &key, U256(*$top.sub(1)));
                $top = $top.sub(2);
                $ip = $ip.add(1);
            }};
            // `memory.py` `mcopy` of fewer than 2^32 bytes between offsets below 2^32 (any
            // offsets when empty). The copy and the expansion of both ranges, which reaches the
            // farther end, are charged as one before any byte moves. Every other case runs whole
            // in the out-of-line handler.
            (0x5e) => {{
                begin!();
                need!(3);
                let dest = *$top;
                let source = *$top.sub(1);
                let size = *$top.sub(2);
                let in_range = size[1] | size[2] | size[3] == 0
                    && size[0] < 1 << 32
                    && (size[0] == 0
                        || dest[1] | dest[2] | dest[3] | source[1] | source[2] | source[3] == 0
                            && dest[0] < 1 << 32
                            && source[0] < 1 << 32);
                if !in_range {
                    slow!(0x5e)
                } else {
                    let size = size[0];
                    charge_deferred!(F::GAS_VERY_LOW + F::GAS_COPY_PER_WORD * size.div_ceil(32));
                    let end = dest[0].max(source[0]) + size;
                    if size > 0 && end > $this.memory.len() as u64 {
                        grow_to_range!(0x5e, end)
                    } else {
                        checkpoint!();
                    }
                    if size > 0 {
                        let (from, to) = (source[0] as usize, dest[0] as usize);
                        let size = size as usize;
                        let memory = $this.memory.bytes_mut();
                        // Not `copy_within`: it is a call, which makes the handler save its
                        // registers on every path. Both ranges are checked to lie in the memory.
                        if from + size <= memory.len() && to + size <= memory.len() {
                            let base = memory.as_mut_ptr();
                            core::ptr::copy(base.add(from), base.add(to), size);
                        }
                    }
                    $top = $top.sub(3);
                    $ip = $ip.add(1);
                }
            }};
            (0x5f) => {
                push_value!(F::GAS_BASE, [0; 4])
            };
            (0x60) => {
                push_small!(1)
            };
            (0x61) => {
                if fused!() {
                    push_shapes!(2, false)
                } else {
                    push_small!(2)
                }
            };
            (0x62) => {
                push_small!(3)
            };
            (0x63) => {
                push_small!(4)
            };
            (0x64) => {
                push_wide!(5)
            };
            (0x65) => {
                push_wide!(6)
            };
            (0x66) => {
                push_wide!(7)
            };
            (0x67) => {
                push_wide!(8)
            };
            (0x68) => {
                push_wide!(9)
            };
            (0x69) => {
                push_wide!(10)
            };
            (0x6a) => {
                push_wide!(11)
            };
            (0x6b) => {
                push_wide!(12)
            };
            (0x6c) => {
                push_wide!(13)
            };
            (0x6d) => {
                push_wide!(14)
            };
            (0x6e) => {
                push_wide!(15)
            };
            (0x6f) => {
                push_wide!(16)
            };
            (0x70) => {
                push_wide!(17)
            };
            (0x71) => {
                push_wide!(18)
            };
            (0x72) => {
                push_wide!(19)
            };
            (0x73) => {
                push_wide!(20)
            };
            (0x74) => {
                push_wide!(21)
            };
            (0x75) => {
                push_wide!(22)
            };
            (0x76) => {
                push_wide!(23)
            };
            (0x77) => {
                push_wide!(24)
            };
            (0x78) => {
                push_wide!(25)
            };
            (0x79) => {
                push_wide!(26)
            };
            (0x7a) => {
                push_wide!(27)
            };
            (0x7b) => {
                push_wide!(28)
            };
            (0x7c) => {
                push_wide!(29)
            };
            (0x7d) => {
                push_wide!(30)
            };
            (0x7e) => {
                push_wide!(31)
            };
            (0x7f) => {
                push_wide!(32)
            };
            (0x80) => {
                dup!(1)
            };
            (0x81) => {
                dup!(2)
            };
            (0x82) => {
                dup!(3)
            };
            (0x83) => {
                dup!(4)
            };
            (0x84) => {
                dup!(5)
            };
            (0x85) => {
                dup!(6)
            };
            (0x86) => {
                dup!(7)
            };
            (0x87) => {
                dup!(8)
            };
            (0x88) => {
                dup!(9)
            };
            (0x89) => {
                dup!(10)
            };
            (0x8a) => {
                dup!(11)
            };
            (0x8b) => {
                dup!(12)
            };
            (0x8c) => {
                dup!(13)
            };
            (0x8d) => {
                dup!(14)
            };
            (0x8e) => {
                dup!(15)
            };
            (0x8f) => {
                dup!(16)
            };
            (0x90) => {
                swap!(1)
            };
            (0x91) => {
                swap!(2)
            };
            (0x92) => {
                swap!(3)
            };
            (0x93) => {
                swap!(4)
            };
            (0x94) => {
                swap!(5)
            };
            (0x95) => {
                swap!(6)
            };
            (0x96) => {
                swap!(7)
            };
            (0x97) => {
                swap!(8)
            };
            (0x98) => {
                swap!(9)
            };
            (0x99) => {
                swap!(10)
            };
            (0x9a) => {
                swap!(11)
            };
            (0x9b) => {
                swap!(12)
            };
            (0x9c) => {
                swap!(13)
            };
            (0x9d) => {
                swap!(14)
            };
            (0x9e) => {
                swap!(15)
            };
            (0x9f) => {
                swap!(16)
            };
            // `stack.py` `dupn`, `swapn` and `exchange` charge, decode the immediate,
            // then check the stack. A fork without them leaves the byte to the cold
            // table, which holds it invalid.
            (0xe6) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                let Ok(n) = decode_single(*$ip.add(1)) else {
                    fail!(InvalidParameter)
                };
                need!(n);
                room!();
                put($top.add(1), *$top.sub(n - 1));
                $top = $top.add(1);
                $ip = $ip.add(2);
            }};
            (0xe7) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                let Ok(n) = decode_single(*$ip.add(1)) else {
                    fail!(InvalidParameter)
                };
                need!(n + 1);
                let first = *$top;
                put($top, *$top.sub(n));
                put($top.sub(n), first);
                $ip = $ip.add(2);
            }};
            (0xe8) => {{
                charge_deferred!(F::GAS_VERY_LOW);
                let Ok((n, m)) = decode_pair(*$ip.add(1)) else {
                    fail!(InvalidParameter)
                };
                // `decode_pair` gives `n < m`, so `m` is the deeper item.
                need!(m + 1);
                let first = *$top.sub(n);
                put($top.sub(n), *$top.sub(m));
                put($top.sub(m), first);
                $ip = $ip.add(2);
            }};
        }
    };
}

mod threaded;

impl<'c> Frame<'c> {
    /// The reference loop the tests compare the threaded handlers with: one `match` on the
    /// opcode and the byte after it, with the fused pairs when `PAIRS`; without them every opcode
    /// runs alone.
    #[cfg(test)]
    #[inline(always)]
    fn run_dispatch<F: Fork, H: Host, const PAIRS: bool>(&mut self, host: &mut H) -> Halt {
        // The host may not be the last run's.
        self.words.clear();
        let code_start = self.code().start();
        let jump_dests = self.code().jump_dest_words();
        let mut base = self.stack.as_mut_ptr();
        // The last slot; a push onto it overflows. Found from the buffer's length, which is
        // `STACK_LIMIT`, rather than from the constant, which the loop would otherwise keep in a
        // register of its own for the reload after a cold handler.
        let mut last = base.wrapping_add(self.stack.len().wrapping_sub(1));
        let mut ip = code_start.wrapping_add(self.pc);
        // The top item, one slot below `base` when the stack is empty, so taking one item checks
        // `top` against `base` itself.
        let mut top = base.wrapping_add(self.height).wrapping_sub(1);
        let mut gas = self.gas;
        macro_rules! ret {
            ($halt:expr) => {
                return $halt
            };
        }
        define_ops!($ self, host, ip, top, gas, base, last, code_start, jump_dests, ret);
        // The shapes run with the fused pairs, as the threaded handlers run them; the loop reads
        // every dispatch key itself.
        macro_rules! fused {
            () => {
                PAIRS
            };
        }
        macro_rules! dispatch_key {
            ($key:expr) => {{
                let _ = $key;
            }};
        }
        // solc's mask after a PUSH1 1, in line.
        macro_rules! masks {
            () => {
                push1_mask!()
            };
        }

        // SAFETY: the loop keeps two invariants. `ip` points into the padded code buffer: at
        // most 32 bytes past the end of the code, where the padding holds zeros (STOP) and the
        // byte after `ip` that the dispatch also reads is still padding, and a jump only lands
        // before the end. `top` is within the stack buffer whenever an item is
        // read or written: `need!` and `room!` precede every pop and push. A memory access is
        // within the memory once `word_at!` ran.
        unsafe {
            loop {
                let pair = pair_at(ip);
                match pair {
                    // The fused pairs, each its two opcodes' arms in sequence.
                    Pair::<0x50, 0x50>::KEY if PAIRS => {
                        // POP POP
                        op!(0x50);
                        op!(0x50);
                    }
                    Pair::<0x15, 0x61>::KEY if PAIRS => {
                        // ISZERO PUSH2
                        op!(0x15);
                        op!(0x61);
                    }
                    Pair::<0x90, 0x50>::KEY if PAIRS => {
                        // SWAP1 POP
                        op!(0x90);
                        op!(0x50);
                    }
                    Pair::<0x52, 0x60>::KEY if PAIRS => {
                        // MSTORE PUSH1
                        op!(0x52);
                        op!(0x60);
                    }
                    Pair::<0x50, 0x56>::KEY if PAIRS => {
                        // POP JUMP
                        op!(0x50);
                        op!(0x56);
                    }
                    Pair::<0x14, 0x61>::KEY if PAIRS => {
                        // EQ PUSH2
                        op!(0x14);
                        op!(0x61);
                    }
                    Pair::<0x80, 0x63>::KEY if PAIRS => {
                        // DUP1 PUSH4, or the selector test DUP1 PUSH4 EQ PUSH2 JUMPI
                        selector!();
                    }
                    Pair::<0x91, 0x50>::KEY if PAIRS => {
                        // SWAP2 POP
                        op!(0x91);
                        op!(0x50);
                    }
                    Pair::<0x91, 0x90>::KEY if PAIRS => {
                        // SWAP2 SWAP1
                        op!(0x91);
                        op!(0x90);
                    }
                    Pair::<0x01, 0x90>::KEY if PAIRS => {
                        // ADD SWAP1
                        op!(0x01);
                        op!(0x90);
                    }
                    Pair::<0x82, 0x01>::KEY if PAIRS => {
                        // DUP3 ADD
                        op!(0x82);
                        op!(0x01);
                    }
                    Pair::<0x90, 0x56>::KEY if PAIRS => {
                        // SWAP1 JUMP
                        op!(0x90);
                        op!(0x56);
                    }
                    Pair::<0x50, 0x60>::KEY if PAIRS => {
                        // POP PUSH1
                        op!(0x50);
                        push1_jumps!();
                    }
                    Pair::<0x60, 0x01>::KEY if PAIRS => {
                        // PUSH1 1, or the increment PUSH1 1 ADD
                        increment!();
                    }
                    Pair::<0x60, 0x20>::KEY if PAIRS => {
                        // PUSH1 0x20, or PUSH1 0x20 ADD or MSTORE
                        push1_led!(0x20);
                    }
                    Pair::<0x60, 0x40>::KEY if PAIRS => {
                        // PUSH1 0x40, or PUSH1 0x40 MLOAD, MSTORE, SHL or SHR
                        push1_led!(0x40);
                    }
                    Pair::<0x60, 0x05>::KEY if PAIRS => {
                        // PUSH1 0x05, or PUSH1 0x05 SHL or SHR
                        push1_led!(0x05);
                    }
                    Pair::<0x60, 0x7f>::KEY if PAIRS => {
                        // PUSH1 0x7f, or PUSH1 0x7f SHL or SHR
                        push1_led!(0x7f);
                    }
                    Pair::<0x60, 0x80>::KEY if PAIRS => {
                        // PUSH1 0x80, or PUSH1 0x80 SHL or SHR
                        push1_led!(0x80);
                    }
                    Pair::<0x60, 0xa0>::KEY if PAIRS => {
                        // PUSH1 0xa0, or PUSH1 0xa0 SHL or SHR
                        push1_led!(0xa0);
                    }
                    Pair::<0x60, 0xe0>::KEY if PAIRS => {
                        // PUSH1 0xe0, or PUSH1 0xe0 SHL or SHR
                        push1_led!(0xe0);
                    }
                    Pair::<0x60, 0xf0>::KEY if PAIRS => {
                        // PUSH1 0xf0, or PUSH1 0xf0 SHL or SHR
                        push1_led!(0xf0);
                    }
                    Pair::<0x60, 0xf8>::KEY if PAIRS => {
                        // PUSH1 0xf8, or PUSH1 0xf8 SHL or SHR
                        push1_led!(0xf8);
                    }
                    Pair::<0x60, 0xff>::KEY if PAIRS => {
                        // PUSH1 0xff, or PUSH1 0xff SHL or SHR
                        push1_led!(0xff);
                    }
                    Pair::<0x10, 0x15>::KEY if PAIRS => {
                        // LT ISZERO
                        op!(0x10);
                        op!(0x15);
                    }
                    Pair::<0x01, 0x52>::KEY if PAIRS => {
                        // ADD MSTORE
                        op!(0x01);
                        op!(0x52);
                    }
                    Pair::<0x81, 0x52>::KEY if PAIRS => {
                        // DUP2 MSTORE
                        op!(0x81);
                        op!(0x52);
                    }
                    Pair::<0x81, 0x10>::KEY if PAIRS => {
                        // DUP2 LT
                        op!(0x81);
                        op!(0x10);
                    }
                    Pair::<0x90, 0x61>::KEY if PAIRS => {
                        // SWAP1 PUSH2
                        op!(0x90);
                        op!(0x61);
                    }
                    Pair::<0x1b, 0x03>::KEY if PAIRS => {
                        // SHL SUB
                        op!(0x1b);
                        op!(0x03);
                    }
                    Pair::<0x90, 0x60>::KEY if PAIRS => {
                        // SWAP1 PUSH1
                        op!(0x90);
                        op!(0x60);
                    }
                    Pair::<0x81, 0x01>::KEY if PAIRS => {
                        // DUP2 ADD
                        op!(0x81);
                        op!(0x01);
                    }
                    Pair::<0x01, 0x51>::KEY if PAIRS => {
                        // ADD MLOAD
                        op!(0x01);
                        op!(0x51);
                    }
                    Pair::<0x50, 0x61>::KEY if PAIRS => {
                        // POP PUSH2
                        op!(0x50);
                        op!(0x61);
                    }
                    Pair::<0x90, 0x81>::KEY if PAIRS => {
                        // SWAP1 DUP2
                        op!(0x90);
                        op!(0x81);
                    }
                    Pair::<0x92, 0x91>::KEY if PAIRS => {
                        // SWAP3 SWAP2
                        op!(0x92);
                        op!(0x91);
                    }
                    Pair::<0x81, 0x90>::KEY if PAIRS => {
                        // DUP2 SWAP1
                        op!(0x81);
                        op!(0x90);
                    }
                    Pair::<0x01, 0x61>::KEY if PAIRS => {
                        // ADD PUSH2
                        op!(0x01);
                        op!(0x61);
                    }
                    Pair::<0x11, 0x15>::KEY if PAIRS => {
                        // GT ISZERO
                        op!(0x11);
                        op!(0x15);
                    }
                    Pair::<0x80, 0x82>::KEY if PAIRS => {
                        // DUP1 DUP3
                        op!(0x80);
                        op!(0x82);
                    }
                    Pair::<0x90, 0x91>::KEY if PAIRS => {
                        // SWAP1 SWAP2
                        op!(0x90);
                        op!(0x91);
                    }
                    Pair::<0x51, 0x60>::KEY if PAIRS => {
                        // MLOAD PUSH1
                        op!(0x51);
                        op!(0x60);
                    }
                    Pair::<0x92, 0x50>::KEY if PAIRS => {
                        // SWAP3 POP
                        op!(0x92);
                        op!(0x50);
                    }
                    Pair::<0x82, 0x81>::KEY if PAIRS => {
                        // DUP3 DUP2
                        op!(0x82);
                        op!(0x81);
                    }
                    Pair::<0x83, 0x01>::KEY if PAIRS => {
                        // DUP4 ADD
                        op!(0x83);
                        op!(0x01);
                    }
                    Pair::<0x11, 0x61>::KEY if PAIRS => {
                        // GT PUSH2
                        op!(0x11);
                        op!(0x61);
                    }
                    Pair::<0x10, 0x61>::KEY if PAIRS => {
                        // LT PUSH2
                        op!(0x10);
                        op!(0x61);
                    }
                    Pair::<0x82, 0x61>::KEY if PAIRS => {
                        // DUP3 PUSH2
                        op!(0x82);
                        op!(0x61);
                    }
                    Pair::<0x81, 0x81>::KEY if PAIRS => {
                        // DUP2 DUP2
                        op!(0x81);
                        op!(0x81);
                    }
                    Pair::<0x01, 0x60>::KEY if PAIRS => {
                        // ADD PUSH1
                        op!(0x01);
                        op!(0x60);
                    }
                    Pair::<0x81, 0x61>::KEY if PAIRS => {
                        // DUP2 PUSH2
                        op!(0x81);
                        op!(0x61);
                    }
                    Pair::<0x80, 0x60>::KEY if PAIRS => {
                        // DUP1 PUSH1
                        op!(0x80);
                        op!(0x60);
                    }
                    Pair::<0x02, 0x60>::KEY if PAIRS => {
                        // MUL PUSH1
                        op!(0x02);
                        op!(0x60);
                    }
                    Pair::<0x50, 0x91>::KEY if PAIRS => {
                        // POP SWAP2
                        op!(0x50);
                        op!(0x91);
                    }
                    Pair::<0x16, 0x81>::KEY if PAIRS => {
                        // AND DUP2
                        op!(0x16);
                        op!(0x81);
                    }
                    Pair::<0x01, 0x92>::KEY if PAIRS => {
                        // ADD SWAP3
                        op!(0x01);
                        op!(0x92);
                    }
                    Pair::<0x16, 0x60>::KEY if PAIRS => {
                        // AND PUSH1
                        op!(0x16);
                        op!(0x60);
                    }
                    Pair::<0x80, 0x15>::KEY if PAIRS => {
                        // DUP1 ISZERO
                        op!(0x80);
                        op!(0x15);
                    }
                    Pair::<0x51, 0x80>::KEY if PAIRS => {
                        // MLOAD DUP1
                        op!(0x51);
                        op!(0x80);
                    }
                    Pair::<0x90, 0x80>::KEY if PAIRS => {
                        // SWAP1 DUP1
                        op!(0x90);
                        op!(0x80);
                    }
                    Pair::<0x84, 0x01>::KEY if PAIRS => {
                        // DUP5 ADD
                        op!(0x84);
                        op!(0x01);
                    }
                    Pair::<0x03, 0x90>::KEY if PAIRS => {
                        // SUB SWAP1
                        op!(0x03);
                        op!(0x90);
                    }
                    Pair::<0x1c, 0x90>::KEY if PAIRS => {
                        // SHR SWAP1
                        op!(0x1c);
                        op!(0x90);
                    }
                    Pair::<0x92, 0x60>::KEY if PAIRS => {
                        // SWAP3 PUSH1
                        op!(0x92);
                        op!(0x60);
                    }
                    Pair::<0x15, 0x15>::KEY if PAIRS => {
                        // ISZERO ISZERO
                        op!(0x15);
                        op!(0x15);
                    }
                    Pair::<0x90, 0x93>::KEY if PAIRS => {
                        // SWAP1 SWAP4
                        op!(0x90);
                        op!(0x93);
                    }
                    Pair::<0x82, 0x11>::KEY if PAIRS => {
                        // DUP3 GT
                        op!(0x82);
                        op!(0x11);
                    }
                    Pair::<0x81, 0x16>::KEY if PAIRS => {
                        // DUP2 AND
                        op!(0x81);
                        op!(0x16);
                    }
                    Pair::<0x93, 0x90>::KEY if PAIRS => {
                        // SWAP4 SWAP1
                        op!(0x93);
                        op!(0x90);
                    }
                    Pair::<0x80, 0x02>::KEY if PAIRS => {
                        // DUP1 MUL
                        op!(0x80);
                        op!(0x02);
                    }
                    Pair::<0x13, 0x15>::KEY if PAIRS => {
                        // SGT ISZERO
                        op!(0x13);
                        op!(0x15);
                    }
                    Pair::<0x83, 0x81>::KEY if PAIRS => {
                        // DUP4 DUP2
                        op!(0x83);
                        op!(0x81);
                    }
                    Pair::<0x03, 0x81>::KEY if PAIRS => {
                        // SUB DUP2
                        op!(0x03);
                        op!(0x81);
                    }
                    Pair::<0x93, 0x01>::KEY if PAIRS => {
                        // SWAP4 ADD
                        op!(0x93);
                        op!(0x01);
                    }
                    Pair::<0x03, 0x61>::KEY if PAIRS => {
                        // SUB PUSH2
                        op!(0x03);
                        op!(0x61);
                    }
                    Pair::<0x82, 0x82>::KEY if PAIRS => {
                        // DUP3 DUP3
                        op!(0x82);
                        op!(0x82);
                    }
                    Pair::<0x81, 0x02>::KEY if PAIRS => {
                        // DUP2 MUL
                        op!(0x81);
                        op!(0x02);
                    }
                    Pair::<0x90, 0x1c>::KEY if PAIRS => {
                        // SWAP1 SHR
                        op!(0x90);
                        op!(0x1c);
                    }
                    Pair::<0x83, 0x61>::KEY if PAIRS => {
                        // DUP4 PUSH2
                        op!(0x83);
                        op!(0x61);
                    }
                    Pair::<0x81, 0x13>::KEY if PAIRS => {
                        // DUP2 SGT
                        op!(0x81);
                        op!(0x13);
                    }
                    Pair::<0x16, 0x90>::KEY if PAIRS => {
                        // AND SWAP1
                        op!(0x16);
                        op!(0x90);
                    }
                    Pair::<0x51, 0x61>::KEY if PAIRS => {
                        // MLOAD PUSH2
                        op!(0x51);
                        op!(0x61);
                    }
                    Pair::<0x81, 0x11>::KEY if PAIRS => {
                        // DUP2 GT
                        op!(0x81);
                        op!(0x11);
                    }
                    Pair::<0x03, 0x16>::KEY if PAIRS => {
                        // SUB AND
                        op!(0x03);
                        op!(0x16);
                    }
                    Pair::<0x1c, 0x82>::KEY if PAIRS => {
                        // SHR DUP3
                        op!(0x1c);
                        op!(0x82);
                    }
                    Pair::<0x82, 0x16>::KEY if PAIRS => {
                        // DUP3 AND
                        op!(0x82);
                        op!(0x16);
                    }
                    Pair::<0x02, 0x93>::KEY if PAIRS => {
                        // MUL SWAP4
                        op!(0x02);
                        op!(0x93);
                    }
                    Pair::<0x50, 0x92>::KEY if PAIRS => {
                        // POP SWAP3
                        op!(0x50);
                        op!(0x92);
                    }
                    Pair::<0x01, 0x1c>::KEY if PAIRS => {
                        // ADD SHR
                        op!(0x01);
                        op!(0x1c);
                    }
                    Pair::<0x1d, 0x61>::KEY if PAIRS => {
                        // SAR PUSH2
                        op!(0x1d);
                        op!(0x61);
                    }
                    Pair::<0x01, 0x91>::KEY if PAIRS => {
                        // ADD SWAP2
                        op!(0x01);
                        op!(0x91);
                    }
                    Pair::<0x91, 0x01>::KEY if PAIRS => {
                        // SWAP2 ADD
                        op!(0x91);
                        op!(0x01);
                    }
                    Pair::<0x81, 0x14>::KEY if PAIRS => {
                        // DUP2 EQ
                        op!(0x81);
                        op!(0x14);
                    }
                    Pair::<0x50, 0x90>::KEY if PAIRS => {
                        // POP SWAP1
                        op!(0x50);
                        op!(0x90);
                    }
                    Pair::<0x82, 0x52>::KEY if PAIRS => {
                        // DUP3 MSTORE
                        op!(0x82);
                        op!(0x52);
                    }
                    Pair::<0x80, 0x51>::KEY if PAIRS => {
                        // DUP1 MLOAD
                        op!(0x80);
                        op!(0x51);
                    }
                    Pair::<0x51, 0x90>::KEY if PAIRS => {
                        // MLOAD SWAP1
                        op!(0x51);
                        op!(0x90);
                    }
                    Pair::<0x81, 0x60>::KEY if PAIRS => {
                        // DUP2 PUSH1
                        op!(0x81);
                        op!(0x60);
                    }
                    Pair::<0x16, 0x61>::KEY if PAIRS => {
                        // AND PUSH2
                        op!(0x16);
                        op!(0x61);
                    }
                    Pair::<0x86, 0x01>::KEY if PAIRS => {
                        // DUP7 ADD
                        op!(0x86);
                        op!(0x01);
                    }
                    Pair::<0x12, 0x15>::KEY if PAIRS => {
                        // SLT ISZERO
                        op!(0x12);
                        op!(0x15);
                    }
                    Pair::<0x93, 0x92>::KEY if PAIRS => {
                        // SWAP4 SWAP3
                        op!(0x93);
                        op!(0x92);
                    }
                    Pair::<0x82, 0x84>::KEY if PAIRS => {
                        // DUP3 DUP5
                        op!(0x82);
                        op!(0x84);
                    }
                    Pair::<0x52, 0x50>::KEY if PAIRS => {
                        // MSTORE POP
                        op!(0x52);
                        op!(0x50);
                    }
                    Pair::<0x80, 0x61>::KEY if PAIRS => {
                        // DUP1 PUSH2
                        op!(0x80);
                        op!(0x61);
                    }
                    Pair::<0x01, 0x80>::KEY if PAIRS => {
                        // ADD DUP1
                        op!(0x01);
                        op!(0x80);
                    }
                    Pair::<0x01, 0x01>::KEY if PAIRS => {
                        // ADD ADD
                        op!(0x01);
                        op!(0x01);
                    }
                    Pair::<0x50, 0x80>::KEY if PAIRS => {
                        // POP DUP1
                        op!(0x50);
                        op!(0x80);
                    }
                    Pair::<0x80, 0x83>::KEY if PAIRS => {
                        // DUP1 DUP4
                        op!(0x80);
                        op!(0x83);
                    }
                    Pair::<0x81, 0x51>::KEY if PAIRS => {
                        // DUP2 MLOAD
                        op!(0x81);
                        op!(0x51);
                    }
                    Pair::<0x80, 0x91>::KEY if PAIRS => {
                        // DUP1 SWAP2
                        op!(0x80);
                        op!(0x91);
                    }
                    Pair::<0x85, 0x01>::KEY if PAIRS => {
                        // DUP6 ADD
                        op!(0x85);
                        op!(0x01);
                    }
                    Pair::<0x82, 0x10>::KEY if PAIRS => {
                        // DUP3 LT
                        op!(0x82);
                        op!(0x10);
                    }
                    Pair::<0x16, 0x15>::KEY if PAIRS => {
                        // AND ISZERO
                        op!(0x16);
                        op!(0x15);
                    }
                    Pair::<0x5f, 0x60>::KEY if PAIRS => {
                        // PUSH0 PUSH1
                        op!(0x5f);
                        op!(0x60);
                    }
                    Pair::<0x03, 0x12>::KEY if PAIRS => {
                        // SUB SLT
                        op!(0x03);
                        op!(0x12);
                    }
                    Pair::<0x82, 0x03>::KEY if PAIRS => {
                        // DUP3 SUB
                        op!(0x82);
                        op!(0x03);
                    }
                    Pair::<0x84, 0x61>::KEY if PAIRS => {
                        // DUP5 PUSH2
                        op!(0x84);
                        op!(0x61);
                    }
                    Pair::<0x52, 0x61>::KEY if PAIRS => {
                        // MSTORE PUSH2
                        op!(0x52);
                        push_small!(2);
                    }
                    Pair::<0x91, 0x82>::KEY if PAIRS => {
                        // SWAP2 DUP3
                        op!(0x91);
                        op!(0x82);
                    }
                    Pair::<0x51, 0x81>::KEY if PAIRS => {
                        // MLOAD DUP2
                        op!(0x51);
                        op!(0x81);
                    }
                    Pair::<0x52, 0x56>::KEY if PAIRS => {
                        // MSTORE JUMP
                        op!(0x52);
                        op!(0x56);
                    }
                    Pair::<0x93, 0x50>::KEY if PAIRS => {
                        // SWAP4 POP
                        op!(0x93);
                        op!(0x50);
                    }
                    Pair::<0x17, 0x61>::KEY if PAIRS => {
                        // OR PUSH2
                        op!(0x17);
                        op!(0x61);
                    }
                    Pair::<0x81, 0x15>::KEY if PAIRS => {
                        // DUP2 ISZERO
                        op!(0x81);
                        op!(0x15);
                    }
                    Pair::<0x81, 0x83>::KEY if PAIRS => {
                        // DUP2 DUP4
                        op!(0x81);
                        op!(0x83);
                    }
                    Pair::<0x12, 0x61>::KEY if PAIRS => {
                        // SLT PUSH2
                        op!(0x12);
                        op!(0x61);
                    }
                    Pair::<0x1c, 0x80>::KEY if PAIRS => {
                        // SHR DUP1
                        op!(0x1c);
                        op!(0x80);
                    }
                    Pair::<0x82, 0x60>::KEY if PAIRS => {
                        // DUP3 PUSH1
                        op!(0x82);
                        op!(0x60);
                    }
                    Pair::<0x91, 0x61>::KEY if PAIRS => {
                        // SWAP2 PUSH2
                        op!(0x91);
                        op!(0x61);
                    }
                    Pair::<0x50, 0x81>::KEY if PAIRS => {
                        // POP DUP2
                        op!(0x50);
                        op!(0x81);
                    }
                    Pair::<0x84, 0x60>::KEY if PAIRS => {
                        // DUP5 PUSH1
                        op!(0x84);
                        op!(0x60);
                    }
                    Pair::<0x03, 0x82>::KEY if PAIRS => {
                        // SUB DUP3
                        op!(0x03);
                        op!(0x82);
                    }
                    Pair::<0x91, 0x03>::KEY if PAIRS => {
                        // SWAP2 SUB
                        op!(0x91);
                        op!(0x03);
                    }
                    Pair::<0x90, 0x52>::KEY if PAIRS => {
                        // SWAP1 MSTORE
                        op!(0x90);
                        op!(0x52);
                    }
                    Pair::<0x5f, 0x81>::KEY if PAIRS => {
                        // PUSH0 DUP2
                        op!(0x5f);
                        op!(0x81);
                    }
                    Pair::<0x91, 0x60>::KEY if PAIRS => {
                        // SWAP2 PUSH1
                        op!(0x91);
                        op!(0x60);
                    }
                    Pair::<0x83, 0x03>::KEY if PAIRS => {
                        // DUP4 SUB
                        op!(0x83);
                        op!(0x03);
                    }
                    Pair::<0x83, 0x82>::KEY if PAIRS => {
                        // DUP4 DUP3
                        op!(0x83);
                        op!(0x82);
                    }
                    Pair::<0x87, 0x01>::KEY if PAIRS => {
                        // DUP8 ADD
                        op!(0x87);
                        op!(0x01);
                    }
                    Pair::<0x90, 0x83>::KEY if PAIRS => {
                        // SWAP1 DUP4
                        op!(0x90);
                        op!(0x83);
                    }
                    Pair::<0x01, 0x16>::KEY if PAIRS => {
                        // ADD AND
                        op!(0x01);
                        op!(0x16);
                    }
                    Pair::<0x16, 0x82>::KEY if PAIRS => {
                        // AND DUP3
                        op!(0x16);
                        op!(0x82);
                    }
                    Pair::<0x5f, 0x61>::KEY if PAIRS => {
                        // PUSH0 PUSH2
                        op!(0x5f);
                        push_small!(2);
                    }
                    Pair::<0x01, 0x81>::KEY if PAIRS => {
                        // ADD DUP2
                        op!(0x01);
                        op!(0x81);
                    }
                    Pair::<0x90, 0x92>::KEY if PAIRS => {
                        // SWAP1 SWAP3
                        op!(0x90);
                        op!(0x92);
                    }
                    Pair::<0x5b, 0x61>::KEY if PAIRS => {
                        // JUMPDEST PUSH2
                        op!(0x5b);
                        op!(0x61);
                    }
                    Pair::<0x83, 0x83>::KEY if PAIRS => {
                        // DUP4 DUP4
                        op!(0x83);
                        op!(0x83);
                    }
                    Pair::<0x84, 0x03>::KEY if PAIRS => {
                        // DUP5 SUB
                        op!(0x84);
                        op!(0x03);
                    }
                    Pair::<0x51, 0x91>::KEY if PAIRS => {
                        // MLOAD SWAP2
                        op!(0x51);
                        op!(0x91);
                    }
                    Pair::<0x83, 0x60>::KEY if PAIRS => {
                        // DUP4 PUSH1
                        op!(0x83);
                        op!(0x60);
                    }
                    Pair::<0x80, 0x80>::KEY if PAIRS => {
                        // DUP1 DUP1
                        op!(0x80);
                        op!(0x80);
                    }
                    Pair::<0x92, 0x90>::KEY if PAIRS => {
                        // SWAP3 SWAP1
                        op!(0x92);
                        op!(0x90);
                    }
                    Pair::<0x15, 0x80>::KEY if PAIRS => {
                        // ISZERO DUP1
                        op!(0x15);
                        op!(0x80);
                    }
                    Pair::<0x51, 0x83>::KEY if PAIRS => {
                        // MLOAD DUP4
                        op!(0x51);
                        op!(0x83);
                    }
                    Pair::<0x85, 0x61>::KEY if PAIRS => {
                        // DUP6 PUSH2
                        op!(0x85);
                        op!(0x61);
                    }
                    Pair::<0x90, 0x04>::KEY if PAIRS => {
                        // SWAP1 DIV
                        op!(0x90);
                        op!(0x04);
                    }
                    Pair::<0x01, 0x82>::KEY if PAIRS => {
                        // ADD DUP3
                        op!(0x01);
                        op!(0x82);
                    }
                    Pair::<0x50, 0x82>::KEY if PAIRS => {
                        // POP DUP3
                        op!(0x50);
                        op!(0x82);
                    }
                    Pair::<0x14, 0x15>::KEY if PAIRS => {
                        // EQ ISZERO
                        op!(0x14);
                        op!(0x15);
                    }
                    Pair::<0x19, 0x82>::KEY if PAIRS => {
                        // NOT DUP3
                        op!(0x19);
                        op!(0x82);
                    }
                    Pair::<0x16, 0x91>::KEY if PAIRS => {
                        // AND SWAP2
                        op!(0x16);
                        op!(0x91);
                    }
                    Pair::<0x52, 0x90>::KEY if PAIRS => {
                        // MSTORE SWAP1
                        op!(0x52);
                        op!(0x90);
                    }
                    Pair::<0x86, 0x61>::KEY if PAIRS => {
                        // DUP7 PUSH2
                        op!(0x86);
                        op!(0x61);
                    }
                    Pair::<0x81, 0x84>::KEY if PAIRS => {
                        // DUP2 DUP5
                        op!(0x81);
                        op!(0x84);
                    }
                    Pair::<0x16, 0x73>::KEY if PAIRS => {
                        // AND PUSH20
                        op!(0x16);
                        op!(0x73);
                    }
                    Pair::<0x85, 0x60>::KEY if PAIRS => {
                        // DUP6 PUSH1
                        op!(0x85);
                        op!(0x60);
                    }
                    Pair::<0x04, 0x90>::KEY if PAIRS => {
                        // DIV SWAP1
                        op!(0x04);
                        op!(0x90);
                    }
                    Pair::<0x11, 0x17>::KEY if PAIRS => {
                        // GT OR
                        op!(0x11);
                        op!(0x17);
                    }
                    Pair::<0x82, 0x02>::KEY if PAIRS => {
                        // DUP3 MUL
                        op!(0x82);
                        op!(0x02);
                    }
                    Pair::<0x5b, 0x60>::KEY if PAIRS => {
                        // JUMPDEST PUSH1
                        op!(0x5b);
                        op!(0x60);
                    }
                    Pair::<0x94, 0x50>::KEY if PAIRS => {
                        // SWAP5 POP
                        op!(0x94);
                        op!(0x50);
                    }
                    Pair::<0x50, 0x5b>::KEY if PAIRS => {
                        // POP JUMPDEST
                        op!(0x50);
                        op!(0x5b);
                    }
                    Pair::<0x19, 0x16>::KEY if PAIRS => {
                        // NOT AND
                        op!(0x19);
                        op!(0x16);
                    }
                    Pair::<0x81, 0x03>::KEY if PAIRS => {
                        // DUP2 SUB
                        op!(0x81);
                        op!(0x03);
                    }
                    Pair::<0x5b, 0x50>::KEY if PAIRS => {
                        // JUMPDEST POP
                        op!(0x5b);
                        op!(0x50);
                    }
                    Pair::<0x90, 0x82>::KEY if PAIRS => {
                        // SWAP1 DUP3
                        op!(0x90);
                        op!(0x82);
                    }
                    Pair::<0x90, 0x03>::KEY if PAIRS => {
                        // SWAP1 SUB
                        op!(0x90);
                        op!(0x03);
                    }
                    Pair::<0x52, 0x01>::KEY if PAIRS => {
                        // MSTORE ADD
                        op!(0x52);
                        op!(0x01);
                    }
                    Pair::<0x83, 0x16>::KEY if PAIRS => {
                        // DUP4 AND
                        op!(0x83);
                        op!(0x16);
                    }
                    Pair::<0x50, 0x03>::KEY if PAIRS => {
                        // POP SUB
                        op!(0x50);
                        op!(0x03);
                    }
                    Pair::<0x51, 0x16>::KEY if PAIRS => {
                        // MLOAD AND
                        op!(0x51);
                        op!(0x16);
                    }
                    Pair::<0x81, 0x12>::KEY if PAIRS => {
                        // DUP2 SLT
                        op!(0x81);
                        op!(0x12);
                    }
                    Pair::<0x01, 0x84>::KEY if PAIRS => {
                        // ADD DUP5
                        op!(0x01);
                        op!(0x84);
                    }
                    Pair::<0x82, 0x5a>::KEY if PAIRS => {
                        // DUP3 GAS
                        op!(0x82);
                        op!(0x5a);
                    }
                    Pair::<0x5a, 0x61>::KEY if PAIRS => {
                        // GAS PUSH2
                        op!(0x5a);
                        op!(0x61);
                    }
                    Pair::<0x83, 0x52>::KEY if PAIRS => {
                        // DUP4 MSTORE
                        op!(0x83);
                        op!(0x52);
                    }
                    Pair::<0x16, 0x80>::KEY if PAIRS => {
                        // AND DUP1
                        op!(0x16);
                        op!(0x80);
                    }
                    Pair::<0x94, 0x93>::KEY if PAIRS => {
                        // SWAP5 SWAP4
                        op!(0x94);
                        op!(0x93);
                    }
                    Pair::<0x82, 0x90>::KEY if PAIRS => {
                        // DUP3 SWAP1
                        op!(0x82);
                        op!(0x90);
                    }
                    Pair::<0x91, 0x52>::KEY if PAIRS => {
                        // SWAP2 MSTORE
                        op!(0x91);
                        op!(0x52);
                    }
                    Pair::<0x03, 0x60>::KEY if PAIRS => {
                        // SUB PUSH1
                        op!(0x03);
                        op!(0x60);
                    }
                    Pair::<0x84, 0x84>::KEY if PAIRS => {
                        // DUP5 DUP5
                        op!(0x84);
                        op!(0x84);
                    }
                    Pair::<0x91, 0x81>::KEY if PAIRS => {
                        // SWAP2 DUP2
                        op!(0x91);
                        op!(0x81);
                    }
                    Pair::<0x5f, 0x52>::KEY if PAIRS => {
                        // PUSH0 MSTORE
                        op!(0x5f);
                        op!(0x52);
                    }
                    Pair::<0x16, 0x17>::KEY if PAIRS => {
                        // AND OR
                        op!(0x16);
                        op!(0x17);
                    }
                    Pair::<0x01, 0x93>::KEY if PAIRS => {
                        // ADD SWAP4
                        op!(0x01);
                        op!(0x93);
                    }
                    Pair::<0x15, 0x90>::KEY if PAIRS => {
                        // ISZERO SWAP1
                        op!(0x15);
                        op!(0x90);
                    }
                    Pair::<0x15, 0x82>::KEY if PAIRS => {
                        // ISZERO DUP3
                        op!(0x15);
                        op!(0x82);
                    }
                    Pair::<0x81, 0x85>::KEY if PAIRS => {
                        // DUP2 DUP6
                        op!(0x81);
                        op!(0x85);
                    }
                    Pair::<0x01, 0x12>::KEY if PAIRS => {
                        // ADD SLT
                        op!(0x01);
                        op!(0x12);
                    }
                    Pair::<0x14, 0x17>::KEY if PAIRS => {
                        // EQ OR
                        op!(0x14);
                        op!(0x17);
                    }
                    Pair::<0x52, 0x80>::KEY if PAIRS => {
                        // MSTORE DUP1
                        op!(0x52);
                        op!(0x80);
                    }
                    Pair::<0x92, 0x83>::KEY if PAIRS => {
                        // SWAP3 DUP4
                        op!(0x92);
                        op!(0x83);
                    }
                    Pair::<0x1c, 0x60>::KEY if PAIRS => {
                        // SHR PUSH1
                        op!(0x1c);
                        op!(0x60);
                    }
                    Pair::<0x90, 0x63>::KEY if PAIRS => {
                        // SWAP1 PUSH4
                        op!(0x90);
                        op!(0x63);
                    }
                    Pair::<0x84, 0x52>::KEY if PAIRS => {
                        // DUP5 MSTORE
                        op!(0x84);
                        op!(0x52);
                    }
                    Pair::<0x03, 0x01>::KEY if PAIRS => {
                        // SUB ADD
                        op!(0x03);
                        op!(0x01);
                    }
                    Pair::<0x34, 0x80>::KEY if PAIRS && H::STATE => {
                        // CALLVALUE DUP1
                        op!(0x34);
                        op!(0x80);
                    }
                    Pair::<0x92, 0x61>::KEY if PAIRS => {
                        // SWAP3 PUSH2
                        op!(0x92);
                        op!(0x61);
                    }
                    Pair::<0x91, 0x16>::KEY if PAIRS => {
                        // SWAP2 AND
                        op!(0x91);
                        op!(0x16);
                    }
                    Pair::<0x17, 0x15>::KEY if PAIRS => {
                        // OR ISZERO
                        op!(0x17);
                        op!(0x15);
                    }
                    Pair::<0x02, 0x81>::KEY if PAIRS => {
                        // MUL DUP2
                        op!(0x02);
                        op!(0x81);
                    }
                    Pair::<0x5f, 0x80>::KEY if PAIRS => {
                        // PUSH0 DUP1
                        op!(0x5f);
                        op!(0x80);
                    }
                    Pair::<0x80, 0x84>::KEY if PAIRS => {
                        // DUP1 DUP5
                        op!(0x80);
                        op!(0x84);
                    }
                    Pair::<0x82, 0x51>::KEY if PAIRS => {
                        // DUP3 MLOAD
                        op!(0x82);
                        op!(0x51);
                    }
                    Pair::<0x82, 0x04>::KEY if PAIRS => {
                        // DUP3 DIV
                        op!(0x82);
                        op!(0x04);
                    }
                    Pair::<0x85, 0x85>::KEY if PAIRS => {
                        // DUP6 DUP6
                        op!(0x85);
                        op!(0x85);
                    }
                    Pair::<0x1b, 0x81>::KEY if PAIRS => {
                        // SHL DUP2
                        op!(0x1b);
                        op!(0x81);
                    }
                    Pair::<0x16, 0x92>::KEY if PAIRS => {
                        // AND SWAP3
                        op!(0x16);
                        op!(0x92);
                    }
                    Pair::<0x16, 0x14>::KEY if PAIRS => {
                        // AND EQ
                        op!(0x16);
                        op!(0x14);
                    }
                    Pair::<0x84, 0x14>::KEY if PAIRS => {
                        // DUP5 EQ
                        op!(0x84);
                        op!(0x14);
                    }
                    Pair::<0x10, 0x67>::KEY if PAIRS => {
                        // LT PUSH8
                        op!(0x10);
                        op!(0x67);
                    }
                    Pair::<0x83, 0x10>::KEY if PAIRS => {
                        // DUP4 LT
                        op!(0x83);
                        op!(0x10);
                    }
                    Pair::<0x5f, 0x5f>::KEY if PAIRS => {
                        // PUSH0 PUSH0
                        op!(0x5f);
                        op!(0x5f);
                    }
                    Pair::<0x51, 0x82>::KEY if PAIRS => {
                        // MLOAD DUP3
                        op!(0x51);
                        op!(0x82);
                    }
                    Pair::<0x5f, 0x83>::KEY if PAIRS => {
                        // PUSH0 DUP4
                        op!(0x5f);
                        op!(0x83);
                    }
                    Pair::<0x92, 0x01>::KEY if PAIRS => {
                        // SWAP3 ADD
                        op!(0x92);
                        op!(0x01);
                    }
                    Pair::<0x19, 0x60>::KEY if PAIRS => {
                        // NOT PUSH1
                        op!(0x19);
                        op!(0x60);
                    }
                    Pair::<0x83, 0x11>::KEY if PAIRS => {
                        // DUP4 GT
                        op!(0x83);
                        op!(0x11);
                    }
                    Pair::<0x82, 0x15>::KEY if PAIRS => {
                        // DUP3 ISZERO
                        op!(0x82);
                        op!(0x15);
                    }
                    Pair::<0x01, 0x11>::KEY if PAIRS => {
                        // ADD GT
                        op!(0x01);
                        op!(0x11);
                    }
                    Pair::<0x83, 0x85>::KEY if PAIRS => {
                        // DUP4 DUP6
                        op!(0x83);
                        op!(0x85);
                    }
                    Pair::<0x16, 0x56>::KEY if PAIRS => {
                        // AND JUMP
                        op!(0x16);
                        op!(0x56);
                    }
                    Pair::<0x04, 0x60>::KEY if PAIRS => {
                        // DIV PUSH1
                        op!(0x04);
                        op!(0x60);
                    }
                    Pair::<0x95, 0x50>::KEY if PAIRS => {
                        // SWAP6 POP
                        op!(0x95);
                        op!(0x50);
                    }
                    Pair::<0x5f, 0x51>::KEY if PAIRS => {
                        // PUSH0 MLOAD
                        op!(0x5f);
                        op!(0x51);
                    }
                    Pair::<0x84, 0x81>::KEY if PAIRS => {
                        // DUP5 DUP2
                        op!(0x84);
                        op!(0x81);
                    }
                    Pair::<0x52, 0x82>::KEY if PAIRS => {
                        // MSTORE DUP3
                        op!(0x52);
                        op!(0x82);
                    }
                    Pair::<0x5f, 0x82>::KEY if PAIRS => {
                        // PUSH0 DUP3
                        op!(0x5f);
                        op!(0x82);
                    }
                    Pair::<0x93, 0x84>::KEY if PAIRS => {
                        // SWAP4 DUP5
                        op!(0x93);
                        op!(0x84);
                    }
                    Pair::<0x33, 0x73>::KEY if PAIRS && H::STATE => {
                        // CALLER PUSH20
                        op!(0x33);
                        op!(0x73);
                    }
                    Pair::<0x81, 0x86>::KEY if PAIRS => {
                        // DUP2 DUP7
                        op!(0x81);
                        op!(0x86);
                    }
                    Pair::<0x52, 0x34>::KEY if PAIRS && H::STATE => {
                        // MSTORE CALLVALUE
                        op!(0x52);
                        op!(0x34);
                    }
                    Pair::<0x52, 0x5f>::KEY if PAIRS => {
                        // MSTORE PUSH0
                        op!(0x52);
                        op!(0x5f);
                    }
                    Pair::<0x93, 0x61>::KEY if PAIRS => {
                        // SWAP4 PUSH2
                        op!(0x93);
                        op!(0x61);
                    }
                    Pair::<0x16, 0x7f>::KEY if PAIRS => {
                        // AND PUSH32
                        op!(0x16);
                        op!(0x7f);
                    }
                    Pair::<0x87, 0x61>::KEY if PAIRS => {
                        // DUP8 PUSH2
                        op!(0x87);
                        op!(0x61);
                    }
                    Pair::<0x02, 0x01>::KEY if PAIRS => {
                        // MUL ADD
                        op!(0x02);
                        op!(0x01);
                    }
                    Pair::<0x52, 0x91>::KEY if PAIRS => {
                        // MSTORE SWAP2
                        op!(0x52);
                        op!(0x91);
                    }
                    Pair::<0x0b, 0x90>::KEY if PAIRS => {
                        // SIGNEXTEND SWAP1
                        op!(0x0b);
                        op!(0x90);
                    }
                    Pair::<0x52, 0x7f>::KEY if PAIRS => {
                        // MSTORE PUSH32
                        op!(0x52);
                        op!(0x7f);
                    }
                    Pair::<0x90, 0x1b>::KEY if PAIRS => {
                        // SWAP1 SHL
                        op!(0x90);
                        op!(0x1b);
                    }
                    Pair::<0x50, 0x73>::KEY if PAIRS => {
                        // POP PUSH20
                        op!(0x50);
                        op!(0x73);
                    }
                    Pair::<0x50, 0x83>::KEY if PAIRS => {
                        // POP DUP4
                        op!(0x50);
                        op!(0x83);
                    }
                    Pair::<0x03, 0x83>::KEY if PAIRS => {
                        // SUB DUP4
                        op!(0x03);
                        op!(0x83);
                    }
                    Pair::<0x50, 0x5f>::KEY if PAIRS => {
                        // POP PUSH0
                        op!(0x50);
                        op!(0x5f);
                    }
                    Pair::<0x86, 0x86>::KEY if PAIRS => {
                        // DUP7 DUP7
                        op!(0x86);
                        op!(0x86);
                    }
                    Pair::<0x51, 0x85>::KEY if PAIRS => {
                        // MLOAD DUP6
                        op!(0x51);
                        op!(0x85);
                    }
                    Pair::<0x04, 0x14>::KEY if PAIRS => {
                        // DIV EQ
                        op!(0x04);
                        op!(0x14);
                    }
                    Pair::<0x01, 0x83>::KEY if PAIRS => {
                        // ADD DUP4
                        op!(0x01);
                        op!(0x83);
                    }
                    Pair::<0x10, 0x60>::KEY if PAIRS => {
                        // LT PUSH1
                        op!(0x10);
                        op!(0x60);
                    }
                    Pair::<0x5f, 0x73>::KEY if PAIRS => {
                        // PUSH0 PUSH20
                        op!(0x5f);
                        op!(0x73);
                    }
                    Pair::<0x51, 0x01>::KEY if PAIRS => {
                        // MLOAD ADD
                        op!(0x51);
                        op!(0x01);
                    }
                    Pair::<0x51, 0x03>::KEY if PAIRS => {
                        // MLOAD SUB
                        op!(0x51);
                        op!(0x03);
                    }
                    Pair::<0x52, 0x63>::KEY if PAIRS => {
                        // MSTORE PUSH4
                        op!(0x52);
                        op!(0x63);
                    }
                    Pair::<0x81, 0x1d>::KEY if PAIRS => {
                        // DUP2 SAR
                        op!(0x81);
                        op!(0x1d);
                    }
                    Pair::<0x12, 0x81>::KEY if PAIRS => {
                        // SLT DUP2
                        op!(0x12);
                        op!(0x81);
                    }
                    Pair::<0x5f, 0x62>::KEY if PAIRS => {
                        // PUSH0 PUSH3
                        op!(0x5f);
                        op!(0x62);
                    }
                    Pair::<0x5a, 0x60>::KEY if PAIRS => {
                        // GAS PUSH1
                        op!(0x5a);
                        op!(0x60);
                    }
                    Pair::<0x5a, 0x10>::KEY if PAIRS => {
                        // GAS LT, or the gas test GAS LT PUSH1 JUMPI
                        gas_test!();
                    }
                    Pair::<0x1d, 0x81>::KEY if PAIRS => {
                        // SAR DUP2
                        op!(0x1d);
                        op!(0x81);
                    }
                    Pair::<0x5a, 0x11>::KEY if PAIRS => {
                        // GAS GT
                        op!(0x5a);
                        op!(0x11);
                    }
                    Pair::<0x33, 0x33>::KEY if PAIRS && H::STATE => {
                        // CALLER CALLER
                        op!(0x33);
                        op!(0x33);
                    }
                    Pair::<0x52, 0x59>::KEY if PAIRS => {
                        // MSTORE MSIZE
                        op!(0x52);
                        op!(0x59);
                    }
                    Pair::<0x59, 0x5f>::KEY if PAIRS => {
                        // MSIZE PUSH0
                        op!(0x59);
                        op!(0x5f);
                    }
                    Pair::<0x03, 0x56>::KEY if PAIRS => {
                        // SUB JUMP
                        op!(0x03);
                        op!(0x56);
                    }
                    Pair::<0x03, 0x57>::KEY if PAIRS => {
                        // SUB JUMPI
                        op!(0x03);
                        op!(0x57);
                    }
                    Pair::<0x11, 0x63>::KEY if PAIRS => {
                        // GT PUSH4
                        op!(0x11);
                        op!(0x63);
                    }
                    Pair::<0x32, 0x32>::KEY if PAIRS && H::STATE => {
                        // ORIGIN ORIGIN
                        op!(0x32);
                        op!(0x32);
                    }
                    Pair::<0x44, 0x44>::KEY if PAIRS && H::STATE => {
                        // PREVRANDAO PREVRANDAO
                        op!(0x44);
                        op!(0x44);
                    }
                    Pair::<0x47, 0x47>::KEY if PAIRS && H::STATE => {
                        // SELFBALANCE SELFBALANCE
                        op!(0x47);
                        op!(0x47);
                    }
                    Pair::<0x58, 0x03>::KEY if PAIRS => {
                        // PC SUB
                        op!(0x58);
                        op!(0x03);
                    }
                    Pair::<0x58, 0x58>::KEY if PAIRS => {
                        // PC PC
                        op!(0x58);
                        op!(0x58);
                    }
                    Pair::<0x59, 0x59>::KEY if PAIRS => {
                        // MSIZE MSIZE
                        op!(0x59);
                        op!(0x59);
                    }
                    Pair::<0x5a, 0x06>::KEY if PAIRS => {
                        // GAS MOD
                        op!(0x5a);
                        op!(0x06);
                    }
                    Pair::<0x81, 0x17>::KEY if PAIRS => {
                        // DUP2 OR
                        op!(0x81);
                        op!(0x17);
                    }
                    Pair::<0x81, 0x18>::KEY if PAIRS => {
                        // DUP2 XOR
                        op!(0x81);
                        op!(0x18);
                    }
                    Pair::<0x1c, 0x81>::KEY if PAIRS => {
                        // SHR DUP2
                        op!(0x1c);
                        op!(0x81);
                    }
                    Pair::<0x87, 0x87>::KEY if PAIRS => {
                        // DUP8 DUP8
                        op!(0x87);
                        op!(0x87);
                    }
                    Pair::<0x88, 0x88>::KEY if PAIRS => {
                        // DUP9 DUP9
                        op!(0x88);
                        op!(0x88);
                    }
                    Pair::<0x89, 0x89>::KEY if PAIRS => {
                        // DUP10 DUP10
                        op!(0x89);
                        op!(0x89);
                    }
                    Pair::<0x8a, 0x8a>::KEY if PAIRS => {
                        // DUP11 DUP11
                        op!(0x8a);
                        op!(0x8a);
                    }
                    Pair::<0x8b, 0x8b>::KEY if PAIRS => {
                        // DUP12 DUP12
                        op!(0x8b);
                        op!(0x8b);
                    }
                    Pair::<0x8c, 0x8c>::KEY if PAIRS => {
                        // DUP13 DUP13
                        op!(0x8c);
                        op!(0x8c);
                    }
                    Pair::<0x8d, 0x8d>::KEY if PAIRS => {
                        // DUP14 DUP14
                        op!(0x8d);
                        op!(0x8d);
                    }
                    Pair::<0x8e, 0x8e>::KEY if PAIRS => {
                        // DUP15 DUP15
                        op!(0x8e);
                        op!(0x8e);
                    }
                    Pair::<0x8f, 0x8f>::KEY if PAIRS => {
                        // DUP16 DUP16
                        op!(0x8f);
                        op!(0x8f);
                    }
                    Pair::<0x90, 0x90>::KEY if PAIRS => {
                        // SWAP1 SWAP1
                        op!(0x90);
                        op!(0x90);
                    }
                    Pair::<0x91, 0x91>::KEY if PAIRS => {
                        // SWAP2 SWAP2
                        op!(0x91);
                        op!(0x91);
                    }
                    Pair::<0x92, 0x92>::KEY if PAIRS => {
                        // SWAP3 SWAP3
                        op!(0x92);
                        op!(0x92);
                    }
                    Pair::<0x93, 0x93>::KEY if PAIRS => {
                        // SWAP4 SWAP4
                        op!(0x93);
                        op!(0x93);
                    }
                    Pair::<0x94, 0x94>::KEY if PAIRS => {
                        // SWAP5 SWAP5
                        op!(0x94);
                        op!(0x94);
                    }
                    Pair::<0x95, 0x95>::KEY if PAIRS => {
                        // SWAP6 SWAP6
                        op!(0x95);
                        op!(0x95);
                    }
                    Pair::<0x96, 0x96>::KEY if PAIRS => {
                        // SWAP7 SWAP7
                        op!(0x96);
                        op!(0x96);
                    }
                    Pair::<0x97, 0x97>::KEY if PAIRS => {
                        // SWAP8 SWAP8
                        op!(0x97);
                        op!(0x97);
                    }
                    Pair::<0x98, 0x98>::KEY if PAIRS => {
                        // SWAP9 SWAP9
                        op!(0x98);
                        op!(0x98);
                    }
                    Pair::<0x99, 0x99>::KEY if PAIRS => {
                        // SWAP10 SWAP10
                        op!(0x99);
                        op!(0x99);
                    }
                    Pair::<0x9a, 0x9a>::KEY if PAIRS => {
                        // SWAP11 SWAP11
                        op!(0x9a);
                        op!(0x9a);
                    }
                    Pair::<0x9b, 0x9b>::KEY if PAIRS => {
                        // SWAP12 SWAP12
                        op!(0x9b);
                        op!(0x9b);
                    }
                    Pair::<0x9c, 0x9c>::KEY if PAIRS => {
                        // SWAP13 SWAP13
                        op!(0x9c);
                        op!(0x9c);
                    }
                    Pair::<0x9d, 0x9d>::KEY if PAIRS => {
                        // SWAP14 SWAP14
                        op!(0x9d);
                        op!(0x9d);
                    }
                    Pair::<0x9e, 0x9e>::KEY if PAIRS => {
                        // SWAP15 SWAP15
                        op!(0x9e);
                        op!(0x9e);
                    }
                    Pair::<0x9f, 0x9f>::KEY if PAIRS => {
                        // SWAP16 SWAP16
                        op!(0x9f);
                        op!(0x9f);
                    }
                    any_next!(0x00) => op!(0x00),
                    any_next!(0x01) => op!(0x01),
                    any_next!(0x02) => op!(0x02),
                    any_next!(0x03) => op!(0x03),
                    any_next!(0x04) => op!(0x04),
                    any_next!(0x05) => op!(0x05),
                    any_next!(0x06) => op!(0x06),
                    any_next!(0x07) => op!(0x07),
                    any_next!(0x08) => op!(0x08),
                    any_next!(0x09) => op!(0x09),
                    any_next!(0x0b) => op!(0x0b),
                    any_next!(0x10) => op!(0x10),
                    any_next!(0x11) => op!(0x11),
                    any_next!(0x12) => op!(0x12),
                    any_next!(0x13) => op!(0x13),
                    any_next!(0x14) => op!(0x14),
                    any_next!(0x15) => op!(0x15),
                    any_next!(0x16) => op!(0x16),
                    any_next!(0x17) => op!(0x17),
                    any_next!(0x18) => op!(0x18),
                    any_next!(0x19) => op!(0x19),
                    any_next!(0x1a) => op!(0x1a),
                    any_next!(0x1b) => op!(0x1b),
                    any_next!(0x1c) => op!(0x1c),
                    any_next!(0x1d) => op!(0x1d),
                    any_next!(0x1e) => op!(0x1e),
                    // Without state these stay unsupported, as the cold table leaves them.
                    any_next!(0x20) if H::STATE => op!(0x20),
                    any_next!(0x54) if H::STATE => op!(0x54),
                    any_next!(0x55) if H::STATE => op!(0x55),
                    any_next!(0x30) if H::STATE => op!(0x30),
                    any_next!(0x32) if H::STATE => op!(0x32),
                    any_next!(0x33) if H::STATE => op!(0x33),
                    any_next!(0x34) if H::STATE => op!(0x34),
                    any_next!(0x35) if H::STATE => op!(0x35),
                    any_next!(0x37) => op!(0x37),
                    any_next!(0x39) => op!(0x39),
                    any_next!(0x3e) => op!(0x3e),
                    any_next!(0x5e) => op!(0x5e),
                    any_next!(0x36) => op!(0x36),
                    any_next!(0x38) => op!(0x38),
                    any_next!(0x3d) => op!(0x3d),
                    any_next!(0x3a) if H::STATE => op!(0x3a),
                    any_next!(0x41) if H::STATE => op!(0x41),
                    any_next!(0x42) if H::STATE => op!(0x42),
                    any_next!(0x43) if H::STATE => op!(0x43),
                    any_next!(0x44) if H::STATE => op!(0x44),
                    any_next!(0x45) if H::STATE => op!(0x45),
                    any_next!(0x46) if H::STATE => op!(0x46),
                    any_next!(0x47) if H::STATE => op!(0x47),
                    any_next!(0x48) if H::STATE => op!(0x48),
                    any_next!(0x49) if H::STATE => op!(0x49),
                    any_next!(0x4a) if H::STATE => op!(0x4a),
                    any_next!(0x4b) if H::STATE && const { F::OPCODES.contains(0x4b) } => {
                        op!(0x4b)
                    }
                    any_next!(0x50) => op!(0x50),
                    any_next!(0x51) => op!(0x51),
                    any_next!(0x52) => op!(0x52),
                    any_next!(0x53) => op!(0x53),
                    any_next!(0x56) => op!(0x56),
                    any_next!(0x57) => op!(0x57),
                    any_next!(0x58) => op!(0x58),
                    any_next!(0x59) => op!(0x59),
                    any_next!(0x5a) => op!(0x5a),
                    any_next!(0x5b) => op!(0x5b),
                    any_next!(0x5f) => op!(0x5f),
                    any_next!(0x5c) if H::STATE => op!(0x5c),
                    any_next!(0x5d) if H::STATE => op!(0x5d),
                    any_next!(0x60) => op!(0x60),
                    any_next!(0x61) => push2_alone!(),
                    any_next!(0x62) => op!(0x62),
                    any_next!(0x63) => op!(0x63),
                    any_next!(0x64) => op!(0x64),
                    any_next!(0x65) => op!(0x65),
                    any_next!(0x66) => op!(0x66),
                    any_next!(0x67) => op!(0x67),
                    any_next!(0x68) => op!(0x68),
                    any_next!(0x69) => op!(0x69),
                    any_next!(0x6a) => op!(0x6a),
                    any_next!(0x6b) => op!(0x6b),
                    any_next!(0x6c) => op!(0x6c),
                    any_next!(0x6d) => op!(0x6d),
                    any_next!(0x6e) => op!(0x6e),
                    any_next!(0x6f) => op!(0x6f),
                    any_next!(0x70) => op!(0x70),
                    any_next!(0x71) => op!(0x71),
                    any_next!(0x72) => op!(0x72),
                    any_next!(0x73) => op!(0x73),
                    any_next!(0x74) => op!(0x74),
                    any_next!(0x75) => op!(0x75),
                    any_next!(0x76) => op!(0x76),
                    any_next!(0x77) => op!(0x77),
                    any_next!(0x78) => op!(0x78),
                    any_next!(0x79) => op!(0x79),
                    any_next!(0x7a) => op!(0x7a),
                    any_next!(0x7b) => op!(0x7b),
                    any_next!(0x7c) => op!(0x7c),
                    any_next!(0x7d) => op!(0x7d),
                    any_next!(0x7e) => op!(0x7e),
                    any_next!(0x7f) => op!(0x7f),
                    any_next!(0x80) => op!(0x80),
                    any_next!(0x81) => op!(0x81),
                    any_next!(0x82) => op!(0x82),
                    any_next!(0x83) => op!(0x83),
                    any_next!(0x84) => op!(0x84),
                    any_next!(0x85) => op!(0x85),
                    any_next!(0x86) => op!(0x86),
                    any_next!(0x87) => op!(0x87),
                    any_next!(0x88) => op!(0x88),
                    any_next!(0x89) => op!(0x89),
                    any_next!(0x8a) => op!(0x8a),
                    any_next!(0x8b) => op!(0x8b),
                    any_next!(0x8c) => op!(0x8c),
                    any_next!(0x8d) => op!(0x8d),
                    any_next!(0x8e) => op!(0x8e),
                    any_next!(0x8f) => op!(0x8f),
                    any_next!(0x90) => op!(0x90),
                    any_next!(0x91) => op!(0x91),
                    any_next!(0x92) => op!(0x92),
                    any_next!(0x93) => op!(0x93),
                    any_next!(0x94) => op!(0x94),
                    any_next!(0x95) => op!(0x95),
                    any_next!(0x96) => op!(0x96),
                    any_next!(0x97) => op!(0x97),
                    any_next!(0x98) => op!(0x98),
                    any_next!(0x99) => op!(0x99),
                    any_next!(0x9a) => op!(0x9a),
                    any_next!(0x9b) => op!(0x9b),
                    any_next!(0x9c) => op!(0x9c),
                    any_next!(0x9d) => op!(0x9d),
                    any_next!(0x9e) => op!(0x9e),
                    any_next!(0x9f) => op!(0x9f),
                    any_next!(0xe6) if const { F::OPCODES.contains(0xe6) } => op!(0xe6),
                    any_next!(0xe7) if const { F::OPCODES.contains(0xe7) } => op!(0xe7),
                    any_next!(0xe8) if const { F::OPCODES.contains(0xe8) } => op!(0xe8),
                    // An arm of its own for the last opcode reaches key 0xffff, so the jump table
                    // covers every `u16` and dispatch needs no range check before it.
                    any_next!(0xff) => cold!(0xff_u8),
                    pair => cold!(pair as u8),
                }
            }
        }
    }

    // The out-of-line side: plain, bounds-checked code over the saved state.

    pub(crate) fn charge(&mut self, cost: u64) -> Step {
        if cost > u64::try_from(self.gas).unwrap_or(0) {
            return Err(OUT_OF_GAS);
        }
        self.gas -= cost as i64;
        Ok(())
    }

    pub(crate) fn pop(&mut self) -> Result<Word, Halt> {
        let height = self.height.checked_sub(1).ok_or(UNDERFLOW)?;
        let word = *self.stack.get(height).ok_or(UNDERFLOW)?;
        self.height = height;
        Ok(word)
    }

    pub(crate) fn push(&mut self, word: Word) -> Step {
        let slot = self
            .stack
            .get_mut(self.height)
            .filter(|_| self.height < STACK_LIMIT)
            .ok_or(OVERFLOW)?;
        *slot = word;
        self.height += 1;
        Ok(())
    }

    /// The memory expansion to `end` bytes plus `extra`, charged together.
    pub(crate) fn charge_with_memory<F: Fork>(&mut self, extra: u64, end: u64) -> Step {
        let expansion = self.memory.expansion_cost(end, F::GAS_MEMORY_PER_WORD)?;
        self.charge(extra.saturating_add(expansion))?;
        // `grow` is out of line and does nothing for a range inside the memory, the common case.
        if end > self.memory.len() as u64 {
            self.memory.grow(end);
        }
        Ok(())
    }

    pub(crate) fn memory_mut(&mut self) -> &mut [u8] {
        self.memory.bytes_mut()
    }

    // Fast paths for the out-of-line handlers, on the stack in place. Each finishes only the
    // case it can finish exactly and otherwise answers None having changed nothing, so the
    // handler's general body runs as before: every check comes before the first write.

    /// The top `N` items, the top last.
    #[inline(always)]
    fn top_items<const N: usize>(stack: &mut [Word], height: usize) -> Option<&mut [Word; N]> {
        let start = height.checked_sub(N)?;
        stack.get_mut(start..height)?.try_into().ok()
    }

    #[inline(always)]
    fn affords(&self, cost: u64) -> bool {
        i64::try_from(cost).is_ok_and(|cost| cost <= self.gas)
    }

    /// The gas that grows the memory to `end` bytes: 0, without the cost formula, for a range
    /// inside it, and None past what any gas can pay.
    #[inline(always)]
    fn expansion<F: Fork>(&self, end: u64) -> Option<u64> {
        if end <= self.memory.len() as u64 {
            return Some(0);
        }
        self.memory.expansion_cost(end, F::GAS_MEMORY_PER_WORD).ok()
    }

    /// CALLDATALOAD of 32 bytes that all lie inside the calldata.
    #[inline(always)]
    pub(crate) fn fast_calldataload(&mut self, cost: u64) -> Option<Step> {
        if !self.affords(cost) {
            return None;
        }
        // SAFETY: as for the code (the `calldata` field).
        let calldata = match unsafe { self.calldata.get() } {
            Calldata::Slice(data) => data,
            Calldata::Caller { start, len } => self.memory.below(start, len),
        };
        let [start] = Self::top_items::<1>(&mut self.stack, self.height)?;
        let [offset, 0, 0, 0] = *start else {
            return None;
        };
        let offset = usize::try_from(offset).ok()?;
        let bytes = calldata.get(offset..offset.checked_add(32)?)?;
        *start = U256::from_be_bytes(bytes.try_into().ok()?).0;
        self.gas -= cost as i64;
        self.pc += 1;
        Some(Ok(()))
    }

    /// CALLDATACOPY, CODECOPY or RETURNDATACOPY of fewer than 2^32 bytes to an offset below
    /// 2^32, the expansion included. A return data range past its end halts even for an empty
    /// copy (`environment.py:returndatacopy`), so it is left to the general body, as is any
    /// charge the gas does not cover.
    #[inline(always)]
    pub(crate) fn fast_copy<F: Fork>(&mut self, source: CopySource) -> Option<Step> {
        let [size, start, offset] = *Self::top_items::<3>(&mut self.stack, self.height)?;
        let size = below_2_32(&size)?;
        if source == CopySource::ReturnData {
            let [start, 0, 0, 0] = start else {
                return None;
            };
            if start.checked_add(size)? > self.return_data.len() as u64 {
                return None;
            }
        }
        // An empty range expands nothing, whatever its offset (`memory::range_end`).
        let end = match size {
            0 => 0,
            _ => below_2_32(&offset)? + size,
        };
        let cost = F::GAS_VERY_LOW
            + F::GAS_COPY_PER_WORD * size.div_ceil(32)
            + self.expansion::<F>(end)?;
        if !self.affords(cost) {
            return None;
        }
        self.gas -= cost as i64;
        self.height -= 3;
        if size > 0 {
            if end > self.memory.len() as u64 {
                self.memory.grow(end);
            }
            // Resolved after `grow`: calldata in the caller's memory lies in the buffer it may
            // have moved.
            let (data, memory) = match source {
                CopySource::Calldata => self.calldata_and_memory_mut(),
                CopySource::Code => self.code_and_memory_mut(),
                CopySource::ReturnData => (&self.return_data[..], self.memory.bytes_mut()),
            };
            // `memory::write_padded`, without its zero fill when nothing is left to fill: an
            // empty fill is still a DMA memset on ZisK.
            let Some(destination) = memory.get_mut(offset[0] as usize..end as usize) else {
                return Some(Err(OUT_OF_GAS));
            };
            let from = match start {
                [low, 0, 0, 0] => usize::try_from(low).unwrap_or(usize::MAX),
                _ => usize::MAX,
            };
            let available = data.get(from..).unwrap_or_default();
            let copied = available.len().min(destination.len());
            let (head, tail) = destination.split_at_mut(copied);
            head.copy_from_slice(available.get(..copied).unwrap_or_default());
            if !tail.is_empty() {
                tail.fill(0);
            }
        }
        self.pc += 1;
        Some(Ok(()))
    }

    /// MSTORE8 inside the memory.
    #[inline(always)]
    pub(crate) fn fast_mstore8(&mut self, cost: u64) -> Option<Step> {
        if !self.affords(cost) {
            return None;
        }
        let [value, offset] = *Self::top_items::<2>(&mut self.stack, self.height)?;
        let [offset, 0, 0, 0] = offset else {
            return None;
        };
        *self
            .memory
            .bytes_mut()
            .get_mut(usize::try_from(offset).ok()?)? = value[0] as u8;
        self.gas -= cost as i64;
        self.height -= 2;
        self.pc += 1;
        Some(Ok(()))
    }

    /// MCOPY of fewer than 2^32 bytes between offsets below 2^32, the expansion included.
    #[inline(always)]
    pub(crate) fn fast_mcopy<F: Fork>(&mut self) -> Option<Step> {
        let [length, source, destination] = *Self::top_items::<3>(&mut self.stack, self.height)?;
        let length = below_2_32(&length)?;
        // An empty copy expands nothing, whatever its offsets (`memory::range_end`).
        let (source, destination, end) = match length {
            0 => (0, 0, 0),
            _ => {
                let (source, destination) = (below_2_32(&source)?, below_2_32(&destination)?);
                (source, destination, source.max(destination) + length)
            }
        };
        let cost = F::GAS_VERY_LOW
            + F::GAS_COPY_PER_WORD * length.div_ceil(32)
            + self.expansion::<F>(end)?;
        if !self.affords(cost) {
            return None;
        }
        self.gas -= cost as i64;
        self.height -= 3;
        if length > 0 {
            if end > self.memory.len() as u64 {
                self.memory.grow(end);
            }
            let (source, destination, length) =
                (source as usize, destination as usize, length as usize);
            let bytes = self.memory.bytes_mut();
            if source + length > bytes.len() || destination + length > bytes.len() {
                return Some(Err(OUT_OF_GAS));
            }
            bytes.copy_within(source..source + length, destination);
        }
        self.pc += 1;
        Some(Ok(()))
    }

    /// KECCAK256 of fewer than 2^32 bytes inside the memory, the hash over the size.
    #[inline(always)]
    pub(crate) fn fast_keccak<F: Fork, H: Host>(&mut self, host: &mut H) -> Option<Step> {
        let items = Self::top_items::<2>(&mut self.stack, self.height)?;
        let [size, offset] = *items;
        let size = below_2_32(&size)?;
        let cost = F::GAS_KECCAK256 + F::GAS_KECCAK256_PER_WORD * size.div_ceil(32);
        if !i64::try_from(cost).is_ok_and(|cost| cost <= self.gas) {
            return None;
        }
        let data = match size {
            0 => &[][..],
            _ => {
                let start = below_2_32(&offset)? as usize;
                self.memory.bytes().get(start..start + size as usize)?
            }
        };
        items[0] = U256::from_be_bytes(&host.keccak256(data).0).0;
        self.gas -= cost as i64;
        self.height -= 1;
        self.pc += 1;
        Some(Ok(()))
    }

    /// RETURN's and REVERT's output range below 2^32, the expansion included.
    #[inline(always)]
    pub(crate) fn fast_output_range<F: Fork>(&mut self) -> Option<Step> {
        let [size, offset] = *Self::top_items::<2>(&mut self.stack, self.height)?;
        let size = below_2_32(&size)?;
        // An empty range expands nothing, whatever its offset, so it charges nothing.
        if size == 0 {
            self.output = (0, 0);
            self.height -= 2;
            return Some(Ok(()));
        }
        let offset = below_2_32(&offset)?;
        let end = offset + size;
        // The general body charges nothing for a range inside the memory, even in debt.
        let cost = self.expansion::<F>(end)?;
        if cost > 0 && !self.affords(cost) {
            return None;
        }
        self.gas -= cost as i64;
        if end > self.memory.len() as u64 {
            self.memory.grow(end);
        }
        self.output = (offset as usize, size as usize);
        self.height -= 2;
        Some(Ok(()))
    }
}

/// Where CALLDATACOPY, CODECOPY and RETURNDATACOPY read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopySource {
    Calldata,
    Code,
    ReturnData,
}

/// The value of a word below 2^32, where an offset plus a size cannot overflow.
#[inline(always)]
fn below_2_32(word: &Word) -> Option<u64> {
    match *word {
        [value, 0, 0, 0] if value < 1 << 32 => Some(value),
        _ => None,
    }
}

pub(crate) type Handler<H> = fn(&mut Frame<'_>, &mut H) -> Step;

/// The out-of-line handlers of fork `F` on host `H`, by opcode. A byte the fork does not define
/// halts with `InvalidOpcode`; one it defines that has no handler yet, or a state opcode on a
/// host without state, reports [`Halt::Unsupported`].
struct Cold<F, H>(PhantomData<(F, H)>);

impl<F: Fork, H: Host> Cold<F, H> {
    const TABLE: [Handler<H>; 256] = cold_table::<F, H>();
}

const fn cold_table<F: Fork, H: Host>() -> [Handler<H>; 256] {
    let mut table: [Handler<H>; 256] = [unsupported::<H> as Handler<H>; 256];
    let mut op = 0;
    while op < 256 {
        if !F::OPCODES.contains(op as u8) {
            table[op] = invalid::<H>;
        }
        op += 1;
    }
    table[0x0a] = exp::<F, H>;
    table[0x3d] = environment::returndatasize::<F, H>;
    table[0x3e] = environment::returndatacopy::<F, H>;
    table[0x53] = mstore8::<F, H>;
    table[0x5e] = mcopy::<F, H>;
    table[0xf3] = return_::<F, H>;
    table[0xfd] = revert::<F, H>;
    if H::STATE {
        table[0x20] = keccak::<F, H>;
        table[0x31] = environment::balance::<F, H>;
        table[0x35] = environment::calldataload::<F, H>;
        table[0x36] = environment::calldatasize::<F, H>;
        table[0x37] = environment::calldatacopy::<F, H>;
        table[0x38] = environment::codesize::<F, H>;
        table[0x39] = environment::codecopy::<F, H>;
        table[0x3b] = environment::extcodesize::<F, H>;
        table[0x3c] = environment::extcodecopy::<F, H>;
        table[0x3f] = environment::extcodehash::<F, H>;
        table[0x40] = environment::block_hash::<F, H>;
        table[0x49] = environment::blob_hash::<F, H>;
        table[0x54] = storage::sload::<F, H>;
        table[0x55] = if F::READS_BEFORE_CHECKS {
            storage::sstore_reading_first::<F, H>
        } else {
            storage::sstore::<F, H>
        };
        if F::OPCODES.contains(0x5c) {
            table[0x5c] = storage::tload::<F, H>;
        }
        if F::OPCODES.contains(0x5d) {
            table[0x5d] = storage::tstore::<F, H>;
        }
        table[0xa0] = logs::log_n::<F, H, 0>;
        table[0xa1] = logs::log_n::<F, H, 1>;
        table[0xa2] = logs::log_n::<F, H, 2>;
        table[0xa3] = logs::log_n::<F, H, 3>;
        table[0xa4] = logs::log_n::<F, H, 4>;
        table[0xf0] = system::create::<F, H>;
        table[0xf5] = system::create2::<F, H>;
        if F::READS_BEFORE_CHECKS {
            table[0xf1] = system::call_reading_first::<F, H>;
            table[0xf2] = system::callcode_reading_first::<F, H>;
            table[0xf4] = system::delegatecall_reading_first::<F, H>;
            table[0xfa] = system::staticcall_reading_first::<F, H>;
            table[0xff] = system::selfdestruct_reading_first::<F, H>;
        } else {
            table[0xf1] = system::call::<F, H>;
            table[0xf2] = system::callcode::<F, H>;
            table[0xf4] = system::delegatecall::<F, H>;
            table[0xfa] = system::staticcall::<F, H>;
            table[0xff] = system::selfdestruct::<F, H>;
        }
    }
    table
}

fn invalid<H>(_: &mut Frame<'_>, _: &mut H) -> Step {
    Err(Halt::Exception(Exception::InvalidOpcode))
}

fn unsupported<H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    Err(Halt::Unsupported(frame.code().byte(frame.pc)))
}

/// `vm/instructions/arithmetic.py:exp`: 10 gas plus 50 per byte of the exponent.
fn exp<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let base = frame.pop()?;
    let exponent = frame.pop()?;
    let exponent_bytes = u64::from(U256(exponent).bits().div_ceil(8));
    frame.charge(F::GAS_EXP_BASE + F::GAS_EXP_PER_BYTE * exponent_bytes)?;
    frame.push(arith::exp(&base, &exponent))?;
    frame.pc += 1;
    Ok(())
}

/// `vm/instructions/memory.py:mstore8`.
fn mstore8<F: Fork, H>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    frame
        .fast_mstore8(F::GAS_VERY_LOW)
        .unwrap_or_else(|| mstore8_slow::<F, H>(frame, host))
}

/// [`mstore8`]'s general body.
#[cold]
#[inline(never)]
pub(crate) fn mstore8_slow<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let offset = frame.pop()?;
    let value = frame.pop()?;
    let end = memory::range_end(&offset, &[1, 0, 0, 0])?;
    frame.charge_with_memory::<F>(F::GAS_VERY_LOW, end)?;
    let byte = frame
        .memory
        .bytes_mut()
        .get_mut(offset[0] as usize)
        .ok_or(OUT_OF_GAS)?;
    *byte = value[0] as u8;
    frame.pc += 1;
    Ok(())
}

/// `vm/instructions/memory.py:mcopy`: both ranges expand memory, charged with the copy.
fn mcopy<F: Fork, H>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    frame
        .fast_mcopy::<F>()
        .unwrap_or_else(|| mcopy_slow::<F, H>(frame, host))
}

/// [`mcopy`]'s general body.
#[cold]
#[inline(never)]
pub(crate) fn mcopy_slow<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let destination = frame.pop()?;
    let source = frame.pop()?;
    let length = frame.pop()?;
    let source_end = memory::range_end(&source, &length)?;
    let destination_end = memory::range_end(&destination, &length)?;
    // A nonzero length passed `range_end`, so it fits in 64 bits.
    let length = length[0];
    let copy = F::GAS_COPY_PER_WORD * length.div_ceil(32);
    frame.charge_with_memory::<F>(
        F::GAS_VERY_LOW.saturating_add(copy),
        source_end.max(destination_end),
    )?;
    if length > 0 {
        let (source, destination) = (source[0] as usize, destination[0] as usize);
        let bytes = frame.memory.bytes_mut();
        if source.saturating_add(length as usize) > bytes.len()
            || destination.saturating_add(length as usize) > bytes.len()
        {
            return Err(OUT_OF_GAS);
        }
        bytes.copy_within(source..source + length as usize, destination);
    }
    frame.pc += 1;
    Ok(())
}

/// `vm/instructions/keccak.py:keccak`: 30 gas, 6 per word hashed, and the memory expansion,
/// charged before the memory is read.
fn keccak<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    frame
        .fast_keccak::<F, H>(host)
        .unwrap_or_else(|| keccak_slow::<F, H>(frame, host))
}

/// [`keccak`]'s general body.
#[cold]
#[inline(never)]
pub(crate) fn keccak_slow<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let offset = frame.pop()?;
    let size = frame.pop()?;
    let end = memory::range_end(&offset, &size)?;
    // A nonzero size passed `range_end`, so it fits in 64 bits.
    let size = size[0];
    let words = F::GAS_KECCAK256_PER_WORD.saturating_mul(size.div_ceil(32));
    frame.charge_with_memory::<F>(F::GAS_KECCAK256.saturating_add(words), end)?;
    let data = if end == 0 {
        &[][..]
    } else {
        let start = offset[0] as usize;
        frame
            .memory()
            .get(start..start.saturating_add(size as usize))
            .ok_or(OUT_OF_GAS)?
    };
    let hash = host.keccak256(data);
    frame.push(U256::from_be_bytes(&hash.0).0)?;
    frame.pc += 1;
    Ok(())
}

/// `vm/instructions/system.py:return_` and `revert`: the output range, after its expansion.
#[inline(always)]
fn output_range<F: Fork>(frame: &mut Frame<'_>) -> Step {
    frame
        .fast_output_range::<F>()
        .unwrap_or_else(|| output_range_slow::<F>(frame))
}

/// [`output_range`]'s general body.
#[cold]
#[inline(never)]
pub(crate) fn output_range_slow<F: Fork>(frame: &mut Frame<'_>) -> Step {
    let offset = frame.pop()?;
    let size = frame.pop()?;
    let end = memory::range_end(&offset, &size)?;
    frame.charge_with_memory::<F>(0, end)?;
    frame.output = if end == 0 {
        (0, 0)
    } else {
        (offset[0] as usize, size[0] as usize)
    };
    Ok(())
}

fn return_<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    output_range::<F>(frame)?;
    Err(Halt::Return)
}

fn revert<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    output_range::<F>(frame)?;
    Err(Halt::Revert)
}

const INVALID_PARAMETER: Halt = Halt::Exception(Exception::InvalidParameter);

/// `vm/stack.py:decode_single`: `n` in 17..=235 for an immediate in 0..=90 or 128..=255.
#[inline(always)]
fn decode_single(immediate: u8) -> Result<usize, Halt> {
    if immediate <= 90 || immediate >= 128 {
        Ok(usize::from(immediate.wrapping_add(145)))
    } else {
        Err(INVALID_PARAMETER)
    }
}

/// `vm/stack.py:decode_pair`: `(n, m)` with `1 <= n <= 14` and `n < m <= 30 - n` for an
/// immediate in 0..=81 or 128..=255.
#[inline(always)]
fn decode_pair(immediate: u8) -> Result<(usize, usize), Halt> {
    if !(immediate <= 81 || immediate >= 128) {
        return Err(INVALID_PARAMETER);
    }
    let k = immediate ^ 143;
    let (q, r) = (usize::from(k / 16), usize::from(k % 16));
    Ok(if q < r {
        (q + 1, r + 1)
    } else {
        (r + 1, 29 - q)
    })
}

/// The dispatch key at `ip`: the opcode and the byte after it, little-endian.
///
/// On ZisK the load is opaque to LLVM. Otherwise LLVM derives the next byte from it, which a
/// PUSH1 arm would read anyway, and computes that once before the jump, so every dispatch pays
/// for one opcode's load.
///
/// # Safety
///
/// `ip ..= ip + 1` is readable.
#[inline(always)]
unsafe fn pair_at(ip: *const u8) -> u16 {
    #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
    {
        let pair: u64;
        // SAFETY: guaranteed by the caller; the target allows unaligned scalar loads.
        unsafe {
            core::arch::asm!(
                "lhu {pair}, 0({ip})",
                pair = out(reg) pair,
                ip = in(reg) ip,
                options(pure, readonly, nostack, preserves_flags)
            );
            // SAFETY: `lhu` zero-extends, so the upper bits are clear; telling LLVM so saves the
            // `zext.h` it would put on every dispatch.
            core::hint::assert_unchecked(pair < 1 << 16);
        }
        pair as u16
    }
    #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
    {
        // SAFETY: guaranteed by the caller.
        unsafe { ip.cast::<u16>().read_unaligned() }
    }
}

// How many times each shape ran in this thread, by shape: 0 PUSHn JUMP, 1 PUSHn JUMPI, 2 the
// gas test, 3 the selector test, 4 the increment, 5 PUSH2 x POP PUSH1 y JUMP, 6 the mask
// PUSH1 1 PUSH1 1 PUSH1 n SHL SUB, 7 PUSH1 0x20 ADD, 8 PUSH1 0x40 MLOAD, 9 PUSH1 0x20 or 0x40
// MSTORE, 10 PUSH1 n SHL, 11 PUSH1 n SHR, 12 SSTORE in line and 13 an iteration of the
// gas-burning loop (`gas_loop!`). The tests' proof that a case took its shape.
#[cfg(test)]
std::thread_local! {
    static SHAPES_RUN: core::cell::Cell<[u64; 14]> = const { core::cell::Cell::new([0; 14]) };
}

#[cfg(test)]
fn note_shape(shape: usize) {
    SHAPES_RUN.with(|counts| {
        let mut all = counts.get();
        all[shape] += 1;
        counts.set(all);
    });
}

/// The `N <= 4` immediate bytes after the opcode at `ip`, big-endian, one byte load each.
///
/// # Safety
///
/// `ip + 1 ..= ip + N` is readable.
#[inline(always)]
unsafe fn immediate_bytes<const N: usize>(ip: *const u8) -> u64 {
    let mut value = 0u64;
    let mut index = 1;
    while index <= N {
        // SAFETY: guaranteed by the caller.
        value = (value << 8) | u64::from(unsafe { *ip.add(index) });
        index += 1;
    }
    value
}

/// The `N > 4` immediate bytes after the opcode at `ip` as a word, read as big-endian 64-bit
/// words that end at the last immediate byte; the bytes they take from before the immediate
/// are masked off.
///
/// # Safety
///
/// `ip + N - 7 - 8 * ((N - 1) / 8) ..= ip + N` is readable.
#[inline(always)]
unsafe fn immediate_words<const N: usize>(ip: *const u8) -> Word {
    let mut word = [0u64; 4];
    let last = ip.wrapping_add(N);
    let mut limb = 0;
    while limb * 8 < N {
        // SAFETY: guaranteed by the caller.
        let bytes = unsafe { last.sub(7 + 8 * limb).cast::<[u8; 8]>().read_unaligned() };
        let value = u64::from_be_bytes(bytes);
        let width = N - limb * 8;
        word[limb] = if width >= 8 {
            value
        } else {
            value & ((1 << (8 * width)) - 1)
        };
        limb += 1;
    }
    word
}

/// The 32 bytes at `at` as a big-endian word.
///
/// # Safety
///
/// `at .. at + 32` is readable.
#[inline(always)]
unsafe fn load_word(at: *const u8) -> Word {
    // SAFETY: guaranteed by the caller.
    let limb = |offset: usize| unsafe {
        u64::from_be_bytes(at.add(offset).cast::<[u8; 8]>().read_unaligned())
    };
    [limb(24), limb(16), limb(8), limb(0)]
}

/// `*to = core::mem::take(from)` with one copy: the value goes straight from `from` to `to`,
/// and `from` is left its default. The assignment's way reads `from` into a temporary and then
/// copies that into `to`: two copies, each a DMA call on ZisK, every time a frame hands its
/// memory or return data to the next (twice per call).
#[inline(always)]
fn hand_over<T: Default>(from: &mut T, to: &mut T) {
    // SAFETY: `from` and `to` are distinct live places, as two `&mut` are, so the copy does not
    // overlap. `to`'s old value is read out first and dropped at the end, as the assignment
    // drops it, and `from`, whose value `to` now owns, is overwritten without a drop.
    unsafe {
        let old = core::ptr::read(to);
        core::ptr::copy_nonoverlapping(from, to, 1);
        core::ptr::write(from, T::default());
        drop(old);
    }
}

/// Copies the stack word at `from` to `to`, as DUP does: one immediate-count DMA copy on ZisK,
/// two instructions and the DMA operation, where four loads and four volatile stores (`put`)
/// cost about twice as much.
///
/// # Safety
///
/// `from` is readable and `to` writable for one word, both 8-aligned stack slots, and the two
/// words do not overlap.
#[inline(always)]
unsafe fn copy_word(to: *mut Word, from: *const Word) {
    #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
    // SAFETY: the caller's: `from` and `to` are distinct 8-aligned stack slots of one word each.
    // ZisK's transpiler reads `csrs 0x813` followed by `addi x0, dst, 32` as one `dma_xmemcpy`
    // of 32 bytes from `from` to `to`, so the pair stays in one block and the count is a
    // literal. The block reads and writes memory, so LLVM orders it with the stack accesses
    // around it.
    unsafe {
        core::arch::asm!(
            "csrs 0x813, {from}",
            "addi x0, {to}, 32",
            from = in(reg) from,
            to = in(reg) to,
            options(nostack, preserves_flags),
        );
    }
    #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
    // SAFETY: the caller's.
    unsafe {
        put(to, *from)
    };
}

/// Writes a stack word limb by limb. Volatile, so the compiler does not merge the limbs into
/// a `memset` or `memcpy`, which the ZisK toolchain lowers to a DMA call that costs more than
/// four stores (the zero limbs of a small value, a DUP's or SWAP's copy).
///
/// # Safety
///
/// `slot` is writable for one word.
#[inline(always)]
pub(crate) unsafe fn put(slot: *mut Word, word: Word) {
    let limbs = slot.cast::<u64>();
    // SAFETY: guaranteed by the caller.
    unsafe {
        limbs.write_volatile(word[0]);
        limbs.add(1).write_volatile(word[1]);
        limbs.add(2).write_volatile(word[2]);
        limbs.add(3).write_volatile(word[3]);
    }
}

/// Writes `word` big-endian at `at`.
///
/// # Safety
///
/// `at .. at + 32` is writable.
#[inline(always)]
unsafe fn store_word(at: *mut u8, word: &Word) {
    for (offset, limb) in [(0, word[3]), (8, word[2]), (16, word[1]), (24, word[0])] {
        // SAFETY: guaranteed by the caller.
        unsafe {
            at.add(offset)
                .cast::<[u8; 8]>()
                .write_unaligned(limb.to_be_bytes())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fork::{Amsterdam, Bpo2};

    fn run(code: &[u8], gas: u64) -> (Halt, u64, Vec<Word>, Vec<u8>) {
        let code = Code::new(code);
        let mut pool = Pool::default();
        let mut frame = Frame::new(&code, gas, pool.take());
        let halt = frame.run::<Amsterdam>();
        let result = (
            halt,
            frame.gas_left(),
            frame.stack().to_vec(),
            frame.output().to_vec(),
        );
        pool.give(frame.into_buffers());
        result
    }

    #[test]
    fn an_address_words_top_limb_is_free_for_its_flag() {
        for byte in [0x00, 0x01, 0xfe, 0xff] {
            let address = Address([byte; 20]);
            assert_eq!(environment::address_word(&address)[3], 0, "{byte:#x}");
        }
        assert_ne!(EnvWords::ADDRESS_SET, 0);
    }

    #[test]
    fn wide_immediates_match_byte_by_byte_reads() {
        let mut code = vec![0xaa; 8];
        code.extend((1..=40u8).map(|byte| byte.wrapping_mul(37)));
        let buffer = Code::new(&code);
        for n in 1..=32usize {
            let at = 8;
            let mut expected = [0u8; 32];
            expected[32 - n..].copy_from_slice(&code[at + 1..at + 1 + n]);
            let expected = U256::from_be_bytes(&expected).0;
            let ip = buffer.start().wrapping_add(at);
            // SAFETY: the buffer is padded around the code.
            let got = unsafe {
                match n {
                    1 => [immediate_bytes::<1>(ip), 0, 0, 0],
                    4 => [immediate_bytes::<4>(ip), 0, 0, 0],
                    5 => immediate_words::<5>(ip),
                    8 => immediate_words::<8>(ip),
                    9 => immediate_words::<9>(ip),
                    17 => immediate_words::<17>(ip),
                    31 => immediate_words::<31>(ip),
                    32 => immediate_words::<32>(ip),
                    _ => continue,
                }
            };
            assert_eq!(got, expected, "PUSH{n}");
        }
    }

    #[test]
    fn decoding_dupn_swapn_and_exchange_immediates() {
        assert_eq!(decode_single(0), Ok(145));
        assert_eq!(decode_single(90), Ok(235));
        assert_eq!(decode_single(128), Ok(17));
        assert_eq!(decode_single(255), Ok(144));
        assert_eq!(decode_single(91), Err(INVALID_PARAMETER));
        assert_eq!(decode_single(127), Err(INVALID_PARAMETER));
        assert_eq!(decode_pair(0), Ok((9, 16)));
        assert_eq!(decode_pair(81), Ok((14, 15)));
        assert_eq!(decode_pair(128), Ok((1, 16)));
        assert_eq!(decode_pair(255), Ok((1, 22)));
        assert_eq!(decode_pair(82), Err(INVALID_PARAMETER));
        assert_eq!(decode_pair(127), Err(INVALID_PARAMETER));
        for immediate in (0..=81).chain(128..=255) {
            let (n, m) = decode_pair(immediate).unwrap();
            assert!((1..=14).contains(&n) && n < m && m <= 30 - n, "{immediate}");
        }
    }

    #[test]
    fn the_cold_table_follows_the_fork() {
        let table = Cold::<Amsterdam, NoState>::TABLE;
        let code = Code::new(&[0x30]);
        let mut pool = Pool::default();
        let mut frame = Frame::new(&code, 100, pool.take());
        assert_eq!(
            table[0x30](&mut frame, &mut NoState),
            Err(Halt::Unsupported(0x30))
        );
        assert_eq!(
            table[0xfe](&mut frame, &mut NoState),
            Err(Halt::Exception(Exception::InvalidOpcode))
        );
        // Without state the state opcodes stay unsupported.
        for op in [0x54, 0x55, 0x5c, 0x5d] {
            let code = Code::new(&[op]);
            let mut frame = Frame::new(&code, 100, pool.take());
            assert_eq!(
                table[usize::from(op)](&mut frame, &mut NoState),
                Err(Halt::Unsupported(op))
            );
        }
    }

    /// `charge_with_memory` calls `Memory::grow` only for a range past the end of the memory,
    /// which is exactly when `expansion_cost` is nonzero. Every end against memories of 0 to 3
    /// words charges the extra gas plus the expansion and leaves the memory covering the end.
    #[test]
    fn memory_grows_exactly_when_its_expansion_costs_gas() {
        let code = Code::new(&[]);
        let mut pool = Pool::default();
        for words in 0..=3u64 {
            for end in 0..=4 * 32 + 1 {
                let mut frame = Frame::new(&code, 1_000_000, pool.take());
                frame.memory.grow(words * 32);
                let before = frame.memory.len() as u64;
                let expansion = frame
                    .memory
                    .expansion_cost(end, Amsterdam::GAS_MEMORY_PER_WORD)
                    .unwrap();
                assert_eq!(expansion == 0, end <= before, "{words} words, end {end}");
                let gas = frame.gas_left();
                assert_eq!(frame.charge_with_memory::<Amsterdam>(7, end), Ok(()));
                assert_eq!(
                    gas - frame.gas_left(),
                    7 + expansion,
                    "{words} words, end {end}"
                );
                let covered = before.max(end.div_ceil(32) * 32);
                assert_eq!(
                    frame.memory.len() as u64,
                    covered,
                    "{words} words, end {end}"
                );
                pool.give(frame.into_buffers());
            }
        }
    }

    /// `memory.py`'s zero-size rule: a range of no bytes expands nothing, wherever it starts. A
    /// RETURN and an MCOPY of nothing at an offset past 2^64 charge their own gas alone and
    /// leave the memory empty.
    #[test]
    fn nothing_at_a_huge_offset_grows_nothing() {
        let mut huge = vec![0x7f];
        huge.extend([0xff; 32]);
        // PUSH0 (size), PUSH32 offset, RETURN: 2 + 3, and 0 for the RETURN.
        let returning = [&[0x5f][..], &huge, &[0xf3]].concat();
        // PUSH0 (length), PUSH32 source, PUSH32 destination, MCOPY: 2 + 3 + 3, and 3.
        let copying = [&[0x5f][..], &huge, &huge, &[0x5e]].concat();
        for (code, halt, used) in [(returning, Halt::Return, 5), (copying, Halt::Stop, 11)] {
            let (got, left, _, output) = run(&code, 100);
            assert_eq!(
                (got, 100 - left, output),
                (halt, used, vec![]),
                "{code:02x?}"
            );
            assert_eq!(ended(&code, 100).memory, b"", "{code:02x?}");
        }
    }

    #[test]
    fn the_pool_hands_back_the_same_buffers() {
        let mut pool = Pool::default();
        let buffers = pool.take();
        let stack = buffers.stack.as_ptr();
        pool.give(buffers);
        let again = pool.take();
        assert_eq!(again.stack.as_ptr(), stack);
        assert_eq!(again.stack.len(), STACK_LIMIT);
        assert_eq!(again.stack.as_ptr() as usize % 8, 0);
    }

    #[test]
    fn the_pool_keeps_the_output_of_the_last_frame_it_got_back() {
        let mut pool = Pool::default();
        assert_eq!(pool.last_output(), b"");
        // MSTORE8 0xab at 1, then RETURN 2 bytes from 0.
        let returning = Code::new(&[0x60, 0xab, 0x60, 0x01, 0x53, 0x60, 0x02, 0x5f, 0xf3]);
        let mut frame = Frame::new(&returning, 100, pool.take());
        assert_eq!(frame.run::<Amsterdam>(), Halt::Return);
        pool.give(frame.into_buffers());
        assert_eq!(pool.last_output(), &[0x00, 0xab]);
        // The same buffers, reused by a frame that halts: no output.
        let halting = Code::new(&[0x01]);
        let mut frame = Frame::new(&halting, 100, pool.take());
        assert_eq!(
            frame.run::<Amsterdam>(),
            Halt::Exception(Exception::StackUnderflow)
        );
        pool.give(frame.into_buffers());
        assert_eq!(pool.last_output(), b"");
    }

    /// `vm/instructions/control_flow.py:jump` with `get_valid_jump_destinations`: the loop
    /// bounds its bitmap read by the code's start, not its length, so every destination from
    /// the code's first byte to past the bitmap's last word and the zero word after it, and
    /// destinations far beyond, halt as the spec's set says, on both rule sets.
    #[test]
    fn jumps_past_the_code_and_its_bitmap_are_invalid() {
        // PUSH8 `dest`, JUMP, then JUMPDESTs to the end: destinations 10 .. len.
        fn program(len: usize, dest: u64) -> Vec<u8> {
            let mut program = vec![0x67];
            program.extend(dest.to_be_bytes());
            program.push(0x56);
            program.resize(len, 0x5b);
            program
        }
        fn jump<F: Fork>(len: usize, dest: u64) -> Halt {
            let code = Code::new(&program(len, dest));
            let mut pool = Pool::default();
            let mut frame = Frame::new(&code, 10_000, pool.take());
            frame.run::<F>()
        }
        for len in [11usize, 63, 64, 65, 127, 128, 129, 200] {
            let code = Code::new(&program(len, 0));
            let words = len.div_ceil(64) as u64;
            let dests = (0..64 * words + 130).chain([
                64 * words - 1,
                64 * words,
                1 << 32,
                1 << 63,
                u64::MAX - 63,
                u64::MAX,
            ]);
            for dest in dests {
                let valid = (10..len as u64).contains(&dest);
                assert_eq!(code.is_jump_dest(dest), valid, "{len} {dest}");
                let expected = if valid {
                    Halt::Stop
                } else {
                    Halt::Exception(Exception::InvalidJumpDest)
                };
                assert_eq!(jump::<Amsterdam>(len, dest), expected, "{len} {dest}");
                assert_eq!(jump::<Bpo2>(len, dest), expected, "{len} {dest}");
            }
        }
    }

    #[test]
    fn a_frame_stops_at_the_end_of_its_code() {
        assert_eq!(
            run(&[0x60, 0x07], 10),
            (Halt::Stop, 7, vec![[7, 0, 0, 0]], vec![])
        );
        // PUSH32 cut short: its immediate is zero-padded, then the implicit STOP.
        let (halt, gas, stack, _) = run(&[0x7f, 0xff], 10);
        assert_eq!((halt, gas), (Halt::Stop, 7));
        assert_eq!(stack, vec![[0, 0, 0, 0xff00_0000_0000_0000]]);
        assert_eq!(run(&[], 0).0, Halt::Stop);
    }

    /// How a bare frame ended: its halt, the `pc` it halted at, and its stack, memory and
    /// output.
    struct Ended {
        halt: Halt,
        pc: usize,
        stack: Vec<Word>,
        memory: Vec<u8>,
        output: Vec<u8>,
    }

    fn ended(code: &[u8], gas: u64) -> Ended {
        let code = Code::new(code);
        let mut pool = Pool::default();
        let mut frame = Frame::new(&code, gas, pool.take());
        let halt = frame.run::<Amsterdam>();
        let ended = Ended {
            halt,
            pc: frame.pc,
            stack: frame.stack().to_vec(),
            memory: frame.memory().to_vec(),
            output: frame.output().to_vec(),
        };
        pool.give(frame.into_buffers());
        ended
    }

    /// `gas.py:charge_gas` raises out of gas at the opcode that cannot pay, before any later
    /// opcode's fault. Each case faults with `gas`; with one gas less a constant charge before
    /// the fault, or the faulting opcode's own, goes into debt, and the fault is out of gas.
    #[test]
    fn a_fault_in_debt_is_out_of_gas() {
        let invalid_opcode = Halt::Exception(Exception::InvalidOpcode);
        let cases: [(&[u8], u64, Halt); 8] = [
            // ADD on one item, after one push and after three opcodes.
            (&[0x60, 0x01, 0x01], 3, UNDERFLOW),
            (&[0x60, 0x01, 0x60, 0x02, 0x01, 0x01], 9, UNDERFLOW),
            // An undefined byte and INVALID, both out of line.
            (&[0x60, 0x01, 0x0c], 3, invalid_opcode),
            (&[0x60, 0x01, 0xfe], 3, invalid_opcode),
            // SLOAD on a bare frame.
            (&[0x60, 0x01, 0x54], 3, Halt::Unsupported(0x54)),
            // DUPN and EXCHANGE immediates that `decode_single` and `decode_pair` refuse, which
            // `stack.py` decodes after the charge.
            (&[0xe6, 0x5b], 3, INVALID_PARAMETER),
            (&[0x60, 0x01, 0xe6, 0x5b], 6, INVALID_PARAMETER),
            (&[0x60, 0x01, 0xe8, 0x52], 6, INVALID_PARAMETER),
        ];
        for (code, gas, fault) in cases {
            assert_eq!(ended(code, gas).halt, fault, "{code:02x?}");
            assert_eq!(ended(code, gas - 1).halt, OUT_OF_GAS, "{code:02x?}");
            assert_eq!(ended(code, 0).halt, OUT_OF_GAS, "{code:02x?}");
        }
    }

    /// A frame in debt halts at the first opcode that could observe the debt, with no output
    /// and no memory grown. Each case's debt starts at the push before that opcode.
    #[test]
    fn a_debt_halts_at_the_next_checkpoint() {
        let cases: [(&[u8], u64, usize); 8] = [
            // STOP, and the implicit STOP past the end.
            (&[0x60, 0x01, 0x00], 2, 2),
            (&[0x60, 0x01], 2, 2),
            // RETURN and REVERT of nothing, whose out-of-line charge is 0.
            (&[0x5f, 0x5f, 0xf3], 3, 2),
            (&[0x5f, 0x5f, 0xfd], 3, 2),
            // A JUMP and a taken JUMPI onto a JUMPDEST.
            (&[0x60, 0x04, 0x56, 0xfe, 0x5b, 0x00], 2, 2),
            (&[0x60, 0x01, 0x60, 0x06, 0x57, 0xfe, 0x5b, 0x00], 5, 4),
            // MLOAD and MSTORE past the end of the memory.
            (&[0x60, 0x40, 0x51], 2, 2),
            (&[0x60, 0xaa, 0x60, 0x20, 0x52], 5, 4),
        ];
        for (code, gas, pc) in cases {
            let ended = ended(code, gas);
            assert_eq!((ended.halt, ended.pc), (OUT_OF_GAS, pc), "{code:02x?}");
            assert_eq!(ended.memory, b"", "{code:02x?}");
            assert_eq!(ended.output, b"", "{code:02x?}");
        }
    }

    /// `environment.py:gas` pushes what is left after its own 2: a frame in debt, from before
    /// GAS or from its 2, halts there and pushes nothing.
    #[test]
    fn gas_never_pushes_a_debt() {
        let code = [0x60, 0x01, 0x5a];
        for gas in [2, 4] {
            let ended = ended(&code, gas);
            assert_eq!((ended.halt, ended.pc), (OUT_OF_GAS, 2), "{gas}");
            assert_eq!(ended.stack, vec![[1, 0, 0, 0]], "{gas}");
        }
        let paid = ended(&code, 5);
        assert_eq!(paid.halt, Halt::Stop);
        assert_eq!(paid.stack, vec![[1, 0, 0, 0], [0; 4]]);
    }

    /// An MSTORE within the memory runs in debt, and the exceptional halt at the RETURN after
    /// it returns nothing of what it wrote.
    #[test]
    fn memory_written_in_debt_is_never_returned() {
        // MSTORE 0xaa at 0 (11 gas), MSTORE 0xbb at 0 (8), RETURN that word (5).
        let code = [
            0x60, 0xaa, 0x5f, 0x52, 0x60, 0xbb, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
        ];
        let paid = ended(&code, 24);
        assert_eq!(paid.halt, Halt::Return);
        assert_eq!(paid.output.last(), Some(&0xbb));
        // With 15 the debt starts at the second PUSH0.
        let short = ended(&code, 15);
        assert_eq!((short.halt, short.pc), (OUT_OF_GAS, 11));
        assert_eq!((short.memory.len(), short.output), (32, vec![]));
    }

    /// A host with state for the pair tests: fixed environment values, one account for every
    /// address, and the calls that reach it, which both dispatches must make alike.
    struct PairHost {
        calls: Vec<&'static str>,
        block: BlockEnv<'static>,
        tx: TxEnv<'static>,
        /// The value of a warm slot; `None`, as the pair tests leave it, makes every slot cold.
        warm: Option<U256>,
        /// Whether `warm_storage_at` answers a warm slot, as a state does for one read before.
        answers: bool,
        /// Whether `storage` fails, as a state does on a read the witness cannot answer.
        fails: bool,
        /// The slot's value as the transaction found it.
        original: U256,
        /// The slot's current value, where it differs from the warm one.
        current: Option<U256>,
    }

    impl PairHost {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                block: BlockEnv {
                    chain_id: U256::from_u64(7),
                    coinbase: Address([0xcb; 20]),
                    number: 300,
                    timestamp: 1_000,
                    prev_randao: B256([0x5a; 32]),
                    gas_limit: 30_000_000,
                    base_fee_per_gas: U256::from_u64(9),
                    ..environment::NO_BLOCK
                },
                tx: TxEnv {
                    origin: Address([0x0f; 20]),
                    gas_price: U256::from_u64(11),
                    ..environment::NO_TX
                },
                warm: None,
                answers: false,
                fails: false,
                original: U256::from_u64(5),
                current: None,
            }
        }
    }

    impl Host for PairHost {
        const STATE: bool = true;

        type Slot = ();

        fn slot(&mut self, _: &Address, _: &B256) {}

        fn is_slot_warm(&mut self, _: &()) -> bool {
            self.calls.push("is_slot_warm");
            self.warm.is_some()
        }

        fn slot_is_warm(&self, _: &Address, _: &B256) -> bool {
            self.warm.is_some()
        }

        fn is_account_warm(&self, _: &Address) -> bool {
            false
        }

        fn warm_slot(&mut self, _: &()) {
            self.calls.push("warm_slot");
        }

        fn storage(&mut self, _: &()) -> Result<U256, Fatal> {
            self.calls.push("storage");
            if self.fails {
                return Err(Fatal::Arithmetic);
            }
            Ok(self.current.or(self.warm).unwrap_or(U256::from_u64(5)))
        }

        fn warm_storage_at(&mut self, _: &()) -> Option<U256> {
            self.warm.filter(|_| self.answers)
        }

        fn storage_original(&mut self, _: &()) -> Result<U256, Fatal> {
            self.calls.push("storage_original");
            Ok(self.original)
        }

        fn set_storage(&mut self, _: &(), _: U256) {
            self.calls.push("set_storage");
        }

        fn transient(&mut self, _: &Address, _: &B256) -> U256 {
            self.calls.push("transient");
            U256::from_u64(6)
        }

        fn set_transient(&mut self, _: &Address, _: &B256, _: U256) {
            self.calls.push("set_transient");
        }

        fn warm_account(&mut self, _: &Address) -> bool {
            self.calls.push("warm_account");
            true
        }

        fn account(&mut self, _: &Address) -> Result<Account, Fatal> {
            self.calls.push("account");
            Ok(Account {
                balance: U256::from_u64(0x1234),
                ..EMPTY_ACCOUNT
            })
        }

        fn code(&mut self, _: &B256) -> Result<&[u8], Fatal> {
            self.calls.push("code");
            Ok(&[])
        }

        fn increment_nonce(&mut self, _: &Address) -> Result<(), Fatal> {
            self.calls.push("increment_nonce");
            Ok(())
        }

        fn transfer(&mut self, _: &Address, _: &Address, _: U256) -> Result<(), Fatal> {
            self.calls.push("transfer");
            Ok(())
        }

        fn transfer_log(&mut self, _: &Address, _: &Address, _: &U256) {
            self.calls.push("transfer_log");
        }

        fn set_balance(&mut self, _: &Address, _: U256) -> Result<(), Fatal> {
            self.calls.push("set_balance");
            Ok(())
        }

        fn is_created(&self, _: &Address) -> bool {
            false
        }

        fn schedule_deletion(&mut self, _: &Address) {
            self.calls.push("schedule_deletion");
        }

        fn keccak256(&self, data: &[u8]) -> B256 {
            crypto::Crypto::keccak256(&crypto::HostCrypto, data)
        }

        fn log(&mut self, _: &Address, _: &[B256], _: &[u8]) {
            self.calls.push("log");
        }

        fn block(&self) -> &BlockEnv<'_> {
            &self.block
        }

        fn tx(&self) -> &TxEnv<'_> {
            &self.tx
        }
    }

    /// The opcodes the loop runs in line, as `any_next!` arms.
    const HOT: [u8; HOT_LEN] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0b, 0x10, 0x11, 0x12, 0x13,
        0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x20, 0x30, 0x32, 0x33,
        0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x3d, 0x3e, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46,
        0x47, 0x48, 0x49, 0x4a, 0x50, 0x51, 0x52, 0x53, 0x54, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x5b,
        0x5c, 0x5d, 0x5e, 0x5f, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a,
        0x6b, 0x6c, 0x6d, 0x6e, 0x6f, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79,
        0x7a, 0x7b, 0x7c, 0x7d, 0x7e, 0x7f, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88,
        0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
        0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f, 0xe6, 0xe7, 0xe8,
    ];
    const HOT_LEN: usize = 131;

    /// Everything a run leaves that the spec or the next frame can see: the halt and where, the
    /// gas left, the stack's height and its top words, the memory, the output and the host calls.
    #[derive(Debug, PartialEq)]
    struct Outcome {
        halt: Halt,
        pc: usize,
        gas: u64,
        height: usize,
        top: Vec<Word>,
        memory: Vec<u8>,
        output: Vec<u8>,
        calls: Vec<&'static str>,
    }

    /// The stack items a pair test starts with, by distance from the top: a jump destination
    /// (`dest`, the code's JUMPDEST or past the end), a JUMPI condition, offsets inside and past
    /// a word of memory, and values with high limbs.
    fn item(distance: usize, dest: u64) -> Word {
        match distance % 8 {
            0 => [dest, 0, 0, 0],
            1 => [1, 0, 0, 0],
            2 => [0, 0, 0, 0],
            3 => [0x20, 0, 0, 0],
            4 => [u64::MAX; 4],
            5 => [3, 0, 0, 0],
            6 => [0x40, 0, 0, 0],
            _ => [0, 0, 0, 1 << 63],
        }
    }

    /// A pair test's host and the calls that reached it.
    trait PairTestHost: Host {
        fn new() -> Self;
        fn calls(self) -> Vec<&'static str>;
    }

    impl PairTestHost for PairHost {
        fn new() -> Self {
            PairHost::new()
        }

        fn calls(self) -> Vec<&'static str> {
            self.calls
        }
    }

    impl PairTestHost for NoState {
        fn new() -> Self {
            NoState
        }

        fn calls(self) -> Vec<&'static str> {
            Vec::new()
        }
    }

    /// `code` run from a stack of `depth` items with `gas`, under `F` on a fresh `H`, on the
    /// reference loop with the fused pairs or without.
    fn pair_outcome<F: Fork, H: PairTestHost, const PAIRS: bool>(
        pool: &mut Pool,
        case: (&Code, usize, u64, u64),
    ) -> Outcome {
        case_outcome(pool, case, |frame, host: &mut H| {
            frame.run_dispatch::<F, H, PAIRS>(host)
        })
    }

    /// The same run on the threaded handlers.
    fn threaded_outcome<F: Fork, H: PairTestHost>(
        pool: &mut Pool,
        case: (&Code, usize, u64, u64),
    ) -> Outcome {
        case_outcome(pool, case, |frame, host: &mut H| {
            frame.run_with::<F, H>(host)
        })
    }

    fn case_outcome<H: PairTestHost>(
        pool: &mut Pool,
        (code, depth, dest, gas): (&Code, usize, u64, u64),
        run: impl FnOnce(&mut Frame<'_>, &mut H) -> Halt,
    ) -> Outcome {
        let mut host = H::new();
        let mut frame = Frame::new(code, gas, pool.take());
        // Only the top items can be reached: DUP16 and SWAP16 read 17 deep.
        for index in depth.saturating_sub(24)..depth {
            frame.stack[index] = item(depth - 1 - index, dest);
        }
        frame.height = depth;
        let halt = run(&mut frame, &mut host);
        let outcome = Outcome {
            halt,
            pc: frame.pc,
            gas: frame.gas_left(),
            height: frame.height,
            top: frame.stack()[frame.height.saturating_sub(24)..].to_vec(),
            memory: frame.memory().to_vec(),
            output: frame.output().to_vec(),
            calls: host.calls(),
        };
        pool.give(frame.into_buffers());
        outcome
    }

    /// The code of a pair test: `first`, `second` with its immediate if it is a PUSH, then the
    /// JUMPDEST a jump can land on, and the JUMPDEST's position.
    fn pair_code(first: u8, second: u8) -> (Vec<u8>, u64) {
        let mut code = vec![first, second];
        if (0x60..=0x7f).contains(&second) {
            code.extend((1..=second - 0x5f).map(|byte| byte.wrapping_mul(29)));
        }
        let dest = code.len() as u64;
        code.extend([0x5b, 0x00]);
        (code, dest)
    }

    /// Every key of the pair dispatch runs as its opcode and the next one run alone, in
    /// sequence: the same halt at the same pc, gas, stack, memory, output and host calls. Pairs
    /// of in-line opcodes run from every stack depth around the limits a pair can hit, at every
    /// gas up to past what it costs, with valid and invalid jump destinations; every other key
    /// runs on a coarser grid. Each case runs on a host with state and on [`NoState`], where a
    /// fused pair must leave a state opcode unsupported as its single arm does. The threaded
    /// handlers run every case as the opcodes run alone too.
    #[test]
    fn every_pair_runs_as_its_two_opcodes_in_sequence() {
        pairs_run_as_their_two_opcodes_in_sequence::<Amsterdam>();
    }

    /// [`every_pair_runs_as_its_two_opcodes_in_sequence`] under BPO2: the handlers and the fused
    /// pairs are instantiated per fork, so Amsterdam's run does not cover BPO2's.
    #[test]
    fn every_pair_runs_as_its_two_opcodes_in_sequence_on_bpo2() {
        pairs_run_as_their_two_opcodes_in_sequence::<Bpo2>();
    }

    /// A threaded pair handler tests the stack both of its opcodes need at once, and where that
    /// test fails it runs the two in its `_checked` handler, each with its own tests. In most of
    /// these pairs the first opcode fits the stack and the second does not, so the first runs and
    /// the second halts; in the last two the first halts. Each halts on its stack error, or out
    /// of gas where the gas charged before the failing test went negative, as the two run alone
    /// do: the same kind, pc, gas and stack, with both kinds of halt coming up in every pair.
    #[test]
    fn fused_pairs_halt_at_their_second_opcode_when_the_stack_test_fails() {
        fused_pairs_halt_at_their_second_opcode::<Amsterdam>();
        fused_pairs_halt_at_their_second_opcode::<Bpo2>();
    }

    fn fused_pairs_halt_at_their_second_opcode<F: Fork>() {
        // (first, second, depth, the stack error, the pc it halts at)
        let cases = [
            (0x50, 0x50, 1, UNDERFLOW, 1),   // POP POP
            (0x50, 0x56, 1, UNDERFLOW, 1),   // POP JUMP
            (0x01, 0x90, 2, UNDERFLOW, 1),   // ADD SWAP1
            (0x80, 0x80, 1023, OVERFLOW, 1), // DUP1 DUP1: room for two
            (0x90, 0x80, 1024, OVERFLOW, 1), // SWAP1 DUP1: room for one
            // The first opcode halts.
            (0x90, 0x50, 1, UNDERFLOW, 0),   // SWAP1 POP
            (0x81, 0x90, 1024, OVERFLOW, 0), // DUP2 SWAP1
        ];
        let (mut threaded_pool, mut alone_pool) = (Pool::default(), Pool::default());
        for (first, second, depth, stack_error, halt_pc) in cases {
            let (code, dest) = pair_code(first, second);
            let code = Code::new(&code);
            let mut kinds = Vec::new();
            for gas in (0..=12).chain([1_000_000]) {
                let case = (&code, depth, dest, gas);
                let threaded = threaded_outcome::<F, PairHost>(&mut threaded_pool, case);
                let alone = pair_outcome::<F, PairHost, false>(&mut alone_pool, case);
                let context = format!("{first:#04x} {second:#04x}, depth {depth}, gas {gas}");
                assert_eq!(threaded, alone, "{context}");
                assert_eq!(threaded.pc, halt_pc, "{context}");
                assert!(
                    threaded.halt == stack_error || threaded.halt == OUT_OF_GAS,
                    "{context}: {:?}",
                    threaded.halt
                );
                kinds.push(threaded.halt);
            }
            assert!(kinds.contains(&stack_error), "{first:#04x} {second:#04x}");
            assert!(kinds.contains(&OUT_OF_GAS), "{first:#04x} {second:#04x}");
        }
    }

    /// The threaded handlers against the reference loop on random stacks, for every pair of
    /// the arithmetic, comparison, POP, JUMP, DUP and SWAP opcodes the fused pair bodies run:
    /// those bodies compute on the items where they are, and the pair tests' fixed items give
    /// them few operands (no jump that lands, for one, where SWAP1 JUMP takes the second item).
    #[test]
    fn stack_pairs_run_as_their_two_opcodes_on_random_stacks() {
        stack_pairs_on_random_stacks::<Amsterdam>();
        stack_pairs_on_random_stacks::<Bpo2>();
    }

    fn stack_pairs_on_random_stacks<F: Fork>() {
        // splitmix64, so the cases are the same on every run.
        fn next(state: &mut u64) -> u64 {
            *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = *state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        // Small values, which compare equal often, the jump destination, the extremes of
        // either sign, and random words of one limb and of four.
        fn random_item(state: &mut u64, dest: u64) -> Word {
            match next(state) % 8 {
                0 => [next(state) % 4, 0, 0, 0],
                1 => [dest, 0, 0, 0],
                2 => [u64::MAX; 4],
                3 => [0, 0, 0, 1 << 63],
                4 => [next(state), 0, 0, 0],
                5 => [next(state) >> 1, next(state), 0, 0],
                6 => [next(state), next(state), next(state), next(state) | 1 << 63],
                _ => [next(state), next(state), next(state), next(state) >> 1],
            }
        }
        fn outcome<H: PairTestHost>(
            pool: &mut Pool,
            code: &Code,
            items: &[Word],
            run: impl FnOnce(&mut Frame<'_>, &mut H) -> Halt,
        ) -> Outcome {
            let mut host = H::new();
            let mut frame = Frame::new(code, 1_000_000, pool.take());
            for (index, word) in items.iter().enumerate() {
                frame.stack[index] = *word;
            }
            frame.height = items.len();
            let halt = run(&mut frame, &mut host);
            let outcome = Outcome {
                halt,
                pc: frame.pc,
                gas: frame.gas_left(),
                height: frame.height,
                top: frame.stack()[frame.height.saturating_sub(24)..].to_vec(),
                memory: frame.memory().to_vec(),
                output: frame.output().to_vec(),
                calls: host.calls(),
            };
            pool.give(frame.into_buffers());
            outcome
        }
        let opcodes: Vec<u8> = [
            0x01, 0x02, 0x03, 0x04, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x50,
            0x56,
        ]
        .into_iter()
        .chain(0x80..=0x87)
        .chain(0x90..=0x95)
        .collect();
        let (mut threaded_pool, mut alone_pool) = (Pool::default(), Pool::default());
        let mut state = 0x5eed_u64;
        for &first in &opcodes {
            for &second in &opcodes {
                let (code, dest) = pair_code(first, second);
                let code = Code::new(&code);
                for _ in 0..64 {
                    let items: Vec<Word> = (0..24).map(|_| random_item(&mut state, dest)).collect();
                    let threaded = outcome(&mut threaded_pool, &code, &items, |frame, host| {
                        frame.run_with::<F, PairHost>(host)
                    });
                    let alone = outcome(&mut alone_pool, &code, &items, |frame, host| {
                        frame.run_dispatch::<F, PairHost, false>(host)
                    });
                    assert_eq!(threaded, alone, "{first:#04x} {second:#04x}, {items:x?}");
                }
            }
        }
    }

    fn pairs_run_as_their_two_opcodes_in_sequence<F: Fork>() {
        // One pool per dispatch and host: their stacks go through the same runs, so the items
        // below the ones a run sets, which DUPN, SWAPN and EXCHANGE reach, stay alike in all.
        let (mut fused_pool, mut alone_pool) = (Pool::default(), Pool::default());
        let (mut fused_bare, mut alone_bare) = (Pool::default(), Pool::default());
        let (mut threaded_pool, mut threaded_bare) = (Pool::default(), Pool::default());
        let fine_depths = [0, 1, 2, 3, 4, 8, 15, 16, 17, 18, 1022, 1023, 1024];
        let fine_gas: Vec<u64> = (0..=26).chain([30, 40, 100, 1_000_000]).collect();
        for first in 0..=255u8 {
            for second in 0..=255u8 {
                let (code, jumpdest) = pair_code(first, second);
                let code = Code::new(&code);
                let fine = HOT.contains(&first) && HOT.contains(&second);
                let (depths, gas): (&[usize], &[u64]) = if fine {
                    (&fine_depths, &fine_gas)
                } else {
                    (&[0, 3, 1024], &[2, 10, 1_000_000])
                };
                for &depth in depths {
                    for dest in [jumpdest, 0x20] {
                        for &gas in gas {
                            let case = (&code, depth, dest, gas);
                            let fused = pair_outcome::<F, PairHost, true>(&mut fused_pool, case);
                            let alone = pair_outcome::<F, PairHost, false>(&mut alone_pool, case);
                            assert_eq!(
                                fused, alone,
                                "{first:#04x} {second:#04x}, depth {depth}, dest {dest}, gas {gas}"
                            );
                            let threaded =
                                threaded_outcome::<F, PairHost>(&mut threaded_pool, case);
                            assert_eq!(
                                threaded, alone,
                                "threaded: {first:#04x} {second:#04x}, depth {depth}, \
                                 dest {dest}, gas {gas}"
                            );
                            let fused = pair_outcome::<F, NoState, true>(&mut fused_bare, case);
                            let alone = pair_outcome::<F, NoState, false>(&mut alone_bare, case);
                            assert_eq!(
                                fused, alone,
                                "no state: {first:#04x} {second:#04x}, depth {depth}, \
                                 dest {dest}, gas {gas}"
                            );
                            let threaded = threaded_outcome::<F, NoState>(&mut threaded_bare, case);
                            assert_eq!(
                                threaded, alone,
                                "threaded, no state: {first:#04x} {second:#04x}, \
                                 depth {depth}, dest {dest}, gas {gas}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// `code` run from a stack of `depth` items whose top is `top_item` (the rest as
    /// [`item`]'s), with `gas`, on `run`.
    fn shape_case_outcome<H: PairTestHost>(
        pool: &mut Pool,
        (code, depth, top_item, gas): (&Code, usize, Word, u64),
        run: impl FnOnce(&mut Frame<'_>, &mut H) -> Halt,
    ) -> Outcome {
        let mut host = H::new();
        let mut frame = Frame::new(code, gas, pool.take());
        // Every item the outcome can show, down to 24 below the lowest height a shape leaves: a
        // shape writes no item a PUSH would have written and popped, so items a pool's earlier
        // runs left above the stack differ between the dispatches.
        for index in depth.saturating_sub(32)..depth {
            frame.stack[index] = item(depth - 1 - index, 0x20);
        }
        if depth > 0 {
            frame.stack[depth - 1] = top_item;
        }
        frame.height = depth;
        let halt = run(&mut frame, &mut host);
        let outcome = Outcome {
            halt,
            pc: frame.pc,
            gas: frame.gas_left(),
            height: frame.height,
            top: frame.stack()[frame.height.saturating_sub(24)..].to_vec(),
            memory: frame.memory().to_vec(),
            output: frame.output().to_vec(),
            calls: host.calls(),
        };
        pool.give(frame.into_buffers());
        outcome
    }

    /// The immediates whose PUSH1 runs SHL and SHR by them as shapes.
    const SHIFT_IMMEDIATES: [u8; 9] = [0x05, 0x40, 0x7f, 0x80, 0xa0, 0xe0, 0xf0, 0xf8, 0xff];

    /// The bodies of the PUSH shape tests, each with the shape it runs when it can (`None`
    /// for one that runs none), given where the code's JUMPDEST lands (`dest`) and a target that
    /// is no JUMPDEST (`miss`).
    fn shape_bodies(dest: u8, miss: u8) -> Vec<(Vec<u8>, Option<usize>)> {
        let mut bodies = Vec::new();
        for target in [dest, miss] {
            // PUSH2 jumps; PUSH1 jumps run alone, except after POP.
            bodies.push((vec![0x61, 0, target, 0x56], Some(0)));
            bodies.push((vec![0x61, 0, target, 0x57], Some(1)));
            bodies.push((vec![0x60, target, 0x56], None));
            bodies.push((vec![0x60, target, 0x57], None));
            bodies.push((vec![0x50, 0x60, target, 0x56], Some(0)));
            bodies.push((vec![0x50, 0x60, target, 0x57], Some(1)));
            for threshold in [0x0000u16, 0x0001, 0x0007, 0x0014, 0x2710, 0xffff] {
                let [high, low] = threshold.to_be_bytes();
                bodies.push((
                    vec![0x61, high, low, 0x5a, 0x10, 0x60, target, 0x57],
                    Some(2),
                ));
            }
            // GAS LT PUSH1 y JUMPI on whatever the top item is.
            bodies.push((vec![0x5a, 0x10, 0x60, target, 0x57], Some(2)));
            // DUP1 PUSH4 x EQ PUSH2 y JUMPI, x the top item's low word or not. With x = 0 the
            // top item [0, 0, 0, 1 << 63] decides the high limbs, and with x = 1 the top item
            // [1 << 32 | 1, 0, 0, 0] decides the low limb's upper half.
            for selector in [[0, 0, 0, 1], [0, 0, 0, 0], [0xa9, 0x05, 0x9c, 0xbb]] {
                let mut body = vec![0x80, 0x63];
                body.extend(selector);
                body.extend([0x14, 0x61, 0, target, 0x57]);
                bodies.push((body, Some(3)));
            }
            // A selector whose target's high byte is not zero: 256 or more, past the code.
            bodies.push((
                vec![0x80, 0x63, 0, 0, 0, 1, 0x14, 0x61, 0x01, target, 0x57],
                Some(3),
            ));
            // A selector with ISZERO in place of EQ: DUP1 PUSH4 run alone, then ISZERO PUSH2
            // in a fused pair takes the JUMPI.
            bodies.push((
                vec![0x80, 0x63, 0, 0, 0, 1, 0x15, 0x61, 0, target, 0x57],
                Some(1),
            ));
            // Near misses, which run their opcodes alone: the gas test ending in JUMP, GT in
            // place of LT, and a selector ending in JUMP (whose PUSH2 then takes the JUMP, after
            // EQ in a fused pair).
            bodies.push((vec![0x61, 0x27, 0x10, 0x5a, 0x10, 0x60, target, 0x56], None));
            bodies.push((vec![0x61, 0x27, 0x10, 0x5a, 0x11, 0x60, target, 0x57], None));
            // JUMPDEST in place of GAS, which shares GAS's class of the jump tests' mask.
            bodies.push((vec![0x61, 0x27, 0x10, 0x5b, 0x10, 0x60, target, 0x57], None));
            // PUSH2 x POP PUSH1 y JUMP. With JUMPI in place of JUMP its PUSH2 runs alone and
            // POP PUSH1 y JUMPI takes the PUSH1 JUMPI shape; with PUSH2 in place of PUSH1, POP
            // PUSH2 in a fused pair takes the PUSH2 JUMP shape.
            bodies.push((vec![0x61, 0x13, 0x37, 0x50, 0x60, target, 0x56], Some(5)));
            bodies.push((vec![0x61, 0x13, 0x37, 0x50, 0x60, target, 0x57], Some(1)));
            bodies.push((vec![0x61, 0x13, 0x37, 0x50, 0x61, 0, target, 0x56], Some(0)));
            bodies.push((
                vec![0x80, 0x63, 0, 0, 0, 1, 0x14, 0x61, 0, target, 0x56],
                Some(0),
            ));
        }
        // Near misses that change a byte inside a gas test and keep its JUMPI where the shape
        // reads it: PUSH2 x GAS LT DUP1 POP JUMPI (DUP1 in place of PUSH1), whose JUMPI then
        // pops the LT result as its destination, and GAS LT PUSH2 0x0057 JUMPI (PUSH2 in place
        // of PUSH1), whose immediate puts 0x57 where the GAS-led test reads the JUMPI and whose
        // PUSH2 then takes the real JUMPI.
        bodies.push((vec![0x61, 0x01, 0x00, 0x5a, 0x10, 0x80, 0x50, 0x57], None));
        bodies.push((vec![0x5a, 0x10, 0x61, 0x00, 0x57, 0x57], Some(1)));
        // PUSH1 1 ADD is the increment; PUSH1 k ADD with any other k, PUSH1 1 before any other
        // opcode, PUSH2 x POP, PUSH2 x ADD and PUSH1 x POP run their opcodes alone.
        bodies.push((vec![0x60, 0x01, 0x01], Some(4)));
        for addend in [0x00, 0x02, 0x40, 0xff] {
            bodies.push((vec![0x60, addend, 0x01], None));
        }
        bodies.push((vec![0x60, 0x20, 0x01], Some(7)));
        // PUSH1 0x40 MLOAD and PUSH1 0x20 or 0x40 MSTORE within the memory, after an MSTORE8 at
        // `last` grew it to the word that holds `last`, at the boundaries; past the memory's end,
        // or with another immediate or follower, PUSH1 runs alone (and MLOAD and MSTORE grow).
        // Shifts by a constant: PUSH1 n SHL and PUSH1 n SHR for each immediate with a handler,
        // within a limb, at a limb boundary and across one, on the shape tops (every bit set,
        // only the high bit, a full low limb, ...). Other immediates, SAR and BYTE run alone.
        for shift in SHIFT_IMMEDIATES {
            bodies.push((vec![0x60, shift, 0x1b], Some(10)));
            bodies.push((vec![0x60, shift, 0x1c], Some(11)));
        }
        for body in [
            [0x60, 0x20, 0x1b],
            [0x60, 0x20, 0x1c],
            [0x60, 0x60, 0x1b],
            [0x60, 0x08, 0x1c],
            [0x60, 0xe0, 0x1d],
            [0x60, 0xe0, 0x1a],
        ] {
            bodies.push((body.to_vec(), None));
        }
        for (last, body, shape) in [
            (0x7f, [0x60, 0x40, 0x51], Some(8)),
            (0x5f, [0x60, 0x40, 0x51], Some(8)),
            (0x3f, [0x60, 0x40, 0x51], None),
            (0x7f, [0x60, 0x40, 0x52], Some(9)),
            (0x5f, [0x60, 0x40, 0x52], Some(9)),
            (0x3f, [0x60, 0x40, 0x52], None),
            (0x3f, [0x60, 0x20, 0x52], Some(9)),
            (0x1f, [0x60, 0x20, 0x52], None),
            (0x7f, [0x60, 0x20, 0x51], None),
            (0x7f, [0x60, 0x40, 0x53], None),
            (0x7f, [0x60, 0x20, 0x53], None),
        ] {
            let mut grown = vec![0x60, 0x00, 0x60, last, 0x53];
            grown.extend(body);
            bodies.push((grown, shape));
            bodies.push((body.to_vec(), None));
        }
        for follower in [0x02, 0x03, 0x60, 0x80, 0x90] {
            bodies.push((vec![0x60, 0x01, follower], None));
        }
        bodies.push((vec![0x61, 0x13, 0x37, 0x50], None));
        // PUSH2 x POP PUSH1 y before JUMPDEST or ADD, and POP before DUP1 POP, run alone. PUSH2 x
        // POP PUSH1 0xff JUMP, whose destination is past the code, takes the shape and halts as
        // the JUMP does.
        bodies.push((vec![0x61, 0x13, 0x37, 0x50, 0x60, 0x0e, 0x5b], None));
        bodies.push((vec![0x61, 0x13, 0x37, 0x50, 0x60, 0x0e, 0x01], None));
        bodies.push((vec![0x61, 0x13, 0x37, 0x50, 0x80, 0x50], None));
        bodies.push((vec![0x61, 0x13, 0x37, 0x50, 0x60, 0xff, 0x56], Some(5)));
        // solc's mask at every limb boundary: PUSH1 1 PUSH1 1 PUSH1 n SHL SUB pushes (1 << n) - 1.
        // Near misses run without the mask: PUSH1 1 PUSH1 n SHL SUB without the first PUSH1 1
        // (the SUB takes the item under; PUSH1 n SHL is a constant shift where n has a handler),
        // and, with an n that has none, DIV in place of SUB, SHR in place of SHL, PUSH1 2 in
        // place of the second PUSH1 1, no SUB, and ADD in place of SUB.
        for shift in [0x00, 0x01, 0x3f, 0x40, 0x41, 0x80, 0xa0, 0xc0, 0xff] {
            bodies.push((
                vec![0x60, 0x01, 0x60, 0x01, 0x60, shift, 0x1b, 0x03],
                Some(6),
            ));
            let shifted = SHIFT_IMMEDIATES.contains(&shift).then_some(10);
            bodies.push((vec![0x60, 0x01, 0x60, shift, 0x1b, 0x03], shifted));
        }
        bodies.push((vec![0x60, 0x01, 0x60, 0x01, 0x60, 0x60, 0x1b, 0x04], None));
        bodies.push((vec![0x60, 0x01, 0x60, 0x01, 0x60, 0x60, 0x1c, 0x03], None));
        bodies.push((vec![0x60, 0x01, 0x60, 0x02, 0x60, 0x60, 0x1b, 0x03], None));
        bodies.push((vec![0x60, 0x01, 0x60, 0x01, 0x60, 0x60, 0x1b], None));
        bodies.push((vec![0x60, 0x01, 0x60, 0x60, 0x1b, 0x01], None));
        bodies.push((vec![0x61, 0x13, 0x37, 0x01], None));
        bodies.push((vec![0x60, 0x13, 0x50], None));
        bodies
    }

    /// The top items a shape test starts from: a JUMPI condition of 0, 1 and only a high bit
    /// (which also differs from the selector `0x00000000` only above the low limb), the selector
    /// `0x00000001`, a low limb equal to that selector in its low 32 bits only, a full low limb,
    /// and every bit set.
    const SHAPE_TOPS: [Word; 6] = [
        [0, 0, 0, 0],
        [1, 0, 0, 0],
        [0, 0, 0, 1 << 63],
        [1 << 32 | 1, 0, 0, 0],
        [u64::MAX, 0, 0, 0],
        [u64::MAX; 4],
    ];

    /// Every PUSH shape runs as its opcodes in sequence: the same halt at the same pc, gas,
    /// stack, memory and output, on the reference loop with the fused pairs and shapes, on the
    /// threaded handlers, and on the reference loop running every opcode alone. Each shape runs
    /// alone and after every in-line opcode (as the second half of a fused pair where one starts
    /// with that opcode), from stack depths around the underflows and the limit, at every gas
    /// around what it costs, with a JUMPDEST and a non-JUMPDEST target. The shapes must run:
    /// each case that can is counted once on the threaded handlers.
    #[test]
    fn every_push_shape_runs_as_its_opcodes_in_sequence() {
        push_shapes_run_as_their_opcodes_in_sequence::<Amsterdam>();
    }

    /// [`every_push_shape_runs_as_its_opcodes_in_sequence`] under BPO2.
    #[test]
    fn every_push_shape_runs_as_its_opcodes_in_sequence_on_bpo2() {
        push_shapes_run_as_their_opcodes_in_sequence::<Bpo2>();
    }

    fn push_shapes_run_as_their_opcodes_in_sequence<F: Fork>() {
        let (mut fused_pool, mut alone_pool, mut threaded_pool) =
            (Pool::default(), Pool::default(), Pool::default());
        let (mut fused_bare, mut alone_bare, mut threaded_bare) =
            (Pool::default(), Pool::default(), Pool::default());
        let fine_depths = [0, 1, 2, 3, 1021, 1022, 1023, 1024];
        let fine_gas: Vec<u64> = (0..=40).chain([1_000_000]).collect();
        let coarse_gas = [5, 9, 13, 21, 25, 1_000_000];
        let mut ran = [0u64; 14];
        let leads = core::iter::once(None).chain(HOT.iter().map(|&lead| Some(lead)));
        for lead in leads {
            let prefix: Vec<u8> = lead.into_iter().collect();
            // The bodies' lengths do not depend on their targets.
            for index in 0..shape_bodies(0, 0).len() {
                let body_len = shape_bodies(0, 0)[index].0.len();
                let dest = (prefix.len() + body_len) as u8;
                // The body's first byte is no JUMPDEST, and no jump to it loops through a lead
                // that is one.
                let miss = prefix.len() as u8;
                let (body, shape) = shape_bodies(dest, miss).swap_remove(index);
                let mut bytes = prefix.clone();
                bytes.extend(&body);
                bytes.extend([0x5b, 0x00]);
                let code = Code::new(&bytes);
                let (depths, gas): (&[usize], &[u64]) = if lead.is_none() {
                    (&fine_depths, &fine_gas)
                } else {
                    (&[0, 2, 1023], &coarse_gas)
                };
                for &depth in depths {
                    for top in SHAPE_TOPS {
                        for &gas in gas {
                            let case = (&code, depth, top, gas);
                            let alone = shape_case_outcome(&mut alone_pool, case, |frame, host| {
                                frame.run_dispatch::<F, PairHost, false>(host)
                            });
                            let fused = shape_case_outcome(&mut fused_pool, case, |frame, host| {
                                frame.run_dispatch::<F, PairHost, true>(host)
                            });
                            assert_eq!(
                                fused, alone,
                                "{bytes:02x?}, depth {depth}, top {top:x?}, gas {gas}"
                            );
                            let before = SHAPES_RUN.with(|counts| counts.get());
                            let threaded =
                                shape_case_outcome(&mut threaded_pool, case, |frame, host| {
                                    frame.run_with::<F, PairHost>(host)
                                });
                            let after = SHAPES_RUN.with(|counts| counts.get());
                            assert_eq!(
                                threaded, alone,
                                "threaded: {bytes:02x?}, depth {depth}, top {top:x?}, gas {gas}"
                            );
                            for (count, (after, before)) in
                                ran.iter_mut().zip(after.iter().zip(before))
                            {
                                *count += after - before;
                            }
                            // A shape with a stack and gas no opcode of it can halt on runs.
                            if lead.is_none() && (2..=1000).contains(&depth) && gas == 1_000_000 {
                                let expected: [u64; 14] =
                                    core::array::from_fn(|id| u64::from(shape == Some(id)));
                                let counted: [u64; 14] =
                                    core::array::from_fn(|id| after[id] - before[id]);
                                assert_eq!(counted, expected, "{bytes:02x?}, top {top:x?}");
                            }
                            let alone_bare =
                                shape_case_outcome(&mut alone_bare, case, |frame, host| {
                                    frame.run_dispatch::<F, NoState, false>(host)
                                });
                            let fused_bare =
                                shape_case_outcome(&mut fused_bare, case, |frame, host| {
                                    frame.run_dispatch::<F, NoState, true>(host)
                                });
                            let threaded_bare =
                                shape_case_outcome(&mut threaded_bare, case, |frame, host| {
                                    frame.run_with::<F, NoState>(host)
                                });
                            assert_eq!(fused_bare, alone_bare, "no state: {bytes:02x?}");
                            assert_eq!(
                                threaded_bare, alone_bare,
                                "threaded, no state: {bytes:02x?}"
                            );
                        }
                    }
                }
            }
        }
        // Every PUSH shape ran, after leads as well (12, SSTORE in line, has its own test).
        assert!(ran[..12].iter().all(|&count| count > 0), "{ran:?}");
    }

    /// The gas-burning loop `gas_loop!` runs (L: JUMPDEST PUSH2 x GAS LT PUSH1 e JUMPI PUSH1 1
    /// ADD PUSH2 z POP PUSH1 L JUMP, e: JUMPDEST STOP) as its opcodes run alone: from every gas
    /// around zero, one and two iterations' worth (so out of gas in the middle of an iteration
    /// too), with the test's bound at zero, one iteration's gas and past it, a counter that
    /// carries through every limb, and stacks at the limits. The same halt, pc, gas left and stack
    /// on the reference loop with and without the shapes and on the threaded handlers, and the
    /// loop ran. Loops whose code differs in one byte run as their opcodes too, without it.
    #[test]
    fn the_gas_loop_runs_as_its_opcodes_alone() {
        gas_loop_runs_as_its_opcodes_alone::<Amsterdam>();
        gas_loop_runs_as_its_opcodes_alone::<Bpo2>();
    }

    fn gas_loop_runs_as_its_opcodes_alone<F: Fork>() {
        let (mut alone_pool, mut fused_pool, mut threaded_pool) =
            (Pool::default(), Pool::default(), Pool::default());
        let max = [u64::MAX; 4];
        let counters = [
            [0, 0, 0, 0],
            [7, 0, 0, 0],
            [u64::MAX, 0, 0, 0],
            [u64::MAX, u64::MAX, u64::MAX, 0],
            max,
        ];
        let gas: Vec<u64> = (0..=160)
            .chain([300, 344, 388, 1_000, 10_007, 100_000])
            .collect();
        let mut looped = 0;
        // (prefix length, the byte changed in the loop's code: none, or its index and value)
        let variants: [(usize, Option<(usize, u8)>); 6] = [
            (0, None),
            (2, None),
            (0, Some((10, 0x02))), // PUSH1 2
            (0, Some((11, 0x03))), // SUB
            (0, Some((15, 0x80))), // DUP1 for POP
            (0, Some((17, 0x05))), // PUSH1 to another place
        ];
        for (prefix, change) in variants {
            for bound in [0u16, 1, 44, 300, 0xffff] {
                let landing = prefix as u8;
                let exit = landing + 19;
                let [high, low] = bound.to_be_bytes();
                let mut bytes = vec![0x5f, 0x50][..prefix].to_vec();
                bytes.extend([
                    0x5b, 0x61, high, low, 0x5a, 0x10, 0x60, exit, 0x57, 0x60, 0x01, 0x01, 0x61,
                    0x13, 0x37, 0x50, 0x60, landing, 0x56, 0x5b, 0x00,
                ]);
                if let Some((index, value)) = change {
                    bytes[prefix + index] = value;
                }
                let code = Code::new(&bytes);
                for depth in [0, 1, 2, 1022, 1023] {
                    for counter in counters {
                        for &gas in &gas {
                            let case = (&code, depth, counter, gas);
                            let alone = shape_case_outcome(&mut alone_pool, case, |frame, host| {
                                frame.run_dispatch::<F, PairHost, false>(host)
                            });
                            let fused = shape_case_outcome(&mut fused_pool, case, |frame, host| {
                                frame.run_dispatch::<F, PairHost, true>(host)
                            });
                            let before = SHAPES_RUN.with(|counts| counts.get()[13]);
                            let threaded =
                                shape_case_outcome(&mut threaded_pool, case, |frame, host| {
                                    frame.run_with::<F, PairHost>(host)
                                });
                            let ran = SHAPES_RUN.with(|counts| counts.get()[13]) - before;
                            let context = format!(
                                "{bytes:02x?}, depth {depth}, counter {counter:x?}, gas {gas}"
                            );
                            assert_eq!(fused, alone, "{context}");
                            assert_eq!(threaded, alone, "threaded: {context}");
                            if change.is_some() {
                                assert_eq!(ran, 0, "{context}");
                            }
                            looped += ran;
                        }
                    }
                }
            }
        }
        assert!(looped > 0);
    }

    const HANDLER_CALLDATA: [u8; 70] = {
        let mut bytes = [0; 70];
        let mut i = 0;
        while i < bytes.len() {
            bytes[i] = (i as u8).wrapping_mul(7).wrapping_add(3);
            i += 1;
        }
        bytes
    };
    const HANDLER_RETURN_DATA: [u8; 40] = [0xc5; 40];

    /// A state an out-of-line handler starts from: the stack items, the top last, the gas, the
    /// memory's size in words, and whether the calldata lies in a caller's memory.
    #[derive(Clone, Copy, Debug)]
    struct HandlerCase<'a> {
        items: &'a [Word],
        gas: i64,
        memory_words: usize,
        caller_calldata: bool,
    }

    #[derive(Debug, PartialEq)]
    struct HandlerOutcome {
        step: Step,
        pc: usize,
        gas: i64,
        height: usize,
        stack: Vec<Word>,
        below: Vec<u8>,
        memory: Vec<u8>,
        output: (usize, usize),
        calls: Vec<&'static str>,
        /// The meter but its execution gas, which `gas` holds: the refunds and the state gas.
        meter: GasMeter,
    }

    fn handler_outcome(
        pool: &mut Pool,
        code: &Code,
        handler: Handler<PairHost>,
        case: HandlerCase<'_>,
    ) -> HandlerOutcome {
        handler_outcome_on(pool, code, handler, case, PairHost::new())
    }

    /// [`handler_outcome`] on `host`.
    fn handler_outcome_on(
        pool: &mut Pool,
        code: &Code,
        handler: Handler<PairHost>,
        case: HandlerCase<'_>,
        mut host: PairHost,
    ) -> HandlerOutcome {
        // Little gas, so `Memory::reset` reserves little for the memory replaced below.
        let mut frame = Frame::new(code, 100, pool.take());
        let mut memory = Memory::default();
        if case.caller_calldata {
            memory.grow(96);
            memory.bytes_mut()[8..78].copy_from_slice(&HANDLER_CALLDATA);
            memory.push_frame();
            frame.set_calldata(Calldata::Caller {
                start: 8,
                len: HANDLER_CALLDATA.len(),
            });
        } else {
            frame.set_calldata(Calldata::Slice(&HANDLER_CALLDATA));
        }
        memory.grow(case.memory_words as u64 * 32);
        for (i, byte) in memory.bytes_mut().iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(13) | 1;
        }
        frame.memory = memory;
        frame.return_data = HANDLER_RETURN_DATA.to_vec();
        frame.gas = case.gas;
        frame.pc = 7;
        frame.stack[..case.items.len()].copy_from_slice(case.items);
        frame.height = case.items.len();
        let step = handler(&mut frame, &mut host);
        let (below, memory) = frame.memory.split();
        let outcome = HandlerOutcome {
            step,
            pc: frame.pc,
            gas: frame.gas,
            height: frame.height,
            stack: frame.stack[..case.items.len()].to_vec(),
            below: below.to_vec(),
            memory: memory.to_vec(),
            output: frame.output,
            calls: host.calls,
            meter: GasMeter {
                gas_left: 0,
                ..frame.meter
            },
        };
        pool.give(frame.into_buffers());
        outcome
    }

    /// Each covered handler's fast entry against its general body alone, from every
    /// combination of operands around the calldata's, the return data's and the memory's ends,
    /// 2^32 and the high limbs, at every gas around what the cases cost, under and at the
    /// operands' height, on memories of zero to three words and calldata of both kinds.
    #[test]
    fn every_fast_path_matches_its_general_body() {
        type A = Amsterdam;
        type P = PairHost;
        fn return_slow(frame: &mut Frame<'_>, _: &mut P) -> Step {
            output_range_slow::<A>(frame)?;
            Err(Halt::Return)
        }
        fn revert_slow(frame: &mut Frame<'_>, _: &mut P) -> Step {
            output_range_slow::<A>(frame)?;
            Err(Halt::Revert)
        }
        let handlers: [(&str, Handler<P>, Handler<P>, usize); 9] = [
            (
                "calldataload",
                environment::calldataload::<A, P>,
                environment::calldataload_slow::<A, P>,
                1,
            ),
            (
                "calldatacopy",
                environment::calldatacopy::<A, P>,
                environment::calldatacopy_slow::<A, P>,
                3,
            ),
            (
                "codecopy",
                environment::codecopy::<A, P>,
                environment::codecopy_slow::<A, P>,
                3,
            ),
            (
                "returndatacopy",
                environment::returndatacopy::<A, P>,
                environment::returndatacopy_slow::<A, P>,
                3,
            ),
            ("mstore8", mstore8::<A, P>, mstore8_slow::<A, P>, 2),
            ("mcopy", mcopy::<A, P>, mcopy_slow::<A, P>, 3),
            ("keccak", keccak::<A, P>, keccak_slow::<A, P>, 2),
            ("return", return_::<A, P>, return_slow, 2),
            ("revert", revert::<A, P>, revert_slow, 2),
        ];
        let values: Vec<Word> = [
            0,
            1,
            8,
            31,
            32,
            33,
            40,
            64,
            65,
            96,
            (1 << 32) - 1,
            1 << 32,
            u64::MAX,
        ]
        .into_iter()
        .map(|value| [value, 0, 0, 0])
        .chain([[1, 1, 0, 0], [1, 0, 1, 0], [0, 0, 0, 1 << 63]])
        .collect();
        let gas: Vec<i64> = (-1..=24)
            .chain([27, 29, 30, 31, 33, 36, 39, 42, 1_000_000])
            .collect();
        let code_bytes: Vec<u8> = (0..50u8).map(|byte| byte.wrapping_mul(11)).collect();
        let code = Code::new(&code_bytes);
        let (mut fast_pool, mut slow_pool) = (Pool::default(), Pool::default());
        for (name, fast, slow, operands) in handlers {
            let combinations = values.len().pow(operands as u32);
            for combination in 0..combinations {
                let items: Vec<Word> = (0..operands)
                    .map(|position| {
                        values[combination / values.len().pow(position as u32) % values.len()]
                    })
                    .collect();
                // Under the operands' height only the general body can answer.
                let heights = if combination == 0 {
                    vec![0, operands.saturating_sub(1), operands]
                } else {
                    vec![operands]
                };
                for height in heights {
                    let items = &items[operands - height..];
                    for &gas in &gas {
                        for memory_words in 0..=3 {
                            for caller_calldata in [false, true] {
                                let case = HandlerCase {
                                    items,
                                    gas,
                                    memory_words,
                                    caller_calldata,
                                };
                                assert_eq!(
                                    handler_outcome(&mut fast_pool, &code, fast, case),
                                    handler_outcome(&mut slow_pool, &code, slow, case),
                                    "{name} {case:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// The in-line CALLDATACOPY, CODECOPY, RETURNDATACOPY and MCOPY arms, run by the
    /// interpreter, against their general bodies as the cold path runs them (a debt halts
    /// first), from the fast-path test's operands, gas, memories and calldata of both kinds: the
    /// same halt, and on success the same pc, gas, stack, memory and output.
    #[test]
    fn inline_copies_match_their_general_bodies() {
        type A = Amsterdam;
        type P = PairHost;
        fn inline(frame: &mut Frame<'_>, host: &mut P) -> Step {
            // The opcode at pc 7, then STOP.
            match frame.run_with::<A, P>(host) {
                Halt::Stop if frame.pc == 8 => Ok(()),
                halt => Err(halt),
            }
        }
        fn cold(frame: &Frame<'_>) -> Step {
            if frame.gas < 0 {
                Err(OUT_OF_GAS)
            } else {
                Ok(())
            }
        }
        fn calldatacopy(frame: &mut Frame<'_>, host: &mut P) -> Step {
            cold(frame)?;
            environment::calldatacopy_slow::<A, P>(frame, host)
        }
        fn codecopy(frame: &mut Frame<'_>, host: &mut P) -> Step {
            cold(frame)?;
            environment::codecopy_slow::<A, P>(frame, host)
        }
        fn returndatacopy(frame: &mut Frame<'_>, host: &mut P) -> Step {
            cold(frame)?;
            environment::returndatacopy_slow::<A, P>(frame, host)
        }
        fn mcopy(frame: &mut Frame<'_>, host: &mut P) -> Step {
            cold(frame)?;
            mcopy_slow::<A, P>(frame, host)
        }
        let general: [(u8, Handler<P>); 4] = [
            (0x37, calldatacopy),
            (0x39, codecopy),
            (0x3e, returndatacopy),
            (0x5e, mcopy),
        ];
        let values: Vec<Word> = [0, 1, 8, 31, 32, 33, 40, 64, 65, 96, (1 << 32) - 1, 1 << 32]
            .into_iter()
            .map(|value| [value, 0, 0, 0])
            .chain([[u64::MAX, 0, 0, 0], [1, 1, 0, 0], [0, 0, 0, 1 << 63]])
            .collect();
        let gas: Vec<i64> = (-1..=12).chain([15, 18, 21, 24, 30, 1_000_000]).collect();
        let (mut inline_pool, mut general_pool) = (Pool::default(), Pool::default());
        for (op, body) in general {
            let mut code_bytes: Vec<u8> = (0..50u8).map(|byte| byte.wrapping_mul(11)).collect();
            code_bytes[7] = op;
            code_bytes[8] = 0x00;
            let code = Code::new(&code_bytes);
            for combination in 0..values.len().pow(3) {
                let items: Vec<Word> = (0..3)
                    .map(|position| {
                        values[combination / values.len().pow(position as u32) % values.len()]
                    })
                    .collect();
                for &gas in &gas {
                    for memory_words in 0..=3 {
                        for caller_calldata in [false, true] {
                            let case = HandlerCase {
                                items: &items,
                                gas,
                                memory_words,
                                caller_calldata,
                            };
                            let ours = handler_outcome(&mut inline_pool, &code, inline, case);
                            let theirs = handler_outcome(&mut general_pool, &code, body, case);
                            if theirs.step.is_ok() || ours.step.is_ok() {
                                assert_eq!(ours, theirs, "{op:#04x} {case:?}");
                            } else {
                                assert_eq!(ours.step, theirs.step, "{op:#04x} {case:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// The in-line CALLDATALOAD arm, run by the interpreter, against its general body as the
    /// cold path runs it (a debt halts first), from offsets around the calldata's end, 2^32 and
    /// the high limbs, at every gas around its cost, under and at its operand's height, on
    /// calldata of both kinds: the same halt, and on success the same pc, gas, stack, memory
    /// and output.
    #[test]
    fn inline_calldataload_matches_its_general_body() {
        type A = Amsterdam;
        type P = PairHost;
        fn inline(frame: &mut Frame<'_>, host: &mut P) -> Step {
            // The opcode at pc 7, then STOP.
            match frame.run_with::<A, P>(host) {
                Halt::Stop if frame.pc == 8 => Ok(()),
                halt => Err(halt),
            }
        }
        fn general(frame: &mut Frame<'_>, host: &mut P) -> Step {
            if frame.gas < 0 {
                return Err(OUT_OF_GAS);
            }
            environment::calldataload_slow::<A, P>(frame, host)
        }
        let mut code_bytes: Vec<u8> = (0..50u8).map(|byte| byte.wrapping_mul(11)).collect();
        code_bytes[7] = 0x35;
        code_bytes[8] = 0x00;
        let code = Code::new(&code_bytes);
        let values: Vec<Word> = (0..=72)
            .chain([(1 << 32) - 1, 1 << 32, u64::MAX])
            .map(|value| [value, 0, 0, 0])
            .chain([[0, 1, 0, 0], [0, 0, 1, 0], [0, 0, 0, 1 << 63]])
            .collect();
        let (mut inline_pool, mut general_pool) = (Pool::default(), Pool::default());
        let mut loaded = 0;
        for offset in &values {
            for items in [&[][..], core::slice::from_ref(offset)] {
                for gas in -1..=5 {
                    for caller_calldata in [false, true] {
                        let case = HandlerCase {
                            items,
                            gas,
                            memory_words: 1,
                            caller_calldata,
                        };
                        let ours = handler_outcome(&mut inline_pool, &code, inline, case);
                        let theirs = handler_outcome(&mut general_pool, &code, general, case);
                        if theirs.step.is_ok() || ours.step.is_ok() {
                            assert_eq!(ours, theirs, "{case:?}");
                            loaded += 1;
                        } else {
                            assert_eq!(ours.step, theirs.step, "{case:?}");
                        }
                    }
                }
            }
        }
        // Each of the 79 offsets loads at gas 3, 4 and 5, from calldata of both kinds.
        assert_eq!(loaded, 79 * 3 * 2);
    }

    /// The in-line KECCAK256 arm, run by the interpreter, against its general body as the cold
    /// path runs it (a debt halts first), from offsets and sizes around the memory's end, 2^32
    /// and the high limbs, at every gas around what they cost, under and at its operands'
    /// height, on memories of zero to three words: the same halt, and on success the same pc,
    /// gas, stack, memory and output. Every empty range and every range inside the memory that
    /// the gas covers hashes in place; every nonempty range past the memory's end, one byte past
    /// included, grows the memory as the cold handler does. The in-line run's memory has
    /// nonzero bytes past its end in its own buffer, so an arm that read past the end would hash
    /// them and fail these assertions rather than fault, as it would not fault on ZisK either.
    #[test]
    fn inline_keccak_matches_its_general_body() {
        type A = Amsterdam;
        type P = PairHost;
        fn inline(frame: &mut Frame<'_>, host: &mut P) -> Step {
            // The same bytes in a buffer that holds 0xa5 past them: filled, emptied without
            // giving the buffer back, then grown to the old size and the bytes put back.
            let bytes = frame.memory.bytes().to_vec();
            let mut memory = Memory::default();
            memory.reset(10_000);
            memory.grow(bytes.len() as u64 + 256);
            memory.bytes_mut().fill(0xa5);
            memory.reset(10_000);
            memory.grow(bytes.len() as u64);
            memory.bytes_mut().copy_from_slice(&bytes);
            frame.memory = memory;
            // The opcode at pc 7, then STOP.
            match frame.run_with::<A, P>(host) {
                Halt::Stop if frame.pc == 8 => Ok(()),
                halt => Err(halt),
            }
        }
        fn general(frame: &mut Frame<'_>, host: &mut P) -> Step {
            if frame.gas < 0 {
                return Err(OUT_OF_GAS);
            }
            keccak_slow::<A, P>(frame, host)
        }
        let mut code_bytes: Vec<u8> = (0..50u8).map(|byte| byte.wrapping_mul(11)).collect();
        code_bytes[7] = 0x20;
        code_bytes[8] = 0x00;
        let code = Code::new(&code_bytes);
        let values: Vec<Word> = [0, 1, 8, 31, 32, 33, 63, 64, 65, 95, 96, 97]
            .into_iter()
            .chain([(1 << 32) - 1, 1 << 32, u64::MAX])
            .map(|value| [value, 0, 0, 0])
            .chain([[1, 1, 0, 0], [1, 0, 1, 0], [0, 0, 0, 1 << 63]])
            .collect();
        let gas: Vec<i64> = (-1..=50).chain([1_000_000]).collect();
        let (mut inline_pool, mut general_pool) = (Pool::default(), Pool::default());
        let (mut hashed, mut grown) = (0, 0);
        for size in &values {
            for offset in &values {
                let items = [*size, *offset];
                let heights: &[usize] = if size == offset { &[0, 1, 2] } else { &[2] };
                for &height in heights {
                    for &gas in &gas {
                        for memory_words in 0..=3 {
                            let case = HandlerCase {
                                items: &items[2 - height..],
                                gas,
                                memory_words,
                                caller_calldata: false,
                            };
                            let ours = handler_outcome(&mut inline_pool, &code, inline, case);
                            let theirs = handler_outcome(&mut general_pool, &code, general, case);
                            if theirs.step.is_ok() || ours.step.is_ok() {
                                assert_eq!(ours, theirs, "{case:?}");
                            } else {
                                assert_eq!(ours.step, theirs.step, "{case:?}");
                            }
                            let memory_len = memory_words as u64 * 32;
                            let in_line = height == 2
                                && size[1..] == [0; 3]
                                && (size[0] == 0
                                    || offset[1..] == [0; 3]
                                        && offset[0] <= memory_len
                                        && memory_len - offset[0] >= size[0]);
                            if in_line && gas >= 30 + 6 * size[0].div_ceil(32) as i64 {
                                assert!(ours.step.is_ok(), "{case:?}");
                                assert_eq!(ours.memory.len() as u64, memory_len, "{case:?}");
                                hashed += 1;
                            }
                            // Past the end: only the cold handler's expansion answers it.
                            let past_end = height == 2
                                && size[1..] == [0; 3]
                                && offset[1..] == [0; 3]
                                && size[0] != 0
                                && offset[0].saturating_add(size[0]) > memory_len;
                            if past_end && ours.step.is_ok() {
                                let end = (offset[0] + size[0]).div_ceil(32) * 32;
                                assert_eq!(ours.memory.len() as u64, end, "{case:?}");
                                grown += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(hashed > 0 && grown > 0);
    }

    /// The in-line SLOAD arm against its general body as the cold path runs it (a debt halts
    /// first), on a slot the host answers as warm and read and on one it does not, at every gas
    /// around the warm and the cold charge and in debt, under and at its operand's height: the
    /// same halt, and on success the same pc, gas, stack and memory. The arm answers a warm slot
    /// itself, with none of the host's other slot calls, exactly when a cold access is covered;
    /// every other case reaches the host as the general body does.
    #[test]
    fn inline_sload_matches_its_general_body() {
        type A = Amsterdam;
        type P = PairHost;
        fn inline(frame: &mut Frame<'_>, host: &mut P) -> Step {
            // The opcode at pc 7, then STOP.
            match frame.run_with::<A, P>(host) {
                Halt::Stop if frame.pc == 8 => Ok(()),
                halt => Err(halt),
            }
        }
        fn general(frame: &mut Frame<'_>, host: &mut P) -> Step {
            if frame.gas < 0 {
                return Err(OUT_OF_GAS);
            }
            storage::sload::<A, P>(frame, host)
        }
        let mut code_bytes: Vec<u8> = (0..50u8).map(|byte| byte.wrapping_mul(11)).collect();
        code_bytes[7] = 0x54;
        code_bytes[8] = 0x00;
        let code = Code::new(&code_bytes);
        let keys: [Word; 2] = [[3, 0, 0, 0], [u64::MAX, 1, 2, 1 << 63]];
        let gas: Vec<i64> = (-1..=101).chain(2_098..=2_201).chain([1_000_000]).collect();
        let (mut inline_pool, mut general_pool) = (Pool::default(), Pool::default());
        let (mut answered, mut warm_read, mut cold_read) = (0, 0, 0);
        let hosts = [
            (None, false, false),
            (None, false, true),
            (Some(U256::from_u64(0x77)), true, false),
            (Some(U256::ZERO), true, false),
            (Some(U256::from_u64(0x77)), false, false),
            (Some(U256::from_u64(0x77)), false, true),
        ];
        for (warm, answers, fails) in hosts {
            for key in &keys {
                for height in [0, 1] {
                    for &gas in &gas {
                        let items = [*key];
                        let case = HandlerCase {
                            items: &items[1 - height..],
                            gas,
                            memory_words: 1,
                            caller_calldata: false,
                        };
                        let host = || PairHost {
                            warm,
                            answers,
                            fails,
                            ..PairHost::new()
                        };
                        let mut ours =
                            handler_outcome_on(&mut inline_pool, &code, inline, case, host());
                        let theirs =
                            handler_outcome_on(&mut general_pool, &code, general, case, host());
                        let label = (warm, answers, fails, &case);
                        // A warm slot the host answers costs none of its other slot calls.
                        if warm.is_some() && answers && height == 1 && gas >= 2_100 {
                            assert_eq!(ours.calls, Vec::<&str>::new(), "{label:?}");
                            assert_eq!(theirs.calls, ["is_slot_warm", "storage"], "{label:?}");
                            ours.calls = theirs.calls.clone();
                            answered += 1;
                        } else if ours.step.is_ok() && warm.is_some() {
                            warm_read += 1;
                        } else if ours.step.is_ok() {
                            cold_read += 1;
                        }
                        if theirs.step.is_ok() || ours.step.is_ok() {
                            assert_eq!(ours, theirs, "{label:?}");
                        } else {
                            // A halt makes the same host calls: no slot warmed or read short of
                            // its charge, none past a failed read.
                            assert_eq!(
                                (ours.step, ours.calls),
                                (theirs.step, theirs.calls),
                                "{label:?}"
                            );
                        }
                    }
                }
            }
        }
        assert!(answered > 0 && warm_read > 0 && cold_read > 0);
    }

    /// The in-line SSTORE arm against its general body as the cold path runs it (a debt halts
    /// first), on the threaded handlers and on the reference loop, in BPO2 (which reads the slot
    /// before it warms it) and in Amsterdam (which warms it first and charges state gas). On warm
    /// and cold slots, with every original, current and new value among zero and two others (each
    /// refund case), in static frames and not, with a read that fails, with an empty, a short and
    /// a full state-gas reservoir and with state gas spilled before, at every gas around the
    /// stipend sentry, the charges and the dearest SSTORE and in debt, under and at its operands'
    /// height: the same halt and host calls in the same order, and on success the same pc, gas,
    /// stack, memory, refunds and state gas. The arm runs exactly in a frame that is not static,
    /// holds both operands and can pay its fork's dearest SSTORE.
    #[test]
    fn inline_sstore_matches_its_general_body() {
        type P = PairHost;
        std::thread_local! {
            /// The frame's static flag, its state-gas reservoir and its spilled state gas.
            static SETUP: core::cell::Cell<(bool, u64, u64)> = const {
                core::cell::Cell::new((false, 0, 0))
            };
        }
        fn set_up(frame: &mut Frame<'_>) {
            let (is_static, reservoir, spilled) = SETUP.with(|setup| setup.get());
            frame.is_static = is_static;
            frame.meter.state_gas_left = reservoir;
            frame.meter.state_gas_spilled = spilled;
        }
        fn threaded<A: Fork>(frame: &mut Frame<'_>, host: &mut P) -> Step {
            set_up(frame);
            // The opcode at pc 7, then STOP.
            match frame.run_with::<A, P>(host) {
                Halt::Stop if frame.pc == 8 => Ok(()),
                halt => Err(halt),
            }
        }
        fn reference<A: Fork>(frame: &mut Frame<'_>, host: &mut P) -> Step {
            set_up(frame);
            match frame.run_dispatch::<A, P, true>(host) {
                Halt::Stop if frame.pc == 8 => Ok(()),
                halt => Err(halt),
            }
        }
        fn general<A: Fork>(frame: &mut Frame<'_>, host: &mut P) -> Step {
            set_up(frame);
            if frame.gas < 0 {
                return Err(OUT_OF_GAS);
            }
            if A::READS_BEFORE_CHECKS {
                storage::sstore_reading_first::<A, P>(frame, host)
            } else {
                storage::sstore::<A, P>(frame, host)
            }
        }
        fn check<A: Fork>(dearest: i64) -> u64 {
            let mut code_bytes: Vec<u8> = (0..50u8).map(|byte| byte.wrapping_mul(11)).collect();
            code_bytes[7] = 0x55;
            code_bytes[8] = 0x00;
            let code = Code::new(&code_bytes);
            let gas: Vec<i64> = (-1..=2)
                .chain(97..=103)
                .chain(2_197..=2_203)
                .chain(2_298..=2_302)
                .chain(12_097..=12_103)
                .chain(22_097..=22_103)
                .chain(dearest - 2..=dearest + 2)
                .chain([1_000_000])
                .collect();
            let values = [U256::ZERO, U256::from_u64(5), U256::from_u64(7)];
            let key: Word = [3, 0, 0, 1 << 63];
            let (threaded, reference, general): (Handler<P>, Handler<P>, Handler<P>) =
                (threaded::<A>, reference::<A>, general::<A>);
            let mut pools = [Pool::default(), Pool::default(), Pool::default()];
            let mut ran_in_line = 0;
            let setups = [(0, 0), (50_000, 0), (200_000, 30_000)];
            for is_static in [false, true] {
                for (reservoir, spilled) in setups {
                    SETUP.with(|setup| setup.set((is_static, reservoir, spilled)));
                    for warm in [false, true] {
                        for fails in [false, true] {
                            for original in values {
                                for current in values {
                                    for new in values.iter().chain(&[U256::from_u64(9)]) {
                                        let items = [new.0, key];
                                        for height in [0, 1, 2] {
                                            for &gas in &gas {
                                                let case = HandlerCase {
                                                    items: &items[2 - height..],
                                                    gas,
                                                    memory_words: 1,
                                                    caller_calldata: false,
                                                };
                                                let host = || PairHost {
                                                    warm: warm.then_some(current),
                                                    fails,
                                                    original,
                                                    current: Some(current),
                                                    ..PairHost::new()
                                                };
                                                let label = (
                                                    is_static, reservoir, spilled, warm, fails,
                                                    original, current, new, &case,
                                                );
                                                let [threaded_pool, loop_pool, general_pool] =
                                                    &mut pools;
                                                let before =
                                                    SHAPES_RUN.with(|counts| counts.get()[12]);
                                                let threaded_outcome = handler_outcome_on(
                                                    threaded_pool,
                                                    &code,
                                                    threaded,
                                                    case,
                                                    host(),
                                                );
                                                let ran = SHAPES_RUN
                                                    .with(|counts| counts.get()[12])
                                                    - before;
                                                let loop_outcome = handler_outcome_on(
                                                    loop_pool,
                                                    &code,
                                                    reference,
                                                    case,
                                                    host(),
                                                );
                                                let general_outcome = handler_outcome_on(
                                                    general_pool,
                                                    &code,
                                                    general,
                                                    case,
                                                    host(),
                                                );
                                                let in_line =
                                                    !is_static && height == 2 && gas >= dearest;
                                                assert_eq!(ran, u64::from(in_line), "{label:?}");
                                                ran_in_line += ran;
                                                for outcome in [&threaded_outcome, &loop_outcome] {
                                                    if outcome.step.is_ok()
                                                        || general_outcome.step.is_ok()
                                                    {
                                                        assert_eq!(
                                                            *outcome, general_outcome,
                                                            "{label:?}"
                                                        );
                                                    } else {
                                                        // A halt makes the same host calls: no
                                                        // slot read past a failed read, none
                                                        // written.
                                                        assert_eq!(
                                                            (&outcome.step, &outcome.calls),
                                                            (
                                                                &general_outcome.step,
                                                                &general_outcome.calls
                                                            ),
                                                            "{label:?}"
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ran_in_line
        }
        // A cold slot set from zero: 2,100 and 20,000 in BPO2; 2,100, 10,000 and 97,920 state
        // gas, which an empty reservoir takes from the gas left, in Amsterdam.
        assert!(check::<Bpo2>(22_100) > 0);
        assert!(check::<Amsterdam>(110_020) > 0);
    }

    /// The empty range's constant is keccak256 of nothing.
    #[test]
    fn keccak_empty_word_is_the_hash_of_nothing() {
        assert_eq!(
            KECCAK_EMPTY_WORD,
            U256::from_be_bytes(&crypto::KECCAK_EMPTY.0).0
        );
        assert_eq!(
            KECCAK_EMPTY_WORD,
            U256::from_be_bytes(&crypto::Crypto::keccak256(&crypto::HostCrypto, &[]).0).0
        );
    }

    /// KECCAK256 runs in line only on a host with state, as its cold handler does: on a bare
    /// frame a range inside the memory stays unsupported on the threaded handlers and the
    /// reference loop alike, and with state both push its hash.
    #[test]
    fn keccak_in_line_needs_a_host_with_state() {
        // MSTORE8 grows the memory to one word, then KECCAK256 of that word, then STOP.
        let code = Code::new(&[
            0x60, 0x01, 0x60, 0x00, 0x53, 0x60, 0x20, 0x60, 0x00, 0x20, 0x00,
        ]);
        let mut pool = Pool::default();
        let case = (&code, 0, 0, 1_000);
        for bare in [
            threaded_outcome::<Amsterdam, NoState>(&mut pool, case),
            pair_outcome::<Amsterdam, NoState, true>(&mut pool, case),
        ] {
            assert_eq!(bare.halt, Halt::Unsupported(0x20));
            assert_eq!(bare.pc, 9);
        }
        let mut word = [0u8; 32];
        word[0] = 1;
        let hash = crypto::Crypto::keccak256(&crypto::HostCrypto, &word);
        for with_state in [
            threaded_outcome::<Amsterdam, PairHost>(&mut pool, case),
            pair_outcome::<Amsterdam, PairHost, true>(&mut pool, case),
        ] {
            assert_eq!(with_state.halt, Halt::Stop);
            assert_eq!(with_state.top, vec![U256::from_be_bytes(&hash.0).0]);
        }
    }

    /// CALLDATACOPY from a caller's memory to a range that moves the shared buffer: the copy
    /// reads the calldata where the buffer is after the move.
    #[test]
    fn a_copy_from_caller_memory_across_a_reallocation_copies_the_callers_bytes() {
        let code = Code::new(&[0x37]);
        let mut pool = Pool::default();
        let mut frame = Frame::new(&code, 1_000_000, pool.take());
        let caller: Vec<u8> = (0..64u8).map(|byte| byte ^ 0x5a).collect();
        let mut memory = Memory::default();
        memory.grow(64);
        memory.bytes_mut().copy_from_slice(&caller);
        memory.push_frame();
        frame.memory = memory;
        frame.set_calldata(Calldata::Caller { start: 0, len: 64 });
        // Size, start, offset: 4,160 bytes of frame memory where the buffer held two words.
        frame.stack[..3].copy_from_slice(&[[64, 0, 0, 0], [0, 0, 0, 0], [4096, 0, 0, 0]]);
        frame.height = 3;
        let step =
            environment::calldatacopy::<Amsterdam, PairHost>(&mut frame, &mut PairHost::new());
        assert_eq!(step, Ok(()));
        assert_eq!((frame.height, frame.pc), (0, 1));
        assert_eq!(frame.memory().len(), 4160);
        assert_eq!(&frame.memory()[4096..], &caller[..]);
        assert!(frame.memory()[..4096].iter().all(|byte| *byte == 0));
    }
}
