//! Exercise the default node and the recovery of legacy datadirs through the real binary.
#![cfg(all(unix, target_os = "linux", feature = "ethrexdb", not(feature = "l2")))]

use ethrex_storage::{ETHREXDB_STORE_SCHEMA_VERSION, store::read_store_schema_version};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    net::TcpListener,
    path::Path,
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

fn reserve_distinct_ports(count: usize) -> Vec<u16> {
    // The tests run at the same time, so a port is never given out twice.
    static USED: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());
    let mut used = USED.lock().expect("lock used ports");
    let mut listeners = Vec::with_capacity(count);
    let mut ports = Vec::with_capacity(count);
    while ports.len() < count {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local_addr").port();
        if used.insert(port) {
            ports.push(port);
        }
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
        .env_remove("ETHREX_LEGACY_DATADIR")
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

/// Every file and its content, without locks.
fn contents(dir: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if path.is_dir() {
                dirs.push(path);
            } else if name != "LOCK" && !name.ends_with(".lock") {
                found.insert(path.clone(), fs::read(path).unwrap());
            }
        }
    }
    found
}

/// Somebody went back to this release. It says so, says what to do, and leaves the database alone, also
/// if a supervisor starts it over and over.
#[test]
fn a_database_of_a_newer_release_is_refused_with_advice() {
    let tmp = temp_test_dir("newer");
    let base = tmp.path().join("data");
    let dir = base.join("mainnet");
    fs::create_dir_all(&dir).unwrap();
    let jwt = tmp.path().join("jwt.hex");
    write_test_jwt(&jwt);
    boot(&base, &jwt, &[], &[]);
    let metadata = dir.join("metadata.json");
    let own = fs::read(&metadata).unwrap();
    let newer = ETHREXDB_STORE_SCHEMA_VERSION + 1;
    fs::write(&metadata, format!("{{\"schema_version\":{newer}}}")).unwrap();
    let before = contents(&dir);
    let assert_advice = |logs: &str, can_sync: bool| {
        assert_eq!(logs.contains("sync again"), can_sync, "{logs}");
        for part in [&format!("found v{newer}"), "newer ethrex", "backup"] {
            assert!(logs.contains(part), "{part:?} is not in:\n{logs}");
        }
    };
    // More often than the failed starts after which a node gives a database up.
    for start in 0..7 {
        let mode = if start % 2 == 0 { "snap" } else { "full" };
        let env = [("ETHREX_MAX_BOOT_FAILURES", "2")];
        assert_advice(
            &boot_refused(&base, &jwt, &["--syncmode", mode], &env),
            true,
        );
        assert!(
            contents(&dir) == before,
            "start {start} changed the datadir"
        );
    }
    let check = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .args(["--network", "mainnet", "--datadir", base.to_str().unwrap()])
        .arg("check-db")
        .output()
        .unwrap();
    assert!(!check.status.success());
    let output = [check.stdout, check.stderr].concat();
    assert_advice(&String::from_utf8_lossy(&output), false);
    assert!(contents(&dir) == before, "check-db changed the datadir");
    // The newer release, which is this one here, goes on.
    fs::write(&metadata, own).unwrap();
    boot(&base, &jwt, &[], &[]);
}

/// Files of a datadir that an older release used: EthrexDB state with RocksDB history.
const LEGACY_FILES: [&str; 6] = [
    "CURRENT",
    "MANIFEST-000005",
    "000012.sst",
    "ethrexdb.dat",
    "metadata.json",
    "ethrex_storage_meta.json",
];

/// Creates such a datadir and returns the content of its JWT secret and its node key.
fn write_legacy_datadir(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    fs::create_dir_all(dir).unwrap();
    for name in LEGACY_FILES {
        let content = match name {
            "metadata.json" => r#"{"schema_version":5}"#,
            "ethrex_storage_meta.json" => {
                r#"{"backend":"ethrexdb","data_epoch":"ethrexdb-v6-default-1","sync_mode":"snap","chain_id":1}"#
            }
            _ => name,
        };
        fs::write(dir.join(name), content).unwrap();
    }
    let key = vec![7u8; 32];
    fs::write(dir.join("node.key"), &key).unwrap();
    (write_test_jwt(&dir.join("jwt.hex")), key)
}

fn backup_dirs(dir: &Path) -> Vec<std::path::PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains("ethrex_legacy_db."))
        .collect()
}

const LEGACY_WARNING: &str = "no longer uses RocksDB and cannot read the existing database";

