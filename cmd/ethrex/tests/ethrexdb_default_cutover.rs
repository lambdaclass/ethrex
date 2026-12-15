//! End-to-end real-subprocess rehearsal tests for the Linux L1 `ethrexdb` default cutover and
//! zero-SSH crash-atomic datadir transitions.
//!
//! Spawns the real compiled `ethrex` binary (`CARGO_BIN_EXE_ethrex`) against real RocksDB and
//! EthrexDB datadirs and verifies:
//! - Legacy RocksDB datadir (no `ethrex_storage_meta.json`) -> default `ethrexdb` cutover on Linux
//!   L1 `--syncmode snap` with ZERO CLI/env overrides, preserving `jwt.hex`, `node.key`, and
//!   `node_config.json`.
//! - Interrupted mid-wipe recovery (`.ethrex_transition_in_progress` present with partial DB files).
//! - Corrupt `ethrexdb.dat` (both roots zeroed) auto-healing zero-SSH on default `--syncmode snap`,
//!   and failing closed when `ETHREX_AUTO_RESET_ON_CORRUPT=0` is set.
//! - Protected errors (wrong network / chain ID and held `DatadirLock`) failing closed with ZERO
//!   files wiped and ZERO boot-failure increments.
//! - `--syncmode full` on an existing legacy RocksDB datadir NEVER wiping and auto-opening RocksDB.

#![cfg(all(unix, target_os = "linux", feature = "ethrexdb", not(feature = "l2")))]

