//! The frame stack: every frame of a transaction runs from the one loop in [`run`], with
//! `vm/interpreter.py:process_call` and `process_create` around it and the child lifecycle of
//! `vm/instructions/system.py:generic_call` and `generic_create`. Each frame runs in its depth's
//! slot of a heap frame stack, where a frame whose CALL or CREATE spawns a child waits until the
//! child ends, so depth costs a slot and its stack buffer a level and no native stack: the 4 MiB of
//! ZisK's stack never see it. A call whose child runs no code, a precompile or an account without
//! code, needs no frame: it is made where its caller stands, which never waits ([`call_in_place`]).
//!
//! A frame in its slot keeps its code as a raw view, made anew from its [`CodeRef`] before each
//! of its runs, since the slots live for the block and the caches change between runs. A
//! frame's `CodeRef` stays valid while it lives: its code was prepared before the marks of its
//! children (`begin`), so no child's end truncates the cache or the scratch below it, and the
//! arena never moves or replaces a chunk at or below the one being filled (`crate::code`).
//!
//! The spec snapshots the transaction state for each frame and gives each its own logs,
//! self-destructs and warm sets, merged into the caller on success. Here one journal, one log
//! buffer and one code cache serve the transaction, and a failed frame goes back to the marks it
//! took when it began: the journal undoes its writes, warm marks and self-destructs, the logs it
//! emitted are dropped, and the codes prepared while it ran leave the cache. `created_accounts` is
//! not journaled (`copy_tx_state` does not roll it back). A frame's own code is prepared before its
//! mark, so a frame that fails over and over does not prepare its code again each time.
//!
//! What a transaction's frames hold lives in [`Buffers`], one per block, reused by every
//! transaction (ZisK's allocator never frees). Its worst cases:
//!
//! - Memory: one buffer shared by the live frames (`crate::memory`). The most memory live
//!   frames hold at one moment is what their gas paid for: frame `d` has at most 63/64 of its
//!   caller's gas left after its own memory and call, which a search over the split puts at
//!   about 603,600 words (19.3 MB) for 2^24 gas, spread over about 160 frames, and 840,000
//!   words (26.9 MB) for a 30,000,000-gas system call. The buffer is a pool of that 19.3 MB,
//!   taken whole once a transaction grows past its first allocation, so no transaction's
//!   growth leaves a copy behind; only a system call of a crafted system contract grows past
//!   it, by doubling, to 58 MB with the pool it left. A buffer per depth, kept for the next
//!   frame at that depth, would instead add up what each depth ever paid for over the block,
//!   about 189 MB for 200,000,000 gas, and reserving each frame's affordable memory up front
//!   about 375 MB for one 2^24-gas transaction.
//! - Frames: a slot per depth reached, kept for the block, each with a stack of 1,024 words
//!   (32 KiB): at most 1,025 stacks, 33.6 MB. Depth 1,024 is out of reach: 63/64 of the gas a
//!   level, with 112 gas for the shortest call (ADDRESS and a self-DELEGATECALL or STATICCALL),
//!   leaves too little past depth 493 for 2^24 gas (16.2 MB) and 530 for 30M (17.4 MB). The
//!   slots themselves, 864 bytes each, are reserved for all 1,025 depths at the block's first
//!   call, 0.9 MB, so they never move and leave no smaller copies behind.
//! - Return data: one buffer, the running frame's, at most one frame's output (2.9 MB for 2^24
//!   gas, 3.9 MB for 30M), 4x with doubling.
//! - Codes: the block's cache, at most [`CODE_CACHE_BUDGET`] (32 MiB) of chunks (`crate::code`),
//!   emptied between transactions once it holds more than half of it. The scratch codes are
//!   those of the live frames. Each live CREATE frame's initcode is a range of its creator's
//!   paid memory, prepared (9/8) into 512 KiB chunks that mixed sizes fill to 72% at worst. A
//!   level of a CREATE chain pays at least its initcode's memory and CREATE's 12,000 gas plus 2
//!   a word, so the chains that hold the most, 103 and 134 levels of 128 KiB initcodes, reach
//!   21.1 MB for 2^24 gas and 27.5 MB for 30M. Each code the cache had no room for is held once
//!   while a frame runs it: a transaction that fills the cache and then warms its accounts with
//!   BALANCE (3,005 gas each) before it calls them in a chain pays the access outside the 63/64
//!   rule, so the chain spends only its 113 to 120 gas a level and reaches 470 to 481 frames of
//!   distinct 64 KiB codes for 2^24 gas, 36.2 MB in 512 KiB chunks of seven, and 516 to 523 for
//!   30M, 39.3 MB. A code prepared past the budget leaves the scratch when its frame ends, so
//!   codes called one after another, or CREATEs run one after another, hold one code's chunk,
//!   not one each. Scratch: 57 MB for transactions, 67 MB with system calls.
//! - Indexes: the cache and the scratch each find codes through an index table of 36-byte
//!   entries and 8-byte slots at most half full, which leaves only its slots behind when it
//!   doubles, so at most 100 bytes for each distinct code it took, and the cache's list of its
//!   codes, 56 bytes each. A distinct code takes an account access of at least 2,900 gas and a
//!   call of 113, and the same code can enter both tables (prepared in the scratch inside a
//!   frame that fills the cache and reverts, then cached once the revert has emptied it) for a
//!   second call and fills of half the cache, about 1.35M gas each. Both tables can pass 16,384
//!   codes in 60,000,000 gas, 5.1 MB with the list, and only one can pass 65,536 in 200,000,000
//!   (65,537 codes at 3,013 gas take 197.5M), about 10 MB, and each keeps 8 KiB of recent codes.
//!
//! With transient storage (`crate::state`: 262,144 slots for 2^17 keys, 2 MiB, and 104 bytes a
//! key of one transaction, 19.5 MB at most) and the logs (8 MB), the EVM holds at most about
//! 230.5 MB for a crafted 200,000,000-gas block (memory 58, frames 18, return data 16, code cache
//! 34, indexes 10, scratch 67, transient 19.5, logs 8), and about 171.5 MB for a valid
//! 60,000,000-gas one, whose system calls run small known code (memory 19, frames 17, return data
//! 12, code cache 34, indexes 5, scratch 57, transient 19.5, logs 8), against a 507 MiB heap.
//!
//! A frame beyond the cache's budget prepares its code each time it starts: a crafted
//! transaction that first fills the cache (a transaction may find it half full) with distinct
//! codes and then calls one more 64 KiB code in a loop pays a copy and an analysis of 64 KiB
//! for each warm call. At 115 gas a turn that is about 134,000 copies and analyses of the
//! code in one 2^24-gas transaction, some 8.8 GB copied. The cost of proving it grows; the
//! memory does not.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crypto::Crypto;
use primitives::{Address, B256, U256};

use crate::code::{CODE_CACHE_BUDGET, CacheMark, CodeCache, CodeRef, CodeView};
use crate::environment::{BlockEnv, TxEnv, address_word};
use crate::execution::{Feature, TxError, TxHost};
use crate::fork::Fork;
use crate::gas::GasMeter;
use crate::interpreter::{
    Calldata, Exception, Frame, Halt, MAX_FRAME_GAS, OUT_OF_GAS, Pool, Start, Step,
};
use crate::logs::Logs;
use crate::memory::Memory;
use crate::precompiles::{self, Output, Precompile};
use crate::state::{Checkpoint, Fatal, State, StateSource};
use crate::system::{Pending, PendingKind, STACK_DEPTH_LIMIT};

/// What the frames of a transaction reuse (the module documentation).
#[derive(Default)]
pub(crate) struct Buffers {
    /// Kept here between transactions: the top frame takes it, and each frame hands it to the
    /// frame that runs next, a child it spawns or its caller when it ends.
    memory: Memory,
    /// As `memory`.
    return_data: Vec<u8>,
    /// The frame at each depth reached, kept with its stack for the next frame at that depth:
    /// the running frame is the deepest live one, and those above it wait for their child.
    frames: Vec<Slot>,
    /// The block's codes, within [`CODE_CACHE_BUDGET`].
    codes: CodeCache,
    /// The codes the live frames prepared for themselves: initcodes, and codes the block's
    /// cache had no room for, found by hash while a frame running one stands.
    scratch: CodeCache,
    /// Where a precompile writes its output before it becomes the frame's: one allocation for
    /// the block instead of a buffer zeroed at every call.
    precompile_output: PrecompileOutput,
}

/// A heap array, which `Default` does not build for arrays this long.
struct PrecompileOutput(Box<[u8; precompiles::OUTPUT_MAX]>);

impl Default for PrecompileOutput {
    fn default() -> Self {
        Self(Box::new([0; precompiles::OUTPUT_MAX]))
    }
}

/// The code a frame runs, or the precompile it runs instead.
#[derive(Clone, Copy)]
enum Source {
    Empty,
    Cached(CodeRef),
    Scratch(CodeRef),
    Precompile(Precompile),
}

#[derive(Clone, Copy)]
enum Input {
    Transaction,
    Caller { start: usize, len: usize },
    None,
}

/// A frame's code and calldata and what its end needs.
#[derive(Clone, Copy)]
struct Life {
    code: Source,
    calldata: Input,
    /// What a failure of the frame goes back to.
    checkpoint: Checkpoint,
    logs: usize,
    codes: CacheMark,
    /// The scratch codes before the frame's own, which go when it ends.
    scratch: CacheMark,
    /// A create frame, which deploys its output to its own account.
    create: bool,
}

/// A frame of the frame stack, what it runs and what its caller does with its result.
struct Slot {
    frame: Frame<'static>,
    life: Life,
    /// The top frame's is never read.
    waiting: Waiting,
    /// The first word of the frame's memory in the shared buffer, kept while its child runs.
    memory_base: usize,
}

/// What a frame's caller does with its result. A create's new account is the child's own
/// address, which its frame holds, so the variants hold whole words only: an address here would
/// sit at an odd offset, written and read back in narrow pieces at every call.
#[derive(Clone, Copy)]
enum Waiting {
    Call {
        new_account_charged: bool,
        output: (usize, usize),
    },
    Create {
        new_account_charged: bool,
    },
}

/// The transaction's top frame (`create_evm`'s result).
pub(crate) struct TopFrame<'t> {
    pub caller: Address,
    pub target: Address,
    pub value: U256,
    pub meter: GasMeter,
    pub kind: TopKind<'t>,
}

pub(crate) enum TopKind<'t> {
    Call {
        data: &'t [u8],
        code_address: Address,
        code_hash: B256,
        disable_precompiles: bool,
    },
    Create {
        init_code: &'t [u8],
    },
}

/// How a frame begins: `process_call`'s value transfer and code, or `process_create`'s new
/// account first.
enum Begin<'b> {
    Call {
        code_address: &'b Address,
        code_hash: &'b B256,
        transfer: bool,
        disable_precompiles: bool,
        calldata: Input,
    },
    Create {
        init_code: &'b [u8],
    },
}

/// The account a frame runs as, its caller and the value it brings, read where the request
/// holds them.
struct Message<'m> {
    caller: &'m Address,
    target: &'m Address,
    value: &'m U256,
}

