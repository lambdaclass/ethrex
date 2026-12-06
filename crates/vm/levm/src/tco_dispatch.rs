//! Pure-Rust tail-call threaded EVM interpreter (`extern "rust-preserve-none"` + `become`).
//!
//! Compiled under the `nightly-tco` feature (enabled by default on supported native targets:
//! `x86_64` / `aarch64`, non-`zkvm`, without `perf_opcode_timings`; disable via
//! `--no-default-features`) and entered on the fast path
//! (`!TRACED && !VALIDATING && !debug_enabled && fork >= Shanghai`).
//!
//! Each hot EVM opcode is compiled as a standalone `extern "rust-preserve-none"` function
//! receiving the hot VM state (`vm`, `code_ptr`, `pc`, `gas_rem`, `sp_bytes`, `stack_end`,
//! `table`) directly in registers and terminating in an explicit guaranteed tail call (`become`)
//! to the next handler.
//!
//! Key microarchitectural properties:
//! - **Per-opcode indirect branch site**: each handler ends in its own `jmp *%reg`, giving the
//!   CPU BTB independent branch-target history per opcode instead of aliasing on one central switch.
//! - **Zero-spill hot handlers**: `extern "rust-preserve-none"` eliminates callee-saved
//!   push/pop prologues and keeps all 7 hot state values live in registers (leaving `%rcx` free
//!   as a scratch/shift-count register on x86_64).
//! - **Byte-indexed stack pointer (`sp_bytes` relative to `stack_end`)**: `sp_bytes` runs in
//!   `[-32768..=0]` in 32-byte steps (`0` = empty, `-32` = 1 item, `-32768` = full). Stack
//!   indexing is direct `(%stack_end, %sp_bytes, 1)` with zero `shl $5` scaling instructions,
//!   and underflow checks compile to a single sign/immediate compare.
//! - **Cold sync point (`op_cold_sync`)**: stateful, fork-gated (`CLZ`, `DUPN/SWAPN/EXCHANGE`),
//!   or erroring opcodes tail-call `op_cold_sync`, which spills `(pc, sp, gas_rem)` to
//!   `VM::current_call_frame` and returns to the outer driver loop where LEVM's canonical
//!   `opcode_table`, error handlers, and call-frame push/pop logic execute identically to
//!   `run_dispatch_fast`.

#![expect(
    unsafe_code,
    reason = "tail-call dispatch uses raw pointers to pinned stack/bytecode buffers verified before every access"
)]
#![expect(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing,
    reason = "gas, stack bounds, padded bytecode, and 256-entry table indices are checked before every op"
)]

use crate::{
    constants::STACK_LIMIT,
    errors::{ContextResult, InternalError, OpcodeResult, VMError},
    gas_cost,
    memory::CallData,
    opcode_handlers::{
        arithmetic::wrapping_mul,
        bitwise_comparison::{shift_left, shift_right, store_u64},
    },
    vm::VM,
};
use core::ptr::{addr_of, addr_of_mut};
use ethrex_common::{U256, types::BYTECODE_PADDING, utils::u256_from_big_endian_const};
use ethrex_crypto::u256_div;
use std::cell::OnceCell;

/// Size of one EVM stack slot in bytes (`32`).
const WORD_BYTES: isize = core::mem::size_of::<U256>() as isize;
/// Total byte capacity of the 1024-slot EVM stack (`32_768`).
const STACK_BYTES: isize = (STACK_LIMIT as isize) * WORD_BYTES;

/// Compact exit status returned by the tail-call interpreter chain to the outer driver loop.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TcoExit {
    Stop = 0,
    Cancelled = 1,
    SlowOp = 2,
}

/// Tail-call opcode handler entry in the 256-entry dispatch table.
///
/// Seven hot values are pinned in `rust-preserve-none` registers (leaving `%rcx` free as a
/// scratch/shift-count register on x86_64):
/// - `vm`: pointer to the active [`VM`]
/// - `code_ptr`: pointer to padded raw bytecode (`frame.bytecode.dispatch_buf()`)
/// - `pc`: pre-incremented program counter (`pc_of_current_op + 1`)
/// - `gas_rem`: remaining gas in the active frame
/// - `sp_bytes`: negative byte offset from `stack_end` (`-32768..=0`, `0` = empty)
/// - `stack_end`: one-past-the-end pointer `&mut frame.stack.values[STACK_LIMIT]`
/// - `table`: pointer to the 256-entry [`TcoHandler`] table
#[repr(transparent)]
#[derive(Copy, Clone)]
struct TcoHandler(
    extern "rust-preserve-none" fn(
        vm: *mut VM<'_>,
        code_ptr: *const u8,
        pc: usize,
        gas_rem: i64,
        sp_bytes: isize,
        stack_end: *mut U256,
        table: *const TcoHandler,
    ) -> TcoExit,
);

