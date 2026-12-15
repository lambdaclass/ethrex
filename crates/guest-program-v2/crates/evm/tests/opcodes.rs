//! Per-opcode vectors through the interpreter: every arithmetic, comparison and bitwise opcode
//! on the Python big-integer vectors of `primitives/tests/data/u256.json` (the opcodes as
//! `vm/instructions/{arithmetic,bitwise,comparison}.py` define them, zero divisors and
//! Knuth's add-back cases included), and the stack, memory and flow opcodes on cases whose
//! values and gas follow the spec functions named at each test.

use evm::code::Code;
use evm::fork::{Amsterdam, Bpo2, Fork, Osaka};
use evm::interpreter::{Exception, Frame, Halt, Pool, STACK_LIMIT, Word};
use primitives::{U256, hex};

const U256_VECTORS: &str = include_str!("../../primitives/tests/data/u256.json");

struct Run {
    halt: Halt,
    gas_used: u64,
    stack: Vec<Word>,
    memory: Vec<u8>,
    output: Vec<u8>,
}

fn run_with_gas(code: &[u8], gas: u64) -> Run {
    let code = Code::new(code);
    let mut pool = Pool::default();
    let mut frame = Frame::new(&code, gas, pool.take());
    let halt = frame.run::<Amsterdam>();
    Run {
        halt,
        gas_used: gas - frame.gas_left(),
        stack: frame.stack().to_vec(),
        memory: frame.memory().to_vec(),
        output: frame.output().to_vec(),
    }
}

fn run(code: &[u8]) -> Run {
    run_with_gas(code, 10_000_000)
}

fn halted(code: &[u8], gas: u64) -> Halt {
    run_with_gas(code, gas).halt
}

const STOP: Halt = Halt::Stop;
const OUT_OF_GAS: Halt = Halt::Exception(Exception::OutOfGas);
const UNDERFLOW: Halt = Halt::Exception(Exception::StackUnderflow);
const OVERFLOW: Halt = Halt::Exception(Exception::StackOverflow);
const BAD_JUMP: Halt = Halt::Exception(Exception::InvalidJumpDest);

fn word(value: u64) -> Word {
    [value, 0, 0, 0]
}

fn push32(code: &mut Vec<u8>, value: &Word) {
    code.push(0x7f);
    code.extend(U256(*value).to_be_bytes());
}

fn push1(value: u8) -> [u8; 2] {
    [0x60, value]
}

fn parse_value(text: &str) -> Word {
    let padded = format!("{text:0>64}");
    let bytes: [u8; 32] = hex::decode(&padded).unwrap().try_into().unwrap();
    U256::from_be_bytes(&bytes).0
}

/// Opcode and static gas of each operation in `u256.json`; EXP's gas depends on its exponent.
fn opcode(name: &str) -> (u8, u64) {
    match name {
        "add" => (0x01, 3),
        "mul" => (0x02, 5),
        "sub" => (0x03, 3),
        "div" => (0x04, 5),
        "sdiv" => (0x05, 5),
        "mod" => (0x06, 5),
        "smod" => (0x07, 5),
        "addmod" => (0x08, 8),
        "mulmod" => (0x09, 8),
        "exp" => (0x0a, 10),
        "signextend" => (0x0b, 5),
        "lt" => (0x10, 3),
        "gt" => (0x11, 3),
        "slt" => (0x12, 3),
        "sgt" => (0x13, 3),
        "eq" => (0x14, 3),
        "iszero" => (0x15, 3),
        "and" => (0x16, 3),
        "or" => (0x17, 3),
        "xor" => (0x18, 3),
        "not" => (0x19, 3),
        "byte" => (0x1a, 3),
        "shl" => (0x1b, 3),
        "shr" => (0x1c, 3),
        "sar" => (0x1d, 3),
        "clz" => (0x1e, 5),
        _ => panic!("no opcode for {name}"),
    }
}

