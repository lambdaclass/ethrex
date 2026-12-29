//! The database of an archive node is not opened without its archive: blocks executed that way
//! would be missing from the archive for good.

mod common;

use std::{path::Path, sync::Arc};

use common::{load_genesis, make_canonical};
use ethrex_archive::{ArchiveMode, RocksDbArchiveStore};
use ethrex_blockchain::Blockchain;
use ethrex_common::types::BlockNumber;
use ethrex_storage::{
    ArchiveBackend, EngineType, MissingArchive, Store, StoreConfig, error::StoreError,
};

/// Opens the database at `dir`, with the archive at `archive` attached, if given.
async fn open(
    dir: &Path,
    engine: EngineType,
    archive: Option<&Path>,
    missing_archive: MissingArchive,
) -> Result<Store, StoreError> {
    let config = StoreConfig {
        archive: archive.map(|path| {
            let archive = RocksDbArchiveStore::open(path, ArchiveMode::Plain).expect("archive");
            Arc::new(archive) as Arc<dyn ArchiveBackend>
        }),
        missing_archive,
        ..StoreConfig::with_rocksdb_block_cache_size(64 * 1024 * 1024)
    };
    let mut store = Store::new_with_config(dir, engine, config)?;
    store.add_initial_state(load_genesis()).await?;
    common::wait_for_flat_key_values(&store).await;
    Ok(store)
}

/// Executes blocks up to `last`, leaves their state on disk, and closes the database.
async fn extend_and_close(store: Store, last: BlockNumber) {
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut head = (*store.get_latest_block_header()).clone();
    while head.number < last {
        let block = common::extend_chain(&store, &blockchain, &head, head.number + 1, 12)
            .pop()
            .expect("a block");
        head = block.header;
        make_canonical(&store, std::slice::from_ref(&head)).await;
    }
    store.commit_through_head().await.expect("commit");
    assert_eq!(store.disk_edge_block().expect("edge"), Some(last));
    store.shutdown().await.expect("shut down");
}

fn assert_refused(opened: Result<Store, StoreError>) {
    match opened {
        Err(StoreError::ArchiveNotAttached) => {}
        Err(error) => panic!("refused for another reason: {error}"),
        Ok(_) => panic!("opened without its archive"),
    }
}

/// A database whose archive is not given, inside the data directory or anywhere else, SHALL not
/// open, and SHALL open with it afterwards as if nothing had been tried. Giving the archive up
/// SHALL take asking for it, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_does_not_open_without_its_archive() {
    use MissingArchive::{Allow, Detach, Refuse};

    for engine in [EngineType::RocksDB, EngineType::EthrexDbHybrid] {
        for relocated in [false, true] {
            let case = format!("{engine:?}, relocated: {relocated}");
            let dir = tempfile::tempdir().expect("temp dir");
            let db = dir.path().join("db");
            let archive = if relocated {
                dir.path().join("elsewhere")
            } else {
                db.join("archive")
            };
            std::fs::create_dir_all(&db).expect("create");
            let store = open(&db, engine, Some(&archive), Refuse)
                .await
                .expect(&case);
            extend_and_close(store, 4).await;

            // What starting EthrexDB cleans up, unless the open is refused first.
            let leftover = db.join("ethrexdb.pivot_manifest.tmp.7");
            if engine == EngineType::EthrexDbHybrid {
                std::fs::write(&leftover, b"x").expect("write");
            }
            let edge = || {
                let store = Store::open_read_only(&db).expect("read only");
                store.disk_edge_block_and_hash().expect("edge")
            };
            let before = edge();
            assert_eq!(before.expect("an edge").0, 4, "{case}");
            assert_refused(open(&db, engine, None, Refuse).await);
            // As `import` opens it, which knows of no archive at all.
            assert_refused(Store::new(&db, engine));
            assert_eq!(edge(), before, "{case}");
            if engine == EngineType::EthrexDbHybrid {
                assert!(leftover.exists(), "{case}: the refusal came too late");
            }

            // A tool that executes nothing leaves it an archive node's.
            let store = open(&db, engine, None, Allow).await.expect(&case);
            assert!(!store.has_archive());
            store.shutdown().await.expect("shut down");
            drop(store);
            assert_refused(open(&db, engine, None, Refuse).await);

            let store = open(&db, engine, Some(&archive), Refuse)
                .await
                .expect(&case);
            extend_and_close(store, 6).await;
            let store = open(&db, engine, Some(&archive), Refuse)
                .await
                .expect(&case);
            for number in 0..=6 {
                let root = store
                    .get_block_header(number)
                    .expect("read")
                    .expect("header")
                    .state_root;
                let view = store.archived_state_view_at(number, root).expect("read");
                assert!(view.is_some(), "{case}: block {number}");
            }
            store.shutdown().await.expect("shut down");
            drop(store);

            let store = open(&db, engine, None, Detach).await.expect(&case);
            extend_and_close(store, 7).await;
            let store = open(&db, engine, None, Refuse).await.expect(&case);
            store.shutdown().await.expect("shut down");
            drop(store);
            // The archive misses a block now, and cannot come back.
            let error = match open(&db, engine, Some(&archive), Refuse).await {
                Ok(_) => panic!("{case}: took an archive with a gap"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("archive"), "{case}: {error}");
            // The database was tied to it before the two were compared, as nothing could tell
            // otherwise that an archive was started if that is where the node stops.
            assert_eq!(
                ethrex_storage::has_archive_read_only(&db).expect("read"),
                Some(true),
                "{case}"
            );
            assert_refused(open(&db, engine, None, Refuse).await);
            let store = open(&db, engine, None, Detach).await.expect(&case);
            assert!(!store.belongs_to_archive_node().expect("read"), "{case}");
            store.shutdown().await.expect("shut down");
        }
    }
}

