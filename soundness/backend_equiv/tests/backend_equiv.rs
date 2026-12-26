#![forbid(unsafe_code)]

//! Cross-backend metamorphic equivalence tests (`P0.G2`).
//!
//! Proves bit-for-bit consensus equivalence across:
//!   1. `EngineType::InMemory`
//!   2. `EngineType::EthrexDbPureRust` (Format v6)
//!   3. `EngineType::EthrexDbPureRust` after clean shutdown & cold restart
//!   4. `EngineType::EthrexDbPureRust` after live multi-block reorg (`A1 -> A2` -> `B1 -> B2 -> B3`)
//!   5. `build_payload` (`StateBranch` preview + competing candidate isolation)
//!   6. `generate_witness_for_blocks` + `ethrex_guest_program::l1::validate_blocks_statelessly`
//!      (including negative 1-bit `state_root` mutation sensitivity)
//!
//! Plus `IraReadArena` forced OFF vs forced ON + `CodeSlab` metadata parity, Amsterdam parallel
//! BAL equivalence, and corrupted `state_root` rejection.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{
    AccountInfo, Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER,
    Genesis, GenesisAccount, Receipt, Transaction, Withdrawal,
    compute_receipts_root_and_logs_bloom, compute_transactions_root,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_guest_program::common::ExecutionError;
use ethrex_guest_program::l1::validate_blocks_statelessly;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_backend_equiv::{
    CODE_FACTORY_ADDR, assert_code_and_metadata_parity, assert_ethrexdb_code_slab_attached,
    code_factory_code, deployed_child_runtime_code, encode_code_probe_call,
    sign_eip7702_authorization, sign_eip7702_tx,
};
use ethrex_soundness_parallel_equiv::{
    CREATE_DESTRUCT_ADDR, FEE_RECIPIENT, NESTED_CALLER_ADDR, PREEXISTING_DESTRUCT_ADDR,
    STORAGE_RW_ADDR, SWEEP_BENEFICIARY, TRANSIENT_BOX_ADDR, TestAccount, build_test_genesis,
    build_two_block_corpus, derive_create_address, encode_nested_call, encode_storage_rw_call,
    encode_u256,
};
use ethrex_storage::api::tables::{BODIES, CANONICAL_BLOCK_HASHES, HEADERS};
use ethrex_storage::{EngineType, Store, StoreConfig};
use ethrex_vm::VmDatabase;

const EMPTY_EOA_ADDR: Address = Address::repeat_byte(0xee);
const WITHDRAWAL_ADDR_1: Address = Address::repeat_byte(0x91);
const WITHDRAWAL_ADDR_2: Address = Address::repeat_byte(0x92);
const COMPETING_WITHDRAWAL_ADDR: Address = Address::repeat_byte(0x93);
const COMPETING_FEE_RECIPIENT: Address = Address::repeat_byte(0xfd);
const ABSENT_CODE_HASH: H256 = H256::repeat_byte(0xde);

#[derive(Debug, PartialEq, Eq)]
struct CrossBackendSnapshot {
    block_hash: H256,
    state_root: H256,
    transactions_root: H256,
    receipts_root: H256,
    logs_bloom: ethrex_common::Bloom,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
    header_gas_used: u64,
    cumulative_receipt_gas: u64,
    tx_count: usize,
    receipts: Vec<Receipt>,
    accounts: BTreeMap<Address, Option<AccountInfo>>,
    storage: BTreeMap<(Address, H256), Option<U256>>,
}

fn small_store_config() -> StoreConfig {
    StoreConfig {
        history_cache_size: 32 * 1024 * 1024,
        ..Default::default()
    }
}

