//! Integration tests for EthrexDB v6 (`EngineType::EthrexDbHybrid`) paired with an attached
//! `RocksDbArchiveStore` (`ArchiveMode::Plain`).
//!
//! Covers:
//! 1. Full lifecycle across multiple checkpoints and reopen (`state_view_at` across `0..=N`).
//! 2. Wipe-safe storage history (`SELFDESTRUCT` / recreated contracts + genesis storage slots).
//! 3. 3-DB crash reconciliation (speculative archive writes rolled back on startup, and
//!    uncheckpointed EthrexDB v6 lag replayed cleanly into archive on restart).
//! 4. Post-Merge retention (`--history.chain postmerge`) replay-buffer pruning after
//!    EthrexDB v6 + Archive checkpoint.
//! 5. Pre-Byzantium intermediate per-transaction receipt state roots on EthrexDB v6.

mod common;

use std::{collections::BTreeMap, path::Path, sync::Arc};

use bytes::Bytes;
use common::{load_genesis, sender_address};
use ethrex_archive::{ArchiveMode, RocksDbArchiveStore};
use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Address, H160, H256, U256,
    constants::EMPTY_TRIE_HASH,
    types::{
        Block, BlockBody, BlockHeader, ChainConfig, EIP1559Transaction, Genesis, GenesisAccount,
        LegacyTransaction, Transaction, TxKind, compute_receipts_root_and_logs_bloom,
        compute_transactions_root,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{
    ArchiveBackend, ArchiveCommitLayer, EngineType, IntermediateStateRoots, Store, StoreConfig,
    api::tables::FULLSYNC_REPLAY,
};
use ethrex_vm::Evm;
use secp256k1::SecretKey;

const TEST_BLOCK_CACHE: usize = 32 * 1024 * 1024;

/// SHA-256 of empty bytes (`EMPTY_REQUESTS_HASH` per EIP-7685).
fn empty_requests_hash() -> H256 {
    H256::from_slice(&[
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ])
}

fn key_for(seed: u8) -> SecretKey {
    SecretKey::from_byte_array(&[seed; 32]).expect("valid secret key")
}

fn addr_for(seed: u8) -> Address {
    sender_address(&key_for(seed))
}

fn open_v6_store(dir: &Path) -> (Store, Arc<RocksDbArchiveStore>) {
    let archive = Arc::new(
        RocksDbArchiveStore::open(dir.join("archive"), ArchiveMode::Plain)
            .expect("open plain archive"),
    );
    let config = StoreConfig {
        archive: Some(archive.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    };
    let store = Store::new_with_config(dir.join("db"), EngineType::EthrexDbHybrid, config)
        .expect("open EthrexDB v6 store with archive");
    assert!(store.is_inline_merkle_v2(), "expected EthrexDB v6 backend");
    (store, archive)
}

async fn new_v6_node(dir: &Path, genesis: Genesis) -> (Store, Arc<RocksDbArchiveStore>) {
    let (mut store, archive) = open_v6_store(dir);
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    assert!(
        store.flatkeyvalue_fully_generated().expect("fkv marker"),
        "EthrexDB v6 must report flat state complete immediately"
    );
    (store, archive)
}

fn sign_eip1559_tx(
    chain_id: u64,
    nonce: u64,
    to: TxKind,
    value: U256,
    data: Bytes,
    gas_limit: u64,
    key_byte: u8,
) -> Transaction {
    let key = key_for(key_byte);
    let tx = EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(10_000_000_000u64),
        gas_limit,
        to,
        value,
        data,
        ..Default::default()
    };
    common::sign(tx, &key)
}

fn sign_legacy_tx(
    nonce: u64,
    to: TxKind,
    value: U256,
    data: Bytes,
    gas_limit: u64,
    key_byte: u8,
) -> Transaction {
    use ethrex_common::utils::keccak;
    use ethrex_rlp::encode::PayloadRLPEncode;
    let key = key_for(key_byte);
    let mut tx = LegacyTransaction {
        nonce,
        gas_price: U256::from(20_000_000_000u64),
        gas: gas_limit,
        to,
        value,
        data,
        ..Default::default()
    };
    let hash = keccak(&tx.encode_payload_to_vec());
    let msg = secp256k1::Message::from_digest(hash.0);
    let (recovery_id, sig) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&msg, &key)
        .serialize_compact();
    tx.v = U256::from(27u8 + u8::try_from(i32::from(recovery_id)).expect("rec id"));
    tx.r = U256::from_big_endian(&sig[..32]);
    tx.s = U256::from_big_endian(&sig[32..]);
    Transaction::LegacyTransaction(tx)
}

/// Builds a valid block on top of `parent` by dry-run executing `txs` against `store`
/// (using a read-only VM DB + `IntermediateStateRoots`) so `gas_used`, `receipts_root`,
/// `logs_bloom`, and `state_root` match consensus execution exactly.
fn build_executed_block(
    store: &Store,
    parent: &BlockHeader,
    txs: Vec<Transaction>,
    coinbase: Address,
    difficulty: U256,
) -> Block {
    let chain_config = store.get_chain_config();
    let next_number = parent.number + 1;
    let next_ts = parent.timestamp + 12;
    let is_pos = difficulty.is_zero();
    let fork = chain_config.get_fork_at(next_number, next_ts, is_pos);
    let difficulty = if is_pos {
        U256::zero()
    } else {
        ethrex_common::types::calculate_block_difficulty(
            fork,
            next_number,
            next_ts,
            parent.timestamp,
            parent.difficulty,
            parent.ommers_hash != *ethrex_common::constants::DEFAULT_OMMERS_HASH,
        )
        .expect("pow difficulty")
    };

    let gas_limit = parent.gas_limit.max(30_000_000);
    let base_fee_per_gas = (fork >= ethrex_common::types::Fork::London).then(|| {
        ethrex_common::types::calculate_base_fee_per_gas(
            gas_limit,
            parent.gas_limit,
            parent.gas_used,
            parent.base_fee_per_gas.unwrap_or(1_000_000_000),
            ethrex_common::types::ELASTICITY_MULTIPLIER,
        )
        .expect("valid base fee")
    });
    let header = BlockHeader {
        parent_hash: parent.hash(),
        ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
        coinbase,
        difficulty,
        number: next_number,
        gas_limit,
        timestamp: next_ts,
        base_fee_per_gas,
        withdrawals_root: (fork >= ethrex_common::types::Fork::Shanghai)
            .then_some(*EMPTY_TRIE_HASH),
        blob_gas_used: (fork >= ethrex_common::types::Fork::Cancun).then_some(0),
        excess_blob_gas: (fork >= ethrex_common::types::Fork::Cancun).then_some(0),
        parent_beacon_block_root: (fork >= ethrex_common::types::Fork::Cancun)
            .then_some(H256::zero()),
        requests_hash: (fork >= ethrex_common::types::Fork::Prague)
            .then_some(empty_requests_hash()),
        transactions_root: compute_transactions_root(&txs, &NativeCrypto),
        ..Default::default()
    };
    let body = BlockBody {
        transactions: txs,
        ommers: Vec::new(),
        withdrawals: (fork >= ethrex_common::types::Fork::Shanghai).then_some(Vec::new()),
    };
    let mut block = Block::new(header, body);

    let crypto: Arc<dyn ethrex_crypto::Crypto> = Arc::new(NativeCrypto);
    let vm_db =
        ethrex_blockchain::vm::StoreVmDatabase::new_read_only(store.clone(), parent.clone())
            .expect("open parent vm db");
    let mut evm = Evm::new_for_l1(vm_db, crypto);
    let (exec, _) = if fork < ethrex_common::types::Fork::Byzantium
        && !block.body.transactions.is_empty()
    {
        let mut root_calc = IntermediateStateRoots::new(store, parent.number, parent.state_root)
            .expect("intermediate roots")
            .expect("parent state present");
        evm.execute_block_with_state_roots(&block, &mut |updates| {
            root_calc
                .apply(updates)
                .map_err(|e| ethrex_vm::EvmError::DB(e.to_string()))
        })
        .expect("execute pre-byzantium block")
    } else {
        evm.execute_block(&block).expect("execute synthetic block")
    };
    let account_updates = evm
        .get_state_transitions()
        .expect("extract state transitions");
    let receipts = exec.receipts;

    let (receipts_root, logs_bloom) =
        compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
    block.header.receipts_root = receipts_root;
    block.header.logs_bloom = logs_bloom;
    block.header.gas_used = receipts.last().map_or(0, |r| r.cumulative_gas_used);

    let mut root_calc = IntermediateStateRoots::new_for_parent_hash(
        store,
        parent.number,
        parent.hash(),
        parent.state_root,
    )
    .expect("root calc")
    .expect("parent state");
    block.header.state_root = root_calc
        .apply(&account_updates)
        .expect("compute state_root");
    block
}

