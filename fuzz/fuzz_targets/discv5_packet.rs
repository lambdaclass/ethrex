#![no_main]
//! A datagram on the discovery port routed to discv5: header unmasking and the protocol
//! check, the authdata of each packet kind, session decryption, the handshake (record,
//! ephemeral key, id-signature, key derivation) and every message decoder.
//!
//! The node's key, a peer's key and their session are fixed (`Discv5Harness`), which seals
//! the fuzzer's plaintext as the peer would, so the decoders behind AES-GCM and the
//! id-signature see fuzzer-chosen bytes. See `ethrex_fuzz::discovery::discv5_packet` for the
//! input format.

use ethrex_p2p::discovery::fuzzing::Discv5Harness;
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn harness() -> &'static Discv5Harness {
    static HARNESS: OnceLock<Discv5Harness> = OnceLock::new();
    HARNESS.get_or_init(Discv5Harness::new)
}

fuzz_target!(|data: &[u8]| {
    let _ = ethrex_fuzz::discovery::discv5_packet(harness(), data);
});
