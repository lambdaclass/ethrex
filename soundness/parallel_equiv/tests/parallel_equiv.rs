#![forbid(unsafe_code)]

//! End-to-end equivalence and live reorg tests proving Optimized Pipeline ≡ Naive
//! Serial across multi-tx blocks `N` and `N+1` on Prague & Amsterdam forks,
//! 1-block & multi-block live reorgs, and disk-backed EthrexDB reorg + reopen.

use std::sync::Arc;

use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_common::types::{
    AccountState, BlockBody, BlockHeader, Fork, compute_receipts_root_and_logs_bloom,
    compute_transactions_root,
};
use ethrex_common::{H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_tla::{EngineApiAction, TLA_CFG_MAX_EPOCH, validate_trace};
use ethrex_storage::api::tables::{BODIES, HEADERS};
use ethrex_storage::{DB_COMMIT_THRESHOLD, EngineType, Store};
use ethrex_vm::backends::FlatStateLayer;

use ethrex_soundness_parallel_equiv::{
    CREATE_DESTRUCT_ADDR, FEE_RECIPIENT, NESTED_CALLER_ADDR, PREEXISTING_DESTRUCT_ADDR,
    PostBlockSnapshot, STORAGE_RW_ADDR, SWEEP_BENEFICIARY, TRANSIENT_BOX_ADDR, TestAccount,
    assert_flat_cache_matches_store_non_vacuously, build_branch_blocks, build_test_genesis,
    build_two_block_corpus, collect_state_leaves, derive_create_address, encode_nested_call,
    encode_storage_rw_call, independently_reconstruct_state_root, preexisting_destruct_code,
    reconstruct_state_root_from_leaves, run_serial_vs_optimized_pair, snapshot_post_block,
};

fn assert_semantic_ground_truth(snap_n: &PostBlockSnapshot, snap_n1: &PostBlockSnapshot) {
    // Block N: 10 txs; tx #4 (index 3) reverted, all others succeeded
    assert_eq!(snap_n.receipts.len(), 10);
    assert!(snap_n.receipts[0].succeeded);
    assert!(snap_n.receipts[1].succeeded);
    assert!(snap_n.receipts[2].succeeded);
    assert!(
        !snap_n.receipts[3].succeeded,
        "tx 3 must revert at top level"
    );
    assert!(snap_n.receipts[4].succeeded);
    assert!(
        snap_n.receipts[5].succeeded,
        "outer tx 5 must succeed despite inner CALL revert"
    );
    assert!(snap_n.receipts[6].succeeded);
    assert!(snap_n.receipts[7].succeeded);
    assert!(snap_n.receipts[8].succeeded);
    assert!(snap_n.receipts[9].succeeded);

    // Block N storage ground truth:
    assert_eq!(
        snap_n.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))],
        Some(U256::from(0x33u64))
    );
    assert_eq!(
        snap_n.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))],
        Some(U256::from(0x55u64))
    );
    assert_eq!(
        snap_n.storage[&(NESTED_CALLER_ADDR, H256::from_low_u64_be(0))],
        Some(U256::from(2u64))
    );
    assert_eq!(
        snap_n.storage[&(NESTED_CALLER_ADDR, H256::from_low_u64_be(1))],
        None,
    );
    assert_eq!(
        snap_n.storage[&(TRANSIENT_BOX_ADDR, H256::from_low_u64_be(0))],
        None
    );
    assert_eq!(
        snap_n.storage[&(TRANSIENT_BOX_ADDR, H256::from_low_u64_be(1))],
        Some(U256::from(0xbbbbu64))
    );

    // EIP-6780 defining outcomes:
    // 1. CREATE_AND_SELFDESTRUCT recorded the exact derived child address, AND the
    //    same-tx destroyed child is ABSENT (None) from post-block state!
    let expected_child = derive_create_address(CREATE_DESTRUCT_ADDR, 1);
    let mut expected_child_word = [0u8; 32];
    expected_child_word[12..32].copy_from_slice(expected_child.as_bytes());
    assert_eq!(
        snap_n.storage[&(CREATE_DESTRUCT_ADDR, H256::from_low_u64_be(0))],
        Some(U256::from_big_endian(&expected_child_word)),
        "CREATE_AND_SELFDESTRUCT must store the exact derived child address"
    );
    assert_eq!(
        snap_n.accounts[&expected_child], None,
        "EIP-6780 same-tx created+destroyed child must be deleted from post-block state"
    );

    // 2. PREEXISTING_DESTRUCT swept its balance to 0 while keeping its exact code_hash!
    let preexisting = snap_n.accounts[&PREEXISTING_DESTRUCT_ADDR]
        .as_ref()
        .unwrap_or_else(|| panic!("PREEXISTING_DESTRUCT must still exist under EIP-6780"));
    assert_eq!(preexisting.balance, U256::zero());
    assert_eq!(
        preexisting.code_hash,
        ethrex_common::utils::keccak(preexisting_destruct_code()),
        "EIP-6780 pre-existing contract must preserve its exact code hash"
    );

    // 3. Dedicated SWEEP_BENEFICIARY received EXACTLY 500 + 1,000 = 1,500 wei (no fee mixing!)
    let beneficiary = snap_n.accounts[&SWEEP_BENEFICIARY]
        .as_ref()
        .unwrap_or_else(|| panic!("SWEEP_BENEFICIARY account must exist"));
    assert_eq!(
        beneficiary.balance,
        U256::from(1_500u64),
        "SWEEP_BENEFICIARY must receive exact 500 + 1,000 wei from both SELFDESTRUCTs"
    );

    // 4. Fee recipient received strictly positive priority fees in Block N and increased in Block N+1;
    //    receipt cumulative gas is strictly monotonically increasing across all txs.
    let fee_n = snap_n.accounts[&FEE_RECIPIENT]
        .as_ref()
        .map_or(U256::zero(), |a| a.balance);
    let fee_n1 = snap_n1.accounts[&FEE_RECIPIENT]
        .as_ref()
        .map_or(U256::zero(), |a| a.balance);
    assert!(
        fee_n > U256::zero() && fee_n1 > fee_n,
        "FEE_RECIPIENT balance must strictly grow across Block N ({fee_n}) -> Block N+1 ({fee_n1})"
    );
    for (label, receipts) in [
        ("Block N", &snap_n.receipts),
        ("Block N+1", &snap_n1.receipts),
    ] {
        let mut prev_gas = 0u64;
        for (i, r) in receipts.iter().enumerate() {
            assert!(
                r.cumulative_gas_used > prev_gas,
                "{label} receipt {i} cumulative_gas_used ({}) did not advance past {prev_gas}",
                r.cumulative_gas_used
            );
            prev_gas = r.cumulative_gas_used;
        }
    }

    // Block N+1 ground truth:
    assert_eq!(snap_n1.receipts.len(), 5);
    assert!(snap_n1.receipts.iter().all(|r| r.succeeded));
    assert_eq!(
        snap_n1.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))],
        Some(U256::from(0x44u64))
    );
    assert_eq!(
        snap_n1.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))],
        None
    );
    assert_eq!(
        snap_n1.storage[&(NESTED_CALLER_ADDR, H256::from_low_u64_be(0))],
        Some(U256::from(3u64))
    );
    assert_eq!(
        snap_n1.storage[&(NESTED_CALLER_ADDR, H256::from_low_u64_be(1))],
        Some(U256::from(1u64))
    );
    assert_eq!(
        snap_n1.storage[&(TRANSIENT_BOX_ADDR, H256::from_low_u64_be(0))],
        None
    );
    assert_eq!(
        snap_n1.storage[&(TRANSIENT_BOX_ADDR, H256::from_low_u64_be(1))],
        Some(U256::from(0xccccu64))
    );
}

