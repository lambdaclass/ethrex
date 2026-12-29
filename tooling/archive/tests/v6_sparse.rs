//! End-to-end integration, differential, RPC, rollback, and planted-bug kill tests for
//! EthrexDB v6 native sparse archives (`--storage-backend ethrexdb --archive.mode sparse`).

mod common;

use std::{collections::BTreeMap, path::Path, sync::Arc};

use bytes::Bytes;
use ethrex_archive::{
    ArchiveMode, RocksDbArchiveStore,
    era_parallel::{bootstrap_era_from_checkpoint, export_checkpoint_with_archive},
    native_merkle::{
        MERKLE_BLOCK_ROOT, MERKLE_CHECKPOINTS, MERKLE_DIRTY_PREFIXES, MERKLE_STATE_HISTORY,
        state_shard_key,
    },
    snapshot_sync::{
        DownloadConfig, ExpectedTip, RestoredTip, SnapshotArchiveSegment, SnapshotBootstrapEntry,
        SnapshotFileEntry, SnapshotManifest, SnapshotRestore, export_bootstrap_sidecar,
        fetch_manifest, resolve_snapshot_plan, snapshot_http_client,
    },
};
use ethrex_blockchain::{
    Blockchain,
    simulate::{SimulationBlockSpec, SimulationRequest},
};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::EMPTY_TRIE_HASH,
    types::{
        AccountState, Block, BlockBody, BlockHeader, ChainConfig, GenericTransaction, Genesis,
        GenesisAccount, LegacyTransaction, Transaction, TxKind, Withdrawal,
        compute_receipts_root_and_logs_bloom, compute_transactions_root,
    },
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    DatadirLock, EngineType, IntermediateStateRoots, SNAPSHOT_SYNC_DIR, Store, StoreConfig,
    archive::ArchiveBackend, error::StoreError, store::AccountProof,
};
use ethrex_trie::{Node, Trie};
use ethrex_vm::Evm;
use rocksdb::{ColumnFamilyDescriptor, DB, Options};
use secp256k1::SecretKey;

fn load_genesis() -> Genesis {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let genesis_path = manifest_dir.join("../../fixtures/genesis/l1.json");
    let raw = std::fs::read_to_string(&genesis_path).expect("read l1.json");
    let mut genesis: Genesis = serde_json::from_str(&raw).expect("parse l1.json");
    // Shanghai has no per-block system calls so empty blocks preserve identical state roots.
    genesis.config.shanghai_time = Some(0);
    genesis.config.cancun_time = None;
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis
}

fn empty_requests_hash() -> H256 {
    H256([
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ])
}

fn key_for(seed: u8) -> SecretKey {
    SecretKey::from_byte_array(&[seed.max(1); 32]).expect("valid secret key")
}

fn addr_for(seed: u8) -> Address {
    common::sender_address(&key_for(seed))
}

fn sign_legacy_tx(
    nonce: u64,
    to: TxKind,
    value: U256,
    data: Bytes,
    gas: u64,
    seed: u8,
) -> Transaction {
    use ethrex_rlp::encode::PayloadRLPEncode;
    let key = key_for(seed);
    let mut tx = LegacyTransaction {
        nonce,
        gas_price: U256::from(20_000_000_000u64),
        gas,
        to,
        value,
        data,
        ..Default::default()
    };
    let hash = keccak(tx.encode_payload_to_vec());
    let msg = secp256k1::Message::from_digest(hash.0);
    let (recovery_id, sig) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&msg, &key)
        .serialize_compact();
    tx.v = U256::from(27u8 + u8::try_from(i32::from(recovery_id)).expect("rec id"));
    tx.r = U256::from_big_endian(&sig[..32]);
    tx.s = U256::from_big_endian(&sig[32..]);
    Transaction::LegacyTransaction(tx)
}

fn build_executed_block(
    store: &Store,
    parent: &BlockHeader,
    txs: Vec<Transaction>,
    coinbase: Address,
) -> Block {
    build_executed_block_with_difficulty(store, parent, txs, coinbase, U256::zero())
}

fn build_executed_block_with_difficulty(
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
    let gas_limit = parent.gas_limit;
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
    let (receipts_root, logs_bloom) =
        compute_receipts_root_and_logs_bloom(&exec.receipts, &NativeCrypto);
    block.header.receipts_root = receipts_root;
    block.header.logs_bloom = logs_bloom;
    block.header.gas_used = exec.receipts.last().map_or(0, |r| r.cumulative_gas_used);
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

async fn new_v6_sparse_node(
    dir: &Path,
    genesis: Genesis,
    stride: u64,
    bulk_ingest: bool,
) -> (Store, Arc<RocksDbArchiveStore>) {
    let archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            dir.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(stride),
        )
        .expect("open sparse archive"),
    );
    archive.set_bulk_ingest(bulk_ingest);
    let mut store = Store::new_with_config(
        dir.join("db"),
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(archive.clone()),
            ..Default::default()
        },
    )
    .expect("open ethrexdb hybrid store");
    store
        .add_initial_state(genesis)
        .await
        .expect("add_initial_state");
    (store, archive)
}

/// Independently verifies an EIP-1186 proof list (`Vec<Vec<u8>>`) against `expected_root` for
/// `hashed_key`, returning `Ok(Some(value_rlp))` for inclusion or `Ok(None)` for valid
/// cryptographic non-existence!
fn verify_mpt_proof_strict(
    expected_root: H256,
    hashed_key: H256,
    proof_nodes: &[Vec<u8>],
) -> Result<Option<Vec<u8>>, String> {
    if expected_root == *EMPTY_TRIE_HASH {
        if proof_nodes.is_empty() {
            return Ok(None);
        }
        return Err("non-empty proof for empty trie".to_string());
    }
    if proof_nodes.is_empty() {
        return Err("empty proof for non-empty trie".to_string());
    }
    // Check root node hashes to `expected_root` and every subsequent node is referenced by hash.
    let mut by_hash: BTreeMap<H256, Node> = BTreeMap::new();
    for (i, raw) in proof_nodes.iter().enumerate() {
        let h = keccak(raw);
        if i == 0 && h != expected_root {
            return Err(format!(
                "root proof node hash {h:#x} != expected root {expected_root:#x}"
            ));
        }
        let node = Node::decode(raw).map_err(|e| format!("RLP decode node {i}: {e}"))?;
        by_hash.insert(h, node);
    }

    let trie =
        Trie::from_nodes(expected_root, &by_hash).map_err(|e| format!("Trie::from_nodes: {e}"))?;
    trie.get(hashed_key.as_bytes())
        .map_err(|e| format!("trie.get on proof nodes: {e}"))
}

fn assert_account_proof_valid(
    state_root: H256,
    address: Address,
    proof: &AccountProof,
    expected_account: Option<&AccountState>,
    expected_slots: &[(H256, U256)],
    label: &str,
) {
    let hashed_addr = keccak(address);
    let verified_acct_rlp = verify_mpt_proof_strict(state_root, hashed_addr, &proof.proof)
        .unwrap_or_else(|e| panic!("{label}: account proof invalid: {e}"));
    match expected_account {
        Some(want) => {
            assert_eq!(
                proof.account.as_ref(),
                Some(want),
                "{label}: account mismatch"
            );
            let rlp = verified_acct_rlp.expect("expected account inclusion");
            let decoded = AccountState::decode(&rlp).expect("decode account rlp");
            assert_eq!(
                &decoded, want,
                "{label}: verified proof account RLP mismatch"
            );
            assert_eq!(proof.storage_proof.len(), expected_slots.len());
            for (sp, &(want_key, want_val)) in proof.storage_proof.iter().zip(expected_slots) {
                assert_eq!(sp.key, want_key, "{label}: storage key order mismatch");
                assert_eq!(sp.value, want_val, "{label}: storage value mismatch");
                let hashed_slot = keccak(want_key);
                let verified_slot =
                    verify_mpt_proof_strict(want.storage_root, hashed_slot, &sp.proof)
                        .unwrap_or_else(|e| {
                            panic!("{label}: storage proof for {want_key:#x} invalid: {e}")
                        });
                if want_val.is_zero() {
                    assert!(
                        verified_slot.is_none(),
                        "{label}: expected zero slot non-existence"
                    );
                } else {
                    let rlp = verified_slot.expect("expected slot inclusion");
                    assert_eq!(U256::decode(&rlp).expect("decode u256"), want_val);
                }
            }
        }
        None => {
            assert!(proof.account.is_none(), "{label}: expected absent account");
            assert!(
                verified_acct_rlp.is_none(),
                "{label}: proof proved presence for absent account"
            );
            assert_eq!(proof.storage_proof.len(), expected_slots.len());
            for sp in &proof.storage_proof {
                assert_eq!(sp.value, U256::zero());
                assert!(sp.proof.is_empty());
            }
        }
    }
}

/// End-to-end EthrexDB v6 `--archive.mode sparse` lifecycle:
/// - Multi-block checkpoint spanning across stride boundaries (`D=0 -> T=6` crossing `C=4`, and `C=8`).
/// - Empty block (`SameAsParent`), `SSTORE` overwrites, slot deletions, and `SELFDESTRUCT` wipe + recreate.
/// - Cold reopen (so blocks `0..=9` are strictly outside EthrexDB's live window).
/// - Cryptographic verification of EIP-1186 `eth_getProof` at EVERY SINGLE block `0..=10`!
#[tokio::test(flavor = "multi_thread")]
async fn v6_sparse_full_lifecycle_historical_proofs_across_strides_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(1);
    let eoa = H160([0xE1; 20]);
    let absent = H160([0xEE; 20]);
    let contract = H160([0xC1; 20]);
    let s0 = H256::from_low_u64_be(0);
    let s1 = H256::from_low_u64_be(1);
    let s2 = H256::from_low_u64_be(2);

    // If calldatasize == 0: SELFDESTRUCT(0); else SSTORE(calldataload(0), calldataload(32)).
    let contract_code = Bytes::from_static(&[
        0x36, 0x15, 0x60, 0x0d, 0x57, 0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00, 0x5b, 0x60,
        0x00, 0xff,
    ]);
    let mut init_storage = BTreeMap::new();
    init_storage.insert(U256::from(0), U256::from(0x1111u64));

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
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::from(500u64),
            nonce: 1,
            code: contract_code,
            storage: init_storage,
        },
    );

    let (store, archive) = new_v6_sparse_node(dir.path(), genesis.clone(), 4, false).await;
    assert!(archive.supports_proofs());
    let blockchain = Blockchain::default_with_store(store.clone());

    let h0 = store.get_block_header(0).expect("h0").expect("present");
    let mut headers = vec![h0.clone()];
    let mut expected_eoa_bal: Vec<Option<U256>> = vec![None];
    let mut expected_contract_alive: Vec<bool> = vec![true];
    let mut expected_slots: Vec<Vec<(H256, U256)>> = vec![vec![
        (s0, U256::from(0x1111u64)),
        (s1, U256::zero()),
        (s2, U256::zero()),
    ]];

    let mut nonce = 0u64;
    let mut parent = h0;
    let mut cur_eoa: Option<U256> = None;
    let mut cur_s0 = U256::from(0x1111u64);
    let mut cur_s1 = U256::zero();
    let mut cur_alive = true;

    let make_sstore = |slot: H256, val: U256| -> Bytes {
        let mut cd = Vec::with_capacity(64);
        cd.extend_from_slice(slot.as_bytes());
        cd.extend_from_slice(&val.to_big_endian());
        Bytes::from(cd)
    };

    for n in 1..=10u64 {
        let txs = match n {
            1 | 2 | 4 | 6 | 8 | 10 => {
                let delta = U256::from(n * 1_000);
                cur_eoa = Some(cur_eoa.unwrap_or_default() + delta);
                let tx = sign_legacy_tx(nonce, TxKind::Call(eoa), delta, Bytes::new(), 21_000, 1);
                nonce += 1;
                vec![tx]
            }
            3 => {
                // Empty block -> tests SameAsParent root summary!
                vec![]
            }
            5 => {
                cur_s1 = U256::from(0x5555u64);
                let tx = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    make_sstore(s1, cur_s1),
                    100_000,
                    1,
                );
                nonce += 1;
                vec![tx]
            }
            7 => {
                // Delete slot s1 back to 0!
                cur_s1 = U256::zero();
                let tx = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    make_sstore(s1, U256::zero()),
                    100_000,
                    1,
                );
                nonce += 1;
                vec![tx]
            }
            9 => {
                // SELFDESTRUCT wipes contract + genesis slot s0!
                cur_alive = false;
                cur_s0 = U256::zero();
                cur_s1 = U256::zero();
                let tx = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    Bytes::new(),
                    100_000,
                    1,
                );
                nonce += 1;
                vec![tx]
            }
            _ => unreachable!(),
        };

        let blk = build_executed_block(&store, &parent, txs, Address::zero());
        let hash = blk.hash();
        blockchain
            .add_block_pipeline(blk.clone(), None)
            .expect("add block");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(blk.header.clone());
        expected_eoa_bal.push(cur_eoa);
        expected_contract_alive.push(cur_alive);
        expected_slots.push(vec![(s0, cur_s0), (s1, cur_s1), (s2, U256::zero())]);
        parent = blk.header;

        // Deliberately checkpoint across stride boundary C=4 in ONE batch (D=0 -> T=6),
        // then across stride boundary C=8 in a second batch (D=6 -> T=10)!
        if n == 6 || n == 10 {
            store
                .checkpoint_inline_merkle_v2_through(hash)
                .expect("v6 sparse checkpoint");
        }
    }

    assert_eq!(archive.highest_archived_block().expect("hi"), Some(10));
    store.shutdown().await.expect("shutdown");
    drop((store, blockchain, archive));

    // Cold reopen: only block 10 is live in EthrexDB; blocks 0..=9 are strictly historical!
    let archive2 = Arc::new(
        RocksDbArchiveStore::open_existing(dir.path().join("archive")).expect("reopen archive"),
    );
    let store2 = Store::new_with_config(
        dir.path().join("db"),
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(archive2.clone()),
            ..Default::default()
        },
    )
    .expect("reopen store");
    store2
        .load_initial_state()
        .await
        .expect("load_initial_state");

    // Verify EVERY SINGLE BLOCK 0..=10 cryptographically!
    let keys = [s0, s1, s2];
    for n in 0..=10usize {
        let hdr = &headers[n];
        let view = store2
            .state_view_at(n as u64, hdr.state_root)
            .expect("state_view_at")
            .expect("present");

        // 1. Contract proof (including duplicate slot key test on block 5).
        let want_contract = view.account_state(contract).expect("contract state");
        assert_eq!(want_contract.is_some(), expected_contract_alive[n]);
        let contract_proof = store2
            .get_account_proof_at_sync(n as u64, hdr.state_root, contract, &keys)
            .expect("contract proof ok")
            .expect("contract proof present");
        assert_account_proof_valid(
            hdr.state_root,
            contract,
            &contract_proof,
            want_contract.as_ref(),
            &expected_slots[n],
            &format!("block {n} contract"),
        );

        // 2. EOA proof (absent at block 0, present at 1..=10).
        let want_eoa = view.account_state(eoa).expect("eoa state");
        assert_eq!(want_eoa.as_ref().map(|a| a.balance), expected_eoa_bal[n]);
        let eoa_proof = store2
            .get_account_proof_at_sync(n as u64, hdr.state_root, eoa, &[s0])
            .expect("eoa proof ok")
            .expect("eoa proof present");
        assert_account_proof_valid(
            hdr.state_root,
            eoa,
            &eoa_proof,
            want_eoa.as_ref(),
            &[(s0, U256::zero())],
            &format!("block {n} eoa"),
        );

        // 3. Always-absent address non-existence proof.
        let absent_proof = store2
            .get_account_proof_at_sync(n as u64, hdr.state_root, absent, &[s0])
            .expect("absent proof ok")
            .expect("absent proof present");
        assert_account_proof_valid(
            hdr.state_root,
            absent,
            &absent_proof,
            None,
            &[(s0, U256::zero())],
            &format!("block {n} absent"),
        );
    }

    store2.shutdown().await.expect("shutdown 2");
}

/// Historical `eth_simulateV1` and `debug_executionWitness` on strictly archived EthrexDB v6
/// sparse blocks (blocks outside EthrexDB's live window).
#[tokio::test(flavor = "multi_thread")]
async fn v6_sparse_historical_simulate_v1_and_execution_witness() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(2);
    let recv = H160([0xB2; 20]);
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

    let (store, _archive) = new_v6_sparse_node(dir.path(), genesis, 3, false).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut parent = store.get_block_header(0).expect("h0").expect("present");
    let mut blocks = Vec::new();
    for n in 1..=6u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(recv),
            U256::from(n * 500),
            Bytes::new(),
            21_000,
            2,
        );
        let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        blockchain
            .add_block_pipeline(blk.clone(), None)
            .expect("add");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        parent = blk.header.clone();
        blocks.push(blk);
    }
    store.commit_through_head().await.expect("seal 6");
    assert!(
        !store
            .has_state_root(blocks[1].header.state_root)
            .expect("has root 2"),
        "block 2 must be strictly archived outside live EthrexDB window"
    );

    // A. `eth_simulateV1` of blocks #3 to #5 over strictly archived block #2!
    let sim_block = |n: u64| SimulationBlockSpec {
        overrides: ethrex_blockchain::simulate::SimBlockOverrides {
            coinbase: Some(Address::zero()),
            base_fee_per_gas: blocks[n as usize - 1].header.base_fee_per_gas,
            ..Default::default()
        },
        state_overrides: Default::default(),
        calls: vec![GenericTransaction {
            from: sender,
            to: TxKind::Call(recv),
            value: U256::from(n * 500),
            gas: Some(21_000),
            nonce: Some(n - 1),
            gas_price: U256::from(20_000_000_000u64),
            ..Default::default()
        }],
    };
    let sim_req = SimulationRequest {
        base: blocks[1].header.clone(),
        blocks: (3..=5).map(sim_block).collect(),
        validation: true,
        trace_transfers: false,
        gas_cap: 30_000_000,
        cancelled: None,
    };
    let sim_res = blockchain
        .simulate_v1(sim_req)
        .expect("historical simulate on v6 sparse archive must succeed");
    let roots: Vec<_> = sim_res.iter().map(|b| b.block.header.state_root).collect();
    let canonical: Vec<_> = blocks[2..5].iter().map(|b| b.header.state_root).collect();
    assert_eq!(
        roots, canonical,
        "simulated historical state roots must match the real canonical ones!"
    );

    // B. `debug_executionWitness` for strictly archived block #3 (parent = archived block #2)!
    let (witness, _bals) = blockchain
        .generate_witness_and_bal_for_blocks_with_fee_configs(&[blocks[2].clone()], None)
        .await
        .expect("historical witness generation on v6 sparse archive must succeed");
    assert!(
        witness.state_trie_root.is_some(),
        "historical execution witness must contain verified state trie root"
    );

    store.shutdown().await.expect("shutdown");
}

/// Pre-Byzantium historical `IntermediateStateRoots` works on strictly archived EthrexDB v6
/// sparse parent blocks.
#[tokio::test(flavor = "multi_thread")]
async fn v6_sparse_pre_byzantium_historical_intermediate_state_roots() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = load_genesis();
    genesis.config = ChainConfig {
        chain_id: 1,
        homestead_block: Some(0),
        ..Default::default()
    };
    let sender = addr_for(3);
    let recv = H160([0xA3; 20]);
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(20)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, _archive) = new_v6_sparse_node(dir.path(), genesis, 2, false).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut parent = store.get_block_header(0).expect("h0").expect("present");
    let mut headers = vec![parent.clone()];
    for n in 1..=3u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(recv),
            U256::from(n * 1_000),
            Bytes::new(),
            21_000,
            3,
        );
        let blk = build_executed_block_with_difficulty(
            &store,
            &parent,
            vec![tx],
            Address::zero(),
            U256::from(100),
        );
        let hash = blk.hash();
        blockchain
            .add_block_pipeline(blk.clone(), None)
            .expect("add pow");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store.commit_through_head().await.expect("seal 3");
    assert!(
        !store
            .has_state_root(headers[1].state_root)
            .expect("has root 1")
    );

    // Open `IntermediateStateRoots` on strictly archived pre-Byzantium block #1!
    let mut isr = IntermediateStateRoots::new_for_parent_hash(
        &store,
        1,
        headers[1].hash(),
        headers[1].state_root,
    )
    .expect("isr ok")
    .expect("v6 sparse archive must open IntermediateStateRoots on archived parent");

    // Re-execute block 2's single tx and verify post-tx root equals headers[2].state_root!
    let blk2 = store
        .get_block_by_number(2)
        .await
        .expect("get blk2")
        .expect("present");
    let vm_db =
        ethrex_blockchain::vm::StoreVmDatabase::new_read_only(store.clone(), headers[1].clone())
            .expect("vm_db");
    let crypto: Arc<dyn ethrex_crypto::Crypto> = Arc::new(NativeCrypto);
    let mut vm = Evm::new_for_l1(vm_db, crypto);
    let _ = vm.execute_block(&blk2).expect("exec blk2");
    let updates = vm.get_state_transitions().expect("transitions");
    let computed_root = isr.apply(&updates).expect("apply updates");
    assert_eq!(computed_root, headers[2].state_root);

    store.shutdown().await.expect("shutdown");
}

/// Confirmed checkpoint skip cleanly rolls back all native Merkle CFs, and retry succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn v6_sparse_checkpoint_skip_rolls_back_native_merkle_and_retries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(4);
    let recv = H160([0xA4; 20]);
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

    let (store, archive) = new_v6_sparse_node(dir.path(), genesis, 2, false).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut parent = store.get_block_header(0).expect("h0").expect("present");
    let mut headers = vec![parent.clone()];
    for n in 1..=4u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(recv),
            U256::from(n * 1_000),
            Bytes::new(),
            21_000,
            4,
        );
        let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        blockchain
            .add_block_pipeline(blk.clone(), None)
            .expect("add");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(blk.header.clone());
        parent = blk.header;
    }

    // Displace EthrexDB active head back to block 1 -> checkpoint(4) skips cleanly.
    store
        .rollback_inline_merkle_v2_to_block(1, headers[1].hash(), headers[1].state_root)
        .expect("rollback to 1");
    store
        .checkpoint_inline_merkle_v2_through(headers[4].hash())
        .expect("skipped checkpoint returns Ok");
    assert_eq!(archive.highest_archived_block().expect("hi"), None);

    // Reconcile back to 4 and retry -> succeeds and serves proofs at ALL blocks 0..=4!
    blockchain
        .reconcile_v2_state_to_block(&headers[4])
        .expect("reconcile to 4");
    store
        .checkpoint_inline_merkle_v2_through(headers[4].hash())
        .expect("retry checkpoint 4");
    assert_eq!(archive.highest_archived_block().expect("hi"), Some(4));

    for (n, header) in headers[..=4].iter().enumerate() {
        let proof = store
            .get_account_proof_at_sync(n as u64, header.state_root, recv, &[])
            .expect("proof ok")
            .expect("proof present");
        let view = store
            .state_view_at(n as u64, header.state_root)
            .expect("view")
            .expect("present");
        let want = view.account_state(recv).expect("acct");
        assert_account_proof_valid(
            header.state_root,
            recv,
            &proof,
            want.as_ref(),
            &[],
            &format!("retry block {n}"),
        );
    }

    store.shutdown().await.expect("shutdown");
}

