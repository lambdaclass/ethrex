#![forbid(unsafe_code)]

//! `P0.G3` — Explicit Optimization-Independence Correctness Matrix.
//!
//! Verifies that every shipped speculative, caching, and parallel execution optimization:
//! - `IraReadArena` + single-flight coalescing (`#7946`, `#7955`)
//! - `CodeSlab` `ACCOUNT_CODE_METADATA` (`#7955`)
//! - Tier-3 Per-Site Stable-Hit Value Oracle (`#7960`)
//! - `OverlayHistory` / `SpecSlotWriters` inline-1 fast paths (`#7962`)
//! - `Block-STM` / `WarmedTxs` / `PrewarmedTxMap` / `StreamingReceiptsHasher` (`#7940`, `#7953`)
//! - `FlatStateCache`, precompile cache, and Amsterdam BAL toggles
//!
//! preserves 100% bit-identical consensus outputs (`state_root`, `receipts_root`, `logs_bloom`,
//! `requests_hash`, `block_gas_used`, `requests`, `receipts`, `removed_storage`, and account &
//! storage transitions) under:
//!   1. Missing, incorrect, and stale prefetch hints / predictions + upfront Tier-3 discovery
//!   2. Effective worker counts (`1` vs `2` vs `4`), permuted orders, and concurrent `IraReadArena`
//!      producer + point-reader + `cancel_ira_arena()` fallback
//!   3. Cold/disabled, partial, warm, and cold-reopened caches + SHA-256 precompile cache +
//!      Amsterdam BAL toggle matrix
//!   4. Deterministic pre-cancelled, read-gated mid-flight `warm_block`, single-threaded per-JUMP
//!      `vm_should_stop`, and `IraReadArena::cancel_ira_arena()` cancellation
//!   5. Live multi-block reorg overlapping barrier-held speculative work, pinned `IraReadArena`,
//!      and stale `FlatStateView` fill attempt + direct `FlatStateCache::for_each_entry` audit
//!   6. Execution-time storage read faults (`ChainError::EvmError(EvmError::DB(..))`,
//!      `is_local_failure() == true`, `!is_invalid_block()`) vs corrupted `state_root`
//!      (`StateRootMismatch`, `is_invalid_block() == true`) + clean retry recovery

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::flat_state_cache::{FlatStateCacheBudget, WarmFillOutcome};
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::requests::compute_requests_hash;
use ethrex_common::types::{
    AccountInfo, AccountUpdate, Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL,
    ELASTICITY_MULTIPLIER, Fork, Genesis, GenesisAccount, Receipt, Transaction, Withdrawal,
    compute_receipts_root_and_logs_bloom, compute_transactions_root,
};
use ethrex_common::{Address, Bloom, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::CachingDatabase;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_backend_equiv::{
    BATCH_CLAIM_ADDR, BoundedPauseGate, CODE_FACTORY_ADDR, FaultableStorageBackend,
    INJECTED_STORAGE_FAULT_MARKER, ObservingVmDatabase, POINTER_CHAIN_ADDR,
    assert_code_and_metadata_parity, assert_ethrexdb_code_slab_attached, batch_claim_code,
    code_factory_code, deployed_child_runtime_code, encode_code_probe_call, pointer_chain_code,
    sign_eip7702_authorization, sign_eip7702_tx,
};
use ethrex_soundness_parallel_equiv::{
    CREATE_DESTRUCT_ADDR, FEE_RECIPIENT, NESTED_CALLER_ADDR, PREEXISTING_DESTRUCT_ADDR,
    STORAGE_RW_ADDR, SWEEP_BENEFICIARY, TRANSIENT_BOX_ADDR, TestAccount,
    assert_flat_cache_matches_store_non_vacuously, build_test_genesis, build_two_block_corpus,
    derive_create_address, encode_storage_rw_call, encode_u256,
};
use ethrex_storage::api::tables::{BODIES, CANONICAL_BLOCK_HASHES, HEADERS};
use ethrex_storage::error::StoreError;
use ethrex_storage::{EngineType, Store, StoreConfig};
use ethrex_vm::backends::VMType;
use ethrex_vm::backends::levm::{LEVM, PrewarmedTxMap, WarmedTxs};
use ethrex_vm::{DynVmDatabase, EvmError, VmDatabase};

const WITHDRAWAL_ADDR_A: Address = Address::repeat_byte(0x94);
const WITHDRAWAL_ADDR_B: Address = Address::repeat_byte(0x95);
const ABSENT_CODE_HASH: H256 = H256::repeat_byte(0xcd);
const SHA256_PRECOMPILE_ADDR: Address =
    ethrex_common::H160([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
const BATCH_ITEM_COUNT: u64 = 16;

type CanonicalAccountUpdate = (
    bool,
    bool,
    Option<AccountInfo>,
    Option<Vec<u8>>,
    BTreeMap<H256, U256>,
);

#[derive(Debug, PartialEq, Eq)]
struct ExecutionOracleDigest {
    receipts_root: H256,
    logs_bloom: Bloom,
    gas_used: u64,
    block_gas_used: u64,
    requests_hash: H256,
    encoded_requests: Vec<Bytes>,
    receipts: Vec<Receipt>,
    transitions: BTreeMap<Address, CanonicalAccountUpdate>,
}

#[derive(Debug, PartialEq, Eq)]
struct PersistedSnapshot {
    block_hash: H256,
    state_root: H256,
    transactions_root: H256,
    receipts_root: H256,
    logs_bloom: Bloom,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
    header_gas_used: u64,
    cumulative_receipt_gas: u64,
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

fn fold_account_updates(
    batches: impl IntoIterator<Item = Vec<AccountUpdate>>,
) -> BTreeMap<Address, CanonicalAccountUpdate> {
    let mut out: BTreeMap<Address, CanonicalAccountUpdate> = BTreeMap::new();
    for batch in batches {
        for u in batch {
            let entry = out
                .entry(u.address)
                .or_insert_with(|| (false, false, None, None, BTreeMap::new()));
            if u.removed {
                entry.0 = true;
                entry.1 = true;
                entry.2 = None;
                entry.3 = None;
                entry.4.clear();
            } else if u.removed_storage {
                entry.1 = true;
                entry.4.clear();
            }
            if let Some(info) = u.info {
                entry.0 = false;
                entry.2 = Some(info);
            }
            if let Some(code) = u.code {
                entry.3 = Some(code.code().to_vec());
            }
            for (slot, val) in u.added_storage {
                entry.4.insert(slot, val);
            }
        }
    }
    out
}

/// Unwind-safe RAII guard that ALWAYS signals cancellation and `WarmedTxs::finish()` before a
/// `std::thread::scope` joins background warming / `serve_read_aheads` threads, preventing any
/// timeout panic from deadlocking on unwind.
struct CancelAndFinishOnDrop<'a> {
    cancel: &'a AtomicBool,
    warmed: &'a WarmedTxs,
}

impl Drop for CancelAndFinishOnDrop<'_> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.warmed.finish();
    }
}

fn digest_execution(
    res: ethrex_vm::BlockExecutionResult,
    batches: impl IntoIterator<Item = Vec<AccountUpdate>>,
) -> ExecutionOracleDigest {
    digest_execution_with_stream_flag(res, batches).0
}

fn digest_execution_with_stream_flag(
    res: ethrex_vm::BlockExecutionResult,
    batches: impl IntoIterator<Item = Vec<AccountUpdate>>,
) -> (ExecutionOracleDigest, bool) {
    let (receipts_root, logs_bloom) =
        compute_receipts_root_and_logs_bloom(&res.receipts, &NativeCrypto);
    let had_streamed_receipts = if let Some((streamed_root, streamed_bloom)) =
        res.precomputed_receipts_root_and_bloom
    {
        assert_eq!(
            (streamed_root, streamed_bloom),
            (receipts_root, logs_bloom),
            "StreamingReceiptsHasher precomputed (receipts_root, logs_bloom) disagreed with independent computation"
        );
        true
    } else {
        false
    };
    let gas_used = res.receipts.last().map_or(0, |r| r.cumulative_gas_used);
    let encoded_reqs: Vec<_> = res.requests.iter().map(|r| r.encode()).collect();
    let requests_hash = compute_requests_hash(&encoded_reqs);
    let encoded_requests = encoded_reqs.into_iter().map(|r| r.0).collect();
    (
        ExecutionOracleDigest {
            receipts_root,
            logs_bloom,
            gas_used,
            block_gas_used: res.block_gas_used,
            requests_hash,
            encoded_requests,
            receipts: res.receipts,
            transitions: fold_account_updates(batches),
        },
        had_streamed_receipts,
    )
}

/// Run `LEVM::execute_block_pipeline` with a real streaming `merkleizer` channel, optionally
/// racing a concurrent `LEVM::warm_block` thread (mirroring production `Blockchain::add_block_pipeline`),
/// and return the exact folded `ExecutionOracleDigest`.
#[allow(clippy::too_many_arguments)]
fn run_pipeline_with_optional_warmer(
    block: &Block,
    caching: Arc<CachingDatabase>,
    warmed: Option<&WarmedTxs>,
    spawn_warmer: bool,
    discovery: bool,
    cancel: &AtomicBool,
    pool: Option<&rayon::ThreadPool>,
) -> ExecutionOracleDigest {
    run_pipeline_with_optional_warmer_and_stream_flag(
        block,
        caching,
        warmed,
        spawn_warmer,
        discovery,
        cancel,
        pool,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn run_pipeline_with_optional_warmer_and_stream_flag(
    block: &Block,
    caching: Arc<CachingDatabase>,
    warmed: Option<&WarmedTxs>,
    spawn_warmer: bool,
    discovery: bool,
    cancel: &AtomicBool,
    pool: Option<&rayon::ThreadPool>,
) -> (ExecutionOracleDigest, bool) {
    let (merkle_tx, merkle_rx) = std::sync::mpsc::channel::<Vec<AccountUpdate>>();
    let qlen = AtomicUsize::new(0);
    let caching_for_exec = caching.clone();

    let (res, residual_transitions) = std::thread::scope(|s| {
        let warmer_handle = if spawn_warmer {
            let caching_for_warm = caching;
            Some(s.spawn(move || {
                let run_warm = || {
                    LEVM::warm_block(
                        block,
                        caching_for_warm,
                        VMType::L1,
                        &NativeCrypto,
                        cancel,
                        None,
                        warmed,
                        discovery,
                        None,
                        None,
                    )
                };
                let res = if let Some(p) = pool {
                    p.install(run_warm)
                } else {
                    run_warm()
                };
                res.unwrap_or_else(|e| panic!("concurrent LEVM::warm_block failed: {e}"));
            }))
        } else {
            None
        };

        let mut gen_db = GeneralizedDatabase::new(caching_for_exec);
        let run_exec = || {
            LEVM::execute_block_pipeline(
                block,
                &mut gen_db,
                VMType::L1,
                Some(merkle_tx),
                &qlen,
                &NativeCrypto,
                None,
                false,
                None,
                warmed,
            )
        };
        let (exec_res, _) = if let Some(p) = pool {
            p.install(run_exec)
        } else {
            run_exec()
        }
        .unwrap_or_else(|e| panic!("LEVM::execute_block_pipeline failed: {e}"));

        // Signal warmer teardown as soon as canonical execution completes (mirrors production).
        cancel.store(true, Ordering::Release);
        if let Some(h) = warmer_handle {
            h.join()
                .unwrap_or_else(|_| panic!("warmer thread panicked"));
        }
        let residual = LEVM::get_state_transitions(&mut gen_db)
            .unwrap_or_else(|e| panic!("residual get_state_transitions: {e}"));
        (exec_res, residual)
    });

    let mut all_batches: Vec<Vec<AccountUpdate>> = merkle_rx.into_iter().collect();
    assert!(
        !all_batches.is_empty(),
        "execute_block_pipeline must stream >= 1 AccountUpdate batch to merkleizer"
    );
    if !residual_transitions.is_empty() {
        all_batches.push(residual_transitions);
    }
    digest_execution_with_stream_flag(res, all_batches)
}

async fn capture_persisted_snapshot(
    store: &Store,
    block: &Block,
    watched_accounts: &[Address],
    watched_slots: &[(Address, H256)],
) -> PersistedSnapshot {
    store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("wait_for_persistence_idle: {e}"));
    let block_num = block.header.number;
    let expected_hash = block.hash();
    assert_eq!(
        store
            .get_canonical_block_hash_sync(block_num)
            .unwrap_or_else(|e| panic!("canonical hash height {block_num}: {e}")),
        Some(expected_hash),
        "canonical hash mismatch at height {block_num}"
    );
    let hash_key = expected_hash.encode_to_vec();
    let raw_header = store
        .read(HEADERS, hash_key.clone())
        .unwrap_or_else(|e| panic!("backend read HEADERS: {e}"))
        .unwrap_or_else(|| panic!("missing HEADERS row for {expected_hash:#x}"));
    let persisted_hash = ethrex_common::utils::keccak(&raw_header);
    assert_eq!(persisted_hash, expected_hash);
    let stored_header =
        BlockHeader::decode(&raw_header).unwrap_or_else(|e| panic!("decode header: {e}"));
    assert_eq!(stored_header, block.header);

    let raw_body = store
        .read(BODIES, hash_key)
        .unwrap_or_else(|e| panic!("backend read BODIES: {e}"))
        .unwrap_or_else(|| panic!("missing BODIES row for {expected_hash:#x}"));
    let stored_body = BlockBody::decode(&raw_body).unwrap_or_else(|e| panic!("decode body: {e}"));
    assert_eq!(stored_body, block.body);
    let transactions_root = compute_transactions_root(&stored_body.transactions, &NativeCrypto);
    assert_eq!(transactions_root, stored_header.transactions_root);

    let receipts = store
        .get_receipts_for_block(&persisted_hash)
        .await
        .unwrap_or_else(|e| panic!("read receipts: {e}"));
    assert_eq!(receipts.len(), stored_body.transactions.len());
    let (receipts_root, logs_bloom) =
        compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
    assert_eq!(receipts_root, stored_header.receipts_root);
    assert_eq!(logs_bloom, stored_header.logs_bloom);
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

    PersistedSnapshot {
        block_hash: persisted_hash,
        state_root: stored_header.state_root,
        transactions_root,
        receipts_root,
        logs_bloom,
        requests_hash: stored_header.requests_hash,
        block_access_list_hash: stored_header.block_access_list_hash,
        header_gas_used: stored_header.gas_used,
        cumulative_receipt_gas,
        receipts,
        accounts,
        storage,
    }
}

fn build_opt_indep_genesis(accounts: &[TestAccount], batch_owner: Address) -> Genesis {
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

    // BATCH_CLAIM_ADDR: packed status word `1 << 64` + owner == `batch_owner` across 16 items
    // (directly exercises #7960 Tier-3 Per-Site Stable-Hit Value Oracle).
    let mut batch_storage = BTreeMap::new();
    let packed_status = U256::one() << 64;
    let owner_word = U256::from_big_endian(batch_owner.as_bytes());
    for i in 0..BATCH_ITEM_COUNT {
        batch_storage.insert(U256::from(2 * i), packed_status);
        batch_storage.insert(U256::from(2 * i + 1), owner_word);
    }
    genesis.alloc.insert(
        BATCH_CLAIM_ADDR,
        GenesisAccount {
            code: batch_claim_code(),
            storage: batch_storage,
            balance: U256::zero(),
            nonce: 1,
        },
    );

    // POINTER_CHAIN_ADDR: 0 -> 1 -> 2 -> ... -> 8 -> 0 (exercises #7960 Varying rejection).
    let mut chain_storage = BTreeMap::new();
    for i in 0..8u64 {
        chain_storage.insert(U256::from(i), U256::from(i + 1));
    }
    genesis.alloc.insert(
        POINTER_CHAIN_ADDR,
        GenesisAccount {
            code: pointer_chain_code(),
            storage: chain_storage,
            balance: U256::zero(),
            nonce: 1,
        },
    );

    genesis
}

struct OptIndepCorpus {
    genesis: Genesis,
    b1: Block,
    b2: Block,
    b3: Block,
    a1: Block,
    a2: Block,
    b2_senders: Vec<Address>,
    /// Single-tx heavy (`gas_limit = 12_000_000 > HEAVY_UPFRONT_DISCOVERY_GAS`) batch-claim block
    /// on top of B1 so upfront Tier-3 discovery (#7960) runs deterministically without relying on
    /// disk latency thresholds.
    upfront_batch_block: Block,
    /// Single-tx heavy (`gas_limit = 12_000_000`) pointer-chain block on top of B1 exercising
    /// `#7960` `Varying` rejection & self-pointer loop guard deterministically.
    upfront_chain_block: Block,
    watched_accounts: Vec<Address>,
    watched_slots: Vec<(Address, H256)>,
    expected_codes: Vec<(&'static str, H256, Vec<u8>)>,
    deployed_child: Address,
}

impl OptIndepCorpus {
    fn expected_code_refs(&self) -> Vec<(&str, H256, &[u8])> {
        self.expected_codes
            .iter()
            .map(|(name, hash, bytes)| (*name, *hash, bytes.as_slice()))
            .collect()
    }
}

async fn build_opt_indep_corpus() -> OptIndepCorpus {
    let s0 = TestAccount::from_seed_byte(11);
    let s1 = TestAccount::from_seed_byte(12);
    let s2 = TestAccount::from_seed_byte(13);
    let s3 = TestAccount::from_seed_byte(14);
    let delegated = TestAccount::from_seed_byte(15);
    let accounts = [
        s0.clone(),
        s1.clone(),
        s2.clone(),
        s3.clone(),
        delegated.clone(),
    ];
    let genesis = build_opt_indep_genesis(&accounts, s0.address);
    let chain_id = genesis.config.chain_id;
    let deployed_child = derive_create_address(CODE_FACTORY_ADDR, 1);

    let mut builder_store = Store::new("", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("in-memory builder store: {e}"));
    builder_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("builder add_initial_state: {e}"));
    let builder_bc = Blockchain::default_with_store(builder_store.clone());
    let genesis_header = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("missing genesis header"));
    let genesis_hash = genesis_header.hash();

    // Block B1: deploys child contract, installs EIP-7702 delegation, writes base slots.
    let auth_delegate = sign_eip7702_authorization(&delegated, chain_id, STORAGE_RW_ADDR, 0);
    let b1_txs = vec![
        s0.sign_eip1559(
            chain_id,
            0,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_u256(0),
            600_000,
        ),
        sign_eip7702_tx(
            &s1,
            chain_id,
            0,
            delegated.address,
            U256::zero(),
            encode_storage_rw_call(0, 9, 0x7702),
            500_000,
            vec![auth_delegate],
        ),
        s2.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, 0x1111),
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 8, 0x2222),
            500_000,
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
            address: WITHDRAWAL_ADDR_A,
            amount: 1_000_000,
        }]),
        beacon_root: Some(H256::repeat_byte(0xb1)),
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

    // Single-tx heavy upfront-discovery blocks on top of B1 (`gas_limit = 12_000_000 > 10_000_000`):
    let upfront_batch_tx = s0.sign_eip1559(
        chain_id,
        1,
        BATCH_CLAIM_ADDR,
        U256::zero(),
        encode_u256(BATCH_ITEM_COUNT),
        12_000_000,
    );
    let upfront_chain_tx = s1.sign_eip1559(
        chain_id,
        1,
        POINTER_CHAIN_ADDR,
        U256::zero(),
        vec![],
        12_000_000,
    );
    let upfront_args = BuildPayloadArgs {
        parent: b1.hash(),
        timestamp: b1.header.timestamp + 12,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(0x21),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::repeat_byte(0xb2)),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let ub_tpl = create_payload(&upfront_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create upfront batch tpl: {e}"));
    let upfront_batch_block = builder_bc
        .build_payload_with_transactions(ub_tpl, vec![upfront_batch_tx])
        .unwrap_or_else(|e| panic!("build upfront batch block: {e}"))
        .payload;
    let uc_tpl = create_payload(&upfront_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create upfront chain tpl: {e}"));
    let upfront_chain_block = builder_bc
        .build_payload_with_transactions(uc_tpl, vec![upfront_chain_tx])
        .unwrap_or_else(|e| panic!("build upfront chain block: {e}"))
        .payload;

    // Block B2: 22-tx workload exercising ALL optimizations simultaneously:
    // - Guarded 16-item batch-claim loop (packed status 1<<64 + owner == CALLER)
    // - Varying pointer-chain traversal
    // - Two identical 512-byte SHA-256 (`0x02`) precompile calls (cache-eligible >= 512 bytes!)
    // - Single-writer disjoint slots (#7962 OverlayHistory::Single / SpecSlotWriters::One)
    // - Multi-writer conflicting slots on STORAGE_RW_ADDR slot 7 & slot 8 (#7962 One -> Many)
    // - Same-sender nonce chains & CODE_FACTORY_ADDR EXTCODESIZE/EXTCODEHASH probes (CodeSlab)
    // - Log-emitting txs exercising StreamingReceiptsHasher (#7953)
    let mut b2_txs = Vec::with_capacity(22);
    let mut b2_senders = Vec::with_capacity(22);

    // tx 0: s0 runs 16-item guarded batch-claim loop (heavy gas_limit=12M)!
    b2_txs.push(s0.sign_eip1559(
        chain_id,
        1,
        BATCH_CLAIM_ADDR,
        U256::zero(),
        encode_u256(BATCH_ITEM_COUNT),
        12_000_000,
    ));
    b2_senders.push(s0.address);

    // tx 1: s1 runs varying pointer-chain traversal!
    b2_txs.push(s1.sign_eip1559(
        chain_id,
        1,
        POINTER_CHAIN_ADDR,
        U256::zero(),
        vec![],
        500_000,
    ));
    b2_senders.push(s1.address);

    // tx 2..5: single-writer disjoint slots 20..23 (OverlayHistory/SpecSlotWriters inline-1)
    for (offset, (sender, nonce)) in [(&s2, 1u64), (&s3, 1), (&s0, 2), (&s1, 2)]
        .into_iter()
        .enumerate()
    {
        let slot = 20 + offset as u64;
        b2_txs.push(sender.sign_eip1559(
            chain_id,
            nonce,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, slot, 0x3000 + slot),
            300_000,
        ));
        b2_senders.push(sender.address);
    }

    // tx 6..11: multi-writer conflicting chain on slot 7 (add delta -> upgrades inline-1 to Many)
    for (step, (sender, nonce)) in [
        (&s2, 2u64),
        (&s3, 2),
        (&s0, 3),
        (&s1, 3),
        (&s2, 3),
        (&s3, 3),
    ]
    .into_iter()
    .enumerate()
    {
        b2_txs.push(sender.sign_eip1559(
            chain_id,
            nonce,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 7, (step as u64) + 1),
            300_000,
        ));
        b2_senders.push(sender.address);
    }

    // tx 12..15: clear slot 8 -> recreate slot 8 -> probe CodeSlab/delegation
    b2_txs.push(s0.sign_eip1559(
        chain_id,
        4,
        STORAGE_RW_ADDR,
        U256::zero(),
        encode_storage_rw_call(0, 8, 0),
        300_000,
    ));
    b2_senders.push(s0.address);
    b2_txs.push(s1.sign_eip1559(
        chain_id,
        4,
        STORAGE_RW_ADDR,
        U256::zero(),
        encode_storage_rw_call(0, 8, 0x8888),
        300_000,
    ));
    b2_senders.push(s1.address);
    b2_txs.push(s2.sign_eip1559(
        chain_id,
        4,
        CODE_FACTORY_ADDR,
        U256::zero(),
        encode_code_probe_call(deployed_child),
        300_000,
    ));
    b2_senders.push(s2.address);
    b2_txs.push(s3.sign_eip1559(
        chain_id,
        4,
        CODE_FACTORY_ADDR,
        U256::zero(),
        encode_code_probe_call(delegated.address),
        300_000,
    ));
    b2_senders.push(s3.address);

    // tx 16..19: additional disjoint slots 30..33 across all 4 senders
    for (idx, (sender, nonce)) in [(&s0, 5u64), (&s1, 5), (&s2, 5), (&s3, 5)]
        .into_iter()
        .enumerate()
    {
        let slot = 30 + idx as u64;
        b2_txs.push(sender.sign_eip1559(
            chain_id,
            nonce,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, slot, 0x4000 + slot),
            300_000,
        ));
        b2_senders.push(sender.address);
    }

    // tx 20..21: two identical 512-byte SHA-256 (`0x02`) precompile calls (cache-eligible >= 512B!)
    let sha_input = vec![0x5au8; 512];
    b2_txs.push(s0.sign_eip1559(
        chain_id,
        6,
        SHA256_PRECOMPILE_ADDR,
        U256::zero(),
        sha_input.clone(),
        100_000,
    ));
    b2_senders.push(s0.address);
    b2_txs.push(s1.sign_eip1559(
        chain_id,
        6,
        SHA256_PRECOMPILE_ADDR,
        U256::zero(),
        sha_input,
        100_000,
    ));
    b2_senders.push(s1.address);

    let b2_args = BuildPayloadArgs {
        parent: b1.hash(),
        timestamp: b1.header.timestamp + 12,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(0x22),
        withdrawals: Some(vec![Withdrawal {
            index: 1,
            validator_index: 2,
            address: WITHDRAWAL_ADDR_B,
            amount: 2_000_000,
        }]),
        beacon_root: Some(H256::repeat_byte(0xb2)),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let b2_tpl = create_payload(&b2_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B2: {e}"));
    let b2 = builder_bc
        .build_payload_with_transactions(b2_tpl, b2_txs)
        .unwrap_or_else(|e| panic!("build B2: {e}"))
        .payload;
    builder_bc
        .add_block(b2.clone())
        .unwrap_or_else(|e| panic!("builder add B2: {e}"));

    // Block B3: follow-up block mutating slot 7, calling deployed_child, clearing EIP-7702.
    let auth_clear = sign_eip7702_authorization(&delegated, chain_id, Address::zero(), 1);
    let b3_txs = vec![
        s0.sign_eip1559(
            chain_id,
            7,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 7, 0x100),
            300_000,
        ),
        sign_eip7702_tx(
            &s1,
            chain_id,
            7,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(delegated.address),
            500_000,
            vec![auth_clear],
        ),
        s2.sign_eip1559(
            chain_id,
            6,
            deployed_child,
            U256::from(555u64),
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
        beacon_root: Some(H256::repeat_byte(0xb3)),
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

    // Competing fork A1 -> A2 from genesis (poisons slot 99 = 0xbad2 AND diverges slots 7/8/20).
    let mut fork_store =
        Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("fork builder store: {e}"));
    fork_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("fork add_initial_state: {e}"));
    let fork_bc = Blockchain::default_with_store(fork_store.clone());

    let a1_txs = vec![
        s2.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, 0xdead),
            300_000,
        ),
        s3.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 8, 0xcafe),
            300_000,
        ),
        s0.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 99, 0xbad1),
            300_000,
        ),
        s1.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 20, 0xaaaa),
            300_000,
        ),
    ];
    let a1_args = BuildPayloadArgs {
        parent: genesis_hash,
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: Address::repeat_byte(0xfc),
        random: H256::repeat_byte(0xa1),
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

    let a2_txs = vec![s0.sign_eip1559(
        chain_id,
        1,
        STORAGE_RW_ADDR,
        U256::zero(),
        encode_storage_rw_call(0, 99, 0xbad2),
        300_000,
    )];
    let a2_args = BuildPayloadArgs {
        parent: a1.hash(),
        timestamp: a1.header.timestamp + 12,
        fee_recipient: Address::repeat_byte(0xfc),
        random: H256::repeat_byte(0xa2),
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
        s3.address,
        delegated.address,
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
        TRANSIENT_BOX_ADDR,
        CREATE_DESTRUCT_ADDR,
        PREEXISTING_DESTRUCT_ADDR,
        SWEEP_BENEFICIARY,
        CODE_FACTORY_ADDR,
        BATCH_CLAIM_ADDR,
        POINTER_CHAIN_ADDR,
        deployed_child,
        FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        WITHDRAWAL_ADDR_B,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(20)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(23)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(30)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(33)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(99)),
        (BATCH_CLAIM_ADDR, H256::from_low_u64_be(100)),
        (BATCH_CLAIM_ADDR, H256::from_low_u64_be(115)),
        (BATCH_CLAIM_ADDR, H256::from_low_u64_be(200)),
        (POINTER_CHAIN_ADDR, H256::from_low_u64_be(99)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(0)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(1)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(3)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(4)),
        (delegated.address, H256::from_low_u64_be(9)),
    ];

    let mut delegation_designator = vec![0xef, 0x01, 0x00];
    delegation_designator.extend_from_slice(STORAGE_RW_ADDR.as_bytes());
    let child_code = deployed_child_runtime_code();
    let factory_code = code_factory_code().to_vec();
    let batch_code = batch_claim_code().to_vec();
    let chain_code = pointer_chain_code().to_vec();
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
            "batch_claim",
            ethrex_common::utils::keccak(&batch_code),
            batch_code,
        ),
        (
            "pointer_chain",
            ethrex_common::utils::keccak(&chain_code),
            chain_code,
        ),
        (
            "eip7702_delegation",
            ethrex_common::utils::keccak(&delegation_designator),
            delegation_designator,
        ),
    ];

    OptIndepCorpus {
        genesis,
        b1,
        b2,
        b3,
        a1,
        a2,
        b2_senders,
        upfront_batch_block,
        upfront_chain_block,
        watched_accounts,
        watched_slots,
        expected_codes,
        deployed_child,
    }
}

