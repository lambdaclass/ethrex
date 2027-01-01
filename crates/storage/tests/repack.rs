//! `repack_datadir` writes a datadir that a node opens, extends and checks like the original.
#![cfg(all(feature = "ethrexdb", target_os = "linux"))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::Path;

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{Code, Genesis, GenesisAccount},
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{
    EngineType, Store,
    ethrexdb::{BulkConfig, CodeSlab, Config, Database, PosixFileStore},
    integrity::{IntegrityOptions, check_history_read_only},
    repack::{PageFill, repack_datadir, what_is_not_compact},
};

const CONTRACTS: u64 = 120;

fn address(i: u64) -> Address {
    Address::from_low_u64_be(i + 1)
}

/// Mostly the same in all contracts, as on Mainnet.
fn code_of(i: u64) -> Bytes {
    let shared = (0..3000u32).flat_map(|n| [0x60, (n % 251) as u8, 0x01]);
    shared.chain(i.to_be_bytes()).collect()
}

fn genesis() -> Genesis {
    let alloc: BTreeMap<_, _> = (0..CONTRACTS * 4)
        .map(|i| {
            let contract = i < CONTRACTS;
            let account = GenesisAccount {
                code: if contract { code_of(i) } else { Bytes::new() },
                storage: (0..if contract { i * 3 } else { 0 })
                    .map(|slot| (U256::from(slot), U256::from(slot * i + 1)))
                    .collect(),
                balance: U256::from(i) * U256::exp10(15),
                nonce: i % 5,
            };
            (address(i), account)
        })
        .collect();
    Genesis {
        alloc,
        ..Default::default()
    }
}

fn files(dir: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.insert(path.clone(), std::fs::read(path).unwrap());
        }
    }
    found
}

async fn assert_holds_genesis(store: &Store) {
    for i in [0, 1, 7, CONTRACTS - 1, CONTRACTS, CONTRACTS * 4 - 1] {
        let info = store
            .get_account_info(0, address(i))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.balance, U256::from(i) * U256::exp10(15));
        if i < CONTRACTS {
            let code = store.get_account_code(info.code_hash).unwrap().unwrap();
            assert_eq!(code, Code::from_bytecode(code_of(i), &NativeCrypto));
            for slot in 0..i * 3 {
                let key = H256::from_low_u64_be(slot);
                let value = store.get_storage_at(0, address(i), key).unwrap();
                assert_eq!(value, Some(U256::from(slot * i + 1)));
            }
        }
    }
}

#[tokio::test]
async fn a_repacked_datadir_is_smaller_and_holds_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let (src, dst) = (dir.path().join("src"), dir.path().join("new/mainnet"));
    let mut store = Store::new(&src, EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis()).await.unwrap();
    assert!(
        repack_datadir(&src, &dst, PageFill::default()).is_err(),
        "a node is running on the source"
    );
    store.shutdown().await.unwrap();
    drop(store);
    std::fs::write(src.join("node.key"), [7; 32]).unwrap();
    assert!(!dst.exists(), "refused before anything is written");

    let before = files(&src);
    let report = repack_datadir(&src, &dst, PageFill::default()).unwrap();
    assert_eq!(files(&src), before, "the source is only read");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dst), 0o700);
        assert_eq!(mode(&dst.join("node.key")), 0o600);
    }
    assert!(report.state.1 <= report.state.0, "{report:?}");
    let raw: u64 = (0..CONTRACTS).map(|i| code_of(i).len() as u64).sum();
    assert!(report.code.1 * 4 < raw, "{report:?} of {raw}");
    assert!(
        repack_datadir(&src, &dst, PageFill::default()).is_err(),
        "not empty"
    );

    let check = || {
        let report = check_history_read_only(&dst, &IntegrityOptions::default()).unwrap();
        assert!(report.is_consistent(), "{report}");
    };
    check();
    let extra = Code::from_bytecode(code_of(CONTRACTS), &NativeCrypto);
    for restart in 0..3 {
        let store = Store::new(&dst, EngineType::EthrexDbPureRust).unwrap();
        store.load_initial_state().await.unwrap();
        assert_holds_genesis(&store).await;
        if restart == 0 {
            store.add_account_code(extra.clone()).await.unwrap();
        }
        assert_eq!(store.get_account_code(extra.hash).unwrap().unwrap(), extra);
        store.shutdown().await.unwrap();
    }
    check();
    let slab = CodeSlab::open_read_only(&dst.join("ethrexdb.code"), 0).unwrap();
    assert!(slab.is_compressed());
    slab.scrub_all().unwrap();
}

