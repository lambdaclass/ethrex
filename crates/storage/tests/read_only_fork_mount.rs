#![cfg(feature = "rocksdb")]

use std::fs::OpenOptions;
use std::sync::atomic::AtomicBool;

use ethrex_common::{
    Address, H256, U256,
    types::{Block, Code, Genesis, GenesisAccount},
};
use ethrex_storage::{DATADIR_LOCK_FILENAME, DatadirLock, EngineType, Store};

fn seed_genesis_account() -> (Genesis, Address, H256, U256, Code) {
    let addr = Address::from_low_u64_be(0xCAFE);
    let slot = H256::from_low_u64_be(7);
    let val = U256::from(0x1337u64);
    let bytecode =
        bytes::Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
    let code = Code::from_bytecode(bytecode.clone(), &ethrex_crypto::NativeCrypto);

    let mut genesis = Genesis::default();
    genesis.alloc.insert(
        addr,
        GenesisAccount {
            code: bytecode,
            storage: [(U256::from_big_endian(slot.as_bytes()), val)]
                .into_iter()
                .collect(),
            balance: U256::from(5_000_000_000u64),
            nonce: 3,
        },
    );
    (genesis, addr, slot, val, code)
}

#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn store_open_read_only_mounts_ethrexdb_concurrently_and_blocks_live_writer() {
    use ethrex_storage::ethrexdb;

    let dir = tempfile::tempdir().expect("tempdir");
    let (genesis, addr, slot, val, code) = seed_genesis_account();

    // 1. Initialize an EthrexDbHybrid store with genesis account + storage + code, flush & close.
    {
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open hybrid");
        store.add_initial_state(genesis).await.expect("add genesis");
        store.shutdown().await.expect("shutdown writer");
    }

    let dat_path = dir.path().join("ethrexdb.dat");
    let hotpages_path = ethrexdb::default_hot_pages_path(&dat_path);
    let _ = std::fs::remove_file(&hotpages_path);
    let before = std::fs::read(&dat_path).expect("read dat before");

    // 2. Open two concurrent read-only Stores on the same EthrexDB datadir.
    let ro1 = Store::open_read_only(dir.path()).expect("open ro1");
    let ro2 = Store::open_read_only(dir.path()).expect("open ro2");

    // Safety invariant (a): read_only flag set and ZERO background writer threads spawned.
    assert!(ro1.is_read_only());
    assert!(ro2.is_read_only());
    assert_eq!(ro1.background_thread_count(), 0);
    assert_eq!(ro2.background_thread_count(), 0);

    assert_eq!(ro1.get_latest_block_number().expect("latest"), 0);
    assert_eq!(ro2.get_latest_block_number().expect("latest"), 0);
    let info = ro1
        .get_account_info(0, addr)
        .await
        .expect("get account")
        .expect("account present");
    assert_eq!(info.nonce, 3);
    assert_eq!(info.balance, U256::from(5_000_000_000u64));
    assert_eq!(ro1.get_storage_at(0, addr, slot).expect("slot"), Some(val));
    assert_eq!(
        ro1.get_account_code(info.code_hash)
            .expect("code")
            .expect("code present"),
        code
    );
    assert_eq!(
        ro1.get_code_metadata(info.code_hash)
            .expect("code metadata")
            .expect("code metadata present")
            .length,
        code.len() as u64
    );

    // Safety invariant (b): fail-closed ReadOnlyBackend & Store guards reject all write APIs.
    assert!(ro1.add_block(Block::default()).await.is_err());
    assert!(ro1.add_account_code(code.clone()).await.is_err());
    assert!(ro1.clear_snap_state().await.is_err());
    assert!(ro1.load_initial_state().await.is_err());
    assert!(ro1.spawn_background_flush_all_cfs().is_err());
    assert!(
        ro1.save_hot_pages_cancellable(&AtomicBool::new(false), &mut || true)
            .is_err()
    );

    // 3. Restricted, lock-retaining ReadOnlyEthrexDb & ReadOnlyStateBranch work on read-only Store!
    let db = ro1.read_only_ethrexdb().expect("read_only_ethrexdb handle");
    assert!(db.is_read_only());
    let branch = db
        .begin_branch(ethrexdb::At::Head, ethrexdb::BranchLimits::default())
        .expect("begin_branch");
    assert_eq!(branch.block().number, 0);
    assert_eq!(branch.state_root(), db.head_block().state_root);
    let _proof = branch
        .get_proof_v6(ethrexdb::AccountHash(ethrexdb::H256([0u8; 32])), &[])
        .expect("get_proof_v6 on ReadOnlyStateBranch");
    let forked_branch = branch.fork();

    // 4. Attempting to open a live writer OR acquire exclusive DatadirLock MUST fail closed.
    let writer_err = Store::new(dir.path(), EngineType::EthrexDbHybrid);
    assert!(
        writer_err.is_err(),
        "writer must fail closed while LOCK_SH readers hold ethrexdb.dat"
    );
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "exclusive DatadirLock must fail closed while read-only mount holds LOCK_SH"
    );

    // Shutdown on read-only mount succeeds cleanly with zero writes (no hotpages sidecar!).
    ro1.shutdown().await.expect("ro1 shutdown");
    ro2.shutdown().await.expect("ro2 shutdown");
    assert!(
        !hotpages_path.exists(),
        "read-only shutdown must never write ethrexdb.hotpages"
    );

    // Dropping both Stores while ReadOnlyEthrexDb and ReadOnlyStateBranch survive MUST still keep
    // `.ethrex_datadir.lock` (`LOCK_SH`) held until EVERY handle drops!
    drop(ro1);
    drop(ro2);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "surviving ReadOnlyEthrexDb / ReadOnlyStateBranch must retain .ethrex_datadir.lock"
    );

    drop(db);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "surviving ReadOnlyStateBranch must retain .ethrex_datadir.lock after ReadOnlyEthrexDb drops"
    );

    drop(branch);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "surviving forked ReadOnlyStateBranch must retain .ethrex_datadir.lock"
    );
    drop(forked_branch);

    // Once all stores, db handles, and branches drop, exclusive DatadirLock succeeds again.
    let _lock = DatadirLock::try_acquire(dir.path())
        .expect("exclusive lock must succeed after all read-only mounts and branches drop");

    // 5. Zero bytes written to ethrexdb.dat!
    assert_eq!(before, std::fs::read(&dat_path).expect("read dat after"));
}

