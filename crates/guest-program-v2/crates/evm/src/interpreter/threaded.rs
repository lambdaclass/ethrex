//! Threaded dispatch: one handler per opcode and per fused pair, each ending in its own dispatch
//! of the next.
//!
//! The run's state lives in the handlers' seven arguments, which RISC-V passes in a0 to a6: the
//! frame, `ip` at the opcode, `top` at the top item (one slot below `base` when the stack is
//! empty), the signed gas counter, the stack's first and last slots and the handler table. A
//! handler runs its opcode's `op!` arm, the same text the reference loop runs
//! ([`define_ops!`]), reads the next opcode and the byte after it as one dispatch key, and hands
//! over to the key's handler in the table. That is the opcode's own, or for one of the pairs the
//! reference loop fuses, a handler that runs both arms in sequence. Each handler is a function
//! of its own, so its registers are allocated for its own body alone, and no shared dispatch
//! block or loop decides any layout.
//!
//! The arguments are caller-saved registers, so a handler that calls a function keeps them in
//! callee-saved ones for the call, which it saves and restores on every path. The in-line
//! opcodes that call out, MLOAD, MSTORE, MSTORE8 and the four copies to grow the memory, run
//! without the call in the table's handlers and, where they would call, start over first in a
//! grow handler of their own, which grows the memory in line while the buffer has room and
//! leaves only taking more to a full handler, which runs the whole arm. DIV, SDIV, MOD and SMOD
//! reach ZisK through CSR writes with no call, so their handlers run every case. Nothing is
//! written before any of those points, so the last run is the first one's whole effect.
//! KECCAK256's handler makes its call, the hash, on every path that hashes in line, and still
//! costs less than the trip through its cold handler.
//!
//! On ZisK the hand-off is `become`, a guaranteed tail call: a jump, so a run of any length
//! takes no stack, and no handler in the ELF may call another instead (a call would grow the
//! stack with every opcode). The host builds on stable Rust, which has no `become`: there a
//! handler returns the next handler with its registers and [`Frame::drive`] loops over them. The
//! two differ only in [`tail!`] and [`halt!`].
//!
//! The table's other bytes each have their own instance of [`Frame::op_cold`], which runs that
//! byte's out-of-line handler. The state opcodes run in line only on a host with state, and
//! SLOTNUM, DUPN, SWAPN and EXCHANGE only in a fork that has them; otherwise the out-of-line
//! table answers for them, as in the reference loop's `match`.

use core::marker::PhantomData;

// `define_ops!`'s arms name the interpreter's items where they expand: here.
use super::*;

// A `Halt` comes back in a0 and a1. A larger one would come back through a hidden pointer in a0,
// which would move the arguments over by one.
const _: () = assert!(size_of::<Halt>() <= 16);

/// An opcode's handler as the table holds it. Every handler has this type, so a hand-off passes
/// the registers on where they are.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct Op<'c>(
    unsafe fn(
        &mut Frame<'c>,
        *const u8,
        *mut Word,
        i64,
        *mut Word,
        *mut Word,
        *const Op<'c>,
    ) -> Out<'c>,
);

/// What a handler returns on ZisK: the halt, since every other way out is a `become`.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
type Out<'c> = Halt;

/// What a handler returns on the host: the next handler with the registers it takes, or the
/// halt.
#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
enum Out<'c> {
    Next(Op<'c>, Registers<'c>),
    Halt(Halt),
}

#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
struct Registers<'c> {
    ip: *const u8,
    top: *mut Word,
    gas: i64,
    base: *mut Word,
    last: *mut Word,
    table: *const Op<'c>,
}

/// Hands over to the handler `$next` with the registers.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
macro_rules! tail {
    ($next:expr, $this:ident, $ip:ident, $top:ident, $gas:ident, $base:ident, $last:ident,
     $table:ident) => {
        become ($next.0)($this, $ip, $top, $gas, $base, $last, $table)
    };
}
#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
macro_rules! tail {
    ($next:expr, $this:ident, $ip:ident, $top:ident, $gas:ident, $base:ident, $last:ident,
     $table:ident) => {
        return Out::Next(
            $next,
            Registers {
                ip: $ip,
                top: $top,
                gas: $gas,
                base: $base,
                last: $last,
                table: $table,
            },
        )
    };
}

/// Ends the run with `$halt`.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
macro_rules! halt {
    ($halt:expr) => {
        return $halt
    };
}
#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
macro_rules! halt {
    ($halt:expr) => {
        return Out::Halt($halt)
    };
}

/// Defines each handler `$name { $body }`, `$d` a literal `$` for `define_ops!`. `$mode` is
/// `fast` for those the table holds, where `grow_to_word!`, `grow_to_byte!` and `grow_to_range!`
/// start the opcode over from `begin!` in its grow handler and `slow!` in its cold one; `grow`
/// for those, which go on to `full` when the buffer has no room; `full` runs the whole arm.
///
/// A handler's caller keeps the run's invariants, as the reference loop does: `ip` points into
/// the padded code buffer, `top` is within the stack buffer whenever an item is read or written
/// (`need!` and `room!` precede every pop and push), `table` holds 65,536 handlers and the
/// frame's host and code start are the run's.
macro_rules! handlers {
    ($d:tt $mode:ident; $($name:ident $(<const $param:ident: u8>)? $body:block)*) => {
        impl<'c> Frame<'c> {$(
            handler!($d $mode $name $(<const $param>)? $body);
        )*}
    };
}

/// One handler of [`handlers!`].
macro_rules! handler {
    ($d:tt fast $name:ident $(<const $param:ident>)? $body:block) => {
        handler!(@ $d [fast] [] $name $(<const $param>)? $body);
    };
    ($d:tt grow $name:ident $(<const $param:ident>)? $body:block) => {
        handler!(@ $d [] [grow] $name $(<const $param>)? $body);
    };
    ($d:tt full $name:ident $(<const $param:ident>)? $body:block) => {
        handler!(@ $d [] [] $name $(<const $param>)? $body);
    };
    (@ $d:tt [$($fast:ident)?] [$($grow:ident)?] $name:ident $(<const $param:ident>)? $body:block) => {
        // Reached through the table or by a handler starting its opcode over, never in line: a
        // full handler inlined into another would bring its calls back.
        #[inline(never)]
        #[allow(
            unknown_lints,
            clippy::extra_unused_type_parameters,
            clippy::large_unopt_stack_frames,
            clippy::too_many_arguments,
            unreachable_code,
            unused_assignments,
            unused_macros,
            unused_mut,
            unused_variables
        )]
        unsafe fn $name<F: Fork, H: Host $(, const $param: u8)?>(
            &mut self,
            mut ip: *const u8,
            mut top: *mut Word,
            mut gas: i64,
            mut base: *mut Word,
            mut last: *mut Word,
            mut table: *const Op<'c>,
        ) -> Out<'c> {
            // SAFETY: `drive` set it from the run's `&mut H`, which it holds until the run ends
            // and does not use meanwhile.
            let host = unsafe { &mut *self.host.cast::<H>() };
            // The code start and the JUMPDEST bitmap are read where they are used, on few paths.
            define_ops!(
                $d self,
                host,
                ip,
                top,
                gas,
                base,
                last,
                (self.code_start),
                (self.code().jump_dest_words()),
                halt
            );
            // A fused pair's two opcodes, `$a` then `$b`, behind one test of the stack both need:
            // at least `pair_need` items, and room for `pair_growth` more. Where it passes,
            // neither opcode's own `need!` or `room!` can fail, so both run without them; where
            // it fails, both run with them, and halt as they do alone.
            macro_rules! both {
                ($d dollar:tt $d a:literal $d b:literal $d checked:ident; $d($d arm:tt)*) => {{
                    const NEED: usize = pair_need($d a, $d b);
                    const GROWTH: usize = pair_growth($d a, $d b);
                    // Both opcodes with their own tests, in a handler of their own, so that this
                    // one keeps only the path without them.
                    macro_rules! checked {
                        () => {
                            tail!(
                                Op(Frame::$d checked::<F, H>),
                                self,
                                ip,
                                top,
                                gas,
                                base,
                                last,
                                table
                            )
                        };
                    }
                    if NEED > 0 && (top as usize) < (base as usize) + 32 * (NEED - 1) {
                        checked!()
                    }
                    // Each test its own branch: `settle!` keeps LLVM from joining the two into
                    // one condition, whose setting compares ZisK pays for. A growth of one is
                    // `room!`'s own test.
                    #[allow(unused_mut)] // `settle!` writes it on ZisK only.
                    let mut end = top;
                    settle!(end);
                    if GROWTH == 1 && end == last {
                        checked!()
                    }
                    if GROWTH > 1 && (end as usize) + 32 * GROWTH > (last as usize) {
                        checked!()
                    }
                    {
                        // The opcodes' own tests, which the one above covers, left out.
                        macro_rules! need {
                            ($d dollar n:expr) => {
                                let _ = $d dollar n;
                            };
                        }
                        macro_rules! room {
                            () => {};
                        }
                        $d($d arm)*
                    }
                }};
            }
            // Fused bodies for pairs whose second opcode pops or overwrites a word the first one
            // wrote: they run the two opcodes on the words where they are, so that word is
            // neither written nor read back, and write each word they change once. Each runs
            // inside `both!`, after its test, and charges the two opcodes' constant gas, which
            // neither tests. One that can halt has `ip` and `top` where the halting opcode alone
            // has them when it does.
            //
            // Whether comparison `$op` holds for `$a`, its first operand (the top of the stack
            // when it runs alone), and `$b`, as its arm computes it.
            macro_rules! holds {
                (0x10, $d a:expr, $d b:expr) => {
                    U256(*$d a) < U256(*$d b)
                };
                (0x11, $d a:expr, $d b:expr) => {
                    U256(*$d a) > U256(*$d b)
                };
                (0x12, $d a:expr, $d b:expr) => {
                    U256(*$d a).signed_cmp(&U256(*$d b)).is_lt()
                };
                (0x13, $d a:expr, $d b:expr) => {
                    U256(*$d a).signed_cmp(&U256(*$d b)).is_gt()
                };
                (0x14, $d a:expr, $d b:expr) => {
                    *$d a == *$d b
                };
            }
            // `*$out = $op(*$a, *$b)`, `$a` the first operand: its arm's computation, which reads
            // both operands before it writes, so `$out` may be either of them.
            macro_rules! into {
                (0x01, $d a:expr, $d b:expr, $d out:expr) => {{
                    #[cfg(feature = "add256-inplace")]
                    arith::add_sub_into($d a, $d b, $d out, false);
                    #[cfg(not(feature = "add256-inplace"))]
                    put($d out, U256(*$d a).wrapping_add(U256(*$d b)).0);
                }};
                (0x02, $d a:expr, $d b:expr, $d out:expr) => {
                    arith::mul_into($d a, $d b, $d out)
                };
                (0x03, $d a:expr, $d b:expr, $d out:expr) => {{
                    #[cfg(feature = "add256-inplace")]
                    arith::add_sub_into($d a, $d b, $d out, true);
                    #[cfg(not(feature = "add256-inplace"))]
                    put($d out, U256(*$d a).wrapping_sub(U256(*$d b)).0);
                }};
                (0x04, $d a:expr, $d b:expr, $d out:expr) => {
                    arith::div_into($d a, $d b, $d out)
                };
                (0x13, $d a:expr, $d b:expr, $d out:expr) => {
                    arith::signed_greater_into($d a, $d b, $d out)
                };
                (0x16, $d a:expr, $d b:expr, $d out:expr) => {
                    put($d out, (U256(*$d a) & U256(*$d b)).0)
                };
                (0x17, $d a:expr, $d b:expr, $d out:expr) => {
                    put($d out, (U256(*$d a) | U256(*$d b)).0)
                };
                (0x18, $d a:expr, $d b:expr, $d out:expr) => {
                    put($d out, (U256(*$d a) ^ U256(*$d b)).0)
                };
                // LT, GT, SLT and EQ.
                ($d op:tt, $d a:expr, $d b:expr, $d out:expr) => {
                    put($d out, [u64::from(holds!($d op, $d a, $d b)), 0, 0, 0])
                };
            }
            // The constant gas of the opcodes `into!` runs.
            macro_rules! gas_of {
                (0x02) => {
                    F::GAS_LOW
                };
                (0x04) => {
                    F::GAS_LOW
                };
                // ADD, SUB, the comparisons and AND, OR and XOR.
                ($d op:tt) => {
                    F::GAS_VERY_LOW
                };
            }
            // DUPn then a binary opcode: the opcode on the n-th item and the top, over the top,
            // with no copy.
            macro_rules! dup_into {
                ($d n:literal, $d op:tt) => {{
                    charge_deferred!(F::GAS_VERY_LOW + gas_of!($d op));
                    into!($d op, top.sub($d n - 1), top, top);
                    ip = ip.add(2);
                }};
            }
            // DUPn then ISZERO: whether the n-th item is zero, pushed.
            macro_rules! dup_iszero {
                ($d n:literal) => {{
                    charge_deferred!(2 * F::GAS_VERY_LOW);
                    let word = *top.sub($d n - 1);
                    top = top.add(1);
                    put(top, [u64::from(word[0] | word[1] | word[2] | word[3] == 0), 0, 0, 0]);
                    ip = ip.add(2);
                }};
            }
            // A binary opcode then SWAPm: the result goes to the m-th place under it, and the
            // item there to the top. The result is written over the first operand's word, whose
            // place the pair pops, and both moves are DMA copies, so no item's limbs are held in
            // registers.
            macro_rules! into_swap {
                ($d op:tt, $d m:literal) => {{
                    charge_deferred!(gas_of!($d op) + F::GAS_VERY_LOW);
                    into!($d op, top, top.sub(1), top);
                    copy_word(top.sub(1), top.sub(1 + $d m));
                    copy_word(top.sub(1 + $d m), top);
                    top = top.sub(1);
                    ip = ip.add(2);
                }};
            }
            // SWAPn then a binary opcode: the opcode on the n-th item and the second, and the
            // top item to the n-th place.
            macro_rules! swap_into {
                (1, $d op:tt) => {{
                    charge_deferred!(F::GAS_VERY_LOW + gas_of!($d op));
                    into!($d op, top.sub(1), top, top.sub(1));
                    top = top.sub(1);
                    ip = ip.add(2);
                }};
                ($d n:literal, $d op:tt) => {{
                    charge_deferred!(F::GAS_VERY_LOW + gas_of!($d op));
                    into!($d op, top.sub($d n), top.sub(1), top.sub(1));
                    copy_word(top.sub($d n), top);
                    top = top.sub(1);
                    ip = ip.add(2);
                }};
            }
            // SWAPn then POP: the top item moves to the n-th place, and the n-th item, which the
            // POP drops, is not written.
            macro_rules! swap_pop {
                ($d n:literal) => {{
                    charge_deferred!(F::GAS_VERY_LOW + F::GAS_BASE);
                    copy_word(top.sub($d n), top);
                    top = top.sub(1);
                    ip = ip.add(2);
                }};
            }
            // SWAPn then SWAPm, n and m apart: three items rotate, two of them by DMA copies, so
            // that only the top item's limbs are held in registers.
            macro_rules! swap_swap {
                ($d n:literal, $d m:literal) => {{
                    charge_deferred!(2 * F::GAS_VERY_LOW);
                    let first = *top;
                    copy_word(top, top.sub($d m));
                    copy_word(top.sub($d m), top.sub($d n));
                    put(top.sub($d n), first);
                    ip = ip.add(2);
                }};
            }
            // DUPn then SWAP1, n of at least 2: the top item copied up, and the n-th to where it
            // was.
            macro_rules! dup_swap1 {
                ($d n:literal) => {{
                    charge_deferred!(2 * F::GAS_VERY_LOW);
                    copy_word(top.add(1), top);
                    copy_word(top, top.sub($d n - 1));
                    top = top.add(1);
                    ip = ip.add(2);
                }};
            }
            // A comparison then ISZERO: its negation, written once.
            macro_rules! compare_iszero {
                ($d op:tt) => {{
                    charge_deferred!(2 * F::GAS_VERY_LOW);
                    let holds = holds!($d op, top, top.sub(1));
                    top = top.sub(1);
                    put(top, [u64::from(!holds), 0, 0, 0]);
                    ip = ip.add(2);
                }};
            }
            // ISZERO twice: whether the top item is nonzero.
            macro_rules! iszero_iszero {
                () => {{
                    charge_deferred!(2 * F::GAS_VERY_LOW);
                    let word = *top;
                    put(top, [u64::from(word[0] | word[1] | word[2] | word[3] != 0), 0, 0, 0]);
                    ip = ip.add(2);
                }};
            }
            // SWAP1 then JUMP: the second item is the destination, and the top item takes its
            // place. JUMP's tests run with `ip` at it and its destination popped, as it runs
            // alone.
            macro_rules! swap1_jump {
                () => {{
                    charge_deferred!(F::GAS_VERY_LOW);
                    let dest = *top.sub(1);
                    copy_word(top.sub(1), top);
                    ip = ip.add(1);
                    top = top.sub(1);
                    charge_jump!(F::GAS_MID, dest);
                    jump!(dest);
                }};
            }
            // The shapes run in every handler that runs a PUSH2 arm, POP PUSH1, GAS LT or DUP1
            // PUSH4. A PUSH that runs alone reads its next dispatch key after the shape tests,
            // and hands over with it.
            macro_rules! fused {
                () => {
                    true
                };
            }
            macro_rules! dispatch_key {
                ($d key:expr) => {{
                    let next = *table.add(usize::from($d key));
                    tail!(next, self, ip, top, gas, base, last, table)
                }};
            }
            // solc's mask after a PUSH1 1, in a handler of its own: in line, its tests and
            // registers cost the increment's path two copies of `top`.
            macro_rules! masks {
                () => {
                    tail!(
                        Op(Frame::op_push1_mask::<F, H>),
                        self,
                        ip,
                        top,
                        gas,
                        base,
                        last,
                        table
                    )
                };
            }
            // Saves the registers in the frame around the call and takes them back after, so
            // that only the frame lives across it, not every register in one of its own.
            macro_rules! grow_memory {
                ($d op:tt, $d end:expr) => {{
                    self.pc = (ip as usize).wrapping_sub(self.code_start as usize);
                    self.height = (top as usize).wrapping_add(32).wrapping_sub(base as usize) / 32;
                    self.gas = gas;
                    self.memory.grow($d end);
                    base = self.stack.as_mut_ptr();
                    last = base.wrapping_add(self.stack.len().wrapping_sub(1));
                    ip = self.code_start.add(self.pc);
                    top = base.add(self.height).wrapping_sub(1);
                    gas = self.gas;
                    let ops: &[Op<'c>; 65536] = &Table::<'c, F, H>::OPS;
                    table = ops.as_ptr();
                }};
            }
            // A run of a repeated opcode, or of two alternating ones, from the pair handler
            // that ran the first two: all of them fused pairs.
            macro_rules! after {
                // The DUP2 SAR cycle, both ways, with the copy kept and SAR in line
                // (`sar_kept!`).
                (cycle dup2 sar) => {
                    while *ip == 0x81 {
                        dup_kept!(2);
                        if *ip != 0x1d {
                            break;
                        }
                        sar_kept!();
                    }
                };
                (cycle sar dup2) => {
                    while *ip == 0x1d {
                        sar_kept!();
                        if *ip != 0x81 {
                            break;
                        }
                        op!(0x81);
                    }
                };
                (loop $d op:tt) => {
                    while *ip == $d op {
                        op!($d op)
                    }
                };
                (cycle $d first:tt $d second:tt) => {
                    while *ip == $d first {
                        op!($d first);
                        if *ip != $d second {
                            break;
                        }
                        op!($d second);
                    }
                };
                // The same for a DUP pair whose second arm reads the copy (`dup_kept!`).
                (cycle kept $d n:literal $d first:tt $d second:tt) => {
                    while *ip == $d first {
                        dup_kept!($d n);
                        if *ip != $d second {
                            break;
                        }
                        op!($d second);
                    }
                };
            }
            $(
                let _ = stringify!($fast);
                let (mut entry_ip, mut entry_top, mut entry_gas) = (ip, top, gas);
                macro_rules! begin {
                    () => {
                        (entry_ip, entry_top, entry_gas) = (ip, top, gas);
                    };
                }
                // Starts the opcode that began last over in its full handler.
                macro_rules! escape_to {
                    ($d full:ident) => {
                        tail!(
                            Op(Frame::$d full::<F, H>),
                            self,
                            entry_ip,
                            entry_top,
                            entry_gas,
                            base,
                            last,
                            table
                        )
                    };
                }
                // A copy past the memory's end starts the opcode over in its grow handler.
                macro_rules! grow_to_range {
                    (0x37, $d end:expr) => {
                        escape_to!(op_calldatacopy_grow)
                    };
                    (0x39, $d end:expr) => {
                        escape_to!(op_codecopy_grow)
                    };
                    (0x3e, $d end:expr) => {
                        escape_to!(op_returndatacopy_grow)
                    };
                    (0x5e, $d end:expr) => {
                        escape_to!(op_mcopy_grow)
                    };
                }
                // A case the in-line arm leaves starts the opcode over in its cold handler.
                macro_rules! slow {
                    ($d op:tt) => {
                        tail!(
                            Op(Frame::op_cold::<F, H, $d op>),
                            self,
                            entry_ip,
                            entry_top,
                            entry_gas,
                            base,
                            last,
                            table
                        )
                    };
                }
                // An access past the memory's end starts the opcode over in its grow handler,
                // which keeps the growth's registers out of this one's.
                macro_rules! grow_to_word {
                    (0x51, $d offset:expr) => {
                        escape_to!(op_mload_grow)
                    };
                    (0x52, $d offset:expr) => {
                        escape_to!(op_mstore_grow)
                    };
                }
                macro_rules! grow_to_byte {
                    (0x53, $d offset:expr) => {
                        escape_to!(op_mstore8_grow)
                    };
                }
            )?
            $(
                let _ = stringify!($grow);
                let (mut entry_ip, mut entry_top, mut entry_gas) = (ip, top, gas);
                macro_rules! begin {
                    () => {
                        (entry_ip, entry_top, entry_gas) = (ip, top, gas);
                    };
                }
                macro_rules! escape_to {
                    ($d full:ident) => {
                        tail!(
                            Op(Frame::$d full::<F, H>),
                            self,
                            entry_ip,
                            entry_top,
                            entry_gas,
                            base,
                            last,
                            table
                        )
                    };
                }
                // As in a fast handler: no call here either.
                macro_rules! slow {
                    ($d op:tt) => {
                        tail!(
                            Op(Frame::op_cold::<F, H, $d op>),
                            self,
                            entry_ip,
                            entry_top,
                            entry_gas,
                            base,
                            last,
                            table
                        )
                    };
                }
                // Charges opcode `$op`'s expansion to `$end` bytes and grows the memory, the
                // words counted once for both (`Memory::expansion`).
                macro_rules! expand {
                    ($d op:tt, $d end:expr) => {{
                        let (cost, after) =
                            match self.memory.expansion($d end, F::GAS_MEMORY_PER_WORD) {
                                Ok(expansion) => expansion,
                                Err(halt) => exit!(halt),
                            };
                        // Tested on the sign, so a frame in debt never grows its memory.
                        charge!(cost);
                        grow_memory!($d op, after);
                    }};
                }
                // Grows the memory in line to `$after` words, without a call, where the buffer
                // has room; where it must take more, the opcode starts over in its full handler.
                macro_rules! grow_memory {
                    (0x51, $d after:expr) => {
                        if !self.memory.take_within($d after) {
                            escape_to!(op_mload_full)
                        }
                    };
                    (0x52, $d after:expr) => {
                        if !self.memory.take_within($d after) {
                            escape_to!(op_mstore_full)
                        }
                    };
                    (0x37, $d after:expr) => {
                        if !self.memory.take_within($d after) {
                            escape_to!(op_calldatacopy_full)
                        }
                    };
                    (0x39, $d after:expr) => {
                        if !self.memory.take_within($d after) {
                            escape_to!(op_codecopy_full)
                        }
                    };
                    (0x3e, $d after:expr) => {
                        if !self.memory.take_within($d after) {
                            escape_to!(op_returndatacopy_full)
                        }
                    };
                    (0x5e, $d after:expr) => {
                        if !self.memory.take_within($d after) {
                            escape_to!(op_mcopy_full)
                        }
                    };
                    (0x53, $d after:expr) => {
                        if !self.memory.take_within($d after) {
                            escape_to!(op_mstore8_full)
                        }
                    };
                }
                // A grow handler is entered only for an access its fast handler found past the
                // memory's end, so the fit test is not made again: the range check and the
                // expansion answer an access that fits anyway, at no cost and with no growth.
                macro_rules! word_at {
                    ($d op:tt, $d offset:expr) => {{
                        let offset: Word = $d offset;
                        grow_to_word!($d op, offset);
                        offset[0] as usize
                    }};
                }
            )?
            // SAFETY: the run's invariants, which the caller keeps and the body preserves.
            unsafe {
                $body;
                let next = *table.add(usize::from(pair_at(ip)));
                tail!(next, self, ip, top, gas, base, last, table)
            }
        }
    };
}