/// `process_create`'s start and `process_call`'s, up to the code: the snapshot, then for a
/// create the new account's storage cleared, its mark and nonce, then the value with its
/// transfer log (a fork with [`Fork::TRANSFER_LOGS`]), and the code prepared. A precompile runs in place of code, and runs nothing
/// when a delegation led to it.
#[allow(clippy::too_many_arguments)]
fn begin<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    logs: &mut Logs,
    codes: &mut CodeCache,
    scratch: &mut CodeCache,
    crypto: &C,
    message: &Message<'_>,
    begin: Begin<'_>,
) -> Result<Life, TxError> {
    let checkpoint = state.checkpoint();
    let scratch_mark = scratch.mark();
    let logs_mark = logs.len();
    let (caller, target, value) = (message.caller, message.target, message.value);
    let transfer = match begin {
        Begin::Call { transfer, .. } => transfer,
        Begin::Create { .. } => {
            state.destroy_storage(target);
            state.mark_created(target);
            state.increment_nonce(target, crypto)?;
            true
        }
    };
    if transfer && !value.is_zero() {
        state.move_ether(caller, target, *value, crypto)?;
        if F::TRANSFER_LOGS && caller != target {
            logs.push_transfer(caller, target, value);
        }
    }
    let (code, calldata, create) = match begin {
        Begin::Call {
            code_address,
            code_hash,
            disable_precompiles,
            calldata,
            ..
        } => {
            let code = if let Some(precompile) = F::precompile(code_address) {
                if disable_precompiles {
                    Source::Empty
                } else {
                    Source::Precompile(precompile)
                }
            } else if state.is_empty_code(code_hash) {
                Source::Empty
            } else if let Some(code) = codes.find(code_hash) {
                // Whatever dispatched the frame read this code already (the CALL family, or the
                // top frame's preparation), and nothing since changes what a read finds.
                Source::Cached(code)
            } else {
                let bytes = state.code(code_hash)?;
                if bytes.is_empty() {
                    Source::Empty
                } else {
                    match codes.get_or_prepare_within(code_hash, bytes, CODE_CACHE_BUDGET) {
                        Some(code) => Source::Cached(code),
                        None => Source::Scratch(scratch.get_or_prepare(code_hash, bytes)),
                    }
                }
            };
            (code, calldata, false)
        }
        Begin::Create { init_code } => {
            let code = if init_code.is_empty() {
                Source::Empty
            } else {
                Source::Scratch(scratch.prepare_unindexed(init_code))
            };
            (code, Input::None, true)
        }
    };
    Ok(Life {
        code,
        calldata,
        checkpoint,
        logs: logs_mark,
        codes: codes.mark(),
        scratch: scratch_mark,
        create,
    })
}

/// `process_create`'s deposit checks and charges on a successful create frame's output:
/// Amsterdam's hashing per word and state gas per byte, or BPO2's 200 a byte. BPO2 charges
/// before its size check, Amsterdam after; either failure is an exceptional halt that ends the
/// frame the same way.
fn deposit<F: Fork>(meter: &mut GasMeter, code: &[u8]) -> Result<(), Exception> {
    if code.first() == Some(&0xef) {
        return Err(Exception::InvalidContractPrefix);
    }
    if code.len() > F::MAX_CODE_SIZE {
        return Err(Exception::OutOfGas);
    }
    let len = code.len() as u64;
    let execution_gas =
        F::GAS_CODE_HASH_PER_WORD * len.div_ceil(32) + F::GAS_CODE_DEPOSIT_PER_BYTE * len;
    meter
        .charge_gas(execution_gas)
        .and_then(|()| meter.charge_state_gas(F::STATE_GAS_PER_CODE_BYTE * len))
        .map_err(|_| Exception::OutOfGas)
}

/// A child's result applied to its caller (`generic_call` and `generic_create` after
/// `process_call` or `process_create` returns): the gas back, the new account's state gas back
/// on failure, the result pushed, and a call's output copied into the memory its out range
/// reserved. The return data is already the child's. A create child's account is `created`.
fn resume<F: Fork>(
    frame: &mut Frame<'_>,
    waiting: Waiting,
    succeeded: bool,
    child: &GasMeter,
    created: Option<&Address>,
) -> Step {
    let new_account_charged = match waiting {
        Waiting::Call {
            new_account_charged,
            ..
        }
        | Waiting::Create {
            new_account_charged,
            ..
        } => new_account_charged,
    };
    frame.with_meter(|meter| {
        meter.incorporate_child(child, succeeded);
        if !succeeded && new_account_charged {
            meter.credit_state_gas_refund(F::STATE_GAS_NEW_ACCOUNT);
        }
    });
    match waiting {
        Waiting::Call {
            output: (offset, size),
            ..
        } => {
            frame.push([u64::from(succeeded), 0, 0, 0])?;
            let (return_data, memory) = frame.return_data_and_memory_mut();
            let len = size.min(return_data.len());
            if len > 0 {
                memory
                    .get_mut(offset..offset.saturating_add(len))
                    .ok_or(OUT_OF_GAS)?
                    .copy_from_slice(return_data.get(..len).unwrap_or_default());
            }
        }
        Waiting::Create { .. } => {
            let word = match created {
                Some(address) if succeeded => address_word(address),
                _ => [0; 4],
            };
            frame.push(word)?;
        }
    }
    Ok(())
}

/// Whether a child's calldata from its caller's memory does not lie whole below the child's own
/// memory, at `base_offset`, where CALLDATALOAD reads it in place (`Frame::calldata_len`); an
/// empty range reads nothing wherever it starts. Every call grows its caller's memory over the
/// input range before it pushes the child's frame (`system::ranges`), so this never holds; it is
/// checked once per call, right after the push sets the child's base, since nothing below a live
/// frame's base shrinks while it runs, and the run stops with `Fatal` where it holds.
#[inline(always)]
fn calldata_past_base(calldata: Input, base_offset: usize) -> bool {
    match calldata {
        Input::Caller { start, len } => {
            len != 0 && start.checked_add(len).is_none_or(|end| end > base_offset)
        }
        _ => false,
    }
}

/// [`calldata_past_base`]'s error, out of line: in line, its path changes how `run_frames` is
/// laid out, which costs every call.
#[cold]
#[inline(never)]
fn calldata_fatal() -> TxError {
    TxError::Fatal(Fatal::Arithmetic)
}

fn calldata<'t>(input: Input, transaction: &'t [u8]) -> Calldata<'t> {
    match input {
        Input::Transaction => Calldata::Slice(transaction),
        Input::Caller { start, len } => Calldata::Caller { start, len },
        Input::None => Calldata::Slice(&[]),
    }
}

/// The code a frame of `code` runs: none for a precompile or an account without code.
fn view<'c>(codes: &'c CodeCache, scratch: &'c CodeCache, code: Source) -> CodeView<'c> {
    match code {
        Source::Empty | Source::Precompile(_) => CodeView::EMPTY,
        Source::Cached(code) => codes.view(code),
        Source::Scratch(code) => scratch.view(code),
    }
}

/// Runs the transaction's top frame and every frame it spawns, and returns the top frame's
/// meter, settled, and how it ended: `Stop`, `Return`, `Revert` or an exception. Its output is
/// left for [`Pool::last_output`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn run<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    block: &BlockEnv<'_>,
    tx: &TxEnv<'_>,
    logs: &mut Logs,
    pool: &mut Pool,
    crypto: &C,
    top: TopFrame<'_>,
) -> Result<(GasMeter, Halt), TxError> {
    run_frames::<F, S, C, true>(state, block, tx, logs, pool, crypto, top)
}

/// [`run`]. With `IN_PLACE` a call whose child runs no code is made where its caller stands,
/// by the CALL handler through the host ([`call_in_place`]); without it that child gets a frame
/// of its own like any other, the lifecycle the tests hold the in-place calls to.
///
/// Out of line: inlined into `process_top_level`, the frames' locals lay past 2 KiB of its
/// stack frame, where every access takes three instructions instead of one.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_frames<'a, F: Fork, S: StateSource<'a>, C: Crypto, const IN_PLACE: bool>(
    state: &mut State<'a, S>,
    block: &BlockEnv<'_>,
    tx: &TxEnv<'_>,
    logs: &mut Logs,
    pool: &mut Pool,
    crypto: &C,
    top: TopFrame<'_>,
) -> Result<(GasMeter, Halt), TxError> {
    crypto::profile_scope!(Interpreter);
    let Pool {
        calls,
        output: top_output,
        ..
    } = pool;
    calls.memory.reset(0);
    calls.return_data.clear();
    // No frame is live between transactions, so no code reference is held: a cache past half
    // its budget empties here, and each transaction has at least half of it for its own codes.
    calls.scratch.clear();
    if calls.codes.bytes() > CODE_CACHE_BUDGET / 2 {
        calls.codes.clear();
    }
    let message = Message {
        caller: &top.caller,
        target: &top.target,
        value: &top.value,
    };
    let (transaction, begin_top) = match &top.kind {
        TopKind::Call {
            data,
            code_address,
            code_hash,
            disable_precompiles,
        } => (
            *data,
            Begin::Call {
                code_address,
                code_hash,
                transfer: true,
                disable_precompiles: *disable_precompiles,
                calldata: Input::Transaction,
            },
        ),
        TopKind::Create { init_code } => (&[][..], Begin::Create { init_code }),
    };
    let life = begin::<F, S, C>(
        state,
        logs,
        &mut calls.codes,
        &mut calls.scratch,
        crypto,
        &message,
        begin_top,
    )?;
    let start = Start {
        meter: top.meter,
        address: &top.target,
        caller: &top.caller,
        value: &top.value,
        is_static: false,
        depth: 0,
    };
    let unused = Waiting::Call {
        new_account_charged: false,
        output: (0, 0),
    };
    enter(calls, start, life, unused, transaction)?;
    let Buffers {
        memory,
        return_data,
        frames,
        codes,
        scratch,
        precompile_output,
    } = calls;
    // One host for every run of the transaction's frames, made once instead of at each run;
    // between runs the frame stack reaches the state and the logs through it.
    let mut host = TxHost {
        state,
        crypto,
        block,
        tx,
        logs,
        precompile_output: Some(&mut precompile_output.0),
    };
    let mut depth = 0;
    // How applying a child's result to its caller went: a failure ends the caller at once.
    let mut resumed: Step = Ok(());
    loop {
        let Some(slot) = frames.get_mut(depth) else {
            return Err(TxError::Fatal(Fatal::Arithmetic));
        };
        let halt = match (resumed, slot.life.code) {
            (Err(halt), _) => halt,
            // A precompile never spawns a child, so it never resumes.
            (Ok(()), Source::Precompile(precompile)) => {
                let Some(output) = host.precompile_output.as_deref_mut() else {
                    return Err(TxError::Fatal(Fatal::Arithmetic));
                };
                run_precompile(&mut slot.frame, precompile, crypto, output)
            }
            (Ok(()), code) => {
                // SAFETY: the view is made anew for each run, and nothing changes the caches
                // while one goes on: `begin` and `settle`, which prepare and drop codes, run
                // between runs, and the run borrows neither cache.
                unsafe { slot.frame.set_code(view(codes, scratch, code)) };
                #[cfg(any(test, debug_assertions))]
                let generations = (codes.generation(), scratch.generation());
                // Without `IN_PLACE` the run's host has no buffer, so every call takes a frame.
                let kept = if IN_PLACE {
                    None
                } else {
                    host.precompile_output.take()
                };
                let halt = slot.frame.run_with::<F, _>(&mut host);
                if !IN_PLACE {
                    host.precompile_output = kept;
                }
                #[cfg(any(test, debug_assertions))]
                assert_eq!(
                    generations,
                    (codes.generation(), scratch.generation()),
                    "a run changed the codes it runs"
                );
                halt
            }
        };
        resumed = Ok(());
        match halt {
            Halt::Child => {
                slot.frame.forget_code();
                // A handler that returns `Child` always leaves its request.
                let Some(pending) = slot.frame.pending.as_ref() else {
                    return Err(TxError::Fatal(Fatal::Arithmetic));
                };
                let (life, waiting) = spawn::<F, S, C>(
                    host.state,
                    host.logs,
                    codes,
                    scratch,
                    slot.frame.memory_ref(),
                    crypto,
                    pending,
                )?;
                // The calldata range alone, for the check after the push: keeping all of `life`
                // until then costs every call.
                let calldata = life.calldata;
                make_slot(frames, depth + 1, life, waiting);
                let (callers, children) = frames.split_at_mut(depth + 1);
                let (Some(caller), Some(child)) = (callers.last_mut(), children.first_mut()) else {
                    return Err(TxError::Fatal(Fatal::Arithmetic));
                };
                let Some(pending) = caller.frame.pending.as_ref() else {
                    return Err(TxError::Fatal(Fatal::Arithmetic));
                };
                let start = Start {
                    meter: GasMeter::new(pending.gas, pending.reservoir),
                    address: &pending.target,
                    caller: &pending.caller,
                    value: &pending.value,
                    is_static: pending.is_static,
                    depth: depth + 1,
                };
                start_slot(child, start, life, waiting, transaction);
                caller.frame.pending = None;
                caller.memory_base = caller.frame.memory_mut_ref().push_frame();
                caller.frame.hand_buffers_to(&mut child.frame);
                if calldata_past_base(calldata, child.frame.memory_ref().base_offset()) {
                    return Err(calldata_fatal());
                }
                depth += 1;
            }
            Halt::Unsupported(op) => return Err(TxError::Blocked(Feature::Opcode(op))),
            Halt::Abort(fatal) => return Err(TxError::Fatal(fatal)),
            ended => {
                let meter = slot.frame.meter();
                let deploys_to = slot.life.create.then_some(slot.frame.address);
                let output = slot.frame.output_range();
                slot.frame.forget_code();
                let (succeeded, meter, halt, output) = settle::<F, S, C>(
                    host.state,
                    host.logs,
                    codes,
                    scratch,
                    slot.frame.memory_ref(),
                    crypto,
                    &slot.life,
                    deploys_to,
                    ended,
                    meter,
                    output,
                )?;
                let waiting = slot.waiting;
                let (frame_memory, frame_return_data) = slot.frame.memory_and_return_data_mut();
                let output = frame_memory
                    .bytes()
                    .get(output.0..output.0.saturating_add(output.1))
                    .unwrap_or_default();
                let Some(caller_depth) = depth.checked_sub(1) else {
                    top_output.clear();
                    top_output.extend_from_slice(output);
                    slot.frame.suspend(memory, return_data);
                    return Ok((meter, halt));
                };
                // The frame's output becomes the return data its caller gets with the buffers;
                // a successful create gives its caller none.
                frame_return_data.clear();
                if matches!(waiting, Waiting::Call { .. }) || !succeeded {
                    frame_return_data.extend_from_slice(output);
                }
                let (callers, children) = frames.split_at_mut(depth);
                let (Some(caller), Some(child)) = (callers.last_mut(), children.first_mut()) else {
                    return Err(TxError::Fatal(Fatal::Arithmetic));
                };
                child.frame.memory_mut_ref().pop_frame(caller.memory_base);
                child.frame.hand_buffers_to(&mut caller.frame);
                depth = caller_depth;
                let created = child.life.create.then_some(&child.frame.address);
                resumed = resume::<F>(&mut caller.frame, waiting, succeeded, &meter, created);
            }
        }
    }
}

