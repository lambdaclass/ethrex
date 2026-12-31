//! The generators: opcode sequences built from snippets with argument-aware pushes, transaction
//! shapes, and pre-states around them, each biased toward its target: every opcode, every byte
//! the fork leaves undefined, calls of the five transaction types, contract-creation
//! transactions and the 18 precompiles.
//!
//! The `precompiles` target calls them with the inputs of `crate::precompile_inputs`: a
//! quarter of its transactions go straight to a precompile, the rest run a contract that
//! copies each input into memory (MSTORE, CODECOPY from a data section after its code, or
//! CALLDATACOPY), calls the precompile with CALL, STATICCALL, DELEGATECALL or CALLCODE, and
//! records the success flag, the return data's size and hash and the first word of the out
//! range, which it logs and returns. The gas each call forwards sits at the precompile's
//! charge, one either side of it or anywhere, so out of gas falls at the boundary; the input
//! length the call names is now and then one off the input's.
//!
//! The `calls` target gives the called contract neighbours with code of their own, which call
//! back, create, revert, halt and self-destruct, and a contract that calls itself as deep as
//! its gas lets it; its programs call them through the CALL family with gas, value and memory
//! ranges around their boundaries, read the return data at and past its end, create with
//! initcodes that deploy, revert, halt, self-destruct or exceed the code limits, repeat a
//! CREATE2 salt for a collision, and call what they deployed. Pre-state accounts sit at the
//! addresses the next CREATEs and a creation transaction take: with code or a nonce (a
//! collision), or with a balance.
//!
//! The account opcodes (BALANCE, EXTCODESIZE, EXTCODECOPY, EXTCODEHASH, SELFBALANCE) and SLOAD
//! also run alone with gas a few units around their charge, so the block access list shows
//! whether the state was read before or after the charge: the spec's opcodes charge first and
//! read after (`vm/instructions/environment.py` `balance`, `storage.py` `sload`).

use std::collections::BTreeMap;

use evm::fork::Amsterdam;
use primitives::{Address, B256, U256};

use evm::precompiles::{self, Precompile};

use crate::case::{Account, Authorization, CHAIN_ID, Case, CaseFork, Env, Signature, Tx, World};
use crate::precompile_inputs;
use crate::rng::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Storage,
    Calls,
    Precompiles,
    Arithmetic,
    Evm,
}

impl Target {
    pub const ALL: [Target; 5] = [
        Target::Storage,
        Target::Calls,
        Target::Precompiles,
        Target::Arithmetic,
        Target::Evm,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Calls => "calls",
            Self::Precompiles => "precompiles",
            Self::Arithmetic => "arithmetic",
            Self::Evm => "evm",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|target| target.name() == name)
    }

    fn stream(self) -> u64 {
        self as u64 + 1
    }
}

/// Secret keys of the accounts that sign: senders and authorities.
const KEYS: [[u8; 32]; 6] = [
    [0x11; 32], [0x22; 32], [0x33; 32], [0x44; 32], [0x55; 32], [0x66; 32],
];

/// EEST's coinbase.
const COINBASE: Address = Address([
    0x2a, 0xdc, 0x25, 0x66, 0x50, 0x18, 0xaa, 0x1f, 0xe0, 0xe6, 0xbc, 0x66, 0x6d, 0xac, 0x8f, 0xc2,
    0x69, 0x7f, 0xf9, 0xba,
]);

fn contract(index: u8) -> Address {
    let mut address = [0u8; 20];
    address[0] = 0xc0;
    address[1] = 0xde;
    address[19] = index;
    Address(address)
}

fn precompile(number: u16) -> Address {
    let mut address = [0u8; 20];
    address[18..].copy_from_slice(&number.to_be_bytes());
    Address(address)
}

/// The precompiles of Amsterdam: 0x01..=0x11 and P256VERIFY at 0x100.
fn any_precompile(rng: &mut Rng) -> Address {
    if rng.chance(10) {
        precompile(0x100)
    } else {
        precompile(rng.range(1, 0x11) as u16)
    }
}

fn word(value: u64) -> [u8; 32] {
    U256::from_u64(value).to_be_bytes()
}

fn slot_key(value: u64) -> B256 {
    B256(word(value))
}

/// The opcodes the guest's interpreter runs, by byte.
const RUNNABLE: &[u8] = &[
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x10, 0x11, 0x12, 0x13,
    0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x20, 0x30, 0x31, 0x32, 0x33,
    0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x3b, 0x3c, 0x3f, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45,
    0x46, 0x47, 0x48, 0x49, 0x4a, 0x4b, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59,
    0x5a, 0x5b, 0x5c, 0x5d, 0x5e, 0x5f, 0x60, 0x61, 0x7f, 0x80, 0x81, 0x8f, 0x90, 0x91, 0x9f, 0xa0,
    0xa1, 0xa2, 0xa3, 0xa4, 0xe6, 0xe7, 0xe8, 0xf3, 0xfd, 0xfe,
];

/// The environment and block opcodes that pop nothing.
const ENVIRONMENT_PUSHES: &[u8] = &[
    0x30, 0x32, 0x33, 0x34, 0x36, 0x38, 0x3a, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x4a,
    0x4b,
];

/// BALANCE, EXTCODESIZE and EXTCODEHASH: one address popped, read after the charge.
const ACCOUNT_READS: &[u8] = &[0x31, 0x3b, 0x3f];

/// Charges an account or slot read can meet: warm or cold access, with EIP-8038's code read.
const READ_CHARGES: &[u64] = &[100, 200, 2_100, 3_000, 3_100];

/// KECCAK256 input lengths: none, one byte, the sizes the crypto crate's memo keeps (20, 32,
/// 64), and each side of a multiple of the 136-byte rate, where the padding fits in the last
/// byte of a block or spills into one of its own.
const KECCAK_LENGTHS: &[u64] = &[
    0, 1, 20, 32, 64, 135, 136, 137, 271, 272, 273, 543, 544, 545, 1_087, 1_088, 1_089, 2_175,
    2_176, 2_177,
];

/// Bytes Amsterdam leaves undefined: each halts with an invalid opcode.
const UNDEFINED: &[u8] = &[
    0x0c, 0x0f, 0x1f, 0x21, 0x2f, 0x4c, 0x4f, 0xa5, 0xb0, 0xe5, 0xe9, 0xef, 0xf6, 0xf9, 0xfb, 0xfc,
];

/// The gas a stipend program leaves its last SSTORE: both sides of EIP-2200's sentry, which
/// halts an SSTORE with 2,300 or less (`storage.py` `sstore`).
const STIPEND_TARGETS: [u64; 4] = [2_299, 2_300, 2_301, 2_302];

/// JUMPDESTs in a stipend program's sled: more than one turn of its coarse loop burns.
const SLED: u64 = 1_700;

/// A program under construction: bytes, jump labels and pushes of their offsets, laid out
/// once at the end.
#[derive(Default)]
struct Program {
    items: Vec<Item>,
    labels: u16,
}

enum Item {
    Bytes(Vec<u8>),
    /// A JUMPDEST.
    Label(u16),
    /// A position without a byte of its own.
    Mark(u16),
    /// PUSH2 of a label's or mark's offset plus a delta.
    PushLabel(u16, u16),
}

impl Program {
    fn op(&mut self, op: u8) {
        self.items.push(Item::Bytes(vec![op]));
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.items.push(Item::Bytes(bytes.to_vec()));
    }

    /// PUSH of `value`: PUSH0 for zero, else the narrowest width, or a wider one now and then.
    /// Returns the gas it takes.
    fn push(&mut self, rng: &mut Rng, value: &[u8; 32]) -> u64 {
        let start = value.iter().position(|byte| *byte != 0).unwrap_or(32);
        let width = 32 - start;
        if width == 0 && rng.chance(80) {
            self.op(0x5f);
            return 2;
        }
        let width = if rng.chance(10) {
            rng.range(width.max(1) as u64, 32) as usize
        } else {
            width.max(1)
        };
        let mut bytes = vec![0x5f + width as u8];
        bytes.extend_from_slice(&value[32 - width..]);
        self.items.push(Item::Bytes(bytes));
        3
    }

    fn push_u64(&mut self, rng: &mut Rng, value: u64) {
        self.push(rng, &word(value));
    }

    fn new_label(&mut self) -> u16 {
        self.labels += 1;
        self.labels
    }

    fn place(&mut self, label: u16) {
        self.items.push(Item::Label(label));
    }

    fn mark(&mut self, label: u16) {
        self.items.push(Item::Mark(label));
    }

    fn push_label(&mut self, label: u16, delta: u16) {
        self.items.push(Item::PushLabel(label, delta));
    }

    fn assemble(&self) -> Vec<u8> {
        let mut offsets = BTreeMap::new();
        let mut at = 0usize;
        for item in &self.items {
            match item {
                Item::Bytes(bytes) => at += bytes.len(),
                Item::Label(label) => {
                    offsets.insert(*label, at);
                    at += 1;
                }
                Item::Mark(label) => {
                    offsets.insert(*label, at);
                }
                Item::PushLabel(..) => at += 3,
            }
        }
        let mut code = Vec::with_capacity(at);
        for item in &self.items {
            match item {
                Item::Bytes(bytes) => code.extend_from_slice(bytes),
                Item::Label(_) => code.push(0x5b),
                Item::Mark(_) => {}
                Item::PushLabel(label, delta) => {
                    let target = offsets.get(label).copied().unwrap_or(0) + usize::from(*delta);
                    code.push(0x61);
                    code.extend_from_slice(&(target as u16).to_be_bytes());
                }
            }
        }
        code
    }
}

/// Operands that reach the edges of 256-bit arithmetic.
fn operand(rng: &mut Rng) -> [u8; 32] {
    let max = [0xff; 32];
    let mut sign = [0u8; 32];
    sign[0] = 0x80;
    let mut below_sign = [0xff; 32];
    below_sign[0] = 0x7f;
    match rng.below(16) {
        0 => word(0),
        1 => word(1),
        2 => word(rng.range(2, 8)),
        3 => word(*rng.pick(&[31, 32, 33, 255, 256, 257, 0x7f, 0x80, 0xff, 0x100])),
        4 => max,
        5 => {
            let mut value = max;
            value[31] = 0xfe;
            value
        }
        6 => sign,
        7 => below_sign,
        8 => {
            let bits = rng.below(256) as u32;
            U256::ONE
                .shift_left(U256::from_u64(u64::from(bits)))
                .to_be_bytes()
        }
        9 => {
            let bits = rng.below(256) as u32;
            U256::ONE
                .shift_left(U256::from_u64(u64::from(bits)))
                .wrapping_sub(U256::ONE)
                .to_be_bytes()
        }
        10 => word(rng.next_u64()),
        11 => word(rng.below(1 << 16)),
        12 => {
            // A small negative number.
            U256::ZERO
                .wrapping_sub(U256::from_u64(rng.range(1, 300)))
                .to_be_bytes()
        }
        13 => {
            let mut value = rng.word();
            value[0] |= 0x80;
            value
        }
        _ => rng.word(),
    }
}

