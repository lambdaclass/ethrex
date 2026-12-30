//! Sizing of the companion cache budgets.

use ethrex_storage::{
    CONSTRAINED_CODE_CACHE_SIZE, CONSTRAINED_MEMORY_MAX_BYTES,
    FLAT_STATE_CACHE_MID_MEMORY_MIN_BYTES, FLAT_STATE_CACHE_MIN_MEMORY_BYTES, FlatStateCacheBudget,
    code_cache_size_for, flat_state_cache_budget_for,
};

const GIB: usize = 1024 * 1024 * 1024;
#[test]
fn flat_state_cache_and_companion_budgets_follow_tier_boundaries() {
    assert_eq!(FLAT_STATE_CACHE_MIN_MEMORY_BYTES, 8 * GIB);
    assert_eq!(FLAT_STATE_CACHE_MID_MEMORY_MIN_BYTES, 28 * GIB);
    assert_eq!(CONSTRAINED_MEMORY_MAX_BYTES, 32 * GIB);

    let off = FlatStateCacheBudget::default();
    let small = FlatStateCacheBudget {
        slot_bytes: 3 * GIB / 2,
        account_bytes: GIB / 2,
    };
    let mid = FlatStateCacheBudget {
        slot_bytes: 9 * GIB / 4,
        account_bytes: 3 * GIB / 4,
    };
    let full = FlatStateCacheBudget {
        slot_bytes: 3 * GIB,
        account_bytes: GIB,
    };
    let full_code_cache = 2 * GIB as u64;

    let cases = [
        (None, off, full_code_cache),
        (Some(8 * GIB - 1), off, full_code_cache),
        (Some(8 * GIB), small, CONSTRAINED_CODE_CACHE_SIZE),
        (Some(16 * GIB), small, CONSTRAINED_CODE_CACHE_SIZE),
        (Some(21 * GIB + GIB / 4), small, CONSTRAINED_CODE_CACHE_SIZE),
        (Some(24 * GIB), small, CONSTRAINED_CODE_CACHE_SIZE),
        (Some(28 * GIB - 1), small, CONSTRAINED_CODE_CACHE_SIZE),
        (Some(28 * GIB), mid, CONSTRAINED_CODE_CACHE_SIZE),
        (Some(32 * GIB), mid, CONSTRAINED_CODE_CACHE_SIZE),
        (Some(32 * GIB + 1), full, full_code_cache),
        (Some(64 * GIB), full, full_code_cache),
    ];

    for (limit, expected_flat, expected_code_cache) in cases {
        assert_eq!(
            flat_state_cache_budget_for(limit),
            expected_flat,
            "flat state cache budget mismatch for limit={limit:?}"
        );
        assert_eq!(
            code_cache_size_for(limit),
            expected_code_cache,
            "code cache budget mismatch for limit={limit:?}"
        );
    }
}