/// 1. Full EthrexDB v6 + Archive lifecycle across multiple checkpoints and reopen.
#[tokio::test(flavor = "multi_thread")]
async fn v6_plain_lifecycle_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_genesis();
    let sender = addr_for(1);
    let receiver = H160([0x42; 20]);
    let genesis_contract = H160([0x77; 20]);
    let slot_0 = H256::from_low_u64_be(0);
    let slot_1 = H256::from_low_u64_be(1);

    // CALLDATALOAD(0), PUSH1 0, SSTORE, CALLDATALOAD(32), PUSH1 1, SSTORE, STOP
    let setter_code = Bytes::from_static(&[
        0x60, 0x00, 0x35, 0x60, 0x00, 0x55, // sstore(0, calldataload(0))
        0x60, 0x20, 0x35, 0x60, 0x01, 0x55, // sstore(1, calldataload(32))
        0x00, // STOP
    ]);
    let mut initial_storage = BTreeMap::new();
    initial_storage.insert(U256::from(0), U256::from(111));
    initial_storage.insert(U256::from(1), U256::from(222));

    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    genesis.alloc.insert(
        genesis_contract,
        GenesisAccount {
            balance: U256::from(500),
            nonce: 1,
            code: setter_code,
            storage: initial_storage,
        },
    );

    let chain_id = genesis.config.chain_id;
    let mut headers = Vec::new();
    let mut expected_balances = Vec::new();
    let mut expected_slots = Vec::new();

    {
        let (store, archive) = new_v6_node(dir.path(), genesis.clone()).await;
        let blockchain = Blockchain::default_with_store(store.clone());

        let g_header = store.get_block_header(0).expect("h0").expect("present");
        headers.push(g_header.clone());
        expected_balances.push(U256::zero());
        expected_slots.push((U256::from(111), U256::from(222)));

        let mut parent = g_header;
        let mut nonce = 0u64;
        for step in 1..=6u64 {
            let mut txs = Vec::new();
            if step != 3 {
                txs.push(sign_eip1559_tx(
                    chain_id,
                    nonce,
                    TxKind::Call(receiver),
                    U256::from(1_000 * step),
                    Bytes::new(),
                    21_000,
                    1,
                ));
                nonce += 1;

                let mut calldata = vec![0u8; 64];
                let v0 = if step == 4 { 0u64 } else { step * 10 };
                let v1 = step * 100;
                calldata[24..32].copy_from_slice(&v0.to_be_bytes());
                calldata[56..64].copy_from_slice(&v1.to_be_bytes());
                txs.push(sign_eip1559_tx(
                    chain_id,
                    nonce,
                    TxKind::Call(genesis_contract),
                    U256::zero(),
                    Bytes::from(calldata),
                    100_000,
                    1,
                ));
                nonce += 1;
            }
            let block = build_executed_block(&store, &parent, txs, Address::zero(), U256::zero());
            let hash = block.hash();
            blockchain
                .add_block_pipeline(block.clone(), None)
                .expect("execute v6 block");
            store
                .forkchoice_update(vec![], block.header.number, hash, None, None)
                .await
                .expect("fcu");

            if step == 3 || step == 6 {
                store.commit_through_head().await.expect("v6 checkpoint");
            }

            let view = store
                .state_view_at(block.header.number, block.header.state_root)
                .expect("view")
                .expect("present");
            let r_bal = view
                .account_info(receiver)
                .expect("acc")
                .map_or(U256::zero(), |a| a.balance);
            let s0 = view
                .storage_at(genesis_contract, slot_0)
                .expect("s0")
                .unwrap_or_default();
            let s1 = view
                .storage_at(genesis_contract, slot_1)
                .expect("s1")
                .unwrap_or_default();
            expected_balances.push(r_bal);
            expected_slots.push((s0, s1));
            headers.push(block.header.clone());
            parent = block.header;
        }

        assert_eq!(archive.highest_archived_block().expect("highest"), Some(6));
        assert_eq!(archive.oldest_archived_block().expect("oldest"), Some(0));
        store.shutdown().await.expect("shutdown");
    }

    // Reopen fresh from disk and verify EVERY historical block 0..=6!
    {
        let (store, archive) = open_v6_store(dir.path());
        assert_eq!(archive.highest_archived_block().expect("highest"), Some(6));
        for (idx, header) in headers.iter().enumerate() {
            let view = store
                .state_view_at(header.number, header.state_root)
                .expect("reopen view")
                .unwrap_or_else(|| panic!("missing historical state at block {}", header.number));
            let r_bal = view
                .account_info(receiver)
                .expect("acc")
                .map_or(U256::zero(), |a| a.balance);
            let s0 = view
                .storage_at(genesis_contract, slot_0)
                .expect("s0")
                .unwrap_or_default();
            let s1 = view
                .storage_at(genesis_contract, slot_1)
                .expect("s1")
                .unwrap_or_default();
            assert_eq!(
                r_bal, expected_balances[idx],
                "receiver balance at block {idx}"
            );
            assert_eq!(
                (s0, s1),
                expected_slots[idx],
                "contract slots at block {idx}"
            );
        }
        store.shutdown().await.expect("shutdown");
    }
}

/// 2. Wipe-safe storage history on EthrexDB v6 (genesis storage slots + SELFDESTRUCT).
#[tokio::test(flavor = "multi_thread")]
async fn v6_storage_wipe_preserves_pre_wipe_and_genesis_slots() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_genesis();
    genesis.config.cancun_time = None;
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis.config.amsterdam_time = None;

    let sender = addr_for(2);
    let victim = H160([0x88; 20]);
    let slot_a = H256::from_low_u64_be(1);
    let slot_b = H256::from_low_u64_be(2);

    // 0: CALLDATASIZE, 1: ISZERO, 2: PUSH1 12, 4: JUMPI, 5: PUSH2 999, 8: PUSH1 2, 10: SSTORE,
    // 11: STOP, 12: JUMPDEST, 13: PUSH1 0, 15: SELFDESTRUCT
    let victim_code = Bytes::from_static(&[
        0x36, 0x15, 0x60, 0x0c, 0x57, 0x61, 0x03, 0xe7, 0x60, 0x02, 0x55, 0x00, 0x5b, 0x60, 0x00,
        0xff,
    ]);
    let mut initial_storage = BTreeMap::new();
    initial_storage.insert(U256::from(1), U256::from(777));

    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    genesis.alloc.insert(
        victim,
        GenesisAccount {
            balance: U256::from(100),
            nonce: 1,
            code: victim_code,
            storage: initial_storage,
        },
    );

    let chain_id = genesis.config.chain_id;
    let (store, _archive) = new_v6_node(dir.path(), genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());

    let h0 = store.get_block_header(0).expect("h0").expect("present");
    let tx1 = sign_eip1559_tx(
        chain_id,
        0,
        TxKind::Call(victim),
        U256::zero(),
        Bytes::from_static(&[0x01]),
        100_000,
        2,
    );
    let b1 = build_executed_block(&store, &h0, vec![tx1], Address::zero(), U256::zero());
    blockchain.add_block_pipeline(b1.clone(), None).expect("b1");
    store
        .forkchoice_update(vec![], 1, b1.hash(), None, None)
        .await
        .expect("fcu 1");
    store.commit_through_head().await.expect("ckpt 1");

    let tx2 = sign_eip1559_tx(
        chain_id,
        1,
        TxKind::Call(victim),
        U256::zero(),
        Bytes::new(),
        100_000,
        2,
    );
    let b2 = build_executed_block(&store, &b1.header, vec![tx2], Address::zero(), U256::zero());
    blockchain.add_block_pipeline(b2.clone(), None).expect("b2");
    store
        .forkchoice_update(vec![], 2, b2.hash(), None, None)
        .await
        .expect("fcu 2");
    store.commit_through_head().await.expect("ckpt 2");

    let v0 = store
        .state_view_at(0, h0.state_root)
        .expect("v0")
        .expect("present");
    assert_eq!(
        v0.storage_at(victim, slot_a).expect("s1"),
        Some(U256::from(777))
    );
    assert_eq!(v0.storage_at(victim, slot_b).expect("s2"), None);

    let v1 = store
        .state_view_at(1, b1.header.state_root)
        .expect("v1")
        .expect("present");
    assert_eq!(
        v1.storage_at(victim, slot_a).expect("s1"),
        Some(U256::from(777))
    );
    assert_eq!(
        v1.storage_at(victim, slot_b).expect("s2"),
        Some(U256::from(999))
    );

    let v2 = store
        .state_view_at(2, b2.header.state_root)
        .expect("v2")
        .expect("present");
    assert!(v2.account_info(victim).expect("victim").is_none());
    assert_eq!(v2.storage_at(victim, slot_a).expect("s1"), None);
    assert_eq!(v2.storage_at(victim, slot_b).expect("s2"), None);

    store.shutdown().await.expect("shutdown");
}