/// Everything one case is built from.
struct Gen<'r> {
    rng: &'r mut Rng,
    target: Target,
    pre: World,
    /// The account whose code runs and whose storage it writes.
    code_owner: Address,
    slots: Vec<B256>,
    /// For a lone opcode: the gas its pushes take, so the transaction can leave the opcode
    /// itself a few units around its own charge.
    lone_cost: Option<u64>,
    /// For a stipend program: the gas its last SSTORE has left.
    stipend_target: Option<u64>,
    /// The accounts an account opcode names: the case's, a precompile, ones no account holds.
    accounts: Vec<Address>,
    /// The block's number, around which BLOCKHASH asks.
    number: u64,
}

impl Gen<'_> {
    fn slot(&mut self) -> B256 {
        if self.rng.chance(85) {
            *self.rng.pick(&self.slots)
        } else {
            B256(operand(self.rng))
        }
    }

    /// A nonzero value other than each of `taken`.
    fn fresh(&mut self, taken: &[[u8; 32]]) -> [u8; 32] {
        let mut value = operand(self.rng);
        while value == [0; 32] || taken.contains(&value) {
            value = word(self.rng.range(1, u64::MAX));
        }
        value
    }

    /// An SSTORE left exactly 2,299, 2,300, 2,301 or 2,302 gas, whatever ran before it, on a
    /// slot in one of the original / current / new combinations: a setup sets the current
    /// value (and warms the slot, or leaves it cold), then the program reads GAS and burns
    /// down to the target, first by turns of a 1,654-gas EXP loop, then exactly, by jumping
    /// into a sled of JUMPDESTs (1 gas each) at an offset computed from GAS.
    fn stipend_program(&mut self) -> Vec<u8> {
        fn push2(value: u64) -> [u8; 3] {
            let [.., high, low] = value.to_be_bytes();
            [0x61, high, low]
        }
        fn push32(program: &mut Program, value: &[u8; 32]) {
            let mut bytes = vec![0x7f];
            bytes.extend_from_slice(value);
            program.bytes(&bytes);
        }
        let mut program = Program::default();
        let key = self.slot();
        let original = self
            .pre
            .get(&self.code_owner)
            .and_then(|account| account.storage.get(&key))
            .map_or([0u8; 32], U256::to_be_bytes);
        let store = |program: &mut Program, value: &[u8; 32]| {
            push32(program, value);
            push32(program, &key.0);
            program.op(0x55);
        };
        let current = match self.rng.below(6) {
            // Untouched: clean and cold.
            0 => original,
            // Read: clean and warm.
            1 => {
                push32(&mut program, &key.0);
                program.op(0x54);
                program.op(0x50);
                original
            }
            // Written to another value, or to zero: dirty.
            2 | 3 => {
                let value = if self.rng.chance(50) && original != [0; 32] {
                    [0; 32]
                } else {
                    self.fresh(&[original])
                };
                store(&mut program, &value);
                value
            }
            // Written away and back: clean again, with refunds on the books.
            4 => {
                let away = if original == [0; 32] {
                    self.fresh(&[original])
                } else {
                    [0; 32]
                };
                store(&mut program, &away);
                store(&mut program, &original);
                original
            }
            // Written with what it holds: a warm no-op.
            _ => {
                store(&mut program, &original);
                original
            }
        };
        let new = match self.rng.below(4) {
            0 => current,
            1 => original,
            2 => [0; 32],
            _ => self.fresh(&[original, current]),
        };

        let target = *self.rng.pick(&STIPEND_TARGETS);
        self.stipend_target = Some(target);
        // From the fine GAS to the SSTORE: PUSH2, SWAP1, SUB, PUSH2, SUB, JUMP (23), the sled
        // run with its landing JUMPDEST (delta + 1) and two PUSH32 (6).
        let k = target + 30;
        // From the coarse GAS to the fine GAS: GT, ISZERO, PUSH2, JUMPI taken, JUMPDEST, GAS
        // (22). The coarse loop leaves the coarse GAS within one turn below `t`, so delta lands
        // in (46, SLED].
        let t = k + 22 + SLED;
        let coarse = program.new_label();
        let fine = program.new_label();
        let end = program.new_label();
        program.place(coarse);
        program.bytes(&push2(t));
        program.op(0x5a);
        program.op(0x11);
        program.op(0x15);
        program.push_label(fine, 0);
        program.op(0x57);
        push32(&mut program, &[0xff; 32]);
        program.bytes(&[0x60, 0x02]);
        program.op(0x0a);
        program.op(0x50);
        program.push_label(coarse, 0);
        program.op(0x56);
        program.place(fine);
        program.op(0x5a);
        program.bytes(&push2(k));
        program.op(0x90);
        program.op(0x03);
        program.push_label(end, 0);
        program.op(0x03);
        program.op(0x56);
        program.bytes(&vec![0x5b; SLED as usize]);
        program.mark(end);
        program.op(0x5b);
        store(&mut program, &new);
        program.op(0x00);
        program.assemble()
    }

    /// An address word for an account opcode: an account of the case, or now and then a word
    /// whose bytes above the low 20 the opcode drops.
    fn account_word(&mut self) -> [u8; 32] {
        if self.rng.chance(5) {
            return operand(self.rng);
        }
        let address = *self.rng.pick(&self.accounts);
        let mut word = [0u8; 32];
        word[12..].copy_from_slice(&address.0);
        if self.rng.chance(8) {
            word[..12].copy_from_slice(&self.rng.bytes(12));
        }
        word
    }

    /// A block number for BLOCKHASH: around both ends of the 256-block window, the current
    /// block, one ahead, or anything.
    fn block_number(&mut self) -> [u8; 32] {
        let number = self.number;
        match self.rng.below(10) {
            0..=2 => word(number.saturating_sub(self.rng.range(1, 256))),
            3 => word(number.saturating_sub(1)),
            4 => word(number.saturating_sub(256)),
            5 => word(number.saturating_sub(257)),
            6 => word(number),
            7 => word(number + 1),
            8 => word(0),
            _ => operand(self.rng),
        }
    }

    /// A copy's or a hash's size: mostly small, sometimes none or past any memory.
    fn copy_size(&mut self) -> [u8; 32] {
        match self.rng.below(10) {
            0 => word(0),
            1..=6 => word(self.rng.below(100)),
            7 | 8 => word(self.rng.range(100, 2_000)),
            _ => self.memory_offset(),
        }
    }

    /// The environment, block, KECCAK256 and LOG opcodes, their results left where they show.
    fn environment(&mut self, program: &mut Program) {
        match self.rng.below(18) {
            0..=2 => {
                program.op(*self.rng.pick(ENVIRONMENT_PUSHES));
                self.sink(program);
            }
            3..=5 => {
                let address = self.account_word();
                program.push(self.rng, &address);
                program.op(*self.rng.pick(ACCOUNT_READS));
                self.sink(program);
            }
            6 => {
                let size = self.copy_size();
                let start = if self.rng.chance(80) {
                    word(self.rng.below(64))
                } else {
                    operand(self.rng)
                };
                let offset = self.memory_offset();
                let address = self.account_word();
                program.push(self.rng, &size);
                program.push(self.rng, &start);
                program.push(self.rng, &offset);
                program.push(self.rng, &address);
                program.op(0x3c);
            }
            7 => {
                let start = match self.rng.below(4) {
                    0 => operand(self.rng),
                    _ => word(self.rng.below(80)),
                };
                program.push(self.rng, &start);
                program.op(0x35);
                self.sink(program);
            }
            8 => {
                let size = self.copy_size();
                let start = match self.rng.below(4) {
                    0 => operand(self.rng),
                    _ => word(self.rng.below(80)),
                };
                let offset = self.memory_offset();
                program.push(self.rng, &size);
                program.push(self.rng, &start);
                program.push(self.rng, &offset);
                program.op(*self.rng.pick(&[0x37, 0x39]));
            }
            9 => {
                let number = self.block_number();
                program.push(self.rng, &number);
                program.op(0x40);
                self.sink(program);
            }
            10 => {
                let index = if self.rng.chance(85) {
                    word(self.rng.below(8))
                } else {
                    operand(self.rng)
                };
                program.push(self.rng, &index);
                program.op(0x49);
                self.sink(program);
            }
            11..=15 => self.keccak(program),
            _ => {
                let topics = self.rng.below(5) as u8;
                for _ in 0..topics {
                    let topic = operand(self.rng);
                    program.push(self.rng, &topic);
                }
                let size = self.copy_size();
                let offset = self.memory_offset();
                program.push(self.rng, &size);
                program.push(self.rng, &offset);
                program.op(0xa0 + topics);
            }
        }
    }

    /// KECCAK256 of a range the snippet first fills with a few words: a length around the rate
    /// or a memo size, at an aligned or unaligned offset or at the end of memory (MSIZE), so the
    /// read itself expands it. A memo-sized range is hashed again, unchanged, so a memo of
    /// short inputs gets hits within the transaction.
    fn keccak(&mut self, program: &mut Program) {
        let base = self.rng.below(96);
        for word in 0..self.rng.below(4) {
            let value = operand(self.rng);
            program.push(self.rng, &value);
            program.push_u64(self.rng, base + 32 * word);
            program.op(0x52);
        }
        let length = match self.rng.below(10) {
            0..=7 => *self.rng.pick(KECCAK_LENGTHS),
            8 => self.rng.below(300),
            _ => self.rng.range(300, 3_000),
        };
        let at_end = self.rng.chance(25);
        let offset = if self.rng.chance(50) {
            base + self.rng.range(1, 31)
        } else {
            base
        };
        let repeats = if matches!(length, 20 | 32 | 64) {
            self.rng.range(2, 4)
        } else {
            1
        };
        for _ in 0..repeats {
            program.push_u64(self.rng, length);
            if at_end {
                program.op(0x59);
            } else {
                program.push_u64(self.rng, offset);
            }
            program.op(0x20);
            // Mostly stored, where the post-state and the block access list show a wrong hash.
            if self.rng.chance(70) {
                let slot = self.slot();
                program.push(self.rng, &slot.0);
                program.op(0x55);
            } else {
                self.sink(program);
            }
        }
    }

    /// A value to store: zero, the slot's original, one, or anything.
    fn store_value(&mut self, slot: &B256) -> [u8; 32] {
        let original = self
            .pre
            .get(&self.code_owner)
            .and_then(|account| account.storage.get(slot))
            .map_or([0u8; 32], U256::to_be_bytes);
        match self.rng.below(6) {
            0 | 1 => word(0),
            2 => original,
            3 => word(1),
            4 => word(self.rng.range(2, 1000)),
            _ => operand(self.rng),
        }
    }

    /// Leaves the top item somewhere it shows: storage, memory, transient storage, or popped.
    fn sink(&mut self, program: &mut Program) {
        let weights: [u64; 4] = match self.target {
            Target::Arithmetic => [25, 60, 10, 5],
            _ => [50, 30, 10, 10],
        };
        match self.rng.weighted(&weights) {
            0 => {
                let slot = self.slot();
                program.push(self.rng, &slot.0);
                program.op(0x55);
            }
            1 => {
                let offset = self.rng.below(8) * 32;
                program.push_u64(self.rng, offset);
                program.op(0x52);
            }
            2 => {
                let slot = self.slot();
                program.push(self.rng, &slot.0);
                program.op(0x5d);
            }
            _ => program.op(0x50),
        }
    }

    fn arithmetic(&mut self, program: &mut Program) {
        const BINARY: &[u8] = &[
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0a, 0x0b, 0x10, 0x11, 0x12, 0x13, 0x14,
            0x16, 0x17, 0x18, 0x1a, 0x1b, 0x1c, 0x1d,
        ];
        const UNARY: &[u8] = &[0x15, 0x19, 0x1e];
        const TERNARY: &[u8] = &[0x08, 0x09];
        let chained = self.rng.range(1, 3);
        match self.rng.below(10) {
            0..=6 => {
                let b = operand(self.rng);
                let a = operand(self.rng);
                program.push(self.rng, &b);
                program.push(self.rng, &a);
                program.op(*self.rng.pick(BINARY));
            }
            7 | 8 => {
                let a = operand(self.rng);
                program.push(self.rng, &a);
                program.op(*self.rng.pick(UNARY));
            }
            _ => {
                let n = operand(self.rng);
                let b = operand(self.rng);
                let a = operand(self.rng);
                program.push(self.rng, &n);
                program.push(self.rng, &b);
                program.push(self.rng, &a);
                program.op(*self.rng.pick(TERNARY));
            }
        }
        for _ in 1..chained {
            let other = operand(self.rng);
            program.push(self.rng, &other);
            if self.rng.chance(50) {
                program.op(0x90);
            }
            program.op(*self.rng.pick(BINARY));
        }
        self.sink(program);
    }

    fn storage(&mut self, program: &mut Program) {
        match self.rng.below(9) {
            0..=2 => {
                let slot = self.slot();
                let value = self.store_value(&slot);
                program.push(self.rng, &value);
                program.push(self.rng, &slot.0);
                program.op(0x55);
            }
            3 => {
                // The same slot written again and again: refunds and their cap.
                let slot = self.slot();
                for _ in 0..self.rng.range(2, 5) {
                    let value = self.store_value(&slot);
                    program.push(self.rng, &value);
                    program.push(self.rng, &slot.0);
                    program.op(0x55);
                }
            }
            4 => {
                let from = self.slot();
                program.push(self.rng, &from.0);
                program.op(0x54);
                self.sink(program);
            }
            5 => {
                // Increment in place.
                let slot = self.slot();
                program.push(self.rng, &slot.0);
                program.op(0x54);
                program.push_u64(self.rng, 1);
                program.op(0x01);
                program.push(self.rng, &slot.0);
                program.op(0x55);
            }
            6 => {
                let slot = self.slot();
                let value = self.store_value(&slot);
                program.push(self.rng, &value);
                program.push(self.rng, &slot.0);
                program.op(0x5d);
            }
            7 => {
                let slot = self.slot();
                program.push(self.rng, &slot.0);
                program.op(0x5c);
                self.sink(program);
            }
            _ => {
                // What is left, read back: the gas charges show in the stored number.
                program.op(0x5a);
                self.sink(program);
            }
        }
    }

    fn memory_offset(&mut self) -> [u8; 32] {
        match self.rng.below(20) {
            0..=10 => word(self.rng.below(256)),
            11 | 12 => word(*self.rng.pick(&[31, 32, 33, 63, 64, 1023, 1024, 4096])),
            13 | 14 => word(self.rng.range(1000, 70_000)),
            15 => word(self.rng.range(1 << 16, 1 << 21)),
            16 => word(*self.rng.pick(&[1 << 24, 1 << 32, u64::MAX - 31, u64::MAX])),
            17 => operand(self.rng),
            _ => word(self.rng.below(64)),
        }
    }

    fn memory(&mut self, program: &mut Program) {
        match self.rng.below(7) {
            0 | 1 => {
                let value = operand(self.rng);
                let offset = self.memory_offset();
                program.push(self.rng, &value);
                program.push(self.rng, &offset);
                program.op(0x52);
            }
            2 => {
                let value = operand(self.rng);
                let offset = self.memory_offset();
                program.push(self.rng, &value);
                program.push(self.rng, &offset);
                program.op(0x53);
            }
            3 => {
                let offset = self.memory_offset();
                program.push(self.rng, &offset);
                program.op(0x51);
                self.sink(program);
            }
            4 => {
                let length = match self.rng.below(5) {
                    0 => word(0),
                    1..=3 => word(self.rng.below(200)),
                    _ => self.memory_offset(),
                };
                let source = self.memory_offset();
                let destination = self.memory_offset();
                program.push(self.rng, &length);
                program.push(self.rng, &source);
                program.push(self.rng, &destination);
                program.op(0x5e);
            }
            5 => {
                program.op(0x59);
                self.sink(program);
            }
            _ => {
                program.op(0x58);
                self.sink(program);
            }
        }
    }

    /// DUP, SWAP, DUPN, SWAPN and EXCHANGE over a stack pushed for them, the result stored
    /// and the stack popped back.
    fn stack(&mut self, program: &mut Program) {
        let (depth, op, immediate) = match self.rng.below(5) {
            0 => {
                let n = self.rng.range(1, 16) as usize;
                (
                    n + usize::from(self.rng.chance(90)) - 1,
                    0x80 + n as u8 - 1,
                    None,
                )
            }
            1 => {
                let n = self.rng.range(1, 16) as usize;
                (
                    n + usize::from(self.rng.chance(90)),
                    0x90 + n as u8 - 1,
                    None,
                )
            }
            kind => {
                let immediate = if self.rng.chance(8) {
                    self.rng.range(91, 127) as u8
                } else if self.rng.chance(50) {
                    self.rng.range(0, 30) as u8
                } else {
                    self.rng.range(128, 255) as u8
                };
                let op = 0xe4 + kind as u8;
                // DUPN n: 17..=235 deep; SWAPN n+1; EXCHANGE m+1 with m <= 29.
                let needed = match op {
                    0xe6 => usize::from(immediate.wrapping_add(145)),
                    0xe7 => usize::from(immediate.wrapping_add(145)) + 1,
                    _ => 30,
                };
                let depth = if self.rng.chance(85) {
                    needed.min(240)
                } else {
                    needed.saturating_sub(self.rng.range(1, 3) as usize)
                };
                (depth, op, Some(immediate))
            }
        };
        if depth > 0 {
            // A loop of PUSH0 for deep stacks, distinct values for shallow ones.
            if depth > 24 {
                program.push_u64(self.rng, depth as u64);
                let top = program.new_label();
                program.place(top);
                program.push_u64(self.rng, 1);
                program.op(0x90);
                program.op(0x03);
                program.op(0x80);
                program.op(0x80);
                program.op(0x15);
                let done = program.new_label();
                program.push_label(done, 0);
                program.op(0x57);
                program.push_label(top, 0);
                program.op(0x56);
                program.place(done);
                program.op(0x50);
            } else {
                for _ in 0..depth {
                    let value = operand(self.rng);
                    program.push(self.rng, &value);
                }
            }
        }
        program.op(op);
        if let Some(immediate) = immediate {
            program.bytes(&[immediate]);
        }
        self.sink(program);
        // DUP and DUPN leave one more item than they found; the sink took one.
        let left = if op < 0x90 || op == 0xe6 {
            depth
        } else {
            depth.saturating_sub(1)
        };
        for _ in 0..left.min(1100) {
            program.op(0x50);
        }
    }

    /// A conditional skip over a block, or a short counted loop around one.
    fn flow(&mut self, program: &mut Program, depth: u32) {
        if self.rng.chance(50) {
            let skip = program.new_label();
            let condition = if self.rng.chance(50) {
                word(self.rng.below(2))
            } else {
                operand(self.rng)
            };
            program.push(self.rng, &condition);
            program.push_label(skip, 0);
            program.op(0x57);
            let snippets = self.rng.range(1, 3) as usize;
            self.body(program, snippets, depth + 1);
            program.place(skip);
        } else {
            let count = self.rng.range(1, 12);
            program.push_u64(self.rng, count);
            let top = program.new_label();
            program.place(top);
            let snippets = self.rng.range(1, 3) as usize;
            self.body(program, snippets, depth + 1);
            program.push_u64(self.rng, 1);
            program.op(0x90);
            program.op(0x03);
            program.op(0x80);
            program.push_label(top, 0);
            program.op(0x57);
            program.op(0x50);
        }
    }

    /// A call target: an account of the case (a precompile among them), now and then with bytes
    /// above the low 20 that the call drops.
    fn call_target(&mut self) -> [u8; 32] {
        let address = *self.rng.pick(&self.accounts);
        let mut word = [0u8; 32];
        word[12..].copy_from_slice(&address.0);
        if self.rng.chance(5) {
            word[..12].copy_from_slice(&self.rng.bytes(12));
        }
        word
    }

    /// A call's gas operand: all there is (GAS), none, a few units around the stipend, or more
    /// than any frame has.
    fn call_gas(&mut self, program: &mut Program) {
        match self.rng.below(8) {
            0..=3 => program.op(0x5a),
            4 => {
                program.op(0x5f);
            }
            5 => {
                let gas = self.rng.range(1, 3_000);
                program.push_u64(self.rng, gas);
            }
            6 => {
                let gas = self.rng.range(2_290, 40_000);
                program.push_u64(self.rng, gas);
            }
            _ => {
                let gas = operand(self.rng);
                program.push(self.rng, &gas);
            }
        }
    }

    /// A value to send: mostly none, one wei or a little, sometimes more than any balance.
    fn call_value(&mut self) -> [u8; 32] {
        match self.rng.below(8) {
            0..=3 => word(0),
            4 => word(1),
            5 => word(self.rng.range(2, 1_000_000)),
            6 => word(self.rng.next_u64() >> 8),
            _ => operand(self.rng),
        }
    }

    fn call_size(&mut self) -> [u8; 32] {
        match self.rng.below(10) {
            0..=3 => word(0),
            4..=7 => word(self.rng.below(100)),
            8 => word(self.rng.range(100, 2_000)),
            _ => self.memory_offset(),
        }
    }

    fn call_offset(&mut self) -> [u8; 32] {
        if self.rng.chance(85) {
            word(self.rng.below(128))
        } else {
            self.memory_offset()
        }
    }

    /// The CALL family (`vm/instructions/system.py` `call`, `callcode`, `delegatecall`,
    /// `staticcall`): a call into one of the case's accounts, its status kept
    /// where it shows, and now and then its return data read back.
    fn call(&mut self, program: &mut Program) {
        let op = *self.rng.pick(&[0xf1, 0xf1, 0xf2, 0xf4, 0xfa]);
        let (out_size, out_offset) = (self.call_size(), self.call_offset());
        let (in_size, in_offset) = (self.call_size(), self.call_offset());
        program.push(self.rng, &out_size);
        program.push(self.rng, &out_offset);
        program.push(self.rng, &in_size);
        program.push(self.rng, &in_offset);
        if matches!(op, 0xf1 | 0xf2) {
            let value = self.call_value();
            program.push(self.rng, &value);
        }
        let target = self.call_target();
        program.push(self.rng, &target);
        self.call_gas(program);
        program.op(op);
        self.sink(program);
        if self.rng.chance(40) {
            self.return_data(program);
        }
    }

    /// RETURNDATASIZE and RETURNDATACOPY around the end of the return data
    /// (`vm/instructions/environment.py` `returndatasize`, `returndatacopy`): its
    /// size, all of it, one byte past it, and empty copies at and past its end.
    fn return_data(&mut self, program: &mut Program) {
        let destination = self.rng.below(96);
        match self.rng.below(5) {
            0 => {
                program.op(0x3d);
                self.sink(program);
            }
            1 => {
                program.op(0x3d);
                program.op(0x5f);
                program.push_u64(self.rng, destination);
                program.op(0x3e);
                program.push_u64(self.rng, destination);
                program.op(0x51);
                self.sink(program);
            }
            2 => {
                program.op(0x3d);
                program.push_u64(self.rng, 1);
                program.op(0x01);
                program.op(0x5f);
                program.push_u64(self.rng, destination);
                program.op(0x3e);
            }
            3 => {
                program.op(0x5f);
                program.op(0x3d);
                program.push_u64(self.rng, destination);
                program.op(0x3e);
            }
            _ => {
                program.op(0x5f);
                program.op(0x3d);
                program.push_u64(self.rng, 1);
                program.op(0x01);
                program.push_u64(self.rng, destination);
                program.op(0x3e);
            }
        }
    }

    /// CREATE and CREATE2 (`vm/instructions/system.py` `create`, `create2`, `generic_create`):
    /// an initcode written to memory and run with a value,
    /// at sizes around the initcode limit, a CREATE2 salt now and then repeated for a
    /// collision, and the new account now and then called.
    fn create(&mut self, program: &mut Program, nesting: u32) {
        let init = self.init_code(nesting + 1);
        let base = *self.rng.pick(&[0u64, 0, 32, 7]);
        write_memory(self.rng, program, base, &init);
        let size = match self.rng.below(14) {
            0 => word(0),
            1 => word(MAX_INIT_CODE_SIZE + 1),
            2 => word(MAX_INIT_CODE_SIZE),
            3 => self.memory_offset(),
            _ => word(init.len() as u64),
        };
        let create2 = self.rng.chance(50);
        let salt = if self.rng.chance(70) {
            word(self.rng.below(3))
        } else {
            operand(self.rng)
        };
        let repeats = if create2 && self.rng.chance(30) { 2 } else { 1 };
        let value = self.call_value();
        for _ in 0..repeats {
            if create2 {
                program.push(self.rng, &salt);
            }
            program.push(self.rng, &size);
            program.push_u64(self.rng, base);
            program.push(self.rng, &value);
            program.op(if create2 { 0xf5 } else { 0xf0 });
            if self.rng.chance(40) {
                // CALL(GAS, the new address, value, in, out): the address is under the five
                // operands pushed.
                for operand in [
                    word(self.rng.below(64)),
                    word(self.rng.below(64)),
                    word(self.rng.below(64)),
                    word(0),
                    self.call_value(),
                ] {
                    program.push(self.rng, &operand);
                }
                program.op(0x85);
                program.op(0x5a);
                program.op(0xf1);
                self.sink(program);
                if self.rng.chance(40) {
                    self.return_data(program);
                }
            }
            self.sink(program);
        }
    }

    /// An initcode: a few writes and calls of its own, then a deployment (of a callee program,
    /// of the largest code and one byte past it, of a code that starts with 0xEF, of nothing),
    /// a revert with data, an invalid opcode or a self-destruct.
    fn init_code(&mut self, nesting: u32) -> Vec<u8> {
        let mut program = Program::default();
        for _ in 0..self.rng.below(4) {
            self.callee_snippet(&mut program, nesting);
        }
        match self.rng.below(12) {
            0..=4 => {
                let code = self.callee_program(nesting);
                write_memory(self.rng, &mut program, 0, &code);
                program.push_u64(self.rng, code.len() as u64);
                program.op(0x5f);
                program.op(0xf3);
            }
            5 => {
                let len = *self.rng.pick(&[MAX_CODE_SIZE, MAX_CODE_SIZE + 1]);
                program.push_u64(self.rng, len);
                program.op(0x5f);
                program.op(0xf3);
            }
            6 => {
                let mut code = vec![0xef];
                let len = self.rng.below(40) as usize;
                code.extend(self.rng.bytes(len));
                write_memory(self.rng, &mut program, 0, &code);
                program.push_u64(self.rng, code.len() as u64);
                program.op(0x5f);
                program.op(0xf3);
            }
            7 => {
                let len = self.rng.below(70) as usize;
                let data = self.rng.bytes(len);
                write_memory(self.rng, &mut program, 0, &data);
                program.push_u64(self.rng, data.len() as u64);
                program.op(0x5f);
                program.op(0xfd);
            }
            8 => program.op(0xfe),
            9 => self.selfdestruct(&mut program),
            10 => program.op(0x00),
            _ => {
                program.op(0x5f);
                program.op(0x5f);
                program.op(0xf3);
            }
        }
        program.assemble()
    }

    /// A program a call or a creation runs: a few snippets, calls and creations among them
    /// while `nesting` is small, then an ending.
    fn callee_program(&mut self, nesting: u32) -> Vec<u8> {
        let mut program = Program::default();
        for _ in 0..self.rng.range(0, 4) {
            self.callee_snippet(&mut program, nesting);
        }
        match self.rng.below(12) {
            0..=4 => {
                let length = *self.rng.pick(&[0, 1, 31, 32, 33, 64, 100]);
                let offset = self.rng.below(40);
                program.push_u64(self.rng, length);
                program.push_u64(self.rng, offset);
                program.op(if self.rng.chance(75) { 0xf3 } else { 0xfd });
            }
            5 | 6 => program.op(0x00),
            7 => program.op(0xfe),
            8 | 9 => self.selfdestruct(&mut program),
            10 => {
                // Out of gas: a loop until nothing is left.
                let top = program.new_label();
                program.place(top);
                program.push_label(top, 0);
                program.op(0x56);
            }
            _ => {}
        }
        program.assemble()
    }

    fn callee_snippet(&mut self, program: &mut Program, nesting: u32) {
        match self.rng.below(10) {
            0..=2 => self.storage(program),
            3 => self.arithmetic(program),
            4 => self.environment(program),
            5 => self.memory(program),
            6 | 7 if nesting < 3 => self.call(program),
            8 if nesting < 2 => self.create(program, nesting),
            _ => {
                // The value it came with, the balance it has, what it reads of its caller.
                program.op(*self.rng.pick(&[0x34, 0x47, 0x33, 0x30, 0x36, 0x3d]));
                self.sink(program);
            }
        }
    }

    /// SELFDESTRUCT (`vm/instructions/system.py` `selfdestruct`) to itself, a precompile, an
    /// account no one holds, or one of the
    /// case's.
    fn selfdestruct(&mut self, program: &mut Program) {
        match self.rng.below(6) {
            0 => program.op(0x30),
            1 => {
                let mut target = [0u8; 32];
                target[12..].copy_from_slice(&any_precompile(self.rng).0);
                program.push(self.rng, &target);
            }
            2 => {
                let mut fresh = self.rng.word();
                fresh[12] = 0x0d;
                program.push(self.rng, &fresh);
            }
            _ => {
                let target = self.call_target();
                program.push(self.rng, &target);
            }
        }
        program.op(0xff);
    }

    /// The system opcodes of a program: calls, creations, the return data alone.
    fn system(&mut self, program: &mut Program) {
        match self.rng.below(10) {
            0..=5 => self.call(program),
            6..=8 => self.create(program, 0),
            _ => self.return_data(program),
        }
    }

    fn snippet(&mut self, program: &mut Program, depth: u32) {
        let weights: [u64; 7] = match self.target {
            Target::Storage => [10, 45, 10, 10, 15, 10, 0],
            Target::Arithmetic => [65, 15, 5, 5, 10, 0, 0],
            Target::Precompiles => [20, 40, 10, 5, 15, 10, 0],
            Target::Calls => [5, 20, 5, 3, 10, 7, 50],
            Target::Evm => [20, 15, 20, 15, 15, 15, 8],
        };
        match self.rng.weighted(&weights) {
            0 => self.arithmetic(program),
            1 => self.storage(program),
            2 => self.memory(program),
            3 => self.stack(program),
            4 if depth < 2 => self.flow(program, depth),
            4 => self.storage(program),
            5 => self.environment(program),
            _ => self.system(program),
        }
    }

    fn body(&mut self, program: &mut Program, snippets: usize, depth: u32) {
        for _ in 0..snippets {
            self.snippet(program, depth);
        }
    }

    /// Random runnable bytes: mostly stack faults and invalid jumps, sometimes more.
    fn soup(&mut self, program: &mut Program) {
        for _ in 0..self.rng.range(1, 40) {
            let op = *self.rng.pick(RUNNABLE);
            let mut bytes = vec![op];
            if (0x60..=0x7f).contains(&op) {
                bytes.extend(self.rng.bytes(usize::from(op - 0x5f)));
            } else if (0xe6..=0xe8).contains(&op) {
                bytes.push(self.rng.next_u64() as u8);
            }
            program.bytes(&bytes);
        }
    }

    fn terminate(&mut self, program: &mut Program) {
        match self.rng.below(22) {
            0..=3 => {}
            4 | 5 | 11 => program.op(0x00),
            6..=9 | 16..=21 => {
                let length = if self.rng.chance(85) {
                    word(self.rng.below(257))
                } else {
                    self.memory_offset()
                };
                let offset = if self.rng.chance(80) {
                    word(self.rng.below(64))
                } else {
                    self.memory_offset()
                };
                program.push(self.rng, &length);
                program.push(self.rng, &offset);
                program.op(if self.rng.chance(60) { 0xf3 } else { 0xfd });
            }
            10 => program.op(if self.rng.chance(50) {
                0xfe
            } else {
                *self.rng.pick(UNDEFINED)
            }),
            12 => {
                // A jump to a byte that is no JUMPDEST: inside PUSH data or anywhere.
                let data = program.new_label();
                program.push_label(data, 1);
                program.op(0x56);
                program.mark(data);
                program.bytes(&[0x60, 0x5b]);
            }
            13 => {
                // Pushes until the stack overflows.
                let top = program.new_label();
                program.place(top);
                program.op(0x5f);
                program.push_label(top, 0);
                program.op(0x56);
            }
            14 => program.op(*self.rng.pick(&[0x01, 0x50, 0x56, 0x57, 0x55, 0x8f, 0x9f])),
            15 if matches!(self.target, Target::Calls | Target::Evm) => self.selfdestruct(program),
            _ => self.soup(program),
        }
    }

    /// The `precompiles` target's contract (the module documentation): its code, and the call
    /// data its CALLDATACOPY inputs come from.
    fn precompile_program(&mut self) -> (Vec<u8>, Vec<u8>) {
        let mut program = Program::default();
        let data = program.new_label();
        let mut section = Vec::new();
        let mut calldata = Vec::new();
        let calls = self.rng.range(1, 3);
        // Four result words a call from 0; inputs, outputs and copies above them.
        let mut cursor = 0x200u64;
        for call in 0..calls {
            self.precompile_call(
                &mut program,
                RESULTS_PER_CALL * call,
                &mut cursor,
                (data, &mut section),
                &mut calldata,
            );
        }
        let size = RESULTS_PER_CALL * calls;
        match self.rng.below(10) {
            0..=5 => {
                program.push_u64(self.rng, size);
                program.op(0x5f);
                program.op(0xa0);
                program.push_u64(self.rng, size);
                program.op(0x5f);
                program.op(0xf3);
            }
            6 | 7 => {
                program.push_u64(self.rng, size);
                program.op(0x5f);
                program.op(0xf3);
            }
            8 => {
                program.push_u64(self.rng, size);
                program.op(0x5f);
                program.op(0xfd);
            }
            _ => program.op(0x00),
        }
        // The data section past the end, never run.
        program.op(0x00);
        program.mark(data);
        program.bytes(&section);
        (program.assemble(), calldata)
    }

    /// One call of a precompile: its input copied to memory at `cursor`, the call, and four
    /// result words at `results` (success, return data size, its keccak256, the out range's
    /// first word). `cursor` moves past everything the call uses, so each input lands in fresh
    /// memory, zeros after it.
    fn precompile_call(
        &mut self,
        program: &mut Program,
        results: u64,
        cursor: &mut u64,
        (data, section): (u16, &mut Vec<u8>),
        calldata: &mut Vec<u8>,
    ) {
        let precompile = pick_precompile(self.rng);
        let input = precompile_inputs::input(self.rng, precompile);
        let len = input.len() as u64;
        let base = *cursor + *self.rng.pick(&[0u64, 0, 0, 7, 32]);
        if len <= 128 && self.rng.chance(40) {
            write_memory(self.rng, program, base, &input);
        } else if len <= 6_000 && self.rng.chance(70) {
            program.push_u64(self.rng, len);
            program.push_label(data, section.len() as u16);
            program.push_u64(self.rng, base);
            program.op(0x39);
            section.extend_from_slice(&input);
        } else {
            program.push_u64(self.rng, len);
            program.push_u64(self.rng, calldata.len() as u64);
            program.push_u64(self.rng, base);
            program.op(0x37);
            calldata.extend_from_slice(&input);
        }
        // The length the call names: the input's, or one off it, which reads one byte less or
        // a zero more.
        let named = match self.rng.below(12) {
            0 => len.saturating_sub(1),
            1 => len + 1,
            _ => len,
        };
        let mut named_input = input.clone();
        named_input.resize(named as usize, 0);
        let out_offset = (base + named + 63) / 32 * 32;
        let out_size = match self.rng.below(8) {
            0 => 0,
            1 => 31,
            2 => 32,
            3 => 64,
            4 => 128,
            5 => 256,
            _ => self.rng.below(300),
        };
        let scratch = (out_offset + out_size + 63) / 32 * 32;
        // The return data is at most MODEXP's 1,024 bytes or IDENTITY's input.
        *cursor = (scratch + named.max(1_024) + 63) / 32 * 32;

        let op = *self.rng.pick(&[0xfa, 0xfa, 0xf1, 0xf1, 0xf4, 0xf2]);
        let value = if matches!(op, 0xf1 | 0xf2) && self.rng.chance(25) {
            self.rng.range(1, 1_000)
        } else {
            0
        };
        // A call with value adds the stipend to what it forwards.
        let stipend = if value > 0 { 2_300 } else { 0 };
        let charged = precompile_charge(precompile, &named_input);
        program.push_u64(self.rng, out_size);
        program.push_u64(self.rng, out_offset);
        program.push_u64(self.rng, named);
        program.push_u64(self.rng, base);
        if matches!(op, 0xf1 | 0xf2) {
            program.push_u64(self.rng, value);
        }
        let mut address = [0u8; 32];
        address[30..].copy_from_slice(&precompile.address().to_be_bytes());
        program.push(self.rng, &address);
        match self.rng.below(10) {
            0..=3 => program.op(0x5a),
            4..=7 => {
                let delta = *self.rng.pick(&[-1i64, -1, 0, 0, 1, 1, 2, 50]);
                let gas = charged.saturating_add_signed(delta).saturating_sub(stipend);
                program.push_u64(self.rng, gas);
            }
            8 => program.push_u64(self.rng, charged / 2),
            _ => {
                let gas = operand(self.rng);
                program.push(self.rng, &gas);
            }
        }
        program.op(op);
        program.push_u64(self.rng, results);
        program.op(0x52);
        program.op(0x3d);
        program.push_u64(self.rng, results + 32);
        program.op(0x52);
        program.op(0x3d);
        program.op(0x5f);
        program.push_u64(self.rng, scratch);
        program.op(0x3e);
        program.op(0x3d);
        program.push_u64(self.rng, scratch);
        program.op(0x20);
        program.push_u64(self.rng, results + 64);
        program.op(0x52);
        program.push_u64(self.rng, out_offset);
        program.op(0x51);
        program.push_u64(self.rng, results + 96);
        program.op(0x52);
    }

    fn program(&mut self, tight: bool) -> Vec<u8> {
        let mut program = Program::default();
        if tight {
            // A few operations that run out of gas near where they fault, if they fault:
            // which exception wins then depends on the order of the checks.
            if self.rng.chance(15) {
                // An account or slot read with gas a few units around its charge: the read
                // happens only if the charge is paid.
                let op = *self.rng.pick(&[0x31, 0x3b, 0x3c, 0x3f, 0x47, 0x54]);
                let mut cost = 0;
                let charge = match op {
                    0x47 => 5,
                    0x54 => {
                        let slot = self.slot();
                        cost += program.push(self.rng, &slot.0);
                        *self.rng.pick(READ_CHARGES)
                    }
                    0x3c => {
                        // Into fresh memory: one charge for the access, the code read, the
                        // words copied and the words of memory they take.
                        let size = self.rng.below(96);
                        let start = self.rng.below(8);
                        let offset = self.rng.below(64);
                        cost += program.push(self.rng, &word(size));
                        cost += program.push(self.rng, &word(start));
                        cost += program.push(self.rng, &word(offset));
                        let address = self.account_word();
                        cost += program.push(self.rng, &address);
                        let words = if size == 0 {
                            0
                        } else {
                            (offset + size).div_ceil(32)
                        };
                        let access = *self.rng.pick(&[100, 3_000]);
                        access + 100 + 3 * size.div_ceil(32) + 3 * words + words * words / 512
                    }
                    _ => {
                        let address = self.account_word();
                        cost += program.push(self.rng, &address);
                        *self.rng.pick(READ_CHARGES)
                    }
                };
                self.lone_cost = Some(cost + charge.saturating_sub(6));
                program.op(op);
                return program.assemble();
            }
            if self.rng.chance(40) {
                // One opcode over zero to three items.
                let mut cost = 0;
                for _ in 0..self.rng.below(4) {
                    let value = operand(self.rng);
                    cost += program.push(self.rng, &value);
                }
                self.lone_cost = Some(cost);
                // Weighted to the opcodes whose stack, gas and destination checks interleave.
                let op = match self.rng.below(6) {
                    0 => 0x80 + self.rng.below(32) as u8,
                    1 => 0x5f + self.rng.below(33) as u8,
                    2 => *self.rng.pick(&[0x56, 0x57]),
                    3 => 0xe6 + self.rng.below(3) as u8,
                    _ => *self.rng.pick(RUNNABLE),
                };
                program.op(op);
                if (0xe6..=0xe8).contains(&op) {
                    program.bytes(&[self.rng.next_u64() as u8]);
                }
                return program.assemble();
            }
            if self.rng.chance(50) {
                self.soup(&mut program);
            } else {
                let snippets = self.rng.range(1, 3) as usize;
                self.body(&mut program, snippets, 1);
                self.terminate(&mut program);
            }
            let mut code = program.assemble();
            code.truncate(self.rng.range(1, 12) as usize);
            return code;
        }
        if self.target == Target::Evm && self.rng.chance(8) {
            self.soup(&mut program);
            return program.assemble();
        }
        let snippets = self.rng.range(1, 24) as usize;
        self.body(&mut program, snippets, 0);
        self.terminate(&mut program);
        program.assemble()
    }
}

