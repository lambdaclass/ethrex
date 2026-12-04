#![no_main]
//! How the node answers a peer's `GetBlockHeaders`: decode the request, then serve it with
//! `GetBlockHeaders::fetch_headers` from an in-memory chain of linked, canonical headers
//! (`HeadersHarness`). The peer picks the start (number or hash), limit, skip and
//! direction; the response must stay within the limit and follow the requested step.
//!
//! Input: `flags || GetBlockHeaders body`. When bit 0 of `flags` is set the body is
//! snappy-compressed first, as every peer's is. See `ethrex_fuzz::block_headers`.

use ethrex_p2p::rlpx::connection::fuzzing::HeadersHarness;
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn harness() -> &'static HeadersHarness {
    static HARNESS: OnceLock<HeadersHarness> = OnceLock::new();
    HARNESS.get_or_init(HeadersHarness::new)
}

fuzz_target!(|data: &[u8]| {
    ethrex_fuzz::block_headers(harness(), data);
});
