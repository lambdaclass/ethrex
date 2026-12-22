#![forbid(unsafe_code)]

//! Adversarial Block-STM speculative parallel execution & BAL whole-block planner
//! equivalence tests proving Optimized Pipeline (`add_block_pipeline` /
//! `add_block_pipeline_bal` + Block-STM `WarmedTxs` + `CommittedOverlay` Bloom
//! filter + `ConflictCircuitBreaker`) ≡ Cold Naive Serial (`add_block`) across:
//! 1. Same-sender nonce chains interleaved across head & tail slices
//! 2. Coinbase-reading txs (`BALANCE(coinbase)` / direct `CALL` to coinbase)
//! 3. `SELFDESTRUCT` (EIP-6780 ephemeral + pre-existing) & reverted tx read-sets
//! 4. EIP-7702 delegation install, call, re-delegation, and revocation conflicts
//! 5. 100%-conflict hostile serial chain verifying Codex 6.3 circuit breaker trips cleanly
//! 6. Deterministic PRNG randomized multi-tx blocks
//! 7. EIP-7928 BAL Whole-Block Planner (`BlockExecutionPlan`) & Amsterdam parallel BAL replay
//! 8. Cross-feature Block-STM speculative reuse + LEVM Compiled BB-IR / TCO 7-fusion parity

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::types::{
    AuthorizationTuple, Block, DEFAULT_BUILDER_GAS_CEIL, EIP7702Transaction, ELASTICITY_MULTIPLIER,
    Genesis, GenesisAccount, Transaction,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{EngineType, Store};
use ethrex_vm::Evm;
use ethrex_vm::backends::VMType;
use ethrex_vm::backends::levm::block_stm::BlockExecutionPlan;
use ethrex_vm::backends::levm::{LEVM, WarmedTxs};
use secp256k1::{Message, SECP256K1};

use ethrex_soundness_parallel_equiv::{
    CREATE_DESTRUCT_ADDR, FEE_RECIPIENT, NESTED_CALLER_ADDR, PREEXISTING_DESTRUCT_ADDR,
    PostBlockSnapshot, STORAGE_RW_ADDR, SWEEP_BENEFICIARY, TRANSIENT_BOX_ADDR, TestAccount,
    build_test_genesis, derive_create_address, encode_nested_call, encode_storage_rw_call,
    encode_u256, snapshot_post_block,
};

const COINBASE_READER_ADDR: Address = Address::repeat_byte(0x77);
const HEAVY_CONFLICT_ADDR: Address = Address::repeat_byte(0x78);

/// Contract that increments `storage[0]` (forcing a sequential conflict chain across callers)
/// and runs 150 32-byte `EXP(2, 1 << 248)` iterations (~275k gas per tx, sub-millisecond in
/// debug builds) so padding-bypass tests can contrast 21k-gas transfers against heavy
/// conflicting contract calls within a 30M gas block.
fn heavy_conflict_code() -> Bytes {
    let mut code = vec![
        0x60, 0x00, // 0x00: PUSH1 0
        0x54, // 0x02: SLOAD
        0x60, 0x01, // 0x03: PUSH1 1
        0x01, // 0x05: ADD
        0x60, 0x00, // 0x06: PUSH1 0
        0x55, // 0x08: SSTORE
        0x60, 0x96, // 0x09: PUSH1 150
        0x5b, // 0x0b: JUMPDEST
        0x7f, // 0x0c: PUSH32 (1 << 248)
        0x01,
    ];
    code.extend_from_slice(&[0x00; 31]);
    code.extend_from_slice(&[
        0x60, 0x02, // 0x2d: PUSH1 2
        0x0a, // 0x2f: EXP (1610 gas for 32-byte exponent)
        0x50, // 0x30: POP
        0x60, 0x01, // 0x31: PUSH1 1
        0x90, // 0x33: SWAP1
        0x03, // 0x34: SUB
        0x80, // 0x35: DUP1
        0x60, 0x0b, // 0x36: PUSH1 0x0b
        0x57, // 0x38: JUMPI
        0x50, // 0x39: POP
        0x00, // 0x3a: STOP
    ]);
    Bytes::from(code)
}

/// Contract that reads `BALANCE(COINBASE)` and writes it into `storage[calldata[0..32]]`,
/// plus emits `LOG1(slot, balance)` so any stale coinbase balance reading diverges BOTH
/// `state_root` AND `receipts_root` / `logs_bloom`.
fn coinbase_reader_code() -> Bytes {
    // COINBASE (0x41), BALANCE (0x31), DUP1 (0x80), PUSH1 0x00, MSTORE (0x52),
    // PUSH1 0x00, CALLDATALOAD (0x35), SSTORE (0x55),
    // PUSH1 0x00, CALLDATALOAD (0x35), PUSH1 0x20, PUSH1 0x00, LOG1 (0xA1), STOP (0x00)
    Bytes::from_static(&[
        0x41, 0x31, 0x80, 0x60, 0x00, 0x52, 0x60, 0x00, 0x35, 0x55, 0x60, 0x00, 0x35, 0x60, 0x20,
        0x60, 0x00, 0xA1, 0x00,
    ])
}

/// Deterministic `TestAccount` from an arbitrary 32-bit index (supports >255 unique senders).
fn test_account_u32(idx: u32) -> TestAccount {
    let mut raw = [0u8; 32];
    raw[0] = 0x5a;
    raw[28..32].copy_from_slice(&(idx + 1).to_be_bytes());
    let secret_key = secp256k1::SecretKey::from_slice(&raw)
        .unwrap_or_else(|e| panic!("valid deterministic test key {idx}: {e}"));
    let pubkey = secret_key.public_key(SECP256K1).serialize_uncompressed();
    let hash = ethrex_common::utils::keccak(&pubkey[1..]);
    let address = Address::from_slice(&hash.as_bytes()[12..]);
    TestAccount {
        secret_key,
        address,
    }
}

/// Sign an EIP-7702 authorization tuple with `authority`.
fn sign_eip7702_authorization(
    authority: &TestAccount,
    chain_id: u64,
    target: Address,
    nonce: u64,
) -> AuthorizationTuple {
    let mut rlp_buf = Vec::with_capacity(64);
    rlp_buf.push(0x05u8);
    (U256::from(chain_id), target, nonce).encode(&mut rlp_buf);
    let digest = ethrex_common::utils::keccak(&rlp_buf).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &authority.secret_key)
        .serialize_compact();
    AuthorizationTuple {
        chain_id: U256::from(chain_id),
        address: target,
        nonce,
        y_parity: U256::from(u8::from(i32::from(rec_id) != 0)),
        r_signature: U256::from_big_endian(&sig[..32]),
        s_signature: U256::from_big_endian(&sig[32..]),
    }
}

/// Sign an EIP-7702 Type-4 transaction with `sender`.
#[allow(clippy::too_many_arguments)]
fn sign_eip7702_tx(
    sender: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    data: Vec<u8>,
    gas_limit: u64,
    authorization_list: Vec<AuthorizationTuple>,
) -> Transaction {
    let mut tx = Transaction::EIP7702Transaction(EIP7702Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(2_000_000_000u64),
        max_fee_per_gas: U256::from(100_000_000_000u64),
        gas_limit,
        to,
        value,
        data: Bytes::from(data),
        access_list: Vec::new(),
        authorization_list,
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip7702 signing_payload error: {e}"))
        .unwrap_or_else(|| panic!("EIP-7702 tx must have signing payload"));
    let digest = ethrex_common::utils::keccak(&payload).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &sender.secret_key)
        .serialize_compact();
    if let Transaction::EIP7702Transaction(inner) = &mut tx {
        inner.signature_r = U256::from_big_endian(&sig[..32]);
        inner.signature_s = U256::from_big_endian(&sig[32..]);
        inner.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
    }
    tx
}

