#![no_main]
//! Transaction bytes as `eth_sendRawTransaction` receives them, every type: legacy, EIP-2930,
//! EIP-1559, EIP-4844 in its network form with the blob sidecar, EIP-7702, frame and
//! fee-token transactions. Decoded as the RPC method decodes them (and held to the
//! canonical-encoding contract), then either sent through the method itself or straight to
//! the mempool's admission checks from a funded account. See
//! `ethrex_fuzz::rpc::raw_transaction`.

use ethrex_fuzz::rpc::RpcHarness;
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn harness() -> &'static RpcHarness {
    static HARNESS: OnceLock<RpcHarness> = OnceLock::new();
    HARNESS.get_or_init(RpcHarness::new)
}

fuzz_target!(|data: &[u8]| {
    let _ = ethrex_fuzz::rpc::raw_transaction(harness(), data);
});
