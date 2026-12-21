//! Comprehensive adversarial & end-to-end test suite for **Ethrex HyperSync**:
//! - Pillar 1: Instant Virtual Archive (authenticated remote witnesses, failover, hybrid routing)
//! - Pillar 2: 16-Shard Progressive Verified History (Bottom-Up Temporal Merkle Sweep + atomic promotion)
//! - Pillar 3a: Key-Grouped Joint Live + Historical Columnar Wire Codec
//! - Pillar 3b: Zero-Wire Compact Local Transaction Locator (14 B/tx + 72-bit collision defense)
//! - Pillar 4: Reverse-Time Priority Materializer + 5-Level QoS Scheduler + Adaptive Mirror Pool

mod common;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use ethrex_archive::{
    ArchiveMode, RocksDbArchiveStore,
    hypersync::{
        ArchiveHistoryProfile, HyperSyncCapabilities, ShardPromotionState,
        columnar::{
            ColumnarCompression, decode_shard_columnar, emit_sorted_archive_kv_entries,
            encode_shard_columnar,
        },
        scheduler::{
            AdaptiveMirrorPool, MaterializationWork, QosClass, QosConfig, QosScheduler,
            TransportEndpoint, plan_reverse_time_materialization,
        },
        temporal_sweep::{
            ReverseDiffKeyHistory, ShardReverseHistory, compute_shard_subtree,
            compute_storage_root, verify_shard_temporal_sweep,
        },
        tx_locator::{CompactTxLocator, CompactTxLocatorBuilder},
        witness::{
            FailoverWitnessProvider, HistoricalWitnessRequest, HistoricalWitnessResponse,
            HybridHyperSyncView, LocalStoreWitnessProvider, RemoteVerifiedHistoricalStateView,
            VerifiedWitnessCache, WitnessProvider, verify_historical_witness,
        },
    },
    native_merkle::{HistoricalRootSummary, HistoricalSubtree, combine_level1_to_root},
    snapshot_sync::{
        SnapshotArchiveSegment, SnapshotBootstrapEntry, SnapshotFileEntry, SnapshotManifest,
    },
};
use ethrex_blockchain::{Blockchain, BlockchainOptions, BlockchainType};
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{
        AccountState, Block, BlockBody, BlockHeader, BlockNumber, Genesis, GenesisAccount,
        LegacyTransaction, Transaction, TxKind, compute_receipts_root_and_logs_bloom,
        compute_transactions_root,
    },
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::{PayloadRLPEncode, RLPEncode};
use ethrex_storage::{
    EngineType, IntermediateStateRoots, Store, StoreConfig, archive::HistoricalStateView,
    error::StoreError,
};
use ethrex_trie::Trie;
use ethrex_vm::Evm;
use secp256k1::SecretKey;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers for synthetic canonical MPT / HistoricalRootSummary construction
// ---------------------------------------------------------------------------

fn build_state_root_and_summary(
    accounts: &BTreeMap<H256, Vec<u8>>,
) -> (H256, HistoricalRootSummary) {
    let mut trie = Trie::new_temp();
    for (k, v) in accounts {
        trie.insert(k.as_bytes().to_vec(), v.clone())
            .expect("insert account");
    }
    let expected_root = trie.hash_no_commit(&NativeCrypto);

    let mut per_shard: [BTreeMap<H256, Vec<u8>>; 16] = Default::default();
    for (k, v) in accounts {
        per_shard[usize::from(k.as_bytes()[0] >> 4)].insert(*k, v.clone());
    }
    let mut level1: [HistoricalSubtree; 16] = std::array::from_fn(|_| HistoricalSubtree::Empty);
    for s in 0..16u8 {
        level1[usize::from(s)] =
            compute_shard_subtree(s, &per_shard[usize::from(s)]).expect("shard subtree");
    }
    let mut nodes = Vec::new();
    let (computed_root, summary) = combine_level1_to_root(
        &level1,
        &mut |k| {
            accounts
                .get(&k)
                .cloned()
                .ok_or_else(|| StoreError::Custom(format!("missing singleton {k:#x}")))
        },
        &mut nodes,
    )
    .expect("combine_level1_to_root");
    assert_eq!(
        computed_root, expected_root,
        "HistoricalRootSummary MUST hash identically to canonical Ethereum MPT state_root"
    );
    (expected_root, summary)
}

fn make_account_rlp(nonce: u64, balance: u64, storage: &BTreeMap<H256, Vec<u8>>) -> Vec<u8> {
    let storage_root = if storage.is_empty() {
        *EMPTY_TRIE_HASH
    } else {
        compute_storage_root(storage).expect("storage root")
    };
    AccountState {
        nonce,
        balance: U256::from(balance),
        storage_root,
        code_hash: *EMPTY_KECCAK_HASH,
    }
    .encode_to_vec()
}

fn key_in_shard(shard: u8, tag: u8) -> H256 {
    let mut bytes = [0u8; 32];
    bytes[0] = (shard << 4) | (tag & 0x0f);
    bytes[1] = tag;
    bytes[31] = tag.wrapping_add(1);
    H256::from(bytes)
}

fn rlp_u256(v: u64) -> Vec<u8> {
    U256::from(v).encode_to_vec()
}