/// A bytecode file from before compression keeps its encoding, also for new code.
#[tokio::test]
async fn a_plain_bytecode_file_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ethrexdb.code");
    drop(CodeSlab::open_or_create(&path, 0).unwrap());
    let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis()).await.unwrap();
    store.shutdown().await.unwrap();
    drop(store);
    assert!(!CodeSlab::open_read_only(&path, 0).unwrap().is_compressed());
    let store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
    store.load_initial_state().await.unwrap();
    assert_holds_genesis(&store).await;
    store.shutdown().await.unwrap();
}

/// A stopped datadir with a genesis state.
async fn stopped(dir: &Path) {
    let mut store = Store::new(dir, EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis()).await.unwrap();
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn whatever_a_start_would_repair_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (src, dst) = (dir.path().join("base/src"), dir.path().join("dst"));
    std::fs::create_dir(dir.path().join("base")).unwrap();
    stopped(&src).await;
    let before = files(&src);
    let refused = |why: &str| {
        let error = repack_datadir(&src, &dst, PageFill::default()).unwrap_err();
        assert!(!dst.exists(), "{why}: {error}");
        println!("{why}: {error}");
    };
    for name in [
        "ethrexdb.journal",
        "ethrexdb.pivot_manifest",
        "ethrexdb.dat.prev",
        "ethrexdb.code.taint",
        "ethrexdb.new_kind_of_file",
        ".ethrex_transition_in_progress",
        ".ethrex_migration_in_progress",
        "../.ethrex_migration_in_progress",
        "rollup_store",
    ] {
        std::fs::write(src.join(name), b"x").unwrap();
        refused(name);
        std::fs::remove_file(src.join(name)).unwrap();
    }

    // Whole records are missing at the end, and no index tells.
    let code = src.join("ethrexdb.code");
    let index = src.join("ethrexdb.code.cidx");
    let whole = std::fs::read(&code).unwrap();
    let first = 64 + 40 + u32::from_le_bytes(whole[96..100].try_into().unwrap()) as usize;
    std::fs::write(&code, &whole[..first]).unwrap();
    std::fs::remove_file(&index).unwrap();
    refused("shorter bytecode file");
    std::fs::write(&code, &whole).unwrap();

    std::fs::write(&index, &before[&index]).unwrap();

    // A mount takes a missing version for one of a history alone.
    let metadata = src.join("metadata.json");
    std::fs::remove_file(&metadata).unwrap();
    refused("no schema version");
    std::fs::write(&metadata, &before[&metadata]).unwrap();
    // As in a fresh clone. The run must not make the file.
    std::fs::remove_file(src.join("LOCK")).unwrap();
    refused("no history lock");
    assert!(!src.join("LOCK").exists());
    std::fs::write(src.join("LOCK"), []).unwrap();

    let history = src.join("chain_history");
    std::fs::rename(&history, dir.path().join("away")).unwrap();
    refused("no history");
    std::fs::rename(dir.path().join("away"), &history).unwrap();

    #[cfg(unix)]
    {
        std::fs::rename(&code, dir.path().join("elsewhere.code")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere.code"), &code).unwrap();
        refused("symlinked bytecode");
        std::fs::remove_file(&code).unwrap();
        std::fs::rename(dir.path().join("elsewhere.code"), &code).unwrap();
    }
    assert_eq!(files(&src), before);
    repack_datadir(&src, &dst, PageFill::default()).unwrap();
}

#[tokio::test]
async fn the_new_datadir_cannot_overlap_the_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    stopped(&src).await;
    let before = files(&src);
    let mut bad = vec![
        src.clone(),
        src.join("new"),
        src.join("a/b"),
        dir.path().join("x/../src/new"),
        dir.path().to_owned(),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&src, dir.path().join("alias")).unwrap();
        bad.push(dir.path().join("alias/new"));
        std::os::unix::fs::symlink(dir.path().join("nowhere"), dir.path().join("dangling"))
            .unwrap();
        bad.push(dir.path().join("dangling"));
    }
    for dst in bad {
        assert!(
            repack_datadir(&src, &dst, PageFill::default()).is_err(),
            "{dst:?}"
        );
        assert_eq!(files(&src), before, "{dst:?}");
    }
}

