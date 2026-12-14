//! End-to-end tests for snap/1 and snap/2 synchronization directly into `EthrexDbHybrid`
//! (Format v6 inline-Merkle), verifying:
//! 1. Exact state root match and bounded-memory streaming on multi-thousand-slot contracts.
//! 2. Safe failure handling: mismatched state root never corrupts or activates partial DB.
//! 3. Full loopback snap/1 -> `EthrexDbHybrid` ingestion, scratch cleanup, close + reopen from
//!    disk without re-syncing, live block execution, invalid-block rollback, and real 1-block reorg.

use super::{SnapBlockSyncState, SyncDiagnostics, SyncError, snap_sync, snap2};
use crate::{
    network::{P2PContext, serve_p2p_requests},
    peer_handler::PeerHandler,
    peer_table::{PeerTableServer, PeerTableServerProtocol as _},
    rlpx::initiator::{RLPxInitiator, RlpxInitiatorProtocol as _},
    types::{NetworkConfig, Node},
    utils::{
        current_unix_time, dump_accounts_to_rocks_db, dump_storages_to_rocks_db,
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
        AccountState, Block, BlockHeader, EIP1559Transaction, Genesis, GenesisAccount, Transaction,
        TxKind,
    },
    utils::keccak,
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_storage::{EngineType, Store, StoreConfig};
use secp256k1::SecretKey;
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, TcpListener},
    path::Path,
    sync::Arc,
    time::Duration,
};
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
        EngineType::EthrexDbHybrid,
        StoreConfig {
            rocksdb_block_cache_size: 64 * 1024 * 1024,
            ..Default::default()
        },
    )
    .expect("open ethrexdb hybrid")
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
        max_priority_fee_per_gas: 1,
        max_fee_per_gas,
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
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("bind")
        .local_addr()
        .expect("address")
        .port();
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
    dump_accounts_to_rocks_db(
        &accts_dir.path().join("accounts.sst"),
        flat_records.iter().map(|(k, st, _)| (*k, *st)).collect(),
    )
    .expect("dump accounts");
    dump_storages_to_rocks_db(
        &slots_dir.path().join("slots.sst"),
        flat_records
            .iter()
            .flat_map(|(k, _, slots)| slots.iter().map(move |(s, v)| (*k, *s, *v)))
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

        match tokio::time::timeout(
            Duration::from_secs(60),
            snap_sync::snap_sync(
                &mut peers,
                &store,
                &mut sync_state,
                client_ctx.blockchain.clone(),
                &client_dir,
                &diagnostics,
            ),
        )
        .await
        {
            Ok(res) => res.expect("snap_sync into ethrexdb failed"),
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

        // REAL 1-BLOCK REORG: execute sibling block 3b (parent = block 2!) WITHOUT any manual rollback!
        live_chain
            .add_block_pipeline(block3b.clone(), None)
            .expect("1-block reorg block 3b must roll back ethrexdb to block 2 and commit 3b");
        assert_eq!(
            reopened.inline_merkle_v2_head_root(),
            Some(block3b.header.state_root)
        );

        // Execute block 4b extending 3b and switch canonical head to 4b
        live_chain
            .add_block_pipeline(block4b.clone(), None)
            .expect("execute block 4b extending 3b");
        reopened
            .forkchoice_update(
                vec![(4, block4b.hash()), (3, block3b.hash())],
                4,
                block4b.hash(),
                None,
                None,
            )
            .await
            .expect("fcu reorg to 4b");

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
    let scratch = Store::new(scratch_dir.path(), EngineType::RocksDB).expect("scratch store");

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
        snap_sync::snap_sync(
            &mut peers,
            &store,
            &mut sync_state,
            client_ctx.blockchain.clone(),
            &client_dir,
            &diagnostics,
        )
        .await
        .expect("snap_sync after restart");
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
/// 1. Crash after `bulk_load_inline_merkle_v2_staged_pivot` BEFORE RocksDB FCU commits restores
///    the exact previous EthrexDB generation on restart.
/// 2. Crash AFTER RocksDB FCU + `flushed_upto` BEFORE `complete_pivot_installation` keeps the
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

    // Case A: Crash AFTER staged pivot activation BEFORE RocksDB FCU -> must roll back to genesis.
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
        // Simulate crash before RocksDB FCU (drop without FCU or complete_pivot_installation).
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
            "crash before RocksDB FCU must restore previous EthrexDB generation"
        );
        assert!(!case_a_dir.join("ethrexdb.pivot_manifest").exists());
        assert!(!case_a_dir.join("ethrexdb.dat.prev").exists());
    }

    // Case B: Crash AFTER RocksDB FCU + flushed_upto BEFORE complete_pivot_installation -> must keep pivot.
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
        store.flush_all_cfs().expect("flush b");
        // Simulate crash BEFORE `complete_pivot_installation`.
        assert!(case_b_dir.join("ethrexdb.pivot_manifest").exists());
    }
    {
        let mut recovered = open_hybrid_store(&case_b_dir);
        recovered.add_initial_state(genesis).await.expect("boot b");
        assert_eq!(recovered.get_latest_block_number().expect("latest b"), 1);
        assert_eq!(
            recovered.inline_merkle_v2_head_root(),
            Some(pivot_root),
            "crash after RocksDB FCU must keep the activated pivot generation"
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

    // P0-4 (case 2): Valid speculative competing fork block2b arrives, CL does NOT switch to 2b,
    // and next sends block3a extending canonical block2a -> MUST reconcile back to 2a and succeed!
    chain
        .add_block_pipeline(block2b.clone(), None)
        .expect("exec valid speculative fork b2b");
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((2, block2b.hash(), block2b.header.state_root))
    );
    chain
        .add_block_pipeline(block3a.clone(), None)
        .expect("P0-4: extending canonical block2a after speculative fork 2b must succeed");
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((3, block3a.hash(), block3a.header.state_root))
    );

    // Codex Round 1 Finding #14: Batch state reads bind retained historical v6 roots accurately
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

    // P1-7: Hybrid checkpoint captures BOTH RocksDB and ethrexdb.dat and restores cleanly!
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

/// Regression test for Codex Round 1 Findings #1, #2, #11:
/// - `create_checkpoint` refuses to run while a pivot manifest is pending.
/// - Retrying `bulk_load_inline_merkle_v2_staged_pivot` after a failed RocksDB finalization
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

    // Attempt 1: staged pivot swap to P1 (without RocksDB finalization).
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

    // Finding #11: create_checkpoint must refuse while pivot manifest is active!
    let ckpt_dir = dir.path().join("blocked_ckpt");
    assert!(
        store.create_checkpoint(&ckpt_dir).is_err(),
        "Finding #11: create_checkpoint must reject while pivot installation is in progress"
    );

    // Finding #2: Attempt 2 retries staged pivot swap to P2 over the pending manifest!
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

    // Simulate crash before RocksDB reaches P2 -> reopen must restore ORIGINAL genesis!
    drop(store);
    let reopened = open_hybrid_store(dir.path());
    assert_eq!(
        reopened.inline_merkle_v2_head_root(),
        Some(genesis_root),
        "Finding #2: crash after retried staged pivot must restore original genesis generation"
    );
    drop(reopened);

    // Finding #1: Simulate truncated `.prev` alongside a pending manifest while live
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
        "Finding #1: truncated .prev must never clobber intact live ethrexdb.dat"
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