/// 3. 3-DB crash reconciliation:
///    (A) Speculative archive write left ahead of EthrexDB durable head is rolled back on reopen.
///    (B) Uncheckpointed EthrexDB v6 lag replayed on startup populates Archive RocksDB cleanly.
#[tokio::test(flavor = "multi_thread")]
async fn v6_crash_reconcile_rolls_back_speculative_archive_and_replays_lag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_genesis();
    let sender = addr_for(3);
    let receiver = H160([0x33; 20]);
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    let chain_id = genesis.config.chain_id;

    let (b1_header, b2_header);
    {
        let (store, archive) = new_v6_node(dir.path(), genesis.clone()).await;
        let blockchain = Blockchain::default_with_store(store.clone());
        let h0 = store.get_block_header(0).expect("h0").expect("present");

        let tx1 = sign_eip1559_tx(
            chain_id,
            0,
            TxKind::Call(receiver),
            U256::from(11_111),
            Bytes::new(),
            21_000,
            3,
        );
        let b1 = build_executed_block(&store, &h0, vec![tx1], Address::zero(), U256::zero());
        b1_header = b1.header.clone();
        blockchain.add_block_pipeline(b1.clone(), None).expect("b1");
        store
            .forkchoice_update(vec![], 1, b1.hash(), None, None)
            .await
            .expect("fcu 1");
        store.commit_through_head().await.expect("ckpt 1");
        assert_eq!(archive.highest_archived_block().expect("hi"), Some(1));

        // Execute block 2 in RAM + record canonical head 2 on RocksDB WITHOUT checkpointing EthrexDB v6!
        let tx2 = sign_eip1559_tx(
            chain_id,
            1,
            TxKind::Call(receiver),
            U256::from(22_222),
            Bytes::new(),
            21_000,
            3,
        );
        let b2 = build_executed_block(&store, &b1_header, vec![tx2], Address::zero(), U256::zero());
        b2_header = b2.header.clone();
        blockchain
            .add_block_pipeline(b2.clone(), None)
            .expect("exec b2");
        store
            .forkchoice_update(vec![], 2, b2.hash(), None, None)
            .await
            .expect("fcu 2");
        store
            .wait_for_persistence_idle()
            .await
            .expect("flush rocksdb headers+bodies");

        // Now simulate a crash AFTER archive.on_before_commit wrote a speculative bogus block 2
        // BEFORE EthrexDB's superblock advanced past durable head 1:
        let bogus_layer = ArchiveCommitLayer {
            block_number: 2,
            block_hash: H256::repeat_byte(0xab),
            parent_state_root: b1_header.state_root,
            account_trie_diff: Vec::new(),
            storage_trie_diff: Vec::new(),
            account_flat_diff: Vec::new(),
            storage_flat_diff: Vec::new(),
        };
        archive
            .on_before_commit(None, &[bogus_layer], Some(1), None)
            .expect("speculative archive write");
        assert_eq!(archive.highest_archived_block().expect("hi"), Some(2));
        // Drop without shutdown() to simulate crash with durable head=1, canonical head=2, dirty archive=2!
    }

    {
        let (mut store, archive) = open_v6_store(dir.path());
        store
            .add_initial_state(genesis)
            .await
            .expect("reload genesis config");
        assert_eq!(
            archive.highest_archived_block().expect("reconciled hi"),
            Some(1),
            "startup reconciliation must roll back speculative archive block 2 to durable head 1"
        );
        let blockchain = Blockchain::default_with_store(store.clone());
        let outcome = store
            .reconcile_v2_head_on_startup(false)
            .expect("v2 startup reconcile");
        if let ethrex_storage::V2StartupReconcileOutcome::ReplayableLag {
            durable_number,
            rocks_latest,
        } = outcome
        {
            assert_eq!(durable_number, 1);
            assert_eq!(rocks_latest, 2);
            blockchain
                .reconcile_v2_state_to_block(&b2_header)
                .expect("replay lag block 2");
        }
        store.commit_through_head().await.expect("ckpt 2");
        assert_eq!(
            archive.highest_archived_block().expect("hi after replay"),
            Some(2)
        );

        let v1 = store
            .state_view_at(1, b1_header.state_root)
            .expect("v1")
            .expect("present");
        assert_eq!(
            v1.account_info(receiver).expect("r1").map(|a| a.balance),
            Some(U256::from(11_111))
        );
        let v2 = store
            .state_view_at(2, b2_header.state_root)
            .expect("v2")
            .expect("present");
        assert_eq!(
            v2.account_info(receiver).expect("r2").map(|a| a.balance),
            Some(U256::from(33_333))
        );
        store.shutdown().await.expect("shutdown");
    }
}

/// 4. Post-Merge retention on EthrexDB v6: pre-Merge replay payloads are stored in
///    `FULLSYNC_REPLAY` and pruned cleanly once EthrexDB v6 + Archive checkpoint past them.
#[tokio::test(flavor = "multi_thread")]
async fn v6_post_merge_replay_prune_after_checkpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_genesis();
    genesis.config = ChainConfig {
        chain_id: 1,
        homestead_block: Some(0),
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        terminal_total_difficulty: Some(U256::from(1_000)),
        terminal_total_difficulty_passed: false,
        ..Default::default()
    };
    let sender = addr_for(4);
    let receiver = H160([0x44; 20]);
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, archive) = new_v6_node(dir.path(), genesis).await;
    store
        .request_post_merge_retention()
        .await
        .expect("request postmerge");
    store
        .resolve_post_merge_retention(3)
        .await
        .expect("resolve first_pos=3");

    let blockchain = Blockchain::default_with_store(store.clone());
    let mut parent = store.get_block_header(0).expect("h0").expect("present");
    let mut headers = vec![parent.clone()];

    for n in 1..=2u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(receiver),
            U256::from(5_000 * n),
            Bytes::new(),
            21_000,
            4,
        );
        let block =
            build_executed_block(&store, &parent, vec![tx], Address::zero(), U256::from(100));
        let hash = block.hash();
        blockchain
            .add_block_pipeline(block.clone(), None)
            .expect("exec pre-merge block");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(block.header.clone());
        parent = block.header;
    }

    // Advance 8 post-Merge blocks (3..=10) past REPLAY_ANCESTRY_OVERLAP (8) so pruning
    // of blocks 1..=2 becomes eligible on checkpoint!
    for n in 3..=10u64 {
        let block =
            build_executed_block(&store, &parent, Vec::new(), Address::zero(), U256::zero());
        let hash = block.hash();
        blockchain
            .add_block_pipeline(block.clone(), None)
            .expect("exec post-merge block");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(block.header.clone());
        parent = block.header;
    }

    // Verify the exact 40-byte `(number_be8 || block_hash_32)` FULLSYNC_REPLAY keys are PRESENT
    // before checkpointing past REPLAY_ANCESTRY_OVERLAP, then ABSENT after pruning!
    let replay_key = |num: u64, hash: H256| -> [u8; 40] {
        let mut key = [0u8; 40];
        key[..8].copy_from_slice(&num.to_be_bytes());
        key[8..].copy_from_slice(hash.as_bytes());
        key
    };
    store.wait_for_persistence_idle().await.expect("drain");
    {
        let snap_before = store.disk_read_view().expect("read view before");
        assert!(
            snap_before
                .get(FULLSYNC_REPLAY, &replay_key(1, headers[1].hash()))
                .expect("get replay 1 before")
                .is_some(),
            "FULLSYNC_REPLAY row for pre-Merge block 1 must be present before checkpoint pruning"
        );
        assert!(
            snap_before
                .get(FULLSYNC_REPLAY, &replay_key(2, headers[2].hash()))
                .expect("get replay 2 before")
                .is_some(),
            "FULLSYNC_REPLAY row for pre-Merge block 2 must be present before checkpoint pruning"
        );
    }

    store.commit_through_head().await.expect("ckpt 10");
    assert_eq!(archive.highest_archived_block().expect("hi"), Some(10));
    assert!(
        store.fullsync_replay_pruned_through().expect("pruned") >= Some(2),
        "FULLSYNC_REPLAY must be pruned through checkpointed pre-Merge block 2"
    );
    let snap = store.disk_read_view().expect("read view");
    assert!(
        snap.get(FULLSYNC_REPLAY, &replay_key(1, headers[1].hash()))
            .expect("get replay 1")
            .is_none(),
        "FULLSYNC_REPLAY row for block 1 must be deleted after pruning"
    );
    assert!(
        snap.get(FULLSYNC_REPLAY, &replay_key(2, headers[2].hash()))
            .expect("get replay 2")
            .is_none(),
        "FULLSYNC_REPLAY row for block 2 must be deleted after pruning"
    );

    let v1 = store
        .state_view_at(1, headers[1].state_root)
        .expect("v1")
        .expect("present");
    assert_eq!(
        v1.account_info(receiver).expect("r1").map(|a| a.balance),
        Some(U256::from(5_000))
    );
    let v2 = store
        .state_view_at(2, headers[2].state_root)
        .expect("v2")
        .expect("present");
    assert_eq!(
        v2.account_info(receiver).expect("r2").map(|a| a.balance),
        Some(U256::from(15_000))
    );

    store.shutdown().await.expect("shutdown");
}