fn build_prague_metamorphic_genesis(accounts: &[TestAccount]) -> Genesis {
    let mut genesis = build_test_genesis("fixtures/genesis/execution-api.json", accounts);
    genesis.alloc.insert(
        CODE_FACTORY_ADDR,
        GenesisAccount {
            code: code_factory_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis
}

async fn capture_snapshot(
    store: &Store,
    block: &Block,
    watched_accounts: &[Address],
    watched_slots: &[(Address, H256)],
) -> CrossBackendSnapshot {
    store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("wait_for_persistence_idle: {e}"));
    let block_num = block.header.number;
    let expected_hash = block.hash();

    let canonical_hash = store
        .get_canonical_block_hash_sync(block_num)
        .unwrap_or_else(|e| panic!("read canonical hash for block {block_num}: {e}"));
    assert_eq!(
        canonical_hash,
        Some(expected_hash),
        "canonical hash at height {block_num} diverged from expected block"
    );

    // Direct backend reads bypass in-memory header/buffer/recent_headers caches and ensure every
    // commitment in the snapshot comes from what this store actually persisted (never copied from
    // the caller's input `Block`).
    let hash_key = expected_hash.encode_to_vec();
    let raw_header = store
        .read(HEADERS, hash_key.clone())
        .unwrap_or_else(|e| panic!("backend read HEADERS {expected_hash:#x}: {e}"))
        .unwrap_or_else(|| panic!("backend HEADERS missing for {expected_hash:#x}"));
    let persisted_hash = ethrex_common::utils::keccak(&raw_header);
    assert_eq!(
        persisted_hash, expected_hash,
        "persisted HEADERS RLP hash disagreed with expected block hash at height {block_num}"
    );
    let stored_header = BlockHeader::decode(&raw_header)
        .unwrap_or_else(|e| panic!("decode persisted header {expected_hash:#x}: {e}"));
    assert_eq!(
        stored_header, block.header,
        "persisted BlockHeader diverged from expected header at height {block_num}"
    );

    let raw_body = store
        .read(BODIES, hash_key)
        .unwrap_or_else(|e| panic!("backend read BODIES {expected_hash:#x}: {e}"))
        .unwrap_or_else(|| panic!("backend BODIES missing for {expected_hash:#x}"));
    let stored_body = BlockBody::decode(&raw_body)
        .unwrap_or_else(|e| panic!("decode persisted body {expected_hash:#x}: {e}"));
    assert_eq!(
        stored_body, block.body,
        "persisted BlockBody diverged from expected body at height {block_num}"
    );
    let computed_txs_root = compute_transactions_root(&stored_body.transactions, &NativeCrypto);
    assert_eq!(
        computed_txs_root, stored_header.transactions_root,
        "recomputed transactions_root disagreed with persisted header at height {block_num}"
    );

    let receipts = store
        .get_receipts_for_block(&persisted_hash)
        .await
        .unwrap_or_else(|e| panic!("read receipts for block {block_num}: {e}"));
    assert_eq!(
        receipts.len(),
        stored_body.transactions.len(),
        "receipt count disagreed with persisted tx count at height {block_num}"
    );
    let (computed_receipts_root, computed_logs_bloom) =
        compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
    assert_eq!(
        computed_receipts_root, stored_header.receipts_root,
        "recomputed receipts_root disagreed with persisted header at height {block_num}"
    );
    assert_eq!(
        computed_logs_bloom, stored_header.logs_bloom,
        "recomputed logs_bloom disagreed with persisted header at height {block_num}"
    );
    // Under Amsterdam EIP-8037 2D gas, `stored_header.gas_used` and `cumulative_receipt_gas`
    // can legitimately differ, so record BOTH persisted values in the cross-backend snapshot.
    let cumulative_receipt_gas = receipts.last().map_or(0, |r| r.cumulative_gas_used);

    let mut accounts = BTreeMap::new();
    for &addr in watched_accounts {
        let info = store
            .get_account_info(block_num, addr)
            .await
            .unwrap_or_else(|e| panic!("get_account_info({block_num}, {addr:?}): {e}"));
        accounts.insert(addr, info);
    }
    let mut storage = BTreeMap::new();
    for &(addr, slot) in watched_slots {
        let val = store
            .get_storage_at(block_num, addr, slot)
            .unwrap_or_else(|e| panic!("get_storage_at({block_num}, {addr:?}, {slot:#x}): {e}"));
        storage.insert((addr, slot), val);
    }
    CrossBackendSnapshot {
        block_hash: persisted_hash,
        state_root: stored_header.state_root,
        transactions_root: computed_txs_root,
        receipts_root: computed_receipts_root,
        logs_bloom: computed_logs_bloom,
        requests_hash: stored_header.requests_hash,
        block_access_list_hash: stored_header.block_access_list_hash,
        header_gas_used: stored_header.gas_used,
        cumulative_receipt_gas,
        tx_count: stored_body.transactions.len(),
        receipts,
        accounts,
        storage,
    }
}

async fn assert_stateless_validation_and_negative_probe(
    label: &str,
    blockchain: &Blockchain,
    blocks: &[Block],
) {
    let witness = blockchain
        .generate_witness_for_blocks(blocks)
        .await
        .unwrap_or_else(|e| panic!("{label}: generate_witness_for_blocks failed: {e}"));

    validate_blocks_statelessly(blocks, witness.clone(), Arc::new(NativeCrypto)).unwrap_or_else(
        |e| panic!("{label}: validate_blocks_statelessly rejected valid batch: {e}"),
    );

    // Negative sensitivity probe: flip 1 bit in the final block's state_root AND clear the
    // cached header hash so the mutated block carries its genuine recomputed hash; stateless
    // validation MUST reject it specifically with `ExecutionError::InvalidFinalStateTrie`.
    let mut corrupted = blocks.to_vec();
    let last = corrupted
        .last_mut()
        .unwrap_or_else(|| panic!("{label}: blocks slice must be non-empty"));
    let orig_hash = last.hash();
    let mut bad_root = last.header.state_root.0;
    bad_root[0] ^= 0x01;
    last.header.state_root = H256::from(bad_root);
    last.header.hash = Default::default();
    assert_ne!(
        last.hash(),
        orig_hash,
        "{label}: corrupted block must recompute a distinct block hash"
    );
    match validate_blocks_statelessly(&corrupted, witness, Arc::new(NativeCrypto)) {
        Err(ExecutionError::InvalidFinalStateTrie) => {}
        Ok(()) => panic!("{label}: stateless guest VACUOUSLY ACCEPTED corrupted state_root"),
        Err(other) => {
            panic!("{label}: expected ExecutionError::InvalidFinalStateTrie, got: {other:?}")
        }
    }
}

struct PragueCorpus {
    genesis: Genesis,
    b1: Block,
    b2: Block,
    b3: Block,
    b2_txs: Vec<Transaction>,
    b2_args: BuildPayloadArgs,
    a1: Block,
    a2: Block,
    watched_accounts: Vec<Address>,
    watched_slots: Vec<(Address, H256)>,
    expected_codes: Vec<(&'static str, H256, Vec<u8>)>,
    delegation_code_hash: H256,
    deployed_child: Address,
    delegated_eoa: Address,
}

impl PragueCorpus {
    fn expected_code_refs(&self) -> Vec<(&str, H256, &[u8])> {
        self.expected_codes
            .iter()
            .map(|(name, hash, bytes)| (*name, *hash, bytes.as_slice()))
            .collect()
    }
}

async fn build_prague_three_block_and_fork_corpus() -> PragueCorpus {
    let s0 = TestAccount::from_seed_byte(1);
    let s1 = TestAccount::from_seed_byte(2);
    let s2 = TestAccount::from_seed_byte(3);
    let delegated = TestAccount::from_seed_byte(4);
    let accounts = [s0.clone(), s1.clone(), s2.clone(), delegated.clone()];
    let genesis = build_prague_metamorphic_genesis(&accounts);
    let chain_id = genesis.config.chain_id;

    let mut builder_store = Store::new("", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("in-memory builder store: {e}"));
    builder_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("in-memory add_initial_state: {e}"));
    let builder_bc = Blockchain::default_with_store(builder_store.clone());

    let genesis_header = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("genesis header missing"));
    let genesis_hash = genesis_header.hash();

    let deployed_child = derive_create_address(CODE_FACTORY_ADDR, 1);

    // Block B1: SSTORE writes + reverts + transient storage + EIP-6780 CREATE/SELFDESTRUCT +
    // fresh CREATE child contract + EIP-7702 delegation of `delegated` -> `STORAGE_RW_ADDR` +
    // call through `delegated` + withdrawal.
    let auth_delegate = sign_eip7702_authorization(&delegated, chain_id, STORAGE_RW_ADDR, 0);
    let b1_txs = vec![
        // Write slot 7 = 0x11, slot 8 = 0x55
        s0.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, 0x11),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 8, 0x55),
            500_000,
        ),
        // Top-level revert (must NOT persist slot 7 = 0x99)
        s2.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(2, 7, 0x99),
            500_000,
        ),
        // Nested call success + nested call revert
        s0.sign_eip1559(
            chain_id,
            1,
            NESTED_CALLER_ADDR,
            U256::zero(),
            encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(1, 7, 0x22)),
            1_000_000,
        ),
        s1.sign_eip1559(
            chain_id,
            1,
            NESTED_CALLER_ADDR,
            U256::zero(),
            encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(2, 8, 0x77)),
            1_000_000,
        ),
        // Transient TSTORE/TLOAD
        s2.sign_eip1559(
            chain_id,
            1,
            TRANSIENT_BOX_ADDR,
            U256::zero(),
            encode_u256(0xaaaa),
            500_000,
        ),
        // EIP-6780 same-tx CREATE + SELFDESTRUCT & preexisting SELFDESTRUCT
        s0.sign_eip1559(
            chain_id,
            2,
            CREATE_DESTRUCT_ADDR,
            U256::from(500u64),
            vec![],
            1_000_000,
        ),
        s1.sign_eip1559(
            chain_id,
            2,
            PREEXISTING_DESTRUCT_ADDR,
            U256::zero(),
            vec![],
            500_000,
        ),
        // Deploy fresh child contract via CREATE (CodeSlab + ACCOUNT_CODE_METADATA!)
        s2.sign_eip1559(
            chain_id,
            2,
            CODE_FACTORY_ADDR,
            U256::zero(),
            vec![0u8; 32],
            1_000_000,
        ),
        // EIP-7702 SetCode delegation + invoke delegated EOA to write its own slot 9 = 0x7702
        sign_eip7702_tx(
            &s0,
            chain_id,
            3,
            delegated.address,
            U256::zero(),
            encode_storage_rw_call(0, 9, 0x7702),
            1_000_000,
            vec![auth_delegate],
        ),
    ];

    let b1_args = BuildPayloadArgs {
        parent: genesis_hash,
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(0x11),
        withdrawals: Some(vec![Withdrawal {
            index: 0,
            validator_index: 1,
            address: WITHDRAWAL_ADDR_1,
            amount: 1_500_000,
        }]),
        beacon_root: Some(H256::repeat_byte(0xa1)),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let b1_tpl = create_payload(&b1_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B1: {e}"));
    let b1 = builder_bc
        .build_payload_with_transactions(b1_tpl, b1_txs)
        .unwrap_or_else(|e| panic!("build B1: {e}"))
        .payload;
    builder_bc
        .add_block(b1.clone())
        .unwrap_or_else(|e| panic!("builder add B1: {e}"));

    // Block B2: Clear slot 8 to ZERO (storage trie deletion / branch collapse!), mutate slot 7,
    // probe EXTCODESIZE/EXTCODEHASH on deployed child & delegated EOA & empty EOA, withdrawal.
    let b2_txs = vec![
        s0.sign_eip1559(
            chain_id,
            4,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 8, 0x00), // clear slot 8 -> 0!
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            3,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 7, 0x10),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            3,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(deployed_child),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            4,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(EMPTY_EOA_ADDR),
            500_000,
        ),
        // Probe delegated EOA LAST in B2 so slot 3 == 23 and slot 4 == keccak(0xef0100 ++ target)
        // right before B3 clears delegation (making B3's slot 3/4 transition strictly non-vacuous!).
        s0.sign_eip1559(
            chain_id,
            5,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(delegated.address),
            500_000,
        ),
    ];
    let b2_args = BuildPayloadArgs {
        parent: b1.hash(),
        timestamp: b1.header.timestamp + 12,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(0x22),
        withdrawals: Some(vec![Withdrawal {
            index: 1,
            validator_index: 2,
            address: WITHDRAWAL_ADDR_2,
            amount: 2_500_000,
        }]),
        beacon_root: Some(H256::repeat_byte(0xa2)),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let b2_tpl = create_payload(&b2_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B2: {e}"));
    let b2 = builder_bc
        .build_payload_with_transactions(b2_tpl, b2_txs.clone())
        .unwrap_or_else(|e| panic!("build B2: {e}"))
        .payload;
    builder_bc
        .add_block(b2.clone())
        .unwrap_or_else(|e| panic!("builder add B2: {e}"));

    // Block B3: Recreate previously cleared slot 8 = 0xbeef, clear EIP-7702 delegation back to
    // Address::zero() (empty code!), probe delegated EOA after clear, and call deployed child.
    let auth_clear = sign_eip7702_authorization(&delegated, chain_id, Address::zero(), 1);
    let b3_txs = vec![
        s0.sign_eip1559(
            chain_id,
            6,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 8, 0xbeef), // recreate slot 8!
            500_000,
        ),
        sign_eip7702_tx(
            &s1,
            chain_id,
            5,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(delegated.address),
            500_000,
            vec![auth_clear],
        ),
        s2.sign_eip1559(
            chain_id,
            4,
            deployed_child,
            U256::from(1234u64),
            vec![],
            200_000,
        ),
    ];
    let b3_args = BuildPayloadArgs {
        parent: b2.hash(),
        timestamp: b2.header.timestamp + 12,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(0x33),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::repeat_byte(0xa3)),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let b3_tpl = create_payload(&b3_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B3: {e}"));
    let b3 = builder_bc
        .build_payload_with_transactions(b3_tpl, b3_txs)
        .unwrap_or_else(|e| panic!("build B3: {e}"))
        .payload;

    // Competing fork A1 -> A2 from genesis with distinct storage/balances/deployments to verify
    // reorg wipes every trace of competing fork state.
    let mut fork_store = Store::new("", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("in-memory fork store: {e}"));
    fork_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("fork add_initial_state: {e}"));
    let fork_bc = Blockchain::default_with_store(fork_store.clone());

    let a1_txs = vec![
        s0.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, 0xdead),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 99, 0xbad1),
            500_000,
        ),
    ];
    let a1_args = BuildPayloadArgs {
        parent: genesis_hash,
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: COMPETING_FEE_RECIPIENT,
        random: H256::repeat_byte(0xf1),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::repeat_byte(0xe1)),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let a1_tpl = create_payload(&a1_args, &fork_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload A1: {e}"));
    let a1 = fork_bc
        .build_payload_with_transactions(a1_tpl, a1_txs)
        .unwrap_or_else(|e| panic!("build A1: {e}"))
        .payload;
    fork_bc
        .add_block(a1.clone())
        .unwrap_or_else(|e| panic!("fork add A1: {e}"));

    let a2_txs = vec![s2.sign_eip1559(
        chain_id,
        0,
        STORAGE_RW_ADDR,
        U256::zero(),
        encode_storage_rw_call(0, 99, 0xbad2),
        500_000,
    )];
    let a2_args = BuildPayloadArgs {
        parent: a1.hash(),
        timestamp: a1.header.timestamp + 12,
        fee_recipient: COMPETING_FEE_RECIPIENT,
        random: H256::repeat_byte(0xf2),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::repeat_byte(0xe2)),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let a2_tpl = create_payload(&a2_args, &fork_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload A2: {e}"));
    let a2 = fork_bc
        .build_payload_with_transactions(a2_tpl, a2_txs)
        .unwrap_or_else(|e| panic!("build A2: {e}"))
        .payload;

    let watched_accounts = vec![
        s0.address,
        s1.address,
        s2.address,
        delegated.address,
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
        TRANSIENT_BOX_ADDR,
        CREATE_DESTRUCT_ADDR,
        PREEXISTING_DESTRUCT_ADDR,
        SWEEP_BENEFICIARY,
        CODE_FACTORY_ADDR,
        deployed_child,
        EMPTY_EOA_ADDR,
        FEE_RECIPIENT,
        COMPETING_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_1,
        WITHDRAWAL_ADDR_2,
        COMPETING_WITHDRAWAL_ADDR,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(99)),
        (NESTED_CALLER_ADDR, H256::from_low_u64_be(0)),
        (NESTED_CALLER_ADDR, H256::from_low_u64_be(1)),
        (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(0)),
        (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(1)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(0)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(1)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(2)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(3)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(4)),
        (delegated.address, H256::from_low_u64_be(9)),
    ];

    let mut delegation_designator = vec![0xef, 0x01, 0x00];
    delegation_designator.extend_from_slice(STORAGE_RW_ADDR.as_bytes());
    let delegation_code_hash = ethrex_common::utils::keccak(&delegation_designator);
    let child_code = deployed_child_runtime_code();
    let factory_code = code_factory_code().to_vec();
    let expected_codes = vec![
        (
            "deployed_child",
            ethrex_common::utils::keccak(&child_code),
            child_code,
        ),
        (
            "code_factory",
            ethrex_common::utils::keccak(&factory_code),
            factory_code,
        ),
        (
            "eip7702_delegation_designator",
            delegation_code_hash,
            delegation_designator,
        ),
    ];

    PragueCorpus {
        genesis,
        b1,
        b2,
        b3,
        b2_txs,
        b2_args,
        a1,
        a2,
        watched_accounts,
        watched_slots,
        expected_codes,
        delegation_code_hash,
        deployed_child,
        delegated_eoa: delegated.address,
    }
}

