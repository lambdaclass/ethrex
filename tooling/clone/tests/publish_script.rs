//! `publish.sh` with stand-ins for the node and for `ethrex`.
#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::Path,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

fn script(dir: &Path) -> Command {
    let ethrex = dir.join("ethrex");
    if !ethrex.exists() {
        let text = r#"#!/usr/bin/env bash
[ "$1" = clone ] && step=$2 || step=$5
echo "$step ${ETHREX_CLONE_S3_SECRET_ACCESS_KEY:-none}" >> log
[ ! -e "fail-$step" ] || exit 1
[ ! -e "hang-$step" ] || sleep 60
case $step in
  repack-db) [ "$*" = "--network mainnet --datadir node repack-db $PWD/work/repacked" ] && mkdir -p "$6/db" ;;
  pack-dir) [ "$3" = "$PWD/work/repacked/db" ] && [ -d "$3" ] && mkdir "$4" ;;
  publish) [ -d "$3" ] ;;
esac
"#;
        fs::write(&ethrex, text).unwrap();
        fs::set_permissions(&ethrex, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut command = Command::new("bash");
    command
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/publish.sh"))
        .current_dir(dir)
        .env("WORK_DIR", dir.join("work"))
        .env("ETHREX", ethrex)
        .env("START_RETRY_SECONDS", "0")
        .env("ETHREX_CLONE_S3_ACCESS_KEY_ID", "id")
        .env("ETHREX_CLONE_S3_SECRET_ACCESS_KEY", "secret")
        .env("STOP_NODE", "echo stop ${ETHREX_CLONE_S3_SECRET_ACCESS_KEY:-none} >> log")
        .env(
            "START_NODE",
            "echo start ${ETHREX_CLONE_S3_SECRET_ACCESS_KEY:-none} >> log; [ $(grep -c start log) -gt $(cat refuse 2>/dev/null || echo 0) ]",
        )
        .envs([("SOURCE_DIR", "node/db"), ("BUCKET_URL", "url"), ("SIGNING_KEY", "key")]);
    command
}

fn log(dir: &Path) -> Vec<String> {
    let text = fs::read_to_string(dir.join("log")).unwrap_or_default();
    fs::remove_file(dir.join("log")).ok();
    text.lines().map(str::to_owned).collect()
}

fn run(dir: &Path, args: &[&str]) -> Output {
    script(dir).args(args).output().unwrap()
}

#[test]
fn the_node_always_starts_again() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let good = [
        "stop none",
        "repack-db none",
        "start none",
        "pack-dir none",
        "publish secret",
    ];
    assert!(run(dir, &["--keep", "2"]).status.success());
    assert_eq!(log(dir), good);
    assert!(!dir.join("work/objects").exists());
    assert!(!dir.join("work/repacked").exists());

    // It is not stopped just to look.
    assert_eq!(run(dir, &["--dry-run"]).status.code(), Some(2));
    assert!(log(dir).is_empty());

    // A failed step publishes nothing. The next run starts anew.
    for (step, steps) in [("repack-db", 3), ("pack-dir", 4)] {
        let fails = dir.join(format!("fail-{step}"));
        fs::write(&fails, "").unwrap();
        assert!(!run(dir, &[]).status.success());
        assert_eq!(log(dir), good[..steps]);
        fs::remove_file(fails).unwrap();
        assert!(run(dir, &[]).status.success());
        assert_eq!(log(dir), good);
    }

    // Starting is tried again.
    fs::write(dir.join("refuse"), "2").unwrap();
    assert!(run(dir, &[]).status.success());
    let lines = log(dir);
    assert_eq!(lines.iter().filter(|line| *line == "start none").count(), 3);
    assert_eq!(lines.last().unwrap(), "publish secret");
    fs::write(dir.join("refuse"), "100").unwrap();
    let output = run(dir, &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("STILL STOPPED"));
    fs::remove_file(dir.join("refuse")).unwrap();
    log(dir);

    // What systemd runs after a kill.
    assert!(run(dir, &["--start-node"]).status.success());
    assert_eq!(log(dir), ["start none"]);
    assert!(run(dir, &["--start-node"]).status.success());
    assert!(log(dir).is_empty());
}

#[test]
fn only_one_run_at_a_time() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("hang-repack-db"), "").unwrap();
    let mut first = script(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fs::read_to_string(dir.join("log")).is_ok_and(|log| log.contains("repack-db")) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(run(dir, &[]).status.code(), Some(75));
    // What systemd runs after that refusal must not start the node under the first run, nor under
    // a repacking process that outlived its script.
    log(dir);
    let node_stays_stopped = || {
        assert_eq!(run(dir, &[]).status.code(), Some(75));
        assert!(run(dir, &["--start-node"]).status.success());
        assert!(log(dir).is_empty());
        assert!(dir.join("work/node-stopped").exists());
    };
    node_stays_stopped();
    first.kill().unwrap();
    first.wait().unwrap();
    node_stays_stopped();
    let group = format!("-{}", first.id());
    let killed = Command::new("kill").args(["-KILL", "--", &group]).status();
    assert!(killed.unwrap().success());
    std::thread::sleep(Duration::from_millis(200));
    assert!(run(dir, &["--start-node"]).status.success());
    assert_eq!(log(dir), ["start none"]);
    fs::remove_file(dir.join("hang-repack-db")).unwrap();
    assert!(run(dir, &[]).status.success());
    assert!(!dir.join("work/node-stopped").exists());
}