/// Bytes of result words a precompile call of the `precompiles` target leaves.
const RESULTS_PER_CALL: u64 = 128;

/// A precompile, weighted to the ones with the most to get wrong.
fn pick_precompile(rng: &mut Rng) -> Precompile {
    const WEIGHTS: [(Precompile, u64); 18] = [
        (Precompile::Ecrecover, 6),
        (Precompile::Sha256, 3),
        (Precompile::Ripemd160, 3),
        (Precompile::Identity, 3),
        (Precompile::Modexp, 12),
        (Precompile::Bn254Add, 6),
        (Precompile::Bn254Mul, 7),
        (Precompile::Bn254Pairing, 10),
        (Precompile::Blake2f, 5),
        (Precompile::PointEvaluation, 6),
        (Precompile::Bls12G1Add, 4),
        (Precompile::Bls12G1Msm, 5),
        (Precompile::Bls12G2Add, 4),
        (Precompile::Bls12G2Msm, 5),
        (Precompile::Bls12Pairing, 6),
        (Precompile::Bls12MapFpToG1, 3),
        (Precompile::Bls12MapFp2ToG2, 3),
        (Precompile::P256Verify, 6),
    ];
    let weights: Vec<u64> = WEIGHTS.iter().map(|(_, weight)| *weight).collect();
    WEIGHTS[rng.weighted(&weights)].0
}

