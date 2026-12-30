//! End-to-end tests for snap/1 and snap/2 synchronization directly into `EthrexDbHybrid`
//! (Format v6 inline-Merkle), verifying:
//! 1. Exact state root match and bounded-memory streaming on multi-thousand-slot contracts.
//! 2. Safe failure handling: mismatched state root never corrupts or activates partial DB.
//! 3. Full loopback snap/1 -> `EthrexDbHybrid` ingestion, scratch cleanup, close + reopen from
//!    disk without re-syncing, live block execution, invalid-block rollback, and real 1-block reorg.

use super::{SnapBlockSyncState, SyncDiagnostics, SyncError, snap_sync, snap2};
use crate::snap::test_faults::{Lie, make_liar};
use crate::{
    network::{P2PContext, serve_p2p_requests},
    peer_handler::PeerHandler,
    peer_table::{PeerTableServer, PeerTableServerProtocol as _},
    rlpx::initiator::{RLPxInitiator, RlpxInitiatorProtocol as _},
    types::{NetworkConfig, Node},
    utils::{
        current_unix_time, dump_accounts_to_file, dump_storages_to_file,
        public_key_from_signing_key,
    },
};
use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{
        AccountInfo, AccountState, AccountUpdate, Block, BlockHeader, EIP1559Transaction, Genesis,
        GenesisAccount, Transaction, TxKind,
    },
    utils::keccak,
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_storage::{EngineType, Store, StoreConfig};
use secp256k1::SecretKey;
use std::{collections::BTreeMap, net::Ipv4Addr, path::Path, sync::Arc, time::Duration};
use tokio::sync::RwLock;
use tokio_util::task::TaskTracker;

fn load_l1_genesis_full() -> Genesis {
    Genesis::try_from(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/genesis/l1.json"
    )))
    .expect("load l1 genesis")
}

fn load_l1_genesis_clean() -> Genesis {
    let mut genesis = load_l1_genesis_full();
    genesis.alloc.clear();
    genesis
}

fn open_hybrid_store(path: &Path) -> Store {
    Store::new_with_config(
        path,
        EngineType::EthrexDbPureRust,
        StoreConfig {
            history_cache_size: 64 * 1024 * 1024,
            ..Default::default()
        },
    )
    .expect("open ethrexdb hybrid")
}

/// Checks that `store`, reopened after a clean shutdown at canonical block 4 that sealed nothing
/// past block 2, executes the blocks in between again, as node startup does, and can then replace
/// block 4 by a sibling.
async fn assert_replays_and_reorgs_the_tip(store: &Store, chain: &Blockchain) {
    assert_eq!(
        store.reconcile_v2_head_on_startup(false).unwrap(),
        ethrex_storage::V2StartupReconcileOutcome::ReplayableLag {
            durable_number: 2,
            rocks_latest: 4,
        }
    );
    for number in 3..=4 {
        let block = store.get_block_by_number(number).await.unwrap().unwrap();
        chain.add_block_pipeline(block, None).expect("replay");
    }
    assert_eq!(store.inline_merkle_v2_rollback_floor(), Some(2));

    let parent = store.get_block_header(3).unwrap().expect("header 3");
    let sibling = build_valid_block(
        chain,
        store,
        &parent,
        vec![],
        Address::from_low_u64_be(0x51B),
    );
    let sibling_hash = sibling.hash();
    assert_ne!(
        store.get_canonical_block_hash_sync(4).unwrap(),
        Some(sibling_hash)
    );
    chain
        .add_block_pipeline(sibling, None)
        .expect("execute the sibling of the tip");
    ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg(
        chain,
        sibling_hash,
        H256::zero(),
        H256::zero(),
    )
    .await
    .expect("the block that was the tip at shutdown can be replaced");
    assert_eq!(
        store.get_canonical_block_hash_sync(4).unwrap(),
        Some(sibling_hash)
    );
}

fn address_from_secret(secret: &SecretKey) -> Address {
    let pubkey = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, secret);
    let uncompressed = pubkey.serialize_uncompressed();
    let hash = NativeCrypto.keccak256(&uncompressed[1..]);
    Address::from_slice(&hash[12..])
}

fn signed_eip1559_transfer(
    secret: &SecretKey,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    max_fee_per_gas: u64,
) -> Transaction {
    let mut tx = EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::one(),
        max_fee_per_gas: U256::from(max_fee_per_gas),
        gas_limit: 21_000,
        to: TxKind::Call(to),
        value,
        ..Default::default()
    };
    let (payload, _) = Transaction::EIP1559Transaction(tx.clone())
        .signing_payload()
        .expect("signing payload")
        .expect("some payload");
    let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
    let (recovery_id, signature) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&msg, secret)
        .serialize_compact();
    tx.signature_r = U256::from_big_endian(&signature[..32]);
    tx.signature_s = U256::from_big_endian(&signature[32..]);
    tx.signature_y_parity = U256::from(u8::from(i32::from(recovery_id) != 0));
    Transaction::EIP1559Transaction(tx)
}

fn build_valid_block(
    ref_blockchain: &Blockchain,
    ref_store: &Store,
    parent: &BlockHeader,
    txs: Vec<Transaction>,
    fee_recipient: Address,
) -> Block {
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp.saturating_add(12),
        fee_recipient,
        random: H256::repeat_byte(0x42),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: None,
        version: 3,
        elasticity_multiplier: 2,
        gas_ceil: parent.gas_limit,
    };
    let template = create_payload(&args, ref_store, Bytes::new()).expect("create payload");
    let built = ref_blockchain
        .build_payload_with_transactions(template, txs)
        .expect("build payload");
    built.payload
}

fn assert_no_staging_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        assert!(
            !s.contains(".staging."),
            "leftover staging file found in {}: {s}",
            dir.display()
        );
    }
}

fn p2p_context(key: u8, store: Store) -> P2PContext {
    let signer = SecretKey::from_byte_array(&[key; 32]).expect("test key");
    // The server binds the port later. Keep it, or a test running meanwhile may get it as well, and
    // the kernel would spread connections over both, as servers listen with `SO_REUSEPORT`.
    let reservation = tokio::net::TcpSocket::new_v4().expect("socket");
    reservation.set_reuseport(true).expect("reuse port");
    reservation
        .bind((Ipv4Addr::LOCALHOST, 0).into())
        .expect("bind");
    let port = reservation.local_addr().expect("address").port();
    std::mem::forget(reservation);
    let node = Node::new(
        Ipv4Addr::LOCALHOST.into(),
        port,
        port,
        public_key_from_signing_key(&signer),
    );
    let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    P2PContext::new(
        node.clone(),
        NetworkConfig::from_node(&node),
        TaskTracker::new(),
        signer,
        table,
        store,
        blockchain,
        "ethrex/ethrexdb-snap-test".into(),
        None,
        1000,
        100.0,
    )
    .expect("p2p")
}

/// 1. Synthetic snap/2 reconstruction into `EthrexDbHybrid` with a multi-thousand-slot contract
///    (6,000 slots > 4,096 streaming threshold) verifies exact Yellow Paper state_root, atomic
///    activation, clean reopen from disk, and `verify_inline_merkle_v2`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snap2_reconstruct_ethrexdb_bounded_large_contract() {
    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    // Build ground-truth state with a 6,000-slot contract (> 4,096 large-contract streaming
    // threshold) plus 200 smaller accounts/contracts.
    let mut alloc: BTreeMap<Address, GenesisAccount> = BTreeMap::new();
    type FlatRecord = (H256, AccountState, Vec<(H256, U256)>);
    let mut flat_records: Vec<FlatRecord> = Vec::new();
    for i in 1u64..=200 {
        let slot_count: u64 = if i == 1 {
            6_000
        } else if i % 2 == 0 {
            25 // > V6_STORAGE_SPLIT_THRESHOLD (20)
        } else {
            3
        };
        let mut storage_map = BTreeMap::new();
        let mut hashed_slots = Vec::with_capacity(slot_count as usize);
        for j in 1..=slot_count {
            let k = U256::from(j);
            let v = U256::from(i * 100_000 + j);
            storage_map.insert(k, v);
            hashed_slots.push((keccak(k.to_big_endian()), v));
        }
        hashed_slots.sort_unstable_by_key(|(s, _)| *s);
        let code_bytes: Bytes = if slot_count > 0 {
            vec![0x60, 0x00, 0x60, (i & 0xff) as u8, 0xf3].into()
        } else {
            Bytes::new()
        };
        let code_hash = if code_bytes.is_empty() {
            *EMPTY_KECCAK_HASH
        } else {
            keccak(&code_bytes)
        };
        let addr = Address::from_low_u64_be(i);
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(i * 1_000),
                nonce: i,
                code: code_bytes,
                storage: storage_map,
            },
        );
        flat_records.push((
            keccak(addr),
            AccountState {
                nonce: i,
                balance: U256::from(i * 1_000),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash,
            },
            hashed_slots,
        ));
    }
    flat_records.sort_unstable_by_key(|(k, _, _)| *k);

    let ref_store = Store::new("", EngineType::InMemory).expect("in-memory ref");
    let expected_root = ref_store
        .setup_genesis_state_trie(alloc)
        .await
        .expect("ref state root");

    let flat_dir = dir.path().join("flat");
    std::fs::create_dir_all(&flat_dir).expect("flat dir");
    let flat = snap2::FlatState::open(&flat_dir).expect("open flat");
    let accts_dir = tempfile::tempdir_in(&flat_dir).expect("accts dir");
    let slots_dir = tempfile::tempdir_in(&flat_dir).expect("slots dir");
    dump_accounts_to_file(
        &accts_dir.path().join("accounts.rlp"),
        flat_records.iter().map(|(k, st, _)| (*k, *st)).collect(),
    )
    .expect("dump accounts");
    dump_storages_to_file(
        &slots_dir.path().join("slots.rlp"),
        flat_records
            .iter()
            .map(|(k, _, slots)| crate::utils::AccountsWithStorage {
                accounts: vec![*k],
                storages: slots.iter().map(|(s, v)| (*s, *v)).collect(),
            })
            .collect(),
    )
    .expect("dump slots");
    flat.absorb_account_chunks(accts_dir.path())
        .await
        .expect("absorb accounts");
    flat.absorb_storage_chunks(slots_dir.path())
        .await
        .expect("absorb slots");

    let client_dir = dir.path().join("ethrexdb_client");
    let mut store = open_hybrid_store(&client_dir);
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");

    let pivot = BlockHeader {
        number: 42,
        state_root: expected_root,
        ..Default::default()
    };
    snap2::reconstruct_and_verify(&store, &flat, &pivot)
        .await
        .expect("snap2 ethrexdb reconstruction");
    flat.destroy().await.expect("destroy flat");

    assert_no_staging_files(&client_dir);
    assert_eq!(store.inline_merkle_v2_head_root(), Some(expected_root));
    assert_eq!(
        store.verify_inline_merkle_v2().expect("verify"),
        Some(expected_root)
    );
    drop(store);

    // Reopen from disk and verify persisted root + large-contract slot reads.
    let reopened = open_hybrid_store(&client_dir);
    assert_eq!(reopened.inline_merkle_v2_head_root(), Some(expected_root));
    assert_eq!(
        reopened.verify_inline_merkle_v2().expect("reopened verify"),
        Some(expected_root)
    );
    let view = reopened
        .state_view(expected_root)
        .expect("state view")
        .expect("state root available");
    let big_addr = Address::from_low_u64_be(1);
    let big_acct = view
        .account_state(big_addr)
        .expect("read big acct")
        .expect("big acct exists");
    assert_eq!(big_acct.nonce, 1);
    assert_eq!(big_acct.balance, U256::from(1_000));
    for slot_idx in [1u64, 2_500, 4_096, 4_097, 6_000] {
        let slot_key = H256::from(U256::from(slot_idx).to_big_endian());
        let val = view
            .storage_at(big_addr, slot_key)
            .expect("read slot")
            .expect("slot present");
        assert_eq!(val, U256::from(100_000 + slot_idx));
    }
}

/// 2. Failed import with a mismatched state_root MUST NOT activate or corrupt the existing
///    `EthrexDbHybrid` database and must leave zero `.staging.*` files behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_import_mismatched_root_never_activates_ethrexdb() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_l1_genesis_clean();
    genesis.alloc.insert(
        Address::from_low_u64_be(0x99),
        GenesisAccount {
            balance: U256::from(777_777),
            nonce: 5,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    let genesis_root = genesis.get_block().header.state_root;

    let client_dir = dir.path().join("ethrexdb_client");
    let mut store = open_hybrid_store(&client_dir);
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");
    assert_eq!(store.inline_merkle_v2_head_root(), Some(genesis_root));

    let flat_dir = dir.path().join("flat");
    std::fs::create_dir_all(&flat_dir).expect("flat dir");
    let flat = snap2::FlatState::open(&flat_dir).expect("open flat");
    let acct_hash = keccak(Address::from_low_u64_be(1));
    flat.put_account(
        acct_hash,
        &AccountState {
            nonce: 1,
            balance: U256::from(123),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        },
    )
    .expect("put account");

    let wrong_root = H256::repeat_byte(0xde);
    let bad_pivot = BlockHeader {
        number: 10,
        state_root: wrong_root,
        ..Default::default()
    };
    let err = snap2::reconstruct_and_verify(&store, &flat, &bad_pivot)
        .await
        .expect_err("mismatched root must fail");
    assert!(
        matches!(err, SyncError::StateRootMismatch(expected, actual) if expected == wrong_root && actual != wrong_root),
        "unexpected error variant: {err:?}"
    );
    flat.destroy().await.expect("destroy flat");

    // Zero staging files left, and live DB is untouched at genesis_root!
    assert_no_staging_files(&client_dir);
    assert_eq!(store.inline_merkle_v2_head_root(), Some(genesis_root));
    assert_eq!(
        store.verify_inline_merkle_v2().expect("verify genesis"),
        Some(genesis_root)
    );
    drop(store);

    // Reopen from disk and verify genesis state is completely intact!
    let reopened = open_hybrid_store(&client_dir);
    assert_eq!(reopened.inline_merkle_v2_head_root(), Some(genesis_root));
    assert_eq!(
        reopened.verify_inline_merkle_v2().expect("verify reopened"),
        Some(genesis_root)
    );
    let view = reopened
        .state_view(genesis_root)
        .expect("view")
        .expect("genesis available");
    let kept = view
        .account_state(Address::from_low_u64_be(0x99))
        .expect("get kept")
        .expect("kept account intact");
    assert_eq!(kept.balance, U256::from(777_777));
    assert_eq!(kept.nonce, 5);
}

/// 3. Full end-to-end loopback snap/1 sync -> `EthrexDbHybrid` Format v6 activation ->
///    clean restart from disk -> live block execution -> invalid-block rollback ->
///    real 1-block reorg (`3a` -> `3b` extending `2`) -> `4b` -> restart + Merkle verification!
#[test]
fn snap1_loopback_to_ethrexdb_restart_live_exec_and_one_block_reorg() {
    check_snap1_handoff(load_l1_genesis_full(), true);
}

#[test]
fn snap1_sparse_account_tail_survives_restart_and_reorg() {
    check_snap1_handoff(load_l1_genesis_clean(), false);
}

fn check_snap1_handoff(genesis: Genesis, populate_tail: bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let chain_id = genesis.config.chain_id;

    // Funded sender EOA so we can execute real signed transactions on top of the snap-synced pivot.
    let sender_secret = SecretKey::from_byte_array(&[0x33; 32]).expect("sender key");
    let sender_addr = address_from_secret(&sender_secret);
    let recipient_a = Address::repeat_byte(0xa1);
    let recipient_b = Address::repeat_byte(0xb2);
    let recipient_c = Address::repeat_byte(0xc3);
    let coinbase = Address::repeat_byte(0xf0);
    let client_dir = dir.path().join("client");

    // Seed provider (and independent InMemory reference chain) with pivot block #1 containing:
    // - funded sender EOA
    // - a 5,000-slot contract (> 4,096 streaming threshold) with bytecode
    // - 100 additional contracts/EOAs with distinct bytecodes
    // Both fixtures need system contracts at the pivot for post-Prague execution.
    let mut pivot_accounts: BTreeMap<Address, GenesisAccount> = load_l1_genesis_full().alloc;
    pivot_accounts.insert(
        sender_addr,
        GenesisAccount {
            balance: U256::from(100_000_000_000_000_000_000u128), // 100 ETH
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    for i in 1u64..=100 {
        let slots = if i == 1 {
            5_000
        } else if i % 2 == 0 {
            24
        } else {
            0
        };
        let storage = (1..=slots)
            .map(|j| (U256::from(j), U256::from(i * 10_000 + j)))
            .collect();
        let code: Bytes = if slots > 0 {
            vec![
                0x60,
                (i & 0xff) as u8,
                0x60,
                0x00,
                0x52,
                0x60,
                0x20,
                0x60,
                0x00,
                0xf3,
            ]
            .into()
        } else {
            Bytes::new()
        };
        pivot_accounts.insert(
            Address::from_low_u64_be(0x10_0000 + i),
            GenesisAccount {
                balance: U256::from(i * 10),
                nonce: 1,
                code,
                storage,
            },
        );
    }

    // Exercise both an occupied final interval and a proof of an empty suffix.
    if populate_tail {
        let tail_addr = (0u64..1_000_000)
            .map(|n| Address::from_low_u64_be(0x9000_0000 + n))
            .find(|addr| {
                let h = keccak(addr.as_bytes());
                h.0[0] == 0xff && h.0[1] >= 0xf0
            })
            .expect("tail address");
        pivot_accounts.insert(
            tail_addr,
            GenesisAccount {
                balance: U256::from(1u64),
                nonce: 1,
                code: Bytes::new(),
                storage: BTreeMap::new(),
            },
        );
    } else {
        let last_start = (U256::MAX / crate::snap::constants::ACCOUNT_RANGE_CHUNK_COUNT)
            * (crate::snap::constants::ACCOUNT_RANGE_CHUNK_COUNT - 1);
        assert!(
            pivot_accounts
                .keys()
                .all(|addr| U256::from_big_endian(keccak(addr.as_bytes()).as_bytes()) < last_start)
        );
    }

    // Phase 1: run full loopback snap/1 sync in a dedicated Tokio runtime, then shut down
    // that runtime completely so all RLPx actors drop their Store clones (clean OS restart).
    let rt1 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("rt1");
    let (provider, pivot, pivot_hash) = rt1.block_on(async {
        let mut provider = Store::new("", EngineType::InMemory).expect("provider");
        provider
            .add_initial_state(genesis.clone())
            .await
            .expect("provider genesis");

        let mut pivot = genesis.get_block();
        pivot.header.parent_hash = pivot.hash();
        pivot.header.hash = Default::default();
        pivot.header.number = 1;
        pivot.header.state_root = provider
            .setup_genesis_state_trie(pivot_accounts.clone())
            .await
            .expect("seed pivot state");
        pivot.header.timestamp = current_unix_time();
        let pivot_hash = pivot.hash();
        provider.add_block(pivot.clone()).await.expect("add pivot");
        provider
            .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
            .await
            .expect("provider fcu");

        // Client using EthrexDbHybrid!
        let mut store = open_hybrid_store(&client_dir);
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("client genesis");

        let mut sync_state = SnapBlockSyncState::new(store.clone());
        sync_state
            .process_incoming_headers(std::iter::once(pivot.header.clone()))
            .await
            .expect("seed pivot header");

        // Launch 6 localhost RLPx snap/1 servers serving `provider` (avoids per-peer rate limit).
        let mut targets = Vec::new();
        let mut server_handles = Vec::new();
        for key in 1u8..=6 {
            let server = p2p_context(key, provider.clone());
            server.blockchain.set_synced();
            targets.push(server.local_node.clone());
            server_handles.push(tokio::spawn(serve_p2p_requests(server)));
        }

        let client_ctx = p2p_context(12, store.clone());
        client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
        let initiator = RLPxInitiator::spawn(client_ctx.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        for target in targets {
            initiator.initiate(target).expect("dial");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while client_ctx.table.peer_count().await.expect("peer count") < 6 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("peer connect timeout");

        let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
        let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));
        store.set_snap_sync_active(true);
        let target = crate::sync::full::SyncTargetGuard::from_epoch(
            store.fcu_epoch(),
            sync_state.block_hashes.last().copied().unwrap_or_default(),
        );

        match tokio::time::timeout(
            Duration::from_secs(60),
            snap_sync::snap_sync(
                &mut peers,
                &store,
                &mut sync_state,
                client_ctx.blockchain.clone(),
                &client_dir,
                &diagnostics,
                &target,
            ),
        )
        .await
        {
            Ok(res) => {
                assert!(res.expect("snap_sync into ethrexdb failed"));
            }
            Err(elapsed) => {
                let diag = diagnostics.read().await;
                panic!("snap_sync timeout ({elapsed:?}); diagnostics={diag:?}");
            }
        }

        for h in server_handles {
            h.abort();
        }

        // Verify snap/1 ingestion invariants:
        assert!(
            !client_dir.join("snap1_trie_scratch").exists(),
            "snap1_trie_scratch must be deleted after ethrexdb ingestion"
        );
        assert_no_staging_files(&client_dir);
        assert_eq!(
            store.get_latest_canonical_block_hash().await.expect("head"),
            Some(pivot_hash)
        );
        assert!(snap_sync::validate_state_root(store.clone(), pivot.header.state_root).await);
        assert!(snap_sync::validate_storage_root(store.clone(), pivot.header.state_root).await);
        assert!(snap_sync::validate_bytecodes(
            store.clone(),
            pivot.header.state_root
        ));

        store.flush_all_cfs().expect("flush before restart");
        (provider, pivot, pivot_hash)
    });
    rt1.shutdown_timeout(Duration::from_secs(5));

    // Phase 2: Reopen from disk — must NOT require re-sync!
    let rt2 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("rt2");
    rt2.block_on(async {
        let mut reopened = open_hybrid_store(&client_dir);
        reopened
            .add_initial_state(genesis.clone())
            .await
            .expect("boot with existing genesis");
        assert_eq!(reopened.get_latest_block_number().expect("latest num"), 1);
        assert!(
            reopened
                .has_state_root(pivot.header.state_root)
                .expect("has pivot root")
        );
        assert_eq!(
            reopened
                .verify_inline_merkle_v2()
                .expect("verify after restart"),
            Some(pivot.header.state_root)
        );

        // Build an independent reference Blockchain (InMemory) at the exact same pivot #1
        // to produce valid signed blocks for #2, #3a (fork A), #3b (1-block reorg fork B), and #4b!
        let ref_chain_a = Blockchain::default_with_store(provider.clone());
        let tx2 = signed_eip1559_transfer(
            &sender_secret,
            chain_id,
            0,
            recipient_c,
            U256::from(500_000_000_000_000_000u64), // 0.5 ETH
            2_000_000_000,
        );
        let block2 = build_valid_block(&ref_chain_a, &provider, &pivot.header, vec![tx2], coinbase);
        ref_chain_a.add_block(block2.clone()).expect("ref block 2");

        // Branch A: block 3a sends 1 ETH to recipient_a
        let tx3a = signed_eip1559_transfer(
            &sender_secret,
            chain_id,
            1,
            recipient_a,
            U256::from(1_000_000_000_000_000_000u64),
            2_000_000_000,
        );
        let block3a = build_valid_block(
            &ref_chain_a,
            &provider,
            &block2.header,
            vec![tx3a],
            coinbase,
        );

        // Branch B (independent reference store forked from block 2!):
        // block 3b sends 2 ETH to recipient_b, block 4b sends 0.25 ETH to recipient_c
        let mut provider_b = Store::new("", EngineType::InMemory).expect("provider_b");
        provider_b
            .add_initial_state(genesis.clone())
            .await
            .expect("provider_b genesis");
        provider_b
            .setup_genesis_state_trie(pivot_accounts)
            .await
            .expect("provider_b pivot state");
        provider_b
            .add_block(pivot.clone())
            .await
            .expect("provider_b pivot");
        provider_b
            .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
            .await
            .expect("provider_b fcu");
        let ref_chain_b = Blockchain::default_with_store(provider_b.clone());
        ref_chain_b
            .add_block(block2.clone())
            .expect("ref_b block 2");
        let tx3b = signed_eip1559_transfer(
            &sender_secret,
            chain_id,
            1,
            recipient_b,
            U256::from(2_000_000_000_000_000_000u64),
            2_000_000_000,
        );
        let block3b = build_valid_block(
            &ref_chain_b,
            &provider_b,
            &block2.header,
            vec![tx3b],
            coinbase,
        );
        ref_chain_b
            .add_block(block3b.clone())
            .expect("ref_b block 3b");
        let tx4b = signed_eip1559_transfer(
            &sender_secret,
            chain_id,
            2,
            recipient_c,
            U256::from(250_000_000_000_000_000u64),
            2_000_000_000,
        );
        let block4b = build_valid_block(
            &ref_chain_b,
            &provider_b,
            &block3b.header,
            vec![tx4b],
            coinbase,
        );
        ref_chain_b
            .add_block(block4b.clone())
            .expect("ref_b block 4b");

        // Now execute block 2 on our restarted snap-synced EthrexDbHybrid node!
        let live_chain = Blockchain::default_with_store(reopened.clone());
        live_chain
            .add_block_pipeline(block2.clone(), None)
            .expect("execute block 2 on ethrexdb");
        reopened
            .forkchoice_update(vec![(2, block2.hash())], 2, block2.hash(), None, None)
            .await
            .expect("fcu block 2");
        assert_eq!(
            reopened.inline_merkle_v2_head_root(),
            Some(block2.header.state_root)
        );

        // Verify invalid block (corrupted state_root) is rejected AND leaves ethrexdb head at block 2!
        let mut bad_block3 = block3a.clone();
        bad_block3.header.state_root = H256::repeat_byte(0xee);
        bad_block3.header.hash = Default::default();
        assert!(
            live_chain.add_block_pipeline(bad_block3, None).is_err(),
            "corrupted state_root must be rejected"
        );
        assert_eq!(
            reopened.inline_merkle_v2_head_root(),
            Some(block2.header.state_root),
            "ethrexdb head must roll back cleanly after invalid block rejection"
        );

        // Commit block 3a (fork A)
        live_chain
            .add_block_pipeline(block3a.clone(), None)
            .expect("execute block 3a");
        reopened
            .forkchoice_update(vec![(3, block3a.hash())], 3, block3a.hash(), None, None)
            .await
            .expect("fcu block 3a");
        assert_eq!(
            reopened.inline_merkle_v2_head_root(),
            Some(block3a.header.state_root)
        );

        // REAL 1-BLOCK REORG: execute sibling block 3b (parent = block 2!) and child 4b WITHOUT
        // displacing canonical head 3a before FCU selects 4b!
        live_chain
            .add_block_pipeline(block3b.clone(), None)
            .expect("1-block reorg block 3b must validate non-displacingly against block 2");
        assert_eq!(
            reopened.inline_merkle_v2_head_root(),
            Some(block3a.header.state_root),
            "speculative competing sibling 3b must leave canonical head 3a live before FCU"
        );
        assert!(
            reopened
                .is_block_validated(3, block3b.hash(), block3b.header.state_root)
                .expect("is_block_validated 3b"),
            "competing sibling 3b must be recorded as validated"
        );

        // Execute block 4b extending 3b (still non-displacing until FCU), then switch canonical
        // head to 4b via `apply_fork_choice` (which reconciles EthrexDB to 4b)!
        live_chain
            .add_block_pipeline(block4b.clone(), None)
            .expect("execute block 4b extending 3b");
        assert_eq!(
            reopened.inline_merkle_v2_head_root(),
            Some(block3a.header.state_root),
            "speculative competing descendant 4b must restore canonical head 3a before FCU"
        );
        ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg(
            &live_chain,
            block4b.hash(),
            block4b.hash(),
            block4b.hash(),
        )
        .await
        .expect("apply_fork_choice_with_deep_reorg reorg to 4b");
        assert_eq!(
            reopened.inline_merkle_v2_head_root(),
            Some(block4b.header.state_root),
            "apply_fork_choice to 4b must reconcile EthrexDB head to 4b"
        );

        // Flush, close, reopen from disk, and verify full state + Merkle integrity!
        reopened.flush_all_cfs().expect("flush final");
        drop(live_chain);
        drop(reopened);

        let final_store = open_hybrid_store(&client_dir);
        assert_eq!(
            final_store.inline_merkle_v2_head_root(),
            Some(block4b.header.state_root)
        );
        assert_eq!(
            final_store
                .verify_inline_merkle_v2()
                .expect("final verify_inline_merkle_v2"),
            Some(block4b.header.state_root)
        );
        let final_view = final_store
            .state_view(block4b.header.state_root)
            .expect("final view")
            .expect("final root available");
        assert_eq!(
            final_view
                .account_state(recipient_a)
                .expect("read recipient_a"),
            None,
            "reorged-out block 3a recipient_a must have no state"
        );
        assert_eq!(
            final_view
                .account_state(recipient_b)
                .expect("read recipient_b")
                .expect("recipient_b exists")
                .balance,
            U256::from(2_000_000_000_000_000_000u64)
        );
        assert_eq!(
            final_view
                .account_state(recipient_c)
                .expect("read recipient_c")
                .expect("recipient_c exists")
                .balance,
            U256::from(750_000_000_000_000_000u64)
        );
    });
}

/// Regression test for P1-4: snap/1 scratch trie store holds state trie nodes WITHOUT block
/// headers. `get_account_state_by_root_and_acc_hash` must resolve accounts directly against
/// `pivot.state_root` even when `get_account_state_by_acc_hash(pivot.hash(), ...)` returns `None`.
#[tokio::test]
async fn snap1_scratch_lookup_resolves_account_without_pivot_header() {
    let scratch_dir = tempfile::tempdir().expect("scratch tempdir");
    let scratch =
        Store::new(scratch_dir.path(), EngineType::EthrexDbPureRust).expect("scratch store");

    let contract_addr = Address::from_low_u64_be(0x4242);
    let contract_hash = keccak(contract_addr.as_bytes());
    let mut storage = BTreeMap::new();
    storage.insert(U256::from(1), U256::from(999));
    let mut alloc = BTreeMap::new();
    alloc.insert(
        contract_addr,
        GenesisAccount {
            balance: U256::from(500),
            nonce: 7,
            code: vec![0x60, 0x01, 0xf3].into(),
            storage,
        },
    );
    let pivot_root = scratch
        .setup_genesis_state_trie(alloc)
        .await
        .expect("seed scratch trie");
    let pivot_header = BlockHeader {
        number: 100,
        state_root: pivot_root,
        ..Default::default()
    };

    // Scratch store has NO block header for `pivot_header.hash()`, reproducing P1-4.
    assert_eq!(
        scratch
            .get_account_state_by_acc_hash(pivot_header.hash(), contract_hash)
            .expect("header-based lookup"),
        None
    );
    // Root-based lookup resolves the exact account + storage_root without needing any header!
    let resolved = scratch
        .get_account_state_by_root_and_acc_hash(pivot_header.state_root, contract_hash)
        .expect("root-based lookup")
        .expect("account must resolve from scratch trie");
    assert_eq!(resolved.nonce, 7);
    assert_eq!(resolved.balance, U256::from(500));
    assert_ne!(resolved.storage_root, *EMPTY_TRIE_HASH);
}

/// Regression test for P1-1: `genesis -> restart -> snap -> restart` MUST preserve pivot number,
/// hash, state root, and durable `flushed_upto` marker instead of rewinding to genesis (0).
#[test]
fn genesis_restart_snap_restart_preserves_pivot_and_flushed_upto() {
    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();
    let client_dir = dir.path().join("client");

    // Boot 1: initialize genesis and shut down before snapping.
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt0");
        rt.block_on(async {
            let mut store = open_hybrid_store(&client_dir);
            store
                .add_initial_state(genesis.clone())
                .await
                .expect("boot 1 genesis");
            store.flush_all_cfs().expect("boot 1 flush");
        });
    }

    // Boot 2: reopen before snap (this runs `anchor_to_durable_head(0)` which persists
    // `flushed_upto = 0` on disk!), then run a full loopback snap/1 sync to pivot #1.
    let rt1 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("rt1");
    let (pivot_hash, pivot_root) = rt1.block_on(async {
        let mut provider = Store::new("", EngineType::InMemory).expect("provider");
        provider
            .add_initial_state(genesis.clone())
            .await
            .expect("provider genesis");

        let mut pivot_accounts = load_l1_genesis_full().alloc;
        pivot_accounts.insert(
            Address::from_low_u64_be(0x777),
            GenesisAccount {
                balance: U256::from(42_000),
                nonce: 3,
                code: vec![0x60, 0x00, 0xf3].into(),
                storage: BTreeMap::from([(U256::from(1), U256::from(1234))]),
            },
        );
        let mut pivot = genesis.get_block();
        pivot.header.parent_hash = pivot.hash();
        pivot.header.hash = Default::default();
        pivot.header.number = 1;
        pivot.header.state_root = provider
            .setup_genesis_state_trie(pivot_accounts)
            .await
            .expect("seed pivot");
        pivot.header.timestamp = current_unix_time();
        let pivot_hash = pivot.hash();
        provider.add_block(pivot.clone()).await.expect("add pivot");
        provider
            .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
            .await
            .expect("provider fcu");

        let mut store = open_hybrid_store(&client_dir);
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("boot 2 genesis reopen");
        assert_eq!(
            store.read_flushed_upto().expect("seeded flushed_upto"),
            0,
            "second boot must have seeded flushed_upto = 0"
        );

        let mut sync_state = SnapBlockSyncState::new(store.clone());
        sync_state
            .process_incoming_headers(std::iter::once(pivot.header.clone()))
            .await
            .expect("seed pivot header");

        let mut targets = Vec::new();
        let mut server_handles = Vec::new();
        for key in 21u8..=26 {
            let server = p2p_context(key, provider.clone());
            server.blockchain.set_synced();
            targets.push(server.local_node.clone());
            server_handles.push(tokio::spawn(serve_p2p_requests(server)));
        }
        let client_ctx = p2p_context(32, store.clone());
        client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
        let initiator = RLPxInitiator::spawn(client_ctx.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        for target in targets {
            initiator.initiate(target).expect("dial");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while client_ctx.table.peer_count().await.expect("peer count") < 6 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("peer connect");

        let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
        let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));
        store.set_snap_sync_active(true);
        let target = crate::sync::full::SyncTargetGuard::from_epoch(
            store.fcu_epoch(),
            sync_state.block_hashes.last().copied().unwrap_or_default(),
        );
        let published = snap_sync::snap_sync(
            &mut peers,
            &store,
            &mut sync_state,
            client_ctx.blockchain.clone(),
            &client_dir,
            &diagnostics,
            &target,
        )
        .await
        .expect("snap_sync after restart");
        assert!(published);
        for h in server_handles {
            h.abort();
        }
        assert_eq!(
            store.read_flushed_upto().expect("post-snap flushed_upto"),
            1
        );
        store.flush_all_cfs().expect("boot 2 flush");
        (pivot_hash, pivot.header.state_root)
    });
    rt1.shutdown_timeout(Duration::from_secs(5));

    // Boot 3: reopen from disk — must stay at pivot #1 and NEVER rewind to genesis (0)!
    let rt2 = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt2");
    rt2.block_on(async {
        let mut reopened = open_hybrid_store(&client_dir);
        reopened
            .add_initial_state(genesis)
            .await
            .expect("boot 3 init");
        assert_eq!(reopened.get_latest_block_number().expect("latest"), 1);
        assert_eq!(
            reopened
                .get_latest_canonical_block_hash()
                .await
                .expect("canonical head"),
            Some(pivot_hash)
        );
        assert_eq!(reopened.read_flushed_upto().expect("flushed_upto"), 1);
        assert_eq!(reopened.inline_merkle_v2_head_root(), Some(pivot_root));
        assert!(
            !client_dir.join("ethrexdb.pivot_manifest").exists(),
            "pivot manifest must be cleaned up after completion"
        );
        assert!(
            !client_dir.join("ethrexdb.dat.prev").exists(),
            "previous ethrexdb backup must be cleaned up after completion"
        );
    });
}

/// Regression test for P0-1 & P0-2: crash recovery across pivot installation boundaries.
/// 1. Crash after `bulk_load_inline_merkle_v2_staged_pivot` BEFORE chain history FCU commits restores
///    the exact previous EthrexDB generation on restart.
/// 2. Crash AFTER chain history FCU + `flushed_upto` BEFORE `complete_pivot_installation` keeps the
///    new EthrexDB generation and cleans up manifest + `.prev` on restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pivot_installation_crash_recovery_restores_or_keeps_generation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_l1_genesis_clean();
    let gen_addr = Address::from_low_u64_be(0x1111);
    genesis.alloc.insert(
        gen_addr,
        GenesisAccount {
            balance: U256::from(111_111),
            nonce: 1,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    let genesis_root = genesis.get_block().header.state_root;

    // Build a target pivot state root.
    let pivot_addr = Address::from_low_u64_be(0x2222);
    let mut pivot_alloc = BTreeMap::new();
    pivot_alloc.insert(
        pivot_addr,
        GenesisAccount {
            balance: U256::from(222_222),
            nonce: 2,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    let ref_store = Store::new("", EngineType::InMemory).expect("ref");
    let pivot_root = ref_store
        .setup_genesis_state_trie(pivot_alloc)
        .await
        .expect("pivot root");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.hash = Default::default();
    pivot.header.number = 1;
    pivot.header.state_root = pivot_root;
    let pivot_hash = pivot.hash();

    struct EmptySlotOpener;
    impl ethrex_storage::api::FlatStateSlotOpener for EmptySlotOpener {
        fn open_slots<'a>(
            &'a self,
            _account_hash: H256,
        ) -> Result<ethrex_storage::api::BulkSlotIter<'a>, ethrex_storage::error::StoreError>
        {
            Ok(Box::new(std::iter::empty()))
        }
    }

    // Case A: Crash AFTER staged pivot activation BEFORE chain history FCU -> must roll back to genesis.
    let case_a_dir = dir.path().join("case_a");
    {
        let mut store = open_hybrid_store(&case_a_dir);
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("genesis a");
        let acct = AccountState {
            nonce: 2,
            balance: U256::from(222_222),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        };
        store
            .bulk_load_inline_merkle_v2_staged_pivot(
                1,
                pivot_hash,
                Some(pivot_root),
                true,
                Box::new(std::iter::once(Ok((keccak(pivot_addr.as_bytes()), acct)))),
                &EmptySlotOpener,
            )
            .expect("staged pivot a");
        assert!(case_a_dir.join("ethrexdb.pivot_manifest").exists());
        assert!(case_a_dir.join("ethrexdb.dat.prev").exists());
        // Simulate crash before chain history FCU (drop without FCU or complete_pivot_installation).
    }
    {
        let mut recovered = open_hybrid_store(&case_a_dir);
        recovered
            .add_initial_state(genesis.clone())
            .await
            .expect("boot a");
        assert_eq!(recovered.get_latest_block_number().expect("latest a"), 0);
        assert_eq!(
            recovered.inline_merkle_v2_head_root(),
            Some(genesis_root),
            "crash before chain history FCU must restore previous EthrexDB generation"
        );
        assert!(!case_a_dir.join("ethrexdb.pivot_manifest").exists());
        assert!(!case_a_dir.join("ethrexdb.dat.prev").exists());
    }

    // Case B: Crash AFTER chain history FCU + flushed_upto BEFORE complete_pivot_installation -> must keep pivot.
    let case_b_dir = dir.path().join("case_b");
    {
        let mut store = open_hybrid_store(&case_b_dir);
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("genesis b");
        let acct = AccountState {
            nonce: 2,
            balance: U256::from(222_222),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        };
        store
            .bulk_load_inline_merkle_v2_staged_pivot(
                1,
                pivot_hash,
                Some(pivot_root),
                true,
                Box::new(std::iter::once(Ok((keccak(pivot_addr.as_bytes()), acct)))),
                &EmptySlotOpener,
            )
            .expect("staged pivot b");
        store.add_block(pivot.clone()).await.expect("add pivot b");
        store.advance_flushed_upto(1).expect("advance flushed b");
        store
            .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
            .await
            .expect("fcu b");
        // Simulate crash immediately after FCU BEFORE `complete_pivot_installation` or `flush`.
        assert!(case_b_dir.join("ethrexdb.pivot_manifest").exists());
    }
    {
        let mut recovered = open_hybrid_store(&case_b_dir);
        recovered.add_initial_state(genesis).await.expect("boot b");
        assert_eq!(recovered.get_latest_block_number().expect("latest b"), 1);
        assert_eq!(
            recovered.inline_merkle_v2_head_root(),
            Some(pivot_root),
            "crash after chain history FCU must keep the activated pivot generation"
        );
        assert!(!case_b_dir.join("ethrexdb.pivot_manifest").exists());
        assert!(!case_b_dir.join("ethrexdb.dat.prev").exists());
    }
}

/// Regression tests for P0-3, P0-4, P0-5, P1-7, P1-8, and P1-10 on `EthrexDbHybrid`:
/// - P0-3: failed post-execution validation (wrong `gas_used` after tx updates streamed) never
///   commits partial state into EthrexDB.
/// - P0-4: rejected competing fork AND abandoned valid competing fork both preserve the canonical
///   branch so extending canonical `3a -> 4a` succeeds cleanly.
/// - P0-5: speculative blocks without FCU never advance durable EthrexDB checkpoint on `flush`.
/// - P1-8: chained `add_block_pipeline(B1)` before FCU sets `is_block_validated_async == true`
///   and clears any prior `ACCEPTED` stash marker.
/// - P1-10: `get_account_state_by_root` / `get_storage_at_root` read exact-root snapshots and
///   never leak current-head state or silently succeed for unknown roots.
/// - P1-7: `create_checkpoint` produces a restorable hybrid backup including `ethrexdb.dat`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ethrexdb_v6_execution_soundness_forks_bookkeeping_reads_and_checkpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_l1_genesis_full();
    let chain_id = genesis.config.chain_id;

    let sender_secret = SecretKey::from_byte_array(&[0x55; 32]).expect("sender key");
    let sender_addr = address_from_secret(&sender_secret);
    let recipient_a = Address::repeat_byte(0xd1);
    let recipient_b = Address::repeat_byte(0xd2);
    let recipient_c = Address::repeat_byte(0xd3);
    let coinbase = Address::repeat_byte(0xf5);

    genesis.alloc.insert(
        sender_addr,
        GenesisAccount {
            balance: U256::from(100_000_000_000_000_000_000u128),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    // Reference InMemory stores to build valid signed blocks for branches A and B.
    let mut ref_store_a = Store::new("", EngineType::InMemory).expect("ref a");
    ref_store_a
        .add_initial_state(genesis.clone())
        .await
        .expect("ref a genesis");
    let ref_chain_a = Blockchain::default_with_store(ref_store_a.clone());
    let genesis_hdr = genesis.get_block().header;

    let tx1 = signed_eip1559_transfer(
        &sender_secret,
        chain_id,
        0,
        recipient_c,
        U256::from(100_000_000_000_000_000u64),
        2_000_000_000,
    );
    let block1 = build_valid_block(
        &ref_chain_a,
        &ref_store_a,
        &genesis_hdr,
        vec![tx1],
        coinbase,
    );
    ref_chain_a.add_block(block1.clone()).expect("ref b1");

    let tx2a = signed_eip1559_transfer(
        &sender_secret,
        chain_id,
        1,
        recipient_a,
        U256::from(200_000_000_000_000_000u64),
        2_000_000_000,
    );
    let block2a = build_valid_block(
        &ref_chain_a,
        &ref_store_a,
        &block1.header,
        vec![tx2a],
        coinbase,
    );
    ref_chain_a.add_block(block2a.clone()).expect("ref b2a");

    let tx3a = signed_eip1559_transfer(
        &sender_secret,
        chain_id,
        2,
        recipient_a,
        U256::from(300_000_000_000_000_000u64),
        2_000_000_000,
    );
    let block3a = build_valid_block(
        &ref_chain_a,
        &ref_store_a,
        &block2a.header,
        vec![tx3a],
        coinbase,
    );

    // Branch B forked from block1!
    let mut ref_store_b = Store::new("", EngineType::InMemory).expect("ref b");
    ref_store_b
        .add_initial_state(genesis.clone())
        .await
        .expect("ref b genesis");
    let ref_chain_b = Blockchain::default_with_store(ref_store_b.clone());
    ref_chain_b.add_block(block1.clone()).expect("ref_b b1");
    let tx2b = signed_eip1559_transfer(
        &sender_secret,
        chain_id,
        1,
        recipient_b,
        U256::from(400_000_000_000_000_000u64),
        2_000_000_000,
    );
    let block2b = build_valid_block(
        &ref_chain_b,
        &ref_store_b,
        &block1.header,
        vec![tx2b],
        coinbase,
    );

    // Open EthrexDbHybrid client!
    let client_dir = dir.path().join("client");
    let mut store = open_hybrid_store(&client_dir);
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("hybrid genesis");
    let chain = Blockchain::default_with_store(store.clone());

    // P1-8: Execute block1 WITHOUT FCU -> must be validated immediately for chained newPayload!
    chain
        .add_block_pipeline(block1.clone(), None)
        .expect("exec b1");
    store
        .wait_for_persistence_idle()
        .await
        .expect("persist idle b1");
    assert!(
        store
            .is_block_validated_async(1, block1.hash(), block1.header.state_root)
            .await
            .expect("validated check b1"),
        "P1-8: v6 block must be marked validated before FCU"
    );

    // P0-5: Flush while block1 is speculative (no FCU yet) -> durable head must stay at genesis!
    store.flush_all_cfs().expect("flush speculative");

    // Now canonicalize block1 and execute block2a (also stashing block2a first to test P1-8 clear).
    store
        .forkchoice_update(vec![(1, block1.hash())], 1, block1.hash(), None, None)
        .await
        .expect("fcu b1");
    store
        .stash_accepted_block(block2a.clone())
        .await
        .expect("stash b2a");
    assert!(store.is_block_stashed_accepted(block2a.hash()));
    chain
        .add_block_pipeline(block2a.clone(), None)
        .expect("exec b2a");
    store
        .wait_for_persistence_idle()
        .await
        .expect("persist idle b2a");
    assert!(
        !store.is_block_stashed_accepted(block2a.hash()),
        "P1-8: executing previously stashed v6 block must clear ACCEPTED stash"
    );
    assert!(
        store
            .is_block_validated_async(2, block2a.hash(), block2a.header.state_root)
            .await
            .expect("validated b2a")
    );
    store
        .forkchoice_update(vec![(2, block2a.hash())], 2, block2a.hash(), None, None)
        .await
        .expect("fcu b2a");

    // P1-10: Exact-root reads at block1 must NOT leak block2a's recipient_a balance!
    assert_eq!(
        store
            .get_account_state_by_root(block1.header.state_root, recipient_a)
            .expect("read recipient_a at b1"),
        None,
        "P1-10: get_account_state_by_root(b1) must not return b2a head state"
    );
    assert_eq!(
        store
            .get_account_state_by_root(block2a.header.state_root, recipient_a)
            .expect("read recipient_a at b2a")
            .expect("recipient_a exists at b2a")
            .balance,
        U256::from(200_000_000_000_000_000u64)
    );
    assert!(
        store
            .get_account_state_by_root(H256::repeat_byte(0xab), recipient_a)
            .is_err(),
        "P1-10: unknown state root must error instead of falling back to head"
    );

    // P0-3: Block with wrong gas_used (fails post-exec validation AFTER tx updates were streamed)
    // MUST abort without committing partial state!
    let mut bad_gas_b3 = block3a.clone();
    bad_gas_b3.header.gas_used = bad_gas_b3.header.gas_used.saturating_add(1);
    bad_gas_b3.header.hash = Default::default();
    assert!(
        chain.add_block_pipeline(bad_gas_b3, None).is_err(),
        "P0-3: bad gas_used must be rejected"
    );
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((2, block2a.hash(), block2a.header.state_root)),
        "P0-3: failed post-exec validation must leave EthrexDB untouched at block2a"
    );

    // P0-4 (case 1): Rejected competing fork (parent = block1, wrong state_root) MUST restore
    // canonical head block2a immediately!
    let mut bad_fork_b2b = block2b.clone();
    bad_fork_b2b.header.state_root = H256::repeat_byte(0x99);
    bad_fork_b2b.header.hash = Default::default();
    assert!(
        chain.add_block_pipeline(bad_fork_b2b, None).is_err(),
        "P0-4: invalid competing fork must be rejected"
    );
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((2, block2a.hash(), block2a.header.state_root)),
        "P0-4: rejected competing fork must restore canonical block2a"
    );

    // P0-4 (case 2): Valid speculative competing fork block2b arrives while canonical block2a is
    // active -> MUST validate & record block2b non-displacingly (keeping canonical block2a live!),
    // allow block3a extending canonical block2a directly, AND still support explicit FCU/reconcile
    // switching to block2b!
    chain
        .add_block_pipeline(block2b.clone(), None)
        .expect("exec valid speculative fork b2b");
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((2, block2a.hash(), block2a.header.state_root)),
        "speculative competing sibling block2b must not displace canonical head block2a before FCU"
    );
    assert!(
        store
            .is_block_validated(2, block2b.hash(), block2b.header.state_root)
            .expect("is_block_validated b2b"),
        "speculative competing sibling block2b must be recorded as validated"
    );
    chain
        .add_block_pipeline(block3a.clone(), None)
        .expect("P0-4: extending canonical block2a after speculative fork 2b must succeed");
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((3, block3a.hash(), block3a.header.state_root))
    );

    // Batch state reads bind retained historical v6 roots accurately
    // (must NOT leak head balance from block3a or falsely reject via legacy trie-layer checks).
    let batch_b1 = store
        .get_account_states_batch_by_root(block1.header.state_root, &[recipient_a])
        .expect("historical batch read at b1 while retained in ring");
    assert_eq!(
        batch_b1[0], None,
        "historical batch read at b1 must NOT leak head balance for recipient_a"
    );
    let batch_b2a = store
        .get_account_states_batch_by_root(block2a.header.state_root, &[recipient_a])
        .expect("historical batch read at b2a while retained in ring");
    assert_eq!(
        batch_b2a[0].as_ref().map(|a| a.balance),
        Some(U256::from(200_000_000_000_000_000u64)),
        "historical batch read at b2a must return exact b2a balance"
    );
    assert!(
        store
            .get_account_states_batch_by_root(H256::repeat_byte(0xcd), &[recipient_a])
            .is_err(),
        "batch read on unknown root must error"
    );

    store
        .forkchoice_update(vec![(3, block3a.hash())], 3, block3a.hash(), None, None)
        .await
        .expect("fcu b3a");

    // P1-7: Hybrid checkpoint captures BOTH chain history and ethrexdb.dat and restores cleanly!
    let ckpt_dir = dir.path().join("hybrid_ckpt");
    store
        .create_checkpoint(&ckpt_dir)
        .expect("create hybrid checkpoint");
    assert!(
        ckpt_dir.join("ethrexdb.dat").exists(),
        "P1-7: hybrid checkpoint must include ethrexdb.dat"
    );
    let mut restored = open_hybrid_store(&ckpt_dir);
    restored
        .add_initial_state(genesis)
        .await
        .expect("init restored checkpoint");
    assert_eq!(restored.get_latest_block_number().expect("ckpt latest"), 3);
    assert_eq!(
        restored.inline_merkle_v2_head_root(),
        Some(block3a.header.state_root)
    );
    assert_eq!(
        restored
            .verify_inline_merkle_v2()
            .expect("verify restored checkpoint"),
        Some(block3a.header.state_root)
    );
    assert_eq!(
        restored
            .get_account_state_by_root(block3a.header.state_root, recipient_a)
            .expect("read recipient_a from checkpoint")
            .expect("recipient_a present")
            .balance,
        U256::from(500_000_000_000_000_000u64)
    );
}

/// Regression test for pivot-manifest retry, checkpoint and recovery safety:
/// - `create_checkpoint` refuses to run while a pivot manifest is pending.
/// - Retrying `bulk_load_inline_merkle_v2_staged_pivot` after a failed chain history finalization
///   preserves the original `.prev` generation (never overwriting it with an uncommitted pivot).
/// - A truncated `.prev` backup never clobbers an intact live `ethrexdb.dat` on recovery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pivot_manifest_retry_checkpoint_guard_and_corrupt_prev_safety() {
    struct EmptySlotOpener;
    impl ethrex_storage::api::FlatStateSlotOpener for EmptySlotOpener {
        fn open_slots(
            &self,
            _account_hash: H256,
        ) -> Result<
            Box<dyn Iterator<Item = Result<(H256, U256), ethrex_storage::error::StoreError>> + '_>,
            ethrex_storage::error::StoreError,
        > {
            Ok(Box::new(std::iter::empty()))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_l1_genesis_clean();
    let gen_addr = Address::from_low_u64_be(0x3131);
    genesis.alloc.insert(
        gen_addr,
        GenesisAccount {
            balance: U256::from(100_000),
            nonce: 1,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    let genesis_root = genesis.get_block().header.state_root;

    let build_single_acct = |addr: Address, bal: u64, nonce: u64| {
        let mut alloc = BTreeMap::new();
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(bal),
                nonce,
                code: Bytes::new(),
                storage: BTreeMap::new(),
            },
        );
        alloc
    };

    let ref_store = Store::new("", EngineType::InMemory).expect("ref");
    let p1_addr = Address::from_low_u64_be(0x4141);
    let p1_root = ref_store
        .setup_genesis_state_trie(build_single_acct(p1_addr, 200_000, 2))
        .await
        .expect("p1 root");
    let p2_addr = Address::from_low_u64_be(0x5151);
    let p2_root = ref_store
        .setup_genesis_state_trie(build_single_acct(p2_addr, 300_000, 3))
        .await
        .expect("p2 root");

    let mut store = open_hybrid_store(dir.path());
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("init genesis");
    store.flush_all_cfs().expect("flush genesis");

    // Attempt 1: staged pivot swap to P1 (without chain history finalization).
    let p1_acct = vec![Ok((
        keccak(p1_addr.as_bytes()),
        ethrex_common::types::AccountState {
            nonce: 2,
            balance: U256::from(200_000),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        },
    ))];
    store
        .bulk_load_inline_merkle_v2_staged_pivot(
            1,
            H256::repeat_byte(0x11),
            Some(p1_root),
            false,
            Box::new(p1_acct.into_iter()),
            &EmptySlotOpener,
        )
        .expect("staged pivot P1");

    // create_checkpoint must refuse while pivot manifest is active!
    let ckpt_dir = dir.path().join("blocked_ckpt");
    assert!(
        store.create_checkpoint(&ckpt_dir).is_err(),
        "create_checkpoint must reject while pivot installation is in progress"
    );

    // Attempt 2 retries staged pivot swap to P2 over the pending manifest!
    // Must preserve original genesis `.prev`, NOT overwrite it with uncommitted P1.
    let p2_acct = vec![Ok((
        keccak(p2_addr.as_bytes()),
        ethrex_common::types::AccountState {
            nonce: 3,
            balance: U256::from(300_000),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        },
    ))];
    store
        .bulk_load_inline_merkle_v2_staged_pivot(
            2,
            H256::repeat_byte(0x22),
            Some(p2_root),
            false,
            Box::new(p2_acct.into_iter()),
            &EmptySlotOpener,
        )
        .expect("retry staged pivot P2");

    // Simulate crash before chain history reaches P2 -> reopen must restore ORIGINAL genesis!
    drop(store);
    let reopened = open_hybrid_store(dir.path());
    assert_eq!(
        reopened.inline_merkle_v2_head_root(),
        Some(genesis_root),
        "crash after retried staged pivot must restore original genesis generation"
    );
    drop(reopened);

    // Simulate truncated `.prev` alongside a pending manifest while live
    // `ethrexdb.dat` is still intact genesis -> recovery must discard truncated `.prev` and
    // preserve intact `ethrexdb.dat`!
    std::fs::write(dir.path().join("ethrexdb.dat.prev"), b"truncated").expect("write bad prev");
    let manifest_json = format!(
        r#"{{"phase":"staged","target_block_number":3,"target_block_hash":[3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3],"target_state_root":[3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3],"prev_block_number":0,"prev_block_hash":{:?},"prev_state_root":{:?},"has_prev":true}}"#,
        genesis.get_block().hash().0,
        genesis_root.0
    );
    std::fs::write(dir.path().join("ethrexdb.pivot_manifest"), manifest_json)
        .expect("write manifest");

    let recovered = open_hybrid_store(dir.path());
    assert_eq!(
        recovered.inline_merkle_v2_head_root(),
        Some(genesis_root),
        "truncated .prev must never clobber intact live ethrexdb.dat"
    );
    assert!(
        !dir.path().join("ethrexdb.dat.prev").exists(),
        "truncated .prev must be cleaned up"
    );
    assert!(
        !dir.path().join("ethrexdb.pivot_manifest").exists(),
        "manifest must be cleaned up"
    );
}

/// P1 + P0 #2 regression test:
/// - Unchanged `storage_root` contracts are preserved across a pivot change with ZERO redundant
///   storage fetches or healing.
/// - Changed contracts (modified slots, deleted slots, added slots), deleted accounts, and newly
///   created contracts DO heal cleanly in flat staging and ingest directly into `EthrexDbHybrid`
///   matching the exact Pivot 2 Yellow Paper `state_root`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unchanged_storage_root_preserved_across_pivot_and_changed_contract_heals_exact_root() {
    use super::AccountStorageRoots;
    use super::code_collector::CodeHashCollector;
    use super::flat_healing::{
        FlatHealingTimings, FlatStorageHealOutcome, heal_flat_state_wrap, heal_flat_storage,
    };
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, partition_accounts_by_shard, shard_for_account,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    let unchanged_addr = Address::from_low_u64_be(0x1001);
    let changed_addr = Address::from_low_u64_be(0x1002);
    let deleted_addr = Address::from_low_u64_be(0x1003);
    let added_addr = Address::from_low_u64_be(0x1004);
    let balance_only_addr = Address::from_low_u64_be(0x1005);

    let unchanged_code: Bytes = vec![0x60, 0x01, 0x60, 0x00, 0xf3].into();
    let changed_code: Bytes = vec![0x60, 0x02, 0x60, 0x00, 0xf3].into();
    let added_code: Bytes = vec![0x60, 0x04, 0x60, 0x00, 0xf3].into();

    let unchanged_storage: BTreeMap<U256, U256> = (1u64..=50)
        .map(|j| (U256::from(j), U256::from(10_000 + j)))
        .collect();
    let changed_storage_p1: BTreeMap<U256, U256> = (1u64..=50)
        .map(|j| (U256::from(j), U256::from(20_000 + j)))
        .collect();
    // On Pivot 2: modify slots 1..=10, delete slots 46..=50, add slots 51..=55!
    let mut changed_storage_p2: BTreeMap<U256, U256> = (1u64..=45)
        .map(|j| {
            let val = if j <= 10 {
                U256::from(99_000 + j)
            } else {
                U256::from(20_000 + j)
            };
            (U256::from(j), val)
        })
        .collect();
    for j in 51u64..=55 {
        changed_storage_p2.insert(U256::from(j), U256::from(55_000 + j));
    }
    let added_storage_p2: BTreeMap<U256, U256> = (1u64..=20)
        .map(|j| (U256::from(j), U256::from(77_000 + j)))
        .collect();

    // Seed Pivot 1 state (to compute exact Pivot 1 storage roots and stage them locally).
    let mut p1_alloc: BTreeMap<Address, GenesisAccount> = BTreeMap::new();
    p1_alloc.insert(
        unchanged_addr,
        GenesisAccount {
            balance: U256::from(100),
            nonce: 1,
            code: unchanged_code.clone(),
            storage: unchanged_storage.clone(),
        },
    );
    p1_alloc.insert(
        changed_addr,
        GenesisAccount {
            balance: U256::from(200),
            nonce: 1,
            code: changed_code.clone(),
            storage: changed_storage_p1.clone(),
        },
    );
    p1_alloc.insert(
        deleted_addr,
        GenesisAccount {
            balance: U256::from(300),
            nonce: 2,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    // `balance_only_addr` has storage unchanged across P1 -> P2, ONLY balance changes!
    p1_alloc.insert(
        balance_only_addr,
        GenesisAccount {
            balance: U256::from(500),
            nonce: 1,
            code: unchanged_code.clone(),
            storage: unchanged_storage.clone(),
        },
    );

    let ref_p1 = Store::new("", EngineType::InMemory).expect("ref p1");
    let p1_root = ref_p1
        .setup_genesis_state_trie(p1_alloc.clone())
        .await
        .expect("p1 trie");

    // Seed Pivot 2 state on provider (served over live loopback RLPx).
    let mut p2_alloc: BTreeMap<Address, GenesisAccount> = BTreeMap::new();
    p2_alloc.insert(
        unchanged_addr,
        GenesisAccount {
            balance: U256::from(100),
            nonce: 1,
            code: unchanged_code.clone(),
            storage: unchanged_storage.clone(),
        },
    );
    p2_alloc.insert(
        changed_addr,
        GenesisAccount {
            balance: U256::from(250),
            nonce: 2,
            code: changed_code.clone(),
            storage: changed_storage_p2.clone(),
        },
    );
    p2_alloc.insert(
        added_addr,
        GenesisAccount {
            balance: U256::from(400),
            nonce: 1,
            code: added_code.clone(),
            storage: added_storage_p2.clone(),
        },
    );
    // Same storage_root as P1, only balance changed -> state healing visits this leaf,
    // sees matching `verified_storage_roots`, and MUST REUSE its storage!
    p2_alloc.insert(
        balance_only_addr,
        GenesisAccount {
            balance: U256::from(999),
            nonce: 2,
            code: unchanged_code.clone(),
            storage: unchanged_storage.clone(),
        },
    );

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut p2_block = genesis.get_block();
    p2_block.header.parent_hash = p2_block.hash();
    p2_block.header.number = 2;
    p2_block.header.timestamp = current_unix_time();
    p2_block.header.state_root = provider
        .setup_genesis_state_trie(p2_alloc)
        .await
        .expect("p2 trie");
    p2_block.header.hash = Default::default();
    let p2_hash = p2_block.hash();
    provider.add_block(p2_block.clone()).await.expect("add p2");
    provider
        .forkchoice_update(vec![(2, p2_hash)], 2, p2_hash, None, None)
        .await
        .expect("fcu p2");

    // Populate `SnapFlatStaging` with Pivot 1's complete flat state and mark verified storage roots.
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage")).expect("stage"));
    let mut storage_accounts = AccountStorageRoots::default();
    let mut p1_accts = Vec::new();
    for (addr, gen_acct) in &p1_alloc {
        let acct_hash = keccak(addr.as_bytes());
        let st = ref_p1
            .get_account_state_by_root_and_acc_hash(p1_root, acct_hash)
            .expect("get p1 acct")
            .expect("p1 acct present");
        p1_accts.push((acct_hash, st));
        if !gen_acct.storage.is_empty() {
            let slots: Vec<(H256, H256, U256)> = gen_acct
                .storage
                .iter()
                .map(|(k, v)| (acct_hash, keccak(k.to_big_endian()), *v))
                .collect();
            staging
                .write_storage_batch(shard_for_account(acct_hash), slots)
                .expect("write p1 slots");
            storage_accounts.record_verified_storage_root(acct_hash, st.storage_root);
        }
    }
    for (shard, entries) in partition_accounts_by_shard(p1_accts)
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, entries)
            .expect("write p1 accts");
    }

    // Launch loopback RLPx server serving Pivot 2.
    let server = p2p_context(31, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));

    let client_dir = dir.path().join("ethrexdb_client");
    let mut client_store = open_hybrid_store(&client_dir);
    client_store
        .add_initial_state(genesis.clone())
        .await
        .expect("client genesis");
    let client_ctx = p2p_context(32, client_store.clone());
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer connect");

    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
    let mut code_collector = CodeHashCollector::new(dir.path().join("codes"));
    std::fs::create_dir_all(dir.path().join("codes")).expect("codes dir");
    // Pre-register Pivot 1 codes so Pivot 2 ingestion has all required bytecodes.
    code_collector.add(keccak(&unchanged_code));
    code_collector.add(keccak(&changed_code));

    let (_p1_computed, mut account_hash_index) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("hash index");
    let mut timings = FlatHealingTimings::default();
    let mut state_leafs = 0u64;
    let mut storage_leafs = 0u64;
    let deadline = current_unix_time() + 60;

    let state_done = heal_flat_state_wrap(
        p2_block.header.state_root,
        &staging,
        &mut account_hash_index,
        &peers,
        deadline,
        &mut state_leafs,
        &mut storage_accounts,
        &mut code_collector,
        &mut timings,
    )
    .await
    .expect("flat state heal");
    assert!(state_done);

    // CRITICAL P1 ASSERTIONS:
    // 1. `balance_only_addr` had its account leaf healed (balance changed 500 -> 999),
    //    but its `storage_root` was UNCHANGED -> MUST NOT be queued in `healed_accounts`,
    //    and `reused_storage_accounts` MUST have incremented!
    let balance_only_hash = keccak(balance_only_addr.as_bytes());
    let unchanged_hash = keccak(unchanged_addr.as_bytes());
    let changed_hash = keccak(changed_addr.as_bytes());
    let added_hash = keccak(added_addr.as_bytes());
    let deleted_hash = keccak(deleted_addr.as_bytes());

    assert!(
        !storage_accounts
            .healed_accounts
            .contains(&balance_only_hash),
        "contract with unchanged storage_root must NOT be queued for storage healing"
    );
    assert!(
        !storage_accounts.healed_accounts.contains(&unchanged_hash),
        "unchanged contract must NOT be queued for storage healing"
    );
    assert!(
        storage_accounts.reused_storage_accounts >= 1,
        "expected >= 1 reused storage_root across pivot update"
    );
    assert!(
        storage_accounts.healed_accounts.contains(&changed_hash),
        "contract with changed storage_root MUST be queued for storage healing"
    );
    assert!(
        storage_accounts.healed_accounts.contains(&added_hash),
        "newly created contract MUST be queued for storage healing"
    );
    assert!(
        staging
            .get_account(deleted_hash)
            .expect("get deleted")
            .is_none(),
        "deleted account must be removed from flat staging"
    );

    let no_escalate = std::collections::HashSet::new();
    let mut heal_group = 0usize;
    let storage_outcome = heal_flat_storage(
        p2_block.header.state_root,
        &staging,
        &mut storage_accounts,
        &no_escalate,
        &mut heal_group,
        &mut peers,
        deadline,
        &mut storage_leafs,
        &mut timings,
    )
    .await
    .expect("flat storage heal");
    assert_eq!(storage_outcome, FlatStorageHealOutcome::Complete);
    assert!(storage_accounts.healed_accounts.is_empty());

    // Download bytecodes (including newly added contract's code discovered during state healing).
    code_collector
        .download_pending(&mut peers, &client_store)
        .await
        .expect("download codes");
    server_handle.abort();

    // Direct single-pass ingestion into EthrexDB v6 MUST reproduce EXACT Pivot 2 state_root!
    let computed = staging
        .ingest_into_ethrexdb_v6(&client_store, 2, p2_hash, p2_block.header.state_root)
        .expect("ingest healed flat staging into ethrexdb v6");
    assert_eq!(computed, p2_block.header.state_root);
    assert_eq!(
        client_store.verify_inline_merkle_v2().expect("verify v2"),
        Some(p2_block.header.state_root)
    );

    // Spot-check modified, deleted, added, and reused slots in live EthrexDB!
    let view = client_store
        .state_view(p2_block.header.state_root)
        .expect("view")
        .expect("root present");
    assert_eq!(
        view.storage_at(changed_addr, H256::from(U256::from(1).to_big_endian()))
            .expect("slot 1"),
        Some(U256::from(99_001))
    );
    assert_eq!(
        view.storage_at(changed_addr, H256::from(U256::from(48).to_big_endian()))
            .expect("deleted slot 48"),
        None
    );
    assert_eq!(
        view.storage_at(changed_addr, H256::from(U256::from(53).to_big_endian()))
            .expect("added slot 53"),
        Some(U256::from(55_053))
    );
    assert_eq!(
        view.storage_at(
            balance_only_addr,
            H256::from(U256::from(25).to_big_endian())
        )
        .expect("reused slot 25"),
        Some(U256::from(10_025))
    );
    assert_eq!(
        view.account_state(deleted_addr).expect("deleted acct"),
        None
    );
}

/// P0 #2 + P0-2 + P1-2 + P1 restart test: proves EthrexDB Snap/1 sync:
/// - Creates ZERO `snap1_trie_scratch` chain history directory.
/// - Cleanly resumes from a crash-consistent `snap1_flat_staging/manifest.bin` checkpoint.
/// - Reuses already-verified storage accounts (zero redundant fetches for pre-verified contracts, P2-1).
/// - Clears stale slots from an earlier crash via complete-range replacement (P1-2).
/// - Cancels and drops an abandoned-fork obsolete bytecode hash unavailable from peers (P0-2).
/// - Activates the exact verified `state_root` in EthrexDB Format v6 and cleans up staging.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ethrexdb_snap1_zero_rocksdb_trie_and_resumes_flat_staging_checkpoint() {
    use super::AccountStorageRoots;
    use super::flat_staging::{
        FLAT_STAGING_DIR_NAME, SnapFlatStaging, partition_accounts_by_shard, shard_for_account,
    };
    use super::storage_ingest::{
        CleanEmptyScope, StorageRangeDeferralMode, stream_storage_ranges_flat,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    let mut alloc: BTreeMap<Address, GenesisAccount> = BTreeMap::new();
    for i in 1u64..=20 {
        let storage: BTreeMap<U256, U256> = (1u64..=15)
            .map(|j| (U256::from(j), U256::from(i * 1000 + j)))
            .collect();
        let code: Bytes = vec![0x60, (i & 0xff) as u8, 0x60, 0x00, 0xf3].into();
        alloc.insert(
            Address::from_low_u64_be(0x5000 + i),
            GenesisAccount {
                balance: U256::from(i * 100),
                nonce: 1,
                code,
                storage,
            },
        );
    }

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = provider
        .setup_genesis_state_trie(alloc.clone())
        .await
        .expect("seed state");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("add pivot");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    let client_dir = dir.path().join("client");
    let mut store = open_hybrid_store(&client_dir);
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("client genesis");
    let genesis_hash = store
        .get_canonical_block_hash(0)
        .await
        .expect("genesis hash")
        .expect("present");

    // Pre-populate `snap1_flat_staging` with:
    // 1. All 20 canonical accounts + verified storage for the first 10 contracts.
    // 2. A stale zombie slot `0xdead` on contract #11 (unverified) to prove P1-2 complete-range replacement.
    // 3. An obsolete abandoned-fork contract whose bytecode DOES NOT EXIST on any peer (P0-2).
    let staging_dir = client_dir.join(FLAT_STAGING_DIR_NAME);
    let mut verified_roots_map = crate::sync::verified_roots::VerifiedStorageRoots::new();
    let mut verified_pairs: Vec<(H256, H256)> = Vec::new();
    let mut unverified_roots: Vec<(H256, H256)> = Vec::new();
    {
        let staging = SnapFlatStaging::open_fresh(staging_dir.clone()).expect("open stage");
        let mut accts = Vec::new();
        for (idx, (addr, gen_acct)) in alloc.iter().enumerate() {
            let acct_hash = keccak(addr.as_bytes());
            let st = provider
                .get_account_state_by_root_and_acc_hash(pivot.header.state_root, acct_hash)
                .expect("read acct")
                .expect("present");
            accts.push((acct_hash, st));
            if idx < 10 {
                let slots: Vec<(H256, H256, U256)> = gen_acct
                    .storage
                    .iter()
                    .map(|(k, v)| (acct_hash, keccak(k.to_big_endian()), *v))
                    .collect();
                staging
                    .write_storage_batch(shard_for_account(acct_hash), slots)
                    .expect("write slots");
                verified_roots_map.insert(acct_hash, st.storage_root);
                verified_pairs.push((acct_hash, st.storage_root));
            } else {
                unverified_roots.push((acct_hash, st.storage_root));
                if idx == 10 {
                    // P1-2: Seed a stale deleted slot from an earlier crashed pivot!
                    staging
                        .write_storage_batch(
                            shard_for_account(acct_hash),
                            vec![(acct_hash, H256::repeat_byte(0xde), U256::from(0xdead))],
                        )
                        .expect("seed stale slot");
                }
            }
        }
        // P0-2: Seed an abandoned-fork contract with unavailable bytecode (peers cannot serve it!).
        let obsolete_addr = Address::from_low_u64_be(0x9999);
        let obsolete_hash = keccak(obsolete_addr.as_bytes());
        let obsolete_code_hash = keccak(b"abandoned-fork-obsolete-bytecode-never-served");
        accts.push((
            obsolete_hash,
            AccountState {
                nonce: 1,
                balance: U256::from(1),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: obsolete_code_hash,
            },
        ));

        for (shard, entries) in partition_accounts_by_shard(accts).into_iter().enumerate() {
            staging
                .write_account_batch(shard, entries)
                .expect("write accts");
        }
        staging
            .commit_manifest(
                genesis_hash,
                true,
                1,
                pivot_hash,
                pivot.header.state_root,
                &verified_roots_map,
            )
            .expect("commit manifest");
    }

    let mut server_handles = Vec::new();
    let mut targets = Vec::new();
    for key in 41u8..=44 {
        let server = p2p_context(key, provider.clone());
        server.blockchain.set_synced();
        targets.push(server.local_node.clone());
        server_handles.push(tokio::spawn(serve_p2p_requests(server)));
    }
    let client_ctx = p2p_context(49, store.clone());
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    for t in targets {
        initiator.initiate(t).expect("dial");
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect");

    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);

    // P2-1 explicit reuse proof: verify `stream_storage_ranges_flat` skips all 10 pre-verified
    // contracts (0 slots fetched for them) and downloads ONLY the 10 unverified contracts (150 slots)!
    {
        let probe_dir = dir.path().join("reuse_probe");
        let probe_staging = Arc::new(SnapFlatStaging::open_fresh(probe_dir).expect("probe stage"));
        let mut probe_roots = AccountStorageRoots::default();
        for &(acct, root) in &verified_pairs {
            probe_roots.record_verified_storage_root(acct, root);
            probe_roots
                .accounts_with_storage_root
                .insert(acct, (Some(root), Vec::new()));
        }
        for &(acct, root) in &unverified_roots {
            probe_roots
                .accounts_with_storage_root
                .insert(acct, (Some(root), Vec::new()));
        }
        let stats = stream_storage_ranges_flat(
            &mut peers,
            &mut probe_roots,
            &pivot.header,
            &probe_staging,
            StorageRangeDeferralMode::StrictFreshRoots,
            true,
            CleanEmptyScope::None,
        )
        .await
        .expect("probe storage");
        assert_eq!(
            stats.accounts_reused, 10,
            "must reuse all 10 verified contracts"
        );
        assert_eq!(
            stats.accounts_completed, 10,
            "must fetch ONLY the 10 unverified contracts"
        );
        assert_eq!(
            stats.slots_downloaded, 150,
            "must download exact 10 * 15 = 150 slots (zero redundant fetches for verified contracts)"
        );
    }

    let mut sync_state = SnapBlockSyncState::new(store.clone());
    sync_state
        .process_incoming_headers(std::iter::once(pivot.header.clone()))
        .await
        .expect("seed header");

    let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));
    store.set_snap_sync_active(true);
    let target = crate::sync::full::SyncTargetGuard::from_epoch(store.fcu_epoch(), pivot.hash());
    let published = tokio::time::timeout(
        Duration::from_secs(30),
        snap_sync::snap_sync(
            &mut peers,
            &store,
            &mut sync_state,
            client_ctx.blockchain.clone(),
            &client_dir,
            &diagnostics,
            &target,
        ),
    )
    .await
    .expect("resumed snap_sync timeout (P0-2 obsolete bytecode must NOT hang!)")
    .expect("resumed snap_sync succeeded (P1-2 stale slot replaced!)");
    assert!(published);

    for h in server_handles {
        h.abort();
    }

    assert!(
        !client_dir.join("snap1_trie_scratch").exists(),
        "EthrexDB Snap/1 must NEVER create snap1_trie_scratch chain history directory"
    );
    assert!(
        !staging_dir.exists(),
        "snap1_flat_staging must be cleaned up after atomic activation"
    );
    // P2-2: Verify end-to-end resumed `snap_sync` actually reused all 10 pre-verified contracts
    // (plus any verified siblings touched during state healing of the obsolete contract) and
    // downloaded ONLY the 10 unverified contracts (150 slots total).
    {
        let diag = diagnostics.read().await;
        assert!(
            diag.phase_progress
                .get("reused_storage_accounts")
                .copied()
                .unwrap_or(0)
                >= 10,
            "resumed snap_sync must reuse at least the 10 pre-verified contracts (got {:?})",
            diag.phase_progress.get("reused_storage_accounts")
        );
        assert_eq!(
            diag.phase_progress
                .get("downloaded_storage_accounts")
                .copied(),
            Some(10),
            "resumed snap_sync must download ONLY the 10 unverified contracts"
        );
        assert_eq!(
            diag.phase_progress.get("downloaded_storage_slots").copied(),
            Some(150),
            "resumed snap_sync must download exact 150 slots for the 10 unverified contracts"
        );
    }
    assert_eq!(
        store.verify_inline_merkle_v2().expect("verify"),
        Some(pivot.header.state_root)
    );
}

/// P0-1 regression test: 1,001 contracts sharing one storage root `R1` across a pivot rotation:
/// - Case A: owner #0 mutated to `R2`, while owners 1..=1000 still have `R1`. Representative
///   rotation authenticates the group using owner #1 and completes cleanly without livelock!
/// - Case B: ALL 1,001 contracts mutated to `R2`. Proof-mismatch deferral atomically removes
///   all 1,001 from `accounts_with_storage_root` into `healed_accounts` in ONE bounded round!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_1_shared_root_1001_owners_completes_bounded_without_livelock() {
    use super::AccountStorageRoots;
    use super::flat_staging::SnapFlatStaging;
    use super::storage_ingest::{
        CleanEmptyScope, StorageRangeDeferralMode, stream_storage_ranges_flat,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    let shared_storage: BTreeMap<U256, U256> =
        [(U256::from(1), U256::from(42))].into_iter().collect();
    let mutated_storage: BTreeMap<U256, U256> =
        [(U256::from(1), U256::from(9999))].into_iter().collect();

    // Compute `R1` (shared_storage root).
    let mut ref_store = Store::new("", EngineType::InMemory).expect("ref");
    ref_store
        .add_initial_state(genesis.clone())
        .await
        .expect("ref genesis");
    let mut ref_alloc = BTreeMap::new();
    let sample_addr = Address::from_low_u64_be(0x7000);
    ref_alloc.insert(
        sample_addr,
        GenesisAccount {
            balance: U256::from(1),
            nonce: 1,
            code: Bytes::new(),
            storage: shared_storage.clone(),
        },
    );
    let ref_root = ref_store
        .setup_genesis_state_trie(ref_alloc)
        .await
        .expect("ref trie");
    let r1 = ref_store
        .get_account_state_by_root_and_acc_hash(ref_root, keccak(sample_addr.as_bytes()))
        .expect("get sample")
        .expect("present")
        .storage_root;

    // Build Pivot 2 provider state:
    // - Cohort A (1,001 accounts): mutate the EXACT minimum-keccak account (1st scheduled
    //   representative in `BTreeMap` order, P2-3!) so representative rotation 0 -> 1 genuinely fires!
    // - Cohort B (1,001 accounts): ALL 1,001 have `mutated_storage` while client expects `R1`.
    // - Cohort C (1,001 accounts): 1,001 DISTINCT unavailable roots absent from Pivot 2 (P0-1).
    let mut p2_alloc: BTreeMap<Address, GenesisAccount> = BTreeMap::new();
    let cohort_a_pairs: Vec<(Address, H256)> = (0u64..1001)
        .map(|i| {
            let addr = Address::from_low_u64_be(0x10_0000 + i);
            (addr, keccak(addr.as_bytes()))
        })
        .collect();
    let min_cohort_a_hash = cohort_a_pairs
        .iter()
        .map(|(_, h)| *h)
        .min()
        .expect("non-empty cohort A");
    let cohort_a: Vec<H256> = cohort_a_pairs.iter().map(|(_, h)| *h).collect();
    let mut cohort_b = Vec::with_capacity(1001);

    for &(addr_a, hash_a) in &cohort_a_pairs {
        p2_alloc.insert(
            addr_a,
            GenesisAccount {
                balance: U256::from(1),
                nonce: 1,
                code: Bytes::new(),
                storage: if hash_a == min_cohort_a_hash {
                    mutated_storage.clone()
                } else {
                    shared_storage.clone()
                },
            },
        );
    }
    for i in 0u64..1001 {
        let addr_b = Address::from_low_u64_be(0x20_0000 + i);
        cohort_b.push(keccak(addr_b.as_bytes()));
        p2_alloc.insert(
            addr_b,
            GenesisAccount {
                balance: U256::from(1),
                nonce: 1,
                code: Bytes::new(),
                storage: mutated_storage.clone(),
            },
        );
    }

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut p2 = genesis.get_block();
    p2.header.parent_hash = p2.hash();
    p2.header.number = 2;
    p2.header.timestamp = current_unix_time();
    p2.header.state_root = provider
        .setup_genesis_state_trie(p2_alloc)
        .await
        .expect("p2 trie");
    p2.header.hash = Default::default();
    let p2_hash = p2.hash();
    provider.add_block(p2.clone()).await.expect("add p2");
    provider
        .forkchoice_update(vec![(2, p2_hash)], 2, p2_hash, None, None)
        .await
        .expect("fcu");

    let server = p2p_context(61, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));

    let mut client_store = Store::new("", EngineType::InMemory).expect("client");
    client_store
        .add_initial_state(genesis)
        .await
        .expect("client genesis");
    let client_ctx = p2p_context(62, client_store);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect");

    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);

    // Case A: 1,001 shared-root owners where owner #0 mutated on Pivot 2.
    {
        let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("case_a")).expect("s"));
        let mut roots = AccountStorageRoots::default();
        for &acct in &cohort_a {
            roots
                .accounts_with_storage_root
                .insert(acct, (Some(r1), Vec::new()));
        }
        let stats = tokio::time::timeout(
            Duration::from_secs(15),
            stream_storage_ranges_flat(
                &mut peers,
                &mut roots,
                &p2.header,
                &staging,
                StorageRangeDeferralMode::StalePivotRoots,
                true,
                CleanEmptyScope::None,
            ),
        )
        .await
        .expect("Case A must finish promptly without livelock")
        .expect("Case A ok");
        assert!(
            roots.accounts_with_storage_root.is_empty(),
            "all 1,001 Cohort A accounts must drain in 1 round"
        );
        assert_eq!(stats.accounts_completed, 1001);
        assert!(stats.dispatched_failed_accounts.is_empty());
    }

    // Case B: ALL 1,001 owners mutated on Pivot 2 (client still expects R1).
    {
        let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("case_b")).expect("s"));
        let mut roots = AccountStorageRoots::default();
        for &acct in &cohort_b {
            roots
                .accounts_with_storage_root
                .insert(acct, (Some(r1), Vec::new()));
        }
        let stats = tokio::time::timeout(
            Duration::from_secs(15),
            stream_storage_ranges_flat(
                &mut peers,
                &mut roots,
                &p2.header,
                &staging,
                StorageRangeDeferralMode::StalePivotRoots,
                true,
                CleanEmptyScope::None,
            ),
        )
        .await
        .expect("Case B must defer all 1,001 owners cleanly without livelock")
        .expect("Case B ok");
        assert!(
            roots.accounts_with_storage_root.is_empty(),
            "deferred group MUST be atomically removed from accounts_with_storage_root"
        );
        assert_eq!(
            roots.healed_accounts.len(),
            1001,
            "all 1,001 mutated owners must transfer to healed_accounts"
        );
        assert_eq!(
            roots.incomplete_bulk_accounts.len(),
            1001,
            "proof-mismatch deferred owners must also be marked incomplete_bulk_accounts"
        );
        assert_eq!(
            stats.dispatched_failed_accounts.len(),
            1001,
            "dispatched proof-mismatch group must record dispatched_failed_accounts"
        );
        assert_eq!(stats.accounts_deferred_stale_root, 1001);
    }

    // Case C (P0-1): 1,001 DISTINCT unavailable/disappeared storage roots (absent on Pivot 2 ->
    // provider legitimately returns empty responses). Bulk PeerFailure bisection + single-group
    // deferral MUST drain all 1,001 into `healed_accounts` cleanly without livelock!
    {
        let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("case_c")).expect("s"));
        let mut roots = AccountStorageRoots::default();
        for i in 0u64..1001 {
            let gone_addr = Address::from_low_u64_be(0x30_0000 + i);
            let distinct_root = keccak((0x9000_0000u64 + i).to_be_bytes());
            roots.accounts_with_storage_root.insert(
                keccak(gone_addr.as_bytes()),
                (Some(distinct_root), Vec::new()),
            );
        }
        let stats = tokio::time::timeout(
            Duration::from_secs(30),
            stream_storage_ranges_flat(
                &mut peers,
                &mut roots,
                &p2.header,
                &staging,
                StorageRangeDeferralMode::StalePivotRoots,
                true,
                CleanEmptyScope::None,
            ),
        )
        .await
        .expect("Case C (1,001 distinct disappeared roots) must complete bounded without livelock")
        .expect("Case C ok");
        assert!(
            roots.accounts_with_storage_root.is_empty(),
            "all 1,001 distinct unavailable accounts must be removed from pending ranges"
        );
        assert_eq!(
            roots.incomplete_bulk_accounts.len(),
            1001,
            "mass-stale deferred accounts must be marked incomplete_bulk_accounts"
        );
        assert!(
            stats.dispatched_failed_accounts.len() < 1001,
            "untouched accounts swept by mass-stale must NOT consume dispatched_failed_accounts budget"
        );
        assert_eq!(
            roots.healed_accounts.len(),
            1001,
            "all 1,001 distinct unavailable accounts must transfer to healed_accounts"
        );
        assert_eq!(stats.accounts_deferred_stale_root, 1001);
    }

    server_handle.abort();
}

/// P1-5 regression test: a split storage account interval starting strictly past the contract's
/// last existing slot hash returns an empty slot list with a Merkle absence proof. Verify that
/// `stream_storage_ranges_flat` validates the proof and completes the interval on the first try!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p1_5_proof_backed_empty_storage_interval_verifies_and_completes() {
    use super::AccountStorageRoots;
    use super::flat_staging::SnapFlatStaging;
    use super::storage_ingest::{
        CleanEmptyScope, StorageRangeDeferralMode, stream_storage_ranges_flat,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    // Find 4 slot keys whose keccak hashes are all strictly below `0x80..00`.
    let mut storage = BTreeMap::new();
    let mut max_slot_hash = H256::zero();
    for k in 1u64..100 {
        let h = keccak(U256::from(k).to_big_endian());
        if h.0[0] < 0x40 {
            storage.insert(U256::from(k), U256::from(k * 10));
            if h > max_slot_hash {
                max_slot_hash = h;
            }
            if storage.len() == 4 {
                break;
            }
        }
    }
    assert_eq!(storage.len(), 4);
    assert!(max_slot_hash.0[0] < 0x40);

    let contract_addr = Address::from_low_u64_be(0x8888);
    let contract_hash = keccak(contract_addr.as_bytes());
    let mut alloc = BTreeMap::new();
    alloc.insert(
        contract_addr,
        GenesisAccount {
            balance: U256::from(1),
            nonce: 1,
            code: Bytes::new(),
            storage,
        },
    );

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = provider
        .setup_genesis_state_trie(alloc)
        .await
        .expect("seed trie");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("add pivot");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    let storage_root = provider
        .get_account_state_by_root_and_acc_hash(pivot.header.state_root, contract_hash)
        .expect("get acct")
        .expect("present")
        .storage_root;

    let server = p2p_context(71, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));

    let mut client_store = Store::new("", EngineType::InMemory).expect("client");
    client_store
        .add_initial_state(genesis)
        .await
        .expect("client genesis");
    let client_ctx = p2p_context(72, client_store);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect");

    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage")).expect("stage"));

    // Split into 2 intervals:
    // - [0x00..00, 0x7f..ff] (contains all 4 slots)
    // - [0x80..00, 0xff..ff] (EMPTY suffix -> server returns `slots=[]` + absence proof!)
    let mut split_start = H256::zero();
    split_start.0[0] = 0x80;
    let mut lower_end = H256::repeat_byte(0xff);
    lower_end.0[0] = 0x7f;

    let mut roots = AccountStorageRoots::default();
    roots.accounts_with_storage_root.insert(
        contract_hash,
        (
            Some(storage_root),
            vec![
                (H256::zero(), lower_end),
                (split_start, H256::repeat_byte(0xff)),
            ],
        ),
    );

    let stats = tokio::time::timeout(
        Duration::from_secs(10),
        stream_storage_ranges_flat(
            &mut peers,
            &mut roots,
            &pivot.header,
            &staging,
            StorageRangeDeferralMode::StrictFreshRoots,
            false,
            CleanEmptyScope::None,
        ),
    )
    .await
    .expect("proof-backed empty storage suffix must NOT spin or retry forever (P1-5)")
    .expect("storage round succeeded");

    server_handle.abort();
    assert!(
        roots.accounts_with_storage_root.is_empty(),
        "both lower and empty-suffix intervals must complete cleanly"
    );
    assert_eq!(stats.slots_downloaded, 4);
    assert_eq!(stats.accounts_completed, 1);
}

/// Regression test proving that healed storage candidates with ZERO local flat storage
/// (or flagged in `incomplete_bulk_accounts`) are routed to fast `GetStorageRanges`
/// (`stream_storage_ranges_flat`) instead of `GetTrieNodes`, while contracts with existing
/// complete local storage stay on incremental `GetTrieNodes` delta healing, and EOAs are pruned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn healed_empty_and_incomplete_storage_routes_to_bulk_ranges_while_delta_uses_trie_nodes() {
    use super::AccountStorageRoots;
    use super::code_collector::CodeHashCollector;
    use super::flat_healing::{
        FlatHealingTimings, FlatStorageHealOutcome, heal_flat_storage,
        partition_healed_storage_for_bulk_redownload,
    };
    use super::flat_staging::{SnapFlatStaging, partition_accounts_by_shard, shard_for_account};
    use super::storage_ingest::{
        CleanEmptyScope, StorageRangeDeferralMode, stream_storage_ranges_flat,
    };
    use std::collections::HashSet;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    let empty_local_addr = Address::from_low_u64_be(0x8801);
    let incomplete_bulk_addr = Address::from_low_u64_be(0x8802);
    let delta_addr = Address::from_low_u64_be(0x8803);
    let eoa_addr = Address::from_low_u64_be(0x8804);

    let empty_local_hash = keccak(empty_local_addr.as_bytes());
    let incomplete_bulk_hash = keccak(incomplete_bulk_addr.as_bytes());
    let delta_hash = keccak(delta_addr.as_bytes());
    let eoa_hash = keccak(eoa_addr.as_bytes());

    let code_a: Bytes = vec![0x60, 0xaa, 0x60, 0x00, 0xf3].into();
    let code_b: Bytes = vec![0x60, 0xbb, 0x60, 0x00, 0xf3].into();
    let code_c: Bytes = vec![0x60, 0xcc, 0x60, 0x00, 0xf3].into();

    let empty_local_storage: BTreeMap<U256, U256> = (1u64..=40)
        .map(|i| (U256::from(i), U256::from(10_000 + i)))
        .collect();
    let incomplete_bulk_storage: BTreeMap<U256, U256> = (1u64..=30)
        .map(|i| (U256::from(i), U256::from(20_000 + i)))
        .collect();
    let delta_server_storage: BTreeMap<U256, U256> = (1u64..=30)
        .map(|i| {
            let v = if i == 15 {
                U256::from(99_999)
            } else {
                U256::from(30_000 + i)
            };
            (U256::from(i), v)
        })
        .collect();

    let mut server_alloc = BTreeMap::new();
    server_alloc.insert(
        empty_local_addr,
        GenesisAccount {
            balance: U256::from(100),
            nonce: 1,
            code: code_a.clone(),
            storage: empty_local_storage.clone(),
        },
    );
    server_alloc.insert(
        incomplete_bulk_addr,
        GenesisAccount {
            balance: U256::from(200),
            nonce: 2,
            code: code_b.clone(),
            storage: incomplete_bulk_storage.clone(),
        },
    );
    server_alloc.insert(
        delta_addr,
        GenesisAccount {
            balance: U256::from(300),
            nonce: 3,
            code: code_c.clone(),
            storage: delta_server_storage.clone(),
        },
    );
    server_alloc.insert(
        eoa_addr,
        GenesisAccount {
            balance: U256::from(400),
            nonce: 4,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = provider
        .setup_genesis_state_trie(server_alloc.clone())
        .await
        .expect("seed server trie");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("add pivot");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    // Stage ALL 4 accounts at the healed pivot state (as if State Healing just finished):
    // - `empty_local_addr`: ZERO local storage slots on disk
    // - `incomplete_bulk_addr`: only 5 partial slots + 1 stale deleted slot (999) on disk
    // - `delta_addr`: all 30 slots on disk except slot 15 still has old value (30_015 vs 99_999)
    // - `eoa_addr`: EMPTY_TRIE_HASH
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage")).expect("stage"));
    let mut staged_accounts = Vec::new();
    for addr in [empty_local_addr, incomplete_bulk_addr, delta_addr, eoa_addr] {
        let acct_hash = keccak(addr.as_bytes());
        let st = provider
            .get_account_state_by_root_and_acc_hash(pivot.header.state_root, acct_hash)
            .expect("get server acct")
            .expect("acct present");
        staged_accounts.push((acct_hash, st));
    }
    for (shard, entries) in partition_accounts_by_shard(staged_accounts)
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, entries)
            .expect("write staged accounts");
    }

    // Seed partial + stale slots for `incomplete_bulk_addr`.
    let mut partial_slots: Vec<(H256, H256, U256)> = (1u64..=5)
        .map(|i| {
            (
                incomplete_bulk_hash,
                keccak(U256::from(i).to_big_endian()),
                U256::from(20_000 + i),
            )
        })
        .collect();
    partial_slots.push((
        incomplete_bulk_hash,
        keccak(U256::from(999u64).to_big_endian()),
        U256::from(777_777),
    ));
    staging
        .write_storage_batch(shard_for_account(incomplete_bulk_hash), partial_slots)
        .expect("write partial slots");

    // Seed old local slots for `delta_addr` (only slot 15 differs from server).
    let delta_old_slots: Vec<(H256, H256, U256)> = (1u64..=30)
        .map(|i| {
            (
                delta_hash,
                keccak(U256::from(i).to_big_endian()),
                U256::from(30_000 + i),
            )
        })
        .collect();
    staging
        .write_storage_batch(shard_for_account(delta_hash), delta_old_slots)
        .expect("write delta old slots");

    let mut storage_accounts = AccountStorageRoots::default();
    storage_accounts.healed_accounts.insert(empty_local_hash);
    storage_accounts
        .healed_accounts
        .insert(incomplete_bulk_hash);
    storage_accounts
        .incomplete_bulk_accounts
        .insert(incomplete_bulk_hash);
    storage_accounts.healed_accounts.insert(delta_hash);
    storage_accounts.healed_accounts.insert(eoa_hash);

    let mut timings = FlatHealingTimings::default();
    let bulk_exhausted = HashSet::new();
    let mut start_shard = 0usize;
    // Expired deadline must return immediately with `timed_out = true` and zero mutations.
    let expired = partition_healed_storage_for_bulk_redownload(
        &staging,
        &mut storage_accounts,
        &bulk_exhausted,
        0,
        &mut start_shard,
        &mut timings,
    )
    .await
    .expect("expired deadline partition");
    assert!(expired.timed_out);
    assert!(expired.bulk_range_redownload.is_empty());
    assert_eq!(storage_accounts.healed_accounts.len(), 4);

    // Exhausted empty-local-storage contract must NOT be routed to bulk ranges.
    let mut exhausted_check = HashSet::new();
    exhausted_check.insert(empty_local_hash);
    let partition_exhausted = partition_healed_storage_for_bulk_redownload(
        &staging,
        &mut storage_accounts,
        &exhausted_check,
        current_unix_time() + 60,
        &mut start_shard,
        &mut timings,
    )
    .await
    .expect("exhausted partition");
    assert!(!partition_exhausted.timed_out);
    assert_eq!(partition_exhausted.pruned_empty_or_missing, 1);
    assert_eq!(partition_exhausted.bulk_range_redownload.len(), 1);
    assert_eq!(
        partition_exhausted.bulk_range_redownload[0].0,
        incomplete_bulk_hash
    );

    // Re-add EOA to verify full unexhausted partition classifies all 4 accounts properly.
    storage_accounts.healed_accounts.insert(eoa_hash);
    let partition = partition_healed_storage_for_bulk_redownload(
        &staging,
        &mut storage_accounts,
        &bulk_exhausted,
        current_unix_time() + 60,
        &mut start_shard,
        &mut timings,
    )
    .await
    .expect("partition healed storage");
    assert!(!partition.timed_out);

    // 1. EOA pruned immediately; 0 verified reused.
    assert_eq!(partition.pruned_empty_or_missing, 1);
    assert_eq!(partition.reused_verified, 0);
    assert!(!storage_accounts.healed_accounts.contains(&eoa_hash));

    // 2. BOTH `empty_local_hash` (0 local slots) AND `incomplete_bulk_hash` (flagged incomplete)
    //    MUST be routed to bulk `GetStorageRanges`, while `delta_hash` MUST NOT!
    let bulk_set: HashSet<H256> = partition
        .bulk_range_redownload
        .iter()
        .map(|(h, _)| *h)
        .collect();
    assert_eq!(bulk_set.len(), 2);
    assert!(bulk_set.contains(&empty_local_hash));
    assert!(bulk_set.contains(&incomplete_bulk_hash));
    assert!(!bulk_set.contains(&delta_hash));

    // Spin up loopback RLPx peer serving pivot.
    let server = p2p_context(73, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));

    let client_dir = dir.path().join("ethrexdb_client");
    let mut client_store = open_hybrid_store(&client_dir);
    client_store
        .add_initial_state(genesis.clone())
        .await
        .expect("client genesis");
    let mut code_collector = CodeHashCollector::new(dir.path().join("codes"));
    std::fs::create_dir_all(dir.path().join("codes")).expect("codes dir");
    code_collector.add(keccak(&code_a));
    code_collector.add(keccak(&code_b));
    code_collector.add(keccak(&code_c));

    let client_ctx = p2p_context(74, client_store.clone());
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer connect");
    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);

    // Move `bulk_range_redownload` out of `healed_accounts` into `accounts_with_storage_root`
    // (mirroring `snap1_ethrexdb_direct_sync`), leaving ONLY `delta_hash` in `healed_accounts`.
    for (acct, storage_root) in partition.bulk_range_redownload {
        storage_accounts.healed_accounts.remove(&acct);
        storage_accounts
            .accounts_with_storage_root
            .insert(acct, (Some(storage_root), Vec::new()));
    }
    assert_eq!(storage_accounts.healed_accounts.len(), 1);
    assert!(storage_accounts.healed_accounts.contains(&delta_hash));

    // 3. Bulk download via `GetStorageRanges` downloads all 40 + 30 = 70 slots in one round,
    //    clears `incomplete_bulk_accounts`, and records both in `verified_storage_roots`.
    let bulk_stats = stream_storage_ranges_flat(
        &mut peers,
        &mut storage_accounts,
        &pivot.header,
        &staging,
        StorageRangeDeferralMode::FreshRootsBoundedDeferral,
        true,
        CleanEmptyScope::Only(&partition.proven_empty_bulk),
    )
    .await
    .expect("bulk storage ranges");
    assert_eq!(bulk_stats.accounts_completed, 2);
    assert_eq!(bulk_stats.slots_downloaded, 70);
    assert!(bulk_stats.dispatched_failed_accounts.is_empty());
    assert!(storage_accounts.accounts_with_storage_root.is_empty());
    assert!(storage_accounts.incomplete_bulk_accounts.is_empty());
    assert!(
        storage_accounts
            .verified_storage_roots
            .contains_key(&empty_local_hash)
    );
    assert!(
        storage_accounts
            .verified_storage_roots
            .contains_key(&incomplete_bulk_hash)
    );

    // 4. Incremental `GetTrieNodes` delta healing touches ONLY `delta_addr`'s 1 modified slot!
    let mut storage_leafs = 0u64;
    let deadline = current_unix_time() + 15;
    let mut heal_group = 0usize;
    let storage_outcome = heal_flat_storage(
        pivot.header.state_root,
        &staging,
        &mut storage_accounts,
        &bulk_exhausted,
        &mut heal_group,
        &mut peers,
        deadline,
        &mut storage_leafs,
        &mut timings,
    )
    .await
    .expect("delta flat storage heal");
    code_collector
        .download_pending(&mut peers, &client_store)
        .await
        .expect("download codes");
    server_handle.abort();

    assert_eq!(storage_outcome, FlatStorageHealOutcome::Complete);
    assert!(storage_accounts.healed_accounts.is_empty());
    assert!(
        storage_leafs > 0 && storage_leafs <= 3,
        "GetTrieNodes must heal only delta_addr's tiny changed subtree, got {storage_leafs} leaves"
    );

    // 5. Ingest into EthrexDB v6 and verify exact state_root + stale slot deletion!
    let computed = staging
        .ingest_into_ethrexdb_v6(&client_store, 1, pivot_hash, pivot.header.state_root)
        .expect("ingest into ethrexdb v6");
    assert_eq!(computed, pivot.header.state_root);
    assert_eq!(
        client_store.verify_inline_merkle_v2().expect("verify v2"),
        Some(pivot.header.state_root)
    );

    let view = client_store
        .state_view(pivot.header.state_root)
        .expect("view")
        .expect("root present");
    assert_eq!(
        view.storage_at(empty_local_addr, H256::from(U256::from(40).to_big_endian()))
            .expect("empty_local slot 40"),
        Some(U256::from(10_040))
    );
    assert_eq!(
        view.storage_at(
            incomplete_bulk_addr,
            H256::from(U256::from(30).to_big_endian())
        )
        .expect("incomplete_bulk slot 30"),
        Some(U256::from(20_030))
    );
    assert_eq!(
        view.storage_at(
            incomplete_bulk_addr,
            H256::from(U256::from(999).to_big_endian())
        )
        .expect("stale slot 999 must be deleted by replace_existing"),
        None
    );
    assert_eq!(
        view.storage_at(delta_addr, H256::from(U256::from(15).to_big_endian()))
            .expect("healed delta slot 15"),
        Some(U256::from(99_999))
    );
}

/// Regression test proving that a partially-downloaded heavy contract (non-empty local storage
/// so `partition_healed_storage_for_bulk_redownload` initially routes it to delta healing) is
/// evicted immediately from slow `GetTrieNodes` once its pending fanout exceeds
/// `HEAVY_STORAGE_HEAL_PENDING_THRESHOLD`, escalated to fast bulk `GetStorageRanges`, cleared of
/// stale partial slots, and converges to the exact EthrexDB v6 `state_root` while small delta
/// contracts in the same wave complete cleanly in parallel.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partially_downloaded_heavy_contract_escalates_to_bulk_ranges_and_converges_exact_root() {
    use super::AccountStorageRoots;
    use super::code_collector::CodeHashCollector;
    use super::flat_healing::{
        FlatHealingTimings, FlatStorageHealOutcome, clear_escalated_storage_accounts,
        heal_flat_storage, partition_healed_storage_for_bulk_redownload,
    };
    use super::flat_staging::{SnapFlatStaging, partition_accounts_by_shard, shard_for_account};
    use super::storage_ingest::{
        CleanEmptyScope, StorageRangeDeferralMode, stream_storage_ranges_flat,
    };
    use std::collections::HashSet;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    let heavy_addr = Address::from_low_u64_be(0x9901);
    let delta_addr = Address::from_low_u64_be(0x9902);
    let heavy_hash = keccak(heavy_addr.as_bytes());
    let delta_hash = keccak(delta_addr.as_bytes());

    let code_heavy: Bytes = vec![0x60, 0xdd, 0x60, 0x00, 0xf3].into();
    let code_delta: Bytes = vec![0x60, 0xee, 0x60, 0x00, 0xf3].into();

    // 1,600 slots guarantees depth-2/3 branch fanout > HEAVY_STORAGE_HEAL_PENDING_THRESHOLD (512).
    const HEAVY_SLOTS: u64 = 1_600;
    let heavy_storage: BTreeMap<U256, U256> = (1u64..=HEAVY_SLOTS)
        .map(|i| (U256::from(i), U256::from(100_000 + i)))
        .collect();
    let delta_storage: BTreeMap<U256, U256> = (1u64..=20)
        .map(|i| {
            let v = if i == 7 {
                U256::from(888_888)
            } else {
                U256::from(50_000 + i)
            };
            (U256::from(i), v)
        })
        .collect();

    let mut server_alloc = BTreeMap::new();
    server_alloc.insert(
        heavy_addr,
        GenesisAccount {
            balance: U256::from(1_000),
            nonce: 1,
            code: code_heavy.clone(),
            storage: heavy_storage,
        },
    );
    server_alloc.insert(
        delta_addr,
        GenesisAccount {
            balance: U256::from(2_000),
            nonce: 1,
            code: code_delta.clone(),
            storage: delta_storage,
        },
    );

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = provider
        .setup_genesis_state_trie(server_alloc)
        .await
        .expect("seed server trie");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("add pivot");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    // Stage BOTH accounts at the healed pivot state:
    // - `heavy_addr` has 10 partial slots + 1 stale deleted slot (so `has_any_storage == true`!)
    // - `delta_addr` has 19 matching slots + 1 stale value at slot 7
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage")).expect("stage"));
    let mut staged_accounts = Vec::new();
    for addr in [heavy_addr, delta_addr] {
        let acct_hash = keccak(addr.as_bytes());
        let st = provider
            .get_account_state_by_root_and_acc_hash(pivot.header.state_root, acct_hash)
            .expect("get server acct")
            .expect("acct present");
        staged_accounts.push((acct_hash, st));
    }
    for (shard, entries) in partition_accounts_by_shard(staged_accounts)
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, entries)
            .expect("write staged accounts");
    }

    let mut heavy_partial: Vec<(H256, H256, U256)> = (1u64..=10)
        .map(|i| {
            (
                heavy_hash,
                keccak(U256::from(i).to_big_endian()),
                U256::from(100_000 + i),
            )
        })
        .collect();
    heavy_partial.push((
        heavy_hash,
        keccak(U256::from(99_999u64).to_big_endian()),
        U256::from(42),
    ));
    staging
        .write_storage_batch(shard_for_account(heavy_hash), heavy_partial)
        .expect("write heavy partial");

    let delta_old: Vec<(H256, H256, U256)> = (1u64..=20)
        .map(|i| {
            (
                delta_hash,
                keccak(U256::from(i).to_big_endian()),
                U256::from(50_000 + i),
            )
        })
        .collect();
    staging
        .write_storage_batch(shard_for_account(delta_hash), delta_old)
        .expect("write delta old");

    let mut storage_accounts = AccountStorageRoots::default();
    storage_accounts.healed_accounts.insert(heavy_hash);
    storage_accounts.healed_accounts.insert(delta_hash);

    let server = p2p_context(75, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));

    let client_dir = dir.path().join("ethrexdb_client");
    let mut client_store = open_hybrid_store(&client_dir);
    client_store
        .add_initial_state(genesis)
        .await
        .expect("client genesis");
    let mut code_collector = CodeHashCollector::new(dir.path().join("codes"));
    std::fs::create_dir_all(dir.path().join("codes")).expect("codes dir");
    code_collector.add(keccak(&code_heavy));
    code_collector.add(keccak(&code_delta));

    let client_ctx = p2p_context(76, client_store.clone());
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer connect");
    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);

    let mut timings = FlatHealingTimings::default();
    let mut no_escalate = HashSet::new();
    let mut storage_leafs = 0u64;
    let deadline = current_unix_time() + 30;

    // 1. First `heal_flat_storage` pass MUST finish `delta_addr` AND evict/escalate `heavy_addr`
    //    well before downloading all 1,600 leaves via slow `GetTrieNodes`!
    let mut heal_group = 0usize;
    let outcome = heal_flat_storage(
        pivot.header.state_root,
        &staging,
        &mut storage_accounts,
        &no_escalate,
        &mut heal_group,
        &mut peers,
        deadline,
        &mut storage_leafs,
        &mut timings,
    )
    .await
    .expect("first storage heal pass");
    let escalated = match outcome {
        FlatStorageHealOutcome::EscalatedHeavy(accts) => accts,
        other => panic!("expected EscalatedHeavy for partial 1,600-slot contract, got {other:?}"),
    };
    assert_eq!(escalated, vec![heavy_hash]);
    assert!(
        !storage_accounts.healed_accounts.contains(&delta_hash),
        "small delta contract in the same wave must complete cleanly"
    );
    assert!(storage_accounts.healed_accounts.contains(&heavy_hash));
    assert!(
        storage_accounts
            .incomplete_bulk_accounts
            .contains(&heavy_hash)
    );
    assert!(
        storage_leafs < HEAVY_SLOTS / 2,
        "heavy contract must escalate early instead of healing all {HEAVY_SLOTS} leaves via GetTrieNodes, got {storage_leafs}"
    );

    // 2. Clear partial stale slots, verify staging is empty, partition into bulk `GetStorageRanges`, and bulk-download!
    no_escalate.insert(heavy_hash);
    clear_escalated_storage_accounts(&staging, escalated, &mut timings)
        .await
        .expect("clear escalated");
    assert!(
        staging
            .scan_slots_range(heavy_hash, H256::zero(), H256::repeat_byte(0xff))
            .expect("scan after clear")
            .is_empty(),
        "clear_escalated_storage_accounts must clear all partial and stale slots before bulk redownload"
    );
    let mut start_shard = 0usize;
    let partition = partition_healed_storage_for_bulk_redownload(
        &staging,
        &mut storage_accounts,
        &HashSet::new(),
        deadline,
        &mut start_shard,
        &mut timings,
    )
    .await
    .expect("partition escalated");
    assert_eq!(partition.bulk_range_redownload.len(), 1);
    assert_eq!(partition.bulk_range_redownload[0].0, heavy_hash);

    for (acct, storage_root) in partition.bulk_range_redownload {
        storage_accounts.healed_accounts.remove(&acct);
        storage_accounts
            .accounts_with_storage_root
            .insert(acct, (Some(storage_root), Vec::new()));
    }
    let bulk_stats = stream_storage_ranges_flat(
        &mut peers,
        &mut storage_accounts,
        &pivot.header,
        &staging,
        StorageRangeDeferralMode::FreshRootsBoundedDeferral,
        true,
        CleanEmptyScope::None,
    )
    .await
    .expect("bulk redownload escalated");
    assert_eq!(bulk_stats.accounts_completed, 1);
    assert_eq!(bulk_stats.slots_downloaded, HEAVY_SLOTS);
    assert!(storage_accounts.incomplete_bulk_accounts.is_empty());

    // 3. Final `heal_flat_storage` pass completes with ZERO extra GetTrieNodes leaves!
    let leafs_before_final = storage_leafs;
    let final_outcome = heal_flat_storage(
        pivot.header.state_root,
        &staging,
        &mut storage_accounts,
        &no_escalate,
        &mut heal_group,
        &mut peers,
        deadline,
        &mut storage_leafs,
        &mut timings,
    )
    .await
    .expect("final storage heal pass");
    code_collector
        .download_pending(&mut peers, &client_store)
        .await
        .expect("download codes");
    server_handle.abort();

    assert_eq!(final_outcome, FlatStorageHealOutcome::Complete);
    assert_eq!(
        storage_leafs, leafs_before_final,
        "cleared+bulk-redownloaded contract must require ZERO additional GetTrieNodes leaves"
    );
    assert!(storage_accounts.healed_accounts.is_empty());

    // 4. Ingest into EthrexDB v6 and verify exact state_root + stale slot 99_999 gone!
    let computed = staging
        .ingest_into_ethrexdb_v6(&client_store, 1, pivot_hash, pivot.header.state_root)
        .expect("ingest into ethrexdb v6");
    assert_eq!(computed, pivot.header.state_root);
    assert_eq!(
        client_store.verify_inline_merkle_v2().expect("verify v2"),
        Some(pivot.header.state_root)
    );
    let view = client_store
        .state_view(pivot.header.state_root)
        .expect("view")
        .expect("root present");
    assert_eq!(
        view.storage_at(
            heavy_addr,
            H256::from(U256::from(HEAVY_SLOTS).to_big_endian())
        )
        .expect("heavy slot"),
        Some(U256::from(100_000 + HEAVY_SLOTS))
    );
    assert_eq!(
        view.storage_at(
            heavy_addr,
            H256::from(U256::from(99_999u64).to_big_endian())
        )
        .expect("stale heavy slot must be cleared"),
        None
    );
    assert_eq!(
        view.storage_at(delta_addr, H256::from(U256::from(7).to_big_endian()))
            .expect("healed delta slot 7"),
        Some(U256::from(888_888))
    );
}

/// Regression test proving Fix #1: a `delta_heal_eligible` contract that ALREADY holds a complete
/// verified storage base on disk does NOT get escalated to bulk `GetStorageRanges` when its
/// pending `GetTrieNodes` fanout exceeds `HEAVY_STORAGE_HEAL_PENDING_THRESHOLD` (512) — it stays
/// in fast delta-healing (`HEAVY_DELTA_STORAGE_HEAL_PENDING_THRESHOLD = 65,536`) and converges to
/// the exact EthrexDB v6 `state_root` without discarding and re-downloading its local storage!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delta_heal_eligible_contract_above_512_nodes_stays_in_delta_heal_without_bulk_escalation()
{
    use super::AccountStorageRoots;
    use super::code_collector::CodeHashCollector;
    use super::flat_healing::{FlatHealingTimings, FlatStorageHealOutcome, heal_flat_storage};
    use super::flat_staging::{SnapFlatStaging, shard_for_account};
    use std::collections::HashSet;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    let mega_addr = Address::from_low_u64_be(0x9911);
    let mega_hash = keccak(mega_addr.as_bytes());
    let code_mega: Bytes = vec![0x60, 0xdd, 0x60, 0x00, 0xf3].into();

    // 3,200 slots with 2,200 mutated leaves guarantees BOTH `account_leafs > 2,048`
    // (`HEAVY_STORAGE_HEAL_LEAF_THRESHOLD`) regardless of scheduling order AND multi-hundred-node
    // internal branch fanout, proving Fix #1 keeps `delta_heal_eligible` contracts in fast
    // `GetTrieNodes` delta healing without bulk escalation!
    const TOTAL_SLOTS: u64 = 3_200;
    const MUTATED_SLOTS: u64 = 2_200;
    let server_storage: BTreeMap<U256, U256> = (1u64..=TOTAL_SLOTS)
        .map(|i| {
            let v = if i <= MUTATED_SLOTS {
                U256::from(200_000 + i)
            } else {
                U256::from(100_000 + i)
            };
            (U256::from(i), v)
        })
        .collect();

    let mut server_alloc = BTreeMap::new();
    server_alloc.insert(
        mega_addr,
        GenesisAccount {
            balance: U256::from(1_000),
            nonce: 1,
            code: code_mega.clone(),
            storage: server_storage,
        },
    );

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = provider
        .setup_genesis_state_trie(server_alloc)
        .await
        .expect("seed server trie");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    provider
        .add_block(pivot.clone())
        .await
        .expect("add pivot block");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    let staging = Arc::new(
        SnapFlatStaging::open_fresh(dir.path().join("flat_staging")).expect("open staging"),
    );
    let mega_acct_state = provider
        .get_account_state_by_root_and_acc_hash(pivot.header.state_root, mega_hash)
        .expect("read mega acct")
        .expect("mega acct present");
    staging
        .write_account_batch(
            shard_for_account(mega_hash),
            vec![(mega_hash, mega_acct_state)],
        )
        .expect("write mega acct");
    // Seed complete previous-pivot storage base locally (1,600 slots with pre-mutation values).
    let local_base: Vec<(H256, H256, U256)> = (1u64..=TOTAL_SLOTS)
        .map(|i| {
            (
                mega_hash,
                keccak(U256::from(i).to_big_endian()),
                U256::from(100_000 + i),
            )
        })
        .collect();
    staging
        .write_storage_batch(shard_for_account(mega_hash), local_base)
        .expect("write local base");

    // Mark `mega_hash` as `delta_heal_eligible` (simulating a previously verified contract whose
    // storage root mutated across a pivot update).
    let mut storage_accounts = AccountStorageRoots::default();
    storage_accounts.healed_accounts.insert(mega_hash);
    storage_accounts.mark_delta_heal_eligible(mega_hash);

    let server = p2p_context(96, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));

    let client_dir = dir.path().join("ethrexdb_client");
    let mut client_store = open_hybrid_store(&client_dir);
    client_store
        .add_initial_state(genesis)
        .await
        .expect("client genesis");
    let mut code_collector = CodeHashCollector::new(dir.path().join("codes"));
    std::fs::create_dir_all(dir.path().join("codes")).expect("codes dir");
    code_collector.add(keccak(&code_mega));

    let client_ctx = p2p_context(97, client_store.clone());
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer connect");
    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);

    let mut timings = FlatHealingTimings::default();
    let no_escalate = HashSet::new();
    let mut storage_leafs = 0u64;
    let deadline = current_unix_time() + 30;
    let mut start_group = 0usize;
    let outcome = heal_flat_storage(
        pivot.header.state_root,
        &staging,
        &mut storage_accounts,
        &no_escalate,
        &mut start_group,
        &mut peers,
        deadline,
        &mut storage_leafs,
        &mut timings,
    )
    .await
    .expect("delta heal mega contract");
    code_collector
        .download_pending(&mut peers, &client_store)
        .await
        .expect("download codes");
    server_handle.abort();

    // MUST complete via GetTrieNodes delta healing WITHOUT escalating to bulk GetStorageRanges!
    assert_eq!(
        outcome,
        FlatStorageHealOutcome::Complete,
        "delta_heal_eligible contract with >512 mutated nodes must NOT escalate to bulk!"
    );
    assert!(storage_accounts.healed_accounts.is_empty());
    assert!(storage_accounts.incomplete_bulk_accounts.is_empty());
    assert!(
        storage_leafs > super::flat_healing::HEAVY_STORAGE_HEAL_LEAF_THRESHOLD,
        "test must strictly exceed the non-delta 2,048 leaf limit (got {storage_leafs})"
    );
    assert!(
        timings.peak_storage_pending_nodes > 0,
        "test must observe active pending storage trie nodes"
    );

    // Deterministic escalation predicate tests (P2-1 + P2-2):
    // 1. Ordinary non-delta contract escalates at >512 pending nodes or >2,048 leaves.
    let ordinary = H256::repeat_byte(0x11);
    let mut flags = AccountStorageRoots::default();
    assert!(
        !super::flat_healing::should_escalate_heavy_storage_contract(&flags, &ordinary, 512, 2_048)
    );
    assert!(super::flat_healing::should_escalate_heavy_storage_contract(
        &flags, &ordinary, 513, 0
    ));
    assert!(super::flat_healing::should_escalate_heavy_storage_contract(
        &flags, &ordinary, 0, 2_049
    ));

    // 2. Clean `delta_heal_eligible` contract does NOT escalate at 513 pending or 2,049 leaves,
    //    and only escalates above (65,536 pending / 131,072 leaves).
    let delta_only = H256::repeat_byte(0x22);
    flags.mark_delta_heal_eligible(delta_only);
    assert!(
        !super::flat_healing::should_escalate_heavy_storage_contract(
            &flags,
            &delta_only,
            513,
            2_049
        )
    );
    assert!(
        !super::flat_healing::should_escalate_heavy_storage_contract(
            &flags,
            &delta_only,
            super::flat_healing::HEAVY_DELTA_STORAGE_HEAL_PENDING_THRESHOLD,
            super::flat_healing::HEAVY_DELTA_STORAGE_HEAL_LEAF_THRESHOLD,
        )
    );
    assert!(super::flat_healing::should_escalate_heavy_storage_contract(
        &flags,
        &delta_only,
        super::flat_healing::HEAVY_DELTA_STORAGE_HEAL_PENDING_THRESHOLD + 1,
        0,
    ));
    assert!(super::flat_healing::should_escalate_heavy_storage_contract(
        &flags,
        &delta_only,
        0,
        super::flat_healing::HEAVY_DELTA_STORAGE_HEAL_LEAF_THRESHOLD + 1,
    ));

    // 3. When BOTH `delta_heal_eligible` AND `incomplete_bulk_accounts` are set simultaneously,
    //    incomplete provenance overrides delta eligibility and enforces strict (512 / 2,048)!
    let both_flags = H256::repeat_byte(0x33);
    flags.mark_delta_heal_eligible(both_flags);
    flags.incomplete_bulk_accounts.insert(both_flags);
    assert!(
        !super::flat_healing::should_escalate_heavy_storage_contract(
            &flags,
            &both_flags,
            512,
            2_048
        )
    );
    assert!(super::flat_healing::should_escalate_heavy_storage_contract(
        &flags,
        &both_flags,
        513,
        0
    ));
    assert!(super::flat_healing::should_escalate_heavy_storage_contract(
        &flags,
        &both_flags,
        0,
        2_049
    ));

    let computed = staging
        .ingest_into_ethrexdb_v6(&client_store, 1, pivot_hash, pivot.header.state_root)
        .expect("ingest into ethrexdb v6");
    assert_eq!(computed, pivot.header.state_root);
    assert_eq!(
        client_store.verify_inline_merkle_v2().expect("verify v2"),
        Some(pivot.header.state_root)
    );
}

/// Regression test proving that under `FreshRootsBoundedDeferral`, a multi-interval contract
/// encountering >= 2 transient `EmptyResponse` failures from pruned/flaky peers interleaved
/// with valid range responses resets its consecutive failure counters and completes 100% via
/// bulk `GetStorageRanges` without being falsely deferred to `dispatched_failed_accounts` or
/// forced into `bulk_exhausted`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_interval_bulk_storage_resets_failure_counters_on_verified_progress() {
    use super::AccountStorageRoots;
    use super::flat_staging::SnapFlatStaging;
    use super::storage_ingest::{
        CleanEmptyScope, StorageRangeDeferralMode, stream_storage_ranges_flat,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    let contract_addr = Address::from_low_u64_be(0xaa01);
    let contract_hash = keccak(contract_addr.as_bytes());
    const TOTAL_SLOTS: u64 = 120;
    let storage: BTreeMap<U256, U256> = (1u64..=TOTAL_SLOTS)
        .map(|i| (U256::from(i), U256::from(500_000 + i)))
        .collect();

    let mut alloc = BTreeMap::new();
    alloc.insert(
        contract_addr,
        GenesisAccount {
            balance: U256::from(100),
            nonce: 1,
            code: vec![0x60, 0x01, 0x60, 0x00, 0xf3].into(),
            storage,
        },
    );

    let mut good_provider = Store::new("", EngineType::InMemory).expect("good provider");
    good_provider
        .add_initial_state(genesis.clone())
        .await
        .expect("good genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = good_provider
        .setup_genesis_state_trie(alloc)
        .await
        .expect("seed good trie");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    good_provider
        .add_block(pivot.clone())
        .await
        .expect("add pivot");
    good_provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    let storage_root = good_provider
        .get_account_state_by_root_and_acc_hash(pivot.header.state_root, contract_hash)
        .expect("get acct")
        .expect("present")
        .storage_root;

    // Two pruned/empty peers that lack pivot 1's state and therefore return `EmptyResponse`
    // for every `GetStorageRanges` request (reproducing >= 2 transient empty replies across
    // parallel sub-intervals alongside a healthy peer).
    let mut empty_provider_1 = Store::new("", EngineType::InMemory).expect("empty 1");
    empty_provider_1
        .add_initial_state(genesis.clone())
        .await
        .expect("empty 1 genesis");
    let mut empty_provider_2 = Store::new("", EngineType::InMemory).expect("empty 2");
    empty_provider_2
        .add_initial_state(genesis.clone())
        .await
        .expect("empty 2 genesis");

    let flaky_1 = p2p_context(77, empty_provider_1);
    flaky_1.blockchain.set_synced();
    let flaky_1_node = flaky_1.local_node.clone();
    let flaky_1_handle = tokio::spawn(serve_p2p_requests(flaky_1));

    let flaky_2 = p2p_context(78, empty_provider_2);
    flaky_2.blockchain.set_synced();
    let flaky_2_node = flaky_2.local_node.clone();
    let flaky_2_handle = tokio::spawn(serve_p2p_requests(flaky_2));

    let good_server = p2p_context(79, good_provider);
    good_server.blockchain.set_synced();
    let good_node = good_server.local_node.clone();
    let good_handle = tokio::spawn(serve_p2p_requests(good_server));

    let mut client_store = Store::new("", EngineType::InMemory).expect("client");
    client_store
        .add_initial_state(genesis)
        .await
        .expect("client genesis");
    let client_ctx = p2p_context(80, client_store);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(flaky_1_node).expect("dial flaky 1");
    initiator.initiate(flaky_2_node).expect("dial flaky 2");
    initiator.initiate(good_node).expect("dial good");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect all 3 peers");

    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage")).expect("stage"));

    // Split into 4 parallel sub-intervals (starting at `0x00..01`, mirroring real
    // `stream_storage_ranges_flat` post-split chunks where `start_hash > 0`) so multiple
    // sub-ranges dispatch concurrently across both flaky peers (emitting >= 2 EmptyResponses)
    // and the healthy peer!
    let i1_start = H256::from_low_u64_be(1);
    let mut i1_end = H256::repeat_byte(0xff);
    i1_end.0[0] = 0x3f;
    let mut i2_start = H256::zero();
    i2_start.0[0] = 0x40;
    let mut i2_end = H256::repeat_byte(0xff);
    i2_end.0[0] = 0x7f;
    let mut i3_start = H256::zero();
    i3_start.0[0] = 0x80;
    let mut i3_end = H256::repeat_byte(0xff);
    i3_end.0[0] = 0xbf;
    let mut i4_start = H256::zero();
    i4_start.0[0] = 0xc0;

    let mut roots = AccountStorageRoots::default();
    roots.accounts_with_storage_root.insert(
        contract_hash,
        (
            Some(storage_root),
            vec![
                (i1_start, i1_end),
                (i2_start, i2_end),
                (i3_start, i3_end),
                (i4_start, H256::repeat_byte(0xff)),
            ],
        ),
    );

    let stats = tokio::time::timeout(
        Duration::from_secs(20),
        stream_storage_ranges_flat(
            &mut peers,
            &mut roots,
            &pivot.header,
            &staging,
            StorageRangeDeferralMode::FreshRootsBoundedDeferral,
            true,
            CleanEmptyScope::None,
        ),
    )
    .await
    .expect("multi-interval bulk download must complete without premature deferral")
    .expect("storage round ok");

    flaky_1_handle.abort();
    flaky_2_handle.abort();
    good_handle.abort();

    assert_eq!(stats.accounts_completed, 1);
    assert_eq!(stats.slots_downloaded, TOTAL_SLOTS);
    assert!(
        stats.dispatched_failed_accounts.is_empty(),
        "transient EmptyResponses interleaved with verified progress must NOT defer the contract"
    );
    assert!(
        stats.progressed_accounts.contains(&contract_hash),
        "verified interval responses must mark contract in progressed_accounts"
    );
    assert!(roots.accounts_with_storage_root.is_empty());
    assert!(roots.incomplete_bulk_accounts.is_empty());

    let (local_root, _) = staging
        .build_storage_hash_index(contract_hash, 3)
        .expect("hash index");
    assert_eq!(local_root, storage_root);
}

/// A chain with some state that takes many batches of headers.
struct LongChain {
    genesis: Genesis,
    store: Store,
    hashes: Vec<(u64, H256)>,
    head: BlockHeader,
}

impl LongChain {
    const HEAD: u64 = 240;
    const FORK: u64 = 20;

    /// Chains with the same state, which differ from block [`Self::FORK`] on unless they have the same
    /// `name`.
    async fn new(name: &'static str, now: u64) -> Self {
        let genesis = load_l1_genesis_clean();
        let code: Bytes = vec![0x60, 0x2a, 0x60, 0x00, 0x55, 0x00].into();
        let alloc = (1u64..=256)
            .map(|i| {
                let account = GenesisAccount {
                    balance: U256::from(10_000 + i),
                    nonce: i,
                    code: code.clone(),
                    storage: (1u64..=8)
                        .map(|s| (U256::from(s), U256::from(i * 100 + s)))
                        .collect(),
                };
                (Address::from_low_u64_be(0xc000 + i), account)
            })
            .collect();
        let mut store = Store::new("", EngineType::InMemory).expect("server store");
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("server genesis");
        let state_root = store
            .setup_genesis_state_trie(alloc)
            .await
            .expect("server state");
        let mut parent = genesis.get_block().hash();
        let mut hashes = Vec::new();
        let mut blocks = Vec::new();
        for number in 1..=Self::HEAD {
            let mut block = genesis.get_block();
            block.header.parent_hash = parent;
            block.header.number = number;
            block.header.timestamp = now - (Self::HEAD - number);
            block.header.state_root = state_root;
            if number >= Self::FORK {
                block.header.extra_data = Bytes::from_static(name.as_bytes());
            }
            block.header.hash = Default::default();
            parent = block.hash();
            hashes.push((number, parent));
            blocks.push(block);
        }
        let head = blocks.last().expect("a head").header.clone();
        store.add_blocks(blocks).await.expect("server blocks");
        store
            .forkchoice_update(hashes.clone(), Self::HEAD, parent, None, None)
            .await
            .expect("server forkchoice");
        Self {
            genesis,
            store,
            hashes,
            head,
        }
    }

    /// Connects a client to these peers: the store that each has, and what it does wrong. Returns how
    /// often each did that, as well.
    async fn connect(
        store: &Store,
        first_key: u8,
        servers: &[(&Store, Option<Lie>)],
    ) -> LongChainPeers {
        let mut nodes = Vec::new();
        let mut tasks = Vec::new();
        let mut lies = Vec::new();
        for (key, (provider, lie)) in (first_key..).zip(servers) {
            let server = p2p_context(key, (*provider).clone());
            server.blockchain.set_synced();
            lies.extend(lie.map(|lie| make_liar(&server.blockchain, lie)));
            nodes.push(server.local_node.clone());
            tasks.push(tokio::spawn(serve_p2p_requests(server)));
        }
        let client = p2p_context(first_key - 1, store.clone());
        client.blockchain.set_state_sync_needs_trie_nodes(true);
        let initiator = RLPxInitiator::spawn(client.clone());
        for node in nodes {
            while tokio::net::TcpStream::connect(node.tcp_addr())
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            initiator.initiate(node).expect("dial");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while client.table.peer_count().await.expect("count") < servers.len() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect");
        LongChainPeers {
            peers: PeerHandler::new(client.table.clone(), initiator),
            blockchain: client.blockchain.clone(),
            lies,
            _client: client,
            servers: tasks,
        }
    }

    /// Runs one cycle, which returns an error where a node would start over. Also returns how often each
    /// liar lied, and how often the download of the headers went back.
    async fn sync(
        &self,
        store: &Store,
        datadir: &Path,
        first_key: u8,
        servers: &[(&Store, Option<Lie>)],
    ) -> (Result<(), SyncError>, Vec<usize>, u64) {
        self.sync_to(&self.head, store, datadir, first_key, servers)
            .await
    }

    async fn sync_to(
        &self,
        head: &BlockHeader,
        store: &Store,
        datadir: &Path,
        first_key: u8,
        servers: &[(&Store, Option<Lie>)],
    ) -> (Result<(), SyncError>, Vec<usize>, u64) {
        let mut net = Self::connect(store, first_key, servers).await;
        let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));
        let sync = Box::pin(super::snap_sync::run_overlapped_snap_cycle(
            &mut net.peers,
            net.blockchain.clone(),
            head.clone(),
            store,
            datadir,
            &diagnostics,
        ));
        let result = tokio::time::timeout(Duration::from_secs(120), sync)
            .await
            .expect("the cycle ends");
        let lies = net
            .lies
            .iter()
            .map(|lies| lies.load(std::sync::atomic::Ordering::Relaxed))
            .collect();
        let progress = &diagnostics.read().await.phase_progress;
        let steps_back = progress.get("header_steps_back").copied();
        (result, lies, steps_back.unwrap_or(0))
    }

    /// Opens the datadir and syncs as a node does after a restart, cycle after cycle.
    async fn sync_as_restarted_node(
        &self,
        datadir: &Path,
        first_key: u8,
        servers: &[(&Store, Option<Lie>)],
    ) {
        let store = self.open_client(datadir).await;
        store
            .reconcile_v2_head_on_startup(true)
            .expect("startup reconciliation");
        let net = Self::connect(&store, first_key, servers).await;
        let head = self.head.hash();
        *net.peers.latest_fcu_head.lock().await = head;
        let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));
        let mut syncer = super::Syncer::new(
            net.peers.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            true,
            crate::sync::SnapVersion::Auto,
            tokio_util::sync::CancellationToken::new(),
            net.blockchain.clone(),
            datadir.to_path_buf(),
            Arc::clone(&diagnostics),
        );
        store.set_snap_sync_active(true);
        let sync_store = store.clone();
        let sync = tokio::spawn(async move {
            loop {
                syncer.start_sync(head, sync_store.clone()).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
        let published = tokio::time::timeout(Duration::from_secs(90), async {
            while store.get_latest_block_number().unwrap() < Self::HEAD {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(published.is_ok(), "{:?}", diagnostics.read().await);
        sync.abort();
        let _ = sync.await;
        self.assert_synced(&store).await;
    }

    async fn open_client(&self, datadir: &Path) -> Store {
        let mut store = open_hybrid_store(&datadir.join("db"));
        store
            .add_initial_state(self.genesis.clone())
            .await
            .expect("client genesis");
        store
    }

    async fn assert_synced(&self, store: &Store) {
        assert_eq!(store.get_latest_block_number().expect("latest"), Self::HEAD);
        for (number, hash) in &self.hashes {
            let stored = store.get_canonical_block_hash(*number).await.expect("row");
            assert_eq!(stored, Some(*hash), "block {number}");
        }
        assert_eq!(
            store.verify_inline_merkle_v2().expect("verify"),
            Some(self.head.state_root)
        );
    }
}

struct LongChainPeers {
    peers: PeerHandler,
    blockchain: Arc<Blockchain>,
    lies: Vec<Arc<std::sync::atomic::AtomicUsize>>,
    _client: P2PContext,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for LongChainPeers {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

/// Peers that send wrong headers, accounts and storage do not end the sync, nor start any of it over:
/// one makes up headers on top of the real ones, one changes accounts, one slots, and one follows another
/// chain with the same history and state. One more sends fewer headers than requested.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malicious_peers_do_not_restart_the_sync() {
    let now = current_unix_time();
    let (chain, other) = (
        LongChain::new("", now).await,
        LongChain::new("other", now).await,
    );
    let fork = LongChain::FORK as usize;
    assert_eq!(chain.hashes[fork - 2], other.hashes[fork - 2]);
    assert_ne!(chain.hashes[fork - 1], other.hashes[fork - 1]);

    let mut servers = vec![(&chain.store, None); 5];
    servers.push((&chain.store, Some(Lie::HeadersFrom(1))));
    servers.push((&chain.store, Some(Lie::Accounts)));
    servers.push((&chain.store, Some(Lie::Storage)));
    servers.push((&chain.store, Some(Lie::FewHeaders(2))));
    servers.push((&other.store, None));

    // Which peers are asked is up to chance, so this goes on until each lie was told.
    let mut told = [0; 3];
    let mut runs = 0u8;
    while told.contains(&0) {
        assert!(runs < 12, "wrong answers: {told:?}");
        let dir = tempfile::tempdir().expect("tempdir");
        let store = chain.open_client(dir.path()).await;
        let (result, lies, steps_back) = chain
            .sync(&store, dir.path(), 101 + runs * 12, &servers)
            .await;
        result.expect("no restart");
        chain.assert_synced(&store).await;
        assert_eq!(steps_back, 0, "wrong headers were stored");
        // It is not asked for headers all the time.
        assert!(lies[0] < 100, "{lies:?}");
        for (told, lies) in told.iter_mut().zip(lies) {
            *told += lies;
        }
        runs += 1;
    }
}

/// If several peers follow the same other chain their headers may even be stored. That costs a few
/// headers, not the sync.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peers_that_agree_on_another_chain_do_not_restart_the_sync() {
    let now = current_unix_time();
    let (chain, other) = (
        LongChain::new("", now).await,
        LongChain::new("other", now).await,
    );
    let mut servers = vec![(&chain.store, None); 6];
    servers.extend([(&other.store, None); 3]);
    let dir = tempfile::tempdir().expect("tempdir");
    let store = chain.open_client(dir.path()).await;
    let (result, _, _) = chain.sync(&store, dir.path(), 61, &servers).await;
    result.expect("no restart");
    chain.assert_synced(&store).await;
}

/// With one or two peers nobody can be outvoted. What the only one sends is taken, and if two disagree the
/// hash of the head decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headers_arrive_from_very_few_peers() {
    let now = current_unix_time();
    let (chain, other) = (
        LongChain::new("", now).await,
        LongChain::new("other", now).await,
    );
    let expected: Vec<_> = chain.hashes.iter().map(|(_, hash)| *hash).collect();
    for (key, servers) in [
        (31, vec![(&chain.store, None)]),
        (41, vec![(&chain.store, None), (&other.store, None)]),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = chain.open_client(dir.path()).await;
        let mut net = LongChain::connect(&store, key, &servers).await;
        let download = super::snap_sync::download_history(&mut net.peers, &store, &chain.head);
        let hashes = tokio::time::timeout(Duration::from_secs(60), download)
            .await
            .expect("it ends")
            .expect("headers");
        assert_eq!(hashes, expected, "{} peers", servers.len());
    }
}

/// The only peer was on another chain, its headers were stored, and it is gone. The only one there now
/// is right, also if nobody confirms it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headers_of_a_peer_that_is_gone_do_not_stop_the_next_one() {
    let now = current_unix_time();
    let (chain, other) = (
        LongChain::new("", now).await,
        LongChain::new("other", now).await,
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let store = chain.open_client(dir.path()).await;
    let stored = || store.staged_canonical_tip().map_or(0, |(number, _)| number);
    {
        let mut net = LongChain::connect(&store, 51, &[(&other.store, None)]).await;
        let download = super::snap_sync::download_history(&mut net.peers, &store, &chain.head);
        let enough = async {
            while stored() < 100 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            ended = download => panic!("{ended:?}"),
            _ = enough => {}
        }
    }
    let wrong = store.staged_canonical_tip().expect("headers");
    assert_eq!(other.hashes[wrong.0 as usize - 1], wrong);

    let mut net = LongChain::connect(&store, 55, &[(&chain.store, None)]).await;
    let download = super::snap_sync::download_history(&mut net.peers, &store, &chain.head);
    let hashes = tokio::time::timeout(Duration::from_secs(90), download)
        .await
        .expect("it ends")
        .expect("headers");
    let expected: Vec<_> = chain.hashes.iter().map(|(_, hash)| *hash).collect();
    assert_eq!(hashes, expected);
}

/// While the consensus client is still behind, headers up to the block it has already named are downloaded.
/// That ends when it names a newer one, at any moment, and the sync goes on from what is stored. If peers
/// disagree the result is the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headers_of_an_early_download_are_used() {
    let now = current_unix_time();
    let (chain, other) = (
        LongChain::new("", now).await,
        LongChain::new("other", now).await,
    );
    let expected: Vec<_> = chain.hashes.iter().map(|(_, hash)| *hash).collect();
    let mut servers = vec![(&chain.store, None); 4];
    servers.push((&other.store, None));
    // The first head is some blocks behind the later one.
    let early_number = chain.head.number - 20;
    let early_head = chain.store.get_block_header(early_number).unwrap().unwrap();
    for (key, stop_at) in [(141u8, 0), (151, 1), (161, 100), (171, early_number - 1)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = chain.open_client(dir.path()).await;
        store.set_snap_sync_active(true);
        let mut net = LongChain::connect(&store, key, &servers).await;
        let stored = || store.staged_canonical_tip().map_or(0, |(number, _)| number);
        let target =
            crate::sync::full::SyncTargetGuard::from_epoch(store.fcu_epoch(), early_head.hash());
        let (tx, until_live) = tokio::sync::oneshot::channel();
        let diagnostics = Default::default();
        let early = super::snap_sync::early_history(
            net.peers.clone(),
            &store,
            &early_head,
            &diagnostics,
            &target,
            tx,
        );
        let live = async {
            while stored() < stop_at {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            drop(until_live);
        };
        let (ended, ()) =
            tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(early, live) })
                .await
                .expect("it ends");
        ended.expect("early headers");
        let early_tip = stored();
        assert!((stop_at..early_number + 1).contains(&early_tip));

        let download = super::snap_sync::download_history(&mut net.peers, &store, &chain.head);
        let hashes = tokio::time::timeout(Duration::from_secs(60), download)
            .await
            .expect("it ends")
            .expect("headers");
        assert_eq!(hashes, expected, "stopped at {stop_at}");
    }
}

/// One wrong answer about the first blocks does not end the download if the only peer is right after that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_start_from_the_only_peer_is_requested_again() {
    let chain = LongChain::new("", current_unix_time()).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = chain.open_client(dir.path()).await;
    let servers = [(&chain.store, Some(Lie::WrongStartOnce))];
    let mut net = LongChain::connect(&store, 58, &servers).await;
    let download = super::snap_sync::download_history(&mut net.peers, &store, &chain.head);
    let hashes = tokio::time::timeout(Duration::from_secs(90), download)
        .await
        .expect("it ends")
        .expect("headers");
    let expected: Vec<_> = chain.hashes.iter().map(|(_, hash)| *hash).collect();
    assert_eq!(hashes, expected);
    assert!(net.lies[0].load(std::sync::atomic::Ordering::Relaxed) > 1);
}

/// A head that nobody has, as after a reorg, says nothing against the headers below it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_head_that_is_gone_does_not_cost_the_other_headers() {
    let chain = LongChain::new("", current_unix_time()).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = chain.open_client(dir.path()).await;
    let mut gone = chain.head.clone();
    gone.extra_data = Bytes::from_static(b"gone");
    gone.hash = Default::default();
    let servers = vec![(&chain.store, None); 8];
    let (result, _, steps_back) = chain.sync_to(&gone, &store, dir.path(), 81, &servers).await;
    let err = result.expect_err("nobody has the head");
    assert!(err.is_recoverable(), "a node would stop: {err}");
    assert_eq!(steps_back, 0);
    let (number, hash) = store.staged_canonical_tip().expect("headers");
    assert!(number > LongChain::HEAD - 20, "{number}");
    assert_eq!(chain.hashes[number as usize - 1], (number, hash));

    // The next cycle, to a head that is there, goes on from them.
    let (result, _, _) = chain.sync(&store, dir.path(), 91, &servers).await;
    result.expect("the right head");
    chain.assert_synced(&store).await;
}

/// If a sync has to start over all the same, it keeps the accounts and the right headers that it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_without_the_headers_keeps_the_state() {
    // A node syncs chains shorter than this without snap sync. It is read once in a process.
    if std::env::var_os("MIN_FULL_BLOCKS").is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("a_restart_without_the_headers_keeps_the_state")
            .env("MIN_FULL_BLOCKS", "1")
            .status();
        assert!(status.expect("the test itself").success());
        return;
    }
    let chain = LongChain::new("", current_unix_time()).await;
    let crashed = tempfile::tempdir().expect("tempdir");
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = dir
        .path()
        .join(super::flat_staging::FLAT_STAGING_DIR_NAME)
        .join("manifest.bin");
    {
        // All peers make up the same headers, so some of these are stored as well.
        let store = chain.open_client(dir.path()).await;
        let servers = vec![(&chain.store, Some(Lie::HeadersFrom(100))); 8];
        let (result, _, _) = chain.sync(&store, dir.path(), 141, &servers).await;
        let err = result.expect_err("nobody has the headers");
        assert!(err.is_recoverable(), "a node would stop: {err}");
        assert_eq!(store.get_latest_block_number().expect("latest"), 0);
        let stored = store.staged_canonical_tip().expect("headers").0;
        assert!(stored > 50, "{stored}");
        assert!(manifest.exists());
        // Its tasks may keep the first database open for a while.
        store.shutdown().await.expect("shutdown");
        let copied = std::process::Command::new("cp")
            .arg("-r")
            .arg(dir.path().join("."))
            .arg(crashed.path())
            .status();
        assert!(copied.expect("cp").success());
    }

    // And now none has the right accounts.
    let servers = vec![(&chain.store, Some(Lie::Accounts)); 8];
    chain
        .sync_as_restarted_node(crashed.path(), 161, &servers)
        .await;
}

/// Win #1 regression test:
/// 1. Concurrent anchored header download + flat account download (`run_overlapped_snap_cycle`)
///    converges cleanly on a multi-block loopback chain with exact `0..=pivot.number` headers,
///    exact EthrexDB v6 `state_root`, `verify_inline_merkle_v2()`, and cleaned staging.
/// 2. When header download fails (unlinked / mismatched target head), overlapped sync aborts
///    promptly, NEVER activates state (`get_latest_block_number() == 0`), and cleans up
///    `snap1_flat_staging` with zero leaked tasks or partial staging remnants.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapped_anchored_headers_and_flat_accounts_converge_and_cancel_cleanly() {
    use super::flat_staging::FLAT_STAGING_DIR_NAME;
    use super::snap_sync::run_overlapped_snap_cycle;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();
    let mut server_store = Store::new("", EngineType::InMemory).expect("server store");
    server_store
        .add_initial_state(genesis.clone())
        .await
        .expect("server genesis");

    // Seed an 8-block contiguous header chain ending at a fresh pivot block with contracts + code.
    let mut alloc = BTreeMap::new();
    let code: Bytes = vec![0x60, 0x2a, 0x60, 0x00, 0x55, 0x00].into();
    for i in 1u64..=64 {
        let addr = Address::from_low_u64_be(0xc000 + i);
        let storage: BTreeMap<U256, U256> = (1u64..=8)
            .map(|s| (U256::from(s), U256::from(i * 100 + s)))
            .collect();
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(10_000 + i),
                nonce: i,
                code: code.clone(),
                storage,
            },
        );
    }
    let state_root = server_store
        .setup_genesis_state_trie(alloc)
        .await
        .expect("seed state");

    let mut parent = genesis.get_block();
    let mut chain_hashes = vec![parent.hash()];
    let now = current_unix_time();
    const CHAIN_LEN: u64 = 8;
    for num in 1..=CHAIN_LEN {
        let mut blk = genesis.get_block();
        blk.header.parent_hash = parent.hash();
        blk.header.number = num;
        blk.header.timestamp = now.saturating_sub((CHAIN_LEN - num) * 12);
        blk.header.state_root = state_root;
        blk.header.hash = Default::default();
        let h = blk.hash();
        server_store.add_block(blk.clone()).await.expect("add blk");
        chain_hashes.push(h);
        parent = blk;
    }
    let pivot = parent;
    let pivot_hash = pivot.hash();
    let canonical: Vec<(u64, H256)> = chain_hashes
        .iter()
        .enumerate()
        .skip(1)
        .map(|(n, &h)| (n as u64, h))
        .collect();
    server_store
        .forkchoice_update(canonical, CHAIN_LEN, pivot_hash, None, None)
        .await
        .expect("server fcu");

    // Launch 4 localhost RLPx servers serving `server_store` (matches existing loopback snap_sync
    // tests and avoids single-peer rate limits across 16 account range chunks + header fetches).
    let mut server_nodes = Vec::new();
    let mut server_handles = Vec::new();
    for key in 81u8..=84 {
        let server_ctx = p2p_context(key, server_store.clone());
        server_ctx.blockchain.set_synced();
        server_nodes.push(server_ctx.local_node.clone());
        server_handles.push(tokio::spawn(serve_p2p_requests(server_ctx)));
    }

    // Part A: Successful overlapped anchored headers + flat accounts -> EthrexDB v6 activation.
    {
        let client_dir = dir.path().join("client_ok");
        std::fs::create_dir_all(&client_dir).expect("mkdir ok");
        let mut client_store = open_hybrid_store(&client_dir.join("db"));
        client_store
            .add_initial_state(genesis.clone())
            .await
            .expect("client genesis");
        let client_ctx = p2p_context(90, client_store.clone());
        client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
        let initiator = RLPxInitiator::spawn(client_ctx.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        for target in &server_nodes {
            initiator.initiate(target.clone()).expect("dial");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while client_ctx.table.peer_count().await.expect("count") < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect ok peers");

        let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
        let diag = Arc::new(RwLock::new(SyncDiagnostics::default()));
        match tokio::time::timeout(
            Duration::from_secs(30),
            run_overlapped_snap_cycle(
                &mut peers,
                client_ctx.blockchain.clone(),
                pivot.header.clone(),
                &client_store,
                &client_dir,
                &diag,
            ),
        )
        .await
        {
            Ok(res) => res.expect("overlapped sync ok"),
            Err(elapsed) => {
                let d = diag.read().await;
                panic!("overlapped sync timeout ({elapsed:?}); diagnostics={d:?}");
            }
        }

        assert_eq!(
            client_store.get_latest_block_number().expect("latest num"),
            CHAIN_LEN
        );
        for (num, &expected_hash) in chain_hashes.iter().enumerate() {
            assert_eq!(
                client_store
                    .get_canonical_block_hash(num as u64)
                    .await
                    .expect("canon hash"),
                Some(expected_hash),
                "canonical header {num} must match exact anchored chain"
            );
        }
        assert!(
            !client_dir.join(FLAT_STAGING_DIR_NAME).exists(),
            "flat staging dir must be removed after pivot activation"
        );
        assert_eq!(
            client_store
                .verify_inline_merkle_v2()
                .expect("EthrexDB v6 inline Merkle verification must pass"),
            Some(state_root)
        );
        assert_eq!(client_store.inline_merkle_v2_head_root(), Some(state_root));
    }

    // Part B: Unlinked/forged target header fails anchored header validation -> cancels account
    // download cleanly, NEVER activates state, and destroys flat staging.
    {
        let mut forged_head = pivot.header.clone();
        forged_head.extra_data = Bytes::from_static(b"forged-unlinked-head");
        forged_head.hash = Default::default();

        let client_dir = dir.path().join("client_fail");
        std::fs::create_dir_all(&client_dir).expect("mkdir fail");
        let mut client_store = open_hybrid_store(&client_dir.join("db"));
        client_store
            .add_initial_state(genesis)
            .await
            .expect("client genesis");
        let client_ctx = p2p_context(91, client_store.clone());
        let initiator = RLPxInitiator::spawn(client_ctx.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        for target in &server_nodes {
            initiator.initiate(target.clone()).expect("dial fail");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while client_ctx.table.peer_count().await.expect("count") < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect fail peers");

        let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
        let diag = Arc::new(RwLock::new(SyncDiagnostics::default()));
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            run_overlapped_snap_cycle(
                &mut peers,
                client_ctx.blockchain.clone(),
                forged_head,
                &client_store,
                &client_dir,
                &diag,
            ),
        )
        .await
        .expect("failed overlapped sync must abort promptly");
        assert!(
            res.is_err(),
            "forged unlinked pivot head MUST fail overlapped sync"
        );
        assert_eq!(
            client_store.get_latest_block_number().expect("latest"),
            0,
            "failed overlapped sync must NEVER activate state"
        );
        assert!(
            !client_dir.join(FLAT_STAGING_DIR_NAME).exists(),
            "failed overlapped sync must clean up partial flat staging"
        );
    }

    for handle in server_handles {
        handle.abort();
    }
}

/// Win #2A regression test (positive + negative soundness):
/// 1. A multi-interval contract proven empty before bulk `GetStorageRanges` completes all
///    `[0x00..=0xff]` sub-ranges cleanly on one pivot, increments `clean_multi_interval_verified`,
///    is removed from `healed_accounts`, and is promoted directly into `verified_storage_roots`
///    (skipping redundant full-contract `build_storage_hash_index` re-scans!).
/// 2. Soundness negative test: an identical multi-interval contract that ALREADY has a stale
///    phantom slot on disk (NOT in `CleanEmptyScope`) MUST remain in `healed_accounts`, is NOT
///    promoted to `verified_storage_roots`, and is caught & cleaned by `heal_flat_storage` to
///    converge to the exact target `storage_root`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clean_multi_interval_bulk_storage_skips_rescan_while_dirty_partial_still_verifies() {
    use super::AccountStorageRoots;
    use super::flat_healing::{
        FlatHealingTimings, FlatStorageHealOutcome, heal_flat_storage,
        partition_healed_storage_for_bulk_redownload,
    };
    use super::flat_staging::SnapFlatStaging;
    use super::storage_ingest::{
        CleanEmptyScope, StorageRangeDeferralMode, stream_storage_ranges_flat,
    };
    use std::collections::HashSet;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    // 9,500 slots with full 32-byte non-zero values (~646 KiB RLP > 512 KiB initial
    // `DEFAULT_ADAPTIVE_RESPONSE_BYTES`) guarantees a real multi-interval split on the first
    // `GetStorageRanges` response!
    const MULTI_INTERVAL_SLOTS: u64 = 9_500;
    let clean_addr = Address::from_low_u64_be(0xd101);
    let dirty_addr = Address::from_low_u64_be(0xd102);
    let clean_hash = keccak(clean_addr.as_bytes());
    let dirty_hash = keccak(dirty_addr.as_bytes());

    let mut clean_storage = BTreeMap::new();
    let mut dirty_storage = BTreeMap::new();
    for i in 1u64..=MULTI_INTERVAL_SLOTS {
        let v1 = U256::from_big_endian(&keccak((0x10_0000u64 + i).to_be_bytes()).0);
        let v2 = U256::from_big_endian(&keccak((0x20_0000u64 + i).to_be_bytes()).0);
        clean_storage.insert(U256::from(i), v1);
        dirty_storage.insert(U256::from(i), v2);
    }

    let mut alloc = BTreeMap::new();
    for (addr, storage) in [(clean_addr, clean_storage), (dirty_addr, dirty_storage)] {
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(100),
                nonce: 1,
                code: vec![0x60, 0x01, 0x60, 0x00, 0xf3].into(),
                storage,
            },
        );
    }

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = provider
        .setup_genesis_state_trie(alloc)
        .await
        .expect("seed provider trie");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("add pivot");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    let clean_acct = provider
        .get_account_state_by_root_and_acc_hash(pivot.header.state_root, clean_hash)
        .expect("clean acct")
        .expect("present");
    let dirty_acct = provider
        .get_account_state_by_root_and_acc_hash(pivot.header.state_root, dirty_hash)
        .expect("dirty acct")
        .expect("present");

    let server_ctx = p2p_context(85, provider);
    server_ctx.blockchain.set_synced();
    let server_node = server_ctx.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server_ctx));

    // Case 1 (Positive): `clean_hash` has ZERO local slots -> `partition_healed_storage_for_bulk_redownload`
    // puts it in `proven_empty_bulk` -> multi-interval `stream_storage_ranges_flat` promotes it
    // straight into `verified_storage_roots` with ZERO `heal_flat_storage` re-scan!
    {
        let mut client_store = Store::new("", EngineType::InMemory).expect("client 1");
        client_store
            .add_initial_state(genesis.clone())
            .await
            .expect("client 1 genesis");
        let client_ctx = p2p_context(86, client_store);
        let initiator = RLPxInitiator::spawn(client_ctx.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        initiator.initiate(server_node.clone()).expect("dial 1");
        tokio::time::timeout(Duration::from_secs(10), async {
            while client_ctx.table.peer_count().await.expect("count") < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect 1");

        let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
        let staging =
            Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage_clean")).expect("stage"));
        staging
            .upsert_account(clean_hash, clean_acct)
            .expect("upsert clean acct");
        // Seed & then tombstone several target slots in the in-memory overlay (WITHOUT flushing
        // overlays!) to prove that `write_storage_batch` MUST flush
        // prior overlay tombstones with a strictly lower `seq` before writing bulk runs so old
        // healing tombstones can NEVER shadow newly downloaded storage values!
        for k in 1u64..=8 {
            let slot_hash = keccak(U256::from(k).to_big_endian());
            staging
                .upsert_slot(clean_hash, slot_hash, U256::from(777u64))
                .expect("seed old slot");
        }
        staging.flush_all_overlays().expect("flush old run");
        for k in 1u64..=8 {
            let slot_hash = keccak(U256::from(k).to_big_endian());
            staging
                .upsert_slot(clean_hash, slot_hash, U256::zero())
                .expect("tombstone in overlay");
        }

        let mut storage_accounts = AccountStorageRoots::default();
        storage_accounts.healed_accounts.insert(clean_hash);
        let mut start_shard = 0usize;
        let mut timings = FlatHealingTimings::default();
        let partition = partition_healed_storage_for_bulk_redownload(
            &staging,
            &mut storage_accounts,
            &HashSet::new(),
            current_unix_time() + 60,
            &mut start_shard,
            &mut timings,
        )
        .await
        .expect("partition");
        assert!(
            partition.proven_empty_bulk.contains(&clean_hash),
            "empty contract must be classified in proven_empty_bulk"
        );
        for (acct, root) in partition.bulk_range_redownload {
            storage_accounts.healed_accounts.remove(&acct);
            storage_accounts
                .accounts_with_storage_root
                .insert(acct, (Some(root), Vec::new()));
        }

        let stats = tokio::time::timeout(
            Duration::from_secs(30),
            stream_storage_ranges_flat(
                &mut peers,
                &mut storage_accounts,
                &pivot.header,
                &staging,
                StorageRangeDeferralMode::FreshRootsBoundedDeferral,
                true,
                CleanEmptyScope::Only(&partition.proven_empty_bulk),
            ),
        )
        .await
        .expect("clean bulk timeout")
        .expect("clean bulk ok");

        assert_eq!(stats.accounts_completed, 1);
        assert_eq!(stats.slots_downloaded, MULTI_INTERVAL_SLOTS);
        assert_eq!(
            stats.clean_multi_interval_verified, 1,
            "clean multi-interval contract must hit fast-path verification promotion"
        );
        assert!(
            storage_accounts.healed_accounts.is_empty(),
            "clean multi-interval contract must NOT linger in healed_accounts"
        );
        assert_eq!(
            storage_accounts.verified_storage_roots.get(&clean_hash),
            Some(clean_acct.storage_root),
            "clean multi-interval contract must be promoted directly to verified_storage_roots"
        );
        let (local_root, _) = staging
            .build_storage_hash_index(clean_hash, 3)
            .expect("verify local root");
        assert_eq!(local_root, clean_acct.storage_root);
    }

    // Case 2 (Negative soundness): `dirty_hash` has a stale phantom slot on disk (NOT clean-empty)
    // and is marked `incomplete_bulk_accounts`. Multi-interval bulk download MUST NOT promote it
    // to `verified_storage_roots`; `heal_flat_storage` catches & deletes the stale slot!
    {
        let mut client_store = Store::new("", EngineType::InMemory).expect("client 2");
        client_store
            .add_initial_state(genesis)
            .await
            .expect("client 2 genesis");
        let client_ctx = p2p_context(87, client_store);
        client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
        let initiator = RLPxInitiator::spawn(client_ctx.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        initiator.initiate(server_node).expect("dial 2");
        tokio::time::timeout(Duration::from_secs(10), async {
            while client_ctx.table.peer_count().await.expect("count") < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect 2");

        let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
        let staging =
            Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage_dirty")).expect("stage"));
        staging
            .upsert_account(dirty_hash, dirty_acct)
            .expect("upsert dirty acct");
        // Seed a stale phantom slot that does NOT exist in `dirty_acct.storage_root`!
        let stale_slot_hash = keccak(U256::from(999_999u64).to_big_endian());
        staging
            .upsert_slot(dirty_hash, stale_slot_hash, U256::from(0xdeadbeefu64))
            .expect("seed stale slot");
        staging.flush_all_overlays().expect("flush");

        let mut storage_accounts = AccountStorageRoots::default();
        storage_accounts.healed_accounts.insert(dirty_hash);
        storage_accounts.incomplete_bulk_accounts.insert(dirty_hash);
        let mut start_shard = 0usize;
        let mut timings = FlatHealingTimings::default();
        let partition = partition_healed_storage_for_bulk_redownload(
            &staging,
            &mut storage_accounts,
            &HashSet::new(),
            current_unix_time() + 60,
            &mut start_shard,
            &mut timings,
        )
        .await
        .expect("partition dirty");
        assert!(
            !partition.proven_empty_bulk.contains(&dirty_hash),
            "incomplete_bulk account with stale partial slots MUST NOT be in proven_empty_bulk"
        );
        for (acct, root) in partition.bulk_range_redownload {
            storage_accounts.healed_accounts.remove(&acct);
            storage_accounts
                .accounts_with_storage_root
                .insert(acct, (Some(root), Vec::new()));
        }

        let stats = tokio::time::timeout(
            Duration::from_secs(30),
            stream_storage_ranges_flat(
                &mut peers,
                &mut storage_accounts,
                &pivot.header,
                &staging,
                StorageRangeDeferralMode::FreshRootsBoundedDeferral,
                true,
                CleanEmptyScope::Only(&partition.proven_empty_bulk),
            ),
        )
        .await
        .expect("dirty bulk timeout")
        .expect("dirty bulk ok");

        assert_eq!(stats.accounts_completed, 1);
        assert_eq!(
            stats.clean_multi_interval_verified, 0,
            "dirty multi-interval contract MUST NOT skip local-root verification"
        );
        assert!(
            storage_accounts.healed_accounts.contains(&dirty_hash),
            "dirty multi-interval contract MUST stay in healed_accounts"
        );
        assert!(
            !storage_accounts
                .verified_storage_roots
                .contains_key(&dirty_hash),
            "dirty multi-interval contract MUST NOT enter verified_storage_roots before healing"
        );

        // Delta healing detects the stale phantom slot, deletes it, and converges to exact root!
        let mut start_group = 0usize;
        let mut leafs_healed = 0u64;
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            heal_flat_storage(
                pivot.header.state_root,
                &staging,
                &mut storage_accounts,
                &HashSet::new(),
                &mut start_group,
                &mut peers,
                current_unix_time() + 60,
                &mut leafs_healed,
                &mut timings,
            ),
        )
        .await
        .expect("dirty heal timeout")
        .expect("dirty heal ok");
        assert_eq!(outcome, FlatStorageHealOutcome::Complete);
        assert!(storage_accounts.healed_accounts.is_empty());
        assert_eq!(
            storage_accounts.verified_storage_roots.get(&dirty_hash),
            Some(dirty_acct.storage_root)
        );
        let (local_root, _) = staging
            .build_storage_hash_index(dirty_hash, 3)
            .expect("verify healed root");
        assert_eq!(local_root, dirty_acct.storage_root);
    }

    server_handle.abort();
}

/// Win #2B regression test:
/// Multi-shard dynamic FD-safe concurrency (`compute_storage_prep_concurrency`) + pipelined
/// next-wave index preparation overlapping with active `heal_flat_storage_wave` across ALL 16
/// shards (> 2 full 64-contract waves = 160 contracts) converges cleanly to exact `state_root`
/// and passes `verify_inline_merkle_v2()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_shard_pipelined_delta_healing_converges_exact_root_across_all_shards() {
    use super::AccountStorageRoots;
    use super::flat_healing::{
        FlatHealingTimings, FlatStorageHealOutcome, compute_storage_prep_concurrency,
        heal_flat_storage,
    };
    use super::flat_staging::{SHARD_COUNT, SnapFlatStaging, shard_for_account};
    use std::collections::HashSet;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    // Generate 20 contracts per shard = 320 contracts (> 1 full wave of 256) spanning ALL 16 shards.
    const PER_SHARD: usize = 20;
    const SLOTS_PER_CONTRACT: u64 = 16;
    let mut shard_counts = [0usize; SHARD_COUNT];
    let mut contracts: Vec<(Address, H256)> = Vec::with_capacity(SHARD_COUNT * PER_SHARD);
    let mut nonce_seed = 0xe000u64;
    while contracts.len() < SHARD_COUNT * PER_SHARD {
        nonce_seed += 1;
        let addr = Address::from_low_u64_be(nonce_seed);
        let acct_hash = keccak(addr.as_bytes());
        let s = shard_for_account(acct_hash);
        if shard_counts[s] < PER_SHARD {
            shard_counts[s] += 1;
            contracts.push((addr, acct_hash));
        }
    }

    let code: Bytes = vec![0x60, 0x01, 0x60, 0x00, 0xf3].into();
    let mut alloc = BTreeMap::new();
    for (idx, &(addr, _)) in contracts.iter().enumerate() {
        let storage: BTreeMap<U256, U256> = (1u64..=SLOTS_PER_CONTRACT)
            .map(|k| (U256::from(k), U256::from((idx as u64 + 1) * 1000 + k)))
            .collect();
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(500 + idx as u64),
                nonce: 1,
                code: code.clone(),
                storage,
            },
        );
    }

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = provider
        .setup_genesis_state_trie(alloc)
        .await
        .expect("seed 160 contracts");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("add pivot");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage")).expect("stage"));
    let mut storage_accounts = AccountStorageRoots::default();
    for (idx, &(_, acct_hash)) in contracts.iter().enumerate() {
        let acct = provider
            .get_account_state_by_root_and_acc_hash(pivot.header.state_root, acct_hash)
            .expect("get acct")
            .expect("present");
        staging
            .upsert_account(acct_hash, acct)
            .expect("upsert acct");
        // Seed 14/16 slots accurately, mutate slot 15, omit slot 16, and inject a stale slot 99
        // on half the contracts so EVERY contract needs delta healing across multiple waves.
        for k in 1u64..=(SLOTS_PER_CONTRACT - 2) {
            let slot_hash = keccak(U256::from(k).to_big_endian());
            staging
                .upsert_slot(
                    acct_hash,
                    slot_hash,
                    U256::from((idx as u64 + 1) * 1000 + k),
                )
                .expect("upsert good slot");
        }
        let mutated_hash = keccak(U256::from(SLOTS_PER_CONTRACT - 1).to_big_endian());
        staging
            .upsert_slot(acct_hash, mutated_hash, U256::from(999_999_999u64))
            .expect("upsert stale val");
        if idx % 2 == 0 {
            let extra_hash = keccak(U256::from(99u64).to_big_endian());
            staging
                .upsert_slot(acct_hash, extra_hash, U256::from(0xbadu64))
                .expect("upsert extra");
        }
        storage_accounts.healed_accounts.insert(acct_hash);
    }
    staging.flush_all_overlays().expect("flush staging");

    let prep_conc = compute_storage_prep_concurrency(&staging);
    assert!(
        (1..=SHARD_COUNT).contains(&prep_conc),
        "dynamic prep concurrency must be in 1..=16, got {prep_conc}"
    );

    let server_ctx = p2p_context(88, provider);
    server_ctx.blockchain.set_synced();
    let server_node = server_ctx.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server_ctx));

    let mut client_store = open_hybrid_store(&dir.path().join("client_db"));
    client_store
        .add_initial_state(genesis)
        .await
        .expect("client genesis");
    client_store
        .add_account_code(ethrex_common::types::Code::from_bytecode(
            code,
            &NativeCrypto,
        ))
        .await
        .expect("seed bytecode");
    let client_ctx = p2p_context(89, client_store.clone());
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect");

    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
    let mut start_group = 0usize;
    let mut leafs_healed = 0u64;
    let mut timings = FlatHealingTimings::default();
    let outcome = tokio::time::timeout(
        Duration::from_secs(60),
        heal_flat_storage(
            pivot.header.state_root,
            &staging,
            &mut storage_accounts,
            &HashSet::new(),
            &mut start_group,
            &mut peers,
            current_unix_time() + 120,
            &mut leafs_healed,
            &mut timings,
        ),
    )
    .await
    .expect("multi-shard pipelined delta heal timeout")
    .expect("multi-shard pipelined delta heal ok");

    server_handle.abort();

    assert_eq!(outcome, FlatStorageHealOutcome::Complete);
    assert!(
        storage_accounts.healed_accounts.is_empty(),
        "all 160 contracts across all 16 shards must finish healing"
    );
    assert_eq!(
        storage_accounts.verified_storage_roots.len(),
        SHARD_COUNT * PER_SHARD
    );
    assert!(leafs_healed > 0);

    // Bulk-ingest into EthrexDB v6 and verify exact root + inline Merkle integrity!
    let ingested_root = staging
        .ingest_into_ethrexdb_v6(&client_store, 1, pivot_hash, pivot.header.state_root)
        .expect("ingest healed 16-shard state into EthrexDB v6");
    assert_eq!(ingested_root, pivot.header.state_root);
    assert_eq!(
        client_store.verify_inline_merkle_v2().expect(
            "EthrexDB v6 inline Merkle verification must pass after pipelined 16-shard healing"
        ),
        Some(pivot.header.state_root)
    );
}

#[tokio::test]
async fn startup_two_db_reconciler_rewinds_sigkill_gap_and_graceful_shutdown_keeps_reorg_window() {
    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_full();
    let mut store = open_hybrid_store(dir.path());
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("init genesis");
    let chain = Blockchain::default_with_store(store.clone());

    let genesis_hdr = store.get_block_header(0).unwrap().expect("genesis header");
    let fee_a = Address::from_low_u64_be(0xCAFE);

    let b1 = build_valid_block(&chain, &store, &genesis_hdr, vec![], fee_a);
    let b1_hash = b1.hash();
    chain.add_block_pipeline(b1.clone(), None).expect("add b1");
    store
        .forkchoice_update(vec![(1, b1_hash)], 1, b1_hash, Some(1), Some(1))
        .await
        .expect("fcu b1");

    let b2 = build_valid_block(&chain, &store, &b1.header, vec![], fee_a);
    let b2_hash = b2.hash();
    chain.add_block_pipeline(b2.clone(), None).expect("add b2");
    store
        .forkchoice_update(vec![(2, b2_hash)], 2, b2_hash, Some(2), Some(2))
        .await
        .expect("fcu b2");
    // Seal durable checkpoint explicitly at block 2 (simulating durable base = 2).
    store
        .checkpoint_inline_merkle_v2_through(b2_hash)
        .expect("checkpoint at b2");
    assert_eq!(
        store
            .inline_merkle_v2_durable_head_block()
            .map(|(n, h, _)| (n, h)),
        Some((2, b2_hash))
    );

    // Advance canonical chain history to blocks 3 & 4 without sealing EthrexDB past 2, then simulate
    // SIGKILL by dropping `store` without calling `store.shutdown()`.
    let b3 = build_valid_block(&chain, &store, &b2.header, vec![], fee_a);
    let b3_hash = b3.hash();
    chain.add_block_pipeline(b3.clone(), None).expect("add b3");
    store
        .forkchoice_update(vec![(3, b3_hash)], 3, b3_hash, Some(3), Some(3))
        .await
        .expect("fcu b3");
    let b4 = build_valid_block(&chain, &store, &b3.header, vec![], fee_a);
    let b4_hash = b4.hash();
    chain.add_block_pipeline(b4.clone(), None).expect("add b4");
    store
        .forkchoice_update(vec![(4, b4_hash)], 4, b4_hash, Some(4), Some(4))
        .await
        .expect("fcu b4");
    drop(chain);
    drop(store);

    // Reopen after simulated SIGKILL: EthrexDB durable head is at 2 while chain history latest is at 4.
    let mut reopened = open_hybrid_store(dir.path());
    reopened
        .add_initial_state(genesis.clone())
        .await
        .expect("reopen init genesis");
    assert_eq!(
        reopened
            .inline_merkle_v2_durable_head_block()
            .map(|(n, h, _)| (n, h)),
        Some((2, b2_hash))
    );
    // Forced rewind (matching SIGKILL missing-body or replay-failure fallback) rewinds chain history
    // canonical/safe/finalized pointers cleanly back to block 2.
    let outcome = reopened
        .reconcile_v2_head_on_startup(true)
        .expect("reconcile rewind");
    assert_eq!(
        outcome,
        ethrex_storage::V2StartupReconcileOutcome::Rewound {
            from_latest: 4,
            to_number: 2,
            to_hash: b2_hash,
        }
    );
    assert_eq!(reopened.get_latest_block_number().unwrap(), 2);
    let (snap_ver, snap_hdr) = reopened.canonical_head_snapshot();
    assert!(snap_ver > 0);
    assert_eq!(
        snap_hdr.number, 2,
        "canonical_head_snapshot() must match rewound durable head (P1-04)"
    );
    assert_eq!(snap_hdr.hash(), b2_hash);
    assert_eq!(
        reopened.get_canonical_block_hash(2).await.unwrap(),
        Some(b2_hash)
    );
    assert_eq!(reopened.get_canonical_block_hash(3).await.unwrap(), None);
    assert_eq!(reopened.get_safe_block_number().await.unwrap(), Some(2));
    assert_eq!(
        reopened.get_finalized_block_number().await.unwrap(),
        Some(2)
    );

    // Verify FCU rejects conflicting duplicate heights, non-ancestor entries, omitted divergent
    // canonical ancestors, and empty multi-block jump proposals (P0-03).
    let fake_sibling = H256::repeat_byte(0xFE);
    let conflict_err = reopened
        .forkchoice_update(
            vec![(1, b1_hash), (1, fake_sibling)],
            2,
            b2_hash,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        conflict_err
            .to_string()
            .contains("conflicting canonical hashes"),
        "expected conflicting height rejection, got: {conflict_err}"
    );
    let non_ancestor_err = reopened
        .forkchoice_update(vec![(1, fake_sibling)], 2, b2_hash, None, None)
        .await
        .unwrap_err();
    assert!(
        non_ancestor_err
            .to_string()
            .contains("non-ancestor canonical entry"),
        "expected non-ancestor rejection, got: {non_ancestor_err}"
    );
    // Replay b3 & b4 cleanly on top of rewound state, first confirming that omitting height 3
    // (or sending an empty proposal to jump directly to b4) is rejected BEFORE committing FCU!
    let chain2 = Blockchain::default_with_store(reopened.clone());
    chain2
        .add_block_pipeline(b3.clone(), None)
        .expect("replay b3");
    chain2
        .add_block_pipeline(b4.clone(), None)
        .expect("replay b4");
    let omitted_err = reopened
        .forkchoice_update(vec![(1, b1_hash)], 4, b4_hash, Some(4), Some(4))
        .await
        .unwrap_err();
    assert!(
        omitted_err
            .to_string()
            .contains("omits divergent canonical ancestor"),
        "expected omitted-ancestor rejection, got: {omitted_err}"
    );
    let empty_jump_err = reopened
        .forkchoice_update(vec![], 4, b4_hash, Some(4), Some(4))
        .await
        .unwrap_err();
    assert!(
        empty_jump_err
            .to_string()
            .contains("omits divergent canonical ancestor"),
        "expected empty-jump rejection, got: {empty_jump_err}"
    );
    // Supplying complete contiguous ancestry (3 -> b3, 4 -> b4) succeeds cleanly (even with
    // asynchronous block persistence buffer!).
    reopened
        .forkchoice_update(vec![(3, b3_hash)], 4, b4_hash, Some(4), Some(4))
        .await
        .expect("fcu b4 with complete ancestry after rewind");

    reopened
        .shutdown()
        .await
        .expect("graceful SIGTERM shutdown");
    drop(chain2);
    drop(reopened);

    // Reopen after graceful shutdown: blocks 3 and 4 were left unsealed, and so reorgable.
    let mut after_clean = open_hybrid_store(dir.path());
    after_clean
        .add_initial_state(genesis)
        .await
        .expect("reopen after graceful shutdown");
    assert_eq!(
        after_clean
            .inline_merkle_v2_durable_head_block()
            .map(|(n, h, _)| (n, h)),
        Some((2, b2_hash))
    );
    let chain3 = Blockchain::default_with_store(after_clean.clone());
    assert_replays_and_reorgs_the_tip(&after_clean, &chain3).await;
}

#[tokio::test]
async fn speculative_descendant_preserved_during_competing_fork_and_reorg_ceiling_honors_floor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_full();
    let mut store = open_hybrid_store(dir.path());
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("init genesis");
    let chain = Blockchain::default_with_store(store.clone());

    let genesis_hdr = store.get_block_header(0).unwrap().expect("genesis header");
    let fee_a = Address::from_low_u64_be(0xA001);
    let fee_b = Address::from_low_u64_be(0xB001);

    // Canonical 1 -> 2a
    let b1 = build_valid_block(&chain, &store, &genesis_hdr, vec![], fee_a);
    let b1_hash = b1.hash();
    chain.add_block_pipeline(b1.clone(), None).expect("add b1");
    store
        .forkchoice_update(vec![(1, b1_hash)], 1, b1_hash, None, None)
        .await
        .expect("fcu b1");

    let b2a = build_valid_block(&chain, &store, &b1.header, vec![], fee_a);
    let b2a_hash = b2a.hash();
    chain
        .add_block_pipeline(b2a.clone(), None)
        .expect("add b2a");
    store
        .forkchoice_update(vec![(2, b2a_hash)], 2, b2a_hash, None, None)
        .await
        .expect("fcu b2a");

    // Speculative 3a extending canonical 2a (NO FCU on 3a!)
    let b3a = build_valid_block(&chain, &store, &b2a.header, vec![], fee_a);
    let b3a_hash = b3a.hash();
    chain
        .add_block_pipeline(b3a.clone(), None)
        .expect("add speculative b3a");
    assert_eq!(
        store.inline_merkle_v2_head_block().map(|(n, h, _)| (n, h)),
        Some((3, b3a_hash))
    );

    // Build competing fork b2b -> b3b on an isolated reference store so we can feed them to the
    // live store without disturbing its state while building.
    let (b2b, b3b) = {
        let mut tmp_store = Store::new("", EngineType::InMemory).unwrap();
        tmp_store.add_initial_state(genesis).await.unwrap();
        let tmp_chain = Blockchain::default_with_store(tmp_store.clone());
        tmp_chain.add_block_pipeline(b1.clone(), None).unwrap();
        tmp_store
            .forkchoice_update(vec![(1, b1_hash)], 1, b1_hash, None, None)
            .await
            .unwrap();
        let b2b = build_valid_block(&tmp_chain, &tmp_store, &b1.header, vec![], fee_b);
        let b2b_hash = b2b.hash();
        tmp_chain.add_block_pipeline(b2b.clone(), None).unwrap();
        tmp_store
            .forkchoice_update(vec![(2, b2b_hash)], 2, b2b_hash, None, None)
            .await
            .unwrap();
        let b3b = build_valid_block(&tmp_chain, &tmp_store, &b2b.header, vec![], fee_b);
        (b2b, b3b)
    };
    let b2b_hash = b2b.hash();
    let b3b_hash = b3b.hash();

    // Preview b2b on live store -> canonical 2a and speculative 3a MUST stay live!
    chain
        .add_block_pipeline(b2b.clone(), None)
        .expect("preview b2b");
    assert!(store.has_block_state(&b2a.header).unwrap());
    assert!(store.has_block_state(&b3a.header).unwrap());

    // Validate b3b extending b2b (displaces temporarily to validate, then MUST restore 3a/2a!).
    chain
        .add_block_pipeline(b3b.clone(), None)
        .expect("validate b3b");
    assert!(
        store.has_block_state(&b2a.header).unwrap(),
        "canonical 2a must stay live after validating competing descendant b3b"
    );
    assert!(
        store.has_block_state(&b3a.header).unwrap(),
        "speculative 3a extending canonical 2a must be restored after validating competing descendant b3b"
    );

    // FCU selecting b2b (single competing sibling that was only previewed!) MUST materialize b2b!
    ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg(
        &chain,
        b2b_hash,
        H256::zero(),
        H256::zero(),
    )
    .await
    .expect("FCU to previewed sibling b2b must reconcile and succeed");
    assert!(
        store.has_block_state(&b2b.header).unwrap(),
        "FCU-selected sibling b2b must have exact materialized state"
    );

    // Seal durable checkpoint at b2b (block 2); now reorging back to b2a (common ancestor = 1 < floor 2)
    // MUST fail with TooDeepReorg (P1-12)!
    store
        .checkpoint_inline_merkle_v2_through(b2b_hash)
        .expect("checkpoint at b2b");
    let reorg_err = ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg(
        &chain,
        b2a_hash,
        H256::zero(),
        H256::zero(),
    )
    .await
    .expect_err("reorg below EthrexDB durable floor must fail with TooDeepReorg");
    assert!(
        matches!(
            reorg_err,
            ethrex_blockchain::error::InvalidForkChoice::TooDeepReorg { .. }
        ),
        "expected TooDeepReorg, got {reorg_err:?}"
    );
    let _ = b3b_hash;
}

/// A forkchoice update with a zero safe hash and an unknown finalized block is rejected with
/// the EthrexDB head still on the canonical chain, whether the head it names was executed
/// before or is executed by the update. The same update without that block then applies.
#[tokio::test]
async fn fcu_with_unknown_finalized_block_leaves_the_ethrexdb_head_in_place() {
    for executed_before in [true, false] {
        let dir = tempfile::tempdir().expect("tempdir");
        let genesis = load_l1_genesis_full();
        let mut store = open_hybrid_store(dir.path());
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("init genesis");
        let chain = Blockchain::default_with_store(store.clone());
        let genesis_header = store.get_block_header(0).unwrap().expect("genesis header");

        // Canonical 1 -> 2a, and 2b, a sibling of 2a built on a store of its own.
        let b1 = build_valid_block(
            &chain,
            &store,
            &genesis_header,
            vec![],
            Address::from_low_u64_be(0xA001),
        );
        let b2b = {
            let mut other_store = Store::new("", EngineType::InMemory).unwrap();
            other_store.add_initial_state(genesis).await.unwrap();
            let other_chain = Blockchain::default_with_store(other_store.clone());
            other_chain.add_block_pipeline(b1.clone(), None).unwrap();
            build_valid_block(
                &other_chain,
                &other_store,
                &b1.header,
                vec![],
                Address::from_low_u64_be(0xB001),
            )
        };
        chain.add_block_pipeline(b1.clone(), None).expect("add 1");
        store
            .forkchoice_update(vec![(1, b1.hash())], 1, b1.hash(), None, None)
            .await
            .expect("forkchoice to 1");
        let b2a = build_valid_block(
            &chain,
            &store,
            &b1.header,
            vec![],
            Address::from_low_u64_be(0xA001),
        );
        chain.add_block_pipeline(b2a.clone(), None).expect("add 2a");
        store
            .forkchoice_update(vec![(2, b2a.hash())], 2, b2a.hash(), None, None)
            .await
            .expect("forkchoice to 2a");
        if executed_before {
            chain
                .add_block_pipeline(b2b.clone(), None)
                .expect("execute 2b");
        } else {
            store.add_block(b2b.clone()).await.expect("store 2b");
        }
        let ethrexdb_head = store.inline_merkle_v2_head_block();
        assert_eq!(
            ethrexdb_head.map(|(_, hash, _)| hash),
            Some(b2a.hash()),
            "executed before: {executed_before}"
        );

        let err = ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg(
            &chain,
            b2b.hash(),
            H256::zero(),
            H256::repeat_byte(0x5a),
        )
        .await
        .expect_err("an unknown finalized block is rejected");
        assert!(
            matches!(
                err,
                ethrex_blockchain::error::InvalidForkChoice::ElementNotFound(
                    ethrex_blockchain::error::ForkChoiceElement::Finalized
                )
            ),
            "executed before: {executed_before}, got {err:?}"
        );
        assert_eq!(
            store.inline_merkle_v2_head_block(),
            ethrexdb_head,
            "executed before: {executed_before}"
        );
        assert_eq!(
            store.get_canonical_block_hash_sync(2).unwrap(),
            Some(b2a.hash())
        );
        assert!(store.has_block_state(&b2a.header).unwrap());

        ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg(
            &chain,
            b2b.hash(),
            H256::zero(),
            H256::zero(),
        )
        .await
        .expect("the update applies without the finalized block");
        assert_eq!(
            store.inline_merkle_v2_head_block().map(|(_, hash, _)| hash),
            Some(b2b.hash()),
            "executed before: {executed_before}"
        );
    }
}

/// Real child-process OS `SIGKILL` + `SIGTERM` crash-recovery integration test on EthrexDB Format v6.
///
/// Exercises two real OS process lifecycles against a persistent hybrid datadir:
/// 1. Subprocess A writes blocks 1..=4, checkpoints durable base at block 2, and is terminated by
///    a real OS `SIGKILL` (`kill -9`). On reopen, the startup Two-DB Reconciler rewinds chain history
///    canonical/safe/finalized pointers cleanly to block 2, replays 3..=4, and imports new block 5.
/// 2. Subprocess B writes blocks 1..=4 (unsealed above 2), installs a real `SIGTERM` signal
///    handler, receives real OS `SIGTERM`, executes graceful `store.shutdown().await`, and exits 0.
///    On reopen, blocks 3..=4 are still canonical and unsealed: they are replayed, block 4 is
///    reorged, and new block 5 executes cleanly.
#[cfg(unix)]
#[tokio::test]
async fn real_subprocess_sigkill_and_sigterm_crash_recovery_on_ethrexdb() {
    use std::io::{BufRead, BufReader, Write as _};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    const MODE_ENV: &str = "ETHREX_V6_SUBPROC_CRASH_MODE";
    const DIR_ENV: &str = "ETHREX_V6_SUBPROC_CRASH_DIR";

    if let Ok(mode) = std::env::var(MODE_ENV) {
        let dir_str = std::env::var(DIR_ENV).expect("DIR_ENV set for worker");
        let dir = Path::new(&dir_str);
        let genesis = load_l1_genesis_full();
        let mut store = open_hybrid_store(dir);
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("worker init genesis");
        let chain = Blockchain::default_with_store(store.clone());
        let genesis_hdr = store.get_block_header(0).unwrap().expect("genesis hdr");
        let fee = Address::from_low_u64_be(0xF00D);

        let mut parent = genesis_hdr;
        let mut hashes = Vec::new();
        for n in 1u64..=4 {
            let blk = build_valid_block(&chain, &store, &parent, vec![], fee);
            let h = blk.hash();
            chain
                .add_block_pipeline(blk.clone(), None)
                .expect("add blk");
            store
                .forkchoice_update(vec![(n, h)], n, h, Some(n), Some(n))
                .await
                .expect("fcu blk");
            if n == 2 {
                store
                    .checkpoint_inline_merkle_v2_through(h)
                    .expect("checkpoint at 2");
            }
            parent = blk.header;
            hashes.push(h);
        }

        if mode == "sigkill_worker" {
            // A background worker writes the blocks. After a kill the head is the last block that
            // it has written, so all four have to be there before the parent kills this process.
            store
                .wait_for_persistence_idle()
                .await
                .expect("blocks 1..=4 written");
            // Print exact block 2 & 4 hashes so parent can assert bit-exact recovery.
            println!("READY_FOR_SIGKILL:{:?}:{:?}", hashes[1], hashes[3]);
            let _ = std::io::stdout().flush();
            tokio::time::sleep(Duration::from_secs(60)).await;
            std::process::exit(2);
        } else if mode == "sigterm_worker" {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("register SIGTERM");
            println!("READY_FOR_SIGTERM:{:?}:{:?}", hashes[1], hashes[3]);
            let _ = std::io::stdout().flush();
            sigterm.recv().await;
            store.shutdown().await.expect("graceful SIGTERM shutdown");
            std::process::exit(0);
        }
        return;
    }

    let exe = std::env::current_exe().expect("current test exe");
    let test_name =
        "sync::ethrexdb_snap_tests::real_subprocess_sigkill_and_sigterm_crash_recovery_on_ethrexdb";
    let genesis = load_l1_genesis_full();
    let fee = Address::from_low_u64_be(0xF00D);

    // --- Case 1: Real OS SIGKILL ---
    {
        let dir = tempfile::tempdir().expect("sigkill tempdir");
        let mut child = Command::new(&exe)
            .args(["--exact", test_name, "--nocapture"])
            .env(MODE_ENV, "sigkill_worker")
            .env(DIR_ENV, dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn sigkill_worker");

        let stdout = child.stdout.take().expect("child stdout");
        let mut reader = BufReader::new(stdout);
        let mut b2_hash_hex = String::new();
        let mut line = String::new();
        while reader.read_line(&mut line).expect("read stdout") > 0 {
            if let Some(rest) = line.trim().strip_prefix("READY_FOR_SIGKILL:") {
                let parts: Vec<&str> = rest.split(':').collect();
                assert_eq!(parts.len(), 2);
                b2_hash_hex = parts[0].to_string();
                break;
            }
            line.clear();
        }
        assert!(
            !b2_hash_hex.is_empty(),
            "sigkill_worker must emit READY_FOR_SIGKILL before kill"
        );
        let expected_b2: H256 = b2_hash_hex.parse().expect("parse b2 hash");

        // Send REAL OS SIGKILL (`kill -9`) and verify signal 9 termination.
        child.kill().expect("send OS SIGKILL");
        let status = child.wait().expect("wait sigkill_worker");
        assert_eq!(
            status.signal(),
            Some(9),
            "child must terminate via real OS SIGKILL (signal 9)"
        );

        // Reopen datadir after real OS SIGKILL: EthrexDB durable head is 2, chain history latest is 4.
        let mut reopened = open_hybrid_store(dir.path());
        reopened
            .add_initial_state(genesis.clone())
            .await
            .expect("reopen init genesis after sigkill");
        assert_eq!(
            reopened
                .inline_merkle_v2_durable_head_block()
                .map(|(n, h, _)| (n, h)),
            Some((2, expected_b2))
        );
        assert_eq!(reopened.get_latest_block_number().unwrap(), 4);

        let outcome = reopened
            .reconcile_v2_head_on_startup(true)
            .expect("startup reconciler after OS SIGKILL");
        assert_eq!(
            outcome,
            ethrex_storage::V2StartupReconcileOutcome::Rewound {
                from_latest: 4,
                to_number: 2,
                to_hash: expected_b2,
            }
        );
        assert_eq!(reopened.get_latest_block_number().unwrap(), 2);

        // Continue producing & importing blocks 3..=5 cleanly on top of rewound state!
        let chain = Blockchain::default_with_store(reopened.clone());
        let mut parent = reopened.get_block_header(2).unwrap().expect("hdr 2");
        for n in 3u64..=5 {
            let blk = build_valid_block(&chain, &reopened, &parent, vec![], fee);
            let h = blk.hash();
            chain
                .add_block_pipeline(blk.clone(), None)
                .expect("exec after sigkill");
            reopened
                .forkchoice_update(vec![(n, h)], n, h, Some(n), Some(n))
                .await
                .expect("fcu after sigkill");
            parent = blk.header;
        }
        assert_eq!(reopened.get_latest_block_number().unwrap(), 5);
    }

    // --- Case 2: Real OS SIGTERM ---
    {
        let dir = tempfile::tempdir().expect("sigterm tempdir");
        let mut child = Command::new(&exe)
            .args(["--exact", test_name, "--nocapture"])
            .env(MODE_ENV, "sigterm_worker")
            .env(DIR_ENV, dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn sigterm_worker");

        let stdout = child.stdout.take().expect("child stdout");
        let mut reader = BufReader::new(stdout);
        let mut b2_hash_hex = String::new();
        let mut b4_hash_hex = String::new();
        let mut line = String::new();
        while reader.read_line(&mut line).expect("read stdout") > 0 {
            if let Some(rest) = line.trim().strip_prefix("READY_FOR_SIGTERM:") {
                let parts: Vec<&str> = rest.split(':').collect();
                assert_eq!(parts.len(), 2);
                b2_hash_hex = parts[0].to_string();
                b4_hash_hex = parts[1].to_string();
                break;
            }
            line.clear();
        }
        assert!(
            !b4_hash_hex.is_empty(),
            "sigterm_worker must emit READY_FOR_SIGTERM before SIGTERM"
        );
        let expected_b2: H256 = b2_hash_hex.parse().expect("parse b2 hash");
        let expected_b4: H256 = b4_hash_hex.parse().expect("parse b4 hash");

        // Send REAL OS SIGTERM via `kill -TERM <pid>` and wait for graceful exit 0.
        let pid_str = child.id().to_string();
        let kill_status = Command::new("kill")
            .args(["-TERM", &pid_str])
            .status()
            .expect("invoke kill -TERM");
        assert!(kill_status.success(), "kill -TERM must succeed");
        let status = child.wait().expect("wait sigterm_worker");
        assert!(
            status.success(),
            "sigterm_worker must exit cleanly (0) after graceful flush, got {status:?}"
        );

        // Reopen datadir after real OS SIGTERM: canonical at block 4, sealed up to block 2.
        let mut reopened = open_hybrid_store(dir.path());
        reopened
            .add_initial_state(genesis.clone())
            .await
            .expect("reopen init genesis after sigterm");
        assert_eq!(
            reopened
                .inline_merkle_v2_durable_head_block()
                .map(|(n, h, _)| (n, h)),
            Some((2, expected_b2))
        );
        assert_eq!(
            reopened.get_canonical_block_hash_sync(4).unwrap(),
            Some(expected_b4)
        );
        let chain = Blockchain::default_with_store(reopened.clone());
        assert_replays_and_reorgs_the_tip(&reopened, &chain).await;

        // Continue executing brand-new block 5 on the new block 4.
        let parent = reopened.get_block_header(4).unwrap().expect("hdr 4");
        let b5 = build_valid_block(&chain, &reopened, &parent, vec![], fee);
        let b5_hash = b5.hash();
        chain
            .add_block_pipeline(b5.clone(), None)
            .expect("exec b5 after sigterm");
        reopened
            .forkchoice_update(vec![(5, b5_hash)], 5, b5_hash, Some(5), Some(5))
            .await
            .expect("fcu b5 after sigterm");
        assert_eq!(reopened.get_latest_block_number().unwrap(), 5);
    }
}

/// Regression test for EthrexDB Snap pivot publication invariants (P0-1 & P1-1):
/// 1. Competing explicit FCU target supersession blocks `publish_ethrexdb_snap_pivot_if_current`
///    and clears the incompatible snap checkpoint without advancing canonical head.
/// 2. Exceeding `--max-reorg-depth` blocks `publish_ethrexdb_snap_pivot_if_current` and marks the
///    target revision reorg-rejected.
/// 3. Authorized publication after `invalidate_flatkeyvalue_for_snap_recovery_locked_with_callback`
///    atomically retires `STASHED_ACCEPTED`, `SNAP_RECOVERY_IN_PROGRESS_KEY`,
///    `HeaderDownloadCheckpoint`, and in-memory recovery latches, surviving a full Store reopen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ethrexdb_snap_pivot_publication_enforces_target_auth_and_clears_recovery_latch_atomically()
{
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_full();
    let expected_b2b_hash = {
        let mut store = open_hybrid_store(dir.path());
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("init genesis");
        let chain = Arc::new(Blockchain::default_with_store(store.clone()));
        let genesis_hdr = store.get_block_header(0).unwrap().expect("genesis");

        // Build two competing branches of length 2 from genesis (`A`: 1a -> 2a, `B`: 1b -> 2b).
        let b1a = build_valid_block(
            &chain,
            &store,
            &genesis_hdr,
            vec![],
            Address::from_low_u64_be(0x11),
        );
        chain
            .add_block_pipeline(b1a.clone(), None)
            .expect("exec b1a");
        let b2a = build_valid_block(
            &chain,
            &store,
            &b1a.header,
            vec![],
            Address::from_low_u64_be(0x11),
        );
        chain
            .add_block_pipeline(b2a.clone(), None)
            .expect("exec b2a");

        let (b1b, b1b_updates, b2b, b2b_updates) = {
            let mut tmp_store = Store::new("", EngineType::InMemory).unwrap();
            tmp_store.add_initial_state(genesis.clone()).await.unwrap();
            let tmp_chain = Blockchain::default_with_store(tmp_store.clone());
            let build_with_updates = |parent: &BlockHeader| {
                let args = BuildPayloadArgs {
                    parent: parent.hash(),
                    timestamp: parent.timestamp.saturating_add(12),
                    fee_recipient: Address::from_low_u64_be(0x22),
                    random: H256::repeat_byte(0x42),
                    withdrawals: Some(Vec::new()),
                    beacon_root: Some(H256::zero()),
                    slot_number: None,
                    version: 3,
                    elasticity_multiplier: 2,
                    gas_ceil: parent.gas_limit,
                };
                let template = create_payload(&args, &tmp_store, Bytes::new()).expect("template");
                let built = tmp_chain
                    .build_payload_with_transactions(template, vec![])
                    .expect("build payload");
                (built.payload, built.account_updates)
            };
            let (b1b, b1b_updates) = build_with_updates(&genesis_hdr);
            let b1b_hash = b1b.hash();
            tmp_chain.add_block_pipeline(b1b.clone(), None).unwrap();
            tmp_store
                .forkchoice_update(vec![(1, b1b_hash)], 1, b1b_hash, None, None)
                .await
                .unwrap();
            let (b2b, b2b_updates) = build_with_updates(&b1b.header);
            (b1b, b1b_updates, b2b, b2b_updates)
        };

        // Canonicalize branch A (`0 -> 1a -> 2a`) so canonical head is at block 2a.
        store
            .forkchoice_update(
                vec![(1, b1a.hash()), (2, b2a.hash())],
                2,
                b2a.hash(),
                Some(2),
                Some(2),
            )
            .await
            .expect("canonicalize branch A");
        assert_eq!(store.get_latest_block_number().unwrap(), 2);

        // Persist branch B headers + stash pivot `b2b` BEFORE activating `b2b` in EthrexDB
        // (exact `prepare_pivot_body_and_flush` -> `ingest_into_ethrexdb_v6` order).
        store
            .add_block_headers(vec![b1b.header.clone(), b2b.header.clone()])
            .await
            .expect("store branch B headers");
        store
            .stash_accepted_block(b2b.clone())
            .await
            .expect("stash b2b");
        assert!(store.is_block_stashed_accepted(b2b.hash()));

        // Materialize `b2b` in EthrexDB while keeping chain history canonical head at `b2a` and
        // `STASHED_ACCEPTED` intact on `b2b`.
        store
            .rollback_inline_merkle_v2_to_block(0, genesis_hdr.hash(), genesis_hdr.state_root)
            .expect("rollback v2 to genesis");
        store
            .commit_flat_v2_block(
                0,
                genesis_hdr.hash(),
                genesis_hdr.state_root,
                1,
                b1b.hash(),
                None,
                &b1b_updates,
            )
            .expect("commit b1b in v2");
        store
            .commit_flat_v2_block(
                1,
                b1b.hash(),
                b1b.header.state_root,
                2,
                b2b.hash(),
                None,
                &b2b_updates,
            )
            .expect("commit b2b in v2");
        assert!(store.is_block_stashed_accepted(b2b.hash()));

        let fcu_guard = store.lock_fcu().await;
        store
            .invalidate_flatkeyvalue_for_snap_recovery_locked_with_callback(fcu_guard, None)
            .await
            .expect("enter durable snap recovery");
        assert!(store.is_snap_recovery_in_progress().unwrap());

        let fcu_guard = store.lock_fcu().await;
        store
            .set_header_download_checkpoint_locked(fcu_guard, b2b.hash())
            .await
            .expect("set snap checkpoint");
        store.set_snap_sync_active(true);

        // 1. Competing branch target (`b2a`) blocks publication of `b2b` and clears stale checkpoint.
        let epoch = store.fcu_epoch();
        let shared_target: crate::sync_manager::SharedSyncTarget = Arc::new(
            arc_swap::ArcSwap::from_pointee(crate::sync_manager::SyncTargetState {
                rev: 2,
                epoch,
                head: b2a.hash(),
                is_explicit_fcu: true,
            }),
        );
        let rejected_rev = Arc::new(AtomicU64::new(0));
        let competing_target = crate::sync::full::SyncTargetGuard::with_shared_target(
            epoch,
            1,
            b2b.hash(),
            true,
            shared_target.clone(),
        )
        .with_reorg_rejected_rev(rejected_rev.clone());
        let validated_b = store
            .validate_canonical_chain_contiguous(&b2b.header, vec![b1b.hash(), b2b.hash()])
            .await
            .expect("validate b")
            .expect("contiguous b");
        let block_sync_state = SnapBlockSyncState::new(store.clone());
        let published = snap_sync::publish_ethrexdb_snap_pivot_if_current(
            &store,
            None,
            &competing_target,
            &block_sync_state,
            &b2b.header,
            validated_b,
            0,
            None,
            dir.path(),
            false,
            None,
        )
        .await
        .expect("competing target check");
        assert!(!published, "superseded pivot must NOT be published");
        assert_eq!(
            store.get_canonical_block_hash_sync(2).unwrap(),
            Some(b2a.hash()),
            "canonical head must remain branch A"
        );
        assert_eq!(
            store.get_header_download_checkpoint().await.unwrap(),
            None,
            "proven competing branch must clear incompatible snap checkpoint"
        );

        // 2. Exceeding `--max-reorg-depth` (`Some(1)` for a 2-block reorg) blocks publication and
        //    marks the target revision reorg-rejected.
        shared_target.store(Arc::new(crate::sync_manager::SyncTargetState {
            rev: 3,
            epoch,
            head: b2b.hash(),
            is_explicit_fcu: true,
        }));
        let reorg_target = crate::sync::full::SyncTargetGuard::with_shared_target(
            epoch,
            3,
            b2b.hash(),
            true,
            shared_target.clone(),
        )
        .with_reorg_rejected_rev(rejected_rev.clone());
        let validated_b = store
            .validate_canonical_chain_contiguous(&b2b.header, vec![b1b.hash(), b2b.hash()])
            .await
            .expect("validate b for reorg check")
            .expect("contiguous b");
        let published = snap_sync::publish_ethrexdb_snap_pivot_if_current(
            &store,
            None,
            &reorg_target,
            &block_sync_state,
            &b2b.header,
            validated_b,
            0,
            Some(1),
            dir.path(),
            false,
            None,
        )
        .await
        .expect("max_reorg_depth check");
        assert!(
            !published,
            "pivot exceeding max_reorg_depth must NOT publish"
        );
        assert!(
            reorg_target.is_rev_reorg_rejected(3),
            "rejected target rev must be marked reorg-rejected"
        );
        assert_eq!(
            store.get_canonical_block_hash_sync(2).unwrap(),
            Some(b2a.hash())
        );

        // 3. Authorized publication within `--max-reorg-depth` atomically publishes `b2b`, clears
        //    `STASHED_ACCEPTED`, clears BOTH durable `SNAP_RECOVERY_IN_PROGRESS_KEY` and in-memory
        //    recovery flags, and survives a full Store reopen.
        let fcu_guard = store.lock_fcu().await;
        store
            .set_header_download_checkpoint_locked(fcu_guard, b2b.hash())
            .await
            .expect("restore checkpoint before authorized publish");
        let snap_enabled = Arc::new(AtomicBool::new(true));
        let snap_recovery = Arc::new(AtomicBool::new(true));
        chain.set_state_sync_active(true);
        let block_sync_state = SnapBlockSyncState::new(store.clone()).with_publication_cleanup(
            snap_enabled.clone(),
            snap_recovery.clone(),
            chain.clone(),
        );
        let validated_b = store
            .validate_canonical_chain_contiguous(&b2b.header, vec![b1b.hash(), b2b.hash()])
            .await
            .expect("validate b for authorized publish")
            .expect("contiguous b");
        let published = snap_sync::publish_ethrexdb_snap_pivot_if_current(
            &store,
            None,
            &reorg_target,
            &block_sync_state,
            &b2b.header,
            validated_b,
            0,
            Some(2),
            dir.path(),
            false,
            None,
        )
        .await
        .expect("authorized publish");
        assert!(published, "authorized pivot must publish cleanly");
        assert_eq!(
            store.get_canonical_block_hash_sync(2).unwrap(),
            Some(b2b.hash())
        );
        assert!(!store.is_block_stashed_accepted(b2b.hash()));
        assert!(
            !store.is_snap_recovery_in_progress().unwrap(),
            "durable + in-memory snap recovery must be cleared atomically"
        );
        assert!(!store.is_snap_sync_active());
        assert!(!snap_enabled.load(Ordering::Acquire));
        assert!(!snap_recovery.load(Ordering::Acquire));
        assert!(!chain.is_state_sync_active());
        assert_eq!(store.get_header_download_checkpoint().await.unwrap(), None);

        b2b.hash()
    };

    // Reopen Store from disk and confirm recovery flag stays durably cleared and head is `b2b`.
    let reopened = open_hybrid_store(dir.path());
    assert!(
        !reopened.is_snap_recovery_in_progress().unwrap(),
        "SNAP_RECOVERY_IN_PROGRESS_KEY must remain cleared after reopen"
    );
    assert_eq!(
        reopened.get_canonical_block_hash_sync(2).unwrap(),
        Some(expected_b2b_hash)
    );
}

/// Regression test for P0-1 and P1-1:
/// 1. (P0-1) If an abandoned competing pivot A is live in `ethrexdb.dat` with `.prev` = canonical
///    generation B, and a retry writes a `staged` manifest targeting already-canonical B then
///    crashes BEFORE renaming B into place, startup recovery MUST NOT accept the manifest as
///    committed based solely on chain history already naming B — it MUST verify live `ethrexdb.dat`,
///    detect the mismatch (live A != target B), and restore `.prev` (B).
/// 2. (P1-1) Dropping an off-line staged pivot handle without activation (e.g. when final FCU
///    authorization rejects a competing target) leaves live `ethrexdb.dat` completely untouched
///    and cleans up all `.staging.*` files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_live_pivot_with_already_canonical_retry_manifest_restores_prev_and_unactivated_stage_leaves_live_untouched()
 {
    struct EmptySlotOpener;
    impl ethrex_storage::api::FlatStateSlotOpener for EmptySlotOpener {
        fn open_slots(
            &self,
            _account_hash: H256,
        ) -> Result<
            Box<dyn Iterator<Item = Result<(H256, U256), ethrex_storage::error::StoreError>> + '_>,
            ethrex_storage::error::StoreError,
        > {
            Ok(Box::new(std::iter::empty()))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_l1_genesis_clean();
    let gen_addr = Address::from_low_u64_be(0x7171);
    genesis.alloc.insert(
        gen_addr,
        GenesisAccount {
            balance: U256::from(100_000),
            nonce: 1,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    let genesis_block = genesis.get_block();
    let genesis_hash = genesis_block.hash();
    let genesis_root = genesis_block.header.state_root;

    let ref_store = Store::new("", EngineType::InMemory).expect("ref");
    let alt_addr = Address::from_low_u64_be(0x8282);
    let mut alt_alloc = BTreeMap::new();
    alt_alloc.insert(
        alt_addr,
        GenesisAccount {
            balance: U256::from(555_000),
            nonce: 5,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    let alt_root = ref_store
        .setup_genesis_state_trie(alt_alloc)
        .await
        .expect("alt root");
    let alt_hash = H256::repeat_byte(0xAA);

    {
        let mut store = open_hybrid_store(dir.path());
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("init genesis");
        store.flush_all_cfs().expect("flush genesis");

        // Part 1 (P1-1): Off-line stage competing pivot A, then drop it without activating.
        let staged_a = store
            .stage_inline_merkle_v2_pivot(
                5,
                alt_hash,
                Some(alt_root),
                true,
                Box::new(
                    vec![Ok((
                        keccak(alt_addr.as_bytes()),
                        ethrex_common::types::AccountState {
                            nonce: 5,
                            balance: U256::from(555_000),
                            storage_root: *EMPTY_TRIE_HASH,
                            code_hash: *EMPTY_KECCAK_HASH,
                        },
                    ))]
                    .into_iter(),
                ),
                &EmptySlotOpener,
            )
            .expect("stage competing pivot A");
        assert_eq!(staged_a.computed_root(), alt_root);
        // Live EthrexDB MUST still be genesis while staged handle is alive or after drop.
        assert_eq!(store.inline_merkle_v2_head_root(), Some(genesis_root));
        drop(staged_a);
        assert_eq!(store.inline_merkle_v2_head_root(), Some(genesis_root));
        assert_no_staging_files(dir.path());

        // Part 2 (P0-1): Activate competing pivot A (leaving pending manifest + `.prev` = genesis)
        // WITHOUT committing A in chain history.
        store
            .bulk_load_inline_merkle_v2_staged_pivot(
                5,
                alt_hash,
                Some(alt_root),
                true,
                Box::new(
                    vec![Ok((
                        keccak(alt_addr.as_bytes()),
                        ethrex_common::types::AccountState {
                            nonce: 5,
                            balance: U256::from(555_000),
                            storage_root: *EMPTY_TRIE_HASH,
                            code_hash: *EMPTY_KECCAK_HASH,
                        },
                    ))]
                    .into_iter(),
                ),
                &EmptySlotOpener,
            )
            .expect("activate abandoned pivot A");
        assert_eq!(store.inline_merkle_v2_head_root(), Some(alt_root));
        assert!(dir.path().join("ethrexdb.dat.prev").exists());
        assert!(dir.path().join("ethrexdb.pivot_manifest").exists());
    }

    // Simulate retry overwriting manifest with `phase="staged"` targeting already-canonical
    // genesis (height 0, `genesis_hash`, `genesis_root`) and crashing BEFORE renaming genesis
    // over live `ethrexdb.dat` (which still holds abandoned pivot A!).
    let retry_manifest_json = format!(
        r#"{{"phase":"staged","target_block_number":0,"target_block_hash":{:?},"target_state_root":{:?},"prev_block_number":0,"prev_block_hash":{:?},"prev_state_root":{:?},"has_prev":true}}"#,
        genesis_hash.0, genesis_root.0, genesis_hash.0, genesis_root.0
    );
    std::fs::write(
        dir.path().join("ethrexdb.pivot_manifest"),
        retry_manifest_json,
    )
    .expect("write retry manifest for already-canonical genesis");

    // Startup recovery MUST verify live `ethrexdb.dat` (A != target genesis), refuse to treat
    // the manifest as committed, and restore `.prev` (genesis) into `ethrexdb.dat`!
    let recovered = open_hybrid_store(dir.path());
    assert_eq!(
        recovered.inline_merkle_v2_head_root(),
        Some(genesis_root),
        "P0-1: restart must restore original .prev (genesis) and NEVER retain abandoned pivot A"
    );
    assert!(!dir.path().join("ethrexdb.dat.prev").exists());
    assert!(!dir.path().join("ethrexdb.pivot_manifest").exists());
}

/// Regression test for P1-B (pinned reader holding `.prev` inode) and P1-C (already-canonical
/// ancestor target suppressing rollback):
/// - Advances durable canonical head to block 2.
/// - Pins a live read view (`state_trie`) on block 2 (retaining the hard-linked `.prev` inode's
///   exclusive `flock`).
/// - Stages and activates an already-canonical ancestor pivot (block 1) while chain history remains at
///   block 2.
/// - Invokes `rollback_pending_pivot_installation()` WHILE the pinned reader is STILL ALIVE:
///   1. Must NOT fail with `FileLocked` (reuses retained `pending_prev_store`),
///   2. Must NOT treat ancestor block 1 as already committed,
///   3. Must restore live EthrexDB to block 2 and clean up manifest + `.prev` cleanly!
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_pending_pivot_succeeds_with_pinned_reader_and_already_canonical_ancestor_target()
{
    struct EmptySlotOpener;
    impl ethrex_storage::api::FlatStateSlotOpener for EmptySlotOpener {
        fn open_slots(
            &self,
            _account_hash: H256,
        ) -> Result<
            Box<dyn Iterator<Item = Result<(H256, U256), ethrex_storage::error::StoreError>> + '_>,
            ethrex_storage::error::StoreError,
        > {
            Ok(Box::new(std::iter::empty()))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_full();
    let mut store = open_hybrid_store(dir.path());
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("init genesis");
    let chain = Blockchain::default_with_store(store.clone());
    let g_hdr = store.get_block_header(0).unwrap().expect("genesis hdr");
    let fee = Address::from_low_u64_be(0x9999);

    let b1 = build_valid_block(&chain, &store, &g_hdr, vec![], fee);
    chain.add_block_pipeline(b1.clone(), None).expect("exec b1");
    store
        .forkchoice_update(vec![(1, b1.hash())], 1, b1.hash(), Some(1), Some(1))
        .await
        .expect("fcu b1");

    let b2 = build_valid_block(&chain, &store, &b1.header, vec![], fee);
    chain.add_block_pipeline(b2.clone(), None).expect("exec b2");
    store
        .forkchoice_update(vec![(2, b2.hash())], 2, b2.hash(), Some(2), Some(2))
        .await
        .expect("fcu b2");
    store
        .checkpoint_inline_merkle_v2_through(b2.hash())
        .expect("seal durable checkpoint at b2");
    store.flush_all_cfs().expect("flush rocks at b2");

    // Pin a live reader on block 2's state (holding `Arc<EthrexStateStore>` / hard-linked inode).
    let pinned_trie = store
        .open_state_trie(b2.header.state_root)
        .expect("pin live reader on b2");

    // Stage and activate an already-canonical ancestor pivot targeting height 1 (`b1.hash()`),
    // while chain history canonical head remains at height 2 (`b2.hash()`).
    let staged_b1 = store
        .stage_inline_merkle_v2_pivot(
            1,
            b1.hash(),
            None,
            true,
            Box::new(std::iter::empty()),
            &EmptySlotOpener,
        )
        .expect("stage ancestor pivot 1");
    let _ = store
        .activate_staged_inline_merkle_v2_pivot(staged_b1)
        .expect("activate ancestor pivot 1");
    assert_eq!(
        store.inline_merkle_v2_head_block().map(|(n, h, _)| (n, h)),
        Some((1, b1.hash()))
    );
    assert!(dir.path().join("ethrexdb.pivot_manifest").exists());
    assert!(dir.path().join("ethrexdb.dat.prev").exists());

    // Roll back WHILE `pinned_trie` is still alive AND while block 1 is an already-canonical
    // ancestor in chain history!
    store.rollback_pending_pivot_installation().expect(
        "rollback must succeed instantaneously despite pinned reader and canonical ancestor",
    );
    assert_eq!(
        store.inline_merkle_v2_head_block().map(|(n, h, _)| (n, h)),
        Some((2, b2.hash())),
        "live EthrexDB must be restored to block 2"
    );
    assert!(!dir.path().join("ethrexdb.pivot_manifest").exists());
    assert!(!dir.path().join("ethrexdb.dat.prev").exists());
    drop(pinned_trie);
}

/// Exercises `#1c` pipelined `EarlyFlatStoragePipeline` streaming against a real loopback RLPx
/// snap/1 server WITH a live mid-overlap pivot refresh (`Pivot 1 -> Pivot 2`):
/// - Shared-root proxy contracts are deduplicated into a single wire request and fanned out.
/// - A contract whose storage changes across the pivot refresh has its old slots cleanly replaced
///   (no resurrection of deleted slots!) when re-verified under Pivot 2.
/// - Stale-pivot queued work is discarded on `update_pivot`, `touched_accounts` tracks every
///   written account, and final v6 bulk ingestion matches Pivot 2's exact `state_root`!
#[tokio::test]
async fn early_flat_storage_pipeline_streams_and_handles_mid_overlap_pivot_refresh() {
    use crate::sync::flat_staging::{
        SnapFlatStaging, VerifiedCodeSet, partition_accounts_by_shard,
    };
    use crate::sync::storage_ingest::EarlyFlatStoragePipeline;
    use ethrex_common::types::{Code, GenesisAccount};

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();

    let proxy_code = Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0x55, 0x00]);
    let mut proxy_storage = BTreeMap::new();
    for i in 1u64..=12 {
        proxy_storage.insert(U256::from(i), U256::from(1_000 + i));
    }

    let mut changing_p1 = BTreeMap::new();
    for i in 1u64..=10 {
        changing_p1.insert(U256::from(i), U256::from(500 + i));
    }

    let proxy1 = Address::from_low_u64_be(0x1101);
    let proxy2 = Address::from_low_u64_be(0x1102);
    let changing = Address::from_low_u64_be(0x1103);

    let mut p1_alloc = BTreeMap::new();
    for addr in [proxy1, proxy2] {
        p1_alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(100),
                nonce: 1,
                code: proxy_code.clone(),
                storage: proxy_storage.clone(),
            },
        );
    }
    p1_alloc.insert(
        changing,
        GenesisAccount {
            balance: U256::from(200),
            nonce: 1,
            code: proxy_code.clone(),
            storage: changing_p1.clone(),
        },
    );

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");

    let mut p1_block = genesis.get_block();
    p1_block.header.parent_hash = p1_block.hash();
    p1_block.header.number = 1;
    p1_block.header.timestamp = current_unix_time();
    p1_block.header.state_root = provider
        .setup_genesis_state_trie(p1_alloc)
        .await
        .expect("p1 trie");
    p1_block.header.hash = Default::default();
    let p1_hash = p1_block.hash();
    provider.add_block(p1_block.clone()).await.expect("add p1");
    provider
        .forkchoice_update(vec![(1, p1_hash)], 1, p1_hash, None, None)
        .await
        .expect("fcu p1");

    // Apply Pivot 2 as a trie layer on top of Pivot 1 so BOTH Pivot 1 and Pivot 2 state roots
    // remain simultaneously queryable on the loopback snap/1 server.
    let mut p2_storage_diff: std::collections::HashMap<_, _, _> = Default::default();
    p2_storage_diff.insert(H256::from_low_u64_be(1), U256::from(99_999));
    for i in 6u64..=10 {
        p2_storage_diff.insert(H256::from_low_u64_be(i), U256::zero());
    }
    let p2_update = ethrex_common::types::AccountUpdate {
        address: changing,
        removed: false,
        info: None,
        code: None,
        added_storage: p2_storage_diff,
        removed_storage: false,
    };
    let applied_p2 = provider
        .apply_account_updates_batch(p1_hash, &[p2_update])
        .expect("apply p2")
        .expect("p2 updates");
    let mut p2_block = genesis.get_block();
    p2_block.header.parent_hash = p1_hash;
    p2_block.header.number = 2;
    p2_block.header.timestamp = current_unix_time();
    p2_block.header.state_root = applied_p2.state_trie_hash;
    p2_block.header.hash = Default::default();
    let p2_hash = p2_block.hash();
    provider
        .store_block_updates(ethrex_storage::UpdateBatch {
            account_updates: applied_p2.state_updates,
            storage_updates: applied_p2.storage_updates,
            wiped_storages: applied_p2.wiped_storages,
            receipts: vec![(p2_hash, vec![])],
            blocks: vec![p2_block.clone()],
            code_updates: applied_p2.code_updates,
            commit_depth: None,
            wait_for_flush: false,
        })
        .expect("store p2 updates");
    provider
        .forkchoice_update(vec![(2, p2_hash)], 2, p2_hash, None, None)
        .await
        .expect("fcu p2");

    let server = p2p_context(41, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));

    let client_dir = dir.path().join("ethrexdb_early_client");
    let mut client_store = open_hybrid_store(&client_dir);
    client_store
        .add_initial_state(genesis.clone())
        .await
        .expect("client genesis");
    client_store
        .add_account_code(Code::from_bytecode(
            proxy_code.clone(),
            &ethrex_crypto::NativeCrypto,
        ))
        .await
        .expect("add code");

    let client_ctx = p2p_context(42, client_store.clone());
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer connect");

    let peers = PeerHandler::new(client_ctx.table.clone(), initiator);
    let staging =
        Arc::new(SnapFlatStaging::open_fresh(dir.path().join("early_stage")).expect("stage"));

    let p1_hash_acct = |addr: Address| keccak(addr.as_bytes());
    let st_p1 = |addr: Address| {
        provider
            .get_account_state_by_root_and_acc_hash(p1_block.header.state_root, p1_hash_acct(addr))
            .unwrap()
            .unwrap()
    };
    let st_p2 = |addr: Address| {
        provider
            .get_account_state_by_root_and_acc_hash(p2_block.header.state_root, p1_hash_acct(addr))
            .unwrap()
            .unwrap()
    };

    let early = EarlyFlatStoragePipeline::spawn(
        peers.clone(),
        p1_block.header.clone(),
        staging.clone(),
        Arc::new(tokio::sync::Semaphore::new(
            super::storage_ingest::STORAGE_RESPONSE_BUDGET_PERMITS,
        )),
    )
    .await;

    // Stream Pivot 1 contracts (including shared-root proxy1 & proxy2 + changing contract).
    early.try_enqueue(vec![
        (p1_hash_acct(proxy1), st_p1(proxy1).storage_root),
        (p1_hash_acct(proxy2), st_p1(proxy2).storage_root),
        (p1_hash_acct(changing), st_p1(changing).storage_root),
    ]);
    // Allow Pivot 1 batch to complete over loopback.
    tokio::time::sleep(Duration::from_millis(350)).await;

    // Live mid-overlap pivot refresh to Pivot 2!
    // Exercise P1-2 & P2-1: immediately update pivot, enqueue a stale epoch-0 batch (which MUST
    // be ignored), and enqueue the Pivot 2 changing contract under the new epoch.
    early.update_pivot(p2_block.header.clone());
    early.try_enqueue_for_epoch(
        0,
        vec![(p1_hash_acct(changing), st_p1(changing).storage_root)],
    );
    early.try_enqueue(vec![(p1_hash_acct(changing), st_p2(changing).storage_root)]);
    tokio::time::sleep(Duration::from_millis(350)).await;

    let early_out = early.finish().await.expect("early finish");
    server_handle.abort();

    assert_eq!(
        early_out.verified_roots.get(&p1_hash_acct(proxy1)),
        Some(st_p2(proxy1).storage_root),
        "proxy1 must be verified during early overlap"
    );
    assert_eq!(
        early_out.verified_roots.get(&p1_hash_acct(proxy2)),
        Some(st_p2(proxy2).storage_root),
        "shared-root proxy2 must be fanned out and verified during early overlap"
    );
    assert_eq!(
        early_out.verified_roots.get(&p1_hash_acct(changing)),
        Some(st_p2(changing).storage_root),
        "changing contract must be updated to Pivot 2 root after mid-overlap pivot refresh"
    );
    assert!(early_out.was_touched(&p1_hash_acct(proxy1)));
    assert!(early_out.was_touched(&p1_hash_acct(proxy2)));
    assert!(early_out.was_touched(&p1_hash_acct(changing)));

    // Write Pivot 2 accounts to flat staging and ingest directly into EthrexDB v6:
    // MUST reproduce EXACT Pivot 2 `state_root` (proving zero stale Pivot 1 slot resurrection!).
    let p2_accts = vec![
        (p1_hash_acct(proxy1), st_p2(proxy1)),
        (p1_hash_acct(proxy2), st_p2(proxy2)),
        (p1_hash_acct(changing), st_p2(changing)),
    ];
    for (shard, entries) in partition_accounts_by_shard(p2_accts)
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, entries)
            .expect("write accts");
    }

    let verified_codes = Arc::new(VerifiedCodeSet::new());
    let computed = staging
        .ingest_into_ethrexdb_v6_with_verified_codes(
            &client_store,
            2,
            p2_hash,
            p2_block.header.state_root,
            Some(verified_codes),
        )
        .expect("v6 ingest");
    assert_eq!(computed, p2_block.header.state_root);
    assert_eq!(
        client_store.verify_inline_merkle_v2().expect("verify v2"),
        Some(p2_block.header.state_root)
    );
}

/// Benchmarks direct flat-staging (v3 compact segments + fast `StagingSlotOpener` + zero-jumpdest
/// `has_account_code` + `io_uring` post-verify) into EthrexDB Format v6 across all 16 shards,
/// verifying:
/// 1. Exact state-root reconstruction & `verify_inline_merkle_v2` integrity across EOAs, small
///    contracts, and multi-run `>4,096`-slot mega-contracts (exercising Pass 1 / 2a / 2b!).
/// 2. Release-mode bytecode completeness (both success when all bytecodes exist AND fail-closed
///    rejection when a single contract bytecode is missing).
#[tokio::test]
async fn ethrexdb_v6_direct_flat_bulk_build_throughput_and_integrity_bench() {
    use crate::sync::flat_staging::{
        SnapFlatStaging, VerifiedCodeSet, partition_accounts_by_shard, shard_for_account,
    };
    use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
    use ethrex_common::types::{AccountState, Code};
    use ethrex_rlp::encode::RLPEncode;
    use ethrex_trie::Trie;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();
    let mut store = open_hybrid_store(&dir.path().join("ethrexdb_bench"));
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("init genesis");

    // Seed 64 distinct bytecodes in store (verifying zero-jumpdest `has_account_code` fast path).
    let mut code_hashes = Vec::with_capacity(64);
    for i in 0u64..64 {
        let mut raw = vec![0x60u8; 256];
        raw[..8].copy_from_slice(&i.to_be_bytes());
        let code = Code::from_bytecode(Bytes::from(raw), &ethrex_crypto::NativeCrypto);
        let h = code.hash;
        store.add_account_code(code).await.expect("add code");
        assert!(store.has_account_code(h).expect("has_account_code"));
        code_hashes.push(h);
    }

    let staging = SnapFlatStaging::open_fresh(dir.path().join("stage_bench")).expect("stage");

    // Populate across all 16 shards:
    // - 16,000 EOAs (1,000 per shard) -> tests O(1) `min_next_account` EOA skip!
    // - 320 medium contracts (20/shard × 100 slots = 32,000 slots)
    // - 16 large contracts (1/shard × 6,000 slots across 2 runs = 96,000 slots, >4,096 threshold
    //   forcing 3-pass Pass 1 -> Pass 2a -> Pass 2b rewinds on every shard!)
    let mut accounts_all: Vec<(H256, AccountState)> = Vec::with_capacity(16_336);
    let mut run1_by_shard: Vec<Vec<(H256, H256, U256)>> = vec![Vec::new(); 16];
    let mut run2_by_shard: Vec<Vec<(H256, H256, U256)>> = vec![Vec::new(); 16];

    for shard in 0u8..16 {
        // 1,000 EOAs per shard
        for i in 0u64..1_000 {
            let mut h = keccak((u64::from(shard) << 40 | i).to_be_bytes());
            h.0[0] = (shard << 4) | (h.0[0] & 0x0f);
            accounts_all.push((
                h,
                AccountState {
                    nonce: i,
                    balance: U256::from(i + 1),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                },
            ));
        }

        // 20 medium contracts per shard (100 slots each)
        for c in 0u64..20 {
            let mut h = keccak((0xAAu64 << 48 | (u64::from(shard) << 32) | c).to_be_bytes());
            h.0[0] = (shard << 4) | (h.0[0] & 0x0f);
            let mut trie = Trie::empty_in_memory();
            for s in 0u64..100 {
                let slot_h = keccak((c * 1_000 + s).to_be_bytes());
                let val = U256::from(s + 1);
                trie.insert(slot_h.0.to_vec(), val.encode_to_vec()).unwrap();
                run1_by_shard[shard as usize].push((h, slot_h, val));
            }
            let sroot = trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
            accounts_all.push((
                h,
                AccountState {
                    nonce: 1,
                    balance: U256::from(1_000),
                    storage_root: sroot,
                    code_hash: code_hashes[(c as usize) % code_hashes.len()],
                },
            ));
        }

        // 1 large >4,096-slot contract per shard split across 2 runs (6,000 slots total)
        let mut big_h = keccak((0xBBu64 << 48 | u64::from(shard)).to_be_bytes());
        big_h.0[0] = (shard << 4) | (big_h.0[0] & 0x0f);
        let mut trie = Trie::empty_in_memory();
        for s in 0u64..6_000 {
            let slot_h = keccak((0xCCu64 << 48 | (u64::from(shard) << 32) | s).to_be_bytes());
            let val = U256::from(s + 10);
            trie.insert(slot_h.0.to_vec(), val.encode_to_vec()).unwrap();
            if s % 2 == 0 {
                run1_by_shard[shard as usize].push((big_h, slot_h, val));
            } else {
                run2_by_shard[shard as usize].push((big_h, slot_h, val));
            }
        }
        let sroot = trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
        accounts_all.push((
            big_h,
            AccountState {
                nonce: 2,
                balance: U256::from(9_999),
                storage_root: sroot,
                code_hash: code_hashes[shard as usize],
            },
        ));
    }

    let write_t0 = std::time::Instant::now();
    for (shard, entries) in partition_accounts_by_shard(accounts_all.clone())
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, entries)
            .expect("write accts");
    }
    for shard in 0..16 {
        staging
            .write_storage_batch(shard, std::mem::take(&mut run1_by_shard[shard]))
            .expect("write run 1");
        staging
            .write_storage_batch(shard, std::mem::take(&mut run2_by_shard[shard]))
            .expect("write run 2");
    }
    let stage_write_ms = write_t0.elapsed().as_secs_f64() * 1000.0;
    let staging_bytes = staging.disk_usage_bytes();

    // Compute exact expected state root from flat staging.
    let (expected_root, _) = staging
        .build_account_hash_index(crate::sync::flat_staging::ACCOUNT_HASH_CACHE_DEPTH)
        .expect("compute expected root");

    // Pre-populate verified code set using full cryptographic + JUMPDEST integrity verification
    // (matching production `reconcile_required_flat_bytecodes`).
    let verified_codes = Arc::new(VerifiedCodeSet::new());
    for &ch in &code_hashes {
        assert!(
            store
                .verify_account_code_integrity(ch)
                .expect("verify code")
        );
        verified_codes.insert(ch);
    }

    let ingest_t0 = std::time::Instant::now();
    let computed = staging
        .ingest_into_ethrexdb_v6_with_verified_codes(
            &store,
            10,
            keccak(b"bench-block-10"),
            expected_root,
            Some(verified_codes),
        )
        .expect("v6 sharded parallel ingest");
    let ingest_secs = ingest_t0.elapsed().as_secs_f64().max(1e-6);
    assert_eq!(computed, expected_root);
    assert_eq!(
        store.verify_inline_merkle_v2().expect("verify v2"),
        Some(expected_root)
    );

    let total_entries = accounts_all.len() as f64 + 128_000.0;
    let staging_mb = staging_bytes as f64 / (1024.0 * 1024.0);
    let entries_per_sec = total_entries / ingest_secs;
    let read_mb_per_sec = staging_mb / ingest_secs;
    println!(
        "BENCH_V6_DIRECT_FLAT: entries={} staging_mb={:.2} stage_write_ms={:.1} ingest_ms={:.1} entries_per_sec={:.0} staging_read_mb_per_sec={:.1}",
        total_entries as u64,
        staging_mb,
        stage_write_ms,
        ingest_secs * 1000.0,
        entries_per_sec,
        read_mb_per_sec
    );

    // Soundness check: missing bytecode MUST fail closed before pivot activation!
    let missing_acct = keccak(b"missing-code-contract");
    staging
        .write_account_batch(
            shard_for_account(missing_acct),
            vec![(
                missing_acct,
                AccountState {
                    nonce: 1,
                    balance: U256::one(),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: keccak(b"nonexistent-bytecode"),
                },
            )],
        )
        .expect("write missing-code acct");
    let (bad_root, _) = staging
        .build_account_hash_index(crate::sync::flat_staging::ACCOUNT_HASH_CACHE_DEPTH)
        .expect("bad root");
    let err = staging
        .ingest_into_ethrexdb_v6(&store, 11, keccak(b"bench-block-11"), bad_root)
        .expect_err("missing bytecode must fail closed");
    assert!(
        err.to_string().contains("missing or corrupt bytecode"),
        "expected missing/corrupt bytecode error, got: {err}"
    );

    // P1-1 cryptographic + JUMPDEST integrity checks (end-to-end through v6 bulk ingest +
    // bitmap-backed reference store independent of `ETHREXDB_CODE_SLAB`):
    // 1. A persisted entry in `ACCOUNT_CODES` whose bytes hash to a different code_hash MUST fail
    //    either at write time (when `ETHREXDB_CODE_SLAB` enforces hash-keyed writes) OR during
    //    `verify_account_code_integrity` AND `ingest_into_ethrexdb_v6_with_verified_codes`.
    // Exercise bitmap-only code storage even when ETHREXDB_CODE_SLAB=1 is inherited.
    let bitmap_store = Store::new("", EngineType::InMemory).expect("open bitmap store");
    let wrong_hash = keccak(b"expected-hash-mismatch");
    let wrong_code = Code::from_bytecode(
        Bytes::from_static(&[0x60, 0x00, 0x00]),
        &ethrex_crypto::NativeCrypto,
    );
    bitmap_store
        .write_account_code_batch(vec![(wrong_hash, wrong_code.clone())])
        .await
        .expect("write mismatched code to bitmap store");
    assert!(
        !bitmap_store
            .verify_account_code_integrity(wrong_hash)
            .expect("verify bitmap integrity"),
        "mismatched bytecode hash in ACCOUNT_CODES must fail verify_account_code_integrity"
    );

    // On hybrid store: if CodeSlab is off, write succeeds and BOTH integrity check & v6 bulk
    // ingest must reject it; if CodeSlab is on, CodeSlab MUST fail specifically with a hash
    // mismatch error at write time (never silently swallowing unrelated write failures).
    let hybrid_uses_bitmap_codes = match store
        .write_account_code_batch(vec![(wrong_hash, wrong_code)])
        .await
    {
        Ok(()) => true,
        Err(err) => {
            let msg = err.to_string().to_lowercase();
            assert!(
                msg.contains("hash") || msg.contains("mismatch"),
                "expected CodeSlab hash-mismatch error, got unexpected error: {err}"
            );
            false
        }
    };
    if hybrid_uses_bitmap_codes {
        assert!(
            !store
                .verify_account_code_integrity(wrong_hash)
                .expect("verify hybrid integrity"),
            "mismatched bytecode hash in hybrid ACCOUNT_CODES must fail verify_account_code_integrity"
        );
        let bad_hash_acct = keccak(b"mismatched-hash-contract");
        let bad_hash_stage =
            SnapFlatStaging::open_fresh(dir.path().join("bad_hash_stage")).expect("open bad stage");
        bad_hash_stage
            .write_account_batch(
                shard_for_account(bad_hash_acct),
                vec![(
                    bad_hash_acct,
                    AccountState {
                        nonce: 1,
                        balance: U256::one(),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: wrong_hash,
                    },
                )],
            )
            .expect("write bad-hash acct");
        let (bad_hash_root, _) = bad_hash_stage
            .build_account_hash_index(crate::sync::flat_staging::ACCOUNT_HASH_CACHE_DEPTH)
            .expect("bad hash root");
        let err = bad_hash_stage
            .ingest_into_ethrexdb_v6_with_verified_codes(
                &store,
                12,
                keccak(b"bench-block-12"),
                bad_hash_root,
                Some(Arc::new(VerifiedCodeSet::new())),
            )
            .expect_err("mismatched bytecode hash must fail closed during v6 ingest");
        assert!(
            err.to_string().contains("missing or corrupt bytecode"),
            "expected missing/corrupt bytecode error, got: {err}"
        );
    }

    // 2. A persisted entry with a VALID keccak256(bytecode) == code_hash but a CORRUPT JUMPDEST
    //    bitmap MUST ALSO fail `verify_account_code_integrity` AND fail closed during v6 ingest!
    //    Test BOTH write-side cache invalidation (code + metadata) AND verification-side eviction
    //    independently on the bitmap-backed reference store!
    let valid_bytes = [0x5b, 0x60, 0x5b, 0x00]; // JUMPDEST at 0, PUSH1 0x5b (not a jumpdest at 2), STOP
    let valid_hash = keccak(valid_bytes);
    let corrupt_jumpdests: Arc<[u8]> = Arc::from([0xffu8]); // flips PUSH1 immediate bit into fake JUMPDEST
    let corrupt_jd_code = Code::from_parts_unchecked(valid_hash, &valid_bytes, corrupt_jumpdests);
    let repaired_code = Code::from_bytecode(
        Bytes::copy_from_slice(&valid_bytes),
        &ethrex_crypto::NativeCrypto,
    );

    // 2a. Write-side invalidation test (code + metadata caches) WITHOUT calling verify first:
    let wrong_len_bytes = [0x00u8; 7];
    let wrong_len_code =
        Code::from_bytecode_unchecked(Bytes::copy_from_slice(&wrong_len_bytes), valid_hash);
    bitmap_store
        .write_account_code_batch(vec![(valid_hash, wrong_len_code)])
        .await
        .expect("write wrong-len corrupt code");
    // Prime BOTH account_code_cache and code_metadata_cache with the corrupt entry (len=7).
    assert_eq!(
        bitmap_store
            .get_account_code(valid_hash)
            .expect("prime code cache")
            .expect("code exists")
            .len(),
        7
    );
    assert_eq!(
        bitmap_store
            .get_code_metadata(valid_hash)
            .expect("prime metadata cache")
            .expect("meta exists")
            .length,
        7
    );
    // Repair directly via `write_account_code_batch` (no prior verify call!) — MUST evict both caches!
    bitmap_store
        .write_account_code_batch(vec![(valid_hash, repaired_code.clone())])
        .await
        .expect("repair code directly");
    assert_eq!(
        bitmap_store
            .get_account_code(valid_hash)
            .expect("read repaired code")
            .expect("repaired code exists")
            .len(),
        valid_bytes.len(),
        "write_account_code_batch must invalidate stale account_code_cache"
    );
    assert_eq!(
        bitmap_store
            .get_code_metadata(valid_hash)
            .expect("read repaired metadata")
            .expect("repaired metadata exists")
            .length,
        valid_bytes.len() as u64,
        "write_account_code_batch must invalidate stale code_metadata_cache"
    );

    // 2b. Verification-side eviction test on corrupt JUMPDEST bitmap:
    bitmap_store
        .write_account_code_batch(vec![(valid_hash, corrupt_jd_code.clone())])
        .await
        .expect("write corrupt-jumpdest code to bitmap store");
    let cached_before = bitmap_store
        .get_account_code(valid_hash)
        .expect("prime corrupt jumpdest cache")
        .expect("code exists");
    assert!(
        cached_before.is_valid_jumpdest(2),
        "expected primed cache to initially reflect corrupt jumpdest"
    );
    assert!(
        !bitmap_store
            .verify_account_code_integrity(valid_hash)
            .expect("verify bitmap jumpdest integrity"),
        "corrupt JUMPDEST bitmap with valid code_hash must fail verify_account_code_integrity"
    );
    assert!(
        bitmap_store.peek_account_code(valid_hash).is_none(),
        "failed verify_account_code_integrity must evict corrupt entry from account_code_cache"
    );

    if hybrid_uses_bitmap_codes {
        store
            .write_account_code_batch(vec![(valid_hash, corrupt_jd_code)])
            .await
            .expect("write corrupt-jumpdest code");
        assert!(
            !store
                .verify_account_code_integrity(valid_hash)
                .expect("verify jumpdest integrity"),
            "corrupt JUMPDEST bitmap with valid code_hash must fail verify_account_code_integrity"
        );
        let bad_jd_acct = keccak(b"corrupt-jumpdest-contract");
        let bad_jd_stage = SnapFlatStaging::open_fresh(dir.path().join("bad_jd_stage"))
            .expect("open bad jd stage");
        bad_jd_stage
            .write_account_batch(
                shard_for_account(bad_jd_acct),
                vec![(
                    bad_jd_acct,
                    AccountState {
                        nonce: 1,
                        balance: U256::one(),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: valid_hash,
                    },
                )],
            )
            .expect("write bad-jd acct");
        let (bad_jd_root, _) = bad_jd_stage
            .build_account_hash_index(crate::sync::flat_staging::ACCOUNT_HASH_CACHE_DEPTH)
            .expect("bad jd root");
        let err = bad_jd_stage
            .ingest_into_ethrexdb_v6_with_verified_codes(
                &store,
                13,
                keccak(b"bench-block-13"),
                bad_jd_root,
                Some(Arc::new(VerifiedCodeSet::new())),
            )
            .expect_err("corrupt JUMPDEST bitmap must fail closed during v6 ingest");
        assert!(
            err.to_string().contains("missing or corrupt bytecode"),
            "expected missing/corrupt bytecode error for corrupt jumpdest, got: {err}"
        );
    }
}

/// Realistic Mainnet-mix 16-shard staging + Format v6 bulk-build throughput benchmark (~1.47M
/// entries across 160k EOAs, 32k contracts sharing 20k distinct 4 KiB bytecodes, and 16 multi-run
/// 40k-slot contracts across 16 runs/shard). Run with `--release -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "release throughput micro-benchmark"]
async fn bench_v6_direct_flat_16shard_realistic_mainnet_mix() {
    use crate::sync::flat_staging::{
        SnapFlatStaging, VerifiedCodeSet, partition_accounts_by_shard,
    };
    use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
    use ethrex_common::types::{AccountState, Code};
    use ethrex_rlp::encode::RLPEncode;
    use ethrex_trie::Trie;
    use rayon::prelude::*;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();
    let mut store = open_hybrid_store(&dir.path().join("ethrexdb_ab_bench"));
    store
        .add_initial_state(genesis)
        .await
        .expect("init genesis");

    // Seed 20,000 distinct 4 KiB EVM bytecodes (exceeds the legacy 16,384 per-worker cap so
    // `has_account_code` rocksdb existence checks + `VerifiedCodeSet` are genuinely exercised!).
    const NUM_CODES: usize = 20_000;
    let mut code_hashes = Vec::with_capacity(NUM_CODES);
    let mut code_batch = Vec::with_capacity(512);
    for i in 0..NUM_CODES {
        let mut raw = vec![0x5bu8; 4096]; // JUMPDEST-heavy bytecode exercises jumpdest cost if decoded
        raw[..8].copy_from_slice(&(i as u64).to_be_bytes());
        let code = Code::from_bytecode(Bytes::from(raw), &ethrex_crypto::NativeCrypto);
        code_hashes.push(code.hash);
        code_batch.push((code.hash, code));
        if code_batch.len() >= 512 {
            store
                .write_account_code_batch(std::mem::take(&mut code_batch))
                .await
                .expect("add code batch");
        }
    }
    if !code_batch.is_empty() {
        store
            .write_account_code_batch(code_batch)
            .await
            .expect("add code batch");
    }

    let staging =
        SnapFlatStaging::open_fresh(dir.path().join("stage_ab_bench")).expect("open stage");

    // Build shard data in parallel:
    // - 10,000 EOAs / shard (160,000 total)
    // - 2,000 medium contracts / shard (32,000 total, 20 slots each = 640,000 slots)
    // - 1 large 40,000-slot contract / shard split across 16 runs (640,000 slots, >4,096 threshold)
    type ShardBenchData = (Vec<(H256, AccountState)>, Vec<Vec<(H256, H256, U256)>>);
    let code_hashes_ref = &code_hashes;
    let shard_data: Vec<ShardBenchData> = (0u8..16)
        .into_par_iter()
        .map(|shard| {
            let mut accts = Vec::with_capacity(35_001);
            let mut runs: Vec<Vec<(H256, H256, U256)>> = vec![Vec::new(); 24];

            for i in 0u64..10_000 {
                let mut h = keccak((0x01u64 << 56 | (u64::from(shard) << 40) | i).to_be_bytes());
                h.0[0] = (shard << 4) | (h.0[0] & 0x0f);
                accts.push((
                    h,
                    AccountState {
                        nonce: i,
                        balance: U256::from(i + 1),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    },
                ));
            }

            for c in 0u64..25_000 {
                let mut h = keccak((0x02u64 << 56 | (u64::from(shard) << 40) | c).to_be_bytes());
                h.0[0] = (shard << 4) | (h.0[0] & 0x0f);
                let mut trie = Trie::empty_in_memory();
                let run_idx = (c as usize) % 24;
                for s in 0u64..2 {
                    let slot_h = keccak((c * 64 + s).to_be_bytes());
                    let val = U256::from(s + 1);
                    trie.insert(slot_h.0.to_vec(), val.encode_to_vec()).unwrap();
                    runs[run_idx].push((h, slot_h, val));
                }
                let sroot = trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
                let ch = code_hashes_ref[((shard as usize) * 2_000 + c as usize) % NUM_CODES];
                accts.push((
                    h,
                    AccountState {
                        nonce: 1,
                        balance: U256::from(1000),
                        storage_root: sroot,
                        code_hash: ch,
                    },
                ));
            }

            let mut big_h = keccak((0x03u64 << 56 | u64::from(shard)).to_be_bytes());
            big_h.0[0] = (shard << 4) | (big_h.0[0] & 0x0f);
            let mut trie = Trie::empty_in_memory();
            for s in 0u64..40_000 {
                let slot_h = keccak((0x04u64 << 56 | (u64::from(shard) << 40) | s).to_be_bytes());
                let val = U256::from(s + 100);
                trie.insert(slot_h.0.to_vec(), val.encode_to_vec()).unwrap();
                runs[(s as usize) % 24].push((big_h, slot_h, val));
            }
            let sroot = trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
            accts.push((
                big_h,
                AccountState {
                    nonce: 5,
                    balance: U256::from(99_999),
                    storage_root: sroot,
                    code_hash: code_hashes_ref[shard as usize],
                },
            ));
            (accts, runs)
        })
        .collect();

    let write_t0 = std::time::Instant::now();
    let total_accounts: usize = shard_data.iter().map(|(a, _)| a.len()).sum();
    let all_accts: Vec<(H256, AccountState)> = shard_data
        .iter()
        .flat_map(|(a, _)| a.iter().copied())
        .collect();
    for (shard, entries) in partition_accounts_by_shard(all_accts)
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, entries)
            .expect("write accts");
    }
    shard_data
        .into_par_iter()
        .enumerate()
        .for_each(|(shard, (_, runs))| {
            for run in runs {
                staging.write_storage_batch(shard, run).expect("write run");
            }
        });
    let stage_write_secs = write_t0.elapsed().as_secs_f64();
    let staging_bytes = staging.disk_usage_bytes();

    let (expected_root, _) = staging
        .build_account_hash_index(crate::sync::flat_staging::ACCOUNT_HASH_CACHE_DEPTH)
        .expect("expected root");

    // Time cold `has_account_code` verification + full 16-shard parallel v6 bulk build + verify.
    let ingest_t0 = std::time::Instant::now();
    let verified = Arc::new(VerifiedCodeSet::new());
    let computed = staging
        .ingest_into_ethrexdb_v6_with_verified_codes(
            &store,
            100,
            keccak(b"ab-bench-100"),
            expected_root,
            Some(verified),
        )
        .expect("v6 bulk build");
    let ingest_secs = ingest_t0.elapsed().as_secs_f64();
    assert_eq!(computed, expected_root);

    let total_entries = total_accounts as f64 + (16.0 * (25_000.0 * 2.0 + 40_000.0));
    let staging_mib = staging_bytes as f64 / (1024.0 * 1024.0);
    let db_bytes = std::fs::metadata(dir.path().join("ethrexdb_ab_bench/ethrexdb.dat"))
        .map(|m| m.len())
        .unwrap_or(0);
    let db_mib = db_bytes as f64 / (1024.0 * 1024.0);
    println!(
        "AB_BENCH_AFTER: entries={} staging_mib={:.2} db_mib={:.2} stage_write_s={:.3} stage_write_mib_s={:.1} ingest_s={:.3} entries_per_s={:.0} ingest_read_mib_s={:.1} ingest_out_mib_s={:.1}",
        total_entries as u64,
        staging_mib,
        db_mib,
        stage_write_secs,
        staging_mib / stage_write_secs.max(1e-6),
        ingest_secs,
        total_entries / ingest_secs.max(1e-6),
        staging_mib / ingest_secs.max(1e-6),
        db_mib / ingest_secs.max(1e-6),
    );
}

/// Phase 2.5 regression test: `StagingPendingStorageCursor` streams contracts directly from
/// 16-shard on-disk `SnapFlatStaging` with `accounts_with_storage_root` 100% EMPTY (0 bytes!),
/// reuses pre-verified `#1c` contracts without re-fetching, preserves `healed_accounts` for delta
/// healing, deduplicates shared proxy roots across the sliding window, and converges bit-identical
/// storage roots across all downloaded contracts.
#[tokio::test]
async fn disk_backed_cursor_sliding_window_with_empty_pending_map_converges_exact_roots() {
    use super::flat_staging::{SnapFlatStaging, partition_accounts_by_shard};
    use super::storage_ingest::{
        CleanEmptyScope, StagingPendingStorageCursor, StorageRangeDeferralMode,
        stream_storage_ranges_flat_with_cursor,
    };
    use crate::sync::AccountStorageRoots;
    use std::collections::HashMap;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();
    let mut alloc: BTreeMap<Address, GenesisAccount> = BTreeMap::new();

    // 1) 6 normal contracts (10 slots each)
    let mut normal_addrs = Vec::new();
    for i in 0u64..6 {
        let addr = Address::from_low_u64_be(0x7100 + i);
        normal_addrs.push(addr);
        let storage: BTreeMap<U256, U256> = (1u64..=10)
            .map(|s| (U256::from(s), U256::from(i * 100 + s)))
            .collect();
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(1000),
                nonce: 1,
                code: vec![0x60, 0x00].into(),
                storage,
            },
        );
    }

    // 2) 4 shared-root proxy contracts (identical 5 slots -> single wire fetch!)
    let mut proxy_addrs = Vec::new();
    let shared_slots: BTreeMap<U256, U256> = (1u64..=5)
        .map(|s| (U256::from(s), U256::from(777 + s)))
        .collect();
    for i in 0u64..4 {
        let addr = Address::from_low_u64_be(0x7200 + i);
        proxy_addrs.push(addr);
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(500),
                nonce: 1,
                code: vec![0x60, 0x01].into(),
                storage: shared_slots.clone(),
            },
        );
    }

    // 3) 2 pre-verified `#1c` contracts (8 slots each) + 1 delta-heal contract + 3 EOAs.
    let early_a = Address::from_low_u64_be(0x7301);
    let early_b = Address::from_low_u64_be(0x7302);
    let delta_addr = Address::from_low_u64_be(0x7303);
    for (idx, addr) in [early_a, early_b, delta_addr].into_iter().enumerate() {
        let storage: BTreeMap<U256, U256> = (1u64..=8)
            .map(|s| (U256::from(s), U256::from(9000 + idx as u64 * 50 + s)))
            .collect();
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(2000),
                nonce: 2,
                code: vec![0x60, 0x02].into(),
                storage,
            },
        );
    }
    for i in 0u64..3 {
        let addr = Address::from_low_u64_be(0x7400 + i);
        alloc.insert(
            addr,
            GenesisAccount {
                balance: U256::from(100),
                nonce: 1,
                code: Bytes::new(),
                storage: BTreeMap::new(),
            },
        );
    }

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    pivot.header.timestamp = current_unix_time();
    pivot.header.state_root = provider
        .setup_genesis_state_trie(alloc.clone())
        .await
        .expect("seed state");
    pivot.header.hash = Default::default();
    let pivot_hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("add pivot");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("fcu");

    let staging = Arc::new(
        SnapFlatStaging::open_fresh(dir.path().join("cursor_staging")).expect("open staging"),
    );
    let mut all_accts = Vec::new();
    let mut roots = AccountStorageRoots::default();
    let mut expected_bulk_roots = HashMap::new();

    for addr in alloc.keys() {
        let acct_hash = keccak(addr.as_bytes());
        let state = provider
            .get_account_state_by_root_and_acc_hash(pivot.header.state_root, acct_hash)
            .expect("get state")
            .expect("present");
        all_accts.push((acct_hash, state));
        if *addr == early_a || *addr == early_b {
            roots.record_verified_storage_root(acct_hash, state.storage_root);
        } else if *addr == delta_addr {
            roots.healed_accounts.insert(acct_hash);
        } else if state.storage_root != *EMPTY_TRIE_HASH {
            expected_bulk_roots.insert(acct_hash, state.storage_root);
        }
    }
    for (shard, entries) in partition_accounts_by_shard(all_accts)
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, entries)
            .expect("write staged accounts");
    }

    // `accounts_with_storage_root` is strictly EMPTY (0 bytes in-memory pending map!).
    assert!(roots.accounts_with_storage_root.is_empty());

    let mut client_store = open_hybrid_store(&dir.path().join("cursor_client"));
    client_store
        .add_initial_state(genesis)
        .await
        .expect("client genesis");
    let server = p2p_context(71, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));

    let client_ctx = p2p_context(72, client_store);
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect");

    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
    let mut disk_cursor = StagingPendingStorageCursor::new();

    let stats = stream_storage_ranges_flat_with_cursor(
        &mut peers,
        &mut roots,
        Some(&mut disk_cursor),
        &pivot.header,
        &staging,
        StorageRangeDeferralMode::StrictFreshRoots,
        false,
        CleanEmptyScope::All,
    )
    .await
    .expect("sliding window cursor storage download");

    assert!(
        disk_cursor.is_exhausted(),
        "cursor must finish all 16 shards"
    );
    assert!(roots.accounts_with_storage_root.is_empty());
    assert_eq!(
        stats.accounts_reused, 2,
        "must reuse both pre-verified #1c contracts"
    );
    assert_eq!(
        stats.accounts_completed, 10,
        "must complete 6 normal + 4 shared-root proxy contracts"
    );
    assert_eq!(
        stats.slots_downloaded,
        6 * 10 + 5,
        "must download 60 normal slots + only 5 unique slots for all 4 shared-root proxies"
    );
    assert!(
        roots
            .healed_accounts
            .contains(&keccak(delta_addr.as_bytes())),
        "delta-heal candidate must remain untouched in healed_accounts"
    );

    // Every downloaded contract must be recorded verified AND hash on disk to its exact root!
    for (acct_hash, expected_root) in expected_bulk_roots {
        assert_eq!(
            roots.verified_storage_roots.get(&acct_hash),
            Some(expected_root)
        );
        let (computed_root, _) = staging
            .build_storage_hash_index(acct_hash, 2)
            .expect("storage hash index");
        assert_eq!(computed_root, expected_root);
    }

    server_handle.abort();
}

/// Phase 2.5 P1-1 regression test: three consecutive pivots P0 -> P1 -> P2!
/// 1. At P0, contract A completes in a single full-range response (entering `verified_storage_roots`
///    WITHOUT entering `storage_touched_accounts`).
/// 2. At P1, a storage slot is deleted and state healing invalidates A (`mark_account_storage_changed`),
///    then P1 reconciliation drains `invalidated_verified_accounts` while A remains in `healed_accounts`.
/// 3. At P2, A's storage mutates again and is downloaded via multi-interval partial ranges under
///    `CleanEmptyScope::All`. `persisted_storage_accounts` MUST permanently block clean-empty
///    promotion so the deleted P0 slot cannot survive as falsely verified; delta healing removes the
///    deleted slot, converges exact P2 storage root, and survives checkpoint commit + reopen!
#[tokio::test]
async fn three_pivot_p0_single_p1_delete_p2_multi_interval_blocks_clean_empty_and_preserves_exact_root()
 {
    use super::flat_healing::{FlatHealingTimings, FlatStorageHealOutcome, heal_flat_storage};
    use super::flat_staging::{SnapFlatStaging, shard_for_account};
    use super::storage_ingest::{
        CleanEmptyScope, StorageRangeDeferralMode, stream_storage_ranges_flat,
    };
    use crate::sync::AccountStorageRoots;
    use std::collections::HashSet;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();
    let staging_dir = dir.path().join("flat_staging");
    let staging = Arc::new(SnapFlatStaging::open_fresh(staging_dir.clone()).expect("open staging"));

    let contract_addr = Address::from_low_u64_be(0x4242_0001);
    let contract_hash = keccak(contract_addr.as_bytes());
    let deleted_slot_key = U256::from(777);
    let deleted_slot_hash = keccak(deleted_slot_key.to_big_endian());

    // Pivot P0: 3 slots including `deleted_slot_key`.
    let mut alloc_p0: BTreeMap<Address, GenesisAccount> = BTreeMap::new();
    let mut storage_p0: BTreeMap<U256, U256> = BTreeMap::new();
    storage_p0.insert(U256::from(1), U256::from(11));
    storage_p0.insert(deleted_slot_key, U256::from(0xdead_beefu64));
    storage_p0.insert(U256::from(2), U256::from(22));
    alloc_p0.insert(
        contract_addr,
        GenesisAccount {
            nonce: 1,
            balance: U256::zero(),
            code: Bytes::from_static(&[0x60, 0x00]),
            storage: storage_p0,
        },
    );
    let mut provider_p0 = Store::new("", EngineType::InMemory).expect("p0 store");
    provider_p0
        .add_initial_state(genesis.clone())
        .await
        .expect("p0 genesis");
    let mut pivot_p0 = genesis.get_block();
    pivot_p0.header.parent_hash = pivot_p0.hash();
    pivot_p0.header.number = 1;
    pivot_p0.header.timestamp = current_unix_time();
    pivot_p0.header.state_root = provider_p0
        .setup_genesis_state_trie(alloc_p0)
        .await
        .expect("p0 seed");
    pivot_p0.header.hash = Default::default();
    let pivot_p0_hash = pivot_p0.hash();
    provider_p0
        .add_block(pivot_p0.clone())
        .await
        .expect("add p0");
    provider_p0
        .forkchoice_update(vec![(1, pivot_p0_hash)], 1, pivot_p0_hash, None, None)
        .await
        .expect("fcu p0");

    let acct_p0 = provider_p0
        .get_account_state_by_root_and_acc_hash(pivot_p0.header.state_root, contract_hash)
        .expect("read p0")
        .expect("p0 present");
    staging
        .write_account_batch(
            shard_for_account(contract_hash),
            vec![(contract_hash, acct_p0)],
        )
        .expect("stage p0 acct");
    staging.flush_all_overlays().expect("flush p0");

    let server_p0 = p2p_context(92, provider_p0.clone());
    server_p0.blockchain.set_synced();
    let server_p0_node = server_p0.local_node.clone();
    let server_p0_handle = tokio::spawn(serve_p2p_requests(server_p0));
    let mut client_store_p0 = open_hybrid_store(&dir.path().join("client_p0"));
    client_store_p0
        .add_initial_state(genesis.clone())
        .await
        .expect("client p0 genesis");
    let client_p0 = p2p_context(93, client_store_p0);
    client_p0.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator_p0 = RLPxInitiator::spawn(client_p0.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator_p0.initiate(server_p0_node).expect("dial p0");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_p0.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect p0");
    let mut peers = PeerHandler::new(client_p0.table.clone(), initiator_p0);

    let mut roots = AccountStorageRoots::default();
    roots
        .verified_storage_roots
        .set_spill_dir(staging.verified_roots_spill_dir());
    roots
        .accounts_with_storage_root
        .insert(contract_hash, (Some(acct_p0.storage_root), Vec::new()));

    // 1. P0 single-response complete bulk download -> enters `verified_storage_roots` cleanly.
    let stats_p0 = stream_storage_ranges_flat(
        &mut peers,
        &mut roots,
        &pivot_p0.header,
        &staging,
        StorageRangeDeferralMode::FreshRootsInitialBulk,
        false,
        CleanEmptyScope::All,
    )
    .await
    .expect("p0 bulk storage");
    assert_eq!(stats_p0.accounts_completed, 1);
    assert!(
        stats_p0.touched_accounts.is_empty(),
        "single-response complete download does not enter stats.touched_accounts"
    );
    assert_eq!(
        roots.verified_storage_roots.get(&contract_hash),
        Some(acct_p0.storage_root)
    );
    server_p0_handle.abort();

    // 2. Pivot P1: `deleted_slot_key` is deleted! Simulate state healing invalidating A so
    //    `delta_heal_eligible` and `persisted_storage` flags persist across P1 -> P2!
    let p1_root = keccak(b"pivot-p1-root");
    roots.mark_account_storage_changed(contract_hash, p1_root);
    assert!(roots.is_delta_heal_eligible(&contract_hash));
    assert!(roots.is_persisted_storage(&contract_hash));
    assert!(!roots.verified_storage_roots.contains_key(&contract_hash));

    // P1-6 check: unchanged `storage_root` (e.g. balance/nonce change) preserves partial intervals.
    let probe_acct = keccak(b"probe-unchanged-root");
    let probe_root = keccak(b"probe-root");
    roots.accounts_with_storage_root.insert(
        probe_acct,
        (
            Some(probe_root),
            vec![(H256::zero(), H256::repeat_byte(0x7f))],
        ),
    );
    roots.mark_account_storage_changed(probe_acct, probe_root);
    assert_eq!(
        roots
            .accounts_with_storage_root
            .get(&probe_acct)
            .map(|(_, ivs)| ivs.len()),
        Some(1),
        "unchanged storage_root MUST preserve valid partial intervals"
    );
    roots.accounts_with_storage_root.remove(&probe_acct);

    // 3. Pivot P2: `deleted_slot_key` stays deleted, and contract grows to 9,500 full-32B slots
    //    (~646 KiB RLP > 512 KiB `DEFAULT_ADAPTIVE_RESPONSE_BYTES`) so a genuine ZERO-START
    //    bulk download (`intervals = Vec::new()`, `started_from_zero == true`) naturally splits
    //    into multiple partial intervals under `CleanEmptyScope::All`!
    const P2_MULTI_INTERVAL_SLOTS: u64 = 9_500;
    let mut alloc_p2: BTreeMap<Address, GenesisAccount> = BTreeMap::new();
    let mut storage_p2: BTreeMap<U256, U256> = BTreeMap::new();
    for i in 1u64..=P2_MULTI_INTERVAL_SLOTS {
        if U256::from(i) == deleted_slot_key {
            continue;
        }
        let val = U256::from_big_endian(&keccak((0x50_0000u64 + i).to_be_bytes()).0);
        storage_p2.insert(U256::from(i), val);
    }
    alloc_p2.insert(
        contract_addr,
        GenesisAccount {
            nonce: 2,
            balance: U256::zero(),
            code: Bytes::from_static(&[0x60, 0x00]),
            storage: storage_p2,
        },
    );
    let mut provider_p2 = Store::new("", EngineType::InMemory).expect("p2 store");
    provider_p2
        .add_initial_state(genesis.clone())
        .await
        .expect("p2 genesis");
    let mut pivot_p2 = genesis.get_block();
    pivot_p2.header.parent_hash = pivot_p2.hash();
    pivot_p2.header.number = 2;
    pivot_p2.header.timestamp = current_unix_time();
    pivot_p2.header.state_root = provider_p2
        .setup_genesis_state_trie(alloc_p2)
        .await
        .expect("p2 seed");
    pivot_p2.header.hash = Default::default();
    let pivot_p2_hash = pivot_p2.hash();
    provider_p2
        .add_block(pivot_p2.clone())
        .await
        .expect("add p2");
    provider_p2
        .forkchoice_update(vec![(2, pivot_p2_hash)], 2, pivot_p2_hash, None, None)
        .await
        .expect("fcu p2");

    let acct_p2 = provider_p2
        .get_account_state_by_root_and_acc_hash(pivot_p2.header.state_root, contract_hash)
        .expect("read p2")
        .expect("p2 present");
    staging
        .write_account_batch(
            shard_for_account(contract_hash),
            vec![(contract_hash, acct_p2)],
        )
        .expect("stage p2 acct");
    staging.flush_all_overlays().expect("flush p2");

    let server_p2 = p2p_context(94, provider_p2.clone());
    server_p2.blockchain.set_synced();
    let server_p2_node = server_p2.local_node.clone();
    let server_p2_handle = tokio::spawn(serve_p2p_requests(server_p2));
    let mut client_store_p2 = open_hybrid_store(&dir.path().join("client_p2"));
    client_store_p2
        .add_initial_state(genesis.clone())
        .await
        .expect("client p2 genesis");
    let client_p2 = p2p_context(95, client_store_p2);
    client_p2.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator_p2 = RLPxInitiator::spawn(client_p2.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator_p2.initiate(server_p2_node).expect("dial p2");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_p2.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect p2");
    let mut peers_p2 = PeerHandler::new(client_p2.table.clone(), initiator_p2);

    // Start from ZERO (`intervals = Vec::new()`, `started_from_zero == true`) under
    // `CleanEmptyScope::All`! Because 9,500 slots exceed the 512 KiB soft limit, the download
    // naturally splits into multiple partial intervals; ONLY our `persisted_storage` provenance
    // guard stops clean-empty promotion (proving P1-1 + P2-9)!
    roots.healed_accounts.remove(&contract_hash);
    roots
        .accounts_with_storage_root
        .insert(contract_hash, (Some(acct_p2.storage_root), Vec::new()));
    let stats_p2 = stream_storage_ranges_flat(
        &mut peers_p2,
        &mut roots,
        &pivot_p2.header,
        &staging,
        StorageRangeDeferralMode::FreshRootsInitialBulk,
        true,
        CleanEmptyScope::All,
    )
    .await
    .expect("p2 multi-interval bulk");

    assert_eq!(
        stats_p2.clean_multi_interval_verified, 0,
        "previously persisted contract MUST NOT be clean-empty promoted on zero-start multi-interval split"
    );
    assert!(
        roots.healed_accounts.contains(&contract_hash),
        "previously persisted contract MUST stay in healed_accounts after zero-start multi-interval split"
    );
    assert!(
        roots.is_delta_heal_eligible(&contract_hash),
        "P1-5: completed dirty multi-interval contract must be marked delta_heal_eligible across subsequent pivots"
    );
    assert!(
        !roots.verified_storage_roots.contains_key(&contract_hash),
        "previously persisted contract MUST NOT be falsely marked verified while P0 deleted slot remains"
    );
    // Confirm the stale deleted slot is indeed still in staging before delta healing runs!
    let slots_before_heal = staging
        .scan_slots_range(contract_hash, H256::zero(), H256::repeat_byte(0xff))
        .expect("scan before heal");
    assert!(
        slots_before_heal
            .iter()
            .any(|(k, _)| *k == deleted_slot_hash),
        "stale P0 slot must still be present before delta healing"
    );

    // Delta healing catches and tombstones the deleted P0 slot, converging exact P2 root!
    let mut start_group = 0usize;
    let mut leafs_healed = 0u64;
    let mut timings = FlatHealingTimings::default();
    let heal_out = heal_flat_storage(
        pivot_p2.header.state_root,
        &staging,
        &mut roots,
        &HashSet::new(),
        &mut start_group,
        &mut peers_p2,
        current_unix_time() + 60,
        &mut leafs_healed,
        &mut timings,
    )
    .await
    .expect("p2 delta heal");
    assert_eq!(heal_out, FlatStorageHealOutcome::Complete);
    assert!(roots.healed_accounts.is_empty());
    assert_eq!(
        roots.verified_storage_roots.get(&contract_hash),
        Some(acct_p2.storage_root)
    );
    // P1-6: Durable verification retires `FLAG_PERSISTED_STORAGE` so auxiliary flags never grow
    // with the cumulative 30M verified population!
    assert!(!roots.is_persisted_storage(&contract_hash));
    assert_eq!(roots.persisted_storage_count, 0);
    let (computed_root, _) = staging
        .build_storage_hash_index(contract_hash, 2)
        .expect("p2 storage hash index");
    assert_eq!(computed_root, acct_p2.storage_root);

    // Commit manifest and reopen staging: verify exact storage equivalence & verified_storage_roots!
    let genesis_hash = genesis.get_block().hash();
    staging
        .commit_manifest(
            genesis_hash,
            true,
            pivot_p2.header.number,
            pivot_p2.header.hash(),
            pivot_p2.header.state_root,
            &roots.verified_storage_roots,
        )
        .expect("commit p2 manifest");
    drop(roots);
    drop(staging);

    let (reopened_staging, resumed_progress) =
        SnapFlatStaging::open_or_resume(staging_dir, genesis_hash).expect("reopen staging");
    let progress = resumed_progress.expect("manifest restored");
    assert_eq!(
        progress.verified_storage_roots.get(&contract_hash),
        Some(acct_p2.storage_root)
    );
    let (reopened_root, _) = reopened_staging
        .build_storage_hash_index(contract_hash, 2)
        .expect("reopened hash index");
    assert_eq!(reopened_root, acct_p2.storage_root);
    let slots_after = reopened_staging
        .scan_slots_range(contract_hash, H256::zero(), H256::repeat_byte(0xff))
        .expect("scan after reopen");
    assert!(
        !slots_after.iter().any(|(k, _)| *k == deleted_slot_hash),
        "deleted P0 slot MUST NOT resurrect after checkpoint reopen"
    );

    server_p2_handle.abort();
}

#[tokio::test]
async fn streaming_v6_bulk_coordinator_overlaps_rebuilds_dirty_shard_and_verifies_root() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SHARD_COUNT, SnapFlatStaging, StreamingV6BulkCoordinator,
        partition_accounts_by_shard, shard_for_account,
    };
    use crate::sync::snap_cycle_barrier;

    let dir = tempfile::tempdir().expect("tempdir");
    let store_dir = dir.path().join("ethrexdb_stream_v6");
    let store = Store::new(&store_dir, EngineType::EthrexDbPureRust).expect("open EthrexDB store");
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open"));

    let code_bytes = ethrex_common::Bytes::from_static(&[0x60, 0x2a, 0x60, 0x00, 0x52]);
    let code = ethrex_common::types::Code::from_bytecode(code_bytes, &ethrex_crypto::NativeCrypto);
    let code_hash = code.hash;
    store
        .write_account_code_batch(vec![(code_hash, code)])
        .await
        .expect("write code");

    // Seed contracts across all 16 top-nibble shards (32 byte-shards).
    let mut accounts = Vec::new();
    let mut dirty_acct = H256::zero();
    let mut dirty_slot = H256::zero();
    for top in 0u8..16 {
        for sub in [0x0u8, 0x7u8] {
            let mut key_bytes = [0u8; 32];
            key_bytes[0] = (top << 4) | sub;
            key_bytes[31] = 0x55;
            let acct_hash = H256::from(key_bytes);
            let slot_hash = keccak(key_bytes);
            let slot_val = U256::from(u64::from(top) * 100 + u64::from(sub) + 1);
            if top == 0 && sub == 0 {
                dirty_acct = acct_hash;
                dirty_slot = slot_hash;
            }
            staging
                .write_storage_batch(usize::from(top), vec![(acct_hash, slot_hash, slot_val)])
                .expect("write slot");
            let mut st_trie = ethrex_trie::Trie::new_temp();
            st_trie
                .insert(
                    slot_hash.as_bytes().to_vec(),
                    ethrex_rlp::encode::RLPEncode::encode_to_vec(&slot_val),
                )
                .expect("insert slot");
            let storage_root = st_trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
            accounts.push((
                acct_hash,
                AccountState {
                    nonce: u64::from(top) + 1,
                    balance: U256::from(10_000 + u64::from(top)),
                    storage_root,
                    code_hash,
                },
            ));
        }
    }
    for (shard, batch) in partition_accounts_by_shard(accounts)
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, batch)
            .expect("write accounts");
    }

    let (initial_root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("initial root");
    let cycle_guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord = StreamingV6BulkCoordinator::try_open(
        store.clone(),
        staging.clone(),
        initial_root,
        cycle_guard,
    )
    .expect("try_open")
    .expect("EthrexDB store returns Some");

    // Submit Waves 0..2 (top shards 0..12) concurrently in the background.
    for top in 0..12 {
        let base = u8::try_from(top * 16).unwrap();
        let bytes: Vec<u8> = (0u8..16).map(|off| base + off).collect();
        let _ = coord.submit_quiescent_byte_shards(top, bytes);
    }
    if coord.is_background_active() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while coord.pre_built_count() < 192 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            coord.pre_built_count() > 0,
            "background workers must pre-build quiescent byte-shards concurrently"
        );
    }
    coord
        .pause_bg_workers_async()
        .await
        .expect("pause bg workers");

    // Mutate `dirty_acct` in byte-shard 0x00 (already pre-built!) as healing would do!
    let new_slot_val = U256::from(888_888u64);
    let gen_before = staging.byte_shard_gen(0x00);
    staging
        .upsert_slot(dirty_acct, dirty_slot, new_slot_val)
        .expect("upsert dirty slot");
    let mut st_trie = ethrex_trie::Trie::new_temp();
    st_trie
        .insert(
            dirty_slot.as_bytes().to_vec(),
            ethrex_rlp::encode::RLPEncode::encode_to_vec(&new_slot_val),
        )
        .expect("insert updated slot");
    let updated_storage_root = st_trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
    let updated_acct = AccountState {
        nonce: 99,
        balance: U256::from(999_999u64),
        storage_root: updated_storage_root,
        code_hash,
    };
    staging
        .upsert_account(dirty_acct, updated_acct)
        .expect("upsert dirty account");
    assert!(
        staging.byte_shard_gen(0x00) > gen_before,
        "mutation must bump byte_shard_gen[0x00]"
    );

    let (expected_root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("updated root");
    assert_ne!(expected_root, initial_root);

    // Verify in-place dirty-shard rebuild (reset_session == false, pre_built > 0, dirty_rebuilt == 1):
    // pre-compute `final_root`, open a coordinator targeting `final_root` while staging still holds
    // pre-heal state, pre-build top shard 0 (`0x00..=0x0f`), then mutate ONLY byte-shard `0x07`
    // to reach `final_root` so `0x00..=0x06` + `0x08..=0x0f` remain clean pre-built while `0x07`
    // is detected via `byte_shard_gen` and rebuilt in-place!
    let mut key_07 = [0u8; 32];
    key_07[0] = 0x07;
    key_07[31] = 0x55;
    let acct_07 = H256::from(key_07);
    let old_state_07 = staging
        .get_account(acct_07)
        .expect("get 0x07")
        .expect("exists");
    let mut state_07 = old_state_07;
    state_07.nonce += 10;
    staging
        .upsert_account(acct_07, state_07)
        .expect("compute final_root with mutated 0x07");
    let (final_root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("final root");
    // Revert 0x07 back to pre-heal state before pre-building shard 0 in background.
    staging
        .upsert_account(acct_07, old_state_07)
        .expect("restore pre-heal 0x07");

    let cycle_guard2 = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord_same_pivot = StreamingV6BulkCoordinator::try_open(
        store.clone(),
        staging.clone(),
        final_root,
        cycle_guard2,
    )
    .expect("try_open 2")
    .expect("Some");
    let bg_active = coord_same_pivot.is_background_active();
    let submitted = coord_same_pivot.submit_quiescent_byte_shards(0, (0u8..16).collect());
    assert_eq!(submitted, bg_active);
    if bg_active {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while coord_same_pivot.pre_built_count() < 16 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            coord_same_pivot.pre_built_count(),
            16,
            "all 16 byte-shards of top shard 0 must be pre-built before mutation"
        );
    }
    coord_same_pivot
        .pause_bg_workers_async()
        .await
        .expect("pause bg workers 2");

    // Exercise same-pivot resume (P2-1): resume background workers and submit top shard 1!
    if bg_active {
        let resume_guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
        coord_same_pivot
            .resume_bg_workers_async(resume_guard)
            .await
            .expect("resume bg workers");
        assert!(coord_same_pivot.is_background_active());
        assert!(coord_same_pivot.submit_quiescent_byte_shards(1, (16u8..32).collect()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while coord_same_pivot.pre_built_count() < 32 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(coord_same_pivot.pre_built_count(), 32);
        coord_same_pivot
            .pause_bg_workers_async()
            .await
            .expect("pause resumed bg workers");
    }

    // Now apply the healing mutation to byte-shard 0x07 (keeping 0x00..0x06, 0x08..0x1f clean!).
    let gen_07_before = staging.byte_shard_gen(0x07);
    staging
        .upsert_account(acct_07, state_07)
        .expect("apply heal mutation to 0x07");
    assert!(staging.byte_shard_gen(0x07) > gen_07_before);

    // Abort the first coordinator cleanly first so no stray staging files exist.
    coord.abort_async().await.expect("healthy staging");

    let (staged, stats) = tokio::task::spawn_blocking(move || {
        coord_same_pivot.finish_with_stats(100, keccak(b"stream-v6-block-100"), final_root, None)
    })
    .await
    .expect("join finish")
    .expect("finish streaming v6");
    if bg_active {
        assert!(
            !stats.reset_session,
            "single dirty shard must rebuild in-place"
        );
        assert_eq!(stats.pre_built_shards, 31);
        assert_eq!(stats.dirty_rebuilt_shards, 1);
        assert_eq!(stats.burst_shards, 256 - 31);
    }
    assert_eq!(staged.computed_root(), final_root);
    let activated = store
        .activate_staged_inline_merkle_v2_pivot(staged)
        .expect("activate");
    assert_eq!(activated, final_root);
    assert_eq!(shard_for_account(dirty_acct), 0);
    assert_eq!(SHARD_COUNT, 16);

    // Cryptographically verify full on-disk EthrexDB v6 state + read back mutated accounts!
    assert_eq!(
        store.verify_inline_merkle_v2().expect("verify v2"),
        Some(final_root)
    );
    let state_trie = store.open_state_trie(final_root).expect("open_state_trie");
    let got_dirty: AccountState = ethrex_rlp::decode::RLPDecode::decode(
        &state_trie
            .get(dirty_acct.as_bytes())
            .expect("get dirty")
            .expect("dirty present"),
    )
    .expect("decode dirty");
    assert_eq!(got_dirty, updated_acct);
    let got_07: AccountState = ethrex_rlp::decode::RLPDecode::decode(
        &state_trie
            .get(acct_07.as_bytes())
            .expect("get 0x07")
            .expect("0x07 present"),
    )
    .expect("decode 0x07");
    assert_eq!(got_07, state_07);
}

/// A giant contract that was downloaded in part and cleared leaves its slots and their tombstones in
/// staging. The database must be built from what was downloaded afterwards, whether the shard was
/// merged meanwhile or not, and also after a restart that allows fewer runs.
#[tokio::test]
async fn cleared_slots_left_in_staging_do_not_reach_the_database() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, StreamingV6BulkCoordinator,
    };

    const OLD_SLOTS: u64 = 260_000;
    let giant = H256::repeat_byte(0x11);
    let other = H256::repeat_byte(0x12);
    let slot = |i: u64| keccak(i.to_be_bytes());
    // Some slots of the first download are there again, with other values, and some are not.
    let new_slots: BTreeMap<H256, U256> = (OLD_SLOTS - 3_000..OLD_SLOTS + 3_000)
        .map(|i| (slot(i), U256::from(i + 7)))
        .collect();
    let mut trie = ethrex_trie::Trie::new_temp();
    for (slot, value) in &new_slots {
        let value = ethrex_rlp::encode::RLPEncode::encode_to_vec(value);
        trie.insert(slot.as_bytes().to_vec(), value).unwrap();
    }
    let account = AccountState {
        nonce: 1,
        balance: U256::one(),
        storage_root: trie.hash_no_commit(&ethrex_crypto::NativeCrypto),
        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
    };

    // At most `merge_to` runs are left, so that merges include the old slots and their tombstones,
    // with and without older runs below them.
    for (writes, restart, merge_to) in [
        (0, false, 256),
        (300, false, 256),
        (150, true, 256),
        (20, false, 3),
        (20, false, 2),
        (20, false, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("staging");
        let mut staging = SnapFlatStaging::open_fresh(path.clone()).unwrap();
        staging.storage_run_limit = 256;
        staging
            .write_account_batch(1, vec![(giant, account), (other, account)])
            .unwrap();
        for half in [0..OLD_SLOTS / 2, OLD_SLOTS / 2..OLD_SLOTS] {
            let slots = half.map(|i| (giant, slot(i), U256::one()));
            staging.write_storage_batch(1, slots.collect()).unwrap();
        }
        staging
            .clear_accounts_storage_for_replacement_batch(1, &[giant])
            .unwrap();
        // Enough small runs for merges, one for every slot first.
        let slots: Vec<_> = new_slots.iter().map(|(s, v)| (*s, *v)).collect();
        for &(slot, value) in slots.iter().take(writes) {
            staging
                .write_storage_batch(1, vec![(giant, slot, value), (other, slot, value)])
                .unwrap();
        }
        for account in [giant, other] {
            let slots = slots.iter().map(|&(slot, value)| (account, slot, value));
            staging.write_storage_batch(1, slots.collect()).unwrap();
        }
        if restart {
            let runs = staging.storage_shard_run_count(1).unwrap();
            assert!(runs > 48, "{runs}");
            staging
                .commit_manifest(
                    H256::zero(),
                    true,
                    1,
                    H256::zero(),
                    H256::zero(),
                    &Default::default(),
                )
                .unwrap();
            drop(staging);
            let (reopened, progress) = SnapFlatStaging::open_or_resume_cancellable(
                path,
                H256::zero(),
                &Default::default(),
            )
            .unwrap();
            assert!(progress.is_some());
            staging = reopened;
            staging.storage_run_limit = 48;
            let (slot, value) = slots[0];
            staging
                .write_storage_batch(1, vec![(other, slot, value)])
                .unwrap();
            assert!(staging.storage_shard_run_count(1).unwrap() <= 48);
        }
        staging
            .compact_storage_shard_to_run_limit(1, merge_to)
            .unwrap();
        assert!(staging.storage_shard_run_count(1).unwrap() <= merge_to);
        let staging = Arc::new(staging);
        let (root, _) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .unwrap();
        let store = Store::new(dir.path().join("db"), EngineType::EthrexDbHybrid).unwrap();
        let coordinator =
            StreamingV6BulkCoordinator::open_burst_only(store, staging, root).unwrap();
        // Building fails unless every storage root matches its account.
        let (staged, _) = coordinator
            .finish_with_stats(1, keccak(b"pivot"), root, None)
            .unwrap();
        assert_eq!(
            staged.computed_root(),
            root,
            "{writes} writes, {restart}, {merge_to}"
        );
    }
}

/// Byte-shards are built while siblings of the same top-nibble shard are still being written and
/// compacted. Sibling writes must neither fail nor invalidate those builds.
#[tokio::test]
async fn streaming_v6_bulk_coordinator_builds_byte_shards_while_siblings_download() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, StreamingV6BulkCoordinator,
    };
    use crate::sync::snap_cycle_barrier;

    // More batches than `MAX_RUNS_PER_SHARD`, so sibling writes trigger compaction.
    const BATCHES: u64 = 160;
    const SLOTS_PER_BATCH: u64 = 200;
    const READY_BYTES: u8 = 15;

    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::new(
        dir.path().join("ethrexdb_stream_siblings"),
        EngineType::EthrexDbPureRust,
    )
    .expect("open EthrexDB store");
    let mut staging = SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open");
    staging.storage_run_limit = 48;
    let staging = Arc::new(staging);

    let account_key = |byte: u8| {
        let mut key = [0x33u8; 32];
        key[0] = byte;
        H256::from(key)
    };
    let slots_for = |byte: u8, count: u64| -> Vec<(H256, U256)> {
        (0..count)
            .map(|i| {
                let slot = keccak((u64::from(byte) << 32 | i).to_be_bytes());
                (slot, U256::from(i + 1))
            })
            .collect()
    };
    let storage_root = |slots: &[(H256, U256)]| {
        let mut trie = ethrex_trie::Trie::new_temp();
        for (slot, value) in slots {
            trie.insert(
                slot.as_bytes().to_vec(),
                ethrex_rlp::encode::RLPEncode::encode_to_vec(value),
            )
            .expect("insert slot");
        }
        trie.hash_no_commit(&ethrex_crypto::NativeCrypto)
    };

    // Accounts are complete before bulk storage starts; `0x0f` is the one still downloading.
    let live_slots = slots_for(0x0f, BATCHES * SLOTS_PER_BATCH);
    let mut accounts = Vec::new();
    for byte in 0..=0x0f {
        let slots = if byte < READY_BYTES {
            let slots = slots_for(byte, 5_000);
            staging
                .write_storage_batch(
                    0,
                    slots
                        .iter()
                        .map(|&(slot, value)| (account_key(byte), slot, value))
                        .collect(),
                )
                .expect("write ready slots");
            slots
        } else {
            live_slots.clone()
        };
        accounts.push((
            account_key(byte),
            AccountState {
                nonce: 1,
                balance: U256::from(byte),
                storage_root: storage_root(&slots),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            },
        ));
    }
    staging
        .write_account_batch(0, accounts)
        .expect("write accounts");
    let (root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("root");

    let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord =
        StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, guard)
            .expect("try_open")
            .expect("Some");
    let bg_active = coord.is_background_active();

    let writer_staging = staging.clone();
    let writer = tokio::task::spawn_blocking(move || {
        for batch in live_slots.chunks(usize::try_from(SLOTS_PER_BATCH).unwrap()) {
            writer_staging
                .write_storage_batch(
                    0,
                    batch
                        .iter()
                        .map(|&(slot, value)| (account_key(0x0f), slot, value))
                        .collect(),
                )
                .expect("write live slots");
        }
    });
    // One submission per byte-shard, as the bulk cursor produces them.
    for byte in 0..READY_BYTES {
        assert_eq!(coord.submit_quiescent_byte_shards(0, vec![byte]), bg_active);
        assert!(!coord.submit_quiescent_byte_shards(0, vec![byte]));
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    writer.await.expect("writer");
    if bg_active {
        assert!(!coord.is_byte_shard_submitted(0x0f));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while coord.pre_built_count() < usize::from(READY_BYTES)
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(coord.pre_built_count(), usize::from(READY_BYTES));
    }
    coord
        .pause_bg_workers_async()
        .await
        .expect("sibling writes must not latch a staging error");

    let (staged, stats) = tokio::task::spawn_blocking(move || {
        coord.finish_with_stats(100, keccak(b"sibling-block"), root, None)
    })
    .await
    .expect("join finish")
    .expect("finish");
    if bg_active {
        assert!(!stats.reset_session);
        assert_eq!(stats.pre_built_shards, usize::from(READY_BYTES));
        assert_eq!(stats.dirty_rebuilt_shards, 0);
        assert_eq!(stats.burst_shards, 256 - usize::from(READY_BYTES));
    }
    assert_eq!(staged.computed_root(), root);
    store
        .activate_staged_inline_merkle_v2_pivot(staged)
        .expect("activate");
    assert_eq!(
        store.verify_inline_merkle_v2().expect("verify v2"),
        Some(root)
    );
}

/// Building a byte-shard while its top-nibble shard is still being written must not compact that
/// shard: the compaction holds the lock its writer needs, which stalls every download behind it.
#[tokio::test]
async fn background_v6_build_reads_uncompacted_runs_of_a_live_shard() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, StreamingV6BulkCoordinator,
    };
    use crate::sync::snap_cycle_barrier;

    const RUNS: usize = 30;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::new(dir.path().join("db"), EngineType::EthrexDbPureRust)
        .expect("open EthrexDB store");
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open"));

    let slots: Vec<(H256, U256)> = (0..RUNS as u64)
        .map(|i| (keccak(i.to_be_bytes()), U256::from(i + 1)))
        .collect();
    let mut trie = ethrex_trie::Trie::new_temp();
    for (slot, value) in &slots {
        trie.insert(
            slot.as_bytes().to_vec(),
            ethrex_rlp::encode::RLPEncode::encode_to_vec(value),
        )
        .expect("insert slot");
    }
    let storage_root = trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
    let account = H256::repeat_byte(0x01);
    staging
        .write_account_batch(
            0,
            vec![(
                account,
                AccountState {
                    nonce: 1,
                    balance: U256::one(),
                    storage_root,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                },
            )],
        )
        .expect("write account");
    // One run per slot, all of them overlapping byte-shard 0x01.
    for &(slot, value) in &slots {
        staging
            .write_storage_batch(0, vec![(account, slot, value)])
            .expect("write slot");
    }
    let (root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("root");
    assert_eq!(staging.max_shard_runs(), RUNS);

    let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord =
        StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, guard)
            .expect("try_open")
            .expect("Some");
    if !coord.is_background_active() || !coord.builds_beside_writers() {
        return; // Too few file descriptors; whole shards are submitted instead.
    }
    assert!(coord.submit_quiescent_byte_shards(0, vec![0x01]));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while coord.pre_built_count() < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(coord.pre_built_count(), 1);
    assert_eq!(staging.max_shard_runs(), RUNS, "live shard was compacted");

    coord.pause_bg_workers_async().await.expect("pause");
    let (staged, stats) = tokio::task::spawn_blocking(move || {
        coord.finish_with_stats(100, keccak(b"live-shard"), root, None)
    })
    .await
    .expect("join")
    .expect("finish");
    assert_eq!(staged.computed_root(), root);
    assert_eq!(stats.dirty_rebuilt_shards, 0);
}

/// After the last storage slot, workers build every idle byte-shard while healing goes on. A shard
/// that healing touches after it was built must be built again, and one held back must be built at
/// the end.
#[tokio::test]
async fn background_v6_drain_builds_idle_shards_and_rebuilds_healed_ones() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, StreamingV6BulkCoordinator,
    };
    use crate::sync::snap_cycle_barrier;

    const HELD_BACK: u8 = 0x42;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::new(dir.path().join("db"), EngineType::EthrexDbPureRust)
        .expect("open EthrexDB store");
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open"));

    let slot = keccak(b"slot");
    let value = U256::from(7);
    let mut trie = ethrex_trie::Trie::new_temp();
    trie.insert(
        slot.as_bytes().to_vec(),
        ethrex_rlp::encode::RLPEncode::encode_to_vec(&value),
    )
    .expect("insert slot");
    let storage_root = trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
    let account_of = |byte_shard: u8| {
        let mut key = keccak([byte_shard]);
        key.0[0] = byte_shard;
        key
    };
    for byte_shard in 0..=u8::MAX {
        let top_shard = usize::from(byte_shard >> 4);
        let account = account_of(byte_shard);
        let state = AccountState {
            nonce: 1,
            balance: U256::one(),
            storage_root,
            code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
        };
        staging
            .write_account_batch(top_shard, vec![(account, state)])
            .expect("write account");
        staging
            .write_storage_batch(top_shard, vec![(account, slot, value)])
            .expect("write slot");
    }
    let (root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("root");

    let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord =
        StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, guard)
            .expect("try_open")
            .expect("Some");
    if !coord.is_background_active() {
        return; // Too few file descriptors for background workers.
    }
    let idle: Vec<u8> = (0..=u8::MAX).filter(|&b| b != HELD_BACK).collect();
    assert!(coord.build_rest_in_background(&idle));
    assert!(coord.is_draining());
    tokio::time::timeout(Duration::from_secs(30), async {
        while coord.pre_built_count() < idle.len() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("all idle byte-shards are built");

    // The final state is fixed by the pivot, so all a built shard can see is a slot written again.
    for byte_shard in [0x00u8, 0x7f, 0xff] {
        staging
            .write_storage_batch(
                usize::from(byte_shard >> 4),
                vec![(account_of(byte_shard), slot, value)],
            )
            .expect("heal slot");
    }
    // A new cycle waits for the workers only, not for the coordinator.
    let next_cycle = snap_cycle_barrier(dir.path()).write_owned();
    drop(
        tokio::time::timeout(Duration::from_secs(30), next_cycle)
            .await
            .expect("workers exit once the queue is empty"),
    );

    let (staged, stats) = tokio::task::spawn_blocking(move || {
        coord.finish_with_stats(100, keccak(b"drained"), root, None)
    })
    .await
    .expect("join")
    .expect("finish");
    assert_eq!(staged.computed_root(), root);
    assert!(!stats.reset_session);
    assert_eq!(stats.dirty_rebuilt_shards, 3);
    assert_eq!(stats.burst_shards, 4);
    assert_eq!(stats.pre_built_shards, 252);
}

/// A chain whose state changes above the first pivot, served by loopback peers.
struct RotatingChain {
    genesis: Genesis,
    server_store: Store,
    /// Old enough for the proactive refresh that precedes bulk storage.
    first_pivot: BlockHeader,
    /// `PIVOT_DISTANCE` below the forkchoice head, where a refresh lands.
    second_pivot: BlockHeader,
    forkchoice_head: H256,
}

impl RotatingChain {
    const FIRST_PIVOT: u64 = 10;
    const SECOND_PIVOT: u64 = 15;
    const HEAD: u64 = Self::SECOND_PIVOT + crate::snap::constants::PIVOT_DISTANCE;

    /// Deterministic for a given `now`, so that a restarted process sees the same chain. The first
    /// pivot is `first_pivot_age` seconds old then.
    async fn new(now: u64, first_pivot_age: u64) -> Self {
        let genesis = load_l1_genesis_clean();
        let mut server_store = Store::new("", EngineType::InMemory).expect("server store");
        server_store
            .add_initial_state(genesis.clone())
            .await
            .expect("server genesis");

        let contract = |seed: u64, slots: u64| GenesisAccount {
            balance: U256::from(10_000 + seed),
            nonce: seed,
            code: vec![
                0x60,
                u8::try_from(seed % 251).unwrap(),
                0x60,
                0x00,
                0x55,
                0x00,
            ]
            .into(),
            storage: (1..=slots)
                .map(|slot| (U256::from(slot), U256::from(seed * 100_000 + slot)))
                .collect(),
        };
        let address = |seed: u64| Address::from_low_u64_be(0xc000 + seed);
        let mut alloc: BTreeMap<Address, GenesisAccount> = (1..=96)
            .map(|seed| (address(seed), contract(seed, 8)))
            .collect();
        // Served in several ranges.
        alloc.insert(address(100), contract(100, 6_000));
        let first_root = server_store
            .setup_genesis_state_trie(alloc)
            .await
            .expect("first state");

        // Changed, emptied, deleted and created contracts, and a change in the large one. Seeding a
        // second state would replace the first, so it is added as the updates of a block.
        let storage = |slots: &[(u64, u64)]| {
            slots
                .iter()
                .map(|&(slot, value)| (H256::from_low_u64_be(slot), U256::from(value)))
                .collect()
        };
        let created = contract(101, 8);
        let created_code =
            ethrex_common::types::Code::from_bytecode(created.code.clone(), &NativeCrypto);
        let updates = [
            AccountUpdate {
                added_storage: storage(&[(1, 77), (9, 99)]),
                ..AccountUpdate::new(address(1))
            },
            AccountUpdate {
                added_storage: storage(&[1, 2, 3, 4, 5, 6, 7, 8].map(|slot| (slot, 0))),
                ..AccountUpdate::new(address(2))
            },
            AccountUpdate::removed(address(3)),
            AccountUpdate {
                info: Some(AccountInfo {
                    code_hash: created_code.hash,
                    balance: created.balance,
                    nonce: created.nonce,
                }),
                code: Some(created_code),
                added_storage: created
                    .storage
                    .iter()
                    .map(|(slot, value)| (H256(slot.to_big_endian()), *value))
                    .collect(),
                ..AccountUpdate::new(address(101))
            },
            AccountUpdate {
                added_storage: storage(&[(3_000, 7), (5_999, 0)]),
                ..AccountUpdate::new(address(100))
            },
        ];

        let mut parent = genesis.get_block();
        let mut headers = Vec::new();
        let mut canonical = Vec::new();
        let mut second_root = None;
        for number in 1..=Self::HEAD {
            let mut block = genesis.get_block();
            block.header.parent_hash = parent.hash();
            block.header.number = number;
            block.header.timestamp = if number <= Self::FIRST_PIVOT {
                now - first_pivot_age - (Self::FIRST_PIVOT - number) * 12
            } else {
                now - (Self::HEAD - number) * 8
            };
            let applied = (number == Self::FIRST_PIVOT + 1).then(|| {
                server_store
                    .apply_account_updates_batch(parent.hash(), &updates)
                    .expect("apply updates")
                    .expect("first state")
            });
            if let Some(applied) = &applied {
                second_root = Some(applied.state_trie_hash);
            }
            block.header.state_root = second_root.unwrap_or(first_root);
            block.header.hash = Default::default();
            canonical.push((number, block.hash()));
            headers.push(block.header.clone());
            match applied {
                Some(applied) => server_store
                    .store_block_updates(ethrex_storage::UpdateBatch {
                        account_updates: applied.state_updates,
                        storage_updates: applied.storage_updates,
                        wiped_storages: applied.wiped_storages,
                        receipts: vec![(block.hash(), vec![])],
                        blocks: vec![block.clone()],
                        code_updates: applied.code_updates,
                        commit_depth: None,
                        wait_for_flush: false,
                    })
                    .expect("store second state"),
                None => server_store
                    .add_block(block.clone())
                    .await
                    .expect("add block"),
            }
            parent = block;
        }
        let forkchoice_head = parent.hash();
        server_store
            .forkchoice_update(canonical, Self::HEAD, forkchoice_head, None, None)
            .await
            .expect("server forkchoice");
        assert_ne!(second_root, Some(first_root));
        let header = |number: u64| headers[usize::try_from(number).unwrap() - 1].clone();
        Self {
            genesis,
            server_store,
            first_pivot: header(Self::FIRST_PIVOT),
            second_pivot: header(Self::SECOND_PIVOT),
            forkchoice_head,
        }
    }

    async fn open_client(&self, datadir: &Path) -> Store {
        std::fs::create_dir_all(datadir).expect("datadir");
        let mut store = open_hybrid_store(&datadir.join("db"));
        store
            .add_initial_state(self.genesis.clone())
            .await
            .expect("client genesis");
        store
    }

    /// Serves the chain from four loopback peers and connects a client to them.
    async fn connect(
        &self,
        store: &Store,
    ) -> (P2PContext, PeerHandler, Vec<tokio::task::JoinHandle<()>>) {
        let mut servers = Vec::new();
        let mut nodes = Vec::new();
        for key in 101u8..=104 {
            let server = p2p_context(key, self.server_store.clone());
            server.blockchain.set_synced();
            nodes.push(server.local_node.clone());
            servers.push(tokio::spawn(serve_p2p_requests(server)));
        }
        let client = p2p_context(110, store.clone());
        client.blockchain.set_state_sync_needs_trie_nodes(true);
        let initiator = RLPxInitiator::spawn(client.clone());
        for node in nodes {
            // Every node is dialled once only, so it has to listen by then.
            while tokio::net::TcpStream::connect(node.tcp_addr())
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            initiator.initiate(node).expect("dial");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while client.table.peer_count().await.expect("peer count") < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect");

        let peers = PeerHandler::new(client.table.clone(), initiator);
        (client, peers, servers)
    }

    /// Runs one snap sync cycle that starts on the first pivot. Pivot refreshes find the
    /// forkchoice head once `head_known_after` has passed.
    async fn sync(
        &self,
        store: &Store,
        datadir: &Path,
        head_known_after: Duration,
    ) -> Result<(), SyncError> {
        let (client, mut peers, servers) = self.connect(store).await;
        let known_head = Arc::clone(&peers.latest_fcu_head);
        *known_head.lock().await = if head_known_after.is_zero() {
            self.forkchoice_head
        } else {
            H256::repeat_byte(0xee)
        };
        let forkchoice_head = self.forkchoice_head;
        let reveal_head = tokio::spawn(async move {
            tokio::time::sleep(head_known_after).await;
            *known_head.lock().await = forkchoice_head;
        });
        let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));
        let result = tokio::time::timeout(
            Duration::from_secs(90),
            // Too large for the stack of a test thread in an unoptimized build.
            Box::pin(super::snap_sync::run_overlapped_snap_cycle_toward(
                &mut peers,
                client.blockchain.clone(),
                self.first_pivot.clone(),
                self.forkchoice_head,
                store,
                datadir,
                &diagnostics,
            )),
        )
        .await;
        reveal_head.abort();
        for server in servers {
            server.abort();
        }
        match result {
            Ok(Ok(published)) => {
                assert!(published, "the pivot was not published");
                Ok(())
            }
            Ok(Err(err)) => Err(err),
            Err(_) => panic!("sync timed out: {:?}", diagnostics.read().await),
        }
    }

    /// Opens the datadir and syncs to the forkchoice head through [`Syncer`], as a node does after
    /// it was killed, until a pivot with the final state is published.
    async fn sync_as_restarted_node(&self, datadir: &Path) {
        let store = self.open_client(datadir).await;
        store
            .reconcile_v2_head_on_startup(true)
            .expect("startup reconciliation");
        let (client, peers, servers) = self.connect(&store).await;
        *peers.latest_fcu_head.lock().await = self.forkchoice_head;
        let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));
        let mut syncer = super::Syncer::new(
            peers,
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            true,
            crate::sync::SnapVersion::Auto,
            tokio_util::sync::CancellationToken::new(),
            client.blockchain.clone(),
            datadir.to_path_buf(),
            Arc::clone(&diagnostics),
        );
        store.set_snap_sync_active(true);
        let head = self.forkchoice_head;
        let sync_store = store.clone();
        // Retries, as the sync manager does. It goes on with full sync afterwards, which this chain
        // of empty blocks is not made for.
        let sync = tokio::spawn(async move {
            loop {
                syncer.start_sync(head, sync_store.clone()).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
        let published = tokio::time::timeout(Duration::from_secs(60), async {
            while store.get_latest_block_number().unwrap() < Self::SECOND_PIVOT {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            published.is_ok(),
            "no pivot was published: {:?}",
            diagnostics.read().await
        );
        sync.abort();
        let _ = sync.await;
        for server in servers {
            server.abort();
        }
        let root = self.second_pivot.state_root;
        assert_eq!(store.verify_inline_merkle_v2().unwrap(), Some(root));
        assert!(snap_sync::validate_bytecodes(store.clone(), root));
    }

    /// The store holds exactly the second pivot: its chain, state, bytecodes and body.
    async fn assert_synced(&self, store: &Store) {
        assert_eq!(
            store.get_latest_block_number().unwrap(),
            self.second_pivot.number
        );
        self.assert_synced_and_executed(store).await;
        assert!(
            store
                .get_block_body(self.second_pivot.number)
                .await
                .unwrap()
                .is_some()
        );
    }

    /// The store holds the second pivot, and maybe some of the blocks above it, which full sync
    /// executed. They do not change the state.
    async fn assert_synced_and_executed(&self, store: &Store) {
        let pivot = &self.second_pivot;
        let head = store.get_latest_block_number().unwrap();
        assert!((pivot.number..=Self::HEAD).contains(&head), "head {head}");
        let head_hash = store.get_canonical_block_hash(head).await.unwrap().unwrap();
        assert_eq!(
            store.inline_merkle_v2_head_block(),
            Some((head, head_hash, pivot.state_root))
        );
        for number in 1..=head {
            assert_eq!(
                store.get_canonical_block_hash(number).await.unwrap(),
                self.server_store
                    .get_canonical_block_hash(number)
                    .await
                    .unwrap(),
                "canonical block {number}"
            );
        }
        assert_eq!(
            store.verify_inline_merkle_v2().expect("verify state"),
            Some(pivot.state_root)
        );
        assert!(snap_sync::validate_bytecodes(
            store.clone(),
            pivot.state_root
        ));
        // Snap sync downloads bodies from its pivot on, which may be a later block.
        let mut bodies = Vec::new();
        for number in pivot.number..=head {
            bodies.push(store.get_block_body(number).await.unwrap().is_some());
        }
        assert!(
            bodies.is_sorted() && bodies.last() == Some(&true),
            "bodies from {} on: {bodies:?}",
            pivot.number
        );
    }
}

/// The pivot moves to a state where contracts that were already downloaded changed, vanished or lost
/// their storage. The background bytecode download, started for the first pivot, carries on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pivot_rotation_replaces_storage_downloaded_for_the_previous_pivot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let chain = RotatingChain::new(current_unix_time(), 600).await;
    let store = chain.open_client(dir.path()).await;
    chain
        .sync(&store, dir.path(), Duration::ZERO)
        .await
        .expect("sync");
    chain.assert_synced(&store).await;
}

/// The refresh before bulk storage fails because no peer knows the forkchoice head yet. The pivot
/// then expires, and the next refresh has to succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_pivot_is_replaced_after_a_failed_proactive_refresh() {
    let dir = tempfile::tempdir().expect("tempdir");
    let window =
        *crate::snap::constants::SNAP_LIMIT as u64 * *crate::snap::constants::SECONDS_PER_BLOCK;
    // The refresh gives up at the latest 5 seconds before the pivot expires.
    let chain = RotatingChain::new(current_unix_time(), window - 9).await;
    let store = chain.open_client(dir.path()).await;
    super::BULK_STORAGE_DELAY
        .scope(
            Duration::from_secs(10),
            chain.sync(&store, dir.path(), Duration::from_secs(5)),
        )
        .await
        .expect("sync");
    chain.assert_synced(&store).await;
}

/// Kills a syncing process at each boundary of the snap sync, then starts another one in the same
/// datadir, which syncs the way a restarted node does. No state may be live before activation, a
/// checkpoint must be resumed rather than downloaded again, and the result must be complete.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigkill_at_snap_sync_boundaries_recovers() {
    use std::os::unix::process::ExitStatusExt;

    const POINT: &str = "ETHREX_SNAP_CRASH_POINT";
    const DATADIR: &str = "ETHREX_SNAP_CRASH_DIR";
    const NOW: &str = "ETHREX_SNAP_CRASH_NOW";
    const RESTART: &str = "ETHREX_SNAP_CRASH_RESTART";
    const POINT_LOG: &str = "ETHREX_SNAP_POINT_LOG";
    // Between the activation of the new state and the canonical commit, in the storage crate.
    const BEFORE_CANONICAL_COMMIT: &str = "before_canonical_commit";

    if std::env::var(RESTART).is_ok() {
        let datadir = std::path::PathBuf::from(std::env::var(DATADIR).unwrap());
        let now = std::env::var(NOW).unwrap().parse().unwrap();
        let chain = RotatingChain::new(now, 600).await;
        chain.sync_as_restarted_node(&datadir).await;
        return;
    }
    if let Ok(point) = std::env::var(POINT) {
        let datadir = std::path::PathBuf::from(std::env::var(DATADIR).unwrap());
        let now = std::env::var(NOW).unwrap().parse().unwrap();
        let chain = RotatingChain::new(now, 600).await;
        let store = chain.open_client(&datadir).await;
        if point == BEFORE_CANONICAL_COMMIT {
            ethrex_storage::failpoint::arm(
                ethrex_storage::failpoint::CrashPoint::ForkchoiceBeforeWrite,
                ethrex_storage::failpoint::Trigger::Nth(1),
                None,
            );
        }
        let result = chain.sync(&store, &datadir, Duration::ZERO).await;
        panic!("{point} was not reached: {result:?}");
    }

    for point in [
        "before_history_anchor",
        "during_code_writes",
        "during_pivot_rotation",
        "during_shard_preparation",
        "before_activation",
        BEFORE_CANONICAL_COMMIT,
        "after_activation",
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = current_unix_time();
        let output = tokio::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "sync::ethrexdb_snap_tests::sigkill_at_snap_sync_boundaries_recovers",
                "--nocapture",
            ])
            .env(POINT, point)
            .env(DATADIR, dir.path())
            .env(NOW, now.to_string())
            .output()
            .await
            .expect("run child");
        // The storage crate's crash points abort instead, which runs no more code either.
        let signal = if point == BEFORE_CANONICAL_COMMIT {
            6
        } else {
            9
        };
        assert_eq!(
            output.status.signal(),
            Some(signal),
            "{point}: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );

        let chain = RotatingChain::new(now, 600).await;
        let store = chain.open_client(dir.path()).await;
        store
            .reconcile_v2_head_on_startup(true)
            .unwrap_or_else(|err| panic!("{point}: startup: {err}"));
        if point == "after_activation" {
            chain.assert_synced(&store).await;
            continue;
        }
        assert_eq!(store.get_latest_block_number().unwrap(), 0, "{point}");
        assert_ne!(
            store.inline_merkle_v2_head_root(),
            Some(chain.second_pivot.state_root),
            "{point}: state is live without its chain"
        );
        drop(store);
        let has_checkpoint = dir
            .path()
            .join(super::flat_staging::FLAT_STAGING_DIR_NAME)
            .join("manifest.bin")
            .exists();
        let points = dir.path().join("points");
        let output = tokio::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "sync::ethrexdb_snap_tests::sigkill_at_snap_sync_boundaries_recovers",
                "--nocapture",
            ])
            .env(RESTART, "1")
            .env(DATADIR, dir.path())
            .env(NOW, now.to_string())
            .env(POINT_LOG, &points)
            // The chain is too short for a node to use snap sync on it otherwise.
            .env("MIN_FULL_BLOCKS", "1")
            .output()
            .await
            .expect("run restarted child");
        assert!(
            output.status.success(),
            "{point}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let points = std::fs::read_to_string(&points).expect("points passed");
        // Later attempts may resume what the first one saved.
        let opened = points.lines().find(|line| line.starts_with("opened_"));
        let expected = if has_checkpoint {
            "opened_checkpoint"
        } else {
            "opened_fresh"
        };
        assert_eq!(opened, Some(expected), "{point}: {points}");
        assert!(
            !has_checkpoint || points.lines().any(|line| line == "resumed_from_checkpoint"),
            "{point}: {points}"
        );
        // The storage phase starts after the first checkpoint was written.
        if !matches!(point, "before_history_anchor" | "during_code_writes") {
            assert!(has_checkpoint, "{point}: nothing to resume");
        }
    }
}

/// Kills a syncing node at random moments, several times per datadir, so also while it resumes from
/// an earlier kill. Nothing may be live before a pivot is published, a published pivot must be
/// complete, and the last process has to finish the sync. `ETHREX_KILL_SEED` picks the run and
/// `ETHREX_KILLS` its length.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigkill_at_random_moments_of_snap_sync_recovers() {
    use std::os::unix::process::ExitStatusExt;

    const DATADIR: &str = "ETHREX_SNAP_KILL_DIR";
    const NOW: &str = "ETHREX_SNAP_KILL_NOW";
    const POINT_LOG: &str = "ETHREX_SNAP_POINT_LOG";
    const STARTED: &str = "node_started";
    const SYNCED: &str = "node_synced";

    if let Ok(datadir) = std::env::var(DATADIR) {
        let now = std::env::var(NOW).unwrap().parse().unwrap();
        let chain = RotatingChain::new(now, 600).await;
        super::crash_point(STARTED);
        chain.sync_as_restarted_node(Path::new(&datadir)).await;
        super::crash_point(SYNCED);
        return;
    }

    let number = |name, default| std::env::var(name).map_or(default, |v| v.parse().unwrap());
    let seed: u64 = number("ETHREX_KILL_SEED", 1);
    let kills: u64 = number("ETHREX_KILLS", 8);
    // SplitMix64.
    let mut state = seed.wrapping_mul(0xd134_2543_de82_ef95);
    let mut below = |n: u64| {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    };

    // Starts a node and kills it this long after it opened its database, if it gets that far.
    // Returns the time it took to sync, or `None` if it was killed.
    let run = async |name: &str, datadir: &Path, now: u64, kill_after: Option<Duration>| {
        let points = datadir.with_extension("points");
        let _ = std::fs::remove_file(&points);
        let log = datadir.with_extension("log");
        let output = std::fs::File::create(&log).unwrap();
        let mut process = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sync::ethrexdb_snap_tests::sigkill_at_random_moments_of_snap_sync_recovers",
                "--nocapture",
            ])
            .env(DATADIR, datadir)
            .env(NOW, now.to_string())
            .env(POINT_LOG, &points)
            // The chain is too short for a node to use snap sync on it otherwise.
            .env("MIN_FULL_BLOCKS", "1")
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        while process.try_wait().unwrap().is_none()
            && !std::fs::read_to_string(&points).is_ok_and(|p| p.contains(STARTED))
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let started = std::time::Instant::now();
        let mut sent_kill = false;
        let status =
            match tokio::time::timeout(kill_after.unwrap_or(Duration::MAX), process.wait()).await {
                Ok(status) => status.unwrap(),
                Err(_) => {
                    sent_kill = true;
                    let _ = process.start_kill();
                    process.wait().await.unwrap()
                }
            };
        // One that was failing when the kill arrived counts as failed.
        let panicked = std::fs::read_to_string(&log)
            .unwrap()
            .contains("panicked at");
        if sent_kill && !panicked && status.signal() == Some(9) {
            return None;
        }
        assert!(
            !panicked && status.success(),
            "{name}: {status}\n{}",
            std::fs::read_to_string(&log).unwrap()
        );
        Some(started.elapsed())
    };

    let (mut killed, mut resumed, mut published, mut datadirs) = (0, 0, 0, 0);
    let mut duration = Duration::ZERO;
    while killed < kills {
        // Left behind on a failure.
        let dir = tempfile::Builder::new()
            .prefix(&format!("ethrex-kill-snap-{seed}-{datadirs}-"))
            .tempdir()
            .unwrap()
            .keep();
        let datadir = dir.join("node");
        let now = current_unix_time();
        let chain = RotatingChain::new(now, 600).await;
        if datadirs == 0 {
            duration = run("undisturbed", &dir.join("undisturbed"), now, None)
                .await
                .unwrap();
        }
        let rounds = 1 + below(6);
        for round in 0..rounds {
            let name = format!(
                "seed {seed} datadir {datadirs} round {round} in {}",
                dir.display()
            );
            let micros = u64::try_from(duration.as_micros()).unwrap();
            let kill_after = Duration::from_micros(below(micros));
            let done = run(&name, &datadir, now, Some(kill_after)).await;
            if done.is_none() {
                killed += 1;
            }
            let has_checkpoint = datadir
                .join(super::flat_staging::FLAT_STAGING_DIR_NAME)
                .join("manifest.bin")
                .exists();
            resumed += u64::from(has_checkpoint);
            // Otherwise the next process is the first to open what this one left.
            if done.is_some() || below(3) == 0 {
                let store = chain.open_client(&datadir).await;
                store
                    .reconcile_v2_head_on_startup(true)
                    .unwrap_or_else(|err| panic!("{name}: startup: {err}"));
                if store.get_latest_block_number().unwrap() == 0 {
                    assert!(done.is_none(), "{name}: nothing was published");
                    assert_ne!(
                        store.inline_merkle_v2_head_root(),
                        Some(chain.second_pivot.state_root),
                        "{name}: state is live without its chain"
                    );
                } else {
                    published += 1;
                    chain.assert_synced_and_executed(&store).await;
                }
            }
            if done.is_some() {
                break;
            }
        }
        let name = format!("seed {seed} datadir {datadirs} in {}", dir.display());
        run(&name, &datadir, now, None).await.unwrap();
        let store = chain.open_client(&datadir).await;
        store
            .reconcile_v2_head_on_startup(true)
            .unwrap_or_else(|err| panic!("{name}: startup: {err}"));
        chain.assert_synced_and_executed(&store).await;
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
        datadirs += 1;
    }
    eprintln!(
        "random kills: seed {seed}: {killed} kills on {datadirs} datadirs, {resumed} left a \
         checkpoint, {published} intermediate checks found a published pivot, sync {duration:?}"
    );
}

/// A bulk storage round is cut short for a pivot refresh while a request is still outstanding and a
/// shard writer has not acknowledged the flush that releases its idle byte-shard to the builders.
/// The round has to wait for the writer, must not hand the byte-shard on, and the next pivot must
/// find everything it needs. With too few file descriptors, the outstanding request must also keep
/// the builders away from the whole shard, which they would have to compact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_bulk_round_with_outstanding_request_and_pending_flush_converges() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, StreamingV6BulkCoordinator,
        partition_accounts_by_shard,
    };
    use super::snap_sync::AnchoredHistoryResult;
    use super::storage_ingest::{
        CleanEmptyScope, PendingHistoryBridge, StagingPendingStorageCursor,
        StorageRangeDeferralMode, stream_storage_ranges_flat_with_cursor_and_history,
    };
    use crate::sync::{AccountStorageRoots, snap_cycle_barrier};
    use std::sync::atomic::Ordering;

    const RUNS: u64 = 24;
    // Longer than two checks for idle byte-shards.
    const ROUND: Duration = Duration::from_millis(1_500);

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Case {
        PendingFlush,
        BuiltBesideWriters,
        FewDescriptors,
    }

    // One contract stored by an earlier pivot in many runs, one to download, both in 0x01.
    let address_in = |byte_shard: u8, from: u64| {
        (from..)
            .map(Address::from_low_u64_be)
            .find(|address| keccak(address.as_bytes()).0[0] == byte_shard)
            .unwrap()
    };
    let stored = address_in(0x01, 1);
    let downloaded = address_in(0x01, 1_000_000);
    let genesis = load_l1_genesis_clean();
    let contract = |slots: u64| GenesisAccount {
        balance: U256::one(),
        nonce: 1,
        code: Bytes::new(),
        storage: (1..=slots)
            .map(|slot| (U256::from(slot), U256::from(slot + 7)))
            .collect(),
    };
    let alloc = BTreeMap::from([(stored, contract(RUNS)), (downloaded, contract(9))]);
    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut pivot = genesis.get_block();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.number = 1;
    // Old enough to be refreshed as soon as the headers are complete.
    pivot.header.timestamp = current_unix_time() - 600;
    pivot.header.state_root = provider
        .setup_genesis_state_trie(alloc.clone())
        .await
        .expect("state");
    pivot.header.hash = Default::default();
    let root = pivot.header.state_root;
    let pivot_hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("add pivot");
    provider
        .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
        .await
        .expect("forkchoice");
    let accounts: Vec<(H256, AccountState)> = alloc
        .keys()
        .map(|address| {
            let key = keccak(address.as_bytes());
            let state = provider
                .get_account_state_by_root_and_acc_hash(root, key)
                .unwrap()
                .unwrap();
            (key, state)
        })
        .collect();
    // A contract of the first pivot that is gone since: no peer answers for it.
    let mut gone = H256::repeat_byte(0x55);
    gone.0[0] = 0x0e;
    let gone_state = AccountState {
        storage_root: H256::repeat_byte(0x77),
        ..Default::default()
    };

    let mut nodes = Vec::new();
    let mut servers = Vec::new();
    for key in 121u8..=122 {
        let server = p2p_context(key, provider.clone());
        server.blockchain.set_synced();
        nodes.push(server.local_node.clone());
        servers.push(tokio::spawn(serve_p2p_requests(server)));
    }

    for (index, case) in [
        Case::PendingFlush,
        Case::BuiltBesideWriters,
        Case::FewDescriptors,
    ]
    .into_iter()
    .enumerate()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = open_hybrid_store(&dir.path().join("db"));
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("client genesis");
        let client = p2p_context(125 + u8::try_from(index).unwrap(), store.clone());
        client.blockchain.set_state_sync_needs_trie_nodes(true);
        let initiator = RLPxInitiator::spawn(client.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        for node in &nodes {
            initiator.initiate(node.clone()).expect("dial");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while client.table.peer_count().await.expect("peer count") < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect");
        let mut peers = PeerHandler::new(client.table.clone(), initiator);

        let staging =
            Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("staging"));
        if case == Case::FewDescriptors {
            staging.max_runs_by_descriptors.store(16, Ordering::Relaxed);
        }
        let mut staged = accounts.clone();
        staged.push((gone, gone_state));
        for (shard, batch) in partition_accounts_by_shard(staged).into_iter().enumerate() {
            staging.write_account_batch(shard, batch).expect("accounts");
        }
        let stored_key = keccak(stored.as_bytes());
        for (slot, value) in &alloc[&stored].storage {
            let slot = keccak(slot.to_big_endian());
            staging
                .write_storage_batch(0, vec![(stored_key, slot, *value)])
                .expect("slot");
        }
        let runs = staging.max_shard_runs();
        assert_eq!(runs, usize::try_from(RUNS).unwrap());
        let mut roots = AccountStorageRoots::default();
        let stored_root = accounts.iter().find(|(key, _)| *key == stored_key).unwrap();
        roots.record_verified_storage_root(stored_key, stored_root.1.storage_root);

        let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
        let mut builders =
            StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, guard)
                .expect("open builders")
                .expect("EthrexDB");
        if !builders.is_background_active()
            || (case != Case::FewDescriptors && !builders.builds_beside_writers())
        {
            return; // Too few file descriptors to tell the cases apart.
        }

        // Keep the writer of shard 0 from storing the downloaded contract.
        let (release_writer, writer_released) = std::sync::mpsc::channel::<()>();
        let writer_block = (case == Case::PendingFlush).then(|| {
            let (blocked, is_blocked) = std::sync::mpsc::channel();
            let staging = Arc::clone(&staging);
            let thread = std::thread::spawn(move || {
                let _writes = staging.hold_storage_writes(0);
                blocked.send(()).unwrap();
                let _ = writer_released.recv();
            });
            is_blocked.recv().unwrap();
            thread
        });
        let (history_done, history) = tokio::sync::oneshot::channel();
        let interrupt = tokio::spawn(async move {
            tokio::time::sleep(ROUND).await;
            let _ = history_done.send(AnchoredHistoryResult {
                block_hashes: Vec::new(),
                verified_base_parent: None,
                verified_tip: None,
                verified_canonical_anchor: None,
                verified_contiguous: true,
            });
            // The round is waiting for its writers by now.
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(release_writer);
        });
        let mut history = Some(history);
        let mut sync_state = SnapBlockSyncState::new(store.clone());
        let mut cursor = StagingPendingStorageCursor::new();
        let round_start = std::time::Instant::now();
        let stats = stream_storage_ranges_flat_with_cursor_and_history(
            &mut peers,
            &mut roots,
            Some(&mut cursor),
            &pivot.header,
            &staging,
            StorageRangeDeferralMode::StrictFreshRoots,
            true,
            CleanEmptyScope::All,
            Some(
                PendingHistoryBridge::new(&mut history, &mut sync_state)
                    .with_break_on_ready_if_proactive(true),
            ),
            Some(&mut builders),
        )
        .await
        .expect("bulk round");
        interrupt.await.expect("interrupt");
        if let Some(thread) = writer_block {
            thread.join().expect("writer block");
        }

        assert!(
            stats.history_ready_for_proactive_refresh,
            "{case:?}: the round ended by itself after {:?}",
            round_start.elapsed()
        );
        assert!(cursor.is_exhausted(), "{case:?}");
        assert!(
            roots.accounts_with_storage_root.contains_key(&gone)
                || roots.healed_accounts.contains(&gone),
            "{case:?}: the outstanding contract was dropped"
        );
        assert_eq!(
            builders.is_byte_shard_submitted(0x01),
            case == Case::BuiltBesideWriters,
            "{case:?}"
        );
        assert!(
            staging.max_shard_runs() >= runs,
            "{case:?}: the shard was compacted beside an outstanding request"
        );

        // The next pivot no longer has the unanswered contract.
        builders.abort_async().await.expect("healthy staging");
        roots.accounts_with_storage_root.clear();
        roots.healed_accounts.clear();
        staging
            .delete_account_range(gone, gone, None, |_| Ok(()))
            .expect("delete account");
        let (staged_root, _) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("staged root");
        assert_eq!(staged_root, root, "{case:?}");
        let store = store.clone();
        let staged = tokio::task::spawn_blocking(move || {
            StreamingV6BulkCoordinator::open_burst_only(store, staging, root)?
                .finish(1, pivot_hash, root, None)
        })
        .await
        .expect("join")
        .unwrap_or_else(|err| panic!("{case:?}: {err}"));
        assert_eq!(staged.computed_root(), root, "{case:?}");
    }
    for server in servers {
        server.abort();
    }
}

/// A builder that can not read the staging area while the last byte-shards are built must not be
/// forgotten when the pivot moves and its session is given up: the area is kept for the next one.
#[tokio::test]
async fn aborted_v6_drain_reports_unreadable_staging() {
    if let Some((coord, _staging, _dir)) = drained_v6_builders(false).await {
        assert!(coord.abort_async().await.is_err());
    }
}

/// Nor may progress be recorded on it while builders carry on beside healing.
#[tokio::test]
async fn progress_is_not_saved_on_staging_a_builder_could_not_read() {
    let Some((coord, staging, dir)) = drained_v6_builders(false).await else {
        return;
    };
    let mut roots = crate::sync::AccountStorageRoots::default();
    let saved = snap_sync::save_flat_staging_progress(
        &staging,
        Some(&coord),
        dir.path(),
        H256::zero(),
        &BlockHeader::default(),
        &mut roots,
        true,
    )
    .await;
    assert!(saved.is_err());
    assert!(!dir.path().join("staging").join("manifest.bin").exists());
}

/// A builder may also fail after the save has begun, here while that waits for the cycle barrier.
#[tokio::test]
async fn progress_is_not_saved_if_a_builder_fails_meanwhile() {
    use crate::sync::snap_cycle_barrier;

    let Some((coord, staging, dir)) = drained_v6_builders(true).await else {
        return;
    };
    let manifest = dir.path().join("staging").join("manifest.bin");
    let mut roots = crate::sync::AccountStorageRoots::default();
    let barrier = snap_cycle_barrier(dir.path()).write_owned().await;
    let pivot = BlockHeader::default();
    let genesis = H256::zero();
    let builders = Some(&coord);
    let save = snap_sync::save_flat_staging_progress(
        &staging,
        builders,
        dir.path(),
        genesis,
        &pivot,
        &mut roots,
        true,
    );
    let fail = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        *coord.staging_error().lock().unwrap() = Some(SyncError::FlatStatePoisoned);
        drop(barrier);
    };
    let (saved, ()) = tokio::join!(save, fail);
    assert!(
        matches!(saved, Err(SyncError::FlatStatePoisoned)),
        "{saved:?}"
    );
    assert!(!manifest.exists());

    let mut save = async || {
        snap_sync::save_flat_staging_progress(
            &staging,
            builders,
            dir.path(),
            genesis,
            &pivot,
            &mut roots,
            true,
        )
        .await
    };
    save().await.expect("nothing is wrong any more");
    assert!(manifest.exists());
}

/// Builders that have finished, after the files of the staging area were deleted unless `readable`.
/// Returns `None` if there are too few file descriptors for background workers.
async fn drained_v6_builders(
    readable: bool,
) -> Option<(
    super::flat_staging::StreamingV6BulkCoordinator,
    Arc<super::flat_staging::SnapFlatStaging>,
    tempfile::TempDir,
)> {
    use super::flat_staging::{SnapFlatStaging, StreamingV6BulkCoordinator};
    use crate::sync::snap_cycle_barrier;

    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        Store::new(dir.path().join("db"), EngineType::EthrexDbHybrid).expect("open EthrexDB store");
    let staging_dir = dir.path().join("staging");
    let staging = Arc::new(SnapFlatStaging::open_fresh(staging_dir.clone()).expect("open"));
    let account = H256::repeat_byte(0x01);
    let state = AccountState {
        storage_root: H256::repeat_byte(0x33),
        ..Default::default()
    };
    staging
        .write_account_batch(0, vec![(account, state)])
        .expect("write account");
    staging
        .write_storage_batch(0, vec![(account, keccak(b"slot"), U256::one())])
        .expect("write slot");
    let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord = StreamingV6BulkCoordinator::try_open(
        store,
        staging.clone(),
        H256::repeat_byte(0x44),
        guard,
    )
    .expect("try_open")
    .expect("Some");
    if !coord.is_background_active() {
        return None;
    }

    let mut dirs = if readable { vec![] } else { vec![staging_dir] };
    let mut removed = 0;
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).expect("read staging") {
            let path = entry.expect("staging entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                std::fs::remove_file(path).expect("remove run");
                removed += 1;
            }
        }
    }
    assert!(readable || removed >= 2, "no runs on disk");
    assert!(coord.build_rest_in_background(&[0x01]));
    tokio::time::timeout(
        Duration::from_secs(30),
        snap_cycle_barrier(dir.path()).write_owned(),
    )
    .await
    .expect("workers exit");
    Some((coord, staging, dir))
}

/// Without builders, as with very few file descriptors, the end of bulk storage must let go of the
/// cycle barrier. Otherwise a queued exclusive waiter keeps the rest of the cycle from getting its
/// own guards.
#[tokio::test]
async fn bulk_storage_without_builders_releases_the_cycle_barrier() {
    use super::flat_staging::{SnapFlatStaging, StreamingV6BulkCoordinator};
    use super::storage_ingest::{
        CleanEmptyScope, StagingPendingStorageCursor, StorageRangeDeferralMode,
        stream_storage_ranges_flat_with_cursor_and_history,
    };
    use crate::sync::{AccountStorageRoots, snap_cycle_barrier};

    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        Store::new(dir.path().join("db"), EngineType::EthrexDbHybrid).expect("open EthrexDB store");
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open"));
    staging
        .max_runs_by_descriptors
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let pivot = BlockHeader {
        timestamp: current_unix_time(),
        ..Default::default()
    };
    let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord = StreamingV6BulkCoordinator::try_open(
        store.clone(),
        staging.clone(),
        pivot.state_root,
        guard,
    )
    .expect("try_open")
    .expect("Some");
    assert!(!coord.is_background_active());

    let mut cursor = StagingPendingStorageCursor::new();
    stream_storage_ranges_flat_with_cursor_and_history(
        &mut super::code_collector::tests::peerless_handler(&store),
        &mut AccountStorageRoots::default(),
        Some(&mut cursor),
        &pivot,
        &staging,
        StorageRangeDeferralMode::StrictFreshRoots,
        false,
        CleanEmptyScope::All,
        None,
        Some(&mut coord),
    )
    .await
    .expect("nothing to download");
    assert!(cursor.is_exhausted());
    tokio::time::timeout(
        Duration::from_secs(5),
        snap_cycle_barrier(dir.path()).write_owned(),
    )
    .await
    .expect("the coordinator holds no guard");
    drop(coord);
}

/// Measures the EthrexDB v6 work left after the last storage slot arrives, and how long storage
/// writes block on background builders meanwhile, for byte-shards released
/// one by one (as the bulk cursor passes them) against whole top-nibble shards (`0x?0..=0x?f`).
///
/// Storage is written straight to staging in cursor order (waves of 4 shards) at a fixed pace; no
/// network, verification of proofs, healing or bytecodes. The pace sets how much build time fits
/// into the download, so results only compare the two release policies with each other.
///
/// `V6_OVERLAP_CONTRACTS` (default 400,000, 100 slots each), `V6_OVERLAP_SECS` (default 40),
/// `V6_OVERLAP_SHARDS` (default 16) to pack all contracts into the first top-nibble shards. Mainnet
/// has about 100M slots per shard, enough for each byte-shard to span more runs than bulk
/// ingestion reads without compacting.
/// `V6_OVERLAP_RUN_LIMITS=48,256` compares limits of runs per shard instead, with byte-shards
/// released one by one, the time to clear a contract of `V6_OVERLAP_LARGE` slots (default 3M) from
/// the first shard and to save a checkpoint, and the bytes written to disk.
/// Run: `cargo test --release -p ethrex-p2p --features ethrexdb,test-utils --lib
/// bench_v6_overlap_release_granularity -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "EthrexDB v6 overlap benchmark"]
async fn bench_v6_overlap_release_granularity() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SHARD_COUNT, SnapFlatStaging, StreamingV6BulkCoordinator,
        partition_accounts_by_shard,
    };
    use crate::sync::snap_cycle_barrier;
    use std::time::{Duration, Instant};

    const SLOTS_PER_CONTRACT: usize = 100;
    const CONTRACTS_PER_BATCH: usize = 1_966; // ~196k slots, as the production writers flush
    const WAVE: usize = 4;

    let env = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let contracts = env("V6_OVERLAP_CONTRACTS", 400_000);
    let download = Duration::from_secs(env("V6_OVERLAP_SECS", 40));
    let shards = usize::try_from(env("V6_OVERLAP_SHARDS", 16)).unwrap();

    // Every contract holds the same slots, so one storage root serves all of them.
    let mut slots: Vec<(H256, U256)> = (0..SLOTS_PER_CONTRACT)
        .map(|i| (keccak(i.to_be_bytes()), U256::from(i + 1)))
        .collect();
    slots.sort_unstable();
    let mut trie = ethrex_trie::Trie::new_temp();
    for (slot, value) in &slots {
        trie.insert(
            slot.as_bytes().to_vec(),
            ethrex_rlp::encode::RLPEncode::encode_to_vec(value),
        )
        .expect("insert slot");
    }
    let storage_root = trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
    let accounts: Vec<(H256, AccountState)> = (0u64..)
        .map(|i| (i, keccak(i.to_be_bytes())))
        .filter(|(_, key)| usize::from(key.0[0] >> 4) < shards)
        .take(usize::try_from(contracts).unwrap())
        .map(|(i, key)| {
            let state = AccountState {
                nonce: 1,
                balance: U256::from(i),
                storage_root,
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            };
            (key, state)
        })
        .collect();

    let large_slots = env("V6_OVERLAP_LARGE", 3_000_000);
    let mut variants: Vec<(bool, Option<usize>)> = [false, true, true, false, false, true]
        .map(|per_byte| (per_byte, None))
        .to_vec();
    if let Ok(limits) = std::env::var("V6_OVERLAP_RUN_LIMITS") {
        let limits = limits.split(',').map(|limit| limit.parse().unwrap());
        variants = limits.map(|limit| (true, Some(limit))).collect();
    }
    let written_mib = || {
        let io = std::fs::read_to_string("/proc/self/io").unwrap();
        let bytes = io.lines().find_map(|l| l.strip_prefix("write_bytes: "));
        bytes.unwrap().parse::<u64>().unwrap() >> 20
    };
    for (run, (per_byte, run_limit)) in variants.into_iter().enumerate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path().join("db"), EngineType::EthrexDbHybrid).expect("store");
        let mut staging = SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("staging");
        let written_before = written_mib();
        // In the byte-shard of the first shard that is released last.
        let large = H256::repeat_byte(0x0f);
        if let Some(limit) = run_limit {
            staging.storage_run_limit = limit;
            for part in 0..large_slots.div_ceil(200_000) {
                let slots = (0..200_000u64).map(|i| {
                    (
                        large,
                        keccak([part, i].map(u64::to_be_bytes).concat()),
                        U256::one(),
                    )
                });
                staging
                    .write_storage_batch(0, slots.collect())
                    .expect("large");
            }
        }
        let staging = Arc::new(staging);
        let clear_ms = std::sync::atomic::AtomicU64::new(0);
        let mut keys: Vec<Vec<H256>> = Vec::with_capacity(SHARD_COUNT);
        for (shard, batch) in partition_accounts_by_shard(accounts.clone())
            .into_iter()
            .enumerate()
        {
            let mut shard_keys: Vec<H256> = batch.iter().map(|(k, _)| *k).collect();
            shard_keys.sort_unstable();
            keys.push(shard_keys);
            staging.write_account_batch(shard, batch).expect("accounts");
        }
        let (root, _) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("root");
        let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
        let coord =
            StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, guard)
                .expect("try_open")
                .expect("Some");
        assert!(coord.is_background_active(), "needs background workers");
        let coord = std::sync::Mutex::new(coord);
        let write_ms = std::sync::Mutex::new(Vec::<u128>::new());

        let start = Instant::now();
        let wave_time = download / u32::try_from(shards.div_ceil(WAVE)).unwrap();
        tokio::task::block_in_place(|| {
            for (wave, wave_keys) in keys.chunks(WAVE).enumerate() {
                let wave_start = start + wave_time * u32::try_from(wave).unwrap();
                std::thread::scope(|scope| {
                    for (offset, shard_keys) in wave_keys.iter().enumerate() {
                        let (staging, coord, slots) = (&staging, &coord, &slots);
                        let (write_ms, clear_ms) = (&write_ms, &clear_ms);
                        scope.spawn(move || {
                            let shard = wave * WAVE + offset;
                            let batches = shard_keys.len().div_ceil(CONTRACTS_PER_BATCH);
                            let mut released = 0u8;
                            for (i, batch) in shard_keys.chunks(CONTRACTS_PER_BATCH).enumerate() {
                                let entries = batch
                                    .iter()
                                    .flat_map(|&acct| slots.iter().map(move |&(s, v)| (acct, s, v)))
                                    .collect();
                                let write_start = Instant::now();
                                staging
                                    .write_storage_batch_sorted_mode(shard, entries, false)
                                    .expect("write slots");
                                write_ms
                                    .lock()
                                    .unwrap()
                                    .push(write_start.elapsed().as_millis());
                                // A byte-shard is released only once its last slots "arrived".
                                let due =
                                    wave_start + wave_time.mul_f64((i + 1) as f64 / batches as f64);
                                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                                let last = i + 1 == batches;
                                if last && shard == 0 && run_limit.is_some() {
                                    let started = Instant::now();
                                    staging
                                        .clear_accounts_storage_for_replacement_batch(0, &[large])
                                        .expect("clear");
                                    clear_ms.store(
                                        started.elapsed().as_millis() as u64,
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                }
                                let passed = if last {
                                    16
                                } else if per_byte {
                                    shard_keys[(i + 1) * CONTRACTS_PER_BATCH].0[0] & 0x0f
                                } else {
                                    0
                                };
                                if passed > released {
                                    let base = u8::try_from(shard).unwrap() << 4;
                                    let ready = (released..passed).map(|b| base + b).collect();
                                    coord
                                        .lock()
                                        .unwrap()
                                        .submit_quiescent_byte_shards(shard, ready);
                                    released = passed;
                                }
                            }
                        });
                    }
                });
            }
        });
        let download_ms = start.elapsed().as_millis();
        let mut coord = coord.into_inner().unwrap();
        coord.pause_bg_workers_async().await.expect("pause");
        let commit = Instant::now();
        if run_limit.is_some() {
            staging
                .commit_manifest(
                    H256::zero(),
                    true,
                    1,
                    H256::zero(),
                    root,
                    &Default::default(),
                )
                .expect("checkpoint");
        }
        let commit_ms = commit.elapsed().as_millis();
        let staging_written = written_mib() - written_before;
        let tail = Instant::now();
        let (staged, stats) = tokio::task::spawn_blocking(move || {
            coord.finish_with_stats(100, keccak(b"overlap-bench"), root, None)
        })
        .await
        .expect("join")
        .expect("finish");
        let tail_ms = tail.elapsed().as_millis();
        assert_eq!(staged.computed_root(), root);
        let mut write_ms = write_ms.into_inner().unwrap();
        write_ms.sort_unstable();
        let slow = write_ms.iter().filter(|&&ms| ms >= 1_000).count();
        let p99 = write_ms[write_ms.len() * 99 / 100];
        let max = write_ms.last().copied().unwrap_or_default();
        eprintln!(
            "v6_overlap run={run} run_limit={run_limit:?} clear_ms={} commit_ms={commit_ms} written_before_tail_mib={staging_written} release={} slots={} download_ms={download_ms} tail_ms={tail_ms} write_p99_ms={p99} write_max_ms={max} writes_over_1s={slow} pre_built={} burst={} dirty={}",
            clear_ms.load(std::sync::atomic::Ordering::Relaxed),
            if per_byte { "byte" } else { "top" },
            accounts.len() * SLOTS_PER_CONTRACT,
            stats.pre_built_shards,
            stats.burst_shards,
            stats.dirty_rebuilt_shards,
        );
        drop(staged);
    }
}

#[tokio::test]
async fn streaming_v6_bulk_coordinator_abort_cleans_staging_and_rejects_missing_code() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, StreamingV6BulkCoordinator,
    };
    use crate::sync::snap_cycle_barrier;

    let dir = tempfile::tempdir().expect("tempdir");
    let store_dir = dir.path().join("ethrexdb_stream_abort");
    let store = Store::new(&store_dir, EngineType::EthrexDbHybrid).expect("open EthrexDB store");
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open"));

    let missing_code_hash = keccak(b"missing-contract-bytecode");
    let mut key = [0u8; 32];
    key[0] = 0x01;
    let acct_hash = H256::from(key);
    staging
        .write_account_batch(
            0,
            vec![(
                acct_hash,
                AccountState {
                    nonce: 1,
                    balance: U256::from(123u64),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: missing_code_hash,
                },
            )],
        )
        .expect("write acct");
    let (root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("root");

    let count_staging_files = || -> usize {
        std::fs::read_dir(&store_dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("ethrexdb.dat.staging.")
            })
            .count()
    };

    // 1. Open and abort cleanly: zero leaked `ethrexdb.dat.staging.*` files.
    let g1 = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let coord1 = StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, g1)
        .expect("try_open 1")
        .expect("Some");
    assert!(count_staging_files() >= 1);
    coord1.abort_async().await.expect("healthy staging");
    assert_eq!(count_staging_files(), 0);

    // 2. Pre-build shard 0x01 in background (where verify_codes=false), then finish without a
    //    verified `ReconciledFlatBytecodes` token: MUST fail closed on missing bytecode!
    let g2 = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord2 = StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, g2)
        .expect("try_open 2")
        .expect("Some");
    let _ = coord2.submit_quiescent_byte_shards(0, (0u8..16).collect());
    if coord2.is_background_active() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while coord2.pre_built_count() < 16 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    coord2
        .pause_bg_workers_async()
        .await
        .expect("pause bg workers");
    let res = tokio::task::spawn_blocking(move || {
        coord2.finish(101, keccak(b"missing-code-block"), root, None)
    })
    .await
    .expect("join finish 2");
    let err_msg = match res {
        Ok(_) => panic!("finish MUST reject missing bytecode even for background pre-built shards"),
        Err(err) => err.to_string(),
    };
    assert!(
        err_msg.contains("missing or corrupt bytecode"),
        "expected missing/corrupt bytecode error, got: {err_msg}"
    );
    assert_eq!(count_staging_files(), 0);
}

#[tokio::test]
async fn streaming_v6_bulk_coordinator_drop_and_cancel_hold_cycle_barrier_until_workers_exit() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, StreamingV6BulkCoordinator,
    };
    use crate::sync::{snap_cycle_barrier, wait_for_snap_cycle_barrier};

    let dir = tempfile::tempdir().expect("tempdir");
    let store_dir = dir.path().join("ethrexdb_stream_cancel");
    let store = Store::new(&store_dir, EngineType::EthrexDbHybrid).expect("open EthrexDB store");
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open"));
    let (root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("empty root");

    // Open coordinator with cycle_guard: while workers are alive, `wait_for_snap_cycle_barrier`
    // MUST remain blocked; after dropping on Tokio runtime thread (non-blocking Drop!), workers
    // exit cleanly, staging file unlinks, and `wait_for_snap_cycle_barrier` completes!
    let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord =
        StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, guard)
            .expect("try_open")
            .expect("Some");
    if coord.is_background_active() {
        assert!(coord.submit_quiescent_byte_shards(0, (0u8..16).collect()));
    }

    let barrier_dir = dir.path().to_path_buf();
    let waiter = tokio::spawn(async move {
        wait_for_snap_cycle_barrier(&barrier_dir).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !waiter.is_finished(),
        "next cycle MUST stay blocked while StreamingV6BulkCoordinator is alive"
    );

    // Drop coordinator directly on Tokio executor thread (exercises non-blocking Drop + worker-owned
    // cycle_guard release!).
    drop(coord);
    tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("wait_for_snap_cycle_barrier must unblock after worker exit")
        .expect("waiter task ok");

    let left = std::fs::read_dir(&store_dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("ethrexdb.dat.staging.")
        })
        .count();
    assert_eq!(left, 0, "dropped coordinator must unlink staging file");
}

#[tokio::test]
async fn streaming_v6_bulk_coordinator_cancel_during_pause_holds_cycle_barrier_until_worker_exits()
{
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, StreamingV6BulkCoordinator,
    };
    use crate::sync::{snap_cycle_barrier, wait_for_snap_cycle_barrier};

    let dir = tempfile::tempdir().expect("tempdir");
    let store_dir = dir.path().join("ethrexdb_stream_cancel_pause");
    let store = Store::new(&store_dir, EngineType::EthrexDbHybrid).expect("open EthrexDB store");
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open"));
    let (root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("empty root");

    let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord =
        StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, guard)
            .expect("try_open")
            .expect("Some");
    if !coord.is_background_active() {
        return;
    }

    // Hold `account_io_locks[0]` on a helper OS thread so the background worker deterministically
    // blocks inside `flush_and_compact_shard_for_ingest(0)` across cancellation of
    // `pause_bg_workers_async` without holding a `std::sync::MutexGuard` across `.await`!
    let release_io_lock = staging.hold_account_io_lock_for_test(0);
    let dequeued = coord.compaction_dequeued_notify();
    let notified = dequeued.notified();
    assert!(coord.submit_quiescent_byte_shards(0, (0u8..16).collect()));
    tokio::time::timeout(std::time::Duration::from_secs(5), notified)
        .await
        .expect("worker must dequeue compaction before pause cancellation");

    // Start `pause_bg_workers_async` (which moves `handles` into `spawn_blocking`) and CANCEL it
    // mid-await, then drop `coord`!
    let pause_res = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        coord.pause_bg_workers_async(),
    )
    .await;
    assert!(
        pause_res.is_err(),
        "pause_bg_workers_async must still be waiting while worker is blocked in compaction"
    );
    drop(coord);

    // P0-1 regression check: EVEN AFTER cancelling `pause_bg_workers_async` AND dropping `coord`,
    // `wait_for_snap_cycle_barrier` MUST remain blocked while the worker holds `account_io_locks[0]`!
    let barrier_dir = dir.path().to_path_buf();
    let waiter = tokio::spawn(async move {
        wait_for_snap_cycle_barrier(&barrier_dir).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(
        !waiter.is_finished(),
        "next sync cycle MUST remain blocked until the cancelled background worker exits compaction"
    );

    // Release the compaction lock -> worker exits, releases its cycle_guard, staging unlinks,
    // and the next cycle barrier unblocks immediately!
    drop(release_io_lock);
    tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("cycle barrier must unblock once worker exits compaction")
        .expect("waiter ok");

    // Wait briefly for the detached Drop cleanup closure to finish unlinking `.staging.*`.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let left = std::fs::read_dir(&store_dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("ethrexdb.dat.staging.")
            })
            .count();
        if left == 0 || std::time::Instant::now() >= deadline {
            assert_eq!(left, 0, "cancelled pause + Drop must unlink staging file");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Regression test for Pass #4 P1-1: corrupting an `ethrexdb.code` backing record AFTER a
/// legitimate `ReconciledFlatBytecodes` token has been issued (while valid bytes remain cached
/// in CodeSlab's SIEVE RAM cache) MUST be caught fail-closed by `StreamingV6BulkCoordinator::finish`.
#[tokio::test]
async fn streaming_v6_finish_rejects_code_slab_corruption_after_reconciliation_token() {
    use super::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, ReconciledFlatBytecodes, SnapFlatStaging,
        StreamingV6BulkCoordinator, V6_SHARD_COUNT, VerifiedCodeSet, update_shard_code_commitment,
    };
    use crate::sync::snap_cycle_barrier;
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().expect("tempdir");
    let store_dir = dir.path().join("ethrexdb_post_token_corrupt");
    let mut store_cfg = ethrex_storage::StoreConfig::with_history_cache_size(4 * 1024 * 1024);
    store_cfg.ethrexdb.code_slab = Some(true);
    let store = Store::new_with_config(&store_dir, EngineType::EthrexDbPureRust, store_cfg)
        .expect("open EthrexDB store with CodeSlab");
    let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open"));

    let code_bytes = Bytes::from_static(b"post-reconciliation-corrupt-test-bytecode-0x6000");
    let code_hash = keccak(&code_bytes);
    store
        .add_account_code(ethrex_common::types::Code::from_bytecode(
            code_bytes,
            &ethrex_crypto::NativeCrypto,
        ))
        .await
        .expect("persist bytecode");
    // Commit the record before corrupting it. Recovery can legitimately truncate an
    // uncommitted torn tail, which would exercise missing code instead of cold-cache corruption.
    store.flush_code_slab().expect("commit code slab");

    let mut key = [0u8; 32];
    key[0] = 0x05;
    let acct_hash = H256::from(key);
    staging
        .write_account_batch(
            0,
            vec![(
                acct_hash,
                AccountState {
                    nonce: 1,
                    balance: U256::from(555u64),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash,
                },
            )],
        )
        .expect("write acct");
    let (root, _) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("root");

    let guard = Arc::new(snap_cycle_barrier(dir.path()).read_owned().await);
    let mut coord =
        StreamingV6BulkCoordinator::try_open(store.clone(), staging.clone(), root, guard)
            .expect("try_open")
            .expect("Some");
    if coord.is_background_active() {
        assert!(coord.submit_quiescent_byte_shards(0, (0u8..16).collect()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while coord.pre_built_count() < 16 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    coord
        .pause_bg_workers_async()
        .await
        .expect("pause bg workers");

    // Issue a legitimate, owner-bound, commitment-matched `ReconciledFlatBytecodes` token BEFORE
    // corrupting the backing `ethrexdb.code` file.
    let mut commitments = vec![[0u8; 32]; V6_SHARD_COUNT].into_boxed_slice();
    let empty_digest: [u8; 32] = Sha256::new().finalize().into();
    commitments.fill(empty_digest);
    let mut h5 = Sha256::new();
    update_shard_code_commitment(&mut h5, acct_hash, code_hash);
    commitments[0x05] = h5.finalize().into();
    let verified = Arc::new(VerifiedCodeSet::new());
    verified.insert(code_hash);
    let gens = staging.all_byte_shard_gens();
    assert!(
        store
            .verify_account_code_integrity(code_hash)
            .expect("cached verify before corruption")
    );
    store
        .scrub_code_slab_on_disk()
        .expect("scrub passes before corruption");
    let token = ReconciledFlatBytecodes::from_verified_reconciliation(
        1,
        verified,
        staging.instance_id(),
        store.backend_instance_token(),
        commitments,
        Some(gens),
    );

    // Now corrupt a byte inside the backing `ethrexdb.code` payload AFTER token issuance while
    // SIEVE RAM cache still serves the valid code!
    let code_path = store_dir.join("ethrexdb.code");
    let mut raw = std::fs::read(&code_path).expect("read ethrexdb.code");
    let last_idx = raw.len().saturating_sub(1);
    raw[last_idx] ^= 0xff;
    std::fs::write(&code_path, &raw).expect("corrupt ethrexdb.code");
    assert!(
        store
            .verify_account_code_integrity(code_hash)
            .expect("cached verify"),
        "SIEVE RAM cache still reports valid code before uncached scrub"
    );

    let res = tokio::task::spawn_blocking(move || {
        coord.finish(102, keccak(b"post-token-corrupt-block"), root, Some(token))
    })
    .await
    .expect("join finish");
    let err = match res {
        Ok(_) => panic!(
            "finish MUST run uncached CodeSlab::scrub_all() after burst and reject post-token corruption"
        ),
        Err(err) => err,
    };
    assert!(
        !err.is_recoverable(),
        "persistent CodeSlab corruption MUST be classified non-recoverable, got: {err:?}"
    );

    // Also verify cold-cache burst corruption (Pass #6 P1): reopen store with an empty SIEVE RAM
    // cache and run burst-only `finish(..., None)` — cold-cache CRC32C/integrity read failure MUST
    // ALSO be classified non-recoverable (`!err.is_recoverable()`)!
    // Restore before reopening. Recovery can legitimately truncate an uncommitted
    // torn tail. Inject the fault after open so the cold read sees a corrupt record.
    raw[last_idx] ^= 0xff;
    std::fs::write(&code_path, &raw).expect("restore slab before reopening");
    drop(store);
    let mut cold_cfg = ethrex_storage::StoreConfig::with_history_cache_size(4 * 1024 * 1024);
    cold_cfg.ethrexdb.code_slab = Some(true);
    let cold_store = Store::new_with_config(&store_dir, EngineType::EthrexDbPureRust, cold_cfg)
        .expect("reopen cold EthrexDB store");
    raw[last_idx] ^= 0xff;
    std::fs::write(&code_path, &raw).expect("corrupt code before cold read");
    let cold_staging = staging.clone();
    let cold_res = tokio::task::spawn_blocking(move || {
        let burst = StreamingV6BulkCoordinator::open_burst_only(cold_store, cold_staging, root)?;
        burst.finish(103, keccak(b"cold-cache-corrupt-block"), root, None)
    })
    .await
    .expect("join cold finish");
    let cold_err = match cold_res {
        Ok(_) => panic!("cold-cache corrupt CodeSlab record MUST fail closed"),
        Err(err) => err,
    };
    assert!(
        !cold_err.is_recoverable(),
        "cold-cache CodeSlab corruption MUST be classified non-recoverable, got: {cold_err:?}"
    );
}

/// Storage downloaded while the state heals to a new pivot is kept for contracts the heal leaves
/// alone and not for the ones it changes or empties. Bulk storage finishes the rest, and the
/// build must reproduce the exact state root of the new pivot.
#[tokio::test]
async fn storage_downloaded_during_state_heal_reproduces_new_pivot_root() {
    use crate::sync::AccountStorageRoots;
    use crate::sync::code_collector::CodeHashCollector;
    use crate::sync::flat_healing::{FlatHealingTimings, heal_flat_state_wrap};
    use crate::sync::flat_staging::{
        ACCOUNT_HASH_CACHE_DEPTH, SnapFlatStaging, VerifiedCodeSet, partition_accounts_by_shard,
    };
    use crate::sync::storage_ingest::{
        CleanEmptyScope, StagingPendingStorageCursor, StateHealStorageOverlap,
        StorageRangeDeferralMode, stream_storage_ranges_flat_with_cursor,
    };
    use ethrex_common::types::Code;

    let dir = tempfile::tempdir().expect("tempdir");
    let genesis = load_l1_genesis_clean();
    let code = Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0x55, 0x00]);
    let addrs: Vec<Address> = (0u64..60)
        .map(|i| Address::from_low_u64_be(0x8100 + i))
        .collect();
    let (changed, emptied) = (addrs[7], addrs[23]);
    let alloc: BTreeMap<Address, GenesisAccount> = addrs
        .iter()
        .zip(1u64..)
        .map(|(&addr, i)| {
            let account = GenesisAccount {
                balance: U256::from(i),
                nonce: 1,
                code: code.clone(),
                storage: (1u64..=5)
                    .map(|slot| (U256::from(slot), U256::from(i * 100 + slot)))
                    .collect(),
            };
            (addr, account)
        })
        .collect();

    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    let mut p1_block = genesis.get_block();
    p1_block.header.parent_hash = p1_block.hash();
    p1_block.header.number = 1;
    p1_block.header.timestamp = current_unix_time();
    p1_block.header.state_root = provider
        .setup_genesis_state_trie(alloc)
        .await
        .expect("p1 trie");
    p1_block.header.hash = Default::default();
    let p1_hash = p1_block.hash();
    provider.add_block(p1_block.clone()).await.expect("add p1");
    provider
        .forkchoice_update(vec![(1, p1_hash)], 1, p1_hash, None, None)
        .await
        .expect("fcu p1");

    let update = |address, added_storage| ethrex_common::types::AccountUpdate {
        address,
        removed: false,
        info: None,
        code: None,
        added_storage,
        removed_storage: false,
    };
    let applied = provider
        .apply_account_updates_batch(
            p1_hash,
            &[
                update(
                    changed,
                    [(H256::from_low_u64_be(1), U256::from(99_999))]
                        .into_iter()
                        .collect(),
                ),
                update(
                    emptied,
                    (1u64..=5)
                        .map(|slot| (H256::from_low_u64_be(slot), U256::zero()))
                        .collect(),
                ),
            ],
        )
        .expect("apply p2")
        .expect("p2 updates");
    let mut p2_block = genesis.get_block();
    p2_block.header.parent_hash = p1_hash;
    p2_block.header.number = 2;
    p2_block.header.timestamp = current_unix_time();
    p2_block.header.state_root = applied.state_trie_hash;
    p2_block.header.hash = Default::default();
    let p2_hash = p2_block.hash();
    let p2_root = p2_block.header.state_root;
    provider
        .store_block_updates(ethrex_storage::UpdateBatch {
            account_updates: applied.state_updates,
            storage_updates: applied.storage_updates,
            wiped_storages: applied.wiped_storages,
            receipts: vec![(p2_hash, vec![])],
            blocks: vec![p2_block.clone()],
            code_updates: applied.code_updates,
            commit_depth: None,
            wait_for_flush: false,
        })
        .expect("store p2 updates");
    provider
        .forkchoice_update(vec![(2, p2_hash)], 2, p2_hash, None, None)
        .await
        .expect("fcu p2");

    let staging =
        Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("staging"));
    let p1_accounts: Vec<_> = addrs
        .iter()
        .map(|addr| {
            let hash = keccak(addr.as_bytes());
            let state = provider
                .get_account_state_by_root_and_acc_hash(p1_block.header.state_root, hash)
                .expect("p1 account")
                .expect("present");
            (hash, state)
        })
        .collect();
    for (shard, entries) in partition_accounts_by_shard(p1_accounts)
        .into_iter()
        .enumerate()
    {
        staging
            .write_account_batch(shard, entries)
            .expect("write accounts");
    }

    let server = p2p_context(73, provider.clone());
    server.blockchain.set_synced();
    let server_node = server.local_node.clone();
    let server_handle = tokio::spawn(serve_p2p_requests(server));
    let mut client_store = open_hybrid_store(&dir.path().join("client"));
    client_store
        .add_initial_state(genesis)
        .await
        .expect("client genesis");
    client_store
        .add_account_code(Code::from_bytecode(code, &ethrex_crypto::NativeCrypto))
        .await
        .expect("add code");
    let client_ctx = p2p_context(74, client_store.clone());
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect");
    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);

    let mut roots = AccountStorageRoots::default();
    let mut cursor = StagingPendingStorageCursor::new();
    let (_, mut index) = staging
        .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
        .expect("hash index");
    std::fs::create_dir_all(dir.path().join("codes")).expect("codes dir");
    let mut codes = CodeHashCollector::new(dir.path().join("codes"));

    let overlap =
        StateHealStorageOverlap::start(&peers, &p2_block.header, &staging, &cursor, &mut roots)
            .await
            .expect("start overlap")
            .expect("contracts to download");
    // Queue an exclusive cleanup waiter between starting the overlap and the first
    // blocking heal job. A second read acquisition would now deadlock the heal.
    let mut cleanup = Box::pin(super::snap_cycle_barrier(dir.path()).write_owned());
    tokio::select! {
        biased;
        _ = &mut cleanup => panic!("overlap must hold the cycle guard"),
        _ = std::future::ready(()) => {}
    }
    roots.initial_bulk_cursor = Some((cursor.position(), true));
    let healed = tokio::time::timeout(
        Duration::from_secs(10),
        overlap.during_heal(heal_flat_state_wrap(
            p2_root,
            &staging,
            &mut index,
            &peers,
            current_unix_time() + 60,
            &mut 0,
            &mut roots,
            &mut codes,
            &mut FlatHealingTimings::default(),
        )),
    )
    .await
    .expect("queued cleanup must not block healing")
    .expect("state heal");
    drop(cleanup);
    assert!(healed);
    roots.initial_bulk_cursor = None;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let stats = overlap
        .finish(&staging, &mut roots)
        .await
        .expect("finish overlap");
    assert_eq!(
        stats.accounts_completed, 58,
        "one changed contract must not fail the rest of its batch"
    );
    for addr in [changed, emptied] {
        let hash = keccak(addr.as_bytes());
        assert_eq!(roots.verified_storage_roots.get(&hash), None);
    }

    let bulk = stream_storage_ranges_flat_with_cursor(
        &mut peers,
        &mut roots,
        Some(&mut cursor),
        &p2_block.header,
        &staging,
        StorageRangeDeferralMode::FreshRootsInitialBulk,
        true,
        CleanEmptyScope::All,
    )
    .await
    .expect("bulk storage");
    server_handle.abort();
    assert_eq!(bulk.accounts_reused, 58);
    assert_eq!(
        bulk.accounts_completed, 1,
        "only the changed contract is left"
    );

    let computed = staging
        .ingest_into_ethrexdb_v6_with_verified_codes(
            &client_store,
            2,
            p2_hash,
            p2_root,
            Some(Arc::new(VerifiedCodeSet::new())),
        )
        .expect("v6 ingest");
    assert_eq!(computed, p2_root);
}