handlers! { $ fast;
    op_stop { op!(0x00) }
    op_add { op!(0x01) }
    op_mul { op!(0x02) }
    op_sub { op!(0x03) }
    op_div { op!(0x04) }
    op_sdiv { op!(0x05) }
    op_mod { op!(0x06) }
    op_smod { op!(0x07) }
    op_addmod { op!(0x08) }
    op_mulmod { op!(0x09) }
    op_signextend { op!(0x0b) }
    op_lt { op!(0x10) }
    op_gt { op!(0x11) }
    op_slt { op!(0x12) }
    op_sgt { op!(0x13) }
    op_eq { op!(0x14) }
    op_iszero { op!(0x15) }
    op_and { op!(0x16) }
    op_or { op!(0x17) }
    op_xor { op!(0x18) }
    op_not { op!(0x19) }
    op_byte { op!(0x1a) }
    op_shl { op!(0x1b) }
    op_shr { op!(0x1c) }
    op_sar { op!(0x1d) }
    op_clz { op!(0x1e) }
    op_keccak256 { op!(0x20) }
    op_sload { op!(0x54) }
    op_sstore { op!(0x55) }
    op_address { op!(0x30) }
    op_origin { op!(0x32) }
    op_caller { op!(0x33) }
    op_callvalue { op!(0x34) }
    op_calldataload { op!(0x35) }
    op_gasprice { op!(0x3a) }
    op_calldatacopy { op!(0x37) }
    op_codecopy { op!(0x39) }
    op_returndatacopy { op!(0x3e) }
    op_mcopy { op!(0x5e) }
    op_calldatasize { op!(0x36) }
    op_codesize { op!(0x38) }
    op_returndatasize { op!(0x3d) }
    op_coinbase { op!(0x41) }
    op_timestamp { op!(0x42) }
    op_number { op!(0x43) }
    op_prevrandao { op!(0x44) }
    op_gaslimit { op!(0x45) }
    op_chainid { op!(0x46) }
    op_selfbalance { op!(0x47) }
    op_basefee { op!(0x48) }
    op_tload { op!(0x5c) }
    op_tstore { op!(0x5d) }
    op_blobhash { op!(0x49) }
    op_blobbasefee { op!(0x4a) }
    op_slotnum { op!(0x4b) }
    op_pop { op!(0x50) }
    op_mload { op!(0x51) }
    op_mstore { op!(0x52) }
    op_mstore8 { op!(0x53) }
    op_jump { op!(0x56) }
    op_jumpi { op!(0x57) }
    op_pc { op!(0x58) }
    op_msize { op!(0x59) }
    op_gas { op!(0x5a) }
    op_jumpdest { op!(0x5b) }
    op_push0 { op!(0x5f) }
    op_push1 { op!(0x60) }
    // PUSH1 with immediate 1, which runs the increment PUSH1 1 ADD and solc's mask as one opcode.
    op_push1_one { increment!() }
    // PUSH1 with the immediates whose followers' shapes it runs: 0x20, 0x40 and the shifts'.
    op_push1_20 { push1_led!(0x20) }
    op_push1_40 { push1_led!(0x40) }
    op_push1_05 { push1_led!(0x05) }
    op_push1_7f { push1_led!(0x7f) }
    op_push1_80 { push1_led!(0x80) }
    op_push1_a0 { push1_led!(0xa0) }
    op_push1_e0 { push1_led!(0xe0) }
    op_push1_f0 { push1_led!(0xf0) }
    op_push1_f8 { push1_led!(0xf8) }
    op_push1_ff { push1_led!(0xff) }
    // Reached from `op_push1_one` alone, with PUSH1 1 charged and `ip` at the PUSH1 after it.
    op_push1_mask { push1_mask!() }
    op_push2 { push2_alone!() }
    op_push3 { op!(0x62) }
    op_push4 { op!(0x63) }
    op_push5 { op!(0x64) }
    op_push6 { op!(0x65) }
    op_push7 { op!(0x66) }
    op_push8 { op!(0x67) }
    op_push9 { op!(0x68) }
    op_push10 { op!(0x69) }
    op_push11 { op!(0x6a) }
    op_push12 { op!(0x6b) }
    op_push13 { op!(0x6c) }
    op_push14 { op!(0x6d) }
    op_push15 { op!(0x6e) }
    op_push16 { op!(0x6f) }
    op_push17 { op!(0x70) }
    op_push18 { op!(0x71) }
    op_push19 { op!(0x72) }
    op_push20 { op!(0x73) }
    op_push21 { op!(0x74) }
    op_push22 { op!(0x75) }
    op_push23 { op!(0x76) }
    op_push24 { op!(0x77) }
    op_push25 { op!(0x78) }
    op_push26 { op!(0x79) }
    op_push27 { op!(0x7a) }
    op_push28 { op!(0x7b) }
    op_push29 { op!(0x7c) }
    op_push30 { op!(0x7d) }
    op_push31 { op!(0x7e) }
    op_push32 { op!(0x7f) }
    op_dup1 { op!(0x80) }
    op_dup2 { op!(0x81) }
    op_dup3 { op!(0x82) }
    op_dup4 { op!(0x83) }
    op_dup5 { op!(0x84) }
    op_dup6 { op!(0x85) }
    op_dup7 { op!(0x86) }
    op_dup8 { op!(0x87) }
    op_dup9 { op!(0x88) }
    op_dup10 { op!(0x89) }
    op_dup11 { op!(0x8a) }
    op_dup12 { op!(0x8b) }
    op_dup13 { op!(0x8c) }
    op_dup14 { op!(0x8d) }
    op_dup15 { op!(0x8e) }
    op_dup16 { op!(0x8f) }
    op_swap1 { op!(0x90) }
    op_swap2 { op!(0x91) }
    op_swap3 { op!(0x92) }
    op_swap4 { op!(0x93) }
    op_swap5 { op!(0x94) }
    op_swap6 { op!(0x95) }
    op_swap7 { op!(0x96) }
    op_swap8 { op!(0x97) }
    op_swap9 { op!(0x98) }
    op_swap10 { op!(0x99) }
    op_swap11 { op!(0x9a) }
    op_swap12 { op!(0x9b) }
    op_swap13 { op!(0x9c) }
    op_swap14 { op!(0x9d) }
    op_swap15 { op!(0x9e) }
    op_swap16 { op!(0x9f) }
    op_dupn { op!(0xe6) }
    op_swapn { op!(0xe7) }
    op_exchange { op!(0xe8) }
    // The pairs the 2-byte dispatch fuses (the reference loop's pair arms): each runs its two
    // opcodes' arms in sequence. Long runs of one opcode, or of two in turn, go on in a loop
    // after their pair; real contract code rarely runs those pairs.
    op_pair_5050 { both!($ 0x50 0x50 op_pair_5050_checked; op!(0x50); op!(0x50)) }
    op_pair_5050_checked { op!(0x50); op!(0x50) }
    op_pair_1561 { op!(0x15); op!(0x61) }
    op_pair_9050 { both!($ 0x90 0x50 op_pair_9050_checked; swap_pop!(1)) }
    op_pair_9050_checked { op!(0x90); op!(0x50) }
    op_pair_5260 { both!($ 0x52 0x60 op_pair_5260_checked; op!(0x52); op!(0x60)) }
    op_pair_5260_checked { op!(0x52); op!(0x60) }
    op_pair_5056 { both!($ 0x50 0x56 op_pair_5056_checked; op!(0x50); op!(0x56)) }
    op_pair_5056_checked { op!(0x50); op!(0x56) }
    op_pair_1461 { op!(0x14); op!(0x61) }
    op_pair_8063 { selector!() }
    op_pair_9150 { both!($ 0x91 0x50 op_pair_9150_checked; swap_pop!(2)) }
    op_pair_9150_checked { op!(0x91); op!(0x50) }
    op_pair_9190 { both!($ 0x91 0x90 op_pair_9190_checked; swap_swap!(2, 1)) }
    op_pair_9190_checked { op!(0x91); op!(0x90) }
    op_pair_0190 { both!($ 0x01 0x90 op_pair_0190_checked; into_swap!(0x01, 1)) }
    op_pair_0190_checked { op!(0x01); op!(0x90) }
    op_pair_8201 { both!($ 0x82 0x01 op_pair_8201_checked; dup_into!(3, 0x01)) }
    op_pair_8201_checked { op!(0x82); op!(0x01) }
    op_pair_9056 { both!($ 0x90 0x56 op_pair_9056_checked; swap1_jump!()) }
    op_pair_9056_checked { op!(0x90); op!(0x56) }
    op_pair_5060 { op!(0x50); push1_jumps!() }
    op_pair_1015 { both!($ 0x10 0x15 op_pair_1015_checked; compare_iszero!(0x10)) }
    op_pair_1015_checked { op!(0x10); op!(0x15) }
    op_pair_0152 { both!($ 0x01 0x52 op_pair_0152_checked; op!(0x01); op!(0x52)) }
    op_pair_0152_checked { op!(0x01); op!(0x52) }
    op_pair_8152 { both!($ 0x81 0x52 op_pair_8152_checked; op!(0x81); op!(0x52)) }
    op_pair_8152_checked { op!(0x81); op!(0x52) }
    op_pair_8110 { both!($ 0x81 0x10 op_pair_8110_checked; dup_into!(2, 0x10)) }
    op_pair_8110_checked { op!(0x81); op!(0x10) }
    op_pair_9061 { op!(0x90); op!(0x61) }
    op_pair_1b03 { both!($ 0x1b 0x03 op_pair_1b03_checked; op!(0x1b); op!(0x03)) }
    op_pair_1b03_checked { op!(0x1b); op!(0x03) }
    op_pair_9060 { both!($ 0x90 0x60 op_pair_9060_checked; op!(0x90); op!(0x60)) }
    op_pair_9060_checked { op!(0x90); op!(0x60) }
    op_pair_8101 { both!($ 0x81 0x01 op_pair_8101_checked; dup_into!(2, 0x01)) }
    op_pair_8101_checked { op!(0x81); op!(0x01) }
    op_pair_0151 { both!($ 0x01 0x51 op_pair_0151_checked; op!(0x01); op!(0x51)) }
    op_pair_0151_checked { op!(0x01); op!(0x51) }
    op_pair_5061 { op!(0x50); op!(0x61) }
    op_pair_9081 { both!($ 0x90 0x81 op_pair_9081_checked; op!(0x90); op!(0x81)) }
    op_pair_9081_checked { op!(0x90); op!(0x81) }
    op_pair_9291 { both!($ 0x92 0x91 op_pair_9291_checked; swap_swap!(3, 2)) }
    op_pair_9291_checked { op!(0x92); op!(0x91) }
    op_pair_8190 { both!($ 0x81 0x90 op_pair_8190_checked; dup_swap1!(2)) }
    op_pair_8190_checked { op!(0x81); op!(0x90) }
    op_pair_0161 { op!(0x01); op!(0x61) }
    op_pair_1115 { both!($ 0x11 0x15 op_pair_1115_checked; compare_iszero!(0x11)) }
    op_pair_1115_checked { op!(0x11); op!(0x15) }
    op_pair_8082 { both!($ 0x80 0x82 op_pair_8082_checked; op!(0x80); op!(0x82)) }
    op_pair_8082_checked { op!(0x80); op!(0x82) }
    op_pair_9091 { both!($ 0x90 0x91 op_pair_9091_checked; swap_swap!(1, 2)) }
    op_pair_9091_checked { op!(0x90); op!(0x91) }
    op_pair_5160 { both!($ 0x51 0x60 op_pair_5160_checked; op!(0x51); op!(0x60)) }
    op_pair_5160_checked { op!(0x51); op!(0x60) }
    op_pair_9250 { both!($ 0x92 0x50 op_pair_9250_checked; swap_pop!(3)) }
    op_pair_9250_checked { op!(0x92); op!(0x50) }
    op_pair_8281 { both!($ 0x82 0x81 op_pair_8281_checked; op!(0x82); op!(0x81)) }
    op_pair_8281_checked { op!(0x82); op!(0x81) }
    op_pair_8301 { both!($ 0x83 0x01 op_pair_8301_checked; dup_into!(4, 0x01)) }
    op_pair_8301_checked { op!(0x83); op!(0x01) }
    op_pair_1161 { op!(0x11); op!(0x61) }
    op_pair_1061 { op!(0x10); op!(0x61) }
    op_pair_8261 { op!(0x82); op!(0x61) }
    op_pair_8181 { both!($ 0x81 0x81 op_pair_8181_checked; op!(0x81); op!(0x81)) }
    op_pair_8181_checked { op!(0x81); op!(0x81) }
    op_pair_0160 { both!($ 0x01 0x60 op_pair_0160_checked; op!(0x01); op!(0x60)) }
    op_pair_0160_checked { op!(0x01); op!(0x60) }
    op_pair_8161 { op!(0x81); op!(0x61) }
    op_pair_8060 { both!($ 0x80 0x60 op_pair_8060_checked; op!(0x80); op!(0x60)) }
    op_pair_8060_checked { op!(0x80); op!(0x60) }
    op_pair_0260 { both!($ 0x02 0x60 op_pair_0260_checked; op!(0x02); op!(0x60)) }
    op_pair_0260_checked { op!(0x02); op!(0x60) }
    op_pair_5091 { both!($ 0x50 0x91 op_pair_5091_checked; op!(0x50); op!(0x91)) }
    op_pair_5091_checked { op!(0x50); op!(0x91) }
    op_pair_1681 { both!($ 0x16 0x81 op_pair_1681_checked; op!(0x16); op!(0x81)) }
    op_pair_1681_checked { op!(0x16); op!(0x81) }
    op_pair_0192 { both!($ 0x01 0x92 op_pair_0192_checked; into_swap!(0x01, 3)) }
    op_pair_0192_checked { op!(0x01); op!(0x92) }
    op_pair_1660 { both!($ 0x16 0x60 op_pair_1660_checked; op!(0x16); op!(0x60)) }
    op_pair_1660_checked { op!(0x16); op!(0x60) }
    op_pair_8015 { both!($ 0x80 0x15 op_pair_8015_checked; dup_iszero!(1)) }
    op_pair_8015_checked { op!(0x80); op!(0x15) }
    op_pair_5180 { both!($ 0x51 0x80 op_pair_5180_checked; op!(0x51); op!(0x80)) }
    op_pair_5180_checked { op!(0x51); op!(0x80) }
    op_pair_9080 { both!($ 0x90 0x80 op_pair_9080_checked; op!(0x90); op!(0x80)) }
    op_pair_9080_checked { op!(0x90); op!(0x80) }
    op_pair_8401 { both!($ 0x84 0x01 op_pair_8401_checked; dup_into!(5, 0x01)) }
    op_pair_8401_checked { op!(0x84); op!(0x01) }
    op_pair_0390 { both!($ 0x03 0x90 op_pair_0390_checked; into_swap!(0x03, 1)) }
    op_pair_0390_checked { op!(0x03); op!(0x90) }
    op_pair_1c90 { both!($ 0x1c 0x90 op_pair_1c90_checked; op!(0x1c); op!(0x90)) }
    op_pair_1c90_checked { op!(0x1c); op!(0x90) }
    op_pair_9260 { both!($ 0x92 0x60 op_pair_9260_checked; op!(0x92); op!(0x60)) }
    op_pair_9260_checked { op!(0x92); op!(0x60) }
    op_pair_1515 { both!($ 0x15 0x15 op_pair_1515_checked; iszero_iszero!()) }
    op_pair_1515_checked { op!(0x15); op!(0x15) }
    op_pair_9093 { both!($ 0x90 0x93 op_pair_9093_checked; swap_swap!(1, 4)) }
    op_pair_9093_checked { op!(0x90); op!(0x93) }
    op_pair_8211 { both!($ 0x82 0x11 op_pair_8211_checked; dup_into!(3, 0x11)) }
    op_pair_8211_checked { op!(0x82); op!(0x11) }
    op_pair_8116 { both!($ 0x81 0x16 op_pair_8116_checked; dup_into!(2, 0x16)) }
    op_pair_8116_checked { dup_kept!(2); op!(0x16) }
    op_pair_9390 { both!($ 0x93 0x90 op_pair_9390_checked; swap_swap!(4, 1)) }
    op_pair_9390_checked { op!(0x93); op!(0x90) }
    op_pair_8002 { both!($ 0x80 0x02 op_pair_8002_checked; dup_into!(1, 0x02)) }
    op_pair_8002_checked { op!(0x80); op!(0x02) }
    op_pair_1315 { both!($ 0x13 0x15 op_pair_1315_checked; compare_iszero!(0x13)) }
    op_pair_1315_checked { op!(0x13); op!(0x15) }
    op_pair_8381 { both!($ 0x83 0x81 op_pair_8381_checked; op!(0x83); op!(0x81)) }
    op_pair_8381_checked { op!(0x83); op!(0x81) }
    op_pair_0381 { both!($ 0x03 0x81 op_pair_0381_checked; op!(0x03); op!(0x81)) }
    op_pair_0381_checked { op!(0x03); op!(0x81) }
    op_pair_9301 { both!($ 0x93 0x01 op_pair_9301_checked; swap_into!(4, 0x01)) }
    op_pair_9301_checked { op!(0x93); op!(0x01) }
    op_pair_0361 { op!(0x03); op!(0x61) }
    op_pair_8282 { both!($ 0x82 0x82 op_pair_8282_checked; op!(0x82); op!(0x82)) }
    op_pair_8282_checked { op!(0x82); op!(0x82) }
    op_pair_8102 { both!($ 0x81 0x02 op_pair_8102_checked; dup_into!(2, 0x02)) }
    op_pair_8102_checked { op!(0x81); op!(0x02) }
    op_pair_901c { both!($ 0x90 0x1c op_pair_901c_checked; op!(0x90); op!(0x1c)) }
    op_pair_901c_checked { op!(0x90); op!(0x1c) }
    op_pair_8361 { op!(0x83); op!(0x61) }
    op_pair_8113 { both!($ 0x81 0x13 op_pair_8113_checked; dup_into!(2, 0x13)) }
    op_pair_8113_checked { op!(0x81); op!(0x13) }
    op_pair_1690 { both!($ 0x16 0x90 op_pair_1690_checked; into_swap!(0x16, 1)) }
    op_pair_1690_checked { op!(0x16); op!(0x90) }
    op_pair_5161 { op!(0x51); op!(0x61) }
    op_pair_8111 { both!($ 0x81 0x11 op_pair_8111_checked; dup_into!(2, 0x11)) }
    op_pair_8111_checked { op!(0x81); op!(0x11) }
    op_pair_0316 { both!($ 0x03 0x16 op_pair_0316_checked; op!(0x03); op!(0x16)) }
    op_pair_0316_checked { op!(0x03); op!(0x16) }
    op_pair_1c82 { both!($ 0x1c 0x82 op_pair_1c82_checked; op!(0x1c); op!(0x82)) }
    op_pair_1c82_checked { op!(0x1c); op!(0x82) }
    op_pair_8216 { both!($ 0x82 0x16 op_pair_8216_checked; dup_into!(3, 0x16)) }
    op_pair_8216_checked { op!(0x82); op!(0x16) }
    op_pair_0293 { both!($ 0x02 0x93 op_pair_0293_checked; into_swap!(0x02, 4)) }
    op_pair_0293_checked { op!(0x02); op!(0x93) }
    op_pair_5092 { both!($ 0x50 0x92 op_pair_5092_checked; op!(0x50); op!(0x92)) }
    op_pair_5092_checked { op!(0x50); op!(0x92) }
    op_pair_011c { both!($ 0x01 0x1c op_pair_011c_checked; op!(0x01); op!(0x1c)) }
    op_pair_011c_checked { op!(0x01); op!(0x1c) }
    op_pair_1d61 { op!(0x1d); op!(0x61) }
    op_pair_0191 { both!($ 0x01 0x91 op_pair_0191_checked; into_swap!(0x01, 2)) }
    op_pair_0191_checked { op!(0x01); op!(0x91) }
    op_pair_9101 { both!($ 0x91 0x01 op_pair_9101_checked; swap_into!(2, 0x01)) }
    op_pair_9101_checked { op!(0x91); op!(0x01) }
    op_pair_8114 { both!($ 0x81 0x14 op_pair_8114_checked; dup_into!(2, 0x14)) }
    op_pair_8114_checked { op!(0x81); op!(0x14) }
    op_pair_5090 { both!($ 0x50 0x90 op_pair_5090_checked; op!(0x50); op!(0x90)) }
    op_pair_5090_checked { op!(0x50); op!(0x90) }
    op_pair_8252 { both!($ 0x82 0x52 op_pair_8252_checked; op!(0x82); op!(0x52)) }
    op_pair_8252_checked { op!(0x82); op!(0x52) }
    op_pair_8051 { both!($ 0x80 0x51 op_pair_8051_checked; op!(0x80); op!(0x51)) }
    op_pair_8051_checked { op!(0x80); op!(0x51) }
    op_pair_5190 { both!($ 0x51 0x90 op_pair_5190_checked; op!(0x51); op!(0x90)) }
    op_pair_5190_checked { op!(0x51); op!(0x90) }
    op_pair_8160 { both!($ 0x81 0x60 op_pair_8160_checked; op!(0x81); op!(0x60)) }
    op_pair_8160_checked { op!(0x81); op!(0x60) }
    op_pair_1661 { op!(0x16); op!(0x61) }
    op_pair_8601 { both!($ 0x86 0x01 op_pair_8601_checked; dup_into!(7, 0x01)) }
    op_pair_8601_checked { op!(0x86); op!(0x01) }
    op_pair_1215 { both!($ 0x12 0x15 op_pair_1215_checked; compare_iszero!(0x12)) }
    op_pair_1215_checked { op!(0x12); op!(0x15) }
    op_pair_9392 { both!($ 0x93 0x92 op_pair_9392_checked; swap_swap!(4, 3)) }
    op_pair_9392_checked { op!(0x93); op!(0x92) }
    op_pair_8284 { both!($ 0x82 0x84 op_pair_8284_checked; op!(0x82); op!(0x84)) }
    op_pair_8284_checked { op!(0x82); op!(0x84) }
    op_pair_5250 { both!($ 0x52 0x50 op_pair_5250_checked; op!(0x52); op!(0x50)) }
    op_pair_5250_checked { op!(0x52); op!(0x50) }
    op_pair_8061 { op!(0x80); op!(0x61) }
    op_pair_0180 { both!($ 0x01 0x80 op_pair_0180_checked; op!(0x01); op!(0x80)) }
    op_pair_0180_checked { op!(0x01); op!(0x80) }
    op_pair_0101 { both!($ 0x01 0x01 op_pair_0101_checked; op!(0x01); op!(0x01)) }
    op_pair_0101_checked { op!(0x01); op!(0x01) }
    op_pair_5080 { both!($ 0x50 0x80 op_pair_5080_checked; op!(0x50); op!(0x80)) }
    op_pair_5080_checked { op!(0x50); op!(0x80) }
    op_pair_8083 { both!($ 0x80 0x83 op_pair_8083_checked; op!(0x80); op!(0x83)) }
    op_pair_8083_checked { op!(0x80); op!(0x83) }
    op_pair_8151 { both!($ 0x81 0x51 op_pair_8151_checked; op!(0x81); op!(0x51)) }
    op_pair_8151_checked { op!(0x81); op!(0x51) }
    op_pair_8091 { both!($ 0x80 0x91 op_pair_8091_checked; op!(0x80); op!(0x91)) }
    op_pair_8091_checked { op!(0x80); op!(0x91) }
    op_pair_8501 { both!($ 0x85 0x01 op_pair_8501_checked; dup_into!(6, 0x01)) }
    op_pair_8501_checked { op!(0x85); op!(0x01) }
    op_pair_8210 { both!($ 0x82 0x10 op_pair_8210_checked; dup_into!(3, 0x10)) }
    op_pair_8210_checked { op!(0x82); op!(0x10) }
    op_pair_1615 { both!($ 0x16 0x15 op_pair_1615_checked; op!(0x16); op!(0x15)) }
    op_pair_1615_checked { op!(0x16); op!(0x15) }
    op_pair_5f60 { both!($ 0x5f 0x60 op_pair_5f60_checked; op!(0x5f); op!(0x60)) }
    op_pair_5f60_checked { op!(0x5f); op!(0x60) }
    op_pair_0312 { both!($ 0x03 0x12 op_pair_0312_checked; op!(0x03); op!(0x12)) }
    op_pair_0312_checked { op!(0x03); op!(0x12) }
    op_pair_8203 { both!($ 0x82 0x03 op_pair_8203_checked; dup_into!(3, 0x03)) }
    op_pair_8203_checked { op!(0x82); op!(0x03) }
    op_pair_8461 { op!(0x84); op!(0x61) }
    op_pair_5261 { both!($ 0x52 0x61 op_pair_5261_checked; op!(0x52); push_small!(2)) }
    op_pair_5261_checked { op!(0x52); push_small!(2) }
    op_pair_9182 { both!($ 0x91 0x82 op_pair_9182_checked; op!(0x91); op!(0x82)) }
    op_pair_9182_checked { op!(0x91); op!(0x82) }
    op_pair_5181 { both!($ 0x51 0x81 op_pair_5181_checked; op!(0x51); op!(0x81)) }
    op_pair_5181_checked { op!(0x51); op!(0x81) }
    op_pair_5256 { both!($ 0x52 0x56 op_pair_5256_checked; op!(0x52); op!(0x56)) }
    op_pair_5256_checked { op!(0x52); op!(0x56) }
    op_pair_9350 { both!($ 0x93 0x50 op_pair_9350_checked; swap_pop!(4)) }
    op_pair_9350_checked { op!(0x93); op!(0x50) }
    op_pair_1761 { op!(0x17); op!(0x61) }
    op_pair_8115 { both!($ 0x81 0x15 op_pair_8115_checked; dup_iszero!(2)) }
    op_pair_8115_checked { op!(0x81); op!(0x15) }
    op_pair_8183 { both!($ 0x81 0x83 op_pair_8183_checked; op!(0x81); op!(0x83)) }
    op_pair_8183_checked { op!(0x81); op!(0x83) }
    op_pair_1261 { op!(0x12); op!(0x61) }
    op_pair_1c80 { both!($ 0x1c 0x80 op_pair_1c80_checked; op!(0x1c); op!(0x80)) }
    op_pair_1c80_checked { op!(0x1c); op!(0x80) }
    op_pair_8260 { both!($ 0x82 0x60 op_pair_8260_checked; op!(0x82); op!(0x60)) }
    op_pair_8260_checked { op!(0x82); op!(0x60) }
    op_pair_9161 { op!(0x91); op!(0x61) }
    op_pair_5081 { both!($ 0x50 0x81 op_pair_5081_checked; op!(0x50); op!(0x81)) }
    op_pair_5081_checked { op!(0x50); op!(0x81) }
    op_pair_8460 { both!($ 0x84 0x60 op_pair_8460_checked; op!(0x84); op!(0x60)) }
    op_pair_8460_checked { op!(0x84); op!(0x60) }
    op_pair_0382 { both!($ 0x03 0x82 op_pair_0382_checked; op!(0x03); op!(0x82)) }
    op_pair_0382_checked { op!(0x03); op!(0x82) }
    op_pair_9103 { both!($ 0x91 0x03 op_pair_9103_checked; swap_into!(2, 0x03)) }
    op_pair_9103_checked { op!(0x91); op!(0x03) }
    op_pair_9052 { both!($ 0x90 0x52 op_pair_9052_checked; op!(0x90); op!(0x52)) }
    op_pair_9052_checked { op!(0x90); op!(0x52) }
    op_pair_5f81 { both!($ 0x5f 0x81 op_pair_5f81_checked; op!(0x5f); op!(0x81)) }
    op_pair_5f81_checked { op!(0x5f); op!(0x81) }
    op_pair_9160 { both!($ 0x91 0x60 op_pair_9160_checked; op!(0x91); op!(0x60)) }
    op_pair_9160_checked { op!(0x91); op!(0x60) }
    op_pair_8303 { both!($ 0x83 0x03 op_pair_8303_checked; dup_into!(4, 0x03)) }
    op_pair_8303_checked { op!(0x83); op!(0x03) }
    op_pair_8382 { both!($ 0x83 0x82 op_pair_8382_checked; op!(0x83); op!(0x82)) }
    op_pair_8382_checked { op!(0x83); op!(0x82) }
    op_pair_8701 { both!($ 0x87 0x01 op_pair_8701_checked; dup_into!(8, 0x01)) }
    op_pair_8701_checked { op!(0x87); op!(0x01) }
    op_pair_9083 { both!($ 0x90 0x83 op_pair_9083_checked; op!(0x90); op!(0x83)) }
    op_pair_9083_checked { op!(0x90); op!(0x83) }
    op_pair_0116 { both!($ 0x01 0x16 op_pair_0116_checked; op!(0x01); op!(0x16)) }
    op_pair_0116_checked { op!(0x01); op!(0x16) }
    op_pair_1682 { both!($ 0x16 0x82 op_pair_1682_checked; op!(0x16); op!(0x82)) }
    op_pair_1682_checked { op!(0x16); op!(0x82) }
    op_pair_5f61 { both!($ 0x5f 0x61 op_pair_5f61_checked; op!(0x5f); push_small!(2)) }
    op_pair_5f61_checked { op!(0x5f); push_small!(2) }
    op_pair_0181 { both!($ 0x01 0x81 op_pair_0181_checked; op!(0x01); op!(0x81)) }
    op_pair_0181_checked { op!(0x01); op!(0x81) }
    op_pair_9092 { both!($ 0x90 0x92 op_pair_9092_checked; swap_swap!(1, 3)) }
    op_pair_9092_checked { op!(0x90); op!(0x92) }
    op_pair_5b61 { op!(0x5b); op!(0x61) }
    op_pair_8383 { both!($ 0x83 0x83 op_pair_8383_checked; op!(0x83); op!(0x83)) }
    op_pair_8383_checked { op!(0x83); op!(0x83) }
    op_pair_8403 { both!($ 0x84 0x03 op_pair_8403_checked; dup_into!(5, 0x03)) }
    op_pair_8403_checked { op!(0x84); op!(0x03) }
    op_pair_5191 { both!($ 0x51 0x91 op_pair_5191_checked; op!(0x51); op!(0x91)) }
    op_pair_5191_checked { op!(0x51); op!(0x91) }
    op_pair_8360 { both!($ 0x83 0x60 op_pair_8360_checked; op!(0x83); op!(0x60)) }
    op_pair_8360_checked { op!(0x83); op!(0x60) }
    op_pair_8080 { both!($ 0x80 0x80 op_pair_8080_checked; op!(0x80); op!(0x80)) }
    op_pair_8080_checked { op!(0x80); op!(0x80) }
    op_pair_9290 { both!($ 0x92 0x90 op_pair_9290_checked; swap_swap!(3, 1)) }
    op_pair_9290_checked { op!(0x92); op!(0x90) }
    op_pair_1580 { both!($ 0x15 0x80 op_pair_1580_checked; op!(0x15); op!(0x80)) }
    op_pair_1580_checked { op!(0x15); op!(0x80) }
    op_pair_5183 { both!($ 0x51 0x83 op_pair_5183_checked; op!(0x51); op!(0x83)) }
    op_pair_5183_checked { op!(0x51); op!(0x83) }
    op_pair_8561 { op!(0x85); op!(0x61) }
    op_pair_9004 { both!($ 0x90 0x04 op_pair_9004_checked; swap_into!(1, 0x04)) }
    op_pair_9004_checked { op!(0x90); op!(0x04) }
    op_pair_0182 { both!($ 0x01 0x82 op_pair_0182_checked; op!(0x01); op!(0x82)) }
    op_pair_0182_checked { op!(0x01); op!(0x82) }
    op_pair_5082 { both!($ 0x50 0x82 op_pair_5082_checked; op!(0x50); op!(0x82)) }
    op_pair_5082_checked { op!(0x50); op!(0x82) }
    op_pair_1415 { both!($ 0x14 0x15 op_pair_1415_checked; compare_iszero!(0x14)) }
    op_pair_1415_checked { op!(0x14); op!(0x15) }
    op_pair_1982 { both!($ 0x19 0x82 op_pair_1982_checked; op!(0x19); op!(0x82)) }
    op_pair_1982_checked { op!(0x19); op!(0x82) }
    op_pair_1691 { both!($ 0x16 0x91 op_pair_1691_checked; into_swap!(0x16, 2)) }
    op_pair_1691_checked { op!(0x16); op!(0x91) }
    op_pair_5290 { both!($ 0x52 0x90 op_pair_5290_checked; op!(0x52); op!(0x90)) }
    op_pair_5290_checked { op!(0x52); op!(0x90) }
    op_pair_8661 { op!(0x86); op!(0x61) }
    op_pair_8184 { both!($ 0x81 0x84 op_pair_8184_checked; op!(0x81); op!(0x84)) }
    op_pair_8184_checked { op!(0x81); op!(0x84) }
    op_pair_1673 { both!($ 0x16 0x73 op_pair_1673_checked; op!(0x16); op!(0x73)) }
    op_pair_1673_checked { op!(0x16); op!(0x73) }
    op_pair_8560 { both!($ 0x85 0x60 op_pair_8560_checked; op!(0x85); op!(0x60)) }
    op_pair_8560_checked { op!(0x85); op!(0x60) }
    op_pair_0490 { both!($ 0x04 0x90 op_pair_0490_checked; into_swap!(0x04, 1)) }
    op_pair_0490_checked { op!(0x04); op!(0x90) }
    op_pair_1117 { both!($ 0x11 0x17 op_pair_1117_checked; op!(0x11); op!(0x17)) }
    op_pair_1117_checked { op!(0x11); op!(0x17) }
    op_pair_8202 { both!($ 0x82 0x02 op_pair_8202_checked; dup_into!(3, 0x02)) }
    op_pair_8202_checked { op!(0x82); op!(0x02) }
    op_pair_5b60 { both!($ 0x5b 0x60 op_pair_5b60_checked; op!(0x5b); op!(0x60)) }
    op_pair_5b60_checked { op!(0x5b); op!(0x60) }
    op_pair_9450 { both!($ 0x94 0x50 op_pair_9450_checked; swap_pop!(5)) }
    op_pair_9450_checked { op!(0x94); op!(0x50) }
    op_pair_505b { both!($ 0x50 0x5b op_pair_505b_checked; op!(0x50); op!(0x5b)) }
    op_pair_505b_checked { op!(0x50); op!(0x5b) }
    op_pair_1916 { both!($ 0x19 0x16 op_pair_1916_checked; op!(0x19); op!(0x16)) }
    op_pair_1916_checked { op!(0x19); op!(0x16) }
    op_pair_8103 { both!($ 0x81 0x03 op_pair_8103_checked; dup_into!(2, 0x03)) }
    op_pair_8103_checked { op!(0x81); op!(0x03) }
    op_pair_5b50 { both!($ 0x5b 0x50 op_pair_5b50_checked; op!(0x5b); op!(0x50)) }
    op_pair_5b50_checked { op!(0x5b); op!(0x50) }
    op_pair_9082 { both!($ 0x90 0x82 op_pair_9082_checked; op!(0x90); op!(0x82)) }
    op_pair_9082_checked { op!(0x90); op!(0x82) }
    op_pair_9003 { both!($ 0x90 0x03 op_pair_9003_checked; swap_into!(1, 0x03)) }
    op_pair_9003_checked { op!(0x90); op!(0x03) }
    op_pair_5201 { both!($ 0x52 0x01 op_pair_5201_checked; op!(0x52); op!(0x01)) }
    op_pair_5201_checked { op!(0x52); op!(0x01) }
    op_pair_8316 { both!($ 0x83 0x16 op_pair_8316_checked; dup_into!(4, 0x16)) }
    op_pair_8316_checked { op!(0x83); op!(0x16) }
    op_pair_5003 { both!($ 0x50 0x03 op_pair_5003_checked; op!(0x50); op!(0x03)) }
    op_pair_5003_checked { op!(0x50); op!(0x03) }
    op_pair_5116 { both!($ 0x51 0x16 op_pair_5116_checked; op!(0x51); op!(0x16)) }
    op_pair_5116_checked { op!(0x51); op!(0x16) }
    op_pair_8112 { dup_kept!(2); op!(0x12); after!(cycle kept 2 0x81 0x12) }
    op_pair_0184 { both!($ 0x01 0x84 op_pair_0184_checked; op!(0x01); op!(0x84)) }
    op_pair_0184_checked { op!(0x01); op!(0x84) }
    op_pair_825a { both!($ 0x82 0x5a op_pair_825a_checked; op!(0x82); op!(0x5a)) }
    op_pair_825a_checked { op!(0x82); op!(0x5a) }
    op_pair_5a61 { op!(0x5a); op!(0x61) }
    op_pair_8352 { both!($ 0x83 0x52 op_pair_8352_checked; op!(0x83); op!(0x52)) }
    op_pair_8352_checked { op!(0x83); op!(0x52) }
    op_pair_1680 { both!($ 0x16 0x80 op_pair_1680_checked; op!(0x16); op!(0x80)) }
    op_pair_1680_checked { op!(0x16); op!(0x80) }
    op_pair_9493 { both!($ 0x94 0x93 op_pair_9493_checked; swap_swap!(5, 4)) }
    op_pair_9493_checked { op!(0x94); op!(0x93) }
    op_pair_8290 { both!($ 0x82 0x90 op_pair_8290_checked; dup_swap1!(3)) }
    op_pair_8290_checked { op!(0x82); op!(0x90) }
    op_pair_9152 { both!($ 0x91 0x52 op_pair_9152_checked; op!(0x91); op!(0x52)) }
    op_pair_9152_checked { op!(0x91); op!(0x52) }
    op_pair_0360 { both!($ 0x03 0x60 op_pair_0360_checked; op!(0x03); op!(0x60)) }
    op_pair_0360_checked { op!(0x03); op!(0x60) }
    op_pair_8484 { both!($ 0x84 0x84 op_pair_8484_checked; op!(0x84); op!(0x84)) }
    op_pair_8484_checked { op!(0x84); op!(0x84) }
    op_pair_9181 { both!($ 0x91 0x81 op_pair_9181_checked; op!(0x91); op!(0x81)) }
    op_pair_9181_checked { op!(0x91); op!(0x81) }
    op_pair_5f52 { both!($ 0x5f 0x52 op_pair_5f52_checked; op!(0x5f); op!(0x52)) }
    op_pair_5f52_checked { op!(0x5f); op!(0x52) }
    op_pair_1617 { both!($ 0x16 0x17 op_pair_1617_checked; op!(0x16); op!(0x17)) }
    op_pair_1617_checked { op!(0x16); op!(0x17) }
    op_pair_0193 { both!($ 0x01 0x93 op_pair_0193_checked; into_swap!(0x01, 4)) }
    op_pair_0193_checked { op!(0x01); op!(0x93) }
    op_pair_1590 { both!($ 0x15 0x90 op_pair_1590_checked; op!(0x15); op!(0x90)) }
    op_pair_1590_checked { op!(0x15); op!(0x90) }
    op_pair_1582 { both!($ 0x15 0x82 op_pair_1582_checked; op!(0x15); op!(0x82)) }
    op_pair_1582_checked { op!(0x15); op!(0x82) }
    op_pair_8185 { both!($ 0x81 0x85 op_pair_8185_checked; op!(0x81); op!(0x85)) }
    op_pair_8185_checked { op!(0x81); op!(0x85) }
    op_pair_0112 { both!($ 0x01 0x12 op_pair_0112_checked; op!(0x01); op!(0x12)) }
    op_pair_0112_checked { op!(0x01); op!(0x12) }
    op_pair_1417 { both!($ 0x14 0x17 op_pair_1417_checked; op!(0x14); op!(0x17)) }
    op_pair_1417_checked { op!(0x14); op!(0x17) }
    op_pair_5280 { both!($ 0x52 0x80 op_pair_5280_checked; op!(0x52); op!(0x80)) }
    op_pair_5280_checked { op!(0x52); op!(0x80) }
    op_pair_9283 { both!($ 0x92 0x83 op_pair_9283_checked; op!(0x92); op!(0x83)) }
    op_pair_9283_checked { op!(0x92); op!(0x83) }
    op_pair_1c60 { both!($ 0x1c 0x60 op_pair_1c60_checked; op!(0x1c); op!(0x60)) }
    op_pair_1c60_checked { op!(0x1c); op!(0x60) }
    op_pair_9063 { both!($ 0x90 0x63 op_pair_9063_checked; op!(0x90); op!(0x63)) }
    op_pair_9063_checked { op!(0x90); op!(0x63) }
    op_pair_8452 { both!($ 0x84 0x52 op_pair_8452_checked; op!(0x84); op!(0x52)) }
    op_pair_8452_checked { op!(0x84); op!(0x52) }
    op_pair_0301 { both!($ 0x03 0x01 op_pair_0301_checked; op!(0x03); op!(0x01)) }
    op_pair_0301_checked { op!(0x03); op!(0x01) }
    op_pair_3480 { both!($ 0x34 0x80 op_pair_3480_checked; op!(0x34); op!(0x80)) }
    op_pair_3480_checked { op!(0x34); op!(0x80) }
    op_pair_9261 { op!(0x92); op!(0x61) }
    op_pair_9116 { both!($ 0x91 0x16 op_pair_9116_checked; swap_into!(2, 0x16)) }
    op_pair_9116_checked { op!(0x91); op!(0x16) }
    op_pair_1715 { both!($ 0x17 0x15 op_pair_1715_checked; op!(0x17); op!(0x15)) }
    op_pair_1715_checked { op!(0x17); op!(0x15) }
    op_pair_0281 { both!($ 0x02 0x81 op_pair_0281_checked; op!(0x02); op!(0x81)) }
    op_pair_0281_checked { op!(0x02); op!(0x81) }
    op_pair_5f80 { both!($ 0x5f 0x80 op_pair_5f80_checked; op!(0x5f); op!(0x80)) }
    op_pair_5f80_checked { op!(0x5f); op!(0x80) }
    op_pair_8084 { both!($ 0x80 0x84 op_pair_8084_checked; op!(0x80); op!(0x84)) }
    op_pair_8084_checked { op!(0x80); op!(0x84) }
    op_pair_8251 { both!($ 0x82 0x51 op_pair_8251_checked; op!(0x82); op!(0x51)) }
    op_pair_8251_checked { op!(0x82); op!(0x51) }
    op_pair_8204 { both!($ 0x82 0x04 op_pair_8204_checked; dup_into!(3, 0x04)) }
    op_pair_8204_checked { op!(0x82); op!(0x04) }
    op_pair_8585 { both!($ 0x85 0x85 op_pair_8585_checked; op!(0x85); op!(0x85)) }
    op_pair_8585_checked { op!(0x85); op!(0x85) }
    op_pair_1b81 { both!($ 0x1b 0x81 op_pair_1b81_checked; op!(0x1b); op!(0x81)) }
    op_pair_1b81_checked { op!(0x1b); op!(0x81) }
    op_pair_1692 { both!($ 0x16 0x92 op_pair_1692_checked; into_swap!(0x16, 3)) }
    op_pair_1692_checked { op!(0x16); op!(0x92) }
    op_pair_1614 { both!($ 0x16 0x14 op_pair_1614_checked; op!(0x16); op!(0x14)) }
    op_pair_1614_checked { op!(0x16); op!(0x14) }
    op_pair_8414 { both!($ 0x84 0x14 op_pair_8414_checked; dup_into!(5, 0x14)) }
    op_pair_8414_checked { op!(0x84); op!(0x14) }
    op_pair_1067 { both!($ 0x10 0x67 op_pair_1067_checked; op!(0x10); op!(0x67)) }
    op_pair_1067_checked { op!(0x10); op!(0x67) }
    op_pair_8310 { both!($ 0x83 0x10 op_pair_8310_checked; dup_into!(4, 0x10)) }
    op_pair_8310_checked { op!(0x83); op!(0x10) }
    op_pair_5f5f { both!($ 0x5f 0x5f op_pair_5f5f_checked; op!(0x5f); op!(0x5f)) }
    op_pair_5f5f_checked { op!(0x5f); op!(0x5f) }
    op_pair_5182 { both!($ 0x51 0x82 op_pair_5182_checked; op!(0x51); op!(0x82)) }
    op_pair_5182_checked { op!(0x51); op!(0x82) }
    op_pair_5f83 { both!($ 0x5f 0x83 op_pair_5f83_checked; op!(0x5f); op!(0x83)) }
    op_pair_5f83_checked { op!(0x5f); op!(0x83) }
    op_pair_9201 { both!($ 0x92 0x01 op_pair_9201_checked; swap_into!(3, 0x01)) }
    op_pair_9201_checked { op!(0x92); op!(0x01) }
    op_pair_1960 { both!($ 0x19 0x60 op_pair_1960_checked; op!(0x19); op!(0x60)) }
    op_pair_1960_checked { op!(0x19); op!(0x60) }
    op_pair_8311 { both!($ 0x83 0x11 op_pair_8311_checked; dup_into!(4, 0x11)) }
    op_pair_8311_checked { op!(0x83); op!(0x11) }
    op_pair_8215 { both!($ 0x82 0x15 op_pair_8215_checked; dup_iszero!(3)) }
    op_pair_8215_checked { op!(0x82); op!(0x15) }
    op_pair_0111 { both!($ 0x01 0x11 op_pair_0111_checked; op!(0x01); op!(0x11)) }
    op_pair_0111_checked { op!(0x01); op!(0x11) }
    op_pair_8385 { both!($ 0x83 0x85 op_pair_8385_checked; op!(0x83); op!(0x85)) }
    op_pair_8385_checked { op!(0x83); op!(0x85) }
    op_pair_1656 { both!($ 0x16 0x56 op_pair_1656_checked; op!(0x16); op!(0x56)) }
    op_pair_1656_checked { op!(0x16); op!(0x56) }
    op_pair_0460 { both!($ 0x04 0x60 op_pair_0460_checked; op!(0x04); op!(0x60)) }
    op_pair_0460_checked { op!(0x04); op!(0x60) }
    op_pair_9550 { both!($ 0x95 0x50 op_pair_9550_checked; swap_pop!(6)) }
    op_pair_9550_checked { op!(0x95); op!(0x50) }
    op_pair_5f51 { both!($ 0x5f 0x51 op_pair_5f51_checked; op!(0x5f); op!(0x51)) }
    op_pair_5f51_checked { op!(0x5f); op!(0x51) }
    op_pair_8481 { both!($ 0x84 0x81 op_pair_8481_checked; op!(0x84); op!(0x81)) }
    op_pair_8481_checked { op!(0x84); op!(0x81) }
    op_pair_5282 { both!($ 0x52 0x82 op_pair_5282_checked; op!(0x52); op!(0x82)) }
    op_pair_5282_checked { op!(0x52); op!(0x82) }
    op_pair_5f82 { both!($ 0x5f 0x82 op_pair_5f82_checked; op!(0x5f); op!(0x82)) }
    op_pair_5f82_checked { op!(0x5f); op!(0x82) }
    op_pair_9384 { both!($ 0x93 0x84 op_pair_9384_checked; op!(0x93); op!(0x84)) }
    op_pair_9384_checked { op!(0x93); op!(0x84) }
    op_pair_3373 { both!($ 0x33 0x73 op_pair_3373_checked; op!(0x33); op!(0x73)) }
    op_pair_3373_checked { op!(0x33); op!(0x73) }
    op_pair_8186 { both!($ 0x81 0x86 op_pair_8186_checked; op!(0x81); op!(0x86)) }
    op_pair_8186_checked { op!(0x81); op!(0x86) }
    op_pair_5234 { both!($ 0x52 0x34 op_pair_5234_checked; op!(0x52); op!(0x34)) }
    op_pair_5234_checked { op!(0x52); op!(0x34) }
    op_pair_525f { both!($ 0x52 0x5f op_pair_525f_checked; op!(0x52); op!(0x5f)) }
    op_pair_525f_checked { op!(0x52); op!(0x5f) }
    op_pair_9361 { op!(0x93); op!(0x61) }
    op_pair_167f { both!($ 0x16 0x7f op_pair_167f_checked; op!(0x16); op!(0x7f)) }
    op_pair_167f_checked { op!(0x16); op!(0x7f) }
    op_pair_8761 { op!(0x87); op!(0x61) }
    op_pair_0201 { both!($ 0x02 0x01 op_pair_0201_checked; op!(0x02); op!(0x01)) }
    op_pair_0201_checked { op!(0x02); op!(0x01) }
    op_pair_5291 { both!($ 0x52 0x91 op_pair_5291_checked; op!(0x52); op!(0x91)) }
    op_pair_5291_checked { op!(0x52); op!(0x91) }
    op_pair_0b90 { both!($ 0x0b 0x90 op_pair_0b90_checked; op!(0x0b); op!(0x90)) }
    op_pair_0b90_checked { op!(0x0b); op!(0x90) }
    op_pair_527f { both!($ 0x52 0x7f op_pair_527f_checked; op!(0x52); op!(0x7f)) }
    op_pair_527f_checked { op!(0x52); op!(0x7f) }
    op_pair_901b { both!($ 0x90 0x1b op_pair_901b_checked; op!(0x90); op!(0x1b)) }
    op_pair_901b_checked { op!(0x90); op!(0x1b) }
    op_pair_5073 { both!($ 0x50 0x73 op_pair_5073_checked; op!(0x50); op!(0x73)) }
    op_pair_5073_checked { op!(0x50); op!(0x73) }
    op_pair_5083 { both!($ 0x50 0x83 op_pair_5083_checked; op!(0x50); op!(0x83)) }
    op_pair_5083_checked { op!(0x50); op!(0x83) }
    op_pair_0383 { both!($ 0x03 0x83 op_pair_0383_checked; op!(0x03); op!(0x83)) }
    op_pair_0383_checked { op!(0x03); op!(0x83) }
    op_pair_505f { both!($ 0x50 0x5f op_pair_505f_checked; op!(0x50); op!(0x5f)) }
    op_pair_505f_checked { op!(0x50); op!(0x5f) }
    op_pair_8686 { both!($ 0x86 0x86 op_pair_8686_checked; op!(0x86); op!(0x86)) }
    op_pair_8686_checked { op!(0x86); op!(0x86) }
    op_pair_5185 { both!($ 0x51 0x85 op_pair_5185_checked; op!(0x51); op!(0x85)) }
    op_pair_5185_checked { op!(0x51); op!(0x85) }
    op_pair_0414 { both!($ 0x04 0x14 op_pair_0414_checked; op!(0x04); op!(0x14)) }
    op_pair_0414_checked { op!(0x04); op!(0x14) }
    op_pair_0183 { both!($ 0x01 0x83 op_pair_0183_checked; op!(0x01); op!(0x83)) }
    op_pair_0183_checked { op!(0x01); op!(0x83) }
    op_pair_1060 { both!($ 0x10 0x60 op_pair_1060_checked; op!(0x10); op!(0x60)) }
    op_pair_1060_checked { op!(0x10); op!(0x60) }
    op_pair_5f73 { both!($ 0x5f 0x73 op_pair_5f73_checked; op!(0x5f); op!(0x73)) }
    op_pair_5f73_checked { op!(0x5f); op!(0x73) }
    op_pair_5101 { both!($ 0x51 0x01 op_pair_5101_checked; op!(0x51); op!(0x01)) }
    op_pair_5101_checked { op!(0x51); op!(0x01) }
    op_pair_5103 { both!($ 0x51 0x03 op_pair_5103_checked; op!(0x51); op!(0x03)) }
    op_pair_5103_checked { op!(0x51); op!(0x03) }
    op_pair_5263 { both!($ 0x52 0x63 op_pair_5263_checked; op!(0x52); op!(0x63)) }
    op_pair_5263_checked { op!(0x52); op!(0x63) }
    op_pair_811d { dup_kept!(2); sar_kept!(); after!(cycle dup2 sar) }
    op_pair_1281 { op!(0x12); op!(0x81); after!(cycle 0x12 0x81) }
    op_pair_5f62 { both!($ 0x5f 0x62 op_pair_5f62_checked; op!(0x5f); op!(0x62)) }
    op_pair_5f62_checked { op!(0x5f); op!(0x62) }
    op_pair_5a60 { both!($ 0x5a 0x60 op_pair_5a60_checked; op!(0x5a); op!(0x60)) }
    op_pair_5a60_checked { op!(0x5a); op!(0x60) }
    op_pair_5a10 { gas_test!() }
    op_pair_1d81 { sar_kept!(); op!(0x81); after!(cycle sar dup2) }
    op_pair_5a11 { both!($ 0x5a 0x11 op_pair_5a11_checked; op!(0x5a); op!(0x11)) }
    op_pair_5a11_checked { op!(0x5a); op!(0x11) }
    op_pair_3333 { op!(0x33); op!(0x33); after!(loop 0x33) }
    op_pair_5259 { both!($ 0x52 0x59 op_pair_5259_checked; op!(0x52); op!(0x59)) }
    op_pair_5259_checked { op!(0x52); op!(0x59) }
    op_pair_595f { both!($ 0x59 0x5f op_pair_595f_checked; op!(0x59); op!(0x5f)) }
    op_pair_595f_checked { op!(0x59); op!(0x5f) }
    op_pair_0356 { both!($ 0x03 0x56 op_pair_0356_checked; op!(0x03); op!(0x56)) }
    op_pair_0356_checked { op!(0x03); op!(0x56) }
    op_pair_0357 { both!($ 0x03 0x57 op_pair_0357_checked; op!(0x03); op!(0x57)) }
    op_pair_0357_checked { op!(0x03); op!(0x57) }
    op_pair_1163 { both!($ 0x11 0x63 op_pair_1163_checked; op!(0x11); op!(0x63)) }
    op_pair_1163_checked { op!(0x11); op!(0x63) }
    op_pair_3232 { op!(0x32); op!(0x32); after!(loop 0x32) }
    op_pair_4444 { op!(0x44); op!(0x44); after!(loop 0x44) }
    op_pair_4747 { op!(0x47); op!(0x47); after!(loop 0x47) }
    op_pair_5803 { both!($ 0x58 0x03 op_pair_5803_checked; op!(0x58); op!(0x03)) }
    op_pair_5803_checked { op!(0x58); op!(0x03) }
    op_pair_5858 { op!(0x58); op!(0x58); after!(loop 0x58) }
    op_pair_5959 { op!(0x59); op!(0x59); after!(loop 0x59) }
    op_pair_5a06 { both!($ 0x5a 0x06 op_pair_5a06_checked; op!(0x5a); op!(0x06)) }
    op_pair_5a06_checked { op!(0x5a); op!(0x06) }
    op_pair_8117 { both!($ 0x81 0x17 op_pair_8117_checked; dup_into!(2, 0x17)) }
    op_pair_8117_checked { dup_kept!(2); op!(0x17) }
    op_pair_8118 { both!($ 0x81 0x18 op_pair_8118_checked; dup_into!(2, 0x18)) }
    op_pair_8118_checked { dup_kept!(2); op!(0x18) }
    op_pair_1c81 { both!($ 0x1c 0x81 op_pair_1c81_checked; op!(0x1c); op!(0x81)) }
    op_pair_1c81_checked { op!(0x1c); op!(0x81) }
    op_pair_8787 { both!($ 0x87 0x87 op_pair_8787_checked; op!(0x87); op!(0x87)) }
    op_pair_8787_checked { op!(0x87); op!(0x87) }
    op_pair_8888 { both!($ 0x88 0x88 op_pair_8888_checked; op!(0x88); op!(0x88)) }
    op_pair_8888_checked { op!(0x88); op!(0x88) }
    op_pair_8989 { both!($ 0x89 0x89 op_pair_8989_checked; op!(0x89); op!(0x89)) }
    op_pair_8989_checked { op!(0x89); op!(0x89) }
    op_pair_8a8a { both!($ 0x8a 0x8a op_pair_8a8a_checked; op!(0x8a); op!(0x8a)) }
    op_pair_8a8a_checked { op!(0x8a); op!(0x8a) }
    op_pair_8b8b { both!($ 0x8b 0x8b op_pair_8b8b_checked; op!(0x8b); op!(0x8b)) }
    op_pair_8b8b_checked { op!(0x8b); op!(0x8b) }
    op_pair_8c8c { both!($ 0x8c 0x8c op_pair_8c8c_checked; op!(0x8c); op!(0x8c)) }
    op_pair_8c8c_checked { op!(0x8c); op!(0x8c) }
    op_pair_8d8d { both!($ 0x8d 0x8d op_pair_8d8d_checked; op!(0x8d); op!(0x8d)) }
    op_pair_8d8d_checked { op!(0x8d); op!(0x8d) }
    op_pair_8e8e { both!($ 0x8e 0x8e op_pair_8e8e_checked; op!(0x8e); op!(0x8e)) }
    op_pair_8e8e_checked { op!(0x8e); op!(0x8e) }
    op_pair_8f8f { both!($ 0x8f 0x8f op_pair_8f8f_checked; op!(0x8f); op!(0x8f)) }
    op_pair_8f8f_checked { op!(0x8f); op!(0x8f) }
    op_pair_9090 { both!($ 0x90 0x90 op_pair_9090_checked; swap_kept!(1); swap_kept!(1)) }
    op_pair_9090_checked { op!(0x90); op!(0x90) }
    op_pair_9191 { both!($ 0x91 0x91 op_pair_9191_checked; swap_kept!(2); swap_kept!(2)) }
    op_pair_9191_checked { op!(0x91); op!(0x91) }
    op_pair_9292 { both!($ 0x92 0x92 op_pair_9292_checked; swap_kept!(3); swap_kept!(3)) }
    op_pair_9292_checked { op!(0x92); op!(0x92) }
    op_pair_9393 { both!($ 0x93 0x93 op_pair_9393_checked; swap_kept!(4); swap_kept!(4)) }
    op_pair_9393_checked { op!(0x93); op!(0x93) }
    op_pair_9494 { both!($ 0x94 0x94 op_pair_9494_checked; swap_kept!(5); swap_kept!(5)) }
    op_pair_9494_checked { op!(0x94); op!(0x94) }
    op_pair_9595 { both!($ 0x95 0x95 op_pair_9595_checked; swap_kept!(6); swap_kept!(6)) }
    op_pair_9595_checked { op!(0x95); op!(0x95) }
    op_pair_9696 { both!($ 0x96 0x96 op_pair_9696_checked; swap_kept!(7); swap_kept!(7)) }
    op_pair_9696_checked { op!(0x96); op!(0x96) }
    op_pair_9797 { both!($ 0x97 0x97 op_pair_9797_checked; swap_kept!(8); swap_kept!(8)) }
    op_pair_9797_checked { op!(0x97); op!(0x97) }
    op_pair_9898 { both!($ 0x98 0x98 op_pair_9898_checked; swap_kept!(9); swap_kept!(9)) }
    op_pair_9898_checked { op!(0x98); op!(0x98) }
    op_pair_9999 { both!($ 0x99 0x99 op_pair_9999_checked; swap_kept!(10); swap_kept!(10)) }
    op_pair_9999_checked { op!(0x99); op!(0x99) }
    op_pair_9a9a { both!($ 0x9a 0x9a op_pair_9a9a_checked; swap_kept!(11); swap_kept!(11)) }
    op_pair_9a9a_checked { op!(0x9a); op!(0x9a) }
    op_pair_9b9b { both!($ 0x9b 0x9b op_pair_9b9b_checked; swap_kept!(12); swap_kept!(12)) }
    op_pair_9b9b_checked { op!(0x9b); op!(0x9b) }
    op_pair_9c9c { both!($ 0x9c 0x9c op_pair_9c9c_checked; swap_kept!(13); swap_kept!(13)) }
    op_pair_9c9c_checked { op!(0x9c); op!(0x9c) }
    op_pair_9d9d { both!($ 0x9d 0x9d op_pair_9d9d_checked; swap_kept!(14); swap_kept!(14)) }
    op_pair_9d9d_checked { op!(0x9d); op!(0x9d) }
    op_pair_9e9e { both!($ 0x9e 0x9e op_pair_9e9e_checked; swap_kept!(15); swap_kept!(15)) }
    op_pair_9e9e_checked { op!(0x9e); op!(0x9e) }
    op_pair_9f9f { both!($ 0x9f 0x9f op_pair_9f9f_checked; swap_kept!(16); swap_kept!(16)) }
    op_pair_9f9f_checked { op!(0x9f); op!(0x9f) }
    // Saves the registers, runs the out-of-line handler of `OP` and takes them back.
    op_cold<const OP: u8> { cold!(OP) }
}