#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn raw_ethrexdb_hybrid_open_read_only_blocks_pivot_and_supports_external_code_slab() {
    use ethrex_storage::api::{BulkSlotIter, FlatStateSlotOpener, StorageBackend};
    use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
    use ethrex_storage::{EthrexDbConfig, StoreConfig};

    struct EmptySlots;
    impl FlatStateSlotOpener for EmptySlots {
        fn open_slots(
            &self,
            _account_hash: H256,
        ) -> Result<BulkSlotIter<'_>, ethrex_storage::error::StoreError> {
            Ok(Box::new(std::iter::empty()))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let ext_slab_dir = tempfile::tempdir().expect("ext slab dir");
    let ext_slab_path = ext_slab_dir.path().join("external.code");
    let (genesis, addr, _slot, _val, code) = seed_genesis_account();

    // Seed EthrexDbHybrid with an external CodeSlab path persisted in MISC_VALUES.
    let cfg = StoreConfig {
        ethrexdb: EthrexDbConfig {
            code_slab: Some(true),
            code_slab_path: Some(ext_slab_path.clone()),
            ..Default::default()
        },
        ..Default::default()
    };
    {
        let mut store = Store::new_with_config(dir.path(), EngineType::EthrexDbHybrid, cfg)
            .expect("open hybrid with external slab");
        store.add_initial_state(genesis).await.expect("add genesis");
        store.shutdown().await.expect("shutdown hybrid");
    }
    assert!(ext_slab_path.exists(), "external code slab should exist");

    // Read-only mount without explicitly passing code_slab_path MUST auto-resolve persisted slab.
    let ro_store = Store::open_read_only(dir.path()).expect("open read-only with persisted slab");
    let info = ro_store
        .get_account_info(0, addr)
        .await
        .expect("get account")
        .expect("account present");
    assert_eq!(
        ro_store
            .get_account_code(info.code_hash)
            .expect("get code")
            .expect("code from external slab"),
        code
    );
    drop(ro_store);

    // Raw EthrexDbHybridBackend::open_read_only also enforces immutable fail-closed write guards.
    let raw_ro = EthrexDbHybridBackend::open_read_only(dir.path(), &EthrexDbConfig::default())
        .expect("raw open_read_only");
    assert!(raw_ro.begin_write().is_err());
    assert!(raw_ro.flush_for_shutdown().is_err());
    assert!(raw_ro.flush_code_slab().is_err());
    assert!(raw_ro.lock_v2_branch_mutation().is_err());
    assert!(!raw_ro.inline_merkle_v2_can_extend_root(H256::zero()));
    assert_eq!(raw_ro.inline_merkle_v2_rollback_window(), 0);
    assert!(
        raw_ro
            .stage_inline_merkle_v2_pivot(
                1,
                H256::zero(),
                None,
                false,
                Box::new(std::iter::empty()),
                &EmptySlots,
            )
            .is_err()
    );
    assert!(
        raw_ro
            .open_inline_merkle_v2_sharded_bulk_session(&[(0, 255)])
            .is_err()
    );
    assert!(raw_ro.rollback_pending_pivot_installation().is_err());
    assert!(
        raw_ro
            .complete_pivot_installation(0, H256::zero(), H256::zero())
            .is_err()
    );
    assert!(
        raw_ro
            .save_hot_pages_cancellable(&AtomicBool::new(false), &mut || true)
            .is_err()
    );
    // Direct EthrexDbHybridBackend::open_read_only retains `.ethrex_datadir.lock` (`LOCK_SH`)
    // independently on each escaping handle (read view, state locked view, history locked view,
    // and `read_only_ethrexdb()`), releasing `LOCK_SH` only once that sole surviving handle drops.
    let raw_ro_view = raw_ro.begin_read().expect("raw_ro begin_read");
    drop(raw_ro);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "sole surviving raw_ro read view must retain .ethrex_datadir.lock"
    );
    drop(raw_ro_view);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "exclusive lock must succeed once sole raw_ro read view drops"
    );

    let raw_ro = EthrexDbHybridBackend::open_read_only(dir.path(), &EthrexDbConfig::default())
        .expect("raw open_read_only for state locked view");
    let raw_ro_locked_state = raw_ro
        .begin_locked(ethrex_storage::api::tables::ACCOUNT_TRIE_NODES)
        .expect("raw_ro begin_locked state");
    drop(raw_ro);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "sole surviving raw_ro state locked view must retain .ethrex_datadir.lock"
    );
    drop(raw_ro_locked_state);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "exclusive lock must succeed once sole raw_ro state locked view drops"
    );

    let raw_ro = EthrexDbHybridBackend::open_read_only(dir.path(), &EthrexDbConfig::default())
        .expect("raw open_read_only for history locked view");
    let raw_ro_locked_history = raw_ro
        .begin_locked(ethrex_storage::api::tables::HEADERS)
        .expect("raw_ro begin_locked history");
    drop(raw_ro);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "sole surviving raw_ro history locked view must retain .ethrex_datadir.lock"
    );
    drop(raw_ro_locked_history);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "exclusive lock must succeed once sole raw_ro history locked view drops"
    );

    let raw_ro = EthrexDbHybridBackend::open_read_only(dir.path(), &EthrexDbConfig::default())
        .expect("raw open_read_only for read_only_ethrexdb");
    let raw_ro_db = raw_ro
        .read_only_ethrexdb()
        .expect("raw_ro read_only_ethrexdb");
    drop(raw_ro);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "sole surviving raw_ro ReadOnlyEthrexDb must retain .ethrex_datadir.lock"
    );
    drop(raw_ro_db);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "exclusive lock must succeed once sole raw_ro ReadOnlyEthrexDb drops"
    );

    // Truncating the required persisted external CodeSlab to 0 bytes MUST fail closed.
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&ext_slab_path)
        .expect("truncate external slab to 0 bytes");
    assert!(
        Store::open_read_only(dir.path()).is_err(),
        "read-only mount must fail closed when persisted external CodeSlab is 0 bytes"
    );

    // Removing the required persisted external CodeSlab MUST cause read-only mount to fail closed.
    std::fs::remove_file(&ext_slab_path).expect("remove external slab");
    assert!(
        Store::open_read_only(dir.path()).is_err(),
        "read-only mount must fail closed when persisted external CodeSlab is missing"
    );
}