/// Negative test proving `independently_reconstruct_state_root` is NOT circular:
/// modifying ANY single unwatched account leaf in the enumerated leaf set changes
/// the reconstructed root and is immediately detected!
#[tokio::test]
async fn independent_mpt_reconstruction_catches_unwatched_leaf_corruption() {
    let accounts = [
        TestAccount::from_seed_byte(5),
        TestAccount::from_seed_byte(6),
        TestAccount::from_seed_byte(7),
    ];
    let genesis = build_test_genesis("fixtures/genesis/execution-api.json", &accounts);
    let (block_n, _) = build_two_block_corpus(genesis.clone(), &accounts, (None, None)).await;

    let mut store = Store::new("mpt_neg.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create store: {e}"));
    store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init genesis: {e}"));
    let chain = Blockchain::default_with_store(store.clone());
    chain
        .add_block(block_n.0.clone())
        .unwrap_or_else(|e| panic!("add_block: {e}"));
    store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("wait_for_persistence_idle: {e}"));

    let root = block_n.0.header.state_root;
    let base_leaves = collect_state_leaves(&store, root);
    let (reconstructed, acct_count, slot_count) =
        reconstruct_state_root_from_leaves(base_leaves.clone())
            .unwrap_or_else(|e| panic!("reconstruct_state_root_from_leaves failed: {e}"));
    assert_eq!(reconstructed, root);
    assert_eq!(
        independently_reconstruct_state_root(&store, root),
        (reconstructed, acct_count, slot_count)
    );
    assert!(acct_count >= 10 && slot_count >= 5);

    // Explicitly pick an account strictly OUTSIDE the watched sender/contract set!
    let watched_hashed: std::collections::BTreeSet<H256> = [
        accounts[0].address,
        accounts[1].address,
        accounts[2].address,
        FEE_RECIPIENT,
        SWEEP_BENEFICIARY,
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
        TRANSIENT_BOX_ADDR,
        CREATE_DESTRUCT_ADDR,
        PREEXISTING_DESTRUCT_ADDR,
        derive_create_address(CREATE_DESTRUCT_ADDR, 1),
    ]
    .into_iter()
    .map(|a| ethrex_common::utils::keccak(a.as_bytes()))
    .collect();

    // (1) Perturb ONE strictly unwatched account leaf balance by +1 wei -> root MUST diverge!
    let mut acct_mutated_leaves = base_leaves.clone();
    let unwatched_idx = acct_mutated_leaves
        .iter()
        .position(|(hashed_addr, _, _)| !watched_hashed.contains(hashed_addr))
        .unwrap_or_else(|| panic!("corpus must contain at least one unwatched genesis account"));
    acct_mutated_leaves[unwatched_idx].1 = AccountState {
        balance: acct_mutated_leaves[unwatched_idx]
            .1
            .balance
            .saturating_add(U256::one()),
        ..acct_mutated_leaves[unwatched_idx].1
    };
    let (corrupted_root, mut_acct_count, mut_slot_count) =
        reconstruct_state_root_from_leaves(acct_mutated_leaves)
            .unwrap_or_else(|e| panic!("account-balance mutation reconstruction errored: {e}"));
    assert_eq!((mut_acct_count, mut_slot_count), (acct_count, slot_count));
    assert_ne!(
        corrupted_root, root,
        "independent leaf-by-leaf MPT reconstruction must detect a 1-wei unwatched account leaf mutation!"
    );

    // (2) Perturb ONE storage slot leaf by +1 without updating account.storage_root ->
    //     `reconstruct_state_root_from_leaves` MUST reject with INDEPENDENT MPT MISMATCH!
    let mut storage_mutated_leaves = base_leaves;
    let mut mutated_slot = false;
    for (_, _, slots) in &mut storage_mutated_leaves {
        if let Some((_, val)) = slots.first_mut() {
            *val = val.saturating_add(U256::one());
            mutated_slot = true;
            break;
        }
    }
    assert!(
        mutated_slot,
        "corpus must contain at least one storage leaf"
    );
    let storage_err = reconstruct_state_root_from_leaves(storage_mutated_leaves)
        .expect_err("storage leaf mutation must trigger INDEPENDENT MPT MISMATCH");
    assert!(
        storage_err.contains("INDEPENDENT MPT MISMATCH"),
        "expected INDEPENDENT MPT MISMATCH diagnostic, got: {storage_err}"
    );
}

#[tokio::test]
async fn prague_optimized_pipeline_matches_naive_serial_across_block_n_and_n_plus_1() {
    let accounts = [
        TestAccount::from_seed_byte(1),
        TestAccount::from_seed_byte(2),
        TestAccount::from_seed_byte(3),
    ];
    let genesis = build_test_genesis("fixtures/genesis/execution-api.json", &accounts);
    let (block_n, block_n1) =
        build_two_block_corpus(genesis.clone(), &accounts, (None, None)).await;

    let ((serial_n, opt_n), (serial_n1, opt_n1)) =
        run_serial_vs_optimized_pair(genesis, &accounts, &block_n, &block_n1, false).await;

    assert_eq!(
        serial_n, opt_n,
        "Block N divergence between Naive Serial (add_block) and Optimized Pipeline (add_block_pipeline)!"
    );
    assert_eq!(
        serial_n1, opt_n1,
        "Block N+1 divergence between Naive Serial (add_block) and Optimized Pipeline (add_block_pipeline)!"
    );
    assert_semantic_ground_truth(&opt_n, &opt_n1);
}

#[tokio::test]
async fn amsterdam_parallel_bal_pipeline_matches_naive_serial_across_block_n_and_n_plus_1() {
    let accounts = [
        TestAccount::from_seed_byte(11),
        TestAccount::from_seed_byte(12),
        TestAccount::from_seed_byte(13),
    ];
    let genesis = build_test_genesis("fixtures/genesis/l1-bal.json", &accounts);
    let (block_n, block_n1) =
        build_two_block_corpus(genesis.clone(), &accounts, (Some(1), Some(2))).await;
    assert!(
        block_n.1.is_some() && block_n1.1.is_some(),
        "Amsterdam blocks must produce EIP-7928 BlockAccessLists"
    );

    let ((serial_n, opt_n), (serial_n1, opt_n1)) =
        run_serial_vs_optimized_pair(genesis.clone(), &accounts, &block_n, &block_n1, true).await;

    assert!(
        opt_n.persisted_bal.is_some() && opt_n1.persisted_bal.is_some(),
        "Amsterdam optimized path must persist strict-ordered readable BALs for both Block N and Block N+1"
    );
    // Serial `add_block` does not persist BALs on disk (separate serial-generated vs
    // supplied vs optimized-persisted BAL equality was already asserted inside
    // `run_serial_vs_optimized_pair`); compare all execution/MPT/receipt/state fields!
    assert_eq!(serial_n.persisted_state_root, opt_n.persisted_state_root);
    assert_eq!(
        serial_n.trie_account_leaf_count,
        opt_n.trie_account_leaf_count
    );
    assert_eq!(
        serial_n.trie_storage_leaf_count,
        opt_n.trie_storage_leaf_count
    );
    assert_eq!(
        serial_n.computed_receipts_root,
        opt_n.computed_receipts_root
    );
    assert_eq!(serial_n.computed_logs_bloom, opt_n.computed_logs_bloom);
    assert_eq!(
        serial_n.cumulative_receipt_gas,
        opt_n.cumulative_receipt_gas
    );
    assert_eq!(serial_n.receipts, opt_n.receipts);
    assert_eq!(serial_n.accounts, opt_n.accounts);
    assert_eq!(serial_n.storage, opt_n.storage);

    assert_eq!(serial_n1.persisted_state_root, opt_n1.persisted_state_root);
    assert_eq!(
        serial_n1.trie_account_leaf_count,
        opt_n1.trie_account_leaf_count
    );
    assert_eq!(
        serial_n1.trie_storage_leaf_count,
        opt_n1.trie_storage_leaf_count
    );
    assert_eq!(
        serial_n1.computed_receipts_root,
        opt_n1.computed_receipts_root
    );
    assert_eq!(serial_n1.computed_logs_bloom, opt_n1.computed_logs_bloom);
    assert_eq!(
        serial_n1.cumulative_receipt_gas,
        opt_n1.cumulative_receipt_gas
    );
    assert_eq!(serial_n1.receipts, opt_n1.receipts);
    assert_eq!(serial_n1.accounts, opt_n1.accounts);
    assert_eq!(serial_n1.storage, opt_n1.storage);
    assert_semantic_ground_truth(&opt_n, &opt_n1);

    // Forced-sequential control: with `bal_parallel_exec_enabled = false`,
    // `add_block_pipeline_bal` MUST return `Some(bal)`, proving our `is_none()`
    // parallel assertion above genuinely distinguished parallel vs sequential!
    let mut seq_store = Store::new("amsterdam_seq_ctrl.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create seq ctrl store: {e}"));
    seq_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init seq ctrl genesis: {e}"));
    let mut seq_chain = Blockchain::default_with_store(seq_store.clone());
    seq_chain.options.bal_parallel_exec_enabled = false;
    let seq_ret = seq_chain
        .add_block_pipeline_bal(block_n.0.clone(), block_n.1.clone().map(Arc::new))
        .unwrap_or_else(|e| panic!("forced-sequential add_block_pipeline_bal failed: {e}"));
    assert!(
        seq_ret.is_some(),
        "forced-sequential Amsterdam control must return Some(bal)"
    );

    // Warm-cache Amsterdam scenario: pre-seed `FlatStateCache` at genesis with known
    // accounts (`s0`, `STORAGE_RW_ADDR`), then execute Amsterdam Block N & N+1 in
    // parallel BAL mode and verify BOTH resident accounts AND slots match Store!
    let mut warm_store = Store::new("amsterdam_warm.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create warm store: {e}"));
    warm_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init warm genesis: {e}"));
    let genesis_hdr = warm_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("genesis missing"));
    let mut warm_chain = Blockchain::default_with_store(warm_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );
    warm_chain.options.bal_parallel_exec_enabled = true;
    warm_chain.options.bal_parallel_trie_enabled = true;
    let warm_view = warm_chain
        .flat_state_cache()
        .attach(genesis_hdr.hash(), Fork::Amsterdam, true, || true)
        .unwrap_or_else(|| panic!("attach warm Amsterdam genesis view"));
    for addr in [accounts[0].address, STORAGE_RW_ADDR, FEE_RECIPIENT] {
        if let Some(acct_state) = warm_store
            .get_account_state_by_root(genesis_hdr.state_root, addr)
            .unwrap_or_else(|e| panic!("read genesis account {addr:#x}: {e}"))
        {
            warm_view.fill_account(addr, acct_state);
        }
    }
    drop(warm_view);
    assert!(
        warm_chain
            .add_block_pipeline_bal(block_n.0.clone(), block_n.1.clone().map(Arc::new))
            .unwrap_or_else(|e| panic!("warm Amsterdam Block N failed: {e}"))
            .is_none()
    );
    assert!(
        warm_chain
            .add_block_pipeline_bal(block_n1.0.clone(), block_n1.1.clone().map(Arc::new))
            .unwrap_or_else(|e| panic!("warm Amsterdam Block N+1 failed: {e}"))
            .is_none()
    );
    warm_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("warm Amsterdam persistence failed: {e}"));
    let (warm_accts, warm_slots) =
        assert_flat_cache_matches_store_non_vacuously(&warm_chain, &warm_store, &block_n1.0.header);
    assert!(
        warm_accts.contains_key(&accounts[0].address) && warm_accts.contains_key(&STORAGE_RW_ADDR),
        "warm Amsterdam FlatStateCache must retain updated resident accounts (got {} accounts)",
        warm_accts.len()
    );
    assert_eq!(
        warm_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))),
        Some(&U256::from(0x44u64)),
        "warm Amsterdam FlatStateCache must hold updated slot 7 = 0x44"
    );
}