/// 5. Pre-Byzantium intermediate per-transaction receipt state roots on EthrexDB v6.
#[tokio::test(flavor = "multi_thread")]
async fn v6_pre_byzantium_intermediate_state_roots() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_genesis();
    genesis.config = ChainConfig {
        chain_id: 1,
        homestead_block: Some(0),
        ..Default::default()
    };
    let sender = addr_for(5);
    let recv_a = H160([0x51; 20]);
    let recv_b = H160([0x52; 20]);
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, _archive) = new_v6_node(dir.path(), genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let h0 = store.get_block_header(0).expect("h0").expect("present");

    let tx0 = sign_legacy_tx(
        0,
        TxKind::Call(recv_a),
        U256::from(100),
        Bytes::new(),
        21_000,
        5,
    );
    let tx1 = sign_legacy_tx(
        1,
        TxKind::Call(recv_b),
        U256::from(200),
        Bytes::new(),
        21_000,
        5,
    );
    let b1 = build_executed_block(
        &store,
        &h0,
        vec![tx0, tx1],
        Address::zero(),
        U256::from(100),
    );
    let hash = b1.hash();

    blockchain
        .add_block_pipeline(b1.clone(), None)
        .expect("execute pre-byzantium block on v6");
    store
        .forkchoice_update(vec![], 1, hash, None, None)
        .await
        .expect("fcu 1");
    store.commit_through_head().await.expect("ckpt 1");

    let r0 = store
        .get_receipt(1, 0)
        .await
        .expect("r0")
        .expect("receipt 0 present");
    let r1 = store
        .get_receipt(1, 1)
        .await
        .expect("r1")
        .expect("receipt 1 present");
    assert!(
        r0.post_state_root.is_some(),
        "pre-Byzantium tx0 must carry post_state_root"
    );
    assert!(
        r1.post_state_root.is_some(),
        "pre-Byzantium tx1 must carry post_state_root"
    );
    assert_ne!(
        r0.post_state_root, r1.post_state_root,
        "distinct state transitions must yield distinct intermediate state roots"
    );
    store.shutdown().await.expect("shutdown");
}

/// 6. Skipped EthrexDB v6 checkpoint (displaced branch) preserves speculative layers and never
/// leaves Archive RocksDB ahead of EthrexDB durable head.
#[tokio::test(flavor = "multi_thread")]
async fn v6_archive_checkpoint_skip_preserves_layers_and_rolls_back_archive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(6);
    let receiver = H160([0x61; 20]);
    let mut genesis = load_genesis();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, archive) = new_v6_node(dir.path(), genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut parent = store.get_block_header(0).expect("h0").expect("present");
    let mut headers = vec![parent.clone()];

    for n in 1..=3u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(receiver),
            U256::from(1_000 * n),
            Bytes::new(),
            21_000,
            6,
        );
        let block = build_executed_block(&store, &parent, vec![tx], Address::zero(), U256::zero());
        let hash = block.hash();
        blockchain
            .add_block_pipeline(block.clone(), None)
            .expect("exec");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(block.header.clone());
        parent = block.header;
    }

    // Roll back EthrexDB active head to block 1 while block 3 remains canonical in RocksDB:
    // checkpointing block 3 must skip cleanly WITHOUT advancing durable head or evicting layers.
    store
        .rollback_inline_merkle_v2_to_block(1, headers[1].hash(), headers[1].state_root)
        .expect("rollback v2 to 1");
    store
        .checkpoint_inline_merkle_v2_through(headers[3].hash())
        .expect("skipped checkpoint returns Ok");
    assert_eq!(
        store
            .inline_merkle_v2_durable_head_block()
            .map(|(n, _, _)| n),
        Some(0),
        "EthrexDB durable head must stay at 0 when target is displaced"
    );
    assert_eq!(
        archive.highest_archived_block().expect("hi"),
        None,
        "Archive must not advance ahead of EthrexDB when checkpoint is skipped"
    );

    // Reconcile EthrexDB back to block 3 and retry: preserved layers must seal cleanly!
    blockchain
        .reconcile_v2_state_to_block(&headers[3])
        .expect("reconcile to 3");
    store
        .checkpoint_inline_merkle_v2_through(headers[3].hash())
        .expect("retry checkpoint 3");
    assert_eq!(
        store
            .inline_merkle_v2_durable_head_block()
            .map(|(n, h, _)| (n, h)),
        Some((3, headers[3].hash()))
    );
    assert_eq!(archive.highest_archived_block().expect("hi"), Some(3));

    for (n, expected_bal) in [(1usize, 1_000u64), (2, 3_000), (3, 6_000)] {
        let view = store
            .state_view_at(n as u64, headers[n].state_root)
            .expect("view")
            .expect("present");
        assert_eq!(
            view.account_info(receiver)
                .expect("acct")
                .map(|a| a.balance),
            Some(U256::from(expected_bal))
        );
    }
    store.shutdown().await.expect("shutdown");
}