/// Run `LEVM::execute_block` cold naive serial on `parent_header` and return exact digest.
fn run_naive_serial_vm_oracle(
    store: &Store,
    parent_header: &BlockHeader,
    block: &Block,
) -> ExecutionOracleDigest {
    let vm_db = StoreVmDatabase::new_with_unshared_state_view(store.clone(), parent_header.clone())
        .unwrap_or_else(|e| panic!("serial vm_db: {e}"));
    let caching = Arc::new(CachingDatabase::new(
        Arc::new(Box::new(vm_db) as DynVmDatabase),
        false,
    ));
    let mut gen_db = GeneralizedDatabase::new(caching);
    let (res, _) = LEVM::execute_block(block, &mut gen_db, VMType::L1, &NativeCrypto, None)
        .unwrap_or_else(|e| panic!("naive serial LEVM::execute_block: {e}"));
    let transitions = LEVM::get_state_transitions(&mut gen_db)
        .unwrap_or_else(|e| panic!("serial get_state_transitions: {e}"));
    digest_execution(res, [transitions])
}

/// Dimension 1 (`P0.G3`): Missing, incorrect, and stale prefetch hints / predictions across
/// `IraReadArena`, `PrewarmedTxMap` / `WarmedTxs`, and deterministic upfront Tier-3 Per-Site
/// Stable-Hit Value Oracle (`#7960`) + `Varying` rejection.
#[tokio::test]
async fn opt_indep_missing_wrong_and_stale_predictions_produce_exact_canonical_state() {
    let corpus = build_opt_indep_corpus().await;

    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let stale_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("stale tempdir: {e}"));
    let mut edb_store = Store::new_with_config(
        edb_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open canonical EthrexDB: {e}"));
    let mut stale_store = Store::new_with_config(
        stale_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open stale EthrexDB: {e}"));
    edb_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init canonical EthrexDB: {e}"));
    stale_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init stale EthrexDB: {e}"));
    edb_store.set_ira_arena_override(Some(true), Some(true));
    stale_store.set_ira_arena_override(Some(true), Some(true));
    assert_ethrexdb_code_slab_attached("P0.G3 dim1 EthrexDB", edb_dir.path(), &edb_store);

    let genesis_hash = edb_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();
    let edb_bc = Blockchain::default_with_store(edb_store.clone());
    let stale_bc = Blockchain::default_with_store(stale_store.clone());

    edb_bc
        .add_block_pipeline(corpus.b1.clone(), None)
        .unwrap_or_else(|e| panic!("import B1: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, corpus.b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU B1: {e}"));

    stale_bc
        .add_block_pipeline(corpus.a1.clone(), None)
        .unwrap_or_else(|e| panic!("import stale A1: {e}"));
    apply_fork_choice_with_deep_reorg(&stale_bc, corpus.a1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU stale A1: {e}"));

    // Ground-truth cold naive serial oracle on B2 (verify non-vacuous batch-claim & pointer-chain).
    let serial_digest = run_naive_serial_vm_oracle(&edb_store, &corpus.b1.header, &corpus.b2);
    assert_eq!(serial_digest.receipts.len(), 22);
    assert!(
        serial_digest.receipts.iter().all(|r| r.succeeded),
        "all 22 B2 workload transactions must succeed (non-vacuous)"
    );
    let expected_batch_sum = U256::from((BATCH_ITEM_COUNT * (BATCH_ITEM_COUNT + 1)) / 2);
    assert_eq!(
        serial_digest.transitions[&BATCH_CLAIM_ADDR]
            .4
            .get(&H256::from_low_u64_be(200)),
        Some(&expected_batch_sum),
        "16-item guarded batch-claim loop must persist exact sum=136 in slot 200"
    );
    assert_eq!(
        serial_digest.transitions[&POINTER_CHAIN_ADDR]
            .4
            .get(&H256::from_low_u64_be(99)),
        Some(&U256::from(36u64)),
        "varying pointer-chain must accumulate 1+..+8 = 36 in slot 99"
    );
    assert_eq!(
        serial_digest.transitions[&STORAGE_RW_ADDR]
            .4
            .get(&H256::from_low_u64_be(7)),
        Some(&U256::from(0x1111u64 + 1 + 2 + 3 + 4 + 5 + 6)),
        "6-writer conflict chain on slot 7 must preserve exact cumulative sum"
    );

    // (a) Strictly missing predictions: NO warmer thread (`spawn_warmer = false`), empty
    // `WarmedTxs` (`warmed_count() == 0`), Ira-OFF.
    {
        edb_store.set_ira_arena_override(Some(false), Some(false));
        let vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1a vm_db: {e}"));
        let caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(vm_db) as DynVmDatabase),
            false,
        ));
        let warmed = WarmedTxs::new(corpus.b2.body.transactions.len());
        assert_eq!(
            warmed.warmed_count(),
            0,
            "dim1(a) missing predictions must start with 0 warmed txs"
        );
        let cancel = AtomicBool::new(false);
        let digest = run_pipeline_with_optional_warmer(
            &corpus.b2,
            caching,
            Some(&warmed),
            false, // genuinely NO warmer!
            false,
            &cancel,
            None,
        );
        assert_eq!(
            warmed.warmed_count(),
            0,
            "dim1(a) missing predictions must remain 0 warmed txs without a warmer"
        );
        assert_eq!(
            digest, serial_digest,
            "dim1(a) missing predictions diverged from naive serial"
        );
    }

    // (b) Wrong / bogus prefetch hints in IraReadArena (nonexistent addresses & wrong slots).
    {
        edb_store.set_ira_arena_override(Some(true), Some(true));
        let vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1b vm_db: {e}"));
        let (pw0, _, _, _) = edb_store.ira_detailed_activity_counts();
        let cancel = AtomicBool::new(false);
        let bogus_accts = [
            Address::repeat_byte(0xaa),
            Address::repeat_byte(0xab),
            Address::repeat_byte(0xac),
        ];
        let bogus_slots = [
            (Address::repeat_byte(0xaa), H256::from_low_u64_be(9999)),
            (BATCH_CLAIM_ADDR, H256::from_low_u64_be(8888)),
            (STORAGE_RW_ADDR, H256::from_low_u64_be(7777)),
        ];
        vm_db
            .prepare_ira_primary(&bogus_accts, &bogus_slots, &cancel)
            .unwrap_or_else(|e| panic!("dim1b prepare_ira_primary(bogus): {e}"));
        let (pw1, _, _, _) = edb_store.ira_detailed_activity_counts();
        assert!(
            pw1 > pw0,
            "dim1(b) bogus IraReadArena prefetch must genuinely prepare a primary wave"
        );
        let caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(vm_db) as DynVmDatabase),
            false,
        ));
        let digest = run_pipeline_with_optional_warmer(
            &corpus.b2, caching, None, false, false, &cancel, None,
        );
        assert_eq!(
            digest, serial_digest,
            "dim1(b) wrong IraReadArena hints diverged from naive serial"
        );
    }
    assert_eq!(edb_store.ira_pin_counts(), (0, 0));

    // (c) Stale PrewarmedTxMap captured against competing fork A1 + positive control:
    //   (c0) Compatible positive control (captured on B1 under B2.header) -> seeds AND achieves
    //        `reused_holds_passed() > 0` during canonical execution!
    //   (c1) Different-header env mismatch (`A2.header` != `B2.header`) -> source map explicitly
    //        contains the conflicting slot-7 tx, yet env check MUST reject (`seeded_env == 0`).
    //   (c2) Same-header (`B2.header`) capture on divergent A1 state -> source map explicitly
    //        contains the conflicting slot-7 tx (`txs[6]`), `seeded_stale > 0`, and canonical
    //        execution on B1 MUST detect read-set divergence and match serial B2 bit-for-bit!
    {
        let txs_with_sender: Vec<(&Transaction, Address)> = corpus
            .b2
            .body
            .transactions
            .iter()
            .zip(corpus.b2_senders.iter().copied())
            .collect();
        // `b2.body.transactions[6]` reads+adds `STORAGE_RW_ADDR` slot 7 (A1=0xdead vs B1=0x1111).
        let conflicting_slot7_tx_hash = corpus.b2.body.transactions[6].hash(&NativeCrypto);

        // (c0) Positive control: compatible B1 state + B2 header MUST seed AND pass `holds()`.
        let compat_prewarm = PrewarmedTxMap::new();
        let compat_vm = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1c0 compat vm_db: {e}"));
        LEVM::warm_txs_capturing(
            &txs_with_sender,
            &corpus.b2.header,
            Arc::new(CachingDatabase::new(
                Arc::new(Box::new(compat_vm) as DynVmDatabase),
                false,
            )),
            VMType::L1,
            &NativeCrypto,
            &|| false,
            &|| false,
            Some(&compat_prewarm),
            Some(1),
        )
        .unwrap_or_else(|e| panic!("dim1c0 warm_txs_capturing: {e}"));
        assert!(
            compat_prewarm.contains(&conflicting_slot7_tx_hash),
            "dim1(c0) compatible positive-control map must contain conflicting slot-7 tx"
        );
        // Seed ONLY range `6..7` (the exact conflicting slot-7 tx!) so compatible control proves
        // `seeded == 1 && reused_holds_passed() == 1` while stale A1 state proves `seeded == 1 &&
        // reused_holds_passed() == 0` (unambiguous target-specific `holds()` rejection!).
        let warmed_compat = WarmedTxs::new(corpus.b2.body.transactions.len());
        let (seeded_compat, _) = warmed_compat.seed_from_prewarmed_range_with_trie_hints(
            &corpus.b2.body.transactions,
            6..7,
            &corpus.b2.header,
            &corpus.genesis.config,
            &compat_prewarm,
            &NativeCrypto,
            None,
            false,
        );
        assert_eq!(
            seeded_compat, 1,
            "dim1(c0) compatible control must install exact conflicting tx 6"
        );
        let compat_exec_vm = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1c0 exec vm_db: {e}"));
        let cancel_c0 = AtomicBool::new(false);
        let digest_c0 = run_pipeline_with_optional_warmer(
            &corpus.b2,
            Arc::new(CachingDatabase::new(
                Arc::new(Box::new(compat_exec_vm) as DynVmDatabase),
                false,
            )),
            Some(&warmed_compat),
            false,
            false,
            &cancel_c0,
            None,
        );
        assert_eq!(digest_c0, serial_digest);
        assert_eq!(
            warmed_compat.reused_holds_passed(),
            1,
            "dim1(c0) compatible control must reuse exact installed tx 6 via holds()"
        );

        // (c1) Env mismatch (captured under A2 header vs seeded under B2 header).
        let stale_env_prewarm = PrewarmedTxMap::new();
        let stale_vm_env = StoreVmDatabase::new_with_unshared_state_view(
            stale_store.clone(),
            corpus.a1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1c1 stale vm_db: {e}"));
        LEVM::warm_txs_capturing(
            &txs_with_sender,
            &corpus.a2.header,
            Arc::new(CachingDatabase::new(
                Arc::new(Box::new(stale_vm_env) as DynVmDatabase),
                false,
            )),
            VMType::L1,
            &NativeCrypto,
            &|| false,
            &|| false,
            Some(&stale_env_prewarm),
            Some(1),
        )
        .unwrap_or_else(|e| panic!("dim1c1 warm_txs_capturing: {e}"));
        assert!(
            !stale_env_prewarm.is_empty() && stale_env_prewarm.contains(&conflicting_slot7_tx_hash),
            "dim1(c1) source map must genuinely contain captured A2-header entries (including conflicting slot-7 tx) before verifying env rejection"
        );
        let warmed_env = WarmedTxs::new(corpus.b2.body.transactions.len());
        let seeded_env = warmed_env.seed_from_prewarmed(
            &corpus.b2.body.transactions,
            &corpus.b2.header,
            &corpus.genesis.config,
            &stale_env_prewarm,
            &NativeCrypto,
        );
        assert_eq!(
            seeded_env, 0,
            "dim1(c1) captures under different block header (A2 != B2) MUST be rejected by env check"
        );

        // (c2) Same header (B2) on divergent A1 state (slot 7=0xdead vs 0x1111, slot 8=0xcafe vs 0x2222).
        let stale_state_prewarm = PrewarmedTxMap::new();
        let stale_vm_state = StoreVmDatabase::new_with_unshared_state_view(
            stale_store.clone(),
            corpus.a1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1c2 stale vm_db: {e}"));
        LEVM::warm_txs_capturing(
            &txs_with_sender,
            &corpus.b2.header,
            Arc::new(CachingDatabase::new(
                Arc::new(Box::new(stale_vm_state) as DynVmDatabase),
                false,
            )),
            VMType::L1,
            &NativeCrypto,
            &|| false,
            &|| false,
            Some(&stale_state_prewarm),
            Some(1),
        )
        .unwrap_or_else(|e| panic!("dim1c2 warm_txs_capturing: {e}"));
        assert!(
            stale_state_prewarm.contains(&conflicting_slot7_tx_hash),
            "dim1(c2) stale state map MUST explicitly contain conflicting slot-7 tx before seeding"
        );
        // Seed ONLY range `6..7` (conflicting slot-7 tx captured on divergent A1 state):
        // MUST install `seeded_stale == 1`, then canonical execution on B1 MUST reject it via
        // `holds()` (`reused_holds_passed() == 0`) and match `serial_digest` bit-for-bit!
        let warmed_stale = WarmedTxs::new(corpus.b2.body.transactions.len());
        let (seeded_stale, _) = warmed_stale.seed_from_prewarmed_range_with_trie_hints(
            &corpus.b2.body.transactions,
            6..7,
            &corpus.b2.header,
            &corpus.genesis.config,
            &stale_state_prewarm,
            &NativeCrypto,
            None,
            false,
        );
        assert_eq!(
            seeded_stale, 1,
            "dim1(c2) stale state capture must install exact conflicting tx 6"
        );
        assert_eq!(warmed_stale.warmed_count(), 1);

        let canon_vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1c2 canon vm_db: {e}"));
        let canon_caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(canon_vm_db) as DynVmDatabase),
            false,
        ));
        let cancel = AtomicBool::new(false);
        let digest = run_pipeline_with_optional_warmer(
            &corpus.b2,
            canon_caching,
            Some(&warmed_stale),
            false,
            false,
            &cancel,
            None,
        );
        assert_eq!(
            digest, serial_digest,
            "dim1(c2) stale A1 state predictions poisoned canonical B2 execution!"
        );
        assert_eq!(
            warmed_stale.reused_holds_passed(),
            0,
            "dim1(c2) stale A1 capture for conflicting slot-7 tx 6 MUST be rejected by holds() (got {} reuses)",
            warmed_stale.reused_holds_passed()
        );
    }
    assert_eq!(edb_store.ira_pin_counts(), (0, 0));
    assert_eq!(stale_store.ira_pin_counts(), (0, 0));

    // (d) Genuine Tier-3 Upfront Discovery + Per-Site Stable-Hit Value Oracle (#7960):
    // Passing `results = Some(&warmed)` on a 1-tx unit with `gas_limit = 12_000_000 >
    // HEAVY_UPFRONT_DISCOVERY_GAS (10_000_000)` satisfies BOTH `results.is_some()` AND
    // `Some(block)` in `levm/mod.rs:21251,20731`. We run `(d1)` and `(d2)` with Ira-OFF so no
    // background `ira-feeder` competes with `discover_heavy_tx_up_front`, coordinate `warm_block`
    // teardown explicitly once `warmed.warmed_count() == 1` (calling `cancel` + `warmed.finish()`
    // to wake `serve_read_aheads`), and inspect `ObservingVmDatabase`'s separate batch-fetch vs
    // point-read traces!
    {
        // (d1) Upfront batch-claim discovery proof (`#7960` `SiteObservation::Stable` promotion):
        // Pre-warm ONLY `BATCH_CLAIM_ADDR` + items 0 & 1 (`slots 0..4`) in `CachingDatabase`
        // (leaving all 28 remaining slots `4..32` cold). In Round 0 of `discover_heavy_tx_up_front`:
        //   - Item 0 + Item 1 observe 2 distinct keys with identical values at both `SLOAD` PCs ->
        //     `SiteObservation::Single -> Stable(1<<64)` and `Stable(CALLER)`.
        //   - Item 2 misses `slot 4` -> `extract_site_oracle` triggers -> the SiteOracle retry
        //     extrapolates ALL 14 remaining items (`28` cold slots `4..32`) in ONE single batch
        //     fetch (`get_storage_slots_batch`), leaving `0` uncached point reads on `4..32`!
        // Without `#7960`, discovery would revert on `slot 4` and fetch at most 1 slot per round
        // (0 multi-slot batches), making 28 slots in 1 batch round impossible!
        edb_store.set_ira_arena_override(Some(false), Some(false));
        let inner = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1d1 vm_db: {e}"));
        let observer = ObservingVmDatabase::new(inner);
        let batch_rounds_h = observer.batch_storage_rounds_handle();
        let point_reads_h = observer.point_storage_reads_handle();
        let caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(observer) as DynVmDatabase),
            false,
        ));
        // Seed ONLY contract account/code + items 0 & 1 (`slots 0..4`) so the 2-distinct-key
        // stability check (`levm/mod.rs:10134-10148`) can observe 2 real hits at each `SLOAD` PC,
        // while ALL 28 remaining slots (`4..32`) stay strictly cold!
        {
            use ethrex_levm::db::Database as LevmDatabase;
            let acct = caching
                .get_account_state(BATCH_CLAIM_ADDR)
                .unwrap_or_else(|e| panic!("seed BATCH_CLAIM_ADDR account: {e}"));
            let _ = caching
                .get_account_code(acct.code_hash)
                .unwrap_or_else(|e| panic!("seed BATCH_CLAIM_ADDR code: {e}"));
            let _ = caching
                .get_account_state(corpus.b2_senders[0])
                .unwrap_or_else(|e| panic!("seed s0 account: {e}"));
            for slot_idx in 0..4u64 {
                let _ = caching
                    .get_storage_value(BATCH_CLAIM_ADDR, H256::from_low_u64_be(slot_idx))
                    .unwrap_or_else(|e| panic!("seed BATCH_CLAIM_ADDR slot {slot_idx}: {e}"));
            }
        }
        // Clear observer traces after seeding so EVERY recorded read/batch comes strictly from
        // `LEVM::warm_block`'s upfront discovery + warming!
        batch_rounds_h
            .lock()
            .unwrap_or_else(|e| panic!("clear batch_rounds: {e}"))
            .clear();
        point_reads_h
            .lock()
            .unwrap_or_else(|e| panic!("clear point_reads: {e}"))
            .clear();

        let warmed_batch = WarmedTxs::new(1);
        let cancel = AtomicBool::new(false);
        std::thread::scope(|s| {
            let caching_w = caching.clone();
            let block_ref = &corpus.upfront_batch_block;
            let cancel_ref = &cancel;
            let warmed_ref = &warmed_batch;
            let h = s.spawn(move || {
                LEVM::warm_block(
                    block_ref,
                    caching_w,
                    VMType::L1,
                    &NativeCrypto,
                    cancel_ref,
                    None,
                    Some(warmed_ref), // REQUIRED by `levm/mod.rs:21251` for upfront discovery!
                    true,
                    None,
                    None,
                )
                .unwrap_or_else(|e| panic!("dim1d1 upfront batch warm_block: {e}"));
            });
            // Unwind-safe guard declared AFTER spawn so it ALWAYS wakes `serve_read_aheads`
            // before `scope` joins `h` (preventing any timeout panic from deadlocking!).
            let _teardown = CancelAndFinishOnDrop {
                cancel: &cancel,
                warmed: &warmed_batch,
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            while warmed_batch.warmed_count() == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "dim1(d1) upfront batch discovery + warm_block timed out before publishing"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(_teardown);
            h.join()
                .unwrap_or_else(|_| panic!("dim1(d1) warm_block thread panicked"));
        });
        let rounds = batch_rounds_h
            .lock()
            .unwrap_or_else(|e| panic!("lock batch_rounds: {e}"))
            .clone();
        let mut batch_discovered_cold_slots: BTreeSet<H256> = BTreeSet::new();
        let mut max_cold_slots_in_one_round = 0usize;
        for round in &rounds {
            let round_slots: BTreeSet<H256> = round
                .iter()
                .filter_map(|&(addr, slot)| {
                    (addr == BATCH_CLAIM_ADDR
                        && slot >= H256::from_low_u64_be(4)
                        && slot < H256::from_low_u64_be(BATCH_ITEM_COUNT * 2))
                    .then_some(slot)
                })
                .collect();
            max_cold_slots_in_one_round = max_cold_slots_in_one_round.max(round_slots.len());
            batch_discovered_cold_slots.extend(round_slots);
        }
        let point_cold_reads = point_reads_h
            .lock()
            .unwrap_or_else(|e| panic!("lock point_reads: {e}"))
            .iter()
            .filter(|(addr, slot)| {
                *addr == BATCH_CLAIM_ADDR
                    && *slot >= H256::from_low_u64_be(4)
                    && *slot < H256::from_low_u64_be(BATCH_ITEM_COUNT * 2)
            })
            .count();
        let expected_cold_slots = (BATCH_ITEM_COUNT as usize * 2) - 4; // 28 cold slots (4..32)
        assert!(
            !rounds.is_empty() && rounds.len() <= 2,
            "dim1(d1) #7960 per-site stable-hit oracle MUST unlock all 28 remaining cold slots in 1..=2 discovery batch rounds (got {} rounds: {:?})",
            rounds.len(),
            rounds.iter().map(Vec::len).collect::<Vec<_>>()
        );
        assert_eq!(
            max_cold_slots_in_one_round,
            expected_cold_slots,
            "dim1(d1) single SiteOracle batch round MUST extrapolate all {expected_cold_slots} cold guarded slots 4..32 (got {max_cold_slots_in_one_round}, rounds={:?})",
            rounds.iter().map(Vec::len).collect::<Vec<_>>()
        );
        assert_eq!(
            batch_discovered_cold_slots.len(),
            expected_cold_slots,
            "dim1(d1) missing cold guarded slots from upfront discovery"
        );
        assert_eq!(
            point_cold_reads, 0,
            "dim1(d1) ordinary warming MUST execute 0 uncached point reads on cold guarded slots 4..32 after upfront discovery (got {point_cold_reads})"
        );
        assert_eq!(warmed_batch.warmed_count(), 1);
        let batch_serial =
            run_naive_serial_vm_oracle(&edb_store, &corpus.b1.header, &corpus.upfront_batch_block);
        let cancel_exec_b = AtomicBool::new(false);
        let batch_pipe = run_pipeline_with_optional_warmer(
            &corpus.upfront_batch_block,
            caching,
            Some(&warmed_batch),
            false,
            false,
            &cancel_exec_b,
            None,
        );
        assert_eq!(batch_pipe, batch_serial);
        assert_eq!(
            warmed_batch.reused_holds_passed(),
            1,
            "dim1(d1) canonical execution must reuse the upfront-discovered capture via holds()"
        );

        // (d2) End-to-end 12M-gas varying pointer-chain upfront warming + canonical execution
        // parity (`0 -> 1 -> ... -> 8 -> 0`). Verifies no multi-slot speculation bursts occur and
        // every cold chain slot `2..=8` is walked exactly once with exact serial digest parity.
        // (Direct `SiteObservation::Varying` extraction, retry selection, and self-pointer guard
        // invariants are additionally gated inside `make -C soundness backend-equiv` via
        // `ethrex-vm`'s `site_oracle_ignores_varying_linked_list_pointers` and
        // `site_observations_state_machine_and_self_pointer_guard`!)
        let inner_c = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1d2 vm_db: {e}"));
        let obs_c = ObservingVmDatabase::new(inner_c);
        let chain_rounds_h = obs_c.batch_storage_rounds_handle();
        let chain_points_h = obs_c.point_storage_reads_handle();
        let caching_c = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(obs_c) as DynVmDatabase),
            false,
        ));
        {
            use ethrex_levm::db::Database as LevmDatabase;
            let acct = caching_c
                .get_account_state(POINTER_CHAIN_ADDR)
                .unwrap_or_else(|e| panic!("seed POINTER_CHAIN_ADDR account: {e}"));
            let _ = caching_c
                .get_account_code(acct.code_hash)
                .unwrap_or_else(|e| panic!("seed POINTER_CHAIN_ADDR code: {e}"));
            let _ = caching_c
                .get_account_state(corpus.b2_senders[1])
                .unwrap_or_else(|e| panic!("seed s1 account: {e}"));
            for slot_idx in 0..2u64 {
                let _ = caching_c
                    .get_storage_value(POINTER_CHAIN_ADDR, H256::from_low_u64_be(slot_idx))
                    .unwrap_or_else(|e| panic!("seed POINTER_CHAIN_ADDR slot {slot_idx}: {e}"));
            }
        }
        chain_rounds_h
            .lock()
            .unwrap_or_else(|e| panic!("clear chain_rounds: {e}"))
            .clear();
        chain_points_h
            .lock()
            .unwrap_or_else(|e| panic!("clear chain_points: {e}"))
            .clear();

        let warmed_chain = WarmedTxs::new(1);
        let cancel_c = AtomicBool::new(false);
        std::thread::scope(|s| {
            let caching_w = caching_c.clone();
            let block_ref = &corpus.upfront_chain_block;
            let cancel_ref = &cancel_c;
            let warmed_ref = &warmed_chain;
            let h = s.spawn(move || {
                LEVM::warm_block(
                    block_ref,
                    caching_w,
                    VMType::L1,
                    &NativeCrypto,
                    cancel_ref,
                    None,
                    Some(warmed_ref), // REQUIRED by `levm/mod.rs:21251` for upfront discovery!
                    true,
                    None,
                    None,
                )
                .unwrap_or_else(|e| panic!("dim1d2 upfront chain warm_block: {e}"));
            });
            let _teardown = CancelAndFinishOnDrop {
                cancel: &cancel_c,
                warmed: &warmed_chain,
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            while warmed_chain.warmed_count() == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "dim1(d2) upfront chain discovery + warm_block timed out before publishing"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(_teardown);
            h.join()
                .unwrap_or_else(|_| panic!("dim1(d2) warm_block thread panicked"));
        });
        let chain_rounds = chain_rounds_h
            .lock()
            .unwrap_or_else(|e| panic!("lock chain_rounds: {e}"))
            .clone();
        let chain_points = chain_points_h
            .lock()
            .unwrap_or_else(|e| panic!("lock chain_points: {e}"))
            .clone();
        let chain_batch_slots: usize = chain_rounds
            .iter()
            .flat_map(|r| r.iter())
            .filter(|(addr, _)| *addr == POINTER_CHAIN_ADDR)
            .count();
        assert_eq!(
            chain_batch_slots, 0,
            "dim1(d2) Varying site rejection must produce 0 multi-slot speculation batches on POINTER_CHAIN_ADDR (got {chain_batch_slots})"
        );
        let mut seen_cold_chain_slots: BTreeSet<H256> = BTreeSet::new();
        for &(addr, slot) in &chain_points {
            if addr == POINTER_CHAIN_ADDR {
                assert!(
                    (slot >= H256::from_low_u64_be(2) && slot <= H256::from_low_u64_be(8))
                        || slot == H256::from_low_u64_be(99),
                    "dim1(d2) Varying pointer-chain must never read bogus or already-warm slot {slot:#x}"
                );
                if slot <= H256::from_low_u64_be(8) {
                    assert!(
                        seen_cold_chain_slots.insert(slot),
                        "dim1(d2) cold pointer-chain slot {slot:#x} fetched more than once"
                    );
                }
            }
        }
        assert_eq!(
            seen_cold_chain_slots.len(),
            7,
            "dim1(d2) pointer-chain must walk all 7 remaining cold slots 2..=8 exactly once (got {})",
            seen_cold_chain_slots.len()
        );
        assert_eq!(warmed_chain.warmed_count(), 1);
        let chain_serial =
            run_naive_serial_vm_oracle(&edb_store, &corpus.b1.header, &corpus.upfront_chain_block);
        let cancel_exec_c = AtomicBool::new(false);
        let chain_pipe = run_pipeline_with_optional_warmer(
            &corpus.upfront_chain_block,
            caching_c,
            Some(&warmed_chain),
            false,
            false,
            &cancel_exec_c,
            None,
        );
        assert_eq!(chain_pipe, chain_serial);
        assert_eq!(warmed_chain.reused_holds_passed(), 1);

        // (d3) Full 22-tx B2 concurrent warm_block(discovery=true) + IraReadArena ON parity.
        edb_store.set_ira_arena_override(Some(true), Some(true));
        let vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim1d3 vm_db: {e}"));
        let caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(vm_db) as DynVmDatabase),
            false,
        ));
        let warmed = WarmedTxs::new(corpus.b2.body.transactions.len());
        let cancel_b2 = AtomicBool::new(false);
        let digest = run_pipeline_with_optional_warmer(
            &corpus.b2,
            caching,
            Some(&warmed),
            true,
            true,
            &cancel_b2,
            None,
        );
        assert_eq!(
            digest, serial_digest,
            "dim1(d3) full B2 Tier-3 discovery + Ira-ON diverged from naive serial"
        );
    }

    // Full persisted add_block_pipeline on EthrexDB matches serial execution roots & watched state.
    edb_bc
        .add_block_pipeline(corpus.b2.clone(), None)
        .unwrap_or_else(|e| panic!("EthrexDB add_block_pipeline B2: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, corpus.b2.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("EthrexDB FCU B2: {e}"));
    let persisted_b2 = capture_persisted_snapshot(
        &edb_store,
        &corpus.b2,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;
    assert_eq!(persisted_b2.receipts_root, serial_digest.receipts_root);
    assert_eq!(persisted_b2.logs_bloom, serial_digest.logs_bloom);
    assert_eq!(edb_store.ira_pin_counts(), (0, 0));

    drop(edb_bc);
    drop(stale_bc);
    edb_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown edb_store: {e}"));
    stale_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown stale_store: {e}"));
}

/// Dimension 2 (`P0.G3`): Effective worker counts (`1` vs `2` vs `4` via Rayon pools `1/3/5`),
/// permuted submission/completion orders across Block-STM / `OverlayHistory` / `SpecSlotWriters`
/// (`#7962`) / `StreamingReceiptsHasher` (`#7953`), plus concurrent `IraReadArena` producer +
/// point-reader lookup + explicit cancel & `base_snap` fallback (`#7955`).
#[tokio::test]
async fn opt_indep_worker_counts_and_single_flight_concurrency_orders() {
    let corpus = build_opt_indep_corpus().await;

    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let mut edb_store = Store::new_with_config(
        edb_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open EthrexDB: {e}"));
    edb_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init EthrexDB: {e}"));
    edb_store.set_ira_arena_override(Some(true), Some(true));

    let genesis_hash = edb_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();
    let edb_bc = Blockchain::default_with_store(edb_store.clone());
    edb_bc
        .add_block_pipeline(corpus.b1.clone(), None)
        .unwrap_or_else(|e| panic!("import B1: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, corpus.b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU B1: {e}"));

    let serial_digest = run_naive_serial_vm_oracle(&edb_store, &corpus.b1.header, &corpus.b2);

    // Production reserves 1 Rayon thread (`pool_threads.saturating_sub(1)`), so pools of 1, 3,
    // and 5 threads yield genuine effective prewarm worker counts 1, 2, and 4! Also vary tx
    // submission order (forward, reversed, odd/even interleaved) to perturb completion orders.
    let worker_configs: [(usize, usize, &str); 3] =
        [(1, 1, "forward"), (3, 2, "reversed"), (5, 4, "interleaved")];
    let mut streamed_receipts_hits = 0usize;
    for (pool_threads, max_workers, order_mode) in worker_configs {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(pool_threads)
            .build()
            .unwrap_or_else(|e| panic!("build {pool_threads}-thread pool: {e}"));

        let prewarm = PrewarmedTxMap::new();
        let prewarm_vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("workers={max_workers} prewarm vm_db: {e}"));
        let prewarm_caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(prewarm_vm_db) as DynVmDatabase),
            false,
        ));
        // Permute sender-group ordering across worker runs while preserving valid per-sender
        // ascending nonce order so every sender group executes and seeds non-vacuously!
        let base_pairs: Vec<(&Transaction, Address)> = corpus
            .b2
            .body
            .transactions
            .iter()
            .zip(corpus.b2_senders.iter().copied())
            .collect();
        let mut by_sender: BTreeMap<Address, Vec<(&Transaction, Address)>> = BTreeMap::new();
        for pair in &base_pairs {
            by_sender.entry(pair.1).or_default().push(*pair);
        }
        let txs_with_sender: Vec<(&Transaction, Address)> = match order_mode {
            "reversed" => by_sender.into_values().rev().flatten().collect(),
            "interleaved" => {
                let mut groups: Vec<Vec<(&Transaction, Address)>> =
                    by_sender.into_values().rev().collect();
                let mut reordered = Vec::with_capacity(base_pairs.len());
                let max_len = groups.iter().map(Vec::len).max().unwrap_or(0);
                for round in 0..max_len {
                    for g in &mut groups {
                        if round < g.len() {
                            reordered.push(g[round]);
                        }
                    }
                }
                reordered
            }
            _ => base_pairs,
        };
        pool.install(|| {
            LEVM::warm_txs_capturing(
                &txs_with_sender,
                &corpus.b2.header,
                prewarm_caching,
                VMType::L1,
                &NativeCrypto,
                &|| false,
                &|| false,
                Some(&prewarm),
                Some(max_workers),
            )
        })
        .unwrap_or_else(|e| panic!("workers={max_workers} warm_txs_capturing: {e}"));

        let exec_vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("workers={max_workers} exec vm_db: {e}"));
        let exec_caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(exec_vm_db) as DynVmDatabase),
            false,
        ));
        let warmed = WarmedTxs::new(corpus.b2.body.transactions.len());
        let seeded = warmed.seed_from_prewarmed(
            &corpus.b2.body.transactions,
            &corpus.b2.header,
            &corpus.genesis.config,
            &prewarm,
            &NativeCrypto,
        );
        assert!(
            seeded > 0 && warmed.warmed_count() > 0,
            "workers={max_workers} ({order_mode}): must populate >= 1 speculative WarmedTxs slot"
        );
        let cancel = AtomicBool::new(false);
        let (digest, had_streamed) = run_pipeline_with_optional_warmer_and_stream_flag(
            &corpus.b2,
            exec_caching,
            Some(&warmed),
            true,
            true,
            &cancel,
            Some(&pool),
        );
        if had_streamed {
            streamed_receipts_hits += 1;
        }
        assert_eq!(
            digest, serial_digest,
            "workers={max_workers} ({order_mode}): Block-STM / OverlayHistory / SpecSlotWriters diverged from serial"
        );
        assert!(
            warmed.reused_holds_passed() > 0,
            "workers={max_workers} ({order_mode}): canonical execution must genuinely reuse seeded captures via holds() (got 0)"
        );
        assert_eq!(
            edb_store.ira_pin_counts(),
            (0, 0),
            "workers={max_workers} ({order_mode}): Ira pin leak"
        );
    }
    assert!(
        streamed_receipts_hits > 0,
        "StreamingReceiptsHasher must produce precomputed (receipts_root, logs_bloom) on >= 1 of the 3 22-tx worker-matrix runs"
    );

    // End-to-end StoreVmDatabase concurrent IraReadArena producer (`prepare_ira_primary`) +
    // point readers (`get_account_state` & `get_storage_slot`) + cancelled mixed-batch check
    // (`Ok(None)`) + `cancel_ira_arena()` post-cancel uncached storage-slot & fresh-VM-DB fallback!
    // (Deterministic `wait_bounded`/`waiters_entered` single-flight coalescing, bounded timeout,
    // `cancel_and_release` wakeup, and feeder-panic tests run directly in `make -C soundness
    // backend-equiv` via `ethrex-storage`'s `ira_arena_singleflight_coalesces_publishes_and_never_deadlocks`.)
    let probe_accts = [
        BATCH_CLAIM_ADDR,
        POINTER_CHAIN_ADDR,
        STORAGE_RW_ADDR,
        CODE_FACTORY_ADDR,
        corpus.deployed_child,
    ];
    let mut probe_slots = Vec::with_capacity(40);
    for i in 0..(BATCH_ITEM_COUNT * 2) {
        probe_slots.push((BATCH_CLAIM_ADDR, H256::from_low_u64_be(i)));
    }
    for i in 0..8u64 {
        probe_slots.push((POINTER_CHAIN_ADDR, H256::from_low_u64_be(i)));
    }
    probe_slots.push((STORAGE_RW_ADDR, H256::from_low_u64_be(7)));

    // Capture Ira-OFF reference ground truth.
    edb_store.set_ira_arena_override(Some(false), Some(false));
    let ref_vm_db =
        StoreVmDatabase::new_with_unshared_state_view(edb_store.clone(), corpus.b1.header.clone())
            .unwrap_or_else(|e| panic!("Ira-OFF ref vm_db: {e}"));
    let expected_accts: Vec<_> = probe_accts
        .iter()
        .map(|&a| {
            ref_vm_db
                .get_account_state(a)
                .unwrap_or_else(|e| panic!("ref account {a:?}: {e}"))
        })
        .collect();
    let expected_slots: Vec<_> = probe_slots
        .iter()
        .map(|&(a, s)| {
            ref_vm_db
                .get_storage_slot(a, s)
                .unwrap_or_else(|e| panic!("ref slot ({a:?}, {s:#x}): {e}"))
        })
        .collect();
    drop(ref_vm_db);

    edb_store.set_ira_arena_override(Some(true), Some(true));
    let (pw0, _, ph0, _) = edb_store.ira_detailed_activity_counts();
    let shared_vm_db = Arc::new(
        StoreVmDatabase::new_with_unshared_state_view(edb_store.clone(), corpus.b1.header.clone())
            .unwrap_or_else(|e| panic!("shared Ira-ON vm_db: {e}")),
    );
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::with_capacity(4);
    for tid in 0..4usize {
        let vm = shared_vm_db.clone();
        let bar = barrier.clone();
        let slots_vec = probe_slots.clone();
        let exp_accts = expected_accts.clone();
        let exp_slots = expected_slots.clone();
        handles.push(std::thread::spawn(move || {
            bar.wait();
            match tid {
                // Thread 0: primary wave producer (`register_inflight` + `prepare_primary`).
                0 => {
                    let cancel = AtomicBool::new(false);
                    vm.prepare_ira_primary(&probe_accts, &slots_vec, &cancel)
                        .unwrap_or_else(|e| panic!("producer prepare_ira_primary failed: {e}"));
                }
                // Thread 1: explicitly cancelled mixed-batch caller MUST return `Ok(None)`.
                1 => {
                    let local_cancel = AtomicBool::new(true);
                    let res = vm
                        .get_mixed_state_batch_counted_with_root_hints(
                            &probe_accts,
                            &slots_vec,
                            false,
                            Some(&local_cancel),
                        )
                        .unwrap_or_else(|e| panic!("cancelled mixed batch must not error: {e}"));
                    assert!(
                        res.is_none(),
                        "cancelled mixed batch MUST return Ok(None), never partial/fabricated data"
                    );
                }
                // Threads 2 & 3: concurrent point readers hitting `get_account_state` &
                // `get_storage_slot`.
                _ => {
                    for (idx, &addr) in probe_accts.iter().enumerate() {
                        let got = vm
                            .get_account_state(addr)
                            .unwrap_or_else(|e| panic!("reader {tid} account {addr:?}: {e}"));
                        assert_eq!(
                            got, exp_accts[idx],
                            "reader {tid} account {addr:?} diverged from Ira-OFF"
                        );
                    }
                    for (idx, &(addr, slot)) in slots_vec.iter().enumerate() {
                        let got = vm.get_storage_slot(addr, slot).unwrap_or_else(|e| {
                            panic!("reader {tid} slot ({addr:?}, {slot:#x}): {e}")
                        });
                        assert_eq!(
                            got, exp_slots[idx],
                            "reader {tid} slot ({addr:?}, {slot:#x}) diverged from Ira-OFF"
                        );
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join()
            .unwrap_or_else(|_| panic!("concurrent Ira worker panicked"));
    }
    // Verify post-prepare point reads hit the primary arena (`ph1 > ph0`), then deactivate the
    // arena via `cancel_ira_arena()` and prove BOTH uncached storage-slot reads on `shared_vm_db`
    // (never cached in `account_state_cache`) AND account+slot reads on a fresh `StoreVmDatabase`
    // fall back cleanly to canonical `base_snap` / EthrexDB state!
    for (idx, &(addr, slot)) in probe_slots.iter().enumerate() {
        assert_eq!(
            shared_vm_db
                .get_storage_slot(addr, slot)
                .unwrap_or_else(|e| panic!("post-prepare slot read: {e}")),
            expected_slots[idx]
        );
    }
    let (pw1, _, ph1, _) = edb_store.ira_detailed_activity_counts();
    assert!(
        pw1 > pw0 && ph1 > ph0,
        "concurrent IraReadArena test must record primary wave & primary hits (pw: {pw0}->{pw1}, ph: {ph0}->{ph1})"
    );
    shared_vm_db.cancel_ira_arena();
    assert!(shared_vm_db.is_ira_arena_cancelled());
    // Storage slots are NOT cached in `StoreVmDatabase::account_state_cache`, so reading them
    // after `cancel_ira_arena()` exercises the deactivated-arena backend fallback directly.
    for (idx, &(addr, slot)) in probe_slots.iter().enumerate() {
        assert_eq!(
            shared_vm_db
                .get_storage_slot(addr, slot)
                .unwrap_or_else(|e| panic!("post-cancel slot fallback ({addr:?}, {slot:#x}): {e}")),
            expected_slots[idx],
            "post-cancel IraReadArena fallback slot diverged from Ira-OFF"
        );
    }
    drop(shared_vm_db);
    assert_eq!(
        edb_store.ira_pin_counts(),
        (0, 0),
        "concurrent IraReadArena + cancel leaked pins"
    );
    // Also verify a fresh `StoreVmDatabase` (empty `account_state_cache`) reads exact accounts +
    // slots after the prior arena was cancelled and dropped.
    let fresh_vm_db =
        StoreVmDatabase::new_with_unshared_state_view(edb_store.clone(), corpus.b1.header.clone())
            .unwrap_or_else(|e| panic!("fresh post-cancel vm_db: {e}"));
    for (idx, &addr) in probe_accts.iter().enumerate() {
        assert_eq!(
            fresh_vm_db
                .get_account_state(addr)
                .unwrap_or_else(|e| panic!("fresh post-cancel account: {e}")),
            expected_accts[idx]
        );
    }
    drop(fresh_vm_db);
    assert_eq!(edb_store.ira_pin_counts(), (0, 0));

    drop(edb_bc);
    edb_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown edb_store: {e}"));
}

/// Dimension 3 (`P0.G3`): Cold/disabled (`0` budget), partial (bounded positive per-shard capacity),
/// warm, and cold-reopened caches (`FlatStateCache`, `CodeSlab`, `IraReadArena`, SHA-256 precompile
/// cache, and Amsterdam BAL toggle matrix) MUST all produce 100% bit-identical state & metadata.
#[tokio::test]
async fn opt_indep_cold_warm_and_partially_populated_caches() {
    let corpus = build_opt_indep_corpus().await;

    // 1. Reference: cold naive serial (FlatStateCache disabled, Ira-OFF, precompile_cache OFF) on in-memory MPT.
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
    let mut serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone())
        .with_flat_state_cache(FlatStateCacheBudget {
            slot_bytes: 0,
            account_bytes: 0,
        });
    assert!(!serial_mpt_bc.flat_state_cache().is_enabled());
    serial_mpt_bc.options.precompile_cache_enabled = false;
    for blk in [&corpus.b1, &corpus.b2] {
        serial_mpt_bc
            .add_block(blk.clone())
            .unwrap_or_else(|e| panic!("serial in-memory MPT block {}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("serial in-memory MPT FCU {}: {e}", blk.header.number));
    }
    let ref_b2 = capture_persisted_snapshot(
        &serial_mpt_store,
        &corpus.b2,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;

    // 2..5. EthrexDB cache matrix:
    // - `disabled_fsc_ira_off`: explicit 0-byte FlatStateCache (`is_enabled() == false`), Ira-OFF, precompile OFF
    // - `partial_fsc_ira_on`: 4 KiB/shard (1 MiB total -> genuine bounded positive capacity!), Ira-ON, precompile ON
    // - `warm_full_fsc_ira_on`: 8 MiB FlatStateCache, Ira-ON, precompile ON
    // - `cold_reopened_codeslab_ira_on`: shutdown after B1 & cold reopen before B2
    let configs: [(&str, FlatStateCacheBudget, bool, bool, bool, bool); 4] = [
        (
            "disabled_fsc_ira_off",
            FlatStateCacheBudget {
                slot_bytes: 0,
                account_bytes: 0,
            },
            false,
            false,
            false,
            false,
        ),
        (
            "partial_fsc_ira_on",
            FlatStateCacheBudget {
                slot_bytes: 256 * 4096,
                account_bytes: 256 * 4096,
            },
            true,
            true,
            true,
            false,
        ),
        (
            "warm_full_fsc_ira_on",
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
            true,
            true,
            true,
            false,
        ),
        (
            "cold_reopened_codeslab_ira_on",
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
            true,
            true,
            true,
            true,
        ),
    ];

    let expected_codes = corpus.expected_code_refs();
    let mut partial_cap = 0usize;
    let mut warm_cap = 0usize;

    for (label, fsc_budget, expect_fsc_enabled, ira_on, precompile_cache, cold_reopen_before_b2) in
        configs
    {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{label} tempdir: {e}"));
        {
            let mut store = Store::new_with_config(
                dir.path(),
                EngineType::EthrexDbPureRust,
                small_store_config(),
            )
            .unwrap_or_else(|e| panic!("{label} open EthrexDB: {e}"));
            store
                .add_initial_state(corpus.genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("{label} init: {e}"));
            store.set_ira_arena_override(Some(ira_on), Some(ira_on));
            let mut bc =
                Blockchain::default_with_store(store.clone()).with_flat_state_cache(fsc_budget);
            bc.options.precompile_cache_enabled = precompile_cache;
            assert_eq!(
                bc.flat_state_cache().is_enabled(),
                expect_fsc_enabled,
                "{label}: FlatStateCache::is_enabled() mismatch"
            );
            // `capacity_entries()` returns `(accounts, slots)`; `usage()` returns `(total_entries, allocated_bytes)`.
            let (acct_cap, slot_cap) = bc.flat_state_cache().capacity_entries();
            if expect_fsc_enabled {
                assert!(
                    acct_cap > 0 && slot_cap > 0,
                    "{label}: enabled FlatStateCache must have positive capacity (accounts={acct_cap}, slots={slot_cap})"
                );
            } else {
                assert_eq!((acct_cap, slot_cap), (0, 0));
            }
            if label == "partial_fsc_ira_on" {
                partial_cap = slot_cap;
            } else if label == "warm_full_fsc_ira_on" {
                warm_cap = slot_cap;
            }

            bc.add_block_pipeline(corpus.b1.clone(), None)
                .unwrap_or_else(|e| panic!("{label} import B1: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, corpus.b1.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("{label} FCU B1: {e}"));
            bc.flat_state_cache().settle();
            if expect_fsc_enabled {
                let (total_entries, allocated_bytes) = bc.flat_state_cache().usage();
                assert!(
                    total_entries > 0 && allocated_bytes > 0,
                    "{label}: FlatStateCache must be populated after B1 (entries={total_entries}, bytes={allocated_bytes})"
                );
                // Prove genuine partial residency before B2: B1-written slot `(STORAGE_RW_ADDR, 7)`
                // MUST be a cache hit, while genesis-only `(BATCH_CLAIM_ADDR, 0)` (not touched in B1)
                // MUST be a cache miss (exercising mixed hit + miss fallback during B2)!
                let (_, resident_b1_slots) =
                    assert_flat_cache_matches_store_non_vacuously(&bc, &store, &corpus.b1.header);
                assert_eq!(
                    resident_b1_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))),
                    Some(&U256::from(0x1111u64)),
                    "{label}: B1-written slot 7 must be resident in FlatStateCache before B2"
                );
                assert!(
                    !resident_b1_slots.contains_key(&(BATCH_CLAIM_ADDR, H256::from_low_u64_be(0))),
                    "{label}: genesis-only BATCH_CLAIM_ADDR[0] must be absent (cold miss) in FlatStateCache before B2"
                );
            } else {
                assert_eq!(bc.flat_state_cache().usage(), (0, 0));
            }

            if !cold_reopen_before_b2 {
                bc.add_block_pipeline(corpus.b2.clone(), None)
                    .unwrap_or_else(|e| panic!("{label} import B2: {e}"));
                apply_fork_choice_with_deep_reorg(
                    &bc,
                    corpus.b2.hash(),
                    genesis_hash,
                    genesis_hash,
                )
                .await
                .unwrap_or_else(|e| panic!("{label} FCU B2: {e}"));
                bc.flat_state_cache().settle();
                if expect_fsc_enabled {
                    assert_flat_cache_matches_store_non_vacuously(&bc, &store, &corpus.b2.header);
                }

                // Measure Ira activity produced by block import BEFORE any diagnostic probe.
                let (import_waves, import_hits) = store.ira_activity_counts();
                if !ira_on {
                    assert_eq!(
                        (import_waves, import_hits),
                        (0, 0),
                        "{label}: Ira-OFF must record (0, 0) activity during B1+B2 import"
                    );
                } else {
                    // Explicitly probe IraReadArena on post-B2 state and verify delta > 0.
                    let vm = StoreVmDatabase::new_with_unshared_state_view(
                        store.clone(),
                        corpus.b2.header.clone(),
                    )
                    .unwrap_or_else(|e| panic!("{label} ira probe vm: {e}"));
                    let cancel = AtomicBool::new(false);
                    vm.prepare_ira_primary(
                        &[BATCH_CLAIM_ADDR],
                        &[(BATCH_CLAIM_ADDR, H256::from_low_u64_be(200))],
                        &cancel,
                    )
                    .unwrap_or_else(|e| panic!("{label} ira probe prepare: {e}"));
                    let val = vm
                        .get_storage_slot(BATCH_CLAIM_ADDR, H256::from_low_u64_be(200))
                        .unwrap_or_else(|e| panic!("{label} ira probe read: {e}"));
                    assert_eq!(
                        val,
                        Some(U256::from((BATCH_ITEM_COUNT * (BATCH_ITEM_COUNT + 1)) / 2))
                    );
                    drop(vm);
                    let (after_waves, after_hits) = store.ira_activity_counts();
                    assert!(
                        after_waves > import_waves && after_hits > import_hits,
                        "{label}: Ira-ON probe must advance waves & hits ({import_waves}->{after_waves}, {import_hits}->{after_hits})"
                    );
                }

                let snap = capture_persisted_snapshot(
                    &store,
                    &corpus.b2,
                    &corpus.watched_accounts,
                    &corpus.watched_slots,
                )
                .await;
                assert_eq!(
                    snap, ref_b2,
                    "{label}: B2 diverged from cold serial in-memory MPT"
                );
                assert_ethrexdb_code_slab_attached(label, dir.path(), &store);
                assert_code_and_metadata_parity(
                    label,
                    &store,
                    &serial_mpt_store,
                    &expected_codes,
                    &[ABSENT_CODE_HASH],
                );
                assert_eq!(store.ira_pin_counts(), (0, 0), "{label}: Ira pin leak");
            }
            drop(bc);
            if cold_reopen_before_b2 {
                // A shutdown leaves the last 128 blocks unsealed, for them to be replayed.
                store
                    .checkpoint_inline_merkle_v2_through(corpus.b1.hash())
                    .unwrap_or_else(|e| panic!("{label} checkpoint B1: {e}"));
            }
            store
                .shutdown()
                .await
                .unwrap_or_else(|e| panic!("{label} shutdown: {e}"));
        }

        if cold_reopen_before_b2 {
            let mut reopened = Store::new_with_config(
                dir.path(),
                EngineType::EthrexDbPureRust,
                small_store_config(),
            )
            .unwrap_or_else(|e| panic!("{label} reopen EthrexDB: {e}"));
            reopened
                .add_initial_state(corpus.genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("{label} reopen init: {e}"));
            assert_eq!(
                reopened.inline_merkle_v2_durable_head_block(),
                Some((
                    corpus.b1.header.number,
                    corpus.b1.hash(),
                    corpus.b1.header.state_root
                )),
                "{label}: B2 must read the state of B1 from disk"
            );
            reopened.set_ira_arena_override(Some(ira_on), Some(ira_on));
            assert_ethrexdb_code_slab_attached(label, dir.path(), &reopened);

            let mut bc =
                Blockchain::default_with_store(reopened.clone()).with_flat_state_cache(fsc_budget);
            bc.options.precompile_cache_enabled = precompile_cache;
            bc.add_block_pipeline(corpus.b2.clone(), None)
                .unwrap_or_else(|e| panic!("{label} reopened import B2: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, corpus.b2.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("{label} reopened FCU B2: {e}"));
            bc.flat_state_cache().settle();

            let snap = capture_persisted_snapshot(
                &reopened,
                &corpus.b2,
                &corpus.watched_accounts,
                &corpus.watched_slots,
            )
            .await;
            assert_eq!(
                snap, ref_b2,
                "{label}: cold-reopened B2 diverged from cold serial in-memory MPT"
            );
            assert_code_and_metadata_parity(
                label,
                &reopened,
                &serial_mpt_store,
                &expected_codes,
                &[ABSENT_CODE_HASH],
            );
            assert_eq!(
                reopened.ira_pin_counts(),
                (0, 0),
                "{label}: cold-reopened Ira pin leak"
            );
            drop(bc);
            reopened
                .shutdown()
                .await
                .unwrap_or_else(|e| panic!("{label} shutdown reopened: {e}"));
        }
    }
    assert!(
        partial_cap > 0 && warm_cap > partial_cap,
        "partial FSC capacity ({partial_cap}) must be > 0 and strictly smaller than warm FSC capacity ({warm_cap})"
    );

    // 6. Amsterdam BAL toggle matrix across BOTH EthrexDB (`bal_parallel_exec`, `bal_prefetch`)
    // and in-memory MPT (where synthesized `bal_parallel_trie_enabled` is active, unlike EthrexDB v6
    // which intentionally bypasses synthesized BAL trie execution per `blockchain.rs:5560-5568`),
    // verifying bit-identical persisted snapshots AND persisted `get_block_access_list()` equality!
    {
        let a0 = TestAccount::from_seed_byte(21);
        let a1 = TestAccount::from_seed_byte(22);
        let a2 = TestAccount::from_seed_byte(23);
        let ams_accts = [a0.clone(), a1.clone(), a2.clone()];
        let ams_genesis = build_test_genesis("fixtures/genesis/l1-bal.json", &ams_accts);
        let ((blk_n, bal_n), _) =
            build_two_block_corpus(ams_genesis.clone(), &ams_accts, (Some(1), Some(2))).await;
        let bal_n = bal_n.unwrap_or_else(|| panic!("Amsterdam corpus must supply BAL"));
        let ams_watched_accts = vec![a0.address, a1.address, a2.address, STORAGE_RW_ADDR];
        let ams_watched_slots = vec![
            (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
            (STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
        ];

        let mut baseline_snap = None;
        for (engine, engine_label, bal_par_exec, bal_prefetch, bal_par_trie) in [
            (
                EngineType::EthrexDbPureRust,
                "ethrexdb",
                false,
                false,
                false,
            ),
            (EngineType::EthrexDbPureRust, "ethrexdb", true, false, false),
            (EngineType::EthrexDbPureRust, "ethrexdb", true, true, true),
            (EngineType::InMemory, "memory", true, true, false),
            (EngineType::InMemory, "memory", true, true, true),
        ] {
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("ams tempdir: {e}"));
            let mut store = Store::new_with_config(dir.path(), engine, small_store_config())
                .unwrap_or_else(|e| panic!("ams open {engine_label}: {e}"));
            store
                .add_initial_state(ams_genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("ams init {engine_label}: {e}"));
            let ams_gen_hash = store
                .get_block_header(0)
                .unwrap_or_else(|e| panic!("ams genesis: {e}"))
                .unwrap_or_else(|| panic!("missing ams genesis"))
                .hash();
            let mut bc = Blockchain::default_with_store(store.clone());
            bc.options.bal_parallel_exec_enabled = bal_par_exec;
            bc.options.bal_prefetch_enabled = bal_prefetch;
            bc.options.bal_parallel_trie_enabled = bal_par_trie;
            let ret = bc
                .add_block_pipeline_bal(blk_n.clone(), Some(Arc::new(bal_n.clone())))
                .unwrap_or_else(|e| {
                    panic!(
                        "ams {engine_label} toggles ({bal_par_exec},{bal_prefetch},{bal_par_trie}) failed: {e}"
                    )
                });
            assert_eq!(
                ret.is_none(),
                bal_par_exec,
                "Amsterdam {engine_label} parallel BAL return flag must match bal_parallel_exec_enabled={bal_par_exec}"
            );
            apply_fork_choice_with_deep_reorg(&bc, blk_n.hash(), ams_gen_hash, ams_gen_hash)
                .await
                .unwrap_or_else(|e| panic!("ams {engine_label} FCU: {e}"));
            let snap =
                capture_persisted_snapshot(&store, &blk_n, &ams_watched_accts, &ams_watched_slots)
                    .await;
            let persisted_bal = store
                .get_block_access_list(blk_n.hash())
                .unwrap_or_else(|e| panic!("ams {engine_label} get_block_access_list: {e}"));
            assert_eq!(
                persisted_bal,
                Some(bal_n.clone()),
                "Amsterdam {engine_label} ({bal_par_exec},{bal_prefetch},{bal_par_trie}): persisted BAL diverged from expected BAL"
            );
            if let Some(ref base) = baseline_snap {
                assert_eq!(
                    &snap, base,
                    "Amsterdam {engine_label} BAL toggle ({bal_par_exec},{bal_prefetch},{bal_par_trie}) diverged!"
                );
            } else {
                baseline_snap = Some(snap);
            }
            drop(bc);
            store
                .shutdown()
                .await
                .unwrap_or_else(|e| panic!("ams {engine_label} shutdown: {e}"));
        }
    }

    drop(serial_mpt_bc);
    serial_mpt_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown serial_mpt_store: {e}"));
}

/// Dimension 4 (`P0.G3`): Deterministic cancellation during speculative execution:
/// - 4a: Pre-cancelled `warm_block` (`warmed_count() == 0`) AND deterministic read-gated mid-flight
///   `warm_block` cancellation via `ObservingVmDatabase::with_cancel_after_reads` (zero `yield_now`
///   race; proves strictly partial warming `< total_txs`!) handed off to canonical execution.
/// - 4b: Single-threaded per-JUMP `vm_should_stop` hook (`jump_polls >= 4`, strictly partial capture).
/// - 4c: Explicit `IraReadArena::cancel_ira_arena()` pin release (`(1,1) -> (0,1) -> (0,0)`).
#[tokio::test]
async fn opt_indep_cancellation_during_speculative_execution_and_prewarm() {
    let corpus = build_opt_indep_corpus().await;

    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let mut edb_store = Store::new_with_config(
        edb_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open EthrexDB: {e}"));
    edb_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init EthrexDB: {e}"));
    edb_store.set_ira_arena_override(Some(true), Some(true));

    let genesis_hash = edb_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();
    let edb_bc = Blockchain::default_with_store(edb_store.clone());
    edb_bc
        .add_block_pipeline(corpus.b1.clone(), None)
        .unwrap_or_else(|e| panic!("import B1: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, corpus.b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU B1: {e}"));

    let serial_digest = run_naive_serial_vm_oracle(&edb_store, &corpus.b1.header, &corpus.b2);
    let total_txs = corpus.b2.body.transactions.len();

    // 4a-1. Pre-cancelled `warm_block` MUST capture 0 transactions and still execute bit-identically.
    {
        let vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim4a1 vm_db: {e}"));
        let caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(vm_db) as DynVmDatabase),
            false,
        ));
        let warmed = WarmedTxs::new(total_txs);
        let cancel = AtomicBool::new(true);
        LEVM::warm_block(
            &corpus.b2,
            caching.clone(),
            VMType::L1,
            &NativeCrypto,
            &cancel,
            None,
            Some(&warmed),
            true,
            None,
            None,
        )
        .unwrap_or_else(|e| panic!("dim4a1 pre-cancelled warm_block failed: {e}"));
        assert_eq!(
            warmed.warmed_count(),
            0,
            "pre-cancelled warm_block must warm 0 transactions"
        );
        let digest = run_pipeline_with_optional_warmer(
            &corpus.b2,
            caching,
            Some(&warmed),
            false,
            false,
            &cancel,
            None,
        );
        assert_eq!(digest, serial_digest);
        assert_eq!(edb_store.ira_pin_counts(), (0, 0));
    }

    // 4a-2. Deterministic strictly-partial mid-flight `warm_block` cancel: single-thread Rayon pool
    // + `ObservingVmDatabase::with_cancel_when` waits until the first tx publishes into `WarmedTxs`
    // (`warmed.warmed_count() >= 1`), then deterministically flips `cancel` on the very next
    // backing storage read (`0 < partial_warmed < total_txs`) — ZERO timing race & ZERO magic count!
    {
        let pool_1 = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap_or_else(|e| panic!("dim4a2 1-thread pool: {e}"));
        let cancel = Arc::new(AtomicBool::new(false));
        let warmed = Arc::new(WarmedTxs::new(total_txs));
        let warmed_for_pred = warmed.clone();
        let inner = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim4a2 vm_db: {e}"));
        let observer =
            ObservingVmDatabase::new(inner).with_cancel_when(cancel.clone(), move |_reads| {
                if warmed_for_pred.warmed_count() >= 1 {
                    warmed_for_pred.finish();
                    true
                } else {
                    false
                }
            });
        let reads_counter = observer.slot_reads_handle();
        let caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(observer) as DynVmDatabase),
            false,
        ));
        // Bounded 15s watchdog guarantees standalone `warm_block` can never hang CI even if a
        // regression prevents `with_cancel_when` from firing.
        let watchdog_done = Arc::new((Mutex::new(false), Condvar::new()));
        let watchdog_fired = Arc::new(AtomicBool::new(false));
        std::thread::scope(|s| {
            let wd_done = watchdog_done.clone();
            let wd_fired = watchdog_fired.clone();
            let wd_cancel = cancel.clone();
            let wd_warmed = warmed.clone();
            let wd_handle = s.spawn(move || {
                if let Ok(done) = wd_done.0.lock()
                    && !*done
                    && let Ok((guard, wait_res)) =
                        wd_done
                            .1
                            .wait_timeout_while(done, Duration::from_secs(15), |d| !*d)
                    && wait_res.timed_out()
                    && !*guard
                {
                    wd_fired.store(true, Ordering::SeqCst);
                    wd_cancel.store(true, Ordering::Release);
                    wd_warmed.finish();
                }
            });
            struct WatchdogDisarm<'a>(&'a (Mutex<bool>, Condvar));
            impl Drop for WatchdogDisarm<'_> {
                fn drop(&mut self) {
                    if let Ok(mut done) = self.0.0.lock() {
                        *done = true;
                        self.0.1.notify_all();
                    }
                }
            }
            let _disarm = WatchdogDisarm(&watchdog_done);
            let _teardown = CancelAndFinishOnDrop {
                cancel: &cancel,
                warmed: &warmed,
            };
            pool_1
                .install(|| {
                    LEVM::warm_block(
                        &corpus.b2,
                        caching.clone(),
                        VMType::L1,
                        &NativeCrypto,
                        &cancel,
                        None,
                        Some(warmed.as_ref()),
                        false,
                        None,
                        None,
                    )
                })
                .unwrap_or_else(|e| panic!("dim4a2 mid-flight cancelled warm_block failed: {e}"));
            drop(_teardown);
            drop(_disarm);
            wd_handle
                .join()
                .unwrap_or_else(|_| panic!("dim4a2 watchdog panicked"));
        });
        assert!(
            !watchdog_fired.load(Ordering::SeqCst),
            "dim4a2 standalone warm_block hit 15s watchdog — with_cancel_when never fired!"
        );
        assert!(
            cancel.load(Ordering::Acquire),
            "dim4a2 deterministic mid-flight cancel hook must fire during warm_block"
        );
        assert!(
            reads_counter.load(Ordering::SeqCst) > 0,
            "dim4a2 must execute > 0 storage reads before cancel"
        );
        let partial_warmed = warmed.warmed_count();
        assert!(
            partial_warmed > 0 && partial_warmed < total_txs,
            "dim4a2 mid-flight cancel must produce a strictly partial handoff 0 < warmed < {total_txs} (got {partial_warmed})"
        );

        let digest = run_pipeline_with_optional_warmer(
            &corpus.b2,
            caching,
            Some(warmed.as_ref()),
            false,
            false,
            &cancel,
            None,
        );
        assert_eq!(
            digest, serial_digest,
            "dim4a2: deterministically interrupted warm_block caused execution divergence"
        );
        assert!(
            warmed.reused_holds_passed() > 0,
            "dim4a2: canonical execution must reuse the captured prefix from the partial handoff"
        );
        assert_eq!(edb_store.ira_pin_counts(), (0, 0));
    }

    // 4b. Single-threaded per-JUMP `vm_should_stop` hook inside `LEVM::warm_txs_capturing`:
    // Isolate ONLY `[tx 0 (s0 BATCH_CLAIM_ADDR), tx 1 (s1 POINTER_CHAIN_ADDR)]` so `tx 0`
    // completes & captures into `prewarm`, and the 4th per-JUMP poll UNAMBIGUOUSLY interrupts
    // `tx 1` mid-loop (`seeded == 1`, `prewarm.contains(&tx0_hash)`, `!prewarm.contains(&tx1_hash)`).
    {
        let prewarm = PrewarmedTxMap::new();
        let vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim4b prewarm vm_db: {e}"));
        let caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(vm_db) as DynVmDatabase),
            false,
        ));
        let jump_polls = AtomicUsize::new(0);
        let two_txs: [(&Transaction, Address); 2] = [
            (&corpus.b2.body.transactions[0], corpus.b2_senders[0]),
            (&corpus.b2.body.transactions[1], corpus.b2_senders[1]),
        ];
        let tx0_hash = corpus.b2.body.transactions[0].hash(&NativeCrypto);
        let tx1_hash = corpus.b2.body.transactions[1].hash(&NativeCrypto);
        LEVM::warm_txs_capturing(
            &two_txs,
            &corpus.b2.header,
            caching,
            VMType::L1,
            &NativeCrypto,
            &|| false,
            &|| !prewarm.is_empty() && jump_polls.fetch_add(1, Ordering::Relaxed) >= 3,
            Some(&prewarm),
            Some(1), // single worker -> deterministic prefix (tx 0) + mid-JUMP abort (tx 1)!
        )
        .unwrap_or_else(|e| panic!("dim4b mid-JUMP cancelled warm_txs_capturing: {e}"));
        assert!(
            jump_polls.load(Ordering::Relaxed) >= 4,
            "dim4b per-JUMP vm_should_stop must poll >= 4 times inside tx 1 after tx 0 capture"
        );
        assert!(
            prewarm.contains(&tx0_hash),
            "dim4b captured prefix must contain tx 0"
        );
        assert!(
            !prewarm.contains(&tx1_hash),
            "dim4b mid-JUMP interrupted tx 1 (POINTER_CHAIN_ADDR) must be excluded from PrewarmedTxMap"
        );

        let warmed = WarmedTxs::new(total_txs);
        let seeded = warmed.seed_from_prewarmed(
            &corpus.b2.body.transactions,
            &corpus.b2.header,
            &corpus.genesis.config,
            &prewarm,
            &NativeCrypto,
        );
        assert_eq!(
            seeded, 1,
            "dim4b mid-JUMP cancel must seed exact prefix tx 0 only (got {seeded})"
        );
        let exec_vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim4b exec vm_db: {e}"));
        let exec_caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(exec_vm_db) as DynVmDatabase),
            false,
        ));
        let cancel = AtomicBool::new(false);
        let digest = run_pipeline_with_optional_warmer(
            &corpus.b2,
            exec_caching,
            Some(&warmed),
            false,
            false,
            &cancel,
            None,
        );
        assert_eq!(
            digest, serial_digest,
            "dim4b: mid-JUMP cancelled prewarm diverged from naive serial"
        );
        assert!(
            warmed.reused_holds_passed() > 0,
            "dim4b: canonical execution must reuse the captured prefix"
        );
        assert_eq!(edb_store.ira_pin_counts(), (0, 0));
    }

    // 4c. Explicit `IraReadArena::cancel_ira_arena()` lifecycle: releases primary pin immediately.
    {
        let vm_db = StoreVmDatabase::new_with_unshared_state_view(
            edb_store.clone(),
            corpus.b1.header.clone(),
        )
        .unwrap_or_else(|e| panic!("dim4c vm_db: {e}"));
        let cancel = AtomicBool::new(false);
        vm_db
            .prepare_ira_primary(
                &[BATCH_CLAIM_ADDR, STORAGE_RW_ADDR],
                &[(BATCH_CLAIM_ADDR, H256::from_low_u64_be(0))],
                &cancel,
            )
            .unwrap_or_else(|e| panic!("dim4c prepare_ira_primary: {e}"));
        assert_eq!(edb_store.ira_pin_counts(), (1, 1));
        vm_db.cancel_ira_arena();
        assert!(vm_db.is_ira_arena_cancelled());
        assert_eq!(
            edb_store.ira_pin_counts(),
            (0, 1),
            "cancel_ira_arena must immediately release primary wave pin"
        );
    }
    assert_eq!(
        edb_store.ira_pin_counts(),
        (0, 0),
        "dropping cancelled StoreVmDatabase must release all pins"
    );

    drop(edb_bc);
    edb_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown edb_store: {e}"));
}