/// What a crash before the last step leaves must not start as an empty node, whatever was written.
#[tokio::test]
async fn an_unfinished_copy_does_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    stopped(&src).await;
    let code = ["ethrexdb.code", "ethrexdb.code.cidx"];
    for (step, missing) in [
        ("state", &[][..]),
        ("index", &code[1..]),
        ("bytecode", &code[..]),
    ] {
        let dst = dir.path().join(step);
        repack_datadir(&src, &dst, PageFill::default()).unwrap();
        for name in ["ethrexdb.dat"].iter().chain(missing) {
            std::fs::remove_file(dst.join(name)).unwrap();
        }
        assert!(
            Store::new(&dst, EngineType::EthrexDbPureRust).is_err(),
            "{step}"
        );
        assert!(repack_datadir(&dst, &dir.path().join("again"), PageFill::default()).is_err());
    }
}

/// Another writer of the history alone must not change it while it is copied.
#[tokio::test]
async fn a_history_writer_keeps_the_repack_out() {
    let dir = tempfile::tempdir().unwrap();
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    stopped(&src).await;
    let writer = ethrex_storage::acquire_history_lock_guard(&src).unwrap();
    assert!(repack_datadir(&src, &dst, PageFill::default()).is_err());
    assert!(!dst.exists());
    drop(writer);
    repack_datadir(&src, &dst, PageFill::default()).unwrap();
    drop(ethrex_storage::acquire_history_lock_guard(&src).unwrap());
}

/// The index says what is copied. One from another file of the same length can pass every check of
/// its own and still leave out bytecode that the source has.
#[tokio::test]
async fn an_index_that_leaves_out_bytecode_is_refused() {
    use ethrex_storage::ethrexdb::key::keccak256;
    let dir = tempfile::tempdir().unwrap();
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    let mut store = Store::new(&src, EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis()).await.unwrap();
    for code in [[1u8], [2]] {
        let code = Code::from_bytecode(Bytes::from(code.to_vec()), &NativeCrypto);
        store.add_account_code(code).await.unwrap();
    }
    store.shutdown().await.unwrap();
    drop(store);
    let code = src.join("ethrexdb.code");

    // The other file has the first one-byte bytecode twice, and not the second.
    let durable = std::fs::read(&code).unwrap();
    let record = 40 + 4 + 1;
    let mut twice = durable.clone();
    let (first, second) = (durable.len() - 2 * record, durable.len() - record);
    twice.copy_within(first..second, second);
    let other = dir.path().join("other.code");
    std::fs::write(&other, &twice).unwrap();
    // Both get a third one, which in the source is not yet in the history.
    for path in [&code, &other] {
        let slab = CodeSlab::open_or_create(path, 0).unwrap();
        slab.put(keccak256(&[3]), &[3]).unwrap();
        slab.sync_and_save_index().unwrap();
        slab.scrub_all().unwrap();
    }
    std::fs::copy(
        CodeSlab::index_path_for(&other),
        CodeSlab::index_path_for(&code),
    )
    .unwrap();
    let slab = CodeSlab::open_read_only(&code, 0).unwrap();
    assert!(!slab.stats().recovered_from_scan && !slab.contains(keccak256(&[2])));
    drop(slab);

    let error = repack_datadir(&src, &dst, PageFill::default()).unwrap_err();
    assert!(error.to_string().contains("unindexed"), "{error}");
    assert!(!dst.exists());
    std::fs::remove_file(CodeSlab::index_path_for(&code)).unwrap();
    repack_datadir(&src, &dst, PageFill::default()).unwrap();
    let copy = CodeSlab::open_read_only(&dst.join("ethrexdb.code"), 0).unwrap();
    assert!((1..=3u8).all(|i| copy.contains(keccak256(&[i]))));
}