#[test]
fn arithmetic_opcodes_match_the_python_vectors() {
    let count: usize = U256_VECTORS
        .lines()
        .find_map(|line| line.trim().strip_prefix("\"count\": "))
        .and_then(|count| count.trim_end_matches(',').parse().ok())
        .unwrap();
    let mut checked = 0;
    let mut zero_divisors = std::collections::BTreeMap::new();
    let mut failures = Vec::new();
    for line in U256_VECTORS
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("[\""))
    {
        let fields: Vec<&str> = line
            .trim_end_matches(',')
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(", ")
            .map(|field| field.trim_matches('"'))
            .collect();
        let (name, values) = fields.split_first().unwrap();
        let (expected, operands) = values.split_last().unwrap();
        let operands: Vec<Word> = operands.iter().map(|value| parse_value(value)).collect();
        let (op, mut gas) = opcode(name);
        if *name == "exp" {
            gas += 50 * u64::from(U256(operands[1]).bits().div_ceil(8));
        }
        if matches!(*name, "div" | "mod" | "sdiv" | "smod") && operands[1] == [0; 4] {
            *zero_divisors.entry(*name).or_insert(0) += 1;
        }
        // The first operand is popped first, so it is pushed last.
        let mut code = Vec::new();
        for operand in operands.iter().rev() {
            push32(&mut code, operand);
        }
        code.push(op);
        let result = run(&code);
        let want = (
            STOP,
            vec![parse_value(expected)],
            gas + 3 * operands.len() as u64,
        );
        let got = (result.halt, result.stack, result.gas_used);
        if got != want {
            failures.push(format!(
                "{name} {operands:x?}: got {got:x?}, want {want:x?}"
            ));
        }
        checked += 1;
    }
    assert_eq!(checked, count);
    assert!(
        failures.is_empty(),
        "{} of {checked} failed:\n{}",
        failures.len(),
        failures[..failures.len().min(10)].join("\n")
    );
    // Every division opcode met a zero divisor, which returns 0.
    for name in ["div", "mod", "sdiv", "smod"] {
        assert!(
            zero_divisors.get(name).copied().unwrap_or(0) >= 10,
            "{name}"
        );
    }
}

#[test]
fn zero_divisors_return_zero() {
    for op in [0x04, 0x05, 0x06, 0x07] {
        // x / 0 with x = 7.
        let result = run(&[0x60, 0x00, 0x60, 0x07, op]);
        assert_eq!(
            (result.halt, result.stack),
            (STOP, vec![word(0)]),
            "{op:#x}"
        );
    }
    for op in [0x08, 0x09] {
        let result = run(&[0x60, 0x00, 0x60, 0x05, 0x60, 0x07, op]);
        assert_eq!(
            (result.halt, result.stack),
            (STOP, vec![word(0)]),
            "{op:#x}"
        );
    }
}

#[test]
fn pushes_read_big_endian_immediates() {
    // `push_n`: PUSH0 costs 2, the others 3.
    let push0 = run(&[0x5f]);
    assert_eq!((push0.stack, push0.gas_used), (vec![word(0)], 2));
    for n in 1..=32u8 {
        let mut code = vec![0x5f + n];
        code.extend(1..=n);
        let mut bytes = [0u8; 32];
        bytes[32 - usize::from(n)..].copy_from_slice(&code[1..]);
        let result = run(&code);
        assert_eq!(
            (result.halt, result.stack, result.gas_used),
            (STOP, vec![U256::from_be_bytes(&bytes).0], 3),
            "PUSH{n}"
        );
    }
    // Immediates past the end of the code read zeros.
    let short = run(&[0x63, 0xab]);
    assert_eq!(short.stack, vec![word(0xab00_0000)]);
}

#[test]
fn dup_and_swap_reach_sixteen_items() {
    let mut prefix = Vec::new();
    for value in 1..=17u8 {
        prefix.extend(push1(value));
    }
    for n in 1..=16u8 {
        let mut code = prefix.clone();
        code.push(0x7f + n);
        let result = run(&code);
        assert_eq!(
            result.stack.last(),
            Some(&word(u64::from(18 - n))),
            "DUP{n}"
        );
        assert_eq!(result.gas_used, 17 * 3 + 3);

        let mut code = prefix.clone();
        code.push(0x8f + n);
        let result = run(&code);
        let stack = &result.stack;
        assert_eq!(stack[16], word(u64::from(17 - n)), "SWAP{n} top");
        assert_eq!(stack[16 - usize::from(n)], word(17), "SWAP{n} deep");
        assert_eq!(result.gas_used, 17 * 3 + 3);
    }
    // One item short.
    assert_eq!(halted(&[0x60, 0x01, 0x81], 100), UNDERFLOW);
    assert_eq!(halted(&[0x60, 0x01, 0x90], 100), UNDERFLOW);
    assert_eq!(halted(&[0x50], 100), UNDERFLOW);
    assert_eq!(halted(&[0x01], 100), UNDERFLOW);
}