/// Planted-bug kill tests (fail-closed commitment verification):
/// Corrupting or deleting native Merkle commitments MUST return an explicit error and NEVER
/// silently produce an empty or forged proof!
#[tokio::test(flavor = "multi_thread")]
async fn v6_sparse_planted_corruption_fails_closed() {
    for fault in ["corrupt_root", "delete_dirty_prefix", "corrupt_state_shard"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let sender = addr_for(5);
        let recv = H160([0xA5; 20]);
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

        let (store, archive) = new_v6_sparse_node(dir.path(), genesis, 2, false).await;
        let blockchain = Blockchain::default_with_store(store.clone());
        let mut parent = store.get_block_header(0).expect("h0").expect("present");
        let mut headers = vec![parent.clone()];
        for n in 1..=4u64 {
            let tx = sign_legacy_tx(
                n - 1,
                TxKind::Call(recv),
                U256::from(n * 1_000),
                Bytes::new(),
                21_000,
                5,
            );
            let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
            let hash = blk.hash();
            blockchain
                .add_block_pipeline(blk.clone(), None)
                .expect("add");
            store
                .forkchoice_update(vec![], n, hash, None, None)
                .await
                .expect("fcu");
            headers.push(blk.header.clone());
            parent = blk.header;
        }
        store.commit_through_head().await.expect("seal 4");
        store.shutdown().await.expect("shutdown");
        drop((store, blockchain, archive));

        // Inject the planted corruption directly into Archive RocksDB while closed.
        {
            let arch_path = dir.path().join("archive");
            let cf_names = DB::list_cf(&Options::default(), &arch_path).expect("list_cf");
            let descs = cf_names
                .iter()
                .map(|n| ColumnFamilyDescriptor::new(n, Options::default()));
            let db = DB::open_cf_descriptors(&Options::default(), &arch_path, descs)
                .expect("open raw archive rocksdb");
            match fault {
                "corrupt_root" => {
                    let cf = db.cf_handle(MERKLE_BLOCK_ROOT).expect("root cf");
                    let mut val = db
                        .get_cf(cf, 1u64.to_be_bytes())
                        .expect("get")
                        .expect("block 1 root present");
                    // Flip a byte inside the encoded root summary!
                    let last = val.last_mut().expect("non-empty");
                    *last ^= 0xff;
                    db.put_cf(cf, 1u64.to_be_bytes(), val)
                        .expect("put corrupt root");
                }
                "delete_dirty_prefix" => {
                    let cf = db.cf_handle(MERKLE_DIRTY_PREFIXES).expect("dirty cf");
                    db.delete_cf(cf, 1u64.to_be_bytes())
                        .expect("delete dirty 1");
                }
                "corrupt_state_shard" => {
                    let cf = db.cf_handle(MERKLE_STATE_HISTORY).expect("state cf");
                    let recv_shard = keccak(recv).0[0] >> 4;
                    let key = state_shard_key(2, recv_shard);
                    let mut val = db.get_cf(cf, key).expect("get").expect("shard present");
                    if let Some(last) = val.last_mut() {
                        *last ^= 0x55;
                    }
                    db.put_cf(cf, key, val).expect("put corrupt shard");
                }
                _ => unreachable!(),
            }
            let _ = db.cf_handle(MERKLE_CHECKPOINTS);
        }

        // Reopen and query archived block 1 (or 2 for corrupt_state_shard): MUST fail closed!
        let archive2 = Arc::new(
            RocksDbArchiveStore::open_existing(dir.path().join("archive")).expect("reopen archive"),
        );
        let store2 = Store::new_with_config(
            dir.path().join("db"),
            EngineType::EthrexDbHybrid,
            StoreConfig {
                archive: Some(archive2),
                ..Default::default()
            },
        )
        .expect("reopen store");
        store2
            .load_initial_state()
            .await
            .expect("load_initial_state");

        let query_block = if fault == "corrupt_state_shard" { 2 } else { 1 };
        let res = store2.get_account_proof_at_sync(
            query_block,
            headers[query_block as usize].state_root,
            recv,
            &[],
        );
        assert!(
            res.is_err(),
            "fault={fault}: corrupted native Merkle archive MUST fail closed (Err)"
        );
        store2.shutdown().await.expect("shutdown 2");
    }
}

/// Bulk-ingest (`--archive.bulk-ingest`) + `verify_archive(..., full_trie = true)` + storage
/// flat-history corruption fail-closed kill test on EthrexDB v6 sparse archive.
#[tokio::test(flavor = "multi_thread")]
async fn v6_sparse_bulk_ingest_verify_archive_and_storage_kill_test() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(6);
    let contract = H160([0xC6; 20]);
    let s0 = H256::from_low_u64_be(0);
    let contract_code = Bytes::from_static(&[0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00]);
    let mut init_storage = BTreeMap::new();
    init_storage.insert(U256::from(0), U256::from(0x1111u64));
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
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::from(100u64),
            nonce: 1,
            code: contract_code,
            storage: init_storage,
        },
    );

    let (store, archive) = new_v6_sparse_node(dir.path(), genesis, 2, true).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut parent = store.get_block_header(0).expect("h0").expect("present");
    let mut headers = vec![parent.clone()];
    for n in 1..=5u64 {
        let mut cd = Vec::with_capacity(64);
        cd.extend_from_slice(s0.as_bytes());
        cd.extend_from_slice(&U256::from(0x1111u64 + n).to_big_endian());
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(contract),
            U256::zero(),
            Bytes::from(cd),
            100_000,
            6,
        );
        let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        blockchain
            .add_block_pipeline(blk.clone(), None)
            .expect("add");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store.commit_through_head().await.expect("seal 5");

    // Verify `column_family_sizes` includes native Merkle CFs cleanly.
    let cf_names: Vec<&str> = archive
        .column_family_sizes()
        .expect("cf sizes")
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert!(cf_names.contains(&MERKLE_CHECKPOINTS));
    assert!(cf_names.contains(&MERKLE_STATE_HISTORY));
    assert!(cf_names.contains(&MERKLE_BLOCK_ROOT));
    assert!(cf_names.contains(&MERKLE_DIRTY_PREFIXES));

    // Run full-trie `verify_archive` across ALL blocks 0..=5!
    let report = ethrex_archive::verify::verify_archive(
        &store,
        &ethrex_archive::verify::VerifyOptions {
            from: 0,
            to: 5,
            sample: 10,
            full_trie: true,
        },
    )
    .await
    .expect("verify_archive full_trie must succeed on EthrexDB v6 sparse archive");
    assert_eq!(report.blocks.len(), 6);
    assert!(report.proofs_checked > 0);
    assert!(report.tries_walked > 0);
    assert!(
        report.failures.is_empty(),
        "expected zero verify_archive failures, got: {:?}",
        report.failures
    );

    store.shutdown().await.expect("shutdown");
    drop((store, blockchain, archive));

    // Planted storage-flat corruption kill test: corrupt contract's storage pre-image at block 2,
    // reopen, and prove storage proof at block 1 FAILS CLOSED with storage root mismatch!
    {
        let arch_path = dir.path().join("archive");
        let cf_names = DB::list_cf(&Options::default(), &arch_path).expect("list_cf");
        let descs = cf_names
            .iter()
            .map(|n| ColumnFamilyDescriptor::new(n, Options::default()));
        let db = DB::open_cf_descriptors(&Options::default(), &arch_path, descs).expect("open raw");
        let cf = db.cf_handle("storage_flat_history").expect("storage cf");
        let mut key = Vec::with_capacity(68);
        key.extend_from_slice(keccak(contract).as_bytes());
        key.extend_from_slice(keccak(s0).as_bytes());
        key.extend_from_slice(&2u32.to_be_bytes());
        let mut val = db
            .get_cf(cf, &key)
            .expect("get")
            .expect("slot history present");
        let last = val.last_mut().expect("non-empty");
        *last ^= 0x01;
        db.put_cf(cf, &key, val)
            .expect("put corrupt storage pre-image");
    }

    let archive2 = Arc::new(
        RocksDbArchiveStore::open_existing(dir.path().join("archive")).expect("reopen archive"),
    );
    let store2 = Store::new_with_config(
        dir.path().join("db"),
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(archive2),
            ..Default::default()
        },
    )
    .expect("reopen store");
    store2
        .load_initial_state()
        .await
        .expect("load_initial_state");
    let res = store2.get_account_proof_at_sync(1, headers[1].state_root, contract, &[s0]);
    assert!(
        res.is_err(),
        "corrupted storage flat history MUST fail closed on storage proof!"
    );
    store2.shutdown().await.expect("shutdown 2");
}

/// Indeterminate EthrexDB v6 checkpoint errors (`mode = 1` old root wins on reopen, `mode = 2`
/// new root wins on reopen) preserve fail-closed fencing and reconcile native sparse Merkle CFs
/// cleanly in BOTH outcomes!
#[tokio::test(flavor = "multi_thread")]
async fn v6_sparse_indeterminate_checkpoint_both_reopen_outcomes() {
    for (mode, expect_durable) in [(1u8, 1u64), (2u8, 4u64)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let sender = addr_for(7);
        let recv = H160([0xC7; 20]);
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

        let (store, archive) = new_v6_sparse_node(dir.path(), genesis.clone(), 2, false).await;
        let blockchain = Blockchain::default_with_store(store.clone());
        let mut parent = store.get_block_header(0).expect("h0").expect("present");
        let mut headers = vec![parent.clone()];
        for n in 1..=4u64 {
            let tx = sign_legacy_tx(
                n - 1,
                TxKind::Call(recv),
                U256::from(n * 1_000),
                Bytes::new(),
                21_000,
                7,
            );
            let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
            let hash = blk.hash();
            blockchain
                .add_block_pipeline(blk.clone(), None)
                .expect("add");
            store
                .forkchoice_update(vec![], n, hash, None, None)
                .await
                .expect("fcu");
            headers.push(blk.header.clone());
            parent = blk.header;
        }
        store
            .checkpoint_inline_merkle_v2_through(headers[1].hash())
            .expect("ckpt 1");
        assert_eq!(archive.highest_archived_block().expect("hi"), Some(1));

        // Inject indeterminate error when checkpointing 2..=4 (crossing stride checkpoints 2 and 4!).
        store.fail_next_inline_merkle_v2_checkpoint(mode == 2);
        let _ = store
            .checkpoint_inline_merkle_v2_through(headers[4].hash())
            .expect_err("injected error");
        assert_eq!(
            archive.highest_archived_block().expect("hi preserved"),
            Some(4)
        );

        store.wait_for_persistence_idle().await.expect("drain");
        drop((store, blockchain, archive));

        // Reopen: startup reconciles Archive RocksDB (including native Merkle CFs!) to whichever
        // EthrexDB durable root won.
        let archive2 = Arc::new(
            RocksDbArchiveStore::open_existing(dir.path().join("archive")).expect("reopen archive"),
        );
        let mut store2 = Store::new_with_config(
            dir.path().join("db"),
            EngineType::EthrexDbHybrid,
            StoreConfig {
                archive: Some(archive2.clone()),
                ..Default::default()
            },
        )
        .expect("reopen store");
        store2
            .add_initial_state(genesis)
            .await
            .expect("reopen add_initial_state");
        assert_eq!(
            archive2
                .highest_archived_block()
                .expect("hi after reconcile"),
            Some(expect_durable),
            "mode={mode}: archive height after reconcile"
        );

        if expect_durable == 1 {
            let bc2 = Blockchain::default_with_store(store2.clone());
            for n in 2..=4u64 {
                let blk = store2
                    .get_block_by_number(n)
                    .await
                    .expect("get blk")
                    .expect("present");
                bc2.add_block_pipeline(blk, None).expect("replay");
            }
            store2
                .checkpoint_inline_merkle_v2_through(headers[4].hash())
                .expect("re-checkpoint 4");
        }

        for (n, header) in headers[..=4].iter().enumerate() {
            let proof = store2
                .get_account_proof_at_sync(n as u64, header.state_root, recv, &[])
                .expect("proof ok")
                .expect("proof present");
            let view = store2
                .state_view_at(n as u64, header.state_root)
                .expect("view")
                .expect("present");
            let want = view.account_state(recv).expect("acct");
            assert_account_proof_valid(
                header.state_root,
                recv,
                &proof,
                want.as_ref(),
                &[],
                &format!("mode={mode} block {n}"),
            );
        }
        store2.shutdown().await.expect("shutdown 2");
    }
}

/// End-to-end SnapSync pivot initialization (`P = 6`, empty block & non-stride
/// boundary), immediate live archiving (`6..=10`) including `SELFDESTRUCT` wipe of a SnapSynced
/// contract with pre-pivot slots, negative join guards, and atomic verified online backfill join
/// (`[0..=6]` + `[6..=10]` -> `[0..=10]` with cryptographic proofs at EVERY block `0..=10`)!
#[tokio::test(flavor = "multi_thread")]
async fn v6_sparse_snapsync_pivot_live_archiving_selfdestruct_and_verified_backfill_join() {
    let bf_dir = tempfile::tempdir().expect("backfill dir");
    let live_dir = tempfile::tempdir().expect("live dir");

    let sender = addr_for(8);
    let eoa = H160([0xE8; 20]);
    let contract = H160([0xC8; 20]);
    let s0 = H256::from_low_u64_be(0);
    let s1 = H256::from_low_u64_be(1);
    // If calldatasize == 0: SELFDESTRUCT(0); else SSTORE(calldataload(0), calldataload(32)).
    let contract_code = Bytes::from_static(&[
        0x36, 0x15, 0x60, 0x0d, 0x57, 0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00, 0x5b, 0x60,
        0x00, 0xff,
    ]);
    let mut init_storage = BTreeMap::new();
    init_storage.insert(U256::from(0), U256::from(0x1111u64));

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
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::from(500u64),
            nonce: 1,
            code: contract_code,
            storage: init_storage,
        },
    );

    // Build canonical blocks 0..=6 in an isolated backfill node (`stride = 4`, pivot P = 6
    // is deliberately NOT a multiple of stride AND block 6 is deliberately an EMPTY block!).
    let (bf_store, bf_archive) = new_v6_sparse_node(bf_dir.path(), genesis.clone(), 4, false).await;
    let bf_bc = Blockchain::default_with_store(bf_store.clone());
    let h0 = bf_store.get_block_header(0).expect("h0").expect("present");
    let mut headers = vec![h0.clone()];
    let mut parent = h0;
    let mut nonce = 0u64;
    let mut expected_eoa: Vec<Option<U256>> = vec![None];
    let mut expected_contract_alive = vec![true];
    let mut expected_slots = vec![vec![(s0, U256::from(0x1111u64)), (s1, U256::zero())]];
    let mut cur_eoa = U256::zero();
    let mut cur_s0 = U256::from(0x1111u64);
    let mut cur_s1 = U256::zero();

    let make_sstore = |slot: H256, val: U256| -> Bytes {
        let mut cd = Vec::with_capacity(64);
        cd.extend_from_slice(slot.as_bytes());
        cd.extend_from_slice(&val.to_big_endian());
        Bytes::from(cd)
    };

    for n in 1..=6u64 {
        let txs = match n {
            1 | 3 | 5 => {
                let d = U256::from(n * 1_000);
                cur_eoa += d;
                let tx = sign_legacy_tx(nonce, TxKind::Call(eoa), d, Bytes::new(), 21_000, 8);
                nonce += 1;
                vec![tx]
            }
            2 => {
                cur_s1 = U256::from(0x2222u64);
                let tx = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    make_sstore(s1, cur_s1),
                    100_000,
                    8,
                );
                nonce += 1;
                vec![tx]
            }
            4 => {
                cur_s0 = U256::from(0x4444u64);
                let tx = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    make_sstore(s0, cur_s0),
                    100_000,
                    8,
                );
                nonce += 1;
                vec![tx]
            }
            6 => {
                // Empty pivot block -> tests SameAsParent root reconciliation at join boundary!
                vec![]
            }
            _ => unreachable!(),
        };
        let blk = build_executed_block(&bf_store, &parent, txs, Address::zero());
        let hash = blk.hash();
        bf_bc.add_block_pipeline(blk.clone(), None).expect("bf add");
        bf_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("bf fcu");
        headers.push(blk.header.clone());
        expected_eoa.push(if cur_eoa.is_zero() {
            None
        } else {
            Some(cur_eoa)
        });
        expected_contract_alive.push(true);
        expected_slots.push(vec![(s0, cur_s0), (s1, cur_s1)]);
        parent = blk.header;
    }
    bf_store.commit_through_head().await.expect("bf seal 6");
    let pivot_hdr = headers[6].clone();
    let pivot_hash = pivot_hdr.hash();
    let pivot_root = pivot_hdr.state_root;

    // Export pivot state at block 6 directly from backfill store's native prefix scans (simulating
    // verified SnapSync flat download at pivot P = 6).
    let bf_disk = bf_store.disk_snapshot().expect("bf disk");
    let mut snap_accounts: Vec<(H256, AccountState)> = Vec::new();
    let mut snap_slots: BTreeMap<H256, Vec<(H256, U256)>> = BTreeMap::new();
    bf_disk
        .view
        .visit_flat_accounts_prefix(&[], &mut |acct_hash, state| {
            snap_accounts.push((acct_hash, state));
            Ok(())
        })
        .expect("visit accounts");
    for (acct_hash, _) in &snap_accounts {
        let mut slots = Vec::new();
        bf_disk
            .view
            .visit_flat_storage_prefix(*acct_hash, &[], &mut |slot_hash, val| {
                slots.push((slot_hash, val));
                Ok(())
            })
            .expect("visit storage");
        if !slots.is_empty() {
            snap_slots.insert(*acct_hash, slots);
        }
    }
    drop(bf_disk);

    struct MapSlotOpener(BTreeMap<H256, Vec<(H256, U256)>>);
    impl ethrex_storage::api::FlatStateSlotOpener for MapSlotOpener {
        fn open_slots<'a>(
            &'a self,
            account_hash: H256,
        ) -> Result<ethrex_storage::api::BulkSlotIter<'a>, ethrex_storage::error::StoreError>
        {
            let iter = self
                .0
                .get(&account_hash)
                .into_iter()
                .flat_map(|v| v.iter().copied())
                .map(Ok);
            Ok(Box::new(iter))
        }
    }
    let slot_opener = MapSlotOpener(snap_slots);

    // SnapSync a fresh live node directly to pivot P = 6 with sparse archive attached.
    let (live_store, live_archive) =
        new_v6_sparse_node(live_dir.path(), genesis.clone(), 4, false).await;
    // Persist canonical headers 1..=6 in live_store (as SnapSync header download does).
    live_store
        .add_block_headers(headers[1..=6].to_vec())
        .await
        .expect("add headers 1..=6");
    let staged = live_store
        .stage_inline_merkle_v2_pivot(
            6,
            pivot_hash,
            Some(pivot_root),
            true,
            Box::new(snap_accounts.into_iter().map(Ok)),
            &slot_opener,
        )
        .expect("stage pivot 6");
    let activated_root = live_store
        .activate_staged_inline_merkle_v2_pivot(staged)
        .expect("activate pivot 6");
    assert_eq!(activated_root, pivot_root);
    let pivot_canon: Vec<(u64, ethrex_common::H256)> = headers[1..=6]
        .iter()
        .map(|h| (h.number, h.hash()))
        .collect();
    live_store
        .forkchoice_update(pivot_canon, 6, pivot_hash, None, None)
        .await
        .expect("fcu pivot 6");
    live_store
        .complete_pivot_installation(6, pivot_hash, pivot_root)
        .expect("complete pivot 6");

    assert_eq!(live_archive.oldest_archived_block().expect("lo"), Some(6));
    assert_eq!(live_archive.highest_archived_block().expect("hi"), None);
    let pivot_base = live_archive
        .pivot_base()
        .expect("pivot_base")
        .expect("pivot_base recorded");
    assert_eq!(pivot_base.block_number, 6);
    assert_eq!(pivot_base.block_hash, pivot_hash);
    assert_eq!(pivot_base.state_root, pivot_root);
    assert!(
        !live_store
            .has_historical_state_at(3, headers[3].state_root)
            .expect("pre-pivot unavailable"),
        "pre-pivot blocks must not be advertised before backfill join"
    );

    // Advance live node through blocks 7..=10, including SELFDESTRUCT wiping the
    // SnapSynced contract at block 8 (testing native visit_flat_storage_prefix wipe safety!).
    let live_bc = Blockchain::default_with_store(live_store.clone());
    let mut cur_alive = true;
    for n in 7..=10u64 {
        let txs = match n {
            7 | 9 | 10 => {
                let d = U256::from(n * 1_000);
                cur_eoa += d;
                let tx = sign_legacy_tx(nonce, TxKind::Call(eoa), d, Bytes::new(), 21_000, 8);
                nonce += 1;
                vec![tx]
            }
            8 => {
                // SELFDESTRUCT wipes the SnapSynced contract whose slots s0=0x4444, s1=0x2222
                // were NEVER written in any post-pivot block!
                cur_alive = false;
                cur_s0 = U256::zero();
                cur_s1 = U256::zero();
                let tx = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    Bytes::new(),
                    100_000,
                    8,
                );
                nonce += 1;
                vec![tx]
            }
            _ => unreachable!(),
        };
        let blk = build_executed_block(&live_store, &parent, txs, Address::zero());
        let hash = blk.hash();
        live_bc
            .add_block_pipeline(blk.clone(), None)
            .expect("live add");
        live_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("live fcu");
        headers.push(blk.header.clone());
        expected_eoa.push(Some(cur_eoa));
        expected_contract_alive.push(cur_alive);
        expected_slots.push(vec![(s0, cur_s0), (s1, cur_s1)]);
        parent = blk.header;
    }
    live_store
        .commit_through_head()
        .await
        .expect("live seal 10");

    // Verify post-pivot proofs 6..=10 work BEFORE backfill (including pre-wipe slots s0 & s1 at
    // blocks 6 & 7 even though the contract was SnapSynced and then SELFDESTRUCTed at block 8!).
    for n in 6..=10usize {
        let hdr = &headers[n];
        let view = live_store
            .state_view_at(n as u64, hdr.state_root)
            .expect("view")
            .expect("post-pivot view present");
        let want_c = view.account_state(contract).expect("c");
        let proof = live_store
            .get_account_proof_at_sync(n as u64, hdr.state_root, contract, &[s0, s1])
            .expect("proof ok")
            .expect("post-pivot proof present");
        assert_account_proof_valid(
            hdr.state_root,
            contract,
            &proof,
            want_c.as_ref(),
            &expected_slots[n],
            &format!("pre-join block {n}"),
        );
    }

    // Cold reopen in pivot state `[6..=10]` before backfill join (proving
    // `reconcile_to` accepts `lowest=6`, verifies `PIVOT_BASE_KEY`, and preserves proofs 6..=10).
    live_store.shutdown().await.expect("pre-join shutdown");
    drop(live_bc);
    drop(live_store);
    drop(live_archive);
    let (live_store, live_archive) =
        new_v6_sparse_node(live_dir.path(), genesis.clone(), 4, false).await;
    assert_eq!(
        live_archive.oldest_archived_block().expect("reopen lo"),
        Some(6)
    );
    assert_eq!(
        live_archive.highest_archived_block().expect("reopen hi"),
        Some(10)
    );
    assert_eq!(
        live_archive
            .pivot_base()
            .expect("reopen pivot_base")
            .map(|p| p.block_hash),
        Some(pivot_hash)
    );

    // Negative verification checks on `prepend_verified_backfill`.
    assert!(
        live_archive
            .prepend_verified_backfill(&bf_archive, H256::repeat_byte(0x99), pivot_hash, pivot_root)
            .is_err(),
        "mismatched backfill end state_root must be rejected"
    );
    assert!(
        live_archive
            .prepend_verified_backfill(&bf_archive, pivot_root, H256::repeat_byte(0x77), pivot_root)
            .is_err(),
        "mismatched pivot block hash must be rejected"
    );
    assert_eq!(
        live_archive.oldest_archived_block().expect("lo unchanged"),
        Some(6)
    );

    // Import pre-pivot chain history and CodeSlab bytecodes (`0..=6`), then execute
    // verified online backfill join `[0..=6] + [6..=10] -> [0..=10]`!
    let hist_entries = live_store
        .import_history_from(&bf_store, 0, 6)
        .await
        .expect("import_history_from 0..=6");
    assert!(hist_entries > 0);
    live_store
        .update_earliest_block_number(0)
        .await
        .expect("earliest 0");
    live_store.flush_code_slab().expect("flush code slab");
    live_store.flush_all_cfs().expect("flush imported history");
    let joined = live_archive
        .prepend_verified_backfill(&bf_archive, pivot_root, pivot_hash, pivot_root)
        .expect("verified backfill join must succeed");
    assert!(joined > 0);
    assert_eq!(live_archive.oldest_archived_block().expect("lo 0"), Some(0));
    assert_eq!(
        live_archive.highest_archived_block().expect("hi 10"),
        Some(10)
    );
    assert_eq!(live_archive.pivot_base().expect("pivot cleared"), None);

    // Cold reopen after verified backfill join (`[0..=10]`).
    live_store.shutdown().await.expect("post-join shutdown");
    drop(live_store);
    drop(live_archive);
    let (live_store, live_archive) =
        new_v6_sparse_node(live_dir.path(), genesis.clone(), 4, false).await;
    assert_eq!(
        live_archive.oldest_archived_block().expect("reopen2 lo"),
        Some(0)
    );
    assert_eq!(
        live_archive.highest_archived_block().expect("reopen2 hi"),
        Some(10)
    );
    assert_eq!(
        live_archive.pivot_base().expect("reopen2 pivot cleared"),
        None
    );

    // Cryptographically verify EIP-1186 account + storage proofs across every block `0..=10`.
    // BLOCK `0..=10` (genesis, pre-pivot, empty pivot #6, pre-wipe #7, wipe #8, post-wipe #9..10)!
    for n in 0..=10usize {
        let hdr = &headers[n];
        let view = live_store
            .state_view_at(n as u64, hdr.state_root)
            .expect("view")
            .expect("full range 0..=10 must now be servable");
        let want_c = view.account_state(contract).expect("c");
        assert_eq!(want_c.is_some(), expected_contract_alive[n]);
        if let Some(acct) = want_c.as_ref() {
            assert!(
                live_store
                    .get_account_code(acct.code_hash)
                    .expect("code lookup")
                    .is_some(),
                "historical contract bytecode must be readable after import_history_from at block {n}"
            );
        }
        let proof_c = live_store
            .get_account_proof_at_sync(n as u64, hdr.state_root, contract, &[s0, s1])
            .expect("proof ok")
            .expect("full range proof present");
        assert_account_proof_valid(
            hdr.state_root,
            contract,
            &proof_c,
            want_c.as_ref(),
            &expected_slots[n],
            &format!("post-join block {n} contract"),
        );

        let want_eoa = view.account_state(eoa).expect("eoa");
        assert_eq!(want_eoa.as_ref().map(|a| a.balance), expected_eoa[n]);
        let proof_eoa = live_store
            .get_account_proof_at_sync(n as u64, hdr.state_root, eoa, &[])
            .expect("eoa proof ok")
            .expect("eoa proof present");
        assert_account_proof_valid(
            hdr.state_root,
            eoa,
            &proof_eoa,
            want_eoa.as_ref(),
            &[],
            &format!("post-join block {n} eoa"),
        );
    }

    bf_store.shutdown().await.expect("bf shutdown");
    live_store.shutdown().await.expect("live shutdown");
}

