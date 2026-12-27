//! The crashers kept in `tests/crashers/` are regression tests: each case runs again on the guest's
//! EVM and the in-process oracles, LEVM and revm, and no oracle may disagree with the guest's EVM
//! beyond an exclusion the other confirms, the rule `run::evaluate` applies (without geth's `evm`
//! and the spec, which need their own installs; `fuzz-diff --replay <file> --spec` runs a crasher
//! against all of them).

use fuzz_diff::crasher;
use fuzz_diff::oracle::levm::Levm;
use fuzz_diff::oracle::ours::Ours;
use fuzz_diff::oracle::revm::Revm;
use fuzz_diff::run::evaluate;

#[test]
fn every_kept_crasher_agrees() {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/crashers");
    let entries = std::fs::read_dir(&directory)
        .unwrap_or_else(|error| panic!("{}: {error}", directory.display()));
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no crasher in {}", directory.display());
    for path in paths {
        let case = crasher::load(&path).unwrap_or_else(|error| panic!("{error}"));
        let evaluation = evaluate(&case, &Ours, &[&Levm, &Revm], None);
        // A blocked or failed run skips the oracles, so it would pass the check below.
        assert!(
            evaluation.ours.is_ok(),
            "{}: ours {:?}",
            path.display(),
            evaluation.ours
        );
        assert!(
            !evaluation.is_open(),
            "{}: {}",
            path.display(),
            evaluation.signature()
        );
    }
}
