//! What the real `ethrex` binary does with a datadir that it must not simply open: the database of
//! an archive node without its archive, and a snapshot restore that is not finished.

#![cfg(all(unix, feature = "archive", feature = "ethrexdb", not(feature = "l2")))]

use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ethrex_archive::RocksDbArchiveStore;
use ethrex_common::{
    H256,
    types::{Block, BlockHeader},
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    ArchiveBackend, DATADIR_LOCK_FILENAME, EngineType, SNAPSHOT_SYNC_DIR,
    SNAPSHOT_SYNC_JOURNAL_FILE, Store, has_archive_read_only,
};

/// Longer than any of these runs takes, unless a node starts that should have refused to.
const DEADLINE: Duration = Duration::from_secs(90);

/// Where the data of the test network is in a data directory.
const NETWORK_DIR: &str = "chain-1729";

/// How a run ended, and all it printed.
struct Output {
    status: ExitStatus,
    text: String,
}

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    path.join(name).to_str().expect("a UTF-8 path").to_string()
}

/// Runs `ethrex <command>` on `datadir` with these options, to the end.
fn ethrex(datadir: &Path, options: &[&str], command: &[&str]) -> Output {
    ethrex_with_env(datadir, options, command, &[])
}

fn ethrex_with_env(
    datadir: &Path,
    options: &[&str],
    command: &[&str],
    env: &[(&str, &str)],
) -> Output {
    let mut run = Command::new(env!("CARGO_BIN_EXE_ethrex"));
    for name in [
        "ETHREX_STORAGE_BACKEND",
        "ETHREX_DATA_EPOCH",
        "ETHREX_AUTO_RESET_ON_MISMATCH",
        "ETHREX_AUTO_RESET_ON_CORRUPT",
        "ETHREX_ARCHIVE",
        "ETHREX_ARCHIVE_DATADIR",
    ] {
        run.env_remove(name);
    }
    run.env("ETHREXDB_CACHE_BYTES", "67108864");
    run.envs(env.iter().copied());
    // The archive's commands have these options themselves, after their name.
    let datadir = ["--datadir", datadir.to_str().expect("a UTF-8 path")];
    let network = ["--network", &fixture("genesis/perf-ci.json")].map(str::to_string);
    if command.first() == Some(&"archive") {
        run.args(command).args(network).args(datadir).args(options);
    } else {
        run.args(network).args(datadir).args(options).args(command);
    }
    let log = tempfile::NamedTempFile::new().expect("create a log");
    let file = || File::options().append(true).open(log.path()).expect("open");
    // Whatever it asks is answered with nothing, which declines it.
    let mut child = run
        .stdin(Stdio::null())
        .stdout(file())
        .stderr(file())
        .spawn()
        .expect("run ethrex");
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        if started.elapsed() > DEADLINE {
            child.kill().expect("kill");
            break child.wait().expect("wait");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let text = fs::read_to_string(log.path()).expect("read the log");
    Output { status, text }
}

#[track_caller]
fn assert_succeeds(run: &Output) {
    assert!(run.status.success(), "{}: {}", run.status, run.text);
}

#[track_caller]
fn assert_refused(run: &Output, reason: &str) {
    let output = &run.text;
    assert!(
        run.status.code().is_some_and(|code| code != 0),
        "not refused:\n{output}"
    );
    assert!(output.contains(reason), "no {reason:?} in:\n{output}");
}

/// Number and hash of the last block whose state is on disk.
fn durable_block(datadir: &Path) -> (u64, ethrex_common::H256) {
    let store = Store::open_read_only(datadir).expect("open read only");
    let edge = store.disk_edge_block_and_hash().expect("read");
    edge.expect("a block on disk")
}

/// Number of the last block in the archive in `dir`.
fn archived_block(dir: &Path) -> Option<u64> {
    let archive = RocksDbArchiveStore::open_existing(dir).expect("open the archive");
    archive.highest_archived_block().expect("bounds")
}

/// The files under `dir` with their contents.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                files.insert(path.clone(), Vec::new());
                dirs.push(path);
            } else {
                files.insert(path.clone(), fs::read(&path).expect("read"));
            }
        }
    }
    files
}

/// Whether `ethrex_storage_meta.json` says that the database has an archive.
fn recorded_archive(datadir: &Path) -> Option<bool> {
    let meta = ethrex::labs_self_heal::read_storage_meta(datadir).expect("metadata");
    meta.archive_attached
}

