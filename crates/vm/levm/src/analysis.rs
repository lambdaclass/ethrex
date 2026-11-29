//! Basic-block analysis of deployed bytecode, for the block dispatch in
//! [`crate::block_dispatch`].
//!
//! [`analyze`] walks a bytecode once and splits it into blocks. A block is a run of
//! [`OpKind::Inline`] opcodes, optionally led by a `JUMPDEST`, and closed by the first opcode
//! that is not inline: a `JUMP`, `JUMPI`, `MLOAD` or `MSTORE` the block dispatch runs itself,
//! or an opcode the fork's opcode table runs. For each block it records:
//!
//! - where it starts;
//! - the static gas of every opcode the block dispatch runs itself;
//! - the stack bounds under which none of those opcodes can underflow or overflow.
//!
//! The block dispatch checks the bounds and the gas once at the block's entry, charges the
//! gas, and then runs the opcodes without per-opcode gas or stack checks.
//!
//! A block closed by a `JUMP` or `JUMPI` whose destination is the constant a `PUSH1`/`PUSH2`
//! right before it pushes, and a valid jump destination, also records the block the jump
//! lands in, so the jump needs no check or lookup at run time.
//!
//! # Invariants
//!
//! - **Blocks tile the code.** Blocks start at pc 0, at every `JUMPDEST` and right after every
//!   block-ending opcode, and they follow each other in pc order. A jump destination always
//!   starts a block, so a jump enters a block at its start, never in the middle.
//! - **The decoding matches execution.** The walk skips `PUSH` immediates and the one-byte
//!   immediate of `DUPN`/`SWAPN`/`EXCHANGE` (EIP-8024) exactly as their handlers advance `pc`.
//!   An EIP-8024 immediate the handler rejects is not skipped: the opcode halts, and the byte
//!   after it, which can be a `JUMPDEST`, is decoded as an opcode, as the jump-destination
//!   bitmap does. A valid EIP-8024 immediate is never a `JUMPDEST` or a `PUSH`, so skipping it
//!   cannot hide a jump destination from the walk.
//! - **Fork-invariant.** Before Amsterdam, `DUPN`/`SWAPN`/`EXCHANGE` are invalid and halt, so
//!   their immediate is never reached by falling through, and it is not a jump destination:
//!   the decoding past it does not depend on the fork. Every inline opcode is valid, with the
//!   same static gas, from Shanghai (`PUSH0`) on, and the block dispatch only runs from
//!   Shanghai on. Opcodes valid only on later forks (`CLZ`, `TLOAD`, `MCOPY`, ...) are not
//!   inline: the fork's opcode table runs them. So one analysis serves every fork that uses it.
//! - **Every jump destination starts a block.** [`analyze`] checks this against the code's
//!   jump-destination bitmap and refuses the code otherwise.
//! - **Only regular static gas is prepaid.** No inline opcode charges dynamic or state gas,
//!   reads the remaining gas, or touches anything outside the current frame. `MLOAD` and
//!   `MSTORE` close their block with their static gas prepaid; when they would expand memory,
//!   the block dispatch credits that gas back before the opcode table runs them.
//!
//! # Cost and memory
//!
//! The walk is O(code length) and runs at most once per [`Code`] (the result lives in the
//! code's shared [`ethrex_common::types::CodeAnalysisSlot`]). Initcode has no slot and is never
//! analyzed: it runs once. The heap held by all live analyses is capped at
//! [`ANALYSIS_BUDGET_BYTES`]; code that does not fit runs on the opcode table instead.

use crate::{constants::STACK_LIMIT, gas_cost, opcodes::Opcode};
use ethrex_common::types::Code;
use std::sync::atomic::{AtomicUsize, Ordering};

/// How the block dispatch runs an opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpKind {
    /// Runs inside a block, its static gas charged at the block's entry. Costs static gas
    /// only, cannot fail once the entry check passed, and reads neither the remaining gas nor
    /// anything that is not the frame's or the transaction's.
    Inline,
    /// Starts a block. Its gas is charged at the entry of the block it starts.
    JumpDest,
    /// Ends a block. The block dispatch runs it, its static gas charged at the block's entry.
    Jump,
    /// Like [`OpKind::Jump`].
    JumpI,
    /// `MLOAD`/`MSTORE`. Ends a block, its static gas charged at the block's entry. The block
    /// dispatch runs it when the word is already inside the frame's memory, which costs no
    /// more than the static gas; otherwise it credits that gas back and the opcode table
    /// runs it, with the exact remaining gas.
    Memory,
    /// Ends a block. The fork's opcode table runs it, with the exact remaining gas: nothing
    /// after it was charged.
    Table,
}

