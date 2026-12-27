//! End-to-end real-subprocess verification for Wave A Stage 2c (`--storage-backend ethrexdb-pure`
//! and `[storage] backend = "ethrexdb-pure"` in `ethrex.toml`).
//!
//! Spawns the real compiled `ethrex` binary (`CARGO_BIN_EXE_ethrex`) and proves:
//! 1. Fresh datadir selected purely via `--config ethrex.toml` (`[storage] backend = "ethrexdb-pure"`)
//!    without any CLI `--storage-backend` flag creates `ethrexdb.dat`, `ethrexdb.code`, and
//!    `chain_history/` with ZERO RocksDB files.
//! 2. `ethrex import` with `--storage-backend ethrexdb-pure` imports real transaction-bearing
//!    blocks (including block 4 with 1,680 transactions and receipts) through an authoritative
//!    final durability barrier while creating ZERO RocksDB files.
//! 3. Live `ethrex` serves `eth_chainId`, `eth_blockNumber`, `eth_getBlockByNumber`,
//!    `eth_getBlockReceipts`, and `eth_getTransactionReceipt` over HTTP JSON-RPC.
//! 4. Clean `SIGTERM` exits 0 with `backend="ethrexdb-pure"` and `store_shutdown_ok=true` logged,
//!    and `ethrex doctor` (both `--json` and human) passes with `crc=full` while leaving every
//!    file's contents, sizes, and mtimes 100% immutable.
//! 5. Abrupt `SIGKILL` (`signal == Some(9)`) recovers cleanly on restart (omitting
//!    `--storage-backend` under `--syncmode full` to prove auto-detection), preserves exact latest
//!    block height, hash, transactions, and all 1,680 receipts bit-identically, exports
//!    byte-identical RLP blocks, and leaves ZERO RocksDB files anywhere in the datadir tree.
//! 6. Standalone `ethrex --datadir <A> removedb --force` (without `--config`) removes ONLY `<A>`
//!    and leaves an independent datadir `<B>` completely untouched.

#![forbid(unsafe_code)]
#![cfg(all(unix, target_os = "linux", feature = "ethrexdb", not(feature = "l2")))]

use ethrex::decode::chain_file;
use ethrex_rlp::encode::RLPEncode as _;
use ethrex_storage::CHAIN_HISTORY_SUBDIR;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime},
};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already taken")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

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

struct IsolatedEnv {
    home: PathBuf,
    xdg_data_home: PathBuf,
}

fn configure_isolated_env(cmd: &mut Command, env: &IsolatedEnv, cwd: &Path) {
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    if let Some(bt) = std::env::var_os("RUST_BACKTRACE") {
        cmd.env("RUST_BACKTRACE", bt);
    }
    cmd.current_dir(cwd)
        .env("HOME", &env.home)
        .env("XDG_DATA_HOME", &env.xdg_data_home)
        .env("TMPDIR", cwd)
        .env("ETHREXDB_CACHE_BYTES", "67108864");
}

