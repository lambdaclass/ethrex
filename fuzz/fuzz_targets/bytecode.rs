#![no_main]
//! Contract bytecode as LEVM runs it: the jump destinations and the padding of a `Code`
//! must match its bytes when it is deployed, taken as a call target, or built as initcode
//! in a recycled buffer. See `ethrex_fuzz::bytecode`.
//!
//! Input: `split || bytes`; `split` cuts `bytes` in two codes.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = ethrex_fuzz::bytecode::bytecode(data);
});