/// Crash between RocksDB FCU and `complete_pivot_installation` automatically initializes the
/// empty sparse archive on restart, retires `ethrexdb.pivot_manifest` only after Archive RocksDB
/// syncs, and supports rolling back post-pivot blocks (`5..=6`) cleanly to pivot `4`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_snapsync_crash_before_complete_pivot_recovers_on_reopen() {
    let bf_dir = tempfile::TempDir::new().unwrap();
    let live_dir = tempfile::TempDir::new().unwrap();
    let sender = addr_for(8);
    let eoa = Address::from_low_u64_be(0x5555);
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

    // Build blocks 0..=4 on a reference node to get a real pivot state at block 4.
    let (bf_store, _bf_archive) =
        new_v6_sparse_node(bf_dir.path(), genesis.clone(), 4, false).await;
    let bf_bc = Blockchain::default_with_store(bf_store.clone());
    let mut parent = bf_store.get_block_header(0).unwrap().unwrap();
    let mut headers = vec![parent.clone()];
    let mut blocks = Vec::new();
    let mut nonce = 0u64;
    for n in 1..=4u64 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 100),
            Bytes::new(),
            21_000,
            8,
        );
        nonce += 1;
        let blk = build_executed_block(&bf_store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bf_bc.add_block_pipeline(blk.clone(), None).expect("add");
        bf_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(blk.header.clone());
        blocks.push(blk.clone());
        parent = blk.header;
    }
    bf_store.commit_through_head().await.expect("seal 4");
    let pivot_hash = headers[4].hash();
    let pivot_root = headers[4].state_root;

    let bf_disk = bf_store.disk_snapshot().expect("bf disk");
    let mut snap_accounts = Vec::new();
    bf_disk
        .view
        .visit_flat_accounts_prefix(&[], &mut |acct_hash, state| {
            snap_accounts.push((acct_hash, state));
            Ok(())
        })
        .expect("visit accounts");
    drop(bf_disk);
    bf_store.shutdown().await.expect("bf shutdown");

    struct EmptySlots;
    impl ethrex_storage::api::FlatStateSlotOpener for EmptySlots {
        fn open_slots<'a>(
            &'a self,
            _account_hash: H256,
        ) -> Result<ethrex_storage::api::BulkSlotIter<'a>, ethrex_storage::error::StoreError>
        {
            Ok(Box::new(std::iter::empty()))
        }
    }

    // Activate staged pivot #4 with `keep_manifest = true` and commit RocksDB FCU +
    // `flushed_upto`, then DROP WITHOUT calling `complete_pivot_installation` (simulating a
    // crash right in that window!).
    {
        let (live_store, live_archive) =
            new_v6_sparse_node(live_dir.path(), genesis.clone(), 4, false).await;
        live_store
            .add_block_headers(headers[1..=4].to_vec())
            .await
            .expect("add headers 1..=4");
        live_store
            .add_block(blocks.last().unwrap().clone())
            .await
            .expect("add pivot block 4");
        let staged = live_store
            .stage_inline_merkle_v2_pivot(
                4,
                pivot_hash,
                Some(pivot_root),
                true,
                Box::new(snap_accounts.into_iter().map(Ok)),
                &EmptySlots,
            )
            .expect("stage pivot 4");
        let activated = live_store
            .activate_staged_inline_merkle_v2_pivot(staged)
            .expect("activate pivot 4");
        assert_eq!(activated, pivot_root);
        live_store.advance_flushed_upto(4).expect("flushed_upto 4");
        let pivot_canon: Vec<(u64, H256)> = headers[1..=4]
            .iter()
            .map(|h| (h.number, h.hash()))
            .collect();
        live_store
            .forkchoice_update(pivot_canon, 4, pivot_hash, None, None)
            .await
            .expect("fcu pivot 4");
        assert_eq!(live_archive.oldest_archived_block().unwrap(), None);
        assert!(live_dir.path().join("db/ethrexdb.pivot_manifest").exists());
        // Intentional crash: do NOT call `complete_pivot_installation` or `shutdown`.
    }

    // Cold reopen: must automatically recover the verified pivot into the empty sparse archive!
    let (live_store, live_archive) =
        new_v6_sparse_node(live_dir.path(), genesis.clone(), 4, false).await;
    assert_eq!(live_archive.oldest_archived_block().unwrap(), Some(4));
    assert_eq!(live_archive.highest_archived_block().unwrap(), None);
    let pb = live_archive
        .pivot_base()
        .unwrap()
        .expect("recovered pivot_base");
    assert_eq!(pb.block_number, 4);
    assert_eq!(pb.block_hash, pivot_hash);
    assert_eq!(pb.state_root, pivot_root);

    // Advance blocks 5..=6 on the recovered node and verify proofs for 4..=6.
    let live_bc = Blockchain::default_with_store(live_store.clone());
    for n in 5..=6u64 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 100),
            Bytes::new(),
            21_000,
            8,
        );
        nonce += 1;
        let blk = build_executed_block(&live_store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        live_bc
            .add_block_pipeline(blk.clone(), None)
            .expect("live add");
        live_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("live fcu");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    live_store.commit_through_head().await.expect("seal 6");
    for (n, hdr) in (4usize..).zip(&headers[4..=6]) {
        let view = live_store
            .state_view_at(n as u64, hdr.state_root)
            .expect("view")
            .expect("present");
        let want_eoa = view.account_state(eoa).expect("eoa");
        let proof = live_store
            .get_account_proof_at_sync(n as u64, hdr.state_root, eoa, &[])
            .expect("proof ok")
            .expect("proof present");
        assert_account_proof_valid(
            hdr.state_root,
            eoa,
            &proof,
            want_eoa.as_ref(),
            &[],
            &format!("recovered block {n}"),
        );
    }
    // Verify rolling back post-pivot blocks `5..=6` back to pivot `4` via `reconcile_to` accepts
    // the verified `PIVOT_BASE_KEY` hash cleanly (without failing on missing `HEADER_TAG[4]`) and
    // preserves the pivot's own commitments.
    assert!(
        !live_dir.path().join("db/ethrexdb.pivot_manifest").exists(),
        "pivot manifest must be retired once recovery synced the archive"
    );
    live_archive
        .reconcile_to(4, Some(pivot_hash))
        .expect("reconcile_to(pivot_4) must roll back 5..=6 cleanly");
    assert_eq!(live_archive.oldest_archived_block().unwrap(), Some(4));
    assert_eq!(live_archive.highest_archived_block().unwrap(), None);
    assert_eq!(
        live_archive.pivot_base().unwrap().map(|p| p.block_hash),
        Some(pivot_hash)
    );
    live_store.shutdown().await.expect("live shutdown");
}

/// Native sparse EthrexDB v6 `merge_eras_from` across two consecutive eras (`[0..=4]` + `[4..=8]`),
/// shared `NativeMerkleReadCache` hit verification, and `verify_archive(full_trie=true)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_merge_two_native_eras_and_shared_cache_hits() {
    let era1_dir = tempfile::TempDir::new().unwrap();
    let era2_dir = tempfile::TempDir::new().unwrap();
    let merged_dir = tempfile::TempDir::new().unwrap();

    let sender = addr_for(8);
    let eoa = Address::from_low_u64_be(0x7777);
    let contract = Address::from_low_u64_be(0x8888);
    let s0 = H256::from_low_u64_be(0);
    // SSTORE(calldataload(0), calldataload(32))
    let contract_code = Bytes::from_static(&[0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00]);
    let mut init_storage = BTreeMap::new();
    init_storage.insert(U256::from(0), U256::from(0x100u64));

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
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::from(100u64),
            nonce: 1,
            code: contract_code,
            storage: init_storage,
        },
    );

    let make_sstore = |slot: H256, val: U256| -> Bytes {
        let mut cd = Vec::with_capacity(64);
        cd.extend_from_slice(slot.as_bytes());
        cd.extend_from_slice(&val.to_big_endian());
        Bytes::from(cd)
    };

    // Era 1: blocks 0..=4 (`stride = 4`).
    let (era1_store, era1_archive) =
        new_v6_sparse_node(era1_dir.path(), genesis.clone(), 4, false).await;
    let era1_bc = Blockchain::default_with_store(era1_store.clone());
    let mut parent = era1_store.get_block_header(0).unwrap().unwrap();
    let mut headers = vec![parent.clone()];
    let mut nonce = 0u64;
    let mut cur_s0 = U256::from(0x100u64);
    let mut expected_s0 = vec![cur_s0];
    for n in 1..=4u64 {
        cur_s0 = U256::from(0x100u64 + n * 10);
        let tx_s = sign_legacy_tx(
            nonce,
            TxKind::Call(contract),
            U256::zero(),
            make_sstore(s0, cur_s0),
            100_000,
            8,
        );
        nonce += 1;
        let tx_e = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 50),
            Bytes::new(),
            21_000,
            8,
        );
        nonce += 1;
        let blk = build_executed_block(&era1_store, &parent, vec![tx_s, tx_e], Address::zero());
        let hash = blk.hash();
        era1_bc
            .add_block_pipeline(blk.clone(), None)
            .expect("era1 add");
        era1_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("era1 fcu");
        headers.push(blk.header.clone());
        expected_s0.push(cur_s0);
        parent = blk.header;
    }
    era1_store.commit_through_head().await.expect("era1 seal 4");
    let boundary_hash = headers[4].hash();
    let boundary_root = headers[4].state_root;

    // Extract boundary state at block 4 for Era 2.
    let era1_disk = era1_store.disk_snapshot().expect("era1 disk");
    let mut snap_accounts = Vec::new();
    era1_disk
        .view
        .visit_flat_accounts_prefix(&[], &mut |h, s| {
            snap_accounts.push((h, s));
            Ok(())
        })
        .expect("visit accounts");
    let mut snap_slots: BTreeMap<H256, Vec<(H256, U256)>> = BTreeMap::new();
    for (acct_hash, _) in &snap_accounts {
        let mut slots = Vec::new();
        era1_disk
            .view
            .visit_flat_storage_prefix(*acct_hash, &[], &mut |s, v| {
                slots.push((s, v));
                Ok(())
            })
            .expect("visit slots");
        if !slots.is_empty() {
            snap_slots.insert(*acct_hash, slots);
        }
    }
    drop(era1_disk);

    struct EraSlotOpener(BTreeMap<H256, Vec<(H256, U256)>>);
    impl ethrex_storage::api::FlatStateSlotOpener for EraSlotOpener {
        fn open_slots<'a>(
            &'a self,
            account_hash: H256,
        ) -> Result<ethrex_storage::api::BulkSlotIter<'a>, ethrex_storage::error::StoreError>
        {
            let iter = self
                .0
                .get(&account_hash)
                .into_iter()
                .flat_map(|v| v.iter().copied())
                .map(Ok);
            Ok(Box::new(iter))
        }
    }
    let slot_opener = EraSlotOpener(snap_slots);

    // Era 2: starts at verified boundary block 4, advances blocks 5..=8 (`stride = 4`).
    let (era2_store, era2_archive) =
        new_v6_sparse_node(era2_dir.path(), genesis.clone(), 4, false).await;
    era2_store
        .add_block_headers(headers[1..=4].to_vec())
        .await
        .expect("era2 headers");
    let staged = era2_store
        .stage_inline_merkle_v2_pivot(
            4,
            boundary_hash,
            Some(boundary_root),
            true,
            Box::new(snap_accounts.into_iter().map(Ok)),
            &slot_opener,
        )
        .expect("era2 stage 4");
    assert_eq!(
        era2_store
            .activate_staged_inline_merkle_v2_pivot(staged)
            .expect("era2 activate 4"),
        boundary_root
    );
    let canon4: Vec<(u64, H256)> = headers[1..=4]
        .iter()
        .map(|h| (h.number, h.hash()))
        .collect();
    era2_store
        .forkchoice_update(canon4, 4, boundary_hash, None, None)
        .await
        .expect("era2 fcu 4");
    era2_store
        .complete_pivot_installation(4, boundary_hash, boundary_root)
        .expect("era2 complete 4");
    let era2_bc = Blockchain::default_with_store(era2_store.clone());
    for n in 5..=8u64 {
        cur_s0 = U256::from(0x100u64 + n * 10);
        let tx_s = sign_legacy_tx(
            nonce,
            TxKind::Call(contract),
            U256::zero(),
            make_sstore(s0, cur_s0),
            100_000,
            8,
        );
        nonce += 1;
        let tx_e = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 50),
            Bytes::new(),
            21_000,
            8,
        );
        nonce += 1;
        let blk = build_executed_block(&era2_store, &parent, vec![tx_s, tx_e], Address::zero());
        let hash = blk.hash();
        era2_bc
            .add_block_pipeline(blk.clone(), None)
            .expect("era2 add");
        era2_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("era2 fcu");
        headers.push(blk.header.clone());
        expected_s0.push(cur_s0);
        parent = blk.header;
    }
    era2_store.commit_through_head().await.expect("era2 seal 8");

    // Merge the two native sparse EthrexDB v6 archives via `merge_eras_from`!
    let merged_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            merged_dir.path().join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("open merged archive"),
    );
    let era1_view = era1_store.disk_read_view().expect("era1 view");
    let merged_count = merged_archive
        .merge_eras_from(
            &[era1_archive.as_ref(), era2_archive.as_ref()],
            &[era1_view],
        )
        .expect("merge_eras_from must succeed on native sparse v6 eras");
    assert!(merged_count > 0);
    assert_eq!(merged_archive.oldest_archived_block().unwrap(), Some(0));
    assert_eq!(merged_archive.highest_archived_block().unwrap(), Some(8));

    // Create a checkpoint of Era 2's main DB, import Era 1's history (`0..=4`), and attach the
    // merged sparse archive!
    era2_store
        .create_checkpoint(merged_dir.path().join("db"))
        .expect("checkpoint era2 db");
    let mut merged_store = Store::new_with_config(
        merged_dir.path().join("db"),
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(merged_archive.clone()),
            ..Default::default()
        },
    )
    .expect("open merged store");
    merged_store
        .add_initial_state(genesis)
        .await
        .expect("merged add_initial_state");
    merged_store
        .import_history_from(&era1_store, 0, 4)
        .await
        .expect("import era1 history");
    merged_store
        .update_earliest_block_number(0)
        .await
        .expect("earliest 0");

    // 1. Verify cryptographic EIP-1186 proofs across EVERY block 0..=8!
    for n in 0..=8usize {
        let hdr = &headers[n];
        let view = merged_store
            .state_view_at(n as u64, hdr.state_root)
            .expect("view")
            .expect("present");
        let want_c = view.account_state(contract).expect("c");
        let proof = merged_store
            .get_account_proof_at_sync(n as u64, hdr.state_root, contract, &[s0])
            .expect("proof ok")
            .expect("proof present");
        assert_account_proof_valid(
            hdr.state_root,
            contract,
            &proof,
            want_c.as_ref(),
            &[(s0, expected_s0[n])],
            &format!("merged era block {n}"),
        );
    }

    // Repeat the proof request at block 2 and assert shared shard and storage cache hits.
    let hits_before = merged_archive.native_merkle_cache_hits();
    let hdr2 = &headers[2];
    let proof2 = merged_store
        .get_account_proof_at_sync(2, hdr2.state_root, contract, &[s0])
        .expect("cached proof ok")
        .expect("cached proof present");
    let view2 = merged_store
        .state_view_at(2, hdr2.state_root)
        .expect("view2")
        .expect("present2");
    assert_account_proof_valid(
        hdr2.state_root,
        contract,
        &proof2,
        view2.account_state(contract).unwrap().as_ref(),
        &[(s0, expected_s0[2])],
        "cached block 2",
    );
    let hits_after = merged_archive.native_merkle_cache_hits();
    assert!(
        hits_after.0 > hits_before.0 && hits_after.2 > hits_before.2,
        "repeated proof call must hit shared shard and storage caches: before={hits_before:?}, after={hits_after:?}"
    );

    // 3. Full `verify_archive(..., full_trie=true)` must pass on the merged archive!
    let report = ethrex_archive::verify::verify_archive(
        &merged_store,
        &ethrex_archive::verify::VerifyOptions {
            sample: 9,
            from: 0,
            to: 8,
            full_trie: true,
        },
    )
    .await
    .expect("verify_archive full_trie on merged v6 sparse eras");
    assert_eq!(report.blocks.len(), 9);
    assert!(report.proofs_checked > 0);
    assert!(report.tries_walked > 0);
    assert!(
        report.failures.is_empty(),
        "failures: {:?}",
        report.failures
    );

    era1_store.shutdown().await.expect("era1 shutdown");
    era2_store.shutdown().await.expect("era2 shutdown");
    merged_store.shutdown().await.expect("merged shutdown");
}

fn make_sstore_contract_genesis(contract: Address) -> Genesis {
    let sender = addr_for(8);
    // Runtime: SSTORE(calldataload(0), calldataload(32))
    let contract_code = Bytes::from_static(&[0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00]);
    let mut init_storage = BTreeMap::new();
    init_storage.insert(U256::from(0), U256::from(0x100u64));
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
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::from(100u64),
            nonce: 1,
            code: contract_code,
            storage: init_storage,
        },
    );
    genesis
}

fn encode_sstore_calldata(slot: H256, val: U256) -> Bytes {
    let mut cd = Vec::with_capacity(64);
    cd.extend_from_slice(slot.as_bytes());
    cd.extend_from_slice(&val.to_big_endian());
    Bytes::from(cd)
}