handlers! { $ grow;
    op_mload_grow { op!(0x51) }
    op_mstore_grow { op!(0x52) }
    op_calldatacopy_grow { op!(0x37) }
    op_codecopy_grow { op!(0x39) }
    op_returndatacopy_grow { op!(0x3e) }
    op_mcopy_grow { op!(0x5e) }
    op_mstore8_grow { op!(0x53) }
}

handlers! { $ full;
    op_mload_full { op!(0x51) }
    op_mstore_full { op!(0x52) }
    op_calldatacopy_full { op!(0x37) }
    op_codecopy_full { op!(0x39) }
    op_returndatacopy_full { op!(0x3e) }
    op_mcopy_full { op!(0x5e) }
    op_mstore8_full { op!(0x53) }
}

/// The items opcode `op` takes and the items it leaves, as its `need!` and `room!` test them.
/// The fused pairs' opcodes only: a pair of others is not run under [`both!`].
const fn stack_effect(op: u8) -> (usize, usize) {
    match op {
        0x08 | 0x09 => (3, 1),
        0x01..=0x0b | 0x10..=0x14 | 0x16..=0x18 | 0x1a..=0x1d | 0x20 => (2, 1),
        0x15 | 0x19 | 0x1e | 0x31 | 0x35 | 0x3b | 0x3f | 0x40 | 0x49 | 0x51 | 0x54 | 0x5c => (1, 1),
        0x30
        | 0x32..=0x34
        | 0x36
        | 0x38
        | 0x3a
        | 0x3d
        | 0x41..=0x48
        | 0x4a
        | 0x4b
        | 0x58..=0x5a
        | 0x5f..=0x7f => (0, 1),
        0x37 | 0x39 | 0x3e | 0x5e => (3, 0),
        0x50 | 0x56 => (1, 0),
        0x52 | 0x53 | 0x55 | 0x57 | 0x5d => (2, 0),
        0x5b => (0, 0),
        0x80..=0x8f => ((op - 0x7f) as usize, (op - 0x7e) as usize),
        0x90..=0x9f => ((op - 0x8e) as usize, (op - 0x8e) as usize),
        0xa0..=0xa4 => ((op - 0x9e) as usize, 0),
        // No other opcode is fused under `both!`; a large need keeps such a pair on its tests.
        _ => (usize::MAX / 64, 0),
    }
}

