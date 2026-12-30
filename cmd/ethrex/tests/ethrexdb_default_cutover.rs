//! Exercise the default node and legacy rejection through the real binary.
#![cfg(all(unix, target_os = "linux", feature = "ethrexdb", not(feature = "l2")))]

use ethrex_storage::{ETHREXDB_STORE_SCHEMA_VERSION, store::read_store_schema_version};
use std::{
    fs::{self, File},
    net::TcpListener,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

fn reserve_distinct_ports(count: usize) -> Vec<u16> {
    let mut listeners = Vec::with_capacity(count);
    let mut ports = Vec::with_capacity(count);
    for _ in 0..count {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        ports.push(listener.local_addr().expect("local_addr").port());
        listeners.push(listener);
    }
    drop(listeners);
    ports
}

fn spawn_ethrex(
    base_datadir: &Path,
    jwt_path: &Path,
    log_path: &Path,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
) -> Child {
    let ports = reserve_distinct_ports(2);
    let http_port = ports[0];
    let authrpc_port = ports[1];
    let stdout = File::create(log_path).expect("create log file");
    let stderr = stdout.try_clone().expect("clone log file");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ethrex"));
    cmd.env_remove("ETHREX_STORAGE_BACKEND")
        .env_remove("ETHREX_DATA_EPOCH")
        .env_remove("ETHREX_AUTO_RESET_ON_MISMATCH")
        .env_remove("ETHREX_AUTO_RESET_ON_CORRUPT")
        .env_remove("ETHREX_MAX_BOOT_FAILURES")
        .env_remove("ETHREXDB_IO_BACKEND")
        .env_remove("ETHREXDB_DIRECT_IO")
        .env("ETHREXDB_CACHE_BYTES", "67108864")
        .args([
            "--datadir",
            base_datadir.to_str().expect("utf8 datadir"),
            "--p2p.disabled",
            "--http.addr",
            "127.0.0.1",
            "--http.port",
            &http_port.to_string(),
            "--authrpc.addr",
            "127.0.0.1",
            "--authrpc.port",
            &authrpc_port.to_string(),
            "--authrpc.jwtsecret",
            jwt_path.to_str().expect("utf8 jwt path"),
            "--log.level",
            "info",
        ])
        .args(extra_args)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));

    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    cmd.spawn().expect("spawn ethrex binary")
}