/// Starts the transaction's top frame in the slot at depth 0, which the block's first
/// transaction makes, and gives it the memory and the return data; a child gets them from its
/// caller instead.
#[inline(always)]
fn enter(
    calls: &mut Buffers,
    start: Start<'_>,
    life: Life,
    waiting: Waiting,
    transaction: &[u8],
) -> Result<(), TxError> {
    let Buffers {
        memory,
        return_data,
        frames,
        ..
    } = calls;
    make_slot(frames, 0, life, waiting);
    let Some(slot) = frames.first_mut() else {
        return Err(TxError::Fatal(Fatal::Arithmetic));
    };
    start_slot(slot, start, life, waiting, transaction);
    slot.frame.give_buffers(memory, return_data);
    Ok(())
}

/// Makes the slot at `depth`, holding `life` and `waiting`, when no frame was at that depth
/// before.
#[inline(always)]
fn make_slot(frames: &mut Vec<Slot>, depth: usize, life: Life, waiting: Waiting) {
    if depth == frames.len() {
        // The top frame's slot alone until the block's first child, then every depth a
        // transaction can reach: the slots never move again, and growing by doubling would leave
        // each smaller copy behind.
        let slots = if depth == 0 { 1 } else { STACK_DEPTH_LIMIT + 1 };
        if frames.capacity() < slots {
            frames.reserve_exact(slots - frames.len());
        }
        frames.push(Slot {
            frame: Frame::stacked(),
            life,
            waiting,
            memory_base: 0,
        });
    }
}

/// Starts the frame in `slot` over on `start`, with `life` and `waiting`.
///
/// Inlined, so that the frame's fields are written from the request where it stands.
#[inline(always)]
fn start_slot(slot: &mut Slot, start: Start<'_>, life: Life, waiting: Waiting, transaction: &[u8]) {
    slot.life = life;
    slot.waiting = waiting;
    // SAFETY: a `Slice` calldata is the transaction's data, which outlives every run of the
    // transaction's frames; the next transaction starts the slot over before it runs.
    unsafe {
        slot.frame
            .restart(start, calldata(life.calldata, transaction))
    };
}

/// A call whose child runs no code, made where its caller stands, which never waits: a
/// precompile (`process_call` runs `PRE_COMPILED_CONTRACTS[code_address]` in place of code),
/// a precompile a delegation led to, which runs nothing, or an account without code. It does
/// what [`spawn`], [`run_precompile`], [`settle`] and [`resume`] do for a child frame, in their
/// order: the snapshot, the value moved with its log, the precompile on the child's gas, a
/// failure's changes and logs undone and its gas consumed, the output as the return data, then
/// the caller resumed. `None`, leaving the request, when the child needs a frame. The CALL
/// handler makes it, through [`Host::call_in_place`](crate::interpreter::Host::call_in_place).
///
/// Out of line: inlined into the handler, the registers it takes are saved and restored on
/// every call into code too.
#[inline(never)]
pub(crate) fn call_in_place<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    frame: &mut Frame<'_>,
    state: &mut State<'a, S>,
    logs: &mut Logs,
    crypto: &C,
    output: &mut [u8; precompiles::OUTPUT_MAX],
) -> Option<Step> {
    let pending = frame.pending.as_ref()?;
    let PendingKind::Call {
        code_address,
        code_hash,
        transfer,
        disable_precompiles,
        input,
        output: output_range,
    } = &pending.kind
    else {
        return None;
    };
    let precompile = match F::precompile(code_address) {
        Some(precompile) => (!disable_precompiles).then_some(precompile),
        None if state.is_empty_code(code_hash) => None,
        None => return None,
    };
    let (gas, reservoir, new_account_charged) =
        (pending.gas, pending.reservoir, pending.new_account_charged);
    let (input, output_range) = (*input, *output_range);
    let checkpoint = state.checkpoint();
    let logs_mark = logs.len();
    if *transfer && !pending.value.is_zero() {
        if let Err(fatal) =
            state.move_ether(&pending.caller, &pending.target, pending.value, crypto)
        {
            return Some(Err(Halt::Abort(fatal)));
        }
        if F::TRANSFER_LOGS && pending.caller != pending.target {
            logs.push_transfer(&pending.caller, &pending.target, &pending.value);
        }
    }
    frame.pending = None;
    // A child frame's counter holds no more than `MAX_FRAME_GAS`.
    let mut meter = GasMeter::new(gas.min(MAX_FRAME_GAS), reservoir);
    let succeeded = match precompile {
        None => true,
        Some(precompile) => {
            // The calldata is a range of the caller's memory, named by its place in the
            // shared buffer.
            let start = input.0.saturating_sub(frame.memory_ref().base_offset());
            let (name, accelerators) = precompile.profile_tags();
            let result = crypto::profile::precompile(name, accelerators, || {
                let calldata = frame
                    .memory()
                    .get(start..start.saturating_add(input.1))
                    .unwrap_or_default();
                precompiles::run(precompile, calldata, &mut meter.gas_left, crypto, output)
            });
            match result {
                Ok(Output::Input) => {
                    frame.return_memory(start, input.1);
                    true
                }
                Ok(Output::Buffer(len)) => {
                    frame.return_data.clear();
                    frame
                        .return_data
                        .extend_from_slice(output.get(..len).unwrap_or_default());
                    true
                }
                Err(_) => {
                    meter.restore_state_gas();
                    meter.forfeit_remaining_gas();
                    state.revert(checkpoint);
                    logs.truncate(logs_mark);
                    false
                }
            }
        }
    };
    let waiting = Waiting::Call {
        new_account_charged,
        output: output_range,
    };
    Some(resume::<F>(frame, waiting, succeeded, &meter, None))
}

/// `PRE_COMPILED_CONTRACTS[code_address](evm)` in `process_call`: the precompile on the frame's
/// call data and gas, its output left as the frame's RETURN data. Its exception ends the frame
/// as an opcode's would.
fn run_precompile<C: Crypto>(
    frame: &mut Frame<'_>,
    precompile: Precompile,
    crypto: &C,
    output: &mut [u8; precompiles::OUTPUT_MAX],
) -> Halt {
    let (name, accelerators) = precompile.profile_tags();
    crypto::profile::precompile(name, accelerators, || {
        let mut meter = frame.meter();
        let result = precompiles::run(
            precompile,
            frame.calldata(),
            &mut meter.gas_left,
            crypto,
            output,
        );
        frame.set_meter(meter);
        match result {
            Ok(Output::Input) => frame.return_calldata(),
            Ok(Output::Buffer(len)) => frame.return_bytes(output.get(..len).unwrap_or_default()),
            Err(exception) => Halt::Exception(exception),
        }
    })
}

/// The child `pending` describes, begun: its life and what its caller waits for. `memory` is
/// the caller's, still the top of the buffer.
#[allow(clippy::too_many_arguments)]
fn spawn<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    logs: &mut Logs,
    codes: &mut CodeCache,
    scratch: &mut CodeCache,
    memory: &Memory,
    crypto: &C,
    pending: &Pending,
) -> Result<(Life, Waiting), TxError> {
    let message = Message {
        caller: &pending.caller,
        target: &pending.target,
        value: &pending.value,
    };
    match &pending.kind {
        PendingKind::Call {
            code_address,
            code_hash,
            transfer,
            disable_precompiles,
            input,
            output,
        } => {
            let begin_call = Begin::Call {
                code_address,
                code_hash,
                transfer: *transfer,
                disable_precompiles: *disable_precompiles,
                calldata: Input::Caller {
                    start: input.0,
                    len: input.1,
                },
            };
            let life = begin::<F, S, C>(state, logs, codes, scratch, crypto, &message, begin_call)?;
            let waiting = Waiting::Call {
                new_account_charged: pending.new_account_charged,
                output: *output,
            };
            Ok((life, waiting))
        }
        PendingKind::Create { init } => {
            let init_code = memory
                .bytes()
                .get(init.0..init.0.saturating_add(init.1))
                .unwrap_or_default();
            let begin_create = Begin::Create { init_code };
            let life =
                begin::<F, S, C>(state, logs, codes, scratch, crypto, &message, begin_create)?;
            let waiting = Waiting::Create {
                new_account_charged: pending.new_account_charged,
            };
            Ok((life, waiting))
        }
    }
}

