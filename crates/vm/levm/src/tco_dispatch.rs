//! Tail-call-threaded (`become` + `extern "rust-preserve-none"`) fast EVM dispatch loop.
//!
//! Activated only on nightly Rust (`--features nightly-tco`) when running non-traced,
//! non-validating, non-debug Shanghai+ transactions. Every handler has an identical
//! 7-register signature pinned in `extern "rust-preserve-none"` arguments:
//!
//! `(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)`
//!
//! Key zero-bloat optimizations over the baseline TCO loop:
//! - Compact 2 KiB (`[TcoHandler; 256]`) fork-specialized dispatch tables (32 L1d cache lines).
//! - Direct pre-incremented instruction pointer `ip: *const u8` (no `code_ptr + pc` indexing).
//! - Deferred signed `i64` gas counter (`gas_rem -= cost` with no branch on cheap pure
//!   stack/ALU/env ops; checkpointed before `GAS`, dynamic-gas ops, memory stores, expensive
//!   arithmetic, jumps, `STOP`, cancellation, and `op_cold_sync`). Because `run_dispatch_tco` is
//!   only entered when tracing, validation, and debug mode are all disabled, the internal
//!   `CallFrame.{pc, stack}` after an `OutOfGas` halt is not part of the `ExecutionReport`
//!   returned by `VM::execute` (and is unobservable in consensus); observable execution results,
//!   gas accounting, memory/storage state, and `Ok(Halt)` / `Err(Cancelled)` cancellation outcomes
//!   match canonical execution identically (`VM::current_call_frame` left after a non-consensus
//!   `Err(Cancelled)` abort may differ from `run_dispatch_fast` in dead stack slots or when
//!   `run_dispatch_fast` absorbs preceding ops into a fused basic block).
//! - Split-path inline `MLOAD`/`MSTORE`/`MSTORE8` using `Memory::cached_base` with `#[cold]`
//!   out-of-line grow handlers (keeping hot handlers call-free and prologue-free).
//! - 32-byte-aligned EVM stack backing (`AlignedStackValues` / `AlignedWord`) with register-only
//!   AVX `SWAP1..SWAP16`, aligned vector `DUP`/`AND`/`OR`/`XOR`/`NOT`/`EQ`, and aligned 32-byte
//!   vector stores (`store_u256`) on `SHL`/`SHR`/`SAR` and unfused `EQ` to avoid red-zone spills
//!   and store-to-load forwarding stalls.
//! - Unchanged `BYTECODE_PADDING` (33 bytes) and full coverage of Shanghai/Cancun/Osaka
//!   arithmetic, bitwise, memory, copy, and environment opcodes.

#![expect(
    unsafe_code,
    reason = "tail-call-threaded dispatch operates on raw VM/bytecode/stack pointers"
)]
#![expect(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::indexing_slicing,
    reason = "hot TCO dispatch paths guard bounds explicitly before pointer/index arithmetic"
)]

use crate::{
    account::{
        AccountStatus, SLOT_FLAG_DIRTY, SLOT_FLAG_HAS_ORIGINAL, SLOT_FLAG_READ_RECORDED,
        SLOT_FLAG_WARM, SlotEntry,
    },
    constants::{STACK_LIMIT, WORD_SIZE_IN_BYTES_USIZE},
    db::gen_db::{AccountSnapshot, ensure_storage_map},
    errors::{ContextResult, ExceptionalHalt, InternalError, OpcodeResult, VMError},
    gas_cost,
    memory::{CallData, Memory, ReturnData, calculate_memory_size},
    opcode_handlers::{
        arithmetic::{sign_extend, wrapping_mul, wrapping_pow},
        bitwise_comparison::{shift_left, shift_right},
    },
    utils::{size_offset_to_usize, u256_to_usize, word_to_address},
    vm::{SubstateJournalEntry, TcoSlotCache, VM},
};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountInfo, BYTECODE_PADDING, Fork, Log},
    utils::{u256_from_big_endian_const, u256_to_h256},
};
use ethrex_crypto::u256_div;
use std::{
    cell::OnceCell,
    ptr::{addr_of, addr_of_mut},
};

const WORD_BYTES: isize = 32;
const STACK_BYTES: isize = (STACK_LIMIT as isize) * WORD_BYTES;

const FORK_SHANGHAI: u8 = 0;
const FORK_CANCUN: u8 = 1;
const FORK_OSAKA: u8 = 2;

const CANCEL_NONE: u8 = 0;
const CANCEL_ATOMIC: u8 = 1;
const CANCEL_CALLBACK: u8 = 2;

const CANCEL_EXIT_CALLBACK: u8 = 0;
const CANCEL_EXIT_ATOMIC_SPILL: u8 = 1;
const CANCEL_EXIT_ATOMIC_PROGRESS: u8 = 2;

/// Return code from a TCO handler chain back to the outer `VM::run_dispatch_tco` driver loop.
#[repr(u8)]
enum TcoExit {
    /// Opcode is not handled in TCO (or hit a cold/error path); register state has been spilled
    /// to `vm.current_call_frame` with `pc` pre-incremented past the opcode to run via `opcode_table`.
    SlowOp = 0,
    /// `STOP` opcode executed cleanly; register state has been spilled to `vm.current_call_frame`.
    Stop = 1,
    /// Cooperative cancellation callback triggered on a taken jump; register state spilled.
    Cancelled = 2,
    /// Deferred gas debt became negative at a checkpoint; frame halted with `OutOfGas`.
    OutOfGas = 3,
    /// `REVERT` opcode executed cleanly; output and register state have been spilled.
    Revert = 4,
    /// Backing memory buffer could not be refreshed due to an active `RefCell` borrow conflict;
    /// the exact pre-jump checkpoint spilled by `check_cancelled_cold` is preserved intact.
    MemoryBorrowed = 5,
    /// An in-chain storage helper encountered a fatal `VMError` (e.g. `DatabaseError`) that has
    /// been stashed in `vm.tco_cache.pending_error` with exact register state spilled.
    PendingError = 6,
}

type TcoHandlerFn = extern "rust-preserve-none" fn(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit;

#[derive(Clone, Copy)]
#[repr(transparent)]
struct TcoHandler(TcoHandlerFn);

/// Guaranteed tail-call dispatch to the opcode at `$ip` (passing pre-incremented `$ip.add(1)`).
macro_rules! dispatch_next {
    ($vm:expr, $code_ptr:expr, $ip:expr, $gas_rem:expr, $sp_bytes:expr, $stack_end:expr, $table:expr) => {{
        let next_ip: *const u8 = $ip;
        let next_op = *next_ip;
        let next_handler = *$table.add(usize::from(next_op));
        become (next_handler.0)(
            $vm,
            $code_ptr,
            next_ip.add(1),
            $gas_rem,
            $sp_bytes,
            $stack_end,
            $table,
        )
    }};
}

/// Guaranteed tail-call bailout to `op_cold_sync` (checkpoints deferred gas debt, otherwise spills
/// register state and runs the canonical handler).
macro_rules! bail_cold {
    ($vm:expr, $code_ptr:expr, $ip:expr, $gas_rem:expr, $sp_bytes:expr, $stack_end:expr, $table:expr) => {{ become op_cold_sync($vm, $code_ptr, $ip, $gas_rem, $sp_bytes, $stack_end, $table) }};
}

/// Fast jumpdest bitmap check using `TcoSlotCache::{jumpdests_ptr, jumpdests_len}`, avoiding
/// `vm -> current_call_frame -> bytecode -> Arc<[u8]>` indirection on every `JUMP`/`JUMPI`.
///
/// Caller must be inside an `unsafe` block during an active TCO chain (after `enter_chain`).
macro_rules! is_valid_jumpdest_cached {
    ($vm:expr, $dest:expr) => {{
        let dest: usize = $dest;
        let byte_idx = dest >> 3;
        byte_idx < *addr_of!((*$vm).tco_cache.jumpdests_len)
            && ((*(*addr_of!((*$vm).tco_cache.jumpdests_ptr)).add(byte_idx) & (1u8 << (dest & 7)))
                != 0)
    }};
}

/// Shared lookahead fusion for `EQ` / `LT` / `GT` followed by `PUSH1/PUSH2 + JUMPI` (16 gas) or
/// `ISZERO + PUSH1/PUSH2 + JUMPI` (19 gas).
///
/// The comparison reduces stack depth by 1 (`d <= 1024 => d - 1 <= 1023`), so any following
/// `ISZERO` (neutral) and `PUSH1/PUSH2` (+1 => `d <= 1024`) can never overflow the stack.
/// Active on canonical (`CANCEL_NONE`) and atomic-cancel (`CANCEL_ATOMIC`) dispatch; disabled
/// only for arbitrary `CANCEL_CALLBACK` closures so every taken `JUMPI` polls at the exact
/// `JUMPI` opcode boundary.
macro_rules! cmp_jump_fusion {
    (
        $cancel_mode:expr,
        $vm:expr,
        $code_ptr:expr,
        $ip:expr,
        $gas_rem:expr,
        $sp_bytes:expr,
        $stack_end:expr,
        $table:expr,
        $next_op:expr,
        $cmp_true:expr
    ) => {{
        let cmp_true: bool = $cmp_true;
        if $next_op == 0x15 {
            let push_op = *$ip.add(1);
            if push_op == 0x61 && *$ip.add(4) == 0x57 {
                let imm = ((*$ip.add(2) as usize) << 8) | (*$ip.add(3) as usize);
                if cmp_true {
                    let fused_gas = $gas_rem - 19;
                    if fused_gas >= 0 {
                        dispatch_next!(
                            $vm,
                            $code_ptr,
                            $ip.add(5),
                            fused_gas,
                            $sp_bytes + 2 * WORD_BYTES,
                            $stack_end,
                            $table
                        )
                    }
                    bail_cold!($vm, $code_ptr, $ip, $gas_rem, $sp_bytes, $stack_end, $table)
                } else if is_valid_jumpdest_cached!($vm, imm) {
                    jump_valid_dest!(
                        $cancel_mode,
                        $vm,
                        $code_ptr,
                        $ip,
                        imm,
                        $gas_rem,
                        19,
                        $sp_bytes,
                        $sp_bytes + 2 * WORD_BYTES,
                        $stack_end,
                        $table
                    )
                }
            } else if push_op == 0x60 && *$ip.add(3) == 0x57 {
                let imm = *$ip.add(2) as usize;
                if cmp_true {
                    let fused_gas = $gas_rem - 19;
                    if fused_gas >= 0 {
                        dispatch_next!(
                            $vm,
                            $code_ptr,
                            $ip.add(4),
                            fused_gas,
                            $sp_bytes + 2 * WORD_BYTES,
                            $stack_end,
                            $table
                        )
                    }
                    bail_cold!($vm, $code_ptr, $ip, $gas_rem, $sp_bytes, $stack_end, $table)
                } else if is_valid_jumpdest_cached!($vm, imm) {
                    jump_valid_dest!(
                        $cancel_mode,
                        $vm,
                        $code_ptr,
                        $ip,
                        imm,
                        $gas_rem,
                        19,
                        $sp_bytes,
                        $sp_bytes + 2 * WORD_BYTES,
                        $stack_end,
                        $table
                    )
                }
            }
        } else if $next_op == 0x61 && *$ip.add(3) == 0x57 {
            let imm = ((*$ip.add(1) as usize) << 8) | (*$ip.add(2) as usize);
            if !cmp_true {
                let fused_gas = $gas_rem - 16;
                if fused_gas >= 0 {
                    dispatch_next!(
                        $vm,
                        $code_ptr,
                        $ip.add(4),
                        fused_gas,
                        $sp_bytes + 2 * WORD_BYTES,
                        $stack_end,
                        $table
                    )
                }
                bail_cold!($vm, $code_ptr, $ip, $gas_rem, $sp_bytes, $stack_end, $table)
            } else if is_valid_jumpdest_cached!($vm, imm) {
                jump_valid_dest!(
                    $cancel_mode,
                    $vm,
                    $code_ptr,
                    $ip,
                    imm,
                    $gas_rem,
                    16,
                    $sp_bytes,
                    $sp_bytes + 2 * WORD_BYTES,
                    $stack_end,
                    $table
                )
            }
        } else if $next_op == 0x60 && *$ip.add(2) == 0x57 {
            let imm = *$ip.add(1) as usize;
            if !cmp_true {
                let fused_gas = $gas_rem - 16;
                if fused_gas >= 0 {
                    dispatch_next!(
                        $vm,
                        $code_ptr,
                        $ip.add(3),
                        fused_gas,
                        $sp_bytes + 2 * WORD_BYTES,
                        $stack_end,
                        $table
                    )
                }
                bail_cold!($vm, $code_ptr, $ip, $gas_rem, $sp_bytes, $stack_end, $table)
            } else if is_valid_jumpdest_cached!($vm, imm) {
                jump_valid_dest!(
                    $cancel_mode,
                    $vm,
                    $code_ptr,
                    $ip,
                    imm,
                    $gas_rem,
                    16,
                    $sp_bytes,
                    $sp_bytes + 2 * WORD_BYTES,
                    $stack_end,
                    $table
                )
            }
        }
    }};
}

/// Guaranteed tail-call jump to a validated `JUMPDEST` at `$dest`, fusing `JUMPDEST` (1 gas) and
/// checkpointing deferred gas debt on every taken jump edge.
///
/// Cancellation modes:
/// - `CANCEL_NONE`: zero cancellation overhead (canonical execution).
/// - `CANCEL_ATOMIC`: inline relaxed atomic stop-flag checks on every taken jump + amortized
///   64-jump progress heartbeat. Keeps jump superinstructions active and skips register spills,
///   `Memory::cached_base` refreshes, and `tco_cache` slot clears unless actually cancelled.
///   On cancellation inside a fused jump superinstruction, spills a consistent, resumable
///   fusion-entry checkpoint (`pc = cur_ip - 1`, `gas_remaining = pre_gas`, `stack.offset` from
///   `pre_sp`).
/// - `CANCEL_CALLBACK`: general callback contract (`check_cancelled_cold`) that disables jump
///   superinstructions, spills exact pre-jump checkpoints, refreshes `Memory::cached_base`, and
///   clears `tco_cache` slot pointers.
///
/// On both cancel modes, if `pre_gas == $jump_cost` (0 gas left for the landing `JUMPDEST`) and
/// cancellation did not fire, execution halts directly with `OutOfGas` without re-executing the
/// jump or polling cancellation a second time.
macro_rules! jump_valid_dest {
    (
        $cancel_mode:expr,
        $vm:expr,
        $code_ptr:expr,
        $cur_ip:expr,
        $dest:expr,
        $pre_gas:expr,
        $jump_cost:expr,
        $pre_sp:expr,
        $post_sp:expr,
        $stack_end:expr,
        $table:expr
    ) => {{
        jump_valid_dest!(
            $cancel_mode,
            $vm,
            $code_ptr,
            $cur_ip,
            $dest,
            $pre_gas,
            $jump_cost,
            $pre_sp,
            $post_sp,
            $stack_end,
            $table,
            {}
        )
    }};
    (
        $cancel_mode:expr,
        $vm:expr,
        $code_ptr:expr,
        $cur_ip:expr,
        $dest:expr,
        $pre_gas:expr,
        $jump_cost:expr,
        $pre_sp:expr,
        $post_sp:expr,
        $stack_end:expr,
        $table:expr,
        $on_commit:block
    ) => {{
        let pre_gas: i64 = $pre_gas;
        if $cancel_mode == CANCEL_CALLBACK {
            if pre_gas >= $jump_cost {
                let status = check_cancelled_cold($vm, $code_ptr, $cur_ip, pre_gas, $pre_sp);
                if status != 0 {
                    if status == 1 {
                        become op_cancelled::<CANCEL_EXIT_CALLBACK>(
                            $vm, $code_ptr, $cur_ip, pre_gas, $pre_sp, $stack_end, $table,
                        )
                    }
                    become op_memory_borrowed(
                        $vm, $code_ptr, $cur_ip, pre_gas, $pre_sp, $stack_end, $table,
                    )
                }
                $on_commit
                let gas_after_dest = pre_gas - ($jump_cost + 1);
                let after_dest_ip = $code_ptr.add(($dest).wrapping_add(1));
                if gas_after_dest >= 0 {
                    dispatch_next!(
                        $vm,
                        $code_ptr,
                        after_dest_ip,
                        gas_after_dest,
                        $post_sp,
                        $stack_end,
                        $table
                    )
                }
                become op_cold_sync(
                    $vm,
                    $code_ptr,
                    after_dest_ip,
                    gas_after_dest,
                    $post_sp,
                    $stack_end,
                    $table,
                )
            }
            bail_cold!(
                $vm, $code_ptr, $cur_ip, pre_gas, $pre_sp, $stack_end, $table
            )
        } else if $cancel_mode == CANCEL_ATOMIC {
            if pre_gas >= $jump_cost {
                let gas_after_dest = pre_gas - ($jump_cost + 1);
                let after_dest_ip = $code_ptr.add(($dest).wrapping_add(1));
                if let Some(atomic) = (*addr_of!((*$vm).cancel_atomic)).as_ref() {
                    if atomic.is_cancelled() {
                        become op_cancelled::<CANCEL_EXIT_ATOMIC_SPILL>(
                            $vm, $code_ptr, $cur_ip, pre_gas, $pre_sp, $stack_end, $table,
                        )
                    }
                    $on_commit
                    let countdown = addr_of_mut!((*$vm).tco_cache.progress_countdown);
                    let rem = (*countdown).wrapping_sub(1);
                    *countdown = rem;
                    if rem == 0 {
                        become op_cancelled::<CANCEL_EXIT_ATOMIC_PROGRESS>(
                            $vm,
                            $code_ptr,
                            after_dest_ip,
                            gas_after_dest,
                            $post_sp,
                            $stack_end,
                            $table,
                        )
                    }
                } else {
                    $on_commit
                }
                if gas_after_dest >= 0 {
                    dispatch_next!(
                        $vm,
                        $code_ptr,
                        after_dest_ip,
                        gas_after_dest,
                        $post_sp,
                        $stack_end,
                        $table
                    )
                }
                become op_cold_sync(
                    $vm,
                    $code_ptr,
                    after_dest_ip,
                    gas_after_dest,
                    $post_sp,
                    $stack_end,
                    $table,
                )
            }
            bail_cold!(
                $vm, $code_ptr, $cur_ip, pre_gas, $pre_sp, $stack_end, $table
            )
        } else {
            let gas_after_dest = pre_gas - ($jump_cost + 1);
            if gas_after_dest >= 0 {
                $on_commit
                dispatch_next!(
                    $vm,
                    $code_ptr,
                    $code_ptr.add(($dest).wrapping_add(1)),
                    gas_after_dest,
                    $post_sp,
                    $stack_end,
                    $table
                )
            } else {
                bail_cold!(
                    $vm, $code_ptr, $cur_ip, pre_gas, $pre_sp, $stack_end, $table
                )
            }
        }
    }};
}

/// 32-byte-aligned view of a single EVM stack slot backed by
/// [`crate::call_frame::AlignedStackValues`].
///
/// Layout matches [`U256`] identically (`size = 32`, zero padding) while exposing the 32-byte
/// alignment guarantee across TCO handler boundaries so LLVM emits aligned 32-byte vector
/// loads/stores (`vmovdqa`/`vmovaps`).
#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct AlignedWord(U256);

const _: () = {
    assert!(core::mem::size_of::<U256>() == WORD_BYTES as usize);
    assert!(core::mem::size_of::<AlignedWord>() == WORD_BYTES as usize);
    assert!(core::mem::align_of::<AlignedWord>() == WORD_BYTES as usize);
    assert!(core::mem::align_of::<crate::call_frame::AlignedStackValues>() == WORD_BYTES as usize);
};

#[inline(always)]
unsafe fn slot_ptr(stack_end: *mut U256, byte_off: isize) -> *mut U256 {
    debug_assert_eq!(stack_end.addr() & 31, 0);
    debug_assert_eq!(byte_off & 31, 0);
    unsafe { stack_end.byte_offset(byte_off) }
}

/// Single-branch unsigned range check equivalent to
/// `sp_bytes >= -((STACK_LIMIT - max_grow) * 32) && sp_bytes <= -(min_depth * 32)`
/// (i.e. `min_depth <= stack_len <= STACK_LIMIT - max_grow`) across all `sp_bytes: isize`.
///
/// Proof: for `lo = -((STACK_LIMIT - max_grow) * 32)` (`lo in [-32768, 0]`) and
/// `hi = -(min_depth * 32)` (`lo <= hi <= 0`), `span = (hi - lo) as usize <= 32768 < 2^63`.
/// - `sp_bytes in [lo, hi]` => `sp_bytes.wrapping_sub(lo) in [0, span]` => `true`.
/// - `sp_bytes in [hi + 1, isize::MAX + lo]` => `sp_bytes - lo > span` => `false`.
/// - `sp_bytes < lo` or `sp_bytes > isize::MAX + lo` => wraps negative (`>= 2^63 > span`) => `false`.
#[inline(always)]
const fn sp_in_range(sp_bytes: isize, min_depth: usize, max_grow: usize) -> bool {
    debug_assert!(min_depth + max_grow <= STACK_LIMIT);
    let lo = -(((STACK_LIMIT - max_grow) as isize) * WORD_BYTES);
    let span = (STACK_LIMIT - max_grow - min_depth) * (WORD_BYTES as usize);
    (sp_bytes.wrapping_sub(lo) as usize) <= span
}

/// Writes a zero-extended `u64` directly to the four `u64` limbs without touching YMM
/// registers (avoiding `vzeroupper` and GPR->XMM cross-domain latency on `PUSH1..8`/`LT`/`ISZERO`).
#[inline(always)]
fn store_u64(slot: &mut AlignedWord, val: u64) {
    slot.0.0[0] = val;
    slot.0.0[1] = 0;
    slot.0.0[2] = 0;
    slot.0.0[3] = 0;
}

/// Writes a zero-extended `u64` into a potentially uninitialized stack slot via 4 scalar limb
/// stores without forming `&mut AlignedWord` to uninitialized memory or touching YMM registers.
#[inline(always)]
fn store_u64_uninit(slot: &mut core::mem::MaybeUninit<AlignedWord>, val: u64) {
    // SAFETY: `AlignedWord` is `#[repr(C, align(32))]` wrapping `U256([u64; 4])`; writing the
    // four `u64` limbs via `MaybeUninit<[u64; 4]>` initializes all 32 bytes without YMM spills.
    let limbs: &mut [core::mem::MaybeUninit<u64>; 4] =
        unsafe { &mut *slot.as_mut_ptr().cast::<[core::mem::MaybeUninit<u64>; 4]>() };
    limbs[0].write(val);
    limbs[1].write(0);
    limbs[2].write(0);
    limbs[3].write(0);
}

/// Swaps two 32-byte-aligned EVM stack slots in vector registers on AVX targets, avoiding
/// the stack-temporary spill/reload that `core::ptr::swap` emits on 32-byte structs.
///
/// Caller must be inside an `unsafe` block and guarantee `a` and `b` are valid, 32-byte-aligned
/// `*mut AlignedWord` pointers into the active stack backing.
macro_rules! swap_aligned_slots {
    ($a:expr, $b:expr) => {{
        let a_ptr: *mut AlignedWord = $a;
        let b_ptr: *mut AlignedWord = $b;
        #[cfg(all(target_arch = "x86_64", target_feature = "avx"))]
        {
            use core::arch::x86_64::{__m256i, _mm256_load_si256, _mm256_store_si256};
            const {
                assert!(core::mem::size_of::<AlignedWord>() == 32);
                assert!(core::mem::align_of::<AlignedWord>() == 32);
            };
            let va = _mm256_load_si256(a_ptr.cast::<__m256i>());
            let vb = _mm256_load_si256(b_ptr.cast::<__m256i>());
            _mm256_store_si256(a_ptr.cast::<__m256i>(), vb);
            _mm256_store_si256(b_ptr.cast::<__m256i>(), va);
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx")))]
        {
            core::ptr::swap(a_ptr, b_ptr);
        }
    }};
}

/// Writes a full 256-bit word with a single 32-byte aligned store on AVX targets to avoid
/// narrow-store-to-wide-load forwarding stalls before subsequent vector stack reads.
#[inline(always)]
fn store_u256(slot: &mut AlignedWord, value: U256) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx"))]
    unsafe {
        use core::arch::x86_64::{_mm256_set_epi64x, _mm256_store_si256};
        const {
            assert!(core::mem::size_of::<AlignedWord>() == 32);
            assert!(core::mem::align_of::<AlignedWord>() == 32);
            assert!(core::mem::size_of::<U256>() == 32);
        };
        _mm256_store_si256(
            core::ptr::from_mut(slot).cast(),
            _mm256_set_epi64x(
                value.0[3].cast_signed(),
                value.0[2].cast_signed(),
                value.0[1].cast_signed(),
                value.0[0].cast_signed(),
            ),
        );
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx")))]
    {
        slot.0 = value;
    }
}

/// Branchless 256-bit wrapping addition (lowers to 4-instruction `add`/`adc` chain on x86_64).
#[inline(always)]
fn add_u256(a: U256, b: U256) -> U256 {
    let a_lo = u128::from(a.0[0]) | (u128::from(a.0[1]) << 64);
    let b_lo = u128::from(b.0[0]) | (u128::from(b.0[1]) << 64);
    let (lo, carry) = a_lo.overflowing_add(b_lo);
    let a_hi = u128::from(a.0[2]) | (u128::from(a.0[3]) << 64);
    let b_hi = u128::from(b.0[2]) | (u128::from(b.0[3]) << 64);
    let hi = a_hi.wrapping_add(b_hi).wrapping_add(u128::from(carry));
    U256([lo as u64, (lo >> 64) as u64, hi as u64, (hi >> 64) as u64])
}

/// Branchless 256-bit wrapping subtraction (lowers to 4-instruction `sub`/`sbb` chain on x86_64).
#[inline(always)]
fn sub_u256(a: U256, b: U256) -> U256 {
    let a_lo = u128::from(a.0[0]) | (u128::from(a.0[1]) << 64);
    let b_lo = u128::from(b.0[0]) | (u128::from(b.0[1]) << 64);
    let (lo, borrow) = a_lo.overflowing_sub(b_lo);
    let a_hi = u128::from(a.0[2]) | (u128::from(a.0[3]) << 64);
    let b_hi = u128::from(b.0[2]) | (u128::from(b.0[3]) << 64);
    let hi = a_hi.wrapping_sub(b_hi).wrapping_sub(u128::from(borrow));
    U256([lo as u64, (lo >> 64) as u64, hi as u64, (hi >> 64) as u64])
}

/// Zero-call calldata word load from cached `(cd_ptr, cd_len)`: returns `Some(word)` for an
/// in-bounds 32-byte word or past-end zero word, and `None` on a partial tail read
/// (`0 < rem < 32`) so `op_calldataload` stays prologue-free and never emits a `memcpy` call.
///
/// # Safety
/// If `offset < cd_len` and `cd_len - offset >= 32`, `cd_ptr` must be valid for reads of
/// `offset + 32` bytes.
#[inline(always)]
unsafe fn try_load_calldata_word_ptr(
    cd_ptr: *const u8,
    cd_len: usize,
    offset: usize,
) -> Option<U256> {
    if offset >= cd_len {
        Some(U256::zero())
    } else if cd_len - offset >= 32 {
        let chunk = unsafe { cd_ptr.add(offset).cast::<[u8; 32]>().read_unaligned() };
        Some(u256_from_big_endian_const(chunk))
    } else {
        None
    }
}

/// Populates `TcoSlotCache`'s cached calldata pointer and length from `calldata` and the
/// `(raw_buf_ptr, buf_len)` returned by [`Memory::refresh_cached_base_with_buf_ptr`].
///
/// # Safety
/// `raw_buf_ptr` must be the root pointer from the exact `Vec::as_mut_ptr()` borrow that produced
/// `memory.cached_base` (or null when `buf_len == 0`), valid for `0..buf_len` bytes.
#[inline(always)]
unsafe fn init_calldata_cache(
    cache: &mut TcoSlotCache,
    calldata: &CallData,
    memory: &Memory,
    raw_buf_ptr: *mut u8,
    buf_len: usize,
) {
    match calldata {
        CallData::Owned(bytes) => {
            cache.set_calldata(bytes.as_ptr(), bytes.len(), 0, false);
        }
        CallData::CallerMemory(range) => {
            let len = range.len();
            if len == 0 {
                cache.set_calldata(core::ptr::NonNull::<u8>::dangling().as_ptr(), 0, 0, false);
                return;
            }
            let current_base = memory.current_base();
            let start = range.start();
            if std::rc::Rc::ptr_eq(&range.buffer, &memory.buffer)
                && !raw_buf_ptr.is_null()
                && start
                    .checked_add(len)
                    .is_some_and(|end| end <= current_base && end <= buf_len)
            {
                let ptr = unsafe { raw_buf_ptr.add(start) };
                cache.set_calldata(ptr, len, current_base - start, true);
            } else {
                cache.clear_calldata();
            }
        }
    }
}

/// Refreshes `tco_cache.calldata_ptr` immediately after an in-chain [`Memory::resize_prerounded`]
/// that updated `memory.cached_base` to a non-null pointer into the shared `Vec<u8>`.
///
/// # Safety
/// `cached_base` must be non-null and equal to `buf.as_mut_ptr().add(memory.current_base())`
/// with allocation provenance covering the preceding `calldata_back_offset` bytes.
#[inline(always)]
unsafe fn refresh_shared_calldata_ptr(vm: *mut VM<'_>, cached_base: *mut u8) {
    unsafe {
        if *addr_of!((*vm).tco_cache.calldata_in_shared_memory) {
            debug_assert!(!cached_base.is_null());
            let back_off = *addr_of!((*vm).tco_cache.calldata_back_offset);
            *addr_of_mut!((*vm).tco_cache.calldata_ptr) = cached_base.sub(back_off);
        }
    }
}

#[inline(always)]
fn u256_from_20_be(bytes: &[u8; 20]) -> U256 {
    let limb0 = u64::from_be_bytes([
        bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19],
    ]);
    let limb1 = u64::from_be_bytes([
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
    ]);
    let limb2 = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    U256([limb0, limb1, limb2, 0])
}

/// `keccak256("")` as a `U256` (matches `opcode_handlers::keccak::EMPTY_KECCAK_U256`).
const EMPTY_KECCAK_U256: U256 = U256([
    0x7bfad8045d85a470,
    0xe500b653ca82273b,
    0x927e7db2dcc703c0,
    0xc5d2460186f7233c,
]);

/// Spills register state; `ip` is pre-incremented past the current opcode, matching `CallFrame::pc`.
#[inline(always)]
unsafe fn spill_regs(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
) {
    unsafe {
        let frame_ptr = addr_of_mut!((*vm).current_call_frame);
        (*frame_ptr).pc = ip.offset_from(code_ptr) as usize;
        (*frame_ptr).stack.offset = ((sp_bytes + STACK_BYTES) >> 5) as usize;
        (*frame_ptr).gas_remaining = gas_rem;
    }
}

/// Polls cooperative cancellation and unconditionally refreshes `Memory::cached_base` (and
/// clears cached storage-slot pointers) on both return (`true` or `false`) and unwind.
///
/// Spills the exact pre-jump checkpoint (`pc = cur_ip - 1`, `gas_remaining = pre_gas`,
/// `stack.offset` from `pre_sp`) BEFORE invoking the user callback so that if `cancel_check`
/// cancels or panics after an earlier in-chain warm `SSTORE`/`TSTORE` and the caller inspects or
/// resumes the VM, frame registers match committed state instead of replaying earlier writes.
/// Returns `0` to continue, `1` if `cancel_check` cancelled execution, or `2` if the backing
/// memory buffer is still actively borrowed and cannot be refreshed (preserving the exact
/// pre-jump checkpoint spilled before the callback).
#[cold]
#[inline(never)]
unsafe fn check_cancelled_cold(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    cur_ip: *const u8,
    pre_gas: i64,
    pre_sp: isize,
) -> u8 {
    struct CancelCleanupGuard<'a>(*mut VM<'a>);
    impl Drop for CancelCleanupGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                // Zero-allocation refresh during Drop (safe on panic unwind).
                (*addr_of_mut!((*self.0).current_call_frame.memory)).refresh_cached_base_no_alloc();
                (*addr_of_mut!((*self.0).tco_cache)).clear_slot_pointers();
                (*addr_of_mut!((*self.0).tco_cache)).clear_calldata();
            }
        }
    }
    unsafe {
        let cancelled = {
            let _guard = CancelCleanupGuard(vm);
            spill_regs(vm, code_ptr, cur_ip.sub(1), pre_gas, pre_sp);
            (*addr_of!((*vm).cancel_atomic)).is_some_and(|a| a.poll_with_progress())
                || (*addr_of!((*vm).cancel_check)).is_some_and(|check| check())
        };
        // Outside Drop: ensure the backing buffer covers `0..current_base+len` using a checked
        // borrow before resuming TCO, and re-derive `calldata_ptr` with the same provenance.
        let refresh_res =
            (*addr_of_mut!((*vm).current_call_frame.memory)).refresh_cached_base_with_buf_ptr();
        if cancelled {
            return 1;
        }
        let Ok((raw_buf_ptr, buf_len)) = refresh_res else {
            return 2;
        };
        init_calldata_cache(
            &mut *addr_of_mut!((*vm).tco_cache),
            &*addr_of!((*vm).current_call_frame.calldata),
            &*addr_of!((*vm).current_call_frame.memory),
            raw_buf_ptr,
            buf_len,
        );
        0
    }
}

// ============================================================================
// Exit / Sync Handlers (Deferred Gas Checkpoints)
// ============================================================================

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_stop(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    _stack_end: *mut U256,
    _table: *const TcoHandler,
) -> TcoExit {
    if gas_rem < 0 {
        unsafe { spill_regs(vm, code_ptr, ip, 0, sp_bytes) };
        return TcoExit::OutOfGas;
    }
    unsafe { spill_regs(vm, code_ptr, ip, gas_rem, sp_bytes) };
    TcoExit::Stop
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_cold_sync(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    _stack_end: *mut U256,
    _table: *const TcoHandler,
) -> TcoExit {
    if gas_rem < 0 {
        unsafe { spill_regs(vm, code_ptr, ip, 0, sp_bytes) };
        return TcoExit::OutOfGas;
    }
    unsafe { spill_regs(vm, code_ptr, ip, gas_rem, sp_bytes) };
    TcoExit::SlowOp
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_cancelled<const ACTION: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    unsafe {
        if ACTION == CANCEL_EXIT_ATOMIC_PROGRESS {
            // Cold tail-call trampoline: keeps every hot `CANCEL_ATOMIC` jump handler call-free
            // and prologue-free (zero stack frame / zero register spill on the 63/64 hot path).
            if let Some(atomic) = (*addr_of!((*vm).cancel_atomic)).as_ref() {
                let countdown = addr_of_mut!((*vm).tco_cache.progress_countdown);
                atomic.record_progress_and_reset(&mut *countdown);
            }
            if gas_rem >= 0 {
                dispatch_next!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            become op_cold_sync(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
        }
        if gas_rem < 0 {
            spill_regs(vm, code_ptr, ip, 0, sp_bytes);
            return TcoExit::OutOfGas;
        }
        // When `ACTION == CANCEL_EXIT_ATOMIC_SPILL`, spill the consistent fusion-entry checkpoint
        // (`pc = cur_ip - 1`, `gas_remaining = pre_gas`, `stack.offset` from `pre_sp`) so the
        // frame can be cleanly inspected or resumed by replaying any pure fused prefix.
        // When `ACTION == CANCEL_EXIT_CALLBACK`, preserve the exact `JUMP`/`JUMPI` checkpoint
        // already spilled by `check_cancelled_cold`.
        if ACTION == CANCEL_EXIT_ATOMIC_SPILL {
            spill_regs(vm, code_ptr, ip.sub(1), gas_rem, sp_bytes);
        }
    }
    TcoExit::Cancelled
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_memory_borrowed(
    _vm: *mut VM<'_>,
    _code_ptr: *const u8,
    _ip: *const u8,
    _gas_rem: i64,
    _sp_bytes: isize,
    _stack_end: *mut U256,
    _table: *const TcoHandler,
) -> TcoExit {
    // Preserve the exact pre-jump checkpoint already spilled by `check_cancelled_cold`.
    TcoExit::MemoryBorrowed
}

// ============================================================================
// Arithmetic / Comparison / Bitwise Handlers
// ============================================================================

/// Cheap fixed-cost binary op using branchless deferred gas.
macro_rules! def_binop_u256 {
    ($name:ident, $gas:expr, |$lhs:ident, $rhs:ident| $body:block) => {
        def_binop_u256!(
            @impl $name,
            [],
            $gas,
            |_vm, _code_ptr, _ip, _gas_rem, _sp_bytes, _stack_end, _table, $lhs, $rhs| $body
        );
    };
    (
        @impl $name:ident,
        [$($generics:tt)*],
        $gas:expr,
        |$vm:ident, $code_ptr:ident, $ip:ident, $gas_rem:ident, $sp_bytes:ident, $stack_end:ident, $table:ident, $lhs:ident, $rhs:ident| $body:block
    ) => {
        #[cfg_attr(target_arch = "x86_64", rustc_align(64))]
        extern "rust-preserve-none" fn $name<$($generics)*>(
            $vm: *mut VM<'_>,
            $code_ptr: *const u8,
            $ip: *const u8,
            $gas_rem: i64,
            $sp_bytes: isize,
            $stack_end: *mut U256,
            $table: *const TcoHandler,
        ) -> TcoExit {
            if $sp_bytes < -WORD_BYTES {
                let new_gas = $gas_rem - $gas;
                let new_sp = $sp_bytes + WORD_BYTES;
                unsafe {
                    let $lhs = &*slot_ptr($stack_end, $sp_bytes).cast::<AlignedWord>();
                    let $rhs = &mut *slot_ptr($stack_end, new_sp).cast::<AlignedWord>();
                    $body
                    dispatch_next!($vm, $code_ptr, $ip, new_gas, new_sp, $stack_end, $table)
                }
            } else {
                bail_cold!($vm, $code_ptr, $ip, $gas_rem, $sp_bytes, $stack_end, $table)
            }
        }
    };
}

/// Expensive binary op (division/modulo) that checkpoints gas before computing so underfunded
/// calls never run heavy math while in gas debt.
macro_rules! def_binop_u256_checked_gas {
    ($(#[$attr:meta])* $name:ident, $gas:expr, |$lhs:ident, $rhs:ident| $body:block) => {
        $(#[$attr])*
        extern "rust-preserve-none" fn $name(
            vm: *mut VM<'_>,
            code_ptr: *const u8,
            ip: *const u8,
            gas_rem: i64,
            sp_bytes: isize,
            stack_end: *mut U256,
            table: *const TcoHandler,
        ) -> TcoExit {
            let new_gas = gas_rem - $gas;
            if new_gas >= 0 && sp_bytes < -WORD_BYTES {
                let new_sp = sp_bytes + WORD_BYTES;
                unsafe {
                    let $lhs = *slot_ptr(stack_end, sp_bytes);
                    let $rhs = &mut *slot_ptr(stack_end, new_sp);
                    $body
                    dispatch_next!(vm, code_ptr, ip, new_gas, new_sp, stack_end, table)
                }
            } else {
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
        }
    };
}

def_binop_u256!(op_add, gas_cost::ADD as i64, |lhs, rhs| {
    rhs.0 = add_u256(lhs.0, rhs.0);
});
def_binop_u256!(op_mul, gas_cost::MUL as i64, |lhs, rhs| {
    rhs.0 = wrapping_mul(&lhs.0, &rhs.0);
});
def_binop_u256!(op_sub, gas_cost::SUB as i64, |lhs, rhs| {
    rhs.0 = sub_u256(lhs.0, rhs.0);
});
def_binop_u256_checked_gas!(op_div, gas_cost::DIV as i64, |lhs, rhs| {
    *rhs = u256_div::div(lhs, *rhs);
});
def_binop_u256_checked_gas!(
    #[cold]
    op_sdiv,
    gas_cost::SDIV as i64,
    |lhs, slot| {
        let mut a = lhs;
        let mut b = *slot;
        let mut sign = false;
        if a.bit(255) {
            a = sub_u256(U256::zero(), a);
            sign = !sign;
        }
        if b.bit(255) {
            b = sub_u256(U256::zero(), b);
            sign = !sign;
        }
        let mut res = u256_div::div(a, b);
        if sign {
            res = sub_u256(U256::zero(), res);
        }
        *slot = res;
    }
);
def_binop_u256_checked_gas!(op_mod, gas_cost::MOD as i64, |lhs, rhs| {
    *rhs = u256_div::rem(lhs, *rhs);
});
def_binop_u256_checked_gas!(
    #[cold]
    op_smod,
    gas_cost::SMOD as i64,
    |lhs, slot| {
        let mut a = lhs;
        let mut b = *slot;
        let sign = a.bit(255);
        if sign {
            a = add_u256(!a, U256::one());
        }
        if b.bit(255) {
            b = add_u256(!b, U256::one());
        }
        let mut res = u256_div::rem(a, b);
        if sign {
            res = add_u256(!res, U256::one());
        }
        *slot = res;
    }
);
def_binop_u256!(op_signextend, gas_cost::SIGNEXTEND as i64, |index, slot| {
    slot.0 = sign_extend(index.0, slot.0);
});
def_binop_u256!(
    @impl op_lt,
    [const CANCEL_MODE: u8],
    gas_cost::LT as i64,
    |vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table, lhs, rhs| {
        const { assert!(BYTECODE_PADDING > 32) };
        let is_lt = lhs.0 < rhs.0;
        if CANCEL_MODE != CANCEL_CALLBACK {
            let next_op = *ip;
            cmp_jump_fusion!(
                CANCEL_MODE,
                vm,
                code_ptr,
                ip,
                gas_rem,
                sp_bytes,
                stack_end,
                table,
                next_op,
                is_lt
            );
            store_u64(rhs, u64::from(is_lt));
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                ip.add(1),
                gas_rem - (gas_cost::LT as i64),
                sp_bytes + WORD_BYTES,
                stack_end,
                table,
            )
        }
        store_u64(rhs, u64::from(is_lt));
    }
);
def_binop_u256!(
    @impl op_gt,
    [const CANCEL_MODE: u8],
    gas_cost::GT as i64,
    |vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table, lhs, rhs| {
        const { assert!(BYTECODE_PADDING > 32) };
        let is_gt = lhs.0 > rhs.0;
        if CANCEL_MODE != CANCEL_CALLBACK {
            let next_op = *ip;
            cmp_jump_fusion!(
                CANCEL_MODE,
                vm,
                code_ptr,
                ip,
                gas_rem,
                sp_bytes,
                stack_end,
                table,
                next_op,
                is_gt
            );
            store_u64(rhs, u64::from(is_gt));
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                ip.add(1),
                gas_rem - (gas_cost::GT as i64),
                sp_bytes + WORD_BYTES,
                stack_end,
                table,
            )
        }
        store_u64(rhs, u64::from(is_gt));
    }
);
def_binop_u256!(op_slt, gas_cost::SLT as i64, |lhs, slot| {
    let lhs = lhs.0;
    let rhs = slot.0;
    let res = match (lhs.bit(255), rhs.bit(255)) {
        (false, true) => 0,
        (true, false) => 1,
        _ => u64::from(lhs < rhs),
    };
    store_u64(slot, res);
});
def_binop_u256!(op_sgt, gas_cost::SGT as i64, |lhs, slot| {
    let lhs = lhs.0;
    let rhs = slot.0;
    let res = match (lhs.bit(255), rhs.bit(255)) {
        (false, true) => 1,
        (true, false) => 0,
        _ => u64::from(lhs > rhs),
    };
    store_u64(slot, res);
});
def_binop_u256!(
    @impl op_eq,
    [const CANCEL_MODE: u8],
    gas_cost::EQ as i64,
    |vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table, lhs, rhs| {
        const { assert!(BYTECODE_PADDING > 32) };
        let is_eq = lhs.0 == rhs.0;
        if CANCEL_MODE != CANCEL_CALLBACK {
            let next_op = *ip;
            cmp_jump_fusion!(
                CANCEL_MODE,
                vm,
                code_ptr,
                ip,
                gas_rem,
                sp_bytes,
                stack_end,
                table,
                next_op,
                is_eq
            );
            store_u256(rhs, U256([u64::from(is_eq), 0, 0, 0]));
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                ip.add(1),
                gas_rem - (gas_cost::EQ as i64),
                sp_bytes + WORD_BYTES,
                stack_end,
                table,
            )
        }
        store_u256(rhs, U256([u64::from(is_eq), 0, 0, 0]));
    }
);
def_binop_u256!(op_and, gas_cost::AND as i64, |lhs, rhs| {
    *rhs = AlignedWord(lhs.0 & rhs.0);
});
def_binop_u256!(op_or, gas_cost::OR as i64, |lhs, rhs| {
    *rhs = AlignedWord(lhs.0 | rhs.0);
});
def_binop_u256!(op_xor, gas_cost::XOR as i64, |lhs, rhs| {
    *rhs = AlignedWord(lhs.0 ^ rhs.0);
});
def_binop_u256!(op_byte, gas_cost::BYTE as i64, |index, slot| {
    let index = index.0;
    let byte_val: u64 = if (index.0[1] | index.0[2] | index.0[3]) == 0 && index.0[0] < 32 {
        let idx = index.0[0] as usize;
        let le_byte = 31 - idx;
        let limb = slot.0.0[le_byte >> 3];
        (limb >> ((le_byte & 7) << 3)) & 0xff
    } else {
        0
    };
    store_u64(slot, byte_val);
});
def_binop_u256!(op_shl, gas_cost::SHL as i64, |shift_amount, slot| {
    let res = match u8::try_from(shift_amount.0) {
        Ok(s) => shift_left(&slot.0, s),
        Err(_) => U256::zero(),
    };
    store_u256(slot, res);
});
def_binop_u256!(op_shr, gas_cost::SHR as i64, |shift_amount, slot| {
    let res = match u8::try_from(shift_amount.0) {
        Ok(s) => shift_right(&slot.0, s, 0),
        Err(_) => U256::zero(),
    };
    store_u256(slot, res);
});
def_binop_u256!(op_sar, gas_cost::SAR as i64, |shift_amount, slot| {
    let fill = 0u64.wrapping_sub(slot.0.0[3] >> 63);
    let res = match u8::try_from(shift_amount.0) {
        Ok(s) => shift_right(&slot.0, s, fill),
        Err(_) => U256([fill; 4]),
    };
    store_u256(slot, res);
});

#[cold]
extern "rust-preserve-none" fn op_addmod(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::ADDMOD as i64;
    let new_gas = gas_rem - COST;
    if new_gas >= 0 && sp_bytes < -(2 * WORD_BYTES) {
        let new_sp = sp_bytes + 2 * WORD_BYTES;
        unsafe {
            let lhs = *slot_ptr(stack_end, sp_bytes);
            let rhs = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let out = &mut *slot_ptr(stack_end, new_sp);
            *out = u256_div::add_mod(lhs, rhs, *out);
            dispatch_next!(vm, code_ptr, ip, new_gas, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

#[cold]
extern "rust-preserve-none" fn op_mulmod(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::MULMOD as i64;
    let new_gas = gas_rem - COST;
    if new_gas >= 0 && sp_bytes < -(2 * WORD_BYTES) {
        let new_sp = sp_bytes + 2 * WORD_BYTES;
        unsafe {
            let multiplicand = *slot_ptr(stack_end, sp_bytes);
            let multiplier = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let out = &mut *slot_ptr(stack_end, new_sp).cast::<AlignedWord>();
            let modulus = out.0;
            if modulus.is_zero() || multiplicand.is_zero() || multiplier.is_zero() {
                store_u64(out, 0);
            } else if *addr_of!((*vm).tco_cache.is_native_keccak) {
                // `is_native_keccak` is cached from the sealed inherent `(dyn Crypto)::is_native_keccak256()`
                // pointer-identity check, which returns `true` ONLY for the process-wide
                // `NativeCrypto` singleton (no custom provider override is possible). Call
                // `NativeCrypto::mulmod256` directly without vtable indirection.
                let a_bytes = multiplicand.to_big_endian();
                let b_bytes = multiplier.to_big_endian();
                let m_bytes = modulus.to_big_endian();
                let result_bytes = ethrex_crypto::Crypto::mulmod256(
                    &ethrex_crypto::NativeCrypto,
                    &a_bytes,
                    &b_bytes,
                    &m_bytes,
                );
                out.0 = U256::from_big_endian(&result_bytes);
            } else {
                // Custom Crypto providers may touch a retained Memory clone or unwind: bail to
                // the cold path so exact pre-opcode registers are spilled and `tco_cache` is
                // cleared before invoking user code.
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            dispatch_next!(vm, code_ptr, ip, new_gas, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_exp(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -WORD_BYTES {
        unsafe {
            let exp = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let exp_bytes = ((exp.bits() + 7) >> 3) as i64;
            let cost =
                (gas_cost::EXP_STATIC as i64) + (gas_cost::EXP_DYNAMIC_BASE as i64) * exp_bytes;
            if gas_rem >= cost {
                let new_sp = sp_bytes + WORD_BYTES;
                let base = *slot_ptr(stack_end, sp_bytes);
                let out = &mut *slot_ptr(stack_end, new_sp).cast::<AlignedWord>();
                store_u256(out, wrapping_pow(base, exp));
                dispatch_next!(vm, code_ptr, ip, gas_rem - cost, new_sp, stack_end, table)
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_not(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < 0 {
        unsafe {
            let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
            *top = AlignedWord(!top.0);
            dispatch_next!(vm, code_ptr, ip, gas_rem - 3, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_clz(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < 0 {
        unsafe {
            let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
            store_u64(top, u64::from(top.0.leading_zeros()));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 5, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_iszero<const CANCEL_MODE: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    if sp_bytes < 0 {
        unsafe {
            // Superinstruction: ISZERO + PUSH1/PUSH2 + JUMPI (+ JUMPDEST fusion on taken jump).
            // Active on canonical (`CANCEL_NONE`) and atomic-cancel (`CANCEL_ATOMIC`) dispatch;
            // disabled only for arbitrary `CANCEL_CALLBACK` closures so every taken `JUMPI` polls
            // at the exact `JUMPI` opcode boundary.
            if CANCEL_MODE != CANCEL_CALLBACK && sp_bytes > -STACK_BYTES {
                let next_op = *ip;
                if next_op == 0x61 && *ip.add(3) == 0x57 {
                    let imm = ((*ip.add(1) as usize) << 8) | (*ip.add(2) as usize);
                    let cond_zero = (*slot_ptr(stack_end, sp_bytes)).is_zero();
                    if !cond_zero {
                        let new_gas = gas_rem - 16;
                        if new_gas >= 0 {
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip.add(4),
                                new_gas,
                                sp_bytes + WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    } else if is_valid_jumpdest_cached!(vm, imm) {
                        jump_valid_dest!(
                            CANCEL_MODE,
                            vm,
                            code_ptr,
                            ip,
                            imm,
                            gas_rem,
                            16,
                            sp_bytes,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                } else if next_op == 0x60 && *ip.add(2) == 0x57 {
                    let imm = *ip.add(1) as usize;
                    let cond_zero = (*slot_ptr(stack_end, sp_bytes)).is_zero();
                    if !cond_zero {
                        let new_gas = gas_rem - 16;
                        if new_gas >= 0 {
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip.add(3),
                                new_gas,
                                sp_bytes + WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    } else if is_valid_jumpdest_cached!(vm, imm) {
                        jump_valid_dest!(
                            CANCEL_MODE,
                            vm,
                            code_ptr,
                            ip,
                            imm,
                            gas_rem,
                            16,
                            sp_bytes,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
            }
            let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
            store_u64(top, u64::from(top.0.is_zero()));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 3, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// Environment / Frame Metadata / Block Info Handlers
// ============================================================================

extern "rust-preserve-none" fn op_address(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let addr = (*addr_of!((*vm).current_call_frame.to)).0;
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(u256_from_20_be(&addr)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_origin(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let addr = (*addr_of!((*vm).env.origin)).0;
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(u256_from_20_be(&addr)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_caller(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let addr = (*addr_of!((*vm).current_call_frame.msg_sender)).0;
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(u256_from_20_be(&addr)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_callvalue(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(*addr_of!((*vm).current_call_frame.msg_value)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_calldataload(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    if sp_bytes < 0 {
        unsafe {
            let cd_ptr = *addr_of!((*vm).tco_cache.calldata_ptr);
            if cd_ptr.is_null() {
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            let cd_len = *addr_of!((*vm).tco_cache.calldata_len);
            let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
            // Superinstruction: CALLDATALOAD + PUSH1 0xE0 + SHR (Solidity selector extraction).
            // `PUSH1 0xE0` peaks at `d + 1`, so guard with `sp_bytes > -STACK_BYTES` (`d <= 1023`).
            if sp_bytes > -STACK_BYTES && *ip == 0x60 && *ip.add(1) == 0xE0 && *ip.add(2) == 0x1C {
                let sel = if let Ok(offset) = usize::try_from(top.0) {
                    if offset >= cd_len {
                        Some(0u64)
                    } else if cd_len - offset >= 4 {
                        let chunk = cd_ptr.add(offset).cast::<[u8; 4]>().read_unaligned();
                        Some(u64::from(u32::from_be_bytes(chunk)))
                    } else {
                        None
                    }
                } else {
                    Some(0u64)
                };
                if let Some(sel) = sel {
                    store_u64(top, sel);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(3),
                        gas_rem - 9,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
            }
            if let Ok(offset) = usize::try_from(top.0) {
                if let Some(val) = try_load_calldata_word_ptr(cd_ptr, cd_len, offset) {
                    *top = AlignedWord(val);
                    dispatch_next!(vm, code_ptr, ip, gas_rem - 3, sp_bytes, stack_end, table)
                }
            } else {
                store_u64(top, 0);
                dispatch_next!(vm, code_ptr, ip, gas_rem - 3, sp_bytes, stack_end, table)
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_calldatasize(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let len = (*addr_of!((*vm).current_call_frame.calldata)).len() as u64;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                len,
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_codesize(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let len = (*addr_of!((*vm).current_call_frame.bytecode)).len() as u64;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                len,
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_gasprice(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(*addr_of!((*vm).env.gas_price)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_returndatasize(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let len = (*addr_of!((*vm).current_call_frame.sub_return_data)).len() as u64;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                len,
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_coinbase(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    unsafe {
        if sp_bytes > -STACK_BYTES && !*addr_of!((*vm).tco_cache.has_tx_reads) {
            let new_sp = sp_bytes - WORD_BYTES;
            let addr = (*addr_of!((*vm).env.coinbase)).0;
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(u256_from_20_be(&addr)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_timestamp(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    unsafe {
        if sp_bytes > -STACK_BYTES && !*addr_of!((*vm).tco_cache.has_tx_reads) {
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                *addr_of!((*vm).env.timestamp),
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_number(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                *addr_of!((*vm).env.block_number),
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_prevrandao(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    unsafe {
        if sp_bytes > -STACK_BYTES
            && !*addr_of!((*vm).tco_cache.has_tx_reads)
            && let Some(prev_randao) = *addr_of!((*vm).env.prev_randao)
        {
            let new_sp = sp_bytes - WORD_BYTES;
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(u256_from_big_endian_const(prev_randao.0)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_gaslimit(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    unsafe {
        if sp_bytes > -STACK_BYTES && !*addr_of!((*vm).tco_cache.has_tx_reads) {
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                *addr_of!((*vm).env.block_gas_limit),
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_chainid(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(*addr_of!((*vm).env.chain_id)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

const QUERY_BALANCE: u8 = 0;
const QUERY_EXTCODESIZE: u8 = 1;
const QUERY_EXTCODEHASH: u8 = 2;

extern "rust-preserve-none" fn op_selfbalance(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::SELFBALANCE as i64;
    if sp_bytes > -STACK_BYTES && gas_rem >= COST {
        unsafe {
            if !*addr_of!((*vm).tco_cache.has_account_observers) {
                let mut acc_ptr = *addr_of!((*vm).tco_cache.cached_to_account);
                if acc_ptr.is_null() {
                    let to = *addr_of!((*vm).current_call_frame.to);
                    let db_ptr = *addr_of!((*vm).tco_cache.db_ptr);
                    if let Some(acc) =
                        (*addr_of_mut!((*db_ptr).current_accounts_state)).get_mut(&to)
                    {
                        acc_ptr = core::ptr::from_mut(acc);
                        *addr_of_mut!((*vm).tco_cache.cached_to_account) = acc_ptr;
                    }
                }
                if !acc_ptr.is_null() {
                    let new_sp = sp_bytes - WORD_BYTES;
                    (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                        .write(AlignedWord(*addr_of!((*acc_ptr).info.balance)));
                    dispatch_next!(vm, code_ptr, ip, gas_rem - COST, new_sp, stack_end, table)
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_warm_account_query<const KIND: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < 0 {
        unsafe {
            let cost = if KIND == QUERY_EXTCODESIZE {
                *addr_of!((*vm).tco_cache.warm_extcodesize_cost)
            } else {
                gas_cost::WARM_ADDRESS_ACCESS_COST as i64
            };
            if gas_rem >= cost && !*addr_of!((*vm).tco_cache.has_account_observers) {
                let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                let addr = word_to_address(top.0);
                if (*addr_of!((*vm).substate)).is_address_accessed(&addr) {
                    let to = *addr_of!((*vm).current_call_frame.to);
                    let db_ptr = *addr_of!((*vm).tco_cache.db_ptr);
                    let info_ptr: *const AccountInfo = if addr == to {
                        let mut cached_to = *addr_of!((*vm).tco_cache.cached_to_account);
                        if cached_to.is_null()
                            && let Some(acc) =
                                (*addr_of_mut!((*db_ptr).current_accounts_state)).get_mut(&to)
                        {
                            cached_to = core::ptr::from_mut(acc);
                            *addr_of_mut!((*vm).tco_cache.cached_to_account) = cached_to;
                        }
                        if cached_to.is_null() {
                            core::ptr::null()
                        } else {
                            // Project only `info` (disjoint from `storage`/`status`/`exists`) so
                            // `cached_to_account` and `last_slot_ptr` retain write provenance.
                            addr_of!((*cached_to).info)
                        }
                    } else {
                        // SAFETY: Clear `cached_to_account` and `last_slot_ptr` before probing
                        // `current_accounts_state` for another address so no live `*mut` pointer
                        // into the map can be aliased.
                        (*addr_of_mut!((*vm).tco_cache)).clear_account_and_last_slot_ptr();
                        (*addr_of!((*db_ptr).current_accounts_state))
                            .get(&addr)
                            .map_or(core::ptr::null(), |acc| addr_of!(acc.info))
                    };
                    if !info_ptr.is_null() {
                        if KIND == QUERY_BALANCE {
                            top.0 = *addr_of!((*info_ptr).balance);
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip,
                                gas_rem - cost,
                                sp_bytes,
                                stack_end,
                                table
                            )
                        } else if KIND == QUERY_EXTCODEHASH {
                            let info = &*info_ptr;
                            if info.is_empty() {
                                store_u64(top, 0);
                            } else {
                                top.0 = u256_from_big_endian_const(info.code_hash.0);
                            }
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip,
                                gas_rem - cost,
                                sp_bytes,
                                stack_end,
                                table
                            )
                        } else {
                            let code_hash = *addr_of!((*info_ptr).code_hash);
                            let code_len_opt = if code_hash == *EMPTY_KECCAK_HASH {
                                Some(0u64)
                            } else if let Some(meta) =
                                (*addr_of!((*db_ptr).code_metadata)).get(&code_hash)
                            {
                                Some(meta.length)
                            } else {
                                (*addr_of!((*db_ptr).codes))
                                    .get(&code_hash)
                                    .map(|c| c.len() as u64)
                            };
                            if let Some(code_len) = code_len_opt {
                                store_u64(top, code_len);
                                dispatch_next!(
                                    vm,
                                    code_ptr,
                                    ip,
                                    gas_rem - cost,
                                    sp_bytes,
                                    stack_end,
                                    table
                                )
                            }
                        }
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_basefee(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(*addr_of!((*vm).env.base_fee_per_gas)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_blobbasefee(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                .write(AlignedWord(*addr_of!((*vm).env.base_blob_fee_per_gas)));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// Stack / Memory / Copy / Control-Flow Handlers
// ============================================================================

#[cfg_attr(target_arch = "x86_64", rustc_align(64))]
extern "rust-preserve-none" fn op_pop<const CANCEL_MODE: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    if sp_bytes < 0 {
        unsafe {
            let next_op = *ip;
            match next_op {
                // POP + POP (+ JUMP)
                0x50 if sp_bytes < -WORD_BYTES => {
                    if CANCEL_MODE != CANCEL_CALLBACK
                        && *ip.add(1) == 0x56
                        && sp_bytes < -(2 * WORD_BYTES)
                    {
                        let dest_u256 = *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES);
                        if (dest_u256.0[1] | dest_u256.0[2] | dest_u256.0[3]) == 0
                            && dest_u256.0[0] <= u64::from(u32::MAX)
                        {
                            let dest = dest_u256.0[0] as usize;
                            if is_valid_jumpdest_cached!(vm, dest) {
                                jump_valid_dest!(
                                    CANCEL_MODE,
                                    vm,
                                    code_ptr,
                                    ip,
                                    dest,
                                    gas_rem,
                                    12,
                                    sp_bytes,
                                    sp_bytes + 3 * WORD_BYTES,
                                    stack_end,
                                    table
                                )
                            }
                        }
                    }
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(1),
                        gas_rem - 4,
                        sp_bytes + 2 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                // POP + JUMP
                0x56 if CANCEL_MODE != CANCEL_CALLBACK && sp_bytes < -WORD_BYTES => {
                    let dest_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
                    if (dest_u256.0[1] | dest_u256.0[2] | dest_u256.0[3]) == 0
                        && dest_u256.0[0] <= u64::from(u32::MAX)
                    {
                        let dest = dest_u256.0[0] as usize;
                        if is_valid_jumpdest_cached!(vm, dest) {
                            jump_valid_dest!(
                                CANCEL_MODE,
                                vm,
                                code_ptr,
                                ip,
                                dest,
                                gas_rem,
                                10,
                                sp_bytes,
                                sp_bytes + 2 * WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                    }
                }
                _ => {}
            }
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                ip.add(1),
                gas_rem - 2,
                sp_bytes + WORD_BYTES,
                stack_end,
                table,
            )
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_mload(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < 0 {
        unsafe {
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            let mem = &*addr_of!((*vm).current_call_frame.memory);
            let off = top.0[0];
            if ((off >> 32) | top.0[1] | top.0[2] | top.0[3]) == 0
                && (off as usize)
                    .checked_add(32)
                    .is_some_and(|end| end <= mem.len())
            {
                *top = mem.load_word_cached(off as usize);
                dispatch_next!(vm, code_ptr, ip, gas_rem - 3, sp_bytes, stack_end, table)
            }
            become op_mload_grow(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_mload_grow(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 0 {
        unsafe {
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            if let Ok(offset) = u256_to_usize(*top)
                && let Ok(new_size) = calculate_memory_size(offset, WORD_SIZE_IN_BYTES_USIZE)
            {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if let Ok(cost) = gas_cost::mload(new_size, mem.len())
                    && cost <= gas_rem as u64
                {
                    let new_gas = gas_rem - (cost as i64);
                    if mem.resize_prerounded(new_size).is_ok() {
                        refresh_shared_calldata_ptr(vm, mem.cached_base);
                        *top = mem.load_word_cached(offset);
                        dispatch_next!(vm, code_ptr, ip, new_gas, sp_bytes, stack_end, table)
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_mstore(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -WORD_BYTES {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
            let off = offset_u256.0[0];
            if ((off >> 32) | offset_u256.0[1] | offset_u256.0[2] | offset_u256.0[3]) == 0
                && (off as usize)
                    .checked_add(32)
                    .is_some_and(|end| end <= mem.len())
            {
                let new_gas = gas_rem - 3;
                if new_gas >= 0 {
                    let value = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
                    mem.store_word_cached(off as usize, value);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip,
                        new_gas,
                        sp_bytes + 2 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            become op_mstore_grow(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_mstore_grow(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 0 {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            if let Ok(offset) = u256_to_usize(offset_u256)
                && let Ok(new_size) = calculate_memory_size(offset, WORD_SIZE_IN_BYTES_USIZE)
            {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if let Ok(cost) = gas_cost::mstore(new_size, mem.len())
                    && cost <= gas_rem as u64
                {
                    let new_gas = gas_rem - (cost as i64);
                    if mem.resize_prerounded(new_size).is_ok() {
                        refresh_shared_calldata_ptr(vm, mem.cached_base);
                        let value = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
                        mem.store_word_cached(offset, value);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            new_gas,
                            sp_bytes + 2 * WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_mstore8(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -WORD_BYTES {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
            let off = offset_u256.0[0];
            if ((off >> 32) | offset_u256.0[1] | offset_u256.0[2] | offset_u256.0[3]) == 0
                && (off as usize) < mem.len()
            {
                let new_gas = gas_rem - 3;
                if new_gas >= 0 {
                    let byte = ((*slot_ptr(stack_end, sp_bytes + WORD_BYTES)).0[0] & 0xff) as u8;
                    mem.store_byte_cached(off as usize, byte);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip,
                        new_gas,
                        sp_bytes + 2 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            become op_mstore8_grow(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_mstore8_grow(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 0 {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            if let Ok(offset) = u256_to_usize(offset_u256)
                && let Ok(new_size) = calculate_memory_size(offset, 1)
            {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if let Ok(cost) = gas_cost::mstore8(new_size, mem.len())
                    && cost <= gas_rem as u64
                {
                    let new_gas = gas_rem - (cost as i64);
                    if mem.resize_prerounded(new_size).is_ok() {
                        refresh_shared_calldata_ptr(vm, mem.cached_base);
                        let byte =
                            ((*slot_ptr(stack_end, sp_bytes + WORD_BYTES)).0[0] & 0xff) as u8;
                        mem.store_byte_cached(offset, byte);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            new_gas,
                            sp_bytes + 2 * WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_mcopy(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -(2 * WORD_BYTES) {
        unsafe {
            let dst_u256 = *slot_ptr(stack_end, sp_bytes);
            let src_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let len_u256 = *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES);
            if len_u256.is_zero() {
                let new_gas = gas_rem - 3;
                if new_gas >= 0 {
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip,
                        new_gas,
                        sp_bytes + 3 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            if let Ok((len, dst)) = size_offset_to_usize(len_u256, dst_u256)
                && let Ok(src) = u256_to_usize(src_u256)
            {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                let mem_len = mem.len();
                if dst.max(src).checked_add(len).is_some_and(|e| e <= mem_len) {
                    let words = len.div_ceil(32) as i64;
                    let new_gas = gas_rem - (3 + 3 * words);
                    if new_gas >= 0 {
                        mem.copy_within_cached(src, dst, len);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            new_gas,
                            sp_bytes + 3 * WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                }
                become op_mcopy_grow(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_mcopy_grow(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 0 {
        unsafe {
            let dst_u256 = *slot_ptr(stack_end, sp_bytes);
            let src_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let len_u256 = *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES);
            if let Ok((len, dst)) = size_offset_to_usize(len_u256, dst_u256)
                && let Ok(src) = u256_to_usize(src_u256)
                && let Ok(new_size) = calculate_memory_size(src.max(dst), len)
            {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if let Ok(cost) = gas_cost::mcopy(new_size, mem.len(), len)
                    && cost <= gas_rem as u64
                {
                    let new_gas = gas_rem - (cost as i64);
                    if mem.resize_prerounded(new_size).is_ok() {
                        refresh_shared_calldata_ptr(vm, mem.cached_base);
                        mem.copy_within_cached(src, dst, len);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            new_gas,
                            sp_bytes + 3 * WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_calldatacopy(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -(2 * WORD_BYTES) {
        unsafe {
            let dst_u256 = *slot_ptr(stack_end, sp_bytes);
            let src_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let len_u256 = *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES);
            if len_u256.is_zero() {
                let new_gas = gas_rem - 3;
                if new_gas >= 0 {
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip,
                        new_gas,
                        sp_bytes + 3 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            if let Ok((len, dst)) = size_offset_to_usize(len_u256, dst_u256) {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if dst.checked_add(len).is_some_and(|e| e <= mem.len()) {
                    let words = len.div_ceil(32) as i64;
                    let new_gas = gas_rem - (3 + 3 * words);
                    if new_gas >= 0 {
                        let cd_ptr = *addr_of!((*vm).tco_cache.calldata_ptr);
                        if cd_ptr.is_null() {
                            bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                        }
                        let cd_len = *addr_of!((*vm).tco_cache.calldata_len);
                        let src_offset = u256_to_usize(src_u256).unwrap_or(usize::MAX);
                        let copied = cd_len.saturating_sub(src_offset).min(len);
                        let dst_ptr = mem.cached_base.add(dst);
                        if copied > 0 {
                            core::ptr::copy_nonoverlapping(cd_ptr.add(src_offset), dst_ptr, copied);
                        }
                        if copied < len {
                            core::ptr::write_bytes(dst_ptr.add(copied), 0, len - copied);
                        }
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            new_gas,
                            sp_bytes + 3 * WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                }
                become op_calldatacopy_grow(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_calldatacopy_grow(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 0 {
        unsafe {
            if !(*addr_of!((*vm).tco_cache.calldata_ptr)).is_null() {
                let dst_u256 = *slot_ptr(stack_end, sp_bytes);
                let src_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
                let len_u256 = *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES);
                if let Ok((len, dst)) = size_offset_to_usize(len_u256, dst_u256)
                    && let Ok(new_size) = calculate_memory_size(dst, len)
                {
                    let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                    if let Ok(cost) = gas_cost::calldatacopy(new_size, mem.len(), len)
                        && cost <= gas_rem as u64
                    {
                        let new_gas = gas_rem - (cost as i64);
                        if mem.resize_prerounded(new_size).is_ok() {
                            refresh_shared_calldata_ptr(vm, mem.cached_base);
                            let cd_ptr = *addr_of!((*vm).tco_cache.calldata_ptr);
                            let cd_len = *addr_of!((*vm).tco_cache.calldata_len);
                            let src_offset = u256_to_usize(src_u256).unwrap_or(usize::MAX);
                            let copied = cd_len.saturating_sub(src_offset).min(len);
                            let dst_ptr = mem.cached_base.add(dst);
                            if copied > 0 {
                                core::ptr::copy_nonoverlapping(
                                    cd_ptr.add(src_offset),
                                    dst_ptr,
                                    copied,
                                );
                            }
                            if copied < len {
                                core::ptr::write_bytes(dst_ptr.add(copied), 0, len - copied);
                            }
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip,
                                new_gas,
                                sp_bytes + 3 * WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
extern "rust-preserve-none" fn op_codecopy(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -(2 * WORD_BYTES) {
        unsafe {
            let dst_u256 = *slot_ptr(stack_end, sp_bytes);
            let src_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let len_u256 = *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES);
            if len_u256.is_zero() {
                let new_gas = gas_rem - 3;
                if new_gas >= 0 {
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip,
                        new_gas,
                        sp_bytes + 3 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            if let Ok((len, dst)) = size_offset_to_usize(len_u256, dst_u256) {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if dst.checked_add(len).is_some_and(|e| e <= mem.len()) {
                    let words = len.div_ceil(32) as i64;
                    let new_gas = gas_rem - (3 + 3 * words);
                    if new_gas >= 0 {
                        let src_offset = u256_to_usize(src_u256).unwrap_or(usize::MAX);
                        let src = (*addr_of!((*vm).current_call_frame.bytecode)).code();
                        mem.store_slice_zero_padded_cached(dst, src, src_offset, len);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            new_gas,
                            sp_bytes + 3 * WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
extern "rust-preserve-none" fn op_returndatacopy(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -(2 * WORD_BYTES) {
        unsafe {
            let dst_u256 = *slot_ptr(stack_end, sp_bytes);
            let src_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let len_u256 = *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES);
            if let Ok((len, dst)) = size_offset_to_usize(len_u256, dst_u256)
                && let Ok(src_offset) = u256_to_usize(src_u256)
            {
                let ret_data = &*addr_of!((*vm).current_call_frame.sub_return_data);
                if src_offset
                    .checked_add(len)
                    .is_some_and(|e| e <= ret_data.len())
                {
                    if len == 0 {
                        let new_gas = gas_rem - 3;
                        if new_gas >= 0 {
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip,
                                new_gas,
                                sp_bytes + 3 * WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                    } else {
                        let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                        if dst.checked_add(len).is_some_and(|e| e <= mem.len()) {
                            let words = len.div_ceil(32) as i64;
                            let new_gas = gas_rem - (3 + 3 * words);
                            if new_gas >= 0 {
                                mem.store_slice_zero_padded_cached(dst, ret_data, src_offset, len);
                                dispatch_next!(
                                    vm,
                                    code_ptr,
                                    ip,
                                    new_gas,
                                    sp_bytes + 3 * WORD_BYTES,
                                    stack_end,
                                    table
                                )
                            }
                            bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                        }
                        if gas_rem >= 0
                            && let Ok(new_size) = calculate_memory_size(dst, len)
                            && let Ok(cost) = gas_cost::returndatacopy(new_size, mem.len(), len)
                            && cost <= gas_rem as u64
                            && mem.resize_prerounded(new_size).is_ok()
                        {
                            refresh_shared_calldata_ptr(vm, mem.cached_base);
                            mem.store_slice_zero_padded_cached(dst, ret_data, src_offset, len);
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip,
                                gas_rem - (cost as i64),
                                sp_bytes + 3 * WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_jump<const CANCEL_MODE: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < 0 {
        unsafe {
            let dest_u256 = *slot_ptr(stack_end, sp_bytes);
            if (dest_u256.0[1] | dest_u256.0[2] | dest_u256.0[3]) == 0
                && dest_u256.0[0] <= u64::from(u32::MAX)
            {
                let dest = dest_u256.0[0] as usize;
                if is_valid_jumpdest_cached!(vm, dest) {
                    jump_valid_dest!(
                        CANCEL_MODE,
                        vm,
                        code_ptr,
                        ip,
                        dest,
                        gas_rem,
                        8,
                        sp_bytes,
                        sp_bytes + WORD_BYTES,
                        stack_end,
                        table
                    )
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cfg_attr(target_arch = "x86_64", rustc_align(64))]
extern "rust-preserve-none" fn op_jumpi<const CANCEL_MODE: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -WORD_BYTES {
        unsafe {
            if (*slot_ptr(stack_end, sp_bytes + WORD_BYTES)).is_zero() {
                let new_gas = gas_rem - 10;
                if new_gas >= 0 {
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip,
                        new_gas,
                        sp_bytes + 2 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            let dest_u256 = *slot_ptr(stack_end, sp_bytes);
            if (dest_u256.0[1] | dest_u256.0[2] | dest_u256.0[3]) == 0
                && dest_u256.0[0] <= u64::from(u32::MAX)
            {
                let dest = dest_u256.0[0] as usize;
                if is_valid_jumpdest_cached!(vm, dest) {
                    jump_valid_dest!(
                        CANCEL_MODE,
                        vm,
                        code_ptr,
                        ip,
                        dest,
                        gas_rem,
                        10,
                        sp_bytes,
                        sp_bytes + 2 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_pc(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let cur_pc = (ip.offset_from(code_ptr) as u64).wrapping_sub(1);
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                cur_pc,
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_msize(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let len = (*addr_of!((*vm).current_call_frame.memory)).len() as u64;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                len,
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_gas(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    let new_gas = gas_rem - 2;
    if new_gas >= 0 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                new_gas as u64,
            );
            dispatch_next!(vm, code_ptr, ip, new_gas, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_jumpdest(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    unsafe { dispatch_next!(vm, code_ptr, ip, gas_rem - 1, sp_bytes, stack_end, table) }
}

// ============================================================================
// PUSH / DUP / SWAP Handlers
// ============================================================================

#[cfg_attr(target_arch = "x86_64", rustc_align(64))]
extern "rust-preserve-none" fn op_push0(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    if sp_bytes > -STACK_BYTES {
        unsafe {
            let next_op = *ip;
            match next_op {
                // PUSH0 + PUSH0 (+ REVERT for Solidity 0.8.20+ empty `revert()`)
                0x5F if sp_bytes > -(STACK_BYTES - WORD_BYTES) => {
                    let after = *ip.add(1);
                    if after == 0xFD {
                        let new_gas = gas_rem - 4;
                        if new_gas >= 0 {
                            spill_regs(vm, code_ptr, ip.add(2), new_gas, sp_bytes);
                            return TcoExit::Revert;
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    }
                    if !matches!(after, 0x35 | 0x51 | 0x52 | 0x80) {
                        store_u64_uninit(
                            &mut *slot_ptr(stack_end, sp_bytes - WORD_BYTES)
                                .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                            0,
                        );
                        let new_sp = sp_bytes - 2 * WORD_BYTES;
                        store_u64_uninit(
                            &mut *slot_ptr(stack_end, new_sp)
                                .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                            0,
                        );
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip.add(1),
                            gas_rem - 4,
                            new_sp,
                            stack_end,
                            table
                        )
                    }
                }
                // PUSH0 + DUP1 (5 gas, +2 stack; avoids store-to-load stall on pushed 0)
                0x80 if sp_bytes > -(STACK_BYTES - WORD_BYTES) => {
                    store_u64_uninit(
                        &mut *slot_ptr(stack_end, sp_bytes - WORD_BYTES)
                            .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                        0,
                    );
                    let new_sp = sp_bytes - 2 * WORD_BYTES;
                    store_u64_uninit(
                        &mut *slot_ptr(stack_end, new_sp)
                            .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                        0,
                    );
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(1),
                        gas_rem - 5,
                        new_sp,
                        stack_end,
                        table
                    )
                }
                // PUSH0 + MLOAD (5 gas, +1 stack)
                0x51 => {
                    let mem = &*addr_of!((*vm).current_call_frame.memory);
                    if 32 <= mem.len() {
                        let new_sp = sp_bytes - WORD_BYTES;
                        (*slot_ptr(stack_end, new_sp)
                            .cast::<core::mem::MaybeUninit<AlignedWord>>())
                        .write(AlignedWord(mem.load_word_cached(0)));
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip.add(1),
                            gas_rem - 5,
                            new_sp,
                            stack_end,
                            table
                        )
                    }
                }
                // PUSH0 + MSTORE (5 gas, -1 stack; checkpoint gas before mutating memory)
                0x52 if sp_bytes < 0 => {
                    let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                    if 32 <= mem.len() {
                        let new_gas = gas_rem - 5;
                        if new_gas >= 0 {
                            let val = *slot_ptr(stack_end, sp_bytes);
                            mem.store_word_cached(0, val);
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip.add(1),
                                new_gas,
                                sp_bytes + WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    }
                }
                // PUSH0 + CALLDATALOAD (+ PUSH1 0xE0 + SHR for Solidity 0.8.20+ selector load)
                0x35 => {
                    let cd_ptr = *addr_of!((*vm).tco_cache.calldata_ptr);
                    if !cd_ptr.is_null() {
                        let cd_len = *addr_of!((*vm).tco_cache.calldata_len);
                        if sp_bytes > -(STACK_BYTES - WORD_BYTES)
                            && *ip.add(1) == 0x60
                            && *ip.add(2) == 0xE0
                            && *ip.add(3) == 0x1C
                        {
                            let sel = if cd_len == 0 {
                                Some(0u64)
                            } else if cd_len >= 4 {
                                let chunk = cd_ptr.cast::<[u8; 4]>().read_unaligned();
                                Some(u64::from(u32::from_be_bytes(chunk)))
                            } else {
                                None
                            };
                            if let Some(sel) = sel {
                                let new_sp = sp_bytes - WORD_BYTES;
                                store_u64_uninit(
                                    &mut *slot_ptr(stack_end, new_sp)
                                        .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                                    sel,
                                );
                                dispatch_next!(
                                    vm,
                                    code_ptr,
                                    ip.add(4),
                                    gas_rem - 11,
                                    new_sp,
                                    stack_end,
                                    table
                                )
                            }
                        }
                        if let Some(val) = try_load_calldata_word_ptr(cd_ptr, cd_len, 0) {
                            let new_sp = sp_bytes - WORD_BYTES;
                            (*slot_ptr(stack_end, new_sp)
                                .cast::<core::mem::MaybeUninit<AlignedWord>>())
                            .write(AlignedWord(val));
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip.add(1),
                                gas_rem - 5,
                                new_sp,
                                stack_end,
                                table
                            )
                        }
                    }
                }
                // PUSH0 + REVERT (2 gas when size on stack is 0)
                0xFD if sp_bytes < 0 && (*slot_ptr(stack_end, sp_bytes)).is_zero() => {
                    let new_gas = gas_rem - 2;
                    if new_gas >= 0 {
                        spill_regs(vm, code_ptr, ip.add(1), new_gas, sp_bytes + WORD_BYTES);
                        return TcoExit::Revert;
                    }
                    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                }
                _ => {}
            }
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                0,
            );
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                ip.add(1),
                gas_rem - 2,
                new_sp,
                stack_end,
                table,
            )
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

#[cfg_attr(target_arch = "x86_64", rustc_align(64))]
extern "rust-preserve-none" fn op_push1<const CANCEL_MODE: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    if sp_bytes > -STACK_BYTES {
        unsafe {
            let imm = *ip as usize;
            let next_op = *ip.add(1);
            match next_op {
                // PUSH1 + MLOAD (e.g. Solidity free-memory pointer `PUSH1 0x40; MLOAD`)
                0x51 => {
                    let mem = &*addr_of!((*vm).current_call_frame.memory);
                    if imm + 32 <= mem.len() {
                        let new_sp = sp_bytes - WORD_BYTES;
                        (*slot_ptr(stack_end, new_sp)
                            .cast::<core::mem::MaybeUninit<AlignedWord>>())
                        .write(AlignedWord(mem.load_word_cached(imm)));
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip.add(2),
                            gas_rem - 6,
                            new_sp,
                            stack_end,
                            table
                        )
                    }
                }
                // PUSH1 + MSTORE
                0x52 if sp_bytes < 0 => {
                    let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                    if imm + 32 <= mem.len() {
                        let new_gas = gas_rem - 6;
                        if new_gas >= 0 {
                            let val = *slot_ptr(stack_end, sp_bytes);
                            mem.store_word_cached(imm, val);
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip.add(2),
                                new_gas,
                                sp_bytes + WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    }
                }
                // PUSH1 + JUMP (3 + 8 = 11 gas, plus 1 gas fused JUMPDEST)
                0x56 if CANCEL_MODE != CANCEL_CALLBACK && is_valid_jumpdest_cached!(vm, imm) => {
                    jump_valid_dest!(
                        CANCEL_MODE,
                        vm,
                        code_ptr,
                        ip,
                        imm,
                        gas_rem,
                        11,
                        sp_bytes,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + JUMPI (3 + 10 = 13 gas, plus 1 gas fused JUMPDEST on taken branch)
                0x57 if CANCEL_MODE != CANCEL_CALLBACK && sp_bytes < 0 => {
                    if (*slot_ptr(stack_end, sp_bytes)).is_zero() {
                        let new_gas = gas_rem - 13;
                        if new_gas >= 0 {
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip.add(2),
                                new_gas,
                                sp_bytes + WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    } else if is_valid_jumpdest_cached!(vm, imm) {
                        jump_valid_dest!(
                            CANCEL_MODE,
                            vm,
                            code_ptr,
                            ip,
                            imm,
                            gas_rem,
                            13,
                            sp_bytes,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
                // PUSH1 + ADD (in-place limb0 add with carry propagation; peak +1 checked above)
                0x01 if sp_bytes < 0 => {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    let (l0, c0) = top.0.0[0].overflowing_add(imm as u64);
                    top.0.0[0] = l0;
                    if c0 {
                        let (l1, c1) = top.0.0[1].overflowing_add(1);
                        top.0.0[1] = l1;
                        if c1 {
                            let (l2, c2) = top.0.0[2].overflowing_add(1);
                            top.0.0[2] = l2;
                            if c2 {
                                top.0.0[3] = top.0.0[3].wrapping_add(1);
                            }
                        }
                    }
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + SUB: computes `imm - old_top` (wrapping 256-bit)
                0x03 if sp_bytes < 0 => {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    top.0 = sub_u256(U256([imm as u64, 0, 0, 0]), top.0);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + LT: computes `imm < old_top`
                0x10 if sp_bytes < 0 => {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    let res =
                        (top.0.0[1] | top.0.0[2] | top.0.0[3]) != 0 || (imm as u64) < top.0.0[0];
                    store_u64(top, u64::from(res));
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + GT: computes `imm > old_top`
                0x11 if sp_bytes < 0 => {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    let res =
                        (top.0.0[1] | top.0.0[2] | top.0.0[3]) == 0 && (imm as u64) > top.0.0[0];
                    store_u64(top, u64::from(res));
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + EQ: computes `imm == old_top`
                0x14 if sp_bytes < 0 => {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    let res =
                        (top.0.0[1] | top.0.0[2] | top.0.0[3]) == 0 && top.0.0[0] == imm as u64;
                    store_u64(top, u64::from(res));
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + AND: computes `old_top & imm`
                0x16 if sp_bytes < 0 => {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    store_u64(top, top.0.0[0] & (imm as u64));
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + SHL: computes `old_top << imm`
                0x1B if sp_bytes < 0 => {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    store_u256(top, shift_left(&top.0, imm as u8));
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + SHR: computes `old_top >> imm`
                0x1C if sp_bytes < 0 => {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    store_u256(top, shift_right(&top.0, imm as u8, 0));
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + DUP2 (peak +2; avoids store-to-load stall on pushed imm)
                0x81 if sp_in_range(sp_bytes, 1, 2) => {
                    let old_top = *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    store_u64_uninit(
                        &mut *slot_ptr(stack_end, sp_bytes - WORD_BYTES)
                            .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                        imm as u64,
                    );
                    let new_sp = sp_bytes - 2 * WORD_BYTES;
                    (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                        .write(old_top);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        new_sp,
                        stack_end,
                        table
                    )
                }
                // PUSH1 + PUSH1, plus:
                // - Solidity contract prologue `PUSH1 0x80; PUSH1 0x40; MSTORE` (`60 80 60 40 52`)
                //   with cold `0 -> 96` B inline tail-call grow (18 gas) and warm `>= 96` B (9 gas).
                // - Solidity 0.8+ bitmask idiom:
                //   `PUSH1 1; PUSH1 1; PUSH1 k; SHL; SUB; AND` (`top &= (1 << k) - 1`, 6 ops -> 1).
                0x60 if sp_bytes > -(STACK_BYTES - WORD_BYTES) => {
                    if imm == 0x80 && *ip.add(2) == 0x40 && *ip.add(3) == 0x52 {
                        let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                        if mem.is_empty() {
                            become op_prologue_mstore80_grow(
                                vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table,
                            )
                        } else if mem.len() >= 96 {
                            let new_gas = gas_rem - 9;
                            if new_gas >= 0 {
                                mem.store_word_cached(0x40, U256([0x80, 0, 0, 0]));
                                dispatch_next!(
                                    vm,
                                    code_ptr,
                                    ip.add(4),
                                    new_gas,
                                    sp_bytes,
                                    stack_end,
                                    table
                                )
                            }
                            bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                        }
                    }
                    if imm == 1
                        && *ip.add(2) == 1
                        && *ip.add(3) == 0x60
                        && *ip.add(5) == 0x1B
                        && *ip.add(6) == 0x03
                        && *ip.add(7) == 0x16
                        && sp_in_range(sp_bytes, 1, 3)
                    {
                        let k = *ip.add(4);
                        let mask = shift_left(&U256::one(), k).overflowing_sub(U256::one()).0;
                        let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                        *top = AlignedWord(top.0 & mask);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip.add(8),
                            gas_rem - 18,
                            sp_bytes,
                            stack_end,
                            table
                        )
                    }
                    if !matches!(
                        *ip.add(3),
                        0x01 | 0x03 | 0x16 | 0x1B | 0x1C | 0x51 | 0x52 | 0x56 | 0x57 | 0x81
                    ) {
                        let b = u64::from(*ip.add(2));
                        store_u64_uninit(
                            &mut *slot_ptr(stack_end, sp_bytes - WORD_BYTES)
                                .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                            imm as u64,
                        );
                        let new_sp = sp_bytes - 2 * WORD_BYTES;
                        store_u64_uninit(
                            &mut *slot_ptr(stack_end, new_sp)
                                .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                            b,
                        );
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip.add(3),
                            gas_rem - 6,
                            new_sp,
                            stack_end,
                            table
                        )
                    }
                }
                _ => {}
            }
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                imm as u64,
            );
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                ip.add(2),
                gas_rem - 3,
                new_sp,
                stack_end,
                table,
            )
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

/// Tail-called cold-memory grow path for Solidity's `PUSH1 0x80; PUSH1 0x40; MSTORE` prologue
/// when `memory.len() == 0`, keeping `op_push1` completely call-free and prologue-free.
/// Charges `3 (PUSH1) + 3 (PUSH1) + 3 (MSTORE) + 9 (0 -> 96 B memory expansion) = 18` gas.
#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_prologue_mstore80_grow(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const PROLOGUE_COLD_GAS: i64 = 18;
    if gas_rem >= PROLOGUE_COLD_GAS {
        unsafe {
            let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
            if mem.resize_prerounded(96).is_ok() {
                refresh_shared_calldata_ptr(vm, mem.cached_base);
                mem.store_word_cached(0x40, U256([0x80, 0, 0, 0]));
                dispatch_next!(
                    vm,
                    code_ptr,
                    ip.add(4),
                    gas_rem - PROLOGUE_COLD_GAS,
                    sp_bytes,
                    stack_end,
                    table
                )
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cfg_attr(target_arch = "x86_64", rustc_align(64))]
extern "rust-preserve-none" fn op_push2<const CANCEL_MODE: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    if sp_bytes > -STACK_BYTES {
        unsafe {
            let imm = ((*ip as usize) << 8) | (*ip.add(1) as usize);
            let next_op = *ip.add(2);
            match next_op {
                // PUSH2 + JUMP (3 + 8 = 11 gas, plus 1 gas fused JUMPDEST)
                0x56 if CANCEL_MODE != CANCEL_CALLBACK && is_valid_jumpdest_cached!(vm, imm) => {
                    jump_valid_dest!(
                        CANCEL_MODE,
                        vm,
                        code_ptr,
                        ip,
                        imm,
                        gas_rem,
                        11,
                        sp_bytes,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                // PUSH2 + JUMPI (3 + 10 = 13 gas, plus 1 gas fused JUMPDEST on taken branch)
                0x57 if CANCEL_MODE != CANCEL_CALLBACK && sp_bytes < 0 => {
                    if (*slot_ptr(stack_end, sp_bytes)).is_zero() {
                        let new_gas = gas_rem - 13;
                        if new_gas >= 0 {
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip.add(3),
                                new_gas,
                                sp_bytes + WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    } else if is_valid_jumpdest_cached!(vm, imm) {
                        jump_valid_dest!(
                            CANCEL_MODE,
                            vm,
                            code_ptr,
                            ip,
                            imm,
                            gas_rem,
                            13,
                            sp_bytes,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
                _ => {}
            }
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64_uninit(
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>(),
                imm as u64,
            );
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                ip.add(3),
                gas_rem - 3,
                new_sp,
                stack_end,
                table,
            )
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_push<const N: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const {
        assert!(N >= 3 && N <= 32);
        assert!(BYTECODE_PADDING > 32);
    };
    if sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            if N == 20 {
                let raw = ip.cast::<[u8; 20]>().read_unaligned();
                let val = u256_from_20_be(&raw);
                // PUSH20 + AND (Solidity address mask `uint160(x)`).
                if sp_bytes < 0 && *ip.add(20) == 0x16 {
                    let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    *top = AlignedWord(top.0 & val);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(21),
                        gas_rem - 6,
                        sp_bytes,
                        stack_end,
                        table
                    )
                }
                (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                    .write(AlignedWord(val));
                dispatch_next!(
                    vm,
                    code_ptr,
                    ip.add(20),
                    gas_rem - 3,
                    new_sp,
                    stack_end,
                    table
                )
            }
            let slot =
                &mut *slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>();
            if N <= 8 {
                let raw = u64::from_be_bytes(ip.cast::<[u8; 8]>().read_unaligned());
                store_u64_uninit(slot, raw >> 64usize.wrapping_sub(8 * N));
            } else if N <= 16 {
                let l0 = u64::from_be_bytes(
                    ip.add(N.wrapping_sub(8)).cast::<[u8; 8]>().read_unaligned(),
                );
                let l1 = u64::from_be_bytes(ip.cast::<[u8; 8]>().read_unaligned())
                    >> 128usize.wrapping_sub(8 * N);
                slot.write(AlignedWord(U256([l0, l1, 0, 0])));
            } else if N <= 24 {
                let l0 = u64::from_be_bytes(
                    ip.add(N.wrapping_sub(8)).cast::<[u8; 8]>().read_unaligned(),
                );
                let l1 = u64::from_be_bytes(
                    ip.add(N.wrapping_sub(16))
                        .cast::<[u8; 8]>()
                        .read_unaligned(),
                );
                let l2 = u64::from_be_bytes(ip.cast::<[u8; 8]>().read_unaligned())
                    >> 192usize.wrapping_sub(8 * N);
                slot.write(AlignedWord(U256([l0, l1, l2, 0])));
            } else if N < 32 {
                let l0 = u64::from_be_bytes(
                    ip.add(N.wrapping_sub(8)).cast::<[u8; 8]>().read_unaligned(),
                );
                let l1 = u64::from_be_bytes(
                    ip.add(N.wrapping_sub(16))
                        .cast::<[u8; 8]>()
                        .read_unaligned(),
                );
                let l2 = u64::from_be_bytes(
                    ip.add(N.wrapping_sub(24))
                        .cast::<[u8; 8]>()
                        .read_unaligned(),
                );
                let l3 = u64::from_be_bytes(ip.cast::<[u8; 8]>().read_unaligned())
                    >> 256usize.wrapping_sub(8 * N);
                slot.write(AlignedWord(U256([l0, l1, l2, l3])));
            } else {
                let raw = ip.cast::<[u8; 32]>().read_unaligned();
                slot.write(AlignedWord(u256_from_big_endian_const(raw)));
            }
            dispatch_next!(
                vm,
                code_ptr,
                ip.add(N),
                gas_rem - 3,
                new_sp,
                stack_end,
                table
            )
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

#[cfg_attr(target_arch = "x86_64", rustc_align(64))]
extern "rust-preserve-none" fn op_dup<const DEPTH: usize, const CANCEL_MODE: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    let depth_bytes = (DEPTH as isize) * WORD_BYTES;
    if sp_in_range(sp_bytes, DEPTH + 1, 1) {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            if DEPTH == 0 {
                let next_op = *ip;
                if CANCEL_MODE != CANCEL_CALLBACK && sp_bytes > -(STACK_BYTES - WORD_BYTES) {
                    // Superinstruction: DUP1 + PUSH4 <sel> + EQ + PUSH2 <dest> + JUMPI
                    // (Solidity ABI function selector dispatch: 5 ops -> 1, zero stack writes).
                    if next_op == 0x63
                        && *ip.add(5) == 0x14
                        && *ip.add(6) == 0x61
                        && *ip.add(9) == 0x57
                    {
                        let top = (&*slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>()).0;
                        let sel =
                            u32::from_be_bytes([*ip.add(1), *ip.add(2), *ip.add(3), *ip.add(4)])
                                as u64;
                        if (top.0[1] | top.0[2] | top.0[3]) != 0 || top.0[0] != sel {
                            let new_gas = gas_rem - 22;
                            if new_gas >= 0 {
                                dispatch_next!(
                                    vm,
                                    code_ptr,
                                    ip.add(10),
                                    new_gas,
                                    sp_bytes,
                                    stack_end,
                                    table
                                )
                            }
                            bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                        }
                        let dest = ((*ip.add(7) as usize) << 8) | (*ip.add(8) as usize);
                        if is_valid_jumpdest_cached!(vm, dest) {
                            jump_valid_dest!(
                                CANCEL_MODE,
                                vm,
                                code_ptr,
                                ip,
                                dest,
                                gas_rem,
                                22,
                                sp_bytes,
                                sp_bytes,
                                stack_end,
                                table
                            )
                        }
                    } else if next_op == 0x15 {
                        // Superinstruction: DUP1 + ISZERO + PUSH1/PUSH2 + JUMPI (null/zero guard:
                        // 4 ops -> 1, zero stack writes, peak depth `d + 2 <= 1024` guarded above).
                        let push_op = *ip.add(1);
                        if push_op == 0x61 && *ip.add(4) == 0x57 {
                            let is_zero = (*slot_ptr(stack_end, sp_bytes)).is_zero();
                            if !is_zero {
                                let new_gas = gas_rem - 19;
                                if new_gas >= 0 {
                                    dispatch_next!(
                                        vm,
                                        code_ptr,
                                        ip.add(5),
                                        new_gas,
                                        sp_bytes,
                                        stack_end,
                                        table
                                    )
                                }
                                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                            }
                            let dest = ((*ip.add(2) as usize) << 8) | (*ip.add(3) as usize);
                            if is_valid_jumpdest_cached!(vm, dest) {
                                jump_valid_dest!(
                                    CANCEL_MODE,
                                    vm,
                                    code_ptr,
                                    ip,
                                    dest,
                                    gas_rem,
                                    19,
                                    sp_bytes,
                                    sp_bytes,
                                    stack_end,
                                    table
                                )
                            }
                        } else if push_op == 0x60 && *ip.add(3) == 0x57 {
                            let is_zero = (*slot_ptr(stack_end, sp_bytes)).is_zero();
                            if !is_zero {
                                let new_gas = gas_rem - 19;
                                if new_gas >= 0 {
                                    dispatch_next!(
                                        vm,
                                        code_ptr,
                                        ip.add(4),
                                        new_gas,
                                        sp_bytes,
                                        stack_end,
                                        table
                                    )
                                }
                                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                            }
                            let dest = *ip.add(2) as usize;
                            if is_valid_jumpdest_cached!(vm, dest) {
                                jump_valid_dest!(
                                    CANCEL_MODE,
                                    vm,
                                    code_ptr,
                                    ip,
                                    dest,
                                    gas_rem,
                                    19,
                                    sp_bytes,
                                    sp_bytes,
                                    stack_end,
                                    table
                                )
                            }
                        }
                    }
                }
                let val = *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                    .write(val);
                let next_handler = *table.add(usize::from(next_op));
                become (next_handler.0)(
                    vm,
                    code_ptr,
                    ip.add(1),
                    gas_rem - 3,
                    new_sp,
                    stack_end,
                    table,
                )
            }
            if DEPTH == 1 {
                let next_op = *ip;
                // DUP2 + SWAP1 fusion
                if next_op == 0x90 {
                    let top = *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    let second = *slot_ptr(stack_end, sp_bytes + WORD_BYTES).cast::<AlignedWord>();
                    (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                        .write(top);
                    *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>() = second;
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(1),
                        gas_rem - 6,
                        new_sp,
                        stack_end,
                        table
                    )
                }
                let val = *slot_ptr(stack_end, sp_bytes + WORD_BYTES).cast::<AlignedWord>();
                (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>())
                    .write(val);
                let next_handler = *table.add(usize::from(next_op));
                become (next_handler.0)(
                    vm,
                    code_ptr,
                    ip.add(1),
                    gas_rem - 3,
                    new_sp,
                    stack_end,
                    table,
                )
            }
            let val = *slot_ptr(stack_end, sp_bytes + depth_bytes).cast::<AlignedWord>();
            (*slot_ptr(stack_end, new_sp).cast::<core::mem::MaybeUninit<AlignedWord>>()).write(val);
            dispatch_next!(vm, code_ptr, ip, gas_rem - 3, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

#[cfg_attr(target_arch = "x86_64", rustc_align(64))]
extern "rust-preserve-none" fn op_swap1<const CANCEL_MODE: u8>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    if sp_bytes < -WORD_BYTES {
        unsafe {
            let next_op = *ip;
            match next_op {
                // SWAP1 + POP (+ JUMP)
                0x50 => {
                    if CANCEL_MODE != CANCEL_CALLBACK && *ip.add(1) == 0x56 {
                        let dest_u256 = *slot_ptr(stack_end, sp_bytes);
                        if (dest_u256.0[1] | dest_u256.0[2] | dest_u256.0[3]) == 0
                            && dest_u256.0[0] <= u64::from(u32::MAX)
                        {
                            let dest = dest_u256.0[0] as usize;
                            if is_valid_jumpdest_cached!(vm, dest) {
                                jump_valid_dest!(
                                    CANCEL_MODE,
                                    vm,
                                    code_ptr,
                                    ip,
                                    dest,
                                    gas_rem,
                                    13,
                                    sp_bytes,
                                    sp_bytes + 2 * WORD_BYTES,
                                    stack_end,
                                    table
                                )
                            }
                        }
                    }
                    let top = *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                    let new_sp = sp_bytes + WORD_BYTES;
                    *slot_ptr(stack_end, new_sp).cast::<AlignedWord>() = top;
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(1),
                        gas_rem - 5,
                        new_sp,
                        stack_end,
                        table
                    )
                }
                // SWAP1 + JUMP (Solidity internal function return with value)
                0x56 if CANCEL_MODE != CANCEL_CALLBACK => {
                    let dest_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
                    if (dest_u256.0[1] | dest_u256.0[2] | dest_u256.0[3]) == 0
                        && dest_u256.0[0] <= u64::from(u32::MAX)
                    {
                        let dest = dest_u256.0[0] as usize;
                        if is_valid_jumpdest_cached!(vm, dest) {
                            jump_valid_dest!(
                                CANCEL_MODE,
                                vm,
                                code_ptr,
                                ip,
                                dest,
                                gas_rem,
                                11,
                                sp_bytes,
                                sp_bytes + WORD_BYTES,
                                stack_end,
                                table,
                                {
                                    let top = *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                                    *slot_ptr(stack_end, sp_bytes + WORD_BYTES)
                                        .cast::<AlignedWord>() = top;
                                }
                            )
                        }
                    }
                }
                // SWAP1 + PUSH1
                0x60 if sp_bytes > -STACK_BYTES => {
                    swap_aligned_slots!(
                        slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>(),
                        slot_ptr(stack_end, sp_bytes + WORD_BYTES).cast::<AlignedWord>()
                    );
                    let new_sp = sp_bytes - WORD_BYTES;
                    store_u64_uninit(
                        &mut *slot_ptr(stack_end, new_sp)
                            .cast::<core::mem::MaybeUninit<AlignedWord>>(),
                        u64::from(*ip.add(1)),
                    );
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip.add(2),
                        gas_rem - 6,
                        new_sp,
                        stack_end,
                        table
                    )
                }
                _ => {}
            }
            swap_aligned_slots!(
                slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>(),
                slot_ptr(stack_end, sp_bytes + WORD_BYTES).cast::<AlignedWord>()
            );
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                ip.add(1),
                gas_rem - 3,
                sp_bytes,
                stack_end,
                table,
            )
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

#[cfg_attr(target_arch = "x86_64", rustc_align(64))]
extern "rust-preserve-none" fn op_swap<const DEPTH: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    let depth_bytes = (DEPTH as isize) * WORD_BYTES;
    if sp_bytes < -depth_bytes {
        unsafe {
            if DEPTH == 2 {
                let next_op = *ip;
                match next_op {
                    // SWAP2 + POP (+ POP): [a, b, c, ...] -> [b, a, ...] or [a, ...]
                    0x50 => {
                        let a = *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                        *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES).cast::<AlignedWord>() = a;
                        if *ip.add(1) == 0x50 {
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip.add(2),
                                gas_rem - 7,
                                sp_bytes + 2 * WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip.add(1),
                            gas_rem - 5,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                    // SWAP2 + SWAP1: 3-way rotate [a, b, c, ...] -> [b, c, a, ...]
                    0x90 => {
                        let a = *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
                        let b = *slot_ptr(stack_end, sp_bytes + WORD_BYTES).cast::<AlignedWord>();
                        let c =
                            *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES).cast::<AlignedWord>();
                        *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>() = b;
                        *slot_ptr(stack_end, sp_bytes + WORD_BYTES).cast::<AlignedWord>() = c;
                        *slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES).cast::<AlignedWord>() = a;
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip.add(1),
                            gas_rem - 6,
                            sp_bytes,
                            stack_end,
                            table
                        )
                    }
                    _ => {}
                }
                swap_aligned_slots!(
                    slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>(),
                    slot_ptr(stack_end, sp_bytes + 2 * WORD_BYTES).cast::<AlignedWord>()
                );
                let next_handler = *table.add(usize::from(next_op));
                become (next_handler.0)(
                    vm,
                    code_ptr,
                    ip.add(1),
                    gas_rem - 3,
                    sp_bytes,
                    stack_end,
                    table,
                )
            }
            swap_aligned_slots!(
                slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>(),
                slot_ptr(stack_end, sp_bytes + depth_bytes).cast::<AlignedWord>()
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 3, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// Keccak256 / Storage / Transient Storage / Return & Revert Handlers
// ============================================================================

#[inline(never)]
unsafe fn keccak_native_in_bounds(ptr: *const u8, len: usize) -> U256 {
    unsafe {
        if len == 64 {
            let input = &*ptr.cast::<[u8; 64]>();
            crate::hash_memo::keccak64(input, |b| ethrex_crypto::keccak::keccak_hash(b)).0
        } else {
            let slice = core::slice::from_raw_parts(ptr, len);
            u256_from_big_endian_const(ethrex_crypto::keccak::keccak_hash(slice))
        }
    }
}

extern "rust-preserve-none" fn op_keccak256(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if sp_bytes < -WORD_BYTES {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            let len_slot = &mut *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let len_u256 = *len_slot;
            if len_u256.is_zero() {
                const STATIC_COST: i64 = gas_cost::KECCAK25_STATIC as i64;
                if gas_rem >= STATIC_COST {
                    *len_slot = EMPTY_KECCAK_U256;
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip,
                        gas_rem - STATIC_COST,
                        sp_bytes + WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
            if *addr_of!((*vm).tco_cache.is_native_keccak)
                && (offset_u256.0[1] | offset_u256.0[2] | offset_u256.0[3]) == 0
                && (len_u256.0[1] | len_u256.0[2] | len_u256.0[3]) == 0
            {
                let off = offset_u256.0[0];
                let len = len_u256.0[0];
                if off <= u64::from(u32::MAX) && len <= u64::from(u32::MAX) {
                    let mem = &*addr_of!((*vm).current_call_frame.memory);
                    let mem_len = mem.len() as u64;
                    if off.checked_add(len).is_some_and(|end| end <= mem_len) {
                        let words = len.div_ceil(32);
                        let cost = (gas_cost::KECCAK25_STATIC
                            + gas_cost::KECCAK25_DYNAMIC_BASE * words)
                            as i64;
                        if gas_rem >= cost {
                            *len_slot = keccak_native_in_bounds(
                                mem.cached_base.add(off as usize),
                                len as usize,
                            );
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip,
                                gas_rem - cost,
                                sp_bytes + WORD_BYTES,
                                stack_end,
                                table
                            )
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    }
                    become op_keccak256_grow(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_keccak256_grow(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 0 {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            let len_slot = &mut *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let len_u256 = *len_slot;
            if let Ok((len, offset)) = size_offset_to_usize(len_u256, offset_u256)
                && let Ok(new_size) = calculate_memory_size(offset, len)
            {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if let Ok(cost) = gas_cost::keccak256(new_size, mem.len(), len)
                    && cost <= gas_rem as u64
                {
                    let new_gas = gas_rem - (cost as i64);
                    if mem.resize_prerounded(new_size).is_ok() {
                        refresh_shared_calldata_ptr(vm, mem.cached_base);
                        *len_slot = keccak_native_in_bounds(mem.cached_base.add(offset), len);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            new_gas,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

const STORAGE_OK: u8 = 0;
const STORAGE_BAIL: u8 = 1;
const STORAGE_PENDING_ERROR: u8 = 2;
const STORAGE_MEMORY_BORROWED: u8 = 3;

#[repr(C)]
struct StorageInChainResult {
    gas_rem: i64,
    status: u8,
}

impl StorageInChainResult {
    #[inline(always)]
    const fn ok(gas_rem: i64) -> Self {
        Self {
            gas_rem,
            status: STORAGE_OK,
        }
    }

    #[inline(always)]
    const fn bail() -> Self {
        Self {
            gas_rem: 0,
            status: STORAGE_BAIL,
        }
    }

    #[inline(always)]
    const fn pending_error(gas_rem: i64) -> Self {
        Self {
            gas_rem,
            status: STORAGE_PENDING_ERROR,
        }
    }

    #[inline(always)]
    const fn memory_borrowed() -> Self {
        Self {
            gas_rem: 0,
            status: STORAGE_MEMORY_BORROWED,
        }
    }
}

enum NonResidentResolve {
    Value(U256),
    DbError(InternalError),
    MemoryBorrowed,
}

/// Resolves a non-resident storage slot across the backing `Database` host callback while
/// preserving BOTH the exact pre-instruction register checkpoint (for panic-unwind recovery on
/// `VM::run_execution` / `VM::run_dispatch_tco`) AND the host-callback memory/calldata refresh
/// contract (mirroring `check_cancelled_cold`).
#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "cold host-callback boundary needs pre-instruction register state to spill a resumable checkpoint"
)]
unsafe fn resolve_non_resident_with_callback_guard(
    vm: *mut VM<'_>,
    db_ptr: *mut crate::db::gen_db::GeneralizedDatabase,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    to: Address,
    key: H256,
) -> NonResidentResolve {
    struct DbCallbackCleanupGuard<'a>(*mut VM<'a>);
    impl Drop for DbCallbackCleanupGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                // Zero-allocation refresh during Drop (safe on panic unwind).
                (*addr_of_mut!((*self.0).current_call_frame.memory)).refresh_cached_base_no_alloc();
                (*addr_of_mut!((*self.0).tco_cache)).clear_calldata();
            }
        }
    }
    unsafe {
        // SAFETY: Clear `cached_to_account` and `last_slot_ptr` before temporarily reborrowing
        // `&mut *db_ptr` for non-resident storage resolution; the 4-entry pure-value cache in
        // `tco_cache.slots` remains valid because no existing slot entry is modified or removed.
        (*addr_of_mut!((*vm).tco_cache)).clear_account_and_last_slot_ptr();

        // Spill the exact pre-instruction checkpoint (`pc = ip - 1`, pre-op `gas_rem`, pre-op
        // `sp_bytes`) BEFORE invoking the host `Database` callback so catching a panic around
        // `run_dispatch_tco()` / `run_execution()` leaves a consistent, resumable frame.
        let resolved = {
            let _guard = DbCallbackCleanupGuard(vm);
            spill_regs(vm, code_ptr, ip.sub(1), gas_rem, sp_bytes);
            (*db_ptr).resolve_non_resident_storage_value(to, key)
        };

        // Outside Drop: verify the backing memory buffer is not still actively borrowed by the
        // callback, refresh `cached_base`, and re-derive `calldata_ptr` with matching provenance.
        let refresh_res =
            (*addr_of_mut!((*vm).current_call_frame.memory)).refresh_cached_base_with_buf_ptr();
        let val = match resolved {
            Ok(v) => v,
            Err(err) => return NonResidentResolve::DbError(err),
        };
        let Ok((raw_buf_ptr, buf_len)) = refresh_res else {
            return NonResidentResolve::MemoryBorrowed;
        };
        init_calldata_cache(
            &mut *addr_of_mut!((*vm).tco_cache),
            &*addr_of!((*vm).current_call_frame.calldata),
            &*addr_of!((*vm).current_call_frame.memory),
            raw_buf_ptr,
            buf_len,
        );
        NonResidentResolve::Value(val)
    }
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "cold non-resident SLOAD continuation forwards pre-instruction registers for panic recovery"
)]
unsafe fn sload_non_resident_cold(
    vm: *mut VM<'_>,
    db_ptr: *mut crate::db::gen_db::GeneralizedDatabase,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    to: Address,
    slot_u256: U256,
    key: H256,
    top_ptr: *mut U256,
) -> StorageInChainResult {
    unsafe {
        let pre_warmed = *addr_of!((*vm).tco_cache.has_access_list_slots)
            && (*addr_of!((*vm).substate.accessed_storage_slots))
                .get(&(to, key))
                .is_some_and(|s| s.warm);
        let cost = if pre_warmed {
            gas_cost::SLOAD_WARM_DYNAMIC as i64
        } else {
            *addr_of!((*vm).tco_cache.cold_sload_cost)
        };
        if gas_rem < cost {
            return StorageInChainResult::bail();
        }
        let new_gas = gas_rem - cost;

        let val = match resolve_non_resident_with_callback_guard(
            vm, db_ptr, code_ptr, ip, gas_rem, sp_bytes, to, key,
        ) {
            NonResidentResolve::Value(v) => v,
            NonResidentResolve::DbError(err) => {
                // Record to BAL AFTER gas check passes per EIP-7928 (matches `OpSLoadHandler`).
                if let Some(recorder) = (*addr_of_mut!((*db_ptr).bal_recorder)).as_mut() {
                    recorder.record_storage_read(to, slot_u256);
                }
                *addr_of_mut!((*vm).tco_cache.pending_error) = Some(VMError::from(err));
                return StorageInChainResult::pending_error(new_gas);
            }
            NonResidentResolve::MemoryBorrowed => {
                return StorageInChainResult::memory_borrowed();
            }
        };

        // Record to BAL AFTER gas check passes per EIP-7928 (matches `OpSLoadHandler`).
        if let Some(recorder) = (*addr_of_mut!((*db_ptr).bal_recorder)).as_mut() {
            recorder.record_storage_read(to, slot_u256);
        }

        let tx_epoch = *addr_of!((*vm).tco_cache.tx_epoch);
        let mut read_recorded = false;
        if *addr_of!((*vm).tco_cache.has_tx_reads)
            && !*addr_of!((*db_ptr).reads_paused)
            && let Some(reads) = (*addr_of_mut!((*db_ptr).tx_reads)).as_mut()
        {
            reads.slots.entry((to, key)).or_insert(val);
            read_recorded = true;
        }

        let Some(acc) = (*addr_of_mut!((*db_ptr).current_accounts_state)).get_mut(&to) else {
            *addr_of_mut!((*vm).tco_cache.pending_error) =
                Some(VMError::from(InternalError::AccountNotFound));
            return StorageInChainResult::pending_error(new_gas);
        };
        let acc_ptr = core::ptr::from_mut(acc);
        ensure_storage_map(
            &mut *addr_of_mut!((*acc_ptr).storage.entries),
            &mut *addr_of_mut!((*db_ptr).storage_map_pool),
        );
        let entry = (*addr_of_mut!((*acc_ptr).storage.entries))
            .entry(key)
            .or_insert_with(|| SlotEntry::new_warm(val, tx_epoch, read_recorded));
        let slot_ptr = core::ptr::from_mut(entry);

        if !pre_warmed && !(*addr_of!((*vm).substate.checkpoints)).is_empty() {
            (*addr_of_mut!((*vm).substate.journal))
                .push(SubstateJournalEntry::AccessedSlot(to, key));
        }

        *addr_of_mut!((*vm).tco_cache.cached_to_account) = acc_ptr;
        (*addr_of_mut!((*vm).tco_cache)).insert_slot(slot_u256, val, slot_ptr);
        *top_ptr = val;
        StorageInChainResult::ok(new_gas)
    }
}

#[inline(never)]
unsafe fn sload_lookup_in_chain(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    top_ptr: *mut U256,
) -> StorageInChainResult {
    unsafe {
        // SAFETY: Clear cached slot pointer before re-borrowing `account.storage.entries`
        // (see `TcoSlotCache` invariants).
        (*addr_of_mut!((*vm).tco_cache)).clear_last_slot();

        let slot_u256 = *top_ptr;
        let to = *addr_of!((*vm).current_call_frame.to);
        let key = u256_to_h256(slot_u256);

        // SAFETY: `db_ptr` is the sole DB root pointer active during this TCO chain; all DB
        // accesses project disjoint fields from `db_ptr`.
        let db_ptr = *addr_of!((*vm).tco_cache.db_ptr);
        let mut acc_ptr = *addr_of!((*vm).tco_cache.cached_to_account);
        if acc_ptr.is_null() {
            let Some(acc) = (*addr_of_mut!((*db_ptr).current_accounts_state)).get_mut(&to) else {
                return StorageInChainResult::bail();
            };
            acc_ptr = core::ptr::from_mut(acc);
            *addr_of_mut!((*vm).tco_cache.cached_to_account) = acc_ptr;
        }

        // Single hash probe into unified per-account `SlotEntry` table handles warm and
        // cold-in-tx resident slots; misses fall into the cold non-resident direct continuation.
        let Some(entry) = (*addr_of_mut!((*acc_ptr).storage.entries)).get_mut(&key) else {
            return sload_non_resident_cold(
                vm, db_ptr, code_ptr, ip, gas_rem, sp_bytes, to, slot_u256, key, top_ptr,
            );
        };
        let tx_epoch = *addr_of!((*vm).tco_cache.tx_epoch);
        let is_warm = entry.is_warm(tx_epoch);

        let (cost, journal_warm) = if is_warm {
            (gas_cost::SLOAD_WARM_DYNAMIC as i64, false)
        } else {
            let pre_warmed = *addr_of!((*vm).tco_cache.has_access_list_slots)
                && (*addr_of!((*vm).substate.accessed_storage_slots))
                    .get(&(to, key))
                    .is_some_and(|s| s.warm);
            if pre_warmed {
                (gas_cost::SLOAD_WARM_DYNAMIC as i64, false)
            } else {
                (*addr_of!((*vm).tco_cache.cold_sload_cost), true)
            }
        };

        if gas_rem < cost {
            return StorageInChainResult::bail();
        }

        if !is_warm {
            entry.sync_epoch(tx_epoch);
            entry.flags |= SLOT_FLAG_WARM;
            if journal_warm && !(*addr_of!((*vm).substate.checkpoints)).is_empty() {
                (*addr_of_mut!((*vm).substate.journal))
                    .push(SubstateJournalEntry::AccessedSlot(to, key));
            }
        }

        let val = entry.current;
        let slot_ptr = core::ptr::from_mut(entry);

        if let Some(recorder) = (*addr_of_mut!((*db_ptr).bal_recorder)).as_mut() {
            recorder.record_storage_read(to, slot_u256);
        }
        if *addr_of!((*vm).tco_cache.has_tx_reads)
            && ((*slot_ptr).flags & SLOT_FLAG_READ_RECORDED) == 0
            && !*addr_of!((*db_ptr).reads_paused)
            && let Some(reads) = (*addr_of_mut!((*db_ptr).tx_reads)).as_mut()
        {
            reads.slots.entry((to, key)).or_insert(val);
            (*slot_ptr).flags |= SLOT_FLAG_READ_RECORDED;
        }

        (*addr_of_mut!((*vm).tco_cache)).insert_slot(slot_u256, val, slot_ptr);
        *top_ptr = val;

        StorageInChainResult::ok(gas_rem - cost)
    }
}

extern "rust-preserve-none" fn op_sload(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::SLOAD_WARM_DYNAMIC as i64;
    if gas_rem >= COST && sp_bytes < 0 {
        unsafe {
            let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
            if let Some(val) = (*addr_of!((*vm).tco_cache)).lookup_slot_value(&top.0) {
                top.0 = val;
                dispatch_next!(vm, code_ptr, ip, gas_rem - COST, sp_bytes, stack_end, table)
            }
            become op_sload_warm_miss(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[inline(never)]
extern "rust-preserve-none" fn op_sload_warm_miss(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    unsafe {
        let top_ptr = slot_ptr(stack_end, sp_bytes);
        let res = sload_lookup_in_chain(vm, code_ptr, ip, gas_rem, sp_bytes, top_ptr);
        if res.status == STORAGE_OK {
            dispatch_next!(vm, code_ptr, ip, res.gas_rem, sp_bytes, stack_end, table)
        }
        if res.status == STORAGE_PENDING_ERROR {
            spill_regs(vm, code_ptr, ip, res.gas_rem, sp_bytes);
            return TcoExit::PendingError;
        }
        if res.status == STORAGE_MEMORY_BORROWED {
            return TcoExit::MemoryBorrowed;
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

enum SstoreNonResidentInsert {
    Inserted(*mut crate::account::LevmAccount, *mut SlotEntry),
    PendingError,
    MemoryBorrowed,
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "cold non-resident SSTORE insert forwards pre-instruction registers for panic recovery"
)]
unsafe fn sstore_non_resident_insert(
    vm: *mut VM<'_>,
    db_ptr: *mut crate::db::gen_db::GeneralizedDatabase,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    to: Address,
    key: H256,
) -> SstoreNonResidentInsert {
    unsafe {
        let val = match resolve_non_resident_with_callback_guard(
            vm, db_ptr, code_ptr, ip, gas_rem, sp_bytes, to, key,
        ) {
            NonResidentResolve::Value(v) => v,
            NonResidentResolve::DbError(err) => {
                *addr_of_mut!((*vm).tco_cache.pending_error) = Some(VMError::from(err));
                return SstoreNonResidentInsert::PendingError;
            }
            NonResidentResolve::MemoryBorrowed => {
                return SstoreNonResidentInsert::MemoryBorrowed;
            }
        };

        let Some(acc) = (*addr_of_mut!((*db_ptr).current_accounts_state)).get_mut(&to) else {
            *addr_of_mut!((*vm).tco_cache.pending_error) =
                Some(VMError::from(InternalError::AccountNotFound));
            return SstoreNonResidentInsert::PendingError;
        };
        let acc_ptr = core::ptr::from_mut(acc);
        ensure_storage_map(
            &mut *addr_of_mut!((*acc_ptr).storage.entries),
            &mut *addr_of_mut!((*db_ptr).storage_map_pool),
        );
        // Insert an unflagged baseline `SlotEntry::new(val)` so if the caller subsequently bails
        // on OOG/overflow, `OpSStoreHandler` hits the resident path without re-querying the DB.
        let entry = (*addr_of_mut!((*acc_ptr).storage.entries))
            .entry(key)
            .or_insert_with(|| SlotEntry::new(val));
        let slot_ptr = core::ptr::from_mut(entry);
        *addr_of_mut!((*vm).tco_cache.cached_to_account) = acc_ptr;
        SstoreNonResidentInsert::Inserted(acc_ptr, slot_ptr)
    }
}

#[inline(never)]
unsafe fn sstore_in_chain_pre_amsterdam(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    top_ptr: *const U256,
) -> StorageInChainResult {
    unsafe {
        let slot_u256 = *top_ptr;
        let value = *top_ptr.add(1);
        let to = *addr_of!((*vm).current_call_frame.to);
        // SAFETY: `db_ptr` is the sole DB root pointer active during this TCO chain.
        let db_ptr = *addr_of!((*vm).tco_cache.db_ptr);
        let tx_epoch = *addr_of!((*vm).tco_cache.tx_epoch);

        let matched_last_ptr = (*addr_of!((*vm).tco_cache)).match_last_slot(slot_u256);
        let hit_cache = matched_last_ptr.is_some();

        // SAFETY: By `TcoSlotCache`'s coupled slot-cache invariant, a `Some(last_ptr)` match
        // guarantees `cached_to_account` is non-null and points to the matching live `LevmAccount`
        // for `(to, slot_u256)`, and `*last_ptr` is already warm & recorded for `tx_epoch`.
        let (acc_ptr, slot_ptr, key_opt, is_warm_entry) = if let Some(last_ptr) = matched_last_ptr {
            (
                *addr_of!((*vm).tco_cache.cached_to_account),
                last_ptr,
                None,
                true,
            )
        } else {
            (*addr_of_mut!((*vm).tco_cache)).clear_last_slot();

            let key = u256_to_h256(slot_u256);
            let mut acc_ptr = *addr_of!((*vm).tco_cache.cached_to_account);
            if acc_ptr.is_null() {
                let Some(acc) = (*addr_of_mut!((*db_ptr).current_accounts_state)).get_mut(&to)
                else {
                    return StorageInChainResult::bail();
                };
                acc_ptr = core::ptr::from_mut(acc);
                *addr_of_mut!((*vm).tco_cache.cached_to_account) = acc_ptr;
            }

            if let Some(entry) = (*addr_of_mut!((*acc_ptr).storage.entries)).get_mut(&key) {
                let is_warm_entry = entry.is_warm(tx_epoch);
                (
                    acc_ptr,
                    core::ptr::from_mut(entry),
                    Some(key),
                    is_warm_entry,
                )
            } else {
                if (*addr_of!((*vm).substate.tx_originals)).len() >= u32::MAX as usize {
                    return StorageInChainResult::bail();
                }
                match sstore_non_resident_insert(
                    vm, db_ptr, code_ptr, ip, gas_rem, sp_bytes, to, key,
                ) {
                    SstoreNonResidentInsert::Inserted(acc_ptr, slot_ptr) => {
                        (acc_ptr, slot_ptr, Some(key), false)
                    }
                    SstoreNonResidentInsert::PendingError => {
                        return StorageInChainResult::pending_error(gas_rem);
                    }
                    SstoreNonResidentInsert::MemoryBorrowed => {
                        return StorageInChainResult::memory_borrowed();
                    }
                }
            }
        };

        let (was_cold, pre_warmed) = if is_warm_entry {
            (false, false)
        } else {
            let key = key_opt.unwrap_or_else(|| u256_to_h256(slot_u256));
            let pre_warmed = *addr_of!((*vm).tco_cache.has_access_list_slots)
                && (*addr_of!((*vm).substate.accessed_storage_slots))
                    .get(&(to, key))
                    .is_some_and(|s| s.warm);
            (!pre_warmed, pre_warmed)
        };

        let current_value = (*slot_ptr).current;
        let has_original = (*slot_ptr).has_original(tx_epoch);
        let original_value = if has_original {
            let idx = (*slot_ptr).original_idx as usize;
            let Some(&orig) = (&*addr_of!((*vm).substate.tx_originals)).get(idx) else {
                return StorageInChainResult::bail();
            };
            orig
        } else {
            if (*addr_of!((*vm).substate.tx_originals)).len() >= u32::MAX as usize {
                return StorageInChainResult::bail();
            }
            current_value
        };

        // Pre-Amsterdam SSTORE gas cost (EIP-2200 + EIP-2929, warm or cold resident).
        let mut cost: i64 = if value == current_value {
            gas_cost::SSTORE_DEFAULT_DYNAMIC as i64
        } else if current_value == original_value {
            if original_value.is_zero() {
                gas_cost::SSTORE_STORAGE_CREATION as i64
            } else {
                gas_cost::SSTORE_STORAGE_MODIFICATION as i64
            }
        } else {
            gas_cost::SSTORE_DEFAULT_DYNAMIC as i64
        };
        if was_cold {
            cost += gas_cost::SLOAD_COLD_DYNAMIC as i64;
        }

        if gas_rem < cost {
            return StorageInChainResult::bail();
        }

        // Compute refund before mutating any state so any overflow/underflow bails cleanly.
        let new_refunded = if value != current_value {
            const REMOVE_SLOT_COST: i64 = 4800;
            const RESTORE_EMPTY_SLOT_COST: i64 = 19900;
            const RESTORE_SLOT_COST: i64 = 2800;
            let mut delta = 0i64;
            if current_value == original_value {
                if !original_value.is_zero() && value.is_zero() {
                    delta += REMOVE_SLOT_COST;
                }
            } else {
                if !original_value.is_zero() {
                    if current_value.is_zero() {
                        delta -= REMOVE_SLOT_COST;
                    } else if value.is_zero() {
                        delta += REMOVE_SLOT_COST;
                    }
                }
                if value == original_value {
                    if original_value.is_zero() {
                        delta += RESTORE_EMPTY_SLOT_COST;
                    } else {
                        delta += RESTORE_SLOT_COST;
                    }
                }
            }
            let Some(refunded) = (*addr_of!((*vm).substate.refunded_gas)).checked_add_signed(delta)
            else {
                return StorageInChainResult::bail();
            };
            refunded
        } else {
            0
        };

        // --- Infallible commit phase ---
        if !is_warm_entry {
            (*slot_ptr).sync_epoch(tx_epoch);
            (*slot_ptr).flags |= SLOT_FLAG_WARM;
            if !pre_warmed && !(*addr_of!((*vm).substate.checkpoints)).is_empty() {
                let key = key_opt.unwrap_or_else(|| u256_to_h256(slot_u256));
                (*addr_of_mut!((*vm).substate.journal))
                    .push(SubstateJournalEntry::AccessedSlot(to, key));
            }
        }
        if !has_original {
            let originals = &mut *addr_of_mut!((*vm).substate.tx_originals);
            let idx = originals.len() as u32;
            originals.push(original_value);
            (*slot_ptr).sync_epoch(tx_epoch);
            (*slot_ptr).original_idx = idx;
            (*slot_ptr).flags |= SLOT_FLAG_HAS_ORIGINAL;
            if !(*addr_of!((*vm).substate.checkpoints)).is_empty() {
                let key = key_opt.unwrap_or_else(|| u256_to_h256(slot_u256));
                (*addr_of_mut!((*vm).substate.journal))
                    .push(SubstateJournalEntry::SlotOriginal(to, key));
            }
        }

        if !hit_cache {
            let key = key_opt.unwrap_or_else(|| u256_to_h256(slot_u256));
            if *addr_of!((*vm).tco_cache.has_tx_reads)
                && ((*slot_ptr).flags & SLOT_FLAG_READ_RECORDED) == 0
                && !*addr_of!((*db_ptr).reads_paused)
                && let Some(reads) = (*addr_of_mut!((*db_ptr).tx_reads)).as_mut()
            {
                reads.slots.entry((to, key)).or_insert(current_value);
                (*slot_ptr).flags |= SLOT_FLAG_READ_RECORDED;
            }
            if let Some(recorder) = (*addr_of_mut!((*db_ptr).bal_recorder)).as_mut() {
                recorder.record_storage_read(to, slot_u256);
            }
        }

        if value != current_value {
            let key = key_opt.unwrap_or_else(|| u256_to_h256(slot_u256));
            *addr_of_mut!((*vm).substate.refunded_gas) = new_refunded;
            (*addr_of_mut!((*vm).state_journal)).record_slot_with_entry(
                to,
                key,
                current_value,
                &mut (*slot_ptr).journal_epoch,
            );

            if let Some(recorder) = (*addr_of_mut!((*db_ptr).bal_recorder)).as_mut() {
                recorder.capture_pre_storage(to, slot_u256, current_value);
                recorder.record_storage_write(to, slot_u256, value);
            }
            if let Some(touched) = (*addr_of_mut!((*db_ptr).tx_touched)).as_mut() {
                if touched.slots.last() != Some(&(to, key)) {
                    touched.slots.push((to, key));
                }
                if touched.accounts.last() != Some(&to) {
                    touched.accounts.push(to);
                }
            }
            if let Some(tracker) = (*addr_of_mut!((*db_ptr).accessed_accounts)).as_mut() {
                tracker.insert(to);
            }
            let info_ptr = addr_of!((*acc_ptr).info);
            let status_ptr = addr_of_mut!((*acc_ptr).status);
            let has_storage = *addr_of!((*acc_ptr).has_storage);
            let exists_ptr = addr_of_mut!((*acc_ptr).exists);
            if *addr_of!((*vm).tco_cache.has_tx_reads)
                && !*addr_of!((*db_ptr).reads_paused)
                && let Some(reads) = (*addr_of_mut!((*db_ptr).tx_reads)).as_mut()
            {
                reads.accounts.entry(to).or_insert_with(|| AccountSnapshot {
                    info: (*info_ptr).clone(),
                    status: (*status_ptr).clone(),
                    has_storage,
                    exists: *exists_ptr,
                });
            }
            if *status_ptr == AccountStatus::Unmodified {
                (*addr_of_mut!((*db_ptr).dirty_accounts)).push(to);
            }
            (*addr_of_mut!((*vm).state_journal)).record_account_parts(
                to,
                &*info_ptr,
                &*status_ptr,
                has_storage,
                *exists_ptr,
            );
            if *status_ptr == AccountStatus::Unmodified {
                *status_ptr = AccountStatus::Modified;
            } else if *status_ptr == AccountStatus::Destroyed {
                *status_ptr = AccountStatus::DestroyedModified;
            }
            *exists_ptr = true;
            if ((*slot_ptr).flags & SLOT_FLAG_DIRTY) == 0 {
                (*slot_ptr).flags |= SLOT_FLAG_DIRTY;
                (*addr_of_mut!((*acc_ptr).storage.dirty_slots)).push((key, current_value));
                let pending = addr_of_mut!((*db_ptr).pending_dirty_slots);
                *pending = (*pending).saturating_add(1);
            }
            (*slot_ptr).current = value;
        }

        if hit_cache {
            (*addr_of_mut!((*vm).tco_cache)).update_last_slot_value(value);
        } else {
            (*addr_of_mut!((*vm).tco_cache)).insert_slot(slot_u256, value, slot_ptr);
        }

        StorageInChainResult::ok(gas_rem - cost)
    }
}

extern "rust-preserve-none" fn op_sstore(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem > gas_cost::SSTORE_STIPEND && sp_bytes < -WORD_BYTES {
        unsafe {
            if !*addr_of!((*vm).current_call_frame.is_static)
                && *addr_of!((*vm).env.config.fork) < Fork::Amsterdam
            {
                let top_ptr = slot_ptr(stack_end, sp_bytes);
                let res =
                    sstore_in_chain_pre_amsterdam(vm, code_ptr, ip, gas_rem, sp_bytes, top_ptr);
                if res.status == STORAGE_OK {
                    dispatch_next!(
                        vm,
                        code_ptr,
                        ip,
                        res.gas_rem,
                        sp_bytes + 2 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
                if res.status == STORAGE_PENDING_ERROR {
                    spill_regs(vm, code_ptr, ip, res.gas_rem, sp_bytes + 2 * WORD_BYTES);
                    return TcoExit::PendingError;
                }
                if res.status == STORAGE_MEMORY_BORROWED {
                    return TcoExit::MemoryBorrowed;
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_tload_lookup(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::TLOAD as i64;
    unsafe {
        let top = &mut *slot_ptr(stack_end, sp_bytes);
        let to = *addr_of!((*vm).current_call_frame.to);
        *top = (*addr_of!((*vm).substate.transient_storage)).get_overflow(&to, top);
        dispatch_next!(vm, code_ptr, ip, gas_rem - COST, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_tload(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::TLOAD as i64;
    if gas_rem >= COST && sp_bytes < 0 {
        unsafe {
            let ts = addr_of!((*vm).substate.transient_storage);
            let inline_len = (*ts).inline_len;
            let top = &mut *slot_ptr(stack_end, sp_bytes).cast::<AlignedWord>();
            if inline_len == 0 {
                store_u64(top, 0);
                dispatch_next!(vm, code_ptr, ip, gas_rem - COST, sp_bytes, stack_end, table)
            }
            if usize::from(inline_len) <= crate::environment::TRANSIENT_INLINE_CAP {
                let to = *addr_of!((*vm).current_call_frame.to);
                let key = top.0;
                let n = usize::from(inline_len);
                let entries =
                    addr_of!((*ts).inline).cast::<crate::environment::TransientInlineEntry>();
                let mut i = 0;
                while i < n {
                    let entry = &*entries.add(i);
                    if entry.key == key && entry.address == to {
                        top.0 = entry.value;
                        dispatch_next!(vm, code_ptr, ip, gas_rem - COST, sp_bytes, stack_end, table)
                    }
                    i += 1;
                }
                store_u64(top, 0);
                dispatch_next!(vm, code_ptr, ip, gas_rem - COST, sp_bytes, stack_end, table)
            }
            become op_tload_lookup(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_tstore_slow(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::TSTORE as i64;
    unsafe {
        let to = *addr_of!((*vm).current_call_frame.to);
        let key = *slot_ptr(stack_end, sp_bytes);
        let value = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
        // `TSTORE` never touches `db.current_accounts_state` or `accessed_storage_slots`, so
        // `tco_cache` pointers remain valid.
        (*addr_of_mut!((*vm).substate)).set_transient(&to, &key, value);
        dispatch_next!(
            vm,
            code_ptr,
            ip,
            gas_rem - COST,
            sp_bytes + 2 * WORD_BYTES,
            stack_end,
            table
        )
    }
}

extern "rust-preserve-none" fn op_tstore(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::TSTORE as i64;
    if gas_rem >= COST && sp_bytes < -WORD_BYTES {
        unsafe {
            if !*addr_of!((*vm).current_call_frame.is_static) {
                let to = *addr_of!((*vm).current_call_frame.to);
                let key = *slot_ptr(stack_end, sp_bytes);
                let value = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
                let sub = addr_of_mut!((*vm).substate);
                let ts = addr_of_mut!((*sub).transient_storage);
                let inline_len = (*ts).inline_len;
                if usize::from(inline_len) <= crate::environment::TRANSIENT_INLINE_CAP {
                    let n = usize::from(inline_len);
                    let entries = addr_of_mut!((*ts).inline)
                        .cast::<crate::environment::TransientInlineEntry>();
                    let has_cp = !(*addr_of!((*sub).checkpoints)).is_empty();
                    let epoch = *addr_of!((*sub).transient_journal_epoch);
                    let mut i = 0;
                    while i < n {
                        let entry = &mut *entries.add(i);
                        if entry.key == key && entry.address == to {
                            if entry.value == value {
                                dispatch_next!(
                                    vm,
                                    code_ptr,
                                    ip,
                                    gas_rem - COST,
                                    sp_bytes + 2 * WORD_BYTES,
                                    stack_end,
                                    table
                                )
                            }
                            if !has_cp || (epoch != u32::MAX && entry.journal_epoch == epoch) {
                                entry.value = value;
                                *addr_of_mut!((*sub).clean_in_pool) = false;
                                dispatch_next!(
                                    vm,
                                    code_ptr,
                                    ip,
                                    gas_rem - COST,
                                    sp_bytes + 2 * WORD_BYTES,
                                    stack_end,
                                    table
                                )
                            }
                            become op_tstore_slow(
                                vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table,
                            )
                        }
                        i += 1;
                    }
                    if value.is_zero() {
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            gas_rem - COST,
                            sp_bytes + 2 * WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                    if !has_cp && n < crate::environment::TRANSIENT_INLINE_CAP {
                        *entries.add(n) = crate::environment::TransientInlineEntry {
                            address: to,
                            key,
                            value,
                            journal_epoch: 0,
                        };
                        (*ts).inline_len = inline_len + 1;
                        *addr_of_mut!((*sub).clean_in_pool) = false;
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            gas_rem - COST,
                            sp_bytes + 2 * WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
                become op_tstore_slow(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[inline(never)]
unsafe fn push_log_in_bounds(
    vm: *mut VM<'_>,
    topics: &[H256],
    data_ptr: *const u8,
    data_len: usize,
) {
    unsafe {
        let data = if data_len == 0 {
            Bytes::new()
        } else {
            Bytes::copy_from_slice(core::slice::from_raw_parts(data_ptr, data_len))
        };
        let log = Log {
            address: *addr_of!((*vm).current_call_frame.to),
            topics: topics.to_vec(),
            data,
        };
        (*addr_of_mut!((*vm).substate)).add_log(log);
    }
}

extern "rust-preserve-none" fn op_log<const N: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(N <= 4) };
    let pop_bytes = ((2 + N) as isize) * WORD_BYTES;
    if sp_bytes <= -pop_bytes {
        unsafe {
            if !*addr_of!((*vm).current_call_frame.is_static) && !*addr_of!((*vm).tracer.active) {
                let offset_u256 = *slot_ptr(stack_end, sp_bytes);
                let len_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
                let base_cost =
                    (gas_cost::LOGN_STATIC + (N as u64) * gas_cost::LOGN_DYNAMIC_BASE) as i64;
                if len_u256.is_zero() {
                    if gas_rem >= base_cost {
                        let mut topics = [H256::zero(); N];
                        for (i, topic) in topics.iter_mut().enumerate() {
                            *topic = u256_to_h256(*slot_ptr(
                                stack_end,
                                sp_bytes + ((2 + i) as isize) * WORD_BYTES,
                            ));
                        }
                        push_log_in_bounds(vm, &topics, core::ptr::null(), 0);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            gas_rem - base_cost,
                            sp_bytes + pop_bytes,
                            stack_end,
                            table
                        )
                    }
                    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                }
                let off = offset_u256.0[0];
                let len = len_u256.0[0];
                if ((off >> 32) | offset_u256.0[1] | offset_u256.0[2] | offset_u256.0[3]) == 0
                    && ((len >> 32) | len_u256.0[1] | len_u256.0[2] | len_u256.0[3]) == 0
                {
                    let mem = &*addr_of!((*vm).current_call_frame.memory);
                    let off_usize = off as usize;
                    let len_usize = len as usize;
                    if off_usize
                        .checked_add(len_usize)
                        .is_some_and(|end| end <= mem.len())
                    {
                        let cost = base_cost + (len * gas_cost::LOGN_DYNAMIC_BYTE_BASE) as i64;
                        if gas_rem >= cost {
                            let mut topics = [H256::zero(); N];
                            for (i, topic) in topics.iter_mut().enumerate() {
                                *topic = u256_to_h256(*slot_ptr(
                                    stack_end,
                                    sp_bytes + ((2 + i) as isize) * WORD_BYTES,
                                ));
                            }
                            push_log_in_bounds(
                                vm,
                                &topics,
                                mem.cached_base.add(off_usize),
                                len_usize,
                            );
                            dispatch_next!(
                                vm,
                                code_ptr,
                                ip,
                                gas_rem - cost,
                                sp_bytes + pop_bytes,
                                stack_end,
                                table
                            )
                        }
                        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                    }
                    become op_log_grow::<N>(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_log_grow<const N: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(N <= 4) };
    let pop_bytes = ((2 + N) as isize) * WORD_BYTES;
    if gas_rem >= 0 {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            let len_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            if let Ok((len, offset)) = size_offset_to_usize(len_u256, offset_u256)
                && let Ok(new_size) = calculate_memory_size(offset, len)
            {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if let Ok(cost) = gas_cost::log(new_size, mem.len(), len, N)
                    && cost <= gas_rem as u64
                {
                    let new_gas = gas_rem - (cost as i64);
                    if mem.resize_prerounded(new_size).is_ok() {
                        refresh_shared_calldata_ptr(vm, mem.cached_base);
                        let mut topics = [H256::zero(); N];
                        for (i, topic) in topics.iter_mut().enumerate() {
                            *topic = u256_to_h256(*slot_ptr(
                                stack_end,
                                sp_bytes + ((2 + i) as isize) * WORD_BYTES,
                            ));
                        }
                        push_log_in_bounds(vm, &topics, mem.cached_base.add(offset), len);
                        dispatch_next!(
                            vm,
                            code_ptr,
                            ip,
                            new_gas,
                            sp_bytes + pop_bytes,
                            stack_end,
                            table
                        )
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

#[inline(never)]
extern "rust-preserve-none" fn op_exit_mem<const IS_REVERT: bool>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 0 && sp_bytes < -WORD_BYTES {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            let len_u256 = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            if len_u256.is_zero() {
                spill_regs(vm, code_ptr, ip, gas_rem, sp_bytes + 2 * WORD_BYTES);
                return if IS_REVERT {
                    TcoExit::Revert
                } else {
                    TcoExit::Stop
                };
            }
            if (offset_u256.0[1] | offset_u256.0[2] | offset_u256.0[3]) == 0
                && (len_u256.0[1] | len_u256.0[2] | len_u256.0[3]) == 0
            {
                let off = offset_u256.0[0];
                let len = len_u256.0[0];
                let mem = &*addr_of!((*vm).current_call_frame.memory);
                let mem_len = mem.len() as u64;
                if off <= u64::from(u32::MAX)
                    && len <= u64::from(u32::MAX)
                    && off.checked_add(len).is_some_and(|end| end <= mem_len)
                {
                    let slice = core::slice::from_raw_parts(
                        mem.cached_base.add(off as usize),
                        len as usize,
                    );
                    *addr_of_mut!((*vm).current_call_frame.output) = ReturnData::from_slice(slice);
                    spill_regs(vm, code_ptr, ip, gas_rem, sp_bytes + 2 * WORD_BYTES);
                    return if IS_REVERT {
                        TcoExit::Revert
                    } else {
                        TcoExit::Stop
                    };
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

// ============================================================================
// Compact 2 KiB Fork-Specialized Dispatch Tables (256 entries)
// ============================================================================

const fn build_table<const FORK_TIER: u8, const CANCEL_MODE: u8>() -> [TcoHandler; 256] {
    let mut t = [TcoHandler(op_cold_sync); 256];
    t[0x00] = TcoHandler(op_stop);
    t[0x01] = TcoHandler(op_add);
    t[0x02] = TcoHandler(op_mul);
    t[0x03] = TcoHandler(op_sub);
    t[0x04] = TcoHandler(op_div);
    t[0x05] = TcoHandler(op_sdiv);
    t[0x06] = TcoHandler(op_mod);
    t[0x07] = TcoHandler(op_smod);
    t[0x08] = TcoHandler(op_addmod);
    t[0x09] = TcoHandler(op_mulmod);
    t[0x0A] = TcoHandler(op_exp);
    t[0x0B] = TcoHandler(op_signextend);
    t[0x10] = TcoHandler(op_lt::<CANCEL_MODE>);
    t[0x11] = TcoHandler(op_gt::<CANCEL_MODE>);
    t[0x12] = TcoHandler(op_slt);
    t[0x13] = TcoHandler(op_sgt);
    t[0x14] = TcoHandler(op_eq::<CANCEL_MODE>);
    t[0x15] = TcoHandler(op_iszero::<CANCEL_MODE>);
    t[0x16] = TcoHandler(op_and);
    t[0x17] = TcoHandler(op_or);
    t[0x18] = TcoHandler(op_xor);
    t[0x19] = TcoHandler(op_not);
    t[0x1A] = TcoHandler(op_byte);
    t[0x1B] = TcoHandler(op_shl);
    t[0x1C] = TcoHandler(op_shr);
    t[0x1D] = TcoHandler(op_sar);
    if FORK_TIER >= FORK_OSAKA {
        t[0x1E] = TcoHandler(op_clz);
    }
    t[0x20] = TcoHandler(op_keccak256);

    t[0x30] = TcoHandler(op_address);
    t[0x31] = TcoHandler(op_warm_account_query::<QUERY_BALANCE>);
    t[0x32] = TcoHandler(op_origin);
    t[0x33] = TcoHandler(op_caller);
    t[0x34] = TcoHandler(op_callvalue);
    t[0x35] = TcoHandler(op_calldataload);
    t[0x36] = TcoHandler(op_calldatasize);
    t[0x37] = TcoHandler(op_calldatacopy);
    t[0x38] = TcoHandler(op_codesize);
    t[0x39] = TcoHandler(op_codecopy);
    t[0x3A] = TcoHandler(op_gasprice);
    t[0x3B] = TcoHandler(op_warm_account_query::<QUERY_EXTCODESIZE>);
    t[0x3D] = TcoHandler(op_returndatasize);
    t[0x3E] = TcoHandler(op_returndatacopy);
    t[0x3F] = TcoHandler(op_warm_account_query::<QUERY_EXTCODEHASH>);

    t[0x41] = TcoHandler(op_coinbase);
    t[0x42] = TcoHandler(op_timestamp);
    t[0x43] = TcoHandler(op_number);
    t[0x44] = TcoHandler(op_prevrandao);
    t[0x45] = TcoHandler(op_gaslimit);
    t[0x46] = TcoHandler(op_chainid);
    t[0x47] = TcoHandler(op_selfbalance);
    t[0x48] = TcoHandler(op_basefee);
    if FORK_TIER >= FORK_CANCUN {
        t[0x4A] = TcoHandler(op_blobbasefee);
    }

    t[0x50] = TcoHandler(op_pop::<CANCEL_MODE>);
    t[0x51] = TcoHandler(op_mload);
    t[0x52] = TcoHandler(op_mstore);
    t[0x53] = TcoHandler(op_mstore8);
    t[0x54] = TcoHandler(op_sload);
    t[0x55] = TcoHandler(op_sstore);
    t[0x56] = TcoHandler(op_jump::<CANCEL_MODE>);
    t[0x57] = TcoHandler(op_jumpi::<CANCEL_MODE>);
    t[0x58] = TcoHandler(op_pc);
    t[0x59] = TcoHandler(op_msize);
    t[0x5A] = TcoHandler(op_gas);
    t[0x5B] = TcoHandler(op_jumpdest);
    if FORK_TIER >= FORK_CANCUN {
        t[0x5C] = TcoHandler(op_tload);
        t[0x5D] = TcoHandler(op_tstore);
        t[0x5E] = TcoHandler(op_mcopy);
    }
    t[0x5F] = TcoHandler(op_push0);

    t[0x60] = TcoHandler(op_push1::<CANCEL_MODE>);
    t[0x61] = TcoHandler(op_push2::<CANCEL_MODE>);
    t[0x62] = TcoHandler(op_push::<3>);
    t[0x63] = TcoHandler(op_push::<4>);
    t[0x64] = TcoHandler(op_push::<5>);
    t[0x65] = TcoHandler(op_push::<6>);
    t[0x66] = TcoHandler(op_push::<7>);
    t[0x67] = TcoHandler(op_push::<8>);
    t[0x68] = TcoHandler(op_push::<9>);
    t[0x69] = TcoHandler(op_push::<10>);
    t[0x6A] = TcoHandler(op_push::<11>);
    t[0x6B] = TcoHandler(op_push::<12>);
    t[0x6C] = TcoHandler(op_push::<13>);
    t[0x6D] = TcoHandler(op_push::<14>);
    t[0x6E] = TcoHandler(op_push::<15>);
    t[0x6F] = TcoHandler(op_push::<16>);
    t[0x70] = TcoHandler(op_push::<17>);
    t[0x71] = TcoHandler(op_push::<18>);
    t[0x72] = TcoHandler(op_push::<19>);
    t[0x73] = TcoHandler(op_push::<20>);
    t[0x74] = TcoHandler(op_push::<21>);
    t[0x75] = TcoHandler(op_push::<22>);
    t[0x76] = TcoHandler(op_push::<23>);
    t[0x77] = TcoHandler(op_push::<24>);
    t[0x78] = TcoHandler(op_push::<25>);
    t[0x79] = TcoHandler(op_push::<26>);
    t[0x7A] = TcoHandler(op_push::<27>);
    t[0x7B] = TcoHandler(op_push::<28>);
    t[0x7C] = TcoHandler(op_push::<29>);
    t[0x7D] = TcoHandler(op_push::<30>);
    t[0x7E] = TcoHandler(op_push::<31>);
    t[0x7F] = TcoHandler(op_push::<32>);

    t[0x80] = TcoHandler(op_dup::<0, CANCEL_MODE>);
    t[0x81] = TcoHandler(op_dup::<1, CANCEL_NONE>);
    t[0x82] = TcoHandler(op_dup::<2, CANCEL_NONE>);
    t[0x83] = TcoHandler(op_dup::<3, CANCEL_NONE>);
    t[0x84] = TcoHandler(op_dup::<4, CANCEL_NONE>);
    t[0x85] = TcoHandler(op_dup::<5, CANCEL_NONE>);
    t[0x86] = TcoHandler(op_dup::<6, CANCEL_NONE>);
    t[0x87] = TcoHandler(op_dup::<7, CANCEL_NONE>);
    t[0x88] = TcoHandler(op_dup::<8, CANCEL_NONE>);
    t[0x89] = TcoHandler(op_dup::<9, CANCEL_NONE>);
    t[0x8A] = TcoHandler(op_dup::<10, CANCEL_NONE>);
    t[0x8B] = TcoHandler(op_dup::<11, CANCEL_NONE>);
    t[0x8C] = TcoHandler(op_dup::<12, CANCEL_NONE>);
    t[0x8D] = TcoHandler(op_dup::<13, CANCEL_NONE>);
    t[0x8E] = TcoHandler(op_dup::<14, CANCEL_NONE>);
    t[0x8F] = TcoHandler(op_dup::<15, CANCEL_NONE>);

    t[0x90] = TcoHandler(op_swap1::<CANCEL_MODE>);
    t[0x91] = TcoHandler(op_swap::<2>);
    t[0x92] = TcoHandler(op_swap::<3>);
    t[0x93] = TcoHandler(op_swap::<4>);
    t[0x94] = TcoHandler(op_swap::<5>);
    t[0x95] = TcoHandler(op_swap::<6>);
    t[0x96] = TcoHandler(op_swap::<7>);
    t[0x97] = TcoHandler(op_swap::<8>);
    t[0x98] = TcoHandler(op_swap::<9>);
    t[0x99] = TcoHandler(op_swap::<10>);
    t[0x9A] = TcoHandler(op_swap::<11>);
    t[0x9B] = TcoHandler(op_swap::<12>);
    t[0x9C] = TcoHandler(op_swap::<13>);
    t[0x9D] = TcoHandler(op_swap::<14>);
    t[0x9E] = TcoHandler(op_swap::<15>);
    t[0x9F] = TcoHandler(op_swap::<16>);

    t[0xA0] = TcoHandler(op_log::<0>);
    t[0xA1] = TcoHandler(op_log::<1>);
    t[0xA2] = TcoHandler(op_log::<2>);
    t[0xA3] = TcoHandler(op_log::<3>);
    t[0xA4] = TcoHandler(op_log::<4>);

    t[0xF3] = TcoHandler(op_exit_mem::<false>);
    t[0xFD] = TcoHandler(op_exit_mem::<true>);

    t
}

static TCO_TABLE_SHANGHAI: [TcoHandler; 256] = build_table::<FORK_SHANGHAI, CANCEL_NONE>();
static TCO_TABLE_CANCUN: [TcoHandler; 256] = build_table::<FORK_CANCUN, CANCEL_NONE>();
static TCO_TABLE_OSAKA: [TcoHandler; 256] = build_table::<FORK_OSAKA, CANCEL_NONE>();
static TCO_TABLE_SHANGHAI_ATOMIC_CANCEL: [TcoHandler; 256] =
    build_table::<FORK_SHANGHAI, CANCEL_ATOMIC>();
static TCO_TABLE_CANCUN_ATOMIC_CANCEL: [TcoHandler; 256] =
    build_table::<FORK_CANCUN, CANCEL_ATOMIC>();
static TCO_TABLE_OSAKA_ATOMIC_CANCEL: [TcoHandler; 256] =
    build_table::<FORK_OSAKA, CANCEL_ATOMIC>();
static TCO_TABLE_SHANGHAI_CANCEL: [TcoHandler; 256] =
    build_table::<FORK_SHANGHAI, CANCEL_CALLBACK>();
static TCO_TABLE_CANCUN_CANCEL: [TcoHandler; 256] = build_table::<FORK_CANCUN, CANCEL_CALLBACK>();
static TCO_TABLE_OSAKA_CANCEL: [TcoHandler; 256] = build_table::<FORK_OSAKA, CANCEL_CALLBACK>();

#[inline(always)]
fn select_tco_table(fork: Fork, cancel_mode: u8) -> *const TcoHandler {
    match (fork >= Fork::Osaka, fork >= Fork::Cancun, cancel_mode) {
        (true, _, CANCEL_NONE) => TCO_TABLE_OSAKA.as_ptr(),
        (true, _, CANCEL_ATOMIC) => TCO_TABLE_OSAKA_ATOMIC_CANCEL.as_ptr(),
        (true, _, _) => TCO_TABLE_OSAKA_CANCEL.as_ptr(),
        (false, true, CANCEL_NONE) => TCO_TABLE_CANCUN.as_ptr(),
        (false, true, CANCEL_ATOMIC) => TCO_TABLE_CANCUN_ATOMIC_CANCEL.as_ptr(),
        (false, true, _) => TCO_TABLE_CANCUN_CANCEL.as_ptr(),
        (false, false, CANCEL_NONE) => TCO_TABLE_SHANGHAI.as_ptr(),
        (false, false, CANCEL_ATOMIC) => TCO_TABLE_SHANGHAI_ATOMIC_CANCEL.as_ptr(),
        (false, false, _) => TCO_TABLE_SHANGHAI_CANCEL.as_ptr(),
    }
}

// ============================================================================
// Outer Driver Loop
// ============================================================================

impl VM<'_> {
    /// Tail-call threaded fast dispatch loop for non-traced, non-validating, non-debug
    /// Shanghai+ execution.
    pub(crate) fn run_dispatch_tco(&mut self) -> Result<ContextResult, VMError> {
        let mut error = OnceCell::<VMError>::new();
        let opcode_table = self.opcode_table;
        let cancel_mode = if self.cancel_check.is_some() {
            CANCEL_CALLBACK
        } else if let Some(atomic) = self.cancel_atomic {
            self.tco_cache.progress_countdown = if atomic.has_progress() { 1 } else { u32::MAX };
            CANCEL_ATOMIC
        } else {
            self.tco_cache.progress_countdown = 0;
            CANCEL_NONE
        };
        let tco_table = select_tco_table(self.env.config.fork, cancel_mode);
        self.tco_cache.is_native_keccak = self.crypto.is_native_keccak256();
        self.tco_cache.pending_error = None;
        self.tco_cache.clear_pointers();

        loop {
            // Reacquire direct memory base pointer, shared calldata pointer (same provenance),
            // and root DB pointer before entering TCO (a child call or slow op may have
            // reallocated the shared backing Vec<u8> or rehashed DB maps). Capture observer
            // flags BEFORE creating `db_ptr` so in-chain env opcodes never touch `VM::db`
            // directly while `db_ptr` is live.
            let (raw_buf_ptr, buf_len) = self
                .current_call_frame
                .memory
                .refresh_cached_base_with_buf_ptr()?;
            let jumpdests = self.current_call_frame.bytecode.jumpdests();
            // Clamp cached bitmap length to the logical code length derived from `dispatch_buf`
            // so even malformed `Code::from_parts_unchecked` bitmaps cannot authorize OOB `code_ptr.add`.
            let max_jd_bytes = self
                .current_call_frame
                .bytecode
                .dispatch_buf()
                .len()
                .saturating_sub(BYTECODE_PADDING)
                .div_ceil(8);
            let warm_extcodesize_cost = gas_cost::extcodesize(false, self.env.config.fork)? as i64;
            self.tco_cache.enter_chain(
                self.db,
                &jumpdests[..jumpdests.len().min(max_jd_bytes)],
                self.tx_epoch,
                gas_cost::cold_storage_access_cost(self.env.config.fork) as i64,
                warm_extcodesize_cost,
                self.substate.has_access_list_slots,
            );

            // Invalidate all per-TCO-chain raw pointers on both normal exit and panic unwind
            // before any slow op, frame transition, rollback, or caller recovery touches VM state.
            struct TcoChainCleanupGuard<'a, 'b>(&'a mut VM<'b>);
            impl Drop for TcoChainCleanupGuard<'_, '_> {
                #[inline]
                fn drop(&mut self) {
                    self.0.tco_cache.clear_pointers();
                }
            }
            let chain_guard = TcoChainCleanupGuard(self);
            let vm_ptr: *mut VM<'_> = chain_guard.0;
            let exit = unsafe {
                let frame_ptr = addr_of_mut!((*vm_ptr).current_call_frame);
                init_calldata_cache(
                    &mut *addr_of_mut!((*vm_ptr).tco_cache),
                    &*addr_of!((*frame_ptr).calldata),
                    &*addr_of!((*frame_ptr).memory),
                    raw_buf_ptr,
                    buf_len,
                );
                let pc = (*frame_ptr).pc;
                let sp = (*frame_ptr).stack.offset;
                let sp_bytes = ((sp as isize) - (STACK_LIMIT as isize)) * WORD_BYTES;
                let gas_rem = (*frame_ptr).gas_remaining;
                let code_ptr = (*addr_of!((*frame_ptr).bytecode)).dispatch_buf().as_ptr();
                let stack_end = (*addr_of_mut!((*frame_ptr).stack.values))
                    .0
                    .as_mut_ptr()
                    .cast::<U256>()
                    .add(STACK_LIMIT);
                let first_op = *code_ptr.add(pc);
                let first_ip = code_ptr.add(pc.wrapping_add(1));
                let handler = *tco_table.add(usize::from(first_op));
                (handler.0)(
                    vm_ptr, code_ptr, first_ip, gas_rem, sp_bytes, stack_end, tco_table,
                )
            };
            drop(chain_guard);

            let op_result = match exit {
                TcoExit::Cancelled => {
                    return Err(VMError::from(InternalError::Custom(
                        "execution cancelled".to_string(),
                    )));
                }
                TcoExit::MemoryBorrowed => {
                    return Err(VMError::from(InternalError::Custom(
                        "EVM memory backing buffer is actively borrowed".to_owned(),
                    )));
                }
                TcoExit::Stop => OpcodeResult::Halt,
                TcoExit::OutOfGas => {
                    let _ = error.set(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas));
                    OpcodeResult::Halt
                }
                TcoExit::Revert => {
                    let _ = error.set(VMError::RevertOpcode);
                    OpcodeResult::Halt
                }
                TcoExit::PendingError => {
                    let err = self.tco_cache.pending_error.take().unwrap_or_else(|| {
                        VMError::from(InternalError::Custom(
                            "missing pending TCO error".to_owned(),
                        ))
                    });
                    let _ = error.set(err);
                    OpcodeResult::Halt
                }
                TcoExit::SlowOp => {
                    let pc_of_op = self.current_call_frame.pc.wrapping_sub(1);
                    let raw_op = unsafe {
                        *self
                            .current_call_frame
                            .bytecode
                            .dispatch_buf()
                            .get_unchecked(pc_of_op)
                    };
                    opcode_table[usize::from(raw_op)].call(self, &mut error)
                }
            };

            let result = match op_result {
                OpcodeResult::Continue => continue,
                OpcodeResult::Halt => match error.take() {
                    None => self.handle_opcode_result()?,
                    Some(error) => self.handle_opcode_error(error)?,
                },
            };

            if self.is_initial_call_frame() {
                self.handle_state_backup(&result, !self.preserve_top_level_backup)?;
                return Ok(result);
            }

            let mut result = result;
            self.handle_return(&mut result)?;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        Environment,
        db::{Database, gen_db::GeneralizedDatabase},
        errors::DatabaseError,
        vm::{VM, VMType},
    };
    use bytes::Bytes;
    use ethrex_common::{
        Address, H256,
        types::{
            AccountState, ChainConfig, Code, CodeMetadata, EIP1559Transaction, Fork, Transaction,
            TxKind,
        },
    };
    use ethrex_crypto::NativeCrypto;
    use std::collections::BTreeMap;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct MultiContractDb {
        sender: Address,
        contracts: Vec<(Address, Code)>,
    }

    impl Database for MultiContractDb {
        fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
            if addr == self.sender {
                return Ok(AccountState {
                    nonce: 0,
                    balance: U256::from(10u64.pow(18)),
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                });
            }
            for (c_addr, code) in &self.contracts {
                if *c_addr == addr {
                    return Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: code.hash,
                    });
                }
            }
            Ok(AccountState::default())
        }

        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::zero())
        }

        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }

        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }

        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            for (_, code) in &self.contracts {
                if code.hash == code_hash {
                    return Ok(code.clone());
                }
            }
            Ok(Code::default())
        }

        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            for (_, code) in &self.contracts {
                if code.hash == code_hash {
                    return Ok(CodeMetadata {
                        length: code.len() as u64,
                    });
                }
            }
            Ok(CodeMetadata { length: 0 })
        }
    }

    type StateSnapshot = BTreeMap<Address, (u64, U256, H256, BTreeMap<H256, U256>)>;

    fn run_both_dispatchers(
        contracts: &[(Address, Vec<u8>)],
        target: Address,
        fork: Fork,
        gas_limit: u64,
        calldata: &[u8],
    ) -> (crate::errors::ExecutionReport, StateSnapshot) {
        let sender = Address::from_low_u64_be(0x1001);
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit,
            to: TxKind::Call(target),
            value: U256::from(42),
            data: Bytes::copy_from_slice(calldata),
            ..Default::default()
        });

        let make_db = || {
            let code_entries = contracts
                .iter()
                .map(|(addr, bc)| {
                    let hash = H256(ethrex_crypto::keccak::keccak_hash(bc));
                    (
                        *addr,
                        Code::from_bytecode_unchecked(Bytes::copy_from_slice(bc), hash),
                    )
                })
                .collect();
            GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: code_entries,
            }))
        };

        let make_env = || {
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                block_number: 22_000_123,
                chain_id: U256::from(1),
                base_fee_per_gas: U256::from(15_000_000_000u64),
                tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                gas_price: U256::from(17_000_000_000u64),
                ..Default::default()
            };
            env.config.fork = fork;
            env
        };

        // Run via TCO path (VM::execute enters run_dispatch_tco for fork >= Shanghai).
        let mut db_tco = make_db();
        let mut vm_tco = VM::new(
            make_env(),
            &mut db_tco,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        let tco_report = vm_tco.execute().unwrap();
        if fork >= Fork::Shanghai {
            assert!(
                vm_tco.current_call_frame.basic_blocks.is_none(),
                "TCO must not populate unused BasicBlockTable (fork={fork:?})"
            );
        }

        // Run via canonical reference path (enable tracing to force run_dispatch::<true, false>).
        let mut db_ref = make_db();
        let mut vm_ref = VM::new(
            make_env(),
            &mut db_ref,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_ref.opcode_tracer.active = true;
        vm_ref.opcode_tracer.cfg.disable_storage = true;
        let ref_report = vm_ref.execute().unwrap();

        assert_eq!(
            tco_report.result, ref_report.result,
            "result mismatch (fork={fork:?})"
        );
        assert_eq!(
            tco_report.gas_used, ref_report.gas_used,
            "gas_used mismatch (fork={fork:?})"
        );
        assert_eq!(
            tco_report.gas_spent, ref_report.gas_spent,
            "gas_spent mismatch (fork={fork:?})"
        );
        assert_eq!(
            tco_report.gas_refunded, ref_report.gas_refunded,
            "gas_refunded mismatch (fork={fork:?})"
        );
        assert_eq!(
            tco_report.state_gas_used, ref_report.state_gas_used,
            "state_gas_used mismatch (fork={fork:?})"
        );
        assert_eq!(
            tco_report.output, ref_report.output,
            "output mismatch (fork={fork:?})"
        );
        assert_eq!(
            tco_report.logs, ref_report.logs,
            "logs mismatch (fork={fork:?})"
        );

        let snapshot_state = |db: &GeneralizedDatabase| {
            let mut accounts = BTreeMap::new();
            for (&addr, acc) in &db.current_accounts_state {
                let storage: BTreeMap<H256, U256> = acc
                    .storage
                    .iter()
                    .filter(|&(_, &v)| !v.is_zero())
                    .map(|(&k, &v)| (k, v))
                    .collect();
                accounts.insert(
                    addr,
                    (
                        acc.info.nonce,
                        acc.info.balance,
                        acc.info.code_hash,
                        storage,
                    ),
                );
            }
            accounts
        };
        let tco_state = snapshot_state(&db_tco);
        let ref_state = snapshot_state(&db_ref);
        assert_eq!(
            tco_state, ref_state,
            "resulting account/storage state mismatch (fork={fork:?})"
        );
        (tco_report, tco_state)
    }

    #[test]
    fn add_sub_u256_match_primitive_types() {
        let vals = [
            U256::zero(),
            U256::one(),
            U256::MAX,
            U256([u64::MAX, 0, 0, 0]),
            U256([u64::MAX, u64::MAX, 0, 0]),
            U256([u64::MAX, u64::MAX, u64::MAX, 0]),
            U256([0, 0, 0, 1u64 << 63]),
            U256([
                0x1234_5678_9abc_def0,
                0xfedc_ba98_7654_3210,
                0xdead_beef,
                0xcafe_babe,
            ]),
        ];
        for a in vals {
            for b in vals {
                assert_eq!(add_u256(a, b), a.overflowing_add(b).0);
                assert_eq!(sub_u256(a, b), a.overflowing_sub(b).0);
            }
        }
    }

    #[test]
    fn tco_matches_canonical_across_all_alu_memory_jumps_and_env() {
        let target = Address::from_low_u64_be(0x2002);
        let mut bc = vec![
            0x5F, // PUSH0
            0x60, 0x20, // PUSH1 0x20
            0x52, // MSTORE (initial memory expansion via op_cold_sync)
            0x60, 0x00, // PUSH1 0
            0x35, // CALLDATALOAD
            0x60, 0x07, // PUSH1 7
            0x01, // ADD
            0x60, 0x05, // PUSH1 5
            0x02, // MUL
            0x60, 0x03, // PUSH1 3
            0x04, // DIV
            0x60, 0x0B, // PUSH1 11
            0x06, // MOD
            0x60, 0x01, // PUSH1 1
            0x19, // NOT (-2)
            0x90, // SWAP1
            0x05, // SDIV
            0x60, 0x03, // PUSH1 3
            0x07, // SMOD
            0x60, 0x13, // PUSH1 19
            0x60, 0x09, // PUSH1 9
            0x82, // DUP3
            0x08, // ADDMOD
            0x60, 0x1D, // PUSH1 29
            0x60, 0x0B, // PUSH1 11
            0x82, // DUP3
            0x09, // MULMOD
            0x60, 0x08, // PUSH1 8
            0x1B, // SHL
            0x60, 0x02, // PUSH1 2
            0x1C, // SHR
            0x60, 0x01, // PUSH1 1
            0x1D, // SAR
            0x60, 0x1F, // PUSH1 31
            0x1A, // BYTE
            0x30, 0x18, // ADDRESS; XOR
            0x33, 0x17, // CALLER; OR
            0x34, 0x01, // CALLVALUE; ADD
            0x36, 0x01, // CALLDATASIZE; ADD
            0x38, 0x01, // CODESIZE; ADD
            0x58, 0x01, // PC; ADD
            0x59, 0x01, // MSIZE; ADD
            0x5A, 0x01, // GAS; ADD
            0x60, 0x00, 0x52, // PUSH1 0; MSTORE (in-bounds superinstruction)
            0x60, 0x00, 0x51, // PUSH1 0; MLOAD (in-bounds superinstruction)
            0x60, 0x10, // loop counter = 16
        ];
        let loop_pc = bc.len() as u8;
        bc.extend_from_slice(&[
            0x5B, // JUMPDEST (loop_pc)
            0x90, // SWAP1 (acc on top)
            0x81, // DUP2 (counter)
            0x01, // ADD
            0x90, // SWAP1 (counter on top)
            0x60, 0x01, // PUSH1 1
            0x90, // SWAP1
            0x03, // SUB (counter - 1)
            0x80, // DUP1
            0x60, loop_pc, 0x57, // PUSH1 loop_pc; JUMPI
            0x50, // POP counter
            0x60, 0x00, 0x52, // PUSH1 0; MSTORE
            0x60, 0x20, 0x60, 0x00, 0xF3, // RETURN(0, 32)
        ]);

        let calldata = [0x11u8; 40];
        for fork in [
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
        ] {
            run_both_dispatchers(&[(target, bc.clone())], target, fork, 500_000, &calldata);
        }
    }

    #[test]
    fn tco_matches_canonical_on_errors_fork_gating_and_nested_calls() {
        let caller_addr = Address::from_low_u64_be(0x3001);
        let callee_addr = Address::from_low_u64_be(0x3002);

        // Callee reads CALLDATALOAD(0) from CallerMemory, adds 99, returns 32 bytes.
        let callee = vec![
            0x5F, 0x35, // PUSH0; CALLDATALOAD
            0x60, 0x63, 0x01, // PUSH1 99; ADD
            0x5F, 0x52, // PUSH0; MSTORE
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ];
        // Caller writes 0x1234 to mem[0], STATICCALLs callee, returns returndata.
        let caller = vec![
            0x61, 0x12, 0x34, 0x5F, 0x52, // MSTORE(0, 0x1234)
            0x60, 0x20, // retSize
            0x60, 0x20, // retOffset
            0x60, 0x20, // argSize
            0x5F, // argOffset
            0x73, // PUSH20 callee_addr
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x30, 0x02, 0x5A, // GAS
            0xFA, // STATICCALL
            0x50, // POP success
            0x3D, // RETURNDATASIZE
            0x60, 0x20, 0xF3, // RETURN(0x20, returndatasize)
        ];
        run_both_dispatchers(
            &[(caller_addr, caller), (callee_addr, callee)],
            caller_addr,
            Fork::Prague,
            500_000,
            &[],
        );

        // Error cases: InvalidJump, StackUnderflow, StackOverflow (1025 pushes), raw 0xEE, OOG.
        let invalid_jump = vec![0x60, 0xFF, 0x56];
        let underflow = vec![0x01];
        let raw_ee = vec![0x60, 0x01, 0xEE];
        let mut overflow = vec![0x5F; STACK_LIMIT + 1];
        overflow.push(0x00);
        let clz_code = vec![0x60, 0x01, 0x1E, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3];
        let push0_code = vec![0x5F, 0x00];

        for bc in [invalid_jump, underflow, raw_ee, overflow] {
            run_both_dispatchers(
                &[(caller_addr, bc)],
                caller_addr,
                Fork::Prague,
                100_000,
                &[],
            );
        }
        // CLZ must fail on Prague and succeed on Osaka.
        run_both_dispatchers(
            &[(caller_addr, clz_code.clone())],
            caller_addr,
            Fork::Prague,
            100_000,
            &[],
        );
        run_both_dispatchers(
            &[(caller_addr, clz_code)],
            caller_addr,
            Fork::Osaka,
            100_000,
            &[],
        );
        // PUSH0 must fail on Paris (falls back to run_dispatch_fast) and succeed on Shanghai.
        run_both_dispatchers(
            &[(caller_addr, push0_code.clone())],
            caller_addr,
            Fork::Paris,
            100_000,
            &[],
        );
        run_both_dispatchers(
            &[(caller_addr, push0_code)],
            caller_addr,
            Fork::Shanghai,
            100_000,
            &[],
        );

        // Tight OOG across exact boundary gas budgets (including JUMP with 8 gas, JUMPI with 10 gas).
        let loop_bc = vec![0x5B, 0x60, 0x00, 0x56]; // JUMPDEST; PUSH1 0; JUMP
        for gas in 21_000..21_030 {
            run_both_dispatchers(
                &[(caller_addr, loop_bc.clone())],
                caller_addr,
                Fork::Prague,
                gas,
                &[],
            );
        }
    }

    #[test]
    fn tco_respects_cancel_check_on_infinite_loop() {
        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x4004);
        let loop_bc = vec![0x5B, 0x60, 0x00, 0x56]; // JUMPDEST; PUSH1 0; JUMP
        let code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&loop_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&loop_bc)),
        );
        let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
            sender,
            contracts: vec![(target, code)],
        }));
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 10_000_000,
            to: TxKind::Call(target),
            ..Default::default()
        });
        let mut env = Environment {
            origin: sender,
            gas_limit: 10_000_000,
            block_gas_limit: 30_000_000,
            ..Default::default()
        };
        env.config.fork = Fork::Prague;
        let jumps = AtomicUsize::new(0);
        let cancel = || jumps.fetch_add(1, Ordering::Relaxed) >= 5;
        let mut vm = VM::new(
            env,
            &mut db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .unwrap();
        vm.cancel_check = Some(&cancel);
        let err = vm.execute().unwrap_err();
        assert!(
            format!("{err:?}").contains("cancelled"),
            "expected cancellation error, got {err:?}"
        );
        assert!(jumps.load(Ordering::Relaxed) >= 5);
    }

    #[test]
    fn tco_cancellation_frame_state_matches_fast_dispatch_at_exact_jump_boundaries() {
        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x4005);

        let cases: &[(&str, &[u8], &[u64])] = &[
            // PUSH1 3; JUMP; JUMPDEST; STOP — exact 11 and 12 execution gas boundaries
            ("push1_jump", &[0x60, 0x03, 0x56, 0x5B, 0x00], &[11, 12]),
            // PUSH2 4; JUMP; JUMPDEST; STOP — exact 11 and 12 execution gas boundaries
            (
                "push2_jump",
                &[0x61, 0x00, 0x04, 0x56, 0x5B, 0x00],
                &[11, 12],
            ),
            // PUSH1 1; PUSH1 6; JUMPI; STOP; JUMPDEST; STOP — 3 + 13 = 16 and 3 + 14 = 17
            (
                "push1_jumpi",
                &[0x60, 0x01, 0x60, 0x06, 0x57, 0x00, 0x5B, 0x00],
                &[16, 17],
            ),
            // PUSH0; ISZERO; PUSH1 6; JUMPI; STOP; JUMPDEST; STOP — 2 + 16 = 18 and 2 + 17 = 19
            (
                "iszero_push1_jumpi",
                &[0x5F, 0x15, 0x60, 0x06, 0x57, 0x00, 0x5B, 0x00],
                &[18, 19],
            ),
        ];

        for &(label, bc, exec_gas_budgets) in cases {
            for &exec_gas in exec_gas_budgets {
                let gas_limit = 21_000 + exec_gas;
                let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id: 1,
                    nonce: 0,
                    max_priority_fee_per_gas: 0,
                    max_fee_per_gas: 1,
                    gas_limit,
                    to: TxKind::Call(target),
                    ..Default::default()
                });
                let code = Code::from_bytecode_unchecked(
                    Bytes::copy_from_slice(bc),
                    H256(ethrex_crypto::keccak::keccak_hash(bc)),
                );
                let make_db = || {
                    GeneralizedDatabase::new(Arc::new(MultiContractDb {
                        sender,
                        contracts: vec![(target, code.clone())],
                    }))
                };
                let make_env = || {
                    let mut env = Environment {
                        origin: sender,
                        gas_limit,
                        block_gas_limit: 30_000_000,
                        ..Default::default()
                    };
                    env.config.fork = Fork::Prague;
                    env
                };
                let always_cancel = || true;

                let mut db_tco = make_db();
                let mut vm_tco = VM::new(
                    make_env(),
                    &mut db_tco,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    &NativeCrypto,
                    None,
                )
                .unwrap();
                vm_tco.cancel_check = Some(&always_cancel);
                vm_tco.prepare_execution().unwrap();
                let err_tco = vm_tco.run_dispatch_tco().unwrap_err();

                let mut db_fast = make_db();
                let mut vm_fast = VM::new(
                    make_env(),
                    &mut db_fast,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    &NativeCrypto,
                    None,
                )
                .unwrap();
                vm_fast.cancel_check = Some(&always_cancel);
                vm_fast.prepare_execution().unwrap();
                let err_fast = vm_fast.run_dispatch_fast().unwrap_err();

                assert!(
                    format!("{err_tco:?}").contains("cancelled"),
                    "{label}@{exec_gas}"
                );
                assert!(
                    format!("{err_fast:?}").contains("cancelled"),
                    "{label}@{exec_gas}"
                );
                assert_eq!(
                    vm_tco.current_call_frame.pc, vm_fast.current_call_frame.pc,
                    "spilled pc mismatch for {label} at exec_gas={exec_gas}"
                );
                assert_eq!(
                    vm_tco.current_call_frame.gas_remaining,
                    vm_fast.current_call_frame.gas_remaining,
                    "spilled gas mismatch for {label} at exec_gas={exec_gas}"
                );
                assert_eq!(
                    vm_tco.current_call_frame.stack, vm_fast.current_call_frame.stack,
                    "spilled stack mismatch for {label} at exec_gas={exec_gas}"
                );
            }
        }
    }

    #[test]
    fn tco_matches_canonical_on_tight_jumpi_truncated_push32_and_full_stack_iszero_fusion() {
        let target = Address::from_low_u64_be(0x5001);

        // 1. Tight-gas JUMPI boundary (taken & untaken, fused PUSH1+JUMPI and unfused op_jumpi).
        let jumpi_taken_fused = vec![0x60, 0x01, 0x60, 0x06, 0x57, 0x00, 0x5B, 0x00];
        let jumpi_untaken_fused = vec![0x60, 0x00, 0x60, 0x06, 0x57, 0x00, 0x5B, 0x00];
        // Unfused op_jumpi: PUSH1 cond; PUSH1 dest; DUP1; POP; JUMPI; STOP; JUMPDEST; STOP
        let jumpi_taken_unfused = vec![0x60, 0x01, 0x60, 0x08, 0x80, 0x50, 0x57, 0x00, 0x5B, 0x00];
        let jumpi_untaken_unfused =
            vec![0x60, 0x00, 0x60, 0x08, 0x80, 0x50, 0x57, 0x00, 0x5B, 0x00];

        for bc in [
            jumpi_taken_fused,
            jumpi_untaken_fused,
            jumpi_taken_unfused,
            jumpi_untaken_unfused,
        ] {
            for gas in 21_000..21_035 {
                run_both_dispatchers(&[(target, bc.clone())], target, Fork::Prague, gas, &[]);
            }
        }

        // 2. Truncated PUSH32 at EOF: verifies zero-padding + clean STOP on trailing padding.
        let truncated_push32 = vec![0x7F, 0xAA, 0xBB, 0xCC];
        run_both_dispatchers(
            &[(target, truncated_push32.clone())],
            target,
            Fork::Prague,
            100_000,
            &[],
        );
        // Also assert the exact zero-padded U256 left on the stack matches run_dispatch_fast.
        {
            let sender = Address::from_low_u64_be(0x1001);
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 100_000,
                to: TxKind::Call(target),
                ..Default::default()
            });
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&truncated_push32),
                H256(ethrex_crypto::keccak::keccak_hash(&truncated_push32)),
            );
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 100_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Prague;
                env
            };
            let mut db_tco = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code.clone())],
            }));
            let mut vm_tco = VM::new(
                make_env(),
                &mut db_tco,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            vm_tco.prepare_execution().unwrap();
            let res_tco = vm_tco.run_dispatch_tco().unwrap();

            let mut db_fast = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code)],
            }));
            let mut vm_fast = VM::new(
                make_env(),
                &mut db_fast,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            vm_fast.prepare_execution().unwrap();
            let res_fast = vm_fast.run_dispatch_fast().unwrap();

            assert_eq!(res_tco, res_fast);
            assert_eq!(
                vm_tco.current_call_frame.stack,
                vm_fast.current_call_frame.stack
            );
            let mut expected_bytes = [0u8; 32];
            expected_bytes[0] = 0xAA;
            expected_bytes[1] = 0xBB;
            expected_bytes[2] = 0xCC;
            assert_eq!(
                vm_tco.current_call_frame.stack.pop1().unwrap(),
                U256::from_big_endian(&expected_bytes)
            );
        }

        // 3. ISZERO + PUSH1/PUSH2 + JUMPI at full stack depth (1024):
        // ISZERO succeeds (stack-neutral), then PUSH1/PUSH2 must fault StackOverflow.
        for push_val in [0x5Fu8, 0x60] {
            // Build 1024 items on stack: 1023 PUSH0s + 1 final item (0 via PUSH0 or 1 via PUSH1 1)
            let mut prefix = vec![0x5F; STACK_LIMIT - 1];
            if push_val == 0x5F {
                prefix.push(0x5F);
            } else {
                prefix.extend_from_slice(&[0x60, 0x01]);
            }

            // ISZERO; PUSH1 dest; JUMPI; STOP; JUMPDEST; STOP
            let mut bc_push1 = prefix.clone();
            bc_push1.extend_from_slice(&[0x15, 0x60, 0x00, 0x57, 0x00, 0x5B, 0x00]);
            run_both_dispatchers(&[(target, bc_push1)], target, Fork::Prague, 200_000, &[]);

            // ISZERO; PUSH2 dest; JUMPI; STOP; JUMPDEST; STOP
            let mut bc_push2 = prefix;
            let dest = (bc_push2.len() + 6) as u16;
            let [hi, lo] = dest.to_be_bytes();
            bc_push2.extend_from_slice(&[0x15, 0x61, hi, lo, 0x57, 0x00, 0x5B, 0x00]);
            run_both_dispatchers(&[(target, bc_push2)], target, Fork::Prague, 200_000, &[]);
        }
    }

    #[test]
    fn tco_matches_canonical_on_amsterdam_nested_create_and_reverts() {
        let parent_addr = Address::from_low_u64_be(0x6001);
        let child_revert_addr = Address::from_low_u64_be(0x6002);

        // Child contract: writes SSTORE(3, 0x3333) then REVERT(0, 0)
        let child_revert = vec![
            0x61, 0x33, 0x33, 0x60, 0x03, 0x55, // SSTORE(3, 0x3333)
            0x5F, 0x5F, 0xFD, // REVERT(0, 0)
        ];

        // Initcode A (9 bytes): SSTORE(2, 0x2222); REVERT(0, 0) -> 61 22 22 60 02 55 5f 5f fd
        // Initcode B (7 bytes): SSTORE(2, 0x2222); INVALID       -> 61 22 22 60 02 55 fe
        // Parent:
        // 1. SSTORE(1, 0x1111) (persists, charges Amsterdam state gas)
        // 2. CREATE with Initcode A (reverts -> rolls back slot 2 + refunds state gas)
        // 3. CREATE with Initcode B (exceptional halt INVALID -> rolls back slot 2 + burns/refunds)
        // 4. CALL child_revert_addr (reverts -> rolls back slot 3)
        // 5. SSTORE(4, 0x4444) (persists)
        // 6. Return (createA_addr, createB_addr, call_ok, SLOAD(1), SLOAD(4)) in 5*32 bytes
        let mut parent = vec![
            // SSTORE(1, 0x1111)
            0x61, 0x11, 0x11, 0x60, 0x01, 0x55,
            // Store Initcode A (9 bytes) at mem[0..9] via PUSH9 left-aligned in mem[0..32]
            0x68, 0x61, 0x22, 0x22, 0x60, 0x02, 0x55, 0x5F, 0x5F, 0xFD, // PUSH9 initA
            0x60, 0xB8, 0x1B, // SHL 184 (23*8) to left-align 9 bytes
            0x5F, 0x52, // MSTORE(0, ...)
            0x60, 0x09, 0x5F, 0x5F, 0xF0, // CREATE(value=0, offset=0, size=9)
            0x60, 0x20, 0x52, // MSTORE(0x20, createA_res)
            // CALL child_revert_addr (gas=300_000, enough for Amsterdam cold SSTORE + REVERT)
            0x5F, 0x5F, 0x5F, 0x5F, 0x5F, // retSize, retOff, argSize, argOff, value = 0
            0x73, // PUSH20 child_revert_addr (exact 20 bytes)
        ];
        parent.extend_from_slice(child_revert_addr.as_bytes());
        parent.extend_from_slice(&[
            0x62, 0x04, 0x93, 0xE0, // PUSH3 300_000
            0xF1, // CALL
            0x60, 0x60, 0x52, // MSTORE(0x60, call_ok)
            // Store Initcode B (7 bytes) at mem[0..7]: INVALID burns 63/64 of remaining gas,
            // leaving 1/64 (~450k out of 30M) for SSTORE(4) + RETURN.
            0x66, 0x61, 0x22, 0x22, 0x60, 0x02, 0x55, 0xFE, // PUSH7 initB
            0x60, 0xC8, 0x1B, // SHL 200 (25*8) to left-align 7 bytes
            0x5F, 0x52, // MSTORE(0, ...)
            0x60, 0x07, 0x5F, 0x5F, 0xF0, // CREATE(value=0, offset=0, size=7)
            0x60, 0x40, 0x52, // MSTORE(0x40, createB_res)
            // SSTORE(4, 0x4444)
            0x61, 0x44, 0x44, 0x60, 0x04, 0x55,
            // Load SLOAD(1) and SLOAD(4) into mem[0x80], mem[0xA0]
            0x60, 0x01, 0x54, 0x60, 0x80, 0x52, 0x60, 0x04, 0x54, 0x60, 0xA0, 0x52,
            // RETURN(0x20, 0xA0)
            0x60, 0xA0, 0x60, 0x20, 0xF3,
        ]);

        let slot = |n: u64| H256::from_low_u64_be(n);
        for fork in [Fork::Prague, Fork::Amsterdam] {
            let (report, state) = run_both_dispatchers(
                &[
                    (parent_addr, parent.clone()),
                    (child_revert_addr, child_revert.clone()),
                ],
                parent_addr,
                fork,
                30_000_000,
                &[],
            );
            assert!(
                matches!(report.result, crate::errors::TxResult::Success),
                "parent tx must succeed on {fork:?}: {:?}",
                report.result
            );
            assert_eq!(report.output.len(), 160, "expected 5 returned words");
            // createA_res == 0, createB_res == 0, call_ok == 0, SLOAD(1) == 0x1111, SLOAD(4) == 0x4444
            assert_eq!(U256::from_big_endian(&report.output[0..32]), U256::zero());
            assert_eq!(U256::from_big_endian(&report.output[32..64]), U256::zero());
            assert_eq!(U256::from_big_endian(&report.output[64..96]), U256::zero());
            assert_eq!(
                U256::from_big_endian(&report.output[96..128]),
                U256::from(0x1111)
            );
            assert_eq!(
                U256::from_big_endian(&report.output[128..160]),
                U256::from(0x4444)
            );
            // Parent committed slots 1 and 4; child slot 3 rolled back.
            let parent_storage = &state.get(&parent_addr).unwrap().3;
            assert_eq!(parent_storage.get(&slot(1)), Some(&U256::from(0x1111)));
            assert_eq!(parent_storage.get(&slot(4)), Some(&U256::from(0x4444)));
            assert_eq!(parent_storage.len(), 2);
            assert!(
                state
                    .get(&child_revert_addr)
                    .is_none_or(|entry| entry.3.is_empty()),
                "reverting child SSTORE must roll back on {fork:?}"
            );
            if fork == Fork::Amsterdam {
                // Exactly 2 surviving fresh SSTOREs on parent (all 3 nested SSTOREs + 2 failed
                // CREATEs rolled back their state gas): verify exact EIP-8037 net state_gas_used.
                let expected_state_gas = 2
                    * crate::gas_cost::STATE_BYTES_PER_STORAGE_SET
                    * crate::gas_cost::cost_per_state_byte(30_000_000);
                assert_eq!(
                    report.state_gas_used, expected_state_gas,
                    "Amsterdam net state_gas_used must reflect only the 2 surviving parent SSTOREs"
                );
            } else {
                assert_eq!(report.state_gas_used, 0);
            }
        }
    }

    #[test]
    fn tco_matches_canonical_on_deferred_gas_fault_ordering_and_memory_grow_edges() {
        let target = Address::from_low_u64_be(0x6001);

        // Sweep tight gas budgets across deferred-gas debt vs underflow/overflow/revert/invalid/grow/copy/OOB.
        let cases: &[(&str, Vec<u8>)] = &[
            ("debt_vs_underflow_add", vec![0x60, 0x01, 0x01]),
            ("zero_gas_vs_underflow_add", vec![0x60, 0x01, 0x50, 0x01]),
            ("debt_vs_revert", vec![0x5F, 0x5F, 0xFD]),
            ("debt_vs_invalid", vec![0x60, 0x01, 0xFE]),
            (
                "debt_gas_stop",
                vec![0x60, 0x01, 0x60, 0x02, 0x01, 0x5A, 0x00],
            ),
            ("debt_mload_grow", vec![0x60, 0x01, 0x60, 0x80, 0x51, 0x00]),
            ("debt_mstore_grow", vec![0x60, 0x42, 0x60, 0x80, 0x52, 0x00]),
            (
                "debt_mstore8_grow",
                vec![0x60, 0x42, 0x60, 0x80, 0x53, 0x00],
            ),
            ("debt_mcopy_zero", vec![0x5F, 0x5F, 0x5F, 0x5E, 0x00]),
            ("debt_calldatacopy_zero", vec![0x5F, 0x5F, 0x5F, 0x37, 0x00]),
            ("debt_codecopy_zero", vec![0x5F, 0x5F, 0x5F, 0x39, 0x00]),
            (
                "debt_mcopy_grow",
                vec![0x60, 0x20, 0x5F, 0x60, 0x40, 0x5E, 0x00],
            ),
            (
                "debt_calldatacopy",
                vec![0x60, 0x20, 0x5F, 0x60, 0x40, 0x37, 0x00],
            ),
            (
                "debt_codecopy",
                vec![0x60, 0x20, 0x5F, 0x60, 0x40, 0x39, 0x00],
            ),
            (
                "debt_returndatacopy_oob",
                vec![0x60, 0x01, 0x5F, 0x5F, 0x3E, 0x00],
            ),
            (
                "debt_returndatacopy_len0_oob",
                vec![0x5F, 0x60, 0x01, 0x5F, 0x3E, 0x00],
            ),
        ];

        for (_label, bc) in cases {
            for gas in 21_000..21_060 {
                run_both_dispatchers(&[(target, bc.clone())], target, Fork::Prague, gas, &[]);
            }
        }
        // Also sweep CALLDATACOPY with non-empty calldata (3 nonzero bytes -> 21_120 EIP-7623 floor).
        for gas in 21_120..21_190 {
            run_both_dispatchers(
                &[(target, vec![0x60, 0x20, 0x5F, 0x60, 0x40, 0x37, 0x00])],
                target,
                Fork::Prague,
                gas,
                &[1, 2, 3],
            );
        }

        // Split-path memory grow edge cases: huge offsets (U256::MAX, u64::MAX, 1<<40/41 -> huge cost)
        // plus unaligned offsets (33 -> 96) and big-endian word semantics across grows.
        let mut huge_offsets = Vec::new();
        let mut bc_mload_max = vec![0x7F];
        bc_mload_max.extend_from_slice(&[0xFF; 32]);
        bc_mload_max.push(0x51);
        huge_offsets.push(bc_mload_max);
        huge_offsets.push(vec![
            0x60, 0x01, 0x67, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x52,
        ]);
        huge_offsets.push(vec![
            0x60, 0xAB, 0x65, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x53,
        ]);
        huge_offsets.push(vec![0x65, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x51]);
        huge_offsets.push(vec![
            0x63, 0xDE, 0xAD, 0xBE, 0xEF, 0x60, 0x00,
            0x52, // MSTORE(0, 0xdeadbeef) -> grow 32
            0x60, 0x77, 0x60, 0x20, 0x53, // MSTORE8(32, 0x77) -> grow 64
            0x61, 0xCA, 0xFE, 0x60, 0x21, 0x52, // MSTORE(33, 0xcafe) -> grow 96
            0x60, 0x20, 0x51, // MLOAD(32) in-bounds
            0x60, 0x00, 0x52, // overwrite mem[0..32]
            0x60, 0x60, 0x5F, 0xF3, // RETURN(0, 96)
        ]);
        for bc in huge_offsets {
            run_both_dispatchers(&[(target, bc)], target, Fork::Osaka, 1_000_000, &[]);
        }
    }

    #[test]
    fn tco_matches_canonical_on_all_fused_pairs_and_stack_limits() {
        let target = Address::from_low_u64_be(0x6002);

        let fill_stack = |count: usize, suffix: &[u8]| -> Vec<u8> {
            let mut bc = vec![0x5F; count];
            bc.extend_from_slice(suffix);
            bc
        };

        // Test peak intermediate stack depth (+2 or +1) at 0, 1, 2, 4, 1022, 1023, 1024 items.
        let fused_suffixes: &[Vec<u8>] = &[
            vec![0x80, 0x60, 0x0F, 0x16, 0x00],
            vec![0x80, 0x60, 0x04, 0x1C, 0x00],
            vec![0x80, 0x60, 0x04, 0x1B, 0x00],
            vec![0x80, 0x60, 0x01, 0x01, 0x00],
            vec![0x80, 0x61, 0x00, 0x00, 0x57, 0x00],
            vec![
                0x80, 0x63, 0x11, 0x22, 0x33, 0x44, 0x14, 0x61, 0x00, 0x00, 0x57, 0x00,
            ],
            vec![0x80, 0x15, 0x15, 0x61, 0x00, 0x00, 0x57, 0x00],
            vec![0x81, 0x11, 0x61, 0x00, 0x00, 0x57, 0x00],
            vec![0x15, 0x61, 0x00, 0x00, 0x57, 0x00],
            vec![0x5F, 0x5F, 0x00],
            vec![0x80, 0x80, 0x00],
            vec![0x81, 0x83, 0x00],
            vec![0x60, 0x01, 0x90, 0x03, 0x00],
            vec![0x60, 0x40, 0x51, 0x00],
        ];

        for suffix in fused_suffixes {
            for depth in [0usize, 1, 2, 4, 1022, 1023, 1024] {
                let bc = fill_stack(depth, suffix);
                run_both_dispatchers(&[(target, bc)], target, Fork::Osaka, 1_000_000, &[]);
            }
        }

        // Exercise every single truncated PUSH1..PUSH32 (0x60..=0x7F) at exact EOF to verify
        // BYTECODE_PADDING (33) zero-padding and exact pushed stack words across all push widths.
        for push_op in 0x60u8..=0x7Fu8 {
            let push_width = usize::from(push_op - 0x5F);
            for bc in [vec![push_op], vec![push_op, 0xAB]] {
                run_both_dispatchers(&[(target, bc.clone())], target, Fork::Osaka, 100_000, &[]);

                // Verify the exact zero-padded U256 left on the stack matches run_dispatch_fast.
                let sender = Address::from_low_u64_be(0x1001);
                let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id: 1,
                    nonce: 0,
                    max_priority_fee_per_gas: 0,
                    max_fee_per_gas: 1,
                    gas_limit: 100_000,
                    to: TxKind::Call(target),
                    ..Default::default()
                });
                let code = Code::from_bytecode_unchecked(
                    Bytes::copy_from_slice(&bc),
                    H256(ethrex_crypto::keccak::keccak_hash(&bc)),
                );
                let make_env = || {
                    let mut env = Environment {
                        origin: sender,
                        gas_limit: 100_000,
                        block_gas_limit: 30_000_000,
                        ..Default::default()
                    };
                    env.config.fork = Fork::Osaka;
                    env
                };
                let mut db_tco = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code.clone())],
                }));
                let mut vm_tco = VM::new(
                    make_env(),
                    &mut db_tco,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    &NativeCrypto,
                    None,
                )
                .unwrap();
                vm_tco.prepare_execution().unwrap();
                let res_tco = vm_tco.run_dispatch_tco().unwrap();

                let mut db_fast = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code)],
                }));
                let mut vm_fast = VM::new(
                    make_env(),
                    &mut db_fast,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    &NativeCrypto,
                    None,
                )
                .unwrap();
                vm_fast.prepare_execution().unwrap();
                let res_fast = vm_fast.run_dispatch_fast().unwrap();

                assert_eq!(res_tco, res_fast);
                assert_eq!(
                    vm_tco.current_call_frame.stack, vm_fast.current_call_frame.stack,
                    "truncated PUSH{push_width} stack mismatch for bc={bc:02x?}"
                );
                let mut expected_bytes = [0u8; 32];
                if bc.len() == 2 {
                    expected_bytes[32 - push_width] = 0xAB;
                }
                assert_eq!(
                    vm_tco.current_call_frame.stack.pop1().unwrap(),
                    U256::from_big_endian(&expected_bytes),
                    "truncated PUSH{push_width} word mismatch for bc={bc:02x?}"
                );
            }
        }

        // Pre-grown in-bounds owned CALLDATACOPY with zero-filled tail (memory pre-filled with 0xFF
        // so zero-padding past calldata.len() is explicitly observable).
        let owned_calldatacopy_bc = vec![
            0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // PUSH32 all-0xFF
            0x80, 0x5F, 0x52, // DUP1; MSTORE(0x00, 0xFF..FF)
            0x60, 0x20, 0x52, // MSTORE(0x20, 0xFF..FF) -> pre-grown 64B all 0xFF
            // CALLDATACOPY(dst=0x04, src=0x02, len=0x28) over 7-byte owned calldata -> 5 copied + 35 zeroed
            0x60, 0x28, 0x60, 0x02, 0x60, 0x04, 0x37, 0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
        ];
        let (cdc_report, _) = run_both_dispatchers(
            &[(target, owned_calldatacopy_bc)],
            target,
            Fork::Osaka,
            100_000,
            &[0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70],
        );
        assert!(matches!(
            cdc_report.result,
            crate::errors::TxResult::Success
        ));
        assert_eq!(cdc_report.output.len(), 64);
        assert_eq!(&cdc_report.output[0..4], &[0xFF; 4]);
        assert_eq!(&cdc_report.output[4..9], &[0x30, 0x40, 0x50, 0x60, 0x70]);
        assert_eq!(&cdc_report.output[9..44], &[0x00; 35]);
        assert_eq!(&cdc_report.output[44..64], &[0xFF; 20]);

        // Pre-grown in-bounds overlapping MCOPY (both forward dst > src and backward dst < src).
        let overlap_mcopy_bc = vec![
            0x7F, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
            0x0E, 0x0F, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B,
            0x1C, 0x1D, 0x1E, 0x1F, 0x20, 0x5F, 0x52, // mem[0..32] = 0x01..0x20
            0x5F, 0x60, 0x20, 0x52, // grow to 64B (mem[32..64] = 0)
            // Forward overlap: MCOPY(dst=8, src=0, len=24) -> mem[8..32] = 0x01..0x18
            0x60, 0x18, 0x5F, 0x60, 0x08, 0x5E,
            // Backward overlap: MCOPY(dst=4, src=8, len=24) -> mem[4..28] = old mem[8..32]
            0x60, 0x18, 0x60, 0x08, 0x60, 0x04, 0x5E, 0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
        ];
        let (mcopy_report, _) = run_both_dispatchers(
            &[(target, overlap_mcopy_bc)],
            target,
            Fork::Osaka,
            100_000,
            &[],
        );
        assert!(matches!(
            mcopy_report.result,
            crate::errors::TxResult::Success
        ));
        assert_eq!(mcopy_report.output.len(), 64);
        assert_eq!(&mcopy_report.output[0..4], &[0x01, 0x02, 0x03, 0x04]);
        let expected_mid: Vec<u8> = (1u8..=24u8).collect();
        assert_eq!(&mcopy_report.output[4..28], expected_mid.as_slice());
        assert_eq!(&mcopy_report.output[28..32], &[0x15, 0x16, 0x17, 0x18]);

        // Pre-grown in-bounds CODECOPY with zero-filled tail past bytecode EOF.
        let mut codecopy_bc = vec![
            0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // PUSH32 all-0xFF
            0x80, 0x5F, 0x52, // mem[0..32] = 0xFF
            0x60, 0x20, 0x52, // mem[32..64] = 0xFF (pre-grown 64B)
            // CODECOPY(dst=0x04, src=code_len - 4, len=0x20) -> 4 real trailing bytes + 28 zero bytes
            0x60, 0x20, 0x60, 0x00, 0x60, 0x04, 0x39, // src offset patched below
            0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
            0xCA, 0xFE, 0xBA, 0xBE, // 4 sentinel bytes at exact EOF
        ];
        let src_off = (codecopy_bc.len() - 4) as u8;
        codecopy_bc[42] = src_off;
        let (cc_report, _) =
            run_both_dispatchers(&[(target, codecopy_bc)], target, Fork::Osaka, 100_000, &[]);
        assert!(matches!(cc_report.result, crate::errors::TxResult::Success));
        assert_eq!(cc_report.output.len(), 64);
        assert_eq!(&cc_report.output[0..4], &[0xFF; 4]);
        assert_eq!(&cc_report.output[4..8], &[0xCA, 0xFE, 0xBA, 0xBE]);
        assert_eq!(&cc_report.output[8..36], &[0x00; 28]);
        assert_eq!(&cc_report.output[36..64], &[0xFF; 28]);

        // Exercise CallerMemory CALLDATALOAD (full word, partial tail < 32B, past-end, U256::MAX),
        // CallerMemory CALLDATACOPY, child memory growth forcing Vec reallocation, immediate post-call
        // cached MLOAD before any parent grow, and nonzero in-bounds RETURNDATACOPY.
        let callee_addr = Address::from_low_u64_be(0x6003);
        let callee = vec![
            0x5F, 0x35, // PUSH0; CALLDATALOAD (offset 0, full 32B)
            0x60, 0x04, 0x35, // PUSH1 4; CALLDATALOAD (offset 4, 33B left -> full 32B)
            0x60, 0x20, 0x35, // PUSH1 32; CALLDATALOAD (partial tail: 5 bytes left!)
            0x60, 0x80, 0x35, // PUSH1 128; CALLDATALOAD (past-end -> 0)
            0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x35, // U256::MAX; CALLDATALOAD -> 0
            0x01, 0x01, 0x01, 0x01, // sum all 5 loaded words
            0x60, 0x40, 0x52, // MSTORE(0x40, sum) -> grow child mem to 0x60
            0x60, 0x28, 0x60, 0x03, 0x5F, 0x37, // CALLDATACOPY(0, 3, 40) zero-padded tail
            0x60, 0x40, 0x51, 0x5F, 0x51, 0x01, // MLOAD(0) + MLOAD(0x40)
            0x5F, 0x52, // MSTORE(0, combined)
            // Grow child memory aggressively (to 0x1020) so the shared backing Vec<u8> reallocates.
            0x60, 0x01, 0x61, 0x10, 0x00, 0x52, 0x60, 0x60, 0x5F, 0xF3, // RETURN(0, 96)
        ];
        let mut caller = vec![
            0x7F, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
            0x0E, 0x0F, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B,
            0x1C, 0x1D, 0x1E, 0x1F, 0x20, 0x5F, 0x52, // mem[0..32]
            0x64, 0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0x60, 0xD8, 0x1B, 0x60, 0x20,
            0x52, // mem[32..37]
            // Pre-grow parent memory to 0x140 BEFORE STATICCALL so post-call MLOAD and
            // RETURNDATACOPY both hit in-bounds cached paths without triggering any parent grow.
            0x5F, 0x61, 0x01, 0x20, 0x52, 0x60, 0x60, 0x60, 0x80, 0x60, 0x25, 0x5F, 0x73,
        ];
        caller.extend_from_slice(callee_addr.as_bytes());
        caller.extend_from_slice(&[
            0x5A, 0xFA, // GAS; STATICCALL
            // Immediately execute in-bounds cached MLOAD(0) BEFORE any parent memory write/grow
            // (directly validates refresh_cached_base after child Vec reallocation).
            0x5F, 0x51, // stack: [ok, MLOAD(0)]
            // Nonzero in-bounds RETURNDATACOPY(dst=0x40, src=0x00, len=0x40) into pre-grown mem.
            0x60, 0x40, 0x5F, 0x60, 0x40, 0x3E, 0x61, 0x01, 0x00,
            0x52, // MSTORE(0x100, MLOAD(0))
            0x60, 0xE0, 0x52, // MSTORE(0xE0, ok)
            0x61, 0x01, 0x20, 0x5F, 0xF3, // RETURN(0, 0x120)
        ]);
        let (report, _) = run_both_dispatchers(
            &[(target, caller), (callee_addr, callee)],
            target,
            Fork::Osaka,
            1_000_000,
            &[],
        );
        assert!(matches!(report.result, crate::errors::TxResult::Success));
        assert_eq!(report.output.len(), 0x120);
        // Verify RETURNDATACOPY(0x40, 0, 0x40) matched the callee's return data copied to 0x80..0xC0.
        assert_eq!(&report.output[0x40..0x80], &report.output[0x80..0xC0]);
        // Verify immediate post-call MLOAD(0) read the intact parent word from mem[0..32].
        assert_eq!(&report.output[0x100..0x120], &report.output[0x00..0x20]);
    }

    #[test]
    fn tco_matches_canonical_on_fork_gating_for_mcopy_blobbasefee_and_clz() {
        let target = Address::from_low_u64_be(0x6004);
        let bc_mcopy = vec![0x60, 0x20, 0x5F, 0x5F, 0x5E, 0x00];
        let bc_blob = vec![0x4A, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3];
        let bc_clz = vec![0x60, 0x0F, 0x1E, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3];

        for fork in [Fork::Shanghai, Fork::Cancun, Fork::Prague, Fork::Osaka] {
            for bc in [&bc_mcopy, &bc_blob, &bc_clz] {
                run_both_dispatchers(&[(target, bc.clone())], target, fork, 100_000, &[]);
            }
        }
    }

    #[test]
    fn tco_polls_cancel_check_at_most_once_on_exact_jump_gas_jumpdest_oog() {
        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x6005);

        // PUSH1 3; JUMP; JUMPDEST; STOP — exact 11 gas pays PUSH1 (3) + JUMP (8), 0 left for JUMPDEST (1).
        // PUSH1 1; PUSH1 6; JUMPI; STOP; JUMPDEST; STOP — exact 16 gas pays PUSH1 (3) + PUSH1 (3) + JUMPI (10), 0 left for JUMPDEST.
        let cases: &[(&str, &[u8], u64)] = &[
            ("push1_jump_exact_11", &[0x60, 0x03, 0x56, 0x5B, 0x00], 11),
            (
                "push1_jumpi_exact_16",
                &[0x60, 0x01, 0x60, 0x06, 0x57, 0x00, 0x5B, 0x00],
                16,
            ),
            (
                "iszero_push1_jumpi_exact_18",
                &[0x5F, 0x15, 0x60, 0x06, 0x57, 0x00, 0x5B, 0x00],
                18,
            ),
        ];

        for &(label, bc, exec_gas) in cases {
            let gas_limit = 21_000 + exec_gas;
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit,
                to: TxKind::Call(target),
                ..Default::default()
            });
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(bc),
                H256(ethrex_crypto::keccak::keccak_hash(bc)),
            );
            let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code)],
            }));
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Prague;

            let polls = AtomicUsize::new(0);
            let never_cancel = || {
                polls.fetch_add(1, Ordering::Relaxed);
                false
            };

            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            vm.cancel_check = Some(&never_cancel);
            let report = vm.execute().unwrap();

            assert!(
                matches!(
                    report.result,
                    crate::errors::TxResult::Revert(VMError::ExceptionalHalt(
                        ExceptionalHalt::OutOfGas
                    ))
                ),
                "{label}: expected OutOfGas on landing JUMPDEST, got {:?}",
                report.result
            );
            assert_eq!(
                polls.load(Ordering::Relaxed),
                1,
                "{label}: cancel_check must be polled exactly once, not twice"
            );
        }
    }

    #[test]
    fn tco_matches_canonical_on_expensive_arith_oog_and_u32_max_memory_offsets() {
        let target = Address::from_low_u64_be(0x6006);

        // Expensive arithmetic ops (DIV/SDIV/MOD/SMOD/ADDMOD/MULMOD) across exact gas boundaries.
        let arith_cases: &[Vec<u8>] = &[
            vec![0x60, 0x03, 0x60, 0x07, 0x04, 0x00],             // DIV
            vec![0x60, 0x03, 0x60, 0x07, 0x05, 0x00],             // SDIV
            vec![0x60, 0x03, 0x60, 0x07, 0x06, 0x00],             // MOD
            vec![0x60, 0x03, 0x60, 0x07, 0x07, 0x00],             // SMOD
            vec![0x60, 0x05, 0x60, 0x03, 0x60, 0x07, 0x08, 0x00], // ADDMOD
            vec![0x60, 0x05, 0x60, 0x03, 0x60, 0x07, 0x09, 0x00], // MULMOD
        ];
        for bc in arith_cases {
            for gas in 21_000..21_030 {
                run_both_dispatchers(&[(target, bc.clone())], target, Fork::Osaka, gas, &[]);
            }
        }

        // Offset = u32::MAX + 1 (0x1_0000_0000) for MLOAD/MSTORE/MSTORE8 -> VeryLargeNumber.
        let u32_plus_1_cases: &[Vec<u8>] = &[
            vec![0x64, 0x01, 0x00, 0x00, 0x00, 0x00, 0x51],
            vec![0x60, 0x42, 0x64, 0x01, 0x00, 0x00, 0x00, 0x00, 0x52],
            vec![0x60, 0x42, 0x64, 0x01, 0x00, 0x00, 0x00, 0x00, 0x53],
        ];
        for bc in u32_plus_1_cases {
            run_both_dispatchers(&[(target, bc.clone())], target, Fork::Osaka, 1_000_000, &[]);
        }
    }

    #[test]
    fn tco_checkpoints_gas_before_in_bounds_stores_zero_copies_and_untaken_jumpi() {
        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x6007);

        // Each case pre-grows 32 bytes of zeroed memory via MSTORE(0, 0) (PUSH0 PUSH0 MSTORE = 2+2+6 = 10 gas),
        // then executes an operation at an exact OOG boundary so the halted frame's memory and pc must
        // match run_dispatch_fast (no speculative memory mutation and no dispatching past OOG).
        let cases: &[(&str, Vec<u8>, u64)] = &[
            // Underfunded in-bounds MSTORE (PUSH1 0xAA; PUSH0; MSTORE = 3+2+3 = 8; give 7 -> 1 short)
            (
                "in_bounds_mstore_oog",
                vec![0x5F, 0x5F, 0x52, 0x60, 0xAA, 0x5F, 0x52, 0x00],
                17,
            ),
            // Underfunded in-bounds MSTORE8 (PUSH1 0xBB; PUSH0; MSTORE8 = 3+2+3 = 8; give 7)
            (
                "in_bounds_mstore8_oog",
                vec![0x5F, 0x5F, 0x52, 0x60, 0xBB, 0x5F, 0x53, 0x00],
                17,
            ),
            // Underfunded fused PUSH1 0 + MSTORE (PUSH1 0xCC; PUSH1 0; MSTORE = 3+3+3 = 9; give 8)
            (
                "in_bounds_push1_mstore_oog",
                vec![0x5F, 0x5F, 0x52, 0x60, 0xCC, 0x60, 0x00, 0x52, 0x00],
                18,
            ),
            // Zero-length MCOPY / CALLDATACOPY / CODECOPY followed by an extra op (PUSH0):
            // 10 (grow) + 2+2+2 (three PUSH0) + 3 (copy) = 19; give 18 -> must halt at copy, not PUSH0.
            (
                "zero_len_mcopy_checkpoint",
                vec![0x5F, 0x5F, 0x52, 0x5F, 0x5F, 0x5F, 0x5E, 0x5F, 0x00],
                18,
            ),
            (
                "zero_len_calldatacopy_checkpoint",
                vec![0x5F, 0x5F, 0x52, 0x5F, 0x5F, 0x5F, 0x37, 0x5F, 0x00],
                18,
            ),
            (
                "zero_len_codecopy_checkpoint",
                vec![0x5F, 0x5F, 0x52, 0x5F, 0x5F, 0x5F, 0x39, 0x5F, 0x00],
                18,
            ),
            // Untaken unfused JUMPI followed by PUSH0: 10 + 2 (cond=0) + 2 (dest=0) + 10 (JUMPI) = 24; give 23.
            (
                "untaken_jumpi_checkpoint",
                vec![0x5F, 0x5F, 0x52, 0x5F, 0x5F, 0x57, 0x5F, 0x00],
                23,
            ),
            // Untaken fused PUSH1 + JUMPI: 10 + 2 + 3 + 10 = 25; give 24.
            (
                "untaken_push1_jumpi_checkpoint",
                vec![0x5F, 0x5F, 0x52, 0x5F, 0x60, 0x00, 0x57, 0x5F, 0x00],
                24,
            ),
            // Untaken fused PUSH2 + JUMPI: 10 + 2 + 3 + 10 = 25; give 24.
            (
                "untaken_push2_jumpi_checkpoint",
                vec![0x5F, 0x5F, 0x52, 0x5F, 0x61, 0x00, 0x00, 0x57, 0x5F, 0x00],
                24,
            ),
            // Untaken fused ISZERO + PUSH1 + JUMPI (cond = 1 -> ISZERO = 0 -> untaken):
            // 10 + 3 (PUSH1 1) + 3 (ISZERO) + 3 (PUSH1 0) + 10 (JUMPI) = 29; give 28.
            (
                "untaken_iszero_push1_jumpi_checkpoint",
                vec![
                    0x5F, 0x5F, 0x52, 0x60, 0x01, 0x15, 0x60, 0x00, 0x57, 0x5F, 0x00,
                ],
                28,
            ),
            // Untaken fused ISZERO + PUSH2 + JUMPI: 29; give 28.
            (
                "untaken_iszero_push2_jumpi_checkpoint",
                vec![
                    0x5F, 0x5F, 0x52, 0x60, 0x01, 0x15, 0x61, 0x00, 0x00, 0x57, 0x5F, 0x00,
                ],
                28,
            ),
        ];

        for (label, bc, exec_gas) in cases {
            let gas_limit = 21_000 + exec_gas;
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit,
                to: TxKind::Call(target),
                ..Default::default()
            });
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(bc),
                H256(ethrex_crypto::keccak::keccak_hash(bc)),
            );
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                env
            };

            let mut db_tco = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code.clone())],
            }));
            let mut vm_tco = VM::new(
                make_env(),
                &mut db_tco,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            vm_tco.prepare_execution().unwrap();
            let res_tco = vm_tco.run_dispatch_tco().unwrap();

            let mut db_fast = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code)],
            }));
            let mut vm_fast = VM::new(
                make_env(),
                &mut db_fast,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            vm_fast.prepare_execution().unwrap();
            let res_fast = vm_fast.run_dispatch_fast().unwrap();

            assert_eq!(res_tco, res_fast, "{label}: ContextResult mismatch");
            assert_eq!(
                vm_tco.current_call_frame.pc, vm_fast.current_call_frame.pc,
                "{label}: halted pc mismatch (TCO dispatched past OOG checkpoint)"
            );
            assert_eq!(
                vm_tco.current_call_frame.memory.copy_contents(),
                vm_fast.current_call_frame.memory.copy_contents(),
                "{label}: halted frame memory mismatch (speculative write leaked)"
            );
            assert_eq!(
                vm_tco.current_call_frame.memory.copy_contents(),
                vec![0u8; 32],
                "{label}: frame memory must remain all zeros on OOG"
            );
        }
    }

    #[test]
    fn tco_matches_canonical_on_keccak256_native_custom_crypto_and_edges() {
        let target = Address::from_low_u64_be(0x7001);

        // 1. In-bounds KECCAK256: len=0 (with offset=0 and offset=U256::MAX), len=32, len=64
        //    (twice identical for keccak64 memo hit, plus mutated 64B), len=33, len=140 (>136B).
        let mut bc = vec![
            // Pre-grow memory to 0x100 (256B) with deterministic nonzero data
            0x7F, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
            0x0E, 0x0F, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B,
            0x1C, 0x1D, 0x1E, 0x1F, 0x20, 0x5F, 0x52, // mem[0x00..0x20]
            0x63, 0xDE, 0xAD, 0xBE, 0xEF, 0x60, 0x20, 0x52, // mem[0x20..0x40]
            0x63, 0xCA, 0xFE, 0xBA, 0xBE, 0x60, 0xE0, 0x52, // mem[0xE0..0x100] -> len=256
            // h0 = KECCAK256(0, 0)
            0x5F, 0x5F, 0x20,
            // h1 = KECCAK256(U256::MAX, 0) — offset must be ignored when len == 0
            0x5F, 0x7F,
        ];
        bc.extend_from_slice(&[0xFF; 32]);
        bc.extend_from_slice(&[
            0x20, // KECCAK256(U256::MAX, 0)
            // h2 = KECCAK256(0, 32)
            0x60, 0x20, 0x5F, 0x20, // h3 = KECCAK256(0, 64) (first 64B)
            0x60, 0x40, 0x5F, 0x20, // h4 = KECCAK256(0, 64) (repeat 64B -> keccak64 memo hit)
            0x60, 0x40, 0x5F, 0x20, // h5 = KECCAK256(1, 33) (unaligned 2 words)
            0x60, 0x21, 0x60, 0x01, 0x20, // h6 = KECCAK256(0, 140) (multi-block > 136B)
            0x60, 0x8C, 0x5F, 0x20, // Mutate mem[0x20] and re-hash 64B -> h7
            0x60, 0x99, 0x60, 0x20, 0x52, 0x60, 0x40, 0x5F, 0x20,
            // Out-of-bounds KECCAK256(0x120, 64) -> triggers memory expansion via op_cold_sync
            0x60, 0x40, 0x61, 0x01, 0x20, 0x20,
            // Combine all 9 hashes with XOR + ADD and return 32 bytes
            0x18, 0x01, 0x18, 0x01, 0x18, 0x01, 0x18, 0x01, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ]);

        for fork in [
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
        ] {
            let (report, _) =
                run_both_dispatchers(&[(target, bc.clone())], target, fork, 500_000, &[]);
            assert!(matches!(report.result, crate::errors::TxResult::Success));
            assert_eq!(report.output.len(), 32);
        }

        // 2. Exact OOG boundaries, deferred gas debt, stack underflow, and huge offset/len.
        let edge_cases: &[Vec<u8>] = &[
            vec![0x5F, 0x5F, 0x20, 0x00],                         // len=0 OOG sweep
            vec![0x5F, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0x20, 0x00], // len=32 in-bounds OOG sweep
            vec![0x5F, 0x60, 0x20, 0x52, 0x60, 0x40, 0x5F, 0x20, 0x00], // len=64 in-bounds OOG sweep
            vec![0x5F, 0x20],                                           // StackUnderflow
            vec![
                0x60, 0x01, 0x67, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x20,
            ], // overflow
        ];
        for case in edge_cases {
            for gas in 21_000..21_080 {
                run_both_dispatchers(&[(target, case.clone())], target, Fork::Osaka, gas, &[]);
            }
        }

        // 3. Custom Crypto provider (is_native_keccak256() == false): must bail to op_cold_sync
        //    and invoke custom Crypto::keccak256 for len > 0, while len == 0 returns EMPTY_KECCAK.
        #[derive(Debug)]
        struct CountingCrypto {
            calls: AtomicUsize,
        }
        impl ethrex_crypto::Crypto for CountingCrypto {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let mut h = ethrex_crypto::keccak::keccak_hash(input);
                h[0] ^= 0xA5; // distinguishable from NativeCrypto
                h
            }
        }

        let custom_bc = vec![
            0x60, 0x42, 0x5F, 0x52, // MSTORE(0, 0x42)
            0x60, 0x20, 0x5F, 0x20, // KECCAK256(0, 32) -> calls custom crypto
            0x5F, 0x5F, 0x20, // KECCAK256(0, 0) -> empty const (no crypto call)
            0x18, // XOR
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        let sender = Address::from_low_u64_be(0x1001);
        let code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&custom_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&custom_bc)),
        );
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 200_000,
            to: TxKind::Call(target),
            ..Default::default()
        });
        let make_env = || {
            let mut env = Environment {
                origin: sender,
                gas_limit: 200_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            env
        };

        let crypto_tco = CountingCrypto {
            calls: AtomicUsize::new(0),
        };
        let mut db_tco = GeneralizedDatabase::new(Arc::new(MultiContractDb {
            sender,
            contracts: vec![(target, code.clone())],
        }));
        let mut vm_tco = VM::new(
            make_env(),
            &mut db_tco,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &crypto_tco,
            None,
        )
        .unwrap();
        let rep_tco = vm_tco.execute().unwrap();

        let crypto_ref = CountingCrypto {
            calls: AtomicUsize::new(0),
        };
        let mut db_ref = GeneralizedDatabase::new(Arc::new(MultiContractDb {
            sender,
            contracts: vec![(target, code)],
        }));
        let mut vm_ref = VM::new(
            make_env(),
            &mut db_ref,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &crypto_ref,
            None,
        )
        .unwrap();
        vm_ref.opcode_tracer.active = true;
        let rep_ref = vm_ref.execute().unwrap();

        assert_eq!(rep_tco.result, rep_ref.result);
        assert_eq!(rep_tco.gas_used, rep_ref.gas_used);
        assert_eq!(rep_tco.output, rep_ref.output);
        assert_eq!(crypto_tco.calls.load(Ordering::Relaxed), 1);
        assert_eq!(crypto_ref.calls.load(Ordering::Relaxed), 1);

        // 4. Provider isolation on 64-byte KECCAK256 (keccak64 thread-local memo):
        //    Test BOTH orders on the exact same 64-byte input on the same thread:
        //    (a) CountingCrypto first -> NativeCrypto second (custom digest must NOT poison memo!)
        //    (b) NativeCrypto first -> CountingCrypto second (native memo must NOT suppress custom hook!)
        let bc_64 = vec![
            0x63, 0x12, 0x34, 0x56, 0x78, 0x5F, 0x52, // mem[0x00..0x20]
            0x63, 0x9A, 0xBC, 0xDE, 0xF0, 0x60, 0x20, 0x52, // mem[0x20..0x40]
            0x60, 0x40, 0x5F, 0x20, // KECCAK256(0, 64)
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        let code_64 = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&bc_64),
            H256(ethrex_crypto::keccak::keccak_hash(&bc_64)),
        );
        let mut expected_64_input = [0u8; 64];
        expected_64_input[28..32].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        expected_64_input[60..64].copy_from_slice(&[0x9A, 0xBC, 0xDE, 0xF0]);
        let expected_native = ethrex_crypto::keccak::keccak_hash(expected_64_input);
        let mut expected_custom = expected_native;
        expected_custom[0] ^= 0xA5;

        let run_64_with = |crypto: &dyn ethrex_crypto::Crypto, traced: bool| {
            let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code_64.clone())],
            }));
            let mut vm = VM::new(
                make_env(),
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                crypto,
                None,
            )
            .unwrap();
            if traced {
                vm.opcode_tracer.active = true;
            }
            vm.execute().unwrap()
        };

        // Order A: Custom first -> Native singleton second (both TCO and canonical).
        let native = ethrex_crypto::native_crypto();
        assert!(native.is_native_keccak256());
        let custom_a = CountingCrypto {
            calls: AtomicUsize::new(0),
        };
        let rep_custom_a = run_64_with(&custom_a, false);
        assert_eq!(rep_custom_a.output.as_ref(), &expected_custom[..]);
        assert_eq!(custom_a.calls.load(Ordering::Relaxed), 1);

        let rep_native_after_custom = run_64_with(native, false);
        assert_eq!(
            rep_native_after_custom.output.as_ref(),
            &expected_native[..],
            "native_crypto() must never observe a custom provider's 64-byte digest from keccak64 memo"
        );

        // Order B: Native first (warms keccak64 memo) -> Custom second (both TCO and canonical).
        let custom_b_tco = CountingCrypto {
            calls: AtomicUsize::new(0),
        };
        let rep_custom_b_tco = run_64_with(&custom_b_tco, false);
        assert_eq!(rep_custom_b_tco.output.as_ref(), &expected_custom[..]);
        assert_eq!(
            custom_b_tco.calls.load(Ordering::Relaxed),
            1,
            "keccak64 memo must not suppress custom Crypto hook on TCO path"
        );

        let custom_b_ref = CountingCrypto {
            calls: AtomicUsize::new(0),
        };
        let rep_custom_b_ref = run_64_with(&custom_b_ref, true);
        assert_eq!(rep_custom_b_ref.output.as_ref(), &expected_custom[..]);
        assert_eq!(
            custom_b_ref.calls.load(Ordering::Relaxed),
            1,
            "keccak64 memo must not suppress custom Crypto hook on canonical path"
        );

        // Wrapper embedding `native_crypto()` with a custom `keccak256` override must bypass TCO
        // native fast path and match canonical output identically.
        #[derive(Debug)]
        struct NativeWrapper(&'static dyn ethrex_crypto::Crypto);
        impl ethrex_crypto::Crypto for NativeWrapper {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                let mut h = self.0.keccak256(input);
                h[0] ^= 0xA5;
                h
            }
        }
        let wrapper = NativeWrapper(native);
        let rep_wrap_tco = run_64_with(&wrapper, false);
        let rep_wrap_ref = run_64_with(&wrapper, true);
        assert_eq!(rep_wrap_tco.output.as_ref(), &expected_custom[..]);
        assert_eq!(rep_wrap_tco.output, rep_wrap_ref.output);
        assert_eq!(rep_wrap_tco.gas_used, rep_wrap_ref.gas_used);
    }

    #[test]
    fn tco_matches_canonical_on_tload_tstore_static_revert_and_forks() {
        let parent_addr = Address::from_low_u64_be(0x7101);
        let child_revert_addr = Address::from_low_u64_be(0x7102);
        let child_commit_addr = Address::from_low_u64_be(0x7103);
        let child_static_tstore_addr = Address::from_low_u64_be(0x7104);
        let child_static_tload_addr = Address::from_low_u64_be(0x7105);

        // Child 1: TSTORE(1, 0xBBBB); TSTORE(2, 0xCCCC); REVERT(0, 0)
        let child_revert = vec![
            0x61, 0xBB, 0xBB, 0x60, 0x01, 0x5D, // TSTORE(1, 0xBBBB)
            0x61, 0xCC, 0xCC, 0x60, 0x02, 0x5D, // TSTORE(2, 0xCCCC)
            0x5F, 0x5F, 0xFD, // REVERT(0, 0)
        ];
        // Child 2 (called via DELEGATECALL): TLOAD(1); TSTORE(1, 0xDDDD); RETURN
        let child_commit = vec![
            0x60, 0x01, 0x5C, // TLOAD(1)
            0x61, 0xDD, 0xDD, 0x60, 0x01, 0x5D, // TSTORE(1, 0xDDDD)
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        // Child 3 (called via STATICCALL): executes only TSTORE (no TLOAD) -> must fault in static
        let child_static_tstore = vec![
            0x61, 0xDD, 0xDD, 0x60, 0x01, 0x5D, // TSTORE(1, 0xDDDD)
            0x00,
        ];
        // Child 4: if calldatasize != 0 -> TSTORE(1, 0x5555); STOP
        //          if calldatasize == 0 -> TLOAD(1); MSTORE(0); RETURN(0, 32) (succeeds in STATICCALL)
        let child_static_tload = vec![
            0x36, 0x60, 0x0F, 0x57, // CALLDATASIZE; PUSH1 0x0F; JUMPI
            0x60, 0x01, 0x5C, // TLOAD(1)
            0x5F, 0x52, // MSTORE(0)
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
            0x00, 0x00, // padding
            0x5B, // JUMPDEST (0x0F)
            0x61, 0x55, 0x55, 0x60, 0x01, 0x5D, // TSTORE(1, 0x5555)
            0x00, // STOP
        ];

        // Parent:
        // 1. TLOAD(1) on empty map (fast empty path -> 0)
        // 2. TSTORE(1, 0xAAAA), TLOAD(1) (non-empty hit -> 0xAAAA), TLOAD(9) (miss -> 0)
        // 3. DELEGATECALL child_revert (reverts -> rolls back TSTORE(1, 0xBBBB) & TSTORE(2, 0xCCCC))
        // 4. TLOAD(1) == 0xAAAA, TLOAD(2) == 0
        // 5. STATICCALL child_static_tstore (TSTORE-only child in static -> fails, ok = 0)
        // 6. DELEGATECALL child_commit (commits -> TLOAD(1) == 0xDDDD)
        // 7. CALL child_static_tload with 1B calldata (seeds slot 1 = 0x5555), then
        //    STATICCALL child_static_tload with 0B calldata (TLOAD-only in static -> ok = 1, ret = 0x5555)
        let mut parent = vec![
            0x60, 0x01, 0x5C, 0x5F, 0x52, // mem[0x00] = TLOAD(1) (0)
            0x61, 0xAA, 0xAA, 0x60, 0x01, 0x5D, // TSTORE(1, 0xAAAA)
            0x60, 0x01, 0x5C, 0x60, 0x20, 0x52, // mem[0x20] = TLOAD(1) (0xAAAA)
            0x60, 0x09, 0x5C, 0x60, 0x40, 0x52, // mem[0x40] = TLOAD(9) (0)
            // DELEGATECALL child_revert
            0x5F, 0x5F, 0x5F, 0x5F, 0x73,
        ];
        parent.extend_from_slice(child_revert_addr.as_bytes());
        parent.extend_from_slice(&[
            0x5A, 0xF4, // GAS; DELEGATECALL
            0x50, // POP ok
            0x60, 0x01, 0x5C, 0x60, 0x60, 0x52, // mem[0x60] = TLOAD(1) (must still be 0xAAAA)
            0x60, 0x02, 0x5C, 0x60, 0x80, 0x52, // mem[0x80] = TLOAD(2) (must be 0)
            // STATICCALL child_static_tstore -> must fail (ok = 0)
            0x5F, 0x5F, 0x5F, 0x5F, 0x73,
        ]);
        parent.extend_from_slice(child_static_tstore_addr.as_bytes());
        parent.extend_from_slice(&[
            0x5A, 0xFA, // GAS; STATICCALL
            0x60, 0xA0, 0x52, // mem[0xA0] = static_tstore_ok (0)
            // DELEGATECALL child_commit -> must succeed (ok = 1)
            0x5F, 0x5F, 0x5F, 0x5F, 0x73,
        ]);
        parent.extend_from_slice(child_commit_addr.as_bytes());
        parent.extend_from_slice(&[
            0x5A, 0xF4, // GAS; DELEGATECALL
            0x60, 0xC0, 0x52, // mem[0xC0] = commit_ok (1)
            0x60, 0x01, 0x5C, 0x60, 0xE0, 0x52, // mem[0xE0] = TLOAD(1) (0xDDDD)
            // CALL child_static_tload(argsSize=1) to seed child's transient slot 1 = 0x5555
            0x5F, 0x5F, 0x60, 0x01, 0x5F, 0x5F, 0x73,
        ]);
        parent.extend_from_slice(child_static_tload_addr.as_bytes());
        parent.extend_from_slice(&[
            0x5A, 0xF1, 0x50, // GAS; CALL; POP
            // STATICCALL child_static_tload(argsSize=0, retOffset=0x100, retSize=0x20) -> ok = 1
            0x60, 0x20, 0x61, 0x01, 0x00, 0x5F, 0x5F, 0x73,
        ]);
        parent.extend_from_slice(child_static_tload_addr.as_bytes());
        parent.extend_from_slice(&[
            0x5A, 0xFA, // GAS; STATICCALL
            0x61, 0x01, 0x20, 0x52, // mem[0x120] = static_tload_ok (1)
            0x61, 0x01, 0x40, 0x5F, 0xF3, // RETURN(0, 320)
        ]);

        for fork in [
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
        ] {
            let (report, _) = run_both_dispatchers(
                &[
                    (parent_addr, parent.clone()),
                    (child_revert_addr, child_revert.clone()),
                    (child_commit_addr, child_commit.clone()),
                    (child_static_tstore_addr, child_static_tstore.clone()),
                    (child_static_tload_addr, child_static_tload.clone()),
                ],
                parent_addr,
                fork,
                500_000,
                &[],
            );
            if fork == Fork::Shanghai {
                assert!(matches!(
                    report.result,
                    crate::errors::TxResult::Revert(crate::errors::VMError::ExceptionalHalt(
                        crate::errors::ExceptionalHalt::InvalidOpcode
                    ))
                ));
                // Also verify Shanghai gates TSTORE independently (starting directly with TSTORE).
                let (tstore_only_report, _) = run_both_dispatchers(
                    &[(child_static_tstore_addr, child_static_tstore.clone())],
                    child_static_tstore_addr,
                    Fork::Shanghai,
                    200_000,
                    &[],
                );
                assert!(matches!(
                    tstore_only_report.result,
                    crate::errors::TxResult::Revert(crate::errors::VMError::ExceptionalHalt(
                        crate::errors::ExceptionalHalt::InvalidOpcode
                    ))
                ));
            } else {
                assert!(matches!(report.result, crate::errors::TxResult::Success));
                assert_eq!(
                    U256::from_big_endian(&report.output[0x00..0x20]),
                    U256::zero()
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0x20..0x40]),
                    U256::from(0xAAAA)
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0x40..0x60]),
                    U256::zero()
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0x60..0x80]),
                    U256::from(0xAAAA)
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0x80..0xA0]),
                    U256::zero()
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0xA0..0xC0]),
                    U256::zero()
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0xC0..0xE0]),
                    U256::one()
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0xE0..0x100]),
                    U256::from(0xDDDD)
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0x100..0x120]),
                    U256::from(0x5555)
                );
                assert_eq!(
                    U256::from_big_endian(&report.output[0x120..0x140]),
                    U256::one()
                );
            }
        }

        // Exact OOG sweeps & underflow for TLOAD/TSTORE.
        for bc in [
            vec![0x5F, 0x5C, 0x00],
            vec![0x60, 0x01, 0x5F, 0x5D, 0x5F, 0x5C, 0x00],
            vec![0x5C],
            vec![0x5F, 0x5D],
        ] {
            for gas in 21_000..21_220 {
                run_both_dispatchers(
                    &[(parent_addr, bc.clone())],
                    parent_addr,
                    Fork::Osaka,
                    gas,
                    &[],
                );
            }
        }
    }

    #[test]
    fn tco_matches_canonical_on_warm_sload_sstore_refunds_bal_tx_reads_and_reverts() {
        struct SeededStorageDb {
            sender: Address,
            contracts: Vec<(Address, Code)>,
            storage: BTreeMap<(Address, H256), U256>,
        }
        impl Database for SeededStorageDb {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.sender {
                    return Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64.pow(18)),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    });
                }
                for (c_addr, code) in &self.contracts {
                    if *c_addr == addr {
                        return Ok(AccountState {
                            nonce: 1,
                            balance: U256::zero(),
                            storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                            code_hash: code.hash,
                        });
                    }
                }
                Ok(AccountState::default())
            }
            fn get_storage_value(&self, addr: Address, key: H256) -> Result<U256, DatabaseError> {
                Ok(self.storage.get(&(addr, key)).copied().unwrap_or_default())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                for (_, code) in &self.contracts {
                    if code.hash == code_hash {
                        return Ok(code.clone());
                    }
                }
                Ok(Code::default())
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                for (_, code) in &self.contracts {
                    if code.hash == code_hash {
                        return Ok(CodeMetadata {
                            length: code.len() as u64,
                        });
                    }
                }
                Ok(CodeMetadata { length: 0 })
            }
        }

        let sender = Address::from_low_u64_be(0x1001);
        let parent_addr = Address::from_low_u64_be(0x7201);
        let child_addr = Address::from_low_u64_be(0x7202);

        // Pre-seed parent slots:
        // slot 1 = 0 (empty)
        // slot 2 = 0x1111 (nonzero)
        // slot 3 = 0x2222 (nonzero)
        // slot 4 = 0x3333 (nonzero)
        // slot 5 = 0x4444 (nonzero — will be pre-warmed via EIP-2930 access list!)
        let mut initial_storage = BTreeMap::new();
        initial_storage.insert((parent_addr, H256::from_low_u64_be(2)), U256::from(0x1111));
        initial_storage.insert((parent_addr, H256::from_low_u64_be(3)), U256::from(0x2222));
        initial_storage.insert((parent_addr, H256::from_low_u64_be(4)), U256::from(0x3333));
        initial_storage.insert((parent_addr, H256::from_low_u64_be(5)), U256::from(0x4444));

        // Child (called via DELEGATECALL then reverts):
        // Overwrites parent's warm slot 2 -> 0 (refund), writes cold slot 9 -> 0x9999, then REVERT(0, 32)
        let child_bc = vec![
            0x5F, 0x60, 0x02, 0x55, // SSTORE(2, 0) — warm clear
            0x61, 0x99, 0x99, 0x60, 0x09, 0x55, // SSTORE(9, 0x9999) — cold creation
            0x61, 0xFA, 0x11, 0x5F, 0x52, // MSTORE(0, 0xFA11)
            0x60, 0x20, 0x5F, 0xFD, // REVERT(0, 32)
        ];

        // Parent exercises EVERY warm SLOAD/SSTORE transition, 0-lookup repeat hits,
        // interleaved TSTORE/TLOAD, EIP-2930 pre-warmed slot 5, nested revert rollback, and staticcall.
        let mut parent_bc = vec![
            // Warm up slots 1..4 via cold SLOADs
            0x60, 0x01, 0x54, 0x50, // SLOAD(1) -> 0
            0x60, 0x02, 0x54, 0x50, // SLOAD(2) -> 0x1111
            0x60, 0x03, 0x54, 0x50, // SLOAD(3) -> 0x2222
            0x60, 0x04, 0x54, 0x50, // cold SLOAD(4) -> canonical warms slot 4 (0x3333)
            0x60, 0x04, 0x54,
            0x50, // warm SLOAD(4) -> TCO warm lookup populates last_slot_ptr
            // Third SLOAD(4) in the same TCO chain -> hits 0-hash-lookup last_slot_ptr populated by SLOAD!
            0x60, 0x04, 0x54, 0x60, 0xA0, 0x52, // mem[0xA0] = 0x3333
            // Slot 1: 0 -> 0 (noop) -> 0xAA (create 20k) -> 0xBB (dirty 100) -> 0 (restore empty +19900)
            0x5F, 0x60, 0x01, 0x55, 0x60, 0xAA, 0x60, 0x01, 0x55, 0x60, 0x01, 0x54,
            0x50, // warm SLOAD(1) after SSTORE -> 0xAA
            0x60, 0xBB, 0x60, 0x01, 0x55, 0x5F, 0x60, 0x01, 0x55,
            // Slot 2: 0x1111 -> 0x1111 (noop 100) -> 0x5555 (modify 2900) -> 0x1111 (restore +2800)
            0x61, 0x11, 0x11, 0x60, 0x02, 0x55, 0x61, 0x55, 0x55, 0x60, 0x02, 0x55, 0x61, 0x11,
            0x11, 0x60, 0x02, 0x55,
            // Slot 3: 0x2222 -> 0 (clear +4800) -> 0x7777 (reverse clear -4800) -> 0 (clear again +4800)
            0x5F, 0x60, 0x03, 0x55, 0x61, 0x77, 0x77, 0x60, 0x03, 0x55, 0x5F, 0x60, 0x03, 0x55,
            // Slot 4: 0x3333 -> 0 (clear +4800) -> 0x3333 (reverse clear + restore = -4800 + 2800)
            0x5F, 0x60, 0x04, 0x55, 0x61, 0x33, 0x33, 0x60, 0x04, 0x55,
            // Pre-warmed EIP-2930 slot 5: first SLOAD bails to load from DB, second hits TCO warm path
            0x60, 0x05, 0x54, 0x60, 0x05, 0x54, 0x01, 0x5F, 0x52, // mem[0] = 0x8888
            0x61, 0x55, 0x00, 0x60, 0x05, 0x55, // warm SSTORE(5, 0x5500)
            // DELEGATECALL child_addr (reverts -> rolls back slot 2 clear & slot 9)
            0x5F, 0x5F, 0x5F, 0x5F, 0x73,
        ];
        parent_bc.extend_from_slice(child_addr.as_bytes());
        parent_bc.extend_from_slice(&[
            0x5A, 0xF4, 0x50, // GAS; DELEGATECALL; POP
            // Re-read slot 2 (must still be 0x1111) and slot 9 (must be cold & 0!)
            0x60, 0x02, 0x54, 0x60, 0x20, 0x52, 0x60, 0x09, 0x54, 0x60, 0x40, 0x52,
            // Also verify slot 5 = 0x5500 and child revert data was 0xFA11
            0x60, 0x05, 0x54, 0x60, 0x60, 0x52, 0x60, 0x20, 0x5F, 0x60, 0x80,
            0x3E, // RETURNDATACOPY(0x80, 0, 32)
            0x60, 0xC0, 0x5F, 0xF3, // RETURN(0, 192)
        ]);

        let parent_code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&parent_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&parent_bc)),
        );
        let child_code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&child_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&child_bc)),
        );

        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 2_000_000,
            to: TxKind::Call(parent_addr),
            access_list: vec![(parent_addr, vec![H256::from_low_u64_be(5)])],
            ..Default::default()
        });

        for fork in [
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
        ] {
            let make_db = |enable_bal: bool, enable_reads: bool| {
                let mut db = GeneralizedDatabase::new(Arc::new(SeededStorageDb {
                    sender,
                    contracts: vec![
                        (parent_addr, parent_code.clone()),
                        (child_addr, child_code.clone()),
                    ],
                    storage: initial_storage.clone(),
                }));
                if enable_bal {
                    db.enable_bal_recording();
                    db.set_bal_index(1);
                }
                if enable_reads {
                    db.tx_reads = Some(Default::default());
                    db.tx_touched = Some(Default::default());
                    db.accessed_accounts = Some(Default::default());
                    db.track_dirty_storage = true;
                }
                db
            };
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 2_000_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = fork;
                env
            };

            for (bal, reads) in [(false, false), (true, true)] {
                let mut db_tco = make_db(bal, reads);
                let mut vm_tco = VM::new(
                    make_env(),
                    &mut db_tco,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    &NativeCrypto,
                    None,
                )
                .unwrap();
                let rep_tco = vm_tco.execute().unwrap();

                let mut db_ref = make_db(bal, reads);
                let mut vm_ref = VM::new(
                    make_env(),
                    &mut db_ref,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    &NativeCrypto,
                    None,
                )
                .unwrap();
                vm_ref.opcode_tracer.active = true;
                vm_ref.opcode_tracer.cfg.disable_storage = true;
                let rep_ref = vm_ref.execute().unwrap();

                assert_eq!(rep_tco.result, rep_ref.result, "fork={fork:?} bal={bal}");
                assert_eq!(
                    rep_tco.gas_used, rep_ref.gas_used,
                    "fork={fork:?} bal={bal}"
                );
                assert_eq!(
                    rep_tco.gas_refunded, rep_ref.gas_refunded,
                    "fork={fork:?} bal={bal}"
                );
                assert_eq!(
                    rep_tco.state_gas_used, rep_ref.state_gas_used,
                    "fork={fork:?} bal={bal}"
                );
                assert_eq!(rep_tco.output, rep_ref.output, "fork={fork:?} bal={bal}");
                assert!(matches!(rep_tco.result, crate::errors::TxResult::Success));
                assert_eq!(
                    U256::from_big_endian(&rep_tco.output[0x00..0x20]),
                    U256::from(0x8888)
                );
                assert_eq!(
                    U256::from_big_endian(&rep_tco.output[0x20..0x40]),
                    U256::from(0x1111)
                );
                assert_eq!(
                    U256::from_big_endian(&rep_tco.output[0x40..0x60]),
                    U256::zero()
                );
                assert_eq!(
                    U256::from_big_endian(&rep_tco.output[0x60..0x80]),
                    U256::from(0x5500)
                );
                assert_eq!(
                    U256::from_big_endian(&rep_tco.output[0x80..0xA0]),
                    U256::from(0xFA11)
                );
                assert_eq!(
                    U256::from_big_endian(&rep_tco.output[0xA0..0xC0]),
                    U256::from(0x3333)
                );

                if bal {
                    assert_eq!(
                        db_tco.take_bal(),
                        db_ref.take_bal(),
                        "BAL mismatch (fork={fork:?})"
                    );
                }
                if reads {
                    let r_tco = db_tco.tx_reads.as_ref().unwrap();
                    let r_ref = db_ref.tx_reads.as_ref().unwrap();
                    let slots_tco: BTreeMap<_, _> = r_tco.slots.iter().collect();
                    let slots_ref: BTreeMap<_, _> = r_ref.slots.iter().collect();
                    assert_eq!(slots_tco, slots_ref, "tx_reads.slots mismatch");
                    let accts_tco: BTreeMap<_, _> = r_tco.accounts.iter().collect();
                    let accts_ref: BTreeMap<_, _> = r_ref.accounts.iter().collect();
                    assert_eq!(accts_tco, accts_ref, "tx_reads.accounts mismatch");
                    let t_tco = db_tco.tx_touched.as_ref().unwrap();
                    let t_ref = db_ref.tx_touched.as_ref().unwrap();
                    assert_eq!(t_tco.slots, t_ref.slots, "tx_touched.slots mismatch");
                    assert_eq!(
                        t_tco.accounts, t_ref.accounts,
                        "tx_touched.accounts mismatch"
                    );
                    let acc_tco: std::collections::BTreeSet<_> = db_tco
                        .accessed_accounts
                        .as_ref()
                        .unwrap()
                        .iter()
                        .copied()
                        .collect();
                    let acc_ref: std::collections::BTreeSet<_> = db_ref
                        .accessed_accounts
                        .as_ref()
                        .unwrap()
                        .iter()
                        .copied()
                        .collect();
                    assert_eq!(acc_tco, acc_ref, "accessed_accounts mismatch");
                    assert_eq!(
                        db_tco.dirty_accounts, db_ref.dirty_accounts,
                        "dirty_accounts mismatch"
                    );
                    assert_eq!(
                        db_tco.pending_dirty_storage_len(),
                        db_ref.pending_dirty_storage_len(),
                        "pending_dirty_storage_len mismatch"
                    );
                    for addr in [parent_addr, child_addr] {
                        let st_tco = db_tco
                            .current_accounts_state
                            .get(&addr)
                            .map(|a| (a.status.clone(), a.exists));
                        let st_ref = db_ref
                            .current_accounts_state
                            .get(&addr)
                            .map(|a| (a.status.clone(), a.exists));
                        assert_eq!(
                            st_tco, st_ref,
                            "account status/exists mismatch for {addr:?}"
                        );
                    }
                    let mut upd_tco = db_tco.get_state_transitions_tx().unwrap();
                    let mut upd_ref = db_ref.get_state_transitions_tx().unwrap();
                    upd_tco.sort_by_key(|u| u.address);
                    upd_ref.sort_by_key(|u| u.address);
                    assert_eq!(upd_tco, upd_ref, "streamed state transitions mismatch");
                }
            }
        }

        // Exact warm no-op SSTORE stipend check (costs 100 gas, so 2300 MUST OOG and 2301 MUST succeed).
        // Prefix gas before SSTORE: 21000 (tx) + 3 (PUSH1) + 2100 (cold SLOAD) + 2 (POP) + 2 (PUSH0) + 3 (PUSH1) = 23110.
        let sstore_noop_stipend_bc = vec![
            0x60, 0x01, 0x54, 0x50, // warm slot 1 (val == 0)
            0x5F, 0x60, 0x01,
            0x55, // warm no-op SSTORE(1, 0) -> 100 gas, requires gas_rem > 2300
            0x00,
        ];
        let (rep_2300, _) = run_both_dispatchers(
            &[(parent_addr, sstore_noop_stipend_bc.clone())],
            parent_addr,
            Fork::Osaka,
            23_110 + 2_300,
            &[],
        );
        assert!(
            matches!(
                rep_2300.result,
                crate::errors::TxResult::Revert(VMError::ExceptionalHalt(
                    ExceptionalHalt::OutOfGas
                ))
            ),
            "warm no-op SSTORE with exactly 2300 gas remaining must OOG, got {:?}",
            rep_2300.result
        );
        let (rep_2301, _) = run_both_dispatchers(
            &[(parent_addr, sstore_noop_stipend_bc)],
            parent_addr,
            Fork::Osaka,
            23_110 + 2_301,
            &[],
        );
        assert!(
            matches!(rep_2301.result, crate::errors::TxResult::Success),
            "warm no-op SSTORE with 2301 gas remaining must succeed, got {:?}",
            rep_2301.result
        );

        // Resident Destroyed account transitioning to DestroyedModified on warm SSTORE.
        {
            let destroyed_bc = vec![
                0x60, 0x01, 0x54, 0x50, // cold SLOAD(1) -> warms slot 1
                0x60, 0x42, 0x60, 0x01,
                0x55, // warm SSTORE(1, 0x42) -> Destroyed -> DestroyedModified
                0x60, 0x01, 0x54, // warm SLOAD(1) == 0x42
                0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
            ];
            let destroyed_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&destroyed_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&destroyed_bc)),
            );
            let make_destroyed_db = || {
                let mut db = GeneralizedDatabase::new(Arc::new(SeededStorageDb {
                    sender,
                    contracts: vec![(parent_addr, destroyed_code.clone())],
                    storage: BTreeMap::new(),
                }));
                db.tx_reads = Some(Default::default());
                db.tx_touched = Some(Default::default());
                db.accessed_accounts = Some(Default::default());
                db.track_dirty_storage = true;
                db.get_account(parent_addr).unwrap();
                let acc = db.current_accounts_state.get_mut(&parent_addr).unwrap();
                acc.status = AccountStatus::Destroyed;
                acc.exists = false;
                acc.storage.insert(H256::from_low_u64_be(1), U256::zero());
                db
            };
            let destroyed_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 500_000,
                to: TxKind::Call(parent_addr),
                ..Default::default()
            });
            let make_destroyed_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 500_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                env
            };

            let mut db_tco = make_destroyed_db();
            let mut vm_tco = VM::new(
                make_destroyed_env(),
                &mut db_tco,
                &destroyed_tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            let rep_tco = vm_tco.execute().unwrap();

            let mut db_ref = make_destroyed_db();
            let mut vm_ref = VM::new(
                make_destroyed_env(),
                &mut db_ref,
                &destroyed_tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            vm_ref.opcode_tracer.active = true;
            vm_ref.opcode_tracer.cfg.disable_storage = true;
            let rep_ref = vm_ref.execute().unwrap();

            assert_eq!(rep_tco.result, rep_ref.result);
            assert_eq!(rep_tco.gas_used, rep_ref.gas_used);
            assert_eq!(rep_tco.output, rep_ref.output);
            assert_eq!(U256::from_big_endian(&rep_tco.output), U256::from(0x42));
            let acc_tco = db_tco.current_accounts_state.get(&parent_addr).unwrap();
            let acc_ref = db_ref.current_accounts_state.get(&parent_addr).unwrap();
            assert_eq!(acc_tco.status, AccountStatus::DestroyedModified);
            assert_eq!(acc_tco.status, acc_ref.status);
            assert_eq!(acc_tco.exists, acc_ref.exists);
            assert_eq!(
                db_tco.pending_dirty_storage_len(),
                db_ref.pending_dirty_storage_len()
            );
            let accts_tco: BTreeMap<_, _> =
                db_tco.tx_reads.as_ref().unwrap().accounts.iter().collect();
            let accts_ref: BTreeMap<_, _> =
                db_ref.tx_reads.as_ref().unwrap().accounts.iter().collect();
            assert_eq!(accts_tco, accts_ref);
            let mut upd_tco = db_tco.get_state_transitions_tx().unwrap();
            let mut upd_ref = db_ref.get_state_transitions_tx().unwrap();
            upd_tco.sort_by_key(|u| u.address);
            upd_ref.sort_by_key(|u| u.address);
            assert_eq!(upd_tco, upd_ref);
        }

        // Warm, resident SLOAD at 99 vs 100 gas AND warm, resident SSTORE passing stipend (5000 gas)
        // but failing its 20,000 write charge — pre-seeded as resident in `current_accounts_state`
        // with EMPTY BAL and `tx_reads` before opcode entry so TCO genuinely enters the warm
        // resident fast paths (and no prior SLOAD hides a missing BAL/tx_reads read!).
        {
            let run_tco_vs_fast_storage_oog =
                |bc: &[u8],
                 gas_limit: u64,
                 access_list: Vec<(Address, Vec<H256>)>,
                 resident_slots: &[(H256, U256)]| {
                    let code = Code::from_bytecode_unchecked(
                        Bytes::copy_from_slice(bc),
                        H256(ethrex_crypto::keccak::keccak_hash(bc)),
                    );
                    let tx_oog = Transaction::EIP1559Transaction(EIP1559Transaction {
                        chain_id: 1,
                        nonce: 0,
                        max_priority_fee_per_gas: 0,
                        max_fee_per_gas: 1,
                        gas_limit,
                        to: TxKind::Call(parent_addr),
                        access_list,
                        ..Default::default()
                    });
                    let make_oog_db = || {
                        let mut db = GeneralizedDatabase::new(Arc::new(SeededStorageDb {
                            sender,
                            contracts: vec![(parent_addr, code.clone())],
                            storage: initial_storage.clone(),
                        }));
                        // Pre-populate parent_addr with resident storage slots BEFORE enabling
                        // BAL and tx_reads so both trackers start completely empty.
                        db.get_account(parent_addr).unwrap();
                        let acc = db.current_accounts_state.get_mut(&parent_addr).unwrap();
                        for &(k, v) in resident_slots {
                            acc.storage.insert(k, v);
                        }
                        db.enable_bal_recording();
                        db.set_bal_index(1);
                        db.tx_reads = Some(Default::default());
                        db
                    };
                    let make_oog_env = || {
                        let mut env = Environment {
                            origin: sender,
                            gas_limit,
                            block_gas_limit: 30_000_000,
                            ..Default::default()
                        };
                        env.config.fork = Fork::Osaka;
                        env
                    };

                    let mut db_tco = make_oog_db();
                    let mut vm_tco = VM::new(
                        make_oog_env(),
                        &mut db_tco,
                        &tx_oog,
                        crate::tracing::LevmCallTracer::disabled(),
                        VMType::L1,
                        &NativeCrypto,
                        None,
                    )
                    .unwrap();
                    vm_tco.prepare_execution().unwrap();
                    let res_tco = vm_tco.run_dispatch_tco().unwrap();

                    let mut db_fast = make_oog_db();
                    let mut vm_fast = VM::new(
                        make_oog_env(),
                        &mut db_fast,
                        &tx_oog,
                        crate::tracing::LevmCallTracer::disabled(),
                        VMType::L1,
                        &NativeCrypto,
                        None,
                    )
                    .unwrap();
                    vm_fast.prepare_execution().unwrap();
                    let res_fast = vm_fast.run_dispatch_fast().unwrap();

                    assert_eq!(res_tco, res_fast);
                    let bal_tco = db_tco.take_bal().unwrap();
                    let bal_fast = db_fast.take_bal().unwrap();
                    assert_eq!(bal_tco, bal_fast, "BAL mismatch at gas_limit={gas_limit}");
                    let bal_reads: Vec<U256> = bal_tco
                        .accounts()
                        .iter()
                        .find(|a| a.address == parent_addr)
                        .map(|a| a.storage_reads.clone())
                        .unwrap_or_default();
                    let slots_tco: BTreeMap<_, _> = db_tco
                        .tx_reads
                        .as_ref()
                        .unwrap()
                        .slots
                        .iter()
                        .map(|(&k, &v)| (k, v))
                        .collect();
                    let slots_fast: BTreeMap<_, _> = db_fast
                        .tx_reads
                        .as_ref()
                        .unwrap()
                        .slots
                        .iter()
                        .map(|(&k, &v)| (k, v))
                        .collect();
                    assert_eq!(
                        slots_tco, slots_fast,
                        "tx_reads.slots mismatch at gas_limit={gas_limit}"
                    );
                    (res_tco, bal_reads, slots_tco)
                };

            // Warm, resident slot 5 (0x4444): tx intrinsic = 21000 + 2400 + 1900 = 25300.
            // PUSH1 5 (3) + SLOAD (100) + STOP (0) -> 99 gas at SLOAD = 25402, 100 gas = 25403.
            let slot5 = H256::from_low_u64_be(5);
            let warm_sload_bc = [0x60u8, 0x05, 0x54, 0x00];
            let al5 = vec![(parent_addr, vec![slot5])];
            let (res_99, bal_reads_99, slots_99) = run_tco_vs_fast_storage_oog(
                &warm_sload_bc,
                25_300 + 3 + 99,
                al5.clone(),
                &[(slot5, U256::from(0x4444))],
            );
            assert!(matches!(
                res_99.result,
                crate::errors::TxResult::Revert(VMError::ExceptionalHalt(
                    ExceptionalHalt::OutOfGas
                ))
            ));
            assert!(
                !bal_reads_99.contains(&U256::from(5)),
                "99-gas warm resident SLOAD OOG must NOT record slot 5 in BAL"
            );
            assert!(
                !slots_99.contains_key(&(parent_addr, slot5)),
                "99-gas warm resident SLOAD OOG must NOT record slot 5 in tx_reads"
            );

            let (res_100, bal_reads_100, slots_100) = run_tco_vs_fast_storage_oog(
                &warm_sload_bc,
                25_300 + 3 + 100,
                al5,
                &[(slot5, U256::from(0x4444))],
            );
            assert!(matches!(res_100.result, crate::errors::TxResult::Success));
            assert_eq!(bal_reads_100, vec![U256::from(5)]);
            assert_eq!(
                slots_100.get(&(parent_addr, slot5)),
                Some(&U256::from(0x4444))
            );

            // Warm, resident slot 1 (val == 0) with NO preceding SLOAD:
            // SSTORE(1, 0x99) enters `sstore_warm_pre_amsterdam` with 5000 gas (> 2300 stipend,
            // < 20000 write cost), bails to canonical `OpSStoreHandler`, and MUST record the
            // implicit read in BOTH BAL and `tx_reads.slots` despite halting with OutOfGas.
            let slot1 = H256::from_low_u64_be(1);
            let sstore_fail_write_bc = [0x60u8, 0x99, 0x60, 0x01, 0x55, 0x00];
            let al1 = vec![(parent_addr, vec![slot1])];
            let (res_ss, bal_reads_ss, slots_ss) = run_tco_vs_fast_storage_oog(
                &sstore_fail_write_bc,
                25_300 + 6 + 5_000,
                al1,
                &[(slot1, U256::zero())],
            );
            assert!(matches!(
                res_ss.result,
                crate::errors::TxResult::Revert(VMError::ExceptionalHalt(
                    ExceptionalHalt::OutOfGas
                ))
            ));
            assert_eq!(bal_reads_ss, vec![U256::from(1)]);
            assert_eq!(slots_ss.get(&(parent_addr, slot1)), Some(&U256::zero()));
        }

        // Interleaved env opcodes (COINBASE/TIMESTAMP/PREVRANDAO/GASLIMIT) + warm SLOAD in one TCO
        // chain, tested with BOTH tx_reads=None (TCO fast path) and tx_reads=Some (bails to record
        // BlockEnvReads flags), with nonzero coinbase/timestamp/prev_randao/gaslimit.
        {
            let env_before_warm_sload = vec![
                0x60, 0x02, 0x54,
                0x50, // cold SLOAD(2); POP -> warms & populates slot 2 (0x1111)
                0x41, 0x5F, 0x52, // COINBASE -> mem[0x00]
                0x42, 0x60, 0x20, 0x52, // TIMESTAMP -> mem[0x20]
                0x44, 0x60, 0x40, 0x52, // PREVRANDAO -> mem[0x40]
                0x45, 0x60, 0x60, 0x52, // GASLIMIT -> mem[0x60]
                0x60, 0x02, 0x54, 0x60, 0x80, 0x52, // warm SLOAD(2) -> mem[0x80]
                0x60, 0xA0, 0x5F, 0xF3, // RETURN(0, 160)
            ];
            let env_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&env_before_warm_sload),
                H256(ethrex_crypto::keccak::keccak_hash(&env_before_warm_sload)),
            );
            let env_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 500_000,
                to: TxKind::Call(parent_addr),
                ..Default::default()
            });
            let coinbase = Address::from_low_u64_be(0xC01B);
            let timestamp = 1_750_000_123u64;
            let prev_randao_nonuniform = H256::from(core::array::from_fn(|i| {
                (i as u8).wrapping_mul(7).wrapping_add(1)
            }));
            let block_gas_limit = 36_000_000u64;

            for prev_randao_opt in [Some(prev_randao_nonuniform), None] {
                let make_header_env = || {
                    let mut env = Environment {
                        origin: sender,
                        coinbase,
                        timestamp,
                        prev_randao: prev_randao_opt,
                        block_gas_limit,
                        gas_limit: 500_000,
                        ..Default::default()
                    };
                    env.config.fork = Fork::Osaka;
                    env
                };

                for enable_tx_reads in [false, true] {
                    let make_env_db = || {
                        let mut db = GeneralizedDatabase::new(Arc::new(SeededStorageDb {
                            sender,
                            contracts: vec![(parent_addr, env_code.clone())],
                            storage: initial_storage.clone(),
                        }));
                        if enable_tx_reads {
                            db.tx_reads = Some(Default::default());
                        }
                        db
                    };

                    let mut db_tco = make_env_db();
                    let mut vm_tco = VM::new(
                        make_header_env(),
                        &mut db_tco,
                        &env_tx,
                        crate::tracing::LevmCallTracer::disabled(),
                        VMType::L1,
                        ethrex_crypto::native_crypto(),
                        None,
                    )
                    .unwrap();
                    vm_tco.prepare_execution().unwrap();
                    let res_tco = vm_tco.run_dispatch_tco().unwrap();

                    let mut db_fast = make_env_db();
                    let mut vm_fast = VM::new(
                        make_header_env(),
                        &mut db_fast,
                        &env_tx,
                        crate::tracing::LevmCallTracer::disabled(),
                        VMType::L1,
                        ethrex_crypto::native_crypto(),
                        None,
                    )
                    .unwrap();
                    vm_fast.prepare_execution().unwrap();
                    let res_fast = vm_fast.run_dispatch_fast().unwrap();

                    assert_eq!(
                        res_tco, res_fast,
                        "prev_randao={prev_randao_opt:?} enable_tx_reads={enable_tx_reads}"
                    );
                    assert_eq!(
                        U256::from_big_endian(&res_tco.output[0x00..0x20]),
                        u256_from_20_be(&coinbase.0)
                    );
                    assert_eq!(
                        U256::from_big_endian(&res_tco.output[0x20..0x40]),
                        U256::from(timestamp)
                    );
                    let expected_randao_bytes = prev_randao_opt.map_or([0u8; 32], |h| h.0);
                    assert_eq!(
                        &res_tco.output[0x40..0x60],
                        &expected_randao_bytes[..],
                        "PREVRANDAO raw big-endian bytes mismatch"
                    );
                    assert_eq!(
                        U256::from_big_endian(&res_tco.output[0x60..0x80]),
                        U256::from(block_gas_limit)
                    );
                    assert_eq!(
                        U256::from_big_endian(&res_tco.output[0x80..0xA0]),
                        U256::from(0x1111)
                    );
                    if enable_tx_reads {
                        let expected_env = crate::db::gen_db::BlockEnvReads {
                            used_coinbase: true,
                            used_timestamp: true,
                            used_prevrandao: true,
                            used_gaslimit: true,
                        };
                        assert_eq!(db_tco.tx_reads.as_ref().unwrap().env, expected_env);
                        assert_eq!(db_fast.tx_reads.as_ref().unwrap().env, expected_env);
                    }
                }
            }
        }

        // Exact OOG / stipend / staticcall / underflow boundaries for warm SLOAD & SSTORE.
        let sstore_stipend_bc = vec![
            0x60, 0x01, 0x54, 0x50, // warm slot 1 (2100 + 3 + 2 = 2105)
            0x60, 0x01, 0x60, 0x01, 0x55, // warm SSTORE(1, 1) (20000 gas, stipend 2300)
            0x00,
        ];
        // Sweep around stipend (21000 + 2105 + 6 + 2300 = 25411) and full cost (21000 + 2111 + 20000 = 43111)
        for gas in (25_405..25_420).chain(43_105..43_120) {
            run_both_dispatchers(
                &[(parent_addr, sstore_stipend_bc.clone())],
                parent_addr,
                Fork::Osaka,
                gas,
                &[],
            );
        }
        // Static SSTORE after warm SLOAD must fault OpcodeNotAllowedInStaticContext.
        let static_sstore_callee = vec![
            0x60, 0x01, 0x54, 0x50, // SLOAD(1) (warm)
            0x60, 0x01, 0x60, 0x01, 0x55, // SSTORE(1, 1) -> static fault
        ];
        let mut static_caller = vec![0x5F, 0x5F, 0x5F, 0x5F, 0x73];
        static_caller.extend_from_slice(child_addr.as_bytes());
        static_caller.extend_from_slice(&[0x5A, 0xFA, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3]);
        let (rep, _) = run_both_dispatchers(
            &[
                (parent_addr, static_caller),
                (child_addr, static_sstore_callee),
            ],
            parent_addr,
            Fork::Osaka,
            500_000,
            &[],
        );
        assert_eq!(U256::from_big_endian(&rep.output), U256::zero());

        // Interleaved SLOAD + TSTORE + TLOAD + SSTORE (exercises cache invalidation on TSTORE).
        let interleaved = vec![
            0x60, 0x01, 0x54, 0x50, // warm slot 1
            0x60, 0x01, 0x54, // warm SLOAD(1) -> populates last_slot_ptr
            0x60, 0x77, 0x60, 0x01, 0x5D, // TSTORE(1, 0x77)
            0x60, 0x01, 0x5C, // TLOAD(1) == 0x77
            0x01, // add
            0x60, 0x01, 0x55, // warm SSTORE(1, 0x77)
            0x60, 0x01, 0x54, // warm SLOAD(1) == 0x77
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        let (rep, _) = run_both_dispatchers(
            &[(parent_addr, interleaved)],
            parent_addr,
            Fork::Osaka,
            500_000,
            &[],
        );
        assert_eq!(U256::from_big_endian(&rep.output), U256::from(0x77));
    }

    #[test]
    fn tco_matches_canonical_on_return_and_revert_edges_and_create() {
        let target = Address::from_low_u64_be(0x7301);

        // 1. RETURN(U256::MAX, 0) and REVERT(U256::MAX, 0): len=0 ignores offset.
        let mut ret_zero_max_off = vec![0x5F, 0x7F];
        ret_zero_max_off.extend_from_slice(&[0xFF; 32]);
        ret_zero_max_off.push(0xF3);

        let mut rev_zero_max_off = vec![0x5F, 0x7F];
        rev_zero_max_off.extend_from_slice(&[0xFF; 32]);
        rev_zero_max_off.push(0xFD);

        // 2. In-bounds unaligned RETURN(3, 17) & REVERT(3, 17) over 32 distinct nonzero bytes
        //    (both top-level and inside a child frame with nonzero memory base), plus OOB & underflow.
        let distinct_word: [u8; 32] = core::array::from_fn(|i| (i as u8) + 1);
        let expected_unaligned: Vec<u8> = distinct_word[3..20].to_vec();

        let mut ret_inbounds = vec![0x7F];
        ret_inbounds.extend_from_slice(&distinct_word);
        ret_inbounds.extend_from_slice(&[0x5F, 0x52, 0x60, 0x11, 0x60, 0x03, 0xF3]);

        let mut rev_inbounds = vec![0x7F];
        rev_inbounds.extend_from_slice(&distinct_word);
        rev_inbounds.extend_from_slice(&[0x5F, 0x52, 0x60, 0x11, 0x60, 0x03, 0xFD]);

        let ret_oob = vec![0x60, 0x40, 0x60, 0x20, 0xF3];
        let rev_oob = vec![0x60, 0x40, 0x60, 0x20, 0xFD];
        let ret_underflow = vec![0x5F, 0xF3];
        let rev_underflow = vec![0x5F, 0xFD];

        for fork in [Fork::Shanghai, Fork::Cancun, Fork::Osaka, Fork::Amsterdam] {
            let (ret_rep, _) = run_both_dispatchers(
                &[(target, ret_inbounds.clone())],
                target,
                fork,
                200_000,
                &[],
            );
            assert!(matches!(ret_rep.result, crate::errors::TxResult::Success));
            assert_eq!(ret_rep.output.as_ref(), expected_unaligned.as_slice());

            let (rev_rep, _) = run_both_dispatchers(
                &[(target, rev_inbounds.clone())],
                target,
                fork,
                200_000,
                &[],
            );
            assert!(matches!(
                rev_rep.result,
                crate::errors::TxResult::Revert(VMError::RevertOpcode)
            ));
            assert_eq!(rev_rep.output.as_ref(), expected_unaligned.as_slice());

            for bc in [
                &ret_zero_max_off,
                &rev_zero_max_off,
                &ret_oob,
                &rev_oob,
                &ret_underflow,
                &rev_underflow,
            ] {
                run_both_dispatchers(&[(target, bc.clone())], target, fork, 200_000, &[]);
            }
        }

        // Child-frame nonzero memory base: parent grows memory to 0x80 first, then STATICCALLs
        // child running unaligned RETURN(3, 17) and child running unaligned REVERT(3, 17),
        // returning both 17-byte payloads concatenated (34 bytes).
        let child_ret_addr = Address::from_low_u64_be(0x7302);
        let child_rev_addr = Address::from_low_u64_be(0x7303);
        let mut parent_child_exit = vec![
            0x60, 0xAA, 0x60, 0x60,
            0x52, // grow parent memory to 0x80 -> child current_base >= 128
            0x60, 0x11, 0x5F, 0x5F, 0x5F, 0x73,
        ];
        parent_child_exit.extend_from_slice(child_ret_addr.as_bytes());
        parent_child_exit.extend_from_slice(&[
            0x5A, 0xFA, 0x50, // STATICCALL child_ret -> mem[0..17]
            0x60, 0x11, 0x60, 0x11, 0x5F, 0x5F, 0x73,
        ]);
        parent_child_exit.extend_from_slice(child_rev_addr.as_bytes());
        parent_child_exit.extend_from_slice(&[
            0x5A, 0xFA, 0x50, // STATICCALL child_rev -> mem[17..34]
            0x60, 0x22, 0x5F, 0xF3, // RETURN(0, 34)
        ]);
        let (child_rep, _) = run_both_dispatchers(
            &[
                (target, parent_child_exit),
                (child_ret_addr, ret_inbounds),
                (child_rev_addr, rev_inbounds),
            ],
            target,
            Fork::Osaka,
            500_000,
            &[],
        );
        assert!(matches!(child_rep.result, crate::errors::TxResult::Success));
        assert_eq!(&child_rep.output[0..17], expected_unaligned.as_slice());
        assert_eq!(&child_rep.output[17..34], expected_unaligned.as_slice());

        // 3. Deferred gas debt right before RETURN(0, 0) / REVERT(0, 0) must yield OutOfGas!
        for op in [0xF3u8, 0xFDu8] {
            let bc = vec![0x5F, 0x5F, op]; // PUSH0 (2) + PUSH0 (2) + RETURN/REVERT (0) = 4 gas
            for gas in 21_000..21_010 {
                run_both_dispatchers(&[(target, bc.clone())], target, Fork::Osaka, gas, &[]);
            }
        }

        // 4. CREATE deploying runtime code via in-TCO RETURN(0, 3) (valid vs 0xEF invalid prefix).
        let create_valid = vec![
            // Initcode: PUSH3 0x600100; PUSH0; MSTORE; PUSH1 3; PUSH1 29; RETURN
            // Bytes: 62 60 01 00 5F 52 60 03 60 1D F3 (11 bytes)
            0x6A, 0x62, 0x60, 0x01, 0x00, 0x5F, 0x52, 0x60, 0x03, 0x60, 0x1D, 0xF3, 0x60, 0xA8,
            0x1B, // SHL 168 (21*8)
            0x5F, 0x52, // MSTORE(0, initcode)
            0x60, 0x0B, 0x5F, 0x5F, 0xF0, // CREATE(0, 0, 11)
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        let create_ef_prefix = vec![
            // Initcode returning 0xEF0000 -> InvalidContractPrefix via handle_opcode_result
            0x6A, 0x62, 0xEF, 0x00, 0x00, 0x5F, 0x52, 0x60, 0x03, 0x60, 0x1D, 0xF3, 0x60, 0xA8,
            0x1B, 0x5F, 0x52, 0x60, 0x0B, 0x5F, 0x5F, 0xF0, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        for fork in [Fork::Prague, Fork::Osaka, Fork::Amsterdam] {
            let (rep_ok, _) = run_both_dispatchers(
                &[(target, create_valid.clone())],
                target,
                fork,
                1_000_000,
                &[],
            );
            assert_ne!(U256::from_big_endian(&rep_ok.output), U256::zero());

            let (rep_ef, _) = run_both_dispatchers(
                &[(target, create_ef_prefix.clone())],
                target,
                fork,
                1_000_000,
                &[],
            );
            assert_eq!(U256::from_big_endian(&rep_ef.output), U256::zero());
        }

        // 5. Offsets > u32::MAX (0x1_0000_0000) for KECCAK256 / RETURN / REVERT must bail to
        //    canonical VeryLargeNumber even for nonzero lengths.
        for op in [0x20u8, 0xF3u8, 0xFDu8] {
            let bc = vec![0x60, 0x01, 0x64, 0x01, 0x00, 0x00, 0x00, 0x00, op];
            run_both_dispatchers(&[(target, bc)], target, Fork::Osaka, 200_000, &[]);
        }
    }

    #[test]
    fn tco_refreshes_cached_base_after_cancel_callback_before_keccak_and_return() {
        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x7401);

        // Pre-populated memory [0..64] + warm storage slot 1:
        // 1. Cold SSTORE(1, 0xCAFE) -> canonical warms slot 1 and writes 0xCAFE.
        // 2. Warm SSTORE(1, 0xBEEF) in the TCO chain -> mutates storage + populates TcoSlotCache!
        // 3. PUSH2 0x4242 -> non-empty stack at the jump checkpoint!
        // 4. Taken JUMP -> polls check_cancelled_cold while all 3 slot pointers are non-null,
        //    with an in-chain warm write committed and 1 live word on the stack.
        // 5. Immediately reads refreshed cached_base via native KECCAK256(0, 64), performs another
        //    warm SLOAD(1) (0xBEEF), stores the live stack word (0x4242), and returns 96 bytes.
        // Byte offsets:
        //   0..6:   61 CA FE 60 01 55       (cold SSTORE(1, 0xCAFE))
        //   6..12:  61 BE EF 60 01 55       (in-chain warm SSTORE(1, 0xBEEF))
        //   12..15: 61 42 42                (PUSH2 0x4242 — live stack word)
        //   15..18: 60 12 56                (PUSH1 18; JUMP)
        //   18:     5B                      (JUMPDEST)
        let bc = vec![
            0x61, 0xCA, 0xFE, 0x60, 0x01, 0x55, // cold SSTORE(1, 0xCAFE) -> warms slot 1
            0x61, 0xBE, 0xEF, 0x60, 0x01, 0x55, // warm SSTORE(1, 0xBEEF) in TCO chain
            0x61, 0x42, 0x42, // PUSH2 0x4242 (live stack word across checkpoint)
            0x60, 0x12, 0x56, // PUSH1 18; JUMP (taken jump -> check_cancelled_cold)
            0x5B, // JUMPDEST (pc = 18)
            0x60, 0x40, 0x52, // MSTORE(0x40, 0x4242) — consumes live stack word
            0x60, 0x40, 0x5F, 0x20, // KECCAK256(0, 64) — immediately reads cached_base!
            0x5F, 0x52, // MSTORE(0, hash)
            0x60, 0x01,
            0x54, // warm SLOAD(1) after check_cancelled_cold cleared slot pointers
            0x60, 0x20, 0x52, // MSTORE(0x20, 0xBEEF)
            0x60, 0x60, 0x5F, 0xF3, // RETURN(0, 96) — immediately reads cached_base!
        ];
        let code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&bc),
            H256(ethrex_crypto::keccak::keccak_hash(&bc)),
        );

        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 500_000,
            to: TxKind::Call(target),
            ..Default::default()
        });
        let make_env = || {
            let mut env = Environment {
                origin: sender,
                gas_limit: 500_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            env
        };

        // Run TCO path with cancel_check that reallocates the shared memory Vec<u8> via a retained clone.
        let mut db_tco = GeneralizedDatabase::new(Arc::new(MultiContractDb {
            sender,
            contracts: vec![(target, code.clone())],
        }));
        let mut vm_tco = VM::new(
            make_env(),
            &mut db_tco,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_tco.prepare_execution().unwrap();
        // Seed 96 logical bytes so the first post-callback `MSTORE(0x40, 0x4242)` is ALREADY
        // in-bounds (`0x40 + 32 = 96 <= 96`) and writes directly through `cached_base` refreshed
        // by `CancelCleanupGuard` (never triggering a memory-growth refresh).
        let initial_bytes: [u8; 96] =
            core::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(1));
        let replacement_bytes: [u8; 96] =
            core::array::from_fn(|i| (i as u8).wrapping_mul(13).wrapping_add(9));
        vm_tco
            .current_call_frame
            .memory
            .store_data(0, &initial_bytes)
            .unwrap();
        let addr_before = vm_tco.current_call_frame.memory.buffer_addr();
        thread_local! {
            static RETAINED_MEM: std::cell::RefCell<Option<crate::memory::Memory>> =
                const { std::cell::RefCell::new(None) };
        }
        RETAINED_MEM.with(|cell| {
            *cell.borrow_mut() = Some(vm_tco.current_call_frame.memory.clone());
        });
        let realloc_cb = || {
            RETAINED_MEM.with(|cell| {
                if let Some(m) = cell.borrow_mut().as_mut() {
                    // Allocate a fresh Vec<u8> while the old buffer is still live so the
                    // replacement is guaranteed to sit at a distinct address on every allocator,
                    // then swap it in with distinct bytes to prove cached_base is refreshed.
                    let replacement = replacement_bytes.to_vec();
                    let old_buf = std::mem::replace(&mut *m.buffer.borrow_mut(), replacement);
                    assert_ne!(old_buf.as_ptr().addr(), m.buffer.borrow().as_ptr().addr());
                    drop(old_buf);
                }
            });
            false
        };
        vm_tco.cancel_check = Some(&realloc_cb);
        let res_tco = vm_tco.run_dispatch_tco().unwrap();
        RETAINED_MEM.with(|cell| {
            *cell.borrow_mut() = None;
        });
        let addr_after = vm_tco.current_call_frame.memory.buffer_addr();
        assert_ne!(
            addr_before, addr_after,
            "test must swap in a distinct backing Vec<u8> inside cancel_check"
        );

        // Run canonical run_dispatch_fast on the replacement memory contents for exact gas/output parity.
        let mut db_fast = GeneralizedDatabase::new(Arc::new(MultiContractDb {
            sender,
            contracts: vec![(target, code.clone())],
        }));
        let mut vm_fast = VM::new(
            make_env(),
            &mut db_fast,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_fast.prepare_execution().unwrap();
        vm_fast
            .current_call_frame
            .memory
            .store_data(0, &replacement_bytes)
            .unwrap();
        let res_fast = vm_fast.run_dispatch_fast().unwrap();

        assert_eq!(res_tco, res_fast);
        assert_eq!(
            &res_tco.output[0..32],
            &ethrex_crypto::keccak::keccak_hash(&replacement_bytes[..64])[..]
        );
        assert_eq!(
            U256::from_big_endian(&res_tco.output[32..64]),
            U256::from(0xBEEF)
        );
        assert_eq!(
            U256::from_big_endian(&res_tco.output[64..96]),
            U256::from(0x4242)
        );

        // Also verify `cancel_check` returning `true` OR panicking after swapping the backing
        // `Vec<u8>` to a distinct address:
        // 1. `CancelCleanupGuard` refreshes `cached_base` to the new buffer address on BOTH
        //    cancellation (`true`) and unwind (`panic!`).
        // 2. All populated `tco_cache` pointers are cleared on exit / unwind.
        // 3. On panic unwind, `check_cancelled_cold` spilled the exact pre-jump checkpoint
        //    (`pc == 15`, after the in-chain `SSTORE(1, 0xBEEF)` and `PUSH2 0x4242`), so catching
        //    the panic and resuming `run_dispatch_tco()` completes cleanly without replaying the
        //    pre-jump `SSTORE` and matches canonical `res_fast`.
        for should_panic in [false, true] {
            let mut db_cb = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code.clone())],
            }));
            let mut vm_cb = VM::new(
                make_env(),
                &mut db_cb,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_cb.prepare_execution().unwrap();
            vm_cb
                .current_call_frame
                .memory
                .store_data(0, &initial_bytes)
                .unwrap();
            let old_addr = vm_cb.current_call_frame.memory.buffer_addr();
            RETAINED_MEM.with(|cell| {
                *cell.borrow_mut() = Some(vm_cb.current_call_frame.memory.clone());
            });
            let cb = || {
                RETAINED_MEM.with(|cell| {
                    if let Some(m) = cell.borrow_mut().as_mut() {
                        let replacement = replacement_bytes.to_vec();
                        let old_buf = std::mem::replace(&mut *m.buffer.borrow_mut(), replacement);
                        assert_ne!(old_buf.as_ptr().addr(), m.buffer.borrow().as_ptr().addr());
                        drop(old_buf);
                    }
                });
                #[allow(clippy::panic)]
                if should_panic {
                    panic!("simulated cancel_check panic after backing buffer swap");
                }
                true
            };
            vm_cb.cancel_check = Some(&cb);
            if should_panic {
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = vm_cb.run_dispatch_tco();
                }));
                assert!(caught.is_err(), "expected simulated cancel_check panic");
            } else {
                let err = vm_cb.run_dispatch_tco().unwrap_err();
                assert!(matches!(err, VMError::Internal(_)));
            }
            RETAINED_MEM.with(|cell| {
                *cell.borrow_mut() = None;
            });
            assert!(vm_cb.tco_cache.db_ptr.is_null());
            assert!(vm_cb.tco_cache.cached_to_account.is_null());
            assert!(vm_cb.tco_cache.last_slot_ptr.is_null());
            let new_addr = vm_cb.current_call_frame.memory.buffer_addr();
            assert_ne!(old_addr, new_addr);
            assert_eq!(
                vm_cb.current_call_frame.memory.cached_base.addr(),
                new_addr,
                "CancelCleanupGuard must refresh cached_base on both cancel and unwind"
            );
            let recovered = vm_cb.current_call_frame.memory.load_range(0, 96).unwrap();
            assert_eq!(recovered.as_ref(), &replacement_bytes[..]);
            // Both cancellation (`false`) and panic unwind (`true`) must preserve the exact
            // pre-jump checkpoint (`pc == 17`, at `JUMP` itself, strictly after cold
            // `SSTORE(1, 0xCAFE)`, in-chain warm `SSTORE(1, 0xBEEF)`, `PUSH2 0x4242`, and
            // `PUSH1 18`), with `[18, 0x4242]` on the stack so resuming matches `res_fast`.
            assert_eq!(vm_cb.current_call_frame.pc, 17);
            assert_eq!(vm_cb.current_call_frame.stack.len(), 2);
            assert_eq!(
                *vm_cb.current_call_frame.stack.top_mut().unwrap(),
                U256::from(18)
            );
            vm_cb.cancel_check = None;
            let resumed = vm_cb.run_dispatch_tco().unwrap();
            assert_eq!(resumed, res_fast);
        }

        // Also verify `cancel_check` truncating the shared backing `Vec<u8>` via a retained clone
        // and returning `false`: `check_cancelled_cold` restores the backing buffer outside `Drop`
        // so the subsequent in-bounds `MSTORE` + `KECCAK256` + `RETURN` stay memory-safe.
        let mut db_trunc = GeneralizedDatabase::new(Arc::new(MultiContractDb {
            sender,
            contracts: vec![(target, code)],
        }));
        let mut vm_trunc = VM::new(
            make_env(),
            &mut db_trunc,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_trunc.prepare_execution().unwrap();
        vm_trunc
            .current_call_frame
            .memory
            .store_data(0, &initial_bytes)
            .unwrap();
        RETAINED_MEM.with(|cell| {
            *cell.borrow_mut() = Some(vm_trunc.current_call_frame.memory.clone());
        });
        let trunc_cb = || {
            RETAINED_MEM.with(|cell| {
                if let Some(m) = cell.borrow_mut().as_mut() {
                    m.buffer.borrow_mut().clear();
                }
            });
            false
        };
        vm_trunc.cancel_check = Some(&trunc_cb);
        let res_trunc = vm_trunc.run_dispatch_tco().unwrap();
        RETAINED_MEM.with(|cell| {
            *cell.borrow_mut() = None;
        });
        assert_eq!(
            &res_trunc.output[0..32],
            &ethrex_crypto::keccak::keccak_hash([0u8; 64])[..]
        );
        assert_eq!(
            U256::from_big_endian(&res_trunc.output[32..64]),
            U256::from(0xBEEF)
        );
        assert_eq!(
            U256::from_big_endian(&res_trunc.output[64..96]),
            U256::from(0x4242)
        );
    }

    #[test]
    fn tco_custom_mulmod_panic_spills_registers_and_refreshes_memory() {
        use ethrex_crypto::{Crypto, NativeCrypto};
        use std::cell::RefCell;
        use std::sync::atomic::{AtomicBool, Ordering};

        thread_local! {
            static MULMOD_MEM: RefCell<Option<crate::memory::Memory>> = const { RefCell::new(None) };
        }

        #[derive(Debug)]
        struct PanicMulModCrypto {
            should_panic: AtomicBool,
        }
        impl Crypto for PanicMulModCrypto {
            fn mulmod256(&self, a: &[u8; 32], b: &[u8; 32], m: &[u8; 32]) -> [u8; 32] {
                if self.should_panic.load(Ordering::Relaxed) {
                    MULMOD_MEM.with(|cell| {
                        if let Some(mem) = cell.borrow_mut().as_mut() {
                            let replacement = vec![0x5Au8; 64];
                            let old = std::mem::replace(&mut *mem.buffer.borrow_mut(), replacement);
                            assert_ne!(old.as_ptr().addr(), mem.buffer.borrow().as_ptr().addr());
                            drop(old);
                        }
                    });
                    #[allow(clippy::panic)]
                    {
                        panic!("simulated custom mulmod256 panic after memory swap");
                    }
                }
                NativeCrypto.mulmod256(a, b, m)
            }
        }

        let sender = Address::from_low_u64_be(0x1004);
        let target = Address::from_low_u64_be(0x8004);
        // 0..6:   PUSH2 0xCAFE; PUSH1 1; SSTORE (cold)
        // 6..12:  PUSH2 0xBEEF; PUSH1 1; SSTORE (warm in-chain)
        // 12..15: PUSH2 0x7777 (live word on stack)
        // 15..22: PUSH1 11; PUSH1 7; PUSH1 5; MULMOD (at pc=21; result = (5*7)%11 = 2)
        // 22..24: PUSH0; MSTORE (mem[0..32] = 2)
        // 24..27: PUSH1 32; MSTORE (mem[32..64] = 0x7777)
        // 27..31: PUSH1 64; PUSH0; RETURN
        let bc = vec![
            0x61, 0xCA, 0xFE, 0x60, 0x01, 0x55, // 0..6
            0x61, 0xBE, 0xEF, 0x60, 0x01, 0x55, // 6..12
            0x61, 0x77, 0x77, // 12..15
            0x60, 0x0B, 0x60, 0x07, 0x60, 0x05, 0x09, // 15..22 (MULMOD at pc=21)
            0x5F, 0x52, // 22..24
            0x60, 0x20, 0x52, // 24..27
            0x60, 0x40, 0x5F, 0xF3, // 27..31
        ];
        let code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&bc),
            H256(ethrex_crypto::keccak::keccak_hash(&bc)),
        );
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 500_000,
            to: TxKind::Call(target),
            ..Default::default()
        });
        let make_env = || {
            let mut env = Environment {
                origin: sender,
                gas_limit: 500_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            env
        };

        let mut db_fast = GeneralizedDatabase::new(Arc::new(MultiContractDb {
            sender,
            contracts: vec![(target, code.clone())],
        }));
        let mut vm_fast = VM::new(
            make_env(),
            &mut db_fast,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_fast.prepare_execution().unwrap();
        vm_fast
            .current_call_frame
            .memory
            .store_data(0, &[0x5Au8; 64])
            .unwrap();
        let res_fast = vm_fast.run_dispatch_fast().unwrap();

        let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
            sender,
            contracts: vec![(target, code)],
        }));
        let crypto = PanicMulModCrypto {
            should_panic: AtomicBool::new(true),
        };
        let mut vm = VM::new(
            make_env(),
            &mut db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &crypto,
            None,
        )
        .unwrap();
        vm.prepare_execution().unwrap();
        vm.current_call_frame
            .memory
            .store_data(0, &[0x11u8; 64])
            .unwrap();
        let old_addr = vm.current_call_frame.memory.buffer_addr();
        MULMOD_MEM.with(|cell| {
            *cell.borrow_mut() = Some(vm.current_call_frame.memory.clone());
        });
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = vm.run_dispatch_tco();
        }));
        MULMOD_MEM.with(|cell| {
            *cell.borrow_mut() = None;
        });
        assert!(caught.is_err(), "expected simulated custom mulmod256 panic");

        // All TCO cache pointers must be cleared, `cached_base` refreshed to the new buffer, and
        // `pc` / `stack` / `gas_remaining` preserved at an exact retryable pre-`MULMOD` checkpoint
        // (`pc == 21`, stack `[5, 7, 11, 0x7777]`, prior warm `SSTORE(1, 0xBEEF)` committed).
        assert!(vm.tco_cache.db_ptr.is_null());
        assert!(vm.tco_cache.cached_to_account.is_null());
        assert!(vm.tco_cache.last_slot_ptr.is_null());
        let new_addr = vm.current_call_frame.memory.buffer_addr();
        assert_ne!(old_addr, new_addr);
        assert_eq!(vm.current_call_frame.memory.cached_base.addr(), new_addr);
        assert_eq!(vm.current_call_frame.pc, 21);
        assert_eq!(vm.current_call_frame.stack.len(), 4);
        assert_eq!(
            *vm.current_call_frame.stack.top_mut().unwrap(),
            U256::from(5)
        );
        let slot_val = vm
            .db
            .current_accounts_state
            .get(&target)
            .and_then(|acc| acc.storage.get(&H256::from_low_u64_be(1)))
            .copied();
        assert_eq!(slot_val, Some(U256::from(0xBEEF)));

        // Disabling the panic flag and resuming `run_dispatch_tco()` must retry `MULMOD` cleanly
        // without replaying prior state writes and match canonical `res_fast` identically.
        crypto.should_panic.store(false, Ordering::Relaxed);
        let resumed = vm.run_dispatch_tco().unwrap();
        assert_eq!(resumed, res_fast);
        assert_eq!(U256::from_big_endian(&resumed.output[0..32]), U256::from(2));
        assert_eq!(
            U256::from_big_endian(&resumed.output[32..64]),
            U256::from(0x7777)
        );
    }

    #[test]
    fn all_three_dispatchers_match_on_jump_and_jumpi_cancel_unwind_and_resume() {
        let sender = Address::from_low_u64_be(0x1005);
        let target = Address::from_low_u64_be(0x8005);

        // Four cases covering valid `JUMP`, valid taken `JUMPI`, quickened basic-block
        // `PUSH0; DUP1; ISZERO; PUSH1; JUMPI`, and invalid-destination `JUMP` (cold path). Every
        // case performs a prior `MSTORE(0, 0xCAFE)` and pushes a live stack word `0x1234` before
        // the jump so a stale checkpoint would replay writes or diverge.
        let cases: &[(&str, Vec<u8>, bool)] = &[
            (
                "valid_jump",
                vec![
                    0x61, 0xCA, 0xFE, 0x5F, 0x52, // MSTORE(0, 0xCAFE)
                    0x61, 0x12, 0x34, // PUSH2 0x1234 (live word across jump)
                    0x60, 0x0B, 0x56, // PUSH1 11; JUMP
                    0x5B, // JUMPDEST (pc = 11)
                    0x60, 0x20, 0x52, // MSTORE(0x20, 0x1234)
                    0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
                ],
                true,
            ),
            (
                "taken_jumpi",
                vec![
                    0x61, 0xCA, 0xFE, 0x5F, 0x52, // MSTORE(0, 0xCAFE)
                    0x61, 0x12, 0x34, // PUSH2 0x1234
                    0x60, 0x01, // PUSH1 1 (cond = true)
                    0x60, 0x0D, 0x57, // PUSH1 13; JUMPI
                    0x5B, // JUMPDEST (pc = 13)
                    0x60, 0x20, 0x52, // MSTORE(0x20, 0x1234)
                    0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
                ],
                true,
            ),
            (
                "iszero_push1_jumpi_quickened",
                vec![
                    0x61, 0xCA, 0xFE, 0x5F, 0x52, // MSTORE(0, 0xCAFE)
                    0x61, 0x12, 0x34, // PUSH2 0x1234
                    0x5F, 0x80, 0x15, // PUSH0; DUP1; ISZERO (quickened basic block!)
                    0x60, 0x0E, 0x57, // PUSH1 14; JUMPI
                    0x5B, // JUMPDEST (pc = 14)
                    0x50, // POP extra 0 from DUP1
                    0x60, 0x20, 0x52, // MSTORE(0x20, 0x1234)
                    0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
                ],
                true,
            ),
            (
                "invalid_jump_cold",
                vec![
                    0x61, 0xCA, 0xFE, 0x5F, 0x52, // MSTORE(0, 0xCAFE)
                    0x61, 0x12, 0x34, // PUSH2 0x1234
                    0x60, 0x7F, 0x56, // PUSH1 0x7F (invalid dest); JUMP (cold path)
                ],
                false,
            ),
        ];

        for (label, bc, expect_success) in cases {
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(bc),
                H256(ethrex_crypto::keccak::keccak_hash(bc)),
            );
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 200_000,
                to: TxKind::Call(target),
                ..Default::default()
            });
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 200_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                env
            };

            // Baseline canonical result + struct-log trace (no cancel callback).
            let mut db_ref = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code.clone())],
            }));
            let mut vm_ref = VM::new(
                make_env(),
                &mut db_ref,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_ref.opcode_tracer.active = true;
            vm_ref.opcode_tracer.cfg.disable_storage = true;
            vm_ref.prepare_execution().unwrap();
            let baseline = vm_ref.run_execution().unwrap();
            let step_key = |steps: &[ethrex_common::tracing::OpcodeStep]| {
                steps
                    .iter()
                    .map(|s| {
                        (
                            s.pc,
                            s.op,
                            s.gas,
                            s.gas_cost,
                            s.depth,
                            s.refund,
                            s.error.clone(),
                            s.stack.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let baseline_logs = step_key(&vm_ref.opcode_tracer.take_result().steps);
            assert_eq!(baseline.is_success(), *expect_success, "{label}");

            for should_panic in [false, true] {
                let mut snapshots = Vec::new();
                for mode in ["canonical", "fast", "tco"] {
                    let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                        sender,
                        contracts: vec![(target, code.clone())],
                    }));
                    let mut vm = VM::new(
                        make_env(),
                        &mut db,
                        &tx,
                        crate::tracing::LevmCallTracer::disabled(),
                        VMType::L1,
                        ethrex_crypto::native_crypto(),
                        None,
                    )
                    .unwrap();
                    if mode == "canonical" {
                        vm.opcode_tracer.active = true;
                        vm.opcode_tracer.cfg.disable_storage = true;
                    }
                    vm.prepare_execution().unwrap();
                    let cb = || {
                        #[allow(clippy::panic)]
                        if should_panic {
                            panic!("simulated cancel_check panic");
                        }
                        true
                    };
                    vm.cancel_check = Some(&cb);
                    let run_once = |vm: &mut VM<'_>| match mode {
                        "canonical" => vm.run_execution(),
                        "fast" => vm.run_dispatch_fast(),
                        "tco" => vm.run_dispatch_tco(),
                        _ => unreachable!(),
                    };
                    if should_panic {
                        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let _ = run_once(&mut vm);
                        }));
                        assert!(caught.is_err(), "{label}/{mode}: expected panic");
                    } else {
                        let err = run_once(&mut vm).unwrap_err();
                        assert!(
                            format!("{err:?}").contains("cancelled"),
                            "{label}/{mode}: expected cancel error, got {err:?}"
                        );
                    }
                    // Capture exact post-cancel/post-unwind checkpoint, clear callback, and resume.
                    let checkpoint = (
                        vm.current_call_frame.pc,
                        vm.current_call_frame.gas_remaining,
                        vm.current_call_frame.stack.clone(),
                    );
                    vm.cancel_check = None;
                    let resumed = run_once(&mut vm).unwrap();
                    assert_eq!(
                        resumed, baseline,
                        "{label}/{mode} (panic={should_panic}): resumed result diverged from baseline"
                    );
                    if mode == "canonical" {
                        let resumed_logs = step_key(&vm.opcode_tracer.take_result().steps);
                        assert_eq!(
                            resumed_logs, baseline_logs,
                            "{label} (panic={should_panic}): resumed canonical trace must have no incomplete or duplicate steps"
                        );
                    }
                    snapshots.push((mode, checkpoint));
                }
                // All THREE dispatchers (`canonical`, `fast` with quickening, and `tco`) must
                // expose the exact same pre-jump `(pc, gas_remaining, stack)` checkpoint on BOTH
                // cancellation and panic unwind for every case!
                assert_eq!(
                    snapshots[0].1, snapshots[1].1,
                    "{label} (panic={should_panic}): canonical vs fast checkpoint mismatch"
                );
                assert_eq!(
                    snapshots[1].1, snapshots[2].1,
                    "{label} (panic={should_panic}): fast vs tco checkpoint mismatch"
                );
            }
        }

        // Nested child-frame truncating-panic resume parity: a parent frame passes caller-memory
        // calldata into a child frame with nonempty memory; `cancel_check` clears the shared
        // backing `Vec<u8>` and panics. Catching the panic, clearing `cancel_check`, and resuming
        // into `JUMPDEST; CALLDATALOAD` must repair the backing buffer identically across ALL
        // THREE dispatchers (`canonical`, `fast`, `tco`).
        {
            let child_addr = Address::from_low_u64_be(0x8006);
            // Child: MSTORE(0, 0xAAAA); PUSH1 10; JUMP; JUMPDEST; PUSH0; CALLDATALOAD; PUSH0; MSTORE; RETURN(0, 32)
            let child_bc = vec![
                0x61, 0xAA, 0xAA, 0x5F, 0x52, // MSTORE(0, 0xAAAA) (nonempty child memory)
                0x60, 0x08, 0x56, // PUSH1 8; JUMP
                0x5B, // JUMPDEST (pc = 8)
                0x5F, 0x35, // CALLDATALOAD(0) from CallerMemory
                0x5F, 0x52, // MSTORE(0, word)
                0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
            ];
            // Parent: MSTORE(0, 0x1122); STATICCALL(gas, child, 0, 32, 0x40, 32); RETURN(0x40, 32)
            let parent_bc = vec![
                0x61, 0x11, 0x22, 0x5F, 0x52, // MSTORE(0, 0x1122)
                0x60, 0x20, 0x60, 0x40, // retSize = 32, retOffset = 0x40
                0x60, 0x20, 0x5F, // argsSize = 32, argsOffset = 0
                0x61, 0x80, 0x06, // child address 0x8006
                0x5A, 0xFA, // GAS; STATICCALL
                0x50, // POP ok
                0x60, 0x20, 0x60, 0x40, 0xF3, // RETURN(0x40, 32)
            ];
            let child_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&child_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&child_bc)),
            );
            let parent_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&parent_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&parent_bc)),
            );
            let nested_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 200_000,
                to: TxKind::Call(target),
                ..Default::default()
            });
            thread_local! {
                static NESTED_MEM: std::cell::RefCell<Option<crate::memory::Memory>> =
                    const { std::cell::RefCell::new(None) };
            }
            let mut results = Vec::new();
            for mode in ["canonical", "fast", "tco"] {
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![
                        (target, parent_code.clone()),
                        (child_addr, child_code.clone()),
                    ],
                }));
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 200_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                let mut vm = VM::new(
                    env,
                    &mut db,
                    &nested_tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                if mode == "canonical" {
                    vm.opcode_tracer.active = true;
                    vm.opcode_tracer.cfg.disable_storage = true;
                }
                vm.prepare_execution().unwrap();
                NESTED_MEM.with(|cell| {
                    *cell.borrow_mut() = Some(vm.current_call_frame.memory.clone());
                });
                let cb = || {
                    NESTED_MEM.with(|cell| {
                        if let Some(m) = cell.borrow_mut().as_mut() {
                            m.buffer.borrow_mut().clear();
                        }
                    });
                    #[allow(clippy::panic)]
                    {
                        panic!("simulated nested-frame truncating cancel_check panic");
                    }
                };
                vm.cancel_check = Some(&cb);
                let run_once = |vm: &mut VM<'_>| match mode {
                    "canonical" => vm.run_execution(),
                    "fast" => vm.run_dispatch_fast(),
                    "tco" => vm.run_dispatch_tco(),
                    _ => unreachable!(),
                };
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = run_once(&mut vm);
                }));
                NESTED_MEM.with(|cell| {
                    *cell.borrow_mut() = None;
                });
                assert!(caught.is_err(), "{mode}: expected truncating panic");
                // Child frame is active with cleared shared buffer (`buf.len() == 0`).
                assert_eq!(vm.current_call_frame.memory.buffer.borrow().len(), 0);
                vm.cancel_check = None;
                let resumed = run_once(&mut vm).unwrap();
                assert!(resumed.is_success(), "{mode}: expected success on resume");
                assert_eq!(resumed.output.as_ref(), &[0u8; 32]);
                results.push(resumed);
            }
            assert_eq!(results[0], results[1], "canonical vs fast nested resume");
            assert_eq!(results[1], results[2], "fast vs tco nested resume");
        }

        // Zero-output precompile truncation parity: a nested frame executes a zero-return-size
        // `STATICCALL` to `SHA2_256` whose custom `Crypto::sha256` clears the shared backing
        // buffer through a retained `Memory` clone, then immediately executes `CALLDATALOAD(0)`.
        // All THREE dispatchers (`canonical` with tracing, `fast`, and `tco`) must repair the
        // backing buffer after the precompile returns and produce identical results.
        {
            use ethrex_crypto::{Crypto, NativeCrypto};
            thread_local! {
                static PRECOMPILE_TRUNC_MEM: std::cell::RefCell<Option<crate::memory::Memory>> =
                    const { std::cell::RefCell::new(None) };
            }
            #[derive(Debug)]
            struct TruncatingShaCrypto;
            impl Crypto for TruncatingShaCrypto {
                fn sha256(&self, input: &[u8]) -> [u8; 32] {
                    PRECOMPILE_TRUNC_MEM.with(|cell| {
                        if let Some(m) = cell.borrow_mut().as_mut() {
                            m.buffer.borrow_mut().clear();
                        }
                    });
                    NativeCrypto.sha256(input)
                }
            }
            let child_addr = Address::from_low_u64_be(0x8007);
            // Child: STATICCALL(gas, SHA2_256, 0, 32, 0, 0) [retSize = 0!]; CALLDATALOAD(0); MSTORE(0); RETURN(0, 32)
            let child_bc = vec![
                0x5F, 0x5F, // retSize = 0, retOffset = 0
                0x60, 0x20, 0x5F, // argsSize = 32, argsOffset = 0
                0x60, 0x02, // precompile 0x02 (SHA2_256)
                0x5A, 0xFA, // GAS; STATICCALL
                0x50, // POP ok
                0x5F, 0x35, // CALLDATALOAD(0) from CallerMemory
                0x5F, 0x52, // MSTORE(0, word)
                0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
            ];
            let parent_bc = vec![
                0x61, 0x11, 0x22, 0x5F, 0x52, // MSTORE(0, 0x1122)
                0x60, 0x20, 0x60, 0x40, // retSize = 32, retOffset = 0x40
                0x60, 0x20, 0x5F, // argsSize = 32, argsOffset = 0
                0x61, 0x80, 0x07, // child address 0x8007
                0x5A, 0xFA, // GAS; STATICCALL
                0x50, // POP ok
                0x60, 0x20, 0x60, 0x40, 0xF3, // RETURN(0x40, 32)
            ];
            let child_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&child_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&child_bc)),
            );
            let parent_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&parent_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&parent_bc)),
            );
            let trunc_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 200_000,
                to: TxKind::Call(target),
                ..Default::default()
            });
            let mut results = Vec::new();
            for mode in ["canonical", "fast", "tco"] {
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![
                        (target, parent_code.clone()),
                        (child_addr, child_code.clone()),
                    ],
                }));
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 200_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                let mut vm = VM::new(
                    env,
                    &mut db,
                    &trunc_tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    &TruncatingShaCrypto,
                    None,
                )
                .unwrap();
                if mode == "canonical" {
                    vm.opcode_tracer.active = true;
                    vm.opcode_tracer.cfg.disable_storage = true;
                }
                vm.prepare_execution().unwrap();
                PRECOMPILE_TRUNC_MEM.with(|cell| {
                    *cell.borrow_mut() = Some(vm.current_call_frame.memory.clone());
                });
                let res = match mode {
                    "canonical" => vm.run_execution().unwrap(),
                    "fast" => vm.run_dispatch_fast().unwrap(),
                    "tco" => vm.run_dispatch_tco().unwrap(),
                    _ => unreachable!(),
                };
                PRECOMPILE_TRUNC_MEM.with(|cell| {
                    *cell.borrow_mut() = None;
                });
                assert!(res.is_success(), "{mode}: expected success");
                assert_eq!(res.output.as_ref(), &[0u8; 32]);
                results.push(res);
            }
            assert_eq!(
                results[0], results[1],
                "canonical vs fast zero-output precompile truncation"
            );
            assert_eq!(
                results[1], results[2],
                "fast vs tco zero-output precompile truncation"
            );
        }

        // Panicking precompile callback unwind + resume parity across ALL THREE dispatchers:
        // a custom `Crypto::sha256` clears the shared buffer and panics inside `STATICCALL`;
        // `PrecompileCallUnwindGuard` pushes `FAIL` (0), clears `last_opcode_gas_cost`, finalizes
        // the `STATICCALL` step cleanly, and refreshes memory on resume so all three dispatchers
        // complete identically without stack underflow or leaked CALL gas-cost overrides.
        {
            use ethrex_crypto::{Crypto, NativeCrypto};
            use std::sync::atomic::{AtomicBool, Ordering};
            thread_local! {
                static PRECOMPILE_PANIC_MEM: std::cell::RefCell<Option<crate::memory::Memory>> =
                    const { std::cell::RefCell::new(None) };
            }
            #[derive(Debug)]
            struct PanickingShaCrypto {
                should_panic: AtomicBool,
            }
            impl Crypto for PanickingShaCrypto {
                fn sha256(&self, input: &[u8]) -> [u8; 32] {
                    if self.should_panic.load(Ordering::Relaxed) {
                        PRECOMPILE_PANIC_MEM.with(|cell| {
                            if let Some(m) = cell.borrow_mut().as_mut() {
                                m.buffer.borrow_mut().clear();
                            }
                        });
                        #[allow(clippy::panic)]
                        {
                            panic!("simulated panicking precompile callback");
                        }
                    }
                    NativeCrypto.sha256(input)
                }
            }
            // STATICCALL(gas, SHA2_256, 0, 32, 0, 0) -> stack pushes ok (0 on panic unwind);
            // PUSH0; MSTORE (stores ok=0); RETURN(0, 32)
            let panic_call_bc = vec![
                0x61, 0x11, 0x22, 0x5F, 0x52, // MSTORE(0, 0x1122)
                0x5F, 0x5F, // retSize = 0, retOffset = 0
                0x60, 0x20, 0x5F, // argsSize = 32, argsOffset = 0
                0x60, 0x02, // precompile 0x02 (SHA2_256)
                0x5A, 0xFA, // GAS; STATICCALL
                0x5F, 0x52, // MSTORE(0, ok) — consumes pushed FAIL(0) cleanly!
                0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
            ];
            let panic_call_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&panic_call_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&panic_call_bc)),
            );
            let panic_call_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 200_000,
                to: TxKind::Call(target),
                ..Default::default()
            });
            let mut results = Vec::new();
            for mode in ["canonical", "fast", "tco"] {
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, panic_call_code.clone())],
                }));
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 200_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                let crypto = PanickingShaCrypto {
                    should_panic: AtomicBool::new(true),
                };
                let mut vm = VM::new(
                    env,
                    &mut db,
                    &panic_call_tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    &crypto,
                    None,
                )
                .unwrap();
                if mode == "canonical" {
                    vm.opcode_tracer.active = true;
                    vm.opcode_tracer.cfg.disable_storage = true;
                }
                vm.prepare_execution().unwrap();
                PRECOMPILE_PANIC_MEM.with(|cell| {
                    *cell.borrow_mut() = Some(vm.current_call_frame.memory.clone());
                });
                let run_once = |vm: &mut VM<'_>| match mode {
                    "canonical" => vm.run_execution(),
                    "fast" => vm.run_dispatch_fast(),
                    "tco" => vm.run_dispatch_tco(),
                    _ => unreachable!(),
                };
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = run_once(&mut vm);
                }));
                PRECOMPILE_PANIC_MEM.with(|cell| {
                    *cell.borrow_mut() = None;
                });
                assert!(caught.is_err(), "{mode}: expected precompile panic");
                // Guard must have pushed FAIL (0) and cleared pending CALL gas-cost override.
                assert_eq!(vm.current_call_frame.stack.len(), 1);
                assert_eq!(
                    *vm.current_call_frame.stack.top_mut().unwrap(),
                    U256::zero()
                );
                assert!(vm.opcode_tracer.last_opcode_gas_cost.is_none());
                crypto.should_panic.store(false, Ordering::Relaxed);
                let resumed = run_once(&mut vm).unwrap();
                assert!(resumed.is_success(), "{mode}: expected success on resume");
                assert_eq!(resumed.output.as_ref(), &[0u8; 32]);
                if mode == "canonical" {
                    // Verify the resumed `PUSH0` after `STATICCALL` was charged its own 2 gas
                    // (not the leaked STATICCALL gas-cost override).
                    let steps = vm.opcode_tracer.take_result().steps;
                    let push0_step = steps.iter().find(|s| s.pc == 14).unwrap();
                    assert_eq!(push0_step.gas_cost, 2);
                }
                results.push(resumed);
            }
            assert_eq!(
                results[0], results[1],
                "canonical vs fast precompile panic resume"
            );
            assert_eq!(
                results[1], results[2],
                "fast vs tco precompile panic resume"
            );
        }

        // Active-borrow error path (`TcoExit::MemoryBorrowed` / `InnerExit::Error` /
        // `poll_jump_cancel`): a `cancel_check` callback retains a live `RefCell` borrow on the
        // shared backing buffer and returns `false`. All THREE dispatchers must reject execution
        // with `VMError::Internal` ("actively borrowed") while preserving the exact pre-jump
        // `(pc, gas_remaining, stack)` checkpoint, and after releasing the borrow all three must
        // resume cleanly and match baseline (including canonical struct-log trace).
        {
            use std::rc::Rc;
            thread_local! {
                static ACTIVE_BORROW_SRC: std::cell::RefCell<Option<&'static std::cell::RefCell<Vec<u8>>>> =
                    const { std::cell::RefCell::new(None) };
                static ACTIVE_BORROW_GUARD: std::cell::RefCell<Option<std::cell::Ref<'static, Vec<u8>>>> =
                    const { std::cell::RefCell::new(None) };
            }
            let bc = vec![
                0x61, 0xCA, 0xFE, 0x5F, 0x52, // MSTORE(0, 0xCAFE)
                0x61, 0x12, 0x34, // PUSH2 0x1234
                0x60, 0x0B, 0x56, // PUSH1 11; JUMP (pc = 10)
                0x5B, // JUMPDEST (pc = 11)
                0x60, 0x20, 0x52, // MSTORE(0x20, 0x1234)
                0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
            ];
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&bc),
                H256(ethrex_crypto::keccak::keccak_hash(&bc)),
            );
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 200_000,
                to: TxKind::Call(target),
                ..Default::default()
            });
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 200_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                env
            };
            let mut db_ref = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code.clone())],
            }));
            let mut vm_ref = VM::new(
                make_env(),
                &mut db_ref,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_ref.opcode_tracer.active = true;
            vm_ref.opcode_tracer.cfg.disable_storage = true;
            vm_ref.prepare_execution().unwrap();
            let baseline = vm_ref.run_execution().unwrap();
            let step_key = |steps: &[ethrex_common::tracing::OpcodeStep]| {
                steps
                    .iter()
                    .map(|s| (s.pc, s.op, s.gas, s.gas_cost, s.error.clone()))
                    .collect::<Vec<_>>()
            };
            let baseline_steps = step_key(&vm_ref.opcode_tracer.take_result().steps);

            let mut checkpoints = Vec::new();
            for mode in ["canonical", "fast", "tco"] {
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code.clone())],
                }));
                let mut vm = VM::new(
                    make_env(),
                    &mut db,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                if mode == "canonical" {
                    vm.opcode_tracer.active = true;
                    vm.opcode_tracer.cfg.disable_storage = true;
                }
                vm.prepare_execution().unwrap();
                // Leak a cloned `Rc` handle solely for this test so `Ref<'static, Vec<u8>>` can
                // stay borrowed across `cancel_check` return without any `unsafe`.
                let leaked_rc: &'static Rc<std::cell::RefCell<Vec<u8>>> =
                    Box::leak(Box::new(Rc::clone(&vm.current_call_frame.memory.buffer)));
                ACTIVE_BORROW_SRC.with(|cell| {
                    *cell.borrow_mut() = Some(leaked_rc.as_ref());
                });
                let borrow_cb = || {
                    ACTIVE_BORROW_SRC.with(|src_cell| {
                        if let Some(rc_ref) = *src_cell.borrow() {
                            ACTIVE_BORROW_GUARD.with(|g_cell| {
                                *g_cell.borrow_mut() = Some(rc_ref.borrow());
                            });
                        }
                    });
                    false
                };
                vm.cancel_check = Some(&borrow_cb);
                let run_once = |vm: &mut VM<'_>| match mode {
                    "canonical" => vm.run_execution(),
                    "fast" => vm.run_dispatch_fast(),
                    "tco" => vm.run_dispatch_tco(),
                    _ => unreachable!(),
                };
                let err = run_once(&mut vm).unwrap_err();
                // Release the active borrow before inspecting/resuming.
                ACTIVE_BORROW_GUARD.with(|g_cell| {
                    *g_cell.borrow_mut() = None;
                });
                ACTIVE_BORROW_SRC.with(|src_cell| {
                    *src_cell.borrow_mut() = None;
                });
                assert!(
                    format!("{err:?}").contains("actively borrowed"),
                    "{mode}: expected actively-borrowed internal error, got {err:?}"
                );
                let cp = (
                    vm.current_call_frame.pc,
                    vm.current_call_frame.gas_remaining,
                    vm.current_call_frame.stack.clone(),
                );
                assert_eq!(cp.0, 10, "{mode}: must preserve pre-JUMP pc");
                vm.cancel_check = None;
                let resumed = run_once(&mut vm).unwrap();
                assert_eq!(resumed, baseline, "{mode}: resumed result mismatch");
                if mode == "canonical" {
                    let resumed_steps = step_key(&vm.opcode_tracer.take_result().steps);
                    assert_eq!(resumed_steps, baseline_steps);
                }
                checkpoints.push(cp);
            }
            assert_eq!(
                checkpoints[0], checkpoints[1],
                "canonical vs fast borrow cp"
            );
            assert_eq!(checkpoints[1], checkpoints[2], "fast vs tco borrow cp");
        }

        // Active-borrow error during precompile `STATICCALL` with active call tracer:
        // `PrecompileCallUnwindGuard` must balance `stack` (`FAIL` pushed) and `tracer.exit_context`
        // on non-panicking `Err` from `refresh_cached_base()` as well as on panic unwind.
        {
            use ethrex_crypto::{Crypto, NativeCrypto};
            use std::rc::Rc;
            thread_local! {
                static PC_BORROW_SRC: std::cell::RefCell<Option<&'static std::cell::RefCell<Vec<u8>>>> =
                    const { std::cell::RefCell::new(None) };
                static PC_BORROW_GUARD: std::cell::RefCell<Option<std::cell::Ref<'static, Vec<u8>>>> =
                    const { std::cell::RefCell::new(None) };
            }
            #[derive(Debug)]
            struct BorrowingShaCrypto;
            impl Crypto for BorrowingShaCrypto {
                fn sha256(&self, input: &[u8]) -> [u8; 32] {
                    PC_BORROW_SRC.with(|src_cell| {
                        if let Some(rc_ref) = *src_cell.borrow() {
                            PC_BORROW_GUARD.with(|g_cell| {
                                *g_cell.borrow_mut() = Some(rc_ref.borrow());
                            });
                        }
                    });
                    NativeCrypto.sha256(input)
                }
            }
            let call_bc = vec![
                0x61, 0x11, 0x22, 0x5F, 0x52, // MSTORE(0, 0x1122)
                0x5F, 0x5F, // retSize = 0, retOffset = 0
                0x60, 0x20, 0x5F, // argsSize = 32, argsOffset = 0
                0x60, 0x02, // precompile 0x02 (SHA2_256)
                0x5A, 0xFA, // GAS; STATICCALL
                0x5F, 0x52, // MSTORE(0, ok)
                0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
            ];
            let call_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&call_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&call_bc)),
            );
            let call_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 200_000,
                to: TxKind::Call(target),
                ..Default::default()
            });
            let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, call_code)],
            }));
            let mut env = Environment {
                origin: sender,
                gas_limit: 200_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            let mut vm = VM::new(
                env,
                &mut db,
                &call_tx,
                crate::tracing::LevmCallTracer::new(false, false, 0),
                VMType::L1,
                &BorrowingShaCrypto,
                None,
            )
            .unwrap();
            vm.prepare_execution().unwrap();
            let leaked_rc: &'static Rc<std::cell::RefCell<Vec<u8>>> =
                Box::leak(Box::new(Rc::clone(&vm.current_call_frame.memory.buffer)));
            PC_BORROW_SRC.with(|cell| {
                *cell.borrow_mut() = Some(leaked_rc.as_ref());
            });
            let err = vm.run_execution().unwrap_err();
            PC_BORROW_GUARD.with(|g_cell| {
                *g_cell.borrow_mut() = None;
            });
            PC_BORROW_SRC.with(|src_cell| {
                *src_cell.borrow_mut() = None;
            });
            assert!(
                format!("{err:?}").contains("actively borrowed"),
                "expected actively-borrowed internal error, got {err:?}"
            );
            // Stack has FAIL(0) pushed and call tracer frame is balanced so resuming succeeds cleanly.
            assert_eq!(vm.current_call_frame.stack.len(), 1);
            assert_eq!(
                *vm.current_call_frame.stack.top_mut().unwrap(),
                U256::zero()
            );
            let resumed = vm.run_execution().unwrap();
            assert!(resumed.is_success());
            assert_eq!(resumed.output.as_ref(), &[0u8; 32]);
            vm.tracer.exit_context(&resumed, true).unwrap();
        }
    }

    /// Runs a contract across canonical `run_execution`, `run_dispatch_fast`, TCO `CANCEL_NONE`,
    /// TCO `CANCEL_ATOMIC` (single flag + periodic extras/heartbeat), and TCO `CANCEL_CALLBACK`,
    /// asserting bit-identical `ExecutionReport` across all five paths.
    fn assert_all_dispatch_modes_match(
        bc: &[u8],
        fork: Fork,
        gas_limit: u64,
        calldata: &[u8],
        label: &str,
    ) -> crate::errors::ExecutionReport {
        use crate::vm::{AtomicCancel, AtomicPositionCutoff, AtomicProgressHeartbeat};
        use std::sync::atomic::{AtomicBool, AtomicU64};

        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x7001);
        let code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(bc),
            H256(ethrex_crypto::keccak::keccak_hash(bc)),
        );
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit,
            to: TxKind::Call(target),
            data: Bytes::copy_from_slice(calldata),
            ..Default::default()
        });
        let make_env = || {
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                block_number: 22_000_123,
                chain_id: U256::from(1),
                ..Default::default()
            };
            env.config.fork = fork;
            env
        };
        let make_db = || {
            GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code.clone())],
            }))
        };

        // 1. Canonical reference (traced -> run_dispatch)
        let mut db_ref = make_db();
        let mut vm_ref = VM::new(
            make_env(),
            &mut db_ref,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_ref.opcode_tracer.active = true;
        vm_ref.opcode_tracer.cfg.disable_storage = true;
        let ref_report = vm_ref.execute().unwrap();

        // 2. TCO CANCEL_NONE
        let mut db_tco = make_db();
        let mut vm_tco = VM::new(
            make_env(),
            &mut db_tco,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        let tco_report = vm_tco.execute().unwrap();

        // 3. TCO CANCEL_ATOMIC (single flag)
        let flag = AtomicBool::new(false);
        let mut db_atomic1 = make_db();
        let mut vm_atomic1 = VM::new(
            make_env(),
            &mut db_atomic1,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_atomic1.cancel_atomic = Some(AtomicCancel::from_flag(&flag));
        let atomic1_report = vm_atomic1.execute().unwrap();

        // 4. TCO CANCEL_ATOMIC (extras + cutoff + progress heartbeat)
        let extra1 = AtomicBool::new(false);
        let extra2 = AtomicBool::new(false);
        let armed = AtomicUsize::new(usize::MAX);
        let executed = AtomicUsize::new(0);
        let hb_slot = AtomicU64::new(1u64 << 32);
        let mut db_atomic2 = make_db();
        let mut vm_atomic2 = VM::new(
            make_env(),
            &mut db_atomic2,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_atomic2.cancel_atomic = Some(AtomicCancel {
            primary: &flag,
            extra: [Some(&extra1), Some(&extra2), None],
            cutoff: Some(AtomicPositionCutoff {
                armed: &armed,
                executed: &executed,
                position: 5,
            }),
            progress: Some(AtomicProgressHeartbeat {
                slot: &hb_slot,
                generation: 1,
                epoch: std::time::Instant::now(),
            }),
        });
        let atomic2_report = vm_atomic2.execute().unwrap();

        // 5. TCO CANCEL_CALLBACK
        let never = || false;
        let mut db_cb = make_db();
        let mut vm_cb = VM::new(
            make_env(),
            &mut db_cb,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_cb.cancel_check = Some(&never);
        let cb_report = vm_cb.execute().unwrap();

        for (mode, report) in [
            ("tco_none", &tco_report),
            ("tco_atomic_flag", &atomic1_report),
            ("tco_atomic_full", &atomic2_report),
            ("tco_callback", &cb_report),
        ] {
            assert_eq!(
                report.result, ref_report.result,
                "{label} ({fork:?}, {mode}): result mismatch"
            );
            assert_eq!(
                report.gas_used, ref_report.gas_used,
                "{label} ({fork:?}, {mode}): gas_used mismatch"
            );
            assert_eq!(
                report.gas_spent, ref_report.gas_spent,
                "{label} ({fork:?}, {mode}): gas_spent mismatch"
            );
            assert_eq!(
                report.output, ref_report.output,
                "{label} ({fork:?}, {mode}): output mismatch"
            );
        }

        // Also compare raw `run_dispatch_fast` with `CANCEL_ATOMIC` against canonical `run_execution`.
        let mut db_fast = make_db();
        let mut vm_fast = VM::new(
            make_env(),
            &mut db_fast,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_fast.cancel_atomic = Some(AtomicCancel::from_flag(&flag));
        let fast_prep = vm_fast.prepare_execution();
        let mut db_can = make_db();
        let mut vm_can = VM::new(
            make_env(),
            &mut db_can,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_can.opcode_tracer.active = true;
        vm_can.opcode_tracer.cfg.disable_storage = true;
        let can_prep = vm_can.prepare_execution();
        if fast_prep.is_ok() && can_prep.is_ok() {
            let fast_ctx = vm_fast.run_dispatch_fast().unwrap();
            let can_ctx = vm_can.run_execution().unwrap();
            assert_eq!(
                fast_ctx, can_ctx,
                "{label} ({fork:?}, fast_atomic): ContextResult mismatch"
            );
        }

        ref_report
    }

    #[test]
    fn tco_eq_push1_push2_jumpi_fusion_differential_all_edges() {
        // 1. EQ + PUSH1 + JUMPI taken & untaken + GAS verification + calldata selector dispatch
        // CALLDATALOAD(0); PUSH1 0x42; EQ; PUSH1 16; JUMPI; GAS; PUSH0; MSTORE; PUSH1 32; PUSH0; RETURN;
        // [16]: JUMPDEST; GAS; PUSH1 0xAA; ADD; PUSH0; MSTORE; PUSH1 32; PUSH0; RETURN
        let bc_eq_push1 = vec![
            0x5F, 0x35, // 0..2: PUSH0; CALLDATALOAD
            0x60, 0x42, // 2..4: PUSH1 0x42
            0x14, // 4: EQ
            0x60, 0x10, // 5..7: PUSH1 16
            0x57, // 7: JUMPI
            0x5A, 0x5F, 0x52, 0x60, 0x20, 0x5F,
            0xF3, // 8..15: GAS; PUSH0; MSTORE; RETURN(0,32)
            0x00, // 15: STOP
            0x5B, // 16: JUMPDEST
            0x5A, 0x60, 0xAA, 0x01, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        let mut cd_match = [0u8; 32];
        cd_match[31] = 0x42;
        let cd_miss = [0u8; 32];
        for fork in [Fork::Shanghai, Fork::Cancun, Fork::Prague, Fork::Osaka] {
            let r_taken = assert_all_dispatch_modes_match(
                &bc_eq_push1,
                fork,
                100_000,
                &cd_match,
                "eq_push1_taken",
            );
            assert!(r_taken.is_success());
            let r_untaken = assert_all_dispatch_modes_match(
                &bc_eq_push1,
                fork,
                100_000,
                &cd_miss,
                "eq_push1_untaken",
            );
            assert!(r_untaken.is_success());
            assert_ne!(r_taken.output, r_untaken.output);
        }

        // 2. EQ + PUSH2 + JUMPI with target >= 256 (0x0110 = 272)
        let mut bc_eq_push2 = vec![
            0x5F, 0x35, // PUSH0; CALLDATALOAD
            0x60, 0x42, // PUSH1 0x42
            0x14, // EQ
            0x61, 0x01, 0x10, // PUSH2 0x0110 (272)
            0x57, // JUMPI
            0x5A, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // untaken
        ];
        bc_eq_push2.resize(0x0110, 0x00);
        bc_eq_push2.extend_from_slice(&[
            0x5B, // JUMPDEST at 0x0110
            0x5A, 0x60, 0xBB, 0x01, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ]);
        for fork in [Fork::Shanghai, Fork::Cancun, Fork::Osaka] {
            let r1 = assert_all_dispatch_modes_match(
                &bc_eq_push2,
                fork,
                100_000,
                &cd_match,
                "eq_push2_taken",
            );
            assert!(r1.is_success());
            let r2 = assert_all_dispatch_modes_match(
                &bc_eq_push2,
                fork,
                100_000,
                &cd_miss,
                "eq_push2_untaken",
            );
            assert!(r2.is_success());
            assert_ne!(r1.output, r2.output);
        }

        // 3. Exact step-by-step OOG sweep across EQ + PUSH1/2 + JUMPI (taken valid, untaken,
        //    taken invalid jumpdest, and deferred gas debt before EQ).
        let bc_oog_push1_taken = vec![
            0x60, 0x07, 0x60, 0x07, // PUSH1 7; PUSH1 7 (6 gas)
            0x14, 0x60, 0x09, 0x57, // EQ; PUSH1 9; JUMPI (16 gas)
            0x00, // STOP
            0x5B, 0x00, // JUMPDEST (1 gas); STOP
        ];
        let bc_oog_push1_untaken = vec![
            0x60, 0x07, 0x60, 0x08, // PUSH1 7; PUSH1 8
            0x14, 0x60, 0x09, 0x57, // EQ; PUSH1 9; JUMPI
            0x5A, 0x50, 0x00, // GAS; POP; STOP
        ];
        let bc_oog_push2_invalid = vec![
            0x60, 0x07, 0x60, 0x07, // PUSH1 7; PUSH1 7
            0x14, 0x61, 0x00, 0x01, 0x57, // EQ; PUSH2 1 (invalid JUMPDEST); JUMPI
            0x00,
        ];
        let bc_oog_push2_oob = vec![
            0x60, 0x07, 0x60, 0x07, 0x14, 0x61, 0x0F, 0xFF, 0x57, // target past end
        ];
        for (label, bc) in [
            ("eq_push1_taken_oog", &bc_oog_push1_taken),
            ("eq_push1_untaken_oog", &bc_oog_push1_untaken),
            ("eq_push2_invalid_oog", &bc_oog_push2_invalid),
            ("eq_push2_oob_oog", &bc_oog_push2_oob),
        ] {
            for extra_gas in 0u64..=35 {
                assert_all_dispatch_modes_match(
                    bc,
                    Fork::Osaka,
                    21_000 + extra_gas,
                    &[],
                    &format!("{label}_g{extra_gas}"),
                );
            }
        }

        // 4. Stack underflow (0 items, 1 item) and full stack depth 1024 (EQ reduces 1024 -> 1023,
        //    so PUSH1/PUSH2 + JUMPI MUST succeed without StackOverflow!).
        let bc_underflow_0 = vec![0x14, 0x60, 0x04, 0x57, 0x5B];
        let bc_underflow_1 = vec![0x5F, 0x14, 0x60, 0x05, 0x57, 0x5B];
        assert_all_dispatch_modes_match(
            &bc_underflow_0,
            Fork::Osaka,
            100_000,
            &[],
            "eq_underflow_0",
        );
        assert_all_dispatch_modes_match(
            &bc_underflow_1,
            Fork::Osaka,
            100_000,
            &[],
            "eq_underflow_1",
        );

        let mut bc_full_1024 = vec![0x5F; 1024]; // 1024 zeros on stack
        let dest = (bc_full_1024.len() + 6) as u16;
        bc_full_1024.extend_from_slice(&[
            0x14, // EQ (1024 -> 1023)
            0x61,
            (dest >> 8) as u8,
            (dest & 0xFF) as u8, // PUSH2 dest (1023 -> 1024)
            0x57,                // JUMPI (1024 -> 1022, taken!)
            0xFE,                // unreachable INVALID
            0x5B,                // JUMPDEST at `dest`
            0x50,
            0x50,
            0x50,
            0x5A,
            0x5F,
            0x52,
            0x60,
            0x20,
            0x5F,
            0xF3,
        ]);
        let r_1024 = assert_all_dispatch_modes_match(
            &bc_full_1024,
            Fork::Osaka,
            100_000,
            &[],
            "eq_push2_jumpi_depth_1024",
        );
        assert!(r_1024.is_success());

        // 5. End-of-bytecode truncations
        for (label, bc) in [
            ("eq_eof", vec![0x5F, 0x5F, 0x14]),
            ("eq_push1_trunc", vec![0x5F, 0x5F, 0x14, 0x60]),
            ("eq_push2_trunc1", vec![0x5F, 0x5F, 0x14, 0x61]),
            ("eq_push2_trunc2", vec![0x5F, 0x5F, 0x14, 0x61, 0x05]),
            (
                "eq_push1_jumpi_eof_untaken",
                vec![0x60, 0x01, 0x60, 0x02, 0x14, 0x60, 0x00, 0x57],
            ),
            (
                "eq_push2_jumpi_eof_untaken",
                vec![0x60, 0x01, 0x60, 0x02, 0x14, 0x61, 0x00, 0x00, 0x57],
            ),
        ] {
            assert_all_dispatch_modes_match(&bc, Fork::Osaka, 100_000, &[], label);
        }
    }

    #[test]
    fn tco_dup2_swap1_fusion_and_push20_and_differential_all_edges() {
        // 1. DUP2 + SWAP1 normal execution: start with [B=0x22, A=0x11] (top=A, second=B).
        //    After DUP2 + SWAP1: stack top-to-bottom MUST be [A=0x11, B=0x22, B=0x22].
        let bc_dup2_swap1 = vec![
            0x60, 0x22, // push B
            0x60, 0x11, // push A (top)
            0x81, 0x90, // DUP2; SWAP1
            0x60, 0x00, 0x52, // MSTORE(0, top)   -> 0x11
            0x60, 0x20, 0x52, // MSTORE(32, next) -> 0x22
            0x60, 0x40, 0x52, // MSTORE(64, next) -> 0x22
            0x5A, 0x60, 0x60, 0x52, // MSTORE(96, GAS)
            0x60, 0x80, 0x5F, 0xF3, // RETURN(0, 128)
        ];
        for fork in [Fork::Shanghai, Fork::Cancun, Fork::Osaka] {
            let r = assert_all_dispatch_modes_match(
                &bc_dup2_swap1,
                fork,
                100_000,
                &[],
                "dup2_swap1_ok",
            );
            assert!(r.is_success());
            assert_eq!(U256::from_big_endian(&r.output[0..32]), U256::from(0x11));
            assert_eq!(U256::from_big_endian(&r.output[32..64]), U256::from(0x22));
            assert_eq!(U256::from_big_endian(&r.output[64..96]), U256::from(0x22));
        }

        // DUP2 + SWAP1 OOG sweep, underflow (depth 0 & 1), depth 1023 (succeeds), depth 1024 (overflow!), EOF
        let bc_dup2_swap1_oog = vec![0x60, 0x22, 0x60, 0x11, 0x81, 0x90, 0x00];
        for extra_gas in 0u64..=20 {
            assert_all_dispatch_modes_match(
                &bc_dup2_swap1_oog,
                Fork::Osaka,
                21_000 + extra_gas,
                &[],
                &format!("dup2_swap1_oog_g{extra_gas}"),
            );
        }
        assert_all_dispatch_modes_match(&[0x81, 0x90], Fork::Osaka, 100_000, &[], "dup2_uf0");
        assert_all_dispatch_modes_match(&[0x5F, 0x81, 0x90], Fork::Osaka, 100_000, &[], "dup2_uf1");
        let mut bc_dup2_1023 = vec![0x5F; 1023];
        bc_dup2_1023.extend_from_slice(&[0x81, 0x90, 0x00]); // depth 1023 -> 1024 OK!
        let r_1023 = assert_all_dispatch_modes_match(
            &bc_dup2_1023,
            Fork::Osaka,
            100_000,
            &[],
            "dup2_swap1_1023",
        );
        assert!(r_1023.is_success());
        let mut bc_dup2_1024 = vec![0x5F; 1024];
        bc_dup2_1024.extend_from_slice(&[0x81, 0x90, 0x00]); // depth 1024 -> StackOverflow!
        let r_1024 = assert_all_dispatch_modes_match(
            &bc_dup2_1024,
            Fork::Osaka,
            100_000,
            &[],
            "dup2_swap1_1024",
        );
        assert!(!r_1024.is_success());

        // 2. PUSH20 + AND (Solidity address mask + arbitrary 20-byte mask + unfused PUSH20)
        let mut bc_push20_and = vec![0x5F, 0x35]; // CALLDATALOAD(0)
        bc_push20_and.push(0x73); // PUSH20
        bc_push20_and.extend_from_slice(&[
            0xF0, 0xE1, 0xD2, 0xC3, 0xB4, 0xA5, 0x96, 0x87, 0x78, 0x69, 0x5A, 0x4B, 0x3C, 0x2D,
            0x1E, 0x0F, 0xAA, 0xBB, 0xCC, 0xDD,
        ]);
        bc_push20_and.push(0x16); // AND
        bc_push20_and.extend_from_slice(&[0x5F, 0x52]); // MSTORE(0, masked)
        // Also test unfused PUSH20 (followed by MSTORE, not AND)
        bc_push20_and.push(0x73);
        bc_push20_and.extend_from_slice(&[
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
            0x0F, 0x10, 0x11, 0x12, 0x13, 0x14,
        ]);
        bc_push20_and.extend_from_slice(&[0x60, 0x20, 0x52]); // MSTORE(32, unfused)
        bc_push20_and.extend_from_slice(&[0x5A, 0x60, 0x40, 0x52]); // MSTORE(64, GAS)
        bc_push20_and.extend_from_slice(&[0x60, 0x60, 0x5F, 0xF3]); // RETURN(0, 96)
        let cd_all_ff = [0xFFu8; 32];
        for fork in [Fork::Shanghai, Fork::Cancun, Fork::Osaka] {
            let r = assert_all_dispatch_modes_match(
                &bc_push20_and,
                fork,
                100_000,
                &cd_all_ff,
                "push20_and_ok",
            );
            assert!(r.is_success());
            assert_eq!(&r.output[0..12], &[0u8; 12]);
            assert_eq!(
                &r.output[12..32],
                &[
                    0xF0, 0xE1, 0xD2, 0xC3, 0xB4, 0xA5, 0x96, 0x87, 0x78, 0x69, 0x5A, 0x4B, 0x3C,
                    0x2D, 0x1E, 0x0F, 0xAA, 0xBB, 0xCC, 0xDD
                ]
            );
        }

        // PUSH20 + AND edge cases: depth 0 (AND underflows!), depth 1023 (OK!), depth 1024 (PUSH20
        // MUST StackOverflow!), OOG sweep, truncated PUSH20 at EOF!
        let mut bc_p20_uf = vec![0x73];
        bc_p20_uf.extend_from_slice(&[0xFF; 20]);
        bc_p20_uf.push(0x16);
        let r_uf =
            assert_all_dispatch_modes_match(&bc_p20_uf, Fork::Osaka, 100_000, &[], "push20_and_uf");
        assert!(!r_uf.is_success());

        let mut bc_p20_1023 = vec![0x5F; 1023];
        bc_p20_1023.push(0x73);
        bc_p20_1023.extend_from_slice(&[0xFF; 20]);
        bc_p20_1023.extend_from_slice(&[0x16, 0x00]);
        let r_p20_1023 = assert_all_dispatch_modes_match(
            &bc_p20_1023,
            Fork::Osaka,
            100_000,
            &[],
            "push20_and_1023",
        );
        assert!(r_p20_1023.is_success());

        let mut bc_p20_1024 = vec![0x5F; 1024];
        bc_p20_1024.push(0x73);
        bc_p20_1024.extend_from_slice(&[0xFF; 20]);
        bc_p20_1024.extend_from_slice(&[0x16, 0x00]);
        let r_p20_1024 = assert_all_dispatch_modes_match(
            &bc_p20_1024,
            Fork::Osaka,
            100_000,
            &[],
            "push20_and_1024",
        );
        assert!(!r_p20_1024.is_success());

        let mut bc_p20_oog = vec![0x60, 0xFF, 0x73];
        bc_p20_oog.extend_from_slice(&[0xFF; 20]);
        bc_p20_oog.extend_from_slice(&[0x16, 0x00]);
        for extra_gas in 0u64..=16 {
            assert_all_dispatch_modes_match(
                &bc_p20_oog,
                Fork::Osaka,
                21_000 + extra_gas,
                &[],
                &format!("push20_and_oog_g{extra_gas}"),
            );
        }

        // Truncated PUSH20 at EOF (only 7 immediate bytes after 0x73)
        let bc_p20_trunc = vec![0x60, 0xFF, 0x73, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77];
        assert_all_dispatch_modes_match(
            &bc_p20_trunc,
            Fork::Osaka,
            100_000,
            &[],
            "push20_trunc_eof",
        );
    }

    #[test]
    fn tco_atomic_cancel_covers_fused_jumps_extras_cutoff_heartbeat_and_resume() {
        use crate::vm::{AtomicCancel, AtomicPositionCutoff, AtomicProgressHeartbeat};
        use std::sync::atomic::{AtomicBool, AtomicU64};

        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x7002);
        let make_tx = |gas_limit: u64| {
            Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit,
                to: TxKind::Call(target),
                ..Default::default()
            })
        };
        let make_env = |gas_limit: u64| {
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            env
        };

        struct HookedBlockHashDb<F: Fn() + Send + Sync> {
            inner: MultiContractDb,
            on_blockhash: F,
        }
        impl<F: Fn() + Send + Sync> Database for HookedBlockHashDb<F> {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                self.inner.get_account_state(addr)
            }
            fn get_storage_value(&self, addr: Address, key: H256) -> Result<U256, DatabaseError> {
                self.inner.get_storage_value(addr, key)
            }
            fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError> {
                (self.on_blockhash)();
                self.inner.get_block_hash(block_number)
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                self.inner.get_chain_config()
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                self.inner.get_account_code(code_hash)
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                self.inner.get_code_metadata(code_hash)
            }
        }

        let make_env_bn = |gas_limit: u64| {
            let mut env = make_env(gas_limit);
            env.block_number = 10;
            env
        };

        // 1. Deterministic between-jump-1-and-jump-2 cancellation across ALL 8 fused jump forms.
        //    Each contract executes: <jump #1 -> dest>; STOP; [dest]: JUMPDEST; PUSH1 1; BLOCKHASH;
        //    POP; <jump #2 -> dest>. The intervening `STOP` proves jump #1 was taken (never
        //    fallthrough), and `BLOCKHASH` synchronously flips `primary` right between jump #1 and
        //    jump #2 so jump #2 MUST cancel immediately at its exact fusion-entry PC.
        let two_jump_programs: [(&str, Vec<u8>, usize); 8] = [
            // [0..3]: PUSH1 4; JUMP; [3]: STOP; [4]: JUMPDEST; [5..9]: PUSH1 1; BLOCKHASH; POP; [9]: PUSH1 4; JUMP
            (
                "push1_jump",
                vec![
                    0x60, 0x04, 0x56, 0x00, 0x5B, 0x60, 0x01, 0x40, 0x50, 0x60, 0x04, 0x56,
                ],
                9,
            ),
            // [0..4]: PUSH2 5; JUMP; [4]: STOP; [5]: JUMPDEST; [6..10]: PUSH1 1; BLOCKHASH; POP; [10]: PUSH2 5; JUMP
            (
                "push2_jump",
                vec![
                    0x61, 0x00, 0x05, 0x56, 0x00, 0x5B, 0x60, 0x01, 0x40, 0x50, 0x61, 0x00, 0x05,
                    0x56,
                ],
                10,
            ),
            // [0..5]: PUSH1 1; PUSH1 6; JUMPI; [5]: STOP; [6]: JUMPDEST; [7..11]: PUSH1 1; BLOCKHASH; POP; [11..13]: PUSH1 1; [13]: PUSH1 6; JUMPI
            (
                "push1_jumpi",
                vec![
                    0x60, 0x01, 0x60, 0x06, 0x57, 0x00, 0x5B, 0x60, 0x01, 0x40, 0x50, 0x60, 0x01,
                    0x60, 0x06, 0x57,
                ],
                13,
            ),
            // [0..6]: PUSH1 1; PUSH2 7; JUMPI; [6]: STOP; [7]: JUMPDEST; [8..12]: PUSH1 1; BLOCKHASH; POP; [12..14]: PUSH1 1; [14]: PUSH2 7; JUMPI
            (
                "push2_jumpi",
                vec![
                    0x60, 0x01, 0x61, 0x00, 0x07, 0x57, 0x00, 0x5B, 0x60, 0x01, 0x40, 0x50, 0x60,
                    0x01, 0x61, 0x00, 0x07, 0x57,
                ],
                14,
            ),
            // [0..5]: PUSH0; ISZERO; PUSH1 6; JUMPI; [5]: STOP; [6]: JUMPDEST; [7..11]: PUSH1 1; BLOCKHASH; POP; [11]: PUSH0; [12]: ISZERO; PUSH1 6; JUMPI
            (
                "iszero_push1_jumpi",
                vec![
                    0x5F, 0x15, 0x60, 0x06, 0x57, 0x00, 0x5B, 0x60, 0x01, 0x40, 0x50, 0x5F, 0x15,
                    0x60, 0x06, 0x57,
                ],
                12,
            ),
            // [0..6]: PUSH0; ISZERO; PUSH2 7; JUMPI; [6]: STOP; [7]: JUMPDEST; [8..12]: PUSH1 1; BLOCKHASH; POP; [12]: PUSH0; [13]: ISZERO; PUSH2 7; JUMPI
            (
                "iszero_push2_jumpi",
                vec![
                    0x5F, 0x15, 0x61, 0x00, 0x07, 0x57, 0x00, 0x5B, 0x60, 0x01, 0x40, 0x50, 0x5F,
                    0x15, 0x61, 0x00, 0x07, 0x57,
                ],
                13,
            ),
            // [0..6]: PUSH0; PUSH0; EQ; PUSH1 7; JUMPI; [6]: STOP; [7]: JUMPDEST; [8..12]: PUSH1 1; BLOCKHASH; POP; [12..14]: PUSH0; PUSH0; [14]: EQ; PUSH1 7; JUMPI
            (
                "eq_push1_jumpi",
                vec![
                    0x5F, 0x5F, 0x14, 0x60, 0x07, 0x57, 0x00, 0x5B, 0x60, 0x01, 0x40, 0x50, 0x5F,
                    0x5F, 0x14, 0x60, 0x07, 0x57,
                ],
                14,
            ),
            // [0..7]: PUSH0; PUSH0; EQ; PUSH2 8; JUMPI; [7]: STOP; [8]: JUMPDEST; [9..13]: PUSH1 1; BLOCKHASH; POP; [13..15]: PUSH0; PUSH0; [15]: EQ; PUSH2 8; JUMPI
            (
                "eq_push2_jumpi",
                vec![
                    0x5F, 0x5F, 0x14, 0x61, 0x00, 0x08, 0x57, 0x00, 0x5B, 0x60, 0x01, 0x40, 0x50,
                    0x5F, 0x5F, 0x14, 0x61, 0x00, 0x08, 0x57,
                ],
                15,
            ),
        ];

        for (label, bc, expected_jump2_pc) in &two_jump_programs {
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(bc),
                H256(ethrex_crypto::keccak::keccak_hash(bc)),
            );
            let flag = Arc::new(AtomicBool::new(false));
            let hook_calls = Arc::new(AtomicUsize::new(0));
            let flag_cb = flag.clone();
            let calls_cb = hook_calls.clone();
            let mut db = GeneralizedDatabase::new(Arc::new(HookedBlockHashDb {
                inner: MultiContractDb {
                    sender,
                    contracts: vec![(target, code)],
                },
                on_blockhash: move || {
                    calls_cb.fetch_add(1, Ordering::Relaxed);
                    flag_cb.store(true, Ordering::Relaxed);
                },
            }));
            let tx = make_tx(100_000);
            let mut vm = VM::new(
                make_env_bn(100_000),
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm.cancel_atomic = Some(AtomicCancel::from_flag(&flag));
            vm.prepare_execution().unwrap();
            let err = vm.run_dispatch_tco().unwrap_err();
            assert!(
                format!("{err:?}").contains("execution cancelled"),
                "{label}: expected execution cancelled, got {err:?}"
            );
            assert_eq!(
                hook_calls.load(Ordering::Relaxed),
                1,
                "{label}: must cancel immediately on jump #2 without re-entering BLOCKHASH"
            );
            assert_eq!(
                vm.current_call_frame.pc, *expected_jump2_pc,
                "{label}: must stop at jump #2 fusion-entry PC"
            );
        }

        // 1b. Deterministic zero-lag cancellation for EVERY secondary flag slot (`extra[0..3]`)
        //     and BOTH cutoff conditions (`armed == position`, `executed > position`) flipped
        //     strictly between jump #1 and jump #2 (would fail if any stop check had 63-jump lag).
        {
            let (_, ref bc_eq, expected_jump2_pc) = two_jump_programs[7];
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(bc_eq),
                H256(ethrex_crypto::keccak::keccak_hash(bc_eq)),
            );
            for case in [
                "extra_0",
                "extra_1",
                "extra_2",
                "cutoff_armed",
                "cutoff_executed",
            ] {
                let primary = AtomicBool::new(false);
                let extra0 = Arc::new(AtomicBool::new(false));
                let extra1 = Arc::new(AtomicBool::new(false));
                let extra2 = Arc::new(AtomicBool::new(false));
                let armed = Arc::new(AtomicUsize::new(usize::MAX));
                let executed = Arc::new(AtomicUsize::new(0));
                let hook_calls = Arc::new(AtomicUsize::new(0));
                let e0 = extra0.clone();
                let e1 = extra1.clone();
                let e2 = extra2.clone();
                let a_cb = armed.clone();
                let x_cb = executed.clone();
                let calls_cb = hook_calls.clone();
                let mut db = GeneralizedDatabase::new(Arc::new(HookedBlockHashDb {
                    inner: MultiContractDb {
                        sender,
                        contracts: vec![(target, code.clone())],
                    },
                    on_blockhash: move || {
                        calls_cb.fetch_add(1, Ordering::Relaxed);
                        match case {
                            "extra_0" => e0.store(true, Ordering::Relaxed),
                            "extra_1" => e1.store(true, Ordering::Relaxed),
                            "extra_2" => e2.store(true, Ordering::Relaxed),
                            "cutoff_armed" => a_cb.store(3, Ordering::Release),
                            "cutoff_executed" => x_cb.store(4, Ordering::Release),
                            _ => unreachable!(),
                        }
                    },
                }));
                let tx = make_tx(100_000);
                let mut vm = VM::new(
                    make_env_bn(100_000),
                    &mut db,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm.cancel_atomic = Some(AtomicCancel {
                    primary: &primary,
                    extra: [Some(&extra0), Some(&extra1), Some(&extra2)],
                    cutoff: Some(AtomicPositionCutoff {
                        armed: &armed,
                        executed: &executed,
                        position: 3,
                    }),
                    progress: None,
                });
                vm.prepare_execution().unwrap();
                let err = vm.run_dispatch_tco().unwrap_err();
                assert!(
                    format!("{err:?}").contains("execution cancelled"),
                    "{case}: expected execution cancelled, got {err:?}"
                );
                assert_eq!(
                    hook_calls.load(Ordering::Relaxed),
                    1,
                    "{case}: must cancel immediately on jump #2 (zero polling lag)"
                );
                assert_eq!(vm.current_call_frame.pc, expected_jump2_pc);
            }
        }

        // 2. Progress heartbeat + secondary flag + position cutoff on a 200-iteration loop
        //    (PUSH1 200; [2]: JUMPDEST; PUSH1 1; SWAP1; SUB; DUP1; PUSH1 2; JUMPI; STOP)
        let bc_loop_200 = vec![
            0x60, 0xC8, // PUSH1 200
            0x5B, // 2: JUMPDEST
            0x60, 0x01, 0x90, 0x03, // PUSH1 1; SWAP1; SUB  (n = n - 1)
            0x80, // DUP1
            0x60, 0x02, 0x57, // PUSH1 2; JUMPI
            0x50, 0x00, // POP; STOP
        ];
        let code_loop_200 = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&bc_loop_200),
            H256(ethrex_crypto::keccak::keccak_hash(&bc_loop_200)),
        );
        // 2a. Progress heartbeat records on jump #1 and every ATOMIC_CANCEL_STRIDE (64) taken
        //     jumps thereafter (jumps 1, 65, 129 — never on intermediate jumps 2..=64 or 66..=128).
        //     Loop runs 131 iterations (130 taken jumps), executing `PUSH1 1; BLOCKHASH; POP` right
        //     after each landing JUMPDEST so the hook inspects `hb_slot` immediately after jump #k.
        {
            let bc_cadence = vec![
                0x60, 0x83, // 0..2: PUSH1 131
                0x5B, // 2: JUMPDEST
                0x60, 0x01, 0x40, 0x50, // 3..7: PUSH1 1; BLOCKHASH; POP
                0x60, 0x01, 0x90, 0x03, // 7..11: PUSH1 1; SWAP1; SUB
                0x80, // 11: DUP1
                0x60, 0x02, 0x57, // 12..15: PUSH1 2; JUMPI (130 taken jumps)
                0x50, 0x00, // 15..17: POP; STOP
            ];
            let code_cadence = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&bc_cadence),
                H256(ethrex_crypto::keccak::keccak_hash(&bc_cadence)),
            );
            let primary = AtomicBool::new(false);
            let hb_slot = Arc::new(AtomicU64::new(7u64 << 32));
            let hb_cb = hb_slot.clone();
            let call_idx = Arc::new(AtomicUsize::new(0));
            let idx_cb = call_idx.clone();
            let sampled_jumps = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
            let jumps_cb = sampled_jumps.clone();
            let mut db = GeneralizedDatabase::new(Arc::new(HookedBlockHashDb {
                inner: MultiContractDb {
                    sender,
                    contracts: vec![(target, code_cadence)],
                },
                on_blockhash: move || {
                    // `k == 0` is before jump #1; `k >= 1` is immediately after taken jump #k.
                    let k = idx_cb.fetch_add(1, Ordering::Relaxed);
                    let packed = hb_cb.load(Ordering::Relaxed);
                    assert_eq!(packed >> 32, 7, "generation tag must be preserved");
                    if (packed & 0xffff_ffff) > 0 {
                        jumps_cb.lock().unwrap().push(k);
                        // Clear timestamp back to 0 so only a genuinely rearmed sample re-sets it.
                        hb_cb.store(7u64 << 32, Ordering::Relaxed);
                    }
                },
            }));
            let tx = make_tx(200_000);
            let mut vm = VM::new(
                make_env_bn(200_000),
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm.cancel_atomic = Some(AtomicCancel {
                primary: &primary,
                extra: [None, None, None],
                cutoff: None,
                progress: Some(AtomicProgressHeartbeat {
                    slot: &hb_slot,
                    generation: 7,
                    epoch: std::time::Instant::now(),
                }),
            });
            let report = vm.execute().unwrap();
            assert!(report.is_success());
            assert_eq!(
                *sampled_jumps.lock().unwrap(),
                vec![1, 65, 129],
                "heartbeat must sample on jump #1 and every 64 taken jumps thereafter"
            );
        }
        // 2b. Secondary flag already true cancels on jump #1; position cutoff also cancels!
        for (label, extra_set, armed_pos, exec_pos) in [
            ("extra_flag", true, usize::MAX, 0),
            ("cutoff_armed", false, 3, 0),
            ("cutoff_executed", false, usize::MAX, 4),
        ] {
            let primary = AtomicBool::new(false);
            let extra = AtomicBool::new(extra_set);
            let armed = AtomicUsize::new(armed_pos);
            let executed = AtomicUsize::new(exec_pos);
            let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code_loop_200.clone())],
            }));
            let tx = make_tx(100_000);
            let mut vm = VM::new(
                make_env(100_000),
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm.cancel_atomic = Some(AtomicCancel {
                primary: &primary,
                extra: [Some(&extra), None, None],
                cutoff: Some(AtomicPositionCutoff {
                    armed: &armed,
                    executed: &executed,
                    position: 3,
                }),
                progress: None,
            });
            let err = vm.execute().unwrap_err();
            assert!(
                format!("{err:?}").contains("execution cancelled"),
                "{label}: expected cancelled, got {err:?}"
            );
        }

        // 3. Exact OOG vs Cancelled ordering on `CANCEL_ATOMIC` + clean resume after clearing flag!
        //    EQ + PUSH1 9 + JUMPI (cost 16) + JUMPDEST (cost 1):
        //    - pre_gas == 15 -> OutOfGas even when `primary == true`
        //    - pre_gas == 16 -> Cancelled when `primary == true`, OutOfGas when `primary == false`
        //    - pre_gas >= 17 with `primary == true` -> Cancelled; clearing `cancel_atomic = None`
        //      and resuming produces the exact same `ContextResult` as uncanceled canonical!
        let bc_exact = vec![
            0x60, 0x05, 0x60, 0x05, // 6 gas
            0x14, 0x60, 0x09, 0x57, // EQ; PUSH1 9; JUMPI (16 gas)
            0x00, // 8: STOP
            0x5B, // 9: JUMPDEST (1 gas)
            0x60, 0x77, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // RETURN(0x77)
        ];
        let code_exact = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&bc_exact),
            H256(ethrex_crypto::keccak::keccak_hash(&bc_exact)),
        );
        let flag_true = AtomicBool::new(true);
        // 3a. pre_gas = 15 (total exec gas = 6 + 15 = 21) -> OOG, NOT Cancelled!
        {
            let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code_exact.clone())],
            }));
            let tx = make_tx(21_000 + 21);
            let mut vm = VM::new(
                make_env(21_000 + 21),
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm.cancel_atomic = Some(AtomicCancel::from_flag(&flag_true));
            let report = vm.execute().unwrap();
            assert!(!report.is_success(), "must OOG before polling cancel");
        }
        // 3b. pre_gas = 16 (total exec gas = 6 + 16 = 22) -> Cancelled when flag_true!
        {
            let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code_exact.clone())],
            }));
            let tx = make_tx(21_000 + 22);
            let mut vm = VM::new(
                make_env(21_000 + 22),
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm.cancel_atomic = Some(AtomicCancel::from_flag(&flag_true));
            let err = vm.execute().unwrap_err();
            assert!(format!("{err:?}").contains("execution cancelled"));
        }
        // 3c. Clean resume after atomic cancel on fused EQ+PUSH1+JUMPI, asserting the exact
        //     fusion-entry checkpoint (`pc = 4` at `EQ`, `gas_remaining = 79_000 - 6`, 2 stack items).
        {
            let mut db_res = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code_exact.clone())],
            }));
            let tx = make_tx(100_000);
            let mut vm_res = VM::new(
                make_env(100_000),
                &mut db_res,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_res.cancel_atomic = Some(AtomicCancel::from_flag(&flag_true));
            vm_res.prepare_execution().unwrap();
            let initial_gas = vm_res.current_call_frame.gas_remaining;
            let err = vm_res.run_dispatch_tco().unwrap_err();
            assert!(format!("{err:?}").contains("execution cancelled"));
            assert_eq!(
                vm_res.current_call_frame.pc, 4,
                "fusion-entry checkpoint PC must point at EQ (offset 4)"
            );
            assert_eq!(
                vm_res.current_call_frame.gas_remaining,
                initial_gas - 6,
                "fusion-entry checkpoint gas must reflect only the two preceding PUSH1s (6 gas)"
            );
            assert_eq!(
                vm_res.current_call_frame.stack.len(),
                2,
                "fusion-entry checkpoint stack must retain both EQ operands"
            );
            vm_res.cancel_atomic = None;
            let resumed = vm_res.run_dispatch_tco().unwrap();
            assert!(resumed.is_success());
            assert_eq!(U256::from_big_endian(&resumed.output), U256::from(0x77));

            let mut db_ref = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code_exact)],
            }));
            let mut vm_ref = VM::new(
                make_env(100_000),
                &mut db_ref,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_ref.opcode_tracer.active = true;
            vm_ref.opcode_tracer.cfg.disable_storage = true;
            vm_ref.prepare_execution().unwrap();
            let canonical = vm_ref.run_execution().unwrap();
            assert_eq!(resumed, canonical, "resumed TCO must match canonical");
        }

        // 4. Canonical dispatch (`run_execution` with tracer active) records atomic progress
        //    heartbeats immediately for TWO consecutive 1-jump claims on the same worker thread
        //    (verifying claim B never waits 63 polls behind claim A's thread-local tick).
        {
            let bc_one_jump = vec![0x60, 0x03, 0x56, 0x5B, 0x00]; // PUSH1 3; JUMP; JUMPDEST; STOP
            let code_one_jump = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&bc_one_jump),
                H256(ethrex_crypto::keccak::keccak_hash(&bc_one_jump)),
            );
            let primary = AtomicBool::new(false);
            for gen_id in [9u32, 10u32] {
                let hb_slot = AtomicU64::new(u64::from(gen_id) << 32);
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code_one_jump.clone())],
                }));
                let tx = make_tx(100_000);
                let mut vm = VM::new(
                    make_env(100_000),
                    &mut db,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm.opcode_tracer.active = true;
                vm.opcode_tracer.cfg.disable_storage = true;
                vm.cancel_atomic = Some(AtomicCancel {
                    primary: &primary,
                    extra: [None, None, None],
                    cutoff: None,
                    progress: Some(AtomicProgressHeartbeat {
                        slot: &hb_slot,
                        generation: gen_id,
                        epoch: std::time::Instant::now(),
                    }),
                });
                let report = vm.execute().unwrap();
                assert!(report.is_success());
                let packed = hb_slot.load(Ordering::Relaxed);
                assert_eq!(packed >> 32, u64::from(gen_id));
                assert!(
                    (packed & 0xffff_ffff) > 0,
                    "claim gen={gen_id}: canonical OpJumpHandler must record first progress sample immediately"
                );
            }
        }
    }

    #[test]
    fn tco_aligned_word_and_swap_dup_eq_match_canonical() {
        assert_eq!(core::mem::size_of::<AlignedWord>(), 32);
        assert_eq!(core::mem::align_of::<AlignedWord>(), 32);

        // Build a bytecode exercising PUSH0/1/2/4/20/32, SWAP1..=SWAP16, DUP1..=DUP16,
        // DUP2+SWAP1 fusion, SWAP1+POP fusion, EQ (both true & false, unfused), AND/OR/XOR/NOT,
        // and SHL/SHR/SAR, then return the final 32-byte word.
        let mut bc = Vec::new();
        // Push 17 distinct 256-bit words (mixing 0, u64, 20-byte, and full 32-byte values).
        bc.push(0x5F); // PUSH0
        for i in 1u8..=16 {
            bc.push(0x7F); // PUSH32
            let mut word = [0u8; 32];
            word[0] = i;
            word[15] = i.wrapping_mul(17);
            word[31] = i.wrapping_mul(31);
            bc.extend_from_slice(&word);
        }
        // Exercise every SWAP1..=SWAP16 (0x90..=0x9F) followed by a non-POP opcode so both
        // unfused SWAP1 and all op_swap::<2..=16> run.
        for op in 0x90u8..=0x9F {
            bc.push(op);
            bc.push(0x19); // NOT (also exercises aligned op_not)
        }
        // Exercise DUP1..=DUP16 (0x80..=0x8F), folding each into the top via XOR/OR/AND.
        for (idx, op) in (0x80u8..=0x8F).enumerate() {
            bc.push(op);
            bc.push(match idx % 3 {
                0 => 0x18, // XOR
                1 => 0x17, // OR
                _ => 0x16, // AND
            });
        }
        // Exercise DUP2 + SWAP1 fusion (0x81, 0x90), SWAP1 + POP fusion (0x90, 0x50),
        // and unfused EQ (both equal and unequal -> store_u256).
        bc.extend_from_slice(&[
            0x81, 0x90, // DUP2; SWAP1
            0x90, 0x50, // SWAP1; POP
            0x61, 0x12, 0x34, 0x18, // PUSH2; XOR
            0x63, 0xde, 0xad, 0xbe, 0xef, 0x18, // PUSH4; XOR
            0x73, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
            0x18, // PUSH20; XOR
            0x80, 0x14, // DUP1; EQ -> 1 (unfused)
            0x60, 0x01, 0x14, // PUSH1 1; EQ -> 1
            0x60, 0x02, 0x14, // PUSH1 2; EQ -> 0
            0x18, // XOR with previous slot
            0x60, 0x08, 0x1B, // PUSH1 8; SHL
            0x60, 0x04, 0x1C, // PUSH1 4; SHR
            0x60, 0x02, 0x1D, // PUSH1 2; SAR
            0x60, 0x00, 0x52, // PUSH1 0; MSTORE
            0x60, 0x20, 0x60, 0x00, 0xF3, // PUSH1 32; PUSH1 0; RETURN
        ]);

        let sender = Address::from_low_u64_be(0x1111);
        let target = Address::from_low_u64_be(0x2222);
        let code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&bc),
            H256(ethrex_crypto::keccak::keccak_hash(&bc)),
        );
        let run_with = |traced: bool| {
            let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code.clone())],
            }));
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 500_000,
                to: TxKind::Call(target),
                value: U256::zero(),
                data: Bytes::new(),
                access_list: Vec::new(),
                ..Default::default()
            });
            let mut env = Environment::default();
            env.config.fork = Fork::Osaka;
            env.origin = sender;
            env.gas_limit = 500_000;
            env.block_gas_limit = 10_000_000;
            env.gas_price = U256::one();
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            if traced {
                vm.opcode_tracer.active = true;
                vm.opcode_tracer.cfg.disable_storage = true;
            }
            vm.execute().unwrap()
        };

        let tco = run_with(false);
        let canonical = run_with(true);
        assert!(tco.is_success());
        assert_eq!(tco.output.len(), 32);
        assert_eq!(tco.output, canonical.output);
        assert_eq!(tco.gas_used, canonical.gas_used);
    }

    #[test]
    fn tco_w16_superinstructions_exhaustive_differential_and_edge_cases() {
        use crate::vm::AtomicCancel;
        use std::sync::atomic::AtomicBool;

        let sender = Address::from_low_u64_be(0x1111);
        let target = Address::from_low_u64_be(0x2222);

        let run_case = |bc: &[u8], gas_limit: u64, fork: Fork, traced: bool, callback: bool| {
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(bc),
                H256(ethrex_crypto::keccak::keccak_hash(bc)),
            );
            let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code)],
            }));
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit,
                to: TxKind::Call(target),
                value: U256::zero(),
                data: Bytes::new(),
                ..Default::default()
            });
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                block_number: 22_000_123,
                chain_id: U256::from(1),
                base_fee_per_gas: U256::from(15_000_000_000u64),
                tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                gas_price: U256::from(17_000_000_000u64),
                ..Default::default()
            };
            env.config.fork = fork;
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            if traced {
                vm.opcode_tracer.active = true;
                vm.opcode_tracer.cfg.disable_storage = true;
            }
            let never_cancel = || false;
            if callback {
                vm.cancel_check = Some(&never_cancel);
            }
            vm.execute().unwrap()
        };

        // 1. All 15 new Wave-16 superinstructions: normal path, taken/untaken branches, high-limb
        //    mismatch on ABI selector, full 4-limb carry wraparound on PUSH1+ADD, all bitwidths on
        //    Solidity 0.8+ 6-op mask (`PUSH1 1; PUSH1 1; PUSH1 k; SHL; SUB; AND`), valid & invalid
        //    dynamic jump targets, and arbitrary 20-byte PUSH20+AND masks.
        let mut programs: Vec<(&str, Vec<u8>)> = vec![
            // DUP1 + PUSH4 + EQ + PUSH2 + JUMPI: match (verifies top selector preserved!)
            (
                "dup1_push4_eq_push2_jumpi_match",
                vec![
                    0x63, 0xA9, 0x05, 0x9C, 0xBB, // PUSH4 0xa9059cbb
                    0x80, 0x63, 0xA9, 0x05, 0x9C, 0xBB, 0x14, 0x61, 0x00, 0x11, 0x57, // 5..16
                    0xFE, // 16
                    0x5B, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3, // 17: return top
                ],
            ),
            // DUP1 + PUSH4 + EQ + PUSH2 + JUMPI: mismatch with high limb set `(1 << 64) | sel`
            (
                "dup1_push4_eq_push2_jumpi_high_limb_mismatch",
                vec![
                    0x68, 0x01, 0x00, 0x00, 0x00, 0x00, 0xA9, 0x05, 0x9C, 0xBB, // (1<<64)|sel
                    0x80, 0x63, 0xA9, 0x05, 0x9C, 0xBB, 0x14, 0x61, 0x00, 0x16,
                    0x57, // 10..21
                    0x00, // 21: fallthrough STOP
                    0x5B, 0xFE, // 22: must not jump here
                ],
            ),
            // DUP1 + PUSH4 + EQ + PUSH2 + JUMPI: matching selector but invalid jumpdest!
            (
                "dup1_push4_eq_push2_jumpi_invalid_dest",
                vec![
                    0x63, 0x12, 0x34, 0x56, 0x78, 0x80, 0x63, 0x12, 0x34, 0x56, 0x78, 0x14, 0x61,
                    0x00, 0x10, 0x57, 0x00, // 16: STOP, not JUMPDEST!
                ],
            ),
            // POP + POP + JUMP (valid & invalid dest)
            (
                "pop_pop_jump_valid",
                vec![
                    0x60, 0x09, 0x60, 0xAA, 0x60, 0xBB, 0x50, 0x50, 0x56, 0x5B, 0x60, 0x77, 0x60,
                    0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
                ],
            ),
            (
                "pop_pop_jump_invalid",
                vec![0x60, 0x09, 0x60, 0xAA, 0x60, 0xBB, 0x50, 0x50, 0x56, 0x00],
            ),
            // POP + JUMP (valid & invalid dest)
            (
                "pop_jump_valid",
                vec![0x60, 0x07, 0x60, 0xAA, 0x50, 0x56, 0xFE, 0x5B, 0x00],
            ),
            (
                "pop_jump_invalid",
                vec![0x60, 0x06, 0x60, 0xAA, 0x50, 0x56, 0x00],
            ),
            // SWAP1 + POP + JUMP (valid & invalid dest)
            (
                "swap1_pop_jump_valid",
                vec![
                    0x60, 0x33, // preserved below
                    0x60, 0xAA, // discarded
                    0x60, 0x0A, // dest = 10
                    0x90, 0x50, 0x56, // SWAP1; POP; JUMP
                    0xFE, // 9
                    0x5B, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3, // 10: return 0x33
                ],
            ),
            (
                "swap1_pop_jump_invalid",
                vec![0x60, 0xAA, 0x60, 0x07, 0x90, 0x50, 0x56, 0x00],
            ),
            // SWAP1 + JUMP (valid & invalid dest)
            (
                "swap1_jump_valid",
                vec![
                    0x60, 0x07, 0x60, 0x99, 0x90, 0x56, 0xFE, 0x5B, 0x60, 0x00, 0x52, 0x60, 0x20,
                    0x60, 0x00, 0xF3,
                ],
            ),
            (
                "swap1_jump_invalid",
                vec![0x60, 0x06, 0x60, 0x99, 0x90, 0x56, 0x00],
            ),
            // Combined pure stack/ALU fusions: PUSH1+ADD (4-limb wraparound), PUSH1+DUP2,
            // PUSH1+PUSH1 (including non-stealing before PUSH1+MLOAD), SWAP1+PUSH1,
            // SWAP2+POP+POP, SWAP2+POP, SWAP2+SWAP1, POP+POP, PUSH20+AND.
            ("pure_stack_alu_combo", {
                let mut v = Vec::new();
                // U256::MAX + 5 -> 4 (4-limb carry wraparound via PUSH1+ADD)
                v.push(0x7F);
                v.extend_from_slice(&[0xFF; 32]);
                v.extend_from_slice(&[0x60, 0x05, 0x01]); // PUSH1 5; ADD -> 4
                // (1<<64)-1 + 1 -> 1<<64 (limb0 -> limb1 carry)
                v.push(0x67);
                v.extend_from_slice(&[0xFF; 8]);
                v.extend_from_slice(&[0x60, 0x01, 0x01]); // PUSH1 1; ADD
                // PUSH1+DUP2
                v.extend_from_slice(&[0x60, 0x42, 0x81]);
                // SWAP1+PUSH1
                v.extend_from_slice(&[0x90, 0x60, 0x17]);
                // SWAP2+SWAP1
                v.extend_from_slice(&[0x91, 0x90]);
                // PUSH1+PUSH1 (followed by ADD on next pair -> verify non-stealing too)
                v.extend_from_slice(&[0x60, 0x11, 0x60, 0x22, 0x01]); // 0x11 + 0x22
                v.extend_from_slice(&[0x60, 0x0A, 0x60, 0x0B, 0x18]); // PUSH1+PUSH1; XOR
                // SWAP2+POP+POP
                v.extend_from_slice(&[0x91, 0x50, 0x50]);
                // SWAP2+POP
                v.extend_from_slice(&[0x60, 0x03, 0x60, 0x04, 0x91, 0x50]);
                // POP+POP
                v.extend_from_slice(&[0x60, 0x05, 0x60, 0x06, 0x50, 0x50]);
                // Fold all 6 remaining items ([4, 1<<64, 0x42, 0x17, 0x04, 0x03]) down to 1 word
                // so the 4-limb wraparound (`4`) and limb0->limb1 carry (`1<<64`) are both mixed
                // into the returned word (alternating ADD/XOR prevents cancellation).
                v.extend_from_slice(&[0x01, 0x18, 0x01, 0x18, 0x01]);
                // PUSH20 + AND with non-0xFF mixed 20-byte mask
                v.push(0x7F);
                v.extend_from_slice(&[0xAB; 32]);
                v.push(0x73);
                v.extend_from_slice(&[
                    0x0F, 0xFF, 0xF0, 0xAA, 0x55, 0xFF, 0x00, 0xFF, 0x12, 0x34, 0x56, 0x78, 0x9A,
                    0xBC, 0xDE, 0xF0, 0xFF, 0xFF, 0xFF, 0xFF,
                ]);
                v.push(0x16); // PUSH20 + AND
                v.push(0x18); // XOR with accumulated value (depth 2 -> 1)
                v.extend_from_slice(&[0x60, 0x00, 0x52]); // MSTORE(0, folded)
                // Also store a standalone 4-limb wraparound word (`(U256::MAX - 2) + 5 == 2`) in
                // [0x20..0x40] so carry wraparound is directly returned alongside the folded word.
                v.push(0x7F);
                v.extend_from_slice(&[0xFF; 31]);
                v.push(0xFD);
                v.extend_from_slice(&[0x60, 0x05, 0x01]); // PUSH1 5; ADD -> 2
                v.extend_from_slice(&[0x60, 0x20, 0x52]); // MSTORE(0x20, 2)
                v.extend_from_slice(&[0x60, 0x40, 0x60, 0x00, 0xF3]); // RETURN(0, 64)
                v
            }),
        ];

        // Add Solidity 0.8+ 6-op mask (`PUSH1 1; PUSH1 1; PUSH1 k; SHL; SUB; AND`) for every
        // critical bit-width boundary: k = 0, 1, 8, 32, 64, 128, 160, 255.
        for k in [0u8, 1, 8, 32, 64, 128, 160, 255] {
            let mut v = Vec::new();
            v.push(0x7F);
            v.extend_from_slice(&[0xDE; 32]);
            v.extend_from_slice(&[0x60, 0x01, 0x60, 0x01, 0x60, k, 0x1B, 0x03, 0x16]);
            v.extend_from_slice(&[0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3]);
            programs.push(("solc08_bitmask6", v));
        }

        for (name, bc) in &programs {
            // Multi-fork + tracing + CANCEL_CALLBACK differential parity.
            for fork in [
                Fork::Shanghai,
                Fork::Cancun,
                Fork::Prague,
                Fork::Osaka,
                Fork::Amsterdam,
            ] {
                let tco = run_case(bc, 200_000, fork, false, false);
                let canon = run_case(bc, 200_000, fork, true, false);
                let cb = run_case(bc, 200_000, fork, false, true);
                assert_eq!(tco.result, canon.result, "{name} ({fork:?}) result");
                assert_eq!(tco.output, canon.output, "{name} ({fork:?}) output");
                assert_eq!(tco.gas_used, canon.gas_used, "{name} ({fork:?}) gas");
                assert_eq!(cb.result, canon.result, "{name} ({fork:?}) cb result");
                assert_eq!(cb.output, canon.output, "{name} ({fork:?}) cb output");
                assert_eq!(cb.gas_used, canon.gas_used, "{name} ({fork:?}) cb gas");
            }

            // Explicit low-gas sweep (`intrinsic + 0..=35`) covering OOG before/inside
            // invalid-jump and straight-line fixtures (where invalid jump burns all remaining gas,
            // so `full.gas_used - 28` alone would miss the fusion boundary!), plus tight-gas
            // boundary sweep around exact `full.gas_used`.
            let full = run_case(bc, 200_000, Fork::Osaka, true, false);
            if *name == "pure_stack_alu_combo" {
                assert_eq!(full.output.len(), 64);
                assert_eq!(
                    U256::from_big_endian(&full.output[32..64]),
                    U256::from(2),
                    "4-limb wraparound word must be directly observed in output[32..64]"
                );
            }
            let lo = full.gas_used.saturating_sub(28).max(21_000);
            let hi = full.gas_used.saturating_add(2);
            for g in (21_000..=21_035).chain(lo.max(21_036)..=hi) {
                let tco = run_case(bc, g, Fork::Osaka, false, false);
                let canon = run_case(bc, g, Fork::Osaka, true, false);
                assert_eq!(tco.result, canon.result, "{name} gas={g} result");
                assert_eq!(tco.output, canon.output, "{name} gas={g} output");
                assert_eq!(tco.gas_used, canon.gas_used, "{name} gas={g} gas");
            }
        }

        // 2. Stack boundary sweep (underflow at 0/1/2 + overflow at 1021/1022/1023/1024).
        let suffixes: &[(&str, Vec<u8>)] = &[
            ("push1_add", vec![0x60, 0x01, 0x01, 0x00]),
            ("push1_dup2", vec![0x60, 0x01, 0x81, 0x00]),
            ("push1_push1", vec![0x60, 0x01, 0x60, 0x02, 0x00]),
            (
                "solc08_bitmask6",
                vec![0x60, 0x01, 0x60, 0x01, 0x60, 0xA0, 0x1B, 0x03, 0x16, 0x00],
            ),
            ("swap1_push1", vec![0x90, 0x60, 0x01, 0x00]),
            ("swap1_jump", vec![0x90, 0x56, 0x00]),
            ("swap1_pop_jump", vec![0x90, 0x50, 0x56, 0x00]),
            ("swap2_pop", vec![0x91, 0x50, 0x00]),
            ("swap2_pop_pop", vec![0x91, 0x50, 0x50, 0x00]),
            ("swap2_swap1", vec![0x91, 0x90, 0x00]),
            ("pop_pop", vec![0x50, 0x50, 0x00]),
            ("pop_jump", vec![0x50, 0x56, 0x00]),
            ("pop_pop_jump", vec![0x50, 0x50, 0x56, 0x00]),
            ("push20_and", {
                let mut v = vec![0x73];
                v.extend_from_slice(&[0xFF; 20]);
                v.extend_from_slice(&[0x16, 0x00]);
                v
            }),
            (
                "dup1_push4_eq_push2_jumpi",
                vec![
                    0x80, 0x63, 0x00, 0x00, 0x00, 0x00, 0x14, 0x61, 0x00, 0x00, 0x57, 0x00,
                ],
            ),
        ];
        for depth in [0usize, 1, 2, 3, 1021, 1022, 1023, 1024] {
            for (name, suffix) in suffixes {
                let mut bc = vec![0x5F; depth];
                let target_pc = bc.len() + suffix.len();
                bc.extend_from_slice(suffix);
                bc.push(0x5B);
                bc.push(0x00);
                if *name == "dup1_push4_eq_push2_jumpi" {
                    let len = bc.len();
                    bc[len - 6] = ((target_pc >> 8) & 0xFF) as u8;
                    bc[len - 5] = (target_pc & 0xFF) as u8;
                }
                let tco = run_case(&bc, 500_000, Fork::Osaka, false, false);
                let canon = run_case(&bc, 500_000, Fork::Osaka, true, false);
                assert_eq!(tco.result, canon.result, "{name} depth={depth} result");
                assert_eq!(tco.gas_used, canon.gas_used, "{name} depth={depth} gas");
            }
        }

        // 3. CANCEL_ATOMIC and CANCEL_CALLBACK cancel & clean resume on all 5 fused jump arms:
        //    SWAP1+JUMP, SWAP1+POP+JUMP, POP+POP+JUMP, POP+JUMP, and DUP1+PUSH4+EQ+PUSH2+JUMPI
        //    (verifying pre-fusion PC, saved gas, stack depth, callback poll firing, and exact
        //    resumed output + gas parity vs canonical unfused execution).
        struct CancelCase {
            name: &'static str,
            bc: Vec<u8>,
            // CANCEL_ATOMIC checkpoint (stops at fusion entry before any fused ops mutate state).
            expected_pc: usize,
            expected_prefix_gas: i64,
            expected_stack_depth: usize,
            // CANCEL_CALLBACK checkpoint (disables jump fusions so poll fires at JUMP/JUMPI).
            expected_cb_pc: usize,
            expected_cb_prefix_gas: i64,
            expected_cb_stack_depth: usize,
            expected_val: u64,
        }
        let cancel_cases = [
            CancelCase {
                name: "swap1_jump",
                bc: vec![
                    0x60, 0x08, // 0..2: dest = 8 (3 gas)
                    0x60, 0x42, // 2..4: val = 0x42 (3 gas)
                    0x90, 0x56, // 4..6: SWAP1 (3 gas); JUMP
                    0x00, 0x00, // 6..8
                    0x5B, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
                ],
                expected_pc: 4,
                expected_prefix_gas: 6,
                expected_stack_depth: 2,
                expected_cb_pc: 5,
                expected_cb_prefix_gas: 9,
                expected_cb_stack_depth: 2,
                expected_val: 0x42,
            },
            CancelCase {
                name: "swap1_pop_jump",
                bc: vec![
                    0x60, 0x55, // 0..2: preserved val = 0x55 (3 gas)
                    0x60, 0xAA, // 2..4: discarded (3 gas)
                    0x60, 0x0A, // 4..6: dest = 10 (3 gas)
                    0x90, 0x50, 0x56, // 6..9: SWAP1 (3) + POP (2); JUMP
                    0x00, // 9
                    0x5B, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
                ],
                expected_pc: 6,
                expected_prefix_gas: 9,
                expected_stack_depth: 3,
                expected_cb_pc: 8,
                expected_cb_prefix_gas: 14,
                expected_cb_stack_depth: 2,
                expected_val: 0x55,
            },
            CancelCase {
                name: "pop_pop_jump",
                bc: vec![
                    0x60, 0x66, // 0..2: preserved val (3 gas)
                    0x60, 0x0C, // 2..4: dest = 12 (3 gas)
                    0x60, 0xAA, // 4..6: dead1 (3 gas)
                    0x60, 0xBB, // 6..8: dead2 (3 gas)
                    0x50, 0x50, 0x56, // 8..11: POP (2) + POP (2); JUMP
                    0x00, // 11
                    0x5B, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
                ],
                expected_pc: 8,
                expected_prefix_gas: 12,
                expected_stack_depth: 4,
                expected_cb_pc: 10,
                expected_cb_prefix_gas: 16,
                expected_cb_stack_depth: 2,
                expected_val: 0x66,
            },
            CancelCase {
                name: "pop_jump",
                bc: vec![
                    0x60, 0x88, // 0..2: preserved val = 0x88 (3 gas)
                    0x60, 0x0A, // 2..4: dest = 10 (3 gas)
                    0x60, 0xAA, // 4..6: dead (3 gas)
                    0x50, 0x56, // 6..8: POP (2); JUMP
                    0x00, 0x00, // 8..10
                    0x5B, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
                ],
                expected_pc: 6,
                expected_prefix_gas: 9,
                expected_stack_depth: 3,
                expected_cb_pc: 7,
                expected_cb_prefix_gas: 11,
                expected_cb_stack_depth: 2,
                expected_val: 0x88,
            },
            CancelCase {
                name: "dup1_push4_eq_push2_jumpi",
                bc: vec![
                    0x63, 0x00, 0x00, 0x00, 0x77, // 0..5: sel = 0x77 (3 gas)
                    0x80, 0x63, 0x00, 0x00, 0x00, 0x77, 0x14, 0x61, 0x00, 0x11, 0x57, // 5..16
                    0x00, // 16
                    0x5B, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3, // 17
                ],
                expected_pc: 5,
                expected_prefix_gas: 3,
                expected_stack_depth: 1,
                expected_cb_pc: 15,
                expected_cb_prefix_gas: 15,
                expected_cb_stack_depth: 3,
                expected_val: 0x77,
            },
        ];
        for CancelCase {
            name,
            bc,
            expected_pc,
            expected_prefix_gas,
            expected_stack_depth,
            expected_cb_pc,
            expected_cb_prefix_gas,
            expected_cb_stack_depth,
            expected_val,
        } in &cancel_cases
        {
            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(bc),
                H256(ethrex_crypto::keccak::keccak_hash(bc)),
            );
            let make_tx = || {
                Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id: 1,
                    nonce: 0,
                    max_priority_fee_per_gas: 0,
                    max_fee_per_gas: 1,
                    gas_limit: 100_000,
                    to: TxKind::Call(target),
                    value: U256::zero(),
                    data: Bytes::new(),
                    ..Default::default()
                })
            };
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 100_000,
                    block_gas_limit: 30_000_000,
                    block_number: 22_000_123,
                    chain_id: U256::from(1),
                    base_fee_per_gas: U256::from(15_000_000_000u64),
                    tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                    gas_price: U256::from(17_000_000_000u64),
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                env
            };

            // Canonical reference `ContextResult` (exact result, output, and gas_used).
            let canonical = {
                let mut db_ref = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code.clone())],
                }));
                let tx_ref = make_tx();
                let mut vm_ref = VM::new(
                    make_env(),
                    &mut db_ref,
                    &tx_ref,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm_ref.opcode_tracer.active = true;
                vm_ref.opcode_tracer.cfg.disable_storage = true;
                vm_ref.prepare_execution().unwrap();
                vm_ref.run_execution().unwrap()
            };

            // 3a. CANCEL_ATOMIC: cancel at fusion entry, check PC + saved gas + stack depth,
            //     then clear flag and verify exact resumed result/output/gas_used vs canonical.
            {
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code.clone())],
                }));
                let tx = make_tx();
                let flag = AtomicBool::new(true);
                let mut vm = VM::new(
                    make_env(),
                    &mut db,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm.cancel_atomic = Some(AtomicCancel::from_flag(&flag));
                vm.prepare_execution().unwrap();
                let initial_gas = vm.current_call_frame.gas_remaining;
                let err = vm.run_dispatch_tco().unwrap_err();
                assert!(
                    format!("{err:?}").contains("execution cancelled"),
                    "{name} (atomic): expected cancelled"
                );
                assert_eq!(
                    vm.current_call_frame.pc, *expected_pc,
                    "{name} (atomic): must stop at pre-fusion PC"
                );
                assert_eq!(
                    vm.current_call_frame.gas_remaining,
                    initial_gas - *expected_prefix_gas,
                    "{name} (atomic): saved gas must reflect only preceding ops"
                );
                assert_eq!(
                    vm.current_call_frame.stack.len(),
                    *expected_stack_depth,
                    "{name} (atomic): saved stack depth must be unmutated"
                );
                flag.store(false, Ordering::Relaxed);
                let resumed = vm.run_dispatch_tco().unwrap();
                assert!(resumed.is_success(), "{name} (atomic): resume must succeed");
                assert_eq!(
                    U256::from_big_endian(&resumed.output),
                    U256::from(*expected_val),
                    "{name} (atomic): resumed output mismatch"
                );
                assert_eq!(
                    resumed, canonical,
                    "{name} (atomic): resumed ContextResult (incl. gas_used) must match canonical"
                );
            }

            // 3b. CANCEL_CALLBACK returning `true`: verify callback poll actually fires on the
            //     fused jump arm, preserves pre-fusion PC/gas/stack, and resumes cleanly.
            {
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code)],
                }));
                let tx = make_tx();
                let polls = std::sync::atomic::AtomicUsize::new(0);
                let cancel_cb = || {
                    polls.fetch_add(1, Ordering::Relaxed);
                    true
                };
                let mut vm = VM::new(
                    make_env(),
                    &mut db,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm.cancel_check = Some(&cancel_cb);
                vm.prepare_execution().unwrap();
                let initial_gas = vm.current_call_frame.gas_remaining;
                let err = vm.run_dispatch_tco().unwrap_err();
                assert!(
                    format!("{err:?}").contains("execution cancelled"),
                    "{name} (callback): expected cancelled"
                );
                assert_eq!(
                    polls.load(Ordering::Relaxed),
                    1,
                    "{name} (callback): cancel callback must fire once at the jump boundary"
                );
                assert_eq!(
                    vm.current_call_frame.pc, *expected_cb_pc,
                    "{name} (callback): must stop at exact JUMP/JUMPI PC"
                );
                assert_eq!(
                    vm.current_call_frame.gas_remaining,
                    initial_gas - *expected_cb_prefix_gas,
                    "{name} (callback): saved gas must reflect ops before JUMP/JUMPI"
                );
                assert_eq!(
                    vm.current_call_frame.stack.len(),
                    *expected_cb_stack_depth,
                    "{name} (callback): saved stack depth at JUMP/JUMPI mismatch"
                );
                vm.cancel_check = None;
                let resumed = vm.run_dispatch_tco().unwrap();
                assert!(
                    resumed.is_success(),
                    "{name} (callback): resume must succeed"
                );
                assert_eq!(
                    U256::from_big_endian(&resumed.output),
                    U256::from(*expected_val),
                    "{name} (callback): resumed output mismatch"
                );
                assert_eq!(
                    resumed, canonical,
                    "{name} (callback): resumed ContextResult (incl. gas_used) must match canonical"
                );
            }
        }
    }

    #[test]
    fn sp_in_range_matches_bounds_at_all_depths_and_extremes() {
        for (min_depth, max_grow) in (0usize..=15).map(|d| (d + 1, 1usize)).chain([
            (1, 2),
            (1, 3),
            (2, 1),
            (0, 0),
            (1, 0),
            (0, 1),
        ]) {
            let lo = -(((STACK_LIMIT - max_grow) as isize) * WORD_BYTES);
            let hi = -((min_depth as isize) * WORD_BYTES);
            // Every valid stack depth `0..=1024`.
            for depth in 0usize..=STACK_LIMIT {
                let sp_bytes = -((depth as isize) * WORD_BYTES);
                let expected = depth >= min_depth && depth <= STACK_LIMIT - max_grow;
                assert_eq!(
                    sp_in_range(sp_bytes, min_depth, max_grow),
                    expected,
                    "min_depth={min_depth} max_grow={max_grow} depth={depth}"
                );
            }
            // Extreme / unaligned / boundary `isize` values.
            for sp_bytes in [
                isize::MIN,
                isize::MIN + 1,
                -STACK_BYTES - WORD_BYTES,
                -STACK_BYTES - 1,
                lo - 1,
                lo,
                lo + 1,
                hi - 1,
                hi,
                hi + 1,
                1,
                WORD_BYTES,
                isize::MAX - STACK_BYTES,
                isize::MAX - STACK_BYTES + 1,
                isize::MAX - 1,
                isize::MAX,
            ] {
                let expected = sp_bytes >= lo && sp_bytes <= hi;
                assert_eq!(
                    sp_in_range(sp_bytes, min_depth, max_grow),
                    expected,
                    "min_depth={min_depth} max_grow={max_grow} sp_bytes={sp_bytes}"
                );
            }
        }

        // Execute real `DUP1..DUP16` at exact underflow/valid/overflow stack depths.
        let target = Address::from_low_u64_be(0x7101);
        for depth_op in 0usize..=15 {
            let dup_opcode = 0x80u8 + (depth_op as u8);
            let mut test_depths = vec![0usize, 1, depth_op, depth_op + 1, 1023, 1024];
            if depth_op > 0 {
                test_depths.push(depth_op - 1);
            }
            test_depths.sort_unstable();
            test_depths.dedup();
            for stack_depth in test_depths {
                let mut bc = Vec::with_capacity(stack_depth * 2 + 10);
                for i in 0..stack_depth {
                    if i < 16 {
                        bc.extend_from_slice(&[0x60, (i + 1) as u8]);
                    } else {
                        bc.push(0x5F);
                    }
                }
                bc.push(dup_opcode);
                // Store top of stack and return if stack didn't fault.
                bc.extend_from_slice(&[0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3]);
                run_both_dispatchers(&[(target, bc)], target, Fork::Osaka, 200_000, &[]);
            }
        }
    }

    #[test]
    fn tco_push1_to_push32_exact_and_truncated_eof_match_canonical() {
        let target = Address::from_low_u64_be(0x7102);
        for n in 1usize..=32 {
            let op = 0x5Fu8 + (n as u8);
            // 1. Full immediate with distinct bytes -> return exact 32-byte value.
            let mut full_bc = Vec::with_capacity(1 + n + 8);
            full_bc.push(op);
            for i in 0..n {
                full_bc.push(0xA0u8.wrapping_add((i as u8).wrapping_mul(7).wrapping_add(1)));
            }
            full_bc.extend_from_slice(&[0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3]);
            let (report, _) =
                run_both_dispatchers(&[(target, full_bc)], target, Fork::Osaka, 100_000, &[]);
            assert!(report.is_success(), "PUSH{n} full must succeed");
            assert_eq!(report.output.len(), 32);

            // 2. Truncated PUSHn at exact EOF (0, 1, n/2, n-1 bytes present).
            let mut trunc_lens = vec![0usize, n - 1];
            if n > 1 {
                trunc_lens.push(1);
            }
            if n > 2 {
                trunc_lens.push(n / 2);
            }
            trunc_lens.sort_unstable();
            trunc_lens.dedup();
            for present in trunc_lens {
                let mut trunc_bc = Vec::with_capacity(1 + present);
                trunc_bc.push(op);
                for i in 0..present {
                    trunc_bc.push(0x11u8.wrapping_add((i as u8).wrapping_mul(13)));
                }
                // Verify both execution report AND exact top-of-stack U256 vs canonical.
                let sender = Address::from_low_u64_be(0x1001);
                let code = Code::from_bytecode_unchecked(
                    Bytes::copy_from_slice(&trunc_bc),
                    H256(ethrex_crypto::keccak::keccak_hash(&trunc_bc)),
                );
                let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id: 1,
                    nonce: 0,
                    max_priority_fee_per_gas: 0,
                    max_fee_per_gas: 1,
                    gas_limit: 100_000,
                    to: TxKind::Call(target),
                    ..Default::default()
                });
                let make_env = || {
                    let mut env = Environment {
                        origin: sender,
                        gas_limit: 100_000,
                        block_gas_limit: 30_000_000,
                        ..Default::default()
                    };
                    env.config.fork = Fork::Osaka;
                    env
                };
                let mut db_tco = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code.clone())],
                }));
                let mut vm_tco = VM::new(
                    make_env(),
                    &mut db_tco,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm_tco.prepare_execution().unwrap();
                let res_tco = vm_tco.run_dispatch_tco().unwrap();

                let mut db_ref = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code)],
                }));
                let mut vm_ref = VM::new(
                    make_env(),
                    &mut db_ref,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm_ref.opcode_tracer.active = true;
                vm_ref.opcode_tracer.cfg.disable_storage = true;
                vm_ref.prepare_execution().unwrap();
                let res_ref = vm_ref.run_execution().unwrap();

                assert_eq!(res_tco, res_ref, "truncated PUSH{n} present={present} res");
                assert_eq!(
                    vm_tco.current_call_frame.stack, vm_ref.current_call_frame.stack,
                    "truncated PUSH{n} present={present} stack"
                );
            }
        }
    }

    #[test]
    fn tco_phase2_superinstructions_exhaustive_edges_and_cancel() {
        use crate::vm::AtomicCancel;
        use std::sync::atomic::AtomicBool;

        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x7103);
        let callee_addr = Address::from_low_u64_be(0x7104);
        let jumpless_addr = Address::from_low_u64_be(0x7105);

        // 1. Non-commutative `PUSH1 + {SUB, LT, GT, EQ, AND, SHL, SHR}` across full 256-bit edges.
        let top_vals = [
            U256::zero(),
            U256::one(),
            U256::from(5u64),
            U256::from(255u64),
            U256::from(256u64),
            U256([u64::MAX, 0, 0, 0]),
            U256([0, 1, 0, 0]),
            U256([5, 0, 0, 1u64 << 63]),
            U256::MAX,
        ];
        let imms = [0u8, 1, 5, 63, 64, 128, 224, 255];
        for op in [0x03u8, 0x10, 0x11, 0x14, 0x16, 0x1B, 0x1C] {
            for &val in &top_vals {
                let val_be = val.to_big_endian();
                for &imm in &imms {
                    let mut bc = Vec::with_capacity(50);
                    bc.push(0x7F);
                    bc.extend_from_slice(&val_be);
                    bc.extend_from_slice(&[
                        0x5A, 0x50, // GAS; POP before
                        0x60, imm, op, // PUSH1 imm; OP
                        0x5A, 0x01, // GAS; ADD after (verifies exact gas)
                        0x5F, 0x52, // PUSH0; MSTORE
                        0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
                    ]);
                    run_both_dispatchers(&[(target, bc)], target, Fork::Osaka, 100_000, &[]);
                }
            }
            // Stack depth 0 (underflow) and 1024 (PUSH1 overflow) + tight gas sweep.
            let underflow_bc = vec![0x60, 0x07, op, 0x00];
            for gas in 21_000..=21_015 {
                run_both_dispatchers(
                    &[(target, underflow_bc.clone())],
                    target,
                    Fork::Osaka,
                    gas,
                    &[],
                );
            }
            let mut full_bc = vec![0x5F; STACK_LIMIT];
            full_bc.extend_from_slice(&[0x60, 0x07, op, 0x00]);
            run_both_dispatchers(&[(target, full_bc)], target, Fork::Osaka, 100_000, &[]);
        }

        // 2. All `PUSH0` superinstructions (PUSH0+PUSH0, PUSH0+PUSH0+REVERT, PUSH0+DUP1,
        //    PUSH0+MLOAD, PUSH0+MSTORE, PUSH0+CALLDATALOAD (+PUSH1 0xE0+SHR), PUSH0+REVERT)
        //    plus tight gas walks & stack boundary depths.
        let push0_cases: &[Vec<u8>] = &[
            // PUSH0; PUSH0; PUSH0; PUSH0; POP; POP; POP; PUSH0; MSTORE; RETURN(0,32)
            vec![
                0x5F, 0x5F, 0x5F, 0x5F, 0x50, 0x50, 0x50, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
            ],
            // PUSH0; PUSH0; REVERT
            vec![0x5F, 0x5F, 0xFD],
            // PUSH0; DUP1; REVERT
            vec![0x5F, 0x80, 0xFD],
            // PUSH0; DUP1; POP; PUSH0; MSTORE; PUSH0; MLOAD; PUSH0; MSTORE; RETURN(0,32)
            vec![
                0x5F, 0x80, 0x50, 0x5F, 0x52, 0x5F, 0x51, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
            ],
            // Cold PUSH0+MLOAD then warm PUSH0+MSTORE then warm PUSH0+MLOAD
            vec![
                0x5F, 0x51, 0x60, 0x42, 0x01, 0x5F, 0x52, 0x5F, 0x51, 0x5F, 0x52, 0x60, 0x20, 0x5F,
                0xF3,
            ],
            // PUSH0; REVERT with non-zero size (falls back to op_exit_mem)
            vec![0x60, 0x20, 0x5F, 0xFD],
            // PUSH0; REVERT with zero size
            vec![0x60, 0x00, 0x5F, 0xFD],
            // PUSH0; CALLDATALOAD; PUSH1 0xE0; SHR; PUSH0; MSTORE; RETURN(0,32)
            vec![
                0x5F, 0x35, 0x60, 0xE0, 0x1C, 0x5A, 0x01, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
            ],
            // PUSH0; CALLDATALOAD; PUSH0; MSTORE; RETURN(0,32)
            vec![0x5F, 0x35, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3],
        ];
        let calldata_samples: &[&[u8]] = &[
            &[],
            &[0xAA],
            &[0xAA, 0xBB],
            &[0xAA, 0xBB, 0xCC],
            &[0xDE, 0xAD, 0xBE, 0xEF],
            &[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02],
            &[0x11; 31],
            &[0x22; 32],
            &[0x33; 64],
        ];
        let calldata_floor_gas = |cd: &[u8]| -> u64 {
            let mut cost = 21_000u64;
            for &b in cd {
                cost += if b == 0 { 10 } else { 40 };
            }
            cost
        };
        for bc in push0_cases {
            for &cd in &[
                calldata_samples[0],
                calldata_samples[3],
                calldata_samples[4],
                calldata_samples[7],
            ] {
                let base_gas = calldata_floor_gas(cd);
                for extra in 0u64..=35 {
                    run_both_dispatchers(
                        &[(target, bc.clone())],
                        target,
                        Fork::Osaka,
                        base_gas + extra,
                        cd,
                    );
                }
            }
        }
        // Stack depth 1022 / 1023 / 1024 on PUSH0 fusions (verifying exact overflow boundaries).
        for depth in [1022usize, 1023, 1024] {
            for suffix in [
                vec![0x5F, 0x5F, 0xFD],
                vec![0x5F, 0x5F, 0x00],
                vec![0x5F, 0x80, 0x00],
                vec![0x5F, 0x35, 0x60, 0xE0, 0x1C, 0x00],
                vec![0x5F, 0x52, 0x00],
                vec![0x5F, 0x51, 0x00],
                vec![0x5F, 0xFD],
            ] {
                let mut bc = vec![0x5F; depth];
                bc.extend_from_slice(&suffix);
                run_both_dispatchers(
                    &[(target, bc)],
                    target,
                    Fork::Osaka,
                    100_000,
                    &[0xDE, 0xAD, 0xBE, 0xEF],
                );
            }
        }

        // 3. `CALLDATALOAD + PUSH1 0xE0 + SHR` across all calldata lengths, offsets (incl. MAX),
        //    stack depths 1023/1024, AND `CallData::CallerMemory` via nested STATICCALL.
        for &cd in calldata_samples {
            for offset in [0u8, 1, 2, 3, 4, 31, 32, 64] {
                let bc = vec![
                    0x60, offset, 0x35, 0x60, 0xE0, 0x1C, 0x5A, 0x01, 0x5F, 0x52, 0x60, 0x20, 0x5F,
                    0xF3,
                ];
                run_both_dispatchers(&[(target, bc)], target, Fork::Osaka, 100_000, cd);
            }
            // Offset = U256::MAX
            let mut max_off_bc = vec![0x7F];
            max_off_bc.extend_from_slice(&[0xFF; 32]);
            max_off_bc
                .extend_from_slice(&[0x35, 0x60, 0xE0, 0x1C, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3]);
            run_both_dispatchers(&[(target, max_off_bc)], target, Fork::Osaka, 100_000, cd);
        }
        // CALLDATALOAD + PUSH1 0xE0 + SHR at stack depth 1023 (succeeds) and 1024 (PUSH1 overflows).
        for depth in [1023usize, 1024] {
            let mut bc = vec![0x5F; depth];
            bc.extend_from_slice(&[0x35, 0x60, 0xE0, 0x1C, 0x00]);
            run_both_dispatchers(
                &[(target, bc)],
                target,
                Fork::Osaka,
                100_000,
                &[0xCA, 0xFE, 0xBA, 0xBE],
            );
        }
        // Nested STATICCALL testing `CallData::CallerMemory` AND cached `jumpdests_ptr` refresh
        // across different-length callee + jumpless callee -> caller return + caller jump!
        let callee_code = vec![
            0x5F, 0x35, 0x60, 0xE0,
            0x1C, // PUSH0; CALLDATALOAD; PUSH1 0xE0; SHR (CallerMemory!)
            0x60, 0x00, 0x35, 0x60, 0xE0, 0x1C, // PUSH1 0; CALLDATALOAD; PUSH1 0xE0; SHR
            0x14, // 11: EQ -> 1
            0x60, 0x12, 0x57, // 12..15: PUSH1 18; JUMPI (callee jumpdest bitmap)
            0x5F, 0x5F, 0xFD, // 15..18: revert
            0x5B, // 18: JUMPDEST
            0x60, 0x00, 0x35, 0x60, 0xE0, 0x1C, // load selector again
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ];
        // Jumpless callee: 0-length jumpdest bitmap (`empty_jumpdests()`).
        let jumpless_code = vec![0x60, 0x99, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3];
        let mut caller_code = vec![
            0x63, 0xA9, 0x05, 0x9C, 0xBB, // selector 0xa9059cbb
            0x60, 0xE0, 0x1B, // SHL 224 (top 4 bytes of mem[0..32])
            0x5F, 0x52, // MSTORE(0, ...)
            // STATICCALL jumpless_addr (0-length bitmap)
            0x60, 0x20, 0x60, 0x40, 0x5F, 0x5F, 0x73,
        ];
        caller_code.extend_from_slice(jumpless_addr.as_bytes());
        caller_code.extend_from_slice(&[
            0x5A, 0xFA, 0x50, // GAS; STATICCALL; POP
            // STATICCALL callee_addr (with 4-byte CallerMemory calldata!)
            0x60, 0x20, 0x60, 0x20, 0x60, 0x04, 0x5F, 0x73,
        ]);
        caller_code.extend_from_slice(callee_addr.as_bytes());
        caller_code.extend_from_slice(&[0x5A, 0xFA]); // GAS; STATICCALL -> pushes 1
        // After returning from both callees, execute a caller JUMPI to prove caller's
        // `jumpdests_ptr` / `jumpdests_len` was refreshed!
        let caller_dest = caller_code.len() + 7;
        caller_code.extend_from_slice(&[
            0x80,
            0x15, // DUP1; ISZERO (false -> untaken)
            0x60,
            0xFF,
            0x57, // invalid dest (untaken)
            0x60,
            caller_dest as u8,
            0x57, // taken jump to caller_dest
            0x5F,
            0x5F,
            0xFD,
        ]);
        // Fixup `caller_dest` to exact PC of JUMPDEST below.
        let jd_pc = caller_code.len();
        let dest_slot = jd_pc - 5;
        caller_code[dest_slot] = jd_pc as u8;
        caller_code.extend_from_slice(&[
            0x5B, // JUMPDEST
            0x60, 0x20, 0x60, 0x20, 0xF3, // RETURN(0x20, 32)
        ]);
        let (nested_rep, _) = run_both_dispatchers(
            &[
                (target, caller_code),
                (callee_addr, callee_code),
                (jumpless_addr, jumpless_code),
            ],
            target,
            Fork::Osaka,
            500_000,
            &[],
        );
        assert!(nested_rep.is_success());
        assert_eq!(
            U256::from_big_endian(&nested_rep.output),
            U256::from(0xA905_9CBBu64)
        );

        // 4. `DUP1+ISZERO+PUSH1/2+JUMPI`, `LT/GT/EQ+ISZERO+PUSH1/2+JUMPI`, `LT/GT+PUSH1/2+JUMPI`:
        //    taken, untaken, invalid jumpdest, stack boundaries (0, 1, 2, 1022, 1023, 1024),
        //    tight gas sweep, AND `CANCEL_ATOMIC` + `CANCEL_CALLBACK` cancel & clean resume!
        struct Phase2CancelCase {
            name: &'static str,
            bc: Vec<u8>,
            expected_pc: usize,
            expected_prefix_gas: i64,
            expected_stack_depth: usize,
            expected_cb_pc: usize,
            expected_cb_prefix_gas: i64,
            expected_cb_stack_depth: usize,
            expected_val: u64,
        }
        let phase2_cancel_cases = [
            Phase2CancelCase {
                name: "dup1_iszero_push1_jumpi",
                bc: vec![
                    0x60,
                    0x00, // 0..2: PUSH1 0 (3 gas) -> stack [0] (does not fuse with DUP1)
                    0x80, 0x15, 0x60, 0x08,
                    0x57, // 2..7: DUP1(3)+ISZERO(3)+PUSH1(3)+JUMPI(10)
                    0x00, // 7: STOP
                    0x5B, 0x60, 0x77, 0x01, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // 8
                ],
                expected_pc: 2,
                expected_prefix_gas: 3,
                expected_stack_depth: 1,
                expected_cb_pc: 6,
                expected_cb_prefix_gas: 12,
                expected_cb_stack_depth: 3,
                expected_val: 0x77,
            },
            Phase2CancelCase {
                name: "dup1_iszero_push2_jumpi",
                bc: vec![
                    0x60, 0x00, // 0..2: PUSH1 0 (3 gas)
                    0x80, 0x15, 0x61, 0x00, 0x09, 0x57, // 2..8: DUP1+ISZERO+PUSH2 9+JUMPI
                    0x00, // 8
                    0x5B, 0x60, 0x78, 0x01, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // 9
                ],
                expected_pc: 2,
                expected_prefix_gas: 3,
                expected_stack_depth: 1,
                expected_cb_pc: 7,
                expected_cb_prefix_gas: 12,
                expected_cb_stack_depth: 3,
                expected_val: 0x78,
            },
            Phase2CancelCase {
                name: "lt_iszero_push2_jumpi",
                bc: vec![
                    0x60, 0x04, // 0..2: PUSH1 4 (3)
                    0x60,
                    0x09, // 2..4: PUSH1 9 (3) -> top=9, second=4 -> 9<4 is false -> ISZERO=1
                    0x10, 0x15, 0x61, 0x00, 0x0B,
                    0x57, // 4..10: LT(3)+ISZERO(3)+PUSH2 11(3)+JUMPI
                    0x00, // 10
                    0x5B, 0x60, 0x81, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // 11
                ],
                expected_pc: 4,
                expected_prefix_gas: 6,
                expected_stack_depth: 2,
                expected_cb_pc: 9,
                expected_cb_prefix_gas: 15,
                expected_cb_stack_depth: 2,
                expected_val: 0x81,
            },
            Phase2CancelCase {
                name: "gt_iszero_push1_jumpi",
                bc: vec![
                    0x60, 0x09, // 0..2: PUSH1 9 (3)
                    0x60,
                    0x04, // 2..4: PUSH1 4 (3) -> top=4, second=9 -> 4>9 is false -> ISZERO=1
                    0x11, 0x15, 0x60, 0x0A, 0x57, // 4..9: GT(3)+ISZERO(3)+PUSH1 10(3)+JUMPI
                    0x00, // 9
                    0x5B, 0x60, 0x82, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // 10
                ],
                expected_pc: 4,
                expected_prefix_gas: 6,
                expected_stack_depth: 2,
                expected_cb_pc: 8,
                expected_cb_prefix_gas: 15,
                expected_cb_stack_depth: 2,
                expected_val: 0x82,
            },
            Phase2CancelCase {
                name: "eq_iszero_push2_jumpi",
                bc: vec![
                    0x60, 0x03, // 0..2: PUSH1 3 (3)
                    0x60, 0x05, // 2..4: PUSH1 5 (3) -> 5==3 is false -> ISZERO=1
                    0x14, 0x15, 0x61, 0x00, 0x0B,
                    0x57, // 4..10: EQ(3)+ISZERO(3)+PUSH2 11(3)+JUMPI
                    0x00, // 10
                    0x5B, 0x60, 0x83, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // 11
                ],
                expected_pc: 4,
                expected_prefix_gas: 6,
                expected_stack_depth: 2,
                expected_cb_pc: 9,
                expected_cb_prefix_gas: 15,
                expected_cb_stack_depth: 2,
                expected_val: 0x83,
            },
            Phase2CancelCase {
                name: "lt_push1_jumpi",
                bc: vec![
                    0x60, 0x09, // 0..2
                    0x60, 0x04, // 2..4 -> 4<9 is true
                    0x10, 0x60, 0x09, 0x57, // 4..8: LT+PUSH1 9+JUMPI
                    0x00, // 8
                    0x5B, 0x60, 0x84, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // 9
                ],
                expected_pc: 4,
                expected_prefix_gas: 6,
                expected_stack_depth: 2,
                expected_cb_pc: 7,
                expected_cb_prefix_gas: 12,
                expected_cb_stack_depth: 2,
                expected_val: 0x84,
            },
            Phase2CancelCase {
                name: "gt_push2_jumpi",
                bc: vec![
                    0x60, 0x04, // 0..2
                    0x60, 0x09, // 2..4 -> 9>4 is true
                    0x11, 0x61, 0x00, 0x0A, 0x57, // 4..9: GT+PUSH2 10+JUMPI
                    0x00, // 9
                    0x5B, 0x60, 0x85, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // 10
                ],
                expected_pc: 4,
                expected_prefix_gas: 6,
                expected_stack_depth: 2,
                expected_cb_pc: 8,
                expected_cb_prefix_gas: 12,
                expected_cb_stack_depth: 2,
                expected_val: 0x85,
            },
        ];

        for c in &phase2_cancel_cases {
            // Tight gas sweep across every single gas unit from 0..=40 exec gas.
            for extra in 0u64..=40 {
                run_both_dispatchers(
                    &[(target, c.bc.clone())],
                    target,
                    Fork::Osaka,
                    21_000 + extra,
                    &[],
                );
            }

            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&c.bc),
                H256(ethrex_crypto::keccak::keccak_hash(&c.bc)),
            );
            let make_tx = || {
                Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id: 1,
                    nonce: 0,
                    max_priority_fee_per_gas: 0,
                    max_fee_per_gas: 1,
                    gas_limit: 100_000,
                    to: TxKind::Call(target),
                    ..Default::default()
                })
            };
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit: 100_000,
                    block_gas_limit: 30_000_000,
                    ..Default::default()
                };
                env.config.fork = Fork::Osaka;
                env
            };

            let canonical = {
                let mut db_ref = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code.clone())],
                }));
                let tx = make_tx();
                let mut vm_ref = VM::new(
                    make_env(),
                    &mut db_ref,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm_ref.opcode_tracer.active = true;
                vm_ref.opcode_tracer.cfg.disable_storage = true;
                vm_ref.prepare_execution().unwrap();
                vm_ref.run_execution().unwrap()
            };

            // CANCEL_ATOMIC cancel & clean resume.
            {
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code.clone())],
                }));
                let tx = make_tx();
                let flag = AtomicBool::new(true);
                let mut vm = VM::new(
                    make_env(),
                    &mut db,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm.cancel_atomic = Some(AtomicCancel::from_flag(&flag));
                vm.prepare_execution().unwrap();
                let initial_gas = vm.current_call_frame.gas_remaining;
                let err = vm.run_dispatch_tco().unwrap_err();
                assert!(
                    format!("{err:?}").contains("execution cancelled"),
                    "{}",
                    c.name
                );
                assert_eq!(
                    vm.current_call_frame.pc, c.expected_pc,
                    "{} atomic pc",
                    c.name
                );
                assert_eq!(
                    vm.current_call_frame.gas_remaining,
                    initial_gas - c.expected_prefix_gas,
                    "{} atomic gas",
                    c.name
                );
                assert_eq!(
                    vm.current_call_frame.stack.len(),
                    c.expected_stack_depth,
                    "{} atomic stack",
                    c.name
                );
                flag.store(false, Ordering::Relaxed);
                let resumed = vm.run_dispatch_tco().unwrap();
                assert_eq!(
                    U256::from_big_endian(&resumed.output),
                    U256::from(c.expected_val)
                );
                assert_eq!(resumed, canonical, "{} atomic resume", c.name);
            }

            // CANCEL_CALLBACK cancel & clean resume.
            {
                let mut db = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                    sender,
                    contracts: vec![(target, code)],
                }));
                let tx = make_tx();
                let polls = AtomicUsize::new(0);
                let cancel_cb = || {
                    polls.fetch_add(1, Ordering::Relaxed);
                    true
                };
                let mut vm = VM::new(
                    make_env(),
                    &mut db,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm.cancel_check = Some(&cancel_cb);
                vm.prepare_execution().unwrap();
                let initial_gas = vm.current_call_frame.gas_remaining;
                let err = vm.run_dispatch_tco().unwrap_err();
                assert!(
                    format!("{err:?}").contains("execution cancelled"),
                    "{}",
                    c.name
                );
                assert_eq!(polls.load(Ordering::Relaxed), 1, "{} cb polls", c.name);
                assert_eq!(
                    vm.current_call_frame.pc, c.expected_cb_pc,
                    "{} cb pc",
                    c.name
                );
                assert_eq!(
                    vm.current_call_frame.gas_remaining,
                    initial_gas - c.expected_cb_prefix_gas,
                    "{} cb gas",
                    c.name
                );
                assert_eq!(
                    vm.current_call_frame.stack.len(),
                    c.expected_cb_stack_depth,
                    "{} cb stack",
                    c.name
                );
                vm.cancel_check = None;
                let resumed = vm.run_dispatch_tco().unwrap();
                assert_eq!(
                    U256::from_big_endian(&resumed.output),
                    U256::from(c.expected_val)
                );
                assert_eq!(resumed, canonical, "{} cb resume", c.name);
            }
        }

        // Stack depth 1022 / 1023 / 1024 on `DUP1+ISZERO+PUSH1/2+JUMPI` and `LT/GT/EQ+ISZERO+PUSH2+JUMPI`.
        for depth in [0usize, 1, 2, 1022, 1023, 1024] {
            for suffix in [
                vec![0x80, 0x15, 0x60, 0x00, 0x57, 0x00],
                vec![0x80, 0x15, 0x61, 0x00, 0x00, 0x57, 0x00],
                vec![0x10, 0x15, 0x61, 0x00, 0x00, 0x57, 0x00],
                vec![0x11, 0x15, 0x61, 0x00, 0x00, 0x57, 0x00],
                vec![0x14, 0x15, 0x61, 0x00, 0x00, 0x57, 0x00],
                vec![0x10, 0x61, 0x00, 0x00, 0x57, 0x00],
                vec![0x11, 0x61, 0x00, 0x00, 0x57, 0x00],
            ] {
                let mut bc = vec![0x5F; depth];
                let dest = bc.len() + suffix.len();
                bc.extend_from_slice(&suffix);
                bc.push(0x5B);
                bc.push(0x00);
                // Patch jumpdest in PUSH2 cases (len-5..len-3) or PUSH1 case (len-4).
                let len = bc.len();
                if suffix.len() == 6 && suffix[2] == 0x60 {
                    bc[len - 5] = (dest & 0xFF) as u8;
                } else if suffix.len() == 7 {
                    bc[len - 6] = ((dest >> 8) & 0xFF) as u8;
                    bc[len - 5] = (dest & 0xFF) as u8;
                } else if suffix.len() == 6 {
                    bc[len - 6] = ((dest >> 8) & 0xFF) as u8;
                    bc[len - 5] = (dest & 0xFF) as u8;
                }
                run_both_dispatchers(&[(target, bc)], target, Fork::Osaka, 200_000, &[]);
            }
        }
    }

    #[test]
    fn tco_phase2_differential_fuzzer_5000_programs() {
        use crate::vm::AtomicCancel;
        use std::sync::atomic::AtomicBool;

        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn u8(&mut self) -> u8 {
                (self.next() & 0xFF) as u8
            }
            fn range(&mut self, max: usize) -> usize {
                (self.next() as usize) % max
            }
        }

        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x7200);
        let forks = [Fork::Shanghai, Fork::Cancun, Fork::Prague, Fork::Osaka];
        let mut rng = Rng(0x7C0_2026_0000_5000);
        let flag_false = AtomicBool::new(false);

        const NUM_PROGRAMS: usize = 5_120;
        for case_idx in 0..NUM_PROGRAMS {
            let fork = forks[case_idx % forks.len()];
            let cancel_kind = case_idx % 3; // 0 = NONE, 1 = ATOMIC, 2 = CALLBACK(false)

            // Random calldata across empty, 1..3 (partial), 4 (selector), 5..31, 32, 64 bytes.
            let cd_len = match rng.range(8) {
                0 => 0,
                1 => 1 + rng.range(3),
                2 => 4,
                3 => 5 + rng.range(27),
                4 => 32,
                5 => 36,
                6 => 64,
                _ => rng.range(48),
            };
            let mut calldata = vec![0u8; cd_len];
            for b in &mut calldata {
                *b = rng.u8();
            }

            let mut bc = Vec::with_capacity(128);
            // Optional memory warm-up in half of programs so PUSH0/PUSH1+MLOAD/MSTORE hit fast path.
            if rng.range(2) == 0 {
                bc.extend_from_slice(&[0x60, rng.u8(), 0x5F, 0x52]);
            }

            let num_gadgets = 3 + rng.range(12);
            let mut patch_push1_jumps: Vec<usize> = Vec::new();
            let mut patch_push2_jumps: Vec<usize> = Vec::new();
            let mut jumpdest_pcs: Vec<usize> = Vec::new();

            for _ in 0..num_gadgets {
                match rng.range(28) {
                    // PUSH0 superinstructions
                    0 => bc.extend_from_slice(&[0x5F, 0x5F]),
                    1 => bc.extend_from_slice(&[0x5F, 0x80]),
                    2 => bc.extend_from_slice(&[0x5F, 0x51]),
                    3 => bc.extend_from_slice(&[0x5F, 0x52]),
                    4 => bc.extend_from_slice(&[0x5F, 0x35]),
                    5 => bc.extend_from_slice(&[0x5F, 0x35, 0x60, 0xE0, 0x1C]),
                    6 => bc.extend_from_slice(&[0x5F, 0x5F, 0xFD]),
                    7 => bc.extend_from_slice(&[0x5F, 0xFD]),
                    // CALLDATALOAD + PUSH1 0xE0 + SHR (with random offset)
                    8 => {
                        let off = if rng.range(4) == 0 {
                            0xFF
                        } else {
                            rng.range(40) as u8
                        };
                        bc.extend_from_slice(&[0x60, off, 0x35, 0x60, 0xE0, 0x1C]);
                    }
                    // PUSH1 + {ADD, SUB, LT, GT, EQ, AND, SHL, SHR}
                    9 | 10 => {
                        let ops = [0x01u8, 0x03, 0x10, 0x11, 0x14, 0x16, 0x1B, 0x1C];
                        let op = ops[rng.range(ops.len())];
                        let imm = match rng.range(6) {
                            0 => 0,
                            1 => 1,
                            2 => 64,
                            3 => 224,
                            4 => 255,
                            _ => rng.u8(),
                        };
                        bc.extend_from_slice(&[0x60, imm, op]);
                    }
                    // PUSH1 + PUSH1 / PUSH1 + DUP2 / PUSH1 + MLOAD / PUSH1 + MSTORE
                    11 => bc.extend_from_slice(&[0x60, rng.u8(), 0x60, rng.u8()]),
                    12 => bc.extend_from_slice(&[0x60, rng.u8(), 0x81]),
                    13 => {
                        let off = (rng.range(4) * 32) as u8;
                        let op = if rng.range(2) == 0 { 0x51 } else { 0x52 };
                        bc.extend_from_slice(&[0x60, off, op]);
                    }
                    // DUP1 + ISZERO + PUSH1/2 + JUMPI (forward jump patched to valid or invalid dest)
                    14 => {
                        if rng.range(2) == 0 {
                            bc.extend_from_slice(&[0x80, 0x15, 0x60]);
                            patch_push1_jumps.push(bc.len());
                            bc.extend_from_slice(&[0x00, 0x57]);
                        } else {
                            bc.extend_from_slice(&[0x80, 0x15, 0x61]);
                            patch_push2_jumps.push(bc.len());
                            bc.extend_from_slice(&[0x00, 0x00, 0x57]);
                        }
                    }
                    // LT / GT / EQ + ISZERO + PUSH1/2 + JUMPI
                    15 | 16 => {
                        let cmp_op = [0x10u8, 0x11, 0x14][rng.range(3)];
                        bc.push(cmp_op);
                        if rng.range(3) != 0 {
                            bc.push(0x15);
                        }
                        if rng.range(2) == 0 {
                            bc.push(0x60);
                            patch_push1_jumps.push(bc.len());
                            bc.extend_from_slice(&[0x00, 0x57]);
                        } else {
                            bc.push(0x61);
                            patch_push2_jumps.push(bc.len());
                            bc.extend_from_slice(&[0x00, 0x00, 0x57]);
                        }
                    }
                    // DUP1 + PUSH4 + EQ + PUSH2 + JUMPI
                    17 => {
                        bc.extend_from_slice(&[
                            0x80,
                            0x63,
                            rng.u8(),
                            rng.u8(),
                            rng.u8(),
                            rng.u8(),
                            0x14,
                            0x61,
                        ]);
                        patch_push2_jumps.push(bc.len());
                        bc.extend_from_slice(&[0x00, 0x00, 0x57]);
                    }
                    // PUSH3..PUSH32 (full random immediates!)
                    18 | 19 => {
                        let n = 3 + rng.range(30);
                        bc.push(0x5Fu8 + (n as u8));
                        for _ in 0..n {
                            bc.push(rng.u8());
                        }
                    }
                    // DUP1..DUP16
                    20 => bc.push(0x80 + (rng.range(16) as u8)),
                    // SWAP1..SWAP16 + optional POP
                    21 => {
                        bc.push(0x90 + (rng.range(16) as u8));
                        if rng.range(2) == 0 {
                            bc.push(0x50);
                        }
                    }
                    // GAS opcode (observes exact cumulative gas!)
                    22 => bc.push(0x5A),
                    // JUMPDEST landing pad
                    23 => {
                        jumpdest_pcs.push(bc.len());
                        bc.push(0x5B);
                    }
                    // Bitwise / ALU / ISZERO / MSIZE / CALLDATASIZE
                    24 => {
                        let ops = [
                            0x01u8, 0x02, 0x03, 0x10, 0x11, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19,
                            0x1B, 0x1C, 0x1D, 0x36, 0x59,
                        ];
                        bc.push(ops[rng.range(ops.len())]);
                    }
                    // LOG0(0, 32) to also compare logs!
                    25 => bc.extend_from_slice(&[0x60, 0x20, 0x5F, 0xA0]),
                    // Solidity bitmask `PUSH1 1; PUSH1 1; PUSH1 k; SHL; SUB; AND`
                    26 => bc.extend_from_slice(&[
                        0x60,
                        0x01,
                        0x60,
                        0x01,
                        0x60,
                        rng.u8(),
                        0x1B,
                        0x03,
                        0x16,
                    ]),
                    // POP / POP+POP / STOP
                    _ => bc.extend_from_slice(&[0x50, 0x50]),
                }
            }

            // Epilogue: JUMPDEST + commit top-of-stack + GAS into memory and RETURN(0, 32),
            // OR truncated PUSHn at exact EOF (1 in 16 programs)!
            let epilogue_jd = bc.len();
            jumpdest_pcs.push(epilogue_jd);
            bc.push(0x5B);
            if case_idx % 16 == 15 {
                // Truncated PUSH3..32 at exact EOF!
                let n = 3 + rng.range(30);
                let present = rng.range(n);
                bc.push(0x5Fu8 + (n as u8));
                for _ in 0..present {
                    bc.push(rng.u8());
                }
            } else {
                bc.extend_from_slice(&[0x5A, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3]);
            }

            // Patch forward jumps to either a valid forward JUMPDEST (80%) or an invalid target (20%).
            for pos in patch_push1_jumps {
                let forward: Vec<usize> = jumpdest_pcs
                    .iter()
                    .copied()
                    .filter(|&jd| jd > pos + 1 && jd <= 255)
                    .collect();
                if !forward.is_empty() && rng.range(5) != 0 {
                    bc[pos] = forward[rng.range(forward.len())] as u8;
                } else {
                    bc[pos] = (pos.saturating_add(1) & 0xFF) as u8;
                }
            }
            for pos in patch_push2_jumps {
                let forward: Vec<usize> = jumpdest_pcs
                    .iter()
                    .copied()
                    .filter(|&jd| jd > pos + 2 && jd <= u16::MAX as usize)
                    .collect();
                let dest = if !forward.is_empty() && rng.range(5) != 0 {
                    forward[rng.range(forward.len())]
                } else {
                    pos.saturating_add(2)
                };
                bc[pos] = ((dest >> 8) & 0xFF) as u8;
                bc[pos + 1] = (dest & 0xFF) as u8;
            }

            // Tight gas budget: first 201 cases walk EVERY single execution gas unit `0..=200`
            // directly via `gas_remaining` (independent of EIP-7623 calldata floor gas); remaining
            // cases run full `vm.execute()` with EIP-7623-valid `gas_limit` (half tight `0..=200`,
            // half generous `50_000`).
            let mut floor_gas = 21_000u64;
            for &b in &calldata {
                floor_gas += if b == 0 { 10 } else { 40 };
            }
            let exact_exec_gas_mode = case_idx <= 200;
            let exec_gas = if exact_exec_gas_mode {
                case_idx as u64
            } else if rng.range(2) == 0 {
                rng.range(201) as u64
            } else {
                50_000
            };
            let gas_limit = if exact_exec_gas_mode {
                floor_gas + 10_000
            } else {
                floor_gas + exec_gas
            };

            let code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&bc),
                H256(ethrex_crypto::keccak::keccak_hash(&bc)),
            );
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit,
                to: TxKind::Call(target),
                value: U256::from(7),
                data: Bytes::copy_from_slice(&calldata),
                ..Default::default()
            });
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit,
                    block_gas_limit: 30_000_000,
                    block_number: 22_000_123,
                    chain_id: U256::from(1),
                    base_fee_per_gas: U256::from(15_000_000_000u64),
                    tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                    gas_price: U256::from(17_000_000_000u64),
                    ..Default::default()
                };
                env.config.fork = fork;
                env
            };

            // TCO execution (across NONE, ATOMIC, and CALLBACK(false) modes).
            let mut db_tco = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code.clone())],
            }));
            let mut vm_tco = VM::new(
                make_env(),
                &mut db_tco,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            let never_cancel = || false;
            match cancel_kind {
                1 => vm_tco.cancel_atomic = Some(AtomicCancel::from_flag(&flag_false)),
                2 => vm_tco.cancel_check = Some(&never_cancel),
                _ => {}
            }

            // Canonical execution (`run_dispatch::<true, false>` via opcode_tracer).
            let mut db_ref = GeneralizedDatabase::new(Arc::new(MultiContractDb {
                sender,
                contracts: vec![(target, code)],
            }));
            let mut vm_ref = VM::new(
                make_env(),
                &mut db_ref,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_ref.opcode_tracer.active = true;
            vm_ref.opcode_tracer.cfg.disable_storage = true;

            if exact_exec_gas_mode {
                vm_tco.prepare_execution().unwrap();
                vm_tco.current_call_frame.gas_limit = exec_gas;
                vm_tco.current_call_frame.gas_remaining = exec_gas as i64;
                let tco_ctx = vm_tco.run_dispatch_tco().unwrap();

                vm_ref.prepare_execution().unwrap();
                vm_ref.current_call_frame.gas_limit = exec_gas;
                vm_ref.current_call_frame.gas_remaining = exec_gas as i64;
                let ref_ctx = vm_ref.run_execution().unwrap();

                assert_eq!(
                    tco_ctx, ref_ctx,
                    "exact-gas fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas={exec_gas}"
                );
                assert_eq!(
                    vm_tco.substate.refunded_gas, vm_ref.substate.refunded_gas,
                    "exact-gas fuzz #{case_idx} refunded_gas mismatch"
                );
                assert_eq!(
                    vm_tco.substate.extract_logs(),
                    vm_ref.substate.extract_logs(),
                    "exact-gas fuzz #{case_idx} logs mismatch"
                );
                continue;
            }

            let tco_rep = vm_tco.execute().unwrap();
            let ref_rep = vm_ref.execute().unwrap();

            assert_eq!(
                tco_rep.result, ref_rep.result,
                "fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas={exec_gas} result mismatch"
            );
            assert_eq!(
                tco_rep.gas_used, ref_rep.gas_used,
                "fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas={exec_gas} gas_used mismatch"
            );
            assert_eq!(
                tco_rep.gas_spent, ref_rep.gas_spent,
                "fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas={exec_gas} gas_spent mismatch"
            );
            assert_eq!(
                tco_rep.gas_refunded, ref_rep.gas_refunded,
                "fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas={exec_gas} gas_refunded mismatch"
            );
            assert_eq!(
                tco_rep.state_gas_used, ref_rep.state_gas_used,
                "fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas={exec_gas} state_gas_used mismatch"
            );
            assert_eq!(
                tco_rep.output, ref_rep.output,
                "fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas={exec_gas} output mismatch"
            );
            assert_eq!(
                tco_rep.logs, ref_rep.logs,
                "fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas={exec_gas} logs mismatch"
            );
        }
    }

    struct RichEnvDb {
        sender: Address,
        accounts: BTreeMap<Address, (u64, U256, Option<Code>, BTreeMap<H256, U256>)>,
    }

    impl Database for RichEnvDb {
        fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
            if addr == self.sender {
                return Ok(AccountState {
                    nonce: 0,
                    balance: U256::from(10u64.pow(18)),
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                });
            }
            if let Some((nonce, balance, code, _)) = self.accounts.get(&addr) {
                return Ok(AccountState {
                    nonce: *nonce,
                    balance: *balance,
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: code
                        .as_ref()
                        .map_or(*ethrex_common::constants::EMPTY_KECCAK_HASH, |c| c.hash),
                });
            }
            Ok(AccountState::default())
        }

        fn get_storage_value(&self, addr: Address, key: H256) -> Result<U256, DatabaseError> {
            Ok(self
                .accounts
                .get(&addr)
                .and_then(|(_, _, _, s)| s.get(&key).copied())
                .unwrap_or_default())
        }

        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }

        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }

        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            for (_, _, code, _) in self.accounts.values() {
                if let Some(c) = code
                    && c.hash == code_hash
                {
                    return Ok(c.clone());
                }
            }
            Ok(Code::default())
        }

        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            for (_, _, code, _) in self.accounts.values() {
                if let Some(c) = code
                    && c.hash == code_hash
                {
                    return Ok(CodeMetadata {
                        length: c.len() as u64,
                    });
                }
            }
            Ok(CodeMetadata { length: 0 })
        }
    }

    fn make_code(bc: &[u8]) -> Code {
        Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(bc),
            H256(ethrex_crypto::keccak::keccak_hash(bc)),
        )
    }

    fn run_rich_three_way(
        accounts: &BTreeMap<Address, (u64, U256, Option<Code>, BTreeMap<H256, U256>)>,
        target: Address,
        fork: Fork,
        gas_limit: u64,
        calldata: &[u8],
        enable_bal: bool,
        enable_tx_reads: bool,
        enable_accessed_accounts: bool,
        with_call_tracer: bool,
    ) -> crate::errors::ExecutionReport {
        let sender = Address::from_low_u64_be(0x1001);
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit,
            to: TxKind::Call(target),
            value: U256::from(123),
            data: Bytes::copy_from_slice(calldata),
            ..Default::default()
        });
        let make_db = || {
            let mut db = GeneralizedDatabase::new(Arc::new(RichEnvDb {
                sender,
                accounts: accounts.clone(),
            }));
            if enable_bal {
                db.bal_recorder =
                    Some(ethrex_common::types::block_access_list::BlockAccessListRecorder::new());
            }
            if enable_tx_reads {
                db.tx_reads = Some(Default::default());
            }
            if enable_accessed_accounts {
                db.accessed_accounts = Some(Default::default());
            }
            db
        };
        let make_env = || {
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                block_number: 22_000_123,
                chain_id: U256::from(1),
                base_fee_per_gas: U256::from(15_000_000_000u64),
                tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                gas_price: U256::from(17_000_000_000u64),
                ..Default::default()
            };
            env.config.fork = fork;
            env
        };
        let make_tracer = || {
            if with_call_tracer {
                crate::tracing::LevmCallTracer::new(false, true, 0)
            } else {
                crate::tracing::LevmCallTracer::disabled()
            }
        };

        // 1. TCO
        let mut db_tco = make_db();
        let mut vm_tco = VM::new(
            make_env(),
            &mut db_tco,
            &tx,
            make_tracer(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        let tco_rep = vm_tco.execute().unwrap();

        // 2. Canonical traced (`run_dispatch::<true, false>`)
        let mut db_ref = make_db();
        let mut vm_ref = VM::new(
            make_env(),
            &mut db_ref,
            &tx,
            make_tracer(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_ref.opcode_tracer.active = true;
        vm_ref.opcode_tracer.cfg.disable_storage = true;
        let ref_rep = vm_ref.execute().unwrap();

        assert_eq!(tco_rep.result, ref_rep.result, "result mismatch ({fork:?})");
        assert_eq!(tco_rep.gas_used, ref_rep.gas_used, "gas_used ({fork:?})");
        assert_eq!(tco_rep.gas_spent, ref_rep.gas_spent, "gas_spent ({fork:?})");
        assert_eq!(
            tco_rep.gas_refunded, ref_rep.gas_refunded,
            "gas_refunded ({fork:?})"
        );
        assert_eq!(
            tco_rep.state_gas_used, ref_rep.state_gas_used,
            "state_gas_used ({fork:?})"
        );
        assert_eq!(tco_rep.output, ref_rep.output, "output ({fork:?})");
        assert_eq!(tco_rep.logs, ref_rep.logs, "logs ({fork:?})");
        if with_call_tracer {
            assert_eq!(
                format!("{:?}", vm_tco.tracer.callframes),
                format!("{:?}", vm_ref.tracer.callframes),
                "callTracer mismatch ({fork:?})"
            );
        }
        if enable_tx_reads {
            let r_tco = db_tco.tx_reads.as_ref().unwrap();
            let r_ref = db_ref.tx_reads.as_ref().unwrap();
            assert_eq!(
                r_tco.balances, r_ref.balances,
                "tx_reads.balances ({fork:?})"
            );
            assert_eq!(
                r_tco
                    .accounts
                    .keys()
                    .collect::<std::collections::BTreeSet<_>>(),
                r_ref
                    .accounts
                    .keys()
                    .collect::<std::collections::BTreeSet<_>>(),
                "tx_reads.accounts ({fork:?})"
            );
            assert_eq!(r_tco.slots, r_ref.slots, "tx_reads.slots ({fork:?})");
        }
        if enable_accessed_accounts {
            assert_eq!(
                db_tco.accessed_accounts, db_ref.accessed_accounts,
                "accessed_accounts ({fork:?})"
            );
        }
        if enable_bal {
            let b_tco = db_tco.bal_recorder.unwrap().build();
            let b_ref = db_ref.bal_recorder.unwrap().build();
            assert_eq!(b_tco, b_ref, "BAL mismatch ({fork:?})");
        }
        tco_rep
    }

    #[test]
    fn tco_zero_bailout_exp_log_selfbalance_warm_account_queries_all_edges() {
        let target = Address::from_low_u64_be(0x3001);
        let delegate_lib = Address::from_low_u64_be(0x3002);
        let eoa_nonempty = Address::from_low_u64_be(0x3003);
        let eoa_empty = Address::from_low_u64_be(0x3004);
        let reverting_logger = Address::from_low_u64_be(0x3005);

        // Helper library for DELEGATECALL: checks EXTCODESIZE(address(this)) (must equal target's
        // code size, NOT delegate_lib's code size!) and returns it.
        let lib_bc = vec![
            0x30, 0x3B, // EXTCODESIZE(ADDRESS)
            0x5F, 0x52, // MSTORE(0, size)
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ];
        // Helper child that emits LOG2 then REVERTs (logs must be rolled back).
        let rev_log_bc = vec![
            0x60, 0x80, 0x60, 0x40, 0x52, // prologue
            0x60, 0xEE, 0x60, 0xDD, 0x60, 0x20, 0x60, 0x40, 0xA2, // LOG2
            0x5F, 0x5F, 0xFD, // REVERT(0, 0)
        ];

        // Main test contract exercising EXP, LOG0..LOG4, SELFBALANCE, BALANCE, EXTCODESIZE,
        // EXTCODEHASH across self, warm EOA, empty EOA, precompile 0x01, dirty high bits,
        // cold->warm transitions, DELEGATECALL, and reverting child logs.
        let mut main_bc = vec![
            0x60, 0x80, 0x60, 0x40, 0x52, // Solidity prologue 0->96B
            // 1. EXP edge cases: 0^0=1, 0^1=0, 1^MAX=1, 2^255, 2^256=0, MAX^2=1, MAX^3=MAX, 3^5=243
            0x5F, 0x5F, 0x0A, // 0^0 = 1
            0x60, 1, 0x5F, 0x0A, 0x01, // + 0^1 = 1
            0x5F, 0x19, 0x60, 1, 0x0A, 0x01, // + 1^MAX = 2
            0x60, 255, 0x60, 2, 0x0A, 0x01, // + 2^255
            0x61, 0x01, 0x00, 0x60, 2, 0x0A, 0x01, // + 2^256 (=0)
            0x60, 2, 0x5F, 0x19, 0x0A, 0x01, // + MAX^2 (=1)
            0x60, 3, 0x5F, 0x19, 0x0A, 0x01, // + MAX^3 (=MAX)
            0x60, 5, 0x60, 3, 0x0A, 0x01, // + 3^5 (=243)
            0x5F, 0x52, // MSTORE(0x00, exp_acc)
            // 2. LOG0..LOG4: size=0 with offset=U256::MAX, and size=32 in-bounds
            0x5F, 0x5F, 0x19, 0xA0, // LOG0(MAX, 0)
            0x60, 0x11, 0x60, 0x20, 0x5F, 0xA1, // LOG1(0, 32, 0x11)
            0x60, 0x22, 0x60, 0x11, 0x60, 0x20, 0x60, 0x40,
            0xA2, // LOG2(0x40, 32, 0x11, 0x22)
            0x60, 0x33, 0x60, 0x22, 0x60, 0x11, 0x5F, 0x5F, 0x19, 0xA3, // LOG3(MAX, 0, ...)
            0x60, 0x44, 0x60, 0x33, 0x60, 0x22, 0x60, 0x11, 0x60, 0x20, 0x5F, 0xA4, // LOG4
            // 3. Reverting child emitting LOG2 (must be rolled back)
            0x5F, 0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0x30, 0x05, 0x61, 0x80, 0x00, 0xF1, 0x50,
            // 4. SELFBALANCE before & after SLOAD/SSTORE
            0x47, 0x60, 0x20, 0x52, // MSTORE(0x20, selfbalance)
            0x60, 0x77, 0x60, 0x01, 0x55, // SSTORE(1, 0x77)
            0x47, 0x60, 0x40, 0x52, // MSTORE(0x40, selfbalance)
            // 5. Warm self BALANCE/EXTCODESIZE/EXTCODEHASH while last_slot_ptr is live
            0x30, 0x31, 0x60, 0x60, 0x52, 0x30, 0x3B, 0x60, 0x80, 0x52, 0x30, 0x3F, 0x60, 0xA0,
            0x52,
            // 6. Cold->warm queries on non-empty EOA (0x3003) & empty EOA (0x3004) + precompile 0x01
            0x61, 0x30, 0x03, 0x31, 0x50, // cold BALANCE(0x3003) -> warms 0x3003
            0x61, 0x30, 0x03, 0x31, 0x60, 0xC0, 0x52, // warm BALANCE(0x3003)
            0x61, 0x30, 0x03, 0x3B, 0x60, 0xE0, 0x52, // warm EXTCODESIZE(0x3003) == 0
            0x61, 0x30, 0x03, 0x3F, 0x61, 0x01, 0x00,
            0x52, // warm EXTCODEHASH(0x3003) == EMPTY_KECCAK
            0x61, 0x30, 0x04, 0x3F, 0x50, // cold EXTCODEHASH(0x3004) -> warms empty account
            0x61, 0x30, 0x04, 0x3F, 0x61, 0x01, 0x20,
            0x52, // warm EXTCODEHASH(0x3004) == 0 (EIP-161!)
            0x61, 0x30, 0x04, 0x3B, 0x61, 0x01, 0x40, 0x52, // warm EXTCODESIZE(0x3004) == 0
            0x60, 0x01, 0x31, 0x61, 0x01, 0x60, 0x52, // warm precompile BALANCE(0x01)
            // Dirty high bits on address word: ((MAX << 160) | 0x3003)
            0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x30, 0x03, 0x31, 0x61, 0x01, 0x80,
            0x52, // warm BALANCE with dirty high bits
            // 7. DELEGATECALL to delegate_lib: checks EXTCODESIZE(address(this)) == main_bc.len()
            0x60, 0x20, 0x61, 0x01, 0xA0, 0x5F, 0x5F, 0x61, 0x30, 0x02, 0x61, 0x80, 0x00, 0xF4,
            0x50,
            // 8. STATICCALL to self triggering LOG0 in static context -> must fail cleanly
            0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0x30, 0x05, 0x61, 0x80, 0x00, 0xFA, 0x61, 0x01, 0xC0,
            0x52, // RETURN(0, 0x1E0)
            0x61, 0x01, 0xE0, 0x5F, 0xF3,
        ];
        let _ = &mut main_bc;

        let mut accounts = BTreeMap::new();
        accounts.insert(
            target,
            (
                1,
                U256::from(5000),
                Some(make_code(&main_bc)),
                BTreeMap::new(),
            ),
        );
        accounts.insert(
            delegate_lib,
            (1, U256::zero(), Some(make_code(&lib_bc)), BTreeMap::new()),
        );
        accounts.insert(eoa_nonempty, (1, U256::from(777), None, BTreeMap::new()));
        accounts.insert(eoa_empty, (0, U256::zero(), None, BTreeMap::new()));
        accounts.insert(
            reverting_logger,
            (
                1,
                U256::zero(),
                Some(make_code(&rev_log_bc)),
                BTreeMap::new(),
            ),
        );

        for fork in [
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
        ] {
            // Default (no observers), with callTracer, with BAL, with tx_reads, with accessed_accounts
            let rep = run_rich_three_way(
                &accounts,
                target,
                fork,
                500_000,
                &[],
                false,
                false,
                false,
                false,
            );
            assert!(matches!(rep.result, crate::errors::TxResult::Success));
            let expected_logs = if fork >= Fork::Amsterdam { 6 } else { 5 };
            assert_eq!(
                rep.logs.len(),
                expected_logs,
                "reverted child log must be rolled back (fork={fork:?})"
            );
            let _ = run_rich_three_way(
                &accounts,
                target,
                fork,
                500_000,
                &[],
                false,
                false,
                false,
                true,
            );
            // Verify each DB observer individually so none can mask another's guard.
            let _ = run_rich_three_way(
                &accounts,
                target,
                fork,
                500_000,
                &[],
                true,
                false,
                false,
                false,
            );
            let _ = run_rich_three_way(
                &accounts,
                target,
                fork,
                500_000,
                &[],
                false,
                true,
                false,
                false,
            );
            let _ = run_rich_three_way(
                &accounts,
                target,
                fork,
                500_000,
                &[],
                false,
                false,
                true,
                false,
            );
        }

        // Exact OOG boundaries for warm EXTCODESIZE(self):
        // `ADDRESS` (2) + warm `EXTCODESIZE` (100 pre-Amsterdam / 200 Amsterdam) + `STOP` (0)
        // => exact boundary 101 (OOG) vs 102 (success) on Prague, 201 (OOG) vs 202 (success) on Amsterdam.
        let ext_warm_bc = vec![0x30, 0x3B, 0x00];
        let mut ext_accounts = BTreeMap::new();
        ext_accounts.insert(
            target,
            (
                1,
                U256::from(9),
                Some(make_code(&ext_warm_bc)),
                BTreeMap::new(),
            ),
        );
        let sender = Address::from_low_u64_be(0x1001);
        for (fork, threshold) in [(Fork::Prague, 102u64), (Fork::Amsterdam, 202u64)] {
            for exec_gas in [threshold - 1, threshold] {
                let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id: 1,
                    nonce: 0,
                    max_priority_fee_per_gas: 0,
                    max_fee_per_gas: 1,
                    gas_limit: 50_000,
                    to: TxKind::Call(target),
                    value: U256::zero(),
                    ..Default::default()
                });
                let make_env = || {
                    let mut env = Environment {
                        origin: sender,
                        gas_limit: 50_000,
                        block_gas_limit: 30_000_000,
                        block_number: 22_000_123,
                        chain_id: U256::from(1),
                        base_fee_per_gas: U256::from(15_000_000_000u64),
                        tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                        gas_price: U256::from(17_000_000_000u64),
                        ..Default::default()
                    };
                    env.config.fork = fork;
                    env
                };
                let mut db_tco = GeneralizedDatabase::new(Arc::new(RichEnvDb {
                    sender,
                    accounts: ext_accounts.clone(),
                }));
                let mut vm_tco = VM::new(
                    make_env(),
                    &mut db_tco,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm_tco.prepare_execution().unwrap();
                vm_tco.current_call_frame.gas_limit = exec_gas;
                vm_tco.current_call_frame.gas_remaining = exec_gas as i64;
                let tco_ctx = vm_tco.run_dispatch_tco().unwrap();

                let mut db_ref = GeneralizedDatabase::new(Arc::new(RichEnvDb {
                    sender,
                    accounts: ext_accounts.clone(),
                }));
                let mut vm_ref = VM::new(
                    make_env(),
                    &mut db_ref,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                vm_ref.opcode_tracer.active = true;
                vm_ref.opcode_tracer.cfg.disable_storage = true;
                vm_ref.prepare_execution().unwrap();
                vm_ref.current_call_frame.gas_limit = exec_gas;
                vm_ref.current_call_frame.gas_remaining = exec_gas as i64;
                let ref_ctx = vm_ref.run_execution().unwrap();

                assert_eq!(
                    tco_ctx, ref_ctx,
                    "warm EXTCODESIZE ({fork:?}, gas={exec_gas})"
                );
                if exec_gas < threshold {
                    assert!(
                        matches!(
                            tco_ctx.result,
                            crate::errors::TxResult::Revert(VMError::ExceptionalHalt(
                                ExceptionalHalt::OutOfGas
                            ))
                        ),
                        "expected OutOfGas at {exec_gas} for {fork:?}"
                    );
                } else {
                    assert!(
                        tco_ctx.is_success(),
                        "expected success at {exec_gas} for {fork:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn tco_slot4_cache_and_nested_calldata_ptr_and_prologue_edges() {
        let target = Address::from_low_u64_be(0x4001);
        let child = Address::from_low_u64_be(0x4002);
        let rev_child = Address::from_low_u64_be(0x4003);

        // Child called with CallerMemory calldata: runs `60 80 60 40 52` prologue (0->96B grow),
        // reads selector + words + partial tail + past-end + U256::MAX, grows memory via
        // MSTORE/MLOAD/MSTORE8, re-reads calldata & CALLDATACOPY, then executes a 5-slot
        // SLOAD/SSTORE sequence (testing 4-slot hits + 5th-slot eviction + cross-account BALANCE).
        let child_bc = vec![
            0x60, 0x80, 0x60, 0x40, 0x52, // cold prologue 0 -> 96B
            0x60, 0x80, 0x60, 0x40, 0x52, // warm prologue >= 96B (9 gas)
            0x5F, 0x35, 0x60, 0xE0, 0x1C, 0x5F, 0x52, // PUSH0+CALLDATALOAD+PUSH1 0xE0+SHR
            0x60, 0x20, 0x35, 0x60, 0x20, 0x52, // CALLDATALOAD(32)
            0x60, 0x50, 0x35, 0x60, 0x40, 0x52, // CALLDATALOAD(80) partial tail (16B)
            0x60, 0x60, 0x35, 0x60, 0x60, 0x52, // CALLDATALOAD(96) past end (0)
            0x5F, 0x19, 0x35, 0x60, 0x80, 0x52, // CALLDATALOAD(U256::MAX) (0)
            // Grow past Vec capacity via MSTORE(0x2000), MLOAD(0x4000), MSTORE8(0x6000)
            0x60, 0xAA, 0x61, 0x20, 0x00, 0x52, 0x5F, 0x35, 0x60, 0xA0,
            0x52, // CALLDATALOAD(0) after MSTORE grow
            0x61, 0x40, 0x00, 0x51, 0x50, // MLOAD grow
            0x60, 0x30, 0x60, 0x40, 0x60, 0xC0,
            0x37, // CALLDATACOPY(0xC0, 0x40, 0x30) (partial+0pad)
            0x60, 0xBB, 0x61, 0x60, 0x00, 0x53, // MSTORE8 grow
            0x60, 0x20, 0x35, 0x61, 0x01, 0x00, 0x52, // CALLDATALOAD(32) after MSTORE8 grow
            // 5-slot SLOAD/SSTORE sequence (fills 4 slots, hits all 4, updates slot 1, evicts on 5th)
            0x60, 11, 0x60, 0, 0x55, 0x60, 22, 0x60, 1, 0x55, 0x60, 33, 0x60, 2, 0x55, 0x60, 44,
            0x60, 3, 0x55, 0x60, 0, 0x54, 0x60, 1, 0x54, 0x01, 0x60, 2, 0x54, 0x01, 0x60, 3, 0x54,
            0x01,
            // Cross-account BALANCE(ORIGIN) then update slot 1 and insert 5th slot (eviction)
            0x32, 0x31, 0x50, 0x60, 99, 0x60, 1, 0x55, 0x60, 55, 0x60, 4, 0x55,
            // Re-read all 5 slots (slot 0 evicted -> re-probed; slots 1..4 hit!)
            0x60, 0, 0x54, 0x01, 0x60, 1, 0x54, 0x01, 0x60, 2, 0x54, 0x01, 0x60, 3, 0x54, 0x01,
            0x60, 4, 0x54, 0x01, 0x61, 0x01, 0x20, 0x52, 0x61, 0x01, 0x40, 0x5F, 0xF3,
        ];
        // Reverting child that mutates slot 0..1 then reverts (parent cache must not keep stale values)
        let rev_child_bc = vec![
            0x60, 0xFF, 0x60, 0, 0x55, 0x60, 0xEE, 0x60, 1, 0x55, 0x5F, 0x5F, 0xFD,
        ];

        // Parent populates 96 bytes in memory, calls child with CallerMemory, calls rev_child via
        // DELEGATECALL (reverts storage mutations on parent!), re-reads parent slots 0..1, returns all.
        let mut parent_bc = vec![
            0x60, 0x80, 0x60, 0x40, 0x52, // prologue
            // Seed parent slots 0..1
            0x60, 7, 0x60, 0, 0x55, 0x60, 8, 0x60, 1, 0x55,
            // Write 96B calldata payload to 0x00..0x60
            0x63, 0xDE, 0xAD, 0xBE, 0xEF, 0x60, 0xE0, 0x1B, 0x5F, 0x52, 0x61, 0x12, 0x34, 0x60,
            0x20, 0x52, 0x61, 0x56, 0x78, 0x60, 0x40, 0x52,
            // CALL(child, args=0x00..0x60, ret=0x80..0x1C0)
            0x61, 0x01, 0x40, 0x60, 0x80, 0x60, 0x60, 0x5F, 0x5F, 0x61, 0x40, 0x02, 0x62, 0x04,
            0x00, 0x00, 0xF1, 0x50,
            // DELEGATECALL(rev_child) -> reverts slot writes on parent!
            0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0x40, 0x03, 0x61, 0x80, 0x00, 0xF4, 0x50,
            // Parent re-reads slot 0 & slot 1 (must still be 7 & 8!)
            0x60, 0, 0x54, 0x60, 1, 0x54, 0x01, 0x61, 0x01, 0xC0, 0x52, 0x61, 0x01, 0xE0, 0x5F,
            0xF3,
        ];
        let _ = &mut parent_bc;

        let mut accounts = BTreeMap::new();
        accounts.insert(
            target,
            (
                1,
                U256::from(100),
                Some(make_code(&parent_bc)),
                BTreeMap::new(),
            ),
        );
        accounts.insert(
            child,
            (
                1,
                U256::from(50),
                Some(make_code(&child_bc)),
                BTreeMap::new(),
            ),
        );
        accounts.insert(
            rev_child,
            (
                1,
                U256::zero(),
                Some(make_code(&rev_child_bc)),
                BTreeMap::new(),
            ),
        );

        let rep = run_rich_three_way(
            &accounts,
            target,
            Fork::Prague,
            500_000,
            &[0xAA, 0xBB, 0xCC],
            false,
            false,
            false,
            false,
        );
        assert!(matches!(rep.result, crate::errors::TxResult::Success));

        // Exact gas walk for Solidity `60 80 60 40 52` prologue:
        // (a) cold 0 -> 96 B (exact OOG at 17, success at 18 + 2 for GAS + ...)
        // (b) warm >= 96 B (second prologue: 9 gas)
        // (c) partial pre-expanded 32 B and 64 B memory before prologue
        let prologue_cases: &[Vec<u8>] = &[
            vec![0x60, 0x80, 0x60, 0x40, 0x52, 0x00],
            vec![
                0x60, 0x80, 0x60, 0x40, 0x52, 0x60, 0x80, 0x60, 0x40, 0x52, 0x00,
            ],
            vec![0x5F, 0x5F, 0x52, 0x60, 0x80, 0x60, 0x40, 0x52, 0x00], // mem_len == 32
            vec![0x5F, 0x60, 0x20, 0x52, 0x60, 0x80, 0x60, 0x40, 0x52, 0x00], // mem_len == 64
        ];
        for bc in prologue_cases {
            let mut accs = BTreeMap::new();
            accs.insert(
                target,
                (1, U256::zero(), Some(make_code(bc)), BTreeMap::new()),
            );
            for exec_gas in 0..=40u64 {
                let _ = run_rich_three_way(
                    &accs,
                    target,
                    Fork::Prague,
                    21_000 + exec_gas,
                    &[],
                    false,
                    false,
                    false,
                    false,
                );
            }
        }

        // Stack depth boundary (1022 succeeds, 1023 overflows on 2nd PUSH1, 1024 overflows on 1st)
        for depth in [1022usize, 1023, 1024] {
            let mut bc = vec![0x5F; depth];
            bc.extend_from_slice(&[0x60, 0x80, 0x60, 0x40, 0x52, 0x00]);
            let mut accs = BTreeMap::new();
            accs.insert(
                target,
                (1, U256::zero(), Some(make_code(&bc)), BTreeMap::new()),
            );
            let _ = run_rich_three_way(
                &accs,
                target,
                Fork::Prague,
                200_000,
                &[],
                false,
                false,
                false,
                false,
            );
        }
    }

    #[test]
    fn tco_zero_bailout_differential_fuzzer_5120_programs() {
        use crate::vm::AtomicCancel;
        use std::sync::atomic::AtomicBool;

        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn u8(&mut self) -> u8 {
                self.next() as u8
            }
            fn range(&mut self, n: usize) -> usize {
                (self.next() as usize) % n
            }
        }

        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x5001);
        let callee = Address::from_low_u64_be(0x5002);
        let eoa_nonempty = Address::from_low_u64_be(0x5003);
        let eoa_empty = Address::from_low_u64_be(0x5004);
        let forks = [
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
        ];
        let flag_false = AtomicBool::new(false);

        // Fixed nested callee exercising CallerMemory calldata, prologue grow, LOG1, EXP, SLOAD/SSTORE
        let callee_bc = vec![
            0x60, 0x80, 0x60, 0x40, 0x52, // prologue 0->96B
            0x5F, 0x35, // CALLDATALOAD(0)
            0x60, 0x20, 0x35, // CALLDATALOAD(32)
            0x01, // ADD
            0x60, 0x03, 0x90, 0x0A, // EXP(sum, 3)
            0x60, 0x01, 0x55, // SSTORE(1, val)
            0x60, 0x01, 0x54, // SLOAD(1)
            0x5F, 0x52, // MSTORE(0, val)
            0x60, 0xAB, 0x60, 0x20, 0x5F, 0xA1, // LOG1(0, 32, 0xAB)
            0x47, 0x60, 0x20, 0x52, // MSTORE(32, SELFBALANCE)
            // Revert iff CALLDATASIZE == 1 (tests log + storage rollback! JUMPDEST is at 0x2C.)
            0x36, 0x60, 0x01, 0x14, 0x60, 0x2C, 0x57, 0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
            0x5B, 0x5F, 0x5F, 0xFD, // JUMPDEST (0x2C); REVERT(0, 0)
        ];
        let callee_code = make_code(&callee_bc);

        let mut rng = Rng(0x7922_C0DE_CAFE_BEEF);
        for case_idx in 0..5_120usize {
            let fork = forks[case_idx % forks.len()];
            let cancel_kind = case_idx % 3;
            let cd_len = match rng.range(6) {
                0 => 0,
                1 => 3,
                2 => 4,
                3 => 31,
                4 => 64,
                _ => 96,
            };
            let mut calldata = vec![0u8; cd_len];
            for b in &mut calldata {
                *b = rng.u8();
            }

            let mut bc = Vec::with_capacity(220);
            // 75% start with Solidity's `60 80 60 40 52` prologue (cold 0 -> 96B)
            if rng.range(4) != 0 {
                bc.extend_from_slice(&[0x60, 0x80, 0x60, 0x40, 0x52]);
            }
            // Seed stack with 6 small/diverse values
            for _ in 0..6 {
                match rng.range(4) {
                    0 => bc.push(0x5F),
                    1 => bc.extend_from_slice(&[0x60, rng.u8()]),
                    2 => bc.extend_from_slice(&[0x61, rng.u8(), rng.u8()]),
                    _ => bc.extend_from_slice(&[0x5F, 0x19]), // U256::MAX
                }
            }

            let num_ops = 10 + rng.range(24);
            for _ in 0..num_ops {
                match rng.range(22) {
                    // EXP with diverse exponents (0, 1, small, large)
                    0 | 1 => {
                        let exp_imm = [0u8, 1, 2, 3, 7, 16, 255][rng.range(7)];
                        let base_imm = [0u8, 1, 2, 3, 10, 255][rng.range(6)];
                        bc.extend_from_slice(&[0x60, exp_imm, 0x60, base_imm, 0x0A]);
                    }
                    // LOG0..LOG4 (zero-size with MAX offset or in-bounds 0..64B)
                    2 | 3 => {
                        let topics = rng.range(5);
                        for _ in 0..topics {
                            bc.extend_from_slice(&[0x60, rng.u8()]);
                        }
                        if rng.range(3) == 0 {
                            bc.extend_from_slice(&[0x5F, 0x5F, 0x19]); // offset=MAX, len=0
                        } else {
                            let off = (rng.range(3) * 32) as u8;
                            let len = [0u8, 1, 16, 32][rng.range(4)];
                            bc.extend_from_slice(&[0x60, len, 0x60, off]);
                        }
                        bc.push(0xA0 + topics as u8);
                    }
                    // SELFBALANCE
                    4 => bc.push(0x47),
                    // BALANCE / EXTCODESIZE / EXTCODEHASH on self, origin, precompile, callee, eoa_nonempty, eoa_empty
                    5 | 6 | 7 => {
                        match rng.range(6) {
                            0 => bc.push(0x30),                             // ADDRESS (self)
                            1 => bc.push(0x32),                             // ORIGIN (warm)
                            2 => bc.extend_from_slice(&[0x60, 0x01]),       // precompile 0x01
                            3 => bc.extend_from_slice(&[0x61, 0x50, 0x02]), // callee
                            4 => bc.extend_from_slice(&[0x61, 0x50, 0x03]), // eoa_nonempty
                            _ => bc.extend_from_slice(&[0x61, 0x50, 0x04]), // eoa_empty
                        }
                        let q = [0x31u8, 0x3B, 0x3F][rng.range(3)];
                        bc.push(q);
                    }
                    // 4-slot + 5th-slot SLOAD/SSTORE
                    8 | 9 | 10 => {
                        let slot = rng.range(6) as u8;
                        if rng.range(2) == 0 {
                            bc.extend_from_slice(&[0x60, slot, 0x54]);
                        } else {
                            bc.extend_from_slice(&[0x60, rng.u8(), 0x60, slot, 0x55]);
                        }
                    }
                    // CALLDATALOAD (+ selector fusion + PUSH0 + CALLDATACOPY)
                    11 | 12 => match rng.range(4) {
                        0 => bc.extend_from_slice(&[0x5F, 0x35, 0x60, 0xE0, 0x1C]),
                        1 => bc.extend_from_slice(&[0x60, (rng.range(4) * 32) as u8, 0x35]),
                        2 => bc.extend_from_slice(&[0x60, 0x20, 0x5F, 0x60, 0x40, 0x37]),
                        _ => bc.extend_from_slice(&[0x5F, 0x19, 0x35]),
                    },
                    // Nested CALL / STATICCALL to callee (with CallerMemory calldata)
                    13 => {
                        let args_len = [0u8, 1, 32, 64][rng.range(4)];
                        if rng.range(3) == 0 {
                            // STATICCALL (callee's SSTORE/LOG1 will revert!)
                            bc.extend_from_slice(&[
                                0x60, 0x40, 0x5F, 0x60, args_len, 0x5F, 0x61, 0x50, 0x02, 0x62,
                                0x01, 0x00, 0x00, 0xFA,
                            ]);
                        } else {
                            bc.extend_from_slice(&[
                                0x60, 0x40, 0x5F, 0x60, args_len, 0x5F, 0x5F, 0x61, 0x50, 0x02,
                                0x62, 0x01, 0x00, 0x00, 0xF1,
                            ]);
                        }
                    }
                    // MLOAD / MSTORE / MSTORE8 (in-bounds & grow)
                    14 | 15 => {
                        let off = [0u8, 0x20, 0x40, 0x80, 0xFF][rng.range(5)];
                        match rng.range(3) {
                            0 => bc.extend_from_slice(&[0x60, off, 0x51]),
                            1 => bc.extend_from_slice(&[0x60, rng.u8(), 0x60, off, 0x52]),
                            _ => bc.extend_from_slice(&[0x60, rng.u8(), 0x60, off, 0x53]),
                        }
                    }
                    // KECCAK256 (64B memo + other sizes)
                    16 => {
                        let len = [0u8, 32, 64][rng.range(3)];
                        bc.extend_from_slice(&[0x60, len, 0x5F, 0x20]);
                    }
                    // Repeat Solidity prologue mid-execution (warm or partial)
                    17 => bc.extend_from_slice(&[0x60, 0x80, 0x60, 0x40, 0x52]),
                    // GAS + ALU
                    18 | 19 => {
                        let op = [0x01u8, 0x02, 0x03, 0x16, 0x17, 0x18, 0x5A][rng.range(7)];
                        bc.push(op);
                    }
                    // POP / DUP1 / SWAP1
                    _ => bc.push([0x50u8, 0x80, 0x90][rng.range(3)]),
                }
            }
            // Epilogue: store GAS + top at 0x00..0x40 and RETURN(0, 64)
            bc.extend_from_slice(&[0x5A, 0x5F, 0x52, 0x60, 0x20, 0x52, 0x60, 0x40, 0x5F, 0xF3]);

            let mut initial_storage = BTreeMap::new();
            for s in 0..4u64 {
                initial_storage.insert(H256::from_low_u64_be(s), U256::from(100 + s));
            }
            let mut accounts = BTreeMap::new();
            accounts.insert(
                target,
                (1, U256::from(9999), Some(make_code(&bc)), initial_storage),
            );
            accounts.insert(
                callee,
                (
                    1,
                    U256::from(500),
                    Some(callee_code.clone()),
                    BTreeMap::new(),
                ),
            );
            accounts.insert(eoa_nonempty, (1, U256::from(42), None, BTreeMap::new()));
            accounts.insert(eoa_empty, (0, U256::zero(), None, BTreeMap::new()));

            let mut floor_gas = 21_000u64;
            let token_mult = if fork >= Fork::Amsterdam {
                16u64
            } else {
                10u64
            };
            for &b in &calldata {
                let tokens = if b == 0 { 1u64 } else { 4u64 };
                floor_gas += tokens * token_mult;
            }
            // Add Amsterdam intrinsic value/recipient margin
            floor_gas += 10_000;
            let gas_limit = if case_idx < 128 {
                floor_gas + (case_idx as u64) * 50
            } else if rng.range(3) == 0 {
                floor_gas + (rng.range(5_000) as u64)
            } else {
                floor_gas + 300_000
            };

            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit,
                to: TxKind::Call(target),
                value: U256::from(7),
                data: Bytes::copy_from_slice(&calldata),
                ..Default::default()
            });
            let make_env = || {
                let mut env = Environment {
                    origin: sender,
                    gas_limit,
                    block_gas_limit: 30_000_000,
                    block_number: 22_000_123,
                    chain_id: U256::from(1),
                    base_fee_per_gas: U256::from(15_000_000_000u64),
                    tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                    gas_price: U256::from(17_000_000_000u64),
                    ..Default::default()
                };
                env.config.fork = fork;
                env
            };
            let make_db = || {
                GeneralizedDatabase::new(Arc::new(RichEnvDb {
                    sender,
                    accounts: accounts.clone(),
                }))
            };

            // 1. TCO
            let mut db_tco = make_db();
            let mut vm_tco = VM::new(
                make_env(),
                &mut db_tco,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            let never_cancel = || false;
            match cancel_kind {
                1 => vm_tco.cancel_atomic = Some(AtomicCancel::from_flag(&flag_false)),
                2 => vm_tco.cancel_check = Some(&never_cancel),
                _ => {}
            }
            let tco_rep = vm_tco.execute().unwrap();

            // 2. Canonical traced (`run_dispatch::<true, false>`)
            let mut db_ref = make_db();
            let mut vm_ref = VM::new(
                make_env(),
                &mut db_ref,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_ref.opcode_tracer.active = true;
            vm_ref.opcode_tracer.cfg.disable_storage = true;
            let ref_rep = vm_ref.execute().unwrap();

            assert_eq!(
                tco_rep.result, ref_rep.result,
                "zero-bailout fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} result"
            );
            assert_eq!(
                tco_rep.gas_used, ref_rep.gas_used,
                "zero-bailout fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas_used"
            );
            assert_eq!(
                tco_rep.gas_spent, ref_rep.gas_spent,
                "zero-bailout fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas_spent"
            );
            assert_eq!(
                tco_rep.gas_refunded, ref_rep.gas_refunded,
                "zero-bailout fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} gas_refunded"
            );
            assert_eq!(
                tco_rep.state_gas_used, ref_rep.state_gas_used,
                "zero-bailout fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} state_gas_used"
            );
            assert_eq!(
                tco_rep.output, ref_rep.output,
                "zero-bailout fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} output"
            );
            assert_eq!(
                tco_rep.logs, ref_rep.logs,
                "zero-bailout fuzz #{case_idx} fork={fork:?} cancel={cancel_kind} logs"
            );

            // Also compare against non-TCO `run_dispatch_fast` on every 8th case (640 full 3-way checks)
            if case_idx % 8 == 0 {
                let mut db_fast = make_db();
                let mut vm_fast = VM::new(
                    make_env(),
                    &mut db_fast,
                    &tx,
                    crate::tracing::LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                )
                .unwrap();
                let fast_ctx = {
                    if vm_fast.prepare_execution().is_ok() {
                        Some(vm_fast.run_dispatch_fast().unwrap())
                    } else {
                        None
                    }
                };
                if let Some(fast_ctx) = fast_ctx {
                    let mut db_tco2 = make_db();
                    let mut vm_tco2 = VM::new(
                        make_env(),
                        &mut db_tco2,
                        &tx,
                        crate::tracing::LevmCallTracer::disabled(),
                        VMType::L1,
                        ethrex_crypto::native_crypto(),
                        None,
                    )
                    .unwrap();
                    vm_tco2.prepare_execution().unwrap();
                    let tco_ctx = vm_tco2.run_dispatch_tco().unwrap();
                    assert_eq!(
                        tco_ctx, fast_ctx,
                        "zero-bailout fuzz #{case_idx} TCO vs run_dispatch_fast mismatch"
                    );
                }
            }
        }
    }

    #[test]
    fn tco_non_resident_sload_and_sstore_direct_continuations_match_canonical() {
        use std::sync::atomic::AtomicBool;

        let sender = Address::from_low_u64_be(0x1010);
        let contract = Address::from_low_u64_be(0x2020);
        let helper = Address::from_low_u64_be(0x3030);

        struct CountingStorageDb {
            sender: Address,
            contracts: Vec<(Address, Code)>,
            storage: BTreeMap<(Address, H256), U256>,
            fail_key: Option<H256>,
            sload_calls: Arc<AtomicUsize>,
            fail_enabled: Arc<AtomicBool>,
        }

        impl Database for CountingStorageDb {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.sender {
                    return Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64.pow(18)),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    });
                }
                for (c_addr, code) in &self.contracts {
                    if *c_addr == addr {
                        return Ok(AccountState {
                            nonce: 1,
                            balance: U256::zero(),
                            storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                            code_hash: code.hash,
                        });
                    }
                }
                Ok(AccountState::default())
            }

            fn get_storage_value(&self, addr: Address, key: H256) -> Result<U256, DatabaseError> {
                self.sload_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_enabled.load(Ordering::SeqCst) && self.fail_key == Some(key) {
                    return Err(DatabaseError::Custom("injected storage error".to_owned()));
                }
                Ok(self.storage.get(&(addr, key)).copied().unwrap_or_default())
            }

            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }

            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }

            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                for (_, code) in &self.contracts {
                    if code.hash == code_hash {
                        return Ok(code.clone());
                    }
                }
                Ok(Code::default())
            }

            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                for (_, code) in &self.contracts {
                    if code.hash == code_hash {
                        return Ok(CodeMetadata {
                            length: code.len() as u64,
                        });
                    }
                }
                Ok(CodeMetadata { length: 0 })
            }
        }

        // Helper child contract: cold SLOAD(10), cold SSTORE(11, 0x99), then REVERT(0, 0).
        let child_code = Code::from_bytecode(
            Bytes::from(vec![
                0x60, 0x0A, 0x54, 0x50, // SLOAD(10) POP
                0x60, 0x99, 0x60, 0x0B, 0x55, // SSTORE(11, 0x99)
                0x5F, 0x5F, 0xFD, // REVERT(0, 0)
            ]),
            &NativeCrypto,
        );

        // Main contract exercising:
        // 1. Cold non-resident SLOAD(1) (pre-warmed via access list)
        // 2. Cold non-resident SLOAD(2) (cold) + warm SLOAD(1) (cache preserved!) + warm SLOAD(2)
        // 3. Cold non-resident SSTORE(3, 0xAA) (0 -> N), SSTORE(4, 0xBB) (N -> M), SSTORE(5, 0) (N -> 0 refund),
        //    SSTORE(6, 0x66) (N -> N noop)
        // 4. Cold SLOAD(7) -> ADD 1 -> SSTORE(7) -> SLOAD(7) (coherence check)
        // 5. Reverting child CALL touching non-resident slots 10 & 11, then parent SLOAD(10) & SLOAD(11)
        //    (must remain cold & unmodified after child revert!)
        let mut main_bytes = vec![
            0x60, 0x01, 0x54, // SLOAD(1) -> pre-warmed
            0x60, 0x02, 0x54, // SLOAD(2) -> cold
            0x01, // ADD
            0x60, 0x01, 0x54, // SLOAD(1) -> warm cache hit
            0x01, // ADD
            0x60, 0x02, 0x54, // SLOAD(2) -> warm cache hit
            0x01, // ADD
            0x60, 0xAA, 0x60, 0x03, 0x55, // SSTORE(3, 0xAA) cold 0->N
            0x60, 0xBB, 0x60, 0x04, 0x55, // SSTORE(4, 0xBB) cold N->M
            0x5F, 0x60, 0x05, 0x55, // SSTORE(5, 0) cold N->0 (refund)
            0x60, 0x66, 0x60, 0x06, 0x55, // SSTORE(6, 0x66) cold N->N (noop)
            0x60, 0x07, 0x54, // SLOAD(7) cold
            0x60, 0x01, 0x01, // + 1
            0x60, 0x07, 0x55, // SSTORE(7, val+1) warm
            0x60, 0x07, 0x54, // SLOAD(7) -> must observe val+1
            0x01, // ADD
            0x60, 0x03, 0x54, // SLOAD(3) -> must observe 0xAA
            0x01, // ADD
            0x60, 0x04, 0x54, // SLOAD(4) -> must observe 0xBB
            0x01, // ADD
            0x60, 0x05, 0x54, // SLOAD(5) -> must observe 0
            0x01, // ADD
            // DELEGATECALL(gas=200000, addr=helper, argsOff=0, argsLen=0, retOff=0, retLen=0)
            // Runs helper's code against `contract`'s own storage and reverts, so the subsequent
            // SLOAD(10) and SLOAD(11) verify rollback of BOTH slot values AND EIP-2929 warmth!
            0x5F, 0x5F, 0x5F, 0x5F, 0x73, // PUSH20 helper
        ];
        main_bytes.extend_from_slice(helper.as_bytes());
        main_bytes.extend_from_slice(&[
            0x62, 0x03, 0x0D, 0x40, // PUSH3 200000
            0xF4, // DELEGATECALL
            0x50, // POP status
            0x60, 0x0A, 0x54, // SLOAD(10) on contract (must still be cold & original!)
            0x01, 0x60, 0x0B, 0x54, // SLOAD(11) on contract (must still be cold & original!)
            0x01, 0x5F, 0x52, // MSTORE(0, sum)
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ]);
        let main_code =
            Code::from_bytecode(Bytes::from(main_bytes), ethrex_crypto::native_crypto());

        let mut storage = BTreeMap::new();
        storage.insert((contract, u256_to_h256(U256::from(1))), U256::from(0x11));
        storage.insert((contract, u256_to_h256(U256::from(2))), U256::from(0x22));
        storage.insert((contract, u256_to_h256(U256::from(4))), U256::from(0x44));
        storage.insert((contract, u256_to_h256(U256::from(5))), U256::from(0x55));
        storage.insert((contract, u256_to_h256(U256::from(6))), U256::from(0x66));
        storage.insert((contract, u256_to_h256(U256::from(7))), U256::from(0x77));
        storage.insert((contract, u256_to_h256(U256::from(10))), U256::from(0x10));
        storage.insert((contract, u256_to_h256(U256::from(11))), U256::from(0x20));

        for fork in [
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
        ] {
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                gas_limit: 5_000_000,
                to: TxKind::Call(contract),
                access_list: vec![(contract, vec![u256_to_h256(U256::from(1))])],
                ..Default::default()
            });
            let mut env = Environment {
                origin: sender,
                gas_limit: 5_000_000,
                block_gas_limit: 5_000_000,
                ..Default::default()
            };
            env.config.fork = fork;

            let tco_calls = Arc::new(AtomicUsize::new(0));
            let fast_calls = Arc::new(AtomicUsize::new(0));
            let make_db = |calls: Arc<AtomicUsize>| {
                let mut db = GeneralizedDatabase::new(Arc::new(CountingStorageDb {
                    sender,
                    contracts: vec![(contract, main_code.clone()), (helper, child_code.clone())],
                    storage: storage.clone(),
                    fail_key: None,
                    sload_calls: calls,
                    fail_enabled: Arc::new(AtomicBool::new(false)),
                }));
                db.tx_reads = Some(Default::default());
                db.bal_recorder = Some(
                    ethrex_common::types::block_access_list::BlockAccessListRecorder::default(),
                );
                db
            };

            let mut db_tco = make_db(tco_calls.clone());
            let mut vm_tco = VM::new(
                env.clone(),
                &mut db_tco,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            let rep_tco = vm_tco.execute().unwrap();

            let mut db_fast = make_db(fast_calls.clone());
            let mut vm_fast = VM::new(
                env.clone(),
                &mut db_fast,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_fast.opcode_tracer.active = true;
            vm_fast.opcode_tracer.cfg.disable_storage = true;
            let rep_fast = vm_fast.execute().unwrap();

            assert_eq!(rep_tco.result, rep_fast.result, "fork={fork:?} result");
            assert_eq!(
                rep_tco.gas_used, rep_fast.gas_used,
                "fork={fork:?} gas_used"
            );
            assert_eq!(
                rep_tco.gas_refunded, rep_fast.gas_refunded,
                "fork={fork:?} gas_refunded"
            );
            assert_eq!(rep_tco.output, rep_fast.output, "fork={fork:?} output");
            assert_eq!(
                tco_calls.load(Ordering::SeqCst),
                fast_calls.load(Ordering::SeqCst),
                "fork={fork:?} DB get_storage_value call count must match"
            );
            assert_eq!(
                db_tco.tx_reads.as_ref().unwrap().slots,
                db_fast.tx_reads.as_ref().unwrap().slots,
                "fork={fork:?} tx_reads.slots"
            );
            assert_eq!(
                db_tco.bal_recorder.take().unwrap().build(),
                db_fast.bal_recorder.take().unwrap().build(),
                "fork={fork:?} BAL must match canonical"
            );
        }

        // Verify DatabaseError propagation on non-resident SLOAD and SSTORE calls DB exactly once!
        for (label, bytecode) in [
            ("sload_db_err", vec![0x60, 0x2A, 0x54, 0x00]),
            ("sstore_db_err", vec![0x60, 0x01, 0x60, 0x2A, 0x55, 0x00]),
        ] {
            let code = Code::from_bytecode(Bytes::from(bytecode), ethrex_crypto::native_crypto());
            let calls = Arc::new(AtomicUsize::new(0));
            let mut db = GeneralizedDatabase::new(Arc::new(CountingStorageDb {
                sender,
                contracts: vec![(contract, code)],
                storage: BTreeMap::new(),
                fail_key: Some(u256_to_h256(U256::from(0x2A))),
                sload_calls: calls.clone(),
                fail_enabled: Arc::new(AtomicBool::new(true)),
            }));
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                gas_limit: 500_000,
                to: TxKind::Call(contract),
                ..Default::default()
            });
            let mut env = Environment {
                origin: sender,
                gas_limit: 500_000,
                block_gas_limit: 500_000,
                ..Default::default()
            };
            env.config.fork = Fork::Prague;
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            let err = vm.execute().unwrap_err();
            assert!(
                matches!(
                    err,
                    VMError::Internal(ref inner)
                        if matches!(
                            inner.as_ref(),
                            InternalError::Database(DatabaseError::Custom(msg))
                                if msg == "injected storage error"
                        )
                ),
                "{label}: expected injected DatabaseError::Custom, got {err:?}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "{label}: must NOT double-call Database::get_storage_value on error"
            );
        }

        // Verify non-resident SSTORE OOG (passes 2300 stipend, fails 22100 creation gas) calls DB
        // exactly ONCE (resident fallback on bail) and matches canonical OOG & BAL!
        {
            let code = Code::from_bytecode(
                Bytes::from(vec![0x60, 0x01, 0x60, 0x77, 0x55, 0x00]),
                ethrex_crypto::native_crypto(),
            );
            let tco_calls = Arc::new(AtomicUsize::new(0));
            let ref_calls = Arc::new(AtomicUsize::new(0));
            let make_oog_db = |calls: Arc<AtomicUsize>| {
                let mut db = GeneralizedDatabase::new(Arc::new(CountingStorageDb {
                    sender,
                    contracts: vec![(contract, code.clone())],
                    storage: BTreeMap::new(),
                    fail_key: None,
                    sload_calls: calls,
                    fail_enabled: Arc::new(AtomicBool::new(false)),
                }));
                db.bal_recorder = Some(
                    ethrex_common::types::block_access_list::BlockAccessListRecorder::default(),
                );
                db
            };
            // 21000 intrinsic + 5000 execution gas (> 2300 stipend, < 22100 cold creation)
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                gas_limit: 26_000,
                to: TxKind::Call(contract),
                ..Default::default()
            });
            let mut env = Environment {
                origin: sender,
                gas_limit: 26_000,
                block_gas_limit: 26_000,
                ..Default::default()
            };
            env.config.fork = Fork::Prague;

            let mut db_tco = make_oog_db(tco_calls.clone());
            let mut vm_tco = VM::new(
                env.clone(),
                &mut db_tco,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            let rep_tco = vm_tco.execute().unwrap();

            let mut db_ref = make_oog_db(ref_calls.clone());
            let mut vm_ref = VM::new(
                env,
                &mut db_ref,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_ref.opcode_tracer.active = true;
            vm_ref.opcode_tracer.cfg.disable_storage = true;
            let rep_ref = vm_ref.execute().unwrap();

            assert_eq!(
                rep_tco.result,
                crate::errors::TxResult::Revert(VMError::ExceptionalHalt(
                    ExceptionalHalt::OutOfGas
                )),
                "SSTORE must halt with OutOfGas"
            );
            assert_eq!(rep_tco.result, rep_ref.result);
            assert_eq!(rep_tco.gas_used, rep_ref.gas_used);
            assert_eq!(
                tco_calls.load(Ordering::SeqCst),
                1,
                "OOG non-resident SSTORE must query DB exactly once"
            );
            assert_eq!(
                db_tco.bal_recorder.take().unwrap().build(),
                db_ref.bal_recorder.take().unwrap().build(),
                "OOG non-resident SSTORE BAL must match canonical EIP-7928 read recording"
            );
        }

        // Direct `run_dispatch_tco()` panic-unwind + resume regression for both non-resident SLOAD
        // and non-resident SSTORE: catching a Database panic leaves a consistent pre-instruction
        // checkpoint so resuming `run_dispatch_tco()` completes cleanly without losing gas/stack.
        for (label, bytecode, expected_out) in [
            (
                "sload_panic_resume",
                vec![
                    0x60, 0x05,
                    0x54, // SLOAD(5) -> panics on 1st call, returns 0x55 on resume
                    0x5F, 0x52, // MSTORE(0, val)
                    0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
                ],
                U256::from(0x55),
            ),
            (
                "sstore_panic_resume",
                vec![
                    0x60, 0x77, 0x60, 0x05, 0x55, // SSTORE(5, 0x77) -> panics on 1st call
                    0x60, 0x05, 0x54, // SLOAD(5) -> must observe 0x77
                    0x5F, 0x52, // MSTORE(0, val)
                    0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
                ],
                U256::from(0x77),
            ),
        ] {
            struct PanickingStorageDb {
                sender: Address,
                contract: Address,
                code: Code,
                panic_once: Arc<AtomicBool>,
            }
            impl Database for PanickingStorageDb {
                fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                    if addr == self.sender {
                        return Ok(AccountState {
                            nonce: 0,
                            balance: U256::from(10u64.pow(18)),
                            storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                            code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                        });
                    }
                    if addr == self.contract {
                        return Ok(AccountState {
                            nonce: 1,
                            balance: U256::zero(),
                            storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                            code_hash: self.code.hash,
                        });
                    }
                    Ok(AccountState::default())
                }
                fn get_storage_value(&self, _: Address, key: H256) -> Result<U256, DatabaseError> {
                    if self.panic_once.swap(false, Ordering::SeqCst) {
                        #[allow(clippy::panic)]
                        {
                            panic!("injected storage callback panic");
                        }
                    }
                    if key == u256_to_h256(U256::from(5)) {
                        Ok(U256::from(0x55))
                    } else {
                        Ok(U256::zero())
                    }
                }
                fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                    Ok(H256::zero())
                }
                fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                    Ok(ChainConfig::default())
                }
                fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                    if code_hash == self.code.hash {
                        Ok(self.code.clone())
                    } else {
                        Ok(Code::default())
                    }
                }
                fn get_code_metadata(
                    &self,
                    code_hash: H256,
                ) -> Result<CodeMetadata, DatabaseError> {
                    if code_hash == self.code.hash {
                        Ok(CodeMetadata {
                            length: self.code.len() as u64,
                        })
                    } else {
                        Ok(CodeMetadata { length: 0 })
                    }
                }
            }

            let code = Code::from_bytecode(Bytes::from(bytecode), ethrex_crypto::native_crypto());
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                gas_limit: 500_000,
                to: TxKind::Call(contract),
                ..Default::default()
            });
            let mut env = Environment {
                origin: sender,
                gas_limit: 500_000,
                block_gas_limit: 500_000,
                ..Default::default()
            };
            env.config.fork = Fork::Prague;

            let mut db_tco = GeneralizedDatabase::new(Arc::new(PanickingStorageDb {
                sender,
                contract,
                code: code.clone(),
                panic_once: Arc::new(AtomicBool::new(true)),
            }));
            let mut vm_tco = VM::new(
                env.clone(),
                &mut db_tco,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_tco.prepare_execution().unwrap();
            let entry_gas = vm_tco.current_call_frame.gas_remaining;
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = vm_tco.run_dispatch_tco();
            }));
            assert!(caught.is_err(), "{label}: expected injected DB panic");
            if label == "sload_panic_resume" {
                assert_eq!(vm_tco.current_call_frame.pc, 2, "{label}: pc at SLOAD");
                assert_eq!(
                    vm_tco.current_call_frame.gas_remaining,
                    entry_gas - 3,
                    "{label}: pre-SLOAD gas checkpoint"
                );
                assert_eq!(
                    vm_tco.current_call_frame.stack.len(),
                    1,
                    "{label}: pre-SLOAD stack len"
                );
            } else {
                assert_eq!(vm_tco.current_call_frame.pc, 4, "{label}: pc at SSTORE");
                assert_eq!(
                    vm_tco.current_call_frame.gas_remaining,
                    entry_gas - 6,
                    "{label}: pre-SSTORE gas checkpoint"
                );
                assert_eq!(
                    vm_tco.current_call_frame.stack.len(),
                    2,
                    "{label}: pre-SSTORE stack len"
                );
            }
            let resumed = vm_tco.run_dispatch_tco().unwrap();

            let mut db_clean = GeneralizedDatabase::new(Arc::new(PanickingStorageDb {
                sender,
                contract,
                code,
                panic_once: Arc::new(AtomicBool::new(false)),
            }));
            let mut vm_clean = VM::new(
                env,
                &mut db_clean,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )
            .unwrap();
            vm_clean.prepare_execution().unwrap();
            let clean = vm_clean.run_dispatch_tco().unwrap();

            assert_eq!(
                resumed, clean,
                "{label}: resumed execution must match clean run"
            );
            assert_eq!(
                U256::from_big_endian(&resumed.output),
                expected_out,
                "{label}: output value"
            );
        }
    }

    #[test]
    fn tco_memory_grow_continuations_and_shared_calldata_refresh() {
        let sender = Address::from_low_u64_be(0x4010);
        let parent = Address::from_low_u64_be(0x4020);
        let child = Address::from_low_u64_be(0x4030);

        // Child receives shared-memory calldata from parent, then performs memory-expanding
        // CALLDATACOPY, KECCAK256 (native fast path!), MCOPY, LOG1, and re-reads CALLDATALOAD(0)
        // after reallocation to prove `refresh_shared_calldata_ptr` keeps provenance valid!
        let child_code = Code::from_bytecode(
            Bytes::from(vec![
                // CALLDATACOPY(dst=0x200, src=0, len=64) -> expands memory & reallocates shared Vec!
                0x60, 0x40, 0x5F, 0x61, 0x02, 0x00, 0x37,
                // KECCAK256(off=0x400, len=64) -> expands memory again via op_keccak256_grow!
                0x60, 0x40, 0x61, 0x04, 0x00, 0x20,
                // MCOPY(dst=0x600, src=0x200, len=64) -> expands memory again!
                0x60, 0x40, 0x61, 0x02, 0x00, 0x61, 0x06, 0x00, 0x5E,
                // LOG1(off=0x800, len=64, topic=hash) -> expands memory again!
                0x60, 0x40, 0x61, 0x08, 0x00, 0xA1,
                // Re-read CALLDATALOAD(0) + MLOAD(0x600) + MSIZE and return 32 bytes!
                0x5F, 0x35, // CALLDATALOAD(0)
                0x61, 0x06, 0x00, 0x51, // MLOAD(0x600)
                0x01, // ADD
                0x59, // MSIZE
                0x01, // ADD
                0x5F, 0x52, // MSTORE(0, res)
                0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
            ]),
            ethrex_crypto::native_crypto(),
        );

        // Parent writes 64 bytes of calldata at offset 0, calls child, then does memory-expanding
        // RETURNDATACOPY(dst=0x300, src=0, len=32) and returns MLOAD(0x300) + MSIZE.
        let mut parent_bytes = vec![
            0x60, 0x42, 0x5F, 0x52, // MSTORE(0, 0x42)
            0x60, 0x99, 0x60, 0x20, 0x52, // MSTORE(32, 0x99)
            // CALL(gas=500000, addr=child, val=0, argsOff=0, argsLen=64, retOff=0, retLen=0)
            0x5F, 0x5F, 0x60, 0x40, 0x5F, 0x5F, 0x73,
        ];
        parent_bytes.extend_from_slice(child.as_bytes());
        parent_bytes.extend_from_slice(&[
            0x62, 0x07, 0xA1, 0x20, // PUSH3 500000
            0xF1, // CALL
            0x50, // POP
            // RETURNDATACOPY(dst=0x300, src=0, len=32) -> expands parent memory!
            0x60, 0x20, 0x5F, 0x61, 0x03, 0x00, 0x3E, 0x61, 0x03, 0x00, 0x51, // MLOAD(0x300)
            0x59, // MSIZE
            0x01, // ADD
            0x5F, 0x52, // MSTORE(0, res)
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ]);
        let parent_code =
            Code::from_bytecode(Bytes::from(parent_bytes), ethrex_crypto::native_crypto());

        let store = Arc::new(MultiContractDb {
            sender,
            contracts: vec![(parent, parent_code), (child, child_code)],
        });
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            gas_limit: 5_000_000,
            to: TxKind::Call(parent),
            ..Default::default()
        });
        let mut env = Environment {
            origin: sender,
            gas_limit: 5_000_000,
            block_gas_limit: 5_000_000,
            ..Default::default()
        };
        env.config.fork = Fork::Prague;

        let mut db_tco = GeneralizedDatabase::new(store.clone());
        let mut vm_tco = VM::new(
            env.clone(),
            &mut db_tco,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        let rep_tco = vm_tco.execute().unwrap();

        let mut db_ref = GeneralizedDatabase::new(store);
        let mut vm_ref = VM::new(
            env,
            &mut db_ref,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        vm_ref.opcode_tracer.active = true;
        let rep_ref = vm_ref.execute().unwrap();

        assert!(
            rep_tco.is_success(),
            "expected success: {:?}",
            rep_tco.result
        );
        assert_eq!(rep_tco.result, rep_ref.result);
        assert_eq!(rep_tco.gas_used, rep_ref.gas_used);
        assert_eq!(rep_tco.output, rep_ref.output);
        assert_eq!(rep_tco.logs, rep_ref.logs);
    }
}