fn wait_for_log_line(
    child: &mut Child,
    log_path: &Path,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let contents = fs::read_to_string(log_path).unwrap_or_default();
        if contents.contains(needle) {
            return contents;
        }
        if let Some(status) = child.try_wait().expect("try_wait") {
            let final_logs = fs::read_to_string(log_path).unwrap_or_default();
            panic!(
                "ethrex exited prematurely with {status} before logging {needle:?}.\nLogs:\n{final_logs}"
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let final_logs = fs::read_to_string(log_path).unwrap_or_default();
            panic!("timed out after {timeout:?} waiting for {needle:?}.\nLogs:\n{final_logs}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_exit_bounded(
    child: &mut Child,
    log_path: &Path,
    timeout: Duration,
) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(exit) = child.try_wait().expect("try_wait") {
            return exit;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let final_logs = fs::read_to_string(log_path).unwrap_or_default();
            panic!("ethrex did not exit within {timeout:?}.\nLogs:\n{final_logs}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn send_sigterm_and_wait(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let pid = child.id().to_string();
    let status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("invoke kill -TERM");
    assert!(status.success(), "kill -TERM failed for pid {pid}");

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(exit) = child.try_wait().expect("try_wait after SIGTERM") {
            return exit;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ethrex pid {pid} did not exit within {timeout:?} after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn write_test_jwt(path: &Path) -> Vec<u8> {
    let hex_secret = "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
    fs::write(path, hex_secret).expect("write jwt.hex");
    hex_secret.as_bytes().to_vec()
}

fn temp_test_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("ethrex_cutover_{tag}_"))
        .tempdir()
        .expect("create tempdir")
}

/// Boots a mainnet node until it is up, stops it cleanly and returns its log.
fn boot(base_dir: &Path, jwt: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let log = tempfile::NamedTempFile::new().expect("create log file");
    let args = [&["--network", "mainnet"], args].concat();
    let mut child = spawn_ethrex(base_dir, jwt, log.path(), &args, env);
    wait_for_log_line(
        &mut child,
        log.path(),
        "Global allocator:",
        Duration::from_secs(45),
    );
    let exit = send_sigterm_and_wait(&mut child, Duration::from_secs(20));
    let logs = fs::read_to_string(log.path()).expect("read log");
    assert!(exit.success(), "unclean exit {exit}.\nLogs:\n{logs}");
    logs
}

/// Boots a mainnet node that must refuse to start and returns its log.
fn boot_refused(base_dir: &Path, jwt: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let log = tempfile::NamedTempFile::new().expect("create log file");
    let args = [&["--network", "mainnet"], args].concat();
    let mut child = spawn_ethrex(base_dir, jwt, log.path(), &args, env);
    let exit = wait_for_exit_bounded(&mut child, log.path(), Duration::from_secs(30));
    let logs = fs::read_to_string(log.path()).expect("read log");
    assert!(!exit.success(), "expected a refusal.\nLogs:\n{logs}");
    logs
}

fn assert_backend(logs: &str, backend: &str) {
    assert!(
        logs.contains(&format!("storage_backend=\"{backend}\""))
            || logs.contains(&format!("storage_backend={backend}")),
        "expected the {backend} backend in:\n{logs}"
    );
}

fn schema_version(datadir: &Path) -> Option<u64> {
    read_store_schema_version(datadir).expect("read schema version")
}

fn inode(path: &Path) -> u64 {
    std::os::unix::fs::MetadataExt::ino(&fs::metadata(path).expect("stat"))
}

#[test]
fn default_snap_and_full_reopen_pure_history_without_replacement() {
    for mode in ["snap", "full"] {
        let tmp = temp_test_dir(mode);
        let base = tmp.path().join("data");
        let dir = base.join("mainnet");
        fs::create_dir_all(&dir).unwrap();
        let jwt = dir.join("jwt.hex");
        let secret = write_test_jwt(&jwt);
        let args = ["--syncmode", mode];
        assert_backend(&boot(&base, &jwt, &args, &[]), "ethrexdb-pure");
        assert!(dir.join("chain_history/manifest.bin").is_file());
        assert!(!dir.join("CURRENT").exists());
        let file = dir.join("ethrexdb.dat");
        let id = inode(&file);
        assert_eq!(schema_version(&dir), Some(ETHREXDB_STORE_SCHEMA_VERSION));
        assert_backend(&boot(&base, &jwt, &args, &[]), "ethrexdb-pure");
        assert_eq!(inode(&file), id);
        assert_eq!(fs::read(jwt).unwrap(), secret);
    }
}
#[test]
fn legacy_datadir_is_never_silently_reinitialized() {
    let tmp = temp_test_dir("legacy");
    let base = tmp.path().join("data");
    let dir = base.join("mainnet");
    fs::create_dir_all(&dir).unwrap();
    let jwt = dir.join("jwt.hex");
    let secret = write_test_jwt(&jwt);
    let current = dir.join("CURRENT");
    fs::write(&current, b"MANIFEST-000001\n").unwrap();
    for mode in ["full", "snap"] {
        for args in [
            vec!["--syncmode", mode],
            vec!["--syncmode", mode, "--storage-backend", "rocksdb"],
        ] {
            let logs = boot_refused(&base, &jwt, &args, &[]);
            assert!(logs.to_lowercase().contains("rocksdb"), "{logs}");
            assert_eq!(fs::read(&current).unwrap(), b"MANIFEST-000001\n");
            assert_eq!(fs::read(&jwt).unwrap(), secret);
            assert!(!dir.join("chain_history").exists());
            assert!(!dir.join("ethrexdb.dat").exists());
        }
    }
}

/// A node that failed to start three times SHALL NOT delete its database, unless the operator allows it.
#[test]
fn failed_boots_delete_a_database_only_if_the_operator_allows_it() {
    let tmp = temp_test_dir("failed_boots");
    let base = tmp.path().join("data");
    let dir = base.join("mainnet");
    fs::create_dir_all(&dir).unwrap();
    let jwt = dir.join("jwt.hex");
    write_test_jwt(&jwt);
    let args = ["--syncmode", "snap"];
    boot(&base, &jwt, &args, &[]);
    // Open until the end, so that a new file cannot get the inode number of a deleted one.
    let _old = File::open(dir.join("ethrexdb.dat")).unwrap();
    let id = inode(&dir.join("ethrexdb.dat"));
    let fail_three_times = || {
        let failures = r#"{"consecutive_failures":3,"last_failure_unix":1}"#;
        fs::write(dir.join("ethrex_boot_failures.json"), failures).unwrap();
    };

    fail_three_times();
    let logs = boot(&base, &jwt, &args, &[]);
    assert!(!logs.contains("CRASH-LOOP"), "{logs}");
    assert_eq!(inode(&dir.join("ethrexdb.dat")), id);

    fail_three_times();
    let allowed = [("ETHREX_AUTO_RESET_ON_CORRUPT", "1")];
    let logs = boot(&base, &jwt, &args, &allowed);
    assert!(logs.contains("CRASH-LOOP"), "{logs}");
    assert_ne!(inode(&dir.join("ethrexdb.dat")), id);
}