const NO_ARCHIVE: &str = "--archive.detach";

/// The database of an archive node SHALL not be started nor imported into without its archive, nor
/// be deleted by an automatic reset, wherever the archive is, until the operator gives the archive
/// up. Exporting its blocks SHALL work all the same.
#[test]
fn an_archive_node_is_not_run_without_its_archive() {
    let chain = fixture("blockchain/l2-loadtest.rlp");
    for relocated in [false, true] {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().join("data");
        let datadir = base.join(NETWORK_DIR);
        let elsewhere = dir.path().join("elsewhere");
        let elsewhere = elsewhere.to_str().expect("a UTF-8 path");
        let ethrexdb = ["--storage-backend", "ethrexdb"];
        let archive: &[&str] = if relocated {
            &["--archive", "--archive.datadir", elsewhere]
        } else {
            &["--archive"]
        };
        let with_archive = [&ethrexdb, archive].concat();
        assert_succeeds(&ethrex(&base, &with_archive, &["import", &chain]));
        assert_eq!(has_archive_read_only(&datadir).expect("read"), Some(true));
        assert_eq!(recorded_archive(&datadir), Some(true));
        assert_eq!(datadir.join("archive").exists(), !relocated);
        let state = || {
            let database = fs::read(datadir.join("ethrexdb.dat")).expect("read");
            (durable_block(&datadir), database)
        };
        let before = state();

        // Ports that nothing listens on, should the node get as far as to listen.
        let node = [
            "--syncmode",
            "full",
            "--p2p.disabled",
            "--http.port",
            "0",
            "--authrpc.port",
            "0",
        ];
        for (options, command) in [
            (&node[..], &[][..]),
            (&[], &["import", &chain]),
            (&[], &["import-bench", &chain]),
        ] {
            let options = [&ethrexdb, options].concat();
            assert_refused(&ethrex(&base, &options, command), NO_ARCHIVE);
            assert!(state() == before, "{command:?} changed the database");
        }

        let exported = dir.path().join("exported.rlp");
        let export = ["export", exported.to_str().expect("a UTF-8 path")];
        assert_succeeds(&ethrex(&base, &ethrexdb, &export));
        let len = |path: &Path| fs::metadata(path).expect("stat").len();
        assert!(
            len(&exported) > len(Path::new(&chain)),
            "genesis and the chain"
        );
        let stats: &[&str] = if relocated {
            &["--archive.datadir", elsewhere]
        } else {
            &[]
        };
        let stats = [&ethrexdb, stats].concat();
        assert_succeeds(&ethrex(&base, &stats, &["archive", "stats"]));

        // Still with its archive, whose blocks are all there.
        assert_succeeds(&ethrex(&base, &with_archive, &["import", &chain]));
        assert_eq!(has_archive_read_only(&datadir).expect("read"), Some(true));

        let detach = [&ethrexdb[..], &["--archive.detach"]].concat();
        assert_succeeds(&ethrex(&base, &detach, &["import", &chain]));
        assert_eq!(has_archive_read_only(&datadir).expect("read"), Some(false));
        assert_succeeds(&ethrex(&base, &ethrexdb, &["import", &chain]));
    }
}

/// An archive anchored at the database of a node that had none SHALL be on record too, and one
/// that never had an archive SHALL be on record as such.
#[test]
fn anchoring_an_archive_is_on_record() {
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().join("data");
    let datadir = base.join(NETWORK_DIR);
    let ethrexdb = ["--storage-backend", "ethrexdb"];
    assert_succeeds(&ethrex(&base, &ethrexdb, &["import", &chain]));
    assert_eq!(recorded_archive(&datadir), Some(false));
    let anchor = ["archive", "anchor-pivot"];
    let elsewhere = dir.path().join("elsewhere");
    let elsewhere = elsewhere.to_str().expect("a UTF-8 path");
    let options = [&ethrexdb[..], &["--archive.datadir", elsewhere]].concat();
    assert_succeeds(&ethrex(&base, &options, &anchor));
    assert_eq!(has_archive_read_only(&datadir).expect("read"), Some(true));
    assert_eq!(recorded_archive(&datadir), Some(true));
}

