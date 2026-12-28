//! `repack_datadir` writes a datadir that a node opens, extends and checks like the original.
#![cfg(feature = "ethrexdb")]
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
    ethrexdb::CodeSlab,
    integrity::{IntegrityOptions, check_history_read_only},
    repack::{PageFill, repack_datadir},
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
    std::fs::remove_dir_all(&dst).ok();

    let before = files(&src);
    let report = repack_datadir(&src, &dst, PageFill::default()).unwrap();
    assert_eq!(files(&src), before, "the source is only read");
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