#[tokio::test]
async fn store_open_read_only_rocksdb_enforces_datadir_lock_live_writer_and_escaping_view_lifetime()
{
    let dir = tempfile::tempdir().expect("tempdir");
    let (genesis, addr, slot, val, code) = seed_genesis_account();

    // 1. Seed a legacy RocksDB datadir and verify a live `Store::new(..., RocksDB)` writer
    //    blocks `Store::open_read_only` directly (even without an outer CLI `DatadirLock`).
    {
        let mut store = Store::new(dir.path(), EngineType::RocksDB).expect("open rocksdb");
        store.add_initial_state(genesis).await.expect("add genesis");
        assert!(
            Store::open_read_only(dir.path()).is_err(),
            "open_read_only must fail closed while a direct RocksDB Store writer is open"
        );
        store.shutdown().await.expect("shutdown rocksdb");
    }

    // 2. When an outer CLI `DatadirLock` holds LOCK_EX, `Store::open_read_only` MUST fail closed,
    //    while `Store::new(..., RocksDB)` in the SAME process upgrades and retains LOCK_EX so
    //    dropping the outer `DatadirLock` (and even dropping `Store` while an escaping writable
    //    trie remains alive) STILL blocks `Store::open_read_only`!
    {
        let cli_lock = DatadirLock::try_acquire(dir.path()).expect("acquire CLI DatadirLock");
        assert!(
            Store::open_read_only(dir.path()).is_err(),
            "open_read_only must fail closed while CLI DatadirLock holds LOCK_EX"
        );
        let store = Store::new(dir.path(), EngineType::RocksDB)
            .expect("Store::new in same process must cooperate with outer CLI DatadirLock");
        // Drop the outer CLI lock while Store is still alive: Store's backend MUST retain LOCK_EX!
        drop(cli_lock);
        assert!(
            Store::open_read_only(dir.path()).is_err(),
            "dropping outer CLI DatadirLock while writable Store is alive must NOT release LOCK_EX"
        );
        let header0 = store
            .get_block_header(0)
            .expect("header 0")
            .expect("header 0 present");
        let escaping_writable_trie = store
            .open_direct_state_trie(header0.state_root)
            .expect("open writable trie");
        store.shutdown().await.expect("shutdown rocksdb");
        drop(store);
        assert!(
            Store::open_read_only(dir.path()).is_err(),
            "escaping writable trie must keep LOCK_EX held after Store drops"
        );
        drop(escaping_writable_trie);
    }

    // 3. Multiple concurrent read-only RocksDB mounts succeed simultaneously with 0 writer threads.
    let mut ro1 = Store::open_read_only(dir.path()).expect("open ro1");
    let ro2 = Store::open_read_only(dir.path()).expect("open ro2");

    // Failed `set_chain_config` on read-only store must NOT alter in-memory ChainConfig.
    let orig_chain_id = ro1.get_chain_config().chain_id;
    let mut bogus_cfg = ro1.get_chain_config();
    bogus_cfg.chain_id = orig_chain_id.wrapping_add(999);
    assert!(ro1.set_chain_config(&bogus_cfg).await.is_err());
    assert_eq!(ro1.get_chain_config().chain_id, orig_chain_id);

    assert!(ro1.is_read_only());
    assert!(ro2.is_read_only());
    assert_eq!(ro1.background_thread_count(), 0);
    assert_eq!(ro2.background_thread_count(), 0);

    let info = ro1
        .get_account_info(0, addr)
        .await
        .expect("get account")
        .expect("account present");
    assert_eq!(info.nonce, 3);
    assert_eq!(info.balance, U256::from(5_000_000_000u64));
    assert_eq!(ro1.get_storage_at(0, addr, slot).expect("slot"), Some(val));
    assert_eq!(
        ro1.get_account_code(info.code_hash)
            .expect("code")
            .expect("code present"),
        code
    );
    assert_eq!(
        ro1.get_code_metadata(info.code_hash)
            .expect("code metadata")
            .expect("code metadata present")
            .length,
        code.len() as u64
    );

    // Fail-closed ReadOnlyBackend & Store guards reject every write path.
    assert!(ro1.add_block(Block::default()).await.is_err());
    assert!(ro1.add_account_code(code).await.is_err());
    assert!(ro1.clear_snap_state().await.is_err());
    assert!(ro1.load_initial_state().await.is_err());
    assert!(ro1.spawn_background_flush_all_cfs().is_err());
    assert!(
        ro1.save_hot_pages_cancellable(&AtomicBool::new(false), &mut || true)
            .is_err()
    );
    ro1.wait_for_persistence_idle()
        .await
        .expect("read-only wait_for_persistence_idle");

    // 4. While ro1/ro2 are mounted, BOTH `DatadirLock::try_acquire` AND direct `Store::new` MUST
    //    fail closed.
    assert!(DatadirLock::try_acquire(dir.path()).is_err());
    assert!(
        Store::new(dir.path(), EngineType::RocksDB).is_err(),
        "direct Store::new must fail closed while read-only mounts hold LOCK_SH"
    );

    // 5. Escaping read handles (`open_direct_state_trie`) MUST keep LOCK_SH held even after both
    //    `Store` instances are dropped!
    let header0 = ro1
        .get_block_header(0)
        .expect("header 0")
        .expect("header 0 present");
    let escaping_trie = ro1
        .open_direct_state_trie(header0.state_root)
        .expect("open_direct_state_trie");

    ro1.shutdown().await.expect("ro1 shutdown");
    ro2.shutdown().await.expect("ro2 shutdown");
    drop(ro1);
    drop(ro2);

    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "escaping trie handle must keep LOCK_SH held after Store drops"
    );
    assert!(
        Store::new(dir.path(), EngineType::RocksDB).is_err(),
        "direct Store::new must stay blocked while escaping trie handle is alive"
    );

    drop(escaping_trie);
    let _lock = DatadirLock::try_acquire(dir.path())
        .expect("exclusive lock succeeds once Store and all escaping handles drop");
}