/// 7. Startup reconciliation rejects foreign-fork archives at equal OR ahead height without
/// mutating/truncating the foreign archive.
#[tokio::test(flavor = "multi_thread")]
async fn v6_archive_startup_rejects_foreign_fork_without_mutation() {
    let dir_a = tempfile::tempdir().expect("dir_a");
    let dir_b = tempfile::tempdir().expect("dir_b");
    let sender = addr_for(7);
    let recv_a = H160([0x71; 20]);
    let recv_b = H160([0x72; 20]);
    let mut genesis = load_genesis();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    // Build Chain A (height 2) and Chain B (height 3, diverging at block 2).
    let (store_a, archive_a) = new_v6_node(dir_a.path(), genesis.clone()).await;
    let bc_a = Blockchain::default_with_store(store_a.clone());
    let (store_b, archive_b) = new_v6_node(dir_b.path(), genesis).await;
    let bc_b = Blockchain::default_with_store(store_b.clone());

    let h0 = store_a.get_block_header(0).expect("h0").expect("present");
    let tx1 = sign_legacy_tx(
        0,
        TxKind::Call(recv_a),
        U256::from(100),
        Bytes::new(),
        21_000,
        7,
    );
    let b1 = build_executed_block(&store_a, &h0, vec![tx1], Address::zero(), U256::zero());
    for (s, bc) in [(&store_a, &bc_a), (&store_b, &bc_b)] {
        bc.add_block_pipeline(b1.clone(), None).expect("b1");
        s.forkchoice_update(vec![], 1, b1.hash(), None, None)
            .await
            .expect("fcu1");
    }

    let tx2_a = sign_legacy_tx(
        1,
        TxKind::Call(recv_a),
        U256::from(200),
        Bytes::new(),
        21_000,
        7,
    );
    let b2_a = build_executed_block(
        &store_a,
        &b1.header,
        vec![tx2_a],
        Address::zero(),
        U256::zero(),
    );
    bc_a.add_block_pipeline(b2_a.clone(), None).expect("b2_a");
    store_a
        .forkchoice_update(vec![], 2, b2_a.hash(), None, None)
        .await
        .expect("fcu2_a");
    store_a.commit_through_head().await.expect("ckpt_a 2");

    let tx2_b = sign_legacy_tx(
        1,
        TxKind::Call(recv_b),
        U256::from(300),
        Bytes::new(),
        21_000,
        7,
    );
    let b2_b = build_executed_block(
        &store_b,
        &b1.header,
        vec![tx2_b],
        Address::zero(),
        U256::zero(),
    );
    bc_b.add_block_pipeline(b2_b.clone(), None).expect("b2_b");
    store_b
        .forkchoice_update(vec![], 2, b2_b.hash(), None, None)
        .await
        .expect("fcu2_b");
    let b3_b = build_executed_block(
        &store_b,
        &b2_b.header,
        Vec::new(),
        Address::zero(),
        U256::zero(),
    );
    bc_b.add_block_pipeline(b3_b.clone(), None).expect("b3_b");
    store_b
        .forkchoice_update(vec![], 3, b3_b.hash(), None, None)
        .await
        .expect("fcu3_b");
    store_b.commit_through_head().await.expect("ckpt_b 3");

    assert_ne!(b2_a.hash(), b2_b.hash());
    store_a.shutdown().await.expect("shutdown a");
    store_b.shutdown().await.expect("shutdown b");
    drop((store_a, bc_a, archive_a, store_b, bc_b, archive_b));

    // Attempt to open Store A (at height 2, hash b2_a) paired with foreign Archive B (at height 3, hash b2_b).
    let foreign_archive = Arc::new(
        RocksDbArchiveStore::open_existing(&dir_b.path().join("archive"))
            .expect("reopen archive b"),
    );
    let res = Store::new_with_config(
        &dir_a.path().join("db"),
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(foreign_archive.clone()),
            ..Default::default()
        },
    );
    let err_msg = res
        .expect_err("foreign-fork ahead archive must be rejected on startup")
        .to_string();
    assert!(
        err_msg.contains("archive block identity mismatch"),
        "expected block identity mismatch error, got: {err_msg}"
    );
    assert_eq!(
        foreign_archive.highest_archived_block().expect("hi"),
        Some(3),
        "rejected foreign archive must remain completely unmutated at height 3"
    );
}

/// 8. `disk_snapshot()` pins EthrexDB's durable root (not speculative `At::Head`), bare reopen
/// preserves persisted genesis storage slots for wipe-safe `SELFDESTRUCT`, and archived batched
/// storage reads (`storage_values_batch`) work without panicking.
#[tokio::test(flavor = "multi_thread")]
async fn v6_archive_disk_snapshot_bare_reopen_genesis_wipe_and_batch_reads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(8);
    let contract = H160([0x88; 20]);
    let s0 = H256::from_low_u64_be(0);
    let s1 = H256::from_low_u64_be(1);
    let mut init_storage = BTreeMap::new();
    init_storage.insert(U256::from(0), U256::from(0x1111u64));
    let mut genesis = load_genesis();
    genesis.config.shanghai_time = Some(0);
    genesis.config.cancun_time = None;
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    // If calldatasize == 0: SELFDESTRUCT(0); else SSTORE(calldataload(0), calldataload(32)).
    let contract_code = Bytes::from_static(&[
        0x36, 0x15, 0x60, 0x0d, 0x57, 0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00, 0x5b, 0x60,
        0x00, 0xff,
    ]);
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::zero(),
            nonce: 1,
            code: contract_code,
            storage: init_storage,
        },
    );

    let chain_config = genesis.config;
    let (store, archive) = new_v6_node(dir.path(), genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let h0 = store.get_block_header(0).expect("h0").expect("present");

    // Block 1: write slot 1 = 0x2222 and checkpoint through block 1.
    let mut cd1 = Vec::with_capacity(64);
    cd1.extend_from_slice(s1.as_bytes());
    cd1.extend_from_slice(&U256::from(0x2222u64).to_big_endian());
    let tx1 = sign_legacy_tx(
        0,
        TxKind::Call(contract),
        U256::zero(),
        Bytes::from(cd1),
        100_000,
        8,
    );
    let b1 = build_executed_block(&store, &h0, vec![tx1], Address::zero(), U256::zero());
    blockchain.add_block_pipeline(b1.clone(), None).expect("b1");
    store
        .forkchoice_update(vec![], 1, b1.hash(), None, None)
        .await
        .expect("fcu 1");
    store.commit_through_head().await.expect("ckpt 1");

    // Block 2 (SPECULATIVE, NOT checkpointed): overwrite slot 1 = 0x9999.
    let mut cd2 = Vec::with_capacity(64);
    cd2.extend_from_slice(s1.as_bytes());
    cd2.extend_from_slice(&U256::from(0x9999u64).to_big_endian());
    let tx2 = sign_legacy_tx(
        1,
        TxKind::Call(contract),
        U256::zero(),
        Bytes::from(cd2),
        100_000,
        8,
    );
    let b2 = build_executed_block(&store, &b1.header, vec![tx2], Address::zero(), U256::zero());
    blockchain.add_block_pipeline(b2.clone(), None).expect("b2");

    // Verify `disk_snapshot()` pins DURABLE block 1 (slot 1 == 0x2222), NOT speculative block 2 (0x9999)!
    let disk = store.disk_snapshot().expect("disk_snapshot");
    assert_eq!(disk.edge_block, Some(1));
    let acct_hash = ethrex_common::utils::keccak(contract);
    let s1_hash = ethrex_common::utils::keccak(s1);
    let durable_s1 = disk
        .view
        .get_flat_storage_typed(acct_hash.as_fixed_bytes(), s1_hash.as_fixed_bytes())
        .expect("typed read supported")
        .expect("typed read ok");
    assert_eq!(
        durable_s1,
        Some(U256::from(0x2222u64)),
        "disk_snapshot must expose durable block 1 state, never speculative block 2"
    );
    drop(disk);

    // Roll back un-FCU'd block 2 and shut down cleanly.
    store
        .rollback_inline_merkle_v2_to_block(1, b1.hash(), b1.header.state_root)
        .expect("rollback to 1");
    store.shutdown().await.expect("shutdown");
    drop((store, blockchain, archive));

    // Bare reopen with `load_initial_state()` (WITHOUT `add_initial_state(genesis)`!):
    // persisted `genesis_storage_slots` must still protect untouched genesis slot `s0` on SELFDESTRUCT!
    let archive2 = Arc::new(
        RocksDbArchiveStore::open_existing(&dir.path().join("archive")).expect("reopen archive"),
    );
    let mut store2 = Store::new_with_config(
        &dir.path().join("db"),
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(archive2.clone()),
            ..Default::default()
        },
    )
    .expect("reopen store");
    store2
        .set_chain_config(&chain_config)
        .await
        .expect("set_chain_config");
    store2
        .load_initial_state()
        .await
        .expect("load_initial_state");
    let bc2 = Blockchain::default_with_store(store2.clone());

    let tx_wipe = sign_legacy_tx(
        1,
        TxKind::Call(contract),
        U256::zero(),
        Bytes::new(),
        100_000,
        8,
    );
    let b_wipe = build_executed_block(
        &store2,
        &b1.header,
        vec![tx_wipe],
        Address::zero(),
        U256::zero(),
    );
    bc2.add_block_pipeline(b_wipe.clone(), None)
        .expect("b_wipe");
    store2
        .forkchoice_update(vec![], 2, b_wipe.hash(), None, None)
        .await
        .expect("fcu 2");
    store2.commit_through_head().await.expect("ckpt 2");

    // Verify untouched genesis slot `s0` survived wipe at block 0 and block 1, and batch reads work!
    let v0 = store2
        .state_view_at(0, h0.state_root)
        .expect("v0")
        .expect("present");
    assert_eq!(
        v0.storage_at(contract, s0).expect("s0@0"),
        Some(U256::from(0x1111u64))
    );
    let acct0 = v0.account_state(contract).expect("a0").expect("present");
    let (batch_vals, _) = v0
        .storage_values_batch(&[(acct_hash, acct0.storage_root, s0)], false)
        .expect("archived storage_values_batch must not panic");
    assert_eq!(batch_vals, vec![Some(U256::from(0x1111u64))]);

    let v1 = store2
        .state_view_at(1, b1.header.state_root)
        .expect("v1")
        .expect("present");
    assert_eq!(
        v1.storage_at(contract, s0).expect("s0@1"),
        Some(U256::from(0x1111u64))
    );
    assert_eq!(
        v1.storage_at(contract, s1).expect("s1@1"),
        Some(U256::from(0x2222u64))
    );

    let v2 = store2
        .state_view_at(2, b_wipe.header.state_root)
        .expect("v2")
        .expect("present");
    assert_eq!(v2.storage_at(contract, s0).expect("s0@2"), None);
    assert_eq!(v2.storage_at(contract, s1).expect("s1@2"), None);

    store2.shutdown().await.expect("shutdown 2");
}

