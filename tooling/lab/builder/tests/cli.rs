use std::process::Command;

#[test]
fn counts_executed_transactions_and_scores_all_candidates() {
    let output = Command::new(env!("CARGO_BIN_EXE_branches"))
        .args(["3", "4", "2", "2"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let csv = String::from_utf8(output.stdout).unwrap();
    let row: Vec<_> = csv.lines().nth(1).unwrap().split(',').collect();
    assert_eq!(&row[..6], &["3", "4", "2", "2", "20", "11"]);
    assert_eq!(row[11], "3");
    assert!(row[12].parse::<u64>().unwrap() > 0);
}

#[test]
fn invalid_benchmark_configuration_is_rejected() {
    for args in [
        ["3", "0", "2", "2"],
        ["3", "4", "2", "0"],
        ["512", "4", "2", "2"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_branches"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
}
