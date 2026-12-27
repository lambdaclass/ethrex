//! `ethrex l2 --dev --native-rollups` in a build without `l2-sql`, whose rollup store is in memory.

#![cfg(all(feature = "l2", feature = "dev", not(feature = "l2-sql")))]

use std::{fs, path::Path, process::Command};

/// The files in `dir` and in its directories, with their contents.
fn files(dir: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).expect("a directory") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let contents = fs::read_to_string(&path).expect("a text file");
            found.push((path.display().to_string(), contents));
        }
    }
    found.sort();
    found
}

/// A native rollup does not start with its chain on disk and its rollup store in memory. Dev mode
/// removes the databases of its last run before it starts, and here it has to stop before that. Its
/// L2 is always on disk, also with `--datadir memory`.
#[test]
fn native_rollup_that_cannot_start_leaves_the_dev_databases() {
    let dir = tempfile::tempdir().expect("a directory");
    for datadir in [
        "dev_ethrex_l1",
        "dev_ethrex_l1/dev",
        "dev_ethrex_l2",
        "dev_ethrex_l2/dev",
    ] {
        let datadir = dir.path().join(datadir);
        fs::create_dir_all(datadir.join("checkpoint_batch_1")).expect("a directory");
        for file in [
            "CURRENT",
            "metadata.json",
            "rollup_store",
            "checkpoint_batch_1/CURRENT",
        ] {
            fs::write(datadir.join(file), "the last run").expect("a file");
        }
    }
    let before = files(dir.path());
    assert_eq!(before.len(), 16);

    for arguments in [&[][..], &["--datadir", "memory"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_ethrex"))
            .current_dir(dir.path())
            .env_clear()
            .env("HOME", dir.path())
            .args(["l2", "--dev", "--native-rollups", "--no-monitor"])
            .args(arguments)
            .output()
            .expect("the node");
        let [stdout, stderr] =
            [&output.stdout, &output.stderr].map(|bytes| String::from_utf8_lossy(bytes));
        assert!(!output.status.success(), "{stdout}{stderr}");
        assert!(stderr.contains("`l2-sql`"), "{stdout}{stderr}");
        assert!(!stdout.contains("Removing L1 and L2 databases"), "{stdout}");
        assert_eq!(files(dir.path()), before);
    }
}