// ---------------------------------------------------------------------------
// Pillar 1: Instant Virtual Archive — real EthrexDB v6 + Byzantine failover + Hybrid view
// ---------------------------------------------------------------------------

struct MaliciousWitnessProvider {
    honest: Arc<dyn WitnessProvider>,
    tamper_mode: &'static str,
}

impl WitnessProvider for MaliciousWitnessProvider {
    fn fetch_witness(
        &self,
        req: &HistoricalWitnessRequest,
    ) -> Result<HistoricalWitnessResponse, StoreError> {
        let mut resp = self.honest.fetch_witness(req)?;
        match self.tamper_mode {
            "corrupt_account_proof" => {
                if let Some(first) = resp.account_proof.first_mut()
                    && let Some(b) = first.last_mut()
                {
                    *b ^= 0xff;
                }
            }
            "corrupt_storage_proof" => {
                if let Some((_, nodes)) = resp.storage_proofs.first_mut()
                    && let Some(first) = nodes.first_mut()
                    && let Some(b) = first.last_mut()
                {
                    *b ^= 0x55;
                }
            }
            "corrupt_code" => {
                resp.code = Some(vec![0xfe, 0xde, 0xad, 0xbe, 0xef]);
            }
            "wrong_address" => {
                resp.address = Address::from_low_u64_be(0xdeadbeef);
            }
            _ => {}
        }
        Ok(resp)
    }
}

fn key_for(seed: u8) -> SecretKey {
    SecretKey::from_byte_array(&[seed.max(1); 32]).expect("valid secret key")
}

fn sign_legacy_tx(nonce: u64, to: Address, value: U256, data: Bytes, seed: u8) -> Transaction {
    let key = key_for(seed);
    let mut tx = LegacyTransaction {
        nonce,
        gas_price: U256::from(20_000_000_000u64),
        gas: 100_000,
        to: TxKind::Call(to),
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

fn build_executed_block(
    store: &Store,
    parent: &BlockHeader,
    txs: Vec<Transaction>,
    coinbase: Address,
) -> Block {
    let base_fee_per_gas = ethrex_common::types::calculate_base_fee_per_gas(
        parent.gas_limit,
        parent.gas_limit,
        parent.gas_used,
        parent.base_fee_per_gas.unwrap_or(1_000_000_000),
        ethrex_common::types::ELASTICITY_MULTIPLIER,
    );
    let header = BlockHeader {
        parent_hash: parent.hash(),
        ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
        coinbase,
        difficulty: U256::zero(),
        number: parent.number + 1,
        gas_limit: parent.gas_limit,
        timestamp: parent.timestamp + 12,
        base_fee_per_gas,
        withdrawals_root: Some(*EMPTY_TRIE_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(H256::zero()),
        transactions_root: compute_transactions_root(&txs, &NativeCrypto),
        ..Default::default()
    };
    let body = BlockBody {
        transactions: txs,
        ommers: Vec::new(),
        withdrawals: Some(Vec::new()),
    };
    let mut block = Block::new(header, body);
    let crypto: Arc<dyn ethrex_crypto::Crypto> = Arc::new(NativeCrypto);
    let vm_db =
        ethrex_blockchain::vm::StoreVmDatabase::new_read_only(store.clone(), parent.clone())
            .expect("open vm db");
    let mut evm = Evm::new_for_l1(vm_db, crypto);
    let (exec, _) = evm.execute_block(&block).expect("execute block");
    let account_updates = evm.get_state_transitions().expect("state transitions");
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

async fn build_ethrexdb_v6_chain(
    dir: &std::path::Path,
) -> (
    Store,
    Arc<RocksDbArchiveStore>,
    Vec<(BlockNumber, H256)>,
    Address,
    Address,
    H256,
    Bytes,
) {
    let sender = common::sender_address(&key_for(1));
    let coinbase = Address::from_low_u64_be(0xface);
    let contract = Address::from_low_u64_be(0x2002);
    let slot0 = H256::from_low_u64_be(1);
    // Bytecode: PUSH1 0x00 CALLDATALOAD PUSH1 0x01 SSTORE STOP
    // Stores the first 32 bytes of calldata into storage slot 1!
    let bytecode = Bytes::from_static(&[0x60, 0x00, 0x35, 0x60, 0x01, 0x55, 0x00]);

    let mut genesis: Genesis =
        serde_json::from_str(include_str!("../../../fixtures/genesis/l1.json"))
            .expect("parse genesis");
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(21)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    let mut init_storage = BTreeMap::new();
    init_storage.insert(U256::from(1u64), U256::from(111u64));
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::from(500u64),
            nonce: 1,
            code: bytecode.clone(),
            storage: init_storage,
        },
    );

    let archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            dir.join("archive"),
            ArchiveMode::Sparse,
            64 * 1024 * 1024,
            Some(2),
        )
        .expect("open sparse archive"),
    );
    let mut store = Store::new_with_config(
        &dir.join("db"),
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

    let blockchain = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            r#type: BlockchainType::L1,
            ..Default::default()
        },
    );

    let mut parent = store
        .get_block_header(0)
        .expect("hdr 0")
        .expect("hdr 0 some");
    let mut roots = vec![(0u64, parent.state_root)];

    for blk in 1..=5u64 {
        let calldata = U256::from(111 + blk * 100).to_big_endian();
        let tx = sign_legacy_tx(
            blk - 1,
            contract,
            U256::from(10u64),
            Bytes::copy_from_slice(&calldata),
            1,
        );
        let block = build_executed_block(&store, &parent, vec![tx], coinbase);
        let hdr = block.header.clone();
        blockchain
            .add_block_pipeline(block, None)
            .expect("add_block_pipeline");
        store
            .forkchoice_update(
                vec![(hdr.number, hdr.hash())],
                hdr.number,
                hdr.hash(),
                Some(hdr.number),
                Some(hdr.number),
            )
            .await
            .expect("fcu");
        roots.push((hdr.number, hdr.state_root));
        parent = hdr;
    }
    store
        .checkpoint_inline_merkle_v2_through(parent.hash())
        .expect("checkpoint v6 archive");

    (store, archive, roots, sender, contract, slot0, bytecode)
}