#[tokio::test]
async fn both_paths_reject_corrupted_state_root() {
    let accounts = [
        TestAccount::from_seed_byte(21),
        TestAccount::from_seed_byte(22),
        TestAccount::from_seed_byte(23),
    ];
    let genesis = build_test_genesis("fixtures/genesis/execution-api.json", &accounts);
    let (mut block_n, _) = build_two_block_corpus(genesis.clone(), &accounts, (None, None)).await;
    let valid_hash = block_n.0.hash();

    // Flip 1 bit in state_root AND clear the cached BlockHeader::hash via RLP round-trip
    // so the mutated block carries its genuine recomputed hash (never the stale valid hash!).
    let mut bad_root = block_n.0.header.state_root.0;
    bad_root[0] ^= 0x01;
    block_n.0.header.state_root = H256(bad_root);
    let encoded_hdr = block_n.0.header.encode_to_vec();
    block_n.0.header =
        BlockHeader::decode(&encoded_hdr).unwrap_or_else(|e| panic!("decode mutated header: {e}"));
    let corrupted_hash = block_n.0.hash();
    assert_ne!(
        corrupted_hash, valid_hash,
        "mutated header must recompute a distinct block hash"
    );

    let mut s_store = Store::new("bad_serial.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create store: {e}"));
    s_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init genesis: {e}"));
    let pre_serial_head = s_store
        .get_latest_block_number()
        .unwrap_or_else(|e| panic!("read pre-import head: {e}"));
    let s_chain = Blockchain::default_with_store(s_store.clone());
    let serial_err = s_chain.add_block(block_n.0.clone());
    assert!(
        matches!(
            serial_err,
            Err(ChainError::InvalidBlock(
                InvalidBlockError::StateRootMismatch
            ))
        ),
        "Naive serial path must reject corrupted state_root with StateRootMismatch, got: {serial_err:?}"
    );
    s_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("serial wait_for_persistence_idle: {e}"));
    assert_eq!(
        s_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("read post-reject head: {e}")),
        pre_serial_head
    );
    assert!(
        s_store
            .get_block_header_by_hash(corrupted_hash)
            .unwrap_or_else(|e| panic!("query rejected header: {e}"))
            .is_none(),
        "serial path must not stage or persist a rejected block"
    );

    let mut p_store = Store::new("bad_pipe.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create store: {e}"));
    p_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init genesis: {e}"));
    let p_chain = Blockchain::default_with_store(p_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );
    let pipe_genesis_hash = p_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("genesis header missing"))
        .hash();
    let pipe_err = p_chain.add_block_pipeline(block_n.0, None);
    assert!(
        matches!(
            pipe_err,
            Err(ChainError::InvalidBlock(
                InvalidBlockError::StateRootMismatch
            ))
        ),
        "Optimized pipeline must reject corrupted state_root with StateRootMismatch, got: {pipe_err:?}"
    );
    p_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("pipe wait_for_persistence_idle: {e}"));
    p_chain.flat_state_cache().settle();
    assert_eq!(
        p_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("read post-reject head: {e}")),
        0
    );
    assert!(
        p_store
            .get_block_header_by_hash(corrupted_hash)
            .unwrap_or_else(|e| panic!("query rejected header: {e}"))
            .is_none(),
        "optimized pipeline must not stage or persist a rejected block"
    );
    // Pipeline attaches FlatStateCache to the valid parent (`genesis`) during execution
    // and MUST NOT advance it to `corrupted_hash` when `validate_state_root` rejects!
    assert_eq!(
        p_chain.flat_state_cache().tip(),
        Some(pipe_genesis_hash),
        "optimized pipeline must keep FlatStateCache tip pinned to valid parent genesis on rejected block"
    );

    // Also verify Amsterdam supplied-BAL pipeline rejects a corrupted state_root with zero side effects!
    let ams_genesis = build_test_genesis("fixtures/genesis/l1-bal.json", &accounts);
    let (mut ams_block_n, _) =
        build_two_block_corpus(ams_genesis.clone(), &accounts, (Some(1), Some(2))).await;
    let mut ams_bad_root = ams_block_n.0.header.state_root.0;
    ams_bad_root[0] ^= 0x01;
    ams_block_n.0.header.state_root = H256(ams_bad_root);
    let ams_hdr_rlp = ams_block_n.0.header.encode_to_vec();
    ams_block_n.0.header = BlockHeader::decode(&ams_hdr_rlp)
        .unwrap_or_else(|e| panic!("decode mutated Amsterdam header: {e}"));
    let ams_corrupted_hash = ams_block_n.0.hash();

    let mut ams_store = Store::new("bad_amsterdam.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create ams store: {e}"));
    ams_store
        .add_initial_state(ams_genesis)
        .await
        .unwrap_or_else(|e| panic!("init ams genesis: {e}"));
    let ams_genesis_hash = ams_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read ams genesis header: {e}"))
        .unwrap_or_else(|| panic!("ams genesis header missing"))
        .hash();
    let mut ams_chain = Blockchain::default_with_store(ams_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );
    ams_chain.options.bal_parallel_exec_enabled = true;
    ams_chain.options.bal_parallel_trie_enabled = true;
    let ams_bal = ams_block_n.1.unwrap_or_else(|| {
        panic!("Amsterdam corrupted-root fixture must supply a non-None BlockAccessList")
    });
    let ams_err = ams_chain.add_block_pipeline_bal(ams_block_n.0, Some(Arc::new(ams_bal)));
    assert!(
        matches!(
            ams_err,
            Err(ChainError::InvalidBlock(
                InvalidBlockError::StateRootMismatch
            ))
        ),
        "Amsterdam BAL pipeline must reject corrupted state_root with StateRootMismatch, got: {ams_err:?}"
    );
    ams_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("ams wait_for_persistence_idle: {e}"));
    ams_chain.flat_state_cache().settle();
    assert_eq!(
        ams_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("read post-reject ams head: {e}")),
        0,
        "Amsterdam BAL pipeline must keep canonical head at 0 on rejected block"
    );
    assert!(
        ams_store
            .get_block_header_by_hash(ams_corrupted_hash)
            .unwrap_or_else(|e| panic!("query rejected ams header: {e}"))
            .is_none(),
        "Amsterdam BAL pipeline must not persist a rejected block"
    );
    assert!(
        ams_store
            .get_block_access_list(ams_corrupted_hash)
            .unwrap_or_else(|e| panic!("query rejected ams BAL: {e}"))
            .is_none(),
        "Amsterdam BAL pipeline must not persist a BAL for a rejected block"
    );
    assert_eq!(
        ams_chain.flat_state_cache().tip(),
        Some(ams_genesis_hash),
        "Amsterdam BAL pipeline must keep FlatStateCache tip pinned to valid parent genesis on rejected block"
    );
}

