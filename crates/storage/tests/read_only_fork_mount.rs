#![cfg(feature = "ethrexdb")]

use ethrex_common::{
    Address, H256, U256,
    types::{Code, Genesis, GenesisAccount},
};
use ethrex_storage::{EngineType, Store, ethrexdb};

#[tokio::test]
async fn store_open_read_only_mounts_ethrexdb_concurrently_and_blocks_live_writer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let addr = Address::from_low_u64_be(0xCAFE);
    let slot = H256::from_low_u64_be(7);
    let val = U256::from(0x1337u64);
    let bytecode =
        bytes::Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
    let code = Code::from_bytecode(bytecode.clone(), &ethrex_crypto::NativeCrypto);

    // 1. Initialize an EthrexDbHybrid store with genesis account + storage + code, flush & close.
    {
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open hybrid");
        let mut genesis = Genesis::default();
        genesis.alloc.insert(
            addr,
            GenesisAccount {
                code: bytecode.clone(),
                storage: [(U256::from_big_endian(slot.as_bytes()), val)]
                    .into_iter()
                    .collect(),
                balance: U256::from(5_000_000_000u64),
                nonce: 3,
            },
        );
        store.add_initial_state(genesis).await.expect("add genesis");
        store.shutdown().await.expect("shutdown writer");
    }

    let dat_path = dir.path().join("ethrexdb.dat");
    let before = std::fs::read(&dat_path).expect("read dat before");

    // 2. Open two concurrent read-only Stores on the same EthrexDB datadir.
    let ro1 = Store::open_read_only(dir.path()).expect("open ro1");
    let ro2 = Store::open_read_only(dir.path()).expect("open ro2");

    assert_eq!(ro1.get_latest_block_number().unwrap(), 0);
    assert_eq!(ro2.get_latest_block_number().unwrap(), 0);
    let info = ro1
        .get_account_info(0, addr)
        .await
        .expect("get account")
        .expect("account present");
    assert_eq!(info.nonce, 3);
    assert_eq!(info.balance, U256::from(5_000_000_000u64));
    assert_eq!(ro1.get_storage_at(0, addr, slot).unwrap(), Some(val));
    assert_eq!(ro1.get_account_code(info.code_hash).unwrap().unwrap(), code);

    // 3. Direct EthrexDB StateBranch works on read-only Store!
    let db = ro1.ethrexdb_database().expect("ethrexdb handle");
    assert!(db.is_read_only());
    let branch = db
        .begin_branch(ethrexdb::At::Head, ethrexdb::BranchLimits::default())
        .expect("begin_branch");
    assert_eq!(branch.block().number, 0);

    // 4. Attempting to open a live writer while read-only LOCK_SH mounts exist MUST fail closed.
    let writer_err = Store::new(dir.path(), EngineType::EthrexDbHybrid);
    assert!(
        writer_err.is_err(),
        "writer must fail closed while LOCK_SH readers hold ethrexdb.dat"
    );

    drop(branch);
    drop(db);
    drop(ro1);
    drop(ro2);

    // 5. Zero bytes written to ethrexdb.dat!
    assert_eq!(before, std::fs::read(&dat_path).expect("read dat after"));
}
