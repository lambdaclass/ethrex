//! Runs `ethrex l2` with options that the node can't start with.

// The only builds where the rollup store is lost when the node stops.
#![cfg(all(feature = "l2", not(feature = "l2-sql")))]

use std::{
    fs::{self, File},
    path::Path,
    process::{Command, ExitStatus},
    time::{Duration, Instant},
};

/// Runs `ethrex l2` in `dir`, and returns what it printed.
fn run_l2(dir: &Path, args: &[&str]) -> (ExitStatus, String) {
    run(dir, &[&["l2", "--no-monitor"], args].concat())
}

fn run(dir: &Path, args: &[&str]) -> (ExitStatus, String) {
    let log_path = dir.join("log");
    let log = File::create(&log_path).expect("log file");
    let mut node = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .stdout(log.try_clone().expect("log file"))
        .stderr(log)
        .spawn()
        .expect("start the node");
    let started = Instant::now();
    let status = loop {
        if let Some(status) = node.try_wait().expect("status of the node") {
            break status;
        }
        if started.elapsed() > Duration::from_secs(60) {
            node.kill().expect("stop the node");
            break node.wait().expect("status of the node");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    (status, fs::read_to_string(log_path).expect("log"))
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .expect("directory")
        .map(|entry| entry.expect("entry").file_name().into_string())
        .map(|name| name.expect("name"))
        .collect();
    files.sort();
    files
}

/// Dev mode replaces its databases and starts an L1 before the L2 node, which wouldn't start: its
/// chain is on disk and the rollup store isn't.
#[test]
fn dev_mode_leaves_its_databases_if_the_l2_node_can_not_start() {
    for args in [
        &["--dev"][..],
        &["--dev", "--native-rollups"],
        &["--dev", "--native-rollups", "--datadir", "memory"],
    ] {
        let dir = tempfile::tempdir().expect("temporary directory");
        let databases = ["dev_ethrex_l1", "dev_ethrex_l2"].map(|name| dir.path().join(name));
        for database in &databases {
            fs::create_dir(database).expect("database");
            fs::write(database.join("CURRENT"), "MANIFEST-000001").expect("database");
        }

        let (status, log) = run_l2(dir.path(), args);

        assert!(!status.success(), "{args:?}: {log}");
        assert!(log.contains("`l2-sql`"), "{args:?}: {log}");
        assert!(!log.contains("Initializing L1"), "{args:?}: {log}");
        for database in &databases {
            assert_eq!(files_in(database), ["CURRENT"], "{args:?}: {log}");
        }
        let files = ["dev_ethrex_l1", "dev_ethrex_l2", "log"];
        assert_eq!(files_in(dir.path()), files, "{args:?}: {log}");
    }
}

/// The files come from outside of the node, and one can be cut short.
#[test]
fn reconstructing_the_state_from_a_blob_of_another_size_is_an_error() {
    let genesis = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/genesis/l2.json"
    );
    for size in [0, 131_071, 131_073] {
        let dir = tempfile::tempdir().expect("temporary directory");
        fs::create_dir(dir.path().join("blobs")).expect("directory");
        fs::write(dir.path().join("blobs/1.blob"), vec![0; size]).expect("blob");

        let args = ["-g", genesis, "-b", "blobs", "-s", "store"];
        let (status, log) = run(dir.path(), &[&["l2", "reconstruct"], &args[..]].concat());

        assert!(!status.success(), "{log}");
        let message = format!("blobs/1.blob has {size} bytes, and a blob has 131072");
        assert!(log.contains(&message), "{log}");
        assert!(!log.contains("panicked"), "{log}");
    }
}
