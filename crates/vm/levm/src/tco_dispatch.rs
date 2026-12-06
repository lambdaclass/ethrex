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
//! - AVX 32-byte vector stores (`store_u256`) on `SHL`/`SHR`/`SAR` to avoid store-to-load
//!   forwarding stalls.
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
    constants::{STACK_LIMIT, WORD_SIZE_IN_BYTES_USIZE},
    errors::{ContextResult, ExceptionalHalt, InternalError, OpcodeResult, VMError},
    gas_cost,
    memory::{CallData, calculate_memory_size},
    opcode_handlers::{
        arithmetic::{sign_extend, wrapping_mul},
        bitwise_comparison::{shift_left, shift_right},
    },
    utils::{size_offset_to_usize, u256_to_usize},
    vm::VM,
};
use ethrex_common::{
    U256,
    types::{BYTECODE_PADDING, Fork},
    utils::u256_from_big_endian_const,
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

/// Guaranteed tail-call jump to a validated `JUMPDEST` at `$dest`, fusing `JUMPDEST` (1 gas) and
/// checkpointing deferred gas debt on every taken jump edge.
///
/// When `CHECK_CANCEL` is true:
/// - Polls cancellation at most once (when `pre_gas >= $jump_cost`).
/// - Refreshes `Memory::cached_base` if the callback returns `false`.
/// - If `pre_gas == $jump_cost` (0 gas left for the landing `JUMPDEST`), halts directly with
///   `OutOfGas` without re-executing the jump or polling cancellation a second time.
macro_rules! jump_valid_dest {
    (
        $check_cancel:expr,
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
        let pre_gas: i64 = $pre_gas;
        if $check_cancel {
            if pre_gas >= $jump_cost {
                if check_cancelled_cold($vm) {
                    become op_cancelled(
                        $vm, $code_ptr, $cur_ip, pre_gas, $pre_sp, $stack_end, $table,
                    )
                }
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
        } else {
            let gas_after_dest = pre_gas - ($jump_cost + 1);
            if gas_after_dest >= 0 {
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

#[inline(always)]
unsafe fn slot_ptr(stack_end: *mut U256, byte_off: isize) -> *mut U256 {
    unsafe { stack_end.byte_offset(byte_off) }
}

#[inline(always)]
fn store_u64(slot: &mut U256, val: u64) {
    slot.0[0] = val;
    slot.0[1] = 0;
    slot.0[2] = 0;
    slot.0[3] = 0;
}

/// Writes a full 256-bit word with a single 32-byte store on AVX targets to avoid
/// narrow-store-to-wide-load forwarding stalls before subsequent vector stack reads.
#[inline(always)]
fn store_u256(slot: &mut U256, value: U256) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx"))]
    unsafe {
        use core::arch::x86_64::{_mm256_set_epi64x, _mm256_storeu_si256};
        const { assert!(core::mem::size_of::<U256>() == 32) };
        _mm256_storeu_si256(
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
        *slot = value;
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

/// Zero-call calldata word load: returns `Some(word)` for an in-bounds 32-byte word or past-end
/// zero word, and `None` on a partial tail read (`0 < tail.len() < 32`) so `op_calldataload`
/// stays prologue-free and never emits a `memcpy` call.
#[inline(always)]
fn try_load_calldata_word_fast(bytes: &[u8], offset: usize) -> Option<U256> {
    if let Some(tail) = bytes.get(offset..) {
        tail.first_chunk::<32>()
            .map(|chunk| u256_from_big_endian_const(*chunk))
    } else {
        Some(U256::zero())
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

/// Polls cooperative cancellation and refreshes `Memory::cached_base` when continuing, in case a
/// user callback interacted with a cloned `Memory` buffer.
#[cold]
#[inline(never)]
unsafe fn check_cancelled_cold(vm: *mut VM<'_>) -> bool {
    let cancelled = unsafe { (*addr_of!((*vm).cancel_check)).is_some_and(|check| check()) };
    if !cancelled {
        unsafe { (*addr_of_mut!((*vm).current_call_frame.memory)).refresh_cached_base() };
    }
    cancelled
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
extern "rust-preserve-none" fn op_cancelled(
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
    TcoExit::Cancelled
}

// ============================================================================
// Arithmetic / Comparison / Bitwise Handlers
// ============================================================================

/// Cheap fixed-cost binary op using branchless deferred gas.
macro_rules! def_binop_u256 {
    ($name:ident, $gas:expr, |$lhs:ident, $rhs:ident| $body:block) => {
        extern "rust-preserve-none" fn $name(
            vm: *mut VM<'_>,
            code_ptr: *const u8,
            ip: *const u8,
            gas_rem: i64,
            sp_bytes: isize,
            stack_end: *mut U256,
            table: *const TcoHandler,
        ) -> TcoExit {
            if sp_bytes < -WORD_BYTES {
                let new_gas = gas_rem - $gas;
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

/// Expensive binary op (division/modulo) that checkpoints gas before computing so underfunded
/// calls never run heavy math while in gas debt.
macro_rules! def_binop_u256_checked_gas {
    ($name:ident, $gas:expr, |$lhs:ident, $rhs:ident| $body:block) => {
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
    *rhs = add_u256(lhs, *rhs);
});
def_binop_u256!(op_mul, gas_cost::MUL as i64, |lhs, rhs| {
    *rhs = wrapping_mul(&lhs, rhs);
});
def_binop_u256!(op_sub, gas_cost::SUB as i64, |lhs, rhs| {
    *rhs = sub_u256(lhs, *rhs);
});
def_binop_u256_checked_gas!(op_div, gas_cost::DIV as i64, |lhs, rhs| {
    *rhs = u256_div::div(lhs, *rhs);
});
def_binop_u256_checked_gas!(op_sdiv, gas_cost::SDIV as i64, |lhs, slot| {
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
});
def_binop_u256_checked_gas!(op_mod, gas_cost::MOD as i64, |lhs, rhs| {
    *rhs = u256_div::rem(lhs, *rhs);
});
def_binop_u256_checked_gas!(op_smod, gas_cost::SMOD as i64, |lhs, slot| {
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
});
def_binop_u256!(op_signextend, gas_cost::SIGNEXTEND as i64, |index, slot| {
    *slot = sign_extend(index, *slot);
});
def_binop_u256!(op_lt, gas_cost::LT as i64, |lhs, rhs| {
    store_u64(rhs, u64::from(lhs < *rhs));
});
def_binop_u256!(op_gt, gas_cost::GT as i64, |lhs, rhs| {
    store_u64(rhs, u64::from(lhs > *rhs));
});
def_binop_u256!(op_slt, gas_cost::SLT as i64, |lhs, slot| {
    let rhs = *slot;
    let res = match (lhs.bit(255), rhs.bit(255)) {
        (false, true) => 0,
        (true, false) => 1,
        _ => u64::from(lhs < rhs),
    };
    store_u64(slot, res);
});
def_binop_u256!(op_sgt, gas_cost::SGT as i64, |lhs, slot| {
    let rhs = *slot;
    let res = match (lhs.bit(255), rhs.bit(255)) {
        (false, true) => 1,
        (true, false) => 0,
        _ => u64::from(lhs > rhs),
    };
    store_u64(slot, res);
});
def_binop_u256!(op_eq, gas_cost::EQ as i64, |lhs, rhs| {
    store_u64(rhs, u64::from(lhs == *rhs));
});
def_binop_u256!(op_and, gas_cost::AND as i64, |lhs, rhs| {
    *rhs = lhs & *rhs;
});
def_binop_u256!(op_or, gas_cost::OR as i64, |lhs, rhs| {
    *rhs = lhs | *rhs;
});
def_binop_u256!(op_xor, gas_cost::XOR as i64, |lhs, rhs| {
    *rhs = lhs ^ *rhs;
});
def_binop_u256!(op_byte, gas_cost::BYTE as i64, |index, slot| {
    let byte_val: u64 = if (index.0[1] | index.0[2] | index.0[3]) == 0 && index.0[0] < 32 {
        let idx = index.0[0] as usize;
        let le_byte = 31 - idx;
        let limb = slot.0[le_byte >> 3];
        (limb >> ((le_byte & 7) << 3)) & 0xff
    } else {
        0
    };
    store_u64(slot, byte_val);
});
def_binop_u256!(op_shl, gas_cost::SHL as i64, |shift_amount, slot| {
    let res = match u8::try_from(shift_amount) {
        Ok(s) => shift_left(slot, s),
        Err(_) => U256::zero(),
    };
    store_u256(slot, res);
});
def_binop_u256!(op_shr, gas_cost::SHR as i64, |shift_amount, slot| {
    let res = match u8::try_from(shift_amount) {
        Ok(s) => shift_right(slot, s, 0),
        Err(_) => U256::zero(),
    };
    store_u256(slot, res);
});
def_binop_u256!(op_sar, gas_cost::SAR as i64, |shift_amount, slot| {
    let fill = 0u64.wrapping_sub(slot.0[3] >> 63);
    let res = match u8::try_from(shift_amount) {
        Ok(s) => shift_right(slot, s, fill),
        Err(_) => U256([fill; 4]),
    };
    store_u256(slot, res);
});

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
            let out = &mut *slot_ptr(stack_end, new_sp);
            let modulus = *out;
            if modulus.is_zero() || multiplicand.is_zero() || multiplier.is_zero() {
                store_u64(out, 0);
            } else {
                let a_bytes = multiplicand.to_big_endian();
                let b_bytes = multiplier.to_big_endian();
                let m_bytes = modulus.to_big_endian();
                let result_bytes =
                    (*addr_of!((*vm).crypto)).mulmod256(&a_bytes, &b_bytes, &m_bytes);
                // Reacquire cached_base in case a custom Crypto implementation interacted with a
                // cloned Memory buffer.
                (*addr_of_mut!((*vm).current_call_frame.memory)).refresh_cached_base();
                *out = U256::from_big_endian(&result_bytes);
            }
            dispatch_next!(vm, code_ptr, ip, new_gas, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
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
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            *top = !*top;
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
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            store_u64(top, u64::from(top.leading_zeros()));
            dispatch_next!(vm, code_ptr, ip, gas_rem - 5, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_iszero<const CHECK_CANCEL: bool>(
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
            // Superinstruction: ISZERO + PUSH1/PUSH2 + JUMPI (+ JUMPDEST fusion on taken jump).
            // Under cooperative cancellation (non-consensus speculative prewarmer abort), this
            // preserves identical Ok(Halt)/Err(Cancelled) outcomes at every gas boundary, though
            // discarded frame state after Err(Cancelled) may differ from `run_dispatch_fast` when
            // `run_dispatch_fast` absorbs ISZERO into a preceding basic block.
            if sp_bytes > -STACK_BYTES {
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
                    } else if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm)
                    {
                        jump_valid_dest!(
                            CHECK_CANCEL,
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
                    } else if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm)
                    {
                        jump_valid_dest!(
                            CHECK_CANCEL,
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
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            store_u64(top, u64::from(top.is_zero()));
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
            *slot_ptr(stack_end, new_sp) = u256_from_20_be(&addr);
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
            *slot_ptr(stack_end, new_sp) = u256_from_20_be(&addr);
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
            *slot_ptr(stack_end, new_sp) = u256_from_20_be(&addr);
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
            *slot_ptr(stack_end, new_sp) = *addr_of!((*vm).current_call_frame.msg_value);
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
    if sp_bytes < 0 {
        unsafe {
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            let Some(bytes) = (*addr_of!((*vm).current_call_frame.calldata)).try_as_slice() else {
                bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
            };
            if let Ok(offset) = usize::try_from(*top) {
                if let Some(val) = try_load_calldata_word_fast(bytes, offset) {
                    *top = val;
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), len);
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), len);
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
            *slot_ptr(stack_end, new_sp) = *addr_of!((*vm).env.gas_price);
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), len);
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
        if sp_bytes > -STACK_BYTES && (*addr_of!((*vm).db.tx_reads)).is_none() {
            let new_sp = sp_bytes - WORD_BYTES;
            let addr = (*addr_of!((*vm).env.coinbase)).0;
            *slot_ptr(stack_end, new_sp) = u256_from_20_be(&addr);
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
        if sp_bytes > -STACK_BYTES && (*addr_of!((*vm).db.tx_reads)).is_none() {
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64(
                &mut *slot_ptr(stack_end, new_sp),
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
            store_u64(
                &mut *slot_ptr(stack_end, new_sp),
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
            && (*addr_of!((*vm).db.tx_reads)).is_none()
            && let Some(prev_randao) = *addr_of!((*vm).env.prev_randao)
        {
            let new_sp = sp_bytes - WORD_BYTES;
            *slot_ptr(stack_end, new_sp) = u256_from_big_endian_const(prev_randao.0);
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
        if sp_bytes > -STACK_BYTES && (*addr_of!((*vm).db.tx_reads)).is_none() {
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64(
                &mut *slot_ptr(stack_end, new_sp),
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
            *slot_ptr(stack_end, new_sp) = *addr_of!((*vm).env.chain_id);
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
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
            *slot_ptr(stack_end, new_sp) = *addr_of!((*vm).env.base_fee_per_gas);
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
            *slot_ptr(stack_end, new_sp) = *addr_of!((*vm).env.base_blob_fee_per_gas);
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// Stack / Memory / Copy / Control-Flow Handlers
// ============================================================================

extern "rust-preserve-none" fn op_pop(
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
            dispatch_next!(
                vm,
                code_ptr,
                ip,
                gas_rem - 2,
                sp_bytes + WORD_BYTES,
                stack_end,
                table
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
            let mem_len = mem.len() as u64;
            let off = top.0[0];
            if (top.0[1] | top.0[2] | top.0[3]) == 0
                && off <= u64::from(u32::MAX)
                && mem_len.checked_sub(32).is_some_and(|last| off <= last)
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
            let mem_len = mem.len() as u64;
            let off = offset_u256.0[0];
            if (offset_u256.0[1] | offset_u256.0[2] | offset_u256.0[3]) == 0
                && off <= u64::from(u32::MAX)
                && mem_len.checked_sub(32).is_some_and(|last| off <= last)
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
            if (offset_u256.0[1] | offset_u256.0[2] | offset_u256.0[3]) == 0
                && off <= u64::from(u32::MAX)
                && off < mem.len() as u64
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
            // Fast-path only owned calldata (strictly separate allocation); delegate CallerMemory
            // to canonical Memory::store_calldata which copies within the shared buffer safely.
            if let CallData::Owned(src) = &*addr_of!((*vm).current_call_frame.calldata)
                && let Ok((len, dst)) = size_offset_to_usize(len_u256, dst_u256)
            {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if dst.checked_add(len).is_some_and(|e| e <= mem.len()) {
                    let words = len.div_ceil(32) as i64;
                    let new_gas = gas_rem - (3 + 3 * words);
                    if new_gas >= 0 {
                        let src_offset = u256_to_usize(src_u256).unwrap_or(usize::MAX);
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
                        }
                    }
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_jump<const CHECK_CANCEL: bool>(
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
                if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(dest) {
                    jump_valid_dest!(
                        CHECK_CANCEL,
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

extern "rust-preserve-none" fn op_jumpi<const CHECK_CANCEL: bool>(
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
                if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(dest) {
                    jump_valid_dest!(
                        CHECK_CANCEL,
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), cur_pc);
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), len);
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), new_gas as u64);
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

extern "rust-preserve-none" fn op_push0(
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), 0);
            dispatch_next!(vm, code_ptr, ip, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_push1<const CHECK_CANCEL: bool>(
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
                        *slot_ptr(stack_end, new_sp) = mem.load_word_cached(imm);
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
                0x56 if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm) => {
                    jump_valid_dest!(
                        CHECK_CANCEL,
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
                0x57 if sp_bytes < 0 => {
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
                    } else if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm)
                    {
                        jump_valid_dest!(
                            CHECK_CANCEL,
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), imm as u64);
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

extern "rust-preserve-none" fn op_push2<const CHECK_CANCEL: bool>(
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
                0x56 if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm) => {
                    jump_valid_dest!(
                        CHECK_CANCEL,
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
                0x57 if sp_bytes < 0 => {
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
                    } else if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm)
                    {
                        jump_valid_dest!(
                            CHECK_CANCEL,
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
            store_u64(&mut *slot_ptr(stack_end, new_sp), imm as u64);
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
            let slot = &mut *slot_ptr(stack_end, new_sp);
            if N <= 8 {
                let mut v = 0u64;
                for i in 0..N {
                    v = (v << 8) | u64::from(*ip.add(i));
                }
                store_u64(slot, v);
            } else if N == 32 {
                let raw = ip.cast::<[u8; 32]>().read_unaligned();
                *slot = u256_from_big_endian_const(raw);
            } else {
                let mut buf = [0u8; 32];
                core::ptr::copy_nonoverlapping(ip, buf.as_mut_ptr().add(32 - N), N);
                *slot = u256_from_big_endian_const(buf);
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

extern "rust-preserve-none" fn op_dup<const DEPTH: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    let depth_bytes = (DEPTH as isize) * WORD_BYTES;
    if sp_bytes > -STACK_BYTES && sp_bytes < -depth_bytes {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let val = *slot_ptr(stack_end, sp_bytes + depth_bytes);
            *slot_ptr(stack_end, new_sp) = val;
            dispatch_next!(vm, code_ptr, ip, gas_rem - 3, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_swap1(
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
            let next_op = *ip;
            // SWAP1 + POP fusion (avoids writing the discarded slot and saves one dispatch).
            if next_op == 0x50 {
                let top = *slot_ptr(stack_end, sp_bytes);
                let new_sp = sp_bytes + WORD_BYTES;
                *slot_ptr(stack_end, new_sp) = top;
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
            core::ptr::swap(
                slot_ptr(stack_end, sp_bytes),
                slot_ptr(stack_end, sp_bytes + WORD_BYTES),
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

extern "rust-preserve-none" fn op_swap<const DEPTH: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    ip: *const u8,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    let depth_bytes = (DEPTH as isize) * WORD_BYTES;
    if sp_bytes < -depth_bytes {
        unsafe {
            core::ptr::swap(
                slot_ptr(stack_end, sp_bytes),
                slot_ptr(stack_end, sp_bytes + depth_bytes),
            );
            dispatch_next!(vm, code_ptr, ip, gas_rem - 3, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, ip, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// Compact 2 KiB Fork-Specialized Dispatch Tables (256 entries)
// ============================================================================

const fn build_table<const FORK_TIER: u8, const CHECK_CANCEL: bool>() -> [TcoHandler; 256] {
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
    t[0x0B] = TcoHandler(op_signextend);
    t[0x10] = TcoHandler(op_lt);
    t[0x11] = TcoHandler(op_gt);
    t[0x12] = TcoHandler(op_slt);
    t[0x13] = TcoHandler(op_sgt);
    t[0x14] = TcoHandler(op_eq);
    t[0x15] = TcoHandler(op_iszero::<CHECK_CANCEL>);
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

    t[0x30] = TcoHandler(op_address);
    t[0x32] = TcoHandler(op_origin);
    t[0x33] = TcoHandler(op_caller);
    t[0x34] = TcoHandler(op_callvalue);
    t[0x35] = TcoHandler(op_calldataload);
    t[0x36] = TcoHandler(op_calldatasize);
    t[0x37] = TcoHandler(op_calldatacopy);
    t[0x38] = TcoHandler(op_codesize);
    t[0x39] = TcoHandler(op_codecopy);
    t[0x3A] = TcoHandler(op_gasprice);
    t[0x3D] = TcoHandler(op_returndatasize);
    t[0x3E] = TcoHandler(op_returndatacopy);

    t[0x41] = TcoHandler(op_coinbase);
    t[0x42] = TcoHandler(op_timestamp);
    t[0x43] = TcoHandler(op_number);
    t[0x44] = TcoHandler(op_prevrandao);
    t[0x45] = TcoHandler(op_gaslimit);
    t[0x46] = TcoHandler(op_chainid);
    t[0x48] = TcoHandler(op_basefee);
    if FORK_TIER >= FORK_CANCUN {
        t[0x4A] = TcoHandler(op_blobbasefee);
    }

    t[0x50] = TcoHandler(op_pop);
    t[0x51] = TcoHandler(op_mload);
    t[0x52] = TcoHandler(op_mstore);
    t[0x53] = TcoHandler(op_mstore8);
    t[0x56] = TcoHandler(op_jump::<CHECK_CANCEL>);
    t[0x57] = TcoHandler(op_jumpi::<CHECK_CANCEL>);
    t[0x58] = TcoHandler(op_pc);
    t[0x59] = TcoHandler(op_msize);
    t[0x5A] = TcoHandler(op_gas);
    t[0x5B] = TcoHandler(op_jumpdest);
    if FORK_TIER >= FORK_CANCUN {
        t[0x5E] = TcoHandler(op_mcopy);
    }
    t[0x5F] = TcoHandler(op_push0);

    t[0x60] = TcoHandler(op_push1::<CHECK_CANCEL>);
    t[0x61] = TcoHandler(op_push2::<CHECK_CANCEL>);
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

    t[0x80] = TcoHandler(op_dup::<0>);
    t[0x81] = TcoHandler(op_dup::<1>);
    t[0x82] = TcoHandler(op_dup::<2>);
    t[0x83] = TcoHandler(op_dup::<3>);
    t[0x84] = TcoHandler(op_dup::<4>);
    t[0x85] = TcoHandler(op_dup::<5>);
    t[0x86] = TcoHandler(op_dup::<6>);
    t[0x87] = TcoHandler(op_dup::<7>);
    t[0x88] = TcoHandler(op_dup::<8>);
    t[0x89] = TcoHandler(op_dup::<9>);
    t[0x8A] = TcoHandler(op_dup::<10>);
    t[0x8B] = TcoHandler(op_dup::<11>);
    t[0x8C] = TcoHandler(op_dup::<12>);
    t[0x8D] = TcoHandler(op_dup::<13>);
    t[0x8E] = TcoHandler(op_dup::<14>);
    t[0x8F] = TcoHandler(op_dup::<15>);

    t[0x90] = TcoHandler(op_swap1);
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

    t
}

static TCO_TABLE_SHANGHAI: [TcoHandler; 256] = build_table::<FORK_SHANGHAI, false>();
static TCO_TABLE_CANCUN: [TcoHandler; 256] = build_table::<FORK_CANCUN, false>();
static TCO_TABLE_OSAKA: [TcoHandler; 256] = build_table::<FORK_OSAKA, false>();
static TCO_TABLE_SHANGHAI_CANCEL: [TcoHandler; 256] = build_table::<FORK_SHANGHAI, true>();
static TCO_TABLE_CANCUN_CANCEL: [TcoHandler; 256] = build_table::<FORK_CANCUN, true>();
static TCO_TABLE_OSAKA_CANCEL: [TcoHandler; 256] = build_table::<FORK_OSAKA, true>();

#[inline(always)]
fn select_tco_table(fork: Fork, check_cancel: bool) -> *const TcoHandler {
    match (fork >= Fork::Osaka, fork >= Fork::Cancun, check_cancel) {
        (true, _, false) => TCO_TABLE_OSAKA.as_ptr(),
        (true, _, true) => TCO_TABLE_OSAKA_CANCEL.as_ptr(),
        (false, true, false) => TCO_TABLE_CANCUN.as_ptr(),
        (false, true, true) => TCO_TABLE_CANCUN_CANCEL.as_ptr(),
        (false, false, false) => TCO_TABLE_SHANGHAI.as_ptr(),
        (false, false, true) => TCO_TABLE_SHANGHAI_CANCEL.as_ptr(),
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
        let tco_table = select_tco_table(self.env.config.fork, self.cancel_check.is_some());

        loop {
            // Reacquire direct memory base pointer before entering TCO (a child call or slow op
            // may have reallocated the shared backing Vec<u8>).
            self.current_call_frame.memory.refresh_cached_base();

            let vm_ptr: *mut VM<'_> = self;
            let exit = unsafe {
                let frame_ptr = addr_of_mut!((*vm_ptr).current_call_frame);
                let pc = (*frame_ptr).pc;
                let sp = (*frame_ptr).stack.offset;
                let sp_bytes = ((sp as isize) - (STACK_LIMIT as isize)) * WORD_BYTES;
                let gas_rem = (*frame_ptr).gas_remaining;
                let code_ptr = (*addr_of!((*frame_ptr).bytecode)).dispatch_buf().as_ptr();
                let stack_end = (*addr_of_mut!((*frame_ptr).stack.values))
                    .as_mut_ptr()
                    .add(STACK_LIMIT);
                let first_op = *code_ptr.add(pc);
                let first_ip = code_ptr.add(pc.wrapping_add(1));
                let handler = *tco_table.add(usize::from(first_op));
                (handler.0)(
                    vm_ptr, code_ptr, first_ip, gas_rem, sp_bytes, stack_end, tco_table,
                )
            };

            let op_result = match exit {
                TcoExit::Cancelled => {
                    return Err(VMError::from(InternalError::Custom(
                        "execution cancelled".to_string(),
                    )));
                }
                TcoExit::Stop => OpcodeResult::Halt,
                TcoExit::OutOfGas => {
                    let _ = error.set(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas));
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
            &NativeCrypto,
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
            &NativeCrypto,
            None,
        )
        .unwrap();
        vm_ref.opcode_tracer.active = true;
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
}