/// What the analysis needs to know about an opcode.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpInfo {
    pub kind: OpKind,
    /// Static gas, for the kinds the block dispatch charges at entry.
    pub gas: u8,
    /// Stack items the opcode needs.
    pub inputs: u8,
    /// Stack items it leaves in place of those.
    pub outputs: u8,
    /// Immediate bytes after the opcode.
    pub immediate: u8,
}

impl OpInfo {
    const TABLE: Self = Self {
        kind: OpKind::Table,
        gas: 0,
        inputs: 0,
        outputs: 0,
        immediate: 0,
    };

    const fn inline(gas: u64, inputs: u8, outputs: u8) -> Self {
        Self {
            kind: OpKind::Inline,
            #[expect(clippy::as_conversions, reason = "static costs fit in a byte")]
            gas: gas as u8,
            inputs,
            outputs,
            immediate: 0,
        }
    }
}

/// [`OpInfo`] by opcode byte.
#[allow(
    clippy::as_conversions,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "const table indexed by opcode bytes"
)]
pub(crate) static OPS: [OpInfo; 256] = {
    use Opcode::*;
    let mut t = [OpInfo::TABLE; 256];

    // Arithmetic, comparison and bitwise.
    t[ADD as usize] = OpInfo::inline(gas_cost::ADD, 2, 1);
    t[MUL as usize] = OpInfo::inline(gas_cost::MUL, 2, 1);
    t[SUB as usize] = OpInfo::inline(gas_cost::SUB, 2, 1);
    t[DIV as usize] = OpInfo::inline(gas_cost::DIV, 2, 1);
    t[SDIV as usize] = OpInfo::inline(gas_cost::SDIV, 2, 1);
    t[MOD as usize] = OpInfo::inline(gas_cost::MOD, 2, 1);
    t[SMOD as usize] = OpInfo::inline(gas_cost::SMOD, 2, 1);
    t[ADDMOD as usize] = OpInfo::inline(gas_cost::ADDMOD, 3, 1);
    t[MULMOD as usize] = OpInfo::inline(gas_cost::MULMOD, 3, 1);
    t[SIGNEXTEND as usize] = OpInfo::inline(gas_cost::SIGNEXTEND, 2, 1);
    t[LT as usize] = OpInfo::inline(gas_cost::LT, 2, 1);
    t[GT as usize] = OpInfo::inline(gas_cost::GT, 2, 1);
    t[SLT as usize] = OpInfo::inline(gas_cost::SLT, 2, 1);
    t[SGT as usize] = OpInfo::inline(gas_cost::SGT, 2, 1);
    t[EQ as usize] = OpInfo::inline(gas_cost::EQ, 2, 1);
    t[ISZERO as usize] = OpInfo::inline(gas_cost::ISZERO, 1, 1);
    t[AND as usize] = OpInfo::inline(gas_cost::AND, 2, 1);
    t[OR as usize] = OpInfo::inline(gas_cost::OR, 2, 1);
    t[XOR as usize] = OpInfo::inline(gas_cost::XOR, 2, 1);
    t[NOT as usize] = OpInfo::inline(gas_cost::NOT, 1, 1);
    t[BYTE as usize] = OpInfo::inline(gas_cost::BYTE, 2, 1);
    t[SHL as usize] = OpInfo::inline(gas_cost::SHL, 2, 1);
    t[SHR as usize] = OpInfo::inline(gas_cost::SHR, 2, 1);
    t[SAR as usize] = OpInfo::inline(gas_cost::SAR, 2, 1);

    // Frame and transaction reads.
    t[ADDRESS as usize] = OpInfo::inline(gas_cost::ADDRESS, 0, 1);
    t[CALLER as usize] = OpInfo::inline(gas_cost::CALLER, 0, 1);
    t[CALLVALUE as usize] = OpInfo::inline(gas_cost::CALLVALUE, 0, 1);
    t[CALLDATALOAD as usize] = OpInfo::inline(gas_cost::CALLDATALOAD, 1, 1);
    t[CALLDATASIZE as usize] = OpInfo::inline(gas_cost::CALLDATASIZE, 0, 1);
    t[CODESIZE as usize] = OpInfo::inline(gas_cost::CODESIZE, 0, 1);
    t[RETURNDATASIZE as usize] = OpInfo::inline(gas_cost::RETURNDATASIZE, 0, 1);

    // Stack, pc and memory size.
    t[POP as usize] = OpInfo::inline(gas_cost::POP, 1, 0);
    t[PC as usize] = OpInfo::inline(gas_cost::PC, 0, 1);
    t[MSIZE as usize] = OpInfo::inline(gas_cost::MSIZE, 0, 1);
    t[PUSH0 as usize] = OpInfo::inline(gas_cost::PUSH0, 0, 1);
    let mut n = 1;
    while n <= 32 {
        t[PUSH0 as usize + n] = OpInfo {
            immediate: n as u8,
            ..OpInfo::inline(gas_cost::PUSHN, 0, 1)
        };
        n += 1;
    }
    let mut n = 1;
    while n <= 16 {
        // DUPn reads the n-th item and pushes a copy; SWAPn reaches the (n+1)-th.
        t[DUP1 as usize + n - 1] = OpInfo::inline(gas_cost::DUPN, n as u8, n as u8 + 1);
        t[SWAP1 as usize + n - 1] = OpInfo::inline(gas_cost::SWAPN, n as u8 + 1, n as u8 + 1);
        n += 1;
    }

    // Control flow.
    t[JUMPDEST as usize] = OpInfo {
        kind: OpKind::JumpDest,
        ..OpInfo::inline(gas_cost::JUMPDEST, 0, 0)
    };
    t[JUMP as usize] = OpInfo {
        kind: OpKind::Jump,
        ..OpInfo::inline(gas_cost::JUMP, 1, 0)
    };
    t[JUMPI as usize] = OpInfo {
        kind: OpKind::JumpI,
        ..OpInfo::inline(gas_cost::JUMPI, 2, 0)
    };

    // Memory words.
    t[MLOAD as usize] = OpInfo {
        kind: OpKind::Memory,
        ..OpInfo::inline(gas_cost::MLOAD_STATIC, 1, 1)
    };
    t[MSTORE as usize] = OpInfo {
        kind: OpKind::Memory,
        ..OpInfo::inline(gas_cost::MSTORE_STATIC, 2, 0)
    };
    t
};

