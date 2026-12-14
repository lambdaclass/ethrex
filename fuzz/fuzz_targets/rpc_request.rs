#![no_main]
//! A JSON-RPC request body as a client POSTs it, through the node's request handling: body
//! parsing, batches, the router, each method's parameter parsing and validation, and the
//! handler, over an in-memory chain (`RpcHarness`). The public HTTP port and the Auth-RPC
//! port (Engine API, past the JWT check) both. See `ethrex_fuzz::rpc::rpc_request`.
//!
//! Input: `flags || body`; `flags % 3` picks HTTP, Auth-RPC, or Auth-RPC without the
//! `engine_newPayloadV3`/`V4` raw-JSON fast path.

use ethrex_fuzz::rpc::RpcHarness;
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn harness() -> &'static RpcHarness {
    static HARNESS: OnceLock<RpcHarness> = OnceLock::new();
    HARNESS.get_or_init(RpcHarness::new)
}

fuzz_target!(|data: &[u8]| {
    let _ = ethrex_fuzz::rpc::rpc_request(harness(), data);
});