/// The items a fused pair `a`, `b` needs at its entry so that neither opcode underflows.
const fn pair_need(a: u8, b: u8) -> usize {
    let (a_takes, a_leaves) = stack_effect(a);
    let (b_takes, _) = stack_effect(b);
    let after_a = (b_takes + a_takes).saturating_sub(a_leaves);
    if a_takes > after_a { a_takes } else { after_a }
}

/// The most the pair `a`, `b` grows the stack past its entry height, at any point.
const fn pair_growth(a: u8, b: u8) -> usize {
    let (a_takes, a_leaves) = stack_effect(a);
    let (b_takes, b_leaves) = stack_effect(b);
    let after_a = a_leaves.saturating_sub(a_takes);
    let after_b = (a_leaves + b_leaves).saturating_sub(a_takes + b_takes);
    if after_a > after_b { after_a } else { after_b }
}

/// The handlers of fork `F` on host `H`: by opcode, and by dispatch key, the opcode and the byte
/// after it, little-endian.
struct Table<'c, F, H>(PhantomData<(&'c (), F, H)>);

impl<'c, F: Fork, H: Host> Table<'c, F, H> {
    const SINGLE: [Op<'c>; 256] = {
        macro_rules! cold {
            ($($op:literal)*) => {
                [$(Op(Frame::op_cold::<F, H, $op>)),*]
            };
        }
        let mut table = cold!(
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
        );
        table[0x00] = Op(Frame::op_stop::<F, H>);
        table[0x01] = Op(Frame::op_add::<F, H>);
        table[0x02] = Op(Frame::op_mul::<F, H>);
        table[0x03] = Op(Frame::op_sub::<F, H>);
        table[0x04] = Op(Frame::op_div::<F, H>);
        table[0x05] = Op(Frame::op_sdiv::<F, H>);
        table[0x06] = Op(Frame::op_mod::<F, H>);
        table[0x07] = Op(Frame::op_smod::<F, H>);
        table[0x08] = Op(Frame::op_addmod::<F, H>);
        table[0x09] = Op(Frame::op_mulmod::<F, H>);
        table[0x0b] = Op(Frame::op_signextend::<F, H>);
        table[0x10] = Op(Frame::op_lt::<F, H>);
        table[0x11] = Op(Frame::op_gt::<F, H>);
        table[0x12] = Op(Frame::op_slt::<F, H>);
        table[0x13] = Op(Frame::op_sgt::<F, H>);
        table[0x14] = Op(Frame::op_eq::<F, H>);
        table[0x15] = Op(Frame::op_iszero::<F, H>);
        table[0x16] = Op(Frame::op_and::<F, H>);
        table[0x17] = Op(Frame::op_or::<F, H>);
        table[0x18] = Op(Frame::op_xor::<F, H>);
        table[0x19] = Op(Frame::op_not::<F, H>);
        table[0x1a] = Op(Frame::op_byte::<F, H>);
        table[0x1b] = Op(Frame::op_shl::<F, H>);
        table[0x1c] = Op(Frame::op_shr::<F, H>);
        table[0x1d] = Op(Frame::op_sar::<F, H>);
        table[0x1e] = Op(Frame::op_clz::<F, H>);
        table[0x50] = Op(Frame::op_pop::<F, H>);
        table[0x51] = Op(Frame::op_mload::<F, H>);
        table[0x52] = Op(Frame::op_mstore::<F, H>);
        table[0x53] = Op(Frame::op_mstore8::<F, H>);
        table[0x56] = Op(Frame::op_jump::<F, H>);
        table[0x57] = Op(Frame::op_jumpi::<F, H>);
        table[0x58] = Op(Frame::op_pc::<F, H>);
        table[0x59] = Op(Frame::op_msize::<F, H>);
        table[0x5a] = Op(Frame::op_gas::<F, H>);
        table[0x5b] = Op(Frame::op_jumpdest::<F, H>);
        table[0x5f] = Op(Frame::op_push0::<F, H>);
        table[0x60] = Op(Frame::op_push1::<F, H>);
        table[0x61] = Op(Frame::op_push2::<F, H>);
        table[0x62] = Op(Frame::op_push3::<F, H>);
        table[0x63] = Op(Frame::op_push4::<F, H>);
        table[0x64] = Op(Frame::op_push5::<F, H>);
        table[0x65] = Op(Frame::op_push6::<F, H>);
        table[0x66] = Op(Frame::op_push7::<F, H>);
        table[0x67] = Op(Frame::op_push8::<F, H>);
        table[0x68] = Op(Frame::op_push9::<F, H>);
        table[0x69] = Op(Frame::op_push10::<F, H>);
        table[0x6a] = Op(Frame::op_push11::<F, H>);
        table[0x6b] = Op(Frame::op_push12::<F, H>);
        table[0x6c] = Op(Frame::op_push13::<F, H>);
        table[0x6d] = Op(Frame::op_push14::<F, H>);
        table[0x6e] = Op(Frame::op_push15::<F, H>);
        table[0x6f] = Op(Frame::op_push16::<F, H>);
        table[0x70] = Op(Frame::op_push17::<F, H>);
        table[0x71] = Op(Frame::op_push18::<F, H>);
        table[0x72] = Op(Frame::op_push19::<F, H>);
        table[0x73] = Op(Frame::op_push20::<F, H>);
        table[0x74] = Op(Frame::op_push21::<F, H>);
        table[0x75] = Op(Frame::op_push22::<F, H>);
        table[0x76] = Op(Frame::op_push23::<F, H>);
        table[0x77] = Op(Frame::op_push24::<F, H>);
        table[0x78] = Op(Frame::op_push25::<F, H>);
        table[0x79] = Op(Frame::op_push26::<F, H>);
        table[0x7a] = Op(Frame::op_push27::<F, H>);
        table[0x7b] = Op(Frame::op_push28::<F, H>);
        table[0x7c] = Op(Frame::op_push29::<F, H>);
        table[0x7d] = Op(Frame::op_push30::<F, H>);
        table[0x7e] = Op(Frame::op_push31::<F, H>);
        table[0x7f] = Op(Frame::op_push32::<F, H>);
        table[0x80] = Op(Frame::op_dup1::<F, H>);
        table[0x81] = Op(Frame::op_dup2::<F, H>);
        table[0x82] = Op(Frame::op_dup3::<F, H>);
        table[0x83] = Op(Frame::op_dup4::<F, H>);
        table[0x84] = Op(Frame::op_dup5::<F, H>);
        table[0x85] = Op(Frame::op_dup6::<F, H>);
        table[0x86] = Op(Frame::op_dup7::<F, H>);
        table[0x87] = Op(Frame::op_dup8::<F, H>);
        table[0x88] = Op(Frame::op_dup9::<F, H>);
        table[0x89] = Op(Frame::op_dup10::<F, H>);
        table[0x8a] = Op(Frame::op_dup11::<F, H>);
        table[0x8b] = Op(Frame::op_dup12::<F, H>);
        table[0x8c] = Op(Frame::op_dup13::<F, H>);
        table[0x8d] = Op(Frame::op_dup14::<F, H>);
        table[0x8e] = Op(Frame::op_dup15::<F, H>);
        table[0x8f] = Op(Frame::op_dup16::<F, H>);
        table[0x90] = Op(Frame::op_swap1::<F, H>);
        table[0x91] = Op(Frame::op_swap2::<F, H>);
        table[0x92] = Op(Frame::op_swap3::<F, H>);
        table[0x93] = Op(Frame::op_swap4::<F, H>);
        table[0x94] = Op(Frame::op_swap5::<F, H>);
        table[0x95] = Op(Frame::op_swap6::<F, H>);
        table[0x96] = Op(Frame::op_swap7::<F, H>);
        table[0x97] = Op(Frame::op_swap8::<F, H>);
        table[0x98] = Op(Frame::op_swap9::<F, H>);
        table[0x99] = Op(Frame::op_swap10::<F, H>);
        table[0x9a] = Op(Frame::op_swap11::<F, H>);
        table[0x9b] = Op(Frame::op_swap12::<F, H>);
        table[0x9c] = Op(Frame::op_swap13::<F, H>);
        table[0x9d] = Op(Frame::op_swap14::<F, H>);
        table[0x9e] = Op(Frame::op_swap15::<F, H>);
        table[0x9f] = Op(Frame::op_swap16::<F, H>);
        table[0x37] = Op(Frame::op_calldatacopy::<F, H>);
        table[0x39] = Op(Frame::op_codecopy::<F, H>);
        table[0x3e] = Op(Frame::op_returndatacopy::<F, H>);
        table[0x5e] = Op(Frame::op_mcopy::<F, H>);
        table[0x36] = Op(Frame::op_calldatasize::<F, H>);
        table[0x38] = Op(Frame::op_codesize::<F, H>);
        table[0x3d] = Op(Frame::op_returndatasize::<F, H>);
        if H::STATE {
            table[0x20] = Op(Frame::op_keccak256::<F, H>);
            table[0x54] = Op(Frame::op_sload::<F, H>);
            table[0x55] = Op(Frame::op_sstore::<F, H>);
            table[0x30] = Op(Frame::op_address::<F, H>);
            table[0x32] = Op(Frame::op_origin::<F, H>);
            table[0x33] = Op(Frame::op_caller::<F, H>);
            table[0x34] = Op(Frame::op_callvalue::<F, H>);
            table[0x35] = Op(Frame::op_calldataload::<F, H>);
            table[0x3a] = Op(Frame::op_gasprice::<F, H>);
            table[0x41] = Op(Frame::op_coinbase::<F, H>);
            table[0x42] = Op(Frame::op_timestamp::<F, H>);
            table[0x43] = Op(Frame::op_number::<F, H>);
            table[0x44] = Op(Frame::op_prevrandao::<F, H>);
            table[0x45] = Op(Frame::op_gaslimit::<F, H>);
            table[0x46] = Op(Frame::op_chainid::<F, H>);
            table[0x47] = Op(Frame::op_selfbalance::<F, H>);
            table[0x48] = Op(Frame::op_basefee::<F, H>);
            table[0x5c] = Op(Frame::op_tload::<F, H>);
            table[0x5d] = Op(Frame::op_tstore::<F, H>);
            table[0x49] = Op(Frame::op_blobhash::<F, H>);
            table[0x4a] = Op(Frame::op_blobbasefee::<F, H>);
            if F::OPCODES.contains(0x4b) {
                table[0x4b] = Op(Frame::op_slotnum::<F, H>);
            }
        }
        if F::OPCODES.contains(0xe6) {
            table[0xe6] = Op(Frame::op_dupn::<F, H>);
        }
        if F::OPCODES.contains(0xe7) {
            table[0xe7] = Op(Frame::op_swapn::<F, H>);
        }
        if F::OPCODES.contains(0xe8) {
            table[0xe8] = Op(Frame::op_exchange::<F, H>);
        }
        table
    };