/// Tampering BOTH `AccountFlat` and `StorageFlat` consistently with a forged storage root must
/// fail closed on historical storage proofs because `NativeStorageTrieDB` authenticates the
/// storage root against the header's trusted state trie rather than trusting raw `AccountFlat`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_tampered_account_and_storage_flat_fails_closed() {
    use ethrex_rlp::encode::RLPEncode;

    let tmp = tempfile::tempdir().expect("tempdir");
    let contract = Address::from_low_u64_be(0x4100);
    let genesis = make_sstore_contract_genesis(contract);
    let s0 = H256::from_low_u64_be(0);

    let (store, archive) = new_v6_sparse_node(tmp.path(), genesis.clone(), 4, false).await;
    let bc = Blockchain::default_with_store(store.clone());

    let mut parent = store.get_block_header(0).unwrap().unwrap();
    let mut headers = vec![parent.clone()];
    for n in 1..=4u64 {
        let val = U256::from(0x5000 + n);
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(contract),
            U256::zero(),
            encode_sstore_calldata(s0, val),
            100_000,
            8,
        );
        let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bc.add_block_pipeline(blk.clone(), None).expect("add");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store.commit_through_head().await.expect("seal 4");
    drop(bc);
    store.shutdown().await.expect("shutdown");
    drop(store);
    drop(archive);

    let archive_dir = tmp.path().join("archive");
    let forged_val = U256::from(0xdead_beefu64);
    let mut forged_trie = Trie::new_temp();
    let hashed_s0 = keccak(s0.as_bytes());
    forged_trie
        .insert(hashed_s0.0.to_vec(), forged_val.encode_to_vec())
        .expect("insert forged slot");
    let forged_storage_root = forged_trie.hash_no_commit(&NativeCrypto);

    let hashed_contract = keccak(contract.as_bytes());
    {
        let cfs = DB::list_cf(&Options::default(), &archive_dir).expect("list cfs");
        let descs: Vec<ColumnFamilyDescriptor> = cfs
            .into_iter()
            .map(|n| ColumnFamilyDescriptor::new(n, Options::default()))
            .collect();
        let raw_db = DB::open_cf_descriptors(&Options::default(), &archive_dir, descs)
            .expect("open raw archive");

        // Replace `account_flat_history` entry at block 3 for `contract` with forged storage root.
        // Layout 2 keys use 4-byte big-endian block numbers (`32 + 4 = 36` bytes).
        let acct_cf = raw_db.cf_handle("account_flat_history").expect("acct cf");
        let mut acct_key = Vec::with_capacity(36);
        acct_key.extend_from_slice(hashed_contract.as_bytes());
        acct_key.extend_from_slice(&3u32.to_be_bytes());
        let orig_acct_val = raw_db
            .get_cf(acct_cf, &acct_key)
            .expect("get orig acct")
            .expect("acct diff at block 3");
        let mut acct_state = match orig_acct_val[0] {
            1 => AccountState::decode(&orig_acct_val[1..]).expect("decode rlp acct"),
            2 => AccountState {
                nonce: 1,
                balance: U256::from(100u64),
                storage_root: forged_storage_root,
                code_hash: keccak([0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00]),
            },
            tag => panic!("unexpected account history value tag {tag}"),
        };
        acct_state.storage_root = forged_storage_root;
        let mut forged_acct_val = vec![1u8];
        forged_acct_val.extend_from_slice(&acct_state.encode_to_vec());
        raw_db
            .put_cf(acct_cf, &acct_key, &forged_acct_val)
            .expect("put forged acct");

        // Replace `storage_flat_history` entry at block 3 for `(contract, s0)` with `forged_val`.
        // Layout 2 storage flat keys are `32 + 32 + 4 = 68` bytes.
        let slot_cf = raw_db.cf_handle("storage_flat_history").expect("slot cf");
        let mut slot_key = Vec::with_capacity(68);
        slot_key.extend_from_slice(hashed_contract.as_bytes());
        slot_key.extend_from_slice(hashed_s0.as_bytes());
        slot_key.extend_from_slice(&3u32.to_be_bytes());
        let mut forged_slot_val = vec![1u8];
        forged_slot_val.extend_from_slice(&forged_val.encode_to_vec());
        raw_db
            .put_cf(slot_cf, &slot_key, &forged_slot_val)
            .expect("put forged slot");
    }

    let (store2, _archive2) = new_v6_sparse_node(tmp.path(), genesis, 4, false).await;
    let hdr2 = &headers[2];
    let proof_res = store2.get_account_proof_at_sync(2, hdr2.state_root, contract, &[s0]);
    assert!(
        proof_res.is_err(),
        "internally consistent tampered AccountFlat + StorageFlat must fail closed against header state_root"
    );
    store2.shutdown().await.expect("shutdown2");
}

/// Verifies two SnapSync / backfill soundness invariants:
/// - `activate_staged_inline_merkle_v2_pivot` refuses activation when the attached archive already
///   holds committed blocks (`highest.is_some()`).
/// - `prepend_verified_backfill` rejects a backfill archive containing a stray post-pivot record
///   without mutating `lowest` or live post-pivot state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_pivot_rejects_nonempty_archive_and_backfill_rejects_stray_post_pivot_key() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bf_dir = tmp.path().join("backfill");
    let live_dir = tmp.path().join("live");

    let contract = Address::from_low_u64_be(0x4200);
    let genesis = make_sstore_contract_genesis(contract);
    let s0 = H256::from_low_u64_be(0);

    // Build blocks 0..=4 in the backfill store.
    let (bf_store, bf_archive) = new_v6_sparse_node(&bf_dir, genesis.clone(), 4, false).await;
    let bf_bc = Blockchain::default_with_store(bf_store.clone());
    let mut parent = bf_store.get_block_header(0).unwrap().unwrap();
    let mut headers = vec![parent.clone()];
    for n in 1..=4u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(contract),
            U256::zero(),
            encode_sstore_calldata(s0, U256::from(0x6000 + n)),
            100_000,
            8,
        );
        let blk = build_executed_block(&bf_store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bf_bc.add_block_pipeline(blk.clone(), None).expect("bf add");
        bf_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("bf fcu");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    bf_store.commit_through_head().await.expect("bf seal 4");

    // Extract flat state at block 4.
    let pivot_hdr = headers[4].clone();
    let pivot_hash = pivot_hdr.hash();
    let bf_disk = bf_store.disk_snapshot().expect("bf disk");
    let mut accts = Vec::new();
    bf_disk
        .view
        .visit_flat_accounts_prefix(&[], &mut |h, s| {
            accts.push((h, s));
            Ok(())
        })
        .expect("visit accounts");
    let mut slots_by_acct: BTreeMap<H256, Vec<(H256, U256)>> = BTreeMap::new();
    for (acct_hash, _) in &accts {
        let mut slots = Vec::new();
        bf_disk
            .view
            .visit_flat_storage_prefix(*acct_hash, &[], &mut |s, v| {
                slots.push((s, v));
                Ok(())
            })
            .expect("visit slots");
        if !slots.is_empty() {
            slots_by_acct.insert(*acct_hash, slots);
        }
    }
    drop(bf_disk);

    struct LocalSlotOpener(BTreeMap<H256, Vec<(H256, U256)>>);
    impl ethrex_storage::api::FlatStateSlotOpener for LocalSlotOpener {
        fn open_slots<'a>(
            &'a self,
            account_hash: H256,
        ) -> Result<ethrex_storage::api::BulkSlotIter<'a>, ethrex_storage::error::StoreError>
        {
            let iter = self
                .0
                .get(&account_hash)
                .into_iter()
                .flat_map(|v| v.iter().copied())
                .map(Ok);
            Ok(Box::new(iter))
        }
    }
    let opener = LocalSlotOpener(slots_by_acct);

    // Attempting to activate a staged pivot over `bf_store` (whose archive already holds blocks
    // 0..=4) must fail before mutating live state.
    let staged_for_nonempty = bf_store
        .stage_inline_merkle_v2_pivot(
            4,
            pivot_hash,
            Some(pivot_hdr.state_root),
            true,
            Box::new(accts.clone().into_iter().map(Ok)),
            &opener,
        )
        .expect("stage pivot");
    let activate_err = bf_store.activate_staged_inline_merkle_v2_pivot(staged_for_nonempty);
    assert!(
        activate_err.is_err(),
        "activate_staged_inline_merkle_v2_pivot must refuse a non-empty archive"
    );

    // Install the verified pivot at block 4 on a fresh live store and advance to block 5.
    let (live_store, live_archive) = new_v6_sparse_node(&live_dir, genesis.clone(), 4, false).await;
    live_store
        .add_block_headers(headers[1..=4].to_vec())
        .await
        .expect("add hdrs");
    let staged = live_store
        .stage_inline_merkle_v2_pivot(
            4,
            pivot_hash,
            Some(pivot_hdr.state_root),
            true,
            Box::new(accts.into_iter().map(Ok)),
            &opener,
        )
        .expect("stage live pivot");
    live_store
        .activate_staged_inline_merkle_v2_pivot(staged)
        .expect("activate live pivot");
    let canon: Vec<(u64, H256)> = headers[1..=4]
        .iter()
        .map(|h| (h.number, h.hash()))
        .collect();
    live_store
        .forkchoice_update(canon, 4, pivot_hash, None, None)
        .await
        .expect("live fcu 4");
    live_store
        .complete_pivot_installation(4, pivot_hash, pivot_hdr.state_root)
        .expect("complete pivot");

    let live_bc = Blockchain::default_with_store(live_store.clone());
    let tx5 = sign_legacy_tx(
        4,
        TxKind::Call(contract),
        U256::zero(),
        encode_sstore_calldata(s0, U256::from(0x6005)),
        100_000,
        8,
    );
    let blk5 = build_executed_block(&live_store, &pivot_hdr, vec![tx5], Address::zero());
    let hash5 = blk5.hash();
    live_bc
        .add_block_pipeline(blk5.clone(), None)
        .expect("live add 5");
    live_store
        .forkchoice_update(vec![], 5, hash5, None, None)
        .await
        .expect("live fcu 5");
    live_store.commit_through_head().await.expect("live seal 5");

    // Close backfill and inject a stray post-pivot key at block 5 into its `account_flat_history`.
    drop(bf_bc);
    bf_store.shutdown().await.expect("bf shutdown");
    drop(bf_store);
    drop(bf_archive);
    {
        let bf_arch_path = bf_dir.join("archive");
        let cfs = DB::list_cf(&Options::default(), &bf_arch_path).expect("list bf cfs");
        let descs: Vec<ColumnFamilyDescriptor> = cfs
            .into_iter()
            .map(|n| ColumnFamilyDescriptor::new(n, Options::default()))
            .collect();
        let raw_db = DB::open_cf_descriptors(&Options::default(), &bf_arch_path, descs)
            .expect("open raw bf");
        let acct_cf = raw_db.cf_handle("account_flat_history").expect("acct cf");
        let mut stray_key = Vec::with_capacity(36);
        stray_key.extend_from_slice(keccak(contract.as_bytes()).as_bytes());
        stray_key.extend_from_slice(&5u32.to_be_bytes());
        raw_db
            .put_cf(acct_cf, &stray_key, [0u8])
            .expect("inject stray key");
    }

    let poisoned_bf =
        RocksDbArchiveStore::open_existing(bf_dir.join("archive")).expect("reopen poisoned bf");
    let join_res = live_archive.prepend_verified_backfill(
        &poisoned_bf,
        pivot_hdr.state_root,
        pivot_hash,
        pivot_hdr.state_root,
    );
    assert!(
        join_res.is_err(),
        "prepend_verified_backfill must reject a backfill containing a stray post-pivot key"
    );
    assert_eq!(
        live_archive.oldest_archived_block().unwrap(),
        Some(4),
        "rejected join must not flip lowest below pivot 4"
    );
    let proof4 = live_store
        .get_account_proof_at_sync(4, pivot_hdr.state_root, contract, &[s0])
        .expect("proof4 ok")
        .expect("proof4 present");
    let view4 = live_store
        .state_view_at(4, pivot_hdr.state_root)
        .expect("view4")
        .expect("present4");
    assert_account_proof_valid(
        pivot_hdr.state_root,
        contract,
        &proof4,
        view4.account_state(contract).unwrap().as_ref(),
        &[(s0, U256::from(0x6004))],
        "live pivot block 4 after rejected backfill",
    );

    drop(live_bc);
    live_store.shutdown().await.expect("live shutdown");
}

/// Exercises the full production era-parallel workflow natively on `EthrexDbHybrid` +
/// `ArchiveMode::Sparse`: `export_checkpoint_from_flat` -> `bootstrap_era` -> `run_era_blocks` ->
/// `merge_eras`, then reopens the merged datadir and runs `verify_archive(..., full_trie = true)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_native_era_parallel_export_bootstrap_run_and_merge() {
    use ethrex_archive::era_parallel::{
        EraDirs, bootstrap_era, export_checkpoint_from_flat, merge_eras, run_era_blocks,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let era1_root = tmp.path().join("era1");
    let era2_root = tmp.path().join("era2");
    let ckpt_dir = tmp.path().join("ckpt4");
    let merged_root = tmp.path().join("merged");

    let contract = Address::from_low_u64_be(0x4300);
    let eoa = Address::from_low_u64_be(0x4301);
    let genesis = make_sstore_contract_genesis(contract);
    let s0 = H256::from_low_u64_be(0);

    // Build reference blocks 1..=8 on a separate throwaway store so Era 1 stays untouched at block 4.
    let ref_root = tmp.path().join("ref");
    let mut ref_store = Store::new(&ref_root, EngineType::EthrexDbHybrid).expect("ref store");
    ref_store
        .add_initial_state(genesis.clone())
        .await
        .expect("ref init");
    let ref_bc = Blockchain::default_with_store(ref_store.clone());

    let mut parent = ref_store.get_block_header(0).unwrap().unwrap();
    let mut all_headers = vec![parent.clone()];
    let mut all_blocks = Vec::new();
    let mut nonce = 0u64;
    for n in 1..=8u64 {
        let tx_s = sign_legacy_tx(
            nonce,
            TxKind::Call(contract),
            U256::zero(),
            encode_sstore_calldata(s0, U256::from(0x7000 + n)),
            100_000,
            8,
        );
        nonce += 1;
        let tx_e = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 25),
            Bytes::new(),
            21_000,
            8,
        );
        nonce += 1;
        let blk = build_executed_block(&ref_store, &parent, vec![tx_s, tx_e], Address::zero());
        let h = blk.hash();
        ref_bc
            .add_block_pipeline(blk.clone(), None)
            .expect("ref add");
        ref_store
            .forkchoice_update(vec![], n, h, None, None)
            .await
            .expect("ref fcu");
        all_headers.push(blk.header.clone());
        all_blocks.push(blk);
        parent = all_headers.last().unwrap().clone();
    }
    drop(ref_bc);
    ref_store.shutdown().await.expect("ref shutdown");

    // Era 1: execute blocks 1..=4 from genesis on EthrexDB v6 + Sparse archive (stride=4).
    let (era1_store, era1_archive) =
        new_v6_sparse_node(&era1_root, genesis.clone(), 4, false).await;
    let era1_bc = Blockchain::default_with_store(era1_store.clone());

    let era1_done = run_era_blocks(
        &era1_store,
        &era1_bc,
        all_blocks[0..4].to_vec(),
        Some(era1_archive.as_ref()),
        &era1_root,
    )
    .await
    .expect("run_era_blocks era1");
    assert_eq!(era1_done.start_block, 0);
    assert_eq!(era1_done.end_block, 4);

    // Export checkpoint at block 4 directly from EthrexDB v6 flat state.
    let exported =
        export_checkpoint_from_flat(&era1_store, Some(era1_archive.as_ref()), 4, &ckpt_dir)
            .expect("export_checkpoint_from_flat ok")
            .expect("export_checkpoint_from_flat returned Some manifest on v6");
    assert_eq!(exported.block_number, 4);
    assert_eq!(exported.state_root, all_headers[4].state_root);

    // Bootstrap Era 2 natively from the exported checkpoint.
    let era2_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era2_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("open era2 archive"),
    );
    let mut era2_store = Store::new_with_config(
        &era2_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era2_archive.clone()),
            ..Default::default()
        },
    )
    .expect("open fresh empty era2 store");
    era2_store
        .set_chain_config(&genesis.config)
        .await
        .expect("era2 chain config");
    let ancestor_headers: Vec<BlockHeader> = all_headers[0..4].to_vec();
    let ancestor_bodies: Vec<(H256, BlockBody)> = all_blocks[0..4]
        .iter()
        .map(|b| (b.hash(), b.body.clone()))
        .collect();
    let installed = bootstrap_era(
        &era2_store,
        &ckpt_dir,
        &all_headers[4],
        &ancestor_headers,
        &ancestor_bodies,
    )
    .await
    .expect("bootstrap_era natively on EthrexDB v6");
    assert_eq!(installed.block_number, 4);
    assert_eq!(era2_archive.oldest_archived_block().unwrap(), Some(4));

    let era2_bc = Blockchain::default_with_store(era2_store.clone());
    let era2_done = run_era_blocks(
        &era2_store,
        &era2_bc,
        all_blocks[4..8].to_vec(),
        Some(era2_archive.as_ref()),
        &era2_root,
    )
    .await
    .expect("run_era_blocks era2");
    assert_eq!(era2_done.start_block, 4);
    assert_eq!(era2_done.end_block, 8);

    drop(era1_bc);
    drop(era2_bc);
    era1_store.shutdown().await.expect("era1 shutdown");
    era2_store.shutdown().await.expect("era2 shutdown");
    drop(era1_store);
    drop(era2_store);
    drop(era1_archive);
    drop(era2_archive);

    // Run production `merge_eras` across the two EthrexDB v6 datadirs.
    let chain_cfg = genesis.config;
    let era1_dirs = EraDirs {
        db: era1_root.join("db"),
        archive: era1_root.join("archive"),
        manifest: era1_root.clone(),
    };
    let merged_dirs = EraDirs {
        db: merged_root.join("db"),
        archive: merged_root.join("archive"),
        manifest: merged_root.clone(),
    };
    let merge_summary = merge_eras(
        &[era1_dirs, EraDirs::of_datadir(&era2_root)],
        &merged_dirs,
        |path| {
            let mut s = Store::new_with_config(
                path,
                EngineType::EthrexDbHybrid,
                common::without_archive(),
            )?;
            let cfg = chain_cfg;
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(s.set_chain_config(&cfg))
            })?;
            Ok(s)
        },
    )
    .await
    .expect("production merge_eras must succeed on EthrexDB v6 sparse eras");
    assert_eq!(merge_summary.lowest_block, 0);
    assert_eq!(merge_summary.highest_block, 8);

    // Reopen the merged datadir + archive and run full cryptographic `verify_archive(full_trie=true)`.
    let (merged_store, merged_archive) = new_v6_sparse_node(&merged_root, genesis, 4, false).await;
    assert_eq!(merged_archive.oldest_archived_block().unwrap(), Some(0));
    assert_eq!(merged_archive.highest_archived_block().unwrap(), Some(8));
    let report = ethrex_archive::verify::verify_archive(
        &merged_store,
        &ethrex_archive::verify::VerifyOptions {
            sample: 9,
            from: 0,
            to: 8,
            full_trie: true,
        },
    )
    .await
    .expect("verify_archive full_trie on production-merged v6 sparse datadir");
    assert_eq!(report.blocks.len(), 9);
    assert!(report.proofs_checked > 0);
    assert!(report.tries_walked > 0);
    assert!(
        report.failures.is_empty(),
        "failures: {:?}",
        report.failures
    );

    merged_store.shutdown().await.expect("merged shutdown");
}

/// Live-node graceful shutdown (`shutdown_preserving_reorg_lag`) preserves the live
/// checkpoint lag on archive-attached EthrexDB v6 stores so shallow post-restart reorgs across
/// the recent canonical tail remain executable without wedging the node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_graceful_shutdown_preserves_reorg_lag_and_reorgs_head() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(0x31);
    let recipient_a = addr_for(0x32);
    let recipient_b = addr_for(0x33);
    let coinbase_a = addr_for(0x34);
    let coinbase_b = addr_for(0x35);

    let mut genesis = load_genesis();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(100_000_000_000_000_000_000u128),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, archive) = new_v6_sparse_node(dir.path(), genesis.clone(), 4, false).await;
    let bc = Blockchain::default_with_store(store.clone());
    // Four blocks more than live checkpoints leave unsealed.
    let lag = store.inline_merkle_v2_fcu_checkpoint_lag();
    let tip = lag + 4;
    let fork = tip - 2;

    let mut headers = vec![store.get_block_header(0).unwrap().expect("genesis header")];
    for nonce in 0..tip {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(recipient_a),
            U256::from(1_000u64),
            Bytes::new(),
            21_000,
            0x31,
        );
        let blk = build_executed_block(&store, headers.last().unwrap(), vec![tx], coinbase_a);
        let h = blk.hash();
        let n = blk.header.number;
        bc.add_block_pipeline(blk.clone(), None).expect("add blk");
        store
            .forkchoice_update(
                vec![(n, h)],
                n,
                h,
                Some(n.saturating_sub(2)),
                Some(n.saturating_sub(4)),
            )
            .await
            .expect("fcu blk");
        headers.push(blk.header);
    }

    // Live graceful shutdown must seal the four blocks below the reorg margin and no more.
    store
        .shutdown_preserving_reorg_lag()
        .await
        .expect("live shutdown preserving reorg lag");
    drop(bc);
    drop(store);
    drop(archive);

    // Reopen and verify the reorg margin survived graceful shutdown.
    let (reopened, reopened_archive) =
        new_v6_sparse_node(dir.path(), genesis.clone(), 4, false).await;
    let (durable_num, _, _) = reopened
        .inline_merkle_v2_durable_head_block()
        .expect("durable head");
    assert_eq!(
        durable_num, 4,
        "live graceful shutdown must preserve the {lag}-block reorg lag"
    );
    assert_eq!(
        reopened_archive.highest_archived_block().expect("hi"),
        Some(durable_num)
    );

    // Replay the unsealed canonical tail `durable_num + 1 ..= fork` into the reopened ring, then
    // execute a shallow post-restart reorg replacing the two blocks above `fork` with a sibling
    // branch of three.
    let bc2 = Blockchain::default_with_store(reopened.clone());
    for n in (durable_num + 1)..=fork {
        let blk = reopened
            .get_block_by_number(n)
            .await
            .expect("get block")
            .expect("canonical block exists");
        bc2.add_block_pipeline(blk, None)
            .expect("replay canonical block");
    }

    let mut fork_parent = headers[fork as usize].clone();
    let mut fork_updates = Vec::new();
    let mut fork_headers = Vec::new();
    for fork_nonce in fork..fork + 3 {
        let tx = sign_legacy_tx(
            fork_nonce,
            TxKind::Call(recipient_b),
            U256::from(2_000u64),
            Bytes::new(),
            21_000,
            0x31,
        );
        let blk = build_executed_block(&reopened, &fork_parent, vec![tx], coinbase_b);
        let h = blk.hash();
        let n = blk.header.number;
        bc2.add_block_pipeline(blk.clone(), None)
            .expect("execute post-restart reorg block");
        fork_updates.push((n, h));
        fork_parent = blk.header.clone();
        fork_headers.push(blk.header);
    }
    let tip_hash = fork_headers.last().unwrap().hash();
    reopened
        .forkchoice_update(fork_updates, tip + 1, tip_hash, Some(tip), Some(tip - 1))
        .await
        .expect("post-restart shallow reorg FCU must succeed");
    reopened
        .checkpoint_inline_merkle_v2_through(tip_hash)
        .expect("checkpoint post-reorg tip");

    assert_eq!(
        reopened_archive.highest_archived_block().unwrap(),
        Some(tip + 1)
    );
    let tip_hdr = fork_headers.last().unwrap();
    let view = reopened
        .state_view_at(tip + 1, tip_hdr.state_root)
        .expect("view")
        .expect("reorged tip view");
    let acct_b = view
        .account_state(recipient_b)
        .expect("read b")
        .expect("recipient_b funded on reorg branch");
    assert_eq!(acct_b.balance, U256::from(6_000u64));
    let proof_b = reopened
        .get_account_proof_at_sync(tip + 1, tip_hdr.state_root, recipient_b, &[])
        .expect("proof")
        .expect("proof present");
    assert_account_proof_valid(
        tip_hdr.state_root,
        recipient_b,
        &proof_b,
        Some(&acct_b),
        &[],
        "post-restart reorg tip",
    );

    reopened.shutdown().await.expect("final shutdown");
}