/// Bytes the opcode at `pc` advances `pc` by when it does not jump or halt. Only
/// `DUPN`/`SWAPN`/`EXCHANGE` among the [`OpKind::Table`] opcodes take an immediate, and only
/// one their handler accepts.
fn table_op_len(op: u8, immediate: u8) -> usize {
    const DUPN: u8 = 0xE6;
    const SWAPN: u8 = 0xE7;
    const EXCHANGE: u8 = 0xE8;
    let rejected = match op {
        DUPN | SWAPN => (0x5B..0x80).contains(&immediate),
        EXCHANGE => (0x52..0x80).contains(&immediate),
        _ => return 1,
    };
    if rejected { 1 } else { 2 }
}

/// A block of the analysis. See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    /// pc of the block's first opcode, a `JUMPDEST` or not.
    pub start_pc: u32,
    /// pc the block dispatch starts running at: past a leading `JUMPDEST`, whose gas is part
    /// of [`Block::gas`].
    pub body_pc: u32,
    /// Static gas of the leading `JUMPDEST`, the inline opcodes and a closing `JUMP`/`JUMPI`.
    pub gas: u32,
    /// Lowest `Stack::offset` the block can enter with: room for its highest point. The
    /// offset counts down from `STACK_LIMIT` as the stack grows.
    pub min_offset: u16,
    /// Highest `Stack::offset` the block can enter with: enough items for each opcode.
    pub max_offset: u16,
    /// Index of the block a closing `JUMP`/`JUMPI` lands in when it jumps, if its
    /// destination is a constant pushed right before it; [`NO_TARGET`] otherwise.
    pub jump_target: u32,
}

