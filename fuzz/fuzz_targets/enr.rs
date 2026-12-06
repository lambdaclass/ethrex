#![no_main]
//! Node records (EIP-778) as peers send them, and node URLs as `admin_addPeer` and the CLI
//! take them: decoding, signature verification, conversion to a node, the fork-id filter
//! and the canonical-encoding contract of a signed record. See `ethrex_fuzz::discovery::enr`.
//!
//! Input: `mode || bytes`; `mode % 3` picks a raw record, a record re-signed with a fixed
//! key (so the checks behind the signature run), or a URL.

use ethrex_fuzz::rpc::RpcHarness;
use ethrex_p2p::peer_filter::EthForkIdFilter;
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn filter() -> &'static EthForkIdFilter {
    // The peer filter judges a record's fork id against the chain in the store. The
    // harness is kept in a static, which keeps the store's runtime alive and its
    // allocations reachable (a leaked box would be reported as a leak).
    static HARNESS: OnceLock<RpcHarness> = OnceLock::new();
    static FILTER: OnceLock<EthForkIdFilter> = OnceLock::new();
    FILTER.get_or_init(|| {
        EthForkIdFilter::new(
            HARNESS
                .get_or_init(RpcHarness::new)
                .context()
                .storage
                .clone(),
        )
    })
}

fuzz_target!(|data: &[u8]| {
    let _ = ethrex_fuzz::discovery::enr(filter(), data);
});