/// Cryptographic pre-flight `verify_history_range`, outer `pending_backfill_join` startup fence,
/// and atomic `publish_backfill_history_bounds` (`earliest_block_number` + `tx_index_floor`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_verify_history_range_and_pending_backfill_join_fence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sender = addr_for(0x41);
    let recipient = addr_for(0x42);
    let coinbase = addr_for(0x43);

    let mut genesis = load_genesis();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(50_000_000_000_000_000_000u128),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );

    let (store, _archive) = new_v6_sparse_node(dir.path(), genesis.clone(), 4, false).await;
    let bc = Blockchain::default_with_store(store.clone());

    let mut parent = store.get_block_header(0).unwrap().expect("genesis");
    let mut last_hash = parent.hash();
    let mut last_root = parent.state_root;
    for nonce in 0u64..4 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(recipient),
            U256::from(5_000u64),
            Bytes::new(),
            21_000,
            0x41,
        );
        let blk = build_executed_block(&store, &parent, vec![tx], coinbase);
        let h = blk.hash();
        let n = blk.header.number;
        bc.add_block_pipeline(blk.clone(), None).expect("add blk");
        store
            .forkchoice_update(vec![(n, h)], n, h, Some(n), Some(n))
            .await
            .expect("fcu");
        parent = blk.header;
        last_hash = h;
        last_root = parent.state_root;
    }
    store
        .checkpoint_inline_merkle_v2_through(last_hash)
        .expect("checkpoint");
    store.flush_all_cfs().expect("flush");

    // 1. Valid range passes full header/body/receipt/tx-location cryptographic verification.
    store
        .verify_history_range(0, 4, last_hash)
        .await
        .expect("valid history range must pass");

    // 2. Mismatched endpoint hash is rejected before any target mutation.
    assert!(
        store
            .verify_history_range(0, 4, H256::repeat_byte(0xaa))
            .await
            .is_err(),
        "wrong expected_end_hash must fail verification"
    );

    // 3. Outer durable join-intent fence round-trips cleanly and clears last.
    assert_eq!(store.pending_backfill_join().expect("initial none"), None);
    store
        .set_pending_backfill_join(4, last_hash, last_root)
        .expect("set pending join");
    assert_eq!(
        store.pending_backfill_join().expect("read pending join"),
        Some((4, last_hash, last_root))
    );

    // 4. Atomic history bounds publication sets BOTH earliest block and tx_index_floor to 0.
    store
        .publish_backfill_history_bounds(0, 0)
        .await
        .expect("publish bounds");
    assert_eq!(store.get_earliest_block_number().await.unwrap(), 0);
    assert_eq!(store.get_tx_index_floor().await.unwrap(), Some(0));
    assert!(store.history_bounds_reconciled().await.unwrap());

    store
        .clear_pending_backfill_join()
        .expect("clear pending join");
    assert_eq!(store.pending_backfill_join().expect("cleared"), None);

    store.shutdown().await.expect("shutdown");
}

/// End-to-end 3-era consuming merge on EthrexDB v6 + Sparse (`stride=4`):
/// `[0..=4]`, `(4..=8]` (with empty-transition seam block 8), `(8..=12]`.
/// Verifies:
/// - concurrent `CheckpointReader::open` on the same immutable checkpoint directory,
/// - `CheckpointReader::storages_for_account` O(log N) direct seek,
/// - `merge_eras_consuming` reclaims consumed source eras, publishes `(earliest=0, tx_floor=0)`,
///   clears `PIVOT_BASE_KEY` and `pending_backfill_join`, and passes full `verify_archive(full_trie=true)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_consuming_three_era_merge_and_concurrent_checkpoint_reads() {
    use ethrex_archive::era_parallel::{
        CheckpointReader, EraDirs, bootstrap_era, export_checkpoint_from_flat,
        merge_eras_consuming, run_era_blocks,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let contract = Address::from_low_u64_be(0x4500);
    let eoa = Address::from_low_u64_be(0x4501);
    let genesis = make_sstore_contract_genesis(contract);
    let s0 = H256::from_low_u64_be(0);
    let s1 = H256::from_low_u64_be(1);

    let ref_root = tmp.path().join("ref");
    let mut ref_store = Store::new(&ref_root, EngineType::EthrexDbHybrid).expect("ref store");
    ref_store
        .add_initial_state(genesis.clone())
        .await
        .expect("ref init");
    let ref_bc = Blockchain::default_with_store(ref_store.clone());

    let mut parent = ref_store.get_block_header(0).unwrap().unwrap();
    let mut all_headers = vec![parent.clone()];
    let mut all_blocks = Vec::new();
    let mut nonce = 0u64;
    for n in 1..=12u64 {
        let txs = if n == 8 {
            Vec::new()
        } else {
            let tx_s = sign_legacy_tx(
                nonce,
                TxKind::Call(contract),
                U256::zero(),
                encode_sstore_calldata(if n % 2 == 0 { s1 } else { s0 }, U256::from(0x8000 + n)),
                100_000,
                8,
            );
            nonce += 1;
            let tx_e = sign_legacy_tx(
                nonce,
                TxKind::Call(eoa),
                U256::from(n * 17),
                Bytes::new(),
                21_000,
                8,
            );
            nonce += 1;
            vec![tx_s, tx_e]
        };
        let blk = build_executed_block(&ref_store, &parent, txs, Address::zero());
        let h = blk.hash();
        ref_bc
            .add_block_pipeline(blk.clone(), None)
            .expect("ref add");
        ref_store
            .forkchoice_update(vec![], n, h, None, None)
            .await
            .expect("ref fcu");
        all_headers.push(blk.header.clone());
        all_blocks.push(blk);
        parent = all_headers.last().unwrap().clone();
    }
    drop(ref_bc);
    ref_store.shutdown().await.expect("ref shutdown");
    drop(ref_store);

    let era0_root = tmp.path().join("era0");
    let era0_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era0_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era0 archive"),
    );
    let mut era0_store = Store::new_with_config(
        &era0_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era0_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era0 store");
    era0_store
        .add_initial_state(genesis.clone())
        .await
        .expect("era0 init");
    let era0_bc = Blockchain::default_with_store(era0_store.clone());
    run_era_blocks(
        &era0_store,
        &era0_bc,
        all_blocks[0..4].to_vec(),
        Some(era0_archive.as_ref()),
        &era0_root,
    )
    .await
    .expect("era0 run");
    let ckpt4 = tmp.path().join("ckpt4");
    export_checkpoint_from_flat(&era0_store, Some(era0_archive.as_ref()), 4, &ckpt4)
        .expect("export ckpt4")
        .expect("ckpt4 manifest");
    drop(era0_bc);
    era0_store.shutdown().await.expect("era0 shutdown");
    drop(era0_store);
    drop(era0_archive);

    // Concurrent CheckpointReader::open + O(log N) storages_for_account verification on ckpt4.
    {
        let r1 = CheckpointReader::open(&ckpt4).expect("concurrent reader 1");
        let r2 = CheckpointReader::open(&ckpt4).expect("concurrent reader 2");
        let contract_hash = ethrex_common::utils::keccak(contract.as_bytes());
        let slots1: Vec<_> = r1
            .storages_for_account(contract_hash)
            .expect("seek r1")
            .collect::<Result<Vec<_>, _>>()
            .expect("slots r1");
        let slots2: Vec<_> = r2
            .storages_for_account(contract_hash)
            .expect("seek r2")
            .collect::<Result<Vec<_>, _>>()
            .expect("slots r2");
        assert_eq!(
            slots1.len(),
            2,
            "contract must have 2 storage slots at block 4"
        );
        assert_eq!(slots1, slots2);
    }

    let era1_root = tmp.path().join("era1");
    let era1_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era1_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era1 archive"),
    );
    let mut era1_store = Store::new_with_config(
        &era1_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era1_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era1 store");
    era1_store
        .set_chain_config(&genesis.config)
        .await
        .expect("era1 cfg");
    bootstrap_era(
        &era1_store,
        &ckpt4,
        &all_headers[4],
        &all_headers[0..4],
        &all_blocks[0..4]
            .iter()
            .map(|b| (b.hash(), b.body.clone()))
            .collect::<Vec<_>>(),
    )
    .await
    .expect("bootstrap era1");
    let era1_bc = Blockchain::default_with_store(era1_store.clone());
    run_era_blocks(
        &era1_store,
        &era1_bc,
        all_blocks[4..8].to_vec(),
        Some(era1_archive.as_ref()),
        &era1_root,
    )
    .await
    .expect("era1 run");
    let ckpt8 = tmp.path().join("ckpt8");
    export_checkpoint_from_flat(&era1_store, Some(era1_archive.as_ref()), 8, &ckpt8)
        .expect("export ckpt8")
        .expect("ckpt8 manifest");
    drop(era1_bc);
    era1_store.shutdown().await.expect("era1 shutdown");
    drop(era1_store);
    drop(era1_archive);

    let era2_root = tmp.path().join("era2");
    let era2_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era2_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era2 archive"),
    );
    let mut era2_store = Store::new_with_config(
        &era2_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era2_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era2 store");
    era2_store
        .set_chain_config(&genesis.config)
        .await
        .expect("era2 cfg");
    bootstrap_era(
        &era2_store,
        &ckpt8,
        &all_headers[8],
        &all_headers[0..8],
        &all_blocks[1..8]
            .iter()
            .map(|b| (b.hash(), b.body.clone()))
            .collect::<Vec<_>>(),
    )
    .await
    .expect("bootstrap era2");
    let era2_bc = Blockchain::default_with_store(era2_store.clone());
    run_era_blocks(
        &era2_store,
        &era2_bc,
        all_blocks[8..12].to_vec(),
        Some(era2_archive.as_ref()),
        &era2_root,
    )
    .await
    .expect("era2 run");
    drop(era2_bc);
    era2_store.shutdown().await.expect("era2 shutdown");
    drop(era2_store);
    drop(era2_archive);

    let merged_root = tmp.path().join("merged_consuming");
    let chain_cfg = genesis.config;
    let report = merge_eras_consuming(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
            EraDirs::of_datadir(&era2_root),
        ],
        &EraDirs::of_datadir(&merged_root),
        |path| {
            let mut s = Store::new_with_config(
                path,
                EngineType::EthrexDbHybrid,
                common::without_archive(),
            )?;
            let cfg = chain_cfg;
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(s.set_chain_config(&cfg))
            })?;
            Ok(s)
        },
    )
    .await
    .expect("merge_eras_consuming across 3 v6 sparse eras must succeed");
    assert_eq!(report.lowest_block, 0);
    assert_eq!(report.highest_block, 12);
    assert_eq!(report.eras_merged, 3);
    assert!(
        !era0_root.exists(),
        "era0 must be reclaimed after consuming merge"
    );
    assert!(
        !era1_root.exists(),
        "era1 must be reclaimed after consuming merge"
    );
    assert!(!era2_root.exists(), "era2 was moved into merged output");

    let merged_archive = Arc::new(
        RocksDbArchiveStore::open_existing(merged_root.join("archive")).expect("reopen archive"),
    );
    assert_eq!(merged_archive.oldest_archived_block().unwrap(), Some(0));
    assert_eq!(merged_archive.highest_archived_block().unwrap(), Some(12));
    assert_eq!(merged_archive.pivot_base().unwrap(), None);
    merged_archive
        .verify_native_sparse_coverage(0, 12)
        .expect("merged archive must pass full native sparse coverage");

    let mut merged_store = Store::new_with_config(
        &merged_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(merged_archive.clone()),
            ..Default::default()
        },
    )
    .expect("reopen merged store");
    merged_store
        .add_initial_state(genesis)
        .await
        .expect("load merged store");
    assert_eq!(merged_store.get_earliest_block_number().await.unwrap(), 0);
    assert_eq!(merged_store.get_tx_index_floor().await.unwrap(), Some(0));
    assert_eq!(merged_store.pending_backfill_join().unwrap(), None);

    let vreport = ethrex_archive::verify::verify_archive(
        &merged_store,
        &ethrex_archive::verify::VerifyOptions {
            sample: 0,
            from: 0,
            to: 12,
            full_trie: true,
        },
    )
    .await
    .expect("verify_archive full_trie on 3-era consuming merge");
    assert_eq!(vreport.blocks.len(), 13);
    assert!(
        vreport.failures.is_empty(),
        "failures: {:?}",
        vreport.failures
    );
    merged_store.shutdown().await.expect("shutdown");
}