struct SubcommandOutput {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

fn run_ethrex_subcommand_bounded(
    tmp_dir: &Path,
    env: &IsolatedEnv,
    tag: &str,
    args: &[&str],
    timeout: Duration,
) -> SubcommandOutput {
    let stdout_path = tmp_dir.join(format!("{tag}.stdout"));
    let stderr_path = tmp_dir.join(format!("{tag}.stderr"));
    let stdout_f = File::create(&stdout_path).expect("create stdout file");
    let stderr_f = File::create(&stderr_path).expect("create stderr file");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ethrex"));
    configure_isolated_env(&mut cmd, env, tmp_dir);
    cmd.args(args)
        .stdout(Stdio::from(stdout_f))
        .stderr(Stdio::from(stderr_f));

    let mut guard = ChildGuard::new(cmd.spawn().expect("spawn ethrex subcommand"));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(exit) = guard.as_mut().try_wait().expect("try_wait subcommand") {
            guard.disarm();
            break exit;
        }
        if Instant::now() >= deadline {
            drop(guard);
            let out = fs::read_to_string(&stdout_path).unwrap_or_default();
            let err = fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!(
                "subcommand {tag} ({args:?}) timed out after {timeout:?}.\nstdout:\n{out}\nstderr:\n{err}"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    SubcommandOutput {
        status,
        stdout: fs::read_to_string(&stdout_path).unwrap_or_default(),
        stderr: fs::read_to_string(&stderr_path).unwrap_or_default(),
    }
}

fn spawn_ethrex_node(
    env: &IsolatedEnv,
    base_datadir: &Path,
    jwt_path: &Path,
    log_path: &Path,
    http_port: u16,
    authrpc_port: u16,
    extra_args: &[&str],
) -> ChildGuard {
    let stdout = File::create(log_path).expect("create log file");
    let stderr = stdout.try_clone().expect("clone log file");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ethrex"));
    configure_isolated_env(&mut cmd, env, log_path.parent().unwrap_or(base_datadir));
    cmd.args([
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

    ChildGuard::new(cmd.spawn().expect("spawn ethrex binary"))
}

fn json_rpc_call(
    port: u16,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    })
    .to_string();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;

    let req = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|e| e.to_string())?;

    let (headers, payload) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("malformed HTTP response: {response:?}"))?;
    if !headers.starts_with("HTTP/1.1 200") && !headers.starts_with("HTTP/1.0 200") {
        return Err(format!("non-200 HTTP response: {headers}\n{payload}"));
    }
    let parsed: serde_json::Value =
        serde_json::from_str(payload.trim()).map_err(|e| format!("bad JSON ({e}): {payload}"))?;
    if let Some(err) = parsed.get("error") {
        return Err(format!("JSON-RPC error: {err}"));
    }
    parsed
        .get("result")
        .cloned()
        .ok_or_else(|| format!("missing result in response: {parsed}"))
}

fn wait_for_rpc_ready(
    child: &mut ChildGuard,
    http_port: u16,
    log_path: &Path,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(val) = json_rpc_call(http_port, "eth_chainId", serde_json::json!([]))
            && let Some(hex) = val.as_str()
        {
            return hex.to_string();
        }
        if let Some(status) = child.as_mut().try_wait().expect("try_wait") {
            child.disarm();
            let logs = fs::read_to_string(log_path).unwrap_or_default();
            panic!(
                "ethrex exited prematurely with {status} before HTTP JSON-RPC became ready.\nLogs:\n{logs}"
            );
        }
        if Instant::now() >= deadline {
            let logs = fs::read_to_string(log_path).unwrap_or_default();
            panic!("timed out after {timeout:?} waiting for HTTP JSON-RPC.\nLogs:\n{logs}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn send_signal_and_wait(
    child: &mut ChildGuard,
    signal: &str,
    log_path: &Path,
    timeout: Duration,
) -> ExitStatus {
    let pid = child.as_mut().id().to_string();
    let status = Command::new("kill")
        .args([signal, &pid])
        .status()
        .expect("invoke kill");
    assert!(status.success(), "kill {signal} failed for pid {pid}");

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(exit) = child.as_mut().try_wait().expect("try_wait") {
            child.disarm();
            return exit;
        }
        if Instant::now() >= deadline {
            let logs = fs::read_to_string(log_path).unwrap_or_default();
            panic!("ethrex did not exit within {timeout:?} after {signal}.\nLogs:\n{logs}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Fully independent RocksDB artifact filename recognizer (intentionally does NOT call
/// production `ethrex_storage::is_rocksdb_artifact_filename` so a regression in production's
/// classifier can never silently mask a leaked RocksDB file in this E2E test!).
fn is_rocksdb_artifact_independent(name: &str) -> bool {
    let is_numeric_stem = |suffix: &str| {
        name.strip_suffix(suffix)
            .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
    };
    matches!(name, "CURRENT" | "CURRENT.dbtmp" | "IDENTITY" | "LOG")
        || name
            .strip_prefix("LOG.old.")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        || name
            .strip_prefix("MANIFEST-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        || name
            .strip_prefix("OPTIONS-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        || is_numeric_stem(".sst")
        || is_numeric_stem(".ldb")
        || is_numeric_stem(".log")
        || is_numeric_stem(".blob")
        || is_numeric_stem(".dbtmp")
}

#[test]
fn independent_rocksdb_artifact_scanner_self_test() {
    for positive in [
        "CURRENT",
        "CURRENT.dbtmp",
        "IDENTITY",
        "LOG",
        "LOG.old.12345",
        "MANIFEST-000001",
        "OPTIONS-000007",
        "000042.sst",
        "000042.ldb",
        "000042.log",
        "000042.blob",
        "000042.dbtmp",
    ] {
        assert!(
            is_rocksdb_artifact_independent(positive),
            "expected RocksDB artifact '{positive}' to be matched"
        );
    }
    for negative in [
        "ethrexdb.dat",
        "ethrexdb.code",
        "chain_history",
        "manifest.bin",
        "wal-000000.log",
        "seg-000000.dat",
        "metadata.json",
        "LOCK",
        "LOG.old.backup",
        "ethrex_node.log",
        "jwt.hex",
    ] {
        assert!(
            !is_rocksdb_artifact_independent(negative),
            "expected non-RocksDB artifact '{negative}' NOT to be matched"
        );
    }
}

fn collect_rocksdb_files_recursive_strict(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in
        fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {} failed: {e}", dir.display()))
    {
        let entry = entry.unwrap_or_else(|e| panic!("dir entry in {} failed: {e}", dir.display()));
        let path = entry.path();
        let ft = entry
            .file_type()
            .unwrap_or_else(|e| panic!("file_type {} failed: {e}", path.display()));
        if let Some(name) = entry.file_name().to_str()
            && is_rocksdb_artifact_independent(name)
        {
            out.push(path.clone());
        }
        if ft.is_dir() {
            collect_rocksdb_files_recursive_strict(&path, out);
        }
    }
}

fn assert_zero_rocksdb_files(root: &Path, phase: &str) {
    let mut found = Vec::new();
    collect_rocksdb_files_recursive_strict(root, &mut found);
    assert!(
        found.is_empty(),
        "phase '{phase}': found unexpected RocksDB artifacts in pure-Rust datadir: {found:?}"
    );
}

fn assert_pure_rust_artifacts_present(effective_datadir: &Path, phase: &str) {
    assert!(
        effective_datadir.join("ethrexdb.dat").is_file(),
        "phase '{phase}': missing ethrexdb.dat in {}",
        effective_datadir.display()
    );
    assert!(
        effective_datadir.join("ethrexdb.code").is_file(),
        "phase '{phase}': missing ethrexdb.code in {}",
        effective_datadir.display()
    );
    let ch = effective_datadir.join(CHAIN_HISTORY_SUBDIR);
    assert!(
        ch.is_dir(),
        "phase '{phase}': missing {CHAIN_HISTORY_SUBDIR}/ in {}",
        effective_datadir.display()
    );
    for required in ["format.id", "manifest.bin", "durable.bin"] {
        assert!(
            ch.join(required).is_file(),
            "phase '{phase}': missing {CHAIN_HISTORY_SUBDIR}/{required} in {}",
            effective_datadir.display()
        );
    }
}

/// Captures a complete recursive snapshot `(rel_path -> (size, mtime, bytes))` of every file
/// under `root` to prove `ethrex doctor` performs zero filesystem mutations.
fn snapshot_dir_tree(root: &Path) -> BTreeMap<PathBuf, (u64, SystemTime, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (u64, SystemTime, Vec<u8>)>) {
        for entry in fs::read_dir(dir).expect("read_dir for snapshot") {
            let entry = entry.expect("dir entry for snapshot");
            let path = entry.path();
            let ft = entry.file_type().expect("file_type for snapshot");
            if ft.is_dir() {
                walk(base, &path, out);
            } else {
                let meta = fs::symlink_metadata(&path).expect("symlink_metadata for snapshot");
                let rel = path.strip_prefix(base).expect("strip_prefix").to_path_buf();
                let bytes = if ft.is_file() {
                    fs::read(&path).expect("read file for snapshot")
                } else {
                    Vec::new()
                };
                out.insert(rel, (meta.len(), meta.modified().expect("mtime"), bytes));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn ethrex_pure_rust_backend_e2e_toml_import_txs_rpc_sigterm_sigkill_doctor_export_removedb() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let isolated_env = IsolatedEnv {
        home: tmp.path().join("home"),
        xdg_data_home: tmp.path().join("xdg_data"),
    };
    let base_datadir = tmp.path().join("datadir");
    let toml_fresh_datadir = tmp.path().join("datadir_toml_fresh");
    let jwt_path = tmp.path().join("jwt.hex");
    let config_path = tmp.path().join("ethrex.toml");
    let export_path = tmp.path().join("exported.rlp");
    fs::create_dir_all(&isolated_env.home).expect("create isolated home");
    fs::create_dir_all(&isolated_env.xdg_data_home).expect("create isolated xdg");
    fs::create_dir_all(&base_datadir).expect("create base datadir");
    fs::create_dir_all(&toml_fresh_datadir).expect("create fresh toml datadir");
    fs::write(&jwt_path, "0x".to_string() + &"ab".repeat(32)).expect("write jwt");

    // Slice blocks 1..=4 from the repo's real fixture (`perf-ci.json` + `l2-loadtest.rlp`):
    // blocks 1..=3 are empty and block 4 carries 1,680 real transactions & receipts!
    let root = workspace_root();
    let genesis_path = root.join("fixtures/genesis/perf-ci.json");
    let all_blocks = chain_file(
        File::open(root.join("fixtures/blockchain/l2-loadtest.rlp")).expect("open chain fixture"),
    )
    .expect("decode chain fixture");
    assert!(all_blocks.len() >= 4, "expected at least 4 fixture blocks");
    let chunk1 = &all_blocks[..3];
    let chunk2 = &all_blocks[3..4];
    let tx_bearing_block = &chunk2[0];
    let expected_tx_count = tx_bearing_block.body.transactions.len();
    assert_eq!(
        expected_tx_count, 1680,
        "block 4 must contain exactly 1,680 transactions to verify receipt & tx persistence"
    );
    let expected_head_num = tx_bearing_block.header.number;
    let expected_head_hash = format!("{:#x}", tx_bearing_block.hash());
    let first_tx_hash = format!(
        "{:#x}",
        tx_bearing_block.body.transactions[0].hash(&ethrex_crypto::NativeCrypto)
    );

    let chunk1_rlp = tmp.path().join("chunk1.rlp");
    let chunk2_rlp = tmp.path().join("chunk2.rlp");
    for (p, slice) in [(&chunk1_rlp, chunk1), (&chunk2_rlp, chunk2)] {
        let mut f = File::create(p).expect("create rlp slice");
        for block in slice {
            f.write_all(&block.encode_to_vec())
                .expect("write block rlp");
        }
        f.sync_all().expect("sync rlp slice");
    }

    let network = ethrex_config::networks::Network::GenesisPath(genesis_path.clone());
    let genesis = network.get_genesis().expect("load genesis");
    let expected_chain_id_hex = format!("{:#x}", genesis.config.chain_id);
    let effective_datadir = ethrex::cli::compute_effective_datadir_with_genesis(
        &base_datadir,
        &network,
        &genesis,
        false,
    );
    let effective_toml_datadir = ethrex::cli::compute_effective_datadir_with_genesis(
        &toml_fresh_datadir,
        &network,
        &genesis,
        false,
    );

    // 1) Prove `--config ethrex.toml` (`[storage] backend = "ethrexdb-pure"`) works on a
    //    BRAND-NEW FRESH datadir with NO `--storage-backend` CLI flag!
    fs::write(&config_path, "[storage]\nbackend = \"ethrexdb-pure\"\n").expect("write ethrex.toml");
    let ports_toml = reserve_distinct_ports(2);
    let log_toml = tmp.path().join("run_toml_fresh.log");
    let mut child_toml = spawn_ethrex_node(
        &isolated_env,
        &toml_fresh_datadir,
        &jwt_path,
        &log_toml,
        ports_toml[0],
        ports_toml[1],
        &[
            "--config",
            config_path.to_str().unwrap(),
            "--network",
            genesis_path.to_str().unwrap(),
            "--syncmode",
            "full",
        ],
    );
    let cid_toml = wait_for_rpc_ready(
        &mut child_toml,
        ports_toml[0],
        &log_toml,
        Duration::from_secs(30),
    );
    assert_eq!(cid_toml, expected_chain_id_hex);
    let exit_toml =
        send_signal_and_wait(&mut child_toml, "-TERM", &log_toml, Duration::from_secs(30));
    assert!(
        exit_toml.success(),
        "fresh TOML SIGTERM failed: {exit_toml}"
    );
    let toml_logs = fs::read_to_string(&log_toml).unwrap_or_default();
    assert!(
        toml_logs.contains("backend=\"ethrexdb-pure\"")
            && toml_logs.contains("store_shutdown_ok=true"),
        "expected pure-Rust shutdown summary in TOML logs:\n{toml_logs}"
    );
    assert_pure_rust_artifacts_present(&effective_toml_datadir, "fresh-toml");
    assert_zero_rocksdb_files(&toml_fresh_datadir, "fresh-toml");

    // 2) Import blocks 1..=3 via CLI `--storage-backend ethrexdb-pure`, then append block 4
    //    (1,680 real transactions + receipts!), verifying durability barrier & zero RocksDB files.
    for (tag, rlp_path) in [("import1", &chunk1_rlp), ("import2", &chunk2_rlp)] {
        let out = run_ethrex_subcommand_bounded(
            tmp.path(),
            &isolated_env,
            tag,
            &[
                "--datadir",
                base_datadir.to_str().unwrap(),
                "--network",
                genesis_path.to_str().unwrap(),
                "--storage-backend",
                "ethrexdb-pure",
                "import",
                rlp_path.to_str().unwrap(),
            ],
            Duration::from_secs(60),
        );
        assert!(
            out.status.success(),
            "ethrex {tag} failed ({}):\nstdout:\n{}\nstderr:\n{}",
            out.status,
            out.stdout,
            out.stderr,
        );
    }
    assert_pure_rust_artifacts_present(&effective_datadir, "after-import-4-blocks");
    assert_zero_rocksdb_files(&base_datadir, "after-import-4-blocks");

    // 3) Boot node, verify block 4, all 1,680 transactions & receipts over JSON-RPC, then SIGTERM.
    let ports1 = reserve_distinct_ports(2);
    let log1 = tmp.path().join("run1_sigterm.log");
    let mut child1 = spawn_ethrex_node(
        &isolated_env,
        &base_datadir,
        &jwt_path,
        &log1,
        ports1[0],
        ports1[1],
        &[
            "--network",
            genesis_path.to_str().unwrap(),
            "--syncmode",
            "full",
            "--storage-backend",
            "ethrexdb-pure",
        ],
    );
    assert_eq!(
        wait_for_rpc_ready(&mut child1, ports1[0], &log1, Duration::from_secs(30)),
        expected_chain_id_hex
    );
    assert_eq!(
        json_rpc_call(ports1[0], "eth_blockNumber", serde_json::json!([]))
            .expect("eth_blockNumber")
            .as_str(),
        Some(format!("{expected_head_num:#x}").as_str())
    );
    let head_block = json_rpc_call(
        ports1[0],
        "eth_getBlockByNumber",
        serde_json::json!([format!("{expected_head_num:#x}"), false]),
    )
    .expect("eth_getBlockByNumber");
    assert_eq!(
        head_block["hash"].as_str(),
        Some(expected_head_hash.as_str())
    );
    assert_eq!(
        head_block["transactions"].as_array().map(Vec::len),
        Some(expected_tx_count),
        "block 4 tx count mismatch over JSON-RPC"
    );
    let receipts = json_rpc_call(
        ports1[0],
        "eth_getBlockReceipts",
        serde_json::json!([format!("{expected_head_num:#x}")]),
    )
    .expect("eth_getBlockReceipts");
    let receipts_arr = receipts.as_array().expect("receipts array");
    assert_eq!(
        receipts_arr.len(),
        expected_tx_count,
        "block 4 receipt count mismatch over JSON-RPC"
    );
    assert_eq!(
        receipts_arr[0]["transactionHash"].as_str(),
        Some(first_tx_hash.as_str())
    );
    assert_eq!(
        receipts_arr[0]["blockHash"].as_str(),
        Some(expected_head_hash.as_str())
    );
    let single_receipt = json_rpc_call(
        ports1[0],
        "eth_getTransactionReceipt",
        serde_json::json!([&first_tx_hash]),
    )
    .expect("eth_getTransactionReceipt");
    assert_eq!(single_receipt, receipts_arr[0]);

    let exit1 = send_signal_and_wait(&mut child1, "-TERM", &log1, Duration::from_secs(30));
    assert!(exit1.success(), "clean SIGTERM failed ({exit1})");
    let log1_txt = fs::read_to_string(&log1).unwrap_or_default();
    assert!(
        log1_txt.contains("backend=\"ethrexdb-pure\"")
            && log1_txt.contains("store_shutdown_ok=true"),
        "expected pure-Rust shutdown log:\n{log1_txt}"
    );
    assert_zero_rocksdb_files(&base_datadir, "after-sigterm");

    // 4) Run `ethrex doctor` (`--json` + human) and PROVE strict zero-mutation immutability!
    let snap_before_doctor = snapshot_dir_tree(&base_datadir);
    let doc_json_out = run_ethrex_subcommand_bounded(
        tmp.path(),
        &isolated_env,
        "doctor_json",
        &[
            "--datadir",
            base_datadir.to_str().unwrap(),
            "--network",
            genesis_path.to_str().unwrap(),
            "--syncmode",
            "full",
            "--storage-backend",
            "ethrexdb-pure",
            "doctor",
            "--json",
        ],
        Duration::from_secs(30),
    );
    assert!(
        doc_json_out.status.success(),
        "ethrex doctor --json failed ({}):\nstdout:\n{}\nstderr:\n{}",
        doc_json_out.status,
        doc_json_out.stdout,
        doc_json_out.stderr,
    );
    let doc_json: serde_json::Value =
        serde_json::from_str(&doc_json_out.stdout).expect("parse doctor JSON");
    assert_eq!(doc_json["healthy"].as_bool(), Some(true));
    assert!(
        doc_json["datadir"]["artifacts"]
            .as_array()
            .expect("artifacts")
            .iter()
            .any(|a| a["name"].as_str() == Some(CHAIN_HISTORY_SUBDIR)
                && a["exists"].as_bool() == Some(true))
    );
    let doc_human_out = run_ethrex_subcommand_bounded(
        tmp.path(),
        &isolated_env,
        "doctor_human",
        &[
            "--datadir",
            base_datadir.to_str().unwrap(),
            "--network",
            genesis_path.to_str().unwrap(),
            "--syncmode",
            "full",
            "doctor",
        ],
        Duration::from_secs(30),
    );
    assert!(
        doc_human_out.status.success(),
        "ethrex doctor human failed ({}):\nstdout:\n{}\nstderr:\n{}",
        doc_human_out.status,
        doc_human_out.stdout,
        doc_human_out.stderr,
    );
    assert!(
        doc_human_out
            .stdout
            .contains("pure-Rust chain_history/: ok")
            && doc_human_out.stdout.contains("crc=full"),
        "expected full-CRC pure-Rust health in doctor output:\n{}",
        doc_human_out.stdout
    );
    assert!(
        doc_human_out
            .stdout
            .contains("storage.backend (effective): ethrexdb-pure"),
        "expected auto-detected ethrexdb-pure in doctor output:\n{}",
        doc_human_out.stdout
    );
    let snap_after_doctor = snapshot_dir_tree(&base_datadir);
    assert_eq!(
        snap_before_doctor, snap_after_doctor,
        "ethrex doctor MUST be strictly read-only (zero file/size/mtime/content mutations)"
    );

    // 5) Boot node and kill abruptly with `SIGKILL` (`signal == Some(9)`), then restart OMITTING
    //    `--storage-backend` under `--syncmode full` to prove crash recovery + auto-detection!
    let ports2 = reserve_distinct_ports(2);
    let log2 = tmp.path().join("run2_sigkill.log");
    let mut child2 = spawn_ethrex_node(
        &isolated_env,
        &base_datadir,
        &jwt_path,
        &log2,
        ports2[0],
        ports2[1],
        &[
            "--config",
            config_path.to_str().unwrap(),
            "--network",
            genesis_path.to_str().unwrap(),
            "--syncmode",
            "full",
        ],
    );
    assert_eq!(
        wait_for_rpc_ready(&mut child2, ports2[0], &log2, Duration::from_secs(30)),
        expected_chain_id_hex
    );
    let exit2 = send_signal_and_wait(&mut child2, "-KILL", &log2, Duration::from_secs(15));
    assert_eq!(
        exit2.signal(),
        Some(9),
        "expected SIGKILL termination signal 9, got {exit2:?}"
    );
    assert_zero_rocksdb_files(&base_datadir, "after-sigkill");

    let ports3 = reserve_distinct_ports(2);
    let log3 = tmp.path().join("run3_post_sigkill.log");
    let mut child3 = spawn_ethrex_node(
        &isolated_env,
        &base_datadir,
        &jwt_path,
        &log3,
        ports3[0],
        ports3[1],
        &[
            "--network",
            genesis_path.to_str().unwrap(),
            "--syncmode",
            "full",
        ],
    );
    assert_eq!(
        wait_for_rpc_ready(&mut child3, ports3[0], &log3, Duration::from_secs(30)),
        expected_chain_id_hex
    );
    assert_eq!(
        json_rpc_call(ports3[0], "eth_blockNumber", serde_json::json!([]))
            .expect("eth_blockNumber after SIGKILL")
            .as_str(),
        Some(format!("{expected_head_num:#x}").as_str()),
        "latest canonical height must survive SIGKILL"
    );
    let head_block3 = json_rpc_call(
        ports3[0],
        "eth_getBlockByNumber",
        serde_json::json!([format!("{expected_head_num:#x}"), false]),
    )
    .expect("eth_getBlockByNumber after SIGKILL");
    assert_eq!(head_block3, head_block);
    let receipts3 = json_rpc_call(
        ports3[0],
        "eth_getBlockReceipts",
        serde_json::json!([format!("{expected_head_num:#x}")]),
    )
    .expect("eth_getBlockReceipts after SIGKILL");
    assert_eq!(
        receipts3, receipts,
        "all 1,680 block-4 receipts must survive SIGKILL recovery bit-identically"
    );
    let exit3 = send_signal_and_wait(&mut child3, "-TERM", &log3, Duration::from_secs(30));
    assert!(
        exit3.success(),
        "clean SIGTERM after SIGKILL failed ({exit3})"
    );

    // 6) Verify `ethrex export` auto-detects `ethrexdb-pure` and exports byte-identical blocks!
    let export_out = run_ethrex_subcommand_bounded(
        tmp.path(),
        &isolated_env,
        "export",
        &[
            "--datadir",
            base_datadir.to_str().unwrap(),
            "--network",
            genesis_path.to_str().unwrap(),
            "export",
            export_path.to_str().unwrap(),
        ],
        Duration::from_secs(30),
    );
    assert!(
        export_out.status.success(),
        "ethrex export failed ({}):\nstdout:\n{}\nstderr:\n{}",
        export_out.status,
        export_out.stdout,
        export_out.stderr,
    );
    let exported_raw = fs::read(&export_path).expect("read exported.rlp");
    let mut expected_raw = genesis.get_block().encode_to_vec();
    expected_raw.extend_from_slice(&fs::read(&chunk1_rlp).expect("read chunk1.rlp"));
    expected_raw.extend_from_slice(&fs::read(&chunk2_rlp).expect("read chunk2.rlp"));
    assert_eq!(
        exported_raw, expected_raw,
        "exported.rlp raw bytes must match genesis + chunk1.rlp + chunk2.rlp byte-for-byte"
    );
    assert_pure_rust_artifacts_present(&effective_datadir, "final");
    assert_zero_rocksdb_files(&base_datadir, "final");

    // 7) P0 #2 / Pass 2 P1 #10 regression: populate the isolated platform DEFAULT datadir
    //    (`$XDG_DATA_HOME/ethrex`) as protected fixture B, then run standalone
    //    `ethrex --datadir <A> removedb --force` (WITHOUT `--config`) and prove ONLY `<A>`
    //    (`toml_fresh_datadir`) is removed while the isolated platform default datadir B is
    //    100% untouched!
    let isolated_default_datadir = isolated_env.xdg_data_home.join("ethrex");
    let populate_default_out = run_ethrex_subcommand_bounded(
        tmp.path(),
        &isolated_env,
        "import_default_b",
        &[
            "--network",
            genesis_path.to_str().unwrap(),
            "--storage-backend",
            "ethrexdb-pure",
            "import",
            chunk1_rlp.to_str().unwrap(),
        ],
        Duration::from_secs(60),
    );
    assert!(
        populate_default_out.status.success(),
        "populating isolated default datadir failed ({}):\nstdout:\n{}\nstderr:\n{}",
        populate_default_out.status,
        populate_default_out.stdout,
        populate_default_out.stderr,
    );
    let snap_default_before = snapshot_dir_tree(&isolated_default_datadir);
    let rm_out = run_ethrex_subcommand_bounded(
        tmp.path(),
        &isolated_env,
        "removedb_global",
        &[
            "--datadir",
            toml_fresh_datadir.to_str().unwrap(),
            "--network",
            genesis_path.to_str().unwrap(),
            "removedb",
            "--force",
        ],
        Duration::from_secs(30),
    );
    assert!(
        rm_out.status.success(),
        "standalone removedb failed ({}):\nstdout:\n{}\nstderr:\n{}",
        rm_out.status,
        rm_out.stdout,
        rm_out.stderr,
    );
    assert!(
        !effective_toml_datadir.join("ethrexdb.dat").exists()
            && !effective_toml_datadir.join(CHAIN_HISTORY_SUBDIR).exists(),
        "removedb must delete targeted datadir A"
    );
    assert_eq!(
        snap_default_before,
        snapshot_dir_tree(&isolated_default_datadir),
        "standalone removedb targeting A must NOT touch the isolated platform default datadir B"
    );
}