#[tokio::test]
async fn hypersync_pillar1_verified_remote_witness_failover_and_hybrid_view() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, _archive, roots, sender, contract, slot0, bytecode) =
        build_ethrexdb_v6_chain(tmp.path()).await;
    let absent = Address::from_low_u64_be(0x9999);

    let honest: Arc<dyn WitnessProvider> = Arc::new(LocalStoreWitnessProvider::new(store.clone()));
    let honest_failover =
        Arc::new(FailoverWitnessProvider::new(vec![honest.clone()]).expect("honest failover"));
    let cache = Arc::new(VerifiedWitnessCache::new(1024));

    // 1. Verify exact state, storage, bytecode, and absence across every historical block 0..=5.
    for &(blk, state_root) in &roots {
        let remote_view = RemoteVerifiedHistoricalStateView::new(
            blk,
            state_root,
            honest_failover.clone(),
            cache.clone(),
        );
        let s = remote_view
            .account_state(sender)
            .expect("sender remote")
            .expect("sender exists");
        assert_eq!(s.nonce, blk);

        let val = remote_view
            .storage_at(contract, slot0)
            .expect("slot0 remote")
            .expect("slot0 exists");
        assert_eq!(val, U256::from(111 + blk * 100));

        let code = remote_view
            .verified_code_at(contract)
            .expect("code remote")
            .expect("code exists");
        assert_eq!(code.as_slice(), bytecode.as_ref());

        // Absent account returns Ok(None) with cryptographically proven exclusion!
        assert!(
            remote_view
                .account_state(absent)
                .expect("absent remote")
                .is_none()
        );
    }

    // 2. Adversarial tamper checks: forged account proof, forged storage proof, forged bytecode,
    //    and wrong address MUST ALL fail closed!
    let (blk, root) = roots[3];
    for mode in [
        "corrupt_account_proof",
        "corrupt_storage_proof",
        "corrupt_code",
        "wrong_address",
    ] {
        let bad = MaliciousWitnessProvider {
            honest: honest.clone(),
            tamper_mode: mode,
        };
        let req = HistoricalWitnessRequest {
            block_number: blk,
            state_root: root,
            address: contract,
            storage_keys: vec![slot0],
            include_code: true,
        };
        let tampered = bad.fetch_witness(&req).expect("tampered fetch");
        assert!(
            verify_historical_witness(root, contract, &[slot0], &tampered).is_err(),
            "malicious tamper mode {mode} MUST be rejected fail-closed"
        );
    }

    // 3. Multi-provider Byzantine failover: malicious primary + honest secondary -> succeeds via
    //    secondary without poisoning verified cache!
    let bad_primary: Arc<dyn WitnessProvider> = Arc::new(MaliciousWitnessProvider {
        honest: honest.clone(),
        tamper_mode: "corrupt_account_proof",
    });
    let failover = Arc::new(
        FailoverWitnessProvider::new(vec![bad_primary, honest.clone()]).expect("failover"),
    );
    let fresh_cache = Arc::new(VerifiedWitnessCache::new(64));
    let failover_view = RemoteVerifiedHistoricalStateView::new(blk, root, failover, fresh_cache);
    let s = failover_view
        .account_state(sender)
        .expect("failover succeeded via honest secondary")
        .expect("sender present");
    assert_eq!(s.nonce, 3);

    // 4. HybridHyperSyncView routes promoted local shards to local view and unpromoted shards
    //    to verified remote view.
    let sender_shard = keccak(sender.to_fixed_bytes()).as_bytes()[0] >> 4;
    let local_view = Box::new(RemoteVerifiedHistoricalStateView::new(
        blk,
        root,
        honest_failover.clone(),
        Arc::new(VerifiedWitnessCache::new(64)),
    )) as Box<dyn HistoricalStateView>;
    let remote_arc = Arc::new(RemoteVerifiedHistoricalStateView::new(
        blk,
        root,
        honest_failover.clone(),
        cache.clone(),
    ));
    let hybrid = HybridHyperSyncView::new(Some(local_view), remote_arc, 1u16 << sender_shard);
    assert_eq!(
        hybrid
            .account_state(sender)
            .expect("hybrid local shard")
            .expect("sender")
            .nonce,
        3
    );
    assert_eq!(
        hybrid
            .storage_at(contract, slot0)
            .expect("hybrid remote/local")
            .expect("slot0"),
        U256::from(411)
    );

    store.shutdown().await.expect("shutdown");
}