/// 9. Pre-Byzantium ancestor replay (`reconcile_v2_state_to_block`) reconstructs intermediate
/// receipt state roots and archives cleanly on EthrexDB v6.
#[tokio::test(flavor = "multi_thread")]
async fn v6_archive_pre_byzantium_reconcile_ancestor_replay() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_genesis();
    genesis.config = ChainConfig {
        chain_id: 1,
        homestead_block: Some(0),
        ..Default::default()
    };
    let sender = addr_for(9);
    let recv = H160([0x91; 20]);
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, archive) = new_v6_node(dir.path(), genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut parent = store.get_block_header(0).expect("h0").expect("present");
    let mut headers = vec![parent.clone()];

    for n in 1..=3u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(recv),
            U256::from(500 * n),
            Bytes::new(),
            21_000,
            9,
        );
        let block =
            build_executed_block(&store, &parent, vec![tx], Address::zero(), U256::from(100));
        let hash = block.hash();
        blockchain
            .add_block_pipeline(block.clone(), None)
            .expect("exec pow");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(block.header.clone());
        parent = block.header;
    }
    store
        .checkpoint_inline_merkle_v2_through(headers[1].hash())
        .expect("ckpt 1");

    // Roll back EthrexDB active head to block 1 and force `reconcile_v2_state_to_block` to replay
    // transaction-bearing pre-Byzantium blocks 2 and 3!
    store
        .rollback_inline_merkle_v2_to_block(1, headers[1].hash(), headers[1].state_root)
        .expect("rollback to 1");
    blockchain
        .reconcile_v2_state_to_block(&headers[3])
        .expect("pre-Byzantium ancestor replay must succeed");
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((3, headers[3].hash(), headers[3].state_root))
    );
    store
        .checkpoint_inline_merkle_v2_through(headers[3].hash())
        .expect("ckpt 3");
    assert_eq!(archive.highest_archived_block().expect("hi"), Some(3));
    store.shutdown().await.expect("shutdown");
}

/// 10. Flush/compact/shutdown never bypass the archive coordinator (even with un-replayed lag on
/// inspection), and competing 2-block PoW side-branch validation restores the canonical v2 head.
#[tokio::test(flavor = "multi_thread")]
async fn v6_archive_flush_coordinator_and_pow_side_branch_restoration() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_genesis();
    genesis.config = ChainConfig {
        chain_id: 1,
        homestead_block: Some(0),
        byzantium_block: Some(0),
        ..Default::default()
    };
    let sender = addr_for(10);
    let recv_a = H160([0xa1; 20]);
    let recv_b = H160([0xa2; 20]);
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, archive) = new_v6_node(dir.path(), genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let h0 = store.get_block_header(0).expect("h0").expect("present");

    // Canonical PoW chain: blocks 1 -> 2.
    let tx1 = sign_legacy_tx(
        0,
        TxKind::Call(recv_a),
        U256::from(100),
        Bytes::new(),
        21_000,
        10,
    );
    let b1 = build_executed_block(&store, &h0, vec![tx1], Address::zero(), U256::from(100));
    blockchain.add_block_pipeline(b1.clone(), None).expect("b1");
    store
        .forkchoice_update(vec![], 1, b1.hash(), None, None)
        .await
        .expect("fcu 1");

    let tx2 = sign_legacy_tx(
        1,
        TxKind::Call(recv_a),
        U256::from(200),
        Bytes::new(),
        21_000,
        10,
    );
    let b2 = build_executed_block(
        &store,
        &b1.header,
        vec![tx2],
        Address::zero(),
        U256::from(100),
    );
    blockchain.add_block_pipeline(b2.clone(), None).expect("b2");
    store
        .forkchoice_update(vec![], 2, b2.hash(), None, None)
        .await
        .expect("fcu 2");
    store
        .checkpoint_inline_merkle_v2_through(b1.hash())
        .expect("ckpt 1");

    // Competing 2-block PoW branch from block 1: b2_alt -> b3_alt (without FCU selecting it).
    // Validating b3_alt temporarily displaces EthrexDB to b2_alt and MUST restore canonical b2!
    let tx2_alt = sign_legacy_tx(
        1,
        TxKind::Call(recv_b),
        U256::from(300),
        Bytes::new(),
        21_000,
        10,
    );
    let b2_alt = build_executed_block(
        &store,
        &b1.header,
        vec![tx2_alt],
        Address::zero(),
        U256::from(100),
    );
    blockchain
        .add_block_pipeline(b2_alt.clone(), None)
        .expect("b2_alt");
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((2, b2.hash(), b2.header.state_root)),
        "single-block competing PoW preview must leave canonical b2 active"
    );

    let tx3_alt = sign_legacy_tx(
        2,
        TxKind::Call(recv_b),
        U256::from(400),
        Bytes::new(),
        21_000,
        10,
    );
    // Build b3_alt on top of b2_alt by temporarily reconciling, then restoring b2 before pipeline validation.
    blockchain
        .reconcile_v2_state_to_block(&b2_alt.header)
        .expect("reconcile b2_alt");
    let b3_alt = build_executed_block(
        &store,
        &b2_alt.header,
        vec![tx3_alt],
        Address::zero(),
        U256::from(100),
    );
    blockchain
        .reconcile_v2_state_to_block(&b2.header)
        .expect("restore b2");

    blockchain
        .add_block_pipeline(b3_alt.clone(), None)
        .expect("b3_alt");
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((2, b2.hash(), b2.header.state_root)),
        "multi-block competing PoW validation must restore canonical v2 head b2"
    );

    // Flush + compact + shutdown must seal b2 cleanly through the 3-DB archive coordinator!
    store.flush_all_cfs().expect("flush_all_cfs");
    assert_eq!(
        store
            .inline_merkle_v2_durable_head_block()
            .map(|(n, h, _)| (n, h)),
        Some((2, b2.hash()))
    );
    assert_eq!(archive.highest_archived_block().expect("hi"), Some(2));
    store.shutdown().await.expect("shutdown");
}