/// [`Block::jump_target`] of a block without a constant jump.
pub(crate) const NO_TARGET: u32 = u32::MAX;

impl Block {
    /// Whether the block can run with `gas` left and the stack at `offset`: no opcode the
    /// block dispatch runs in it can run out of gas, underflow or overflow.
    #[inline(always)]
    pub fn admits(&self, gas: i64, offset: usize) -> bool {
        gas >= i64::from(self.gas)
            && offset >= usize::from(self.min_offset)
            && offset <= usize::from(self.max_offset)
    }
}

/// Why [`analyze`] produced no analysis.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AnalysisError {
    /// The live analyses already hold [`ANALYSIS_BUDGET_BYTES`]. Retry later.
    OverBudget,
    /// The code cannot be analyzed; do not retry.
    Unsupported,
}

/// Heap bytes all live analyses may hold together.
pub(crate) const ANALYSIS_BUDGET_BYTES: usize = 256 << 20;

/// Heap bytes held by live analyses.
static ANALYSIS_BYTES: AtomicUsize = AtomicUsize::new(0);

/// The analysis of one bytecode. See the module docs.
#[derive(Debug)]
pub(crate) struct AnalyzedCode {
    blocks: Box<[Block]>,
    /// Bit `pc % 64` of word `pc / 64` is set when a block starts at `pc`.
    starts: Box<[u64]>,
    /// Blocks starting before each word of `starts`.
    ranks: Box<[u32]>,
    /// Heap bytes counted against [`ANALYSIS_BUDGET_BYTES`].
    heap_bytes: usize,
}

impl Drop for AnalyzedCode {
    fn drop(&mut self) {
        ANALYSIS_BYTES.fetch_sub(self.heap_bytes, Ordering::Relaxed);
    }
}

impl AnalyzedCode {
    /// Index of the block starting at `pc`, if one does.
    #[inline(always)]
    #[allow(
        clippy::as_conversions,
        clippy::arithmetic_side_effects,
        reason = "u32 rank and popcount fit in usize; pc % 64 < 64"
    )]
    pub fn block_at(&self, pc: usize) -> Option<usize> {
        let word = *self.starts.get(pc / 64)?;
        let bit = 1u64 << (pc % 64);
        if word & bit == 0 {
            return None;
        }
        let rank = *self.ranks.get(pc / 64)?;
        Some(rank as usize + (word & bit.wrapping_sub(1)).count_ones() as usize)
    }

    #[inline(always)]
    pub fn block(&self, index: usize) -> Option<&Block> {
        self.blocks.get(index)
    }

    #[cfg(test)]
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Heap bytes this analysis holds.
    #[cfg(test)]
    pub fn heap_bytes(&self) -> usize {
        self.heap_bytes
    }
}

/// The block being built.
struct OpenBlock {
    start: usize,
    body: usize,
    gas: u64,
    /// Stack height relative to the entry.
    height: i64,
    /// Items the entry stack needs.
    needed: i64,
    /// Highest height relative to the entry.
    peak: i64,
    /// The constant pushed by the block's last opcode, when that opcode is a PUSH1/PUSH2: a
    /// JUMP/JUMPI right after it jumps to that constant. Any other opcode clears it, and a
    /// new block starts without one.
    pushed: Option<usize>,
}

