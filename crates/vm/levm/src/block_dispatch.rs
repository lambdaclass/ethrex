//! Block dispatch: runs analyzed code (see [`crate::analysis`]) a basic block at a time.
//!
//! At a block's entry one check covers the whole block: enough gas for its static total, and a
//! stack depth inside the bounds where none of its opcodes can underflow or overflow. If the
//! check passes, the static gas is charged once and the block's inline opcodes run without
//! per-opcode gas or stack checks. If it fails, the frame continues on the opcode table from
//! the block's first opcode: some opcode of the block is bound to raise an exceptional halt
//! (the gas or a stack bound cannot last to the block's end, and nothing in a block can end
//! it early except such a halt), and the opcode table raises exactly that error, at that
//! opcode, from exactly the state it would have reached on its own.
//!
//! The blocks run in one loop that keeps `pc`, the gas left and the stack offset in locals,
//! and writes them back to the frame only when it hands over to the opcode table. A
//! `JUMP`/`JUMPI` to a constant destination goes straight to the block the analysis resolved
//! for it, and `PUSH1`..`PUSH8` load their immediate as one 64-bit word.
//!
//! # Invariants
//!
//! - **Exact gas wherever it is observable.** Only the static gas of opcodes that run inline
//!   is charged ahead, and every inline opcode is one whose behavior does not depend on the
//!   remaining gas. A block ends at the first opcode that is not inline. That opcode runs on
//!   the opcode table, which charges all of its gas, when everything charged ahead belongs to
//!   opcodes that already ran: it sees exactly the gas the opcode table alone would give it.
//!   This covers GAS, the CALL and CREATE families (63/64 forwarding), SSTORE (the EIP-2200
//!   sentry), RETURN/REVERT/STOP (gas returned to the caller), memory expansion, cold and warm
//!   accesses, copies, EXP, KECCAK256, LOG and any EIP-8037 state gas.
//! - **The fast path never raises an error.** An inline JUMP/JUMPI whose destination is
//!   invalid credits back its own static gas (the last charged ahead) and lets the opcode
//!   table run it from its own pc, so the error, the pc, the gas, the stack and the memory
//!   are those of the opcode table alone. MLOAD/MSTORE close their block with their static
//!   gas charged ahead and run inline only on a word already inside the frame's memory, which
//!   costs exactly that; otherwise they credit it back and the opcode table runs them with
//!   the exact gas, expansion and errors included.
//! - **Constant jumps.** A jump the analysis resolved lands in the block starting at the
//!   constant a `PUSH1`/`PUSH2` pushed right before it, which the analysis checked is a valid
//!   jump destination; the jump pops that constant without reading it.
//! - **Frames.** A frame only leaves the block dispatch at a block boundary: when an opcode
//!   on the table switches frames or ends the frame. A frame resumed after a child returns
//!   resumes at the block after its CALL or CREATE. A frame that falls back to the opcode
//!   table stays on it until it ends, along with any frames it opens.
//! - **When it runs.** Only from Shanghai on (the analysis assumes `PUSH0` is valid), never
//!   with a struct-log tracer, the validation observer, `perf_opcode_timings` or debug mode
//!   (whose MSTORE intercepts writes): those keep the classic loop, unchanged. zkVM guests
//!   (the `sp1`, `risc0`, `zisk` and `openvm` features, or a RISC-V target) keep it too:
//!   they run each bytecode a few times, under allocators that never free. Code without
//!   an analysis (initcode, empty code, code over the analysis budget) runs on the opcode
//!   table.

use crate::{
    analysis::{self, AnalysisError, AnalyzedCode, NO_TARGET},
    constants::STACK_LIMIT,
    errors::{ContextResult, OpcodeResult, VMError},
    gas_cost,
    opcode_handlers::{
        arithmetic::{sign_extend, wrapping_mul},
        bitwise_comparison::{shift_left, shift_right, store_u64},
    },
    vm::VM,
};
use ethrex_common::{
    U256,
    types::Fork,
    utils::{u256_from_big_endian_const, u256_to_big_endian},
};
use ethrex_crypto::{Crypto, u256_div};
use std::cell::OnceCell;