fn build_adversarial_genesis(fixture_rel_path: &str, accounts: &[TestAccount]) -> Genesis {
    let mut genesis = build_test_genesis(fixture_rel_path, accounts);
    genesis.alloc.insert(
        COINBASE_READER_ADDR,
        GenesisAccount {
            code: coinbase_reader_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        HEAVY_CONFLICT_ADDR,
        GenesisAccount {
            code: heavy_conflict_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    // Give FEE_RECIPIENT an initial non-zero balance so BALANCE(coinbase) is always interesting.
    genesis.alloc.insert(
        FEE_RECIPIENT,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(10_000u64),
            nonce: 0,
        },
    );
    genesis
}

async fn build_single_block(
    genesis: &Genesis,
    txs: Vec<Transaction>,
    slot_number: Option<u64>,
) -> (
    Block,
    Option<ethrex_common::types::block_access_list::BlockAccessList>,
) {
    let mut store = Store::new("adv_builder.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create builder store: {e}"));
    store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init builder genesis: {e}"));
    let blockchain = Blockchain::default_with_store(store.clone());
    let genesis_header = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("genesis header missing"));

    let args = BuildPayloadArgs {
        parent: genesis_header.hash(),
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(0xab),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::repeat_byte(0xcd)),
        slot_number,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template = create_payload(&args, &store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload failed: {e}"));
    let built = blockchain
        .build_payload_with_transactions(template, txs)
        .unwrap_or_else(|e| panic!("build_payload_with_transactions failed: {e}"));
    (built.payload, built.block_access_list)
}

/// Assert 100% bit-identical execution between Cold Naive Serial (`add_block`) and
/// Optimized Block-STM Pipeline (`add_block_pipeline` / `add_block_pipeline_bal`).
async fn assert_serial_equiv_optimized(
    genesis: &Genesis,
    block: &Block,
    bal: Option<ethrex_common::types::block_access_list::BlockAccessList>,
    watched_accounts: &[Address],
    watched_slots: &[(Address, u64)],
    use_parallel_bal: bool,
) -> (PostBlockSnapshot, PostBlockSnapshot) {
    // Path A: Cold Naive Serial
    let mut serial_store = Store::new("adv_serial.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create serial store: {e}"));
    serial_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init serial genesis: {e}"));
    let serial_chain = Blockchain::default_with_store(serial_store.clone());
    serial_chain
        .add_block(block.clone())
        .unwrap_or_else(|e| panic!("serial add_block failed: {e}"));
    serial_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("serial persistence failed: {e}"));
    let serial_snap = snapshot_post_block(&serial_store, block, watched_accounts, watched_slots);

    // Path B: Optimized Block-STM Speculative Parallel Pipeline + FlatStateCache
    let mut opt_store = Store::new("adv_opt.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create opt store: {e}"));
    opt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init opt genesis: {e}"));
    let mut opt_chain = Blockchain::default_with_store(opt_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );
    if use_parallel_bal {
        opt_chain.options.bal_parallel_exec_enabled = true;
        opt_chain.options.bal_parallel_trie_enabled = true;
        let fallback = opt_chain
            .add_block_pipeline_bal(block.clone(), bal.clone().map(Arc::new))
            .unwrap_or_else(|e| panic!("optimized add_block_pipeline_bal failed: {e}"));
        assert!(
            fallback.is_none(),
            "Amsterdam parallel BAL silently fell back to sequential!"
        );
    } else {
        opt_chain
            .add_block_pipeline(block.clone(), None)
            .unwrap_or_else(|e| panic!("optimized add_block_pipeline failed: {e}"));
    }
    opt_chain.flat_state_cache().settle();
    opt_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("opt persistence failed: {e}"));
    let opt_snap = snapshot_post_block(&opt_store, block, watched_accounts, watched_slots);

    assert_eq!(
        opt_snap.persisted_state_root, serial_snap.persisted_state_root,
        "state_root diverged between Block-STM pipeline and sequential oracle!"
    );
    assert_eq!(
        opt_snap.trie_account_leaf_count, serial_snap.trie_account_leaf_count,
        "trie_account_leaf_count diverged!"
    );
    assert_eq!(
        opt_snap.trie_storage_leaf_count, serial_snap.trie_storage_leaf_count,
        "trie_storage_leaf_count diverged!"
    );
    assert_eq!(
        opt_snap.computed_receipts_root, serial_snap.computed_receipts_root,
        "receipts_root diverged between Block-STM pipeline and sequential oracle!"
    );
    assert_eq!(
        opt_snap.computed_logs_bloom, serial_snap.computed_logs_bloom,
        "logs_bloom diverged between Block-STM pipeline and sequential oracle!"
    );
    assert_eq!(
        opt_snap.cumulative_receipt_gas, serial_snap.cumulative_receipt_gas,
        "cumulative gas_used diverged between Block-STM pipeline and sequential oracle!"
    );
    assert_eq!(opt_snap.receipts, serial_snap.receipts);
    assert_eq!(opt_snap.accounts, serial_snap.accounts);
    assert_eq!(opt_snap.storage, serial_snap.storage);
    if use_parallel_bal {
        let supplied_bal = bal
            .as_ref()
            .unwrap_or_else(|| panic!("use_parallel_bal requires supplied BAL"));
        let serial_generated_bal = serial_chain
            .generate_bal_for_block(block)
            .unwrap_or_else(|e| panic!("serial generate_bal_for_block failed: {e}"))
            .unwrap_or_else(|| panic!("serial Amsterdam block must generate a BAL"));
        serial_generated_bal
            .validate_ordering()
            .unwrap_or_else(|e| panic!("serial-generated BAL ordering invalid: {e}"));
        let optimized_persisted_bal = opt_snap.persisted_bal.as_ref().unwrap_or_else(|| {
            panic!("Amsterdam parallel BAL path must persist strict-ordered BAL!")
        });
        assert_eq!(
            serial_generated_bal, *supplied_bal,
            "serial-generated BAL diverged from builder-supplied BAL"
        );
        assert_eq!(
            *optimized_persisted_bal, serial_generated_bal,
            "optimized-persisted BAL diverged from serial-generated BAL"
        );
        assert_eq!(
            Some(ethrex_common::utils::keccak(
                optimized_persisted_bal.encode_to_vec()
            )),
            block.header.block_access_list_hash,
            "persisted BAL RLP hash mismatch against block header"
        );
    } else {
        assert_eq!(opt_snap.persisted_bal, serial_snap.persisted_bal);
    }
    (serial_snap, opt_snap)
}

#[tokio::test]
async fn block_stm_same_sender_nonce_chains_and_interleaved_transfers_equiv() {
    let mut senders: Vec<TestAccount> = (0..6).map(test_account_u32).collect();
    // Dedicated singleton sender for a >10M-gas heavy tx so upfront discovery capture is
    // genuinely exercised end-to-end (unsplit singleton with gas_limit > HEAVY_UPFRONT_DISCOVERY_GAS).
    let heavy_singleton = test_account_u32(777);
    senders.push(heavy_singleton.clone());
    let genesis = build_adversarial_genesis("fixtures/genesis/execution-api.json", &senders);
    let chain_id = genesis.config.chain_id;

    // 49 transactions spanning both head (0..32) and tail (32..49):
    // 6 senders × 8 sequential txs each + 1 dedicated >10M-gas singleton at position 1.
    let mut nonces = [0u64; 6];
    let mut txs = Vec::with_capacity(49);
    for round in 0..8usize {
        for s_idx in 0..6usize {
            if round == 0 && s_idx == 1 {
                txs.push(heavy_singleton.sign_eip1559(
                    chain_id,
                    0,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(0, 999, 0x1234),
                    12_000_000,
                ));
            }
            let n = nonces[s_idx];
            nonces[s_idx] += 1;
            let tx = match (round + s_idx) % 3 {
                0 => {
                    let recipient = senders[(s_idx + 1) % 6].address;
                    senders[s_idx].sign_eip1559(
                        chain_id,
                        n,
                        recipient,
                        U256::from(10_000u64 + (round as u64) * 100),
                        vec![],
                        50_000,
                    )
                }
                1 => senders[s_idx].sign_eip1559(
                    chain_id,
                    n,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, (s_idx as u64) + 10, (round as u64) + 1),
                    200_000,
                ),
                _ => senders[s_idx].sign_eip1559(
                    chain_id,
                    n,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, 0, 1),
                    200_000,
                ),
            };
            txs.push(tx);
        }
    }

    let (block, _) = build_single_block(&genesis, txs, None).await;
    assert_eq!(block.body.transactions.len(), 49);

    let mut watched_accounts: Vec<Address> = senders.iter().map(|a| a.address).collect();
    watched_accounts.extend([FEE_RECIPIENT, STORAGE_RW_ADDR]);
    let mut watched_slots = vec![(STORAGE_RW_ADDR, 0), (STORAGE_RW_ADDR, 999)];
    for s in 0..6u64 {
        watched_slots.push((STORAGE_RW_ADDR, s + 10));
    }

    let (_, opt_snap) = assert_serial_equiv_optimized(
        &genesis,
        &block,
        None,
        &watched_accounts,
        &watched_slots,
        false,
    )
    .await;
    assert_eq!(opt_snap.receipts.len(), 49);
    assert!(opt_snap.receipts.iter().all(|r| r.succeeded));
    for s in &senders[..6] {
        assert_eq!(
            opt_snap.accounts[&s.address].as_ref().map(|a| a.nonce),
            Some(8)
        );
    }
    assert_eq!(
        opt_snap.accounts[&heavy_singleton.address]
            .as_ref()
            .map(|a| a.nonce),
        Some(1)
    );
    assert_eq!(
        opt_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(999))],
        Some(U256::from(0x1234u64))
    );
    assert_eq!(
        opt_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(0))],
        Some(U256::from(16u64))
    );
}