/// Guaranteed tail-call dispatch to the opcode at `$pc`.
macro_rules! dispatch_next {
    ($vm:expr, $code_ptr:expr, $pc:expr, $gas_rem:expr, $sp_bytes:expr, $stack_end:expr, $table:expr) => {{
        let next_pc_base: usize = $pc;
        let next_op = *$code_ptr.add(next_pc_base);
        let next_pc = next_pc_base.wrapping_add(1);
        let next_handler = *$table.add(usize::from(next_op));
        become (next_handler.0)(
            $vm, $code_ptr, next_pc, $gas_rem, $sp_bytes, $stack_end, $table,
        )
    }};
}

/// Guaranteed tail-call bailout to `op_cold_sync` (spills register state and runs canonical handler).
macro_rules! bail_cold {
    ($vm:expr, $code_ptr:expr, $pc:expr, $gas_rem:expr, $sp_bytes:expr, $stack_end:expr, $table:expr) => {{ become op_cold_sync($vm, $code_ptr, $pc, $gas_rem, $sp_bytes, $stack_end, $table) }};
}

/// Guaranteed tail-call jump to a validated JUMPDEST `dest` after charging the jump's own gas.
/// Fuses `JUMPDEST` (1 gas) when `gas_after_jump >= 1`; at the exact 0-gas boundary dispatches
/// to `op_jumpdest` so `JUMPDEST` faults `OutOfGas` with identical frame state to `run_dispatch_fast`.
macro_rules! jump_valid_dest {
    ($vm:expr, $code_ptr:expr, $dest:expr, $gas_after_jump:expr, $sp_bytes:expr, $stack_end:expr, $table:expr) => {{
        let dest_next_pc: usize = ($dest).wrapping_add(1);
        let gas_after: i64 = $gas_after_jump;
        if gas_after >= 1 {
            dispatch_next!(
                $vm,
                $code_ptr,
                dest_next_pc,
                gas_after - 1,
                $sp_bytes,
                $stack_end,
                $table
            )
        } else {
            become op_jumpdest(
                $vm,
                $code_ptr,
                dest_next_pc,
                gas_after,
                $sp_bytes,
                $stack_end,
                $table,
            )
        }
    }};
}