/// Real 1-block live reorg test through production `Blockchain::add_block_pipeline` +
/// `apply_fork_choice_with_deep_reorg` + `FlatStateCache`. Also constructs a
/// projected transition trace anchored to explicit `wait_for_persistence_idle()`
/// and FCU checkpoints and cross-checks production state against the TLA+ state
/// machine (`EngineApiAndReorgCoherence.tla`) at every step (full RPC-level
/// trace capture is tracked in `soundness/sim/`).
#[tokio::test]
async fn live_one_block_reorg_matches_clean_serial_chain_with_zero_stale_state() {
    let accounts = [
        TestAccount::from_seed_byte(31),
        TestAccount::from_seed_byte(32),
        TestAccount::from_seed_byte(33),
    ];
    let genesis = build_test_genesis("fixtures/genesis/execution-api.json", &accounts);
    let chain_id = genesis.config.chain_id;
    let [s0, s1, s2] = &accounts;

    let branch_a = build_branch_blocks(
        genesis.clone(),
        1,
        vec![vec![
            s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 7, 0x1111),
                500_000,
            ),
            s1.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 8, 0xaaaa),
                500_000,
            ),
            s2.sign_eip1559(
                chain_id,
                0,
                s1.address,
                U256::from(500_000u64),
                vec![],
                50_000,
            ),
        ]],
    )
    .await;
    let block_na = &branch_a[0];

    let branch_b = build_branch_blocks(
        genesis.clone(),
        2,
        vec![
            vec![
                s0.sign_eip1559(
                    chain_id,
                    0,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(0, 7, 0x2222),
                    500_000,
                ),
                s1.sign_eip1559(
                    chain_id,
                    0,
                    s2.address,
                    U256::from(777_000u64),
                    vec![],
                    50_000,
                ),
            ],
            vec![
                s0.sign_eip1559(
                    chain_id,
                    1,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, 7, 0x0001),
                    500_000,
                ),
                s1.sign_eip1559(
                    chain_id,
                    1,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, 8, 0x0005),
                    500_000,
                ),
            ],
        ],
    )
    .await;
    let block_nb = &branch_b[0];
    let block_n1b = &branch_b[1];
    assert_ne!(block_na.hash(), block_nb.hash());

    let watched_accounts = [
        s0.address,
        s1.address,
        s2.address,
        FEE_RECIPIENT,
        STORAGE_RW_ADDR,
    ];
    let watched_slots = [(STORAGE_RW_ADDR, 7), (STORAGE_RW_ADDR, 8)];

    let mut reorg_store = Store::new("reorg_1blk.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create reorg store: {e}"));
    reorg_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init reorg genesis: {e}"));
    let genesis_hash = reorg_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("genesis missing"))
        .hash();
    let reorg_chain = Blockchain::default_with_store(reorg_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );

    // Production FlatStateCache starts empty (`tip == None`) and attaches at genesis on first execution.
    let mut projected_trace: Vec<EngineApiAction> = vec![EngineApiAction::FlatStateCacheAttach];

    // 1. Import & make N_a canonical; explicitly await persistence idle BEFORE FCU and
    //    verify BOTH N_a's slot 7 (0x1111) AND poison slot 8 (0xaaaa) are resident in FlatStateCache,
    //    plus verify Store's durable flushed_upto matches the TLA+ model!
    projected_trace.push(EngineApiAction::NewPayloadArrive(1));
    reorg_chain
        .add_block_pipeline(block_na.clone(), None)
        .unwrap_or_else(|e| panic!("import N_a: {e}"));
    reorg_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("persist N_a: {e}"));
    projected_trace.extend([
        EngineApiAction::ExecuteAndVerify(1),
        EngineApiAction::StageBegin(1),
        EngineApiAction::StageCommitQueue(1),
        EngineApiAction::ReturnValid(1),
        EngineApiAction::PersistInstallLayer,
        EngineApiAction::PersistFlushHeaders,
    ]);
    apply_fork_choice_with_deep_reorg(&reorg_chain, block_na.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU(N_a): {e}"));
    projected_trace.push(EngineApiAction::ForkchoiceUpdate(1));
    assert_eq!(
        reorg_store
            .get_canonical_block_hash_sync(1)
            .unwrap_or_else(|e| panic!("read canonical 1: {e}")),
        Some(block_na.hash())
    );
    let (_, na_slots) =
        assert_flat_cache_matches_store_non_vacuously(&reorg_chain, &reorg_store, &block_na.header);
    assert_eq!(
        na_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))),
        Some(&U256::from(0x1111u64)),
        "N_a's branch-specific slot 7 must be resident in FlatStateCache before reorg"
    );
    assert_eq!(
        na_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))),
        Some(&U256::from(0xaaaau64)),
        "N_a's poison slot 8 (0xaaaa) must be resident in FlatStateCache before reorg!"
    );
    projected_trace.push(EngineApiAction::ReadFlatState);
    let tla_after_na = validate_trace(&projected_trace, TLA_CFG_MAX_EPOCH)
        .unwrap_or_else(|e| panic!("projected trace after N_a failed TLA+ validation: {e}"));
    assert_eq!(tla_after_na.canon_head(), 1);
    assert_eq!(tla_after_na.flat_cache_tip, 1);
    assert_eq!(
        reorg_store
            .read_flushed_upto()
            .unwrap_or_else(|e| panic!("read_flushed_upto after N_a: {e}")),
        u64::from(tla_after_na.flushed_upto),
        "production flushed_upto must match projected TLA+ model after N_a"
    );
    assert!(!tla_after_na.stale_read_observed);

    // 2. Import competing N_b (TLA+ block id 2), drain persistence, & reorg canonical head to N_b!
    projected_trace.push(EngineApiAction::NewPayloadArrive(2));
    reorg_chain
        .add_block_pipeline(block_nb.clone(), None)
        .unwrap_or_else(|e| panic!("import N_b: {e}"));
    reorg_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("persist N_b: {e}"));
    projected_trace.extend([
        EngineApiAction::ExecuteAndVerify(2),
        EngineApiAction::StageBegin(2),
        EngineApiAction::StageCommitQueue(2),
        EngineApiAction::ReturnValid(2),
        EngineApiAction::PersistInstallLayer,
        EngineApiAction::PersistFlushHeaders,
    ]);
    apply_fork_choice_with_deep_reorg(&reorg_chain, block_nb.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU(N_b): {e}"));
    projected_trace.push(EngineApiAction::ForkchoiceUpdate(2));
    assert_eq!(
        reorg_store
            .get_canonical_block_hash_sync(1)
            .unwrap_or_else(|e| panic!("read canonical 1 after reorg: {e}")),
        Some(block_nb.hash())
    );
    // Immediately after FCU(N_b) — BEFORE importing N+1_b — verify BOTH:
    // (1) Authoritative canonical store snapshot at N_b has N_b's slot 7 (0x2222)
    //     and NO N_a poison slot 8 (0xaaaa);
    // (2) Shallow 1-block reorg: FlatStateCache tip is still at N_a (matching our TLA+ model!),
    //     so `view_at_with_root(N_b)` refuses to serve N_a's tip (`None`), while
    //     `attach(N_b)` with the real canonical check unwinds N_a cleanly!
    let nb_snap_before_n1 =
        snapshot_post_block(&reorg_store, block_nb, &watched_accounts, &watched_slots);
    assert_eq!(
        nb_snap_before_n1
            .storage
            .get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(7)))
            .copied()
            .flatten(),
        Some(U256::from(0x2222u64)),
        "N_b canonical state must reflect slot 7 = 0x2222 immediately after FCU(N_b)"
    );
    assert_eq!(
        nb_snap_before_n1
            .storage
            .get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(8)))
            .copied()
            .flatten(),
        None,
        "N_a's losing-branch slot 8 must NOT exist in canonical store state after FCU(N_b)"
    );
    reorg_chain.flat_state_cache().settle();
    assert_eq!(
        reorg_chain.flat_state_cache().tip(),
        Some(block_na.hash()),
        "shallow 1-block reorg must leave FlatStateCache tip at N_a until attach/re-execution"
    );
    assert!(
        reorg_chain
            .flat_state_cache()
            .view_at_with_root(block_nb.hash(), block_nb.header.state_root, Fork::Prague)
            .is_none(),
        "view_at_with_root(N_b) must refuse to serve N_a's un-unwound tip as N_b"
    );
    // Verify model state matches production BEFORE FlatStateCacheAttach: canon_head=2, flat_cache_tip=1!
    let tla_before_attach = validate_trace(&projected_trace, TLA_CFG_MAX_EPOCH)
        .unwrap_or_else(|e| panic!("projected trace before attach failed TLA+ validation: {e}"));
    assert_eq!(tla_before_attach.canon_head(), 2);
    assert_eq!(tla_before_attach.flat_cache_tip, 1);

    let nb_flat_view = reorg_chain
        .flat_state_cache()
        .attach(block_nb.hash(), Fork::Prague, false, || {
            reorg_store.get_canonical_block_hash_sync(1).ok().flatten() == Some(block_nb.hash())
        })
        .unwrap_or_else(|| panic!("FlatStateCache::attach(N_b) must provide an unwound view"));
    assert_eq!(
        nb_flat_view.storage(STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
        Some(U256::from(0x2222u64)),
        "FlatStateCache unwound view at N_b must serve N_b's slot 7 (0x2222)"
    );
    assert_eq!(
        nb_flat_view.storage(STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
        Some(U256::zero()),
        "N_a's losing-branch poison slot 8 must unwind to exact zero in FlatStateCache view!"
    );
    drop(nb_flat_view);
    projected_trace.extend([
        EngineApiAction::FlatStateCacheAttach,
        EngineApiAction::ReadFlatState,
    ]);
    let tla_after_attach = validate_trace(&projected_trace, TLA_CFG_MAX_EPOCH)
        .unwrap_or_else(|e| panic!("projected 1-block reorg trace failed TLA+ validation: {e}"));
    assert_eq!(tla_after_attach.canon_head(), 2);
    assert_eq!(tla_after_attach.flat_cache_tip, 2);
    assert!(!tla_after_attach.stale_read_observed);

    // 3. Extend N_b with N+1_b (TLA+ block id 3, child of 2) & advance canonical head
    projected_trace.push(EngineApiAction::NewPayloadArrive(3));
    reorg_chain
        .add_block_pipeline(block_n1b.clone(), None)
        .unwrap_or_else(|e| panic!("import N+1_b: {e}"));
    reorg_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("persist N+1_b: {e}"));
    projected_trace.extend([
        EngineApiAction::ExecuteAndVerify(3),
        EngineApiAction::StageBegin(3),
        EngineApiAction::StageCommitQueue(3),
        EngineApiAction::ReturnValid(3),
        EngineApiAction::PersistInstallLayer,
        EngineApiAction::PersistFlushHeaders,
    ]);
    apply_fork_choice_with_deep_reorg(&reorg_chain, block_n1b.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU(N+1_b): {e}"));
    projected_trace.extend([
        EngineApiAction::ForkchoiceUpdate(3),
        EngineApiAction::ReadFlatState,
    ]);
    assert_eq!(
        reorg_store
            .get_canonical_block_hash_sync(2)
            .unwrap_or_else(|e| panic!("read canonical 2: {e}")),
        Some(block_n1b.hash())
    );
    assert_flat_cache_matches_store_non_vacuously(&reorg_chain, &reorg_store, &block_n1b.header);
    let tla_after_n1b = validate_trace(&projected_trace, TLA_CFG_MAX_EPOCH)
        .unwrap_or_else(|e| panic!("projected trace through N+1_b failed TLA+ validation: {e}"));
    assert_eq!(tla_after_n1b.canon_head(), 3);
    assert_eq!(tla_after_n1b.flat_cache_tip, 3);
    assert_eq!(
        reorg_store
            .read_flushed_upto()
            .unwrap_or_else(|e| panic!("read_flushed_upto after N+1_b: {e}")),
        u64::from(tla_after_n1b.flushed_upto),
        "production flushed_upto must match projected TLA+ model after N+1_b"
    );
    assert!(!tla_after_n1b.stale_read_observed);

    // 3b. Untouched-cache 1-block reorg control: do NOT call `attach` manually before
    //     importing N+1_b — verifies poison slot 8 IS resident before FCU(N_b), canonical
    //     height switches to N_b while tip stays at N_a, and production `add_block_pipeline(N+1_b)`
    //     itself unwinds N_a's resident poison slot 8 cleanly!
    let mut untouched_store = Store::new("reorg_1blk_untouched.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create untouched reorg store: {e}"));
    untouched_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init untouched genesis: {e}"));
    let untouched_chain = Blockchain::default_with_store(untouched_store.clone())
        .with_flat_state_cache(FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        });
    untouched_chain
        .add_block_pipeline(block_na.clone(), None)
        .unwrap_or_else(|e| panic!("untouched import N_a: {e}"));
    apply_fork_choice_with_deep_reorg(
        &untouched_chain,
        block_na.hash(),
        genesis_hash,
        genesis_hash,
    )
    .await
    .unwrap_or_else(|e| panic!("untouched FCU(N_a): {e}"));
    assert_eq!(
        untouched_store
            .get_canonical_block_hash_sync(1)
            .unwrap_or_else(|e| panic!("untouched canonical 1 (N_a): {e}")),
        Some(block_na.hash())
    );
    let (_, untouched_na_slots) = assert_flat_cache_matches_store_non_vacuously(
        &untouched_chain,
        &untouched_store,
        &block_na.header,
    );
    assert_eq!(
        untouched_na_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))),
        Some(&U256::from(0xaaaau64)),
        "untouched-cache control must have N_a poison slot 8 (0xaaaa) resident before reorg!"
    );
    untouched_chain
        .add_block_pipeline(block_nb.clone(), None)
        .unwrap_or_else(|e| panic!("untouched import N_b: {e}"));
    apply_fork_choice_with_deep_reorg(
        &untouched_chain,
        block_nb.hash(),
        genesis_hash,
        genesis_hash,
    )
    .await
    .unwrap_or_else(|e| panic!("untouched FCU(N_b): {e}"));
    assert_eq!(
        untouched_store
            .get_canonical_block_hash_sync(1)
            .unwrap_or_else(|e| panic!("untouched canonical 1 (N_b): {e}")),
        Some(block_nb.hash()),
        "untouched-cache control must switch canonical height 1 to N_b upon FCU(N_b)"
    );
    untouched_chain.flat_state_cache().settle();
    assert_eq!(
        untouched_chain.flat_state_cache().tip(),
        Some(block_na.hash()),
        "untouched-cache control must still have FlatStateCache tip at N_a before N+1_b!"
    );
    untouched_chain
        .add_block_pipeline(block_n1b.clone(), None)
        .unwrap_or_else(|e| panic!("untouched import N+1_b: {e}"));
    untouched_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("untouched persist N+1_b: {e}"));
    apply_fork_choice_with_deep_reorg(
        &untouched_chain,
        block_n1b.hash(),
        genesis_hash,
        genesis_hash,
    )
    .await
    .unwrap_or_else(|e| panic!("untouched FCU(N+1_b): {e}"));
    assert_eq!(
        untouched_store
            .get_canonical_block_hash_sync(2)
            .unwrap_or_else(|e| panic!("untouched canonical 2 (N+1_b): {e}")),
        Some(block_n1b.hash())
    );
    assert_flat_cache_matches_store_non_vacuously(
        &untouched_chain,
        &untouched_store,
        &block_n1b.header,
    );
    let untouched_snap_n1b = snapshot_post_block(
        &untouched_store,
        block_n1b,
        &watched_accounts,
        &watched_slots,
    );

    let reorg_snap_nb =
        snapshot_post_block(&reorg_store, block_nb, &watched_accounts, &watched_slots);
    let reorg_snap_n1b =
        snapshot_post_block(&reorg_store, block_n1b, &watched_accounts, &watched_slots);
    assert_eq!(
        untouched_snap_n1b, reorg_snap_n1b,
        "untouched-cache 1-block reorg N+1_b diverged from inspected reorg!"
    );

    // --- Clean naive serial reference node (only ever executed genesis -> N_b -> N+1_b) ---
    let mut ref_store = Store::new("ref_1blk.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create ref store: {e}"));
    ref_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init ref genesis: {e}"));
    let ref_chain = Blockchain::default_with_store(ref_store.clone());
    ref_chain
        .add_block(block_nb.clone())
        .unwrap_or_else(|e| panic!("ref add_block N_b: {e}"));
    ref_chain
        .add_block(block_n1b.clone())
        .unwrap_or_else(|e| panic!("ref add_block N+1_b: {e}"));
    ref_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("ref 1blk wait_for_persistence_idle: {e}"));

    let ref_snap_nb = snapshot_post_block(&ref_store, block_nb, &watched_accounts, &watched_slots);
    let ref_snap_n1b =
        snapshot_post_block(&ref_store, block_n1b, &watched_accounts, &watched_slots);

    assert_eq!(
        reorg_snap_nb, ref_snap_nb,
        "1-block reorg N_b diverged from clean serial oracle!"
    );
    assert_eq!(
        reorg_snap_n1b, ref_snap_n1b,
        "1-block reorg N+1_b diverged from clean serial oracle!"
    );
    assert_eq!(
        reorg_snap_n1b.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))],
        Some(U256::from(0x2223u64))
    );
    assert_eq!(
        reorg_snap_n1b.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))],
        Some(U256::from(0x0005u64))
    );
}

