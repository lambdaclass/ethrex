#![no_main]
//! A datagram on the discovery port routed to discv4: the hash check, signature recovery,
//! the packet-type dispatch and every message decoder, then what the server does with the
//! message before it needs its peer table. See `ethrex_fuzz::discovery::discv4_packet`.
//!
//! Input: `mode || rest`. With an even `mode`, `rest` is `packet-type || packet-data`, hashed
//! and signed by a fixed peer key, so the message decoders see fuzzer-chosen bytes; with an
//! odd one it is the datagram as is.

use ethrex_p2p::discovery::fuzzing::Discv4Harness;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = ethrex_fuzz::discovery::discv4_packet(&Discv4Harness::new(), data);
});