/// Returns a mutable pointer to the stack slot at byte offset `byte_off` from `stack_end`.
#[inline(always)]
unsafe fn slot_ptr(stack_end: *mut U256, byte_off: isize) -> *mut U256 {
    unsafe { stack_end.byte_offset(byte_off) }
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

#[inline(always)]
unsafe fn spill_regs(vm: *mut VM<'_>, pc: usize, gas_rem: i64, sp_bytes: isize) {
    unsafe {
        let frame_ptr = addr_of_mut!((*vm).current_call_frame);
        (*frame_ptr).pc = pc;
        (*frame_ptr).stack.offset = ((sp_bytes + STACK_BYTES) >> 5) as usize;
        (*frame_ptr).gas_remaining = gas_rem;
    }
}

#[cold]
#[inline(never)]
unsafe fn check_cancelled_cold(vm: *mut VM<'_>) -> bool {
    unsafe { (*addr_of!((*vm).cancel_check)).is_some_and(|check| check()) }
}

// ============================================================================
// Exit / Sync Handlers
// ============================================================================

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_stop(
    vm: *mut VM<'_>,
    _code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    _stack_end: *mut U256,
    _table: *const TcoHandler,
) -> TcoExit {
    unsafe { spill_regs(vm, pc, gas_rem, sp_bytes) };
    TcoExit::Stop
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_cold_sync(
    vm: *mut VM<'_>,
    _code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    _stack_end: *mut U256,
    _table: *const TcoHandler,
) -> TcoExit {
    unsafe { spill_regs(vm, pc, gas_rem, sp_bytes) };
    TcoExit::SlowOp
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn op_cancelled(
    vm: *mut VM<'_>,
    _code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    _stack_end: *mut U256,
    _table: *const TcoHandler,
) -> TcoExit {
    unsafe { spill_regs(vm, pc, gas_rem, sp_bytes) };
    TcoExit::Cancelled
}

// ============================================================================
// Binary & Ternary Arithmetic / Comparison / Bitwise / Shift Handlers
// ============================================================================

macro_rules! def_binop_u256 {
    ($name:ident, $gas:expr, |$lhs:ident, $rhs:ident| $body:block) => {
        extern "rust-preserve-none" fn $name(
            vm: *mut VM<'_>,
            code_ptr: *const u8,
            pc: usize,
            gas_rem: i64,
            sp_bytes: isize,
            stack_end: *mut U256,
            table: *const TcoHandler,
        ) -> TcoExit {
            if gas_rem >= $gas && sp_bytes < -WORD_BYTES {
                let new_gas = gas_rem - $gas;
                let new_sp = sp_bytes + WORD_BYTES;
                unsafe {
                    let $lhs = *slot_ptr(stack_end, sp_bytes);
                    let $rhs = &mut *slot_ptr(stack_end, new_sp);
                    $body
                    dispatch_next!(vm, code_ptr, pc, new_gas, new_sp, stack_end, table)
                }
            } else {
                bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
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

def_binop_u256!(op_div, gas_cost::DIV as i64, |lhs, rhs| {
    *rhs = u256_div::div(lhs, *rhs);
});

def_binop_u256!(op_sdiv, gas_cost::SDIV as i64, |lhs, slot| {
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

def_binop_u256!(op_mod, gas_cost::MOD as i64, |lhs, rhs| {
    *rhs = u256_div::rem(lhs, *rhs);
});

def_binop_u256!(op_smod, gas_cost::SMOD as i64, |lhs, slot| {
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

def_binop_u256!(op_lt, 3, |lhs, rhs| {
    store_u64(rhs, u64::from(lhs < *rhs));
});

def_binop_u256!(op_gt, 3, |lhs, rhs| {
    store_u64(rhs, u64::from(lhs > *rhs));
});

def_binop_u256!(op_slt, 3, |lhs, slot| {
    let rhs = *slot;
    let res = match (lhs.bit(255), rhs.bit(255)) {
        (false, true) => 0,
        (true, false) => 1,
        _ => u64::from(lhs < rhs),
    };
    store_u64(slot, res);
});

def_binop_u256!(op_sgt, 3, |lhs, slot| {
    let rhs = *slot;
    let res = match (lhs.bit(255), rhs.bit(255)) {
        (false, true) => 1,
        (true, false) => 0,
        _ => u64::from(lhs > rhs),
    };
    store_u64(slot, res);
});

def_binop_u256!(op_eq, 3, |lhs, rhs| {
    store_u64(rhs, u64::from(lhs == *rhs));
});

def_binop_u256!(op_and, 3, |lhs, rhs| {
    *rhs = lhs & *rhs;
});

def_binop_u256!(op_or, 3, |lhs, rhs| {
    *rhs = lhs | *rhs;
});

def_binop_u256!(op_xor, 3, |lhs, rhs| {
    *rhs = lhs ^ *rhs;
});

def_binop_u256!(op_byte, 3, |index, slot| {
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

def_binop_u256!(op_shl, 3, |shift_amount, slot| {
    *slot = match u8::try_from(shift_amount) {
        Ok(s) => shift_left(slot, s),
        Err(_) => U256::zero(),
    };
});

def_binop_u256!(op_shr, 3, |shift_amount, slot| {
    *slot = match u8::try_from(shift_amount) {
        Ok(s) => shift_right(slot, s, 0),
        Err(_) => U256::zero(),
    };
});

def_binop_u256!(op_sar, 3, |shift_amount, slot| {
    let fill = 0u64.wrapping_sub(slot.0[3] >> 63);
    *slot = match u8::try_from(shift_amount) {
        Ok(s) => shift_right(slot, s, fill),
        Err(_) => U256([fill; 4]),
    };
});

extern "rust-preserve-none" fn op_addmod(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::ADDMOD as i64;
    if gas_rem >= COST && sp_bytes < -(2 * WORD_BYTES) {
        let new_gas = gas_rem - COST;
        let new_sp = sp_bytes + 2 * WORD_BYTES;
        unsafe {
            let lhs = *slot_ptr(stack_end, sp_bytes);
            let rhs = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
            let out = &mut *slot_ptr(stack_end, new_sp);
            *out = u256_div::add_mod(lhs, rhs, *out);
            dispatch_next!(vm, code_ptr, pc, new_gas, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_mulmod(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const COST: i64 = gas_cost::MULMOD as i64;
    if gas_rem >= COST && sp_bytes < -(2 * WORD_BYTES) {
        let new_gas = gas_rem - COST;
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
                *out = U256::from_big_endian(&result_bytes);
            }
            dispatch_next!(vm, code_ptr, pc, new_gas, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_not(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 3 && sp_bytes < 0 {
        let new_gas = gas_rem - 3;
        unsafe {
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            top.0[0] = !top.0[0];
            top.0[1] = !top.0[1];
            top.0[2] = !top.0[2];
            top.0[3] = !top.0[3];
            dispatch_next!(vm, code_ptr, pc, new_gas, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_iszero<const CHECK_CANCEL: bool>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 3 && sp_bytes < 0 {
        unsafe {
            // Superinstruction: ISZERO + PUSH1/PUSH2 + JUMPI (+ JUMPDEST fusion on taken jump).
            // Under cooperative cancellation (non-consensus speculative prewarmer abort), this
            // preserves identical Ok(Halt)/Err(Cancelled) outcomes at every gas boundary, though
            // discarded frame state after Err(Cancelled) may differ from `run_dispatch_fast` when
            // `run_dispatch_fast` absorbs ISZERO into a preceding basic block.
            if gas_rem >= 16 && sp_bytes > -STACK_BYTES {
                let next_op = *code_ptr.add(pc);
                if next_op == 0x61 && *code_ptr.add(pc + 3) == 0x57 {
                    let imm =
                        ((*code_ptr.add(pc + 1) as usize) << 8) | (*code_ptr.add(pc + 2) as usize);
                    let cond_zero = (*slot_ptr(stack_end, sp_bytes)).is_zero();
                    if !cond_zero {
                        dispatch_next!(
                            vm,
                            code_ptr,
                            pc.wrapping_add(4),
                            gas_rem - 16,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    } else if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm)
                    {
                        if CHECK_CANCEL && check_cancelled_cold(vm) {
                            become op_cancelled(
                                vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table,
                            )
                        }
                        jump_valid_dest!(
                            vm,
                            code_ptr,
                            imm,
                            gas_rem - 16,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                } else if next_op == 0x60 && *code_ptr.add(pc + 2) == 0x57 {
                    let imm = *code_ptr.add(pc + 1) as usize;
                    let cond_zero = (*slot_ptr(stack_end, sp_bytes)).is_zero();
                    if !cond_zero {
                        dispatch_next!(
                            vm,
                            code_ptr,
                            pc.wrapping_add(3),
                            gas_rem - 16,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    } else if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm)
                    {
                        if CHECK_CANCEL && check_cancelled_cold(vm) {
                            become op_cancelled(
                                vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table,
                            )
                        }
                        jump_valid_dest!(
                            vm,
                            code_ptr,
                            imm,
                            gas_rem - 16,
                            sp_bytes + WORD_BYTES,
                            stack_end,
                            table
                        )
                    }
                }
            }
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            store_u64(top, u64::from(top.is_zero()));
            dispatch_next!(vm, code_ptr, pc, gas_rem - 3, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// Environment / Frame Metadata Handlers
// ============================================================================

extern "rust-preserve-none" fn op_address(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            *slot_ptr(stack_end, new_sp) =
                u256_from_20_be(&(*addr_of!((*vm).current_call_frame.to)).0);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_caller(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            *slot_ptr(stack_end, new_sp) =
                u256_from_20_be(&(*addr_of!((*vm).current_call_frame.msg_sender)).0);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_callvalue(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            *slot_ptr(stack_end, new_sp) = *addr_of!((*vm).current_call_frame.msg_value);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_calldataload(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 3 && sp_bytes < 0 {
        unsafe {
            if let CallData::Owned(bytes) = &*addr_of!((*vm).current_call_frame.calldata) {
                let slot = &mut *slot_ptr(stack_end, sp_bytes);
                let val = if let Ok(offset) = usize::try_from(*slot) {
                    if let Some(tail) = bytes.get(offset..) {
                        if let Some(chunk) = tail.first_chunk::<32>() {
                            u256_from_big_endian_const(*chunk)
                        } else {
                            let mut word = [0u8; 32];
                            core::ptr::copy_nonoverlapping(
                                tail.as_ptr(),
                                word.as_mut_ptr(),
                                tail.len(),
                            );
                            u256_from_big_endian_const(word)
                        }
                    } else {
                        U256::zero()
                    }
                } else {
                    U256::zero()
                };
                *slot = val;
                dispatch_next!(vm, code_ptr, pc, gas_rem - 3, sp_bytes, stack_end, table)
            } else {
                bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
            }
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_calldatasize(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let len = (*addr_of!((*vm).current_call_frame.calldata)).len() as u64;
            store_u64(&mut *slot_ptr(stack_end, new_sp), len);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_codesize(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let len = (*addr_of!((*vm).current_call_frame.bytecode)).len() as u64;
            store_u64(&mut *slot_ptr(stack_end, new_sp), len);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_returndatasize(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let len = (*addr_of!((*vm).current_call_frame.sub_return_data)).len() as u64;
            store_u64(&mut *slot_ptr(stack_end, new_sp), len);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// Stack / Memory / Control-Flow Handlers
// ============================================================================

extern "rust-preserve-none" fn op_pop(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes < 0 {
        unsafe {
            dispatch_next!(
                vm,
                code_ptr,
                pc,
                gas_rem - 2,
                sp_bytes + WORD_BYTES,
                stack_end,
                table
            )
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_mload(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 3 && sp_bytes < 0 {
        unsafe {
            let top = &mut *slot_ptr(stack_end, sp_bytes);
            if (top.0[1] | top.0[2] | top.0[3]) == 0 && top.0[0] <= u64::from(u32::MAX) {
                let offset = top.0[0] as usize;
                let mem = &*addr_of!((*vm).current_call_frame.memory);
                if offset.checked_add(32).is_some_and(|end| end <= mem.len()) {
                    *top = mem.load_word_in_bounds(offset);
                    dispatch_next!(vm, code_ptr, pc, gas_rem - 3, sp_bytes, stack_end, table)
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_mstore(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 3 && sp_bytes < -WORD_BYTES {
        unsafe {
            let offset_u256 = *slot_ptr(stack_end, sp_bytes);
            if (offset_u256.0[1] | offset_u256.0[2] | offset_u256.0[3]) == 0
                && offset_u256.0[0] <= u64::from(u32::MAX)
            {
                let offset = offset_u256.0[0] as usize;
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if offset.checked_add(32).is_some_and(|end| end <= mem.len()) {
                    let value = *slot_ptr(stack_end, sp_bytes + WORD_BYTES);
                    mem.store_word_in_bounds(offset, value);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        pc,
                        gas_rem - 3,
                        sp_bytes + 2 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_jump<const CHECK_CANCEL: bool>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 8 && sp_bytes < 0 {
        unsafe {
            let dest_u256 = *slot_ptr(stack_end, sp_bytes);
            if (dest_u256.0[1] | dest_u256.0[2] | dest_u256.0[3]) == 0
                && dest_u256.0[0] <= u64::from(u32::MAX)
            {
                let dest = dest_u256.0[0] as usize;
                if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(dest) {
                    if CHECK_CANCEL && check_cancelled_cold(vm) {
                        become op_cancelled(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
                    }
                    jump_valid_dest!(
                        vm,
                        code_ptr,
                        dest,
                        gas_rem - 8,
                        sp_bytes + WORD_BYTES,
                        stack_end,
                        table
                    )
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_jumpi<const CHECK_CANCEL: bool>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 10 && sp_bytes < -WORD_BYTES {
        unsafe {
            if (*slot_ptr(stack_end, sp_bytes + WORD_BYTES)).is_zero() {
                dispatch_next!(
                    vm,
                    code_ptr,
                    pc,
                    gas_rem - 10,
                    sp_bytes + 2 * WORD_BYTES,
                    stack_end,
                    table
                )
            }
            let dest_u256 = *slot_ptr(stack_end, sp_bytes);
            if (dest_u256.0[1] | dest_u256.0[2] | dest_u256.0[3]) == 0
                && dest_u256.0[0] <= u64::from(u32::MAX)
            {
                let dest = dest_u256.0[0] as usize;
                if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(dest) {
                    if CHECK_CANCEL && check_cancelled_cold(vm) {
                        become op_cancelled(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
                    }
                    jump_valid_dest!(
                        vm,
                        code_ptr,
                        dest,
                        gas_rem - 10,
                        sp_bytes + 2 * WORD_BYTES,
                        stack_end,
                        table
                    )
                }
            }
        }
    }
    bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
}

extern "rust-preserve-none" fn op_pc(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            store_u64(&mut *slot_ptr(stack_end, new_sp), pc.wrapping_sub(1) as u64);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_msize(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let len = (*addr_of!((*vm).current_call_frame.memory)).len() as u64;
            store_u64(&mut *slot_ptr(stack_end, new_sp), len);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_gas(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_gas = gas_rem - 2;
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            store_u64(&mut *slot_ptr(stack_end, new_sp), new_gas as u64);
            dispatch_next!(vm, code_ptr, pc, new_gas, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_jumpdest(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 1 {
        unsafe { dispatch_next!(vm, code_ptr, pc, gas_rem - 1, sp_bytes, stack_end, table) }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// PUSH0..PUSH32 (Specialized Const-Generic + Superinstructions)
// ============================================================================

extern "rust-preserve-none" fn op_push0(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 2 && sp_bytes > -STACK_BYTES {
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            store_u64(&mut *slot_ptr(stack_end, new_sp), 0);
            dispatch_next!(vm, code_ptr, pc, gas_rem - 2, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_push1<const CHECK_CANCEL: bool>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    unsafe {
        let imm = *code_ptr.add(pc) as usize;
        let next_op = *code_ptr.add(pc + 1);
        match next_op {
            // PUSH1 + MLOAD (e.g. Solidity free-memory pointer `PUSH1 0x40; MLOAD`)
            0x51 if gas_rem >= 6 && sp_bytes > -STACK_BYTES => {
                let mem = &*addr_of!((*vm).current_call_frame.memory);
                if imm + 32 <= mem.len() {
                    let new_sp = sp_bytes - WORD_BYTES;
                    *slot_ptr(stack_end, new_sp) = mem.load_word_in_bounds(imm);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        pc.wrapping_add(2),
                        gas_rem - 6,
                        new_sp,
                        stack_end,
                        table
                    )
                }
            }
            // PUSH1 + MSTORE
            0x52 if gas_rem >= 6 && sp_bytes > -STACK_BYTES && sp_bytes < 0 => {
                let mem = &mut *addr_of_mut!((*vm).current_call_frame.memory);
                if imm + 32 <= mem.len() {
                    let val = *slot_ptr(stack_end, sp_bytes);
                    mem.store_word_in_bounds(imm, val);
                    dispatch_next!(
                        vm,
                        code_ptr,
                        pc.wrapping_add(2),
                        gas_rem - 6,
                        sp_bytes + WORD_BYTES,
                        stack_end,
                        table
                    )
                }
            }
            // PUSH1 + JUMP (3 + 8 = 11 gas, plus 1 gas fused JUMPDEST when >= 12)
            0x56 if gas_rem >= 11
                && sp_bytes > -STACK_BYTES
                && (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm) =>
            {
                if CHECK_CANCEL && check_cancelled_cold(vm) {
                    become op_cancelled(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
                }
                jump_valid_dest!(vm, code_ptr, imm, gas_rem - 11, sp_bytes, stack_end, table)
            }
            // PUSH1 + JUMPI (3 + 10 = 13 gas, plus 1 gas fused JUMPDEST on taken branch when >= 14)
            0x57 if gas_rem >= 13 && sp_bytes > -STACK_BYTES && sp_bytes < 0 => {
                if (*slot_ptr(stack_end, sp_bytes)).is_zero() {
                    dispatch_next!(
                        vm,
                        code_ptr,
                        pc.wrapping_add(2),
                        gas_rem - 13,
                        sp_bytes + WORD_BYTES,
                        stack_end,
                        table
                    )
                } else if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm) {
                    if CHECK_CANCEL && check_cancelled_cold(vm) {
                        become op_cancelled(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
                    }
                    jump_valid_dest!(
                        vm,
                        code_ptr,
                        imm,
                        gas_rem - 13,
                        sp_bytes + WORD_BYTES,
                        stack_end,
                        table
                    )
                }
            }
            _ => {}
        }
        if gas_rem >= 3 && sp_bytes > -STACK_BYTES {
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64(&mut *slot_ptr(stack_end, new_sp), imm as u64);
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                pc.wrapping_add(2),
                gas_rem - 3,
                new_sp,
                stack_end,
                table,
            )
        }
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_push2<const CHECK_CANCEL: bool>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(BYTECODE_PADDING > 32) };
    unsafe {
        let imm = ((*code_ptr.add(pc) as usize) << 8) | (*code_ptr.add(pc + 1) as usize);
        let next_op = *code_ptr.add(pc + 2);
        match next_op {
            // PUSH2 + JUMP (3 + 8 = 11 gas, plus 1 gas fused JUMPDEST when >= 12)
            0x56 if gas_rem >= 11
                && sp_bytes > -STACK_BYTES
                && (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm) =>
            {
                if CHECK_CANCEL && check_cancelled_cold(vm) {
                    become op_cancelled(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
                }
                jump_valid_dest!(vm, code_ptr, imm, gas_rem - 11, sp_bytes, stack_end, table)
            }
            // PUSH2 + JUMPI (3 + 10 = 13 gas, plus 1 gas fused JUMPDEST on taken branch when >= 14)
            0x57 if gas_rem >= 13 && sp_bytes > -STACK_BYTES && sp_bytes < 0 => {
                if (*slot_ptr(stack_end, sp_bytes)).is_zero() {
                    dispatch_next!(
                        vm,
                        code_ptr,
                        pc.wrapping_add(3),
                        gas_rem - 13,
                        sp_bytes + WORD_BYTES,
                        stack_end,
                        table
                    )
                } else if (*addr_of!((*vm).current_call_frame.bytecode)).is_valid_jumpdest(imm) {
                    if CHECK_CANCEL && check_cancelled_cold(vm) {
                        become op_cancelled(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
                    }
                    jump_valid_dest!(
                        vm,
                        code_ptr,
                        imm,
                        gas_rem - 13,
                        sp_bytes + WORD_BYTES,
                        stack_end,
                        table
                    )
                }
            }
            _ => {}
        }
        if gas_rem >= 3 && sp_bytes > -STACK_BYTES {
            let new_sp = sp_bytes - WORD_BYTES;
            store_u64(&mut *slot_ptr(stack_end, new_sp), imm as u64);
            let next_handler = *table.add(usize::from(next_op));
            become (next_handler.0)(
                vm,
                code_ptr,
                pc.wrapping_add(3),
                gas_rem - 3,
                new_sp,
                stack_end,
                table,
            )
        }
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_push<const N: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const {
        assert!(N >= 1 && N <= 32);
        assert!(BYTECODE_PADDING > 32);
    };
    if gas_rem >= 3 && sp_bytes > -STACK_BYTES {
        let new_gas = gas_rem - 3;
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            if N <= 8 {
                let mut tmp = [0u8; 8];
                core::ptr::copy_nonoverlapping(code_ptr.add(pc), tmp.as_mut_ptr().add(8 - N), N);
                store_u64(&mut *slot_ptr(stack_end, new_sp), u64::from_be_bytes(tmp));
            } else {
                let buf = core::ptr::read_unaligned(code_ptr.add(pc).cast::<[u8; N]>());
                *slot_ptr(stack_end, new_sp) = u256_from_big_endian_const(buf);
            }
            dispatch_next!(
                vm,
                code_ptr,
                pc.wrapping_add(N),
                new_gas,
                new_sp,
                stack_end,
                table
            )
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// DUP1..DUP16 & SWAP1..SWAP16 (Specialized Const-Generic)
// ============================================================================

extern "rust-preserve-none" fn op_dup<const DEPTH: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(DEPTH < 16) };
    let depth_bytes = (DEPTH as isize) * WORD_BYTES;
    if gas_rem >= 3 && sp_bytes > -STACK_BYTES && sp_bytes < -depth_bytes {
        let new_gas = gas_rem - 3;
        let new_sp = sp_bytes - WORD_BYTES;
        unsafe {
            let v = *slot_ptr(stack_end, sp_bytes + depth_bytes);
            *slot_ptr(stack_end, new_sp) = v;
            dispatch_next!(vm, code_ptr, pc, new_gas, new_sp, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_swap1(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    if gas_rem >= 3 && sp_bytes < -WORD_BYTES {
        unsafe {
            let next_op = *code_ptr.add(pc);
            // SWAP1 + POP fusion
            if next_op == 0x50 && gas_rem >= 5 {
                let top = *slot_ptr(stack_end, sp_bytes);
                let new_sp = sp_bytes + WORD_BYTES;
                *slot_ptr(stack_end, new_sp) = top;
                dispatch_next!(
                    vm,
                    code_ptr,
                    pc.wrapping_add(1),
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
                pc.wrapping_add(1),
                gas_rem - 3,
                sp_bytes,
                stack_end,
                table,
            )
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

extern "rust-preserve-none" fn op_swap<const DEPTH: usize>(
    vm: *mut VM<'_>,
    code_ptr: *const u8,
    pc: usize,
    gas_rem: i64,
    sp_bytes: isize,
    stack_end: *mut U256,
    table: *const TcoHandler,
) -> TcoExit {
    const { assert!(DEPTH >= 1 && DEPTH <= 16) };
    let depth_bytes = (DEPTH as isize) * WORD_BYTES;
    if gas_rem >= 3 && sp_bytes < -depth_bytes {
        let new_gas = gas_rem - 3;
        unsafe {
            core::ptr::swap(
                slot_ptr(stack_end, sp_bytes),
                slot_ptr(stack_end, sp_bytes + depth_bytes),
            );
            dispatch_next!(vm, code_ptr, pc, new_gas, sp_bytes, stack_end, table)
        }
    } else {
        bail_cold!(vm, code_ptr, pc, gas_rem, sp_bytes, stack_end, table)
    }
}

// ============================================================================
// Static 256-Entry Dispatch Tables (Fork >= Shanghai)
// ============================================================================

const fn build_tco_table<const CHECK_CANCEL: bool>() -> [TcoHandler; 256] {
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
    // 0x1E (CLZ, Osaka+) intentionally routed through op_cold_sync for fork safety.

    t[0x30] = TcoHandler(op_address);
    t[0x33] = TcoHandler(op_caller);
    t[0x34] = TcoHandler(op_callvalue);
    t[0x35] = TcoHandler(op_calldataload);
    t[0x36] = TcoHandler(op_calldatasize);
    t[0x38] = TcoHandler(op_codesize);
    t[0x3D] = TcoHandler(op_returndatasize);

    t[0x50] = TcoHandler(op_pop);
    t[0x51] = TcoHandler(op_mload);
    t[0x52] = TcoHandler(op_mstore);
    t[0x56] = TcoHandler(op_jump::<CHECK_CANCEL>);
    t[0x57] = TcoHandler(op_jumpi::<CHECK_CANCEL>);
    t[0x58] = TcoHandler(op_pc);
    t[0x59] = TcoHandler(op_msize);
    t[0x5A] = TcoHandler(op_gas);
    t[0x5B] = TcoHandler(op_jumpdest);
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

static TCO_TABLE: [TcoHandler; 256] = build_tco_table::<false>();
static TCO_TABLE_CANCEL: [TcoHandler; 256] = build_tco_table::<true>();

// ============================================================================
// Outer Driver Loop
// ============================================================================

impl VM<'_> {
    /// Tail-call threaded fast dispatch loop for non-traced, non-validating, non-debug
    /// Shanghai+ execution.
    pub(crate) fn run_dispatch_tco(&mut self) -> Result<ContextResult, VMError> {
        let mut error = OnceCell::<VMError>::new();
        let opcode_table = self.opcode_table;
        let tco_table: *const TcoHandler = if self.cancel_check.is_some() {
            TCO_TABLE_CANCEL.as_ptr()
        } else {
            TCO_TABLE.as_ptr()
        };

        loop {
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
                let next_pc = pc.wrapping_add(1);
                let handler = *tco_table.add(usize::from(first_op));
                (handler.0)(
                    vm_ptr, code_ptr, next_pc, gas_rem, sp_bytes, stack_end, tco_table,
                )
            };

            let op_result = match exit {
                TcoExit::Cancelled => {
                    return Err(VMError::from(InternalError::Custom(
                        "execution cancelled".to_string(),
                    )));
                }
                TcoExit::Stop => OpcodeResult::Halt,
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
}
