//! Exercise the public CLI against real database files, then use the restored
//! checkpoint with Fork, the witness coordinator and the canonical Streams hub.
#![cfg(all(
    target_os = "linux",
    feature = "ethrexdb",
    feature = "fork",
    not(feature = "l2")
))]

use ethrex::labs_self_heal::{
    is_corrupt_reset_eligible_for_datadir, read_storage_meta_checked, write_storage_meta,
};
use ethrex_blockchain::{
    Blockchain,
    fork_choice::apply_fork_choice_with_deep_reorg,
    streams::{StreamEvent, StreamHub, StreamHubConfig},
    witness_sync::{WitnessSyncConfig, WitnessSyncCoordinator, WitnessSyncError, WitnessSyncPhase},
};
use ethrex_common::{Address, H256, U256};
use ethrex_config::networks::Network;
use ethrex_fork::{ForkConfig, ForkEngine};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{EngineType, Store};
use std::{
    fs, os::unix::fs::PermissionsExt, path::Path, process::Command, sync::Arc, time::Duration,
};
use tokio_util::sync::CancellationToken;

fn cli(cwd: &Path, args: &[&str]) -> String {
    let out = run(cwd, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Fail for the stated reason, not merely with a nonzero exit.
/// The full audit takes 11 minutes on Mainnet. It has to come after the rewind, and only there.
fn audited_once(cwd: &Path, args: &[&str]) {
    let output = run(cwd, args);
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    let (before, after) = log.split_once("rewound replay tail").unwrap();
    assert_eq!(before.matches("checked state pages").count(), 0, "{log}");
    assert_eq!(after.matches("checked state pages").count(), 1, "{log}");
}

fn rejected(cwd: &Path, args: &[&str], reason: &str) {
    let out = run(cwd, args);
    let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert!(!out.status.success(), "{args:?}: {text}");
    assert!(text.contains(reason), "{args:?}: {text}");
}

fn run(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .current_dir(cwd)
        .env_clear()
        .env("HOME", cwd)
        .env("ETHREXDB_IO_BACKEND", "posix")
        .env("ETHREXDB_CODE_SLAB", "1")
        .args(args)
        .output()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_checkpoint_fork_witness_and_streams() {
    handoff(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_requires_a_trusted_tip() {
    handoff(false).await;
}

/// Clear or restore owner write access on the database files, leaving directories alone.
fn protect(dir: &Path, on: bool) {
    for dir in [dir.to_path_buf(), dir.join("chain_history")] {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let mode = if on { 0o444 } else { 0o600 };
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            }
        }
    }
}

/// Turn a stopped datadir into one as releases before the compact formats leave it.
fn make_old(dir: &Path) {
    use ethrex_storage::ethrexdb::{BulkConfig, CodeSlab, Config, Database, PosixFileStore};
    let (state, dense) = (dir.join("ethrexdb.dat"), dir.join("dense"));
    let config = Config::default().async_checkpoint(false);
    let source = Arc::new(PosixFileStore::open_read_only(&state).unwrap());
    let source = Database::open_read_only(source, config).unwrap();
    source.migrate_to_v6(&dense, BulkConfig::default()).unwrap();
    drop(source);
    fs::rename(&dense, &state).unwrap();
    for name in ["lidx", "sflt", "hotpages"] {
        let _ = fs::remove_file(dir.join(format!("ethrexdb.dat.{name}")));
    }
    assert!(
        !CodeSlab::open_read_only(&dir.join("ethrexdb.code"), 0)
            .unwrap()
            .is_compressed()
    );
    fs::write(dir.join("metadata.json"), r#"{"schema_version":5}"#).unwrap();
}

/// Databases from before the compact formats keep version 5, and their clones do, too.
#[tokio::test]
async fn databases_of_both_versions_are_cloned() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let genesis_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/genesis/perf-ci.json");
    let genesis_path = genesis_path.canonicalize().unwrap();
    let genesis = Network::GenesisPath(genesis_path.clone())
        .get_genesis()
        .unwrap();
    let block = genesis.get_block();
    let [chain, hash, root] = [
        genesis.config.chain_id.to_string(),
        format!("{:#x}", block.hash()),
        format!("{:#x}", block.header.state_root),
    ];
    let anchor = [
        "--chain-id",
        &chain,
        "--genesis-hash",
        &hash,
        "--block-number",
        "0",
        "--block-hash",
        &hash,
        "--state-root",
        &root,
        "--genesis-file",
        genesis_path.to_str().unwrap(),
    ];
    let version =
        |dir: &str| ethrex_storage::store::read_store_schema_version(&cwd.join(dir)).unwrap();
    for (source, expected, needs) in [
        ("old", 5, serde_json::Value::Null),
        (
            "new",
            6,
            serde_json::json!(["code-slab-3", "sparse-anchors", "schema-6"]),
        ),
    ] {
        let dir = cwd.join(source);
        fs::create_dir(&dir).unwrap();
        if expected == 5 {
            let code = dir.join("ethrexdb.code");
            drop(ethrex_storage::ethrexdb::CodeSlab::open_or_create(&code, 0).unwrap());
        }
        let mut store = Store::new(&dir, EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(genesis.clone()).await.unwrap();
        store.shutdown().await.unwrap();
        drop(store);
        if expected == 5 {
            make_old(&dir);
        }
        assert_eq!(version(source), Some(expected));

        let [direct, objects, restored] =
            ["direct", "objects", "restored"].map(|to| format!("{source}-{to}"));
        cli(
            cwd,
            &[&["clone", "local", source, &direct][..], &anchor].concat(),
        );
        let id = cli(cwd, &["clone", "pack-dir", source, &objects]);
        let bundle = fs::read(cwd.join(&objects).join(&id)).unwrap();
        let bundle: serde_json::Value = serde_json::from_slice(&bundle).unwrap();
        assert_eq!(bundle["requires"], needs);
        cli(
            cwd,
            &[
                &["clone", "restore-dir", &objects, &id, &restored][..],
                &anchor,
            ]
            .concat(),
        );
        for copy in [&direct, &restored] {
            cli(cwd, &[&["clone", "verify-dir", copy][..], &anchor].concat());
            assert_eq!(version(copy), Some(expected), "{copy}");
            // The node opens it, and it stays what it was.
            let mut store = Store::new(cwd.join(copy), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(genesis.clone()).await.unwrap();
            store.shutdown().await.unwrap();
            assert_eq!(version(copy), Some(expected), "{copy}");
        }
    }

    // An older release would take the version's word for it, and then fail on the files.
    let metadata = cwd.join("new/metadata.json");
    for (content, reason) in [
        (
            r#"{"schema_version":5}"#,
            "has compact files (code-slab-3, sparse-anchors)",
        ),
        (r#"{"schema_version":4}"#, "incompatible database schema"),
        (r#"{"schema_version":7}"#, "incompatible database schema"),
    ] {
        fs::write(&metadata, content).unwrap();
        rejected(cwd, &["clone", "pack-dir", "new", "refused"], reason);
        rejected(
            cwd,
            &[&["clone", "local", "new", "refused"][..], &anchor].concat(),
            reason,
        );
        assert!(!cwd.join("refused").exists());
    }
}

async fn handoff(seal: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let genesis_path = root.join("genesis/perf-ci.json").canonicalize().unwrap();
    let network = Network::GenesisPath(genesis_path.clone());
    let genesis = network.get_genesis().unwrap();
    let blocks = ethrex::decode::chain_file(
        fs::File::open(root.join("blockchain/l2-loadtest.rlp")).unwrap(),
    )
    .unwrap();
    let head = &blocks[2];
    let next = &blocks[3];
    assert_eq!(next.body.transactions.len(), 1680);
    let mut rlp = Vec::new();
    for block in &blocks[..3] {
        block.encode(&mut rlp);
    }
    fs::write(cwd.join("three.rlp"), rlp).unwrap();
    cli(
        cwd,
        &[
            "--datadir",
            "node",
            "--network",
            genesis_path.to_str().unwrap(),
            "--storage-backend",
            "ethrexdb-pure",
            "import",
            "three.rlp",
        ],
    );
    let source = ethrex::cli::compute_effective_datadir_with_genesis(
        &cwd.join("node"),
        &network,
        &genesis,
        false,
    );
    if seal {
        let mut writer = Store::new(&source, EngineType::EthrexDbPureRust).unwrap();
        writer.add_initial_state(genesis.clone()).await.unwrap();
        let bc = Arc::new(Blockchain::default_with_store(writer.clone()));
        ethrex::initializers::regenerate_head_state(&writer, &bc)
            .await
            .unwrap();
        writer.flush_all_cfs().unwrap();
        writer.shutdown().await.unwrap();
    }
    assert!(source.join("ethrexdb.code").is_file());
    let private = [
        "node.key",
        "jwt.hex",
        "node.log",
        "local.toml",
        "ethrex_boot_failures.json",
    ];
    for secret in private {
        fs::write(source.join(secret), b"private").unwrap();
    }
    // The importer records a full datadir. Add an epoch, as an operator can.
    let mut record = read_storage_meta_checked(&source).unwrap().unwrap();
    assert_eq!(record.sync_mode.as_deref(), Some("full"));
    record.data_epoch = Some("e1".into());
    write_storage_meta(&source, &record).unwrap();
    let pack = ["clone", "pack-dir", source.to_str().unwrap(), "objects"];
    // Never publish a mixed layout or archive foreign files from the history tree.
    for (name, reason) in [
        ("CURRENT", "storage layout: CURRENT"),
        ("LOG", "RocksDB artifacts"),
        ("chain_history/node.key", "node.key"),
        ("ethrexdb.journal", "storage layout: ethrexdb.journal"),
        ("rollup_store", "unsupported L2 artifact"),
        (
            ".ethrex_migration_in_progress",
            "storage layout: .ethrex_migration",
        ),
        (
            "../.ethrex_migration_in_progress",
            "unfinished datadir migration",
        ),
    ] {
        let path = source.join(name);
        fs::write(&path, b"private").unwrap();
        rejected(cwd, &pack, reason);
        assert!(!cwd.join("objects").exists());
        fs::remove_file(path).unwrap();
    }
    let history_link = source.join("chain_history/idx-999999.sst");
    fs::hard_link(source.join("node.key"), &history_link).unwrap();
    rejected(cwd, &pack, "idx-999999.sst");
    assert!(!cwd.join("objects").exists());
    fs::remove_file(history_link).unwrap();
    let id = cli(cwd, &pack);
    assert_eq!(id.len(), 64);
    assert_eq!(cli(cwd, &pack), id);
    // Shutdown retains a replayable tail. Select the independent fixture header at
    // the advertised height, never substitute the manifest's hash or root.
    let info: serde_json::Value =
        serde_json::from_str(&cli(cwd, &["clone", "inspect", source.to_str().unwrap()])).unwrap();
    let height = info["checkpoint"]["block_number"].as_u64().unwrap();
    if seal {
        assert!(height > 0);
        assert_eq!(height, head.header.number);
    } else {
        assert!(
            height < head.header.number,
            "expected a replay tail, found {info}"
        );
    }
    assert_eq!(info["history_tip"]["number"], head.header.number);
    let tip_hash = format!("{:#x}", head.hash());
    assert_eq!(info["history_tip"]["hash"], tip_hash);
    let genesis_block = genesis.get_block();
    let durable = if height == 0 {
        &genesis_block
    } else {
        &blocks[height as usize - 1]
    };
    let chain = genesis.config.chain_id.to_string();
    let genesis_hash = format!("{:#x}", genesis_block.hash());
    let height = height.to_string();
    let hash = format!("{:#x}", durable.hash());
    let root_hash = format!("{:#x}", durable.header.state_root);
    let anchor = [
        "--chain-id",
        &chain,
        "--genesis-hash",
        &genesis_hash,
        "--block-number",
        &height,
        "--block-hash",
        &hash,
        "--state-root",
        &root_hash,
        "--genesis-file",
        genesis_path.to_str().unwrap(),
        "--replay-tip-hash",
        &tip_hash,
    ];
    let local = ["clone", "local", source.to_str().unwrap(), "direct"];
    for (marker, reason) in [
        ("ethrexdb.journal", "storage layout: ethrexdb.journal"),
        ("rollup_store.sqlite-wal", "unsupported L2 artifact"),
        ("checkpoint_batch_123", "unsupported L2 artifact"),
    ] {
        let path = source.join(marker);
        fs::write(&path, b"sequencer state").unwrap();
        rejected(cwd, &pack, reason);
        rejected(cwd, &[local.as_slice(), &anchor].concat(), reason);
        rejected(
            cwd,
            &[
                &["clone", "verify-dir", source.to_str().unwrap()][..],
                &anchor,
            ]
            .concat(),
            reason,
        );
        fs::remove_file(path).unwrap();
    }
    let mut foreign = record.clone();
    foreign.chain_id = Some(genesis.config.chain_id + 1);
    // The node could not start on this, although backend, network and mode are right.
    let mut unreadable = serde_json::to_value(&record).unwrap();
    unreadable["data_epoch"] = 123.into();
    let meta = source.join("ethrex_storage_meta.json");
    fs::write(&meta, unreadable.to_string()).unwrap();
    rejected(cwd, &pack, "invalid ethrex_storage_meta.json");
    write_storage_meta(&source, &foreign).unwrap();
    rejected(cwd, &pack, "ethrex_storage_meta.json disagrees");
    write_storage_meta(&source, &record).unwrap();
    let mut wrong_tip = anchor;
    wrong_tip[13] = &genesis_hash;
    rejected(
        cwd,
        &[local.as_slice(), &wrong_tip].concat(),
        "independently trusted --replay-tip-hash",
    );
    if !seal {
        // A write-protected source must still give a clone that can be rewound and opened.
        protect(&source, true);
        let mut rewind = local;
        rewind[3] = "local-rewound";
        audited_once(cwd, &[rewind.as_slice(), &anchor[..12]].concat());
        protect(&source, false);
    }
    let slab = source.join("ethrexdb.code");
    let original_slab = fs::read(&slab).unwrap();
    assert!(original_slab.len() > 64);
    // Without its disposable index, only the floor saved in history reveals the loss.
    let _ = fs::remove_file(source.join("ethrexdb.code.cidx"));
    fs::write(&slab, &original_slab[..64]).unwrap();
    assert!(Store::open_read_only(&source).is_err());
    let reason = "below durable floor";
    rejected(cwd, &pack, reason);
    rejected(cwd, &[local.as_slice(), &anchor].concat(), reason);
    rejected(
        cwd,
        &[
            &["clone", "verify-dir", source.to_str().unwrap()][..],
            &anchor,
        ]
        .concat(),
        reason,
    );
    fs::write(&slab, original_slab).unwrap();
    // Substitute a valid same-sized slab. Ordinary mounts check extent and
    // count; only the offline verification path needs the saved prefix digest.
    {
        use ethrex_storage::ethrexdb::{CodeSlab, H256 as DbHash};
        let other = cwd.join("other.code");
        let code = genesis.alloc.values().find(|a| !a.code.is_empty()).unwrap();
        // The file holds the bytecode compressed, so not every change keeps its size.
        let same_size = (0..code.code.len()).any(|at| {
            let mut bytes = code.code.to_vec();
            bytes[at] ^= 1;
            for file in [&other, &cwd.join("other.code.cidx")] {
                let _ = fs::remove_file(file);
            }
            let replacement = CodeSlab::open_or_create_compressed(&other, 4096).unwrap();
            replacement
                .put(DbHash(ethrex_common::utils::keccak(&bytes).0), &bytes)
                .unwrap();
            replacement.sync_and_save_index().unwrap();
            fs::metadata(&other).unwrap().len() == fs::metadata(&slab).unwrap().len()
        });
        assert!(same_size);
        let saved = cwd.join("saved.code");
        fs::rename(&slab, &saved).unwrap();
        fs::rename(other, &slab).unwrap();
        let cache = source.join("ethrexdb.code.cidx");
        if cache.exists() {
            fs::remove_file(cache).unwrap();
        }
        let ordinary = Store::open_read_only(&source).unwrap();
        let err = ordinary.verify_snapshot_code_slab().unwrap_err();
        assert!(err.to_string().contains("digest mismatch"), "{err}");
        drop(ordinary);
        rejected(cwd, &pack, "digest mismatch");
        fs::rename(saved, &slab).unwrap();
    }
    assert!(!cwd.join("direct").exists());
    cli(cwd, &[local.as_slice(), &anchor].concat());
    let exists = "destination already exists";
    rejected(cwd, &[local.as_slice(), &anchor].concat(), exists);
    cli(
        cwd,
        &[&["clone", "verify-dir", "direct"][..], &anchor].concat(),
    );
    let restore = ["clone", "restore-dir", "objects", &id, "restored"];
    let mut wrong = anchor;
    wrong[1] = "999";
    rejected(
        cwd,
        &[restore.as_slice(), &wrong].concat(),
        "trusted checkpoint",
    );
    let destination = cwd.join("restored");
    if !seal {
        let mut rewind = restore;
        rewind[4] = "restored-rewound";
        audited_once(cwd, &[rewind.as_slice(), &anchor[..12]].concat());
        for path in ["local-rewound", "restored-rewound"] {
            let info: serde_json::Value = serde_json::from_str(&cli(
                cwd,
                &[&["clone", "verify-dir", path][..], &anchor[..12]].concat(),
            ))
            .unwrap();
            assert_eq!(info["history_tip"]["number"], durable.header.number);
            assert_eq!(info["history_tip"]["hash"], hash);
            let mut writer = Store::new(cwd.join(path), EngineType::EthrexDbPureRust).unwrap();
            writer.add_initial_state(genesis.clone()).await.unwrap();
            let bc = Arc::new(Blockchain::default_with_store(writer.clone()));
            ethrex::initializers::regenerate_head_state(&writer, &bc)
                .await
                .unwrap();
            assert_eq!(writer.get_latest_block_header().hash(), durable.hash());
            writer.shutdown().await.unwrap();
        }
    }
    let mut wrong_genesis = genesis.clone();
    wrong_genesis.config.dao_fork_support = !wrong_genesis.config.dao_fork_support;
    fs::write(
        cwd.join("other.json"),
        serde_json::to_vec(&wrong_genesis).unwrap(),
    )
    .unwrap();
    let mut wrong_config = anchor;
    wrong_config[11] = "other.json";
    rejected(
        cwd,
        &[restore.as_slice(), &wrong_config].concat(),
        "trusted genesis or chain configuration mismatch",
    );
    assert!(!destination.exists());
    let bundle: serde_json::Value =
        serde_json::from_slice(&fs::read(cwd.join("objects").join(&id)).unwrap()).unwrap();
    assert_eq!(bundle["version"], 3);
    for name in [
        "ethrexdb.code",
        "chain_history/manifest.bin",
        "chain_history/seg-000000.dat",
    ] {
        let sidecar = bundle["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == name)
            .unwrap();
        let chunk = cwd
            .join("objects")
            .join(sidecar["chunks"][0].as_str().unwrap());
        let mut original = fs::read(&chunk).unwrap();
        original[0] ^= 1;
        fs::write(&chunk, &original).unwrap();
        rejected(
            cwd,
            &[restore.as_slice(), &anchor].concat(),
            "corrupt object",
        );
        assert!(!destination.exists());
        original[0] ^= 1;
        fs::write(&chunk, &original).unwrap();
    }
    cli(cwd, &[restore.as_slice(), &anchor].concat());
    rejected(cwd, &[restore.as_slice(), &anchor].concat(), exists);
    cli(
        cwd,
        &[&["clone", "verify-dir", "restored"][..], &anchor].concat(),
    );
    for secret in private {
        assert!(!destination.join(secret).exists());
    }
    // A default snap boot may wipe a datadir after repeated crashes or an epoch change. Every
    // kind of copy must keep the record that protects a full one.
    let mut copies = vec!["direct", "restored"];
    if !seal {
        copies.extend(["local-rewound", "restored-rewound"]);
    }
    for copy in copies {
        let copy = cwd.join(copy);
        // Raw database files can hold leftover data, so nobody else may read them.
        let mode = fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{copy:?}");
        assert_eq!(
            read_storage_meta_checked(&copy).unwrap().as_ref(),
            Some(&record)
        );
        assert!(!is_corrupt_reset_eligible_for_datadir(&copy, "snap").unwrap());
    }
    assert_eq!(
        fs::read(source.join("ethrexdb.code")).unwrap(),
        fs::read(destination.join("ethrexdb.code")).unwrap()
    );
    for copy in [cwd.join("direct"), destination.clone()] {
        assert!(!copy.join("CURRENT").exists());
        for file in bundle["files"].as_array().unwrap() {
            let name = file["name"].as_str().unwrap();
            if name.starts_with("chain_history/") {
                assert_eq!(
                    fs::read(source.join(name)).unwrap(),
                    fs::read(copy.join(name)).unwrap()
                );
            }
        }
    }
    // Damage the direct copy independently. The restored copy and source must remain usable.
    fs::remove_file(cwd.join("direct/chain_history/manifest.bin")).unwrap();
    rejected(
        cwd,
        &[&["clone", "verify-dir", "direct"][..], &anchor].concat(),
        "manifest.bin",
    );
    assert_eq!(cli(cwd, &pack), id);
    let pinned = [
        "clone",
        "verify-dir",
        "restored",
        "--objects",
        "objects",
        "--manifest",
        &id,
    ];
    cli(cwd, &[pinned.as_slice(), &anchor].concat());
    // A semantically identical JSON file can pass schema checks but differs from the capture.
    let metadata = destination.join("metadata.json");
    let mut saved = fs::read(&metadata).unwrap();
    saved.push(b' ');
    fs::write(&metadata, &saved).unwrap();
    cli(
        cwd,
        &[&["clone", "verify-dir", "restored"][..], &anchor].concat(),
    );
    rejected(
        cwd,
        &[pinned.as_slice(), &anchor].concat(),
        "manifest length mismatch",
    );
    saved.pop();
    fs::write(&metadata, saved).unwrap();
    let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
    let mut subscriber = hub.subscribe(None, Some((3, head.hash()))).unwrap();
    {
        let fork = ForkEngine::new(ForkConfig {
            datadir: Some(destination.clone()),
            initial_balance: U256::zero(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(fork.chain_id(), genesis.config.chain_id);
        assert_eq!(fork.head_header().hash(), durable.hash());
        let (contract, account) = genesis
            .alloc
            .iter()
            .find(|(_, a)| !a.code.is_empty())
            .unwrap();
        assert_eq!(
            fork.get_code(*contract, Some("latest")).unwrap(),
            account.code
        );
        let address = Address::repeat_byte(0x77);
        fork.branch_create("experiment".into(), Some("main"))
            .unwrap();
        fork.branch_checkout("experiment").unwrap();
        fork.set_balance(address, U256::from(123)).unwrap();
        let slot = H256::from_low_u64_be(7);
        fork.set_storage_at(address, slot, U256::from(42)).unwrap();
        assert_eq!(
            fork.get_storage_at(address, slot, None).unwrap(),
            U256::from(42)
        );
        let diff = fork.branch_diff(Some("main"), Some("experiment")).unwrap();
        assert_eq!(diff["accounts"][0]["balance"]["after"], "0x7b");
        assert_eq!(diff["truncated"], false);
    }

    assert!(subscriber.try_recv().is_err());
    cli(cwd, &[pinned.as_slice(), &anchor].concat());
    let mut store = Store::new(&destination, EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis.clone()).await.unwrap();
    rejected(
        cwd,
        &["clone", "pack-dir", "restored", "other-objects"],
        "exclusively locked by another running ethrex process",
    );
    assert!(!cwd.join("other-objects").exists());
    let bc = Arc::new(Blockchain::default_with_store(store.clone()));
    ethrex::initializers::regenerate_head_state(&store, &bc)
        .await
        .unwrap();
    assert_eq!(store.get_latest_block_header().hash(), head.hash());
    assert!(bc.enable_stream_hub(hub.clone()).is_ok());
    let cancel = CancellationToken::new();
    let dispatcher = tokio::spawn(hub.run_dispatcher(store.clone(), cancel.clone()));
    let sync = Arc::new(
        WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default())
            .with_trusted_anchor(3, head.hash()),
    );
    assert!(bc.enable_witness_sync(sync.clone()).is_ok());
    let witness = bc
        .generate_witness_for_blocks(std::slice::from_ref(next))
        .await
        .unwrap();
    sync.validate_and_apply_witness_block(next, witness, ethrex_crypto::native_crypto_arc())
        .unwrap();
    assert!(matches!(
        sync.complete_handoff_to_local_store(&store).await,
        Err(WitnessSyncError::LocalStoreBehindWitnessHead { .. })
    ));
    assert!(sync.is_stateless_live());
    assert!(subscriber.try_recv().is_err());
    bc.add_block(next.clone()).unwrap();
    apply_fork_choice_with_deep_reorg(&bc, next.hash(), H256::zero(), H256::zero())
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(10), subscriber.recv())
        .await
        .unwrap()
        .unwrap();
    let StreamEvent::ChainCommitted {
        blocks: emitted, ..
    } = event.as_ref()
    else {
        panic!("unexpected reorg")
    };
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].hash, next.hash());
    assert_eq!(emitted[0].parent_hash, head.hash());
    assert_eq!(emitted[0].receipts.len(), 1680);
    assert_eq!(
        sync.complete_handoff_to_local_store(&store).await.unwrap(),
        WitnessSyncPhase::HandedOff {
            handoff_block_number: 4,
            handoff_block_hash: next.hash(),
            handoff_state_root: next.header.state_root
        }
    );
    assert!(!sync.is_stateless_live());
    cancel.cancel();
    dispatcher.await.unwrap();
    drop(bc);
    if seal {
        store.flush_all_cfs().unwrap();
    }
    store.shutdown().await.unwrap();
    drop(store);
    if seal {
        assert_ne!(next.header.state_root, head.header.state_root);
        let block_hash = format!("{:#x}", next.hash());
        let state_root = format!("{:#x}", next.header.state_root);
        let mut executed = anchor;
        executed[5] = "4";
        executed[7] = &block_hash;
        executed[9] = &state_root;
        cli(
            cwd,
            &[
                &["clone", "local", "restored", "executed"][..],
                &executed[..12],
            ]
            .concat(),
        );
        cli(
            cwd,
            &[&["clone", "verify-dir", "executed"][..], &executed[..12]].concat(),
        );
    }
    cli(
        cwd,
        &["clone", "verify-dir", source.to_str().unwrap()]
            .into_iter()
            .chain(anchor)
            .collect::<Vec<_>>(),
    );
    // Inject a valid storage record with the wrong transaction root. The
    // canonical header, anchor, slab, and native file checksums still agree.
    {
        let writer = Store::new(&source, EngineType::EthrexDbPureRust).unwrap();
        writer
            .add_block_body(head.hash(), next.body.clone())
            .await
            .unwrap();
        writer.shutdown().await.unwrap();
    }
    let reason = "invalid snapshot body #3";
    rejected(
        cwd,
        &[
            &["clone", "verify-dir", source.to_str().unwrap()][..],
            &anchor,
        ]
        .concat(),
        reason,
    );
    rejected(cwd, &pack, reason);
    let mut corrupt = local;
    corrupt[3] = "wrong-body";
    rejected(cwd, &[corrupt.as_slice(), &anchor].concat(), reason);
    assert!(!cwd.join("wrong-body").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sealed_contract_storage_survives_pack_and_restore() {
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_common::types::{Genesis, GenesisAccount};
    use ethrex_vm::system_contracts::BEACON_ROOTS_ADDRESS;

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/genesis/perf-ci.json");
    let mut genesis = Genesis::try_from(fixture.as_path()).unwrap();
    // Cancun calls this predeploy before transactions. Replace its code in this
    // private genesis with PUSH1 42, PUSH1 7, SSTORE, STOP.
    let contract = BEACON_ROOTS_ADDRESS.address;
    let code = bytes::Bytes::from_static(&[0x60, 42, 0x60, 7, 0x55, 0]);
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            code: code.clone(),
            nonce: 1,
            balance: U256::zero(),
            storage: [(U256::from(7), U256::from(9))].into_iter().collect(),
        },
    );
    let path = cwd.join("genesis.json");
    fs::write(&path, serde_json::to_vec(&genesis).unwrap()).unwrap();
    let parent = genesis.get_block();
    let slot = H256::from_low_u64_be(7);
    let block = {
        let mut writer = Store::new(cwd.join("source"), EngineType::EthrexDbPureRust).unwrap();
        writer.add_initial_state(genesis.clone()).await.unwrap();
        assert_eq!(
            writer.get_storage_at(0, contract, slot).unwrap(),
            Some(U256::from(9))
        );
        let bc = Arc::new(Blockchain::default_with_store(writer.clone()));
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.header.timestamp + 12,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::repeat_byte(1)),
            slot_number: None,
            version: 3,
            elasticity_multiplier: 2,
            gas_ceil: parent.header.gas_limit,
        };
        let payload = create_payload(&args, &writer, Default::default()).unwrap();
        let block = bc.build_payload(payload).unwrap().payload;
        bc.add_block(block.clone()).unwrap();
        apply_fork_choice_with_deep_reorg(&bc, block.hash(), H256::zero(), H256::zero())
            .await
            .unwrap();
        assert_eq!(
            writer.get_storage_at(1, contract, slot).unwrap(),
            Some(U256::from(42))
        );
        writer.shutdown().await.unwrap();
        block
    };
    assert_ne!(block.header.state_root, parent.header.state_root);
    // Rewind the unsealed state-changing block, then compare a fresh import
    // against replay from the identical, explicitly pinned history.
    let chain_id = genesis.config.chain_id.to_string();
    let genesis_hash = format!("{:#x}", parent.hash());
    let root = format!("{:#x}", parent.header.state_root);
    let tip = format!("{:#x}", block.hash());
    for (name, retain) in [("rewound", false), ("replayed", true)] {
        let mut args = vec![
            "clone",
            "local",
            "source",
            name,
            "--genesis-file",
            "genesis.json",
            "--chain-id",
            &chain_id,
            "--genesis-hash",
            &genesis_hash,
            "--block-number",
            "0",
            "--block-hash",
            &genesis_hash,
            "--state-root",
            &root,
        ];
        if retain {
            args.extend(["--replay-tip-hash", &tip]);
        }
        cli(cwd, &args);
        let mut store = Store::new(cwd.join(name), EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(genesis.clone()).await.unwrap();
        let bc = Arc::new(Blockchain::default_with_store(store.clone()));
        ethrex::initializers::regenerate_head_state(&store, &bc)
            .await
            .unwrap();
        if !retain {
            assert_eq!(store.get_latest_block_header().hash(), parent.hash());
            assert_eq!(
                store.get_storage_at(0, contract, slot).unwrap(),
                Some(U256::from(9))
            );
            bc.add_block(block.clone()).unwrap();
            apply_fork_choice_with_deep_reorg(&bc, block.hash(), H256::zero(), H256::zero())
                .await
                .unwrap();
        }
        assert_eq!(store.get_latest_block_header().hash(), block.hash());
        assert_eq!(
            store.get_storage_at(1, contract, slot).unwrap(),
            Some(U256::from(42))
        );
        store.flush_all_cfs().unwrap();
        store.shutdown().await.unwrap();
    }
    let id = cli(cwd, &["clone", "pack-dir", "replayed", "objects"]);
    cli(
        cwd,
        &[
            "clone",
            "restore-dir",
            "objects",
            &id,
            "copy",
            "--genesis-file",
            "genesis.json",
            "--chain-id",
            &genesis.config.chain_id.to_string(),
            "--genesis-hash",
            &format!("{:#x}", parent.hash()),
            "--block-number",
            "1",
            "--block-hash",
            &format!("{:#x}", block.hash()),
            "--state-root",
            &format!("{:#x}", block.header.state_root),
        ],
    );
    // A sync publication cut short leaves this marker until the next start of the node.
    {
        use ethrex_storage::{
            api::{StorageBackend, tables::MISC_VALUES},
            backend::pure_rust_history::EthrexDbChainHistory,
        };
        let history = EthrexDbChainHistory::open(&cwd.join("replayed"), 1 << 20).unwrap();
        let mut tx = history.begin_write().unwrap();
        let range = [1_000_u64.to_be_bytes(), 1_001_u64.to_be_bytes()].concat();
        tx.put(MISC_VALUES, b"canonical_staging_v1", &range)
            .unwrap();
        tx.commit().unwrap();
    }
    rejected(
        cwd,
        &["clone", "pack-dir", "replayed", "objects"],
        "unfinished sync publication",
    );
    {
        let store = Store::new(cwd.join("replayed"), EngineType::EthrexDbPureRust).unwrap();
        assert!(!store.has_pending_canonical_staging().unwrap());
        store.shutdown().await.unwrap();
    }
    // The storage engine leaves this when a disk error may have lost writes.
    let taint = cwd.join("replayed/chain_history/writeback.taint");
    fs::write(&taint, "").unwrap();
    rejected(
        cwd,
        &["clone", "pack-dir", "replayed", "objects"],
        "lost writes",
    );
    fs::remove_file(&taint).unwrap();
    // An interrupted L2 rewind lives in chain history even when its rollup store is elsewhere.
    {
        let store = Store::new(cwd.join("replayed"), EngineType::EthrexDbPureRust).unwrap();
        store.begin_l2_rewind(1, &block.header).unwrap();
        store.shutdown().await.unwrap();
    }
    rejected(
        cwd,
        &["clone", "pack-dir", "replayed", "objects"],
        "unfinished L2 rewind",
    );
    let fork = ForkEngine::new(ForkConfig {
        datadir: Some(cwd.join("copy")),
        initial_balance: U256::zero(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(fork.head_header().hash(), block.hash());
    assert_eq!(fork.get_code(contract, None).unwrap(), code);
    assert_eq!(
        fork.get_storage_at(contract, slot, None).unwrap(),
        U256::from(42)
    );
}