/// Real multi-block live reorg test:
///   `genesis -> A1 -> A2 -> A3` (all canonical) -> competing `B1 -> B2 -> B3 -> B4` (FCU switch)
///   -> immediate canonical & FlatStateCache verification at B4 -> `B5` (N+1) -> FCU(B5).
#[tokio::test]
async fn live_multi_block_reorg_a1_a3_to_b1_b4_matches_clean_serial_chain() {
    let accounts = [
        TestAccount::from_seed_byte(41),
        TestAccount::from_seed_byte(42),
        TestAccount::from_seed_byte(43),
    ];
    let genesis = build_test_genesis("fixtures/genesis/execution-api.json", &accounts);
    let chain_id = genesis.config.chain_id;
    let [s0, s1, s2] = &accounts;

    let branch_a = build_branch_blocks(
        genesis.clone(),
        3,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 7, 0xa001),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(1, 7, 0x0002),
                500_000,
            )],
            vec![s1.sign_eip1559(
                chain_id,
                0,
                NESTED_CALLER_ADDR,
                U256::zero(),
                encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(0, 8, 0xdead)),
                1_000_000,
            )],
        ],
    )
    .await;

    let branch_b = build_branch_blocks(
        genesis.clone(),
        4,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 7, 0xb001),
                500_000,
            )],
            vec![s1.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(1, 7, 0x0010),
                500_000,
            )],
            vec![s2.sign_eip1559(
                chain_id,
                0,
                NESTED_CALLER_ADDR,
                U256::zero(),
                encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(0, 8, 0x0077)),
                1_000_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(1, 7, 0x0100),
                500_000,
            )],
            vec![
                s1.sign_eip1559(
                    chain_id,
                    1,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, 7, 0x0001),
                    500_000,
                ),
                s2.sign_eip1559(
                    chain_id,
                    1,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, 8, 0x0001),
                    500_000,
                ),
            ],
        ],
    )
    .await;

    let watched_accounts = [
        s0.address,
        s1.address,
        s2.address,
        FEE_RECIPIENT,
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
    ];
    let watched_slots = [
        (STORAGE_RW_ADDR, 7),
        (STORAGE_RW_ADDR, 8),
        (NESTED_CALLER_ADDR, 0),
        (NESTED_CALLER_ADDR, 1),
    ];

    let mut reorg_store = Store::new("reorg_multi.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create multi-reorg store: {e}"));
    reorg_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init multi-reorg genesis: {e}"));
    let genesis_hash = reorg_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("genesis missing"))
        .hash();
    let reorg_chain = Blockchain::default_with_store(reorg_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );

    // 1. Advance canonical chain along Branch A: A1 -> A2 -> A3
    for a_blk in &branch_a {
        reorg_chain
            .add_block_pipeline(a_blk.clone(), None)
            .unwrap_or_else(|e| panic!("import A{}: {e}", a_blk.header.number));
        apply_fork_choice_with_deep_reorg(&reorg_chain, a_blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("FCU(A{}): {e}", a_blk.header.number));
        assert_eq!(
            reorg_store
                .get_canonical_block_hash_sync(a_blk.header.number)
                .unwrap_or_else(|e| panic!("read canonical A{}: {e}", a_blk.header.number)),
            Some(a_blk.hash())
        );
    }
    let (_, a3_slots) = assert_flat_cache_matches_store_non_vacuously(
        &reorg_chain,
        &reorg_store,
        &branch_a[2].header,
    );
    assert_eq!(
        a3_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))),
        Some(&U256::from(0xdeadu64)),
        "A3's poison slot 8 must be resident in FlatStateCache before multi-block reorg"
    );

    // 2. Import competing B1..B4 and switch canonical head via FCU(B4); verify IMMEDIATELY before B5!
    for b_blk in &branch_b[..4] {
        reorg_chain
            .add_block_pipeline(b_blk.clone(), None)
            .unwrap_or_else(|e| panic!("import B{}: {e}", b_blk.header.number));
    }
    apply_fork_choice_with_deep_reorg(&reorg_chain, branch_b[3].hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU(B4) multi-block reorg failed: {e}"));

    assert_eq!(
        reorg_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("read latest after FCU(B4): {e}")),
        4
    );
    for (idx, b_blk) in branch_b[..4].iter().enumerate() {
        let height = (idx + 1) as u64;
        assert_eq!(
            reorg_store
                .get_canonical_block_hash_sync(height)
                .unwrap_or_else(|e| panic!("read canonical {height} after FCU(B4): {e}")),
            Some(b_blk.hash()),
            "canonical height {height} must switch to B{height} immediately upon FCU(B4)"
        );
    }
    reorg_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("persist B4: {e}"));
    let (_, b4_slots) = assert_flat_cache_matches_store_non_vacuously(
        &reorg_chain,
        &reorg_store,
        &branch_b[3].header,
    );
    assert_eq!(
        b4_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))),
        Some(&U256::from(0xb111u64)),
        "B4 slot 7 must equal 0xb111 in FlatStateCache immediately after FCU(B4)"
    );
    assert_eq!(
        b4_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))),
        Some(&U256::from(0x77u64)),
        "B4 slot 8 must equal 0x77 (NOT A3 poison 0xdead) immediately after FCU(B4)"
    );
    let reorg_snap_b4_immediate = snapshot_post_block(
        &reorg_store,
        &branch_b[3],
        &watched_accounts,
        &watched_slots,
    );

    // 3. Extend reorged canonical head with B5 (N+1) and advance FCU(B5)
    reorg_chain
        .add_block_pipeline(branch_b[4].clone(), None)
        .unwrap_or_else(|e| panic!("import B5: {e}"));
    reorg_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("persist B5: {e}"));
    apply_fork_choice_with_deep_reorg(&reorg_chain, branch_b[4].hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU(B5): {e}"));
    assert_eq!(
        reorg_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("read latest after FCU(B5): {e}")),
        5
    );
    assert_eq!(
        reorg_store
            .get_canonical_block_hash_sync(5)
            .unwrap_or_else(|e| panic!("read canonical 5: {e}")),
        Some(branch_b[4].hash())
    );
    assert_flat_cache_matches_store_non_vacuously(&reorg_chain, &reorg_store, &branch_b[4].header);

    let reorg_snap_b4 = snapshot_post_block(
        &reorg_store,
        &branch_b[3],
        &watched_accounts,
        &watched_slots,
    );
    assert_eq!(
        reorg_snap_b4_immediate, reorg_snap_b4,
        "B4 state changed between FCU(B4) and post-B5!"
    );
    let reorg_snap_b5 = snapshot_post_block(
        &reorg_store,
        &branch_b[4],
        &watched_accounts,
        &watched_slots,
    );

    // --- Clean naive serial reference node (only ever executed genesis -> B1..B5) ---
    let mut ref_store = Store::new("ref_multi.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create ref multi store: {e}"));
    ref_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init ref multi genesis: {e}"));
    let ref_chain = Blockchain::default_with_store(ref_store.clone());
    for b_blk in &branch_b {
        ref_chain
            .add_block(b_blk.clone())
            .unwrap_or_else(|e| panic!("ref add_block B{}: {e}", b_blk.header.number));
    }
    ref_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("ref multi wait_for_persistence_idle: {e}"));
    let ref_snap_b4 =
        snapshot_post_block(&ref_store, &branch_b[3], &watched_accounts, &watched_slots);
    let ref_snap_b5 =
        snapshot_post_block(&ref_store, &branch_b[4], &watched_accounts, &watched_slots);

    assert_eq!(
        reorg_snap_b4, ref_snap_b4,
        "Multi-block reorg B4 diverged from clean serial oracle!"
    );
    assert_eq!(
        reorg_snap_b5, ref_snap_b5,
        "Multi-block reorg B5 (N+1) diverged from clean serial oracle!"
    );
    assert_eq!(
        reorg_snap_b5.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))],
        Some(U256::from(0xb112u64))
    );
    assert_eq!(
        reorg_snap_b5.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))],
        Some(U256::from(0x0078u64))
    );
    assert_eq!(
        reorg_snap_b5.storage[&(NESTED_CALLER_ADDR, H256::from_low_u64_be(0))],
        Some(U256::from(1u64))
    );
}

