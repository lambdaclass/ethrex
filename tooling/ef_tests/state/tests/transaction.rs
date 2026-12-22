use ef_tests_state::runner::transaction_runner::run_transaction_tests;
use std::path::Path;

/// The frame transaction (EIP-8141) `transaction_test` fixtures of the
/// `../.fixtures_url_hegota` bundle. See the Makefile for how the folder is populated.
#[test]
fn frame_transaction_fixtures() {
    let vectors = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors_transaction");
    let (cases, failures) = run_transaction_tests(&vectors).expect("the fixtures are readable");
    assert!(
        cases > 0,
        "no transaction fixtures in {}",
        vectors.display()
    );
    assert!(
        failures.is_empty(),
        "{} of {cases} transaction cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
    println!("{cases} transaction cases passed");
}