/// Fault-injection test: deleting a single `MERKLE_DIRTY_PREFIXES` record at a seam block in
/// Era 0 must cause BOTH `merge_eras` and `merge_eras_consuming` to fail closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_merge_fails_closed_on_missing_native_dirty_prefix() {
    use ethrex_archive::era_parallel::{
        EraDirs, bootstrap_era, export_checkpoint_from_flat, merge_eras, merge_eras_consuming,
        run_era_blocks,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let contract = Address::from_low_u64_be(0x4600);
    let genesis = make_sstore_contract_genesis(contract);
    let s0 = H256::from_low_u64_be(0);

    let ref_root = tmp.path().join("ref");
    let mut ref_store = Store::new(&ref_root, EngineType::EthrexDbHybrid).expect("ref");
    ref_store
        .add_initial_state(genesis.clone())
        .await
        .expect("init");
    let ref_bc = Blockchain::default_with_store(ref_store.clone());
    let mut parent = ref_store.get_block_header(0).unwrap().unwrap();
    let mut all_headers = vec![parent.clone()];
    let mut all_blocks = Vec::new();
    for n in 1..=8u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(contract),
            U256::zero(),
            encode_sstore_calldata(s0, U256::from(n)),
            100_000,
            8,
        );
        let blk = build_executed_block(&ref_store, &parent, vec![tx], Address::zero());
        let h = blk.hash();
        ref_bc.add_block_pipeline(blk.clone(), None).expect("add");
        ref_store
            .forkchoice_update(vec![], n, h, None, None)
            .await
            .expect("fcu");
        all_headers.push(blk.header.clone());
        all_blocks.push(blk);
        parent = all_headers.last().unwrap().clone();
    }
    drop(ref_bc);
    ref_store.shutdown().await.expect("shutdown");
    drop(ref_store);

    let era0_root = tmp.path().join("era0");
    let era0_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era0_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era0 archive"),
    );
    let mut era0_store = Store::new_with_config(
        &era0_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era0_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era0 store");
    era0_store
        .add_initial_state(genesis.clone())
        .await
        .expect("era0 init");
    let era0_bc = Blockchain::default_with_store(era0_store.clone());
    run_era_blocks(
        &era0_store,
        &era0_bc,
        all_blocks[0..4].to_vec(),
        Some(era0_archive.as_ref()),
        &era0_root,
    )
    .await
    .expect("era0 run");
    let ckpt4 = tmp.path().join("ckpt4");
    export_checkpoint_from_flat(&era0_store, Some(era0_archive.as_ref()), 4, &ckpt4)
        .expect("export")
        .expect("manifest");
    drop(era0_bc);
    era0_store.shutdown().await.expect("era0 shutdown");
    drop(era0_store);
    drop(era0_archive);

    let era1_root = tmp.path().join("era1");
    let era1_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era1_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era1 archive"),
    );
    let mut era1_store = Store::new_with_config(
        &era1_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era1_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era1 store");
    era1_store
        .set_chain_config(&genesis.config)
        .await
        .expect("era1 cfg");
    bootstrap_era(
        &era1_store,
        &ckpt4,
        &all_headers[4],
        &all_headers[0..4],
        &all_blocks[0..4]
            .iter()
            .map(|b| (b.hash(), b.body.clone()))
            .collect::<Vec<_>>(),
    )
    .await
    .expect("bootstrap");
    let era1_bc = Blockchain::default_with_store(era1_store.clone());
    run_era_blocks(
        &era1_store,
        &era1_bc,
        all_blocks[4..8].to_vec(),
        Some(era1_archive.as_ref()),
        &era1_root,
    )
    .await
    .expect("era1 run");
    drop(era1_bc);
    era1_store.shutdown().await.expect("era1 shutdown");
    drop(era1_store);
    drop(era1_archive);

    // Plant fault: delete MERKLE_DIRTY_PREFIXES at seam block 4 from era0's archive.
    {
        let opts = rocksdb::Options::default();
        let cfs = rocksdb::DB::list_cf(&opts, era0_root.join("archive")).expect("list cfs");
        let db = rocksdb::DB::open_cf(&opts, era0_root.join("archive"), &cfs).expect("open raw");
        let cf = db
            .cf_handle(ethrex_archive::native_merkle::MERKLE_DIRTY_PREFIXES)
            .expect("dirty cf");
        db.delete_cf(cf, 4u64.to_be_bytes())
            .expect("delete dirty 4");
    }

    let chain_cfg = genesis.config;
    let open = |path: &std::path::Path| {
        let mut s =
            Store::new_with_config(path, EngineType::EthrexDbHybrid, common::without_archive())?;
        let cfg = chain_cfg;
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(s.set_chain_config(&cfg))
        })?;
        Ok(s)
    };
    let err_regular = merge_eras(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
        ],
        &EraDirs::of_datadir(&tmp.path().join("merged_bad_1")),
        open,
    )
    .await
    .expect_err("merge_eras must reject missing MERKLE_DIRTY_PREFIXES at seam block 4");
    assert!(
        err_regular.to_string().contains("MERKLE_DIRTY_PREFIXES"),
        "unexpected error: {err_regular}"
    );

    let err_consuming = merge_eras_consuming(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
        ],
        &EraDirs::of_datadir(&tmp.path().join("merged_bad_2")),
        open,
    )
    .await
    .expect_err(
        "merge_eras_consuming must reject missing MERKLE_DIRTY_PREFIXES before moving eras",
    );
    assert!(
        err_consuming.to_string().contains("MERKLE_DIRTY_PREFIXES"),
        "unexpected error: {err_consuming}"
    );
    assert!(era0_root.exists() && era1_root.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_consume_merge_rejects_nested_output_and_corrupt_interior_shard() {
    use ethrex_archive::era_parallel::{
        EraDirs, bootstrap_era, export_checkpoint_from_flat, merge_eras_consuming, run_era_blocks,
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let contract = Address::from_low_u64_be(0x7400);
    let genesis = make_sstore_contract_genesis(contract);
    let s0 = H256::from_low_u64_be(0);

    // Build a 12-block reference chain (stride = 4 -> checkpoints at 0, 4, 8, 12).
    let ref_dir = tmp.path().join("ref");
    let (ref_store, _ref_archive) = new_v6_sparse_node(&ref_dir, genesis.clone(), 4, false).await;
    let ref_bc = Blockchain::default_with_store(ref_store.clone());
    let mut parent = ref_store.get_block_header(0).unwrap().unwrap();
    let mut all_headers = vec![parent.clone()];
    let mut all_blocks = Vec::new();
    for n in 1..=8u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(contract),
            U256::zero(),
            encode_sstore_calldata(s0, U256::from(0x5000 + n)),
            100_000,
            8,
        );
        let blk = build_executed_block(&ref_store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        ref_bc.add_block_pipeline(blk.clone(), None).expect("add");
        ref_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        all_headers.push(blk.header.clone());
        all_blocks.push(blk);
        parent = all_headers.last().unwrap().clone();
    }
    ref_store.commit_through_head().await.expect("ref seal");
    drop(ref_bc);
    ref_store.shutdown().await.expect("ref shutdown");
    drop(ref_store);

    // Build era0 (0..=4) and era1 (4..=8).
    let era0_root = tmp.path().join("era0");
    let era0_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era0_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era0 archive"),
    );
    let mut era0_store = Store::new_with_config(
        &era0_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era0_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era0 store");
    era0_store
        .add_initial_state(genesis.clone())
        .await
        .expect("era0 init");
    let era0_bc = Blockchain::default_with_store(era0_store.clone());
    run_era_blocks(
        &era0_store,
        &era0_bc,
        all_blocks[0..4].to_vec(),
        Some(era0_archive.as_ref()),
        &era0_root,
    )
    .await
    .expect("era0 run");
    let ckpt4 = tmp.path().join("ckpt4");
    export_checkpoint_from_flat(&era0_store, Some(era0_archive.as_ref()), 4, &ckpt4)
        .expect("export")
        .expect("manifest");
    drop(era0_bc);
    era0_store.shutdown().await.expect("era0 shutdown");
    drop(era0_store);
    drop(era0_archive);

    let era1_root = tmp.path().join("era1");
    let era1_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era1_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era1 archive"),
    );
    let mut era1_store = Store::new_with_config(
        &era1_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era1_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era1 store");
    era1_store
        .set_chain_config(&genesis.config)
        .await
        .expect("era1 cfg");
    bootstrap_era(
        &era1_store,
        &ckpt4,
        &all_headers[4],
        &all_headers[0..4],
        &all_blocks[0..4]
            .iter()
            .map(|b| (b.hash(), b.body.clone()))
            .collect::<Vec<_>>(),
    )
    .await
    .expect("bootstrap");
    let era1_bc = Blockchain::default_with_store(era1_store.clone());
    run_era_blocks(
        &era1_store,
        &era1_bc,
        all_blocks[4..8].to_vec(),
        Some(era1_archive.as_ref()),
        &era1_root,
    )
    .await
    .expect("era1 run");
    drop(era1_bc);
    era1_store.shutdown().await.expect("era1 shutdown");
    drop(era1_store);
    drop(era1_archive);

    let chain_cfg = genesis.config;
    let open = |path: &std::path::Path| {
        let mut s =
            Store::new_with_config(path, EngineType::EthrexDbHybrid, common::without_archive())?;
        let cfg = chain_cfg;
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(s.set_chain_config(&cfg))
        })?;
        Ok(s)
    };

    // 1. Nested output beneath an older input era MUST fail closed before any rename or deletion!
    let nested_out = EraDirs::of_datadir(&era0_root.join("nested_merged"));
    let err_nested = merge_eras_consuming(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
        ],
        &nested_out,
        open,
    )
    .await
    .expect_err("nested output inside input era must be rejected");
    assert!(
        err_nested.to_string().contains("path conflict"),
        "unexpected error: {err_nested}"
    );
    assert!(era0_root.exists() && era1_root.exists());

    // 2. Corrupt (non-empty truncated) MERKLE_STATE_HISTORY interior shard at (4, shard 0) MUST fail
    //    `verify_native_sparse_coverage` and `merge_eras_consuming` BEFORE moving any era.
    {
        let opts = rocksdb::Options::default();
        let cfs = rocksdb::DB::list_cf(&opts, era0_root.join("archive")).expect("list cfs");
        let db = rocksdb::DB::open_cf(&opts, era0_root.join("archive"), &cfs).expect("open raw");
        let cf = db
            .cf_handle(ethrex_archive::native_merkle::MERKLE_STATE_HISTORY)
            .expect("state hist cf");
        let mut key = [0u8; 9];
        key[..8].copy_from_slice(&4u64.to_be_bytes());
        key[8] = 0u8;
        db.put_cf(cf, key, [0xde, 0xad, 0xbe, 0xef])
            .expect("corrupt interior shard");
    }
    let err_corrupt = merge_eras_consuming(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
        ],
        &EraDirs::of_datadir(&tmp.path().join("merged_corrupt")),
        open,
    )
    .await
    .expect_err("truncated non-empty interior shard must fail closed");
    assert!(
        err_corrupt
            .to_string()
            .contains("corrupt MERKLE_STATE_HISTORY"),
        "unexpected error: {err_corrupt}"
    );
    assert!(era0_root.exists() && era1_root.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_consume_merge_parent_tail_wrong_commitment_and_resume() {
    use ethrex_archive::era_parallel::{
        EraDirs, bootstrap_era, consume_merge_staging_dir, export_checkpoint_from_flat,
        has_pending_consume_merge, merge_eras_consuming, run_era_blocks,
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let contract = Address::from_low_u64_be(0x7410);
    let genesis = make_sstore_contract_genesis(contract);
    let s0 = H256::from_low_u64_be(0);

    // Build an 8-block reference chain (stride = 4 -> checkpoints at 0, 4, 8).
    let ref_dir = tmp.path().join("ref");
    let (ref_store, _ref_archive) = new_v6_sparse_node(&ref_dir, genesis.clone(), 4, false).await;
    let ref_bc = Blockchain::default_with_store(ref_store.clone());
    let mut parent = ref_store.get_block_header(0).unwrap().unwrap();
    let mut all_headers = vec![parent.clone()];
    let mut all_blocks = Vec::new();
    for n in 1..=8u64 {
        let tx = sign_legacy_tx(
            n - 1,
            TxKind::Call(contract),
            U256::zero(),
            encode_sstore_calldata(s0, U256::from(0x6000 + n)),
            100_000,
            8,
        );
        let blk = build_executed_block(&ref_store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        ref_bc.add_block_pipeline(blk.clone(), None).expect("add");
        ref_store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        all_headers.push(blk.header.clone());
        all_blocks.push(blk);
        parent = all_headers.last().unwrap().clone();
    }
    ref_store.commit_through_head().await.expect("ref seal");
    drop(ref_bc);
    ref_store.shutdown().await.expect("ref shutdown");
    drop(ref_store);

    // Build era0 (0..=4) and era1 (4..=8).
    let era0_root = tmp.path().join("era0");
    let era0_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era0_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era0 archive"),
    );
    let mut era0_store = Store::new_with_config(
        &era0_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era0_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era0 store");
    era0_store
        .add_initial_state(genesis.clone())
        .await
        .expect("era0 init");
    let era0_bc = Blockchain::default_with_store(era0_store.clone());
    run_era_blocks(
        &era0_store,
        &era0_bc,
        all_blocks[0..4].to_vec(),
        Some(era0_archive.as_ref()),
        &era0_root,
    )
    .await
    .expect("era0 run");
    let ckpt4 = tmp.path().join("ckpt4");
    export_checkpoint_from_flat(&era0_store, Some(era0_archive.as_ref()), 4, &ckpt4)
        .expect("export")
        .expect("manifest");
    drop(era0_bc);
    era0_store.shutdown().await.expect("era0 shutdown");
    drop(era0_store);
    drop(era0_archive);

    let era1_root = tmp.path().join("era1");
    let era1_archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            era1_root.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(4),
        )
        .expect("era1 archive"),
    );
    let mut era1_store = Store::new_with_config(
        &era1_root,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(era1_archive.clone()),
            ..Default::default()
        },
    )
    .expect("era1 store");
    era1_store
        .set_chain_config(&genesis.config)
        .await
        .expect("era1 cfg");
    bootstrap_era(
        &era1_store,
        &ckpt4,
        &all_headers[4],
        &all_headers[0..4],
        &all_blocks[0..4]
            .iter()
            .map(|b| (b.hash(), b.body.clone()))
            .collect::<Vec<_>>(),
    )
    .await
    .expect("bootstrap");
    let era1_bc = Blockchain::default_with_store(era1_store.clone());
    run_era_blocks(
        &era1_store,
        &era1_bc,
        all_blocks[4..8].to_vec(),
        Some(era1_archive.as_ref()),
        &era1_root,
    )
    .await
    .expect("era1 run");
    drop(era1_bc);
    era1_store.shutdown().await.expect("era1 shutdown");
    drop(era1_store);
    drop(era1_archive);

    let chain_cfg = genesis.config;
    let open = |path: &std::path::Path| {
        let mut s =
            Store::new_with_config(path, EngineType::EthrexDbHybrid, common::without_archive())?;
        let cfg = chain_cfg;
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(s.set_chain_config(&cfg))
        })?;
        Ok(s)
    };

    // 1. Parent-traversal (`..`) AND interior `.` inside a non-existent output tail must be
    //    rejected before any move.
    for (label, bad_out) in [
        (
            "parent_traversal",
            tmp.path().join("missing_parent").join("..").join("era0"),
        ),
        (
            "interior_curdir",
            tmp.path().join("missing_parent").join(".").join("child"),
        ),
    ] {
        let sneaky_out = EraDirs::of_datadir(&bad_out);
        let err_tail = merge_eras_consuming(
            &[
                EraDirs::of_datadir(&era0_root),
                EraDirs::of_datadir(&era1_root),
            ],
            &sneaky_out,
            open,
        )
        .await
        .expect_err(&format!(
            "{label}: unresolved relative segment in output tail must be rejected"
        ));
        assert!(
            err_tail.to_string().contains("unresolved relative segment"),
            "{label}: unexpected error: {err_tail}"
        );
        assert!(era0_root.exists() && era1_root.exists());
    }

    // 2. Valid-decoding but wrong-commitment MERKLE_STATE_HISTORY shard at (4, shard 0) must fail
    //    cryptographic root verification in `verify_native_sparse_coverage_with_disk`, then succeed
    //    once restored.
    let orig_shard_val: Option<Vec<u8>>;
    let shard_key = {
        let mut k = [0u8; 9];
        k[..8].copy_from_slice(&4u64.to_be_bytes());
        k[8] = 0u8;
        k
    };
    {
        let opts = rocksdb::Options::default();
        let cfs = rocksdb::DB::list_cf(&opts, era0_root.join("archive")).expect("list cfs");
        let db = rocksdb::DB::open_cf(&opts, era0_root.join("archive"), &cfs).expect("open raw");
        let cf = db
            .cf_handle(ethrex_archive::native_merkle::MERKLE_STATE_HISTORY)
            .expect("state hist cf");
        orig_shard_val = db.get_cf(cf, shard_key).expect("get orig shard");
        // Write a syntactically valid 256-bucket state shard with a forged branch commitment.
        let mut forged_buckets = vec![
            ethrex_archive::native_merkle::HistoricalSubtree::Empty;
            ethrex_archive::native_merkle::NATIVE_BUCKETS_PER_SHARD
        ];
        forged_buckets[0] = ethrex_archive::native_merkle::HistoricalSubtree::Branch {
            branch_path: vec![0, 0, 0],
            branch_ref: ethrex_archive::native_merkle::HistoricalChildRef::Hash(H256([0xab; 32])),
        };
        let forged = ethrex_archive::native_merkle::encode_state_shard(&forged_buckets)
            .expect("encode forged shard");
        db.put_cf(cf, shard_key, &forged)
            .expect("write forged shard");
    }
    let err_forged = merge_eras_consuming(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
        ],
        &EraDirs::of_datadir(&tmp.path().join("merged_forged")),
        open,
    )
    .await
    .expect_err("forged interior shard commitment must fail preflight");
    assert!(
        err_forged
            .to_string()
            .contains("shard summary mismatches MERKLE_BLOCK_ROOT"),
        "unexpected error: {err_forged}"
    );
    assert!(era0_root.exists() && era1_root.exists());

    // Restore original shard value so the consuming merge succeeds cleanly.
    {
        let opts = rocksdb::Options::default();
        let cfs = rocksdb::DB::list_cf(&opts, era0_root.join("archive")).expect("list cfs");
        let db = rocksdb::DB::open_cf(&opts, era0_root.join("archive"), &cfs).expect("open raw");
        let cf = db
            .cf_handle(ethrex_archive::native_merkle::MERKLE_STATE_HISTORY)
            .expect("state hist cf");
        match orig_shard_val {
            Some(v) => db.put_cf(cf, shard_key, v).expect("restore orig shard"),
            None => db.delete_cf(cf, shard_key).expect("delete forged shard"),
        }
    }

    // 3. Simulate crash immediately after `era1 -> staging_db` rename (with `consume_merge_state.rlp`
    //    AND stale `era_done.rlp` still inside `staging_db`):
    //    (a) mismatched `expected_end_hash` MUST fail closed on resume before touching any era;
    //    (b) matching `expected_eras` enters the resume branch, strips stale `era_done.rlp`,
    //        merges `era0`, reclaims `era0`, publishes `final_out`, and passes full-trie verify;
    //    (c) post-final-rename recovery cleans up a leftover `consume_merge_state.rlp` in `final_out`.
    let final_out = tmp.path().join("merged_ok");
    let staging_dir = consume_merge_staging_dir(&final_out);
    assert!(!has_pending_consume_merge(&final_out));

    // Build a genuine legacy 2-field journal inside `era1` and rename `era1 -> staging_dir` to
    // exercise BOTH legacy journal compatibility AND stale `era_done.rlp` cleanup on resume!
    let m0_raw = std::fs::read(era0_root.join(ethrex_archive::era_parallel::ERA_DONE_FILE))
        .expect("read m0 raw");
    let m1_raw = std::fs::read(era1_root.join(ethrex_archive::era_parallel::ERA_DONE_FILE))
        .expect("read m1 raw");
    {
        use ethrex_rlp::structs::Encoder;
        let enc_manifests: Vec<Vec<u8>> = vec![m0_raw.clone(), m1_raw.clone()];
        let mut legacy_buf = Vec::new();
        Encoder::new(&mut legacy_buf)
            .encode_field(&1u64)
            .encode_field(&enc_manifests)
            .finish();
        std::fs::write(
            era1_root.join(ethrex_archive::era_parallel::CONSUME_MERGE_STATE_FILE),
            &legacy_buf,
        )
        .expect("write legacy staging journal");
        std::fs::rename(&era1_root, &staging_dir).expect("simulate rename into staging");
    }
    assert!(has_pending_consume_merge(&final_out));
    assert!(
        staging_dir
            .join(ethrex_archive::era_parallel::ERA_DONE_FILE)
            .exists()
    );

    // (a) Changing the final era's trusted end hash on resume MUST fail closed!
    let wrong_expected = vec![
        (0u64, 4u64, all_headers[4].hash()),
        (4u64, 8u64, H256([0x99; 32])),
    ];
    let err_hash = ethrex_archive::era_parallel::merge_eras_consuming_checked(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
        ],
        &EraDirs::of_datadir(&final_out),
        Some(&wrong_expected),
        open,
    )
    .await
    .expect_err("resume with mismatched expected_end_hash must fail closed");
    assert!(
        err_hash
            .to_string()
            .contains("does not match requested spec"),
        "unexpected error: {err_hash}"
    );
    assert!(era0_root.exists() && staging_dir.exists() && !final_out.exists());

    // (b) Matching expected_eras completes resume cleanly and removes stale `era_done.rlp`.
    let right_expected = vec![
        (0u64, 4u64, all_headers[4].hash()),
        (4u64, 8u64, all_headers[8].hash()),
    ];
    let report = ethrex_archive::era_parallel::merge_eras_consuming_checked(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
        ],
        &EraDirs::of_datadir(&final_out),
        Some(&right_expected),
        open,
    )
    .await
    .expect("resumed consuming merge should succeed with matching expected_eras");
    assert_eq!(report.highest_block, 8);
    assert!(!has_pending_consume_merge(&final_out));
    assert!(!staging_dir.exists());
    assert!(
        !final_out
            .join(ethrex_archive::era_parallel::ERA_DONE_FILE)
            .exists()
    );
    assert!(!era0_root.exists() && !era1_root.exists());

    // (c) Simulate crash right AFTER final `staging_dir -> final_out` rename before removing
    //     `consume_merge_state.rlp`: same-command retry must verify and clean up the journal.
    {
        use ethrex_rlp::structs::Encoder;
        let enc_manifests: Vec<Vec<u8>> = vec![m0_raw, m1_raw];
        let mut post_buf = Vec::new();
        Encoder::new(&mut post_buf)
            .encode_field(&0u64)
            .encode_field(&enc_manifests)
            .finish();
        std::fs::write(
            final_out.join(ethrex_archive::era_parallel::CONSUME_MERGE_STATE_FILE),
            &post_buf,
        )
        .expect("write post-rename journal");
    }
    assert!(has_pending_consume_merge(&final_out));
    let report_post = ethrex_archive::era_parallel::merge_eras_consuming_checked(
        &[
            EraDirs::of_datadir(&era0_root),
            EraDirs::of_datadir(&era1_root),
        ],
        &EraDirs::of_datadir(&final_out),
        Some(&right_expected),
        open,
    )
    .await
    .expect("post-final-rename journal cleanup recovery must succeed");
    assert_eq!(report_post.highest_block, 8);
    assert!(!has_pending_consume_merge(&final_out));

    let merged_archive = Arc::new(
        RocksDbArchiveStore::open_existing(final_out.join("archive")).expect("open merged archive"),
    );
    let mut merged_store = Store::new_with_config(
        &final_out,
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(merged_archive),
            ..Default::default()
        },
    )
    .expect("open merged store");
    merged_store
        .set_chain_config(&genesis.config)
        .await
        .expect("cfg");
    merged_store.load_initial_state().await.expect("load");
    let vreport = ethrex_archive::verify::verify_archive(
        &merged_store,
        &ethrex_archive::verify::VerifyOptions {
            from: 0,
            to: 8,
            sample: 0,
            full_trie: true,
        },
    )
    .await
    .expect("verify_archive");
    assert!(
        vreport.is_ok(),
        "expected clean full-trie verify after consuming merge, got {:?}",
        vreport.failures
    );
    merged_store.shutdown().await.expect("shutdown merged");
}

/// Rotating an archive at an arbitrary durable EthrexDB v6 head via
/// `anchor_archive_at_current_head`, continuing execution in a fresh archive, and later
/// rejoining the archived prefix via `prepend_verified_backfill` must preserve full-trie
/// verification across `0..=10` and reject anchoring into a non-empty archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_anchor_pivot_rotate_and_rejoin() {
    let dir = tempfile::TempDir::new().unwrap();
    let seg1_backup = dir.path().join("archive_seg1");
    let sender = addr_for(8);
    let eoa = Address::from_low_u64_be(0x7777);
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

    // 1. Execute blocks 0..=5 with the initial archive (`0..=5`).
    let (store, archive1) = new_v6_sparse_node(dir.path(), genesis.clone(), 4, true).await;
    let bc = Blockchain::new(
        store.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    );
    let mut parent = genesis.get_block().header;
    let mut headers = vec![parent.clone()];
    let mut nonce = 0u64;
    for n in 1..=5u64 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 100),
            Bytes::new(),
            21_000,
            8,
        );
        nonce += 1;
        let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bc.add_block_pipeline(blk.clone(), None).expect("add");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store.commit_through_head().await.expect("seal 5");
    assert_eq!(archive1.oldest_archived_block().unwrap(), Some(0));
    assert_eq!(archive1.highest_archived_block().unwrap(), Some(5));
    // Anchoring into a non-empty archive must fail closed.
    assert!(
        store
            .anchor_archive_at_current_head(archive1.as_ref())
            .is_err()
    );
    store.shutdown().await.expect("shutdown before rotate");
    drop(bc);
    drop(store);
    drop(archive1);

    // 2. Back up Segment 1 (`0..=5`) and anchor a fresh archive at block 5.
    std::fs::rename(dir.path().join("archive"), &seg1_backup).expect("move seg1");
    let mut store_no_arch = Store::new_with_config(
        dir.path().join("db"),
        EngineType::EthrexDbHybrid,
        common::without_archive(),
    )
    .expect("open without archive");
    store_no_arch
        .set_chain_config(&genesis.config)
        .await
        .expect("cfg");
    store_no_arch.load_initial_state().await.expect("load");
    let fresh_archive = RocksDbArchiveStore::open_with_options(
        dir.path().join("archive"),
        ArchiveMode::Sparse,
        16 * 1024 * 1024,
        Some(4),
    )
    .expect("open fresh archive");
    let (piv_num, piv_hash, piv_root) = store_no_arch
        .anchor_archive_at_current_head(&fresh_archive)
        .expect("anchor_archive_at_current_head");
    assert_eq!(piv_num, 5);
    assert_eq!(piv_hash, headers[5].hash());
    assert_eq!(piv_root, headers[5].state_root);
    assert_eq!(fresh_archive.oldest_archived_block().unwrap(), Some(5));
    assert_eq!(fresh_archive.highest_archived_block().unwrap(), None);
    drop(fresh_archive);
    store_no_arch
        .shutdown()
        .await
        .expect("shutdown after anchor");
    drop(store_no_arch);

    // 3. Reopen normally with the rotated archive and execute blocks 6..=10.
    let (store2, archive2) = new_v6_sparse_node(dir.path(), genesis.clone(), 4, false).await;
    let bc2 = Blockchain::new(
        store2.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    );
    for n in 6..=10u64 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 100),
            Bytes::new(),
            21_000,
            8,
        );
        nonce += 1;
        let blk = build_executed_block(&store2, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bc2.add_block_pipeline(blk.clone(), None)
            .expect("add 6..=10");
        store2
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu 6..=10");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store2.commit_through_head().await.expect("seal 10");
    assert_eq!(archive2.oldest_archived_block().unwrap(), Some(5));
    assert_eq!(archive2.highest_archived_block().unwrap(), Some(10));
    assert!(
        store2
            .state_view_at(3, headers[3].state_root)
            .unwrap()
            .is_none(),
        "pre-pivot block 3 must not be served before rejoin"
    );

    // 4. Rejoin Segment 1 (`0..=5`) onto Segment 2 (`5..=10`) and verify full-trie `0..=10`.
    let seg1_archive = RocksDbArchiveStore::open_existing(&seg1_backup).expect("open seg1");
    let joined = archive2
        .prepend_verified_backfill(&seg1_archive, piv_root, piv_hash, piv_root)
        .expect("rejoin seg1 onto seg2");
    assert!(joined > 0);
    assert_eq!(archive2.oldest_archived_block().unwrap(), Some(0));
    assert_eq!(archive2.highest_archived_block().unwrap(), Some(10));

    let vreport = ethrex_archive::verify::verify_archive(
        &store2,
        &ethrex_archive::verify::VerifyOptions {
            from: 0,
            to: 10,
            sample: 0,
            full_trie: true,
        },
    )
    .await
    .expect("verify_archive 0..=10");
    assert!(
        vreport.is_ok(),
        "expected clean full-trie verify across rotated+rejoined 0..=10, got {:?}",
        vreport.failures
    );
    store2.shutdown().await.expect("shutdown2");
}