/// A database an archive was anchored at SHALL need that archive from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anchoring_an_archive_ties_the_database_to_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (db, archive_dir) = (dir.path().join("db"), dir.path().join("archive"));
    let engine = EngineType::EthrexDbHybrid;
    let store = open(&db, engine, None, MissingArchive::Refuse)
        .await
        .expect("a plain database");
    extend_and_close(store, 3).await;

    let store = open(&db, engine, None, MissingArchive::Allow)
        .await
        .expect("open");
    let archive = RocksDbArchiveStore::open(&archive_dir, ArchiveMode::Plain).expect("archive");
    let (anchored, _, _) = store
        .anchor_archive_at_current_head(&archive)
        .expect("anchor");
    assert_eq!(anchored, 3);
    drop(archive);
    store.shutdown().await.expect("shut down");
    drop(store);

    assert_refused(open(&db, engine, None, MissingArchive::Refuse).await);
    let store = open(&db, engine, Some(&archive_dir), MissingArchive::Refuse)
        .await
        .expect("open with the archive");
    extend_and_close(store, 5).await;
}

/// The caches of an archive node SHALL be the defaults for a host that keeps one, unless they are
/// configured.
#[test]
fn configured_caches_win_over_those_an_archive_node_gets() {
    let open = |configured: bool| {
        let dir = tempfile::tempdir().expect("temp dir");
        let archive = RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Plain)
            .expect("archive");
        let mut config = StoreConfig {
            archive: Some(Arc::new(archive)),
            ..StoreConfig::with_rocksdb_block_cache_size(64 * 1024 * 1024)
        };
        if configured {
            config.code_cache_size = Some(32 << 20);
            config.ethrexdb.flat_cache_mib = Some(64);
        }
        let store =
            Store::new_with_config(dir.path(), EngineType::EthrexDbHybrid, config).expect("open");
        let flat = store.flat_state_cache_budget();
        (
            store.code_cache_budget_bytes(),
            flat.slot_bytes,
            flat.account_bytes,
        )
    };
    assert_eq!(open(true), (32 << 20, 48 << 20, 16 << 20));
    let memory = ethrex_storage::detected_memory_limit_bytes();
    let default = ethrex_storage::EthrexDbMemoryBudget::for_host(memory, true, false);
    let flat = default.flat_state;
    assert_eq!(
        open(false),
        (
            default.code_cache_bytes,
            flat.slot_bytes,
            flat.account_bytes
        )
    );
}