/// 11. Indeterminate EthrexDB v6 checkpoint error (e.g. final `sync_data()` failure after root
/// page write) preserves the Archive RocksDB suffix, fences further checkpoints, and reconciles
/// cleanly on reopen under BOTH outcomes (old durable root wins OR new durable root wins).
#[tokio::test(flavor = "multi_thread")]
async fn v6_archive_indeterminate_checkpoint_both_reopen_outcomes() {
    for (mode, expect_durable_on_reopen) in [(1u8, 1u64), (2u8, 3u64)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let sender = addr_for(11);
        let receiver = H160([0xb1; 20]);
        let mut genesis = load_genesis();
        genesis.alloc.insert(
            sender,
            GenesisAccount {
                balance: U256::from(10u128.pow(20)),
                nonce: 0,
                code: Bytes::new(),
                storage: BTreeMap::new(),
            },
        );

        let (store, archive) = new_v6_node(dir.path(), genesis.clone()).await;
        let blockchain = Blockchain::default_with_store(store.clone());
        let mut parent = store.get_block_header(0).expect("h0").expect("present");
        let mut headers = vec![parent.clone()];

        for n in 1..=3u64 {
            let tx = sign_legacy_tx(
                n - 1,
                TxKind::Call(receiver),
                U256::from(1_000 * n),
                Bytes::new(),
                21_000,
                11,
            );
            let block =
                build_executed_block(&store, &parent, vec![tx], Address::zero(), U256::zero());
            let hash = block.hash();
            blockchain
                .add_block_pipeline(block.clone(), None)
                .expect("exec");
            store
                .forkchoice_update(vec![], n, hash, None, None)
                .await
                .expect("fcu");
            headers.push(block.header.clone());
            parent = block.header;
        }
        // Seal block 1 cleanly first.
        store
            .checkpoint_inline_merkle_v2_through(headers[1].hash())
            .expect("ckpt 1");
        assert_eq!(archive.highest_archived_block().expect("hi"), Some(1));

        // Inject indeterminate Step 2 error when checkpointing through block 3:
        // mode=1 => old root (block 1) remains on disk;
        // mode=2 => new root (block 3) landed on disk before final sync_data() error.
        store.fail_next_inline_merkle_v2_checkpoint(mode == 2);
        let err = store
            .checkpoint_inline_merkle_v2_through(headers[3].hash())
            .expect_err("injected indeterminate checkpoint must return Err");
        assert!(err.to_string().contains("injected indeterminate"));

        // Archive suffix 1..=3 MUST be preserved untouched (NOT truncated!).
        assert_eq!(
            archive.highest_archived_block().expect("hi preserved"),
            Some(3),
            "mode={mode}: archive suffix must be preserved on indeterminate checkpoint error"
        );
        // Further checkpoints MUST be fenced fail-closed until restart reconciliation.
        let fenced_err = store
            .checkpoint_inline_merkle_v2_through(headers[3].hash())
            .expect_err("subsequent checkpoint must be fenced");
        assert!(
            fenced_err.to_string().contains("fenced"),
            "expected fenced error, got: {fenced_err}"
        );

        // Simulate abrupt crash (drop without shutdown) and reopen.
        store.wait_for_persistence_idle().await.expect("drain");
        drop((store, blockchain, archive));

        let (mut store2, archive2) = open_v6_store(dir.path());
        store2
            .add_initial_state(genesis)
            .await
            .expect("reopen add_initial_state");
        assert_eq!(
            store2
                .inline_merkle_v2_durable_head_block()
                .map(|(n, _, _)| n),
            Some(expect_durable_on_reopen),
            "mode={mode}: unexpected durable head on reopen"
        );
        assert_eq!(
            archive2
                .highest_archived_block()
                .expect("hi after reconcile"),
            Some(expect_durable_on_reopen),
            "mode={mode}: archive must reconcile cleanly to whichever EthrexDB root won"
        );

        if expect_durable_on_reopen == 1 {
            // Outcome A (old root won): historical reads 0..=1 match, and lag blocks 2..=3 replay cleanly!
            let bc2 = Blockchain::default_with_store(store2.clone());
            for n in 2..=3u64 {
                let blk = store2
                    .get_block_by_number(n)
                    .await
                    .expect("get blk")
                    .expect("present");
                bc2.add_block_pipeline(blk, None).expect("replay lag");
            }
            store2
                .checkpoint_inline_merkle_v2_through(headers[3].hash())
                .expect("re-checkpoint 3 after recovery");
            assert_eq!(archive2.highest_archived_block().expect("hi 3"), Some(3));
        }

        // In BOTH outcomes, ALL historical states 0..=3 are bit-exact!
        for (n, expected_bal) in [
            (0usize, None),
            (1, Some(1_000u64)),
            (2, Some(3_000)),
            (3, Some(6_000)),
        ] {
            let view = store2
                .state_view_at(n as u64, headers[n].state_root)
                .expect("view")
                .expect("present");
            assert_eq!(
                view.account_info(receiver)
                    .expect("acct")
                    .map(|a| a.balance),
                expected_bal.map(U256::from),
                "mode={mode}: historical balance mismatch at block {n}"
            );
        }
        store2.shutdown().await.expect("shutdown 2");
    }
}

/// `get_account_proof_at_sync` serves native EIP-1186 proofs for live EthrexDB v6 blocks
/// (preserving order and duplicate storage keys, plus absent accounts) and cleanly returns `None`
/// for older archived blocks in `plain` mode; `generate_witness_and_bal_for_blocks_with_fee_configs`
/// reports archived-without-trie-nodes cleanly for archived parents in `plain` mode.
#[tokio::test(flavor = "multi_thread")]
async fn v6_archive_live_get_proof_and_plain_archived_fallback() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(12);
    let contract = H160([0xC2; 20]);
    let absent = H160([0xCD; 20]);
    let s0 = H256::from_low_u64_be(0);
    let s1 = H256::from_low_u64_be(1);
    let s2 = H256::from_low_u64_be(2);
    let mut init_storage = BTreeMap::new();
    init_storage.insert(U256::from(0), U256::from(0xAAAAu64));
    let mut genesis = load_genesis();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    // SSTORE(calldataload(0), calldataload(32))
    let contract_code = Bytes::from_static(&[0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00]);
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::from(777u64),
            nonce: 1,
            code: contract_code,
            storage: init_storage,
        },
    );

    let (store, archive) = new_v6_node(dir.path(), genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let h0 = store.get_block_header(0).expect("h0").expect("present");

    // Block 1: write slot 1 = 0xBBBB.
    let mut cd1 = Vec::with_capacity(64);
    cd1.extend_from_slice(s1.as_bytes());
    cd1.extend_from_slice(&U256::from(0xBBBBu64).to_big_endian());
    let tx1 = sign_legacy_tx(
        0,
        TxKind::Call(contract),
        U256::zero(),
        Bytes::from(cd1),
        100_000,
        12,
    );
    let b1 = build_executed_block(&store, &h0, vec![tx1], Address::zero(), U256::zero());
    blockchain.add_block_pipeline(b1.clone(), None).expect("b1");
    store
        .forkchoice_update(vec![], 1, b1.hash(), None, None)
        .await
        .expect("fcu 1");

    // Block 2: write slot 1 = 0xCCCC.
    let mut cd2 = Vec::with_capacity(64);
    cd2.extend_from_slice(s1.as_bytes());
    cd2.extend_from_slice(&U256::from(0xCCCCu64).to_big_endian());
    let tx2 = sign_legacy_tx(
        1,
        TxKind::Call(contract),
        U256::zero(),
        Bytes::from(cd2),
        100_000,
        12,
    );
    let b2 = build_executed_block(&store, &b1.header, vec![tx2], Address::zero(), U256::zero());
    blockchain.add_block_pipeline(b2.clone(), None).expect("b2");
    store
        .forkchoice_update(vec![], 2, b2.hash(), None, None)
        .await
        .expect("fcu 2");

    // Live unsealed block 2 proof via `get_account_proof_at_sync` (with duplicate & absent keys).
    let keys = [s1, s0, s1, s2];
    let live_proof = store
        .get_account_proof_at_sync(2, b2.header.state_root, contract, &keys)
        .expect("live proof ok")
        .expect("live proof must be present on EthrexDB v6");
    let direct_proof = store
        .get_account_proof_sync(b2.header.state_root, contract, &keys)
        .expect("direct proof ok")
        .expect("direct proof present");
    assert_eq!(live_proof.account, direct_proof.account);
    assert_eq!(live_proof.proof, direct_proof.proof);
    assert!(!live_proof.proof.is_empty());
    assert_eq!(live_proof.storage_proof.len(), keys.len());
    assert_eq!(live_proof.storage_proof[0].key, s1);
    assert_eq!(live_proof.storage_proof[0].value, U256::from(0xCCCCu64));
    assert_eq!(live_proof.storage_proof[1].key, s0);
    assert_eq!(live_proof.storage_proof[1].value, U256::from(0xAAAAu64));
    assert_eq!(live_proof.storage_proof[2].key, s1);
    assert_eq!(live_proof.storage_proof[2].value, U256::from(0xCCCCu64));
    assert_eq!(live_proof.storage_proof[3].key, s2);
    assert_eq!(live_proof.storage_proof[3].value, U256::zero());
    assert_eq!(
        live_proof
            .storage_proof
            .iter()
            .map(|sp| (&sp.key, &sp.value, &sp.proof))
            .collect::<Vec<_>>(),
        direct_proof
            .storage_proof
            .iter()
            .map(|sp| (&sp.key, &sp.value, &sp.proof))
            .collect::<Vec<_>>(),
    );

    // Absent account on live block 2.
    let absent_proof = store
        .get_account_proof_at_sync(2, b2.header.state_root, absent, &[s0])
        .expect("absent proof ok")
        .expect("absent proof present");
    assert!(absent_proof.account.is_none());
    assert!(!absent_proof.proof.is_empty());
    assert_eq!(absent_proof.storage_proof.len(), 1);
    assert_eq!(absent_proof.storage_proof[0].value, U256::zero());
    assert!(absent_proof.storage_proof[0].proof.is_empty());

    // Seal through block 2 so block 1 is strictly archived (outside EthrexDB's live window).
    store.commit_through_head().await.expect("ckpt 2");
    assert_eq!(archive.highest_archived_block().expect("hi"), Some(2));
    assert!(
        !store
            .has_state_root(b1.header.state_root)
            .expect("has root 1"),
        "block 1 must no longer be in live EthrexDB window after sealing block 2"
    );

    // Durable live block 2 STILL serves a full valid proof.
    let durable_proof = store
        .get_account_proof_at_sync(2, b2.header.state_root, contract, &[s0, s1])
        .expect("durable proof ok")
        .expect("durable live block 2 must still serve proof");
    assert_eq!(durable_proof.storage_proof[0].value, U256::from(0xAAAAu64));
    assert_eq!(durable_proof.storage_proof[1].value, U256::from(0xCCCCu64));

    // Archived block 1 in `plain` mode cleanly returns `Ok(None)`.
    assert!(
        store
            .get_account_proof_at_sync(1, b1.header.state_root, contract, &[s0])
            .expect("archived plain proof ok")
            .is_none(),
        "plain archive must return None for archived block proofs"
    );

    // Witness generation for block 2 (whose parent is archived block 1) reports a clear
    // archived-without-trie-nodes error instead of ParentStateNotFound.
    let witness_err = match blockchain
        .generate_witness_and_bal_for_blocks_with_fee_configs(&[b2.clone()], None)
        .await
    {
        Ok(_) => panic!("plain archived parent must reject witness generation"),
        Err(err) => err,
    };
    assert!(
        witness_err
            .to_string()
            .contains("archived without trie nodes"),
        "expected archived-without-trie-nodes error, got: {witness_err}"
    );

    store.shutdown().await.expect("shutdown");
}