impl<'a> VM<'a> {
    /// Whether this execution runs on the block dispatch. See the module docs.
    pub(crate) fn block_dispatch_enabled(&self) -> bool {
        self.analyzed_dispatch
            && !cfg!(any(
                feature = "perf_opcode_timings",
                feature = "sp1",
                feature = "risc0",
                feature = "zisk",
                feature = "openvm",
                target_arch = "riscv32",
                target_arch = "riscv64"
            ))
            && !self.debug_mode.enabled
            && self.env.config.fork >= Fork::Shanghai
    }

    /// Runs the transaction's frames until the initial one ends, analyzed frames on the block
    /// dispatch and the others on the opcode table.
    pub(crate) fn run_blocks(&mut self) -> Result<ContextResult, VMError> {
        let mut error = OnceCell::<VMError>::new();
        loop {
            let finished = match self.current_frame_analysis() {
                Some(analysis) => {
                    // SAFETY: see `current_frame_analysis`.
                    #[expect(unsafe_code, reason = "see current_frame_analysis")]
                    let analysis = unsafe { &*analysis };
                    self.run_frame_blocks(analysis, &mut error)?
                }
                None => self.run_frame_on_table(&mut error)?,
            };
            if let Some(result) = finished {
                return Ok(result);
            }
        }
    }

    /// The analysis of the current frame's code, analyzing it on its first execution.
    ///
    /// Returned as a pointer so the frame can be mutated while it is read. It points into the
    /// analysis slot of the current frame's `Code`, a shared allocation the frame's `bytecode`
    /// keeps alive, filled once and never emptied. [`VM::run_frame_blocks`] reads it only
    /// while that frame is the current frame: it returns as soon as the frame ends or another
    /// frame becomes current.
    fn current_frame_analysis(&self) -> Option<*const AnalyzedCode> {
        let code = &self.current_call_frame.bytecode;
        let slot = code.analysis_slot()?;
        let value = match slot.get() {
            Some(value) => value,
            None => match analysis::analyze(code) {
                Ok(analyzed) => slot.get_or_set(Box::new(analyzed))?,
                // Retried on the code's next execution.
                Err(AnalysisError::OverBudget) => return None,
                // Marks the code so it is not analyzed again.
                Err(AnalysisError::Unsupported) => slot.get_or_set(Box::new(()))?,
            },
        };
        value.downcast_ref::<AnalyzedCode>().map(std::ptr::from_ref)
    }

    /// Ends the current frame after its last opcode halted, as the classic loop does.
    /// Returns the transaction's result when it was the initial frame; otherwise the parent
    /// frame is current again.
    fn finish_frame(
        &mut self,
        error: &mut OnceCell<VMError>,
    ) -> Result<Option<ContextResult>, VMError> {
        let result = match error.take() {
            None => self.handle_opcode_result()?,
            Some(error) => self.handle_opcode_error(error)?,
        };
        if self.is_initial_call_frame() {
            self.handle_state_backup(&result, !self.preserve_top_level_backup)?;
            return Ok(Some(result));
        }
        self.handle_return(&result)?;
        Ok(None)
    }

    /// Runs the current frame on the opcode table from its `pc` until it ends, along with
    /// every frame it opens meanwhile.
    fn run_frame_on_table(
        &mut self,
        error: &mut OnceCell<VMError>,
    ) -> Result<Option<ContextResult>, VMError> {
        let depth = self.call_frames.len();
        let table = self.opcode_table;
        loop {
            let opcode = self.current_call_frame.next_opcode();
            self.advance_pc();
            #[allow(clippy::indexing_slicing, reason = "256-entry table indexed by a byte")]
            let result = table[usize::from(opcode)].call(self, error);
            if let OpcodeResult::Continue = result {
                continue;
            }
            if let Some(result) = self.finish_frame(error)? {
                return Ok(Some(result));
            }
            if self.call_frames.len() < depth {
                return Ok(None);
            }
        }
    }

