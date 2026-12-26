#![cfg(feature = "ethrexdb")]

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

/// Seeds an EthrexDB hybrid datadir with [`seed_genesis_account`]'s genesis and closes it,
/// returning the genesis header and the seeded account's address.
#[cfg(feature = "ethrexdb")]
async fn seed_ethrexdb_genesis(
    dir: &std::path::Path,
) -> (ethrex_common::types::BlockHeader, Address) {
    let (genesis, addr, _slot, _val, _code) = seed_genesis_account();
    let header = genesis.get_block().header;
    let mut store = Store::new(dir, EngineType::EthrexDbHybrid).expect("open hybrid");
    store.add_initial_state(genesis).await.expect("add genesis");
    store.shutdown().await.expect("shutdown writer");
    (header, addr)
}

#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn raw_read_only_history_view_proof_reader_and_preview_branch_retain_datadir_lock() {
    use ethrex_storage::api::StorageBackend;
    use ethrex_storage::api::tables::HEADERS;
    use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
    use ethrex_storage::{EthrexDbConfig, hash_address};

    let dir = tempfile::tempdir().expect("tempdir");
    let (genesis_header, addr) = seed_ethrexdb_genesis(dir.path()).await;
    let open = || {
        EthrexDbHybridBackend::open_read_only(dir.path(), &EthrexDbConfig::default())
            .expect("raw open_read_only")
    };

    // A chain history read view keeps `.ethrex_datadir.lock` (`LOCK_SH`) held, and still
    // reads, after the backend that opened it drops.
    let raw_ro = open();
    let history_view = raw_ro.begin_history_read().expect("begin_history_read");
    drop(raw_ro);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "sole surviving chain history read view must retain .ethrex_datadir.lock"
    );
    assert!(
        history_view
            .first_key(HEADERS)
            .expect("read headers")
            .is_some(),
        "chain history read view must still read after the backend drops"
    );
    drop(history_view);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "exclusive lock must succeed once the chain history read view drops"
    );

    // A proof reader pinning the genesis state keeps the lock held, and still proves, after
    // the backend drops.
    let raw_ro = open();
    let reader = raw_ro
        .open_inline_merkle_v2_proof_reader(genesis_header.state_root)
        .expect("open proof reader")
        .expect("the genesis state must open a proof reader");
    drop(raw_ro);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "sole surviving proof reader must retain .ethrex_datadir.lock"
    );
    let proof = reader
        .prove_hashed(H256::from_slice(&hash_address(&addr)), &[])
        .expect("prove after the backend drops");
    assert_eq!(proof.account.expect("seeded account proven").nonce, 3);
    drop(reader);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "exclusive lock must succeed once the proof reader drops"
    );

    // A preview branch on the genesis block keeps the lock held, and still reads, after the
    // backend drops.
    let raw_ro = open();
    let branch = raw_ro
        .begin_flat_v2_preview_branch(
            genesis_header.number,
            genesis_header.hash(),
            genesis_header.state_root,
            1,
            1 << 20,
        )
        .expect("begin preview branch")
        .expect("the genesis block must open a preview branch");
    drop(raw_ro);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "sole surviving preview branch must retain .ethrex_datadir.lock"
    );
    assert_eq!(branch.state_root(), genesis_header.state_root);
    assert!(
        branch
            .account_storage_root(addr)
            .expect("storage root after the backend drops")
            .is_some(),
        "preview branch must still read the seeded account after the backend drops"
    );
    drop(branch);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "exclusive lock must succeed once the preview branch drops"
    );
}

/// Through `Store::open_read_only`, EthrexDB SHALL open a proof reader and a preview branch at
/// its durable tip, which prove and compute what the writable store did there, and each SHALL
/// keep an exclusive writer out after the read-only store drops, until the last of them drops.
#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn store_open_read_only_opens_proof_reader_and_preview_branch_that_retain_datadir_lock() {
    use ethrex_common::types::{AccountInfo, AccountUpdate};
    use ethrex_storage::{hash_address, hash_key};

    let dir = tempfile::tempdir().expect("tempdir");
    let (genesis, addr, slot, _val, code) = seed_genesis_account();
    let header = genesis.get_block().header;
    let account_hash = H256::from_slice(&hash_address(&addr));
    let slot_hash = H256::from_slice(&hash_key(&slot));
    let mut update = AccountUpdate::new(addr);
    update.info = Some(AccountInfo {
        code_hash: code.hash,
        balance: U256::from(4_000_000_000u64),
        nonce: 4,
    });
    update.added_storage.insert(slot, U256::from(0x4242u64));
    let updates = [update];
    let open_branch = |store: &Store| {
        store
            .begin_flat_v2_preview_branch(0, header.hash(), header.state_root, 1, 1 << 20)
            .expect("begin preview branch")
            .expect("the durable tip opens a preview branch")
    };

    // What the writable store proves and computes at its durable tip, the genesis block.
    let (expected_proof, expected_root) = {
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open hybrid");
        store.add_initial_state(genesis).await.expect("add genesis");
        let proof = store
            .open_inline_merkle_v2_proof_reader(header.state_root)
            .expect("open proof reader")
            .expect("the genesis state opens a proof reader")
            .prove_hashed(account_hash, &[slot_hash])
            .expect("prove on the writable store");
        let root = open_branch(&store)
            .apply_block(&updates)
            .expect("apply on the writable store");
        store.shutdown().await.expect("shutdown writer");
        (proof, root)
    };
    assert_ne!(expected_root, header.state_root);

    let ro = Store::open_read_only(dir.path()).expect("open read-only");
    assert_eq!(
        ro.inline_merkle_v2_durable_head_block(),
        Some((0, header.hash(), header.state_root))
    );
    let reader = ro
        .open_inline_merkle_v2_proof_reader(header.state_root)
        .expect("open proof reader")
        .expect("the durable tip opens a proof reader");
    let mut branch = open_branch(&ro);
    drop(ro);
    assert!(
        Store::new(dir.path(), EngineType::EthrexDbHybrid).is_err(),
        "a writer must fail closed while the proof reader and preview branch exist"
    );
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "the proof reader and preview branch must retain .ethrex_datadir.lock"
    );

    assert_eq!(reader.state_root(), header.state_root);
    let proof = reader
        .prove_hashed(account_hash, &[slot_hash])
        .expect("prove after the read-only store drops");
    assert_eq!(proof.account, expected_proof.account);
    assert_eq!(proof.account_proof, expected_proof.account_proof);
    assert_eq!(proof.storage_proofs, expected_proof.storage_proofs);
    assert_eq!(
        branch
            .apply_block(&updates)
            .expect("apply after the read-only store drops"),
        expected_root
    );
    drop(reader);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "the preview branch alone must retain .ethrex_datadir.lock"
    );
    drop(branch);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "an exclusive lock must succeed once the last handle drops"
    );
}