/// The gas the guest's precompile charges for `input`, out of a transaction's most: where a
/// call's gas is set to put out of gas at the boundary. A wrong charge in the guest moves the
/// boundary, and the oracles disagree with where it falls.
fn precompile_charge(precompile: Precompile, input: &[u8]) -> u64 {
    let most = 1u64 << 24;
    let mut gas = most;
    let mut output = [0u8; precompiles::OUTPUT_MAX];
    let _ = precompiles::run(
        precompile,
        input,
        &mut gas,
        &crypto::HostCrypto,
        &mut output,
    );
    most - gas
}

/// `compute_contract_address`: `keccak256(rlp([creator, nonce]))[12:]`.
fn create_address(creator: &Address, nonce: u64) -> Address {
    use crypto::Crypto;
    let mut payload = Vec::new();
    crate::case::rlp::bytes(&mut payload, &creator.0);
    crate::case::rlp::u64(&mut payload, nonce);
    let mut encoding = Vec::new();
    crate::case::rlp::list(&mut encoding, &payload);
    let hash = crypto::HostCrypto.keccak256(&encoding);
    Address::from_slice(&hash.0[12..]).unwrap_or(Address::ZERO)
}

/// `MAX_INIT_CODE_SIZE` and `MAX_CODE_SIZE` (EIP-7954).
const MAX_INIT_CODE_SIZE: u64 = 131_072;
const MAX_CODE_SIZE: u64 = 65_536;