#[test]
fn dup_and_swap_charge_before_they_check_the_stack() {
    // `vm/instructions/stack.py` `dup_n` and `swap_n` charge their 3 before `ensure` checks the
    // stack, so with too few items and less than 3 gas the halt is out of gas; with the 3 paid
    // it is the underflow. DUP onto a full stack likewise overflows only once its gas is paid.
    for op in [0x80, 0x8f, 0x90, 0x9f] {
        assert_eq!(halted(&[op], 2), OUT_OF_GAS, "{op:#04x} with 2");
        assert_eq!(halted(&[op], 3), UNDERFLOW, "{op:#04x} with 3");
    }
    assert_eq!(halted(&[0x60, 0x01, 0x81], 3 + 2), OUT_OF_GAS);
    assert_eq!(halted(&[0x60, 0x01, 0x91], 3 + 2), OUT_OF_GAS);
    let mut full = vec![0x5f; STACK_LIMIT];
    full.push(0x80);
    let pushes = 2 * STACK_LIMIT as u64;
    assert_eq!(halted(&full, pushes + 2), OUT_OF_GAS);
    assert_eq!(halted(&full, pushes + 3), OVERFLOW);
}

#[test]
fn shifts_and_byte_check_the_stack_before_they_charge() {
    // `bitwise.py` `get_byte`, `bitwise_shl`, `bitwise_shr` and `bitwise_sar` pop both
    // operands, then charge: one item short is the underflow even with no gas left, and two
    // items one gas short is out of gas.
    for (op, cost) in [(0x1a, 3), (0x1b, 3), (0x1c, 3), (0x1d, 3)] {
        assert_eq!(halted(&[0x5f, op], 2), UNDERFLOW, "{op:#04x}");
        let code = [0x60, 0x80, 0x60, 0x01, op];
        assert_eq!(halted(&code, 6 + cost - 1), OUT_OF_GAS, "{op:#04x}");
        let result = run_with_gas(&code, 6 + cost);
        assert_eq!(
            (result.halt, result.gas_used),
            (STOP, 6 + cost),
            "{op:#04x}"
        );
        // 0x80 read at byte 1, or shifted by 1.
        let want = match op {
            0x1a => word(0),
            0x1b => word(0x100),
            _ => word(0x40),
        };
        assert_eq!(result.stack, vec![want], "{op:#04x}");
    }
}

#[test]
fn the_stack_holds_1024_items() {
    let mut code = vec![0x5f; STACK_LIMIT];
    let full = run(&code);
    assert_eq!((full.halt, full.stack.len()), (STOP, STACK_LIMIT));
    for extra in [0x5f, 0x80, 0x58, 0x5a, 0x59, 0x60] {
        code.push(extra);
        assert_eq!(halted(&code, 1_000_000), OVERFLOW, "{extra:#x}");
        code.pop();
    }
    // A full stack still swaps and pops.
    code.extend([0x9f, 0x50]);
    assert_eq!(run(&code).stack.len(), STACK_LIMIT - 1);
}

#[test]
fn dupn_swapn_and_exchange_decode_their_immediates() {
    // `vm/instructions/stack.py:dupn`, `swapn`, `exchange` with `decode_single` and
    // `decode_pair`: immediate 0x80 decodes to n = 17 and to the pair (1, 16).
    let mut prefix = Vec::new();
    for value in 1..=18u8 {
        prefix.extend(push1(value));
    }
    let mut code = prefix.clone();
    code.extend([0xe6, 0x80]);
    let dupn = run(&code);
    assert_eq!(dupn.stack.last(), Some(&word(2)));
    assert_eq!((dupn.stack.len(), dupn.gas_used), (19, 18 * 3 + 3));

    let mut code = prefix.clone();
    code.extend([0xe7, 0x80]);
    let swapn = run(&code);
    assert_eq!((swapn.stack[17], swapn.stack[0]), (word(1), word(18)));

    let mut code = prefix.clone();
    code.extend([0xe8, 0x80]);
    let exchange = run(&code);
    // Positions 2 and 17 from the top: values 17 and 2.
    assert_eq!((exchange.stack[16], exchange.stack[1]), (word(2), word(17)));
    assert_eq!(exchange.stack[17], word(18));

    // Immediates 91..=127 (DUPN, SWAPN) and 82..=127 (EXCHANGE) are invalid parameters.
    let invalid = Halt::Exception(Exception::InvalidParameter);
    for (op, immediate) in [(0xe6, 91), (0xe7, 127), (0xe8, 82), (0xe8, 127)] {
        let mut code = prefix.clone();
        code.extend([op, immediate]);
        assert_eq!(halted(&code, 1_000), invalid, "{op:#x} {immediate}");
    }
    // Too few items: n = 17 needs 17 (DUPN), 18 (SWAPN); (1, 16) needs 17.
    for (op, items) in [(0xe6, 16), (0xe7, 17), (0xe8, 16)] {
        let mut code = prefix[..2 * items].to_vec();
        code.extend([op, 0x80]);
        assert_eq!(halted(&code, 1_000), UNDERFLOW, "{op:#x}");
    }
    // An immediate past the end of the code reads 0: n = 145.
    let mut code = prefix.clone();
    code.push(0xe6);
    assert_eq!(halted(&code, 1_000), UNDERFLOW);
    // The PC moves past the immediate.
    let mut code = prefix;
    code.extend([0xe6, 0x80, 0x58]);
    assert_eq!(run(&code).stack.last(), Some(&word(38)));
}