/// Dimension 5 (`P0.G3`): True overlapping reorg DURING speculative work:
/// Holds an active `A2` `FlatStateView`, an active pinned `A2` `IraReadArena` (`pins == (1, 1)`),
/// AND an in-flight `warm_txs_capturing` thread **blocked at a barrier inside `ObservingVmDatabase`**
/// WHILE the main thread executes the full live multi-block reorg `A1->A2 -> B1->B2->B3`, then
/// attempts a stale `FlatStateView::try_fill_storage` (`!is_current`), releases the blocked worker,
/// and directly audits `FlatStateCache::for_each_entry` for zero leaked `A2` poison state!
#[tokio::test]
async fn opt_indep_reorg_during_and_after_speculative_work() {
    let corpus = build_opt_indep_corpus().await;

    // Clean reference EthrexDB (never saw A1/A2).
    let clean_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("clean tempdir: {e}"));
    let mut clean_store = Store::new_with_config(
        clean_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open clean EthrexDB: {e}"));
    clean_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init clean EthrexDB: {e}"));
    let genesis_hash = clean_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();
    let clean_bc = Blockchain::default_with_store(clean_store.clone());
    for blk in [&corpus.b1, &corpus.b2, &corpus.b3] {
        clean_bc
            .add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("clean import {}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&clean_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("clean FCU {}: {e}", blk.header.number));
    }
    let clean_b3 = capture_persisted_snapshot(
        &clean_store,
        &corpus.b3,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;

    // Reorg candidate EthrexDB with FlatStateCache + IraReadArena ON + CodeSlab.
    let reorg_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("reorg tempdir: {e}"));
    let mut reorg_store = Store::new_with_config(
        reorg_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open reorg EthrexDB: {e}"));
    reorg_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init reorg EthrexDB: {e}"));
    reorg_store.set_ira_arena_override(Some(true), Some(true));
    let reorg_bc = Blockchain::default_with_store(reorg_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );

    // 1. Advance competing fork A1 -> A2 and populate FlatStateCache.
    for fork_blk in [&corpus.a1, &corpus.a2] {
        reorg_bc
            .add_block_pipeline(fork_blk.clone(), None)
            .unwrap_or_else(|e| panic!("fork import {}: {e}", fork_blk.header.number));
        apply_fork_choice_with_deep_reorg(&reorg_bc, fork_blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("fork FCU {}: {e}", fork_blk.header.number));
    }
    reorg_bc.flat_state_cache().settle();
    assert_eq!(reorg_bc.flat_state_cache().tip(), Some(corpus.a2.hash()));
    assert_eq!(
        reorg_store
            .get_storage_at(2, STORAGE_RW_ADDR, H256::from_low_u64_be(99))
            .unwrap_or_else(|e| panic!("read A2 poison slot: {e}")),
        Some(U256::from(0xbad2u64))
    );

    // 2. Pin an active A2 FlatStateView, an active A2 IraReadArena wave, AND spawn a live
    // speculative warmer thread paused mid-read at a barrier so ALL THREE overlap the reorg!
    let stale_a2_view = reorg_bc
        .flat_state_cache()
        .view_at(corpus.a2.hash(), Fork::Prague)
        .unwrap_or_else(|| panic!("must obtain live FlatStateView at A2"));
    assert!(reorg_bc.flat_state_cache().is_current(&stale_a2_view));

    let pinned_a2_ira_vm = StoreVmDatabase::new_with_unshared_state_view(
        reorg_store.clone(),
        corpus.a2.header.clone(),
    )
    .unwrap_or_else(|e| panic!("pinned A2 Ira vm_db: {e}"));
    let ira_cancel = AtomicBool::new(false);
    pinned_a2_ira_vm
        .prepare_ira_primary(
            &[STORAGE_RW_ADDR, BATCH_CLAIM_ADDR],
            &[(STORAGE_RW_ADDR, H256::from_low_u64_be(99))],
            &ira_cancel,
        )
        .unwrap_or_else(|e| panic!("A2 prepare_ira_primary: {e}"));
    assert_eq!(
        reorg_store.ira_pin_counts(),
        (1, 1),
        "A2 IraReadArena primary wave MUST remain pinned while reorg starts"
    );

    let (pause_gate, pause_ctrl) = BoundedPauseGate::new(1, Duration::from_secs(10));
    let inflight_vm_inner = StoreVmDatabase::new_with_unshared_state_view(
        reorg_store.clone(),
        corpus.a2.header.clone(),
    )
    .unwrap_or_else(|e| panic!("inflight A2 vm_db: {e}"));
    let inflight_observer = ObservingVmDatabase::new(inflight_vm_inner).with_pause_gate(pause_gate);
    let b2_clone = corpus.b2.clone();
    let b2_senders_clone = corpus.b2_senders.clone();
    let inflight_handle = std::thread::spawn(move || {
        let a2_prewarm = PrewarmedTxMap::new();
        let caching = Arc::new(CachingDatabase::new(
            Arc::new(Box::new(inflight_observer) as DynVmDatabase),
            false,
        ));
        let txs_with_sender: Vec<(&Transaction, Address)> = b2_clone
            .body
            .transactions
            .iter()
            .zip(b2_senders_clone.iter().copied())
            .collect();
        LEVM::warm_txs_capturing(
            &txs_with_sender,
            &b2_clone.header,
            caching,
            VMType::L1,
            &NativeCrypto,
            &|| false,
            &|| false,
            Some(&a2_prewarm),
            Some(1),
        )
        .unwrap_or_else(|e| panic!("in-flight A2 warm_txs_capturing failed: {e}"));
    });

    // Wait (bounded 10s; unwind-safe RAII `pause_ctrl` guarantees worker release on panic!)
    // until the speculative A2 warmer is genuinely IN-FLIGHT mid-storage-read!
    assert!(
        pause_ctrl.wait_entered(Duration::from_secs(10)),
        "in-flight A2 speculative warmer did not reach its first storage read within 10s"
    );

    // Also build & discard a non-empty A2 payload candidate (with real transactions) before reorg!
    {
        let discarded_args = BuildPayloadArgs {
            parent: corpus.a2.hash(),
            timestamp: corpus.a2.header.timestamp + 12,
            fee_recipient: Address::repeat_byte(0xfc),
            random: H256::repeat_byte(0xa3),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::repeat_byte(0xe3)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let discarded_tpl = create_payload(&discarded_args, &reorg_store, Bytes::new())
            .unwrap_or_else(|e| panic!("A2 create_payload: {e}"));
        let discarded_tx = corpus.b2.body.transactions[1].clone();
        let _discarded = reorg_bc
            .build_payload_with_transactions(discarded_tpl, vec![discarded_tx])
            .unwrap_or_else(|e| panic!("A2 build_payload: {e}"));
    }

    // 3. Execute live multi-block reorg A2 -> B1 -> B2 -> B3 WHILE A2 warmer, A2 IraReadArena,
    //    and A2 FlatStateView are ALL still live!
    for blk in [&corpus.b1, &corpus.b2, &corpus.b3] {
        reorg_bc
            .add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("reorg import {}: {e}", blk.header.number));
    }
    apply_fork_choice_with_deep_reorg(&reorg_bc, corpus.b3.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("reorg FCU B3: {e}"));
    reorg_bc.flat_state_cache().settle();

    // 4. Attempt a stale post-reorg FlatStateCache fill through the pre-reorg A2 view with
    //    `should_cancel = &|| false` (so epoch validation ACTUALLY executes and MUST return
    //    `WarmFillOutcome::Stale`!), verify the STILL-PINNED A2 IraReadArena remains snapshot-
    //    isolated (still returning A2's `0xbad2`!), then release the blocked worker & pinned arena!
    assert!(
        !reorg_bc.flat_state_cache().is_current(&stale_a2_view),
        "pre-reorg A2 FlatStateView MUST be invalidated after reorg to B3"
    );
    let fill_outcome = stale_a2_view.try_fill_storage(
        STORAGE_RW_ADDR,
        H256::from_low_u64_be(99),
        U256::from(0xbad2u64),
        &|| false,
    );
    assert_eq!(
        fill_outcome,
        WarmFillOutcome::Stale,
        "stale pre-reorg A2 FlatStateView fill MUST be rejected with WarmFillOutcome::Stale (got {fill_outcome:?})"
    );
    drop(stale_a2_view);

    // Verify snapshot isolation on the still-pinned A2 IraReadArena AFTER the reorg to B3!
    assert_eq!(
        pinned_a2_ira_vm
            .get_storage_slot(STORAGE_RW_ADDR, H256::from_low_u64_be(99))
            .unwrap_or_else(|e| panic!("pinned A2 arena post-reorg read: {e}")),
        Some(U256::from(0xbad2u64)),
        "still-pinned A2 IraReadArena must retain immutable A2 snapshot state across live reorg"
    );

    pause_ctrl.release();
    inflight_handle
        .join()
        .unwrap_or_else(|_| panic!("in-flight A2 speculative thread panicked"));
    assert!(
        !pause_ctrl.timed_out(),
        "BoundedPauseGate must not expire before explicit release after reorg (overlap invalidated)"
    );
    drop(pinned_a2_ira_vm);
    assert_eq!(reorg_store.ira_pin_counts(), (0, 0));

    // 5. Full non-vacuous FlatStateCache audit across EVERY resident account & storage slot
    //    against authoritative B3 Store state (reusing `parallel_equiv`'s exact verifier)!
    let (_cached_accounts, cached_slots) =
        assert_flat_cache_matches_store_non_vacuously(&reorg_bc, &reorg_store, &corpus.b3.header);
    assert_ne!(
        cached_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(99))),
        Some(&U256::from(0xbad2u64)),
        "stale A2 poison slot 99 leaked into FlatStateCache!"
    );

    reorg_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("reorg persistence idle: {e}"));
    for (height, expected_blk) in [(1u64, &corpus.b1), (2u64, &corpus.b2), (3u64, &corpus.b3)] {
        let expected_hash = expected_blk.hash();
        assert_eq!(
            reorg_store
                .get_canonical_block_hash_sync(height)
                .unwrap_or_else(|e| panic!("reorg canon {height}: {e}")),
            Some(expected_hash)
        );
        let raw_canon = reorg_store
            .read(CANONICAL_BLOCK_HASHES, height.to_le_bytes().to_vec())
            .unwrap_or_else(|e| panic!("raw canon {height}: {e}"))
            .unwrap_or_else(|| panic!("missing raw canon {height}"));
        assert_eq!(
            H256::decode(&raw_canon).unwrap_or_else(|e| panic!("decode raw canon: {e}")),
            expected_hash
        );
    }

    let reorg_b3 = capture_persisted_snapshot(
        &reorg_store,
        &corpus.b3,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;
    assert_eq!(
        reorg_b3, clean_b3,
        "post-reorg EthrexDB after overlapping speculative work diverged from clean chain!"
    );
    assert_eq!(
        reorg_b3.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(99))],
        None,
        "stale A2 poison slot 99 leaked across overlapping speculative reorg!"
    );
    assert_ethrexdb_code_slab_attached("reorg EthrexDB", reorg_dir.path(), &reorg_store);
    assert_code_and_metadata_parity(
        "reorg vs clean EthrexDB",
        &reorg_store,
        &clean_store,
        &corpus.expected_code_refs(),
        &[ABSENT_CODE_HASH],
    );
    assert_eq!(reorg_store.ira_pin_counts(), (0, 0));

    drop(reorg_bc);
    drop(clean_bc);
    reorg_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown reorg_store: {e}"));
    clean_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown clean_store: {e}"));
}