#[cfg(unix)]
#[tokio::test]
async fn store_open_read_only_on_0555_directory_requires_existing_lock_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let (genesis, addr, _slot, _val, _code) = seed_genesis_account();
    {
        let mut store = Store::new(dir.path(), EngineType::RocksDB).expect("open rocksdb");
        store.add_initial_state(genesis).await.expect("add genesis");
        store.shutdown().await.expect("shutdown rocksdb");
    }

    let lock_path = dir.path().join(DATADIR_LOCK_FILENAME);
    assert!(
        lock_path.exists(),
        "Store::new creates .ethrex_datadir.lock so read-only 0555 mounts succeed zero-write"
    );

    // 1. Make datadir `0555` WITH `.ethrex_datadir.lock` present -> succeeds strictly O_RDONLY!
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555))
        .expect("chmod 0555");
    {
        let ro = Store::open_read_only(dir.path()).expect("open read-only on 0555 dir with lock");
        assert!(ro.is_read_only());
        assert_eq!(ro.background_thread_count(), 0);
        assert!(
            ro.get_account_info(0, addr)
                .await
                .expect("get account")
                .is_some()
        );
        ro.shutdown().await.expect("shutdown");
    }

    // 2. Remove `.ethrex_datadir.lock` and re-apply `0555` -> MUST fail closed (when non-root)
    //    rather than silently mounting unlocked!
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
        .expect("chmod 0755");
    std::fs::remove_file(&lock_path).expect("remove lock file");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555))
        .expect("chmod 0555");

    let probe_ro = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.path().join(".ro_probe"));
    let enforced_ro = matches!(
        probe_ro,
        Err(ref e) if e.kind() == std::io::ErrorKind::PermissionDenied
    );
    if probe_ro.is_ok() {
        let _ = std::fs::remove_file(dir.path().join(".ro_probe"));
    }

    if enforced_ro {
        assert!(
            Store::open_read_only(dir.path()).is_err(),
            "read-only mount on non-writable directory missing .ethrex_datadir.lock must fail closed"
        );
        assert!(
            !lock_path.exists(),
            "failed mount must not create .ethrex_datadir.lock"
        );
    }

    // Restore permissions so tempdir cleanup succeeds cleanly.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
        .expect("chmod 0755");
}