/// `vm/stack.py:decode_single` as the spec writes it; `None` where it raises.
fn spec_decode_single(x: u8) -> Option<usize> {
    (x <= 90 || x >= 128).then(|| (usize::from(x) + 145) % 256)
}

/// `vm/stack.py:decode_pair` as the spec writes it; `None` where it raises.
fn spec_decode_pair(x: u8) -> Option<(usize, usize)> {
    if !(x <= 81 || x >= 128) {
        return None;
    }
    let k = usize::from(x ^ 143);
    let (q, r) = (k / 16, k % 16);
    Some(if q < r {
        (q + 1, r + 1)
    } else {
        (r + 1, 29 - q)
    })
}

/// `vm/instructions/stack.py:dupn`, `swapn` and `exchange` after their `charge_gas`, on a list
/// bottom first, with the spec's indexing: the exception, in the spec's order, or the stack
/// they leave.
fn spec_eip8024(op: u8, immediate: u8, stack: &mut Vec<Word>) -> Result<(), Exception> {
    let len = stack.len();
    match op {
        0xe6 => {
            let n = spec_decode_single(immediate).ok_or(Exception::InvalidParameter)?;
            if n > len {
                return Err(Exception::StackUnderflow);
            }
            if len == STACK_LIMIT {
                return Err(Exception::StackOverflow);
            }
            stack.push(stack[len - n]);
        }
        0xe7 => {
            let n = spec_decode_single(immediate).ok_or(Exception::InvalidParameter)?;
            if n + 1 > len {
                return Err(Exception::StackUnderflow);
            }
            stack.swap(len - 1, len - 1 - n);
        }
        _ => {
            let (n, m) = spec_decode_pair(immediate).ok_or(Exception::InvalidParameter)?;
            if n.max(m) + 1 > len {
                return Err(Exception::StackUnderflow);
            }
            stack.swap(len - 1 - n, len - 1 - m);
        }
    }
    Ok(())
}

/// The item pushed `index`-th, its four limbs all different, so a limb out of place shows.
fn item(index: usize) -> Word {
    let i = index as u64 + 1;
    [i, (i << 16) | 0xa, (i << 32) | 0xb, (i << 48) | 0xc]
}

/// The deepest item the spec reads for `immediate`, from the top; 0 when it rejects the
/// immediate.
fn deepest_item(op: u8, immediate: u8) -> usize {
    match op {
        0xe6 => spec_decode_single(immediate).unwrap_or(0),
        0xe7 => spec_decode_single(immediate).map_or(0, |n| n + 1),
        _ => spec_decode_pair(immediate).map_or(0, |(n, m)| n.max(m) + 1),
    }
}

/// `items` pushes, then `op` with `immediate` (none when `None`), then PC unless the stack is
/// full or the code ends at `op`: the code, the gas it takes to its end, and what the spec
/// makes of it.
fn eip8024_case(
    op: u8,
    immediate: Option<u8>,
    items: usize,
) -> (Vec<u8>, u64, Result<Vec<Word>, Exception>) {
    let mut code = Vec::new();
    for index in 0..items {
        push32(&mut code, &item(index));
    }
    code.push(op);
    code.extend(immediate);
    let trailer = items < STACK_LIMIT && immediate.is_some();
    let pc = code.len() as u64;
    if trailer {
        code.push(0x58);
    }
    let mut stack: Vec<Word> = (0..items).map(item).collect();
    // A missing immediate reads as zero (`buffer_read`).
    let outcome = spec_eip8024(op, immediate.unwrap_or(0), &mut stack).and_then(|()| {
        if trailer {
            if stack.len() == STACK_LIMIT {
                return Err(Exception::StackOverflow);
            }
            stack.push(word(pc));
        }
        Ok(())
    });
    let gas = 3 * items as u64 + 3 + if trailer { 2 } else { 0 };
    (code, gas, outcome.map(|()| stack))
}