/// Dimension 6 (`P0.G3`): Execution-time storage errors MUST propagate as `EvmError::DB`
/// (`is_local_failure() == true`, `!ChainError::is_invalid_block()`), leave canonical state
/// untouched, contrast cleanly against consensus-invalid `StateRootMismatch` (`is_invalid_block() == true`),
/// and allow clean recovery on retry once storage heals.
#[tokio::test]
async fn opt_indep_storage_errors_distinguished_from_invalid_blocks_and_recovery() {
    let corpus = build_opt_indep_corpus().await;

    // 6a. Direct classification contract lock across EvmError & ChainError variants.
    for local_evm in [
        EvmError::DB("io error".to_string()),
        EvmError::Internal("worker panicked".to_string()),
        EvmError::InvalidEVM("unsupported".to_string()),
        EvmError::MissingState("parent root absent".to_string()),
    ] {
        assert!(local_evm.is_local_failure());
        assert!(!ChainError::EvmError(local_evm).is_invalid_block());
    }
    for consensus_evm in [
        EvmError::Transaction("bad nonce".to_string()),
        EvmError::Header("bad gas".to_string()),
        EvmError::Precompile("invalid input".to_string()),
        EvmError::Custom("consensus failure".to_string()),
        EvmError::InvalidDepositRequest,
        EvmError::SystemContractCallFailed("beacon root".to_string()),
    ] {
        assert!(!consensus_evm.is_local_failure());
        assert!(ChainError::from(consensus_evm).is_invalid_block());
    }
    assert!(!ChainError::StoreError(StoreError::Custom("disk I/O".to_string())).is_invalid_block());
    assert!(ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch).is_invalid_block());

    // 6b. Live execution-time storage-slot fault injection + recovery on BOTH `add_block` and
    // `add_block_pipeline` (account-trie root verification stays healthy so the fault hits
    // directly inside live EVM `SLOAD` execution -> `ChainError::EvmError(EvmError::DB(..))`!).
    let fault_backend =
        Arc::new(FaultableStorageBackend::new().unwrap_or_else(|e| panic!("fault backend: {e}")));
    let mut store = Store::from_backend_for_test(fault_backend.clone(), "p0g3_fault_store.db")
        .unwrap_or_else(|e| panic!("Store::from_backend_for_test: {e}"));
    store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init fault store: {e}"));
    let genesis_hash = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();
    let bc = Blockchain::default_with_store(store.clone());

    bc.add_block_pipeline(corpus.b1.clone(), None)
        .unwrap_or_else(|e| panic!("healthy B1 import: {e}"));
    apply_fork_choice_with_deep_reorg(&bc, corpus.b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("healthy B1 FCU: {e}"));
    let snap_b1 = capture_persisted_snapshot(
        &store,
        &corpus.b1,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;

    // Arm targeted storage-slot faults ONLY for user contract `BATCH_CLAIM_ADDR` (leaving parent
    // account-trie root verification AND EIP-4788 / EIP-2935 system contracts 100% healthy so the
    // fault hits directly inside tx 0's `BATCH_CLAIM_ADDR` `SLOAD`!).
    fault_backend.set_target_storage_address(Some(BATCH_CLAIM_ADDR));
    fault_backend.set_fail_state_reads(true);
    let faults_before = fault_backend.injected_fault_count();

    let serial_err = bc
        .add_block(corpus.b2.clone())
        .expect_err("add_block MUST fail when BATCH_CLAIM_ADDR SLOAD hits storage fault");
    match &serial_err {
        ChainError::EvmError(EvmError::DB(msg)) => {
            assert!(
                msg.contains(INJECTED_STORAGE_FAULT_MARKER),
                "add_block EvmError::DB must contain injected marker, got: {msg}"
            );
        }
        other => panic!(
            "add_block must propagate execution-time storage fault as ChainError::EvmError(EvmError::DB(..)), got: {other:?}"
        ),
    }
    assert!(!serial_err.is_invalid_block());
    let faults_after_serial = fault_backend.injected_fault_count();
    assert!(faults_after_serial > faults_before);

    let pipeline_err = bc
        .add_block_pipeline(corpus.b2.clone(), None)
        .expect_err("add_block_pipeline MUST fail when BATCH_CLAIM_ADDR SLOAD hits storage fault");
    match &pipeline_err {
        ChainError::EvmError(EvmError::DB(msg)) => {
            assert!(
                msg.contains(INJECTED_STORAGE_FAULT_MARKER),
                "add_block_pipeline EvmError::DB must contain injected marker, got: {msg}"
            );
        }
        other => panic!(
            "add_block_pipeline must propagate execution-time storage fault as ChainError::EvmError(EvmError::DB(..)), got: {other:?}"
        ),
    }
    assert!(!pipeline_err.is_invalid_block());
    assert!(fault_backend.injected_fault_count() > faults_after_serial);

    // Heal storage, verify B1 canonical state & head were completely untouched.
    fault_backend.set_fail_state_reads(false);
    fault_backend.set_target_storage_address(None);
    assert_eq!(
        store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("latest block after fault: {e}")),
        1
    );
    assert_eq!(
        store
            .get_canonical_block_hash_sync(2)
            .unwrap_or_else(|e| panic!("canonical 2 after fault: {e}")),
        None
    );
    assert_eq!(
        capture_persisted_snapshot(
            &store,
            &corpus.b1,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await,
        snap_b1,
        "transient storage fault mutated B1 state"
    );

    // 6c. Contrast with a genuinely consensus-invalid B2 (1-bit corrupted state_root, recomputed
    // hash) while storage is healthy: MUST classify as `is_invalid_block() == true`!
    let mut bad_b2 = corpus.b2.clone();
    let mut bad_root = bad_b2.header.state_root.0;
    bad_root[0] ^= 0x01;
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
    assert_ne!(bad_b2.hash(), corpus.b2.hash());
    let invalid_err = bc
        .add_block_pipeline(bad_b2, None)
        .expect_err("corrupted state_root MUST be rejected");
    assert!(invalid_err.is_invalid_block());
    assert!(matches!(
        invalid_err,
        ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch)
    ));

    // 6d. Recovery: retrying valid B2 on healed storage MUST succeed and match reference state!
    bc.add_block_pipeline(corpus.b2.clone(), None)
        .unwrap_or_else(|e| panic!("recovery B2 import after storage heal: {e}"));
    apply_fork_choice_with_deep_reorg(&bc, corpus.b2.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("recovery B2 FCU: {e}"));
    let recovered_b2 = capture_persisted_snapshot(
        &store,
        &corpus.b2,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;
    assert_eq!(
        recovered_b2.storage[&(BATCH_CLAIM_ADDR, H256::from_low_u64_be(200))],
        Some(U256::from((BATCH_ITEM_COUNT * (BATCH_ITEM_COUNT + 1)) / 2))
    );
    assert_eq!(
        recovered_b2.storage[&(POINTER_CHAIN_ADDR, H256::from_low_u64_be(99))],
        Some(U256::from(36u64))
    );
    assert_eq!(
        recovered_b2.accounts[&corpus.deployed_child]
            .as_ref()
            .map(|a| a.code_hash),
        Some(ethrex_common::utils::keccak(deployed_child_runtime_code()))
    );
    assert_ne!(
        recovered_b2.accounts[&corpus.deployed_child]
            .as_ref()
            .map(|a| a.code_hash),
        Some(*EMPTY_KECCAK_HASH)
    );

    drop(bc);
    store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown fault store: {e}"));
}
