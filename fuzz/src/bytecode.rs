//! The `bytecode` target: LEVM trusts [`Code`]'s jump-destination bitmap and its padding
//! alone, so both must match the bytes however the value was built, shared or recycled.

use bytes::Bytes;
use ethrex_common::types::{Code, InitcodeBuffer};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};

/// The zero bytes LEVM needs after the code: a `PUSH32` as its last byte reads 32 of them, and
/// the next instruction is the one after. Not the constant `Code` is built with, which could be
/// wrong.
const MIN_PADDING: usize = 33;

/// What an input exercised, for the coverage test.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BytecodeOutcome {
    /// Either code has a jump destination.
    pub jumpdest: bool,
    /// Either code has a `JUMPDEST` byte inside a `PUSH` immediate.
    pub hidden_jumpdest: bool,
    /// The second code, built in the buffer of the first, has no jump destination where the
    /// first had one: a bit left behind would make a jump there valid.
    pub stale_bit: bool,
}

/// The jump destinations of `code` by the definition: every `JUMPDEST` that is not part of a
/// `PUSH` immediate, found one instruction at a time.
fn jumpdests(code: &[u8]) -> Vec<bool> {
    let mut valid = vec![false; code.len()];
    let mut pc = 0;
    while let Some(&opcode) = code.get(pc) {
        if opcode == 0x5b {
            valid[pc] = true;
        }
        pc += 1;
        if (0x60..=0x7f).contains(&opcode) {
            pc += usize::from(opcode - 0x5f);
        }
    }
    valid
}

fn check(what: &str, code: &Code, bytes: &[u8]) {
    assert_eq!(code.code(), bytes, "Bytecode check failed: {what}: bytes");
    assert_eq!(
        code.code_bytes(),
        bytes,
        "Bytecode check failed: {what}: bytes"
    );
    let (real, padding) = code.dispatch_buf().split_at(bytes.len());
    assert!(
        real == bytes && padding.len() >= MIN_PADDING && padding.iter().all(|&b| b == 0),
        "Bytecode check failed: {what}: padding"
    );
    let expected = jumpdests(bytes);
    // Past the end too, where nothing is a jump destination: a recycled bitmap keeps its length,
    // so all of it is checked.
    let end = bytes.len().max(code.jumpdests().len() * 8) + 2 * 256;
    for offset in 0..end {
        assert_eq!(
            code.is_valid_jumpdest(offset),
            expected.get(offset).copied().unwrap_or(false),
            "Bytecode check failed: {what}: jump destination {offset}"
        );
    }
}

/// `split || bytes`: `split` cuts `bytes` in two codes. Each is built as a deployed code and
/// as a call target, before and after its scan. Then the second is built in the recycled
/// buffer of the first, while the first is still in use and again when it is not.
pub fn bytecode(data: &[u8]) -> Option<BytecodeOutcome> {
    let (&split, bytes) = data.split_first()?;
    let (first, second) = bytes.split_at(bytes.len() * usize::from(split) / 256);

    for bytes in [first, second] {
        let code = Code::from_bytecode(Bytes::copy_from_slice(bytes), &NativeCrypto);
        assert_eq!(
            code.hash.0,
            keccak_hash(bytes),
            "Bytecode check failed: deployed: hash"
        );
        let pending = code.clone().into_call_target();
        check("a call target scanned later", &pending, bytes);
        check("deployed", &code, bytes);
        let scanned = code.clone().into_call_target();
        check("a scanned call target", &scanned, bytes);
        assert_eq!(scanned.hash, code.hash, "Bytecode check failed: hash");
        // Handing back a shared code must not touch the ones still in use.
        let _ = scanned.into_initcode_buffer();
        check("deployed, after a clone was handed back", &code, bytes);
    }

    let build = |mut buffer: InitcodeBuffer, bytes: &[u8]| {
        buffer.set(bytes);
        Code::from_initcode_buffer(buffer)
    };
    let live = build(InitcodeBuffer::default(), first);
    check("initcode", &live, first);
    let shared = build(live.clone().into_initcode_buffer(), second);
    check("initcode, buffer still in use", &shared, second);
    check("initcode in use", &live, first);
    let recycled = build(live.into_initcode_buffer(), second);
    check("initcode in a recycled buffer", &recycled, second);

    let (a, b) = (jumpdests(first), jumpdests(second));
    let hidden =
        |code: &[u8], valid: &[bool]| code.iter().zip(valid).any(|(&op, &ok)| op == 0x5b && !ok);
    Some(BytecodeOutcome {
        jumpdest: a.contains(&true) || b.contains(&true),
        hidden_jumpdest: hidden(first, &a) || hidden(second, &b),
        stale_bit: a
            .iter()
            .enumerate()
            .any(|(i, &ok)| ok && !b.get(i).copied().unwrap_or(false)),
    })
}