impl OpenBlock {
    #[allow(clippy::arithmetic_side_effects, reason = "pc % 64 < 64")]
    fn at(pc: usize, starts: &mut [u64]) -> Self {
        if let Some(word) = starts.get_mut(pc / 64) {
            *word |= 1 << (pc % 64);
        }
        Self {
            start: pc,
            body: pc,
            gas: 0,
            height: 0,
            needed: 0,
            peak: 0,
            pushed: None,
        }
    }

    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bounded by the code length times small per-opcode amounts"
    )]
    fn add(&mut self, op: OpInfo) {
        let (inputs, outputs) = (i64::from(op.inputs), i64::from(op.outputs));
        self.needed = self.needed.max(inputs - self.height);
        self.height += outputs - inputs;
        self.peak = self.peak.max(self.height);
        self.gas += u64::from(op.gas);
    }

    #[allow(
        clippy::as_conversions,
        clippy::arithmetic_side_effects,
        reason = "pcs fit in u32 (checked by the caller); bounds clamped below"
    )]
    fn close(self) -> Block {
        let limit = STACK_LIMIT as i64;
        // A block that can never pass its stack check gets bounds no offset satisfies; the
        // opcode table then raises the error when the block is reached.
        let (min_offset, max_offset) = if self.needed > limit || self.peak > limit {
            (u16::MAX, 0)
        } else {
            (self.peak as u16, (limit - self.needed) as u16)
        };
        Block {
            start_pc: self.start as u32,
            body_pc: self.body as u32,
            gas: u32::try_from(self.gas).unwrap_or(u32::MAX),
            min_offset,
            max_offset,
            jump_target: NO_TARGET,
        }
    }
}

/// Splits `code` into blocks. See the module docs.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing,
    reason = "pc stays below the padded code length, which fits in u32; 256-entry table"
)]
pub(crate) fn analyze(code: &Code) -> Result<AnalyzedCode, AnalysisError> {
    let len = code.len();
    let buf = code.dispatch_buf();
    // Blocks can start past the code, at the STOP a truncated PUSH lands on, up to len + 32.
    let span = buf.len();
    if u32::try_from(span).is_err() {
        return Err(AnalysisError::Unsupported);
    }
    // At most one block per opcode, a block per byte at worst, plus the bitmaps.
    let estimate = len
        .saturating_mul(size_of::<Block>())
        .saturating_add(span / 4);
    if ANALYSIS_BYTES
        .load(Ordering::Relaxed)
        .saturating_add(estimate)
        > ANALYSIS_BUDGET_BYTES
    {
        return Err(AnalysisError::OverBudget);
    }

    let mut starts = vec![0u64; span.div_ceil(64)].into_boxed_slice();
    let mut blocks = Vec::with_capacity(len / 8 + 2);
    let mut open = OpenBlock::at(0, &mut starts);
    let mut pc = 0;
    // (block index, destination) of the blocks closed by a jump to a constant destination.
    let mut constant_jumps = Vec::new();
    loop {
        // Past the code the buffer holds STOPs, so the walk ends at the latest at the first
        // padding byte it reaches.
        let op = buf.get(pc).copied().unwrap_or(0);
        let info = OPS[usize::from(op)];
        match info.kind {
            OpKind::JumpDest => {
                if pc != open.start {
                    blocks.push(open.close());
                    open = OpenBlock::at(pc, &mut starts);
                }
                open.add(info);
                pc += 1;
                open.body = pc;
                open.pushed = None;
            }
            OpKind::Inline => {
                open.add(info);
                open.pushed = match info.immediate {
                    1 => buf.get(pc + 1).map(|&byte| usize::from(byte)),
                    2 => buf
                        .get(pc + 1..pc + 3)
                        .map(|bytes| (usize::from(bytes[0]) << 8) | usize::from(bytes[1])),
                    _ => None,
                };
                pc += 1 + usize::from(info.immediate);
            }
            OpKind::Jump | OpKind::JumpI | OpKind::Memory => {
                if info.kind != OpKind::Memory
                    && let Some(destination) = open.pushed
                    && code.is_valid_jumpdest(destination)
                {
                    constant_jumps.push((blocks.len(), destination));
                }
                open.add(info);
                blocks.push(open.close());
                pc += 1;
                open = OpenBlock::at(pc, &mut starts);
            }
            OpKind::Table => {
                blocks.push(open.close());
                if pc >= len {
                    break;
                }
                let immediate = buf.get(pc + 1).copied().unwrap_or(0);
                pc += table_op_len(op, immediate);
                open = OpenBlock::at(pc, &mut starts);
            }
        }
    }

    // Every jump destination must start a block (see the module docs).
    for (index, &destinations) in code.jumpdests().iter().enumerate() {
        let word = starts.get(index / 8).copied().unwrap_or(0);
        let block_starts = (word >> ((index % 8) * 8)) as u8;
        if destinations & !block_starts != 0 {
            return Err(AnalysisError::Unsupported);
        }
    }

    let mut ranks = Vec::with_capacity(starts.len());
    let mut rank = 0u32;
    for word in starts.iter() {
        ranks.push(rank);
        rank += word.count_ones();
    }
    debug_assert_eq!(rank as usize, blocks.len());

    let blocks = blocks.into_boxed_slice();
    let ranks = ranks.into_boxed_slice();
    let heap_bytes = size_of_val(&*blocks) + size_of_val(&*starts) + size_of_val(&*ranks);
    ANALYSIS_BYTES.fetch_add(heap_bytes, Ordering::Relaxed);
    let mut analyzed = AnalyzedCode {
        blocks,
        starts,
        ranks,
        heap_bytes,
    };
    for (index, destination) in constant_jumps {
        // A jump destination always starts a block (checked above).
        if let Some(target) = analyzed.block_at(destination)
            && let Some(block) = analyzed.blocks.get_mut(index)
        {
            block.jump_target = u32::try_from(target).unwrap_or(NO_TARGET);
        }
    }
    Ok(analyzed)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::as_conversions,
    reason = "tests"
)]
mod tests {
    use super::*;
    use crate::{opcodes::OpCodeFn, vm::VM};
    use bytes::Bytes;
    use ethrex_common::{H256, types::Fork};