/// Zero-merge multi-segment mounting (`SegmentRouter`) across 3 segments with off-stride seams
/// (`stride = 4`, seams at blocks `5` and `10`), an empty `SameAsParent` block crossing a seam,
/// late account creation, and fail-closed adversarial manifest/reconcile checks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_segment_router_off_stride_three_segments_and_fail_closed() {
    let dir = tempfile::TempDir::new().unwrap();
    let sender = addr_for(9);
    let eoa = Address::from_low_u64_be(0x8881);
    let late_eoa = Address::from_low_u64_be(0x8882);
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

    // 1. Execute blocks 0..=5 -> backup as Segment 0 (`0..=5`).
    let (store, archive0) = new_v6_sparse_node(dir.path(), genesis.clone(), 4, true).await;
    let bc = Blockchain::new(
        store.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    );
    let mut parent = genesis.get_block().header;
    let mut headers = vec![parent.clone()];
    let mut nonce = 0u64;
    let mut expected_eoa_bal = vec![U256::zero()];
    for n in 1..=5u64 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 100),
            Bytes::new(),
            21_000,
            9,
        );
        nonce += 1;
        let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bc.add_block_pipeline(blk.clone(), None).expect("add 1..=5");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu 1..=5");
        expected_eoa_bal.push(*expected_eoa_bal.last().unwrap() + U256::from(n * 100));
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store.commit_through_head().await.expect("seal 5");
    store.shutdown().await.expect("shutdown 5");
    drop(bc);
    drop(store);
    drop(archive0);

    let seg0_tmp = dir.path().join("seg0_backup");
    std::fs::rename(dir.path().join("archive"), &seg0_tmp).expect("move seg0");

    // Anchor fresh archive at off-stride block 5.
    {
        let mut s = Store::new_with_config(
            dir.path().join("db"),
            EngineType::EthrexDbHybrid,
            common::without_archive(),
        )
        .expect("open db for anchor 5");
        s.set_chain_config(&genesis.config).await.unwrap();
        s.load_initial_state().await.unwrap();
        let a = RocksDbArchiveStore::open_with_options(
            dir.path().join("archive"),
            ArchiveMode::Sparse,
            16 * 1024 * 1024,
            Some(4),
        )
        .unwrap();
        let (bn, bh, sr) = s.anchor_archive_at_current_head(&a).expect("anchor 5");
        assert_eq!((bn, bh, sr), (5, headers[5].hash(), headers[5].state_root));
        drop(a);
        s.shutdown().await.unwrap();
    }

    // 2. Execute blocks 6..=10 (block 6 is empty -> SameAsParent across seam 5!) -> Segment 1.
    let (store1, archive1) = new_v6_sparse_node(dir.path(), genesis.clone(), 4, false).await;
    let bc1 = Blockchain::new(
        store1.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    );
    for n in 6..=10u64 {
        let txs = if n == 6 {
            vec![]
        } else {
            let tx = sign_legacy_tx(
                nonce,
                TxKind::Call(eoa),
                U256::from(n * 100),
                Bytes::new(),
                21_000,
                9,
            );
            nonce += 1;
            vec![tx]
        };
        let blk = build_executed_block(&store1, &parent, txs, Address::zero());
        let hash = blk.hash();
        bc1.add_block_pipeline(blk.clone(), None)
            .expect("add 6..=10");
        store1
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu 6..=10");
        let delta = if n == 6 {
            U256::zero()
        } else {
            U256::from(n * 100)
        };
        expected_eoa_bal.push(*expected_eoa_bal.last().unwrap() + delta);
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store1.commit_through_head().await.expect("seal 10");
    store1.shutdown().await.expect("shutdown 10");
    drop(bc1);
    drop(store1);
    drop(archive1);

    let seg1_tmp = dir.path().join("seg1_backup");
    std::fs::rename(dir.path().join("archive"), &seg1_tmp).expect("move seg1");

    // Anchor fresh writable tip archive at off-stride block 10.
    {
        let mut s = Store::new_with_config(
            dir.path().join("db"),
            EngineType::EthrexDbHybrid,
            common::without_archive(),
        )
        .expect("open db for anchor 10");
        s.set_chain_config(&genesis.config).await.unwrap();
        s.load_initial_state().await.unwrap();
        let a = RocksDbArchiveStore::open_with_options(
            dir.path().join("archive"),
            ArchiveMode::Sparse,
            16 * 1024 * 1024,
            Some(4),
        )
        .unwrap();
        let (bn, bh, sr) = s.anchor_archive_at_current_head(&a).expect("anchor 10");
        assert_eq!(
            (bn, bh, sr),
            (10, headers[10].hash(), headers[10].state_root)
        );
        drop(a);
        s.shutdown().await.unwrap();
    }

    // 3. Mount Segment 0 (`0..=5`) and Segment 1 (`5..=10`) under writable tip (`10..=14`).
    let segments_dir = dir.path().join("archive").join("segments");
    std::fs::create_dir_all(&segments_dir).unwrap();
    std::fs::rename(&seg0_tmp, segments_dir.join("seg-00000000-00000005")).unwrap();
    std::fs::rename(&seg1_tmp, segments_dir.join("seg-00000005-00000010")).unwrap();

    let manifest = ethrex_archive::segments::SegmentsManifest {
        version: ethrex_archive::segments::SEGMENTS_MANIFEST_VERSION,
        mode: ArchiveMode::Sparse.to_string(),
        schema_version: ethrex_archive::HistorySchema::CURRENT.version(),
        trie_stride: 4,
        segments: vec![
            ethrex_archive::segments::SegmentDescriptor {
                id: "seg-00000000-00000005".to_string(),
                path: "segments/seg-00000000-00000005".to_string(),
                start_block: 0,
                end_block: 5,
                start_hash: None,
                start_state_root: None,
                end_hash: headers[5].hash(),
                end_state_root: headers[5].state_root,
            },
            ethrex_archive::segments::SegmentDescriptor {
                id: "seg-00000005-00000010".to_string(),
                path: "segments/seg-00000005-00000010".to_string(),
                start_block: 5,
                end_block: 10,
                start_hash: Some(headers[5].hash()),
                start_state_root: Some(headers[5].state_root),
                end_hash: headers[10].hash(),
                end_state_root: headers[10].state_root,
            },
        ],
    };
    manifest.write_atomic(&dir.path().join("archive")).unwrap();

    // 4. Open with SegmentRouter mounted and execute live blocks 11..=14 (creating `late_eoa` at 12).
    let (store2, archive2) = new_v6_sparse_node(dir.path(), genesis.clone(), 4, false).await;
    assert_eq!(archive2.mounted_segments().len(), 2);
    assert_eq!(archive2.oldest_archived_block().unwrap(), Some(0));
    let bc2 = Blockchain::new(
        store2.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    );
    for n in 11..=14u64 {
        let to = if n == 12 { late_eoa } else { eoa };
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(to),
            U256::from(n * 100),
            Bytes::new(),
            21_000,
            9,
        );
        nonce += 1;
        let blk = build_executed_block(&store2, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bc2.add_block_pipeline(blk.clone(), None)
            .expect("add 11..=14");
        store2
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("fcu 11..=14");
        let delta = if n == 12 {
            U256::zero()
        } else {
            U256::from(n * 100)
        };
        expected_eoa_bal.push(*expected_eoa_bal.last().unwrap() + delta);
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store2.commit_through_head().await.expect("seal 14");
    assert_eq!(archive2.oldest_archived_block().unwrap(), Some(0));
    assert_eq!(archive2.highest_archived_block().unwrap(), Some(14));

    // Verify exact point state & explicit absence across ALL 15 heights `0..=14`.
    for n in 0..=14usize {
        let view = store2
            .state_view_at(n as u64, headers[n].state_root)
            .expect("state_view_at")
            .expect("block must be served across mounted segments");
        let got_eoa = view
            .account_state(eoa)
            .expect("eoa")
            .map_or(U256::zero(), |a| a.balance);
        assert_eq!(
            got_eoa, expected_eoa_bal[n],
            "eoa balance mismatch at block {n}"
        );
        let got_late = view.account_state(late_eoa).expect("late_eoa");
        if n < 12 {
            assert!(
                got_late.is_none(),
                "late_eoa created at block 12 must be absent at block {n}, got {got_late:?}"
            );
        } else {
            assert_eq!(got_late.unwrap().balance, U256::from(1200u64));
        }
    }

    // Full-trie cryptographic EIP-1186 verification across ALL blocks 0..=14 (including seams 5 & 10!).
    let vreport = ethrex_archive::verify::verify_archive(
        &store2,
        &ethrex_archive::verify::VerifyOptions {
            from: 0,
            to: 14,
            sample: 0,
            full_trie: true,
        },
    )
    .await
    .expect("verify_archive 0..=14");
    assert!(
        vreport.is_ok(),
        "expected clean full-trie verify across 3-segment SegmentRouter 0..=14, got {:?}",
        vreport.failures
    );

    // Fail-closed: cannot reconcile disk edge below immutable segment end block 10.
    assert!(
        archive2.reconcile_to(9, Some(headers[9].hash())).is_err(),
        "reconcile below immutable segment boundary must fail closed"
    );

    store2.shutdown().await.unwrap();
    drop(bc2);
    drop(store2);
    drop(archive2);

    // Fail-closed adversarial manifest mutations on reopen:
    // A. Tampered end_hash must fail closed.
    let mut bad_hash = manifest.clone();
    bad_hash.segments[0].end_hash = H256::repeat_byte(0xde);
    bad_hash.write_atomic(&dir.path().join("archive")).unwrap();
    assert!(
        RocksDbArchiveStore::open_existing(dir.path().join("archive")).is_err(),
        "tampered seam end_hash must fail closed"
    );

    // B. Non-contiguous gap between segments must fail closed.
    let mut bad_gap = manifest.clone();
    bad_gap.segments[1].start_block = 6;
    bad_gap.write_atomic(&dir.path().join("archive")).unwrap();
    assert!(
        RocksDbArchiveStore::open_existing(dir.path().join("archive")).is_err(),
        "segment block gap must fail closed"
    );

    // C. Path traversal in segments.json must fail closed.
    let bad_path_json = serde_json::json!({
        "version": 1,
        "mode": "sparse",
        "schema_version": ethrex_archive::HistorySchema::CURRENT.version(),
        "trie_stride": 4,
        "segments": [{
            "id": "evil",
            "path": "../seg0",
            "start_block": 0,
            "end_block": 10,
            "end_hash": headers[10].hash(),
            "end_state_root": headers[10].state_root
        }]
    });
    std::fs::write(
        dir.path().join("archive").join("segments.json"),
        serde_json::to_vec(&bad_path_json).unwrap(),
    )
    .unwrap();
    assert!(
        RocksDbArchiveStore::open_existing(dir.path().join("archive")).is_err(),
        "path traversal in segments.json must fail closed"
    );
}

/// A snapshot of blocks `0..=10` in a local `file://` repository, with an archive in two
/// segments, `0..=5` and `5..=10`.
struct PublishedSnapshot {
    /// What the snapshot was made from: the node's database, its archive, and the bootstrap
    /// database before it was packed.
    src_dir: tempfile::TempDir,
    repo_dir: tempfile::TempDir,
    manifest: SnapshotManifest,
    genesis: Genesis,
    /// Of blocks `0..=10`.
    headers: Vec<BlockHeader>,
    /// Next nonce of the account that sends every transaction.
    nonce: u64,
}

/// Packs a file, or the files of a directory, as the publisher does.
fn pack(source: &std::path::Path, out: &std::path::Path) -> (u64, String) {
    use sha2::{Digest, Sha256};
    let command = if source.is_dir() {
        "tar -C \"$1\" -cf - . | zstd -q -1 -f -o \"$2\""
    } else {
        "zstd -q -1 -f -o \"$2\" \"$1\""
    };
    let status = std::process::Command::new("sh")
        .args(["-c", command, "--"])
        .arg(source)
        .arg(out)
        .status()
        .expect("pack");
    assert!(status.success(), "packing {} failed", source.display());
    let bytes = std::fs::read(out).expect("read");
    (bytes.len() as u64, hex::encode(Sha256::digest(&bytes)))
}

impl PublishedSnapshot {
    /// Writes `manifest` and returns its URL.
    fn publish(&self, manifest: &SnapshotManifest) -> String {
        let path = self.repo_dir.path().join("manifest.json");
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(manifest).expect("serialize"),
        )
        .expect("write");
        format!("file://{}", path.display())
    }

    /// Restores `manifest` into `dir/db` and `dir/archive`, in steps up to `until`.
    async fn restore(
        &self,
        manifest: &SnapshotManifest,
        dir: &std::path::Path,
        until: Step,
    ) -> Result<RestoredTip, StoreError> {
        let mode = ArchiveMode::Sparse;
        self.restore_as(manifest, dir, until, mode, ExpectedTip::default())
            .await
    }

    async fn restore_as(
        &self,
        manifest: &SnapshotManifest,
        dir: &std::path::Path,
        until: Step,
        mode: ArchiveMode,
        expected: ExpectedTip,
    ) -> Result<RestoredTip, StoreError> {
        let manifest_url = self.publish(manifest);
        let client = snapshot_http_client(2)?;
        let fetched = fetch_manifest(&client, &manifest_url, None).await?;
        let with_archive = mode == ArchiveMode::Sparse;
        let plan = resolve_snapshot_plan(&fetched, None, 0, mode, 4, with_archive)?;
        let (datadir, archive_dir) = (dir.join("db"), dir.join("archive"));
        let restore = SnapshotRestore {
            client: &client,
            manifest_url: &manifest_url,
            plan: &plan,
            history: None,
            expected,
            download: DownloadConfig::default(),
            datadir: &datadir,
            archive_dir: &archive_dir,
        };
        let lock = DatadirLock::try_acquire(&datadir)?;
        let mut journal = restore.begin(&lock)?;
        restore.download(&mut journal).await?;
        let mut store = Store::new_with_config(
            &datadir,
            EngineType::EthrexDbHybrid,
            common::without_archive(),
        )?;
        store.set_chain_config(&self.genesis.config).await?;
        store.load_initial_state().await?;
        let stride = (mode == ArchiveMode::Sparse).then_some(4);
        let tip =
            RocksDbArchiveStore::open_with_options(&archive_dir, mode, 16 * 1024 * 1024, stride)?;
        let genesis_hash = self.headers[0].hash();
        let restored = restore.anchor(&store, tip, 1, genesis_hash).await;
        store.shutdown().await?;
        let restored = restored?;
        if until == Step::Finished {
            restore.finish()?;
        }
        Ok(restored)
    }
}

/// How far a restore goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Stops when all is in place, before the restore is recorded as done.
    Anchored,
    Finished,
}

async fn publish_snapshot() -> PublishedSnapshot {
    let src_dir = tempfile::TempDir::new().expect("temp dir");
    let repo_dir = tempfile::TempDir::new().expect("temp dir");

    let sender = addr_for(10);
    let eoa = Address::from_low_u64_be(0x9991);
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
    let genesis_hash = genesis.get_block().hash();

    // 1. Build source node 0..=5 -> backup Seg 1, rotate at 5, continue 6..=10 -> Seg 2.
    let (store, archive1) = new_v6_sparse_node(src_dir.path(), genesis.clone(), 4, true).await;
    let bc = Blockchain::new(
        store.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    );
    let mut parent = genesis.get_block().header;
    let mut headers = vec![parent.clone()];
    let mut nonce = 0u64;
    for n in 1..=5u64 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 50),
            Bytes::new(),
            21_000,
            10,
        );
        nonce += 1;
        let blk = build_executed_block(&store, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bc.add_block_pipeline(blk.clone(), None).expect("import");
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("forkchoice");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store.commit_through_head().await.expect("commit");
    store.shutdown().await.expect("shut down");
    drop(bc);
    drop(store);
    drop(archive1);

    let seg1_src = src_dir.path().join("seg1");
    std::fs::rename(src_dir.path().join("archive"), &seg1_src).expect("move");
    {
        let mut s = Store::new_with_config(
            src_dir.path().join("db"),
            EngineType::EthrexDbHybrid,
            common::without_archive(),
        )
        .expect("open store");
        s.set_chain_config(&genesis.config)
            .await
            .expect("chain config");
        s.load_initial_state().await.expect("load state");
        let a = RocksDbArchiveStore::open_with_options(
            src_dir.path().join("archive"),
            ArchiveMode::Sparse,
            16 * 1024 * 1024,
            Some(4),
        )
        .expect("open archive");
        s.anchor_archive_at_current_head(&a).expect("anchor");
        drop(a);
        s.shutdown().await.expect("shut down");
    }

    let (store2, archive2) = new_v6_sparse_node(src_dir.path(), genesis.clone(), 4, false).await;
    let bc2 = Blockchain::new(
        store2.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    );
    for n in 6..=10u64 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 50),
            Bytes::new(),
            21_000,
            10,
        );
        nonce += 1;
        let blk = build_executed_block(&store2, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        bc2.add_block_pipeline(blk.clone(), None).expect("import");
        store2
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("forkchoice");
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    store2.commit_through_head().await.expect("commit");
    store2.shutdown().await.expect("shut down");
    drop(bc2);
    drop(store2);
    drop(archive2);

    // 2. Export verified bootstrap sidecar at block 10.
    let bootstrap_dir = src_dir.path().join("bootstrap_10");
    let bmeta = export_bootstrap_sidecar(
        &src_dir.path().join("db"),
        &bootstrap_dir,
        "mainnet",
        &genesis.config,
        genesis_hash,
        10,
        Some(headers[10].hash()),
        Some(headers[10].state_root),
    )
    .expect("export bootstrap");
    assert_eq!(bmeta.headers_exported, 11);
    assert_eq!(bmeta.block_hash, headers[10].hash());

    // 3. Compress artifacts with system `tar` + `zstd` into `repo_dir`.
    let (boot_sz, boot_sha) = pack(
        &bootstrap_dir,
        &repo_dir.path().join("bootstrap-10.tar.zst"),
    );
    let (dat_sz, dat_sha) = pack(
        &src_dir.path().join("db").join("ethrexdb.dat"),
        &repo_dir.path().join("state-10-ethrexdb.dat.zst"),
    );
    // Package ethrexdb.code (create empty file if chain had no contract deployments).
    let code_stage = src_dir.path().join("code_pack");
    std::fs::create_dir_all(&code_stage).expect("create dir");
    for fname in ["ethrexdb.code", "ethrexdb.code.cidx"] {
        let p = src_dir.path().join("db").join(fname);
        if p.is_file() {
            std::fs::copy(&p, code_stage.join(fname)).expect("copy");
        }
    }
    let (code_sz, code_sha) = pack(
        &code_stage,
        &repo_dir.path().join("state-10-ethrexdb-code.tar.zst"),
    );
    let (seg1_sz, seg1_sha) = pack(&seg1_src, &repo_dir.path().join("seg-0-5.tar.zst"));
    let (seg2_sz, seg2_sha) = pack(
        &src_dir.path().join("archive"),
        &repo_dir.path().join("seg-5-10.tar.zst"),
    );

    let manifest = SnapshotManifest {
        schema_version: 1,
        network: "mainnet".to_string(),
        chain_id: Some(1),
        genesis_hash: None,
        updated_at: None,
        forks: BTreeMap::new(),
        chain_history_segments: vec![],
        tx_locator: None,
        archive_segments: vec![
            SnapshotArchiveSegment {
                key: "seg-0-5.tar.zst".to_string(),
                sha256: seg1_sha,
                size_bytes: seg1_sz,
                from_block: 0,
                to_block: 5,
                start_hash: None,
                start_state_root: None,
                block_hash: headers[5].hash(),
                state_root: headers[5].state_root,
                mode: "sparse".to_string(),
                trie_stride: 4,
                compression: "zstd".to_string(),
                published_at: None,
            },
            SnapshotArchiveSegment {
                key: "seg-5-10.tar.zst".to_string(),
                sha256: seg2_sha,
                size_bytes: seg2_sz,
                from_block: 5,
                to_block: 10,
                start_hash: Some(headers[5].hash()),
                start_state_root: Some(headers[5].state_root),
                block_hash: headers[10].hash(),
                state_root: headers[10].state_root,
                mode: "sparse".to_string(),
                trie_stride: 4,
                compression: "zstd".to_string(),
                published_at: None,
            },
        ],
        state_snapshots: vec![
            SnapshotFileEntry {
                key: "state-10-ethrexdb.dat.zst".to_string(),
                sha256: dat_sha,
                size_bytes: dat_sz,
                to_block: 10,
                block_hash: headers[10].hash(),
                state_root: headers[10].state_root,
                compression: "zstd".to_string(),
                published_at: None,
            },
            SnapshotFileEntry {
                key: "state-10-ethrexdb-code.tar.zst".to_string(),
                sha256: code_sha,
                size_bytes: code_sz,
                to_block: 10,
                block_hash: headers[10].hash(),
                state_root: headers[10].state_root,
                compression: "zstd".to_string(),
                published_at: None,
            },
        ],
        bootstraps: vec![SnapshotBootstrapEntry {
            key: "bootstrap-10.tar.zst".to_string(),
            sha256: boot_sha,
            size_bytes: boot_sz,
            from_block: 0,
            to_block: 10,
            block_hash: headers[10].hash(),
            state_root: headers[10].state_root,
            compression: "zstd".to_string(),
            published_at: None,
        }],
        checkpoints: vec![],
    };
    PublishedSnapshot {
        src_dir,
        repo_dir,
        manifest,
        genesis,
        headers,
        nonce,
    }
}

/// The files under `dir` with their contents, to tell that nothing changed.
fn contents(dir: &std::path::Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                files.insert(path.clone(), Vec::new());
                dirs.push(path);
            } else {
                files.insert(path.clone(), std::fs::read(&path).expect("read"));
            }
        }
    }
    files
}

/// End-to-end Snapshot Sync test: restores a published snapshot into a fresh datadir via streaming
/// SHA-256 verification + zero-merge `SegmentRouter`, executes new live blocks on top, and passes
/// full-trie verification across `0..=12`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_sparse_export_bootstrap_and_snapshot_sync_end_to_end() {
    let snapshot = publish_snapshot().await;
    let dst_dir = tempfile::TempDir::new().unwrap();
    let datadir = dst_dir.path().join("db");
    // What a new node is set up with does not stand in the way, and stays.
    std::fs::create_dir_all(&datadir).unwrap();
    std::fs::write(datadir.join("node.key"), b"key").unwrap();
    std::fs::write(datadir.join("jwt.hex"), b"secret").unwrap();

    let restored = snapshot
        .restore(&snapshot.manifest, dst_dir.path(), Step::Finished)
        .await
        .expect("restore");

    assert_eq!(
        restored,
        RestoredTip {
            bodies_from: 0,
            receipts_from: 0,
            block_number: 10,
            block_hash: snapshot.headers[10].hash(),
            state_root: snapshot.headers[10].state_root,
            state_root_recomputed: true,
        }
    );
    assert_eq!(std::fs::read(datadir.join("node.key")).unwrap(), b"key");
    assert_eq!(std::fs::read(datadir.join("jwt.hex")).unwrap(), b"secret");
    assert!(
        !datadir.join(SNAPSHOT_SYNC_DIR).exists(),
        "left its journal"
    );

    let PublishedSnapshot {
        genesis,
        mut headers,
        mut nonce,
        ..
    } = snapshot;
    let mut parent = headers[10].clone();
    let eoa = Address::from_low_u64_be(0x9991);

    // 5. Boot the restored node, execute 2 new live blocks (11, 12), and verify ALL 0..=12!
    let (rstore, rarchive) = new_v6_sparse_node(dst_dir.path(), genesis.clone(), 4, false).await;
    assert_eq!(rarchive.mounted_segments().len(), 2);
    assert_eq!(rarchive.oldest_archived_block().unwrap(), Some(0));
    // The genesis block is whole, though the bodies start further up.
    let genesis_body = rstore.get_block_body(0).await.unwrap().expect("body");
    assert!(genesis_body.transactions.is_empty());
    let rbc = Blockchain::new(
        rstore.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    );
    for n in 11..=12u64 {
        let tx = sign_legacy_tx(
            nonce,
            TxKind::Call(eoa),
            U256::from(n * 50),
            Bytes::new(),
            21_000,
            10,
        );
        nonce += 1;
        let blk = build_executed_block(&rstore, &parent, vec![tx], Address::zero());
        let hash = blk.hash();
        rbc.add_block_pipeline(blk.clone(), None).unwrap();
        rstore
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .unwrap();
        headers.push(blk.header.clone());
        parent = blk.header;
    }
    rstore.commit_through_head().await.unwrap();
    assert_eq!(rarchive.highest_archived_block().unwrap(), Some(12));

    let vreport = ethrex_archive::verify::verify_archive(
        &rstore,
        &ethrex_archive::verify::VerifyOptions {
            from: 0,
            to: 12,
            sample: 0,
            full_trie: true,
        },
    )
    .await
    .expect("verify restored snapshot 0..=12");
    assert!(
        vreport.is_ok(),
        "expected clean full-trie verify across restored snapshot + live catch-up 0..=12, got {:?}",
        vreport.failures
    );

    // A checkpoint of any block, whichever segment it is in, holds that block's state: installing
    // it builds the tries again and compares their root with the header's.
    for header in &headers[1..] {
        let number = header.number;
        let out = tempfile::TempDir::new().unwrap();
        let checkpoint = out.path().join("checkpoint");
        export_checkpoint_with_archive(&rstore, Some(&rarchive), number, &checkpoint)
            .unwrap_or_else(|error| panic!("export block {number}: {error}"));
        let mut era = Store::new(out.path().join("era"), EngineType::RocksDB).unwrap();
        era.set_chain_config(&genesis.config).await.unwrap();
        bootstrap_era_from_checkpoint(&era, &checkpoint, header)
            .await
            .unwrap_or_else(|error| panic!("install block {number}: {error}"));
        era.shutdown().await.unwrap();
    }
    rstore.shutdown().await.unwrap();
}

