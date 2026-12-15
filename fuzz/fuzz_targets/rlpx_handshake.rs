#![no_main]
//! The first bytes a peer sends on an RLPx connection: an auth message (the node is the
//! recipient) or an ack (the node is the initiator), read exactly as on a fresh socket,
//! followed by the session key derivation when the message is accepted.
//!
//! The node's static key is fixed (`HandshakeHarness`), and the harness ECIES-encrypts the
//! fuzzer's body to it, so the RLP body decoder, signature recovery and key derivation see
//! fuzzer-chosen plaintext instead of stopping at the ECIES MAC.
//!
//! Input: `mode || rest`, by `mode % 6`:
//! - 0 / 1: auth / ack in the EIP-8 format: `padding length || iv (16) || body`;
//! - 2 / 3: auth / ack in the pre-EIP-8 format (no size prefix): `iv (16) || body`;
//! - 4 / 5: auth / ack as raw wire bytes.

use ethrex_fuzz::take;
use ethrex_p2p::rlpx::connection::fuzzing::{HandshakeHarness, HandshakeKind};
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn harness() -> &'static HandshakeHarness {
    static HARNESS: OnceLock<HandshakeHarness> = OnceLock::new();
    HARNESS.get_or_init(HandshakeHarness::new)
}

fn iv(data: &mut &[u8]) -> [u8; 16] {
    let mut iv = [0; 16];
    let bytes = take(data, 16);
    iv[..bytes.len()].copy_from_slice(bytes);
    iv
}

fuzz_target!(|data: &[u8]| {
    let Some((mode, mut data)) = data.split_first() else {
        return;
    };
    let harness = harness();
    let kind = if mode % 2 == 0 {
        HandshakeKind::Auth
    } else {
        HandshakeKind::Ack
    };
    let wire = match mode % 6 {
        0 | 1 => {
            let padding = take(&mut data, 1).first().copied().unwrap_or(0);
            let iv = iv(&mut data);
            harness.seal_eip8(data.to_vec(), usize::from(padding), iv)
        }
        2 | 3 => {
            let iv = iv(&mut data);
            harness.seal_pre_eip8(data, iv)
        }
        _ => data.to_vec(),
    };
    let _ = harness.receive(kind, &wire);
});