    fn code(bytes: &[u8]) -> Code {
        Code::from_bytecode_unchecked(Bytes::copy_from_slice(bytes), H256::repeat_byte(1))
    }

    fn analyzed(bytes: &[u8]) -> AnalyzedCode {
        analyze(&code(bytes)).unwrap()
    }

    #[test]
    fn straight_line_code_is_one_block_ending_at_the_implicit_stop() {
        // PUSH1 1 PUSH1 2 ADD, then the padding's STOP.
        let a = analyzed(&[0x60, 1, 0x60, 2, 0x01]);
        assert_eq!(
            a.blocks(),
            &[Block {
                start_pc: 0,
                body_pc: 0,
                gas: 9,
                min_offset: 2,
                max_offset: 1024,
                jump_target: NO_TARGET,
            }]
        );
        assert_eq!(a.block_at(0), Some(0));
        assert_eq!(a.block_at(1), None);
    }

    #[test]
    fn jumpdests_start_blocks_and_carry_their_gas() {
        // 0: PUSH1 4  2: JUMP  3: STOP  4: JUMPDEST  5: PUSH0  6: STOP, then the padding.
        let a = analyzed(&[0x60, 4, 0x56, 0x00, 0x5B, 0x5F, 0x00]);
        let blocks = a.blocks();
        // PUSH1 + JUMP | STOP | JUMPDEST + PUSH0 + STOP | the padding's STOP.
        assert_eq!(blocks.len(), 4);
        assert_eq!((blocks[0].start_pc, blocks[0].gas), (0, 11));
        assert_eq!((blocks[0].min_offset, blocks[0].max_offset), (1, 1024));
        assert_eq!(
            (blocks[1].start_pc, blocks[1].body_pc, blocks[1].gas),
            (3, 3, 0)
        );
        assert_eq!(
            (blocks[2].start_pc, blocks[2].body_pc, blocks[2].gas),
            (4, 5, 3)
        );
        assert_eq!((blocks[3].start_pc, blocks[3].gas), (7, 0));
        assert_eq!(a.block_at(4), Some(2));
        assert_eq!(a.block_at(3), Some(1));
        assert_eq!(a.block_at(5), None);
    }

    #[test]
    fn constant_jumps_record_their_target_block() {
        // 0: PUSH1 7  2: JUMP  3: PUSH2 7  6: JUMPI  7: JUMPDEST  8: PUSH1 9  10: JUMP
        //   (9 is no destination)  11: PUSH1 3  13: PUSH1 0  15: ADD  16: JUMP  (not constant)
        let a = analyzed(&[
            0x60, 7, 0x56, 0x61, 0, 7, 0x57, 0x5B, 0x60, 9, 0x56, 0x60, 3, 0x60, 0, 0x01, 0x56,
        ]);
        let target = a.block_at(7).unwrap() as u32;
        let blocks = a.blocks();
        assert_eq!(blocks[0].jump_target, target);
        assert_eq!(blocks[1].jump_target, target);
        assert_eq!(blocks[2].jump_target, NO_TARGET);
        assert_eq!(blocks[3].jump_target, NO_TARGET);
    }

