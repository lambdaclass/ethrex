//! Sizing of the RocksDB shared block cache default and companion cache budgets.

use ethrex_storage::{
    CONSTRAINED_CODE_CACHE_SIZE, CONSTRAINED_MEMORY_MAX_BYTES,
    CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES, FLAT_STATE_CACHE_MID_MEMORY_MIN_BYTES,
    FLAT_STATE_CACHE_MIN_MEMORY_BYTES, FlatStateCacheBudget, MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
    MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES, ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT, code_cache_size_for,
    default_rocksdb_block_cache_size, flat_state_cache_budget_for,
    rocksdb_block_cache_size_beside_flat_state_for, rocksdb_block_cache_size_for,
};

const GIB: usize = 1024 * 1024 * 1024;

/// An undetectable memory limit SHALL fall back to the ceiling, preserving the
/// behavior from before the default became memory-aware.
#[test]
fn undetected_memory_limit_falls_back_to_the_ceiling() {
    assert_eq!(
        rocksdb_block_cache_size_for(None),
        MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES
    );
}

/// Hosts large enough that the percentage exceeds the ceiling SHALL get the ceiling,
/// so a big machine keeps the tuned 12 GiB rather than scaling without bound.
#[test]
fn large_hosts_are_capped_at_the_ceiling() {
    for limit in [32 * GIB, 64 * GIB, 1024 * GIB] {
        assert_eq!(
            rocksdb_block_cache_size_for(Some(limit)),
            MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
            "{limit} bytes must clamp to the ceiling"
        );
    }
}

/// The case this sizing exists for: on a 16 GiB host the flat 12 GiB default was 71% of
/// the machine, leaving no headroom for trie layers, execution and the mempool. The
/// memory-aware default SHALL leave the majority of such a host to the rest of the node.
#[test]
fn memory_constrained_host_keeps_headroom() {
    let limit = 16 * GIB;
    let cache = rocksdb_block_cache_size_for(Some(limit));

    assert_eq!(cache, limit * ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT / 100);
    assert!(
        cache < MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
        "a 16 GiB host must not be handed the ceiling"
    );
    assert!(
        limit - cache > limit / 2,
        "more than half of a 16 GiB host must stay available to the node"
    );
}

/// Tiny hosts SHALL still get the floor: below it the per-SST index and filter blocks
/// stop staying resident and every trie read pays an extra seek.
#[test]
fn tiny_hosts_get_the_floor() {
    assert_eq!(
        rocksdb_block_cache_size_for(Some(GIB)),
        MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES
    );
    assert_eq!(
        rocksdb_block_cache_size_for(Some(0)),
        MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES
    );
}

/// Whatever this machine reports, the resolved default SHALL land inside the clamp.
#[test]
fn resolved_default_is_within_the_clamp() {
    let cache = default_rocksdb_block_cache_size();
    assert!(
        (MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES..=MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES).contains(&cache),
        "resolved default {cache} outside the clamp"
    );
}

/// Flat state cache budgets SHALL step across the 8 GiB, 28 GiB, and >32 GiB tier boundaries
/// while keeping constrained block cache (8.5 GiB cap) and bytecode cache (1.25 GiB) ceilings
/// across the full 8..=32 GiB constrained band.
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
        (
            None,
            off,
            MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
            full_code_cache,
        ),
        (
            Some(8 * GIB - 1),
            off,
            (8 * GIB - 1) * ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT / 100,
            full_code_cache,
        ),
        (
            Some(8 * GIB),
            small,
            8 * GIB * ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT / 100,
            CONSTRAINED_CODE_CACHE_SIZE,
        ),
        (
            Some(16 * GIB),
            small,
            16 * GIB * ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT / 100,
            CONSTRAINED_CODE_CACHE_SIZE,
        ),
        (
            Some(21 * GIB + GIB / 4),
            small,
            CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES,
            CONSTRAINED_CODE_CACHE_SIZE,
        ),
        (
            Some(24 * GIB),
            small,
            CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES,
            CONSTRAINED_CODE_CACHE_SIZE,
        ),
        (
            Some(28 * GIB - 1),
            small,
            CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES,
            CONSTRAINED_CODE_CACHE_SIZE,
        ),
        (
            Some(28 * GIB),
            mid,
            CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES,
            CONSTRAINED_CODE_CACHE_SIZE,
        ),
        (
            Some(32 * GIB),
            mid,
            CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES,
            CONSTRAINED_CODE_CACHE_SIZE,
        ),
        (
            Some(32 * GIB + 1),
            full,
            MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
            full_code_cache,
        ),
        (
            Some(64 * GIB),
            full,
            MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
            full_code_cache,
        ),
    ];

    for (limit, expected_flat, expected_block_cache, expected_code_cache) in cases {
        assert_eq!(
            flat_state_cache_budget_for(limit),
            expected_flat,
            "flat state cache budget mismatch for limit={limit:?}"
        );
        assert_eq!(
            rocksdb_block_cache_size_beside_flat_state_for(limit),
            expected_block_cache,
            "block cache budget mismatch for limit={limit:?}"
        );
        assert_eq!(
            code_cache_size_for(limit),
            expected_code_cache,
            "code cache budget mismatch for limit={limit:?}"
        );
    }
}