/// The end of a frame (`process_call`'s handlers, then `process_create`'s deposit): the meter
/// settled (state gas back to its baseline on a revert or a halt, the execution gas forfeited
/// on a halt), a create's code checked, charged and set, and on failure the frame's changes,
/// logs and prepared codes undone. A create frame deploys to `deploys_to`, its own account.
/// Returns whether it succeeded, its meter, how it ended and its output range in its memory.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn settle<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    logs: &mut Logs,
    codes: &mut CodeCache,
    scratch: &mut CodeCache,
    memory: &Memory,
    crypto: &C,
    life: &Life,
    deploys_to: Option<Address>,
    halt: Halt,
    mut meter: GasMeter,
    output: (usize, usize),
) -> Result<(bool, GasMeter, Halt, (usize, usize)), TxError> {
    let mut halt = halt;
    let mut output = output;
    let mut succeeded = matches!(halt, Halt::Stop | Halt::Return);
    match halt {
        Halt::Revert => meter.restore_state_gas(),
        Halt::Exception(_) => {
            meter.restore_state_gas();
            meter.forfeit_remaining_gas();
            output = (0, 0);
        }
        _ => {}
    }
    if let (true, Some(address)) = (succeeded, deploys_to) {
        let code = memory
            .bytes()
            .get(output.0..output.0.saturating_add(output.1))
            .unwrap_or_default();
        match deposit::<F>(&mut meter, code) {
            Ok(()) => state.set_code(&address, code, crypto)?,
            Err(exception) => {
                meter.restore_state_gas();
                meter.forfeit_remaining_gas();
                output = (0, 0);
                succeeded = false;
                halt = Halt::Exception(exception);
            }
        }
    }
    if !succeeded {
        state.revert(life.checkpoint);
        logs.truncate(life.logs);
        codes.truncate(life.codes);
    }
    scratch.truncate(life.scratch);
    Ok((succeeded, meter, halt, output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fork::{Amsterdam, Bpo2};

    /// A child's calldata from its caller's memory passes the per-call check when it ends at or
    /// below the child's base or is empty, and fails it, `Fatal`, past the base or when its end
    /// overflows: CALLDATALOAD reads the range in place, so a call that pushed a child over a
    /// range its caller's memory does not hold stops the run instead.
    #[test]
    fn a_child_calldata_past_its_base_is_fatal() {
        let base = 4 * 32;
        for (start, len) in [
            (0, 0),
            (0, base),
            (base - 4, 4),
            (base, 0),
            (7, 0),
            (usize::MAX, 0),
        ] {
            assert!(
                !calldata_past_base(Input::Caller { start, len }, base),
                "{start} {len}"
            );
        }
        for (start, len) in [(0, base + 1), (base, 1), (base - 4, 5), (1, usize::MAX)] {
            assert!(
                calldata_past_base(Input::Caller { start, len }, base),
                "{start} {len}"
            );
        }
        assert!(!calldata_past_base(Input::Transaction, 0));
        assert!(!calldata_past_base(Input::None, 0));
        assert!(matches!(
            calldata_fatal(),
            TxError::Fatal(Fatal::Arithmetic)
        ));
    }

    #[test]
    fn a_deposit_checks_the_prefix_and_the_size_before_it_charges() {
        let mut meter = GasMeter::new(1_000, 2_000);
        assert_eq!(
            deposit::<Amsterdam>(&mut meter, &[0xef]),
            Err(Exception::InvalidContractPrefix)
        );
        assert_eq!(meter, GasMeter::new(1_000, 2_000));
        let too_long = alloc::vec![0u8; Amsterdam::MAX_CODE_SIZE + 1];
        assert_eq!(
            deposit::<Amsterdam>(&mut meter, &too_long),
            Err(Exception::OutOfGas)
        );
        // One word hashed (6) and one byte of state (1,530): the reservoir pays the state gas.
        assert_eq!(deposit::<Amsterdam>(&mut meter, &[0x00]), Ok(()));
        assert_eq!((meter.gas_left, meter.state_gas_left), (994, 470));
        // The empty code costs nothing; 0xEF only matters as the first byte.
        assert_eq!(deposit::<Amsterdam>(&mut meter, &[]), Ok(()));
        assert_eq!(
            deposit::<Amsterdam>(&mut GasMeter::new(100, 10_000), &[0x00, 0xef]),
            Ok(())
        );
        assert_eq!(
            deposit::<Amsterdam>(&mut GasMeter::new(5, 10_000), &[0x00]),
            Err(Exception::OutOfGas)
        );
    }

    #[test]
    fn a_bpo2_deposit_costs_200_a_byte_up_to_24_kib() {
        // `bpo2/vm/interpreter.py:process_create_message`: CODE_DEPOSIT_PER_BYTE, MAX_CODE_SIZE
        // 0x6000, no hashing charge and no state gas.
        let mut meter = GasMeter::new(1_000, 0);
        assert_eq!(deposit::<Bpo2>(&mut meter, &[0x00; 3]), Ok(()));
        assert_eq!(meter, GasMeter::new(400, 0));
        assert_eq!(
            deposit::<Bpo2>(&mut GasMeter::new(399, 0), &[0x00; 2]),
            Err(Exception::OutOfGas)
        );
        let largest = alloc::vec![0u8; 0x6000];
        let mut meter = GasMeter::new(200 * 0x6000, 0);
        assert_eq!(deposit::<Bpo2>(&mut meter, &largest), Ok(()));
        assert_eq!(meter.gas_left, 0);
        let too_long = alloc::vec![0u8; 0x6001];
        assert_eq!(
            deposit::<Bpo2>(&mut GasMeter::new(u64::MAX / 2, 0), &too_long),
            Err(Exception::OutOfGas)
        );
        assert_eq!(
            deposit::<Bpo2>(&mut GasMeter::new(1_000, 0), &[0xef]),
            Err(Exception::InvalidContractPrefix)
        );
    }

    use alloc::collections::BTreeMap;

    use crypto::HostCrypto;

    use crate::delegation::DELEGATION_MARKER;
    use crate::state::{Account, SlotKey, StateError};
    use crate::transaction::CheckedList;

    #[derive(Default)]
    struct World {
        accounts: BTreeMap<Address, Account>,
        codes: BTreeMap<B256, Vec<u8>>,
    }

    impl World {
        fn with(mut self, address: Address, balance: u64, code: &[u8]) -> Self {
            let code_hash = HostCrypto.keccak256(code);
            self.codes.insert(code_hash, code.to_vec());
            self.accounts.insert(
                address,
                Account {
                    nonce: U256::ONE,
                    balance: U256::from_u64(balance),
                    code_hash,
                },
            );
            self
        }
    }

    struct Source<'w>(&'w World);

    impl<'w> StateSource<'w> for Source<'w> {
        fn account<C: Crypto>(
            &mut self,
            address: &Address,
            _: &C,
        ) -> Result<Option<Account>, StateError> {
            Ok(self.0.accounts.get(address).copied())
        }

        fn storage<C: Crypto>(&mut self, _: &Address, _: &B256, _: &C) -> Result<U256, StateError> {
            Ok(U256::ZERO)
        }

        fn code(&mut self, code_hash: &B256) -> Result<&'w [u8], StateError> {
            self.0
                .codes
                .get(code_hash)
                .map(Vec::as_slice)
                .ok_or(StateError::MissingCode)
        }
    }

    const SENDER: Address = Address([0x5e; 20]);
    /// The account whose code each test runs as the transaction's top frame.
    const CONTRACT: Address = Address([0xc0; 20]);
    const EOA: Address = Address([0xe0; 20]);
    const ABSENT: Address = Address([0xab; 20]);
    /// Delegated to IDENTITY, which then runs nothing.
    const TO_PRECOMPILE: Address = Address([0xd4; 20]);
    /// Delegated to `EOA`.
    const TO_EOA: Address = Address([0xde; 20]);
    /// Returns its calldata.
    const ECHO: Address = Address([0xec; 20]);
    /// Reverts with its calldata.
    const REVERTS: Address = Address([0x4e; 20]);
    /// Halts on INVALID.
    const FAILS: Address = Address([0xfa; 20]);
    /// Calls with value into IDENTITY, `EOA` and `ABSENT`, then reverts when its calldata's first
    /// word is not zero.
    const INNER: Address = Address([0x11; 20]);

    const CALL: u8 = 0xf1;
    const CALLCODE: u8 = 0xf2;
    const DELEGATECALL: u8 = 0xf4;
    const STATICCALL: u8 = 0xfa;

    /// Memory: zeros from `ZEROS`, other bytes from `GARBAGE`, a call's output at `OUTPUT`,
    /// INNER's flag at `FLAG` and the return data copied to `SCRATCH`.
    const ZEROS: u64 = 0;
    const GARBAGE: u64 = 1024;
    const OUTPUT: u64 = 2048;
    const FLAG: u64 = 3072;
    const SCRATCH: u64 = 4096;

    const STOP: &[u8] = &[0x00];
    /// REVERT and RETURN of the output window.
    const REVERT: &[u8] = &[0x60, 64, 0x61, 0x08, 0x00, 0xfd];
    const RETURN: &[u8] = &[0x60, 64, 0x61, 0x08, 0x00, 0xf3];

    /// Each precompile by the low bytes of its address, with an input length it reads in full.
    const PRECOMPILES: [(u16, u64); 18] = [
        (0x01, 128),
        (0x02, 32),
        (0x03, 32),
        (0x04, 32),
        (0x05, 96),
        (0x06, 128),
        (0x07, 96),
        (0x08, 192),
        (0x09, 213),
        (0x0a, 192),
        (0x0b, 256),
        (0x0c, 160),
        (0x0d, 512),
        (0x0e, 288),
        (0x0f, 384),
        (0x10, 64),
        (0x11, 128),
        (0x100, 160),
    ];

    fn precompile_address(low: u16) -> Address {
        let mut address = [0u8; 20];
        address[18..].copy_from_slice(&low.to_be_bytes());
        Address(address)
    }

    const IDENTITY: Address = Address([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4]);

    fn push(code: &mut Vec<u8>, value: u64) {
        if value == 0 {
            code.push(0x5f);
            return;
        }
        let skip = value.leading_zeros() as usize / 8;
        code.push(0x5f + (8 - skip) as u8);
        code.extend_from_slice(&value.to_be_bytes()[skip..]);
    }

    fn push_address(code: &mut Vec<u8>, address: &Address) {
        code.push(0x73);
        code.extend_from_slice(&address.0);
    }

    /// `op` to `to` forwarding `gas`, with `value` for CALL and CALLCODE, reading `input` and
    /// writing `output`, both (offset, size).
    fn call(
        code: &mut Vec<u8>,
        op: u8,
        to: &Address,
        gas: u64,
        value: u64,
        input: (u64, u64),
        output: (u64, u64),
    ) {
        push(code, output.1);
        push(code, output.0);
        push(code, input.1);
        push(code, input.0);
        if matches!(op, CALL | CALLCODE) {
            push(code, value);
        }
        push_address(code, to);
        push(code, gas);
        code.push(op);
    }

    /// Stores, from `slot` on, what the call just made left: its status, the return data's size
    /// and the gas left in one word, the word at `output`, and the return data's hash.
    fn record(code: &mut Vec<u8>, slot: u64, output: u64) {
        // RETURNDATASIZE PUSH1 8 SHL OR GAS PUSH1 64 SHL OR
        code.extend([0x3d, 0x60, 8, 0x1b, 0x17, 0x5a, 0x60, 64, 0x1b, 0x17]);
        push(code, slot);
        code.push(0x55);
        push(code, output);
        code.push(0x51);
        push(code, slot + 1);
        code.push(0x55);
        // RETURNDATACOPY(SCRATCH, 0, RETURNDATASIZE), KECCAK256(SCRATCH, RETURNDATASIZE)
        code.extend([0x3d, 0x5f]);
        push(code, SCRATCH);
        code.extend([0x3e, 0x3d]);
        push(code, SCRATCH);
        code.push(0x20);
        push(code, slot + 2);
        code.push(0x55);
    }

    fn fill_garbage(code: &mut Vec<u8>) {
        for word in 0..32u64 {
            code.push(0x7f);
            code.extend((0..32u64).map(|byte| ((word * 32 + byte) * 37 + 11) as u8));
            push(code, GARBAGE + 32 * word);
            code.push(0x52);
        }
    }

    /// Every precompile on zeros and on other bytes, then IDENTITY onto a range overlapping its
    /// input, each called by `op` with `value` and `gas` and recorded, then `end`.
    fn precompile_calls(op: u8, value: u64, gas: u64, end: &[u8]) -> Vec<u8> {
        let mut code = Vec::new();
        fill_garbage(&mut code);
        let mut slot = 0;
        for (low, len) in PRECOMPILES {
            for input in [ZEROS, GARBAGE] {
                let to = precompile_address(low);
                call(&mut code, op, &to, gas, value, (input, len), (OUTPUT, 64));
                record(&mut code, slot, OUTPUT);
                slot += 3;
            }
        }
        let overlapping = (GARBAGE + 16, 64);
        call(
            &mut code,
            op,
            &IDENTITY,
            gas,
            value,
            (GARBAGE, 64),
            overlapping,
        );
        record(&mut code, slot, GARBAGE + 16);
        code.extend_from_slice(end);
        code
    }

    /// Calls into accounts without code, delegations, contracts that return, revert and halt,
    /// IDENTITY, INNER (reverting, not, and in a static frame) and a value past the balance,
    /// each by `op` with `value` and recorded, then `end`.
    fn account_calls(op: u8, value: u64, end: &[u8]) -> Vec<u8> {
        let mut code = Vec::new();
        fill_garbage(&mut code);
        let mut slot = 0;
        let targets = [
            EOA,
            ABSENT,
            TO_PRECOMPILE,
            TO_EOA,
            ECHO,
            REVERTS,
            FAILS,
            IDENTITY,
        ];
        for to in targets {
            for gas in [0, 100_000] {
                call(&mut code, op, &to, gas, value, (GARBAGE, 64), (OUTPUT, 64));
                record(&mut code, slot, OUTPUT);
                slot += 3;
            }
        }
        for (inner_op, reverts) in [(CALL, 0), (CALL, 1), (STATICCALL, 0)] {
            push(&mut code, reverts);
            push(&mut code, FLAG);
            code.push(0x52);
            call(
                &mut code,
                inner_op,
                &INNER,
                1_000_000,
                0,
                (FLAG, 32),
                (OUTPUT, 64),
            );
            record(&mut code, slot, OUTPUT);
            slot += 3;
        }
        call(
            &mut code,
            op,
            &IDENTITY,
            100_000,
            1 << 40,
            (GARBAGE, 32),
            (OUTPUT, 64),
        );
        record(&mut code, slot, OUTPUT);
        code.extend_from_slice(end);
        code
    }

    fn inner_code() -> Vec<u8> {
        let mut code = Vec::new();
        let mut slot = 0;
        for to in [IDENTITY, EOA, ABSENT] {
            call(&mut code, CALL, &to, 50_000, 1, (ZEROS, 32), (OUTPUT, 32));
            record(&mut code, slot, OUTPUT);
            slot += 3;
        }
        // PUSH0 CALLDATALOAD ISZERO PUSH2 end JUMPI PUSH0 PUSH0 REVERT JUMPDEST STOP
        let end = (code.len() + 10) as u16;
        code.extend([0x5f, 0x35, 0x15, 0x61]);
        code.extend(end.to_be_bytes());
        code.extend([0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x00]);
        code
    }

    fn world(contract: &[u8]) -> World {
        let mut to_precompile = DELEGATION_MARKER.to_vec();
        to_precompile.extend_from_slice(&IDENTITY.0);
        let mut to_eoa = DELEGATION_MARKER.to_vec();
        to_eoa.extend_from_slice(&EOA.0);
        // CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY CALLDATASIZE PUSH0, then RETURN or REVERT.
        let echo = [0x36, 0x5f, 0x5f, 0x37, 0x36, 0x5f, 0xf3];
        let reverts = [0x36, 0x5f, 0x5f, 0x37, 0x36, 0x5f, 0xfd];
        World::default()
            .with(CONTRACT, 1_000, contract)
            .with(EOA, 5, &[])
            .with(TO_PRECOMPILE, 0, &to_precompile)
            .with(TO_EOA, 0, &to_eoa)
            .with(ECHO, 0, &echo)
            .with(REVERTS, 0, &reverts)
            .with(FAILS, 0, &[0xfe])
            .with(INNER, 1_000, &inner_code())
    }

    /// Everything a transaction's frames leave that anyone reads.
    #[derive(Debug, PartialEq)]
    struct Outcome {
        result: Result<(GasMeter, Halt), TxError>,
        output: Vec<u8>,
        logs: Vec<u8>,
        accounts: Vec<(Address, Option<Option<Account>>)>,
        storage: Vec<(SlotKey, U256)>,
        /// The slot entries the overlay holds, read or not, which a failed access must not add.
        slot_entries: usize,
        access_list: Result<(usize, Vec<u8>), Fatal>,
    }

    /// CONTRACT run under `F` as a transaction's top frame on `data`, with the calls whose
    /// child runs no code made in place or in frames of their own: what it left, and how many
    /// stacks its frames took (one per depth reached).
    fn transact<F: Fork, const IN_PLACE: bool>(
        world: &World,
        data: &[u8],
        gas: u64,
        precompiles_warm: bool,
    ) -> (Outcome, usize) {
        let mut pool = Pool::default();
        let outcome = transact_with::<F, IN_PLACE>(&mut pool, world, data, gas, precompiles_warm);
        (outcome, pool.calls.frames.len())
    }

    /// [`transact`] on the buffers of `pool`, which it leaves as the transaction did.
    fn transact_with<F: Fork, const IN_PLACE: bool>(
        pool: &mut Pool,
        world: &World,
        data: &[u8],
        gas: u64,
        precompiles_warm: bool,
    ) -> Outcome {
        let mut state = State::new(Source(world), 64, 64);
        state.begin_transaction();
        let block = BlockEnv {
            chain_id: U256::ONE,
            coinbase: Address::ZERO,
            number: 1,
            timestamp: 1,
            prev_randao: B256::ZERO,
            gas_limit: 30_000_000,
            base_fee_per_gas: U256::ONE,
            excess_blob_gas: 0,
            blob_base_fee: Some(U256::ONE),
            slot_number: 0,
            block_hashes: &[],
        };
        let tx = TxEnv {
            origin: SENDER,
            gas_price: U256::ONE,
            blob_hashes: CheckedList::EMPTY,
            precompiles_warm,
        };
        let mut logs = Logs::new();
        let top = TopFrame {
            caller: SENDER,
            target: CONTRACT,
            value: U256::ZERO,
            meter: GasMeter::new(gas, 1_000_000),
            kind: TopKind::Call {
                data,
                code_address: CONTRACT,
                code_hash: world.accounts[&CONTRACT].code_hash,
                disable_precompiles: false,
            },
        };
        let result = run_frames::<F, _, _, IN_PLACE>(
            &mut state,
            &block,
            &tx,
            &mut logs,
            pool,
            &HostCrypto,
            top,
        );
        let mut encoded = Vec::new();
        logs.encode(&mut encoded);
        let accounts = state.accounts().collect();
        let storage = state.storage_writes().collect();
        let slot_entries = state.slot_entries();
        let access_list = state.commit_transaction(&HostCrypto).and_then(|()| {
            let mut out = Vec::new();
            let items = state.block_access_list(&mut out)?;
            Ok((items, out))
        });
        Outcome {
            result,
            output: pool.last_output().to_vec(),
            logs: encoded,
            accounts,
            storage,
            slot_entries,
            access_list,
        }
    }

    /// [`transact`] both ways, which must leave the same: the outcome, and the stacks taken in
    /// place and in frames.
    fn both<F: Fork>(
        world: &World,
        data: &[u8],
        gas: u64,
        precompiles_warm: bool,
    ) -> (Outcome, usize, usize) {
        let (in_place, in_place_stacks) = transact::<F, true>(world, data, gas, precompiles_warm);
        let (framed, framed_stacks) = transact::<F, false>(world, data, gas, precompiles_warm);
        assert_eq!(in_place, framed);
        (in_place, in_place_stacks, framed_stacks)
    }

    fn halt_of(end: &[u8]) -> Halt {
        match end.last() {
            Some(0xfd) => Halt::Revert,
            Some(0xf3) => Halt::Return,
            _ => Halt::Stop,
        }
    }

    const CALLS: [(u8, u64); 5] = [
        (CALL, 0),
        (CALL, 1),
        (CALLCODE, 1),
        (DELEGATECALL, 0),
        (STATICCALL, 0),
    ];

    fn precompile_calls_match_frames<F: Fork>() {
        for (op, value) in CALLS {
            // 50 gas leaves most precompiles short; IDENTITY on 32 bytes costs 18.
            for gas in [50, 1_000_000] {
                for end in [STOP, REVERT, RETURN] {
                    let world = world(&precompile_calls(op, value, gas, end));
                    for precompiles_warm in [true, false] {
                        let (outcome, in_place, framed) =
                            both::<F>(&world, &[], 50_000_000, precompiles_warm);
                        let case = (op, value, gas, end, precompiles_warm);
                        assert_eq!(outcome.result.map(|(_, halt)| halt), Ok(halt_of(end)));
                        // No precompile call took a frame in place, every one did otherwise.
                        assert_eq!((in_place, framed), (1, 2), "{case:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn precompile_calls_in_place_leave_what_their_frames_left_amsterdam() {
        precompile_calls_match_frames::<Amsterdam>();
    }

    #[test]
    fn precompile_calls_in_place_leave_what_their_frames_left_bpo2() {
        precompile_calls_match_frames::<Bpo2>();
    }

    fn account_calls_match_frames<F: Fork>() {
        for (op, value) in CALLS {
            for end in [STOP, REVERT, RETURN] {
                let world = world(&account_calls(op, value, end));
                for precompiles_warm in [true, false] {
                    let (outcome, in_place, framed) =
                        both::<F>(&world, &[], 50_000_000, precompiles_warm);
                    assert_eq!(outcome.result.map(|(_, halt)| halt), Ok(halt_of(end)));
                    // Code runs in a frame both ways; INNER's own calls are one deeper.
                    assert_eq!((in_place, framed), (2, 3), "{op:#x} {value}");
                }
            }
        }
    }

    #[test]
    fn calls_without_code_in_place_leave_what_their_frames_left_amsterdam() {
        account_calls_match_frames::<Amsterdam>();
    }

    #[test]
    fn calls_without_code_in_place_leave_what_their_frames_left_bpo2() {
        account_calls_match_frames::<Bpo2>();
    }

    /// CALLDATACOPY, CODECOPY and RETURNDATACOPY on a transaction's shared memory take each
    /// growth path of the threaded handlers: the first expansion allocates (a full handler),
    /// the next goes past that to the frame pool (full again), a later one lies within the pool
    /// (in line), and the last is inside the memory and reads past the calldata's end.
    #[test]
    fn copies_write_their_bytes_on_every_growth_path() {
        let data: Vec<u8> = (0..40u8).map(|byte| byte.wrapping_mul(7) | 1).collect();
        // (opcode, destination, source, size)
        let first = [(0x37u8, 0u64, 0u64, 40u64), (0x39, 100, 0, 10)];
        let last = [(0x3e, 1_000, 2, 6), (0x37, 5, 38, 4)];
        let mut code = Vec::new();
        let copy = |code: &mut Vec<u8>, (op, dest, source, size): (u8, u64, u64, u64)| {
            push(code, size);
            push(code, source);
            push(code, dest);
            code.push(op);
        };
        for step in first {
            copy(&mut code, step);
        }
        // ECHO returns the memory's first 8 bytes as the return data.
        call(&mut code, CALL, &ECHO, 100_000, 0, (0, 8), (0, 0));
        code.push(0x50);
        for step in last {
            copy(&mut code, step);
        }
        // MSIZE PUSH0 RETURN
        code.extend([0x59, 0x5f, 0xf3]);
        let world = world(&code);
        let (outcome, _, _) = both::<Amsterdam>(&world, &data, 1_000_000, true);
        assert_eq!(outcome.result.map(|(_, halt)| halt), Ok(Halt::Return));
        let mut expected = vec![0u8; 1_024];
        expected[..40].copy_from_slice(&data);
        expected[100..110].copy_from_slice(&code[..10]);
        let return_data = data[..8].to_vec();
        expected[1_000..1_006].copy_from_slice(&return_data[2..8]);
        expected[5..9].copy_from_slice(&[data[38], data[39], 0, 0]);
        assert_eq!(outcome.output, expected);
    }

    /// MSTORE8 on a transaction's shared memory takes each growth path of the threaded
    /// handlers: the first expansion allocates (a full handler), the next goes past that one
    /// word to the frame pool (full again), the third lies within the pool (in line), and the
    /// last within the memory. RETURN of the whole memory shows every byte where it went.
    #[test]
    fn mstore8_writes_its_byte_on_every_growth_path() {
        let mut code = Vec::new();
        for (value, offset) in [(0xab, 0), (0xcd, 100), (0xef, 1_000), (0x12, 5)] {
            code.extend([0x60, value, 0x61]);
            code.extend(u16::to_be_bytes(offset));
            code.push(0x53);
        }
        // MSIZE PUSH0 RETURN
        code.extend([0x59, 0x5f, 0xf3]);
        let world = World::default().with(CONTRACT, 0, &code);
        let (outcome, _, _) = both::<Amsterdam>(&world, &[], 1_000_000, true);
        assert_eq!(outcome.result.map(|(_, halt)| halt), Ok(Halt::Return));
        let mut expected = vec![0u8; 1_024];
        for (value, offset) in [(0xab, 0), (0xcd, 100), (0xef, 1_000), (0x12, 5)] {
            expected[offset] = value;
        }
        assert_eq!(outcome.output, expected);
    }

    /// CALLDATASIZE in a called frame is the length of the input range its caller gave, the
    /// range read or not: empty at an offset no memory reaches, and whole however long, since
    /// the CALL grew the caller's memory over it first.
    #[test]
    fn calldatasize_is_the_length_of_the_callers_input_range() {
        const SIZES: Address = Address([0x51; 20]);
        // CALLDATASIZE PUSH0 MSTORE PUSH1 32 PUSH0 RETURN
        let sizes = [0x36, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3];
        let inputs = [
            (GARBAGE, 0),
            (u64::MAX, 0),
            (GARBAGE, 1),
            (GARBAGE, 33),
            (ZEROS, 64),
        ];
        let mut code = Vec::new();
        fill_garbage(&mut code);
        for (index, input) in inputs.into_iter().enumerate() {
            call(&mut code, CALL, &SIZES, 100_000, 0, input, (OUTPUT, 32));
            record(&mut code, 3 * index as u64, OUTPUT);
        }
        code.push(0x00);
        let world = World::default()
            .with(CONTRACT, 0, &code)
            .with(SIZES, 0, &sizes);
        let (outcome, _, _) = both::<Amsterdam>(&world, &[], 10_000_000, true);
        assert_eq!(outcome.result.map(|(_, halt)| halt), Ok(Halt::Stop));
        for (index, (_, len)) in inputs.into_iter().enumerate() {
            let size = slot_value(&outcome, &CONTRACT, 3 * index as u64 + 1);
            assert_eq!(size, U256::from_u64(len), "input {index}");
        }
    }

    fn slot_value(outcome: &Outcome, address: &Address, slot: u64) -> U256 {
        let key = B256(U256::from_u64(slot).to_be_bytes());
        outcome
            .storage
            .iter()
            .find(|(written, _)| written.address == *address && written.key == key)
            .map_or(U256::ZERO, |(_, value)| *value)
    }

    fn balance(outcome: &Outcome, address: &Address) -> Option<U256> {
        outcome
            .accounts
            .iter()
            .find(|(read, _)| read == address)
            .and_then(|(_, account)| account.flatten())
            .map(|account| account.balance)
    }

    /// The low byte of a recorded status word: the call's result.
    fn status(word: U256) -> u64 {
        word.0[0] & 0xff
    }

    /// The return data's size in a recorded status word.
    fn returned(word: U256) -> u64 {
        (word.0[0] >> 8) & 0xff_ffff
    }

    #[test]
    fn value_into_a_precompile_moves_and_logs_and_a_failure_takes_it_back() {
        // CALL(gas, IDENTITY, 1 wei, 32 bytes) at 1,000,000 gas succeeds; at 0 gas the stipend's
        // 2,300 pays for it too. 25,600 bytes cost 15 + 3 * 800 = 2,415, past the stipend: the
        // call fails, its wei and its log go back, its gas is gone and no data returns.
        for (gas, len, succeeds) in [(1_000_000, 32, true), (0, 32, true), (0, 25_600, false)] {
            let mut code = Vec::new();
            call(
                &mut code,
                CALL,
                &IDENTITY,
                gas,
                1,
                (ZEROS, len),
                (OUTPUT, 64),
            );
            record(&mut code, 0, OUTPUT);
            let world = world(&code);
            for amsterdam in [true, false] {
                let (outcome, in_place, _) = if amsterdam {
                    both::<Amsterdam>(&world, &[], 10_000_000, true)
                } else {
                    both::<Bpo2>(&world, &[], 10_000_000, true)
                };
                assert_eq!(in_place, 1);
                let word = slot_value(&outcome, &CONTRACT, 0);
                assert_eq!(status(word), u64::from(succeeds), "{gas} {len}");
                assert_eq!(returned(word), if succeeds { len } else { 0 });
                let moved = u64::from(succeeds);
                assert_eq!(
                    balance(&outcome, &IDENTITY),
                    succeeds.then_some(U256::from_u64(moved)),
                    "{gas} {len}"
                );
                assert_eq!(
                    balance(&outcome, &CONTRACT),
                    Some(U256::from_u64(1_000 - moved))
                );
                // EIP-7708's transfer log is Amsterdam's alone, and only for a call that stood.
                let logged = amsterdam && succeeds;
                let mut no_logs = Vec::new();
                Logs::new().encode(&mut no_logs);
                assert_eq!(outcome.logs != no_logs, logged, "{gas} {len} {amsterdam}");
            }
        }
    }

    #[test]
    fn a_failed_precompile_consumes_all_it_was_given() {
        // STATICCALL(10,000, BN254 add, 128 bytes): other bytes are no curve point, so the call
        // fails and its 10,000 are gone; zeros add up and cost 150. The gas left right after the
        // call goes to slot 1, the status to slot 0.
        let after = |input: u64| {
            let mut code = Vec::new();
            fill_garbage(&mut code);
            let bn254_add = precompile_address(6);
            call(
                &mut code,
                STATICCALL,
                &bn254_add,
                10_000,
                0,
                (input, 128),
                (OUTPUT, 64),
            );
            // GAS PUSH1 1 SSTORE PUSH0 SSTORE
            code.extend([0x5a, 0x60, 1, 0x55, 0x5f, 0x55]);
            let (outcome, in_place, _) = both::<Amsterdam>(&world(&code), &[], 1_000_000, true);
            assert_eq!(in_place, 1);
            let gas = slot_value(&outcome, &CONTRACT, 1).to_u64().unwrap();
            (slot_value(&outcome, &CONTRACT, 0), gas)
        };
        // Both offsets take a PUSH2.
        let (failed, failed_gas) = after(GARBAGE);
        let (succeeded, succeeded_gas) = after(ZEROS + 512);
        assert_eq!((failed, succeeded), (U256::ZERO, U256::ONE));
        assert_eq!(succeeded_gas - failed_gas, 10_000 - 150);
    }

    #[test]
    fn a_precompile_call_at_the_depth_limit_runs_nothing() {
        // Each frame calls itself one deeper with its depth plus one as calldata. From depth
        // 1,022 on, it first calls IDENTITY and stores the result plus 2 at slot `depth`. The
        // frame at depth 1,024 is the deepest: its call into IDENTITY would run at 1,025, so
        // `generic_call` pushes 0 and gives the gas back, and its self-call too.
        // PUSH0 CALLDATALOAD DUP1 PUSH2 1021 LT ISZERO PUSH2 skip JUMPI
        let mut code = vec![
            0x5f, 0x35, 0x80, 0x61, 0x03, 0xfd, 0x10, 0x15, 0x61, 0, 0, 0x57,
        ];
        call(
            &mut code,
            CALL,
            &IDENTITY,
            1_000,
            0,
            (ZEROS, 32),
            (OUTPUT, 32),
        );
        // PUSH1 2 ADD DUP2 SSTORE
        code.extend([0x60, 2, 0x01, 0x81, 0x55]);
        let skip = code.len() as u16;
        code[9..11].copy_from_slice(&skip.to_be_bytes());
        // JUMPDEST PUSH1 1 ADD PUSH0 MSTORE, CALL(GAS, ADDRESS, 0, 0, 32, 0, 0) POP STOP
        code.extend([0x5b, 0x60, 1, 0x01, 0x5f, 0x52]);
        code.extend([
            0x5f, 0x5f, 0x60, 32, 0x5f, 0x5f, 0x30, 0x5a, 0xf1, 0x50, 0x00,
        ]);
        let world = World::default().with(CONTRACT, 0, &code);
        let (outcome, in_place, framed) = both::<Amsterdam>(&world, &[0; 32], 1 << 40, true);
        assert_eq!(outcome.result.map(|(_, halt)| halt), Ok(Halt::Stop));
        // Frames at depths 0 to 1,024 both ways: IDENTITY's frame at 1,023 calls is at 1,024.
        assert_eq!((in_place, framed), (1_025, 1_025));
        for (depth, stored) in [(1_021, 0), (1_022, 3), (1_023, 3), (1_024, 2)] {
            assert_eq!(
                slot_value(&outcome, &CONTRACT, depth),
                U256::from_u64(stored),
                "{depth}"
            );
        }
    }

    /// A 64 KiB code that runs `run`, then STOP, and is told apart by `index` after it.
    fn distinct_code(run: &[u8], index: u32) -> Vec<u8> {
        let mut code = run.to_vec();
        code.push(0x00);
        code.extend_from_slice(&index.to_be_bytes());
        code.resize(64 << 10, 0x5b);
        code
    }

    fn numbered(prefix: u8, index: u32) -> Address {
        let mut address = [prefix; 20];
        address[16..].copy_from_slice(&index.to_be_bytes());
        Address(address)
    }

    /// The memory one 512 KiB chunk of prepared codes takes.
    const ONE_CHUNK: usize = 512 << 10;

    #[test]
    fn scratch_lives_with_its_frame_through_calls_past_the_cache_budget() {
        // 449 cold calls to distinct 64 KiB codes take the cache to its budget (seven codes a
        // chunk), then eight more, each prepared in the scratch, store 1 at their slot of their
        // own address: more than the seven one chunk holds.
        const FILL: u32 = 449;
        const PAST: u32 = 8;
        let mut world = World::default();
        let mut contract = Vec::new();
        for index in 0..FILL {
            let to = numbered(0xf1, index);
            world = world.with(to, 0, &distinct_code(&[], index));
            call(&mut contract, CALL, &to, 50_000, 0, (0, 0), (0, 0));
            contract.push(0x50);
        }
        let mut past = Vec::new();
        for index in 0..PAST {
            let to = numbered(0xf2, index);
            // PUSH1 1 PUSH1 index SSTORE
            let code = distinct_code(&[0x60, 1, 0x60, index as u8, 0x55], index);
            past.push((to, HostCrypto.keccak256(&code)));
            world = world.with(to, 0, &code);
            call(&mut contract, CALL, &to, 50_000, 0, (0, 0), (0, 0));
            contract.push(0x50);
        }
        contract.push(0x00);
        let world = world.with(CONTRACT, 0, &contract);
        let mut pool = Pool::default();
        let outcome = transact_with::<Amsterdam, true>(&mut pool, &world, &[], 10_000_000, true);
        assert_eq!(outcome.result.map(|(_, halt)| halt), Ok(Halt::Stop));
        assert_eq!(pool.calls.codes.bytes(), CODE_CACHE_BUDGET);
        for (index, (address, hash)) in past.iter().enumerate() {
            assert_eq!(
                pool.calls.codes.find(hash),
                None,
                "code {index} is not cached"
            );
            assert_eq!(slot_value(&outcome, address, index as u64), U256::ONE);
        }
        assert_eq!(pool.calls.scratch.allocated_bytes(), ONE_CHUNK);
    }

    #[test]
    fn scratch_lives_with_its_frame_through_creates_one_after_another() {
        // Five CREATEs of a 128 KiB initcode (zeros, which deploy the empty code), each
        // address stored at its slot: more than the three one chunk holds.
        const CREATES: u8 = 5;
        // PUSH3 131040 MLOAD POP: the initcode's memory.
        let mut contract = vec![0x62, 0x01, 0xff, 0xe0, 0x51, 0x50];
        for index in 0..CREATES {
            // PUSH3 131072 PUSH0 PUSH0 CREATE PUSH1 index SSTORE
            contract.extend([0x62, 0x02, 0x00, 0x00, 0x5f, 0x5f, 0xf0, 0x60, index, 0x55]);
        }
        contract.push(0x00);
        let world = World::default().with(CONTRACT, 0, &contract);
        let mut pool = Pool::default();
        let outcome = transact_with::<Amsterdam, true>(&mut pool, &world, &[], 10_000_000, true);
        assert_eq!(outcome.result.map(|(_, halt)| halt), Ok(Halt::Stop));
        for index in 0..u64::from(CREATES) {
            assert_ne!(
                slot_value(&outcome, &CONTRACT, index),
                U256::ZERO,
                "{index}"
            );
        }
        assert_eq!(pool.calls.scratch.allocated_bytes(), ONE_CHUNK);
    }

    /// Each frame stores its depth plus one at its memory's first word, expands its memory to
    /// 8,192 words and calls itself one deeper with that word, then returns 1 plus what its
    /// child returned when the word is still its own, and 2^128 more when it is not.
    fn memory_chain() -> Vec<u8> {
        let mut code = vec![
            0x5f, 0x35, 0x60, 1, 0x01, // CALLDATALOAD 0, +1
            0x80, 0x5f, 0x52, // MSTORE it at 0
            0x62, 0x03, 0xff, 0xe0, 0x51, 0x50, // MLOAD (8,191 * 32): 8,192 words
            // CALL(GAS, ADDRESS, 0, 0, 32, 32, 32) POP
            0x60, 32, 0x60, 32, 0x60, 32, 0x5f, 0x5f, 0x30, 0x5a, 0xf1, 0x50, 0x5f, 0x51, 0x81,
            0x14, // MLOAD 0, EQ to the depth plus one
            0x80, 0x15, 0x70, // DUP1 ISZERO PUSH17 2^128
        ];
        code.push(1);
        code.extend([0; 16]);
        code.extend([
            0x02, 0x01, // MUL ADD
            0x60, 32, 0x51, 0x01, // plus the child's word
            0x60, 32, 0x52, 0x60, 32, 0x60, 32, 0xf3, // RETURN it
        ]);
        code
    }

    #[test]
    fn frame_pool_a_transaction_past_it_falls_back_and_keeps_every_frames_memory() {
        // A test-only cap: 40,000,000 gas, where 2^24 tops out under the pool.
        const GAS: u64 = 40_000_000;
        let world = World::default().with(CONTRACT, 0, &memory_chain());
        let fallbacks = crate::memory::frame_pool_fallbacks();
        let mut pool = Pool::default();
        let outcome = transact_with::<Amsterdam, true>(&mut pool, &world, &[], GAS, true);
        assert!(crate::memory::frame_pool_fallbacks() > fallbacks);
        assert!(
            matches!(outcome.result, Ok((_, Halt::Return))),
            "{outcome:?}"
        );
        let output: [u8; 32] = outcome.output.as_slice().try_into().unwrap();
        let frames = U256::from_be_bytes(&output);
        let frames = frames.to_u64().expect("every frame kept its word") as usize;
        assert!(
            frames * 8_192 > crate::memory::FRAME_POOL_WORDS,
            "{frames} frames"
        );
        // The same transaction over a buffer that holds it from the start, never past it.
        let mut large = Pool::default();
        large.calls.memory.reset(1 << 40);
        let without = transact_with::<Amsterdam, true>(&mut large, &world, &[], GAS, true);
        assert_eq!(outcome, without);
    }

    /// A child whose cold access fails its charge leaves the transaction as a child that halts at
    /// once with the same gas leaves it: no entry for the fresh address or slot it named shows
    /// in the accounts, the writes or the block access list. SLOAD and SSTORE (whose stipend
    /// sentry fails) on a fresh slot; BALANCE, EXTCODESIZE, EXTCODECOPY and EXTCODEHASH of a
    /// fresh address; the four calls and SELFDESTRUCT to it, which under BPO2's rules read it
    /// before their charge.
    #[test]
    fn an_access_whose_charge_fails_leaves_no_entry() {
        const CHILD: Address = Address([0xcd; 20]);
        const FRESH: Address = Address([0xf5; 20]);
        fn with_fresh(before: &[u8], after: &[u8]) -> Vec<u8> {
            let mut code = before.to_vec();
            code.push(0x73);
            code.extend_from_slice(&FRESH.0);
            code.extend_from_slice(after);
            code
        }
        /// What the pushes before the last opcode cost: CHILD reaches it with no gas left.
        fn pushes(code: &[u8]) -> u8 {
            let (mut at, mut gas) = (0, 0);
            while at + 1 < code.len() {
                match code[at] {
                    0x5f => gas += 2,
                    op @ 0x60..=0x7f => {
                        gas += 3;
                        at += usize::from(op - 0x5f);
                    }
                    op => panic!("{op:#04x} is no push"),
                }
                at += 1;
            }
            gas
        }
        /// CONTRACT calls CHILD with `gas`, then stops.
        fn caller(gas: u8) -> Vec<u8> {
            let mut code = alloc::vec![0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73];
            code.extend_from_slice(&CHILD.0);
            code.extend_from_slice(&[0x60, gas, CALL, 0x00]);
            code
        }
        fn check<F: Fork>(child: &[u8]) {
            // CHILD's own account differs by its code, so it is left out of the comparison.
            let outcome = |code: &[u8]| {
                let world = World::default()
                    .with(CONTRACT, 0, &caller(pushes(child)))
                    .with(CHILD, 0, code);
                let mut outcome = transact::<F, true>(&world, &[], 1_000_000, true).0;
                outcome.accounts.retain(|(address, _)| *address != CHILD);
                outcome
            };
            let left = outcome(child);
            assert_eq!(left, outcome(&[0xfe]), "{child:02x?}");
            assert!(left.accounts.iter().all(|(address, _)| *address != FRESH));
        }
        let children = [
            with_fresh(&[0x5f, 0x5f, 0x5f, 0x5f, 0x5f], &[0x5f, CALL]),
            with_fresh(&[0x5f, 0x5f, 0x5f, 0x5f, 0x5f], &[0x5f, CALLCODE]),
            with_fresh(&[0x5f, 0x5f, 0x5f, 0x5f], &[0x5f, DELEGATECALL]),
            with_fresh(&[0x5f, 0x5f, 0x5f, 0x5f], &[0x5f, STATICCALL]),
            with_fresh(&[], &[0xff]),
            with_fresh(&[], &[0x31]),
            with_fresh(&[], &[0x3b]),
            with_fresh(&[0x5f, 0x5f, 0x5f], &[0x3c]),
            with_fresh(&[], &[0x3f]),
            alloc::vec![0x60, 0x77, 0x54],
            alloc::vec![0x60, 0x01, 0x60, 0x77, 0x55],
        ];
        for child in &children {
            check::<Amsterdam>(child);
            check::<Bpo2>(child);
        }
    }

    /// The gas `code`'s pushes take before its last opcode.
    fn push_gas(code: &[u8]) -> u16 {
        let (mut at, mut gas) = (0, 0);
        while at + 1 < code.len() {
            match code[at] {
                0x5f => gas += 2,
                op @ 0x60..=0x7f => {
                    gas += 3;
                    at += usize::from(op - 0x5f);
                }
                op => panic!("{op:#04x} is no push"),
            }
            at += 1;
        }
        gas
    }

    /// CONTRACT runs `before`, then calls `child_address` with `gas`, then stops.
    fn calling(before: &[u8], child_address: &Address, gas: u16) -> Vec<u8> {
        let mut code = before.to_vec();
        code.extend([0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73]);
        code.extend_from_slice(&child_address.0);
        code.push(0x61);
        code.extend_from_slice(&gas.to_be_bytes());
        code.extend([CALL, 0x00]);
        code
    }

    /// What CONTRACT, running `before` and then calling CHILD, whose code is `code`, with `gas`,
    /// leaves under BPO2, CHILD's own account aside (it differs by its code).
    fn bpo2_outcome(world: &World, before: &[u8], code: &[u8], gas: u16) -> Outcome {
        const CHILD: Address = Address([0xcd; 20]);
        let caller = calling(before, &CHILD, gas);
        let world = World {
            accounts: world.accounts.clone(),
            codes: world.codes.clone(),
        }
        .with(CONTRACT, 0, &caller)
        .with(CHILD, 0, code);
        let mut outcome = transact::<Bpo2, true>(&world, &[], 1_000_000, true).0;
        outcome.accounts.retain(|(address, _)| *address != CHILD);
        outcome
    }

    #[test]
    fn a_bpo2_access_one_gas_short_of_its_cold_cost_leaves_no_entry() {
        // Under BPO2's prices, a frame one gas short of a cold access (2,599 for an account,
        // 2,099 for a slot) halts like an INVALID and leaves no entry, as one with none does.
        const FRESH: Address = Address([0xf5; 20]);
        let with_fresh = |before: &[u8], after: &[u8]| {
            let mut code = before.to_vec();
            code.push(0x73);
            code.extend_from_slice(&FRESH.0);
            code.extend_from_slice(after);
            code
        };
        let account = Bpo2::GAS_COLD_ACCOUNT_ACCESS as u16 - 1;
        let slot = Bpo2::GAS_COLD_STORAGE_ACCESS as u16 - 1;
        let children = [
            (
                with_fresh(&[0x5f, 0x5f, 0x5f, 0x5f, 0x5f], &[0x5f, CALL]),
                account,
            ),
            (
                with_fresh(&[0x5f, 0x5f, 0x5f, 0x5f, 0x5f], &[0x5f, CALLCODE]),
                account,
            ),
            (
                with_fresh(&[0x5f, 0x5f, 0x5f, 0x5f], &[0x5f, DELEGATECALL]),
                account,
            ),
            (
                with_fresh(&[0x5f, 0x5f, 0x5f, 0x5f], &[0x5f, STATICCALL]),
                account,
            ),
            (with_fresh(&[], &[0xff]), account),
            (with_fresh(&[], &[0x31]), account),
            (with_fresh(&[], &[0x3b]), account),
            (with_fresh(&[0x5f, 0x5f, 0x5f], &[0x3c]), account),
            (with_fresh(&[], &[0x3f]), account),
            (alloc::vec![0x60, 0x77, 0x54], slot),
        ];
        let world = World::default();
        for (child, left) in &children {
            let gas = push_gas(child) + left;
            let outcome = bpo2_outcome(&world, &[], child, gas);
            assert_eq!(
                outcome,
                bpo2_outcome(&world, &[], &[0xfe], gas),
                "{child:02x?}"
            );
            assert!(
                outcome
                    .accounts
                    .iter()
                    .all(|(address, _)| *address != FRESH)
            );
        }
    }

    #[test]
    fn a_bpo2_call_short_of_its_delegates_cold_access_leaves_no_delegate_entry() {
        // TARGET delegates to FRESH and is warm (CONTRACT reads its balance first). CHILD
        // calls it holding the warm access's 100 and one gas short of a cold delegate's 2,600:
        // the delegate's access is priced on what the target's leaves, so FRESH is read
        // without a trace and the call halts like an INVALID.
        const TARGET: Address = Address([0x7a; 20]);
        const FRESH: Address = Address([0xf5; 20]);
        let mut designator = DELEGATION_MARKER.to_vec();
        designator.extend_from_slice(&FRESH.0);
        let world = World::default().with(TARGET, 0, &designator);
        let mut warm_target = alloc::vec![0x73];
        warm_target.extend_from_slice(&TARGET.0);
        warm_target.extend([0x31, 0x50]);
        let mut child = alloc::vec![0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73];
        child.extend_from_slice(&TARGET.0);
        child.extend([0x5f, CALL]);
        let left = Bpo2::GAS_WARM_ACCESS as u16 + Bpo2::GAS_COLD_ACCOUNT_ACCESS as u16 - 1;
        let gas = push_gas(&child) + left;
        let outcome = bpo2_outcome(&world, &warm_target, &child, gas);
        assert_eq!(outcome, bpo2_outcome(&world, &warm_target, &[0xfe], gas));
        assert!(
            outcome
                .accounts
                .iter()
                .all(|(address, _)| *address != FRESH)
        );
        assert!(
            outcome
                .accounts
                .iter()
                .any(|(address, _)| *address == TARGET)
        );
    }

    #[test]
    fn the_frame_stack_keeps_a_slot_a_depth_reserved_once_for_the_block() {
        // A transaction without calls takes the top frame's slot alone.
        let world = World::default().with(CONTRACT, 0, STOP).with(ECHO, 0, STOP);
        let mut pool = Pool::default();
        let outcome = transact_with::<Amsterdam, true>(&mut pool, &world, &[], 100_000, true);
        assert!(matches!(outcome.result, Ok((_, Halt::Stop))), "{outcome:?}");
        assert_eq!(
            (pool.calls.frames.len(), pool.calls.frames.capacity()),
            (1, 1)
        );
        // The first child, ECHO's frame (its code is STOP), reserves every depth.
        let mut code = Vec::new();
        call(&mut code, CALL, &ECHO, 50_000, 0, (0, 0), (0, 0));
        code.extend([0x50, 0x00]);
        let world = world.with(CONTRACT, 0, &code);
        let outcome = transact_with::<Amsterdam, true>(&mut pool, &world, &[], 100_000, true);
        assert!(matches!(outcome.result, Ok((_, Halt::Stop))), "{outcome:?}");
        let frames = &pool.calls.frames;
        assert_eq!(
            (frames.len(), frames.capacity()),
            (2, STACK_DEPTH_LIMIT + 1)
        );
        let slots = frames.as_ptr();
        // Each frame calls itself with all its gas: CALL(GAS, ADDRESS, 0, 0, 0, 0, 0) POP STOP.
        // The frame at depth 1,024 is the deepest; its call fails the depth check.
        let code = [0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x30, 0x5a, 0xf1, 0x50, 0x00];
        let world = World::default().with(CONTRACT, 0, &code);
        let outcome = transact_with::<Amsterdam, true>(&mut pool, &world, &[], 1 << 40, true);
        assert!(matches!(outcome.result, Ok((_, Halt::Stop))), "{outcome:?}");
        let frames = &pool.calls.frames;
        assert_eq!(
            (frames.len(), frames.capacity(), frames.as_ptr()),
            (STACK_DEPTH_LIMIT + 1, STACK_DEPTH_LIMIT + 1, slots)
        );
        // The module documentation's bound on the slots.
        assert!(frames.capacity() * core::mem::size_of::<Slot>() < 1 << 20);
        let stacks: Vec<_> = frames
            .iter()
            .map(|slot| slot.frame.stack().as_ptr())
            .collect();
        // The next transaction takes the same slots and the same stacks.
        let again = transact_with::<Amsterdam, true>(&mut pool, &world, &[], 1 << 40, true);
        assert_eq!(again, outcome);
        let frames = &pool.calls.frames;
        assert_eq!(
            (frames.len(), frames.capacity(), frames.as_ptr()),
            (STACK_DEPTH_LIMIT + 1, STACK_DEPTH_LIMIT + 1, slots)
        );
        let again: Vec<_> = frames
            .iter()
            .map(|slot| slot.frame.stack().as_ptr())
            .collect();
        assert_eq!(again, stacks);
    }

    /// Where [`checks_its_own_code`] puts its last JUMPDEST: the last six bytes of 64 KiB.
    const OWN_TAIL: u64 = (64 << 10) - 6;

    /// A 64 KiB code that runs `run`, then reads its own code back: it stores the last word of
    /// its code at slot 0, and jumps to the JUMPDEST at `OWN_TAIL`, which stores 1 at slot 1.
    /// Read from any other code's words, the copy differs and the jump halts.
    fn checks_its_own_code(run: &[u8]) -> Vec<u8> {
        let mut code = run.to_vec();
        // CODECOPY(0, CODESIZE - 32, 32), PUSH0 MLOAD PUSH0 SSTORE, JUMP to the tail.
        code.extend([0x60, 32, 0x60, 32, 0x38, 0x03, 0x5f, 0x39]);
        code.extend([0x5f, 0x51, 0x5f, 0x55]);
        push(&mut code, OWN_TAIL);
        code.push(0x56);
        // Zeros, none a JUMPDEST, up to the tail: JUMPDEST PUSH1 1 PUSH1 1 SSTORE.
        code.resize(OWN_TAIL as usize, 0);
        code.extend([0x5b, 0x60, 1, 0x60, 1, 0x55]);
        code
    }

    /// The word [`checks_its_own_code`] stores at slot 0.
    fn last_word(code: &[u8]) -> U256 {
        let word: [u8; 32] = code[code.len() - 32..].try_into().unwrap();
        U256::from_be_bytes(&word)
    }

    #[test]
    fn a_frame_runs_its_own_code_after_children_that_prepare_and_drop_codes() {
        // CONTRACT, the first code in the cache, calls REVERTS_CACHED, which calls eight
        // distinct 64 KiB codes into the cache and reverts, dropping them. CONTRACT then fills
        // the cache to its budget over their words, and calls PARENT, whose code goes to the
        // scratch. PARENT calls REVERTS_SCRATCH, which calls three distinct codes, each into
        // the scratch, and reverts, then CREATEs from 128 KiB of zero initcode, prepared over
        // where REVERTS_SCRATCH's code was. CONTRACT and PARENT then read their own codes back.
        const FILL: u32 = 449;
        const REVERTS_CACHED: Address = Address([0x4c; 20]);
        const REVERTS_SCRATCH: Address = Address([0x45; 20]);
        const PARENT: Address = Address([0x9a; 20]);
        let mut world = World::default();
        let mut calls_then_reverts = |to: &Address, prefix: u8, first: u32, count: u32| {
            let mut code = Vec::new();
            for index in first..first + count {
                let callee = numbered(prefix, index);
                world = core::mem::take(&mut world).with(callee, 0, &distinct_code(&[], index));
                call(&mut code, CALL, &callee, 50_000, 0, (0, 0), (0, 0));
                code.push(0x50);
            }
            // REVERT(0, 0)
            code.extend([0x5f, 0x5f, 0xfd]);
            world = core::mem::take(&mut world).with(*to, 0, &distinct_code(&code, first));
        };
        calls_then_reverts(&REVERTS_CACHED, 0xc1, 1_000, 8);
        calls_then_reverts(&REVERTS_SCRATCH, 0xc2, 2_000, 3);
        let mut parent = Vec::new();
        call(
            &mut parent,
            CALL,
            &REVERTS_SCRATCH,
            1_000_000,
            0,
            (0, 0),
            (0, 0),
        );
        // POP, PUSH3 131040 MLOAD POP, PUSH3 131072 PUSH0 PUSH0 CREATE POP
        parent.extend([0x50, 0x62, 0x01, 0xff, 0xe0, 0x51, 0x50]);
        parent.extend([0x62, 0x02, 0x00, 0x00, 0x5f, 0x5f, 0xf0, 0x50]);
        let parent = checks_its_own_code(&parent);
        world = world.with(PARENT, 0, &parent);
        let mut contract = Vec::new();
        call(
            &mut contract,
            CALL,
            &REVERTS_CACHED,
            2_000_000,
            0,
            (0, 0),
            (0, 0),
        );
        contract.push(0x50);
        for index in 0..FILL {
            let to = numbered(0xf1, index);
            world = world.with(to, 0, &distinct_code(&[], index));
            call(&mut contract, CALL, &to, 50_000, 0, (0, 0), (0, 0));
            contract.push(0x50);
        }
        call(&mut contract, CALL, &PARENT, 3_000_000, 0, (0, 0), (0, 0));
        contract.push(0x50);
        let contract = checks_its_own_code(&contract);
        let world = world.with(CONTRACT, 0, &contract);
        let mut pool = Pool::default();
        let outcome = transact_with::<Amsterdam, true>(&mut pool, &world, &[], 30_000_000, true);
        assert!(matches!(outcome.result, Ok((_, Halt::Stop))), "{outcome:?}");
        assert_eq!(pool.calls.codes.bytes(), CODE_CACHE_BUDGET);
        let parent_hash = HostCrypto.keccak256(&parent);
        assert_eq!(pool.calls.codes.find(&parent_hash), None);
        for (address, code) in [(CONTRACT, &contract), (PARENT, &parent)] {
            assert_eq!(slot_value(&outcome, &address, 0), last_word(code));
            assert_eq!(slot_value(&outcome, &address, 1), U256::ONE);
        }
    }
}