#[tokio::test]
async fn block_stm_coinbase_balance_readers_and_direct_calls_equiv() {
    let senders: Vec<TestAccount> = (0..12).map(test_account_u32).collect();
    let genesis = build_adversarial_genesis("fixtures/genesis/execution-api.json", &senders);
    let chain_id = genesis.config.chain_id;

    // 36 transactions mixing:
    // - regular fee-paying txs (incrementing coinbase balance via deferred fees)
    // - COINBASE_READER calls (`BALANCE(coinbase)` -> `storage[slot]` + LOG1)
    // - direct value transfers to `FEE_RECIPIENT` (`CALL` to coinbase)
    let mut nonces = [0u64; 12];
    let mut txs = Vec::with_capacity(36);
    let mut read_slots = Vec::new();
    for i in 0..36usize {
        let s = i % 12;
        let n = nonces[s];
        nonces[s] += 1;
        let tx = if i % 4 == 1 {
            let slot = (i as u64) + 1;
            read_slots.push(slot);
            senders[s].sign_eip1559(
                chain_id,
                n,
                COINBASE_READER_ADDR,
                U256::zero(),
                encode_u256(slot),
                200_000,
            )
        } else if i % 4 == 3 {
            senders[s].sign_eip1559(
                chain_id,
                n,
                FEE_RECIPIENT,
                U256::from(77_777u64 + (i as u64)),
                vec![],
                50_000,
            )
        } else {
            senders[s].sign_eip1559(
                chain_id,
                n,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, (i as u64) + 100, (i as u64) + 1),
                200_000,
            )
        };
        txs.push(tx);
    }

    let (block, _) = build_single_block(&genesis, txs, None).await;
    assert_eq!(block.body.transactions.len(), 36);

    let mut watched_accounts: Vec<Address> = senders.iter().map(|a| a.address).collect();
    watched_accounts.extend([FEE_RECIPIENT, COINBASE_READER_ADDR, STORAGE_RW_ADDR]);
    let watched_slots: Vec<(Address, u64)> = read_slots
        .iter()
        .map(|&sl| (COINBASE_READER_ADDR, sl))
        .collect();

    let (_, opt_snap) = assert_serial_equiv_optimized(
        &genesis,
        &block,
        None,
        &watched_accounts,
        &watched_slots,
        false,
    )
    .await;

    // Ground truth: every successive `BALANCE(coinbase)` observation must strictly increase!
    let mut prev_bal = U256::zero();
    for &sl in &read_slots {
        let observed = opt_snap.storage[&(COINBASE_READER_ADDR, H256::from_low_u64_be(sl))]
            .unwrap_or_else(|| panic!("expected recorded coinbase balance at slot {sl}"));
        assert!(
            observed > prev_bal,
            "BALANCE(coinbase) at slot {sl} ({observed}) must strictly exceed previous ({prev_bal})"
        );
        prev_bal = observed;
    }
}

#[tokio::test]
async fn block_stm_selfdestruct_recreate_and_reverted_readsets_equiv() {
    let senders: Vec<TestAccount> = (0..10).map(test_account_u32).collect();
    let genesis = build_adversarial_genesis("fixtures/genesis/execution-api.json", &senders);
    let chain_id = genesis.config.chain_id;

    let mut nonces = [0u64; 10];
    let mut txs = Vec::new();
    let mut next_tx = |s: usize, to: Address, val: u64, data: Vec<u8>, gas: u64| {
        let n = nonces[s];
        nonces[s] += 1;
        senders[s].sign_eip1559(chain_id, n, to, U256::from(val), data, gas)
    };

    // Seed hot slot 42, then interleave top-level reverts, nested-call reverts, ephemeral
    // CREATE+SELFDESTRUCT (twice, producing two distinct nonce-derived children), pre-existing
    // SELFDESTRUCT, balance transfers to destroyed/beneficiary accounts, and post-revert reads.
    txs.push(next_tx(
        0,
        STORAGE_RW_ADDR,
        0,
        encode_storage_rw_call(0, 42, 100),
        200_000,
    ));
    for i in 0..24usize {
        let s = (i + 1) % 10;
        let tx = match i % 6 {
            0 => next_tx(
                s,
                STORAGE_RW_ADDR,
                0,
                encode_storage_rw_call(2, 42, 0xbad0 + i as u64), // top-level SSTORE + REVERT
                200_000,
            ),
            1 => next_tx(
                s,
                NESTED_CALLER_ADDR,
                0,
                encode_nested_call(
                    STORAGE_RW_ADDR,
                    &encode_storage_rw_call(2, 42, 0xdead + i as u64),
                ), // inner CALL SSTORE + REVERT
                500_000,
            ),
            2 => next_tx(
                s,
                STORAGE_RW_ADDR,
                0,
                encode_storage_rw_call(1, 42, 5), // SLOAD(42) + 5 -> SSTORE(42)
                200_000,
            ),
            3 => next_tx(
                s,
                CREATE_DESTRUCT_ADDR,
                250,
                vec![], // EIP-6780 ephemeral CREATE + SELFDESTRUCT
                600_000,
            ),
            4 => next_tx(
                s,
                PREEXISTING_DESTRUCT_ADDR,
                100,
                vec![], // EIP-6780 pre-existing SELFDESTRUCT sweep
                300_000,
            ),
            _ => next_tx(
                s,
                TRANSIENT_BOX_ADDR,
                0,
                encode_u256(0x1000 + i as u64),
                200_000,
            ),
        };
        txs.push(tx);
    }

    let (block, _) = build_single_block(&genesis, txs, None).await;
    assert_eq!(block.body.transactions.len(), 25);

    let child1 = derive_create_address(CREATE_DESTRUCT_ADDR, 1);
    let child2 = derive_create_address(CREATE_DESTRUCT_ADDR, 2);
    let mut watched_accounts: Vec<Address> = senders.iter().map(|a| a.address).collect();
    watched_accounts.extend([
        FEE_RECIPIENT,
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
        CREATE_DESTRUCT_ADDR,
        PREEXISTING_DESTRUCT_ADDR,
        SWEEP_BENEFICIARY,
        TRANSIENT_BOX_ADDR,
        child1,
        child2,
    ]);
    let watched_slots = [
        (STORAGE_RW_ADDR, 42),
        (NESTED_CALLER_ADDR, 0),
        (NESTED_CALLER_ADDR, 1),
        (CREATE_DESTRUCT_ADDR, 0),
        (TRANSIENT_BOX_ADDR, 0),
        (TRANSIENT_BOX_ADDR, 1),
    ];

    let (_, opt_snap) = assert_serial_equiv_optimized(
        &genesis,
        &block,
        None,
        &watched_accounts,
        &watched_slots,
        false,
    )
    .await;

    // 4 succeeding adds (+5 each) on top of 100 => 120 (all 8 top-level & nested reverts discarded!)
    assert_eq!(
        opt_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(42))],
        Some(U256::from(120u64))
    );
    // All ephemeral CREATE+SELFDESTRUCT children absent from post-block state.
    assert_eq!(opt_snap.accounts[&child1], None);
    assert_eq!(opt_snap.accounts[&child2], None);
    // SWEEP_BENEFICIARY received 4*250 (CREATE_DESTRUCT) + 1000 (initial) + 4*100 (PREEXISTING) = 2400 wei.
    assert_eq!(
        opt_snap.accounts[&SWEEP_BENEFICIARY]
            .as_ref()
            .map(|a| a.balance),
        Some(U256::from(2_400u64))
    );
}