    #[test]
    fn memory_words_end_blocks_with_their_static_gas() {
        // PUSH1 0 MLOAD PUSH1 0 MSTORE: two blocks, each closed by its memory opcode.
        let a = analyzed(&[0x60, 0, 0x51, 0x60, 0, 0x52]);
        let blocks = a.blocks();
        assert_eq!(
            (blocks[0].gas, blocks[0].min_offset, blocks[0].max_offset),
            (6, 1, 1024)
        );
        assert_eq!((blocks[1].start_pc, blocks[1].gas), (3, 6));
        // MSTORE needs the value below the pushed offset.
        assert_eq!((blocks[1].min_offset, blocks[1].max_offset), (1, 1023));
    }

    #[test]
    fn stack_bounds_cover_the_deepest_read_and_highest_point() {
        // SWAP3 needs 4 items; DUP2 then pushes one: peak +1 after needing 4.
        let a = analyzed(&[0x92, 0x81, 0x00]);
        let b = a.blocks()[0];
        assert_eq!((b.min_offset, b.max_offset), (1, 1020));
        assert!(b.admits(100, 1020) && !b.admits(100, 1021) && !b.admits(100, 0));
        assert!(!b.admits(i64::from(b.gas) - 1, 1000));
    }

    #[test]
    fn truncated_push_ends_at_the_padding() {
        // PUSH32 with 2 immediate bytes in the code: lands on pc 33, a padding STOP.
        let a = analyzed(&[0x7F, 1, 2]);
        assert_eq!(a.blocks().len(), 1);
        let a = analyzed(&[0x7F, 1, 2, 0x56]);
        assert_eq!(a.blocks().len(), 1);
    }

    #[test]
    fn eip8024_immediates_follow_the_handlers() {
        let starts_at = |a: &AnalyzedCode, pc: usize| {
            a.block_at(pc)
                .is_some_and(|index| a.blocks()[index].start_pc as usize == pc)
        };
        // DUPN with a valid immediate: two bytes, the next block starts after it.
        let a = analyzed(&[0xE6, 0x00, 0x5B, 0x00]);
        assert!(!starts_at(&a, 1) && starts_at(&a, 2));
        // DUPN with an immediate the handler rejects (a JUMPDEST): one byte; the JUMPDEST
        // after it is an opcode and a jump destination.
        let a = analyzed(&[0xE6, 0x5B, 0x00]);
        assert!(starts_at(&a, 1));
        // EXCHANGE rejects 0x52..0x80, wider than DUPN/SWAPN.
        let a = analyzed(&[0xE8, 0x55, 0x5B, 0x00]);
        assert!(starts_at(&a, 1) && starts_at(&a, 2));
        let a = analyzed(&[0xE7, 0x55, 0x5B, 0x00]);
        assert!(!starts_at(&a, 1) && starts_at(&a, 2));
    }

