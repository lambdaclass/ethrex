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
use ethrex_storage::{EngineType, Store};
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
    let mut store = Store::new(&client_dir, EngineType::EthrexDbHybrid).expect("open ethrexdb");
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
    let reopened = Store::new(&client_dir, EngineType::EthrexDbHybrid).expect("reopen ethrexdb");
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
    let mut store = Store::new(&client_dir, EngineType::EthrexDbHybrid).expect("open ethrexdb");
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
    let reopened = Store::new(&client_dir, EngineType::EthrexDbHybrid).expect("reopen");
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
        let mut store = Store::new(&client_dir, EngineType::EthrexDbHybrid).expect("open client");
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
        let mut reopened =
            Store::new(&client_dir, EngineType::EthrexDbHybrid).expect("reopen client");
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

        let final_store =
            Store::new(&client_dir, EngineType::EthrexDbHybrid).expect("final reopen");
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