#[tokio::test]
async fn block_stm_eip7702_delegation_conflicts_equiv() {
    let mut accounts: Vec<TestAccount> = (0..10).map(test_account_u32).collect();
    let delegator = test_account_u32(99);
    accounts.push(delegator.clone());
    let genesis = build_adversarial_genesis("fixtures/genesis/execution-api.json", &accounts);
    let chain_id = genesis.config.chain_id;

    let mut nonces = [0u64; 10];
    let mut txs = Vec::new();
    // 1. Pre-delegation calls to `delegator` (EOA with empty code -> succeeds as no-op).
    for i in 0..4usize {
        txs.push(accounts[i].sign_eip1559(
            chain_id,
            nonces[i],
            delegator.address,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0xaaaa),
            200_000,
        ));
        nonces[i] += 1;
    }
    // 2. Type-4 EIP-7702 tx sets `delegator` -> `STORAGE_RW_ADDR` (delegator nonce 0 -> 1)
    //    and immediately calls `delegator` to write slot 1 = 0x1111.
    let auth_set_rw = sign_eip7702_authorization(&delegator, chain_id, STORAGE_RW_ADDR, 0);
    txs.push(sign_eip7702_tx(
        &accounts[4],
        chain_id,
        nonces[4],
        delegator.address,
        U256::zero(),
        encode_storage_rw_call(0, 1, 0x1111),
        500_000,
        vec![auth_set_rw],
    ));
    nonces[4] += 1;

    // 3. Concurrent callers invoke `delegator` (must observe newly delegated `STORAGE_RW_ADDR` code!).
    for i in 0..6usize {
        let s = (i + 5) % 10;
        txs.push(accounts[s].sign_eip1559(
            chain_id,
            nonces[s],
            delegator.address,
            U256::zero(),
            encode_storage_rw_call(1, 1, 0x10),
            200_000,
        ));
        nonces[s] += 1;
    }

    // 4. Type-4 EIP-7702 tx re-delegates `delegator` -> `COINBASE_READER_ADDR` (nonce 1 -> 2)
    //    and calls `delegator` to record `BALANCE(coinbase)` into `delegator.storage[2]`.
    let auth_set_cb = sign_eip7702_authorization(&delegator, chain_id, COINBASE_READER_ADDR, 1);
    txs.push(sign_eip7702_tx(
        &accounts[5],
        chain_id,
        nonces[5],
        delegator.address,
        U256::zero(),
        encode_u256(2),
        500_000,
        vec![auth_set_cb],
    ));
    nonces[5] += 1;

    // 5. Additional callers invoke `delegator` under `COINBASE_READER_ADDR` delegation.
    for i in 0..4usize {
        let s = (i + 6) % 10;
        txs.push(accounts[s].sign_eip1559(
            chain_id,
            nonces[s],
            delegator.address,
            U256::zero(),
            encode_u256((i as u64) + 3),
            200_000,
        ));
        nonces[s] += 1;
    }

    // 6. Type-4 EIP-7702 tx revokes `delegator` delegation -> `Address::zero()` (nonce 2 -> 3),
    //    followed by post-revocation calls (must NOT execute `COINBASE_READER_ADDR`!).
    let auth_clear = sign_eip7702_authorization(&delegator, chain_id, Address::zero(), 2);
    txs.push(sign_eip7702_tx(
        &accounts[0],
        chain_id,
        nonces[0],
        delegator.address,
        U256::zero(),
        encode_u256(99),
        500_000,
        vec![auth_clear],
    ));
    nonces[0] += 1;
    for i in 1..5usize {
        txs.push(accounts[i].sign_eip1559(
            chain_id,
            nonces[i],
            delegator.address,
            U256::zero(),
            encode_u256(99),
            200_000,
        ));
        nonces[i] += 1;
    }

    let (block, _) = build_single_block(&genesis, txs, None).await;
    assert_eq!(block.body.transactions.len(), 21);

    let mut watched_accounts: Vec<Address> = accounts.iter().map(|a| a.address).collect();
    watched_accounts.extend([FEE_RECIPIENT, STORAGE_RW_ADDR, COINBASE_READER_ADDR]);
    let watched_slots = [
        (delegator.address, 1),
        (delegator.address, 2),
        (delegator.address, 3),
        (delegator.address, 6),
        (delegator.address, 99),
    ];

    let (_, opt_snap) = assert_serial_equiv_optimized(
        &genesis,
        &block,
        None,
        &watched_accounts,
        &watched_slots,
        false,
    )
    .await;

    // Ground truth:
    // - slot 1 == 0x1111 + 6 * 0x10 == 0x1171
    // - slot 2 & slot 6 recorded strictly increasing coinbase balances
    // - slot 99 is None because delegation was revoked before tx called with slot 99!
    assert_eq!(
        opt_snap.storage[&(delegator.address, H256::from_low_u64_be(1))],
        Some(U256::from(0x1171u64))
    );
    let cb2 = opt_snap.storage[&(delegator.address, H256::from_low_u64_be(2))]
        .unwrap_or_else(|| panic!("delegator slot 2 must hold coinbase balance"));
    let cb6 = opt_snap.storage[&(delegator.address, H256::from_low_u64_be(6))]
        .unwrap_or_else(|| panic!("delegator slot 6 must hold coinbase balance"));
    assert!(cb6 > cb2 && cb2 > U256::zero());
    assert_eq!(
        opt_snap.storage[&(delegator.address, H256::from_low_u64_be(99))],
        None,
        "post-revocation call must NOT execute revoked delegation bytecode"
    );
    assert_eq!(
        opt_snap.accounts[&delegator.address]
            .as_ref()
            .map(|a| a.nonce),
        Some(3)
    );
}