    /// Every key is its opcode's handler, except the fused pairs', which run both opcodes, and
    /// those of PUSH1 with immediate 1, 0x20, 0x40 and the shifts' constants, which run their
    /// followers' shapes (the increment, solc's mask, a word step, the free memory pointer's load
    /// and store, a shift by a constant).
    const OPS: [Op<'c>; 65536] = {
        let single = Self::SINGLE;
        let mut table = [single[0]; 65536];
        let mut key = 0;
        while key < 65536 {
            table[key] = single[key & 0xff];
            key += 1;
        }
        table[0x60 | 0x01 << 8] = Op(Frame::op_push1_one::<F, H>);
        table[0x60 | 0x20 << 8] = Op(Frame::op_push1_20::<F, H>);
        table[0x60 | 0x40 << 8] = Op(Frame::op_push1_40::<F, H>);
        table[0x60 | 0x05 << 8] = Op(Frame::op_push1_05::<F, H>);
        table[0x60 | 0x7f << 8] = Op(Frame::op_push1_7f::<F, H>);
        table[0x60 | 0x80 << 8] = Op(Frame::op_push1_80::<F, H>);
        table[0x60 | 0xa0 << 8] = Op(Frame::op_push1_a0::<F, H>);
        table[0x60 | 0xe0 << 8] = Op(Frame::op_push1_e0::<F, H>);
        table[0x60 | 0xf0 << 8] = Op(Frame::op_push1_f0::<F, H>);
        table[0x60 | 0xf8 << 8] = Op(Frame::op_push1_f8::<F, H>);
        table[0x60 | 0xff << 8] = Op(Frame::op_push1_ff::<F, H>);
        table[0x50 | 0x50 << 8] = Op(Frame::op_pair_5050::<F, H>);
        table[0x15 | 0x61 << 8] = Op(Frame::op_pair_1561::<F, H>);
        table[0x90 | 0x50 << 8] = Op(Frame::op_pair_9050::<F, H>);
        table[0x52 | 0x60 << 8] = Op(Frame::op_pair_5260::<F, H>);
        table[0x50 | 0x56 << 8] = Op(Frame::op_pair_5056::<F, H>);
        table[0x14 | 0x61 << 8] = Op(Frame::op_pair_1461::<F, H>);
        table[0x80 | 0x63 << 8] = Op(Frame::op_pair_8063::<F, H>);
        table[0x91 | 0x50 << 8] = Op(Frame::op_pair_9150::<F, H>);
        table[0x91 | 0x90 << 8] = Op(Frame::op_pair_9190::<F, H>);
        table[0x01 | 0x90 << 8] = Op(Frame::op_pair_0190::<F, H>);
        table[0x82 | 0x01 << 8] = Op(Frame::op_pair_8201::<F, H>);
        table[0x90 | 0x56 << 8] = Op(Frame::op_pair_9056::<F, H>);
        table[0x50 | 0x60 << 8] = Op(Frame::op_pair_5060::<F, H>);
        table[0x10 | 0x15 << 8] = Op(Frame::op_pair_1015::<F, H>);
        table[0x01 | 0x52 << 8] = Op(Frame::op_pair_0152::<F, H>);
        table[0x81 | 0x52 << 8] = Op(Frame::op_pair_8152::<F, H>);
        table[0x81 | 0x10 << 8] = Op(Frame::op_pair_8110::<F, H>);
        table[0x90 | 0x61 << 8] = Op(Frame::op_pair_9061::<F, H>);
        table[0x1b | 0x03 << 8] = Op(Frame::op_pair_1b03::<F, H>);
        table[0x90 | 0x60 << 8] = Op(Frame::op_pair_9060::<F, H>);
        table[0x81 | 0x01 << 8] = Op(Frame::op_pair_8101::<F, H>);
        table[0x01 | 0x51 << 8] = Op(Frame::op_pair_0151::<F, H>);
        table[0x50 | 0x61 << 8] = Op(Frame::op_pair_5061::<F, H>);
        table[0x90 | 0x81 << 8] = Op(Frame::op_pair_9081::<F, H>);
        table[0x92 | 0x91 << 8] = Op(Frame::op_pair_9291::<F, H>);
        table[0x81 | 0x90 << 8] = Op(Frame::op_pair_8190::<F, H>);
        table[0x01 | 0x61 << 8] = Op(Frame::op_pair_0161::<F, H>);
        table[0x11 | 0x15 << 8] = Op(Frame::op_pair_1115::<F, H>);
        table[0x80 | 0x82 << 8] = Op(Frame::op_pair_8082::<F, H>);
        table[0x90 | 0x91 << 8] = Op(Frame::op_pair_9091::<F, H>);
        table[0x51 | 0x60 << 8] = Op(Frame::op_pair_5160::<F, H>);
        table[0x92 | 0x50 << 8] = Op(Frame::op_pair_9250::<F, H>);
        table[0x82 | 0x81 << 8] = Op(Frame::op_pair_8281::<F, H>);
        table[0x83 | 0x01 << 8] = Op(Frame::op_pair_8301::<F, H>);
        table[0x11 | 0x61 << 8] = Op(Frame::op_pair_1161::<F, H>);
        table[0x10 | 0x61 << 8] = Op(Frame::op_pair_1061::<F, H>);
        table[0x82 | 0x61 << 8] = Op(Frame::op_pair_8261::<F, H>);
        table[0x81 | 0x81 << 8] = Op(Frame::op_pair_8181::<F, H>);
        table[0x01 | 0x60 << 8] = Op(Frame::op_pair_0160::<F, H>);
        table[0x81 | 0x61 << 8] = Op(Frame::op_pair_8161::<F, H>);
        table[0x80 | 0x60 << 8] = Op(Frame::op_pair_8060::<F, H>);
        table[0x02 | 0x60 << 8] = Op(Frame::op_pair_0260::<F, H>);
        table[0x50 | 0x91 << 8] = Op(Frame::op_pair_5091::<F, H>);
        table[0x16 | 0x81 << 8] = Op(Frame::op_pair_1681::<F, H>);
        table[0x01 | 0x92 << 8] = Op(Frame::op_pair_0192::<F, H>);
        table[0x16 | 0x60 << 8] = Op(Frame::op_pair_1660::<F, H>);
        table[0x80 | 0x15 << 8] = Op(Frame::op_pair_8015::<F, H>);
        table[0x51 | 0x80 << 8] = Op(Frame::op_pair_5180::<F, H>);
        table[0x90 | 0x80 << 8] = Op(Frame::op_pair_9080::<F, H>);
        table[0x84 | 0x01 << 8] = Op(Frame::op_pair_8401::<F, H>);
        table[0x03 | 0x90 << 8] = Op(Frame::op_pair_0390::<F, H>);
        table[0x1c | 0x90 << 8] = Op(Frame::op_pair_1c90::<F, H>);
        table[0x92 | 0x60 << 8] = Op(Frame::op_pair_9260::<F, H>);
        table[0x15 | 0x15 << 8] = Op(Frame::op_pair_1515::<F, H>);
        table[0x90 | 0x93 << 8] = Op(Frame::op_pair_9093::<F, H>);
        table[0x82 | 0x11 << 8] = Op(Frame::op_pair_8211::<F, H>);
        table[0x81 | 0x16 << 8] = Op(Frame::op_pair_8116::<F, H>);
        table[0x93 | 0x90 << 8] = Op(Frame::op_pair_9390::<F, H>);
        table[0x80 | 0x02 << 8] = Op(Frame::op_pair_8002::<F, H>);
        table[0x13 | 0x15 << 8] = Op(Frame::op_pair_1315::<F, H>);
        table[0x83 | 0x81 << 8] = Op(Frame::op_pair_8381::<F, H>);
        table[0x03 | 0x81 << 8] = Op(Frame::op_pair_0381::<F, H>);
        table[0x93 | 0x01 << 8] = Op(Frame::op_pair_9301::<F, H>);
        table[0x03 | 0x61 << 8] = Op(Frame::op_pair_0361::<F, H>);
        table[0x82 | 0x82 << 8] = Op(Frame::op_pair_8282::<F, H>);
        table[0x81 | 0x02 << 8] = Op(Frame::op_pair_8102::<F, H>);
        table[0x90 | 0x1c << 8] = Op(Frame::op_pair_901c::<F, H>);
        table[0x83 | 0x61 << 8] = Op(Frame::op_pair_8361::<F, H>);
        table[0x81 | 0x13 << 8] = Op(Frame::op_pair_8113::<F, H>);
        table[0x16 | 0x90 << 8] = Op(Frame::op_pair_1690::<F, H>);
        table[0x51 | 0x61 << 8] = Op(Frame::op_pair_5161::<F, H>);
        table[0x81 | 0x11 << 8] = Op(Frame::op_pair_8111::<F, H>);
        table[0x03 | 0x16 << 8] = Op(Frame::op_pair_0316::<F, H>);
        table[0x1c | 0x82 << 8] = Op(Frame::op_pair_1c82::<F, H>);
        table[0x82 | 0x16 << 8] = Op(Frame::op_pair_8216::<F, H>);
        table[0x02 | 0x93 << 8] = Op(Frame::op_pair_0293::<F, H>);
        table[0x50 | 0x92 << 8] = Op(Frame::op_pair_5092::<F, H>);
        table[0x01 | 0x1c << 8] = Op(Frame::op_pair_011c::<F, H>);
        table[0x1d | 0x61 << 8] = Op(Frame::op_pair_1d61::<F, H>);
        table[0x01 | 0x91 << 8] = Op(Frame::op_pair_0191::<F, H>);
        table[0x91 | 0x01 << 8] = Op(Frame::op_pair_9101::<F, H>);
        table[0x81 | 0x14 << 8] = Op(Frame::op_pair_8114::<F, H>);
        table[0x50 | 0x90 << 8] = Op(Frame::op_pair_5090::<F, H>);
        table[0x82 | 0x52 << 8] = Op(Frame::op_pair_8252::<F, H>);
        table[0x80 | 0x51 << 8] = Op(Frame::op_pair_8051::<F, H>);
        table[0x51 | 0x90 << 8] = Op(Frame::op_pair_5190::<F, H>);
        table[0x81 | 0x60 << 8] = Op(Frame::op_pair_8160::<F, H>);
        table[0x16 | 0x61 << 8] = Op(Frame::op_pair_1661::<F, H>);
        table[0x86 | 0x01 << 8] = Op(Frame::op_pair_8601::<F, H>);
        table[0x12 | 0x15 << 8] = Op(Frame::op_pair_1215::<F, H>);
        table[0x93 | 0x92 << 8] = Op(Frame::op_pair_9392::<F, H>);
        table[0x82 | 0x84 << 8] = Op(Frame::op_pair_8284::<F, H>);
        table[0x52 | 0x50 << 8] = Op(Frame::op_pair_5250::<F, H>);
        table[0x80 | 0x61 << 8] = Op(Frame::op_pair_8061::<F, H>);
        table[0x01 | 0x80 << 8] = Op(Frame::op_pair_0180::<F, H>);
        table[0x01 | 0x01 << 8] = Op(Frame::op_pair_0101::<F, H>);
        table[0x50 | 0x80 << 8] = Op(Frame::op_pair_5080::<F, H>);
        table[0x80 | 0x83 << 8] = Op(Frame::op_pair_8083::<F, H>);
        table[0x81 | 0x51 << 8] = Op(Frame::op_pair_8151::<F, H>);
        table[0x80 | 0x91 << 8] = Op(Frame::op_pair_8091::<F, H>);
        table[0x85 | 0x01 << 8] = Op(Frame::op_pair_8501::<F, H>);
        table[0x82 | 0x10 << 8] = Op(Frame::op_pair_8210::<F, H>);
        table[0x16 | 0x15 << 8] = Op(Frame::op_pair_1615::<F, H>);
        table[0x5f | 0x60 << 8] = Op(Frame::op_pair_5f60::<F, H>);
        table[0x03 | 0x12 << 8] = Op(Frame::op_pair_0312::<F, H>);
        table[0x82 | 0x03 << 8] = Op(Frame::op_pair_8203::<F, H>);
        table[0x84 | 0x61 << 8] = Op(Frame::op_pair_8461::<F, H>);
        table[0x52 | 0x61 << 8] = Op(Frame::op_pair_5261::<F, H>);
        table[0x91 | 0x82 << 8] = Op(Frame::op_pair_9182::<F, H>);
        table[0x51 | 0x81 << 8] = Op(Frame::op_pair_5181::<F, H>);
        table[0x52 | 0x56 << 8] = Op(Frame::op_pair_5256::<F, H>);
        table[0x93 | 0x50 << 8] = Op(Frame::op_pair_9350::<F, H>);
        table[0x17 | 0x61 << 8] = Op(Frame::op_pair_1761::<F, H>);
        table[0x81 | 0x15 << 8] = Op(Frame::op_pair_8115::<F, H>);
        table[0x81 | 0x83 << 8] = Op(Frame::op_pair_8183::<F, H>);
        table[0x12 | 0x61 << 8] = Op(Frame::op_pair_1261::<F, H>);
        table[0x1c | 0x80 << 8] = Op(Frame::op_pair_1c80::<F, H>);
        table[0x82 | 0x60 << 8] = Op(Frame::op_pair_8260::<F, H>);
        table[0x91 | 0x61 << 8] = Op(Frame::op_pair_9161::<F, H>);
        table[0x50 | 0x81 << 8] = Op(Frame::op_pair_5081::<F, H>);
        table[0x84 | 0x60 << 8] = Op(Frame::op_pair_8460::<F, H>);
        table[0x03 | 0x82 << 8] = Op(Frame::op_pair_0382::<F, H>);
        table[0x91 | 0x03 << 8] = Op(Frame::op_pair_9103::<F, H>);
        table[0x90 | 0x52 << 8] = Op(Frame::op_pair_9052::<F, H>);
        table[0x5f | 0x81 << 8] = Op(Frame::op_pair_5f81::<F, H>);
        table[0x91 | 0x60 << 8] = Op(Frame::op_pair_9160::<F, H>);
        table[0x83 | 0x03 << 8] = Op(Frame::op_pair_8303::<F, H>);
        table[0x83 | 0x82 << 8] = Op(Frame::op_pair_8382::<F, H>);
        table[0x87 | 0x01 << 8] = Op(Frame::op_pair_8701::<F, H>);
        table[0x90 | 0x83 << 8] = Op(Frame::op_pair_9083::<F, H>);
        table[0x01 | 0x16 << 8] = Op(Frame::op_pair_0116::<F, H>);
        table[0x16 | 0x82 << 8] = Op(Frame::op_pair_1682::<F, H>);
        table[0x5f | 0x61 << 8] = Op(Frame::op_pair_5f61::<F, H>);
        table[0x01 | 0x81 << 8] = Op(Frame::op_pair_0181::<F, H>);
        table[0x90 | 0x92 << 8] = Op(Frame::op_pair_9092::<F, H>);
        table[0x5b | 0x61 << 8] = Op(Frame::op_pair_5b61::<F, H>);
        table[0x83 | 0x83 << 8] = Op(Frame::op_pair_8383::<F, H>);
        table[0x84 | 0x03 << 8] = Op(Frame::op_pair_8403::<F, H>);
        table[0x51 | 0x91 << 8] = Op(Frame::op_pair_5191::<F, H>);
        table[0x83 | 0x60 << 8] = Op(Frame::op_pair_8360::<F, H>);
        table[0x80 | 0x80 << 8] = Op(Frame::op_pair_8080::<F, H>);
        table[0x92 | 0x90 << 8] = Op(Frame::op_pair_9290::<F, H>);
        table[0x15 | 0x80 << 8] = Op(Frame::op_pair_1580::<F, H>);
        table[0x51 | 0x83 << 8] = Op(Frame::op_pair_5183::<F, H>);
        table[0x85 | 0x61 << 8] = Op(Frame::op_pair_8561::<F, H>);
        table[0x90 | 0x04 << 8] = Op(Frame::op_pair_9004::<F, H>);
        table[0x01 | 0x82 << 8] = Op(Frame::op_pair_0182::<F, H>);
        table[0x50 | 0x82 << 8] = Op(Frame::op_pair_5082::<F, H>);
        table[0x14 | 0x15 << 8] = Op(Frame::op_pair_1415::<F, H>);
        table[0x19 | 0x82 << 8] = Op(Frame::op_pair_1982::<F, H>);
        table[0x16 | 0x91 << 8] = Op(Frame::op_pair_1691::<F, H>);
        table[0x52 | 0x90 << 8] = Op(Frame::op_pair_5290::<F, H>);
        table[0x86 | 0x61 << 8] = Op(Frame::op_pair_8661::<F, H>);
        table[0x81 | 0x84 << 8] = Op(Frame::op_pair_8184::<F, H>);
        table[0x16 | 0x73 << 8] = Op(Frame::op_pair_1673::<F, H>);
        table[0x85 | 0x60 << 8] = Op(Frame::op_pair_8560::<F, H>);
        table[0x04 | 0x90 << 8] = Op(Frame::op_pair_0490::<F, H>);
        table[0x11 | 0x17 << 8] = Op(Frame::op_pair_1117::<F, H>);
        table[0x82 | 0x02 << 8] = Op(Frame::op_pair_8202::<F, H>);
        table[0x5b | 0x60 << 8] = Op(Frame::op_pair_5b60::<F, H>);
        table[0x94 | 0x50 << 8] = Op(Frame::op_pair_9450::<F, H>);
        table[0x50 | 0x5b << 8] = Op(Frame::op_pair_505b::<F, H>);
        table[0x19 | 0x16 << 8] = Op(Frame::op_pair_1916::<F, H>);
        table[0x81 | 0x03 << 8] = Op(Frame::op_pair_8103::<F, H>);
        table[0x5b | 0x50 << 8] = Op(Frame::op_pair_5b50::<F, H>);
        table[0x90 | 0x82 << 8] = Op(Frame::op_pair_9082::<F, H>);
        table[0x90 | 0x03 << 8] = Op(Frame::op_pair_9003::<F, H>);
        table[0x52 | 0x01 << 8] = Op(Frame::op_pair_5201::<F, H>);
        table[0x83 | 0x16 << 8] = Op(Frame::op_pair_8316::<F, H>);
        table[0x50 | 0x03 << 8] = Op(Frame::op_pair_5003::<F, H>);
        table[0x51 | 0x16 << 8] = Op(Frame::op_pair_5116::<F, H>);
        table[0x81 | 0x12 << 8] = Op(Frame::op_pair_8112::<F, H>);
        table[0x01 | 0x84 << 8] = Op(Frame::op_pair_0184::<F, H>);
        table[0x82 | 0x5a << 8] = Op(Frame::op_pair_825a::<F, H>);
        table[0x5a | 0x61 << 8] = Op(Frame::op_pair_5a61::<F, H>);
        table[0x83 | 0x52 << 8] = Op(Frame::op_pair_8352::<F, H>);
        table[0x16 | 0x80 << 8] = Op(Frame::op_pair_1680::<F, H>);
        table[0x94 | 0x93 << 8] = Op(Frame::op_pair_9493::<F, H>);
        table[0x82 | 0x90 << 8] = Op(Frame::op_pair_8290::<F, H>);
        table[0x91 | 0x52 << 8] = Op(Frame::op_pair_9152::<F, H>);
        table[0x03 | 0x60 << 8] = Op(Frame::op_pair_0360::<F, H>);
        table[0x84 | 0x84 << 8] = Op(Frame::op_pair_8484::<F, H>);
        table[0x91 | 0x81 << 8] = Op(Frame::op_pair_9181::<F, H>);
        table[0x5f | 0x52 << 8] = Op(Frame::op_pair_5f52::<F, H>);
        table[0x16 | 0x17 << 8] = Op(Frame::op_pair_1617::<F, H>);
        table[0x01 | 0x93 << 8] = Op(Frame::op_pair_0193::<F, H>);
        table[0x15 | 0x90 << 8] = Op(Frame::op_pair_1590::<F, H>);
        table[0x15 | 0x82 << 8] = Op(Frame::op_pair_1582::<F, H>);
        table[0x81 | 0x85 << 8] = Op(Frame::op_pair_8185::<F, H>);
        table[0x01 | 0x12 << 8] = Op(Frame::op_pair_0112::<F, H>);
        table[0x14 | 0x17 << 8] = Op(Frame::op_pair_1417::<F, H>);
        table[0x52 | 0x80 << 8] = Op(Frame::op_pair_5280::<F, H>);
        table[0x92 | 0x83 << 8] = Op(Frame::op_pair_9283::<F, H>);
        table[0x1c | 0x60 << 8] = Op(Frame::op_pair_1c60::<F, H>);
        table[0x90 | 0x63 << 8] = Op(Frame::op_pair_9063::<F, H>);
        table[0x84 | 0x52 << 8] = Op(Frame::op_pair_8452::<F, H>);
        table[0x03 | 0x01 << 8] = Op(Frame::op_pair_0301::<F, H>);
        table[0x92 | 0x61 << 8] = Op(Frame::op_pair_9261::<F, H>);
        table[0x91 | 0x16 << 8] = Op(Frame::op_pair_9116::<F, H>);
        table[0x17 | 0x15 << 8] = Op(Frame::op_pair_1715::<F, H>);
        table[0x02 | 0x81 << 8] = Op(Frame::op_pair_0281::<F, H>);
        table[0x5f | 0x80 << 8] = Op(Frame::op_pair_5f80::<F, H>);
        table[0x80 | 0x84 << 8] = Op(Frame::op_pair_8084::<F, H>);
        table[0x82 | 0x51 << 8] = Op(Frame::op_pair_8251::<F, H>);
        table[0x82 | 0x04 << 8] = Op(Frame::op_pair_8204::<F, H>);
        table[0x85 | 0x85 << 8] = Op(Frame::op_pair_8585::<F, H>);
        table[0x1b | 0x81 << 8] = Op(Frame::op_pair_1b81::<F, H>);
        table[0x16 | 0x92 << 8] = Op(Frame::op_pair_1692::<F, H>);
        table[0x16 | 0x14 << 8] = Op(Frame::op_pair_1614::<F, H>);
        table[0x84 | 0x14 << 8] = Op(Frame::op_pair_8414::<F, H>);
        table[0x10 | 0x67 << 8] = Op(Frame::op_pair_1067::<F, H>);
        table[0x83 | 0x10 << 8] = Op(Frame::op_pair_8310::<F, H>);
        table[0x5f | 0x5f << 8] = Op(Frame::op_pair_5f5f::<F, H>);
        table[0x51 | 0x82 << 8] = Op(Frame::op_pair_5182::<F, H>);
        table[0x5f | 0x83 << 8] = Op(Frame::op_pair_5f83::<F, H>);
        table[0x92 | 0x01 << 8] = Op(Frame::op_pair_9201::<F, H>);
        table[0x19 | 0x60 << 8] = Op(Frame::op_pair_1960::<F, H>);
        table[0x83 | 0x11 << 8] = Op(Frame::op_pair_8311::<F, H>);
        table[0x82 | 0x15 << 8] = Op(Frame::op_pair_8215::<F, H>);
        table[0x01 | 0x11 << 8] = Op(Frame::op_pair_0111::<F, H>);
        table[0x83 | 0x85 << 8] = Op(Frame::op_pair_8385::<F, H>);
        table[0x16 | 0x56 << 8] = Op(Frame::op_pair_1656::<F, H>);
        table[0x04 | 0x60 << 8] = Op(Frame::op_pair_0460::<F, H>);
        table[0x95 | 0x50 << 8] = Op(Frame::op_pair_9550::<F, H>);
        table[0x5f | 0x51 << 8] = Op(Frame::op_pair_5f51::<F, H>);
        table[0x84 | 0x81 << 8] = Op(Frame::op_pair_8481::<F, H>);
        table[0x52 | 0x82 << 8] = Op(Frame::op_pair_5282::<F, H>);
        table[0x5f | 0x82 << 8] = Op(Frame::op_pair_5f82::<F, H>);
        table[0x93 | 0x84 << 8] = Op(Frame::op_pair_9384::<F, H>);
        table[0x81 | 0x86 << 8] = Op(Frame::op_pair_8186::<F, H>);
        table[0x52 | 0x5f << 8] = Op(Frame::op_pair_525f::<F, H>);
        table[0x93 | 0x61 << 8] = Op(Frame::op_pair_9361::<F, H>);
        table[0x16 | 0x7f << 8] = Op(Frame::op_pair_167f::<F, H>);
        table[0x87 | 0x61 << 8] = Op(Frame::op_pair_8761::<F, H>);
        table[0x02 | 0x01 << 8] = Op(Frame::op_pair_0201::<F, H>);
        table[0x52 | 0x91 << 8] = Op(Frame::op_pair_5291::<F, H>);
        table[0x0b | 0x90 << 8] = Op(Frame::op_pair_0b90::<F, H>);
        table[0x52 | 0x7f << 8] = Op(Frame::op_pair_527f::<F, H>);
        table[0x90 | 0x1b << 8] = Op(Frame::op_pair_901b::<F, H>);
        table[0x50 | 0x73 << 8] = Op(Frame::op_pair_5073::<F, H>);
        table[0x50 | 0x83 << 8] = Op(Frame::op_pair_5083::<F, H>);
        table[0x03 | 0x83 << 8] = Op(Frame::op_pair_0383::<F, H>);
        table[0x50 | 0x5f << 8] = Op(Frame::op_pair_505f::<F, H>);
        table[0x86 | 0x86 << 8] = Op(Frame::op_pair_8686::<F, H>);
        table[0x51 | 0x85 << 8] = Op(Frame::op_pair_5185::<F, H>);
        table[0x04 | 0x14 << 8] = Op(Frame::op_pair_0414::<F, H>);
        table[0x01 | 0x83 << 8] = Op(Frame::op_pair_0183::<F, H>);
        table[0x10 | 0x60 << 8] = Op(Frame::op_pair_1060::<F, H>);
        table[0x5f | 0x73 << 8] = Op(Frame::op_pair_5f73::<F, H>);
        table[0x51 | 0x01 << 8] = Op(Frame::op_pair_5101::<F, H>);
        table[0x51 | 0x03 << 8] = Op(Frame::op_pair_5103::<F, H>);
        table[0x52 | 0x63 << 8] = Op(Frame::op_pair_5263::<F, H>);
        table[0x81 | 0x1d << 8] = Op(Frame::op_pair_811d::<F, H>);
        table[0x12 | 0x81 << 8] = Op(Frame::op_pair_1281::<F, H>);
        table[0x5f | 0x62 << 8] = Op(Frame::op_pair_5f62::<F, H>);
        table[0x5a | 0x60 << 8] = Op(Frame::op_pair_5a60::<F, H>);
        table[0x5a | 0x10 << 8] = Op(Frame::op_pair_5a10::<F, H>);
        table[0x1d | 0x81 << 8] = Op(Frame::op_pair_1d81::<F, H>);
        table[0x5a | 0x11 << 8] = Op(Frame::op_pair_5a11::<F, H>);
        table[0x52 | 0x59 << 8] = Op(Frame::op_pair_5259::<F, H>);
        table[0x59 | 0x5f << 8] = Op(Frame::op_pair_595f::<F, H>);
        table[0x03 | 0x56 << 8] = Op(Frame::op_pair_0356::<F, H>);
        table[0x03 | 0x57 << 8] = Op(Frame::op_pair_0357::<F, H>);
        table[0x11 | 0x63 << 8] = Op(Frame::op_pair_1163::<F, H>);
        table[0x58 | 0x03 << 8] = Op(Frame::op_pair_5803::<F, H>);
        table[0x58 | 0x58 << 8] = Op(Frame::op_pair_5858::<F, H>);
        table[0x59 | 0x59 << 8] = Op(Frame::op_pair_5959::<F, H>);
        table[0x5a | 0x06 << 8] = Op(Frame::op_pair_5a06::<F, H>);
        table[0x81 | 0x17 << 8] = Op(Frame::op_pair_8117::<F, H>);
        table[0x81 | 0x18 << 8] = Op(Frame::op_pair_8118::<F, H>);
        table[0x1c | 0x81 << 8] = Op(Frame::op_pair_1c81::<F, H>);
        table[0x87 | 0x87 << 8] = Op(Frame::op_pair_8787::<F, H>);
        table[0x88 | 0x88 << 8] = Op(Frame::op_pair_8888::<F, H>);
        table[0x89 | 0x89 << 8] = Op(Frame::op_pair_8989::<F, H>);
        table[0x8a | 0x8a << 8] = Op(Frame::op_pair_8a8a::<F, H>);
        table[0x8b | 0x8b << 8] = Op(Frame::op_pair_8b8b::<F, H>);
        table[0x8c | 0x8c << 8] = Op(Frame::op_pair_8c8c::<F, H>);
        table[0x8d | 0x8d << 8] = Op(Frame::op_pair_8d8d::<F, H>);
        table[0x8e | 0x8e << 8] = Op(Frame::op_pair_8e8e::<F, H>);
        table[0x8f | 0x8f << 8] = Op(Frame::op_pair_8f8f::<F, H>);
        table[0x90 | 0x90 << 8] = Op(Frame::op_pair_9090::<F, H>);
        table[0x91 | 0x91 << 8] = Op(Frame::op_pair_9191::<F, H>);
        table[0x92 | 0x92 << 8] = Op(Frame::op_pair_9292::<F, H>);
        table[0x93 | 0x93 << 8] = Op(Frame::op_pair_9393::<F, H>);
        table[0x94 | 0x94 << 8] = Op(Frame::op_pair_9494::<F, H>);
        table[0x95 | 0x95 << 8] = Op(Frame::op_pair_9595::<F, H>);
        table[0x96 | 0x96 << 8] = Op(Frame::op_pair_9696::<F, H>);
        table[0x97 | 0x97 << 8] = Op(Frame::op_pair_9797::<F, H>);
        table[0x98 | 0x98 << 8] = Op(Frame::op_pair_9898::<F, H>);
        table[0x99 | 0x99 << 8] = Op(Frame::op_pair_9999::<F, H>);
        table[0x9a | 0x9a << 8] = Op(Frame::op_pair_9a9a::<F, H>);
        table[0x9b | 0x9b << 8] = Op(Frame::op_pair_9b9b::<F, H>);
        table[0x9c | 0x9c << 8] = Op(Frame::op_pair_9c9c::<F, H>);
        table[0x9d | 0x9d << 8] = Op(Frame::op_pair_9d9d::<F, H>);
        table[0x9e | 0x9e << 8] = Op(Frame::op_pair_9e9e::<F, H>);
        table[0x9f | 0x9f << 8] = Op(Frame::op_pair_9f9f::<F, H>);
        if H::STATE {
            table[0x34 | 0x80 << 8] = Op(Frame::op_pair_3480::<F, H>);
            table[0x33 | 0x73 << 8] = Op(Frame::op_pair_3373::<F, H>);
            table[0x52 | 0x34 << 8] = Op(Frame::op_pair_5234::<F, H>);
            table[0x33 | 0x33 << 8] = Op(Frame::op_pair_3333::<F, H>);
            table[0x32 | 0x32 << 8] = Op(Frame::op_pair_3232::<F, H>);
            table[0x44 | 0x44 << 8] = Op(Frame::op_pair_4444::<F, H>);
            table[0x47 | 0x47 << 8] = Op(Frame::op_pair_4747::<F, H>);
        }
        table
    };
}