/// `--archive.detach` SHALL not come from a configuration that a node starts with every time, and
/// SHALL not go with `--archive`.
#[test]
fn detaching_an_archive_is_asked_for_each_time() {
    let dir = tempfile::tempdir().expect("temp dir");
    let both = ["--archive", "--archive.detach"];
    let run = ethrex(dir.path(), &both, &["export", "/dev/null"]);
    assert_refused(&run, "cannot be used with");
    let help = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .arg("--help")
        .output()
        .expect("run ethrex");
    let help = String::from_utf8(help.stdout).expect("UTF-8");
    assert!(help.contains("--archive.detach"), "{help}");
    assert!(!help.contains("ETHREX_ARCHIVE_DETACH"), "{help}");
}

/// Serves `manifest` at every path that ends with its name, and nothing else. Gives the URL of it
/// and the requests as they come.
fn serve_manifest(manifest: String) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{BufRead as _, BufReader, Write as _};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!(
        "http://{}/mainnet/v1/manifest.json",
        listener.local_addr().expect("address")
    );
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
            let request = lines.next().unwrap_or_default();
            lines.take_while(|line| !line.is_empty()).for_each(drop);
            let (status, body) = match request.contains("/manifest.json ") {
                true => ("200 OK", manifest.as_str()),
                false => ("404 Not Found", ""),
            };
            seen.lock().expect("lock").push(request);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, requests)
}