/// `live_state_root` reports EthrexDB's real snapshot state root (allowing direct archive
/// queries at `block_number == disk_edge_block`), and equal-state-root unsealed children never
/// alias the durable snapshot pinned via `At::BlockHash`.
#[tokio::test(flavor = "multi_thread")]
async fn v6_archive_live_state_root_and_equal_root_block_hash_pinning() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(13);
    let recv = H160([0xD3; 20]);
    let mut genesis = load_genesis();
    // Shanghai has no per-block system calls (no EIP-4788/EIP-2935), so an empty block 2
    // keeps the exact same state root as durable block 1 while having a distinct block hash.
    genesis.config.shanghai_time = Some(0);
    genesis.config.cancun_time = None;
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, archive) = new_v6_node(dir.path(), genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let h0 = store.get_block_header(0).expect("h0").expect("present");

    // Block 1: non-empty transfer, sealed durably.
    let tx1 = sign_legacy_tx(
        0,
        TxKind::Call(recv),
        U256::from(4_200),
        Bytes::new(),
        21_000,
        13,
    );
    let b1 = build_executed_block(&store, &h0, vec![tx1], Address::zero(), U256::zero());
    blockchain.add_block_pipeline(b1.clone(), None).expect("b1");
    store
        .forkchoice_update(vec![], 1, b1.hash(), None, None)
        .await
        .expect("fcu 1");
    store.commit_through_head().await.expect("ckpt 1");

    // Block 2 (unsealed): empty block with IDENTICAL state_root to durable block 1!
    let b2 = build_executed_block(
        &store,
        &b1.header,
        Vec::new(),
        Address::zero(),
        U256::zero(),
    );
    assert_eq!(b2.header.state_root, b1.header.state_root);
    assert_ne!(b2.hash(), b1.hash());
    blockchain.add_block_pipeline(b2.clone(), None).expect("b2");

    // `disk_snapshot()` pins exact durable block 1 (`state_root()` matches `b1.header.state_root`)
    // and direct archive `state_view` at `disk_edge_block` validates `live_state_root` cleanly!
    let disk = store.disk_snapshot().expect("disk_snapshot");
    assert_eq!(disk.edge_block, Some(1));
    assert_eq!(disk.edge_hash, Some(b1.hash()));
    assert_eq!(disk.view.state_root(), Some(b1.header.state_root));
    assert_eq!(
        ethrex_archive::lookup::live_state_root(disk.view.as_ref()).expect("live_state_root"),
        b1.header.state_root
    );

    let direct_view = archive
        .state_view(1, b1.header.state_root, 1, Some(b1.hash()), disk.view)
        .expect("direct archive state_view at disk edge")
        .expect("archive must accept disk_edge_block with real EthrexDB state_root");
    assert_eq!(
        direct_view
            .account_state(recv)
            .expect("acct")
            .map(|a| a.balance),
        Some(U256::from(4_200))
    );

    store.shutdown().await.expect("shutdown");
}

/// `reconcile_to` rejects an archive-behind disk edge WITHOUT deleting an unreached
/// `PENDING_REORG_KEY` so a mis-paired higher DB cannot destroy a staged reorg marker.
#[test]
fn v6_archive_reconcile_behind_preserves_pending_reorg() {
    let dir = tempfile::tempdir().expect("tempdir");
    let archive = RocksDbArchiveStore::open(dir.path(), ArchiveMode::Plain).expect("open archive");
    archive.reconcile_to(0, None).expect("init at 0");

    // Archive block 1 cleanly.
    let h1 = H256::repeat_byte(0x11);
    let r1 = H256::repeat_byte(0xA1);
    let acct1_key = ethrex_trie::Nibbles::from_bytes(H256::repeat_byte(0x01).as_bytes()).into_vec();
    let layer1 = ethrex_storage::archive::ArchiveCommitLayer {
        block_number: 1,
        block_hash: h1,
        parent_state_root: r1,
        account_trie_diff: Vec::new(),
        storage_trie_diff: Vec::new(),
        account_flat_diff: vec![(acct1_key, None)],
        storage_flat_diff: Vec::new(),
    };
    archive
        .on_before_commit(None, &[layer1], Some(0), None)
        .expect("commit block 1");
    archive.on_after_commit(None).expect("after commit 1");

    // Stage a pending reorg replacing block 1 with block 1' (top = block 1', hash h1_alt).
    let h1_alt = H256::repeat_byte(0x22);
    let r1_alt = H256::repeat_byte(0xB2);
    let acct2_key = ethrex_trie::Nibbles::from_bytes(H256::repeat_byte(0x02).as_bytes()).into_vec();
    let layer1_alt = ethrex_storage::archive::ArchiveCommitLayer {
        block_number: 1,
        block_hash: h1_alt,
        parent_state_root: r1_alt,
        account_trie_diff: Vec::new(),
        storage_trie_diff: Vec::new(),
        account_flat_diff: vec![(acct2_key, None)],
        storage_flat_diff: Vec::new(),
    };
    archive
        .on_before_commit(Some((1, 1)), &[layer1_alt], Some(1), None)
        .expect("stage pending reorg");

    // Attempt to reconcile with a mis-paired DB whose disk edge is ahead (block 5 > highest 1):
    // must fail AND keep PENDING_REORG_KEY intact!
    let err = archive
        .reconcile_to(5, Some(H256::repeat_byte(0x55)))
        .expect_err("archive-behind reconcile must fail");
    assert!(
        err.to_string()
            .contains("refusing to discard pending reorg"),
        "expected archive-behind pending-reorg guard, got: {err}"
    );

    // Reconciling with the true committed reorg top (block 1, h1_alt) must STILL find and apply
    // the preserved pending reorg!
    archive
        .reconcile_to(1, Some(h1_alt))
        .expect("preserved pending reorg must apply cleanly");
    assert_eq!(archive.highest_archived_block().expect("hi"), Some(1));
}