#[tokio::test]
async fn block_stm_hostile_100pct_conflict_circuit_breaker_and_equiv() {
    // 80 distinct senders all incrementing the exact same hot storage slot `STORAGE_RW_ADDR[0]`:
    // every single tx conflicts with every earlier tx on slot 0 -> hostile 100%-conflict DoS block!
    const N_TXS: usize = 80;
    let senders: Vec<TestAccount> = (0..N_TXS as u32).map(test_account_u32).collect();
    let genesis = build_adversarial_genesis("fixtures/genesis/execution-api.json", &senders);
    let chain_id = genesis.config.chain_id;

    let txs: Vec<Transaction> = senders
        .iter()
        .map(|s| {
            s.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(1, 0, 1),
                200_000,
            )
        })
        .collect();

    let (block, _) = build_single_block(&genesis, txs, None).await;
    assert_eq!(block.body.transactions.len(), N_TXS);

    let watched_accounts = [
        senders[0].address,
        senders[N_TXS - 1].address,
        FEE_RECIPIENT,
        STORAGE_RW_ADDR,
    ];
    let watched_slots = [(STORAGE_RW_ADDR, 0)];

    // 1. Full end-to-end equivalence: Optimized Pipeline ≡ Cold Naive Serial.
    let (_, opt_snap) = assert_serial_equiv_optimized(
        &genesis,
        &block,
        None,
        &watched_accounts,
        &watched_slots,
        false,
    )
    .await;
    assert_eq!(
        opt_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(0))],
        Some(U256::from(N_TXS as u64))
    );

    // 2. Direct Codex 6.3 anti-DoS circuit breaker verification:
    //    Pre-warm the entire hostile block in parallel against parent state (so all 80 txs capture
    //    stale slot[0] == 0), then run `execute_block` with that `WarmedTxs` and assert that the
    //    Level-2 full-block conflict circuit breaker (`is_conflict_circuit_tripped()`) trips!
    let mut direct_store = Store::new("adv_hostile_cb.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create direct store: {e}"));
    direct_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init direct genesis: {e}"));
    let parent_header = direct_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("missing genesis header"));
    let store_vm_db = StoreVmDatabase::new(direct_store.clone(), parent_header)
        .unwrap_or_else(|e| panic!("StoreVmDatabase: {e}"));
    let mut evm = Evm::new_for_l1(store_vm_db, Arc::new(NativeCrypto));
    let store_for_warm = Arc::clone(&evm.db.store);
    let warmed = Arc::new(WarmedTxs::new(block.body.transactions.len()));
    warmed.set_parent_store(&store_for_warm);
    // Disable speculative forwarding so all 80 Wave-1 captures deterministically observe
    // parent-state `slot[0] == 0` independent of Rayon worker count or thread scheduling.
    warmed.disable_speculative_forwarding();

    // Synchronize explicitly on all `N_TXS` Wave-1 captures publishing before ending the warmer
    // (zero fixed sleeps and zero dependence on `wave1_done` timing across core counts).
    let warmed_wait = Arc::clone(&warmed);
    let waiter = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while warmed_wait.warmed_count() < N_TXS && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        warmed_wait.finish();
    });
    let cancelled = AtomicBool::new(false);
    LEVM::warm_block(
        &block,
        store_for_warm,
        VMType::L1,
        &NativeCrypto,
        &cancelled,
        None,
        Some(&warmed),
        false,
        None,
        None,
    )
    .unwrap_or_else(|e| panic!("warm_block hostile chain failed: {e}"));
    waiter
        .join()
        .unwrap_or_else(|_| panic!("hostile-block warmer waiter thread panicked"));
    assert_eq!(
        warmed.warmed_count(),
        N_TXS,
        "all {N_TXS} hostile parent-state captures must publish deterministically before Core-0 check"
    );

    // Execute the block against the pre-warmed hostile captures: tx 0 hits (1 hit), txs 1..79
    // conflict on slot[0], which MUST trip Level-1 and Level-2 (`is_conflict_circuit_tripped()`).
    let queue_len = AtomicUsize::new(0);
    let (merkle_tx, _merkle_rx) = std::sync::mpsc::channel();
    let (exec_res, _) = evm
        .execute_block_pipeline(
            &block,
            Some(merkle_tx),
            &queue_len,
            None,
            false,
            Some(&warmed),
        )
        .unwrap_or_else(|e| panic!("execute_block_pipeline hostile chain failed: {e}"));
    assert_eq!(exec_res.receipts.len(), N_TXS);
    assert_eq!(exec_res.block_gas_used, opt_snap.cumulative_receipt_gas);
    assert!(
        warmed.is_conflict_circuit_tripped(),
        "Codex 6.3 anti-DoS circuit breaker MUST trip on an 80-tx 100%-conflict chain!"
    );
}

#[tokio::test]
async fn block_stm_padding_bypass_attempts_trip_gas_weighted_circuit_breaker_and_equiv() {
    let run_padded_scenario = |name: &'static str,
                               tx_kinds: Vec<bool>,
                               expected_heavy_count: u64| async move {
        let n_txs = tx_kinds.len();
        let senders: Vec<TestAccount> = (0..n_txs as u32).map(test_account_u32).collect();
        let genesis = build_adversarial_genesis("fixtures/genesis/execution-api.json", &senders);
        let chain_id = genesis.config.chain_id;

        let txs: Vec<Transaction> = senders
            .iter()
            .zip(tx_kinds.iter())
            .enumerate()
            .map(|(i, (s, &is_transfer))| {
                if is_transfer {
                    let recipient = Address::from_low_u64_be(0xBEEF_0000 + i as u64);
                    s.sign_eip1559(chain_id, 0, recipient, U256::from(1u64), Vec::new(), 21_000)
                } else {
                    s.sign_eip1559(
                        chain_id,
                        0,
                        HEAVY_CONFLICT_ADDR,
                        U256::zero(),
                        Vec::new(),
                        350_000,
                    )
                }
            })
            .collect();

        let (block, _) = build_single_block(&genesis, txs, None).await;
        assert_eq!(
            block.body.transactions.len(),
            n_txs,
            "{name}: all txs included"
        );

        let watched_accounts = [
            senders[0].address,
            senders[n_txs - 1].address,
            FEE_RECIPIENT,
            HEAVY_CONFLICT_ADDR,
        ];
        let watched_slots = [(HEAVY_CONFLICT_ADDR, 0)];

        // 1. Optimized Pipeline ≡ Cold Naive Serial (bit-identical state root & receipts).
        let (_, opt_snap) = assert_serial_equiv_optimized(
            &genesis,
            &block,
            None,
            &watched_accounts,
            &watched_slots,
            false,
        )
        .await;
        assert_eq!(
            opt_snap.storage[&(HEAVY_CONFLICT_ADDR, H256::from_low_u64_be(0))],
            Some(U256::from(expected_heavy_count)),
            "{name}: heavy contract counter mismatch"
        );

        // 2. Direct pre-warmed circuit-breaker verification: BOTH Level-1 and Level-2 must trip.
        let mut direct_store = Store::new("adv_padded_cb.db", EngineType::InMemory)
            .unwrap_or_else(|e| panic!("{name}: create direct store: {e}"));
        direct_store
            .add_initial_state(genesis)
            .await
            .unwrap_or_else(|e| panic!("{name}: init direct genesis: {e}"));
        let parent_header = direct_store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("{name}: read genesis header: {e}"))
            .unwrap_or_else(|| panic!("{name}: missing genesis header"));
        let store_vm_db = StoreVmDatabase::new(direct_store.clone(), parent_header)
            .unwrap_or_else(|e| panic!("{name}: StoreVmDatabase: {e}"));
        let mut evm = Evm::new_for_l1(store_vm_db, Arc::new(NativeCrypto));
        let store_for_warm = Arc::clone(&evm.db.store);
        let warmed = Arc::new(WarmedTxs::new(n_txs));
        warmed.set_parent_store(&store_for_warm);
        warmed.disable_speculative_forwarding();

        let warmed_wait = Arc::clone(&warmed);
        let waiter = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while warmed_wait.warmed_count() < n_txs && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            warmed_wait.finish();
        });
        let cancelled = AtomicBool::new(false);
        LEVM::warm_block(
            &block,
            store_for_warm,
            VMType::L1,
            &NativeCrypto,
            &cancelled,
            None,
            Some(&warmed),
            false,
            None,
            None,
        )
        .unwrap_or_else(|e| panic!("{name}: warm_block failed: {e}"));
        waiter
            .join()
            .unwrap_or_else(|_| panic!("{name}: warmer waiter panicked"));
        assert_eq!(warmed.warmed_count(), n_txs, "{name}: all txs pre-warmed");

        let queue_len = AtomicUsize::new(0);
        let (merkle_tx, _merkle_rx) = std::sync::mpsc::channel();
        let (exec_res, _) = evm
            .execute_block_pipeline(
                &block,
                Some(merkle_tx),
                &queue_len,
                None,
                false,
                Some(&warmed),
            )
            .unwrap_or_else(|e| panic!("{name}: execute_block_pipeline failed: {e}"));
        assert_eq!(exec_res.receipts, opt_snap.receipts);
        assert_eq!(exec_res.block_gas_used, opt_snap.cumulative_receipt_gas);
        assert!(
            warmed.is_reexec_circuit_tripped(),
            "{name}: Level-1 circuit breaker MUST trip despite 21k-gas transfer padding"
        );
        assert!(
            warmed.is_conflict_circuit_tripped(),
            "{name}: Level-2 circuit breaker MUST trip despite 21k-gas transfer padding"
        );
    };

    // Scenario A: 3 leading independent 21k-gas transfers + 80 heavy conflicting txs.
    let mut leading_padded = vec![true; 3];
    leading_padded.extend(std::iter::repeat_n(false, 80));
    run_padded_scenario("leading_3_transfers_plus_80_conflicts", leading_padded, 80).await;

    // Scenario B: 1 independent 21k-gas transfer interleaved every 9 heavy conflicting txs
    // (9 transfers + 81 heavy conflicts = 90 txs, ~88.9% conflict by count, ~98% by gas).
    let interleaved: Vec<bool> = (0..90).map(|i| i % 10 == 0).collect();
    run_padded_scenario("interleaved_1_in_10_transfers", interleaved, 81).await;
}

