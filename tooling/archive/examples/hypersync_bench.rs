//! End-to-end release benchmark suite covering all four Ethrex HyperSync pillars:
//!   1. Verified Remote Historical Witness (`verify_historical_witness`, cache, Byzantine failover)
//!   2. 16-Shard Bottom-Up Temporal Merkle Sweep (1T / 4T / 8T / 16T parallel scaling + promotion)
//!   3. `ETHXCOL1` Columnar Wire Codec (None vs Snappy vs Layout-2 KV) & `CompactTxLocator`
//!   4. 5-Level `QosScheduler` preemption & `AdaptiveMirrorPool` failover/quarantine
//!
//! Run in release mode:
//!   cargo run --release -p ethrex-archive --example hypersync_bench -- [tx_locator_dir]

use std::{
    collections::BTreeMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use ethrex_archive::{
    RocksDbArchiveStore,
    hypersync::{
        ShardPromotionState,
        columnar::{
            ColumnarCompression, decode_shard_columnar, emit_sorted_archive_kv_entries,
            encode_shard_columnar,
        },
        scheduler::{
            AdaptiveMirrorPool, MaterializationWork, QosClass, QosConfig, QosScheduler,
            TransportEndpoint,
        },
        temporal_sweep::{
            ReverseDiffKeyHistory, ShardReverseHistory, compute_shard_subtree,
            compute_storage_root, compute_summary_state_root, verify_shard_temporal_sweep,
        },
        tx_locator::{CompactTxLocator, CompactTxLocatorBuilder},
        witness::{
            FailoverWitnessProvider, HistoricalWitnessRequest, HistoricalWitnessResponse,
            LocalStoreWitnessProvider, RemoteVerifiedHistoricalStateView, VerifiedWitnessCache,
            WitnessProvider, verify_historical_witness,
        },
    },
    native_merkle::{HistoricalRootSummary, HistoricalSubtree},
};
use ethrex_blockchain::{Blockchain, BlockchainOptions, BlockchainType};
use ethrex_common::{
    Address, H256, U256,
    constants::EMPTY_KECCACK_HASH,
    types::{
        AccountState, Block, BlockBody, BlockHeader, ChainConfig, Genesis, GenesisAccount,
        LegacyTransaction, Transaction, TxKind, calculate_base_fee_per_gas,
    },
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{EngineType, Store, StoreConfig, error::StoreError};
use ethrex_trie::EMPTY_TRIE_HASH;
use ethrex_vm::Evm;
use rayon::prelude::*;
use secp256k1::{Message, SECP256K1, SecretKey};
use tempfile::TempDir;

const SENDER_SK: [u8; 32] = [0x42; 32];

fn sender_address() -> Address {
    let sk = SecretKey::from_slice(&SENDER_SK).expect("valid sk");
    let pk = sk.public_key(SECP256K1);
    let uncompressed = pk.serialize_uncompressed();
    let hash = keccak(&uncompressed[1..]);
    Address::from_slice(&hash.as_bytes()[12..])
}

fn sign_legacy_tx(nonce: u64, to: Address, value: U256, data: Bytes) -> Transaction {
    let mut tx = LegacyTransaction {
        gas: 100_000,
        gas_price: U256::from(10_000_000_000u64),
        nonce,
        to: TxKind::Call(to),
        value,
        data,
        ..Default::default()
    };
    let sk = SecretKey::from_slice(&SENDER_SK).expect("valid sk");
    let payload = tx.encode_payload_to_vec();
    let hash = keccak(&payload);
    let msg = Message::from_digest_slice(hash.as_bytes()).expect("digest");
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &sk)
        .serialize_compact();
    tx.r = U256::from_big_endian(&sig[..32]);
    tx.s = U256::from_big_endian(&sig[32..64]);
    tx.v = U256::from(rec_id.to_i32() as u64 + 27);
    Transaction::LegacyTransaction(tx)
}

fn build_executed_block(
    store: &Store,
    parent: &BlockHeader,
    txs: Vec<Transaction>,
    coinbase: Address,
) -> Block {
    let number = parent.number + 1;
    let base_fee = calculate_base_fee_per_gas(
        parent.gas_limit,
        parent.gas_limit,
        parent.gas_used,
        parent.base_fee_per_gas.unwrap_or(1_000_000_000),
    );
    let header = BlockHeader {
        parent_hash: parent.hash(),
        coinbase,
        number,
        gas_limit: parent.gas_limit,
        timestamp: parent.timestamp + 12,
        base_fee_per_gas: base_fee,
        excess_blob_gas: Some(0),
        blob_gas_used: Some(0),
        parent_beacon_block_root: Some(H256::zero()),
        ..Default::default()
    };
    let mut block = Block {
        header,
        body: BlockBody {
            transactions: txs,
            ..Default::default()
        },
    };
    let mut vm_db =
        ethrex_blockchain::vm::StoreVmDatabase::new(store.clone(), parent.clone()).expect("vm db");
    let mut evm = Evm::new_for_l1(vm_db.clone(), &NativeCrypto);
    let result = evm.execute_block(&block).expect("execute_block");
    let account_updates = evm.get_state_transitions().expect("state transitions");
    let receipts_root = ethrex_common::types::compute_receipts_root(&result.receipts);
    let txs_root = ethrex_common::types::compute_transactions_root(&block.body.transactions);
    let gas_used = result
        .receipts
        .last()
        .map(|r| r.cumulative_gas_used)
        .unwrap_or(0);
    let state_root = store
        .apply_account_updates_from_trie_batch(parent.state_root, &account_updates)
        .expect("state_root")
        .expect("some state_root")
        .state_root;
    block.header.state_root = state_root;
    block.header.receipts_root = receipts_root;
    block.header.transactions_root = txs_root;
    block.header.gas_used = gas_used;
    let _ = &mut vm_db;
    block
}

struct ByzantineTamperProvider {
    honest: Arc<dyn WitnessProvider>,
}

impl WitnessProvider for ByzantineTamperProvider {
    fn provider_id(&self) -> &str {
        "byzantine-primary"
    }

    fn fetch_witness(
        &self,
        req: &HistoricalWitnessRequest,
    ) -> Result<HistoricalWitnessResponse, StoreError> {
        let mut resp = self.honest.fetch_witness(req)?;
        if let Some(first) = resp.account_proof.first_mut()
            && let Some(b) = first.first_mut()
        {
            *b ^= 0xff;
        }
        Ok(resp)
    }
}

async fn bench_pillar1_witnesses() {
    println!(
        "=== PILLAR 1: Instant Virtual Archive (Verified Witness + Cache + Byzantine Failover) ==="
    );
    let tmp = TempDir::new().expect("tempdir");
    let sender = sender_address();
    let contract = Address::from_low_u64_be(0xc0de);
    let coinbase = Address::from_low_u64_be(0xface);
    // SSTORE slot0 = calldataload(0)
    let bytecode = Bytes::from_static(&[0x60, 0x00, 0x35, 0x60, 0x00, 0x55, 0x00]);
    let slot0 = H256::zero();

    let mut alloc = BTreeMap::new();
    alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u128.pow(21)),
            ..Default::default()
        },
    );
    alloc.insert(
        contract,
        GenesisAccount {
            balance: U256::zero(),
            code: bytecode.clone(),
            ..Default::default()
        },
    );
    let genesis = Genesis {
        config: ChainConfig {
            chain_id: 1,
            homestead_block: Some(0),
            tangerine_whistle_block: Some(0),
            spurious_dragon_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            merge_netsplit_block: Some(0),
            shanghai_time: Some(0),
            cancun_time: Some(0),
            terminal_total_difficulty: Some(0),
            terminal_total_difficulty_passed: true,
            ..Default::default()
        },
        gas_limit: 30_000_000,
        alloc,
        ..Default::default()
    };

    let archive = Arc::new(
        RocksDbArchiveStore::open_sparse(&tmp.path().join("archive"), 4096)
            .expect("open sparse archive"),
    );
    let mut store = Store::new_with_config(
        &tmp.path().join("db"),
        EngineType::EthrexDbHybrid,
        StoreConfig {
            archive: Some(archive),
            ..Default::default()
        },
    )
    .expect("open store");
    store.add_initial_state(genesis).await.expect("init");
    let blockchain = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            r#type: BlockchainType::L1,
            ..Default::default()
        },
    );

    let mut parent = store.get_block_header(0).expect("hdr0").expect("hdr0 some");
    let mut roots = vec![(0u64, parent.state_root)];
    for blk in 1..=8u64 {
        let calldata = U256::from(1000 + blk * 77).to_big_endian();
        let tx = sign_legacy_tx(
            blk - 1,
            contract,
            U256::from(1u64),
            Bytes::copy_from_slice(&calldata),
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
        .expect("ckpt");

    let honest: Arc<dyn WitnessProvider> = Arc::new(LocalStoreWitnessProvider::new(store.clone()));
    let (blk, root) = roots[5];
    let req = HistoricalWitnessRequest {
        block_number: blk,
        state_root: root,
        address: contract,
        storage_keys: vec![slot0],
        include_code: true,
    };
    let witness = honest.fetch_witness(&req).expect("fetch");

    // Pure client-side cryptographic verification latency (MPT account + storage + Keccak(code))
    let iters = 5_000u32;
    let t0 = Instant::now();
    for _ in 0..iters {
        let verified = verify_historical_witness(&req, &witness).expect("verify");
        assert_eq!(
            verified.storage_values.get(&slot0),
            Some(&U256::from(1000 + blk * 77))
        );
    }
    let dt_verify = t0.elapsed();
    let us_per_verify = dt_verify.as_secs_f64() * 1e6 / f64::from(iters);

    // Byzantine failover latency (tampered primary rejected -> honest secondary verified)
    let byzantine: Arc<dyn WitnessProvider> = Arc::new(ByzantineTamperProvider {
        honest: honest.clone(),
    });
    let failover =
        Arc::new(FailoverWitnessProvider::new(vec![byzantine, honest.clone()]).expect("failover"));
    let cache = Arc::new(VerifiedWitnessCache::new(1024));
    let t1 = Instant::now();
    let failover_iters = 200u32;
    for _ in 0..failover_iters {
        let v = failover.fetch_verified(&req).expect("failover verified");
        assert_eq!(
            v.storage_values.get(&slot0),
            Some(&U256::from(1000 + blk * 77))
        );
    }
    let us_per_failover = t1.elapsed().as_secs_f64() * 1e6 / f64::from(failover_iters);

    // Warm VerifiedWitnessCache hit latency
    let remote_view = RemoteVerifiedHistoricalStateView::new(blk, root, failover, cache);
    let _ = remote_view.storage_at(contract, slot0).expect("warm");
    let cache_iters = 200_000u32;
    let t2 = Instant::now();
    for _ in 0..cache_iters {
        let val = remote_view
            .storage_at(contract, slot0)
            .expect("cached")
            .expect("some");
        assert_eq!(val, U256::from(1000 + blk * 77));
    }
    let ns_per_cache_hit = t2.elapsed().as_secs_f64() * 1e9 / f64::from(cache_iters);

    println!(
        "  verify_historical_witness (MPT acct+slot+Keccak): {:.2} us/proof ({:.0} proofs/s)",
        us_per_verify,
        1e6 / us_per_verify
    );
    println!(
        "  Byzantine tamper reject + failover to honest:     {:.2} us/req ({:.0} req/s)",
        us_per_failover,
        1e6 / us_per_failover
    );
    println!(
        "  VerifiedWitnessCache warm hit:                    {:.1} ns/op ({:.2} M ops/s)",
        ns_per_cache_hit,
        1e3 / ns_per_cache_hit
    );
}

fn synthetic_shard_key(shard: u8, id: u32) -> H256 {
    let mut raw = [0u8; 32];
    raw[0..4].copy_from_slice(&id.to_be_bytes());
    raw[4] = shard;
    let mut h = keccak(&raw);
    let mut b = h.to_fixed_bytes();
    b[0] = (shard << 4) | (b[0] & 0x0f);
    h = H256::from(b);
    h
}

fn build_16_shard_synthetic_history(
    accts_per_shard: usize,
    blocks: u64,
) -> (
    Vec<ShardReverseHistory>,
    BTreeMap<u64, H256>,
    BTreeMap<u64, HistoricalRootSummary>,
) {
    let mut shard_accounts_state: Vec<BTreeMap<H256, AccountState>> =
        (0..16).map(|_| BTreeMap::new()).collect();
    let mut shard_storages_state: Vec<BTreeMap<H256, BTreeMap<H256, Vec<u8>>>> =
        (0..16).map(|_| BTreeMap::new()).collect();
    let mut acct_changes: Vec<BTreeMap<H256, Vec<(u64, Option<Vec<u8>>)>>> =
        (0..16).map(|_| BTreeMap::new()).collect();
    let mut slot_changes: Vec<BTreeMap<H256, BTreeMap<H256, Vec<(u64, Option<Vec<u8>>)>>>> =
        (0..16).map(|_| BTreeMap::new()).collect();

    // Initialize genesis (block 0) across all 16 shards.
    let mut shard_keys: Vec<Vec<H256>> = Vec::with_capacity(16);
    for shard in 0..16u8 {
        let mut keys = Vec::with_capacity(accts_per_shard);
        for i in 0..accts_per_shard {
            let k = synthetic_shard_key(shard, i as u32);
            keys.push(k);
            let mut sroot = EMPTY_TRIE_HASH;
            if i < 4 {
                let slot_k = keccak(&(i as u64).to_be_bytes());
                let val_rlp = U256::from(i as u64 + 1).encode_to_vec();
                let mut smap = BTreeMap::new();
                smap.insert(slot_k, val_rlp);
                sroot = compute_storage_root(&smap).expect("sroot");
                shard_storages_state[usize::from(shard)].insert(k, smap);
            }
            let acct = AccountState {
                nonce: 1,
                balance: U256::from(1_000_000u64 + i as u64),
                storage_root: sroot,
                code_hash: *EMPTY_KECCACK_HASH,
            };
            shard_accounts_state[usize::from(shard)].insert(k, acct);
        }
        shard_keys.push(keys);
    }

    let mut expected_roots = BTreeMap::new();
    let mut summaries = BTreeMap::new();

    // Block 0 commitment
    let compute_block_summary = |states: &[BTreeMap<H256, AccountState>]| {
        let mut children: [HistoricalSubtree; 16] =
            std::array::from_fn(|_| HistoricalSubtree::Empty);
        for s in 0..16usize {
            let rlp_map: BTreeMap<H256, Vec<u8>> = states[s]
                .iter()
                .map(|(&k, a)| (k, a.encode_to_vec()))
                .collect();
            children[s] = compute_shard_subtree(s as u8, &rlp_map).expect("subtree");
        }
        let summary = HistoricalRootSummary::Branch16(Box::new(children));
        let root = compute_summary_state_root(&summary, &mut |k| {
            let s = usize::from(k.as_bytes()[0] >> 4);
            states[s]
                .get(&k)
                .map(|a| a.encode_to_vec())
                .ok_or_else(|| StoreError::Custom("missing singleton".into()))
        })
        .expect("root");
        (root, summary)
    };

    let (r0, s0) = compute_block_summary(&shard_accounts_state);
    expected_roots.insert(0, r0);
    summaries.insert(0, s0);

    // Mutate 4 accounts + 1 storage slot per shard per block.
    for blk in 1..=blocks {
        for shard in 0..16usize {
            for j in 0..4usize {
                let idx = ((blk as usize * 7) + j) % accts_per_shard;
                let k = shard_keys[shard][idx];
                let prev = shard_accounts_state[shard].get(&k).expect("exists").clone();
                acct_changes[shard]
                    .entry(k)
                    .or_default()
                    .push((blk, Some(prev.encode_to_vec())));
                let mut next = prev;
                next.nonce += 1;
                next.balance += U256::from(100u64);
                if j == 0 && idx < 4 {
                    let slot_k = keccak(&(idx as u64).to_be_bytes());
                    let smap = shard_storages_state[shard].entry(k).or_default();
                    let prev_slot = smap.get(&slot_k).cloned();
                    slot_changes[shard]
                        .entry(k)
                        .or_default()
                        .entry(slot_k)
                        .or_default()
                        .push((blk, prev_slot));
                    smap.insert(slot_k, U256::from(blk * 1000 + idx as u64).encode_to_vec());
                    next.storage_root = compute_storage_root(smap).expect("sroot");
                }
                shard_accounts_state[shard].insert(k, next);
            }
        }
        let (r, s) = compute_block_summary(&shard_accounts_state);
        expected_roots.insert(blk, r);
        summaries.insert(blk, s);
    }

    let mut histories = Vec::with_capacity(16);
    for shard in 0..16usize {
        let mut accounts = Vec::with_capacity(accts_per_shard);
        for (&k, acct) in &shard_accounts_state[shard] {
            let changes = acct_changes[shard].remove(&k).unwrap_or_default();
            accounts.push(ReverseDiffKeyHistory {
                key: k,
                live_value: Some(acct.encode_to_vec()),
                changes,
            });
        }
        let mut storages = BTreeMap::new();
        for (&acct_k, smap) in &shard_storages_state[shard] {
            let mut slot_hists = Vec::new();
            let mut sc = slot_changes[shard].remove(&acct_k).unwrap_or_default();
            for (&slot_k, val) in smap {
                let changes = sc.remove(&slot_k).unwrap_or_default();
                slot_hists.push(ReverseDiffKeyHistory {
                    key: slot_k,
                    live_value: Some(val.clone()),
                    changes,
                });
            }
            storages.insert(acct_k, slot_hists);
        }
        histories.push(ShardReverseHistory {
            shard: shard as u8,
            start_block: 0,
            end_block: blocks,
            accounts,
            storages,
        });
    }

    (histories, expected_roots, summaries)
}

fn bench_pillar2_temporal_sweep() {
    println!("\n=== PILLAR 2: 16-Shard Bottom-Up Temporal Merkle Sweep (Parallel Scaling) ===");
    let accts_per_shard = 64usize; // 1,024 accounts total across 16 shards
    let blocks = 128u64;
    let t_gen = Instant::now();
    let (histories, expected_roots, summaries) =
        build_16_shard_synthetic_history(accts_per_shard, blocks);
    let empty_ext: BTreeMap<u64, BTreeMap<H256, Vec<u8>>> = BTreeMap::new();
    println!(
        "  Fixture: 16 shards x {} accts ({} total), {} blocks (setup {:.1} ms)",
        accts_per_shard,
        accts_per_shard * 16,
        blocks + 1,
        t_gen.elapsed().as_secs_f64() * 1e3
    );

    let mut base_ms = 0.0f64;
    for threads in [1usize, 4, 8, 16] {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("rayon pool");
        let t0 = Instant::now();
        let reports: Vec<_> = pool.install(|| {
            histories
                .par_iter()
                .map(|h| {
                    verify_shard_temporal_sweep(h, &expected_roots, &summaries, &empty_ext)
                        .expect("sweep ok")
                })
                .collect()
        });
        let dt_ms = t0.elapsed().as_secs_f64() * 1e3;
        if threads == 1 {
            base_ms = dt_ms;
        }
        let total_blks: u64 = reports.iter().map(|r| r.blocks_verified).sum();
        let total_accts: u64 = reports.iter().map(|r| r.accounts_checked).sum();
        let total_slots: u64 = reports.iter().map(|r| r.storage_slots_checked).sum();
        println!(
            "  threads={:>2}: {:>7.2} ms | speedup={:>4.2}x | {:>8.0} shard-blk/s | {:>9.0} acct-checks/s | slots={}",
            threads,
            dt_ms,
            base_ms / dt_ms,
            total_blks as f64 / (dt_ms / 1e3),
            total_accts as f64 / (dt_ms / 1e3),
            total_slots
        );
    }

    // Atomic ShardPromotionState persistence latency
    let tmp = TempDir::new().expect("tmp");
    let mut state = ShardPromotionState::new(blocks, expected_roots[&blocks]);
    let t_prom = Instant::now();
    for s in 0..16u8 {
        state
            .promote_shard_atomic(tmp.path(), s, H256::from_low_u64_be(u64::from(s) + 1))
            .expect("promote");
    }
    let prom_ms = t_prom.elapsed().as_secs_f64() * 1e3;
    let reloaded = ShardPromotionState::load_if_present(tmp.path())
        .expect("reload")
        .expect("some");
    assert_eq!(reloaded.verified_shards_mask, 0xffff);
    println!(
        "  ShardPromotionState (16 atomic fsync writes + reload): {:.2} ms ({:.2} ms/shard)",
        prom_ms,
        prom_ms / 16.0
    );
}

fn bench_pillar3a_columnar() {
    println!("\n=== PILLAR 3A: ETHXCOL1 Columnar Wire Codec (None vs Snappy vs Layout-2 KV) ===");
    let num_accts = 25_000usize;
    let diffs_per_acct = 10u64; // 250,000 reverse-diff entries
    let mut accounts = Vec::with_capacity(num_accts);
    for i in 0..num_accts {
        let k = synthetic_shard_key(0, i as u32);
        let live = AccountState {
            nonce: diffs_per_acct + 1,
            balance: U256::from(10u64.pow(15) + i as u64 * 1000),
            storage_root: EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCACK_HASH,
        }
        .encode_to_vec();
        let mut changes = Vec::with_capacity(diffs_per_acct as usize);
        for d in 0..diffs_per_acct {
            let blk = 20_000_000 + d * 17 + (i as u64 % 5);
            let pre = AccountState {
                nonce: d + 1,
                balance: U256::from(10u64.pow(15) + i as u64 * 1000 - (diffs_per_acct - d) * 10),
                storage_root: EMPTY_TRIE_HASH,
                code_hash: *EMPTY_KECCACK_HASH,
            }
            .encode_to_vec();
            changes.push((blk, Some(pre)));
        }
        accounts.push(ReverseDiffKeyHistory {
            key: k,
            live_value: Some(live),
            changes,
        });
    }
    let history = ShardReverseHistory {
        shard: 0,
        start_block: 0,
        end_block: 26_675_588,
        accounts,
        storages: BTreeMap::new(),
    };

    // Baseline Layout-2 KV bytes
    let t_kv = Instant::now();
    let (acct_kv, _) = emit_sorted_archive_kv_entries(&history).expect("emit kv");
    let kv_ms = t_kv.elapsed().as_secs_f64() * 1e3;
    let kv_bytes: u64 = acct_kv
        .iter()
        .map(|(k, v)| (k.len() + v.len()) as u64)
        .sum();
    println!(
        "  Baseline Layout-2 KV ({} diffs): {:.2} MiB ({:.1} B/diff, emit {:.1} ms)",
        acct_kv.len(),
        kv_bytes as f64 / (1024.0 * 1024.0),
        kv_bytes as f64 / acct_kv.len() as f64,
        kv_ms
    );

    for (label, codec) in [
        ("ETHXCOL1 Raw   ", ColumnarCompression::None),
        ("ETHXCOL1 Snappy", ColumnarCompression::Snappy),
    ] {
        let t_enc = Instant::now();
        let (wire, stats) = encode_shard_columnar(&history, codec).expect("encode");
        let enc_s = t_enc.elapsed().as_secs_f64();

        let t_dec = Instant::now();
        let (decoded, dec_stats) = decode_shard_columnar(&wire).expect("decode");
        let dec_s = t_dec.elapsed().as_secs_f64();
        assert_eq!(decoded.accounts.len(), num_accts);
        assert_eq!(dec_stats.diff_entries, stats.diff_entries);

        // Verify 1-bit tamper rejection
        let mut bad = wire.clone();
        let mid = bad.len() / 2;
        bad[mid] ^= 0x01;
        assert!(decode_shard_columnar(&bad).is_err(), "tamper must fail");

        let ratio_vs_kv = kv_bytes as f64 / stats.wire_bytes as f64;
        let enc_mb_s = stats.uncompressed_payload_bytes as f64 / 1e6 / enc_s;
        let dec_mb_s = stats.uncompressed_payload_bytes as f64 / 1e6 / dec_s;
        println!(
            "  {label}: wire={:.2} MiB ({:.1} B/diff, {:.2}x smaller than Layout-2 KV) | enc={:.1} MB/s ({:.0} diffs/s) | dec+SHA256={:.1} MB/s ({:.0} diffs/s)",
            stats.wire_bytes as f64 / (1024.0 * 1024.0),
            stats.wire_bytes as f64 / stats.diff_entries as f64,
            ratio_vs_kv,
            enc_mb_s,
            stats.diff_entries as f64 / enc_s,
            dec_mb_s,
            stats.diff_entries as f64 / dec_s
        );
    }
}

fn bench_pillar3b_tx_locator(real_dir: Option<&Path>) {
    println!("\n=== PILLAR 3B: Zero-Wire Compact TX Locator (14 B/tx, 256-Bucket SHA-256) ===");
    if let Some(dir) = real_dir
        && dir.join("tx_locator_manifest.json").is_file()
    {
        let t_open = Instant::now();
        let loc = CompactTxLocator::open(dir, true).expect("open real mainnet locator");
        let open_ms = t_open.elapsed().as_secs_f64() * 1e3;
        let m = loc.manifest();
        println!(
            "  Real Mainnet locator ({}..={}): {} txs, {} B ({:.2} B/tx), SHA-256 open verify={:.2} ms",
            m.min_block,
            m.max_block,
            m.total_transactions,
            m.total_bytes_on_disk,
            m.total_bytes_on_disk as f64 / m.total_transactions.max(1) as f64,
            open_ms
        );
        // Probe 10,000 random hashes for cold/warm candidate lookup latency
        let probes = 10_000u32;
        let t_q = Instant::now();
        let mut hits = 0usize;
        for i in 0..probes {
            let h = keccak(&i.to_be_bytes());
            hits += loc.locate_candidates(h).expect("locate").len();
        }
        let us_per_q = t_q.elapsed().as_secs_f64() * 1e6 / f64::from(probes);
        println!(
            "  Real Mainnet locator 10,000 probes: {:.2} us/lookup (false_prefix_hits={})",
            us_per_q, hits
        );
    }

    // Synthetic 1,000,000 tx benchmark (scale test -> exact projection to 2.8B Mainnet txs)
    let tmp = TempDir::new().expect("tmp");
    let n_txs = 1_000_000u64;
    let mut hashes = Vec::with_capacity(n_txs as usize);
    for i in 0..n_txs {
        hashes.push(keccak(&i.to_be_bytes()));
    }
    let t_build = Instant::now();
    let mut builder = CompactTxLocatorBuilder::new();
    for (i, &h) in hashes.iter().enumerate() {
        let blk = 20_000_000 + (i as u64 / 200);
        let idx = i % 200;
        builder.insert(h, blk, idx).expect("insert");
    }
    let manifest = builder.finish(tmp.path()).expect("finish");
    let build_s = t_build.elapsed().as_secs_f64();

    let t_open = Instant::now();
    let loc = CompactTxLocator::open(tmp.path(), true).expect("open 1M");
    let open_ms = t_open.elapsed().as_secs_f64() * 1e3;

    let lookups = 20_000usize;
    let t_look = Instant::now();
    for i in 0..lookups {
        let idx = (i * 49) % (n_txs as usize);
        let h = hashes[idx];
        let expected_blk = 20_000_000 + (idx as u64 / 200);
        let expected_idx = (idx % 200) as u16;
        let found = loc
            .locate_verified(h, |blk, tx_i| {
                if blk == expected_blk && tx_i == expected_idx {
                    Ok(Some(h))
                } else {
                    Ok(None)
                }
            })
            .expect("locate_verified")
            .expect("must hit");
        assert_eq!(
            (found.block_number, found.tx_index),
            (expected_blk, expected_idx)
        );
    }
    let us_per_verified = t_look.elapsed().as_secs_f64() * 1e6 / lookups as f64;
    let b_per_tx = manifest.total_bytes_on_disk as f64 / manifest.total_transactions as f64;
    let proj_2_8b_gib = b_per_tx * 2_800_000_000.0 / (1024.0 * 1024.0 * 1024.0);
    println!(
        "  1,000,000-tx build: {:.2}s ({:.0} tx/s) | disk={:.2} MiB ({:.3} B/tx -> {:.2} GiB for 2.8B Mainnet txs vs ~152 GiB legacy)",
        build_s,
        n_txs as f64 / build_s,
        manifest.total_bytes_on_disk as f64 / (1024.0 * 1024.0),
        b_per_tx,
        proj_2_8b_gib
    );
    println!(
        "  1,000,000-tx SHA-256 open verify={:.2} ms | locate_verified (32B checked)={:.2} us/lookup",
        open_ms, us_per_verified
    );
}

fn bench_pillar4_scheduler_and_mirrors() {
    println!("\n=== PILLAR 4: 5-Level QosScheduler Preemption & AdaptiveMirrorPool ===");
    let mut sched = QosScheduler::new(QosConfig {
        max_total_inflight: 4,
        per_class_limit: [4, 4, 4, 4, 2],
    });
    // Saturate global pool with 4 background tasks
    for s in 0..4u8 {
        sched.enqueue(
            QosClass::BackgroundHistoryShards,
            26_675_588,
            MaterializationWork::PromoteHistoryShard {
                shard: s,
                from_block: 0,
                to_block: 26_675_588,
            },
        );
        let _ = sched.pop_next().expect("fill bg");
    }
    // Enqueue 10,000 more background tasks
    for i in 0..10_000u64 {
        sched.enqueue(
            QosClass::BackgroundHistoryShards,
            i,
            MaterializationWork::PromoteHistoryShard {
                shard: (i % 16) as u8,
                from_block: 0,
                to_block: i,
            },
        );
    }
    // Verify LiveConsensus ALWAYS preempts immediately even at 100% background saturation
    let ops = 50_000u64;
    let t0 = Instant::now();
    for i in 0..ops {
        sched.enqueue(
            QosClass::LiveConsensus,
            26_675_589 + i,
            MaterializationWork::VerifyAndSeed {
                label: "tip".into(),
                from_block: 26_675_589 + i,
                to_block: 26_675_589 + i,
            },
        );
        let task = sched.pop_next().expect("LiveConsensus must preempt");
        assert_eq!(task.qos, QosClass::LiveConsensus);
        sched.mark_completed(QosClass::LiveConsensus);
    }
    let ns_preempt = t0.elapsed().as_secs_f64() * 1e9 / ops as f64;

    let mut pool = AdaptiveMirrorPool::new();
    let now = Instant::now();
    pool.add_mirror(
        "r2-weur",
        TransportEndpoint::HttpRange {
            base_url: "https://snapshots.ethrex.xyz".into(),
        },
    );
    pool.add_mirror(
        "bt-v2",
        TransportEndpoint::BitTorrentV2WebSeed {
            infohash_v2: H256::from_low_u64_be(0xbe52),
            piece_length: 4 * 1024 * 1024,
            web_seeds: vec!["https://snapshots.ethrex.xyz".into()],
            trackers: vec!["https://tracker.ethrex.xyz/announce".into()],
        },
    );
    pool.add_mirror(
        "iroh-p2p",
        TransportEndpoint::IrohBlob {
            blake3_hash: H256::from_low_u64_be(0x1204),
            relay_urls: vec!["https://relay.iroh.network".into()],
            peer_ids: vec!["peer-1".into()],
        },
    );
    pool.record_success("r2-weur", 280_000_000, Duration::from_secs(1));
    pool.record_success("bt-v2", 90_000_000, Duration::from_secs(1));
    pool.record_success("iroh-p2p", 120_000_000, Duration::from_secs(1));

    let sel_ops = 200_000u64;
    let t1 = Instant::now();
    for _ in 0..sel_ops {
        let (best, _) = pool.select_best(now).expect("best");
        assert_eq!(best, "r2-weur");
    }
    let ns_select = t1.elapsed().as_secs_f64() * 1e9 / sel_ops as f64;

    pool.quarantine_byzantine("r2-weur");
    assert!(pool.is_quarantined("r2-weur"));
    let (failover_best, _) = pool
        .select_best(now + Duration::from_secs(86_400))
        .expect("failover");
    assert_eq!(failover_best, "iroh-p2p");

    println!(
        "  QosScheduler LiveConsensus preemption under 10k-task saturation: {:.1} ns/op (0 starvation)",
        ns_preempt
    );
    println!(
        "  AdaptiveMirrorPool EWMA selection: {:.1} ns/op | Byzantine quarantine failover -> {}",
        ns_select, failover_best
    );
}

#[tokio::main]
async fn main() {
    let real_tx_dir = std::env::args().nth(1);
    bench_pillar1_witnesses().await;
    bench_pillar2_temporal_sweep();
    bench_pillar3a_columnar();
    bench_pillar3b_tx_locator(real_tx_dir.as_deref().map(Path::new));
    bench_pillar4_scheduler_and_mirrors();
    println!("\nALL 4 HYPERSYNC PILLARS BENCHMARKED — 100% PASS");
}