#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn read_only_backend_history_read_refuses_state_and_retains_datadir_lock() {
    use ethrex_storage::ReadOnlyBackend;
    use ethrex_storage::api::StorageBackend;
    use ethrex_storage::api::tables::{ACCOUNT_FLATKEYVALUE, HEADERS};
    use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
    use ethrex_storage::{EthrexDbConfig, hash_address};

    let dir = tempfile::tempdir().expect("tempdir");
    let (_genesis_header, addr) = seed_ethrexdb_genesis(dir.path()).await;
    let hashed_address: [u8; 32] = hash_address(&addr)
        .try_into()
        .expect("hashed address is 32 bytes");
    let ro = ReadOnlyBackend::new(std::sync::Arc::new(
        EthrexDbHybridBackend::open_read_only(dir.path(), &EthrexDbConfig::default())
            .expect("raw open_read_only"),
    ));

    // The full read view answers the seeded account from the state.
    let full_view = ro.begin_read().expect("begin_read");
    assert!(matches!(
        full_view.get_flat_account_typed(&hashed_address),
        Some(Ok(Some(_)))
    ));
    drop(full_view);

    // The history read view is the backend's chain history view: it reads the chain history
    // and refuses the state.
    let history_view = ro.begin_history_read().expect("begin_history_read");
    assert!(
        history_view
            .first_key(HEADERS)
            .expect("read headers")
            .is_some()
    );
    assert!(
        matches!(
            history_view.get_flat_account_typed(&hashed_address),
            Some(Err(_))
        ),
        "history read view must refuse typed account reads"
    );
    assert!(
        history_view
            .get(ACCOUNT_FLATKEYVALUE, &hashed_address)
            .is_err(),
        "history read view must refuse state table reads"
    );

    drop(ro);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_err(),
        "sole surviving history read view must retain .ethrex_datadir.lock"
    );
    drop(history_view);
    assert!(
        DatadirLock::try_acquire(dir.path()).is_ok(),
        "exclusive lock must succeed once the history read view drops"
    );
}

#[tokio::test]
async fn store_open_read_only_ethrexdb_pure_enforces_datadir_lock_live_writer_and_escaping_view_lifetime()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let (genesis, addr, slot, val, code) = seed_genesis_account();

    // 1. Seed a pure EthrexDB datadir and verify a live `Store::new(..., EthrexDB)` writer
    //    blocks `Store::open_read_only` directly (even without an outer CLI `DatadirLock`).
    {
        let mut store =
            Store::new(dir.path(), EngineType::EthrexDbPureRust).expect("open ethrexdb_pure");
        store.add_initial_state(genesis).await.expect("add genesis");
        assert!(
            Store::open_read_only(dir.path()).is_err(),
            "open_read_only must fail closed while a direct EthrexDB Store writer is open"
        );
        store.shutdown().await.expect("shutdown ethrexdb_pure");
    }

    // 2. When an outer CLI `DatadirLock` holds LOCK_EX, `Store::open_read_only` MUST fail closed,
    //    while `Store::new(..., EthrexDB)` in the SAME process upgrades and retains LOCK_EX so
    //    dropping the outer `DatadirLock` (and even dropping `Store` while an escaping writable
    //    trie remains alive) STILL blocks `Store::open_read_only`!
    {
        let cli_lock = DatadirLock::try_acquire(dir.path()).expect("acquire CLI DatadirLock");
        assert!(
            Store::open_read_only(dir.path()).is_err(),
            "open_read_only must fail closed while CLI DatadirLock holds LOCK_EX"
        );
        let store = Store::new(dir.path(), EngineType::EthrexDbPureRust)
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
        store.shutdown().await.expect("shutdown ethrexdb_pure");
        drop(store);
        assert!(
            Store::open_read_only(dir.path()).is_err(),
            "escaping writable trie must keep LOCK_EX held after Store drops"
        );
        drop(escaping_writable_trie);
    }

    // 3. Multiple concurrent read-only EthrexDB mounts succeed simultaneously with 0 writer threads.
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
        Store::new(dir.path(), EngineType::EthrexDbPureRust).is_err(),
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
        Store::new(dir.path(), EngineType::EthrexDbPureRust).is_err(),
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
        let mut store =
            Store::new(dir.path(), EngineType::EthrexDbPureRust).expect("open ethrexdb_pure");
        store.add_initial_state(genesis).await.expect("add genesis");
        store.shutdown().await.expect("shutdown ethrexdb_pure");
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