/// The filter tells the node which slots are empty. The copy gets one if the source has one.
#[tokio::test]
async fn the_empty_slot_filter_is_carried_over() {
    use ethrex_storage::ethrexdb::{Config, Database, PosixFileStore};
    let open = |dir: &Path| {
        let store = PosixFileStore::open(dir.join("ethrexdb.dat")).unwrap();
        Database::open(std::sync::Arc::new(store), Config::default()).unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    stopped(&src).await;
    for with_filter in [false, true] {
        if with_filter {
            let db = open(&src);
            db.build_storage_filter_l3_hot(1 << 20, 7).unwrap();
            assert!(
                db.save_storage_filter(&src.join("ethrexdb.dat.sflt"))
                    .unwrap()
            );
            db.shutdown().unwrap();
        }
        let dst = dir.path().join(format!("dst-{with_filter}"));
        repack_datadir(&src, &dst, PageFill::default()).unwrap();
        let db = open(&dst);
        let loaded = db
            .load_storage_filter(&dst.join("ethrexdb.dat.sflt"))
            .unwrap();
        assert_eq!(loaded.is_some(), with_filter);
        db.shutdown().unwrap();
    }
}

/// A datadir as an earlier release leaves it: dense anchors, plain bytecode, version 5.
async fn old_datadir(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    drop(CodeSlab::open_or_create(&dir.join("ethrexdb.code"), 0).unwrap());
    let mut store = Store::new(dir, EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis()).await.unwrap();
    store.shutdown().await.unwrap();
    drop(store);
    let (state, dense) = (dir.join("ethrexdb.dat"), dir.join("dense"));
    let source = PosixFileStore::open_read_only(&state).unwrap();
    let config = Config::default().async_checkpoint(false);
    let source = Database::open_read_only(std::sync::Arc::new(source), config).unwrap();
    source.migrate_to_v6(&dense, BulkConfig::default()).unwrap();
    drop(source);
    for name in [
        "ethrexdb.dat.lidx",
        "ethrexdb.dat.sflt",
        "ethrexdb.dat.hotpages",
    ] {
        let _ = std::fs::remove_file(dir.join(name));
    }
    std::fs::rename(&dense, &state).unwrap();
    set_version(dir, 5);
}

fn set_version(dir: &Path, version: u64) {
    let metadata = format!("{{\"schema_version\":{version}}}");
    std::fs::write(dir.join("metadata.json"), metadata).unwrap();
}

fn version(dir: &Path) -> Option<u64> {
    ethrex_storage::store::read_store_schema_version(dir).unwrap()
}

#[tokio::test]
async fn an_old_datadir_opens_keeps_its_formats_and_can_be_repacked() {
    let dir = tempfile::tempdir().unwrap();
    let [old, new, again] = ["old", "new", "again"].map(|name| dir.path().join(name));
    old_datadir(&old).await;
    let formats = [
        "old schema version",
        "dense Merkle anchors",
        "uncompressed bytecode",
    ];
    assert_eq!(what_is_not_compact(&old).unwrap(), formats);
    let extra = Code::from_bytecode(code_of(CONTRACTS), &NativeCrypto);
    for restart in 0..3 {
        let store = Store::new(&old, EngineType::EthrexDbPureRust).unwrap();
        store.load_initial_state().await.unwrap();
        assert_holds_genesis(&store).await;
        if restart == 0 {
            store.add_account_code(extra.clone()).await.unwrap();
        }
        assert_eq!(store.get_account_code(extra.hash).unwrap().unwrap(), extra);
        store.shutdown().await.unwrap();
        // So an earlier release can still open it.
        assert_eq!(version(&old), Some(5));
        assert_eq!(what_is_not_compact(&old).unwrap(), formats);
    }

    // Once from the old formats, and once from the compact ones.
    for (from, to) in [(&old, &new), (&new, &again)] {
        let before = files(from);
        repack_datadir(from, to, PageFill::default()).unwrap();
        assert_eq!(files(from), before, "the source is only read");
        assert_eq!(version(to), Some(6));
        assert_eq!(what_is_not_compact(to).unwrap(), [""; 0]);
        let report = check_history_read_only(to, &IntegrityOptions::default()).unwrap();
        assert!(report.is_consistent(), "{report}");
        let store = Store::new(to, EngineType::EthrexDbPureRust).unwrap();
        store.load_initial_state().await.unwrap();
        assert_holds_genesis(&store).await;
        assert_eq!(store.get_account_code(extra.hash).unwrap().unwrap(), extra);
        store.shutdown().await.unwrap();
    }
    // Only the mark is missing.
    set_version(&again, 5);
    assert_eq!(what_is_not_compact(&again).unwrap(), ["old schema version"]);
}
