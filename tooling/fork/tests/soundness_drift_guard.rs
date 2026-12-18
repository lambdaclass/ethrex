#![forbid(unsafe_code)]

//! Un-bypassable Model-Implementation Soundness Drift Guard for `ethrex-fork`.
//!
//! Inspired by `lambdaclass/ethrexdb`'s `tests/soundness_drift_guard.rs`: locks every security
//! invariant declared in `tooling/fork/SOUNDNESS.md` against silent regression or test disabling.

use std::path::Path;

use ethrex_crypto::keccak::keccak_hash;
use ethrex_fork::accounts::MAX_DEV_ACCOUNTS;
use ethrex_fork::engine::{
    MAX_BRANCHES, MAX_FILTERS, MAX_IMPERSONATED_ACCOUNTS, MAX_MINE_BLOCKS,
    MAX_MINED_BLOCKS_HISTORY, MAX_PENDING_TXS, MAX_SET_CODE_BYTES, MAX_SIMULATE_BRANCHES,
    MAX_SIMULATE_V1_TOTAL_CALLS, MAX_SIMULATION_GAS, MAX_SNAPSHOTS, MAX_TXS_PER_BRANCH,
};
use ethrex_fork::predeploys::{
    BEACON_ROOTS_BYTECODE, CREATE2_DEPLOYER_BYTECODE, HISTORY_STORAGE_BYTECODE, MULTICALL3_BYTECODE,
};
use ethrex_fork::security::{
    DEFAULT_CALL_TIMEOUT_SECS, DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_OVERLAY_BYTES,
};
use ethrex_fork::state::{MAX_DIFF_ACCOUNTS, MAX_DIFF_SLOTS_PER_ACCOUNT, MAX_DIFF_TOTAL_SLOTS};
use ethrex_fork::verify::{MAX_MPT_NODE_BYTES, MAX_MPT_PROOF_NODES};

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn drift_guard_all_fork_rust_files_forbid_unsafe_code() {
    let mut checked = 0usize;
    for sub in ["src", "tests"] {
        let dir = crate_dir().join(sub);
        for entry in std::fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("read rs");
            let first_line = text.lines().next().unwrap_or("");
            assert_eq!(
                first_line.trim(),
                "#![forbid(unsafe_code)]",
                "{} must begin with `#![forbid(unsafe_code)]`",
                path.display()
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 12,
        "expected at least 12 Rust source/test files in tooling/fork, checked {checked}"
    );
}

#[test]
fn drift_guard_no_security_tests_disabled_with_ignore() {
    let tests_dir = crate_dir().join("tests");
    for entry in std::fs::read_dir(&tests_dir).expect("read tests dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        // Skip checking this very literal string inside soundness_drift_guard.rs itself.
        if path.file_name().and_then(|n| n.to_str()) == Some("soundness_drift_guard.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read test file");
        assert!(
            !text.contains("#[ignore"),
            "security/E2E test file {} must never contain #[ignore]",
            path.display()
        );
    }
}

#[test]
fn drift_guard_hard_resource_caps_within_audited_ceilings() {
    // True compile-time lock on §4 of SOUNDNESS.md so the crate fails to compile if any DoS cap is lifted!
    const {
        assert!(DEFAULT_MAX_BODY_BYTES <= 64 * 1024 * 1024);
        assert!(DEFAULT_CALL_TIMEOUT_SECS > 0 && DEFAULT_CALL_TIMEOUT_SECS <= 120);
        assert!(DEFAULT_MAX_OVERLAY_BYTES <= 8 * 1024 * 1024 * 1024);
        assert!(MAX_MINE_BLOCKS <= 100_000);
        assert!(MAX_SNAPSHOTS <= 10_000);
        assert!(MAX_BRANCHES <= 64);
        assert!(MAX_DIFF_ACCOUNTS <= 4_096);
        assert!(MAX_DIFF_SLOTS_PER_ACCOUNT <= 16_384);
        assert!(MAX_DIFF_TOTAL_SLOTS <= 65_536);
        assert!(MAX_FILTERS <= 1_024);
        assert!(MAX_PENDING_TXS <= 10_000);
        assert!(MAX_IMPERSONATED_ACCOUNTS <= 10_000);
        assert!(MAX_SIMULATE_V1_TOTAL_CALLS <= 1_024);
        assert!(MAX_SIMULATE_BRANCHES <= 256);
        assert!(MAX_TXS_PER_BRANCH <= 128);
        assert!(MAX_SIMULATION_GAS <= 500_000_000);
        assert!(MAX_SET_CODE_BYTES <= 2 * 1024 * 1024);
        assert!(MAX_MINED_BLOCKS_HISTORY <= 1_000_000);
        assert!(MAX_MPT_PROOF_NODES <= 128);
        assert!(MAX_MPT_NODE_BYTES <= 4_096);
        assert!(MAX_DEV_ACCOUNTS <= 10_000);
    };
}

#[test]
fn drift_guard_predeploys_and_soundness_doc_invariants_locked() {
    assert_eq!(
        hex::encode(keccak_hash(CREATE2_DEPLOYER_BYTECODE)),
        "2fa86add0aed31f33a762c9d88e807c475bd51d0f52bd0955754b2608f7e4989"
    );
    assert_eq!(
        hex::encode(keccak_hash(BEACON_ROOTS_BYTECODE)),
        "f57acd40259872606d76197ef052f3d35588dadf919ee1f0e3cb9b62d3f4b02c"
    );
    assert_eq!(
        hex::encode(keccak_hash(HISTORY_STORAGE_BYTECODE)),
        "6e49e66782037c0555897870e29fa5e552daf4719552131a0abce779daec0a5d"
    );
    assert_eq!(
        hex::encode(keccak_hash(MULTICALL3_BYTECODE)),
        "af9e5e39fb3731791a2f047dccfecb9ae0cabadd4ec31b187430e546573f5e09"
    );

    let soundness_md =
        std::fs::read_to_string(crate_dir().join("SOUNDNESS.md")).expect("read SOUNDNESS.md");
    for i in 1..=19 {
        let tag = format!("**I-{i}**");
        assert!(
            soundness_md.contains(&tag),
            "SOUNDNESS.md missing invariant {tag}"
        );
    }
}
