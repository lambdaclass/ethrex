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
//!   are those of the opcode table alone.
//! - **Frames.** A frame only leaves the block dispatch at a block boundary: when an opcode
//!   on the table switches frames or ends the frame. A frame resumed after a child returns
//!   resumes at the block after its CALL or CREATE. A frame that falls back to the opcode
//!   table stays on it until it ends, along with any frames it opens.
//! - **When it runs.** Only from Shanghai on (the analysis assumes `PUSH0` is valid), never
//!   with a struct-log tracer, the validation observer, `perf_opcode_timings` or debug mode
//!   (whose MSTORE intercepts writes): those keep the classic loop, unchanged. Code without
//!   an analysis (initcode, empty code, code over the analysis budget) runs on the opcode
//!   table.

use crate::{
    analysis::{self, AnalysisError, AnalyzedCode},
    errors::{ContextResult, OpcodeResult, VMError},
    gas_cost,
    opcode_handlers::{
        arithmetic::{sign_extend, wrapping_mul},
        bitwise_comparison::{shift_left, shift_right, store_u64},
    },
    vm::VM,
};
use ethrex_common::{U256, types::Fork};
use ethrex_crypto::{Crypto, u256_div};
use std::cell::OnceCell;

impl<'a> VM<'a> {
    /// Whether this execution runs on the block dispatch. See the module docs.
    pub(crate) fn block_dispatch_enabled(&self) -> bool {
        self.analyzed_dispatch
            && !cfg!(feature = "perf_opcode_timings")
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
    /// frame's entry, or right after the CALL or CREATE it resumes from). Returns when the
    /// frame ends or another frame becomes current: the transaction's result if it ended.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        reason = "stack offsets are within the bounds the block's entry check established, \
                  pc within the padded code, gas above the block's static total"
    )]
    #[expect(
        unsafe_code,
        reason = "stack slots are within the bounds the block's entry check established"
    )]
    fn run_frame_blocks(
        &mut self,
        analysis: &AnalyzedCode,
        error: &mut OnceCell<VMError>,
    ) -> Result<Option<ContextResult>, VMError> {
        let depth = self.call_frames.len();
        let table = self.opcode_table;
        let Some(mut index) = analysis.block_at(self.current_call_frame.pc) else {
            return self.run_frame_on_table(error);
        };

        'blocks: loop {
            let Some(block) = analysis.block(index) else {
                return self.run_frame_on_table(error);
            };
            let frame = &mut self.current_call_frame;
            frame.pc = block.start_pc as usize;
            if !block.admits(frame.gas_remaining, frame.stack.offset) {
                return self.run_frame_on_table(error);
            }
            frame.gas_remaining -= i64::from(block.gas);
            frame.pc = block.body_pc as usize;

            loop {
                let frame = &mut self.current_call_frame;
                let pc = frame.pc;
                let op = frame.next_opcode();
                let values = frame.stack.values.as_mut_ptr();

                // Each inline opcode below operates on stack slots the block's entry check
                // proved exist: at most `max_offset - min_offset` items deep.
                macro_rules! unary {
                    (|$top:ident| $body:expr) => {{
                        let sp = frame.stack.offset;
                        debug_assert!(sp < crate::constants::STACK_LIMIT);
                        // SAFETY: the entry check guarantees one item.
                        let $top = unsafe { &mut *values.add(sp) };
                        $body;
                        frame.pc = pc + 1;
                    }};
                }
                macro_rules! binary {
                    (|$a:ident, $b:ident| $body:expr) => {{
                        let sp = frame.stack.offset;
                        debug_assert!(sp + 1 < crate::constants::STACK_LIMIT);
                        // SAFETY: the entry check guarantees two items.
                        let ($a, $b) = unsafe { (&*values.add(sp), &mut *values.add(sp + 1)) };
                        $body;
                        frame.stack.offset = sp + 1;
                        frame.pc = pc + 1;
                    }};
                }
                macro_rules! ternary {
                    (|$a:ident, $b:ident, $c:ident| $body:expr) => {{
                        let sp = frame.stack.offset;
                        debug_assert!(sp + 2 < crate::constants::STACK_LIMIT);
                        // SAFETY: the entry check guarantees three items.
                        let ($a, $b, $c) = unsafe {
                            (
                                *values.add(sp),
                                *values.add(sp + 1),
                                &mut *values.add(sp + 2),
                            )
                        };
                        $body;
                        frame.stack.offset = sp + 2;
                        frame.pc = pc + 1;
                    }};
                }
                macro_rules! push {
                    ($value:expr, $len:expr) => {{
                        let value = $value;
                        let sp = frame.stack.offset;
                        debug_assert!(sp > 0);
                        // SAFETY: the entry check guarantees room for one more item.
                        unsafe { *values.add(sp - 1) = value };
                        frame.stack.offset = sp - 1;
                        frame.pc = pc + $len;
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
                    0x30 => push!(U256::from_big_endian(frame.to.as_bytes()), 1),
                    0x33 => push!(U256::from_big_endian(frame.msg_sender.as_bytes()), 1),
                    0x34 => push!(frame.msg_value, 1),
                    0x35 => {
                        let sp = frame.stack.offset;
                        // SAFETY: the entry check guarantees one item.
                        let top = unsafe { &mut *values.add(sp) };
                        let word = match usize::try_from(*top) {
                            Ok(offset) => frame.calldata.load_word(offset),
                            Err(_) => Ok(U256::zero()),
                        };
                        match word {
                            Ok(word) => {
                                *top = word;
                                frame.pc = pc + 1;
                            }
                            Err(err) => {
                                // Only a broken memory invariant gets here. The frame halts
                                // with the error, as the handler's would.
                                frame.stack.offset = sp + 1;
                                frame.pc = pc + 1;
                                let _ = error.set(err);
                                return self.finish_frame(error);
                            }
                        }
                    }
                    0x36 => push!(U256::from(frame.calldata.len()), 1),
                    0x38 => push!(U256::from(frame.bytecode.len()), 1),
                    0x3D => push!(U256::from(frame.sub_return_data.len()), 1),
                    0x50 => {
                        frame.stack.offset += 1;
                        frame.pc = pc + 1;
                    }
                    0x58 => push!(U256::from(pc), 1),
                    0x59 => push!(U256::from(frame.memory.len()), 1),
                    0x5B => {
                        // Falls through into the block this JUMPDEST starts.
                        index += 1;
                        continue 'blocks;
                    }
                    0x5F => push!(U256::zero(), 1),
                    0x60..=0x7F => {
                        let n = usize::from(op - 0x5F);
                        let mut word = [0u8; 32];
                        // A PUSH is a real opcode byte, so its immediates end inside the
                        // padding after the code, which reads as zero as the handler's does.
                        if let (Some(dst), Some(src)) = (
                            word.get_mut(32 - n..),
                            frame.bytecode.dispatch_buf().get(pc + 1..pc + 1 + n),
                        ) {
                            dst.copy_from_slice(src);
                        }
                        push!(U256::from_big_endian(&word), 1 + n)
                    }
                    0x80..=0x8F => {
                        let n = usize::from(op - 0x7F);
                        let value = {
                            let sp = frame.stack.offset;
                            debug_assert!(sp + n - 1 < crate::constants::STACK_LIMIT);
                            // SAFETY: the entry check guarantees `n` items.
                            unsafe { *values.add(sp + n - 1) }
                        };
                        push!(value, 1)
                    }
                    0x90..=0x9F => {
                        let n = usize::from(op - 0x8F);
                        let sp = frame.stack.offset;
                        debug_assert!(sp + n < crate::constants::STACK_LIMIT);
                        // SAFETY: the entry check guarantees `n + 1` items; distinct slots.
                        unsafe {
                            std::ptr::swap_nonoverlapping(values.add(sp), values.add(sp + n), 1)
                        };
                        frame.pc = pc + 1;
                    }
                    0x56 => {
                        let sp = frame.stack.offset;
                        // SAFETY: the entry check guarantees one item.
                        let target = unsafe { *values.add(sp) };
                        let destination = usize::try_from(target).unwrap_or(usize::MAX);
                        if frame.bytecode.is_valid_jumpdest(destination)
                            && let Some(next) = analysis.block_at(destination)
                        {
                            frame.stack.offset = sp + 1;
                            index = next;
                            continue 'blocks;
                        }
                        // The opcode table runs the JUMP and raises its error.
                        frame.gas_remaining += gas_cost::JUMP as i64;
                        frame.pc = pc;
                        return self.run_frame_on_table(error);
                    }
                    0x57 => {
                        let sp = frame.stack.offset;
                        // SAFETY: the entry check guarantees two items.
                        let (target, condition) = unsafe { (*values.add(sp), *values.add(sp + 1)) };
                        if condition.is_zero() {
                            // The next block starts right after the JUMPI.
                            frame.stack.offset = sp + 2;
                            index += 1;
                            continue 'blocks;
                        }
                        let destination = usize::try_from(target).unwrap_or(usize::MAX);
                        if frame.bytecode.is_valid_jumpdest(destination)
                            && let Some(next) = analysis.block_at(destination)
                        {
                            frame.stack.offset = sp + 2;
                            index = next;
                            continue 'blocks;
                        }
                        // The opcode table runs the JUMPI and raises its error.
                        frame.gas_remaining += gas_cost::JUMPI as i64;
                        frame.pc = pc;
                        return self.run_frame_on_table(error);
                    }
                    _ => {
                        // Ends the block: the opcode table runs it with the exact gas left.
                        frame.pc = pc + 1;
                        #[allow(clippy::indexing_slicing, reason = "256-entry table")]
                        let result = table[usize::from(op)].call(self, error);
                        if let OpcodeResult::Halt = result {
                            return self.finish_frame(error);
                        }
                        if self.call_frames.len() != depth {
                            // A CALL or CREATE opened a frame, which is current now.
                            return Ok(None);
                        }
                        let pc = self.current_call_frame.pc;
                        index = match analysis.block(index + 1) {
                            Some(next) if next.start_pc as usize == pc => index + 1,
                            _ => match analysis.block_at(pc) {
                                Some(found) => found,
                                None => return self.run_frame_on_table(error),
                            },
                        };
                        continue 'blocks;
                    }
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