/// Seals `store` up to its canonical tip, so that reopening it finds the tip's state on disk. A
/// shutdown leaves the last 128 blocks unsealed, for them to be replayed and still be reorgable.
fn seal_canonical_tip(store: &Store) {
    let tip = store
        .get_latest_block_number()
        .unwrap_or_else(|e| panic!("latest block: {e}"));
    let hash = store
        .get_canonical_block_hash_sync(tip)
        .unwrap_or_else(|e| panic!("canonical hash of B{tip}: {e}"))
        .unwrap_or_else(|| panic!("missing canonical hash of B{tip}"));
    store
        .checkpoint_inline_merkle_v2_through(hash)
        .unwrap_or_else(|e| panic!("checkpoint B{tip}: {e}"));
}

/// 6-way Cross-Backend Metamorphic Equivalence Suite (`P0.G2`):
///   1. in-memory MPT execution (`EngineType::InMemory`)
///   2. EthrexDB v6 execution (`EngineType::EthrexDbPureRust`)
///   3. EthrexDB v6 after clean shutdown & cold restart + follow-up block B3
///   4. EthrexDB v6 after live multi-block reorg (`A1 -> A2` -> `B1 -> B2 -> B3`)
///   5. `build_payload` (`StateBranch` preview) + competing-candidate isolation
///   6. Guest-program stateless validation (`generate_witness_for_blocks` +
///      `validate_blocks_statelessly` + negative 1-bit `state_root` mutation probe)
#[tokio::test]
async fn six_way_cross_backend_metamorphic_equivalence_prague() {
    let corpus = build_prague_three_block_and_fork_corpus().await;

    // --- 1. Reference: in-memory MPT execution across B1 -> B2 -> B3 ---
    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = Store::new_with_config(
        serial_mpt_dir.path(),
        EngineType::InMemory,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open in-memory MPT: {e}"));
    serial_mpt_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init in-memory MPT: {e}"));
    let genesis_hash = serial_mpt_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();
    let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone())
        .with_flat_state_cache(FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        });

    let mut serial_mpt_snaps = Vec::with_capacity(3);
    for blk in [&corpus.b1, &corpus.b2, &corpus.b3] {
        serial_mpt_bc
            .add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("in-memory MPT import block {}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("in-memory MPT FCU block {}: {e}", blk.header.number));
        serial_mpt_snaps.push(
            capture_snapshot(
                &serial_mpt_store,
                blk,
                &corpus.watched_accounts,
                &corpus.watched_slots,
            )
            .await,
        );
    }

    // Ground-truth semantic checks so tests can never pass vacuously.
    // B1 tx 2 is an intentional top-level revert; every other transaction in B1, B2, and B3 MUST succeed.
    for (idx, snap) in serial_mpt_snaps.iter().enumerate() {
        assert!(
            !snap.receipts.is_empty(),
            "block {} must contain transactions",
            idx + 1
        );
        for (tx_idx, receipt) in snap.receipts.iter().enumerate() {
            let expect_success = !(idx == 0 && tx_idx == 2);
            assert_eq!(
                receipt.succeeded,
                expect_success,
                "block {} tx {} unexpected receipt.succeeded (expected {expect_success})",
                idx + 1,
                tx_idx
            );
        }
    }
    assert_eq!(
        serial_mpt_snaps[0].storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))],
        Some(U256::from(0x55u64))
    );
    assert_eq!(
        serial_mpt_snaps[1].storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))],
        None,
        "B2 must clear slot 8 to zero"
    );
    assert_eq!(
        serial_mpt_snaps[2].storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))],
        Some(U256::from(0xbeefu64)),
        "B3 must recreate previously cleared slot 8"
    );
    assert_eq!(
        serial_mpt_snaps[0].storage[&(CODE_FACTORY_ADDR, H256::from_low_u64_be(1))],
        Some(U256::from(deployed_child_runtime_code().len() as u64)),
        "B1 must deploy child contract with exact runtime bytecode length"
    );
    assert_eq!(
        serial_mpt_snaps[0].storage[&(corpus.delegated_eoa, H256::from_low_u64_be(9))],
        Some(U256::from(0x7702u64)),
        "B1 EIP-7702 delegation must execute SSTORE in delegated EOA storage"
    );
    // Explicit EIP-7702 authority nonce & code_hash lifecycle across B1 -> B2 -> B3:
    let b1_auth = serial_mpt_snaps[0].accounts[&corpus.delegated_eoa]
        .as_ref()
        .unwrap_or_else(|| panic!("B1 delegated_eoa missing"));
    assert_eq!(b1_auth.nonce, 1, "B1 authority nonce must increment to 1");
    assert_eq!(
        b1_auth.code_hash, corpus.delegation_code_hash,
        "B1 authority must carry EIP-7702 delegation code_hash"
    );
    let b2_auth = serial_mpt_snaps[1].accounts[&corpus.delegated_eoa]
        .as_ref()
        .unwrap_or_else(|| panic!("B2 delegated_eoa missing"));
    assert_eq!(b2_auth.nonce, 1, "B2 authority nonce must remain 1");
    assert_eq!(
        b2_auth.code_hash, corpus.delegation_code_hash,
        "B2 authority must keep EIP-7702 delegation code_hash"
    );
    assert_eq!(
        serial_mpt_snaps[1].storage[&(CODE_FACTORY_ADDR, H256::from_low_u64_be(3))],
        Some(U256::from(23u64)),
        "B2 final probe of delegated_eoa must record EXTCODESIZE == 23"
    );
    assert_eq!(
        serial_mpt_snaps[1].storage[&(CODE_FACTORY_ADDR, H256::from_low_u64_be(4))],
        Some(U256::from_big_endian(
            corpus.delegation_code_hash.as_bytes()
        )),
        "B2 final probe of delegated_eoa must record EXTCODEHASH == delegation_code_hash"
    );
    let b3_auth = serial_mpt_snaps[2].accounts[&corpus.delegated_eoa]
        .as_ref()
        .unwrap_or_else(|| panic!("B3 delegated_eoa missing"));
    assert_eq!(
        b3_auth.nonce, 2,
        "B3 clearing authorization must increment authority nonce to 2"
    );
    assert_eq!(
        b3_auth.code_hash, *EMPTY_KECCAK_HASH,
        "B3 clearing authorization must restore EMPTY_KECCAK_HASH on authority"
    );
    assert_eq!(
        serial_mpt_snaps[2].storage[&(CODE_FACTORY_ADDR, H256::from_low_u64_be(3))],
        None,
        "B3 clearing EIP-7702 delegation must transition factory slot 3 from 23 -> 0"
    );
    assert_eq!(
        serial_mpt_snaps[2].storage[&(CODE_FACTORY_ADDR, H256::from_low_u64_be(4))],
        Some(U256::from_big_endian(EMPTY_KECCAK_HASH.as_bytes())),
        "B3 clearing EIP-7702 delegation must transition factory slot 4 to EMPTY_KECCAK_HASH (funded cleared EOA != nonexistent)"
    );

    // --- 2 & 3. EthrexDB v6 execution (B1 -> B2), competing build_payload preview on B1,
    //            clean shutdown, cold restart, and follow-up B3 ---
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("ethrexdb tempdir: {e}"));
    let built_b2_from_edb: Block;
    {
        let mut edb_store = Store::new_with_config(
            edb_dir.path(),
            EngineType::EthrexDbPureRust,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("open EthrexDbHybrid: {e}"));
        assert!(edb_store.is_inline_merkle_v2());
        edb_store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init EthrexDbHybrid: {e}"));
        let edb_bc = Blockchain::default_with_store(edb_store.clone());

        // Import & FCU B1
        edb_bc
            .add_block_pipeline(corpus.b1.clone(), None)
            .unwrap_or_else(|e| panic!("EthrexDB import B1: {e}"));
        apply_fork_choice_with_deep_reorg(&edb_bc, corpus.b1.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("EthrexDB FCU B1: {e}"));
        let edb_snap_b1 = capture_snapshot(
            &edb_store,
            &corpus.b1,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;
        assert_eq!(
            edb_snap_b1, serial_mpt_snaps[0],
            "EthrexDB B1 != in-memory MPT B1"
        );

        // --- 5. Competing build_payload (P1-11 StateBranch) isolation on B1 ---
        let expected_b1_head = Some((1, corpus.b1.hash(), corpus.b1.header.state_root));
        let head_before_build = edb_store.inline_merkle_v2_head_block();
        assert_eq!(
            head_before_build, expected_b1_head,
            "EthrexDB head before build_payload must equal exact B1 tuple"
        );
        let mut competing_withdrawals = corpus.b2_args.withdrawals.clone().unwrap_or_default();
        competing_withdrawals.push(Withdrawal {
            index: 99,
            validator_index: 99,
            address: COMPETING_WITHDRAWAL_ADDR,
            amount: 7_777_777,
        });
        // Keep fee_recipient identical so the extra withdrawal is the SOLE state-changing
        // difference between the discarded candidate and canonical B2.
        let competing_args = BuildPayloadArgs {
            parent: corpus.b2_args.parent,
            timestamp: corpus.b2_args.timestamp,
            fee_recipient: corpus.b2_args.fee_recipient,
            random: H256::repeat_byte(0xcc),
            withdrawals: Some(competing_withdrawals),
            beacon_root: corpus.b2_args.beacon_root,
            slot_number: corpus.b2_args.slot_number,
            version: corpus.b2_args.version,
            elasticity_multiplier: corpus.b2_args.elasticity_multiplier,
            gas_ceil: corpus.b2_args.gas_ceil,
        };
        let competing_tpl = create_payload(&competing_args, &edb_store, Bytes::new())
            .unwrap_or_else(|e| panic!("create competing payload on B1: {e}"));
        let competing_built = edb_bc
            .build_payload_with_transactions(competing_tpl, corpus.b2_txs.clone())
            .unwrap_or_else(|e| panic!("build competing payload on B1: {e}"))
            .payload;
        assert!(
            competing_built
                .body
                .withdrawals
                .as_ref()
                .is_some_and(|ws| ws.iter().any(|w| w.address == COMPETING_WITHDRAWAL_ADDR)),
            "competing payload must include the unique COMPETING_WITHDRAWAL_ADDR withdrawal"
        );
        assert_ne!(
            competing_built.header.state_root, corpus.b1.header.state_root,
            "competing payload must advance state_root beyond parent B1"
        );
        assert_ne!(
            competing_built.header.state_root, corpus.b2.header.state_root,
            "competing payload must produce distinct state_root from canonical B2"
        );
        // Discarding competing candidate MUST leave canonical EthrexDB head & state untouched!
        assert_eq!(
            edb_store.inline_merkle_v2_head_block(),
            expected_b1_head,
            "discarded build_payload mutated canonical EthrexDB head"
        );
        assert_eq!(
            capture_snapshot(
                &edb_store,
                &corpus.b1,
                &corpus.watched_accounts,
                &corpus.watched_slots,
            )
            .await,
            serial_mpt_snaps[0],
            "discarded competing build_payload leaked mutations into B1 state"
        );
        assert_eq!(
            edb_store
                .get_account_info(1, COMPETING_WITHDRAWAL_ADDR)
                .await
                .unwrap_or_else(|e| panic!("check competing withdrawal leak: {e}")),
            None,
            "discarded competing withdrawal leaked into canonical B1 state"
        );

        // Now build canonical B2 via build_payload on EthrexDB and verify bit-identical match
        // AND verify this preview ALSO does not publish before explicit import!
        let canonical_tpl = create_payload(&corpus.b2_args, &edb_store, Bytes::new())
            .unwrap_or_else(|e| panic!("create canonical B2 payload on EthrexDB: {e}"));
        built_b2_from_edb = edb_bc
            .build_payload_with_transactions(canonical_tpl, corpus.b2_txs.clone())
            .unwrap_or_else(|e| panic!("build canonical B2 payload on EthrexDB: {e}"))
            .payload;
        assert_ne!(
            built_b2_from_edb.header.state_root, corpus.b1.header.state_root,
            "canonical B2 build_payload must advance state_root beyond parent B1"
        );
        assert_eq!(
            edb_store.inline_merkle_v2_head_block(),
            expected_b1_head,
            "canonical build_payload preview must NOT advance canonical EthrexDB head before import"
        );
        assert_eq!(
            capture_snapshot(
                &edb_store,
                &corpus.b1,
                &corpus.watched_accounts,
                &corpus.watched_slots,
            )
            .await,
            serial_mpt_snaps[0],
            "canonical build_payload preview leaked mutations into B1 before import"
        );
        assert_eq!(
            built_b2_from_edb.header.state_root, corpus.b2.header.state_root,
            "build_payload(EthrexDB) state_root != reference B2"
        );
        assert_eq!(
            built_b2_from_edb.header.receipts_root, corpus.b2.header.receipts_root,
            "build_payload(EthrexDB) receipts_root != reference B2"
        );
        assert_eq!(
            built_b2_from_edb.header.logs_bloom, corpus.b2.header.logs_bloom,
            "build_payload(EthrexDB) logs_bloom != reference B2"
        );
        assert_eq!(
            built_b2_from_edb.header.requests_hash, corpus.b2.header.requests_hash,
            "build_payload(EthrexDB) requests_hash != reference B2"
        );
        assert_eq!(
            built_b2_from_edb.hash(),
            corpus.b2.hash(),
            "build_payload(EthrexDB) block_hash != reference B2"
        );

        // Import the EthrexDB-produced B2 block & FCU
        edb_bc
            .add_block_pipeline(built_b2_from_edb.clone(), None)
            .unwrap_or_else(|e| panic!("EthrexDB import built B2: {e}"));
        apply_fork_choice_with_deep_reorg(
            &edb_bc,
            built_b2_from_edb.hash(),
            genesis_hash,
            genesis_hash,
        )
        .await
        .unwrap_or_else(|e| panic!("EthrexDB FCU B2: {e}"));
        let edb_snap_b2 = capture_snapshot(
            &edb_store,
            &built_b2_from_edb,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;
        assert_eq!(
            edb_snap_b2, serial_mpt_snaps[1],
            "EthrexDB B2 != in-memory MPT B2"
        );
        assert_eq!(edb_store.ira_pin_counts(), (0, 0));

        // --- 6a. Stateless witness validation on EthrexDB B1 & built B2 ---
        assert_stateless_validation_and_negative_probe(
            "EthrexDB B1",
            &edb_bc,
            std::slice::from_ref(&corpus.b1),
        )
        .await;
        assert_stateless_validation_and_negative_probe(
            "EthrexDB build_payload B2",
            &edb_bc,
            std::slice::from_ref(&built_b2_from_edb),
        )
        .await;

        drop(edb_bc);
        seal_canonical_tip(&edb_store);
        edb_store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("EthrexDB clean shutdown: {e}"));
    }

    // --- 3. Reopen EthrexDB cold from disk, verify B2 persistence, execute B3 & prove parity ---
    {
        let mut reopened_edb = Store::new_with_config(
            edb_dir.path(),
            EngineType::EthrexDbPureRust,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("reopen EthrexDbHybrid after shutdown: {e}"));
        reopened_edb
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("reopened EthrexDB add_initial_state: {e}"));
        assert_eq!(
            reopened_edb.inline_merkle_v2_head_block(),
            Some((
                2,
                built_b2_from_edb.hash(),
                built_b2_from_edb.header.state_root
            )),
            "reopened EthrexDB durable head must match B2"
        );
        let reopened_snap_b2 = capture_snapshot(
            &reopened_edb,
            &built_b2_from_edb,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;
        assert_eq!(
            reopened_snap_b2, serial_mpt_snaps[1],
            "reopened EthrexDB B2 state != in-memory MPT B2"
        );
        let expected_codes = corpus.expected_code_refs();
        assert_ethrexdb_code_slab_attached(
            "reopened EthrexDB after B2",
            edb_dir.path(),
            &reopened_edb,
        );
        assert_code_and_metadata_parity(
            "reopened EthrexDB vs in-memory MPT after B2",
            &reopened_edb,
            &serial_mpt_store,
            &expected_codes,
            &[ABSENT_CODE_HASH],
        );

        let reopened_bc = Blockchain::default_with_store(reopened_edb.clone());
        reopened_bc
            .add_block_pipeline(corpus.b3.clone(), None)
            .unwrap_or_else(|e| panic!("reopened EthrexDB import B3: {e}"));
        apply_fork_choice_with_deep_reorg(
            &reopened_bc,
            corpus.b3.hash(),
            genesis_hash,
            genesis_hash,
        )
        .await
        .unwrap_or_else(|e| panic!("reopened EthrexDB FCU B3: {e}"));
        let reopened_snap_b3 = capture_snapshot(
            &reopened_edb,
            &corpus.b3,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;
        assert_eq!(
            reopened_snap_b3, serial_mpt_snaps[2],
            "reopened EthrexDB B3 != in-memory MPT B3"
        );
        assert_code_and_metadata_parity(
            "reopened EthrexDB vs in-memory MPT after B3",
            &reopened_edb,
            &serial_mpt_store,
            &expected_codes,
            &[ABSENT_CODE_HASH],
        );
        assert_eq!(reopened_edb.ira_pin_counts(), (0, 0));

        // --- 6b. Stateless witness validation on reopened B3 + in-memory MPT full 3-block batch ---
        assert_stateless_validation_and_negative_probe(
            "Reopened EthrexDB B3",
            &reopened_bc,
            std::slice::from_ref(&corpus.b3),
        )
        .await;
        assert_stateless_validation_and_negative_probe(
            "in-memory MPT full batch [B1, B2, B3]",
            &serial_mpt_bc,
            &[corpus.b1.clone(), corpus.b2.clone(), corpus.b3.clone()],
        )
        .await;

        drop(reopened_bc);
        reopened_edb
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("reopened EthrexDB shutdown: {e}"));
    }

    // --- 4. EthrexDB v6 after live multi-block reorg (A1 -> A2 -> reorg to B1 -> B2 -> B3) ---
    {
        let reorg_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("reorg tempdir: {e}"));
        let mut reorg_edb = Store::new_with_config(
            reorg_dir.path(),
            EngineType::EthrexDbPureRust,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("open reorg EthrexDbHybrid: {e}"));
        reorg_edb
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init reorg EthrexDbHybrid: {e}"));
        let reorg_bc = Blockchain::default_with_store(reorg_edb.clone());

        // First establish competing canonical fork A1 -> A2
        for fork_blk in [&corpus.a1, &corpus.a2] {
            reorg_bc
                .add_block_pipeline(fork_blk.clone(), None)
                .unwrap_or_else(|e| panic!("EthrexDB import fork {}: {e}", fork_blk.header.number));
            apply_fork_choice_with_deep_reorg(
                &reorg_bc,
                fork_blk.hash(),
                genesis_hash,
                genesis_hash,
            )
            .await
            .unwrap_or_else(|e| panic!("EthrexDB FCU fork {}: {e}", fork_blk.header.number));
        }
        // Verify A2 poison slot 99 = 0xbad2 is live before reorg.
        assert_eq!(
            reorg_edb
                .get_storage_at(2, STORAGE_RW_ADDR, H256::from_low_u64_be(99))
                .unwrap_or_else(|e| panic!("read A2 poison slot: {e}")),
            Some(U256::from(0xbad2u64))
        );

        // Now import canonical B1 -> B2 -> B3 and switch FCU to B3!
        for blk in [&corpus.b1, &corpus.b2, &corpus.b3] {
            reorg_bc
                .add_block_pipeline(blk.clone(), None)
                .unwrap_or_else(|e| panic!("EthrexDB reorg import {}: {e}", blk.header.number));
        }
        apply_fork_choice_with_deep_reorg(&reorg_bc, corpus.b3.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("EthrexDB FCU reorg to B3: {e}"));

        // Verify EVERY canonical height (1, 2, 3) switched cleanly from A1/A2 to B1/B2/B3
        // via BOTH the public canonical lookup AND direct backend CANONICAL_BLOCK_HASHES reads.
        reorg_edb
            .wait_for_persistence_idle()
            .await
            .unwrap_or_else(|e| panic!("wait_for_persistence_idle after reorg: {e}"));
        for (height, expected_blk) in [(1u64, &corpus.b1), (2u64, &corpus.b2), (3u64, &corpus.b3)] {
            let expected_hash = expected_blk.hash();
            assert_eq!(
                reorg_edb
                    .get_canonical_block_hash_sync(height)
                    .unwrap_or_else(|e| panic!("reorg canonical hash height {height}: {e}")),
                Some(expected_hash),
                "post-reorg canonical hash mismatch at height {height}"
            );
            let raw_canon = reorg_edb
                .read(CANONICAL_BLOCK_HASHES, height.to_le_bytes().to_vec())
                .unwrap_or_else(|e| panic!("backend read CANONICAL_BLOCK_HASHES({height}): {e}"))
                .unwrap_or_else(|| panic!("missing CANONICAL_BLOCK_HASHES row at height {height}"));
            let decoded_canon = H256::decode(&raw_canon)
                .unwrap_or_else(|e| panic!("decode CANONICAL_BLOCK_HASHES({height}): {e}"));
            assert_eq!(
                decoded_canon, expected_hash,
                "post-reorg raw backend CANONICAL_BLOCK_HASHES mismatch at height {height}"
            );
        }

        let reorg_snap_b3 = capture_snapshot(
            &reorg_edb,
            &corpus.b3,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;
        assert_eq!(
            reorg_snap_b3, serial_mpt_snaps[2],
            "post-reorg EthrexDB B3 != in-memory MPT B3"
        );
        assert_eq!(
            reorg_snap_b3.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(99))],
            None,
            "reorg leaked stale A2 poison slot 99"
        );
        let expected_codes = corpus.expected_code_refs();
        assert_ethrexdb_code_slab_attached(
            "post-reorg EthrexDB after B3",
            reorg_dir.path(),
            &reorg_edb,
        );
        assert_code_and_metadata_parity(
            "post-reorg EthrexDB vs in-memory MPT after B3",
            &reorg_edb,
            &serial_mpt_store,
            &expected_codes,
            &[ABSENT_CODE_HASH],
        );
        assert_eq!(reorg_edb.ira_pin_counts(), (0, 0));

        // --- 6c. Stateless witness validation on post-reorg EthrexDB tip B3 ---
        assert_stateless_validation_and_negative_probe(
            "Post-reorg EthrexDB B3",
            &reorg_bc,
            std::slice::from_ref(&corpus.b3),
        )
        .await;

        drop(reorg_bc);
        reorg_edb
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("reorg EthrexDB shutdown: {e}"));
    }

    drop(serial_mpt_bc);
    serial_mpt_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT shutdown: {e}"));
}