/// A catalog for another chain, or of a version this binary does not read, SHALL be refused before
/// anything it lists is downloaded and before the datadir is marked as being restored.
#[test]
fn a_catalog_of_another_chain_is_refused_before_any_download() {
    let network =
        ethrex_config::networks::Network::GenesisPath(fixture("genesis/perf-ci.json").into());
    let genesis = network.get_genesis().expect("genesis");
    let genesis_hash = format!("{:#x}", genesis.get_block().hash());
    let chain_id = genesis.config.chain_id.to_string();
    let zero = format!("{:#x}", ethrex_common::H256::zero());
    let manifest = |version: &str, chain_id: &str, genesis_hash: &str| {
        let entry = |key: &str| {
            format!(
                r#"{{"key": "mainnet/v1/{key}", "sha256": "{}", "size_bytes": 8, "from_block": 0,
                    "to_block": 9, "block_hash": "{zero}", "state_root": "{zero}"}}"#,
                "0".repeat(64)
            )
        };
        format!(
            r#"{{"schema_version": {version}, "network": "test", {chain_id} {genesis_hash}
                "state_snapshots": [{}, {}], "bootstraps": [{}]}}"#,
            entry("state/ethrexdb.dat.zst"),
            entry("state/ethrexdb-code.tar.zst"),
            entry("bootstraps/bootstrap.tar.zst")
        )
    };
    let id = |id: &str| format!(r#""chain_id": {id},"#);
    let hash = |hash: &str| format!(r#""genesis_hash": "{hash}","#);
    let (right_id, right_hash) = (id(&chain_id), hash(&genesis_hash));
    for (version, chain_id, genesis_hash, reason) in [
        ("99", &*right_id, &*right_hash, "schema version 99"),
        ("1", &*id("1"), &*right_hash, "is for chain id 1 (test)"),
        (
            "1",
            &*right_id,
            &*hash(&zero),
            "with the genesis block 0x0000",
        ),
        ("1", "", &*right_hash, "does not say which chain id"),
        ("1", &*right_id, "", "does not say which genesis block"),
        ("1", &*right_id, &*right_hash, ""),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (url, requests) = serve_manifest(manifest(version, chain_id, genesis_hash));
        let plan = ["archive", "hypersync-plan", "--manifest-url", &url];
        let plan = ethrex(dir.path(), &[], &plan);
        let options = ["--storage-backend", "ethrexdb", "--state-only"];
        let sync = ["archive", "snapshot-sync", "--manifest-url", &url];
        let sync = ethrex(dir.path(), &options, &sync);
        let artifacts = requests
            .lock()
            .expect("lock")
            .iter()
            .filter(|request| !request.contains("/manifest.json "))
            .count();
        let journal = dir
            .path()
            .join(NETWORK_DIR)
            .join(SNAPSHOT_SYNC_DIR)
            .join(SNAPSHOT_SYNC_JOURNAL_FILE);
        if reason.is_empty() {
            // The right one goes on to the first artifact, which this server does not have.
            assert_succeeds(&plan);
            assert_refused(&sync, "404");
            assert!(artifacts > 0);
            assert!(journal.exists());
        } else {
            assert_refused(&plan, reason);
            assert_refused(&sync, reason);
            assert_eq!(artifacts, 0, "{reason}");
            assert!(!journal.exists(), "{reason}");
        }
    }
}

/// A malformed setting of EthrexDB SHALL stop the command, not be replaced by a default.
#[test]
fn malformed_ethrexdb_settings_are_refused() {
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let ethrexdb = ["--storage-backend", "ethrexdb"];
    let hash = format!("{:#x}", H256::zero());
    let eras = [format!("0:1:{hash}"), format!("1:2:{hash}:checkpoint")];
    for (name, malformed, valid) in [
        ("ETHREXDB_MAX_DELTA_RUNS", "4k", " 0 "),
        ("ETHREXDB_MAX_DELTA_BYTES", "4k", " 0 "),
        ("ETHREXDB_CACHE_BYTES", "4G", " 67108864 "),
        ("ETHREXDB_WORKERS", "two", " 2 "),
        ("ETHREXDB_FLAT_CACHE_MIB", "64M", " 64 "),
        ("ETHREXDB_LIDX", "none", " off "),
        ("ETHREXDB_AUTO_SFLT", "disabled", " no "),
        ("ETHREXDB_LIDX_SYNC_REFRESH", "2", " 1 "),
        ("ETHREXDB_PIN_BASE_SNAPSHOT", "maybe", " true "),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let run = |command: &[&str], value: &str| {
            ethrex_with_env(dir.path(), &ethrexdb, command, &[(name, value)])
        };
        let refusal = format!("invalid {name} value '{malformed}'");
        // The last one before its workers run, which do not see all of the settings.
        let import_parallel = [
            &["archive", "import-parallel", "--blocks-file", &chain][..],
            &["--era", &eras[0], "--era", &eras[1]],
            &["--work-dir", "work", "--out-datadir", "out"],
        ]
        .concat();
        for command in [&["import", &chain][..], &["doctor"], &import_parallel] {
            assert_refused(&run(command, malformed), &refusal);
        }
        // The lock file is the one thing a refused command may add.
        let mut left = contents(dir.path()).into_keys();
        assert!(
            left.all(|file| file.ends_with(DATADIR_LOCK_FILENAME)),
            "{name}"
        );
        assert_succeeds(&run(&["import", &chain], valid));
        let doctor = run(&["doctor"], valid);
        assert!(!doctor.text.contains(&format!("invalid {name}")), "{name}");
    }
}

/// While a snapshot restore is not finished, nothing but the restore SHALL touch the datadir: no
/// node, import or archive command opens it, and no reset deletes what was downloaded.
#[test]
fn an_unfinished_snapshot_restore_is_left_alone() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().join("data");
    let datadir = base.join(NETWORK_DIR);
    // As left by a restore that has its bootstrap and its state, and stopped in the archive.
    drop(Store::new(&datadir, EngineType::EthrexDbHybrid).expect("create"));
    let journal = datadir
        .join(SNAPSHOT_SYNC_DIR)
        .join(SNAPSHOT_SYNC_JOURNAL_FILE);
    for file in [
        journal,
        datadir.join(SNAPSHOT_SYNC_DIR).join("unpacked/000012.sst"),
        datadir.join("archive/segments/seg-00000000-00000005/CURRENT"),
    ] {
        fs::create_dir_all(file.parent().expect("a directory")).expect("create");
        fs::write(file, b"precious").expect("write");
    }
    let before = contents(&base);
    let era_dir = dir.path().to_str().expect("a UTF-8 path");
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let tip = format!("{:#x}", ethrex_common::H256::zero());

    let node = ["--http.port", "0", "--authrpc.port", "0"];
    let archive_node = [&node[..], &["--archive", "--syncmode", "full"]].concat();
    let rocksdb_node = [&node[..], &["--storage-backend", "rocksdb"]].concat();
    // What would reset any other datadir.
    let resets = [
        ("ETHREX_AUTO_RESET_ON_MISMATCH", "1"),
        ("ETHREX_AUTO_RESET_ON_CORRUPT", "1"),
        ("ETHREX_DATA_EPOCH", "other"),
    ];
    let runs: [(&[&str], &[&str]); 17] = [
        (&node, &[]),
        (&archive_node, &[]),
        (&rocksdb_node, &[]),
        (&[], &["import", &chain]),
        (&[], &["import-bench", &chain]),
        (&[], &["export", "/dev/null"]),
        (&[], &["archive", "import-era1", era_dir]),
        (
            &[],
            &[
                "archive",
                "import-era",
                "--era1-dir",
                era_dir,
                "--expected-end-hash",
                &tip,
                "--from",
                "0",
                "--to",
                "1",
            ],
        ),
        (&[], &["archive", "stats"]),
        (&[], &["archive", "verify"]),
        (
            &[],
            &[
                "archive",
                "export-checkpoint",
                "--block",
                "0",
                "--out",
                era_dir,
            ],
        ),
        (
            &[],
            &["archive", "backfill-join", "--backfill-datadir", era_dir],
        ),
        (&[], &["archive", "anchor-pivot"]),
        (
            &[],
            &[
                "archive",
                "export-bootstrap",
                "--output",
                era_dir,
                "--block",
                "0",
            ],
        ),
        (&[], &["archive", "build-tx-locator"]),
        (
            &[],
            &[
                "archive",
                "export-history",
                "--from-block",
                "0",
                "--to-block",
                "1",
                "--output",
                era_dir,
            ],
        ),
        (&[], &["archive", "prune-history"]),
    ];
    for (options, command) in runs {
        let run = ethrex_with_env(&base, options, command, &resets);
        assert_refused(&run, "a snapshot restore into it is not finished");
        assert!(run.text.contains("ethrex archive snapshot-sync"));
        assert!(contents(&base) == before, "{command:?} changed files");
    }

    // Asked whether to remove the database, which takes its lock, and declined.
    let without_lock = |mut files: BTreeMap<PathBuf, Vec<u8>>| {
        files.retain(|path, _| !path.ends_with(DATADIR_LOCK_FILENAME));
        files
    };
    let before = without_lock(before);
    for command in ["import", "import-bench"] {
        let run = ethrex(&base, &["--archive"], &[command, "--removedb", &chain]);
        assert_refused(&run, "a snapshot restore into it is not finished");
        assert!(run.text.contains("Operation canceled"), "{}", run.text);
        assert!(without_lock(contents(&base)) == before, "{command}");
    }
}