impl<'c> Frame<'c> {
    /// [`Frame::run_with`]: runs the frame from its saved registers until it halts. On ZisK the
    /// first handler's call is the run's only call, and every later opcode is reached by a jump;
    /// on the host this loop is the trampoline.
    #[allow(unknown_lints, clippy::large_unopt_stack_frames)]
    pub(super) fn drive<F: Fork, H: Host>(&mut self, host: &mut H) -> Halt {
        // A frame starting (at `pc` 0) may run for another host than its last run's: its words
        // go. A frame resuming after a child, past the CALL or CREATE that spawned it, keeps
        // them, as its message and its transaction's and block's environments are those of its
        // last run; only its balance, which the child may have moved, is read again.
        if self.pc == 0 {
            self.words.clear();
        } else {
            self.forget_own_balance();
        }
        self.host = (host as *mut H).cast();
        let table: &[Op<'c>; 65536] = &Table::<'c, F, H>::OPS;
        let table = table.as_ptr();
        let code_start = self.code().start();
        self.code_start = code_start;
        let base = self.stack.as_mut_ptr();
        // The last slot; a push onto it overflows.
        let last = base.wrapping_add(self.stack.len().wrapping_sub(1));
        let ip = code_start.wrapping_add(self.pc);
        // The top item, one slot below `base` when the stack is empty, so taking one item checks
        // `top` against `base` itself.
        let top = base.wrapping_add(self.height).wrapping_sub(1);
        let gas = self.gas;
        // SAFETY: a saved `pc` is within the padded code buffer, which holds the byte after it
        // too, and the table holds 65,536 handlers; the registers are the frame's, as the
        // handlers require.
        unsafe {
            let first = *table.add(usize::from(pair_at(ip)));
            #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
            {
                (first.0)(self, ip, top, gas, base, last, table)
            }
            #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
            {
                let mut out = (first.0)(self, ip, top, gas, base, last, table);
                loop {
                    match out {
                        Out::Halt(halt) => return halt,
                        Out::Next(next, r) => {
                            out = (next.0)(self, r.ip, r.top, r.gas, r.base, r.last, r.table)
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fork::Amsterdam;

    /// The halt, pc, gas left and stack of `code` run with `gas` on the threaded handlers, and
    /// on the reference loop with every opcode alone.
    fn both(code: &[u8], gas: u64) -> [(Halt, usize, u64, Vec<Word>); 2] {
        let code = Code::new(code);
        let mut pool = Pool::default();
        let mut outcomes = Vec::new();
        for threaded in [true, false] {
            let mut frame = Frame::new(&code, gas, pool.take());
            let halt = if threaded {
                frame.run::<Amsterdam>()
            } else {
                frame.run_dispatch::<Amsterdam, NoState, false>(&mut NoState)
            };
            outcomes.push((halt, frame.pc, frame.gas_left(), frame.stack().to_vec()));
            pool.give(frame.into_buffers());
        }
        [outcomes.remove(0), outcomes.remove(0)]
    }

    /// MSTORE8 in the memory, past its end within the buffer's room and past the room, at an
    /// offset no memory reaches, and short of gas for its expansion: as on the reference loop,
    /// and the byte where the spec puts it.
    #[test]
    fn mstore8_ends_as_on_the_reference_loop_on_every_growth_path() {
        // PUSH1 0xab; PUSH32 offset; MSTORE8; PUSH32 offset rounded down; MLOAD; MSIZE; STOP.
        let code = |offset: [u8; 32]| {
            let mut aligned = offset;
            aligned[31] &= !31;
            let mut code = vec![0x60, 0xab, 0x7f];
            code.extend(offset);
            code.extend([0x53, 0x7f]);
            code.extend(aligned);
            code.extend([0x51, 0x59, 0x00]);
            code
        };
        let at = |offset: u64| {
            let mut bytes = [0u8; 32];
            bytes[24..].copy_from_slice(&offset.to_be_bytes());
            bytes
        };
        for offset in [0u64, 31, 32, 33, 4_095, 100_000, 3_000_000] {
            for gas in [30_000_000, 21, 22, 23, 1_000] {
                let [threaded, reference] = both(&code(at(offset)), gas);
                assert_eq!(threaded, reference, "offset {offset}, gas {gas}");
                if gas == 30_000_000 {
                    assert_eq!(threaded.0, Halt::Stop, "offset {offset}");
                    let mut word = [0u8; 32];
                    word[(offset % 32) as usize] = 0xab;
                    let msize = (offset / 32 + 1) * 32;
                    let expected = vec![U256::from_be_bytes(&word).0, [msize, 0, 0, 0]];
                    assert_eq!(threaded.3, expected, "offset {offset}");
                }
            }
        }
        let mut huge = [0xff; 32];
        huge[0] = 0x01;
        let [threaded, reference] = both(&code(huge), 30_000_000);
        assert_eq!(threaded, reference);
        assert_eq!(threaded.0, OUT_OF_GAS);
    }

    /// MSTORE and MLOAD on both sides of the memory's end: inside, on its last word, a byte to
    /// a word past it, far past it, at an offset a high limb puts past 2^64, and short of gas
    /// for the expansion. As on the reference loop, with the word, the memory size and the gas
    /// the spec gives (`memory.py`: 3 gas, and `3w + w^2 / 512` for the words the access adds).
    #[test]
    fn mload_and_mstore_end_as_on_the_reference_loop_on_every_growth_path() {
        let word_of = |value: u64| {
            let mut bytes = [0u8; 32];
            bytes[24..].copy_from_slice(&value.to_be_bytes());
            bytes
        };
        let words_cost = |words: u64| 3 * words + words * words / 512;
        // A first MSTORE of 0x11.. sizes the memory to `size`, then op at `offset` (MSTORE of
        // 0xab.. or MLOAD), then MLOAD at `offset` and MSIZE.
        let code = |size: u64, offset: [u8; 32], store: bool| {
            let mut code = vec![0x7f];
            code.extend([0x11; 32]);
            code.push(0x7f);
            code.extend(word_of(size - 32));
            code.push(0x52);
            if store {
                code.push(0x7f);
                code.extend([0xab; 32]);
            }
            code.push(0x7f);
            code.extend(offset);
            code.push(if store { 0x52 } else { 0x51 });
            if store {
                code.push(0x7f);
                code.extend(offset);
                code.push(0x51);
            }
            code.extend([0x59, 0x00]);
            code
        };
        for size in [32u64, 64, 96, 4_096] {
            for offset in [
                0,
                size.saturating_sub(33),
                size - 32,
                size - 31,
                size - 1,
                size,
                size + 1,
                size + 31,
                size + 32,
                size + 100_000,
                3_000_000,
            ] {
                for store in [true, false] {
                    for gas in [30_000_000, 40, 120, 1_000] {
                        let program = code(size, word_of(offset), store);
                        let [threaded, reference] = both(&program, gas);
                        assert_eq!(threaded, reference, "{size} {offset} {store} {gas}");
                        if gas != 30_000_000 {
                            continue;
                        }
                        assert_eq!(threaded.0, Halt::Stop, "{size} {offset} {store}");
                        // The memory the model holds: 0x11 in [size - 32, size), and 0xab over
                        // [offset, offset + 32) for a store.
                        let msize = size.max((offset + 32).div_ceil(32) * 32);
                        let byte = |at: u64| {
                            if store && (offset..offset + 32).contains(&at) {
                                0xab
                            } else if (size - 32..size).contains(&at) {
                                0x11
                            } else {
                                0
                            }
                        };
                        let loaded: [u8; 32] = (offset..offset + 32)
                            .map(byte)
                            .collect::<Vec<u8>>()
                            .try_into()
                            .unwrap();
                        let expected = vec![U256::from_be_bytes(&loaded).0, [msize, 0, 0, 0]];
                        assert_eq!(threaded.3, expected, "{size} {offset} {store}");
                        // PUSH32s, MSTOREs and MLOADs at 3 each, MSIZE 2, and the memory.
                        let ops = if store { 8 } else { 5 };
                        let used = 3 * ops + 2 + words_cost(msize / 32);
                        assert_eq!(30_000_000 - threaded.2, used, "{size} {offset} {store}");
                    }
                }
            }
        }
        let mut huge = [0xff; 32];
        huge[0] = 0x01;
        for store in [true, false] {
            let [threaded, reference] = both(&code(64, huge, store), 30_000_000);
            assert_eq!(threaded, reference, "{store}");
            assert_eq!(threaded.0, OUT_OF_GAS, "{store}");
            // A high limb set over a low one inside the memory or past it: out of gas.
            for (byte, low) in [(0, 64), (0, 0), (8, 0), (16, 32), (23, 0)] {
                let mut high = word_of(low);
                high[byte] = 0x01;
                let [threaded, reference] = both(&code(64, high, store), 30_000_000);
                assert_eq!(threaded, reference, "{store} {byte} {low}");
                assert_eq!(threaded.0, OUT_OF_GAS, "{store} {byte} {low}");
            }
        }
    }

    /// Runs of millions of opcodes end as on the reference loop: a jump back to the same
    /// JUMPDEST until the gas runs out, and a counted loop through JUMPI, arithmetic and
    /// memory that stops when its counter reaches zero.
    #[test]
    fn long_loops_end_as_on_the_reference_loop() {
        // 0: JUMPDEST; PUSH1 0; JUMP. 12 gas a round: a million rounds and a fraction.
        let spin = [0x5b, 0x60, 0x00, 0x56];
        let [threaded, reference] = both(&spin, 12_000_005);
        assert_eq!(threaded, reference);
        assert_eq!(threaded.0, OUT_OF_GAS);
        assert_eq!(threaded.2, 0);

        // PUSH3 rounds; 4: JUMPDEST; PUSH1 1; SWAP1; SUB; DUP1; DUP1; PUSH1 0; MSTORE; ISZERO;
        // ISZERO; PUSH1 4; JUMPI; STOP. Counts down, storing the counter in memory, and jumps
        // back while it is not zero: 41 gas a round.
        let rounds: u32 = 300_000;
        let mut counted = vec![0x62];
        counted.extend_from_slice(&rounds.to_be_bytes()[1..]);
        counted.extend([
            0x5b, 0x60, 0x01, 0x90, 0x03, 0x80, 0x80, 0x60, 0x00, 0x52, 0x15, 0x15, 0x60, 0x04,
            0x57, 0x00,
        ]);
        let [threaded, reference] = both(&counted, 30_000_000);
        assert_eq!(threaded, reference);
        assert_eq!(threaded.0, Halt::Stop);
        assert_eq!(threaded.3, vec![[0; 4]]);
        assert!(
            threaded.2 < 30_000_000 - 40 * u64::from(rounds),
            "{}",
            threaded.2
        );
    }
}