/// Real disk-backed (`EngineType::EthrexDbPureRust` in a `TempDir`) 1-block live reorg +
/// shutdown + reopen + startup recovery + `N+2_b` continuation test, asserting
/// canonical height mappings after EVERY decisive FCU.
#[tokio::test]
async fn live_ethrexdb_one_block_reorg_survives_shutdown_reopen_and_n_plus_2() {
    let accounts = [
        TestAccount::from_seed_byte(51),
        TestAccount::from_seed_byte(52),
        TestAccount::from_seed_byte(53),
    ];
    let genesis = build_test_genesis("fixtures/genesis/execution-api.json", &accounts);
    let chain_id = genesis.config.chain_id;
    let [s0, s1, s2] = &accounts;

    let branch_a = build_branch_blocks(
        genesis.clone(),
        5,
        vec![vec![
            s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 7, 0x9999),
                500_000,
            ),
            s1.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 8, 0xbeef),
                500_000,
            ),
        ]],
    )
    .await;
    let block_na = &branch_a[0];

    let branch_b = build_branch_blocks(
        genesis.clone(),
        6,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 7, 0x3333),
                500_000,
            )],
            vec![
                s0.sign_eip1559(
                    chain_id,
                    1,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, 7, 0x0002),
                    500_000,
                ),
                s1.sign_eip1559(
                    chain_id,
                    0,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, 8, 0x0007),
                    500_000,
                ),
            ],
            vec![
                s2.sign_eip1559(
                    chain_id,
                    0,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(1, 7, 0x0010),
                    500_000,
                ),
                s1.sign_eip1559(
                    chain_id,
                    1,
                    s2.address,
                    U256::from(123_456u64),
                    vec![],
                    50_000,
                ),
            ],
        ],
    )
    .await;
    let block_nb = &branch_b[0];
    let block_n1b = &branch_b[1];
    let block_n2b = &branch_b[2];

    let watched_accounts = [
        s0.address,
        s1.address,
        s2.address,
        FEE_RECIPIENT,
        STORAGE_RW_ADDR,
    ];
    let watched_slots = [(STORAGE_RW_ADDR, 7), (STORAGE_RW_ADDR, 8)];

    let tmp_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("failed to create ethrexdb tempdir: {e}"));
    let genesis_hash: H256;

    // Phase 1: Disk-backed EthrexDB node imports N_a -> FCU(N_a) -> N_b -> FCU(N_b) -> N+1_b -> FCU(N+1_b), then shuts down!
    {
        let mut store = Store::new(tmp_dir.path(), EngineType::EthrexDbPureRust)
            .unwrap_or_else(|e| panic!("open EthrexDB store: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init EthrexDB genesis: {e}"));
        genesis_hash = store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("read genesis header: {e}"))
            .unwrap_or_else(|| panic!("genesis header missing"))
            .hash();
        let chain = Blockchain::default_with_store(store.clone()).with_flat_state_cache(
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
        );

        // 1. Confirm N_a becomes canonical first!
        chain
            .add_block_pipeline(block_na.clone(), None)
            .unwrap_or_else(|e| panic!("EthrexDB import N_a: {e}"));
        apply_fork_choice_with_deep_reorg(&chain, block_na.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("EthrexDB FCU(N_a): {e}"));
        assert_eq!(
            store
                .get_canonical_block_hash_sync(1)
                .unwrap_or_else(|e| panic!("EthrexDB read canonical 1 (N_a): {e}")),
            Some(block_na.hash())
        );

        // 2. Switch canonical height 1 to N_b immediately!
        chain
            .add_block_pipeline(block_nb.clone(), None)
            .unwrap_or_else(|e| panic!("EthrexDB import N_b: {e}"));
        apply_fork_choice_with_deep_reorg(&chain, block_nb.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("EthrexDB FCU(N_b): {e}"));
        assert_eq!(
            store
                .get_canonical_block_hash_sync(1)
                .unwrap_or_else(|e| panic!("EthrexDB read canonical 1 (N_b): {e}")),
            Some(block_nb.hash())
        );

        // 3. Extend to N+1_b and confirm canonical height 2!
        chain
            .add_block_pipeline(block_n1b.clone(), None)
            .unwrap_or_else(|e| panic!("EthrexDB import N+1_b: {e}"));
        apply_fork_choice_with_deep_reorg(&chain, block_n1b.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("EthrexDB FCU(N+1_b): {e}"));
        assert_eq!(
            store
                .get_canonical_block_hash_sync(2)
                .unwrap_or_else(|e| panic!("EthrexDB read canonical 2 (N+1_b): {e}")),
            Some(block_n1b.hash())
        );
        chain.flat_state_cache().settle();
        let (_, pre_shutdown_slots) =
            assert_flat_cache_matches_store_non_vacuously(&chain, &store, &block_n1b.header);
        assert_eq!(
            pre_shutdown_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))),
            Some(&U256::from(0x3335u64)),
            "EthrexDB pre-shutdown FlatStateCache must reflect N+1_b slot 7 = 0x3335"
        );
        assert_eq!(
            pre_shutdown_slots.get(&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))),
            Some(&U256::from(0x0007u64)),
            "EthrexDB pre-shutdown FlatStateCache must reflect N+1_b slot 8 = 0x0007 (not N_a poison)"
        );

        drop(chain);
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("EthrexDB store shutdown failed: {e}"));
    }

    // Phase 2: Reopen EthrexDB from disk, check durable canonical head, bodies, AND
    //          receipts BEFORE state regeneration, recover any deep-reorg marker +
    //          replay canonical tail via `add_block_pipeline_bounded(..., DB_COMMIT_THRESHOLD)`
    //          (asserting replay actually executed!), and execute N+2_b!
    let mut reopened_store = Store::new(tmp_dir.path(), EngineType::EthrexDbPureRust)
        .unwrap_or_else(|e| panic!("reopen EthrexDB store: {e}"));
    reopened_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("reopened EthrexDB add_initial_state: {e}"));

    assert_eq!(
        reopened_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("read durable head before regen: {e}")),
        2
    );
    assert_eq!(
        reopened_store
            .get_canonical_block_hash_sync(1)
            .unwrap_or_else(|e| panic!("read reopened canonical 1: {e}")),
        Some(block_nb.hash()),
        "EthrexDB reopened canonical height 1 must be N_b (not N_a)"
    );
    assert_eq!(
        reopened_store
            .get_canonical_block_hash_sync(2)
            .unwrap_or_else(|e| panic!("read reopened canonical 2: {e}")),
        Some(block_n1b.hash()),
        "EthrexDB reopened canonical height 2 must be N+1_b"
    );
    // Check complete durable headers, bodies (incl. withdrawals!), AND receipt commitments
    // directly from raw EthrexDB backend tables BEFORE state regeneration!
    for blk in [block_nb, block_n1b] {
        let h = blk.hash();
        let hash_key = h.encode_to_vec();
        let raw_hdr = reopened_store
            .read(HEADERS, hash_key.clone())
            .unwrap_or_else(|e| panic!("backend read reopened header {}: {e}", blk.header.number))
            .unwrap_or_else(|| panic!("missing reopened backend header {}", blk.header.number));
        assert_eq!(ethrex_common::utils::keccak(&raw_hdr), h);
        let disk_header = BlockHeader::decode(&raw_hdr)
            .unwrap_or_else(|e| panic!("decode reopened header {}: {e}", blk.header.number));
        assert_eq!(
            disk_header, blk.header,
            "reopened on-disk header diverged structurally for block {} BEFORE regeneration",
            blk.header.number
        );
        let raw_body = reopened_store
            .read(BODIES, hash_key)
            .unwrap_or_else(|e| panic!("backend read reopened body {}: {e}", blk.header.number))
            .unwrap_or_else(|| panic!("missing reopened backend body {}", blk.header.number));
        let disk_body = BlockBody::decode(&raw_body)
            .unwrap_or_else(|e| panic!("decode reopened body {}: {e}", blk.header.number));
        assert_eq!(
            disk_body, blk.body,
            "reopened on-disk body (incl. withdrawals/ommers) diverged for block {} BEFORE regeneration",
            blk.header.number
        );
        assert_eq!(
            compute_transactions_root(&disk_body.transactions, &NativeCrypto),
            blk.header.transactions_root,
            "reopened on-disk body transactions_root mismatch for block {}",
            blk.header.number
        );
        let disk_receipts = reopened_store
            .get_receipts_for_block_sync(&h)
            .unwrap_or_else(|e| panic!("read reopened receipts {}: {e}", blk.header.number));
        assert_eq!(disk_receipts.len(), blk.body.transactions.len());
        let (disk_receipts_root, disk_logs_bloom) =
            compute_receipts_root_and_logs_bloom(&disk_receipts, &NativeCrypto);
        assert_eq!(
            disk_receipts_root, blk.header.receipts_root,
            "reopened on-disk receipts_root mismatch for block {} BEFORE regeneration",
            blk.header.number
        );
        assert_eq!(
            disk_logs_bloom, blk.header.logs_bloom,
            "reopened on-disk logs_bloom mismatch for block {} BEFORE regeneration",
            blk.header.number
        );
        assert_eq!(
            disk_receipts.last().map_or(0, |r| r.cumulative_gas_used),
            blk.header.gas_used,
            "reopened on-disk cumulative gas mismatch for block {} BEFORE regeneration",
            blk.header.number
        );
    }

    let marker = reopened_store
        .recover_interrupted_deep_reorg()
        .unwrap_or_else(|e| panic!("recover_interrupted_deep_reorg: {e}"));
    assert!(
        marker.is_none(),
        "clean 1-block reorg should not leave an interrupted deep-reorg marker"
    );

    let reopened_chain = Blockchain::default_with_store(reopened_store.clone())
        .with_flat_state_cache(FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        });

    let head_num = reopened_store
        .get_latest_block_number()
        .unwrap_or_else(|e| panic!("read reopened latest block number: {e}"));
    let mut cur_num = head_num;
    while cur_num > 0 {
        let hdr = reopened_store
            .get_block_header(cur_num)
            .unwrap_or_else(|e| panic!("read header {cur_num}: {e}"))
            .unwrap_or_else(|| panic!("missing canonical header {cur_num}"));
        if reopened_store
            .has_state_root(hdr.state_root)
            .unwrap_or_else(|e| panic!("has_state_root({cur_num}): {e}"))
        {
            break;
        }
        cur_num -= 1;
    }
    let mut replayed_heights = Vec::new();
    for height in (cur_num + 1)..=head_num {
        let mut disk_block = reopened_store
            .get_block_by_number(height)
            .await
            .unwrap_or_else(|e| panic!("read canonical block {height} from disk: {e}"))
            .unwrap_or_else(|| panic!("missing canonical block {height} on disk"));
        ethrex_common::types::normalize_legacy_withdrawals(
            &disk_block.header,
            &mut disk_block.body,
        );
        reopened_chain
            .add_block_pipeline_bounded(disk_block, None, DB_COMMIT_THRESHOLD)
            .unwrap_or_else(|e| panic!("regenerate state for canonical block {height}: {e}"));
        replayed_heights.push(height);
    }
    assert_eq!(
        replayed_heights,
        vec![1, 2],
        "EthrexDB reopen must regenerate uncommitted canonical heights [1, 2]"
    );
    reopened_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("persist after regen: {e}"));

    // Reference: Clean naive serial InMemory node that only ever executed genesis -> N_b -> N+1_b -> N+2_b
    let mut ref_store = Store::new("ref_ethrexdb.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create ref store: {e}"));
    ref_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init ref genesis: {e}"));
    let ref_chain = Blockchain::default_with_store(ref_store.clone());
    for blk in &branch_b {
        ref_chain
            .add_block(blk.clone())
            .unwrap_or_else(|e| panic!("ref add_block {}: {e}", blk.header.number));
    }
    ref_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("ref ethrexdb wait_for_persistence_idle: {e}"));
    let reopened_snap_n1b = ethrex_soundness_parallel_equiv::snapshot_with_key_source(
        &reopened_store,
        block_n1b,
        &watched_accounts,
        &watched_slots,
        &ref_store,
    );

    // Execute N+2_b on the reopened EthrexDB store & assert final canonical head immediately!
    reopened_chain
        .add_block_pipeline(block_n2b.clone(), None)
        .unwrap_or_else(|e| panic!("EthrexDB import N+2_b after reopen: {e}"));
    reopened_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("persist N+2_b: {e}"));
    apply_fork_choice_with_deep_reorg(
        &reopened_chain,
        block_n2b.hash(),
        genesis_hash,
        genesis_hash,
    )
    .await
    .unwrap_or_else(|e| panic!("EthrexDB FCU(N+2_b) after reopen: {e}"));
    assert_eq!(
        reopened_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("read final latest block number: {e}")),
        3
    );
    assert_eq!(
        reopened_store
            .get_canonical_block_hash_sync(3)
            .unwrap_or_else(|e| panic!("read final canonical 3: {e}")),
        Some(block_n2b.hash())
    );
    assert_flat_cache_matches_store_non_vacuously(
        &reopened_chain,
        &reopened_store,
        &block_n2b.header,
    );
    let reopened_snap_n2b = ethrex_soundness_parallel_equiv::snapshot_with_key_source(
        &reopened_store,
        block_n2b,
        &watched_accounts,
        &watched_slots,
        &ref_store,
    );

    drop(reopened_chain);
    reopened_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("reopened EthrexDB store shutdown failed: {e}"));

    let ref_snap_n1b =
        snapshot_post_block(&ref_store, block_n1b, &watched_accounts, &watched_slots);
    let ref_snap_n2b =
        snapshot_post_block(&ref_store, block_n2b, &watched_accounts, &watched_slots);

    assert_eq!(
        reopened_snap_n1b, ref_snap_n1b,
        "EthrexDB reopened N+1_b diverged from clean serial oracle!"
    );
    assert_eq!(
        reopened_snap_n2b, ref_snap_n2b,
        "EthrexDB post-reopen N+2_b diverged from clean serial oracle!"
    );
    assert_eq!(
        reopened_snap_n2b.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(7))],
        Some(U256::from(0x3345u64))
    );
    assert_eq!(
        reopened_snap_n2b.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(8))],
        Some(U256::from(0x0007u64))
    );
}
