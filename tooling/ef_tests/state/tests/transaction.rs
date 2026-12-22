use ef_tests_state::runner::transaction_runner::run_transaction_tests;
use std::path::Path;

/// The cases of the release `../.fixtures_url_hegota` pins whose transaction is valid, and
/// those whose transaction is not. They are checked so that a folder holding only part of the
/// fixtures fails, and change with the pinned release.
const VALID_CASES: usize = 34;
const INVALID_CASES: usize = 82;

/// The frame transaction (EIP-8141) `transaction_test` fixtures of the
/// `../.fixtures_url_hegota` bundle. See the Makefile for how the folder is populated.
#[test]
fn frame_transaction_fixtures() {
    let vectors = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors_transaction");
    let summary = run_transaction_tests(&vectors).expect("the fixtures are readable");
    let cases = summary.valid + summary.invalid;
    assert_eq!(
        (summary.valid, summary.invalid),
        (VALID_CASES, INVALID_CASES),
        "valid and invalid transaction cases in {}",
        vectors.display()
    );
    assert!(
        summary.failures.is_empty(),
        "{} of {cases} transaction cases failed:\n{}",
        summary.failures.len(),
        summary.failures.join("\n")
    );
    println!(
        "{} valid and {} invalid transaction cases: {cases} transaction cases passed",
        summary.valid, summary.invalid
    );
}