// ---------------------------------------------------------------------------
// Pillar 2: 16-Shard Bottom-Up Temporal Merkle Sweep + Atomic Promotion + Adversarial Matrix
// ---------------------------------------------------------------------------

#[test]
fn hypersync_pillar2_sixteen_shard_temporal_merkle_sweep_and_adversarial_matrix() {
    let k_s0_a = key_in_shard(0x0, 1);
    let k_s0_b = key_in_shard(0x0, 2);
    let k_s5_c = key_in_shard(0x5, 3);
    let k_sf_d = key_in_shard(0xf, 4);
    let slot_x = H256::from_low_u64_be(0xaa);
    let slot_y = H256::from_low_u64_be(0xbb);

    let mut block_accts: Vec<BTreeMap<H256, Vec<u8>>> = Vec::new();
    let mut block_stors: Vec<BTreeMap<H256, BTreeMap<H256, Vec<u8>>>> = Vec::new();

    // Block 0: s0_a (nonce 1, slot_x=10) and s5_c (nonce 1)
    let mut st0: BTreeMap<H256, BTreeMap<H256, Vec<u8>>> = BTreeMap::new();
    st0.entry(k_s0_a).or_default().insert(slot_x, rlp_u256(10));
    let mut ac0 = BTreeMap::new();
    ac0.insert(k_s0_a, make_account_rlp(1, 100, &st0[&k_s0_a]));
    ac0.insert(k_s5_c, make_account_rlp(1, 500, &BTreeMap::new()));
    block_accts.push(ac0.clone());
    block_stors.push(st0.clone());

    // Block 1: s0_a updates slot_x=20 & adds slot_y=99; s0_b created
    let mut st1 = st0.clone();
    st1.entry(k_s0_a).or_default().insert(slot_x, rlp_u256(20));
    st1.entry(k_s0_a).or_default().insert(slot_y, rlp_u256(99));
    let mut ac1 = ac0.clone();
    ac1.insert(k_s0_a, make_account_rlp(2, 200, &st1[&k_s0_a]));
    ac1.insert(k_s0_b, make_account_rlp(0, 77, &BTreeMap::new()));
    block_accts.push(ac1.clone());
    block_stors.push(st1.clone());

    // Block 2: quiet block for shard 0, sf_d created in shard 0xf
    let st2 = st1.clone();
    let mut ac2 = ac1.clone();
    ac2.insert(k_sf_d, make_account_rlp(3, 999, &BTreeMap::new()));
    block_accts.push(ac2.clone());
    block_stors.push(st2.clone());

    // Block 3: s0_a deletes slot_y (zeroed) and updates balance; s0_b deleted!
    let mut st3 = st2.clone();
    st3.get_mut(&k_s0_a).expect("s0_a").remove(&slot_y);
    let mut ac3 = ac2.clone();
    ac3.insert(k_s0_a, make_account_rlp(3, 300, &st3[&k_s0_a]));
    ac3.remove(&k_s0_b);
    block_accts.push(ac3.clone());
    block_stors.push(st3.clone());

    // Block 4: s0_a wipes remaining storage slot_x (storage_root returns to EMPTY_TRIE_HASH)
    let mut st4 = st3.clone();
    st4.remove(&k_s0_a);
    let mut ac4 = ac3.clone();
    ac4.insert(k_s0_a, make_account_rlp(4, 400, &BTreeMap::new()));
    block_accts.push(ac4.clone());
    block_stors.push(st4.clone());

    // Block 5: s0_a recreates slot_x=777, s5_c balance bumped
    let mut st5 = st4.clone();
    st5.entry(k_s0_a).or_default().insert(slot_x, rlp_u256(777));
    let mut ac5 = ac4.clone();
    ac5.insert(k_s0_a, make_account_rlp(5, 555, &st5[&k_s0_a]));
    ac5.insert(k_s5_c, make_account_rlp(2, 600, &BTreeMap::new()));
    block_accts.push(ac5.clone());
    block_stors.push(st5.clone());

    let mut roots: BTreeMap<BlockNumber, H256> = BTreeMap::new();
    let mut summaries: BTreeMap<BlockNumber, HistoricalRootSummary> = BTreeMap::new();
    let mut all_singletons: BTreeMap<BlockNumber, BTreeMap<H256, Vec<u8>>> = BTreeMap::new();
    for (blk_idx, accts) in block_accts.iter().enumerate() {
        let (r, s) = build_state_root_and_summary(accts);
        roots.insert(blk_idx as u64, r);
        summaries.insert(blk_idx as u64, s);
        all_singletons.insert(blk_idx as u64, accts.clone());
    }

    let build_shard_history = |shard: u8| -> ShardReverseHistory {
        let mut all_acct_keys: BTreeSet<H256> = Default::default();
        for m in &block_accts {
            for &k in m.keys() {
                if (k.as_bytes()[0] >> 4) == shard {
                    all_acct_keys.insert(k);
                }
            }
        }
        let mut accounts = Vec::new();
        for k in all_acct_keys {
            let live_value = block_accts[5].get(&k).cloned();
            let mut changes = Vec::new();
            for b in 1..=5usize {
                let prev = block_accts[b - 1].get(&k).cloned();
                let cur = block_accts[b].get(&k).cloned();
                if prev != cur {
                    changes.push((b as u64, prev));
                }
            }
            accounts.push(ReverseDiffKeyHistory {
                key: k,
                live_value,
                changes,
            });
        }

        let mut storages: BTreeMap<H256, Vec<ReverseDiffKeyHistory>> = BTreeMap::new();
        let mut all_slot_pairs: BTreeSet<(H256, H256)> = Default::default();
        for sm in &block_stors {
            for (&a, slots) in sm {
                if (a.as_bytes()[0] >> 4) == shard {
                    for &sl in slots.keys() {
                        all_slot_pairs.insert((a, sl));
                    }
                }
            }
        }
        for (a, sl) in all_slot_pairs {
            let live_value = block_stors[5].get(&a).and_then(|m| m.get(&sl)).cloned();
            let mut changes = Vec::new();
            for b in 1..=5usize {
                let prev = block_stors[b - 1].get(&a).and_then(|m| m.get(&sl)).cloned();
                let cur = block_stors[b].get(&a).and_then(|m| m.get(&sl)).cloned();
                if prev != cur {
                    changes.push((b as u64, prev));
                }
            }
            storages.entry(a).or_default().push(ReverseDiffKeyHistory {
                key: sl,
                live_value,
                changes,
            });
        }

        ShardReverseHistory {
            shard,
            start_block: 0,
            end_block: 5,
            accounts,
            storages,
        }
    };

    // 1. Run full 16-shard Temporal Merkle Sweep and atomically promote every shard!
    let tmp = TempDir::new().expect("tempdir");
    let mut promo = ShardPromotionState::new(5, H256::from_low_u64_be(0x5555), roots[&5]);
    for shard in 0..16u8 {
        let hist = build_shard_history(shard);
        let report = verify_shard_temporal_sweep(&hist, &roots, &summaries, &all_singletons)
            .expect("valid shard sweep MUST pass");
        assert_eq!(report.shard, shard);
        assert_eq!(report.blocks_verified, 6);
        promo
            .promote_shard(shard, report.shard_commitment_digest)
            .expect("promote shard");
    }
    promo.save_atomic(tmp.path()).expect("save atomic");
    let reloaded = ShardPromotionState::load_if_present(tmp.path())
        .expect("reload")
        .expect("present");
    assert_eq!(reloaded.verified_shards_mask, u16::MAX);
    assert_eq!(reloaded.shard_digests.len(), 16);

    let caps = HyperSyncCapabilities {
        profile: ArchiveHistoryProfile::StateLocal,
        checkpoint_block: 5,
        checkpoint_hash: reloaded.checkpoint_hash,
        checkpoint_state_root: reloaded.checkpoint_state_root,
        remote_verified_state_enabled: true,
        verified_local_shards_mask: reloaded.verified_shards_mask,
        local_state_history_from: Some(0),
        local_chain_history_from: None,
        local_tx_locator_from: None,
        execution_rules_verified: false,
    };
    assert!(caps.all_shards_verified_local());
    assert_eq!(caps.verified_shard_count(), 16);

    // 2. Adversarial matrix on shard 0 (both branch AND singleton blocks!):
    let good_s0 = build_shard_history(0);

    // 2a. Missing intermediate reverse-diff entry -> REJECTED!
    let mut missing_diff = good_s0.clone();
    missing_diff.accounts[0].changes.remove(1);
    assert!(
        verify_shard_temporal_sweep(&missing_diff, &roots, &summaries, &all_singletons).is_err(),
        "missing intermediate reverse-diff MUST fail sweep"
    );

    // 2b. Tampered previous value on a SINGLETON shard block -> REJECTED!
    let mut wrong_prev = good_s0.clone();
    wrong_prev.accounts[0].changes[0].1 = Some(make_account_rlp(999, 1, &BTreeMap::new()));
    assert!(
        verify_shard_temporal_sweep(&wrong_prev, &roots, &summaries, &all_singletons).is_err(),
        "wrong previous account value MUST fail sweep"
    );

    // 2c. Duplicate / out-of-order block number -> REJECTED!
    let mut dup_blk = good_s0.clone();
    dup_blk.accounts[0].changes.push((1, None));
    assert!(
        verify_shard_temporal_sweep(&dup_blk, &roots, &summaries, &all_singletons).is_err(),
        "duplicate/out-of-order block MUST fail sweep"
    );

    // 2d. Account belonging to wrong shard nibble -> REJECTED!
    let mut wrong_shard = good_s0.clone();
    wrong_shard.accounts.push(ReverseDiffKeyHistory {
        key: k_s5_c,
        live_value: None,
        changes: vec![],
    });
    assert!(
        verify_shard_temporal_sweep(&wrong_shard, &roots, &summaries, &all_singletons).is_err(),
        "wrong shard nibble account MUST fail sweep"
    );

    // 2e. Orphan storage write for absent account -> REJECTED!
    let mut orphan_stor = good_s0.clone();
    orphan_stor.storages.insert(
        key_in_shard(0x0, 9),
        vec![ReverseDiffKeyHistory {
            key: slot_x,
            live_value: Some(rlp_u256(42)),
            changes: vec![(2, None)],
        }],
    );
    assert!(
        verify_shard_temporal_sweep(&orphan_stor, &roots, &summaries, &all_singletons).is_err(),
        "orphan storage write MUST fail sweep"
    );

    // 2f. Forged MERKLE_BLOCK_ROOT summary not matching canonical header.state_root -> REJECTED!
    let mut forged_roots = roots.clone();
    forged_roots.insert(3, H256::from_low_u64_be(0xdeadbeef));
    assert!(
        verify_shard_temporal_sweep(&good_s0, &forged_roots, &summaries, &all_singletons).is_err(),
        "forged state_root / summary mismatch MUST fail sweep"
    );

    // 2g. Corrupt ShardPromotionState (bit set without digest) -> REJECTED on load!
    let corrupt_dir = TempDir::new().expect("corrupt dir");
    let mut corrupt_state = ShardPromotionState::new(5, H256::zero(), H256::zero());
    corrupt_state.verified_shards_mask = 0x0001;
    corrupt_state
        .save_atomic(corrupt_dir.path())
        .expect("write corrupt");
    assert!(
        ShardPromotionState::load_if_present(corrupt_dir.path()).is_err(),
        "corrupt shard promotion mask without digest MUST fail closed"
    );
}