/// Writes `bytes` to memory from `base` on, a PUSH32 and an MSTORE a word; the last word's
/// tail is zeros.
fn write_memory(rng: &mut Rng, program: &mut Program, base: u64, bytes: &[u8]) {
    for (index, chunk) in bytes.chunks(32).enumerate() {
        let mut value = [0u8; 32];
        value[..chunk.len()].copy_from_slice(chunk);
        let mut push = vec![0x7f];
        push.extend_from_slice(&value);
        program.bytes(&push);
        program.push_u64(rng, base + 32 * index as u64);
        program.op(0x52);
    }
}

/// A program that counts its depth in transient storage, keeps its own depth on the stack,
/// calls itself with all its gas (and one wei for `value`), and at depth 1 stores the deepest
/// count: as deep as 63/64 of the gas a level allows.
fn self_caller(value: bool) -> Vec<u8> {
    let mut code = vec![0x5f, 0x5c, 0x60, 0x01, 0x01, 0x80, 0x5f, 0x5d];
    code.extend([0x5f, 0x5f, 0x5f, 0x5f]);
    code.extend(if value { vec![0x60, 0x01] } else { vec![0x5f] });
    code.extend([0x30, 0x5a, 0xf1, 0x50, 0x60, 0x01, 0x14]);
    let store = code.len() as u8 + 4;
    code.extend([0x60, store, 0x57, 0x00, 0x5b, 0x5f, 0x5c, 0x5f, 0x55, 0x00]);
    code
}