use ethrex::labs_self_heal::{
    BOOT_FAILURES_FILENAME, COMPILED_DATA_EPOCH, DatadirLock, STORAGE_META_FILENAME,
    TRANSITION_MARKER_FILENAME, read_boot_failure_state, read_storage_meta,
};
use ethrex_config::networks::Network;
use ethrex_storage::{EngineType, Store};
use std::{
    fs::{self, File},
    io::{Seek, SeekFrom, Write},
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

fn reserve_free_port() -> u16 {
    reserve_distinct_ports(1)[0]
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

#[tokio::test]
async fn subprocess_legacy_rocksdb_cutover_interrupted_recovery_and_corrupt_self_heal() {
    let tmp = temp_test_dir("snap_cutover");
    let base_dir = tmp.path().join("data");
    let effective_dir = base_dir.join("mainnet");
    fs::create_dir_all(&effective_dir).unwrap();

    // Seed operator/identity files inside `/data/mainnet` (no `ethrex_storage_meta.json`).
    // Use a valid 32-byte secp256k1 secret key for `node.key` so `ethrex` loads it verbatim.
    let jwt_path = effective_dir.join("jwt.hex");
    let jwt_bytes = write_test_jwt(&jwt_path);
    let node_key_bytes = vec![0x42u8; 32];
    fs::write(effective_dir.join("node.key"), &node_key_bytes).unwrap();
    fs::write(
        effective_dir.join("ethrex_2026-12-15.log"),
        b"preserved-app-log",
    )
    .unwrap();

    // Seed a real legacy RocksDB Mainnet database + leftover snap1_trie_scratch dir.
    let genesis = Network::mainnet().get_genesis().unwrap();
    {
        let mut store = Store::new(&effective_dir, EngineType::RocksDB).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        store.flush_all_cfs().unwrap();
    }
    fs::create_dir_all(effective_dir.join("snap1_trie_scratch")).unwrap();
    fs::write(effective_dir.join("snap1_trie_scratch/000001.sst"), b"sst").unwrap();
    assert!(!effective_dir.join(STORAGE_META_FILENAME).exists());

    // 0a) Malformed env var or ETHREX_AUTO_RESET_ON_MISMATCH=0 MUST fail closed with ZERO wipe!
    let log0a = tmp.path().join("boot0a_optout.log");
    let mut child0a = spawn_ethrex(
        &base_dir,
        &jwt_path,
        &log0a,
        &["--network", "mainnet"],
        &[("ETHREX_AUTO_RESET_ON_MISMATCH", "0")],
    );
    let exit0a = wait_for_exit_bounded(&mut child0a, &log0a, Duration::from_secs(30));
    assert!(
        !exit0a.success(),
        "ETHREX_AUTO_RESET_ON_MISMATCH=0 must fail closed on legacy RocksDB cutover"
    );
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());

    let log0b = tmp.path().join("boot0b_badenv.log");
    let mut child0b = spawn_ethrex(
        &base_dir,
        &jwt_path,
        &log0b,
        &["--network", "mainnet"],
        &[("ETHREX_AUTO_RESET_ON_MISMATCH", "nope")],
    );
    let exit0b = wait_for_exit_bounded(&mut child0b, &log0b, Duration::from_secs(30));
    assert!(
        !exit0b.success(),
        "malformed ETHREX_AUTO_RESET_ON_MISMATCH must fail closed without wiping"
    );
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());

    let log0c = tmp.path().join("boot0c_badio.log");
    let mut child0c = spawn_ethrex(
        &base_dir,
        &jwt_path,
        &log0c,
        &["--network", "mainnet"],
        &[("ETHREXDB_IO_BACKEND", "uring-typo")],
    );
    let exit0c = wait_for_exit_bounded(&mut child0c, &log0c, Duration::from_secs(30));
    assert!(
        !exit0c.success(),
        "malformed ETHREXDB_IO_BACKEND must fail closed before wiping"
    );
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());

    // 0d) Conflicting HTTP and AuthRPC ports MUST fail closed BEFORE wiping legacy RocksDB!
    let conflict_port = reserve_free_port().to_string();
    let log0d = tmp.path().join("boot0d_port_conflict.log");
    let stdout0d = File::create(&log0d).unwrap();
    let stderr0d = stdout0d.try_clone().unwrap();
    let mut child0d = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .env_remove("ETHREX_STORAGE_BACKEND")
        .env_remove("ETHREX_DATA_EPOCH")
        .env_remove("ETHREX_AUTO_RESET_ON_MISMATCH")
        .env_remove("ETHREX_AUTO_RESET_ON_CORRUPT")
        .args([
            "--datadir",
            base_dir.to_str().unwrap(),
            "--network",
            "mainnet",
            "--p2p.disabled",
            "--http.addr",
            "127.0.0.1",
            "--http.port",
            &conflict_port,
            "--authrpc.addr",
            "127.0.0.1",
            "--authrpc.port",
            &conflict_port,
            "--authrpc.jwtsecret",
            jwt_path.to_str().unwrap(),
        ])
        .stdout(Stdio::from(stdout0d))
        .stderr(Stdio::from(stderr0d))
        .spawn()
        .expect("spawn conflicting-port ethrex");
    let exit0d = wait_for_exit_bounded(&mut child0d, &log0d, Duration::from_secs(30));
    assert!(
        !exit0d.success(),
        "conflicting HTTP/AuthRPC addresses must fail closed before wiping"
    );
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());

    // 0d2) Dual-stack IPv6 wildcard `[::]:P` vs IPv4 `127.0.0.1:P` MUST fail closed BEFORE wiping
    //      when Linux `bindv6only=0`.
    let bind_v6_only = fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
        .ok()
        .is_some_and(|v| v.trim() == "1");
    if !bind_v6_only {
        let ds_port = reserve_free_port().to_string();
        let log0d2 = tmp.path().join("boot0d2_dualstack_conflict.log");
        let stdout0d2 = File::create(&log0d2).unwrap();
        let stderr0d2 = stdout0d2.try_clone().unwrap();
        let mut child0d2 = Command::new(env!("CARGO_BIN_EXE_ethrex"))
            .env_remove("ETHREX_STORAGE_BACKEND")
            .env_remove("ETHREX_DATA_EPOCH")
            .env_remove("ETHREX_AUTO_RESET_ON_MISMATCH")
            .env_remove("ETHREX_AUTO_RESET_ON_CORRUPT")
            .args([
                "--datadir",
                base_dir.to_str().unwrap(),
                "--network",
                "mainnet",
                "--p2p.disabled",
                "--http.addr",
                "::",
                "--http.port",
                &ds_port,
                "--authrpc.addr",
                "127.0.0.1",
                "--authrpc.port",
                &ds_port,
                "--authrpc.jwtsecret",
                jwt_path.to_str().unwrap(),
            ])
            .stdout(Stdio::from(stdout0d2))
            .stderr(Stdio::from(stderr0d2))
            .spawn()
            .expect("spawn dual-stack conflicting-port ethrex");
        let exit0d2 = wait_for_exit_bounded(&mut child0d2, &log0d2, Duration::from_secs(30));
        assert!(
            !exit0d2.success(),
            "dual-stack [::]:P vs 127.0.0.1:P must fail closed before wiping"
        );
        assert!(effective_dir.join("CURRENT").exists());
        assert!(!effective_dir.join("ethrexdb.dat").exists());
    }

    // 0d3) Malformed existing JWT secret MUST fail closed BEFORE wiping legacy RocksDB!
    let bad_jwt = tmp.path().join("bad_jwt.hex");
    fs::write(&bad_jwt, "not-valid-hex").unwrap();
    let log0d3 = tmp.path().join("boot0d3_bad_jwt.log");
    let mut child0d3 = spawn_ethrex(&base_dir, &bad_jwt, &log0d3, &["--network", "mainnet"], &[]);
    let exit0d3 = wait_for_exit_bounded(&mut child0d3, &log0d3, Duration::from_secs(30));
    assert!(
        !exit0d3.success(),
        "malformed JWT secret must fail closed before wiping"
    );
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());

    // 0e) Native RocksDB `LOCK` held by an older separate OS process WITHOUT `.ethrex_datadir.lock`
    //     MUST block automatic transition and leave the legacy RocksDB database completely intact!
    let native_lock_path = effective_dir.join("LOCK");
    assert!(native_lock_path.exists());
    let lock_ready = tmp.path().join("native_lock.ready");
    let mut legacy_lock_holder = Command::new("python3")
        .args([
            "-c",
            "import fcntl, os, sys, time; \
             f = open(sys.argv[1], 'r+b'); \
             fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB); \
             open(sys.argv[2], 'w').write('locked'); \
             time.sleep(30)",
            native_lock_path.to_str().unwrap(),
            lock_ready.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn legacy RocksDB LOCK holder");
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while !lock_ready.exists() && Instant::now() < ready_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        lock_ready.exists(),
        "legacy LOCK holder did not acquire lock"
    );

    let log0e = tmp.path().join("boot0e_native_lock.log");
    let mut child0e = spawn_ethrex(&base_dir, &jwt_path, &log0e, &["--network", "mainnet"], &[]);
    let exit0e = wait_for_exit_bounded(&mut child0e, &log0e, Duration::from_secs(30));
    let _ = legacy_lock_holder.kill();
    let _ = legacy_lock_holder.wait();
    assert!(
        !exit0e.success(),
        "live older process holding native RocksDB LOCK without DatadirLock must block cutover wipe"
    );
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());
    assert_eq!(
        read_boot_failure_state(&effective_dir).consecutive_failures,
        0
    );

    // 0f) DatadirLock contention on a SNAP-ELIGIBLE legacy RocksDB datadir MUST fail closed!
    let snap_lock = DatadirLock::try_acquire(&effective_dir).unwrap();
    let log0f = tmp.path().join("boot0f_datadir_lock.log");
    let mut child0f = spawn_ethrex(&base_dir, &jwt_path, &log0f, &["--network", "mainnet"], &[]);
    let exit0f = wait_for_exit_bounded(&mut child0f, &log0f, Duration::from_secs(30));
    drop(snap_lock);
    assert!(
        !exit0f.success(),
        "held DatadirLock on snap-eligible legacy RocksDB dir must fail closed"
    );
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());
    assert_eq!(
        read_boot_failure_state(&effective_dir).consecutive_failures,
        0
    );

    // 1) Launch real `ethrex` binary with ZERO storage-backend/self-heal CLI or env overrides.
    let log1 = tmp.path().join("boot1.log");
    let mut child = spawn_ethrex(&base_dir, &jwt_path, &log1, &["--network", "mainnet"], &[]);
    let logs = wait_for_log_line(
        &mut child,
        &log1,
        "Global allocator:",
        Duration::from_secs(45),
    );
    assert!(
        logs.contains("Storage initialized and reconciled"),
        "expected storage initialization log:\n{logs}"
    );
    assert!(
        logs.contains("storage_backend=\"ethrexdb\"") || logs.contains("storage_backend=ethrexdb"),
        "expected ethrexdb backend in startup log:\n{logs}"
    );
    let exit = send_sigterm_and_wait(&mut child, Duration::from_secs(20));
    assert!(
        exit.success(),
        "expected clean SIGTERM exit, got {exit}.\nLogs:\n{}",
        fs::read_to_string(&log1).unwrap_or_default()
    );

    assert!(effective_dir.join("ethrexdb.dat").exists());
    assert!(!effective_dir.join("snap1_trie_scratch").exists());
    assert!(!effective_dir.join(TRANSITION_MARKER_FILENAME).exists());
    assert!(!effective_dir.join(BOOT_FAILURES_FILENAME).exists());
    let meta1 = read_storage_meta(&effective_dir).expect("storage meta after boot1");
    assert_eq!(meta1.backend, "ethrexdb");
    assert_eq!(meta1.data_epoch.as_deref(), Some(COMPILED_DATA_EPOCH));
    assert_eq!(meta1.sync_mode.as_deref(), Some("snap"));
    assert_eq!(meta1.chain_id, Some(1));
    assert!(meta1.genesis_hash.is_some());
    assert_eq!(fs::read(&jwt_path).unwrap(), jwt_bytes);
    assert_eq!(
        fs::read(effective_dir.join("node.key")).unwrap(),
        node_key_bytes
    );
    assert_eq!(
        fs::read(effective_dir.join("ethrex_2026-12-15.log")).unwrap(),
        b"preserved-app-log"
    );

    // 1b) Epoch bump via `ETHREX_DATA_EPOCH` cleanly resets and writes new epoch!
    let log1b = tmp.path().join("boot1b_epoch.log");
    let mut child1b = spawn_ethrex(
        &base_dir,
        &jwt_path,
        &log1b,
        &["--network", "mainnet"],
        &[("ETHREX_DATA_EPOCH", "ethrexdb-v6-default-2")],
    );
    wait_for_log_line(
        &mut child1b,
        &log1b,
        "Global allocator:",
        Duration::from_secs(45),
    );
    let exit1b = send_sigterm_and_wait(&mut child1b, Duration::from_secs(20));
    assert!(
        exit1b.success(),
        "expected clean SIGTERM exit after epoch bump, got {exit1b}.\nLogs:\n{}",
        fs::read_to_string(&log1b).unwrap_or_default()
    );
    let meta1b = read_storage_meta(&effective_dir).expect("storage meta after epoch bump");
    assert_eq!(meta1b.backend, "ethrexdb");
    assert_eq!(meta1b.data_epoch.as_deref(), Some("ethrexdb-v6-default-2"));
    assert_eq!(fs::read(&jwt_path).unwrap(), jwt_bytes);
    assert_eq!(
        fs::read(effective_dir.join("node.key")).unwrap(),
        node_key_bytes
    );

    // 2) Simulate interrupted mid-wipe versioned transition marker with VALID storage metadata
    //    first, so `ethrex export` MUST fail specifically due to the transition marker guard
    //    (not malformed metadata JSON!). Then corrupt metadata right before `child2` to also verify
    //    interrupted transition recovery tolerates truncated metadata.
    let mainnet_ghash = Network::mainnet().get_genesis().unwrap().get_block().hash();
    fs::write(
        effective_dir.join(TRANSITION_MARKER_FILENAME),
        format!(
            "{{\"version\":1,\"reset_kind\":\"mismatch\",\"target_backend\":\"ethrexdb\",\"target_chain_id\":1,\"target_genesis_hash\":\"{mainnet_ghash:#x}\",\"target_sync_mode\":\"snap\",\"reason\":\"simulated-sigkill\",\"started_unix\":1}}"
        ),
    )
    .unwrap();
    fs::write(effective_dir.join("000099.sst"), b"partial-sst").unwrap();
    fs::create_dir_all(effective_dir.join("snap1_flat_staging")).unwrap();
    fs::write(effective_dir.join("snap1_flat_staging/shard.bin"), b"part").unwrap();

    let export_out = tmp.path().join("export.rlp");
    let export_output = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .args([
            "--datadir",
            base_dir.to_str().unwrap(),
            "--network",
            "mainnet",
            "export",
            export_out.to_str().unwrap(),
        ])
        .output()
        .expect("run ethrex export");
    assert!(
        !export_output.status.success(),
        "ethrex export must refuse a datadir with an outstanding transition marker"
    );
    let export_diag = format!(
        "{}\n{}",
        String::from_utf8_lossy(&export_output.stdout),
        String::from_utf8_lossy(&export_output.stderr)
    );
    assert!(
        export_diag.contains(TRANSITION_MARKER_FILENAME)
            || export_diag.contains("interrupted storage transition"),
        "expected transition-marker diagnostic from ethrex export, got:\n{export_diag}"
    );
    assert!(effective_dir.join(TRANSITION_MARKER_FILENAME).exists());

    // Now also simulate truncated metadata alongside the transition marker before resuming.
    fs::write(effective_dir.join(STORAGE_META_FILENAME), b"{\"broken").unwrap();

    let log2 = tmp.path().join("boot2.log");
    let mut child2 = spawn_ethrex(&base_dir, &jwt_path, &log2, &["--network", "mainnet"], &[]);
    wait_for_log_line(
        &mut child2,
        &log2,
        "Global allocator:",
        Duration::from_secs(45),
    );
    let exit2 = send_sigterm_and_wait(&mut child2, Duration::from_secs(20));
    assert!(
        exit2.success(),
        "expected clean SIGTERM exit, got {exit2}.\nLogs:\n{}",
        fs::read_to_string(&log2).unwrap_or_default()
    );
    assert!(!effective_dir.join(TRANSITION_MARKER_FILENAME).exists());
    assert!(!effective_dir.join("000099.sst").exists());
    assert!(!effective_dir.join("snap1_flat_staging").exists());
    assert!(effective_dir.join("ethrexdb.dat").exists());
    assert_eq!(fs::read(&jwt_path).unwrap(), jwt_bytes);
    assert_eq!(
        fs::read(effective_dir.join("node.key")).unwrap(),
        node_key_bytes
    );

    // 3) Double-root corrupt ethrexdb.dat:
    //    3a) Opt-out (`ETHREX_AUTO_RESET_ON_CORRUPT=0`) MUST fail closed without wiping.
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .open(effective_dir.join("ethrexdb.dat"))
            .unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&[0u8; 8192]).unwrap();
        f.sync_all().unwrap();
    }
    let log3a = tmp.path().join("boot3a.log");
    let mut child3a = spawn_ethrex(
        &base_dir,
        &jwt_path,
        &log3a,
        &["--network", "mainnet"],
        &[("ETHREX_AUTO_RESET_ON_CORRUPT", "0")],
    );
    let exit3a = wait_for_exit_bounded(&mut child3a, &log3a, Duration::from_secs(30));
    assert!(
        !exit3a.success(),
        "ETHREX_AUTO_RESET_ON_CORRUPT=0 must fail closed on corrupt ethrexdb.dat"
    );
    assert!(effective_dir.join("ethrexdb.dat").exists());

    //    3b) Default zero-SSH snap mode (no env vars) MUST auto-heal and start cleanly!
    let log3b = tmp.path().join("boot3b.log");
    let mut child3b = spawn_ethrex(&base_dir, &jwt_path, &log3b, &["--network", "mainnet"], &[]);
    wait_for_log_line(
        &mut child3b,
        &log3b,
        "Global allocator:",
        Duration::from_secs(45),
    );
    let exit3b = send_sigterm_and_wait(&mut child3b, Duration::from_secs(20));
    assert!(
        exit3b.success(),
        "expected clean SIGTERM exit, got {exit3b}.\nLogs:\n{}",
        fs::read_to_string(&log3b).unwrap_or_default()
    );
    assert!(effective_dir.join("ethrexdb.dat").exists());
    assert!(!effective_dir.join(TRANSITION_MARKER_FILENAME).exists());
    assert_eq!(fs::read(&jwt_path).unwrap(), jwt_bytes);
    assert_eq!(
        fs::read(effective_dir.join("node.key")).unwrap(),
        node_key_bytes
    );
}