#[tokio::test]
async fn block_stm_randomized_multi_tx_blocks_equiv() {
    // Simple deterministic splitmix64 PRNG (zero extra crate dependencies).
    fn next_u64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    for seed in [
        0x1111_2222_3333_4444u64,
        0xdead_beef_cafe_babe,
        0x0123_4567_89ab_cdef,
    ] {
        let mut rng = seed;
        let senders: Vec<TestAccount> = (0..16).map(test_account_u32).collect();
        let genesis = build_adversarial_genesis("fixtures/genesis/execution-api.json", &senders);
        let chain_id = genesis.config.chain_id;
        let mut nonces = [0u64; 16];
        let mut txs = Vec::with_capacity(50);

        for i in 0..50usize {
            let s = (next_u64(&mut rng) as usize) % senders.len();
            let n = nonces[s];
            nonces[s] += 1;
            let kind = next_u64(&mut rng) % 7;
            let tx = match kind {
                0 => {
                    // Hot-slot RMW conflict (slots 0..3)
                    let slot = next_u64(&mut rng) % 3;
                    let delta = (next_u64(&mut rng) % 100) + 1;
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        STORAGE_RW_ADDR,
                        U256::zero(),
                        encode_storage_rw_call(1, slot, delta),
                        200_000,
                    )
                }
                1 => {
                    // Disjoint independent slot write
                    let slot = 1_000 + (i as u64);
                    let val = (next_u64(&mut rng) % 10_000) + 1;
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        STORAGE_RW_ADDR,
                        U256::zero(),
                        encode_storage_rw_call(0, slot, val),
                        200_000,
                    )
                }
                2 => {
                    // Reverting write to hot slot
                    let slot = next_u64(&mut rng) % 3;
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        STORAGE_RW_ADDR,
                        U256::zero(),
                        encode_storage_rw_call(2, slot, 0xbad),
                        200_000,
                    )
                }
                3 => {
                    // Nested CALL (50% succeed, 50% inner revert)
                    let slot = next_u64(&mut rng) % 3;
                    let op = if next_u64(&mut rng).is_multiple_of(2) {
                        1
                    } else {
                        2
                    };
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        NESTED_CALLER_ADDR,
                        U256::zero(),
                        encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(op, slot, 7)),
                        400_000,
                    )
                }
                4 => {
                    // Coinbase balance reader
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        COINBASE_READER_ADDR,
                        U256::zero(),
                        encode_u256((i as u64) + 1),
                        200_000,
                    )
                }
                5 => {
                    // Transient storage box
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        TRANSIENT_BOX_ADDR,
                        U256::zero(),
                        encode_u256((i as u64) + 0x500),
                        200_000,
                    )
                }
                _ => {
                    // ETH value transfer between senders (or to coinbase)
                    let dest = if next_u64(&mut rng).is_multiple_of(4) {
                        FEE_RECIPIENT
                    } else {
                        senders[(next_u64(&mut rng) as usize) % senders.len()].address
                    };
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        dest,
                        U256::from((next_u64(&mut rng) % 50_000) + 1),
                        vec![],
                        50_000,
                    )
                }
            };
            txs.push(tx);
        }

        let (block, _) = build_single_block(&genesis, txs, None).await;
        let mut watched_accounts: Vec<Address> = senders.iter().map(|a| a.address).collect();
        watched_accounts.extend([
            FEE_RECIPIENT,
            STORAGE_RW_ADDR,
            NESTED_CALLER_ADDR,
            COINBASE_READER_ADDR,
            TRANSIENT_BOX_ADDR,
        ]);
        let watched_slots = [
            (STORAGE_RW_ADDR, 0),
            (STORAGE_RW_ADDR, 1),
            (STORAGE_RW_ADDR, 2),
            (NESTED_CALLER_ADDR, 0),
            (TRANSIENT_BOX_ADDR, 0),
            (TRANSIENT_BOX_ADDR, 1),
        ];

        assert_serial_equiv_optimized(
            &genesis,
            &block,
            None,
            &watched_accounts,
            &watched_slots,
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn block_stm_bal_whole_block_planner_amsterdam_equiv() {
    let senders: Vec<TestAccount> = (0..8).map(test_account_u32).collect();
    let genesis = build_adversarial_genesis("fixtures/genesis/l1-bal.json", &senders);
    let chain_id = genesis.config.chain_id;

    let mut nonces = [0u64; 8];
    let mut txs = Vec::with_capacity(24);
    for i in 0..24usize {
        let s = i % 8;
        let n = nonces[s];
        nonces[s] += 1;
        let tx = if i % 3 == 0 {
            // Shared hot slot 7 -> forces cross-tx dependency in BAL planner!
            senders[s].sign_eip1559(
                chain_id,
                n,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(1, 7, 1),
                300_000 + (i as u64) * 10_000,
            )
        } else if i % 3 == 1 {
            // Independent disjoint slot -> parallel wave 0!
            senders[s].sign_eip1559(
                chain_id,
                n,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 100 + i as u64, i as u64 + 1),
                200_000 + (i as u64) * 5_000,
            )
        } else {
            // Coinbase reader
            senders[s].sign_eip1559(
                chain_id,
                n,
                COINBASE_READER_ADDR,
                U256::zero(),
                encode_u256(i as u64 + 1),
                250_000,
            )
        };
        txs.push(tx);
    }

    let (block, bal_opt) = build_single_block(&genesis, txs, Some(1)).await;
    let bal = bal_opt.unwrap_or_else(|| panic!("Amsterdam block must produce a BAL"));
    let gas_limits: Vec<u64> = block
        .body
        .transactions
        .iter()
        .map(Transaction::gas_limit)
        .collect();

    // Verify `BlockExecutionPlan::plan_from_bal` both with pre-state seeding (1 LPT wave)
    // and without pre-state seeding (exact DAG dependency waves).
    let seeded_plan =
        BlockExecutionPlan::plan_from_bal(&bal, &gas_limits, block.header.coinbase, true);
    assert_eq!(seeded_plan.total_txs, 24);
    assert_eq!(seeded_plan.waves.len(), 1);
    let seeded_seen: BTreeSet<usize> = seeded_plan.waves[0]
        .iter()
        .flat_map(|l| l.tx_indices.iter().copied())
        .collect();
    assert_eq!(seeded_seen.len(), 24);

    let dep_plan =
        BlockExecutionPlan::plan_from_bal(&bal, &gas_limits, block.header.coinbase, false);
    assert_eq!(dep_plan.total_txs, 24);
    assert!(
        dep_plan.waves.len() >= 8,
        "8 writers to shared slot 7 must produce >= 8 dependency waves, got {}",
        dep_plan.waves.len()
    );
    let dep_seen: BTreeSet<usize> = dep_plan
        .waves
        .iter()
        .flat_map(|w| w.iter().flat_map(|l| l.tx_indices.iter().copied()))
        .collect();
    assert_eq!(dep_seen.len(), 24);

    // Also verify `plan_speculative` groups all 24 txs into exactly 8 sender lanes.
    let txs_with_sender: Vec<(&Transaction, Address)> = block
        .body
        .transactions
        .iter()
        .map(|tx| {
            let sender = tx
                .sender(&NativeCrypto)
                .unwrap_or_else(|e| panic!("recover sender: {e}"));
            (tx, sender)
        })
        .collect();
    let spec_plan = BlockExecutionPlan::plan_speculative(&txs_with_sender);
    assert_eq!(spec_plan.total_txs, 24);
    assert_eq!(spec_plan.waves.len(), 1);
    assert_eq!(spec_plan.waves[0].len(), 8);

    // Full Amsterdam parallel BAL pipeline ≡ Cold Naive Serial!
    let mut watched_accounts: Vec<Address> = senders.iter().map(|a| a.address).collect();
    watched_accounts.extend([FEE_RECIPIENT, STORAGE_RW_ADDR, COINBASE_READER_ADDR]);
    let watched_slots = [(STORAGE_RW_ADDR, 7), (STORAGE_RW_ADDR, 101)];
    let (_, opt_snap) = assert_serial_equiv_optimized(
        &genesis,
        &block,
        Some(bal),
        &watched_accounts,
        &watched_slots,
        true,
    )
    .await;
    assert_eq!(
        opt_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))],
        Some(U256::from(8u64))
    );
}

