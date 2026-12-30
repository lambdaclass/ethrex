#![no_main]
//! The message dispatch a connection runs on every decrypted frame body: read the response
//! id when it is a routed response, decode by message id for the negotiated eth/snap
//! versions, then re-encode what was accepted. See `ethrex_fuzz::p2p_message`.
//!
//! Input: `eth selector || snap selector || flags || message id || payload`. When bit 0 of
//! `flags` is set the payload is snappy-compressed first, as every eth/snap peer does, so
//! the fuzzer reaches the RLP decoders behind decompression.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = ethrex_fuzz::p2p_message(data);
});
