#![no_main]
//! Input: one selector byte that picks the type (see `ethrex_fuzz`), then the RLP bytes.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Some((&selector, rlp)) = data.split_first() {
        ethrex_fuzz::roundtrip_selected(selector, rlp);
    }
});