const BB_IR_TCO_CONTRACT_ADDR: Address = Address::repeat_byte(0x78);

/// Independent reference formula for `bb_ir_tco_contract_code(slot, delta)` for small inputs
/// where `(delta << 1) >> 1 == delta`.
fn expected_bb_ir_tco_increment(slot: u64, delta: u64) -> u64 {
    ((slot + delta) & 0xFF) + delta + 0x20 + 0x07 + 0x03
}

/// Bytecode that exercises BOTH:
/// - LEVM Compiled Basic-Block IR (`CALLDATALOAD`, immediate ALU/shift/bitwise ops, in-bounds
///   `MSTORE`/`MLOAD`, static `JUMPI` terminator, `JUMPDEST`-start block, static `JUMP`), and
/// - all 7 zero-compile in-place TCO fusions (`SWAP1+DUP2`, `DUP2+ADD`, `DUP2+AND`,
///   `SWAP1+SWAP2`, `DUP2+MSTORE`, `DUP1+MLOAD`, `SWAP3+POP`), each preceded by a single-op
///   `JUMPDEST` (`0x5B`) barrier so no preceding superinstruction can absorb or skip it.
///
/// Reads `slot = calldata[0..32]` and `delta = calldata[32..64]`, computes
/// `expected_bb_ir_tco_increment(slot, delta)`, adds it to `storage[slot]`, stores back to
/// `storage[slot]`, and emits `LOG1(topic0 = slot, data = new_val)`.
fn bb_ir_tco_contract_code() -> Bytes {
    Bytes::from_static(&[
        // 0x00: delta = calldata[32], slot = calldata[0]
        0x60, 0x20, 0x35, // PUSH1 0x20, CALLDATALOAD
        0x60, 0x00, 0x35, // PUSH1 0x00, CALLDATALOAD
        // 0x06: JUMPDEST barrier + TCO fusion #1: SWAP1+DUP2
        0x5B, 0x90, 0x81, // JUMPDEST, SWAP1, DUP2
        // 0x09: JUMPDEST barrier + TCO fusion #2: DUP2+ADD
        0x5B, 0x81, 0x01, // JUMPDEST, DUP2, ADD
        // 0x0C: PUSH1 0xFF + JUMPDEST barrier + TCO fusion #3: DUP2+AND
        0x60, 0xFF, 0x5B, 0x81, 0x16, // PUSH1 0xFF, JUMPDEST, DUP2, AND
        // 0x11: JUMPDEST barrier + TCO fusion #4: SWAP1+SWAP2
        0x5B, 0x90, 0x91, // JUMPDEST, SWAP1, SWAP2
        // 0x14: Compiled BB-IR block: SHL, SHR, ADD, MSTORE(0x00)
        0x60, 0x01, 0x1B, // PUSH1 0x01, SHL
        0x60, 0x01, 0x1C, // PUSH1 0x01, SHR
        0x01, // ADD
        0x60, 0x20, 0x81, 0x90,
        0x52, // PUSH1 0x20, DUP2, SWAP1, MSTORE (pre-expand mem to 64B so DUP2+MSTORE(0x20) takes fused path)
        // 0x20: PUSH1 0x20, SWAP1 + JUMPDEST barrier + TCO fusion #5: DUP2+MSTORE
        0x60, 0x20, 0x90, 0x5B, 0x81, 0x52, // PUSH1 0x20, SWAP1, JUMPDEST, DUP2, MSTORE
        // 0x26: JUMPDEST barrier + TCO fusion #6: DUP1+MLOAD
        0x5B, 0x80, 0x51, // JUMPDEST, DUP1, MLOAD
        // 0x29: PUSH1 0x07 + JUMPDEST barrier + TCO fusion #7: SWAP3+POP
        0x60, 0x07, 0x5B, 0x92, 0x50, // PUSH1 0x07, JUMPDEST, SWAP3, POP
        // 0x2E: Compiled BB-IR ALU + static JUMPI -> 0x35
        0x01, 0x01, // ADD, ADD
        0x80, 0x60, 0x35, 0x57, // DUP1, PUSH1 0x35, JUMPI
        0xFE, // INVALID (unreachable)
        // 0x35: JUMPDEST-start compiled BB-IR block + static JUMP -> 0x3D
        0x5B, // JUMPDEST
        0x60, 0x03, 0x01, // PUSH1 0x03, ADD
        0x60, 0x3D, 0x56, // PUSH1 0x3D, JUMP
        0xFE, // INVALID (unreachable)
        // 0x3D: JUMPDEST, SLOAD, ADD, MSTORE(0x00), SSTORE, LOG1, STOP
        0x5B, // JUMPDEST
        0x81, 0x54, 0x01, // DUP2, SLOAD, ADD
        0x80, 0x60, 0x00, 0x52, // DUP1, PUSH1 0x00, MSTORE
        0x81, 0x55, // DUP2, SSTORE
        0x60, 0x20, 0x60, 0x00, 0xA1, // PUSH1 0x20, PUSH1 0x00, LOG1
        0x00, // STOP
    ])
}