fn designator(address: &Address) -> Vec<u8> {
    let mut code = vec![0xef, 0x01, 0x00];
    code.extend_from_slice(&address.0);
    code
}

/// A balance that keeps every sum below 2^255.
fn balance(rng: &mut Rng) -> U256 {
    match rng.below(5) {
        0 => U256::from_u64(rng.range(1, 1000)),
        1 => U256::from_u64(rng.next_u64() >> 8),
        2 => U256::from_u64(1_000_000_000_000_000_000),
        3 => U256::from_be_bytes(&{
            let mut value = rng.word();
            value[..16].fill(0);
            value
        }),
        _ => U256::ZERO,
    }
}

pub fn generate(target: Target, seed: u64, index: u64) -> Case {
    generate_for(target, CaseFork::Amsterdam, seed, index)
}

/// [`generate`] under `fork`'s rules: the same shapes, with gas limits around that fork's
/// intrinsic cost and charges.
pub fn generate_for(target: Target, fork: CaseFork, seed: u64, index: u64) -> Case {
    let mut rng = Rng::for_case(seed, target.stream(), index);
    let rng = &mut rng;

    // The environment.
    let base_fee = match rng.below(6) {
        0 => 0,
        1 => 1,
        2 => 7,
        3 => 1_000_000_000,
        4 => rng.range(1, 100_000),
        _ => rng.range(1, 1 << 40),
    };
    let excess_blob_gas = match rng.below(8) {
        0..=3 => 0,
        4..=6 => rng.range(1, 1 << 24),
        _ => rng.range(1 << 24, 1 << 28),
    };
    let mut env = Env {
        coinbase: COINBASE,
        gas_limit: *rng.pick(&[30_000_000, 36_000_000, 60_000_000, 100_000_000]),
        number: rng.range(1, 1 << 24),
        timestamp: rng.range(1, 1 << 40),
        prev_randao: B256(rng.word()),
        base_fee,
        excess_blob_gas,
        slot_number: rng.range(0, 1 << 30),
    };

    // The sender and the account the transaction calls.
    let key_index = rng.index(3);
    let key = KEYS[key_index];
    let sender = crate::case::address_of(&key);
    let mut pre = World::new();
    let mut slots: Vec<B256> = (0..rng.range(1, 6)).map(slot_key).collect();
    if rng.chance(30) {
        slots.push(B256(operand(rng)));
    }

    let code_holder = contract(1);
    let mut accounts = vec![
        sender,
        code_holder,
        crate::case::address_of(&KEYS[3]),
        crate::case::address_of(&KEYS[4]),
        COINBASE,
        any_precompile(rng),
        Address::ZERO,
    ];
    let mut fresh = rng.word();
    fresh[0] = 0x0f;
    accounts.extend(Address::from_slice(&fresh[..20]));
    // The called contract's neighbours, which its calls reach.
    let neighbours = if target == Target::Calls {
        vec![contract(2), contract(3), contract(4)]
    } else {
        Vec::new()
    };
    accounts.extend(&neighbours);
    let owner_kind = match target {
        Target::Storage | Target::Arithmetic | Target::Evm => rng.weighted(&[80, 15, 0, 5, 0, 0]),
        Target::Calls => rng.weighted(&[55, 15, 5, 10, 5, 10]),
        Target::Precompiles => rng.weighted(&[75, 5, 10, 5, 5, 0]),
    };
    // A quarter of the precompiles target's transactions go straight to a precompile.
    let direct = (target == Target::Precompiles && rng.chance(25)).then(|| {
        let chosen = pick_precompile(rng);
        (chosen, precompile_inputs::input(rng, chosen))
    });
    let creation = match target {
        Target::Calls => rng.chance(20),
        Target::Evm => rng.chance(4),
        _ => false,
    };
    // 0 a contract, 1 an account delegated to the contract, 2 an account delegated to a
    // precompile, 3 an account without code, 4 no account, 5 the sender itself.
    let to = match owner_kind {
        0 => code_holder,
        1..=3 => crate::case::address_of(&KEYS[3]),
        4 => {
            let mut address = rng.word();
            address[0] = 0x0e;
            Address::from_slice(&address[..20]).unwrap_or(contract(9))
        }
        _ => sender,
    };
    let code_owner = to;

    accounts.push(to);
    let mut generator = Gen {
        rng,
        target,
        pre: World::new(),
        code_owner,
        slots,
        lone_cost: None,
        stipend_target: None,
        accounts,
        number: env.number,
    };
    // Pre-state storage of whoever runs the code, then the code.
    let mut storage = BTreeMap::new();
    for slot in generator.slots.clone() {
        if generator.rng.chance(60) {
            let value = U256::from_be_bytes(&operand(generator.rng));
            if !value.is_zero() {
                storage.insert(slot, value);
            }
        }
    }
    generator.pre.insert(
        code_owner,
        Account {
            storage: storage.clone(),
            ..Account::default()
        },
    );
    // Gas tight around a short program, for the targets that run code.
    let tight = matches!(target, Target::Evm | Target::Storage | Target::Arithmetic)
        && generator.rng.chance(12);
    // A quarter of the storage cases end in an SSTORE at the stipend sentry.
    let stipend = target == Target::Storage && !tight && generator.rng.chance(25);
    let (code, program_data) = if stipend {
        (generator.stipend_program(), Vec::new())
    } else if target == Target::Precompiles {
        generator.precompile_program()
    } else {
        (generator.program(tight), Vec::new())
    };
    let neighbour_codes: Vec<Vec<u8>> = neighbours
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if index == 1 && generator.rng.chance(20) {
                // An account delegated to a neighbour, so that a CALL, not the transaction, is
                // what first loads a delegate's code (LEVM's `resolve_call_delegation_split`).
                designator(&contract(2))
            } else if index == 2 && generator.rng.chance(60) {
                self_caller(generator.rng.chance(30))
            } else {
                generator.callee_program(1)
            }
        })
        .collect();
    let init_code = creation.then(|| generator.init_code(0));
    let lone_cost = generator.lone_cost;
    let rng = generator.rng;
    for (address, code) in neighbours.iter().zip(neighbour_codes) {
        let mut storage = BTreeMap::new();
        if rng.chance(50) {
            storage.insert(slot_key(0), U256::from_u64(rng.range(1, 5)));
        }
        pre.insert(
            *address,
            Account {
                nonce: 1,
                balance: balance(rng),
                code,
                storage,
            },
        );
    }

    match owner_kind {
        0 => {
            pre.insert(
                code_holder,
                Account {
                    nonce: rng.range(0, 2),
                    balance: balance(rng),
                    code: code.clone(),
                    storage,
                },
            );
        }
        1..=3 => {
            let delegate = match owner_kind {
                1 => Some(code_holder),
                2 => Some(any_precompile(rng)),
                _ => None,
            };
            pre.insert(
                to,
                Account {
                    nonce: rng.range(0, 3),
                    balance: balance(rng).wrapping_add(U256::ONE),
                    code: delegate.as_ref().map(designator).unwrap_or_default(),
                    storage,
                },
            );
            if owner_kind == 1 || rng.chance(30) {
                pre.insert(
                    code_holder,
                    Account {
                        nonce: 1,
                        balance: balance(rng),
                        code: code.clone(),
                        storage: BTreeMap::new(),
                    },
                );
            }
        }
        _ => {}
    }

    // The transaction's shape. A blob or set-code transaction names its target.
    let tx_type = match target {
        _ if creation => rng.weighted(&[20, 20, 60, 0, 0]) as u8,
        Target::Calls => rng.weighted(&[10, 10, 30, 10, 40]) as u8,
        Target::Precompiles => rng.weighted(&[10, 10, 40, 10, 30]) as u8,
        Target::Evm => rng.weighted(&[15, 15, 30, 20, 20]) as u8,
        _ => rng.weighted(&[15, 10, 50, 10, 15]) as u8,
    };
    let chain_id = match (tx_type, rng.below(40)) {
        (0, 0..=5) => None,
        (_, 6) => Some(CHAIN_ID + 1),
        _ => Some(CHAIN_ID),
    };
    let (gas_price, priority_fee) = {
        let cap = match rng.below(30) {
            0 => base_fee.saturating_sub(1),
            1..=3 => base_fee,
            _ => base_fee.saturating_add(rng.range(0, 1000)),
        };
        let tip = match rng.below(20) {
            0..=2 => 0,
            3 | 4 => cap,
            5 => cap.saturating_add(1),
            _ => rng.range(0, cap.max(1)),
        };
        (u128::from(cap), u128::from(tip))
    };
    let value = match (target, rng.below(10)) {
        (Target::Calls, 0..=5) | (_, 0) => U256::from_u64(rng.range(1, 1_000_000)),
        (_, 1) if target != Target::Arithmetic => U256::from_u64(rng.next_u64() >> 4),
        _ => U256::ZERO,
    };
    let data = match rng.below(10) {
        0..=4 => Vec::new(),
        5..=7 => {
            let len = rng.range(1, 64) as usize;
            rng.bytes(len)
        }
        8 => vec![0; rng.range(100, 20_000) as usize],
        _ => {
            let len = rng.range(100, 8_000) as usize;
            let mut data = rng.bytes(len);
            for byte in data.iter_mut() {
                if rng.chance(30) {
                    *byte = 0;
                }
            }
            data
        }
    };

    let mut access_list = Vec::new();
    if tx_type != 0 && rng.chance(45) {
        for _ in 0..rng.range(1, 4) {
            let address = match rng.below(7) {
                0 => to,
                1 => sender,
                2 => env.coinbase,
                3 => any_precompile(rng),
                4 => code_holder,
                5 => crate::case::address_of(&KEYS[rng.index(KEYS.len())]),
                _ => Address::from_slice(&rng.bytes(20)).unwrap_or(contract(8)),
            };
            let keys = (0..rng.range(0, 4))
                .map(|_| {
                    if rng.chance(80) {
                        slot_key(rng.below(8))
                    } else {
                        B256(rng.word())
                    }
                })
                .collect();
            access_list.push((address, keys));
        }
    }

    let (max_fee_per_blob_gas, blob_hashes) = if tx_type == 3 {
        let count = match rng.below(40) {
            0 => 0,
            1 => 7,
            _ => rng.range(1, 6),
        };
        let hashes = (0..count)
            .map(|_| {
                let mut hash = rng.word();
                hash[0] = if rng.chance(98) {
                    0x01
                } else {
                    *rng.pick(&[0x00, 0x02, 0xff])
                };
                B256(hash)
            })
            .collect();
        let fee = match rng.below(20) {
            0 => 0,
            1 | 2 => 1,
            3..=6 => rng.range(1, 1000),
            7..=10 => rng.range(1, 1 << 40),
            _ => 1 << 40,
        };
        (u128::from(fee), hashes)
    } else {
        (0, Vec::new())
    };

    let sender_nonce = match rng.below(30) {
        0 => u64::MAX - 1,
        1 => u64::MAX - 2,
        2..=9 => rng.range(1, 1000),
        _ => 0,
    };
    let nonce = match rng.below(60) {
        0 => sender_nonce.saturating_add(1),
        1 if sender_nonce > 0 => sender_nonce - 1,
        2 => u64::MAX,
        _ => sender_nonce,
    };

    // Authorizations, with their authorities' accounts.
    let mut authorizations = Vec::new();
    if tx_type == 4 {
        let count = if rng.chance(5) { 0 } else { rng.range(1, 4) };
        for _ in 0..count {
            let authority_key = match rng.below(6) {
                0 => key,
                1 => KEYS[3],
                _ => KEYS[rng.range(3, 5) as usize],
            };
            let authority = crate::case::address_of(&authority_key);
            let address = match (target, rng.below(10)) {
                (Target::Precompiles, 0..=5) => any_precompile(rng),
                (_, 0..=4) => code_holder,
                (_, 5) => any_precompile(rng),
                (_, 6) => Address::ZERO,
                (_, 7) => crate::case::address_of(&KEYS[3]),
                _ => Address::from_slice(&rng.bytes(20)).unwrap_or(contract(7)),
            };
            if address == code_holder && !pre.contains_key(&code_holder) {
                pre.insert(
                    code_holder,
                    Account {
                        nonce: 1,
                        code: code.clone(),
                        ..Account::default()
                    },
                );
            }
            if authority != sender && !pre.contains_key(&authority) && rng.chance(60) {
                let code = match rng.below(6) {
                    0 => designator(&code_holder),
                    1 => designator(&any_precompile(rng)),
                    2 => vec![0x60, 0x00, 0x60, 0x00, 0x55],
                    _ => Vec::new(),
                };
                pre.insert(
                    authority,
                    Account {
                        nonce: rng.range(0, 3),
                        balance: balance(rng).wrapping_add(U256::ONE),
                        code,
                        storage: BTreeMap::new(),
                    },
                );
            }
            // The sender's nonce has gone up by the time its own authorization is checked.
            let expected = if authority == sender {
                sender_nonce.saturating_add(1)
            } else {
                pre.get(&authority).map_or(0, |account| account.nonce)
            };
            let nonce = match rng.below(8) {
                0 => expected.saturating_add(1),
                1 if expected > 0 => expected - 1,
                2 => u64::MAX,
                _ => expected,
            };
            let chain_id = match rng.below(10) {
                0..=3 => U256::ZERO,
                4 => U256::from_u64(CHAIN_ID + 1),
                5 => U256::from_be_bytes(&[0xff; 32]),
                _ => U256::from_u64(CHAIN_ID),
            };
            let signature = match rng.below(25) {
                0 => Signature::HighS,
                1 => Signature::ZeroR,
                2 => Signature::BadParity,
                3 => Signature::ROverflow,
                _ => Signature::Valid,
            };
            authorizations.push(Authorization {
                chain_id,
                address,
                nonce,
                key: authority_key,
                signature,
            });
        }
    }

    let data = match (&direct, init_code) {
        (_, Some(init_code)) => init_code,
        (Some((_, input)), None) => input.clone(),
        (None, None) if target == Target::Precompiles => program_data,
        (None, None) => data,
    };
    let to = match &direct {
        Some((chosen, _)) => precompile(chosen.address()),
        None => to,
    };
    let mut tx = Tx {
        tx_type,
        chain_id,
        nonce,
        gas_limit: 0,
        gas_price,
        priority_fee,
        to: (!creation).then_some(to),
        value,
        data,
        access_list,
        max_fee_per_blob_gas,
        blob_hashes,
        authorizations,
        key,
        signature: Signature::Valid,
    };
    if rng.chance(if target == Target::Evm { 6 } else { 1 }) {
        tx.signature = *rng.pick(&[
            Signature::HighS,
            Signature::ZeroR,
            Signature::ROverflow,
            Signature::BadParity,
        ]);
    }

    // The gas limit: around the intrinsic cost, the floor and the boundaries the code meets.
    let (execution_intrinsic, intrinsic) = {
        let raw = tx.encode();
        evm::transaction::decode_transaction(&raw)
            .map(|decoded| fork.intrinsic(&decoded, &sender))
            .unwrap_or((21_000, 21_000))
    };
    // A transaction straight to a precompile: often exactly at its charge, or one either side,
    // past the state gas a value sent to an account that is not alive costs.
    let direct_boundary = direct.as_ref().map(|(chosen, input)| {
        let alive = pre.get(&to).is_some_and(|account| !account.is_empty());
        let new_account = match fork {
            CaseFork::Amsterdam if !tx.value.is_zero() && !alive => {
                <Amsterdam as evm::fork::Fork>::STATE_GAS_NEW_ACCOUNT
            }
            _ => 0,
        };
        let delta = *rng.pick(&[-1i64, 0, 0, 1, 2, 100]);
        (execution_intrinsic + new_account + precompile_charge(*chosen, input))
            .saturating_add_signed(delta)
            .max(intrinsic)
    });
    // Windows around the charges a short program meets: nothing left, the SSTORE stipend
    // check, a cold slot write, a new slot's state gas spilling into execution gas.
    const TIGHT_WINDOWS: [(u64, u64); 7] = [
        (0, 40),
        (0, 40),
        (2_280, 2_320),
        (4_950, 5_150),
        (21_950, 22_250),
        (99_900, 100_300),
        (102_800, 103_300),
    ];
    let (low, high) = *rng.pick(&TIGHT_WINDOWS);
    tx.gas_limit = match rng.below(40) {
        // Enough for the setup and more than a turn of the coarse loop, sometimes with a
        // reservoir of state gas above the cap.
        _ if stipend && rng.chance(20) => (1 << 24) + rng.range(100_000, 400_000),
        _ if direct_boundary.is_some() && rng.chance(60) => direct_boundary.unwrap_or(intrinsic),
        _ if stipend => intrinsic + rng.range(400_000, 800_000),
        _ if tight && lone_cost.is_some() => intrinsic + lone_cost.unwrap_or(0) + rng.range(0, 12),
        _ if tight => intrinsic + rng.range(low, high),
        0 => intrinsic.saturating_sub(rng.range(0, 2)),
        1..=4 => intrinsic + rng.range(0, 30_000),
        5..=7 => intrinsic + rng.range(0, 3_000),
        8..=19 => intrinsic + rng.range(30_000, 1_000_000),
        20..=31 => intrinsic + rng.range(1_000_000, 6_000_000),
        32..=35 => rng.range(1 << 24, (1 << 24) + 400_000),
        36 => rng.range((1 << 24) + 1, 40_000_000),
        _ => intrinsic + rng.range(100_000, 300_000),
    };
    if rng.chance(3) {
        env.gas_limit = tx.gas_limit.saturating_sub(rng.range(0, 1));
    }

    // The balance around what the transaction may cost.
    let blob_gas = 131_072u128 * tx.blob_hashes.len() as u128;
    let cost = U256::from_u64(tx.gas_limit)
        .wrapping_mul(U256::from_be_bytes(&{
            let mut fee = [0u8; 32];
            fee[16..].copy_from_slice(&tx.gas_price.to_be_bytes());
            fee
        }))
        .wrapping_add(U256::from_be_bytes(&{
            let mut fee = [0u8; 32];
            fee[16..].copy_from_slice(&(blob_gas * tx.max_fee_per_blob_gas).to_be_bytes());
            fee
        }))
        .wrapping_add(tx.value);
    let sender_balance = match rng.below(30) {
        0 | 1 => cost,
        // A free transaction has no wei to be short of; wrapping would hand the sender 2^256 - 1,
        // which the first wei credited to it overflows.
        2 => cost.checked_sub(U256::ONE).unwrap_or(cost),
        3 => cost.wrapping_add(U256::from_u64(rng.range(1, 1000))),
        _ => cost.wrapping_add(U256::from_be_bytes(&{
            let mut extra = rng.word();
            extra[..8].fill(0);
            extra
        })),
    };
    let sender_code = match rng.below(40) {
        0 => designator(&code_holder),
        1 => designator(&any_precompile(rng)),
        2 => vec![0x00],
        _ => Vec::new(),
    };
    // The sender's account, last, so its nonce and balance fit the transaction.
    let sender_account = pre.entry(sender).or_default();
    sender_account.nonce = sender_nonce;
    sender_account.balance = sender_balance;
    sender_account.code = sender_code;

    // Accounts where the creation transaction and the code owner's next CREATEs land.
    if target == Target::Calls {
        let mut creators = vec![(sender, sender_nonce)];
        if let Some(owner) = pre.get(&to) {
            creators.extend((0..3).map(|ahead| (to, owner.nonce.saturating_add(ahead))));
        }
        for (creator, creator_nonce) in creators {
            if rng.chance(70) {
                continue;
            }
            let address = create_address(&creator, creator_nonce);
            if pre.contains_key(&address) {
                continue;
            }
            // An account with storage alone is left out: the spec deploys over it (no EIP-7610
            // storage check in `account_deployable`), the oracles refuse it, and the spec's own
            // witness builder cannot hold its cleared storage.
            let mut account = Account::default();
            match rng.below(3) {
                0 => account.code = vec![0x00],
                1 => account.nonce = 1,
                _ => account.balance = balance(rng).wrapping_add(U256::ONE),
            }
            pre.insert(address, account);
        }
    }

    // The coinbase: the default, or an account the transaction touches anyway.
    env.coinbase = match rng.below(12) {
        0 => sender,
        1 => to,
        2 => any_precompile(rng),
        3 => Address::ZERO,
        _ => COINBASE,
    };
    if rng.chance(15) && !pre.contains_key(&env.coinbase) {
        pre.insert(
            env.coinbase,
            Account {
                balance: balance(rng).wrapping_add(U256::ONE),
                ..Account::default()
            },
        );
    }

    // No account of the pre-state is empty: EIP-161 cleared those from mainnet.
    for account in pre.values_mut() {
        if account.is_empty() {
            account.balance = U256::ONE;
        }
    }
    Case { fork, env, pre, tx }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_case_is_a_function_of_its_seed_target_and_index() {
        for target in Target::ALL {
            assert_eq!(generate(target, 1, 7), generate(target, 1, 7));
            assert_ne!(generate(target, 1, 7), generate(target, 1, 8));
            assert_ne!(generate(target, 1, 7), generate(target, 2, 7));
        }
    }

    #[test]
    fn a_stipend_program_leaves_its_sstore_the_targeted_gas() {
        use crate::case::call_case;
        use crate::oracle::Oracle;
        use crate::oracle::ours::Ours;
        use crate::oracle::revm::Revm;
        // The final PUSH32, PUSH32, SSTORE, STOP become GAS and a return of the 32-byte gas
        // left: GAS starts with the `target` plus the two PUSH32s' 6, and charges its 2.
        let mut seen = [false; 4];
        for index in 0..64 {
            let mut rng = Rng::for_case(9, 0, index);
            let slots = vec![slot_key(0), slot_key(1)];
            let mut pre = World::new();
            let mut storage = BTreeMap::new();
            storage.insert(slot_key(1), U256::from_u64(7));
            pre.insert(
                Address([0xc0; 20]),
                Account {
                    storage,
                    ..Account::default()
                },
            );
            let mut generator = Gen {
                rng: &mut rng,
                target: Target::Storage,
                pre,
                code_owner: Address([0xc0; 20]),
                slots,
                lone_cost: None,
                stipend_target: None,
                accounts: vec![Address([0xc0; 20])],
                number: 1,
            };
            let mut code = generator.stipend_program();
            let target = generator.stipend_target.unwrap();
            code.truncate(code.len() - (33 + 33 + 2));
            code.extend([0x5a, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
            let case = call_case(&code, 300_000 + 1_000 * index);
            let ours = Ours.run(&case).unwrap();
            let expected = U256::from_u64(target + 4).to_be_bytes();
            assert_eq!(ours.output.as_deref(), Some(&expected[..]), "{index}");
            assert_eq!(Revm.run(&case).unwrap().output, ours.output);
            seen[STIPEND_TARGETS.iter().position(|t| *t == target).unwrap()] = true;
        }
        assert_eq!(seen, [true; 4]);
    }

    #[test]
    fn deep_self_calls_agree_with_the_oracles() {
        use crate::case::call_case;
        use crate::oracle::Oracle;
        use crate::oracle::levm::Levm;
        use crate::oracle::ours::Ours;
        use crate::oracle::revm::Revm;
        use crate::outcome::compare;
        // A self-call nests a few hundred frames deep under 2^24 of gas; the depth it reaches
        // and records is the 63/64 rule's and the stipend's, both oracles' too.
        for value in [false, true] {
            let mut case = call_case(&self_caller(value), 0);
            case.tx.gas_limit = 30_000_000;
            case.pre.get_mut(&case.tx.to.unwrap()).unwrap().balance = U256::ONE;
            let ours = Ours.run(&case).unwrap();
            let depth = ours.post[&case.tx.to.unwrap()].storage[&slot_key(0)]
                .to_u64()
                .unwrap();
            assert!(depth > if value { 150 } else { 300 }, "{depth}");
            for oracle in [&Levm as &dyn Oracle, &Revm] {
                let theirs = oracle.run(&case).unwrap();
                assert_eq!(compare(&ours, &theirs), Vec::new(), "{}", oracle.name());
            }
        }
    }

    #[test]
    fn precompile_cases_call_precompiles_on_both_sides_of_success() {
        use crate::oracle::Oracle;
        use crate::oracle::ours::Ours;
        let (mut direct, mut succeeded, mut failed) = (0, 0, 0);
        for index in 0..200 {
            let case = generate(Target::Precompiles, 4, index);
            let to = case.tx.to.unwrap();
            if <Amsterdam as evm::fork::Fork>::is_precompile(&to) {
                direct += 1;
                continue;
            }
            let outcome = Ours.run(&case).unwrap();
            let output = outcome.output.unwrap_or_default();
            if outcome.status != crate::outcome::Status::Success
                || output.is_empty()
                || !output.len().is_multiple_of(RESULTS_PER_CALL as usize)
            {
                continue;
            }
            for results in output.chunks(RESULTS_PER_CALL as usize) {
                match results[31] {
                    1 => succeeded += 1,
                    _ => failed += 1,
                }
            }
        }
        assert!((25..=80).contains(&direct), "{direct} direct");
        assert!(
            succeeded > 40 && failed > 20,
            "{succeeded} succeeded, {failed} failed"
        );
    }

    /// `balance` keeps every sum below 2^255, so no transfer, fee or refund can overflow an
    /// account, as on a real chain; the spec cannot run a case that does. Beside the first 3,000
    /// indices of every target, it checks two `calls` indices of seed 2 from further in the
    /// stream.
    #[test]
    fn the_balances_of_a_case_sum_below_2_255() {
        let known = [(Target::Calls, 39_012), (Target::Calls, 204_843)];
        let scanned = Target::ALL
            .into_iter()
            .flat_map(|target| (0..3_000).map(move |index| (target, index)));
        for (target, index) in known.into_iter().chain(scanned) {
            for fork in [CaseFork::Amsterdam, CaseFork::Bpo2] {
                let case = generate_for(target, fork, 2, index);
                let sum = case
                    .pre
                    .values()
                    .try_fold(U256::ZERO, |sum, account| sum.checked_add(account.balance));
                assert!(
                    sum.is_some_and(|sum| sum.to_be_bytes()[0] < 0x80),
                    "{} {index} {fork:?}",
                    target.name()
                );
            }
        }
    }

    #[test]
    fn labels_lay_out_as_jumpdests_and_push2() {
        let mut rng = Rng::for_case(0, 0, 0);
        let mut program = Program::default();
        let label = program.new_label();
        program.push_label(label, 0);
        program.op(0x56);
        program.op(0x00);
        program.place(label);
        program.push_u64(&mut rng, 0);
        assert_eq!(
            &program.assemble()[..6],
            &[0x61, 0x00, 0x05, 0x56, 0x00, 0x5b]
        );
    }

    #[test]
    fn programs_run_only_what_the_interpreter_runs() {
        // No generated case reaches what the guest's EVM does not run.
        use crate::oracle::Oracle;
        use crate::oracle::ours::Ours;
        let mut system = 0;
        for target in Target::ALL {
            for index in 0..300 {
                let case = generate(target, 3, index);
                let ours = Ours.run(&case);
                assert!(
                    !matches!(ours, Err(crate::oracle::Error::Blocked(_))),
                    "{} {index}: {ours:?}",
                    target.name()
                );
                system += usize::from(case.pre.values().any(|account| {
                    account
                        .code
                        .iter()
                        .any(|op| matches!(op, 0xf0 | 0xf1 | 0xf2 | 0xf4 | 0xf5 | 0xfa | 0xff))
                }));
            }
        }
        assert!(system > 300, "{system} cases with a system opcode");
    }
}