/// Verifies `IraReadArena` forced OFF vs forced ON + `CodeSlab` `ACCOUNT_CODE_METADATA` parity
/// against in-memory MPT across multi-tx Prague blocks (including fresh contract deployment, EIP-7702
/// delegation, `EXTCODESIZE`/`EXTCODEHASH` probes, storage clears/recreates, and cold restart),
/// plus non-vacuous Ira activity and `(0, 0)` pin leak checks.
#[tokio::test]
async fn ira_read_arena_on_vs_off_and_codeslab_metadata_parity_on_ethrexdb() {
    let corpus = build_prague_three_block_and_fork_corpus().await;

    let dir_rocks = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let dir_off = tempfile::tempdir().unwrap_or_else(|e| panic!("ira-off tempdir: {e}"));
    let dir_on = tempfile::tempdir().unwrap_or_else(|e| panic!("ira-on tempdir: {e}"));

    let mut store_rocks =
        Store::new_with_config(dir_rocks.path(), EngineType::InMemory, small_store_config())
            .unwrap_or_else(|e| panic!("open in-memory MPT: {e}"));
    let mut store_off = Store::new_with_config(
        dir_off.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open EthrexDB Ira-OFF: {e}"));
    let mut store_on = Store::new_with_config(
        dir_on.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open EthrexDB Ira-ON: {e}"));

    for (name, s) in [
        ("serial_mpt", &mut store_rocks),
        ("ira_off", &mut store_off),
        ("ira_on", &mut store_on),
    ] {
        s.add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init {name}: {e}"));
    }

    // Explicitly force IraReadArena OFF on `store_off` and ON + recommended on `store_on`.
    store_off.set_ira_arena_override(Some(false), Some(false));
    store_on.set_ira_arena_override(Some(true), Some(true));

    let genesis_hash = store_rocks
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();

    let bc_rocks = Blockchain::default_with_store(store_rocks.clone());
    let bc_off = Blockchain::default_with_store(store_off.clone());
    let bc_on = Blockchain::default_with_store(store_on.clone());

    for blk in [&corpus.b1, &corpus.b2, &corpus.b3] {
        for (name, bc) in [
            ("serial_mpt", &bc_rocks),
            ("ira_off", &bc_off),
            ("ira_on", &bc_on),
        ] {
            bc.add_block_pipeline(blk.clone(), None)
                .unwrap_or_else(|e| panic!("{name} import block {}: {e}", blk.header.number));
            apply_fork_choice_with_deep_reorg(bc, blk.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("{name} FCU block {}: {e}", blk.header.number));
        }

        let snap_rocks = capture_snapshot(
            &store_rocks,
            blk,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;
        let snap_off = capture_snapshot(
            &store_off,
            blk,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;
        let snap_on = capture_snapshot(
            &store_on,
            blk,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;

        assert_eq!(
            snap_off, snap_rocks,
            "Ira-OFF != in-memory MPT at block {}",
            blk.header.number
        );
        assert_eq!(
            snap_on, snap_off,
            "Ira-ON != Ira-OFF at block {}",
            blk.header.number
        );
        let expected_codes = corpus.expected_code_refs();
        assert_code_and_metadata_parity(
            "Ira-ON vs in-memory MPT",
            &store_on,
            &store_rocks,
            &expected_codes,
            &[ABSENT_CODE_HASH],
        );
        assert_code_and_metadata_parity(
            "Ira-ON vs Ira-OFF",
            &store_on,
            &store_off,
            &expected_codes,
            &[ABSENT_CODE_HASH],
        );
        assert_eq!(
            store_off.ira_pin_counts(),
            (0, 0),
            "Ira-OFF pin leak at block {}",
            blk.header.number
        );
        assert_eq!(
            store_on.ira_pin_counts(),
            (0, 0),
            "Ira-ON pin leak at block {}",
            blk.header.number
        );
    }

    // Confirm Ira-OFF recorded zero waves AND zero hits while Ira-ON exercised waves non-vacuously.
    assert_eq!(
        store_off.ira_activity_counts(),
        (0, 0),
        "Ira-OFF must record 0 prepared waves and 0 arena hits"
    );
    assert!(
        store_on.ira_activity_counts().0 > 0,
        "Ira-ON must prepare at least one IraReadArena wave (non-vacuous)"
    );

    // Deterministic prepared-read + arena-hit verification on B3 state: prove `store_on` actually
    // serves reads from IraReadArena (`hits > 0`) with bit-identical results to `store_off` and
    // releases all pins cleanly upon drop.
    {
        let vm_db_off = StoreVmDatabase::new_with_unshared_state_view(
            store_off.clone(),
            corpus.b3.header.clone(),
        )
        .unwrap_or_else(|e| panic!("create vm_db_off: {e}"));
        let vm_db_on = StoreVmDatabase::new_with_unshared_state_view(
            store_on.clone(),
            corpus.b3.header.clone(),
        )
        .unwrap_or_else(|e| panic!("create vm_db_on: {e}"));
        assert!(
            !vm_db_off.supports_ira_read_arena(),
            "Ira-OFF VmDatabase must report supports_ira_read_arena == false"
        );
        assert!(
            vm_db_on.supports_ira_read_arena(),
            "Ira-ON VmDatabase must report supports_ira_read_arena == true"
        );
        assert!(
            vm_db_on.ira_arena_recommended(),
            "Ira-ON VmDatabase must report ira_arena_recommended == true"
        );

        let (pw0, _mw0, ph0, _dh0) = store_on.ira_detailed_activity_counts();
        let cancel = AtomicBool::new(false);
        let probe_accts = [STORAGE_RW_ADDR, CODE_FACTORY_ADDR, corpus.deployed_child];
        let probe_slots = [
            (STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
            (CODE_FACTORY_ADDR, H256::from_low_u64_be(0)),
        ];
        vm_db_on
            .prepare_ira_primary(&probe_accts, &probe_slots, &cancel)
            .unwrap_or_else(|e| panic!("prepare_ira_primary: {e}"));
        assert_eq!(
            store_on.ira_pin_counts(),
            (1, 1),
            "prepare_ira_primary must hold active prepared pin while vm_db_on is live"
        );
        let (mixed_accts, mixed_slots, _counts) = vm_db_on
            .get_mixed_state_batch_counted_with_root_hints(
                &probe_accts,
                &probe_slots,
                false,
                Some(&cancel),
            )
            .unwrap_or_else(|e| panic!("get_mixed_state_batch_counted_with_root_hints: {e}"))
            .unwrap_or_else(|| {
                panic!("Ira-ON mixed batch read must return Some(...) from prepared view")
            });
        assert_eq!(mixed_accts.len(), probe_accts.len());
        assert_eq!(mixed_slots.len(), probe_slots.len());
        for (idx, &addr) in probe_accts.iter().enumerate() {
            let expected_acct = vm_db_off
                .get_account_state(addr)
                .unwrap_or_else(|e| panic!("vm_db_off get_account_state({addr:?}): {e}"));
            assert_eq!(
                mixed_accts[idx].0, expected_acct,
                "Ira-ON mixed-batch account diverged from Ira-OFF for {addr:?}"
            );
            assert_eq!(
                vm_db_on
                    .get_account_state(addr)
                    .unwrap_or_else(|e| panic!("vm_db_on get_account_state({addr:?}): {e}")),
                expected_acct,
                "Ira-ON vs Ira-OFF account read diverged for {addr:?}"
            );
        }
        for (idx, &(addr, slot)) in probe_slots.iter().enumerate() {
            let expected_slot = vm_db_off
                .get_storage_slot(addr, slot)
                .unwrap_or_else(|e| panic!("vm_db_off get_storage_slot({addr:?}, {slot:#x}): {e}"));
            assert_eq!(
                mixed_slots[idx], expected_slot,
                "Ira-ON mixed-batch storage slot diverged from Ira-OFF for ({addr:?}, {slot:#x})"
            );
            assert_eq!(
                vm_db_on
                    .get_storage_slot(addr, slot)
                    .unwrap_or_else(|e| panic!(
                        "vm_db_on get_storage_slot({addr:?}, {slot:#x}): {e}"
                    )),
                expected_slot,
                "Ira-ON vs Ira-OFF storage read diverged for ({addr:?}, {slot:#x})"
            );
        }
        let (pw1, _mw1, ph1, _dh1) = store_on.ira_detailed_activity_counts();
        assert!(
            pw1 > pw0,
            "prepare_ira_primary must specifically increment primary wave count (before={pw0}, after={pw1})"
        );
        assert!(
            ph1 > ph0,
            "reads after prepare_ira_primary must specifically record primary Ira arena hits (before={ph0}, after={ph1})"
        );
        assert!(
            store_on.ira_activity_counts().1 > 0,
            "store_on total Ira arena hits must be > 0"
        );
        assert_eq!(
            store_off.ira_activity_counts(),
            (0, 0),
            "store_off must still record (0, 0) Ira activity"
        );
    }
    assert_eq!(
        store_on.ira_pin_counts(),
        (0, 0),
        "Ira-ON must release all pins after VmDatabase drop"
    );

    // Verify cold restart preserves CodeSlab + ACCOUNT_CODE_METADATA parity byte-for-byte.
    drop(bc_on);
    drop(bc_off);
    seal_canonical_tip(&store_on);
    seal_canonical_tip(&store_off);
    store_on
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown store_on: {e}"));
    store_off
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown store_off: {e}"));
    drop(store_on);
    drop(store_off);

    let mut reopened_on = Store::new_with_config(
        dir_on.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("reopen store_on: {e}"));
    reopened_on
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init reopened_on: {e}"));
    assert_ethrexdb_code_slab_attached(
        "cold-reopened EthrexDB CodeSlab",
        dir_on.path(),
        &reopened_on,
    );
    let expected_codes = corpus.expected_code_refs();
    assert_code_and_metadata_parity(
        "cold-reopened EthrexDB CodeSlab vs in-memory MPT",
        &reopened_on,
        &store_rocks,
        &expected_codes,
        &[ABSENT_CODE_HASH],
    );
    // Double-check deployed child code metadata explicitly.
    let child_hash = ethrex_common::utils::keccak(deployed_child_runtime_code());
    let child_meta = reopened_on
        .get_code_metadata(child_hash)
        .unwrap_or_else(|e| panic!("get_code_metadata(deployed_child): {e}"))
        .unwrap_or_else(|| panic!("deployed_child metadata must survive cold restart"));
    assert_eq!(
        child_meta.length,
        deployed_child_runtime_code().len() as u64
    );
    assert_eq!(
        reopened_on
            .get_account_info(3, corpus.deployed_child)
            .await
            .unwrap_or_else(|e| panic!("read deployed_child account: {e}"))
            .map(|a| a.code_hash),
        Some(child_hash)
    );

    reopened_on
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown reopened_on: {e}"));
    drop(bc_rocks);
    store_rocks
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown store_rocks: {e}"));
}

/// Verifies Amsterdam fork parallel BAL execution (`add_block_pipeline_bal`) produces bit-identical
/// headers, BAL hashes, receipts, accounts, and storage across `EngineType::InMemory` and
/// `EngineType::EthrexDbPureRust`, and passes `validate_blocks_statelessly`.
#[tokio::test]
async fn ethrexdb_amsterdam_bal_pipeline_matches_memory_and_stateless_guest() {
    let s0 = TestAccount::from_seed_byte(1);
    let s1 = TestAccount::from_seed_byte(2);
    let s2 = TestAccount::from_seed_byte(3);
    let accounts = [s0.clone(), s1.clone(), s2.clone()];
    let genesis = build_test_genesis("fixtures/genesis/l1-bal.json", &accounts);
    let ((block_n, bal_n), (block_n1, bal_n1)) =
        build_two_block_corpus(genesis.clone(), &accounts, (Some(1), Some(2))).await;

    let watched_accounts = vec![
        s0.address,
        s1.address,
        s2.address,
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
        TRANSIENT_BOX_ADDR,
        CREATE_DESTRUCT_ADDR,
        PREEXISTING_DESTRUCT_ADDR,
        SWEEP_BENEFICIARY,
        FEE_RECIPIENT,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
        (NESTED_CALLER_ADDR, H256::from_low_u64_be(0)),
        (NESTED_CALLER_ADDR, H256::from_low_u64_be(1)),
        (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(0)),
        (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(1)),
    ];

    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let mut serial_mpt_store = Store::new_with_config(
        serial_mpt_dir.path(),
        EngineType::InMemory,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open in-memory MPT: {e}"));
    let mut edb_store = Store::new_with_config(
        edb_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open EthrexDbHybrid: {e}"));
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init in-memory MPT: {e}"));
    edb_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init EthrexDB: {e}"));

    let genesis_hash = serial_mpt_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();

    let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
    let edb_bc = Blockchain::default_with_store(edb_store.clone());

    let bal_n = bal_n.unwrap_or_else(|| {
        panic!("Amsterdam corpus block N must supply a non-None BlockAccessList")
    });
    let bal_n1 = bal_n1.unwrap_or_else(|| {
        panic!("Amsterdam corpus block N+1 must supply a non-None BlockAccessList")
    });

    for (blk, expected_bal) in [(&block_n, &bal_n), (&block_n1, &bal_n1)] {
        let expected_bal_hash = blk.header.block_access_list_hash.unwrap_or_else(|| {
            panic!(
                "Amsterdam block {} must carry block_access_list_hash",
                blk.header.number
            )
        });
        assert_eq!(
            expected_bal.compute_hash(&NativeCrypto),
            expected_bal_hash,
            "supplied BAL hash disagreed with header block_access_list_hash at block {}",
            blk.header.number
        );

        // `add_block_pipeline_bal` returns `Ok(None)` strictly on the parallel BAL execution path
        // (sequential fallback returns `Ok(Some(bal))`).
        let serial_mpt_ret = serial_mpt_bc
            .add_block_pipeline_bal(blk.clone(), Some(Arc::new(expected_bal.clone())))
            .unwrap_or_else(|e| panic!("in-memory MPT BAL block {}: {e}", blk.header.number));
        assert!(
            serial_mpt_ret.is_none(),
            "in-memory MPT Amsterdam block {} fell back to sequential execution instead of parallel BAL",
            blk.header.number
        );
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("in-memory MPT FCU block {}: {e}", blk.header.number));

        let edb_ret = edb_bc
            .add_block_pipeline_bal(blk.clone(), Some(Arc::new(expected_bal.clone())))
            .unwrap_or_else(|e| panic!("EthrexDB BAL block {}: {e}", blk.header.number));
        assert!(
            edb_ret.is_none(),
            "EthrexDB Amsterdam block {} fell back to sequential execution instead of parallel BAL",
            blk.header.number
        );
        apply_fork_choice_with_deep_reorg(&edb_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("EthrexDB FCU block {}: {e}", blk.header.number));

        let snap_r =
            capture_snapshot(&serial_mpt_store, blk, &watched_accounts, &watched_slots).await;
        let snap_e = capture_snapshot(&edb_store, blk, &watched_accounts, &watched_slots).await;
        assert_eq!(
            snap_e, snap_r,
            "Amsterdam BAL EthrexDB != in-memory MPT at block {}",
            blk.header.number
        );

        let persisted_bal_r = serial_mpt_store
            .get_block_access_list(blk.hash())
            .unwrap_or_else(|e| {
                panic!(
                    "read in-memory MPT persisted BAL {}: {e}",
                    blk.header.number
                )
            })
            .unwrap_or_else(|| {
                panic!(
                    "in-memory MPT missing persisted BAL at {}",
                    blk.header.number
                )
            });
        let persisted_bal_e = edb_store
            .get_block_access_list(blk.hash())
            .unwrap_or_else(|e| panic!("read EthrexDB persisted BAL {}: {e}", blk.header.number))
            .unwrap_or_else(|| panic!("EthrexDB missing persisted BAL at {}", blk.header.number));
        persisted_bal_r
            .validate_ordering()
            .unwrap_or_else(|e| panic!("in-memory MPT persisted BAL ordering violation: {e}"));
        persisted_bal_e
            .validate_ordering()
            .unwrap_or_else(|e| panic!("EthrexDB persisted BAL ordering violation: {e}"));
        assert_eq!(
            persisted_bal_e, persisted_bal_r,
            "persisted BAL contents diverged between EthrexDB and in-memory MPT at block {}",
            blk.header.number
        );
        assert_eq!(
            persisted_bal_e, *expected_bal,
            "persisted BAL diverged from expected BAL at block {}",
            blk.header.number
        );
        assert_eq!(
            persisted_bal_e.compute_hash(&NativeCrypto),
            expected_bal_hash,
            "persisted BAL hash diverged from header commitment at block {}",
            blk.header.number
        );
        assert_eq!(edb_store.ira_pin_counts(), (0, 0));
    }

    assert_stateless_validation_and_negative_probe(
        "EthrexDB Amsterdam BAL [N, N+1]",
        &edb_bc,
        &[block_n, block_n1],
    )
    .await;

    drop(edb_bc);
    drop(serial_mpt_bc);
    edb_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown EthrexDB: {e}"));
    serial_mpt_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown in-memory MPT: {e}"));
}

/// Negative soundness gate: both `EngineType::InMemory` and `EngineType::EthrexDbPureRust` MUST
/// reject a 1-bit-corrupted `state_root` with `InvalidBlockError::StateRootMismatch` while leaving
/// canonical state, Ira pin accounting, and subsequent valid execution untouched.
#[tokio::test]
async fn ethrexdb_rejects_corrupted_state_root_and_preserves_canonical_state() {
    let corpus = build_prague_three_block_and_fork_corpus().await;

    let valid_b2_hash = corpus.b2.hash();
    let mut bad_b2 = corpus.b2.clone();
    let mut bad_root = bad_b2.header.state_root.0;
    bad_root[31] ^= 0x01;
    bad_b2.header.state_root = H256::from(bad_root);
    bad_b2.header.hash = Default::default();
    let bad_b2 = Block::new(
        bad_b2.header,
        BlockBody {
            transactions: bad_b2.body.transactions,
            ommers: bad_b2.body.ommers,
            withdrawals: bad_b2.body.withdrawals,
        },
    );
    let bad_b2_hash = bad_b2.hash();
    assert_ne!(
        bad_b2_hash, valid_b2_hash,
        "mutated bad_b2 must recompute a distinct block hash"
    );

    for (label, engine) in [
        ("in-memory MPT", EngineType::InMemory),
        ("EthrexDbHybrid", EngineType::EthrexDbPureRust),
    ] {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{label} tempdir: {e}"));
        let mut store = Store::new_with_config(dir.path(), engine, small_store_config())
            .unwrap_or_else(|e| panic!("open {label}: {e}"));
        store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init {label}: {e}"));
        let genesis_hash = store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("read genesis: {e}"))
            .unwrap_or_else(|| panic!("missing genesis"))
            .hash();
        let bc = Blockchain::default_with_store(store.clone());

        bc.add_block_pipeline(corpus.b1.clone(), None)
            .unwrap_or_else(|e| panic!("{label} import B1: {e}"));
        apply_fork_choice_with_deep_reorg(&bc, corpus.b1.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("{label} FCU B1: {e}"));
        let snap_before = capture_snapshot(
            &store,
            &corpus.b1,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;

        let err = bc
            .add_block_pipeline(bad_b2.clone(), None)
            .expect_err("corrupted state_root MUST be rejected");
        assert!(
            matches!(
                err,
                ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch)
            ),
            "{label}: expected StateRootMismatch, got: {err:?}"
        );
        assert_eq!(
            store.ira_pin_counts(),
            (0, 0),
            "{label}: pin leak after rejected block"
        );
        // Verify rejection rolled back speculative head & published zero artifacts BEFORE any
        // subsequent valid block retry could mask it.
        if engine == EngineType::EthrexDbPureRust {
            assert_eq!(
                store.inline_merkle_v2_head_block(),
                Some((1, corpus.b1.hash(), corpus.b1.header.state_root)),
                "{label}: rejected block advanced EthrexDB speculative inline-Merkle head"
            );
        }
        assert_eq!(
            store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("{label} latest block number: {e}")),
            1,
            "{label}: rejected block advanced latest canonical block number"
        );
        assert_eq!(
            store
                .get_canonical_block_hash_sync(2)
                .unwrap_or_else(|e| panic!("{label} canonical 2 after reject: {e}")),
            None,
            "{label}: rejected block published canonical hash at height 2"
        );
        assert_eq!(
            store
                .get_block_header_by_hash(bad_b2_hash)
                .unwrap_or_else(|e| panic!("{label} rejected header lookup: {e}")),
            None,
            "{label}: rejected block persisted its header"
        );
        assert!(
            store
                .get_receipts_for_block(&bad_b2_hash)
                .await
                .unwrap_or_else(|e| panic!("{label} rejected receipts lookup: {e}"))
                .is_empty(),
            "{label}: rejected block persisted receipts"
        );
        assert_eq!(
            capture_snapshot(
                &store,
                &corpus.b1,
                &corpus.watched_accounts,
                &corpus.watched_slots,
            )
            .await,
            snap_before,
            "{label}: rejected block mutated B1 canonical state"
        );

        // Subsequent valid B2 MUST still import cleanly!
        bc.add_block_pipeline(corpus.b2.clone(), None)
            .unwrap_or_else(|e| panic!("{label} valid B2 after rejection: {e}"));
        apply_fork_choice_with_deep_reorg(&bc, corpus.b2.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("{label} FCU valid B2: {e}"));
        assert_eq!(
            store
                .get_canonical_block_hash_sync(2)
                .unwrap_or_else(|e| panic!("{label} canonical 2: {e}")),
            Some(corpus.b2.hash())
        );

        drop(bc);
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("shutdown {label}: {e}"));
    }
}