#[test]
fn dupn_swapn_and_exchange_follow_the_spec_on_every_immediate() {
    for op in [0xe6, 0xe7, 0xe8] {
        let mut immediates: Vec<Option<u8>> = (0..=255).map(Some).collect();
        immediates.push(None);
        for immediate in immediates {
            let deepest = deepest_item(op, immediate.unwrap_or(0));
            let mut depths = vec![0, 1, STACK_LIMIT - 1, STACK_LIMIT];
            depths.extend([deepest.saturating_sub(1), deepest, deepest + 1]);
            depths.sort_unstable();
            depths.dedup();
            for items in depths {
                let case = format!("{op:#04x} {immediate:?} on {items} items");
                let (code, gas, outcome) = eip8024_case(op, immediate, items);
                let result = run_with_gas(&code, gas);
                match outcome {
                    Ok(stack) => {
                        assert_eq!(result.halt, STOP, "{case}");
                        assert_eq!(result.stack, stack, "{case}");
                        assert_eq!(result.gas_used, gas, "{case}");
                    }
                    Err(exception) => {
                        assert_eq!(result.halt, Halt::Exception(exception), "{case}");
                    }
                }
                // Charged before the immediate or the stack is looked at.
                assert_eq!(halted(&code, 3 * items as u64 + 2), OUT_OF_GAS, "{case}");
            }
        }
    }
    // The boundaries themselves: the shallowest and deepest reads of each decoder, and the
    // edges of the rejected ranges.
    let boundaries = [
        (0xe6, 128, 17),
        (0xe6, 90, 235),
        (0xe7, 128, 18),
        (0xe7, 90, 236),
        (0xe8, 128, 17),
        (0xe8, 0x8e, 3),
        (0xe8, 81, 16),
        (0xe8, 0x8f, 30),
    ];
    for (op, immediate, items) in boundaries {
        assert_eq!(deepest_item(op, immediate), items, "{op:#04x} {immediate}");
    }
    for (op, rejected) in [(0xe6, 91..=127), (0xe7, 91..=127), (0xe8, 82..=127)] {
        for immediate in [rejected.start() - 1, *rejected.start(), *rejected.end()] {
            let valid = immediate < *rejected.start();
            assert_eq!(
                deepest_item(op, immediate) > 0,
                valid,
                "{op:#04x} {immediate}"
            );
        }
        assert!(deepest_item(op, 128) > 0, "{op:#04x} 128");
    }
}

fn run_on<F: Fork>(code: &[u8], gas: u64) -> Halt {
    let code = Code::new(code);
    let mut pool = Pool::default();
    let mut frame = Frame::new(&code, gas, pool.take());
    frame.run::<F>()
}

/// Before Amsterdam (BPO2, and Osaka as its oracle) the three bytes are no opcodes: the
/// interpreter raises `InvalidOpcode` before any charge, so even with no gas left.
#[test]
fn dupn_swapn_and_exchange_are_invalid_before_amsterdam() {
    for op in [0xe6, 0xe7, 0xe8] {
        let (code, gas, _) = eip8024_case(op, Some(0x80), 18);
        let pushes = 3 * 18;
        for gas in [pushes, gas] {
            let invalid = Halt::Exception(Exception::InvalidOpcode);
            assert_eq!(run_on::<Bpo2>(&code, gas), invalid, "{op:#04x} {gas}");
            assert_eq!(run_on::<Osaka>(&code, gas), invalid, "{op:#04x} {gas}");
        }
        assert_eq!(run_on::<Amsterdam>(&code, pushes), OUT_OF_GAS, "{op:#04x}");
        assert_eq!(run_on::<Amsterdam>(&code, gas), STOP, "{op:#04x}");
    }
}

#[test]
fn memory_expands_in_words_and_charges_the_quadratic_cost() {
    // `vm/instructions/memory.py`: MSTORE 3 + expansion, MLOAD 3 + expansion.
    let mut code = Vec::new();
    push32(&mut code, &[1, 2, 3, 0x0405_0607_0809_0a0b]);
    code.extend([0x60, 0x00, 0x52, 0x60, 0x00, 0x51]);
    let stored = run(&code);
    assert_eq!(stored.stack, vec![[1, 2, 3, 0x0405_0607_0809_0a0b]]);
    assert_eq!(stored.gas_used, 3 + 3 + 3 + 3 + 3 + 3);
    assert_eq!(stored.memory.len(), 32);
    assert_eq!(stored.memory[..8], [4, 5, 6, 7, 8, 9, 10, 11]);

    // An unaligned word spans two memory words.
    let mut code = Vec::new();
    push32(&mut code, &[0x1122, 0, 0, 0]);
    code.extend([0x60, 0x05, 0x52, 0x60, 0x05, 0x51, 0x60, 0x00, 0x51]);
    let unaligned = run(&code);
    assert_eq!(unaligned.stack, vec![[0x1122, 0, 0, 0], [0, 0, 0, 0]]);
    assert_eq!(unaligned.memory.len(), 64);
    assert_eq!(unaligned.gas_used, 3 + 3 + 3 + 6 + 3 + 3 + 3 + 3);
    assert_eq!(unaligned.memory[35..37], [0x11, 0x22]);

    // 1,024 words: 3 * 1024 + 1024^2 / 512.
    let big = run(&[0x5f, 0x61, 0x7f, 0xe0, 0x52]);
    assert_eq!(big.gas_used, 2 + 3 + 3 + 3 * 1024 + 2048);
    assert_eq!(big.memory.len(), 32 * 1024);

    // MSTORE8 writes the low byte; MSIZE counts whole words.
    let byte = run(&[0x61, 0x12, 0x34, 0x60, 0x21, 0x53, 0x59]);
    assert_eq!(byte.stack, vec![word(64)]);
    assert_eq!(byte.memory[33], 0x34);
    assert_eq!(byte.gas_used, 3 + 3 + 3 + 6 + 2);
}