    /// Runs the current frame block by block from its `pc`, which is a block start (the
    /// frame's entry, or right after the opcode it resumes from). Returns when the frame ends
    /// or another frame becomes current: the transaction's result if it ended.
    ///
    /// `pc`, the gas left and the stack offset live in locals while the frame runs here. They
    /// go back to the frame before anything else can read them: an opcode on the table, a
    /// fallback to the table, or the frame's end.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        reason = "stack offsets are within the bounds the block's entry check established, \
                  pc within the padded code, gas above the block's static total"
    )]
    #[expect(
        unsafe_code,
        reason = "stack slots are within the bounds the block's entry check established; \
                  code reads are within the padded code"
    )]
    fn run_frame_blocks(
        &mut self,
        analysis: &AnalyzedCode,
        error: &mut OnceCell<VMError>,
    ) -> Result<Option<ContextResult>, VMError> {
        let depth = self.call_frames.len();
        let table = self.opcode_table;
        let frame = &mut self.current_call_frame;
        // Both stay put while this frame is current: the code is immutable and shared, and
        // the stack is the frame's own boxed array.
        let code = frame.bytecode.dispatch_buf().as_ptr();
        let values = frame.stack.values.as_mut_ptr();
        let mut pc = frame.pc;
        let mut gas = frame.gas_remaining;
        let mut sp = frame.stack.offset;

        // Writes the locals back to the frame.
        macro_rules! store {
            () => {{
                let frame = &mut self.current_call_frame;
                frame.pc = pc;
                frame.gas_remaining = gas;
                frame.stack.offset = sp;
            }};
        }
        // Reads them back after an opcode on the table ran.
        macro_rules! load {
            () => {{
                let frame = &self.current_call_frame;
                pc = frame.pc;
                gas = frame.gas_remaining;
                sp = frame.stack.offset;
            }};
        }
        // Runs the rest of the frame on the opcode table, from the state in the locals.
        macro_rules! to_table {
            () => {{
                store!();
                return self.run_frame_on_table(error);
            }};
        }
        // Runs the opcode at `pc` on the table, with `pc` past it as the table expects, then
        // goes on with the block that starts where the opcode left `pc`.
        macro_rules! on_table {
            ($op:expr, $index:ident, $blocks:lifetime) => {{
                pc += 1;
                store!();
                #[allow(clippy::indexing_slicing, reason = "256-entry table")]
                let result = table[usize::from($op)].call(self, error);
                if let OpcodeResult::Halt = result {
                    return self.finish_frame(error);
                }
                if self.call_frames.len() != depth {
                    // A CALL or CREATE opened a frame, which is current now.
                    return Ok(None);
                }
                load!();
                $index = match analysis.block($index + 1) {
                    Some(next) if next.start_pc as usize == pc => $index + 1,
                    _ => match analysis.block_at(pc) {
                        Some(found) => found,
                        None => to_table!(),
                    },
                };
                continue $blocks;
            }};
        }

        let Some(mut index) = analysis.block_at(pc) else {
            to_table!()
        };

        'blocks: loop {
            let Some(block) = analysis.block(index) else {
                to_table!()
            };
            pc = block.start_pc as usize;
            if !block.admits(gas, sp) {
                // The opcode table raises the block's error from its first opcode.
                to_table!()
            }
            gas -= i64::from(block.gas);
            pc = block.body_pc as usize;

            loop {
                // SAFETY: `pc` is at most the code length plus 32, inside the padded code
                // (see `CallFrame::next_opcode`).
                let op = unsafe { *code.add(pc) };

                // Each inline opcode below operates on stack slots the block's entry check
                // proved exist and has room for.
                macro_rules! unary {
                    (|$top:ident| $body:expr) => {{
                        debug_assert!(sp < STACK_LIMIT);
                        // SAFETY: the entry check guarantees one item.
                        let $top = unsafe { &mut *values.add(sp) };
                        $body;
                        pc += 1;
                    }};
                }
                macro_rules! binary {
                    (|$a:ident, $b:ident| $body:expr) => {{
                        debug_assert!(sp + 1 < STACK_LIMIT);
                        // SAFETY: the entry check guarantees two items.
                        let ($a, $b) = unsafe { (&*values.add(sp), &mut *values.add(sp + 1)) };
                        $body;
                        sp += 1;
                        pc += 1;
                    }};
                }
                macro_rules! ternary {
                    (|$a:ident, $b:ident, $c:ident| $body:expr) => {{
                        debug_assert!(sp + 2 < STACK_LIMIT);
                        // SAFETY: the entry check guarantees three items.
                        let ($a, $b, $c) = unsafe {
                            (
                                *values.add(sp),
                                *values.add(sp + 1),
                                &mut *values.add(sp + 2),
                            )
                        };
                        $body;
                        sp += 2;
                        pc += 1;
                    }};
                }
                macro_rules! push {
                    ($value:expr, $len:expr) => {{
                        let value = $value;
                        debug_assert!(sp > 0);
                        sp -= 1;
                        // SAFETY: the entry check guarantees room for one more item.
                        unsafe { values.add(sp).write(value) };
                        pc += $len;
                    }};
                }

                match op {
                    0x01 => binary!(|a, b| *b = a.overflowing_add(*b).0),
                    0x02 => binary!(|a, b| *b = wrapping_mul(a, b)),
                    0x03 => binary!(|a, b| *b = a.overflowing_sub(*b).0),
                    0x04 => binary!(|a, b| *b = u256_div::div(*a, *b)),
                    0x05 => binary!(|a, b| *b = signed_div(*a, *b)),
                    0x06 => binary!(|a, b| *b = u256_div::rem(*a, *b)),
                    0x07 => binary!(|a, b| *b = signed_rem(*a, *b)),
                    0x08 => ternary!(|a, b, m| *m = u256_div::add_mod(a, b, *m)),
                    0x09 => ternary!(|a, b, m| *m = mul_mod(self.crypto, a, b, *m)),
                    0x0B => binary!(|a, b| *b = sign_extend(*a, *b)),
                    0x10 => binary!(|a, b| store_u64(b, u64::from(*a < *b))),
                    0x11 => binary!(|a, b| store_u64(b, u64::from(*a > *b))),
                    0x12 => binary!(|a, b| store_u64(b, u64::from(signed_lt(a, b)))),
                    0x13 => binary!(|a, b| store_u64(b, u64::from(signed_lt(b, a)))),
                    0x14 => binary!(|a, b| store_u64(b, u64::from(*a == *b))),
                    0x15 => unary!(|top| *top = U256::from(u64::from(top.is_zero()))),
                    0x16 => binary!(|a, b| *b = *a & *b),
                    0x17 => binary!(|a, b| *b = *a | *b),
                    0x18 => binary!(|a, b| *b = *a ^ *b),
                    0x19 => unary!(|top| *top = !*top),
                    0x1A => binary!(|a, b| *b = byte(a, b)),
                    0x1B => binary!(|a, b| {
                        *b = match u8::try_from(*a) {
                            Ok(shift) => shift_left(b, shift),
                            Err(_) => U256::zero(),
                        }
                    }),
                    0x1C => binary!(|a, b| {
                        *b = match u8::try_from(*a) {
                            Ok(shift) => shift_right(b, shift, 0),
                            Err(_) => U256::zero(),
                        }
                    }),
                    0x1D => binary!(|a, b| {
                        let fill = 0u64.wrapping_sub(b.0[3] >> 63);
                        *b = match u8::try_from(*a) {
                            Ok(shift) => shift_right(b, shift, fill),
                            Err(_) => U256([fill; 4]),
                        }
                    }),
                    0x30 => push!(
                        U256::from_big_endian(self.current_call_frame.to.as_bytes()),
                        1
                    ),
                    0x33 => push!(
                        U256::from_big_endian(self.current_call_frame.msg_sender.as_bytes()),
                        1
                    ),
                    0x34 => push!(self.current_call_frame.msg_value, 1),
                    0x35 => {
                        debug_assert!(sp < STACK_LIMIT);
                        // SAFETY: the entry check guarantees one item.
                        let top = unsafe { &mut *values.add(sp) };
                        let word = match usize::try_from(*top) {
                            Ok(offset) => self.current_call_frame.calldata.load_word(offset),
                            Err(_) => Ok(U256::zero()),
                        };
                        match word {
                            Ok(word) => {
                                *top = word;
                                pc += 1;
                            }
                            Err(err) => {
                                // Only a broken memory invariant gets here. The frame halts
                                // with the error, as the handler's would.
                                sp += 1;
                                pc += 1;
                                store!();
                                let _ = error.set(err);
                                return self.finish_frame(error);
                            }
                        }
                    }
                    0x36 => push!(U256::from(self.current_call_frame.calldata.len()), 1),
                    0x38 => push!(U256::from(self.current_call_frame.bytecode.len()), 1),
                    0x3D => push!(U256::from(self.current_call_frame.sub_return_data.len()), 1),
                    0x50 => {
                        sp += 1;
                        pc += 1;
                    }
                    0x51 => {
                        // MLOAD, static gas charged at entry; ends the block.
                        debug_assert!(sp < STACK_LIMIT);
                        // SAFETY: the entry check guarantees one item.
                        let top = unsafe { &mut *values.add(sp) };
                        let word = usize::try_from(*top)
                            .ok()
                            .and_then(|offset| self.current_call_frame.memory.word_ptr(offset));
                        let Some(word) = word else {
                            // Grows memory or fails: the handler charges all of it, from the
                            // gas it would have had.
                            gas += gas_cost::MLOAD_STATIC as i64;
                            on_table!(op, index, 'blocks)
                        };
                        // SAFETY: `word_ptr` returns 32 readable bytes of this frame's memory.
                        let bytes = unsafe { word.cast::<[u8; 32]>().read_unaligned() };
                        *top = u256_from_big_endian_const(bytes);
                        pc += 1;
                        index += 1;
                        continue 'blocks;
                    }
                    0x52 => {
                        // MSTORE, static gas charged at entry; ends the block.
                        debug_assert!(sp + 1 < STACK_LIMIT);
                        // SAFETY: the entry check guarantees two items.
                        let (offset, value) = unsafe { (*values.add(sp), *values.add(sp + 1)) };
                        let word = usize::try_from(offset)
                            .ok()
                            .and_then(|offset| self.current_call_frame.memory.word_ptr(offset));
                        let Some(word) = word else {
                            gas += gas_cost::MSTORE_STATIC as i64;
                            on_table!(op, index, 'blocks)
                        };
                        // SAFETY: `word_ptr` returns 32 writable bytes of this frame's memory.
                        unsafe {
                            word.cast::<[u8; 32]>()
                                .write_unaligned(u256_to_big_endian(value))
                        };
                        sp += 2;
                        pc += 1;
                        index += 1;
                        continue 'blocks;
                    }
                    0x58 => push!(U256::from(pc), 1),
                    0x59 => push!(U256::from(self.current_call_frame.memory.len()), 1),
                    0x5B => {
                        // Falls through into the block this JUMPDEST starts.
                        index += 1;
                        continue 'blocks;
                    }
                    0x5F => push!(U256::zero(), 1),
                    0x60..=0x67 => {
                        // PUSH1..PUSH8: one 8-byte load, the immediate in its high bytes.
                        let n = usize::from(op - 0x5F);
                        // SAFETY: a PUSH is a real opcode byte, so the 8 bytes after it lie
                        // within the code and its padding; past the code they read as zero,
                        // as the handler's do.
                        let raw = unsafe { code.add(pc + 1).cast::<[u8; 8]>().read_unaligned() };
                        let value = u64::from_be_bytes(raw) >> (64 - 8 * n);
                        push!(U256([value, 0, 0, 0]), 1 + n)
                    }
                    0x68..=0x7F => {
                        let n = usize::from(op - 0x5F);
                        // SAFETY: as above, with 32 bytes: the padding is 33 bytes.
                        let raw = unsafe { code.add(pc + 1).cast::<[u8; 32]>().read_unaligned() };
                        push!(u256_from_big_endian_const(raw) >> (256 - 8 * n), 1 + n)
                    }
                    0x80..=0x8F => {
                        let n = usize::from(op - 0x7F);
                        debug_assert!(sp + n - 1 < STACK_LIMIT);
                        // SAFETY: the entry check guarantees `n` items.
                        let value = unsafe { *values.add(sp + n - 1) };
                        push!(value, 1)
                    }
                    0x90..=0x9F => {
                        let n = usize::from(op - 0x8F);
                        debug_assert!(sp + n < STACK_LIMIT);
                        // SAFETY: the entry check guarantees `n + 1` items; distinct slots.
                        unsafe {
                            std::ptr::swap_nonoverlapping(values.add(sp), values.add(sp + n), 1)
                        };
                        pc += 1;
                    }
                    0x56 => {
                        if block.jump_target != NO_TARGET {
                            // A PUSH of a valid destination right before: no check left.
                            sp += 1;
                            index = block.jump_target as usize;
                            continue 'blocks;
                        }
                        // SAFETY: the entry check guarantees one item.
                        let target = unsafe { *values.add(sp) };
                        let destination = usize::try_from(target).unwrap_or(usize::MAX);
                        if self
                            .current_call_frame
                            .bytecode
                            .is_valid_jumpdest(destination)
                            && let Some(next) = analysis.block_at(destination)
                        {
                            sp += 1;
                            index = next;
                            continue 'blocks;
                        }
                        // The opcode table runs the JUMP and raises its error.
                        gas += gas_cost::JUMP as i64;
                        to_table!()
                    }
                    0x57 => {
                        // SAFETY: the entry check guarantees two items.
                        let (target, condition) = unsafe { (*values.add(sp), *values.add(sp + 1)) };
                        if condition.is_zero() {
                            // The next block starts right after the JUMPI.
                            sp += 2;
                            index += 1;
                            continue 'blocks;
                        }
                        if block.jump_target != NO_TARGET {
                            sp += 2;
                            index = block.jump_target as usize;
                            continue 'blocks;
                        }
                        let destination = usize::try_from(target).unwrap_or(usize::MAX);
                        if self
                            .current_call_frame
                            .bytecode
                            .is_valid_jumpdest(destination)
                            && let Some(next) = analysis.block_at(destination)
                        {
                            sp += 2;
                            index = next;
                            continue 'blocks;
                        }
                        // The opcode table runs the JUMPI and raises its error.
                        gas += gas_cost::JUMPI as i64;
                        to_table!()
                    }
                    // Ends the block: the opcode table runs it with the exact gas left.
                    _ => on_table!(op, index, 'blocks),
                }
            }
        }
    }
}

/// SDIV, as `OpSDivHandler` computes it.
fn signed_div(lhs: U256, rhs: U256) -> U256 {
    let (mut lhs, mut rhs) = (lhs, rhs);
    let mut sign = false;
    if lhs.bit(255) {
        lhs = U256::zero().overflowing_sub(lhs).0;
        sign = !sign;
    }
    if rhs.bit(255) {
        rhs = U256::zero().overflowing_sub(rhs).0;
        sign = !sign;
    }
    let mut res = u256_div::div(lhs, rhs);
    if sign {
        res = U256::zero().overflowing_sub(res).0;
    }
    res
}

/// SMOD, as `OpSModHandler` computes it.
fn signed_rem(lhs: U256, rhs: U256) -> U256 {
    let (mut lhs, mut rhs) = (lhs, rhs);
    let sign = lhs.bit(255);
    if sign {
        (lhs, _) = (!lhs).overflowing_add(U256::one());
    }
    if rhs.bit(255) {
        (rhs, _) = (!rhs).overflowing_add(U256::one());
    }
    let mut res = u256_div::rem(lhs, rhs);
    if sign {
        (res, _) = (!res).overflowing_add(U256::one());
    }
    res
}

/// MULMOD, as `OpMulModHandler` computes it.
fn mul_mod(crypto: &dyn Crypto, a: U256, b: U256, modulus: U256) -> U256 {
    if modulus.is_zero() || a.is_zero() || b.is_zero() {
        return U256::zero();
    }
    let result = crypto.mulmod256(
        &a.to_big_endian(),
        &b.to_big_endian(),
        &modulus.to_big_endian(),
    );
    U256::from_big_endian(&result)
}

/// Signed `lhs < rhs`, as `OpSLtHandler` computes it (SGT swaps the operands).
fn signed_lt(lhs: &U256, rhs: &U256) -> bool {
    match (lhs.bit(255), rhs.bit(255)) {
        (false, true) => false,
        (true, false) => true,
        _ => lhs < rhs,
    }
}

/// BYTE, as `OpByteHandler` computes it.
#[allow(clippy::arithmetic_side_effects, reason = "index < 32")]
fn byte(index: &U256, value: &U256) -> U256 {
    match u8::try_from(*index) {
        Ok(index) if index < 32 => U256::from(shift_right(value, 8 * (31 - index), 0).0[0] & 0xff),
        _ => U256::zero(),
    }
}

#[cfg(test)]
mod tests;