#[tokio::test]
async fn subprocess_syncmode_full_preserves_rocksdb_and_protected_errors_never_wipe() {
    let tmp = temp_test_dir("full_and_protected");
    let base_dir = tmp.path().join("data");
    let effective_dir = base_dir.join("mainnet");
    fs::create_dir_all(&effective_dir).unwrap();

    let jwt_path = effective_dir.join("jwt.hex");
    let jwt_bytes = write_test_jwt(&jwt_path);

    // Seed a real legacy RocksDB Mainnet database (no ethrex_storage_meta.json).
    let mainnet_genesis = Network::mainnet().get_genesis().unwrap();
    {
        let mut store = Store::new(&effective_dir, EngineType::RocksDB).unwrap();
        store.add_initial_state(mainnet_genesis).await.unwrap();
        store.flush_all_cfs().unwrap();
    }

    // 1) `--syncmode full` without `--storage-backend` MUST auto-detect and open RocksDB safely.
    let log_full = tmp.path().join("full.log");
    let mut full_child = spawn_ethrex(
        &base_dir,
        &jwt_path,
        &log_full,
        &["--network", "mainnet", "--syncmode", "full"],
        &[],
    );
    let full_logs = wait_for_log_line(
        &mut full_child,
        &log_full,
        "Global allocator:",
        Duration::from_secs(45),
    );
    assert!(
        full_logs.contains("Storage initialized and reconciled"),
        "expected storage initialization log:\n{full_logs}"
    );
    assert!(
        full_logs.contains("storage_backend=\"rocksdb\"")
            || full_logs.contains("storage_backend=rocksdb"),
        "expected rocksdb backend in --syncmode full log:\n{full_logs}"
    );
    let full_exit = send_sigterm_and_wait(&mut full_child, Duration::from_secs(20));
    assert!(
        full_exit.success(),
        "expected clean SIGTERM exit, got {full_exit}.\nLogs:\n{}",
        fs::read_to_string(&log_full).unwrap_or_default()
    );
    assert!(!effective_dir.join("ethrexdb.dat").exists());
    assert!(effective_dir.join("CURRENT").exists());
    let meta_full = read_storage_meta(&effective_dir).expect("storage meta after full boot");
    assert_eq!(meta_full.backend, "rocksdb");
    assert_eq!(meta_full.data_epoch, None);
    assert_eq!(meta_full.sync_mode.as_deref(), Some("full"));
    assert_eq!(meta_full.chain_id, Some(1));
    assert_eq!(fs::read(&jwt_path).unwrap(), jwt_bytes);

    // 1b) Once stamped `sync_mode: "full"`, a subsequent accidental default `--syncmode snap`
    //     boot MUST fail closed and NEVER wipe the full-sync RocksDB database!
    let log_full_guard = tmp.path().join("full_guard.log");
    let mut full_guard_child = spawn_ethrex(
        &base_dir,
        &jwt_path,
        &log_full_guard,
        &["--network", "mainnet"],
        &[],
    );
    let full_guard_exit = wait_for_exit_bounded(
        &mut full_guard_child,
        &log_full_guard,
        Duration::from_secs(30),
    );
    assert!(
        !full_guard_exit.success(),
        "default snap boot must refuse to wipe a datadir stamped sync_mode=full"
    );
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());
    assert_eq!(
        read_boot_failure_state(&effective_dir).consecutive_failures,
        0
    );

    // 2) Protected error: DatadirLock held by another process -> fails closed, zero wipe, 0 boot failures.
    let held_lock = DatadirLock::try_acquire(&effective_dir).unwrap();
    let log_locked = tmp.path().join("locked.log");
    let mut locked_child = spawn_ethrex(
        &base_dir,
        &jwt_path,
        &log_locked,
        &["--network", "mainnet"],
        &[],
    );
    let locked_exit =
        wait_for_exit_bounded(&mut locked_child, &log_locked, Duration::from_secs(30));
    assert!(!locked_exit.success(), "held DatadirLock must fail closed");
    assert!(effective_dir.join("CURRENT").exists());
    assert!(!effective_dir.join("ethrexdb.dat").exists());
    assert_eq!(
        read_boot_failure_state(&effective_dir).consecutive_failures,
        0
    );
    drop(held_lock);

    // 3) Protected error: Wrong network pointing at a Mainnet database (`base_dir/sepolia` holds
    //    a real Mainnet RocksDB DB, launched with `--network sepolia`) -> fails closed even under
    //    default snap cutover, wipes ZERO files, and leaves boot failures at 0!
    let wrong_net_base = tmp.path().join("wrong_net_data");
    let wrong_net_dir = wrong_net_base.join("sepolia");
    fs::create_dir_all(&wrong_net_dir).unwrap();
    {
        let mut store = Store::new(&wrong_net_dir, EngineType::RocksDB).unwrap();
        store
            .add_initial_state(Network::mainnet().get_genesis().unwrap())
            .await
            .unwrap();
        store.flush_all_cfs().unwrap();
    }

    let log_wrong_net = tmp.path().join("wrong_net.log");
    let mut wrong_net_child = spawn_ethrex(
        &wrong_net_base,
        &jwt_path,
        &log_wrong_net,
        &["--network", "sepolia"],
        &[],
    );
    let wrong_net_exit = wait_for_exit_bounded(
        &mut wrong_net_child,
        &log_wrong_net,
        Duration::from_secs(30),
    );
    assert!(
        !wrong_net_exit.success(),
        "wrong network must fail closed without wiping"
    );
    assert!(wrong_net_dir.join("CURRENT").exists());
    assert!(!wrong_net_dir.join("ethrexdb.dat").exists());
    assert_eq!(
        read_boot_failure_state(&wrong_net_dir).consecutive_failures,
        0
    );
}