#[test]
fn mcopy_charges_both_ranges_and_copies_overlaps() {
    // `vm/instructions/memory.py:mcopy`: 3 + 3 per word + expansion over both ranges.
    let mut code = Vec::new();
    push32(
        &mut code,
        &[0x0101_0101_0101_0101, 0, 0, 0x0203_0405_0607_0809],
    );
    // MSTORE at 0, then MCOPY 32 bytes from 0 to 8 (overlapping), then MSIZE.
    code.extend([0x5f, 0x52, 0x60, 0x20, 0x5f, 0x60, 0x08, 0x5e, 0x59]);
    let copied = run(&code);
    assert_eq!(copied.stack, vec![word(64)]);
    let mut expected = vec![0u8; 64];
    let source = U256([0x0101_0101_0101_0101, 0, 0, 0x0203_0405_0607_0809]).to_be_bytes();
    expected[..32].copy_from_slice(&source);
    expected[8..40].copy_from_slice(&source);
    assert_eq!(copied.memory, expected);
    // PUSH32, PUSH0, MSTORE (+3), PUSH1, PUSH0, PUSH1, MCOPY (3 + 3 + 3 for the second word),
    // MSIZE.
    assert_eq!(copied.gas_used, 3 + 2 + 3 + 3 + 3 + 2 + 3 + 9 + 2);
    // A zero length copies nothing and expands nothing, whatever the offsets.
    let mut code = vec![0x5f];
    push32(&mut code, &[0, 0, 0, 1 << 63]);
    code.extend([0x80, 0x5e, 0x59]);
    let empty = run(&code);
    assert_eq!(
        (empty.halt, empty.stack, empty.gas_used),
        (STOP, vec![word(0)], 2 + 3 + 3 + 3 + 2)
    );
}