    #[test]
    fn every_jump_destination_starts_a_block() {
        let mut seed = 0x1234_5678_9abc_def0_u64;
        for _ in 0..2000 {
            let len = usize::try_from(seed % 300).unwrap();
            let mut bytes: Vec<u8> = Vec::with_capacity(len);
            for _ in 0..len {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                // After a PUSH1, often a small value, likely a JUMPDEST of this code.
                if bytes.last() == Some(&0x60) && seed.is_multiple_of(2) {
                    bytes.push(u8::try_from((seed >> 24) % 64).unwrap());
                    continue;
                }
                // Bias towards JUMPDEST, PUSH1/PUSH2 followed by anything, JUMP/JUMPI, opcodes
                // on the table that replace the top (GAS, SLOAD) and EIP-8024 bytes.
                let byte = match seed % 10 {
                    0 => 0x5B,
                    1 => 0xE6 + u8::try_from(seed % 3).unwrap(),
                    2 => 0x60 + u8::try_from((seed >> 8) % 32).unwrap(),
                    3 | 4 => 0x60 + u8::try_from((seed >> 8) % 2).unwrap(),
                    5 => 0x56 + u8::try_from((seed >> 8) % 2).unwrap(),
                    6 => [0x5A, 0x54, 0x90, 0x80, 0x50][usize::try_from((seed >> 8) % 5).unwrap()],
                    _ => u8::try_from((seed >> 16) % 256).unwrap(),
                };
                bytes.push(byte);
            }
            let code = code(&bytes);
            let a = analyze(&code).unwrap();
            for pc in 0..bytes.len() {
                if code.is_valid_jumpdest(pc) {
                    let index = a.block_at(pc).unwrap();
                    assert_eq!(a.blocks()[index].start_pc as usize, pc);
                }
            }
            // Blocks are in pc order and each is found at its start.
            for (index, block) in a.blocks().iter().enumerate() {
                assert_eq!(a.block_at(block.start_pc as usize), Some(index));
            }
            // A resolved jump is a JUMP/JUMPI right after a PUSH1/PUSH2 of its block whose
            // value is where the target block starts.
            for block in a.blocks() {
                if block.jump_target == NO_TARGET {
                    continue;
                }
                let buf = code.dispatch_buf();
                let (mut pc, mut previous) = (block.body_pc as usize, None);
                while !matches!(OPS[usize::from(buf[pc])].kind, OpKind::Jump | OpKind::JumpI) {
                    assert_eq!(OPS[usize::from(buf[pc])].kind, OpKind::Inline);
                    previous = Some(pc);
                    pc += 1 + usize::from(OPS[usize::from(buf[pc])].immediate);
                }
                let push = previous.expect("a PUSH right before the jump");
                let value = match buf[push] {
                    0x60 => usize::from(buf[push + 1]),
                    0x61 => (usize::from(buf[push + 1]) << 8) | usize::from(buf[push + 2]),
                    other => panic!("{other:#x} before a resolved jump"),
                };
                let target = a.blocks()[block.jump_target as usize];
                assert_eq!(target.start_pc as usize, value);
            }
        }
    }

    #[test]
    fn constant_jumps_need_the_push_right_before_the_jump() {
        // PUSH1 1, PUSH1 dest (a JUMPDEST), something that replaces or moves the top of the
        // stack, then the jump: the pushed constant is not the jump's operand, or not only.
        let middles: [&[u8]; 6] = [
            &[0x5A],          // GAS
            &[0x54],          // SLOAD
            &[0x80, 0x50],    // DUP1 POP
            &[0x60, 9, 0x90], // PUSH1 9 SWAP1
            &[0x15],          // ISZERO
            &[0xE6, 0x00],    // DUPN
        ];
        for middle in middles {
            for jump in [0x56u8, 0x57] {
                let mut bytes = vec![0x60, 1, 0x60, 7];
                bytes.extend_from_slice(middle);
                bytes.push(jump);
                bytes.extend_from_slice(&[0x5B, 0x00]);
                let dest = bytes.len() - 2;
                bytes[3] = u8::try_from(dest).unwrap();
                let a = analyzed(&bytes);
                for block in a.blocks() {
                    assert_eq!(block.jump_target, NO_TARGET, "{bytes:02x?}");
                }
            }
        }
    }

    #[test]
    fn inline_opcodes_are_valid_on_every_fork_the_block_dispatch_runs() {
        fn same_handler(a: OpCodeFn, b: OpCodeFn) -> bool {
            format!("{a:?}") == format!("{b:?}")
        }
        for fork in [
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
            Fork::Hegota,
        ] {
            let table = VM::build_opcode_table(fork);
            for op in 0..=255u8 {
                if OPS[usize::from(op)].kind != OpKind::Table {
                    assert!(
                        !same_handler(table[usize::from(op)], table[0xEF]),
                        "{op:#x} must be valid at {fork:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn analyses_are_counted_against_the_budget() {
        let before = ANALYSIS_BYTES.load(Ordering::Relaxed);
        let a = analyzed(&[0x5B; 100]);
        assert!(a.heap_bytes() >= 100 * size_of::<Block>());
        assert!(ANALYSIS_BYTES.load(Ordering::Relaxed) >= a.heap_bytes());
        let _ = before;
        drop(a);
    }
}