#[tokio::test]
async fn block_stm_speculative_reuse_with_compiled_bb_ir_and_tco_fusions_equiv() {
    const N_INDEPENDENT: usize = 16;
    const N_SHARED: usize = 4;
    const N_TXS: usize = N_INDEPENDENT + N_SHARED;
    const SHARED_SLOT: u64 = 999;

    let code = bb_ir_tco_contract_code();
    let code_hash = ethrex_common::utils::keccak(&code);

    // 1. Prove the contract compiles into non-trivial Compiled Basic-Block IR with fused sentinels.
    let bb_table = ethrex_vm::basic_block::BasicBlockTable::analyze(&code)
        .unwrap_or_else(|| panic!("bb_ir_tco_contract_code must compile into a BasicBlockTable"));
    assert!(
        bb_table
            .quickened()
            .contains(&ethrex_vm::basic_block::FUSED_BLOCK_SENTINEL),
        "bb_ir_tco_contract_code must emit at least one FUSED_BLOCK_SENTINEL"
    );
    assert!(
        bb_table.get(0x35).is_some(),
        "JUMPDEST at 0x35 must compile into a JUMPDEST-start basic block"
    );

    let senders: Vec<TestAccount> = (0..N_TXS as u32)
        .map(|i| test_account_u32(700 + i))
        .collect();
    let mut genesis = build_adversarial_genesis("fixtures/genesis/execution-api.json", &senders);
    genesis.alloc.insert(
        BB_IR_TCO_CONTRACT_ADDR,
        GenesisAccount {
            code: code.clone(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );

    let mut txs = Vec::with_capacity(N_TXS);
    let mut expected_shared = 0u64;
    for (i, sender) in senders.iter().enumerate() {
        let slot = if i < N_INDEPENDENT {
            (i as u64) + 1
        } else {
            SHARED_SLOT
        };
        let delta = ((i as u64) + 1) * 17;
        if i >= N_INDEPENDENT {
            expected_shared += expected_bb_ir_tco_increment(slot, delta);
        }
        let mut data = Vec::with_capacity(64);
        data.extend_from_slice(&encode_u256(slot));
        data.extend_from_slice(&encode_u256(delta));
        txs.push(sender.sign_eip1559(
            genesis.config.chain_id,
            0,
            BB_IR_TCO_CONTRACT_ADDR,
            U256::zero(),
            data,
            200_000,
        ));
    }

    let independent_txs = txs[..N_INDEPENDENT].to_vec();
    let (indep_block, _) = build_single_block(&genesis, independent_txs, None).await;
    let (block, _) = build_single_block(&genesis, txs, None).await;

    // 2. Full end-to-end Pipeline ≡ Cold Naive Serial check across all accounts, slots, and logs.
    let mut watched_accounts: Vec<Address> = senders.iter().map(|a| a.address).collect();
    watched_accounts.extend([FEE_RECIPIENT, BB_IR_TCO_CONTRACT_ADDR]);
    let mut watched_slots: Vec<(Address, u64)> = (1..=(N_INDEPENDENT as u64))
        .map(|s| (BB_IR_TCO_CONTRACT_ADDR, s))
        .collect();
    watched_slots.push((BB_IR_TCO_CONTRACT_ADDR, SHARED_SLOT));

    let (serial_snap, opt_snap) = assert_serial_equiv_optimized(
        &genesis,
        &block,
        None,
        &watched_accounts,
        &watched_slots,
        false,
    )
    .await;

    // Confirm every transaction succeeded and wrote the independently calculated exact value.
    for (i, receipt) in opt_snap.receipts.iter().enumerate() {
        assert!(receipt.succeeded, "tx {i} unexpectedly reverted");
        assert_eq!(receipt.logs.len(), 1, "tx {i} must emit 1 LOG1");
    }
    for i in 0..N_INDEPENDENT {
        let s = (i as u64) + 1;
        let delta = ((i as u64) + 1) * 17;
        let expected = U256::from(expected_bb_ir_tco_increment(s, delta));
        assert_eq!(
            opt_snap.storage[&(BB_IR_TCO_CONTRACT_ADDR, H256::from_low_u64_be(s))],
            Some(expected),
            "independent slot {s} value mismatch"
        );
    }
    assert_eq!(
        opt_snap.storage[&(BB_IR_TCO_CONTRACT_ADDR, H256::from_low_u64_be(SHARED_SLOT))],
        Some(U256::from(expected_shared)),
        "shared slot must equal exact sum of all 4 conflicting increments"
    );

    // 3. Direct deterministic Block-STM speculative reuse check on the 16-tx independent-only
    //    block: MUST achieve exact 16/16 speculative reuse hits on Core 0!
    {
        let mut indep_store = Store::new("adv_bbir_indep.db", EngineType::InMemory)
            .unwrap_or_else(|e| panic!("create indep store: {e}"));
        indep_store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init indep genesis: {e}"));
        let parent_header = indep_store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("read genesis header: {e}"))
            .unwrap_or_else(|| panic!("missing genesis header"));
        let store_vm_db = StoreVmDatabase::new(indep_store.clone(), parent_header)
            .unwrap_or_else(|e| panic!("StoreVmDatabase: {e}"));
        let mut evm = Evm::new_for_l1(store_vm_db, Arc::new(NativeCrypto));
        let store_for_warm = Arc::clone(&evm.db.store);
        let warmed = Arc::new(WarmedTxs::new(indep_block.body.transactions.len()));
        warmed.set_parent_store(&store_for_warm);

        let warmed_wait = Arc::clone(&warmed);
        let waiter = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while warmed_wait.warmed_count() < N_INDEPENDENT && std::time::Instant::now() < deadline
            {
                std::thread::yield_now();
            }
            warmed_wait.finish();
        });
        let cancelled = AtomicBool::new(false);
        LEVM::warm_block(
            &indep_block,
            store_for_warm,
            VMType::L1,
            &NativeCrypto,
            &cancelled,
            None,
            Some(&warmed),
            false,
            None,
            None,
        )
        .unwrap_or_else(|e| panic!("warm_block indep bb_ir_tco failed: {e}"));
        waiter
            .join()
            .unwrap_or_else(|_| panic!("indep bb_ir_tco warmer waiter thread panicked"));
        assert_eq!(warmed.warmed_count(), N_INDEPENDENT);

        let queue_len = AtomicUsize::new(0);
        let (merkle_tx, _merkle_rx) = std::sync::mpsc::channel();
        let (exec_res, _) = evm
            .execute_block_pipeline(
                &indep_block,
                Some(merkle_tx),
                &queue_len,
                None,
                false,
                Some(&warmed),
            )
            .unwrap_or_else(|e| panic!("execute_block_pipeline indep bb_ir_tco failed: {e}"));
        assert_eq!(exec_res.receipts.len(), N_INDEPENDENT);
        assert_eq!(
            warmed.reused_holds_passed(),
            N_INDEPENDENT,
            "all {N_INDEPENDENT}/{N_INDEPENDENT} independent txs must be speculatively reused"
        );
        assert!(!warmed.is_conflict_circuit_tripped());
    }

    // 4. Direct deterministic Block-STM speculative reuse + conflict resolution check on the
    //    mixed 20-tx block (16 independent + 4 shared-slot conflicting txs).
    let mut direct_store = Store::new("adv_bbir_blockstm.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create direct store: {e}"));
    direct_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init direct genesis: {e}"));
    let parent_header = direct_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("missing genesis header"));
    let store_vm_db = StoreVmDatabase::new(direct_store.clone(), parent_header)
        .unwrap_or_else(|e| panic!("StoreVmDatabase: {e}"));
    let mut evm = Evm::new_for_l1(store_vm_db, Arc::new(NativeCrypto));
    let store_for_warm = Arc::clone(&evm.db.store);
    let warmed = Arc::new(WarmedTxs::new(block.body.transactions.len()));
    warmed.set_parent_store(&store_for_warm);

    let warmed_wait = Arc::clone(&warmed);
    let waiter = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while warmed_wait.warmed_count() < N_TXS && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        warmed_wait.finish();
    });
    let cancelled = AtomicBool::new(false);
    LEVM::warm_block(
        &block,
        store_for_warm,
        VMType::L1,
        &NativeCrypto,
        &cancelled,
        None,
        Some(&warmed),
        false,
        None,
        None,
    )
    .unwrap_or_else(|e| panic!("warm_block bb_ir_tco failed: {e}"));
    waiter
        .join()
        .unwrap_or_else(|_| panic!("bb_ir_tco warmer waiter thread panicked"));
    assert_eq!(warmed.warmed_count(), N_TXS);

    let queue_len = AtomicUsize::new(0);
    let (merkle_tx, _merkle_rx) = std::sync::mpsc::channel();
    let (exec_res, _) = evm
        .execute_block_pipeline(
            &block,
            Some(merkle_tx),
            &queue_len,
            None,
            false,
            Some(&warmed),
        )
        .unwrap_or_else(|e| panic!("execute_block_pipeline bb_ir_tco failed: {e}"));

    assert_eq!(exec_res.receipts, serial_snap.receipts);
    assert_eq!(exec_res.block_gas_used, serial_snap.cumulative_receipt_gas);
    assert!(
        warmed.reused_holds_passed() >= N_INDEPENDENT,
        "Block-STM speculative reuse must reuse >= {N_INDEPENDENT} independent txs, got {}",
        warmed.reused_holds_passed()
    );
    assert!(
        !warmed.is_conflict_circuit_tripped(),
        "conflict circuit breaker must NOT trip on a healthy mixed block"
    );
    if !ethrex_vm::levm_uses_tco_on_shanghai() {
        assert!(
            ethrex_vm::basic_block::is_cached_compiled(code_hash),
            "compiled BB-IR run_dispatch_fast must have compiled and cached bb_ir_tco_contract_code"
        );
    }
}