// ---------------------------------------------------------------------------
// Pillar 3a: Key-Grouped Columnar Wire Codec Round-Trip + Tamper Rejection
// ---------------------------------------------------------------------------

#[test]
fn hypersync_pillar3a_columnar_wire_codec_roundtrip_and_tamper_resistance() {
    let k1 = key_in_shard(0x3, 1);
    let k2 = key_in_shard(0x3, 2);
    let s1 = H256::from_low_u64_be(10);
    let s2 = H256::from_low_u64_be(20);

    let mut storages = BTreeMap::new();
    storages.insert(
        k1,
        vec![
            ReverseDiffKeyHistory {
                key: s1,
                live_value: Some(rlp_u256(500)),
                changes: vec![
                    (10, None),
                    (25, Some(rlp_u256(100))),
                    (1000, Some(rlp_u256(250))),
                ],
            },
            ReverseDiffKeyHistory {
                key: s2,
                live_value: None,
                changes: vec![(50, Some(rlp_u256(77)))],
            },
        ],
    );

    let history = ShardReverseHistory {
        shard: 0x3,
        start_block: 0,
        end_block: 2000,
        accounts: vec![
            ReverseDiffKeyHistory {
                key: k1,
                live_value: Some(vec![1, 2, 3, 4]),
                changes: vec![
                    (10, None),
                    (25, Some(vec![1, 2])),
                    (1000, Some(vec![1, 2, 3])),
                ],
            },
            ReverseDiffKeyHistory {
                key: k2,
                live_value: Some(vec![9, 8, 7]),
                changes: vec![(15, None)],
            },
        ],
        storages,
    };

    for codec in [ColumnarCompression::None, ColumnarCompression::Snappy] {
        let (wire, enc_stats) = encode_shard_columnar(&history, codec).expect("encode");
        let (decoded, dec_stats) = decode_shard_columnar(&wire).expect("decode");
        assert_eq!(enc_stats, dec_stats);
        assert_eq!(decoded.shard, history.shard);
        assert_eq!(decoded.accounts, history.accounts);
        assert_eq!(decoded.storages, history.storages);

        let (acct_kv, stor_kv) = emit_sorted_archive_kv_entries(&decoded).expect("emit kv");
        assert_eq!(acct_kv.len(), 4);
        assert_eq!(stor_kv.len(), 4);
        assert!(acct_kv.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(stor_kv.windows(2).all(|w| w[0].0 < w[1].0));

        let mut flipped = wire.clone();
        flipped[40] ^= 0x01;
        assert!(decode_shard_columnar(&flipped).is_err());

        assert!(decode_shard_columnar(&wire[..wire.len() - 5]).is_err());

        let mut trailing = wire.clone();
        trailing.push(0x00);
        assert!(decode_shard_columnar(&trailing).is_err());
    }
}

// ---------------------------------------------------------------------------
// Pillar 3b: Zero-Wire Compact Local Transaction Locator (14 B/tx + 72-bit Collision Defense)
// ---------------------------------------------------------------------------

#[test]
fn hypersync_pillar3b_compact_tx_locator_and_72bit_collision_defense() {
    let tmp = TempDir::new().expect("tempdir");
    let mut builder = CompactTxLocatorBuilder::new();
    let mut truth: HashMap<(BlockNumber, u16), H256> = HashMap::new();

    for i in 0..2000u64 {
        let tx_hash = keccak(i.to_be_bytes());
        let blk = 1 + (i / 10);
        let idx = (i % 10) as u16;
        builder
            .insert(tx_hash, blk, usize::from(idx))
            .expect("insert");
        truth.insert((blk, idx), tx_hash);
    }

    // Adversarial: inject TWO distinct 32-byte tx hashes sharing the EXACT same 72-bit prefix!
    let mut h_a = [0u8; 32];
    h_a[0..9].copy_from_slice(&[0xab, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
    h_a[31] = 0x11;
    let mut h_b = h_a;
    h_b[31] = 0x22;
    let tx_a = H256::from(h_a);
    let tx_b = H256::from(h_b);
    builder.insert(tx_a, 300, 3).expect("insert tx_a");
    builder.insert(tx_b, 301, 7).expect("insert tx_b");
    truth.insert((300, 3), tx_a);
    truth.insert((301, 7), tx_b);

    let manifest = builder.finish(tmp.path()).expect("finish locator");
    assert_eq!(manifest.total_transactions, 2002);

    let locator = CompactTxLocator::open(tmp.path(), true).expect("open verified");

    let cands = locator.lookup_candidates(tx_b).expect("lookup candidates");
    assert_eq!(cands.len(), 2);

    let found_a = locator
        .locate_verified(tx_a, |b, i| Ok(truth.get(&(b, i)).copied()))
        .expect("locate tx_a")
        .expect("tx_a found");
    assert_eq!((found_a.block_number, found_a.tx_index), (300, 3));

    let found_b = locator
        .locate_verified(tx_b, |b, i| Ok(truth.get(&(b, i)).copied()))
        .expect("locate tx_b")
        .expect("tx_b found");
    assert_eq!((found_b.block_number, found_b.tx_index), (301, 7));

    let mut h_c = h_a;
    h_c[31] = 0x33;
    assert!(
        locator
            .locate_verified(H256::from(h_c), |b, i| Ok(truth.get(&(b, i)).copied()))
            .expect("locate tx_c")
            .is_none()
    );

    let bucket_path = tmp.path().join("bucket_ab.txl");
    let mut raw = std::fs::read(&bucket_path).expect("read bucket");
    raw[10] ^= 0xff;
    std::fs::write(&bucket_path, &raw).expect("corrupt bucket");
    assert!(
        CompactTxLocator::open(tmp.path(), true).is_err(),
        "tampered tx locator bucket MUST fail SHA-256 verification"
    );
}

// ---------------------------------------------------------------------------
// Pillar 4: Reverse-Time Materializer + 5-Level QoS Scheduler + Byzantine Mirror Quarantine
// ---------------------------------------------------------------------------

#[test]
fn hypersync_pillar4_reverse_time_qos_scheduler_and_byzantine_mirror_pool() {
    let mut forks = BTreeMap::new();
    forks.insert("genesis".into(), 0);
    forks.insert("homestead".into(), 1_150_000);
    forks.insert("merge".into(), 15_537_394);
    forks.insert("shanghai".into(), 17_034_870);
    forks.insert("cancun".into(), 19_426_587);
    forks.insert("pectra".into(), 22_431_084);
    forks.insert("prague".into(), 22_431_084);
    forks.insert("osaka".into(), 23_935_694);
    forks.insert("fusaka".into(), 23_935_694);

    let bh = H256::from_low_u64_be(1);
    let sr = H256::from_low_u64_be(2);

    let manifest = SnapshotManifest {
        schema_version: 1,
        network: "mainnet".into(),
        chain_id: Some(1),
        genesis_hash: None,
        updated_at: Some("2026-12-21T00:00:00Z".into()),
        forks,
        chain_history_segments: vec![],
        tx_locator: None,
        bootstraps: vec![SnapshotBootstrapEntry {
            key: "bootstraps/bootstrap-mainnet-00000000-26675588.tar.zst".into(),
            sha256: "00".repeat(32),
            size_bytes: 1024,
            from_block: 0,
            to_block: 26_675_588,
            block_hash: bh,
            state_root: sr,
            compression: "zstd".into(),
            published_at: None,
        }],
        state_snapshots: vec![
            SnapshotFileEntry {
                key: "state/state-v6-26675588-ethrexdb.dat.zst".into(),
                sha256: "11".repeat(32),
                size_bytes: 1024,
                to_block: 26_675_588,
                block_hash: bh,
                state_root: sr,
                compression: "zstd".into(),
                published_at: None,
            },
            SnapshotFileEntry {
                key: "state/state-v6-26675588-ethrexdb-code.tar.zst".into(),
                sha256: "22".repeat(32),
                size_bytes: 1024,
                to_block: 26_675_588,
                block_hash: bh,
                state_root: sr,
                compression: "zstd".into(),
                published_at: None,
            },
        ],
        archive_segments: vec![
            SnapshotArchiveSegment {
                key: "archive/seg0.tar.zst".into(),
                sha256: "33".repeat(32),
                size_bytes: 1024,
                from_block: 0,
                to_block: 15_537_393,
                start_hash: None,
                start_state_root: None,
                block_hash: bh,
                state_root: sr,
                mode: "sparse".into(),
                trie_stride: 4096,
                compression: "zstd".into(),
                published_at: None,
            },
            SnapshotArchiveSegment {
                key: "archive/seg2.tar.zst".into(),
                sha256: "44".repeat(32),
                size_bytes: 1024,
                from_block: 23_928_888,
                to_block: 26_675_588,
                start_hash: None,
                start_state_root: None,
                block_hash: bh,
                state_root: sr,
                mode: "sparse".into(),
                trie_stride: 4096,
                compression: "zstd".into(),
                published_at: None,
            },
            SnapshotArchiveSegment {
                key: "archive/seg1.tar.zst".into(),
                sha256: "55".repeat(32),
                size_bytes: 1024,
                from_block: 15_537_394,
                to_block: 23_928_887,
                start_hash: None,
                start_state_root: None,
                block_hash: bh,
                state_root: sr,
                mode: "sparse".into(),
                trie_stride: 4096,
                compression: "zstd".into(),
                published_at: None,
            },
        ],
        checkpoints: vec![],
    };

    let remote_plan =
        plan_reverse_time_materialization(&manifest, ArchiveHistoryProfile::Remote, 0)
            .expect("remote plan");
    assert_eq!(remote_plan.len(), 1);
    assert_eq!(remote_plan[0].0, QosClass::InteractiveRpcWitness);

    let pre_promoted = 0x000f_u16;
    let full_plan = plan_reverse_time_materialization(
        &manifest,
        ArchiveHistoryProfile::FullLocal,
        pre_promoted,
    )
    .expect("full plan");

    // Verify MaterializeChainHistory windows are strictly reverse-time, non-overlapping,
    // deduplicated across fork aliases, and contiguously cover 0..=26_675_588 with no duplicate
    // genesis/pre-merge entry.
    let chain_windows: Vec<(u64, u64)> = full_plan
        .iter()
        .filter_map(|(_, _, w)| match w {
            MaterializationWork::MaterializeChainHistory {
                from_block,
                to_block,
                ..
            } => Some((*from_block, *to_block)),
            _ => None,
        })
        .collect();
    assert!(!chain_windows.is_empty());
    assert_eq!(chain_windows.first().unwrap().1, 26_675_588);
    assert_eq!(chain_windows.last().unwrap().0, 0);
    for pair in chain_windows.windows(2) {
        assert_eq!(
            pair[0].0,
            pair[1].1 + 1,
            "chain history windows must be contiguous and non-overlapping: {pair:?}"
        );
    }
    let shard_tasks: Vec<u8> = full_plan
        .iter()
        .filter_map(|(_, _, w)| match w {
            MaterializationWork::PromoteHistoryShard { shard, .. } => Some(*shard),
            _ => None,
        })
        .collect();
    assert_eq!(shard_tasks.len(), 12);
    assert!(shard_tasks.iter().all(|&s| s >= 4));

    let mut sched = QosScheduler::new(QosConfig {
        max_total_inflight: 2,
        per_class_limit: [2, 2, 2, 2, 1],
    });
    for (qos, blk, work) in full_plan {
        sched.enqueue(qos, blk, work);
    }
    let t1 = sched.pop_next().expect("t1");
    assert_eq!(t1.qos, QosClass::InteractiveRpcWitness);
    let t2 = sched.pop_next().expect("t2");
    assert_eq!(t2.qos, QosClass::HotRecentForks);
    assert!(sched.pop_next().is_none());
    sched.enqueue(
        QosClass::LiveConsensus,
        26_675_589,
        MaterializationWork::VerifyAndSeed {
            label: "live-tip".into(),
            from_block: 26_675_589,
            to_block: 26_675_589,
        },
    );
    let live = sched.pop_next().expect("LiveConsensus MUST preempt");
    assert_eq!(live.qos, QosClass::LiveConsensus);

    let mut pool = AdaptiveMirrorPool::new();
    let now = Instant::now();
    pool.add_mirror(
        "r2-fast",
        TransportEndpoint::HttpRange {
            base_url: "https://snapshots.ethrex.io".into(),
        },
    );
    pool.add_mirror(
        "bt-swarm",
        TransportEndpoint::BitTorrentV2WebSeed {
            infohash_v2: H256::from_low_u64_be(0xbe52),
            piece_length: 4 * 1024 * 1024,
            web_seeds: vec!["https://seed1.ethrex.io".into()],
            trackers: vec!["https://tracker.ethrex.io/announce".into()],
        },
    );
    pool.add_mirror(
        "iroh-peer",
        TransportEndpoint::IrohBlob {
            blake3_hash: H256::from_low_u64_be(0x1204),
            relay_urls: vec!["https://relay.iroh.network".into()],
            peer_ids: vec!["node-1".into()],
        },
    );

    pool.record_success("r2-fast", 100_000_000, Duration::from_secs(1));
    pool.record_success("bt-swarm", 6_250_000, Duration::from_secs(1));
    assert_eq!(pool.select_best(now).expect("best").0, "r2-fast");

    pool.record_transient_failure("r2-fast", now);
    assert_ne!(pool.select_best(now).expect("failover").0, "r2-fast");
    assert_eq!(
        pool.select_best(now + Duration::from_secs(5))
            .expect("recovered")
            .0,
        "r2-fast"
    );

    pool.quarantine_byzantine("r2-fast");
    assert!(pool.is_quarantined("r2-fast"));
    assert_ne!(
        pool.select_best(now + Duration::from_secs(3600))
            .expect("never pick quarantined")
            .0,
        "r2-fast"
    );
}