/// An older datadir restarts into a node that syncs, whatever happens to the old database, and
/// the next start finds nothing left to do.
#[test]
fn a_legacy_datadir_restarts_into_a_new_sync() {
    // Without the variable, the free disk space decides.
    for action in ["", "move", "delete"] {
        let tmp = temp_test_dir("legacy");
        let base = tmp.path().join("data");
        let dir = base.join("mainnet");
        let (secret, key) = write_legacy_datadir(&dir);
        let jwt = dir.join("jwt.hex");
        // The settings of the old release are still there.
        let config = tmp.path().join("ethrex.toml");
        fs::write(
            &config,
            "[storage]\nrocksdb_block_cache_size = 1073741824\n",
        )
        .unwrap();
        let args = [
            "--config",
            config.to_str().unwrap(),
            "--storage-backend",
            "rocksdb",
        ];
        let env = [
            ("ETHREX_LEGACY_DATADIR", action),
            ("ETHREX_ROCKSDB_BLOCK_CACHE_SIZE", "1073741824"),
        ];
        let logs = boot(&base, &jwt, &args, &env);
        assert_eq!(logs.matches(LEGACY_WARNING).count(), 1, "{logs}");
        for setting in [
            "`storage.rocksdb_block_cache_size`",
            "`--storage-backend`",
            "`ETHREX_ROCKSDB_BLOCK_CACHE_SIZE`",
        ] {
            assert!(logs.contains(setting), "no warning about {setting}: {logs}");
        }

        let backups = backup_dirs(&dir);
        match action {
            "move" => assert_eq!(backups.len(), 1),
            "delete" => assert!(backups.is_empty()),
            _ => assert!(backups.len() <= 1),
        }
        for backup in &backups {
            for name in LEGACY_FILES {
                assert!(backup.join(name).is_file(), "{name}");
            }
            assert_eq!(
                fs::read(backup.join("ethrexdb.dat")).unwrap(),
                b"ethrexdb.dat"
            );
        }
        assert!(dir.join("chain_history/manifest.bin").is_file());
        assert!(!dir.join("CURRENT").exists());

        let state = inode(&dir.join("ethrexdb.dat"));
        let logs = boot(&base, &jwt, &[], &[]);
        assert!(!logs.contains(LEGACY_WARNING), "{logs}");
        assert_eq!(inode(&dir.join("ethrexdb.dat")), state);
        assert_eq!(backup_dirs(&dir), backups);
        assert_eq!(fs::read(&jwt).unwrap(), secret);
        assert_eq!(fs::read(dir.join("node.key")).unwrap(), key);
    }
}

/// A node that is killed right after it created `metadata.json` in the empty datadir starts again.
#[test]
fn a_datadir_whose_creation_was_interrupted_starts() {
    let tmp = temp_test_dir("half_created");
    let base = tmp.path().join("data");
    let dir = base.join("mainnet");
    fs::create_dir_all(&dir).unwrap();
    let jwt = dir.join("jwt.hex");
    write_test_jwt(&jwt);
    boot(&base, &jwt, &[], &[]);
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if path.is_dir() {
            fs::remove_dir_all(&path).unwrap();
        } else if name.starts_with("ethrexdb.") {
            fs::remove_file(&path).unwrap();
        }
    }
    assert_eq!(schema_version(&dir), Some(ETHREXDB_STORE_SCHEMA_VERSION));
    assert_backend(&boot(&base, &jwt, &[], &[]), "ethrexdb-pure");
}

/// A legacy database outside the subdirectory of the network stays, and the node keeps its key.
#[test]
fn a_legacy_database_in_the_base_directory_does_not_stop_the_node() {
    let tmp = temp_test_dir("legacy_base");
    let base = tmp.path().join("data");
    let (_, key) = write_legacy_datadir(&base);
    let jwt = base.join("jwt.hex");
    for warnings in [1, 0] {
        let logs = boot(&base, &jwt, &[], &[]);
        assert_eq!(
            logs.matches("was left where it is").count(),
            warnings,
            "{logs}"
        );
        for name in LEGACY_FILES {
            assert!(base.join(name).is_file(), "{name}");
        }
        assert_eq!(fs::read(base.join("mainnet/node.key")).unwrap(), key);
        assert!(base.join("mainnet/chain_history/manifest.bin").is_file());
    }
}

/// A start that cannot work anyway, or that the operator told to refuse, changes nothing.
#[test]
fn a_legacy_datadir_is_untouched_by_a_start_that_fails() {
    let tmp = temp_test_dir("legacy_refused");
    let base = tmp.path().join("data");
    let dir = base.join("mainnet");
    write_legacy_datadir(&dir);
    let jwt = dir.join("jwt.hex");
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port().to_string();
    let refuse = [("ETHREX_LEGACY_DATADIR", "refuse")];
    let bad_env = [("ETHREX_MAX_BOOT_FAILURES", "x")];
    type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)], &'a str);
    let cases: [Case; 6] = [
        (&["--history.cache-size", "0"], &[], "history cache size"),
        (&["--ipcpath", "/nonexistent/ipc"], &[], "ipc"),
        (&[], &bad_env, "ETHREX_MAX_BOOT_FAILURES"),
        (&[], &refuse, "ETHREX_LEGACY_DATADIR=refuse"),
        (&["--http.port", &port], &[], &port),
        (&["--p2p.port", "x"], &[], "p2p.port"),
    ];
    for (args, env, reason) in cases {
        let logs = boot_refused(&base, &jwt, args, env);
        assert!(logs.contains(reason), "{logs}");
        assert!(backup_dirs(&dir).is_empty());
        for name in LEGACY_FILES {
            assert!(dir.join(name).is_file(), "{name} after {reason}");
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