/// A snapshot restore SHALL not start with settings that would hide the bytecode it installs from
/// the restored database, wherever they come from: nothing is asked of the server, and the datadir
/// is left as it is.
#[test]
fn a_snapshot_restore_refuses_settings_that_hide_its_bytecode() {
    use std::io::{Read, Write};

    let server = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!(
        "http://{}/mainnet/v1/manifest.json",
        server.local_addr().expect("address")
    );
    let (request_seen, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for socket in server.incoming() {
            let mut socket = socket.expect("accept");
            let _ = socket.read(&mut [0; 1024]);
            let _ = request_seen.send(());
            let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().join("data");
    let external = dir.path().join("node.code");
    let external = external.to_str().expect("a UTF-8 path");
    let network = fixture("genesis/perf-ci.json");
    let restore = |config: &str, env: &[(&str, &str)]| {
        let file = dir.path().join("ethrex.toml");
        fs::write(&file, config).expect("write");
        let base = base.to_str().expect("a UTF-8 path");
        let command = [
            &["--config", file.to_str().expect("a UTF-8 path"), "archive"][..],
            &["snapshot-sync", "--manifest-url", &url],
            &["--network", &network, "--datadir", base],
            &["--storage-backend", "ethrexdb"],
        ];
        ethrex_with_env(Path::new(base), &[], &command.concat(), env)
    };
    let enabled = "[storage.ethrexdb]\ncode_slab = true\n";
    let elsewhere = format!("{enabled}code_slab_path = {external:?}\n");
    let disabled = "[storage.ethrexdb]\ncode_slab = false\n";
    for (config, env) in [
        (elsewhere.as_str(), &[][..]),
        (enabled, &[("ETHREXDB_CODE_SLAB_PATH", external)]),
        (disabled, &[]),
        (enabled, &[("ETHREXDB_CODE_SLAB", "0")]),
    ] {
        let run = restore(config, env);
        assert_refused(&run, "the bytecode goes to <datadir>/ethrexdb.code");
        assert!(requests.try_recv().is_err(), "{config}: asked the server");
        assert!(!base.exists(), "{config}: {:?}", contents(&base));
    }
    // It does ask for the manifest without them.
    assert_refused(&restore(enabled, &[]), "HTTP 404");
    requests.try_recv().expect("a request");
}

/// The database that another one takes its blocks from, or that is exported, SHALL be read with
/// its bytecode where it has it, and not in the bytecode file of the node.
#[test]
fn a_database_that_is_only_read_keeps_its_own_bytecode() {
    /// The last block of the chain in the fixture.
    const TIP: &str = "6";
    let dir = tempfile::tempdir().expect("temp dir");
    let path = |name: &str| {
        let path = dir.path().join(name);
        path.to_str().expect("a UTF-8 path").to_string()
    };
    let network = fixture("genesis/perf-ci.json");
    let external = path("node.code");
    let config = path("ethrex.toml");
    let settings = format!("[storage.ethrexdb]\ncode_slab = true\ncode_slab_path = {external:?}\n");
    fs::write(&config, settings).expect("write");
    let run = |config: &[&str], datadir: &str, command: &[&str], env: &[(&str, &str)]| {
        let options = ["--network", &network, "--datadir", datadir];
        let backend = ["--storage-backend", "ethrexdb"];
        let command = [config, &["archive"], command, &options, &backend].concat();
        assert_succeeds(&ethrex_with_env(dir.path(), &[], &command, env));
    };

    let era = ["import-era", "--from", "0", "--to", TIP];
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let from_file = [&era[..], &["--blocks-file", &chain]].concat();
    let source = path("source");
    // Without `--config`, the root command takes the place of its options.
    let own_slab = [("ETHREXDB_CODE_SLAB", "1")];
    run(&["--log.level", "info"], &source, &from_file, &own_slab);
    let database = Path::new(&source).join(NETWORK_DIR);
    let slab = fs::metadata(database.join("ethrexdb.code")).expect("a file of its own");
    assert!(slab.len() > 0);

    let database = database.to_str().expect("a UTF-8 path");
    let config = ["--config", &config];
    for (number, env) in [&[][..], &[("ETHREXDB_CODE_SLAB_PATH", external.as_str())]]
        .into_iter()
        .enumerate()
    {
        let checkpoint = path(&format!("checkpoint-{number}"));
        let export = ["export-checkpoint", "--block", TIP, "--out", &checkpoint];
        run(&config, &source, &export, env);
        assert!(!Path::new(&external).exists(), "the node's file");

        let from_database = [&era[..], &["--source-datadir", database]].concat();
        let node = path(&format!("node-{number}"));
        run(&config, &node, &from_database, env);
        let written = fs::metadata(&external).expect("the node's own database uses it");
        assert!(written.len() > 0);
        for file in fs::read_dir(dir.path()).expect("list") {
            let file = file.expect("entry").path();
            if file.to_string_lossy().contains("node.code") {
                fs::remove_file(file).expect("delete");
            }
        }
    }
}

/// The blocks an import adds SHALL be on disk with their state when it ends, up to the head and
/// in the archive too, also when a later file fails: no node has to execute them again.
#[test]
fn an_import_leaves_its_head_on_disk() {
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let blocks = ethrex::utils::read_chain_file(Path::new(&chain)).expect("read the chain");
    let tip = blocks.last().expect("blocks");
    assert_eq!(tip.header.number, 6);
    let orphan = BlockHeader {
        hash: Default::default(),
        number: 7,
        parent_hash: H256::repeat_byte(0xef),
        ..tip.header.clone()
    };
    let orphan = Block::new(orphan, tip.body.clone()).encode_to_vec();

    for command in ["import", "import-bench"] {
        for with_archive in [false, true] {
            for fails in [false, true] {
                let case = format!("{command}, archive: {with_archive}, fails: {fails}");
                let dir = tempfile::tempdir().expect("temp dir");
                let files = dir.path().join("chain");
                fs::create_dir(&files).expect("create");
                fs::copy(&chain, files.join("1.rlp")).expect("copy");
                if fails {
                    fs::write(files.join("2.rlp"), &orphan).expect("write");
                }
                let base = dir.path().join("data");
                let mut options = vec!["--storage-backend", "ethrexdb"];
                if with_archive {
                    options.push("--archive");
                }
                let files = files.to_str().expect("a UTF-8 path");
                let run = ethrex(&base, &options, &[command, files]);
                assert_eq!(
                    run.status.code(),
                    Some(i32::from(fails)),
                    "{case}: {}",
                    run.text
                );

                // Before any other command opens the database and seals blocks itself.
                let datadir = base.join(NETWORK_DIR);
                assert_eq!(durable_block(&datadir), (6, tip.hash()), "{case}");
                if with_archive {
                    assert_eq!(archived_block(&datadir.join("archive")), Some(6), "{case}");
                }
            }
        }
    }
}

/// A command that opens a database SHALL flush and close it whichever way it ends, also when it
/// fails before it has done anything.
#[test]
fn a_database_is_closed_when_the_command_fails() {
    const CLOSED: &str = "EthrexDB graceful shutdown checkpoint flush completed";
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().join("data");
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let node = ["--storage-backend", "ethrexdb"];
    let archive_node = ["--storage-backend", "ethrexdb", "--archive"];
    assert_succeeds(&ethrex(&base, &archive_node, &["import", &chain]));

    let empty = dir.path().join("empty");
    fs::create_dir(&empty).expect("create");
    let empty = empty.to_str().expect("a UTF-8 path");
    let failing: [(&[&str], &str); 6] = [
        (&["import-era1", empty], "no .era1 files"),
        (
            &[
                "import-era",
                "--from",
                "0",
                "--to",
                "9",
                "--era1-dir",
                empty,
            ],
            "Failed to read the era1 files",
        ),
        (
            &["export-checkpoint", "--block", "99", "--out", empty],
            "99",
        ),
        (&["build-tx-locator", "--from", "99"], "empty block range"),
        (
            &[
                "export-history",
                "--from-block",
                "0",
                "--to-block",
                "99",
                "--output",
                empty,
            ],
            "missing canonical hash",
        ),
        (&["prune-history", "--retention", "nonsense"], "nonsense"),
    ];
    for (command, reason) in failing {
        let run = ethrex(&base, &node, &[&["archive"], command].concat());
        assert_refused(&run, reason);
        assert!(run.text.contains(CLOSED), "{command:?}: {}", run.text);
    }
    let run = ethrex(&base, &node, &["export", "/dev/null"]);
    assert_succeeds(&run);
    assert!(run.text.contains(CLOSED), "{}", run.text);
}

/// A database without a bytecode file of its own SHALL not be bound to that of the node by a
/// command that only reads it, whose settings are the node's.
#[test]
fn reading_a_database_does_not_bind_it_to_the_bytecode_file_of_the_node() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().join("data");
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let node = ["--storage-backend", "ethrexdb"];
    let archive_node = ["--storage-backend", "ethrexdb", "--archive"];
    assert_succeeds(&ethrex(&base, &archive_node, &["import", &chain]));

    let external = dir.path().join("node.code");
    let settings = [
        ("ETHREXDB_CODE_SLAB", "1"),
        (
            "ETHREXDB_CODE_SLAB_PATH",
            external.to_str().expect("a UTF-8 path"),
        ),
    ];
    let commands: [&[&str]; 4] = [
        &["archive", "stats"],
        &["archive", "verify"],
        &["archive", "build-tx-locator"],
        &["export", "/dev/null"],
    ];
    for command in commands {
        let run = ethrex_with_env(&base, &node, command, &settings);
        assert_succeeds(&run);
        assert!(!external.exists(), "{command:?} made the node's file");
    }
}

/// Bytecode that a failed write may have lost SHALL keep the database closed, with an error that
/// names the command to go on with, and that command SHALL open it again.
#[test]
fn a_failed_bytecode_write_is_acknowledged_with_doctor() {
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().join("data");
    let marker = base.join(NETWORK_DIR).join("ethrexdb.code.taint");
    let ethrexdb = ["--storage-backend", "ethrexdb"];
    let import = || {
        ethrex_with_env(
            &base,
            &ethrexdb,
            &["import", &chain],
            &[("ETHREXDB_CODE_SLAB", "1")],
        )
    };
    let acknowledge = || ethrex(&base, &[], &["doctor", "--ack-code-slab-writeback"]);
    assert_succeeds(&import());
    let nothing = acknowledge();
    assert_succeeds(&nothing);
    assert!(nothing.text.contains("nothing to do"), "{}", nothing.text);

    fs::write(&marker, b"").expect("mark");
    assert_refused(&import(), "ethrex doctor --ack-code-slab-writeback");
    assert!(marker.exists());
    let done = acknowledge();
    assert_succeeds(&done);
    assert!(done.text.contains("can be opened again"), "{}", done.text);
    assert!(!marker.exists());
    assert_succeeds(&import());
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create");
    for entry in fs::read_dir(from).expect("read dir") {
        let path = entry.expect("entry").path();
        let target = to.join(path.file_name().expect("a name"));
        if path.is_dir() {
            copy_dir(&path, &target);
        } else {
            fs::copy(&path, &target).expect("copy");
        }
    }
}

/// Mounts the archive in `segment`, of blocks `0..=end`, under the archive in `archive`.
fn mount_segment(archive: &Path, segment: &Path, end: &BlockHeader) {
    use ethrex_archive::segments::{
        SEGMENTS_MANIFEST_VERSION, SegmentDescriptor, SegmentsManifest,
    };

    let id = format!("seg-00000000-{:08}", end.number);
    let path = format!("segments/{id}");
    copy_dir(segment, &archive.join(&path));
    let source = RocksDbArchiveStore::open_existing(segment).expect("open the segment");
    let manifest = SegmentsManifest {
        version: SEGMENTS_MANIFEST_VERSION,
        mode: source.mode().to_string(),
        schema_version: source.schema().version(),
        trie_stride: source.trie_stride().unwrap_or_default(),
        segments: vec![SegmentDescriptor {
            id,
            path,
            start_block: 0,
            end_block: end.number,
            start_hash: None,
            start_state_root: None,
            end_hash: end.hash(),
            end_state_root: end.state_root,
        }],
    };
    manifest.write_atomic(archive).expect("write the manifest");
}

/// Joining history to an archive that has its earlier blocks in mounted segments SHALL be refused
/// with nothing changed, the fence that keeps a node off the database included, and the archive
/// SHALL open as before. Joining it to one without segments SHALL work.
#[test]
fn history_is_not_joined_to_an_archive_with_segments() {
    let chain = fixture("blockchain/l2-loadtest.rlp");
    let ethrexdb = ["--storage-backend", "ethrexdb"];
    let dir = tempfile::tempdir().expect("temp dir");
    // A node that has all blocks in its archive, and one that anchored its own at the last block.
    let whole = dir.path().join("whole");
    let options = [&ethrexdb[..], &["--archive"]].concat();
    assert_succeeds(&ethrex(&whole, &options, &["import", &chain]));
    let whole = whole.join(NETWORK_DIR);
    let node = dir.path().join("node");
    assert_succeeds(&ethrex(&node, &ethrexdb, &["import", &chain]));
    assert_succeeds(&ethrex(&node, &ethrexdb, &["archive", "anchor-pivot"]));
    let (pivot, hash) = durable_block(&node.join(NETWORK_DIR));
    assert!(pivot > 0);

    for segmented in [true, false] {
        let base = dir.path().join(format!("segmented-{segmented}"));
        copy_dir(&node, &base);
        let datadir = base.join(NETWORK_DIR);
        let archive = datadir.join("archive");
        let last = {
            let store = Store::open_read_only(&datadir).expect("open read only");
            let header = store.get_block_header_by_hash(hash).expect("read");
            header.expect("the header of the pivot")
        };
        if segmented {
            mount_segment(&archive, &whole.join("archive"), &last);
        }
        let state = || {
            let store = Store::open_read_only(&datadir).expect("open read only");
            let fence = store.pending_backfill_join().expect("read");
            let archive = RocksDbArchiveStore::open_existing(&archive).expect("open the archive");
            (
                fence,
                archive.pivot_base().expect("read"),
                archive.oldest_archived_block().expect("bounds"),
                archive.highest_archived_block().expect("bounds"),
                archive.mounted_segments().len(),
            )
        };
        let before = state();
        assert_eq!(before.0, None);
        assert_eq!(before.2, Some(if segmented { 0 } else { pivot }));

        let source = whole.to_str().expect("a UTF-8 path");
        let join = ["archive", "backfill-join", "--backfill-datadir", source];
        let joined = ethrex(&base, &ethrexdb, &join);
        if segmented {
            assert_refused(&joined, "1 mounted read-only segments with blocks 0..=");
            assert!(state() == before, "the refused join changed something");
        } else {
            assert_succeeds(&joined);
            let after = state();
            assert_eq!((after.0, after.1, after.2), (None, None, Some(0)));
        }
        // It opens again, and so does the node's database with it.
        let stats = ethrex(&base, &ethrexdb, &["archive", "stats"]);
        assert_succeeds(&stats);
        assert!(stats.text.contains("archived blocks"), "{}", stats.text);
    }
}