/// A restore SHALL refuse a destination that holds a database, or any part of one, and leave
/// every file as it was. A database in use is refused by its lock before that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_snapshot_restore_never_touches_an_existing_database() {
    let snapshot = publish_snapshot().await;
    let restore = async |dir: &std::path::Path| {
        snapshot
            .restore(&snapshot.manifest, dir, Step::Finished)
            .await
            .expect_err("restored over a database")
            .to_string()
    };

    // A node's own database, stopped and running.
    let node = snapshot.src_dir.path();
    let before = contents(node);
    let error = restore(node).await;
    assert!(error.contains("over an existing database"), "{error}");
    assert_eq!(contents(node).len(), before.len());
    assert!(contents(node) == before, "the node's files changed");
    let running = Store::new_with_config(
        node.join("db"),
        EngineType::EthrexDbHybrid,
        common::without_archive(),
    )
    .unwrap();
    let error = restore(node).await;
    assert!(error.contains("exclusively locked"), "{error}");
    running.shutdown().await.unwrap();
    drop(running);

    // Any single file or directory of one.
    for name in [
        "db/CURRENT",
        "db/MANIFEST-000005",
        "db/000012.sst",
        "db/metadata.json",
        "db/ethrexdb.dat",
        "db/chain_history/CURRENT",
        "archive/CURRENT",
        "archive/segments/seg-00000000-00000005/CURRENT",
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"precious").unwrap();
        // The lock file is the one thing a refused restore may add.
        std::fs::create_dir_all(dir.path().join("db")).unwrap();
        drop(DatadirLock::try_acquire(&dir.path().join("db")).unwrap());
        let before = contents(dir.path());
        let error = restore(dir.path()).await;
        assert!(
            error.contains("over an existing database"),
            "{name}: {error}"
        );
        assert!(contents(dir.path()) == before, "{name}: files changed");
    }

    // A database this very restore put there is one too, once it is done.
    let dir = tempfile::TempDir::new().unwrap();
    snapshot
        .restore(&snapshot.manifest, dir.path(), Step::Finished)
        .await
        .expect("first restore");
    let before = contents(dir.path());
    let error = restore(dir.path()).await;
    assert!(error.contains("over an existing database"), "{error}");
    assert!(contents(dir.path()) == before, "the restored files changed");
}

/// A restore that stopped SHALL go on where it was, download nothing twice, and yield to no other
/// restore meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_snapshot_restore_resumes_only_itself() {
    let snapshot = publish_snapshot().await;
    let dir = tempfile::TempDir::new().unwrap();
    let artifact = |name: &str| snapshot.repo_dir.path().join(name);
    let hide = |name: &str| std::fs::rename(artifact(name), artifact(&format!("{name}.away")));
    let show = |name: &str| std::fs::rename(artifact(&format!("{name}.away")), artifact(name));

    // Stops at the code slab, with the database and the state in place.
    hide("state-10-ethrexdb-code.tar.zst").unwrap();
    snapshot
        .restore(&snapshot.manifest, dir.path(), Step::Finished)
        .await
        .expect_err("an artifact is missing");
    let datadir = dir.path().join("db");
    assert!(datadir.join("CURRENT").is_file());
    assert!(datadir.join("ethrexdb.dat").is_file());

    // One of another block finds a database that is not its own.
    let mut other = snapshot.manifest.clone();
    let hash = H256::repeat_byte(7);
    for entry in &mut other.state_snapshots {
        entry.block_hash = hash;
    }
    other.bootstraps[0].block_hash = hash;
    other.archive_segments[1].block_hash = hash;
    let before = contents(dir.path());
    let error = snapshot
        .restore(&other, dir.path(), Step::Finished)
        .await
        .expect_err("a different restore")
        .to_string();
    assert!(error.contains("unfinished restore of block 10"), "{error}");
    assert!(contents(dir.path()) == before, "files changed");

    // So does one that puts the archive somewhere else, where there may be another one.
    let elsewhere = tempfile::TempDir::new().unwrap();
    std::os::unix::fs::symlink(&datadir, elsewhere.path().join("db")).unwrap();
    let error = snapshot
        .restore(&snapshot.manifest, elsewhere.path(), Step::Finished)
        .await
        .expect_err("another archive directory")
        .to_string();
    assert!(error.contains("unfinished restore of block 10"), "{error}");
    assert!(!elsewhere.path().join("archive").exists());

    // The same one needs only what is missing. Stopped again right before its end, with all in
    // place, it still ends well.
    show("state-10-ethrexdb-code.tar.zst").unwrap();
    hide("bootstrap-10.tar.zst").unwrap();
    hide("state-10-ethrexdb.dat.zst").unwrap();
    for step in [Step::Anchored, Step::Finished] {
        let restored = snapshot
            .restore(&snapshot.manifest, dir.path(), step)
            .await
            .expect("resumed");
        assert_eq!(restored.block_hash, snapshot.headers[10].hash());
        assert!(dir.path().join("archive/segments.json").is_file());
        assert_eq!(
            datadir.join(SNAPSHOT_SYNC_DIR).exists(),
            step == Step::Anchored
        );
    }
}

/// What a snapshot holds SHALL be checked, not only that it arrived whole: the headers down to
/// genesis, whatever else is asked for, and the block it is of. Nothing that fails SHALL leave an
/// archive that looks finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_snapshot_restore_checks_the_headers_and_the_block() {
    let snapshot = publish_snapshot().await;
    let fails = async |manifest: &SnapshotManifest, expected: ExpectedTip| {
        let dir = tempfile::TempDir::new().unwrap();
        let mode = ArchiveMode::Sparse;
        let error = snapshot
            .restore_as(manifest, dir.path(), Step::Finished, mode, expected)
            .await
            .expect_err("restored")
            .to_string();
        assert!(
            !dir.path().join("archive/segments.json").exists(),
            "looks finished after: {error}"
        );
        (error, dir)
    };

    // Another block than the operator expects is refused before a byte is downloaded.
    for expected in [
        ExpectedTip {
            block_hash: Some(H256::repeat_byte(1)),
            state_root: None,
        },
        ExpectedTip {
            block_hash: None,
            state_root: Some(H256::repeat_byte(1)),
        },
    ] {
        let (error, dir) = fails(&snapshot.manifest, expected).await;
        assert!(error.contains("expected 0x0101"), "{error}");
        assert!(!dir.path().join("db/CURRENT").exists());
    }

    // The manifest names a block that the databases are not of.
    let mut manifest = snapshot.manifest.clone();
    let claimed = H256::repeat_byte(2);
    for entry in &mut manifest.state_snapshots {
        entry.block_hash = claimed;
    }
    manifest.bootstraps[0].block_hash = claimed;
    manifest.archive_segments[1].block_hash = claimed;
    let expected = ExpectedTip {
        block_hash: Some(claimed),
        state_root: None,
    };
    let (error, _) = fails(&manifest, expected).await;
    assert!(error.contains("canonical hash"), "{error}");

    // One header far below the restored block is not the one its hash is of.
    let bootstrap = snapshot.src_dir.path().join("bootstrap_10");
    {
        use ethrex_storage::api::tables::HEADERS;
        let names = rocksdb::DB::list_cf(&rocksdb::Options::default(), &bootstrap).unwrap();
        let db = rocksdb::DB::open_cf(&rocksdb::Options::default(), &bootstrap, names).unwrap();
        let mut forged = snapshot.headers[3].clone();
        forged.gas_used += 1;
        db.put_cf(
            db.cf_handle(HEADERS).unwrap(),
            snapshot.headers[3].hash().encode_to_vec(),
            forged.encode_to_vec(),
        )
        .unwrap();
        db.flush_wal(true).unwrap();
    }
    let mut manifest = snapshot.manifest.clone();
    let packed = pack(&bootstrap, &snapshot.repo_dir.path().join("forged.tar.zst"));
    manifest.bootstraps[0].key = "forged.tar.zst".to_string();
    (
        manifest.bootstraps[0].size_bytes,
        manifest.bootstraps[0].sha256,
    ) = packed;
    let (error, _) = fails(&manifest, ExpectedTip::default()).await;
    assert!(error.contains("block 3"), "{error}");
}

/// An archive without trie nodes has no use for the state's commitments, so its restore SHALL
/// say that the state root was not computed again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v6_plain_snapshot_restore_does_not_claim_to_check_the_state_root() {
    let snapshot = publish_snapshot().await;
    let dir = tempfile::TempDir::new().unwrap();
    let restored = snapshot
        .restore_as(
            &snapshot.manifest,
            dir.path(),
            Step::Finished,
            ArchiveMode::Plain,
            ExpectedTip::default(),
        )
        .await
        .expect("restore");
    assert_eq!(restored.block_number, 10);
    assert!(!restored.state_root_recomputed);

    // What was restored is an archive node's database, and opens as nothing else.
    assert!(matches!(
        Store::new(dir.path().join("db"), EngineType::EthrexDbHybrid),
        Err(StoreError::ArchiveNotAttached)
    ));
}

/// A bootstrap holds the bodies and receipts of its last blocks only, each kind from a block of
/// its own, and SHALL say from which. The genesis block SHALL be whole all the same, even if the
/// database it is made from has lost its body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bootstrap_brings_the_genesis_body_and_says_where_history_starts() {
    use ethrex_storage::{api::tables::BODIES, store::has_valid_db};

    let dir = tempfile::TempDir::new().unwrap();
    let source = dir.path().join("source");
    let genesis = load_genesis();
    let genesis_block = genesis.get_block();
    let mut headers = vec![genesis_block.header.clone()];
    for number in 1..=300 {
        headers.push(BlockHeader {
            parent_hash: headers.last().unwrap().hash(),
            number,
            ..genesis_block.header.clone()
        });
    }
    let last = headers.last().unwrap().clone();
    {
        let mut store = Store::new(&source, EngineType::RocksDB).unwrap();
        store.add_initial_state(genesis.clone()).await.unwrap();
        store
            .add_block_headers(headers[1..].to_vec())
            .await
            .unwrap();
        let canonical = headers[1..].iter().map(|h| (h.number, h.hash())).collect();
        store
            .forkchoice_update(canonical, 300, last.hash(), None, None)
            .await
            .unwrap();
        store.shutdown().await.unwrap();
    }

    for body_lost in [false, true] {
        if body_lost {
            let names = DB::list_cf(&Options::default(), &source).unwrap();
            let db = DB::open_cf(&Options::default(), &source, names).unwrap();
            let bodies = db.cf_handle(BODIES).unwrap();
            db.delete_cf(bodies, genesis_block.hash().encode_to_vec())
                .unwrap();
            db.flush_wal(true).unwrap();
        }
        let bootstrap = dir.path().join(format!("bootstrap-{body_lost}"));
        export_bootstrap_sidecar(
            &source,
            &bootstrap,
            "test",
            &genesis.config,
            genesis_block.hash(),
            300,
            Some(last.hash()),
            Some(last.state_root),
        )
        .expect("export");

        assert!(has_valid_db(&bootstrap));
        let store = Store::new(&bootstrap, EngineType::RocksDB).unwrap();
        assert_eq!(
            store
                .get_block_body_by_hash(genesis_block.hash())
                .await
                .unwrap(),
            Some(genesis_block.body.clone()),
            "body lost: {body_lost}"
        );
        assert_eq!(store.get_earliest_block_number().await.unwrap(), 300 - 255);
        assert_eq!(store.get_body_floor().await.unwrap(), Some(300 - 255));
        assert_eq!(store.get_receipt_floor().await.unwrap(), Some(300 - 63));
    }

    // Nor is another genesis body brought, though it is far below the last blocks.
    let with_genesis_body = |body: &BlockBody| {
        let names = DB::list_cf(&Options::default(), &source).unwrap();
        let db = DB::open_cf(&Options::default(), &source, names).unwrap();
        let bodies = db.cf_handle(BODIES).unwrap();
        let key = genesis_block.hash().encode_to_vec();
        db.put_cf(bodies, key, body.encode_to_vec()).unwrap();
        db.flush_wal(true).unwrap();
    };
    with_genesis_body(&BlockBody {
        ommers: vec![genesis_block.header.clone()],
        ..genesis_block.body.clone()
    });
    let error = export_bootstrap_sidecar(
        &source,
        &dir.path().join("another-genesis-body"),
        "test",
        &genesis.config,
        genesis_block.hash(),
        300,
        None,
        None,
    )
    .expect_err("another genesis body");
    assert!(
        error.to_string().contains("the body of block 0 is not"),
        "{error}"
    );
    with_genesis_body(&genesis_block.body);

    // Every header up to the block is exported, so each has to be the one it is stored as, and
    // the parent of the next, also far below the last blocks that have bodies.
    let (at, hash) = (10usize, headers[10].hash());
    // Without the hash that a clone has already.
    let sibling = BlockHeader {
        gas_used: 1,
        hash: Default::default(),
        ..headers[at].clone()
    };
    let elsewhere = BlockHeader {
        number: 500,
        hash: Default::default(),
        ..headers[at].clone()
    };
    for (case, header, stored_as, reason) in [
        // Other contents with the same number and parent, under the hash of the right ones.
        (0, &sibling, hash, "of block 10 for canonical block 10"),
        (1, &headers[11], hash, "of block 11 for canonical block 10"),
        (
            2,
            &elsewhere,
            elsewhere.hash(),
            "of block 500 for canonical block 10",
        ),
        (3, &sibling, sibling.hash(), "between blocks 10 and 11"),
    ] {
        assert_eq!(stored_as == hash, case <= 1, "case {case}");
        let write = |rows: &[(&str, Vec<u8>, Vec<u8>)]| {
            let names = DB::list_cf(&Options::default(), &source).unwrap();
            let db = DB::open_cf(&Options::default(), &source, names).unwrap();
            for (table, key, value) in rows {
                db.put_cf(db.cf_handle(table).unwrap(), key, value).unwrap();
            }
            db.flush_wal(true).unwrap();
        };
        use ethrex_storage::api::tables::{CANONICAL_BLOCK_HASHES, HEADERS};
        let number = (at as u64).to_le_bytes().to_vec();
        write(&[
            (
                CANONICAL_BLOCK_HASHES,
                number.clone(),
                stored_as.encode_to_vec(),
            ),
            (HEADERS, stored_as.encode_to_vec(), header.encode_to_vec()),
        ]);
        let export = |name: &str| {
            export_bootstrap_sidecar(
                &source,
                &dir.path().join(name),
                "test",
                &genesis.config,
                genesis_block.hash(),
                300,
                Some(last.hash()),
                Some(last.state_root),
            )
        };
        let error = export(&format!("refused-{case}")).expect_err(reason);
        assert!(error.to_string().contains(reason), "{error}");
        write(&[
            (CANONICAL_BLOCK_HASHES, number, hash.encode_to_vec()),
            (HEADERS, hash.encode_to_vec(), headers[at].encode_to_vec()),
        ]);
        export(&format!("accepted-{case}")).expect("as it was");
    }
}

/// A bootstrap says from which block on it holds every body and every receipt, so its export
/// SHALL fail, naming the block, when the database lacks one of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bootstrap_export_refuses_a_missing_tail_body_or_receipts() {
    use ethrex_storage::api::tables::{BODIES, RECEIPTS_V3};

    let snapshot = publish_snapshot().await;
    let source = snapshot.src_dir.path().join("db");
    let export = |name: &str| {
        export_bootstrap_sidecar(
            &source,
            &snapshot.src_dir.path().join(name),
            "mainnet",
            &snapshot.genesis.config,
            snapshot.headers[0].hash(),
            10,
            None,
            None,
        )
    };
    let whole = export("whole").expect("export");
    assert_eq!(whole.bodies_exported, 11);
    assert_eq!(whole.receipts_exported, 10, "genesis has none");

    for (table, number) in [(BODIES, 7usize), (RECEIPTS_V3, 4)] {
        let hash = snapshot.headers[number].hash();
        let key = if table == BODIES {
            hash.encode_to_vec()
        } else {
            hash.as_bytes().to_vec()
        };
        let row = {
            let names = DB::list_cf(&Options::default(), &source).expect("list");
            let db = DB::open_cf(&Options::default(), &source, names).expect("open");
            let cf = db.cf_handle(table).expect("table");
            let row = db.get_cf(cf, &key).expect("read").expect("row");
            db.delete_cf(cf, &key).expect("delete");
            db.flush_wal(true).expect("sync");
            row
        };
        let error = export(&format!("without-{table}")).expect_err("a row is missing");
        assert!(
            error.to_string().contains(&format!("block {number},")),
            "{table}: {error}"
        );
        let names = DB::list_cf(&Options::default(), &source).expect("list");
        let db = DB::open_cf(&Options::default(), &source, names).expect("open");
        db.put_cf(db.cf_handle(table).expect("table"), &key, row)
            .expect("restore");
    }
    export("whole-again").expect("export");
}

/// The bodies and the receipts that a bootstrap brings SHALL be those that its headers commit to:
/// one that is well-formed, but another, SHALL fail the export that would publish it, and the
/// restore of a snapshot that has it, before its archive looks finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bootstrap_with_another_body_or_receipts_is_refused_at_both_ends() {
    use ethrex_storage::{
        api::tables::{BODIES, RECEIPTS_V3},
        packed_history::{decode_block_receipts, encode_block_receipts},
    };

    let snapshot = publish_snapshot().await;
    let source = snapshot.src_dir.path().join("db");
    let published = snapshot.src_dir.path().join("bootstrap_10");
    // Replaces the row of a block in the database in `dir`, and returns the one it had.
    let replace = |dir: &Path, table: &str, number: usize, row: &dyn Fn(&[u8]) -> Vec<u8>| {
        let names = DB::list_cf(&Options::default(), dir).expect("list");
        let db = DB::open_cf(&Options::default(), dir, names).expect("open");
        let cf = db.cf_handle(table).expect("table");
        let hash = snapshot.headers[number].hash();
        let key = match table {
            BODIES => hash.encode_to_vec(),
            _ => hash.as_bytes().to_vec(),
        };
        let before = db.get_cf(cf, &key).expect("read").expect("a row");
        let after = row(&before);
        db.put_cf(cf, &key, after).expect("write");
        db.flush_wal(true).expect("sync");
        before
    };
    let exports = std::cell::Cell::new(0);
    let export = || {
        exports.set(exports.get() + 1);
        let name = format!("exported-{}", exports.get());
        export_bootstrap_sidecar(
            &source,
            &snapshot.src_dir.path().join(name),
            "mainnet",
            &snapshot.genesis.config,
            snapshot.headers[0].hash(),
            10,
            None,
            None,
        )
    };
    let restore = async || {
        let packed = pack(&published, &snapshot.repo_dir.path().join("again.tar.zst"));
        let mut manifest = snapshot.manifest.clone();
        let bootstrap = &mut manifest.bootstraps[0];
        bootstrap.key = "again.tar.zst".to_string();
        (bootstrap.size_bytes, bootstrap.sha256) = packed;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let restored = snapshot
            .restore(&manifest, dir.path(), Step::Finished)
            .await;
        let finished = dir.path().join("archive/segments.json").exists();
        assert_eq!(restored.is_ok(), finished);
        restored
    };

    let body = |alter: fn(&mut BlockBody)| {
        move |row: &[u8]| {
            let mut body = BlockBody::decode(row).expect("a body");
            alter(&mut body);
            body.encode_to_vec()
        }
    };
    let transaction = body(|body| {
        let Transaction::LegacyTransaction(transaction) = &mut body.transactions[0] else {
            panic!("a legacy transaction");
        };
        transaction.value += U256::one();
        transaction.inner_hash = Default::default();
    });
    let ommer = body(|body| body.ommers.push(BlockHeader::default()));
    let withdrawal = body(|body| {
        let paid = Withdrawal {
            index: 0,
            validator_index: 0,
            address: Address::zero(),
            amount: 1,
        };
        body.withdrawals = Some(vec![paid]);
    });
    let receipt = |row: &[u8]| {
        let mut receipts = decode_block_receipts(row).expect("receipts");
        receipts[0].cumulative_gas_used += 1;
        encode_block_receipts(&receipts)
            .expect("encode")
            .expect("some")
    };
    let no_receipts = |_: &[u8]| {
        // As a block without transactions has them.
        vec![1, 0, 0, 0, 0]
    };
    type Alter<'a> = &'a dyn Fn(&[u8]) -> Vec<u8>;
    let cases: [(&str, usize, Alter, &str); 6] = [
        (BODIES, 7, &transaction, "the body of block 7 is not"),
        (BODIES, 8, &ommer, "the body of block 8 is not"),
        (BODIES, 9, &withdrawal, "the body of block 9 is not"),
        (BODIES, 0, &withdrawal, "the body of block 0 is not"),
        (RECEIPTS_V3, 4, &receipt, "the receipts of block 4 are not"),
        (
            RECEIPTS_V3,
            5,
            &no_receipts,
            "the receipts of block 5 are not",
        ),
    ];
    for (table, number, alter, reason) in cases {
        let before = replace(&source, table, number, alter);
        let error = export().expect_err(reason).to_string();
        assert!(error.contains(reason), "export: {error}");
        replace(&source, table, number, &|_| before.clone());

        let before = replace(&published, table, number, alter);
        let error = restore().await.expect_err(reason).to_string();
        assert!(error.contains(reason), "restore: {error}");
        replace(&published, table, number, &|_| before.clone());
    }
    // With every row as it was, both work.
    export().expect("export");
    restore().await.expect("restore");
}