#[test]
fn memory_offsets_saturate_into_out_of_gas() {
    // An offset of 2^64 and an offset just under 2^64 whose end wraps: out of gas, no panic.
    let wide = [0x68, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut mload = wide.to_vec();
    mload.push(0x51);
    assert_eq!(halted(&mload, 1_000_000), OUT_OF_GAS);
    let mut near_end = vec![0x67];
    near_end.extend([0xff; 8]);
    near_end.push(0x51);
    assert_eq!(halted(&near_end, u64::MAX), OUT_OF_GAS);
    for op in [0x52, 0x53] {
        let mut code = vec![0x5f];
        code.extend(wide);
        code.push(op);
        assert_eq!(halted(&code, 1_000_000), OUT_OF_GAS, "{op:#x}");
    }
    // An expansion the gas cannot pay for.
    assert_eq!(
        halted(&[0x5f, 0x63, 0x01, 0, 0, 0, 0x52], 1_000_000),
        OUT_OF_GAS
    );
    // RETURN and MCOPY with a huge size.
    let mut code = Vec::new();
    push32(&mut code, &[0, 0, 0, 1]);
    code.extend([0x5f, 0xf3]);
    assert_eq!(halted(&code, 1_000_000), OUT_OF_GAS);
    let mut code = Vec::new();
    push32(&mut code, &[0, 0, 1, 0]);
    code.extend([0x5f, 0x5f, 0x5e]);
    assert_eq!(halted(&code, 1_000_000), OUT_OF_GAS);
}

#[test]
fn return_and_revert_hand_back_memory() {
    // `vm/instructions/system.py:return_`, `revert`: offset on top, then size.
    let code = [0x60, 0xab, 0x5f, 0x53, 0x60, 0x02, 0x5f, 0xf3];
    let returned = run(&code);
    assert_eq!(
        (returned.halt, returned.output),
        (Halt::Return, vec![0xab, 0])
    );
    assert_eq!(returned.gas_used, 3 + 2 + 3 + 3 + 3 + 2);
    let mut reverting = code;
    reverting[7] = 0xfd;
    let reverted = run(&reverting);
    assert_eq!(
        (reverted.halt, reverted.output),
        (Halt::Revert, vec![0xab, 0])
    );
    // A zero size returns nothing and expands nothing, whatever the offset.
    let mut code = vec![0x5f];
    push32(&mut code, &[9, 9, 9, 9]);
    code.push(0xf3);
    let empty = run(&code);
    assert_eq!(
        (empty.halt, empty.output, empty.gas_used),
        (Halt::Return, vec![], 5)
    );
    // RETURN expands memory past its end.
    let past = run(&[0x60, 0x40, 0x60, 0x10, 0xf3]);
    assert_eq!(
        (past.output.len(), past.memory.len(), past.gas_used),
        (64, 96, 3 + 3 + 9)
    );
}

#[test]
fn jumps_land_on_jumpdests_only() {
    // `vm/instructions/control_flow.py:jump`: 8, plus the JUMPDEST's 1 where it lands.
    let jump = run(&[0x60, 0x04, 0x56, 0xfe, 0x5b, 0x58]);
    assert_eq!(
        (jump.halt, jump.stack, jump.gas_used),
        (STOP, vec![word(5)], 3 + 8 + 1 + 2)
    );
    // Into PUSH data, onto a non-JUMPDEST, past the end, and beyond 64 bits.
    assert_eq!(halted(&[0x60, 0x04, 0x56, 0x60, 0x5b], 100), BAD_JUMP);
    assert_eq!(halted(&[0x60, 0x03, 0x56, 0x00], 100), BAD_JUMP);
    assert_eq!(halted(&[0x60, 0x05, 0x56, 0x5b, 0x5b], 100), BAD_JUMP);
    let mut far = Vec::new();
    push32(&mut far, &[4, 1, 0, 0]);
    far.extend([0x56, 0x5b]);
    assert_eq!(halted(&far, 100), BAD_JUMP);
    // A DUPN immediate of 0x5B is a JUMPDEST: `get_valid_jump_destinations` skips only PUSH
    // immediates.
    let into_immediate = run(&[0x60, 0x04, 0x56, 0xe6, 0x5b, 0x00]);
    assert_eq!(
        (into_immediate.halt, into_immediate.gas_used),
        (STOP, 3 + 8 + 1)
    );
    // Out of gas at the landing JUMPDEST.
    assert_eq!(halted(&[0x60, 0x04, 0x56, 0xfe, 0x5b], 11), OUT_OF_GAS);
    assert_eq!(halted(&[0x60, 0x04, 0x56, 0xfe, 0x5b], 12), STOP);
}

#[test]
fn a_jump_short_of_its_jumpdest_gas_reports_the_bad_destination() {
    // `control_flow.py` `jump` charges 8 and `jumpi` 10, then check the destination; the
    // JUMPDEST's 1 is charged where the jump lands. With the jump's own gas and no more, an
    // invalid destination is the halt, and a valid one runs out of gas on its JUMPDEST.
    assert_eq!(halted(&[0x60, 0x03, 0x56, 0x00], 3 + 8), BAD_JUMP);
    assert_eq!(halted(&[0x60, 0x03, 0x56, 0x00], 3 + 7), OUT_OF_GAS);
    assert_eq!(halted(&[0x60, 0x03, 0x56, 0x5b], 3 + 8), OUT_OF_GAS);
    let mut far = Vec::new();
    push32(&mut far, &[3, 0, 0, 1]);
    far.push(0x56);
    assert_eq!(halted(&far, 3 + 8), BAD_JUMP);
    assert_eq!(
        halted(&[0x60, 0x01, 0x60, 0x05, 0x57, 0x00], 3 + 3 + 10),
        BAD_JUMP
    );
    assert_eq!(
        halted(&[0x60, 0x01, 0x60, 0x05, 0x57, 0x00], 3 + 3 + 9),
        OUT_OF_GAS
    );
    assert_eq!(
        halted(&[0x60, 0x01, 0x60, 0x05, 0x57, 0x5b], 3 + 3 + 10),
        OUT_OF_GAS
    );
}

#[test]
fn jumpi_checks_its_destination_only_when_taken() {
    // `jumpi`: 10, the destination is checked only for a nonzero condition.
    let skipped = run(&[0x5f, 0x60, 0xff, 0x57, 0x58]);
    assert_eq!(
        (skipped.halt, skipped.stack, skipped.gas_used),
        (STOP, vec![word(4)], 2 + 3 + 10 + 2)
    );
    let taken = run(&[0x60, 0x01, 0x60, 0x06, 0x57, 0xfe, 0x5b]);
    assert_eq!((taken.halt, taken.gas_used), (STOP, 3 + 3 + 10 + 1));
    assert_eq!(halted(&[0x60, 0x01, 0x60, 0x04, 0x57, 0x5b], 100), BAD_JUMP);
    // A loop: count 3 down to 0.
    // 0 PUSH1 3; 2 JUMPDEST; 3 PUSH1 1; 5 SWAP1; 6 SUB; 7 DUP1; 8 PUSH1 2; 10 JUMPI
    let looped = run(&[
        0x60, 0x03, 0x5b, 0x60, 0x01, 0x90, 0x03, 0x80, 0x60, 0x02, 0x57,
    ]);
    assert_eq!(looped.stack, vec![word(0)]);
    // PUSH1 and the first JUMPDEST, three passes of the body, and two landings.
    assert_eq!(looped.gas_used, 3 + 1 + 3 * (3 + 3 + 3 + 3 + 3 + 10) + 2);
}

#[test]
fn pc_and_gas_report_the_frame() {
    // GAS pushes what is left after its own 2.
    let gas = run_with_gas(&[0x5b, 0x5a], 100);
    assert_eq!(gas.stack, vec![word(97)]);
    let pc = run(&[0x60, 0x00, 0x58, 0x58]);
    assert_eq!(pc.stack, vec![word(0), word(2), word(3)]);
}

#[test]
fn every_opcode_runs_out_of_gas_one_short() {
    // Each case's gas exactly, then one less.
    let cases: [(&[u8], u64); 12] = [
        (&[0x60, 0x01], 3),
        (&[0x5f], 2),
        (&[0x5f, 0x50], 4),
        (&[0x5f, 0x5f, 0x01], 7),
        (&[0x5f, 0x5f, 0x02], 9),
        (&[0x5f, 0x5f, 0x5f, 0x09], 14),
        (&[0x5f, 0x5f, 0x52], 10),
        (&[0x60, 0x03, 0x56, 0x5b], 12),
        (&[0x60, 0x01, 0x5f, 0x0a], 3 + 2 + 10 + 50),
        (&[0x5f, 0x5f, 0x5f, 0x5e], 9),
        (&[0x5f, 0x5f, 0xe6, 0x80], 7),
        (&[0x60, 0x20, 0x5f, 0xf3], 5 + 3),
    ];
    for (code, gas) in cases {
        let result = run_with_gas(code, gas);
        assert_ne!(result.halt, OUT_OF_GAS, "{code:02x?} with {gas}");
        assert_eq!(result.gas_used, gas, "{code:02x?}");
        assert_eq!(
            halted(code, gas - 1),
            OUT_OF_GAS,
            "{code:02x?} with {}",
            gas - 1
        );
    }
}

#[test]
fn invalid_and_unsupported_opcodes() {
    for op in [0x0c, 0x1f, 0x21, 0x4c, 0xa5, 0xe9, 0xf6, 0xfb, 0xfe] {
        assert_eq!(
            halted(&[op], 100),
            Halt::Exception(Exception::InvalidOpcode),
            "{op:#x}"
        );
    }
    // Defined by Amsterdam, but they need a host: a bare frame reports them unsupported.
    for op in [0x20, 0x30, 0x35, 0x4b, 0x54, 0x5c, 0xa0, 0xf0, 0xf1, 0xff] {
        assert_eq!(halted(&[0x5f, op], 100), Halt::Unsupported(op), "{op:#x}");
    }
}

/// splitmix64, so the random programs are the same on every run.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[test]
fn random_programs_halt_without_panicking() {
    let mut state = 0xfeed_u64;
    let mut halts = std::collections::BTreeMap::new();
    for _ in 0..20_000 {
        let length = (next(&mut state) % 64) as usize;
        let code: Vec<u8> = (0..length)
            .map(|_| match next(&mut state) % 8 {
                // Small pushes keep jumps and memory offsets in range now and then.
                0 => 0x60,
                1 => 0x5b,
                2 => [0x56, 0x57, 0x51, 0x52, 0x53, 0x5e, 0xf3, 0xfd]
                    [(next(&mut state) % 8) as usize],
                3 => (next(&mut state) % 16) as u8,
                _ => next(&mut state) as u8,
            })
            .collect();
        let gas = next(&mut state) % 100_000;
        let result = run_with_gas(&code, gas);
        assert!(result.gas_used <= gas);
        *halts.entry(format!("{:?}", result.halt)).or_insert(0) += 1;
    }
    // The programs reach every kind of ending.
    for kind in [
        "Stop",
        "Return",
        "Revert",
        "OutOfGas",
        "StackUnderflow",
        "InvalidJumpDest",
        "InvalidOpcode",
        "Unsupported",
    ] {
        assert!(
            halts.keys().any(|halt| halt.contains(kind)),
            "{kind}: {halts:?}"
        );
    }
}
