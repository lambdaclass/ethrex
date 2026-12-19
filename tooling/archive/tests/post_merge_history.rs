//! End to end on a node that executes every block from genesis but keeps block bodies,
//! receipts and transaction locations only from the first proof-of-stake block on: it
//! answers every historical state request as a node that keeps everything does, reports the
//! dropped payloads as pruned, recovers from a restart among the blocks whose payloads it
//! only keeps to execute them again, and verifies without them.
//!
//! With era1 files to execute the first blocks from, it does all of that too, finding the
//! first proof-of-stake block before it reads any of theirs.
//!
//! The chain's configuration names the merge's network upgrade block later than the
//! transition itself, as some public networks do.

mod common;

use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::Arc,
};

use bytes::Bytes;
use clap::Parser;
use common::{
    full_sync::{FullSync, ServingNode, SyncSetup, write_era1},
    new_node, rpc_response, rpc_result, sender_address, sender_key,
};
use ethrex::{archive::ArchiveCommand, cli::Options, initializers::recover_head_state};
use ethrex_archive::{
    ArchiveMode, RocksDbArchiveStore,
    verify::{VerifyOptions, verify_archive, verify_archive_state},
};
use ethrex_blockchain::{Blockchain, error::ChainError, vm::StoreVmDatabase};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::DEFAULT_OMMERS_HASH,
    evm::calculate_create_address,
    types::{
        Block, BlockBody, BlockHeader, ChainConfig, EIP1559Transaction, ELASTICITY_MULTIPLIER,
        Genesis, GenesisAccount, INITIAL_BASE_FEE, Transaction, TxKind, calculate_base_fee_per_gas,
        calculate_block_difficulty, compute_receipts_root_and_logs_bloom,
        compute_transactions_root,
    },
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_p2p::rlpx::eth::blocks::BLOCK_HEADER_LIMIT;
use ethrex_rlp::encode::RLPEncode;
use ethrex_rpc::test_utils::context_without_p2p;
use ethrex_storage::{
    ArchiveBackend, DB_COMMIT_THRESHOLD, EngineType, FullSyncHeadersCheckpoint,
    RecordedChainHistory, Store, StoreConfig,
};
use secp256k1::SecretKey;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

const CHAIN_ID: u64 = 1337;
/// The first block without proof of work.
const FIRST_POS: u64 = 260;
/// The block the configuration names for the merge's network upgrade.
const NETSPLIT: u64 = 290;
/// Blocks a long sync executes far below its target, without journaling their commits.
const SYNCED: u64 = 360;
/// The head, reached from there block by block as a node following the chain does.
const HEAD: u64 = 600;
/// How far the finalized block trails the head while following it.
const FINALITY_LAG: u64 = 64;
/// Blocks full sync executes at once.
const BATCH: usize = 32;
const GAS_LIMIT: u64 = 30_000_000;
const GWEI: u64 = 1_000_000_000;
const TEST_BLOCK_CACHE: usize = 64 * 1024 * 1024;
/// What a database that keeps payloads from [`FIRST_POS`] on records.
const RESOLVED: Option<RecordedChainHistory> = Some(RecordedChainHistory::PostMerge {
    first_pos_block: FIRST_POS,
});

/// Pre-deployed contract: with 32 bytes of calldata it returns `SLOAD(calldata[0..32])`, with
/// 64 it runs `SSTORE(calldata[0..32], calldata[32..64])` and emits an empty log.
const STORE_CONTRACT: Address = H160([0x5e; 20]);
const STORE_CODE: [u8; 34] = [
    0x36, 0x60, 0x20, 0x14, 0x60, 0x14, 0x57, 0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x60, 0x00,
    0x60, 0x00, 0xa0, 0x00, 0x5b, 0x60, 0x00, 0x35, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00,
    0xf3, 0x00,
];
/// The block whose transaction deploys another contract.
const DEPLOYMENT: u64 = 3;

fn coinbase(number: u64) -> Address {
    H160::from_low_u64_be(0xc0_0000 + number)
}

fn word(number: u64) -> H256 {
    H256::from_low_u64_be(number)
}

fn hex_bytes(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

fn read_call(slot: u64) -> Bytes {
    Bytes::from(word(slot).0.to_vec())
}

fn genesis(sender: Address) -> Genesis {
    let mut alloc = BTreeMap::new();
    alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10).pow(U256::from(21)),
            code: Bytes::new(),
            storage: Default::default(),
            nonce: 0,
        },
    );
    alloc.insert(
        STORE_CONTRACT,
        GenesisAccount {
            balance: U256::zero(),
            code: Bytes::from(STORE_CODE.to_vec()),
            storage: BTreeMap::from([(U256::from(99), U256::from(0x9999))]),
            nonce: 1,
        },
    );
    Genesis {
        config: ChainConfig {
            chain_id: CHAIN_ID,
            homestead_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            muir_glacier_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            arrow_glacier_block: Some(0),
            gray_glacier_block: Some(0),
            merge_netsplit_block: Some(NETSPLIT),
            ..Default::default()
        },
        alloc,
        difficulty: U256::from(0x20000),
        gas_limit: GAS_LIMIT,
        base_fee_per_gas: Some(INITIAL_BASE_FEE),
        ..Default::default()
    }
}

/// The transaction of block `number`: a storage write, or the deployment. Every fifth block
/// has none.
fn transaction_of(number: u64, key: &SecretKey) -> Option<Transaction> {
    if number.is_multiple_of(5) {
        return None;
    }
    // One per block before this one, less the ones without any.
    let nonce = (number - 1) - (number - 1) / 5;
    let (to, data) = if number == DEPLOYMENT {
        // Returns the 34 bytes after it as the contract's code.
        let mut init = vec![
            0x60, 0x22, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x22, 0x60, 0x00, 0xf3,
        ];
        init.extend_from_slice(&STORE_CODE);
        (TxKind::Create, Bytes::from(init))
    } else {
        (
            TxKind::Call(STORE_CONTRACT),
            Bytes::from([word(number % 7).0, word(number).0].concat()),
        )
    };
    Some(common::sign(
        EIP1559Transaction {
            chain_id: CHAIN_ID,
            nonce,
            max_priority_fee_per_gas: U256::from(GWEI),
            max_fee_per_gas: U256::from(100 * GWEI),
            gas_limit: 300_000,
            to,
            data,
            ..Default::default()
        },
        key,
    ))
}

/// Block `header` as another miner could have found it.
fn sibling_of(header: &BlockHeader) -> BlockHeader {
    BlockHeader {
        coinbase: H160([0x0c; 20]),
        // The header caches its hash; this is another header.
        hash: Default::default(),
        ..header.clone()
    }
}

/// The ommers of the block after `parent`: every fourth proof-of-work block after block 4
/// includes a sibling of its parent.
fn ommers_after(parent: &BlockHeader) -> Vec<BlockHeader> {
    let number = parent.number + 1;
    if number > 4 && number < FIRST_POS && number % 4 == 1 {
        vec![sibling_of(parent)]
    } else {
        Vec::new()
    }
}

/// Builds the block after `parent` with `transactions` and `ommers`: what execution decides
/// comes from running it once on the parent's state without storing it.
fn build_block(
    store: &Store,
    blockchain: &Blockchain,
    parent: &BlockHeader,
    transactions: Vec<Transaction>,
    ommers: Vec<BlockHeader>,
) -> Block {
    let number = parent.number + 1;
    let timestamp = parent.timestamp + 13;
    let proof_of_stake = number >= FIRST_POS;
    let difficulty = if proof_of_stake {
        U256::zero()
    } else {
        let fork = store
            .get_chain_config()
            .get_fork_at(number, timestamp, false);
        calculate_block_difficulty(
            fork,
            number,
            timestamp,
            parent.timestamp,
            parent.difficulty,
            parent.ommers_hash != *DEFAULT_OMMERS_HASH,
        )
        .expect("difficulty fits")
    };
    let mut header = BlockHeader {
        parent_hash: parent.hash(),
        ommers_hash: keccak(ommers.encode_to_vec()),
        coinbase: coinbase(number),
        difficulty,
        number,
        gas_limit: parent.gas_limit,
        timestamp,
        nonce: if proof_of_stake { 0 } else { number },
        base_fee_per_gas: calculate_base_fee_per_gas(
            parent.gas_limit,
            parent.gas_limit,
            parent.gas_used,
            parent.base_fee_per_gas.expect("base fee"),
            ELASTICITY_MULTIPLIER,
        ),
        transactions_root: compute_transactions_root(&transactions, &NativeCrypto),
        ..Default::default()
    };
    let body = BlockBody {
        transactions,
        ommers,
        withdrawals: None,
    };
    let draft = Block::new(header.clone(), body.clone());
    let vm_db = StoreVmDatabase::new(store.clone(), parent.clone()).expect("parent state");
    let mut evm = blockchain.new_evm(vm_db).expect("evm");
    let (result, _) = evm.execute_block(&draft).expect("execute draft");
    let updates = evm.get_state_transitions().expect("state transitions");
    let state = store
        .apply_account_updates_batch(parent.hash(), &updates)
        .expect("apply updates")
        .expect("parent state held");
    let (receipts_root, logs_bloom) =
        compute_receipts_root_and_logs_bloom(&result.receipts, &NativeCrypto);
    header.state_root = state.state_trie_hash;
    header.receipts_root = receipts_root;
    header.logs_bloom = logs_bloom;
    header.gas_used = result.block_gas_used;
    Block::new(header, body)
}

/// A node that keeps every block whole, synced to `head`, and the blocks `0..=head`.
async fn control_node(dir: &Path, head: u64) -> (Store, Arc<RocksDbArchiveStore>, Vec<Block>) {
    let key = sender_key();
    let (store, archive) = new_node(dir, ArchiveMode::Full, genesis(sender_address(&key))).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut blocks = vec![
        store
            .get_block_by_number(0)
            .await
            .expect("read")
            .expect("genesis"),
    ];
    for number in 1..=head {
        let parent = blocks.last().expect("non-empty").header.clone();
        let block = build_block(
            &store,
            &blockchain,
            &parent,
            transaction_of(number, &key).into_iter().collect(),
            ommers_after(&parent),
        );
        blockchain.add_block(block.clone()).expect("valid block");
        store
            .forkchoice_update(vec![], number, block.hash(), None, None)
            .await
            .expect("forkchoice update");
        blocks.push(block);
    }
    store.wait_for_persistence_idle().await.expect("flush");
    (store, archive, blocks)
}

/// Opens the node at `dir`, with trie checkpoints every `stride` blocks in sparse mode.
async fn open_node(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
) -> (Store, Arc<RocksDbArchiveStore>) {
    let archive = Arc::new(
        RocksDbArchiveStore::open_with_options(dir.join("archive"), mode, TEST_BLOCK_CACHE, stride)
            .expect("open archive"),
    );
    let config = StoreConfig {
        archive: Some(archive.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    };
    let mut store = Store::new_with_config(dir.join("db"), EngineType::RocksDB, config)
        .expect("open main store");
    store
        .add_initial_state(genesis(sender_address(&sender_key())))
        .await
        .expect("genesis state");
    common::wait_for_flat_key_values(&store).await;
    (store, archive)
}

/// A new node at `dir` that keeps payloads from [`FIRST_POS`] on.
async fn new_post_merge_node(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
) -> (Store, Arc<RocksDbArchiveStore>) {
    let (store, archive) = open_node(dir, mode, stride).await;
    store
        .request_post_merge_retention()
        .await
        .expect("request retention");
    store
        .resolve_post_merge_retention(FIRST_POS)
        .await
        .expect("resolve retention");
    (store, archive)
}

/// A new node at `dir` that keeps payloads only from the first proof-of-stake block on, and
/// waits for full sync to find it.
async fn new_awaiting_node(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
) -> (Store, Arc<RocksDbArchiveStore>) {
    let (store, archive) = open_node(dir, mode, stride).await;
    store
        .request_post_merge_retention()
        .await
        .expect("request retention");
    (store, archive)
}

/// Executes `blocks` in batches, far below the sync's target: no commit is journaled.
async fn full_sync(store: &Store, blocks: &[Block]) {
    let blockchain = Blockchain::default_with_store(store.clone());
    let _journal_skip = store.skip_state_history_upto(u64::MAX);
    for batch in blocks.chunks(BATCH) {
        let bals = vec![None; batch.len()];
        blockchain
            .add_blocks_in_batch(batch.to_vec(), &bals, CancellationToken::new())
            .await
            .expect("valid batch");
        let canonical: Vec<(u64, H256)> = batch
            .iter()
            .map(|block| (block.header.number, block.hash()))
            .collect();
        if let Some(&(number, hash)) = canonical.last() {
            store
                .forkchoice_update(canonical, number, hash, None, None)
                .await
                .expect("forkchoice update");
        }
    }
    store.wait_for_persistence_idle().await.expect("flush");
}

/// Executes `blocks` one by one as a node following the chain does, with finality
/// [`FINALITY_LAG`] blocks behind each.
async fn follow_chain(store: &Store, blocks: &[Block]) {
    let blockchain = Blockchain::default_with_store(store.clone());
    for block in blocks {
        let number = block.header.number;
        blockchain.add_block(block.clone()).expect("valid block");
        let finalized = number.saturating_sub(FINALITY_LAG);
        store
            .forkchoice_update(
                vec![],
                number,
                block.hash(),
                Some(finalized),
                Some(finalized),
            )
            .await
            .expect("forkchoice update");
    }
    store.wait_for_persistence_idle().await.expect("flush");
}

/// Executes the canonical blocks above the state on disk again, as a node does when it
/// starts, and returns the block it started from.
async fn regenerate_head_state(store: &Store) -> Result<u64, ChainError> {
    let blockchain = Blockchain::default_with_store(store.clone());
    let head = store.get_latest_block_number().expect("head");
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    for number in edge + 1..=head {
        let block = store
            .get_block_by_number(number)
            .await
            .expect("read")
            .unwrap_or_else(|| panic!("block {number} is needed to recover"));
        blockchain.add_block_pipeline_bounded(block, None, DB_COMMIT_THRESHOLD)?;
    }
    Ok(edge)
}

/// Checks that the node, whose head is the last of `blocks`, refuses a block on it with an
/// ommer the third block before that one included already, which only that block's body tells.
fn assert_included_ommer_is_refused(store: &Store, blocks: &[Block]) {
    let head = &blocks[blocks.len() - 1].header;
    let included = sibling_of(&blocks[blocks.len() - 5].header);
    let its_ommers = &blocks[blocks.len() - 4].body.ommers;
    assert_eq!(its_ommers[..], *std::slice::from_ref(&included));
    let blockchain = Blockchain::default_with_store(store.clone());
    let transaction = transaction_of(head.number + 1, &sender_key());
    let repeated = build_block(
        store,
        &blockchain,
        head,
        transaction.into_iter().collect(),
        vec![included],
    );
    let refused = blockchain
        .add_block(repeated)
        .expect_err("the ommer is included already");
    assert!(
        refused.to_string().contains("already included"),
        "{refused}"
    );
}

/// Checks that the node keeps exactly the payloads of the genesis block and of those from
/// [`FIRST_POS`] on, and every header.
async fn assert_only_post_merge_payloads(store: &Store, blocks: &[Block]) {
    assert_eq!(
        store.fullsync_replay_pruned_through().expect("read"),
        Some(FIRST_POS - 1)
    );
    assert_eq!(
        store.get_earliest_block_number().await.expect("earliest"),
        FIRST_POS
    );
    assert_eq!(
        store.get_tx_index_floor().await.expect("floor"),
        Some(FIRST_POS)
    );
    for block in blocks {
        let number = block.header.number;
        let hash = block.hash();
        let kept = number == 0 || number >= FIRST_POS;
        assert_eq!(
            store.get_block_header(number).expect("read"),
            Some(block.header.clone())
        );
        assert_eq!(
            store.get_block_body_by_hash(hash).await.expect("read"),
            kept.then(|| block.body.clone()),
            "block {number}"
        );
        assert_eq!(
            store
                .get_receipts_for_block(&hash)
                .await
                .expect("read")
                .len(),
            if kept {
                block.body.transactions.len()
            } else {
                0
            },
            "block {number}"
        );
        for tx in &block.body.transactions {
            assert_eq!(
                store
                    .get_transaction_location(tx.hash(&NativeCrypto))
                    .await
                    .expect("read")
                    .is_some(),
                kept,
                "block {number}"
            );
        }
    }
}

/// Reads of the state of the block `block` selects.
fn state_requests(block: &Value) -> Vec<Value> {
    let sender = sender_address(&sender_key());
    // The deployment is the sender's third transaction.
    let deployed = calculate_create_address(sender, DEPLOYMENT - 1);
    let read = json!({"from": sender, "to": STORE_CONTRACT, "data": hex_bytes(&read_call(1))});
    let write = json!({
        "from": sender,
        "to": STORE_CONTRACT,
        "data": hex_bytes(&[word(2).0, word(7).0].concat()),
    });
    let slots = [word(1), word(2), word(6), word(99), word(1234)];
    let mut requests = vec![
        json!(["eth_getBalance", [sender, block]]),
        json!(["eth_getBalance", [coinbase(9), block]]),
        json!(["eth_getTransactionCount", [sender, block]]),
        json!(["eth_getCode", [STORE_CONTRACT, block]]),
        json!(["eth_getCode", [deployed, block]]),
        json!(["eth_getProof", [STORE_CONTRACT, slots, block]]),
        json!(["eth_getProof", [sender, [], block]]),
        json!(["eth_getProof", [H160([0x99; 20]), [word(1)], block]]),
        json!(["eth_call", [read, block]]),
        json!(["eth_estimateGas", [write, block]]),
        json!(["eth_createAccessList", [write, block]]),
        json!(["debug_traceCall", [write, block, {"tracer": "callTracer"}]]),
    ];
    for slot in slots {
        requests.push(json!(["eth_getStorageAt", [STORE_CONTRACT, slot, block]]));
    }
    requests
}

/// Reads of the body, receipts or logs of block `header`, whose transactions' hashes are
/// `tx_hashes`, that a node without them has nothing to answer with.
fn payload_requests(header: &BlockHeader) -> Vec<Value> {
    let number = json!(format!("{:#x}", header.number));
    let hash = json!(header.hash());
    let mut requests = vec![
        json!(["eth_getBlockByNumber", [number, true]]),
        json!(["eth_getBlockByHash", [hash, false]]),
        json!(["eth_getBlockReceipts", [number]]),
        json!(["eth_getBlockReceipts", [hash]]),
        json!(["eth_getBlockTransactionCountByNumber", [number]]),
        json!(["eth_getUncleCountByBlockHash", [hash]]),
        json!(["eth_getTransactionByBlockNumberAndIndex", [number, "0x0"]]),
        json!(["debug_getRawBlock", [number]]),
        json!(["debug_getRawReceipts", [number]]),
        json!(["eth_getLogs", [{"fromBlock": number, "toBlock": number}]]),
        json!(["eth_getLogs", [{"blockHash": hash}]]),
    ];
    if header.number > 0 {
        requests.push(json!([
            "debug_traceBlockByNumber",
            [number, {"tracer": "callTracer"}]
        ]));
        requests.push(json!([
            "debug_traceBlockByHash",
            [hash, {"tracer": "callTracer"}]
        ]));
        requests.push(json!(["debug_executionWitness", [number]]));
        requests.push(json!([
            "debug_traceCall",
            [{"to": STORE_CONTRACT}, number, {"tracer": "callTracer", "txIndex": "0x0"}]
        ]));
    }
    requests
}

/// An answer with the lists a witness gives in no particular order sorted.
fn normalized(request: &Value, mut answer: Value) -> Value {
    if request[0] == "debug_executionWitness"
        && let Value::Object(fields) = &mut answer
    {
        for value in fields.values_mut() {
            if let Value::Array(items) = value {
                items.sort_by_key(|item| item.to_string());
            }
        }
    }
    answer
}

/// Every historical state request SHALL be answered at blocks whose payloads are gone exactly
/// as a node that keeps everything answers it, proofs included; requests for those payloads
/// SHALL fail as pruned history, or find no such transaction; and everything from the first
/// proof-of-stake block on SHALL be served whole. That holds whether the archive keeps every
/// block's tries or rebuilds them from checkpoints.
#[tokio::test(flavor = "multi_thread")]
async fn pruned_blocks_keep_their_state_and_lose_their_payloads() {
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _archive, blocks) = control_node(control_dir.path(), HEAD).await;
    let control_context = context_without_p2p(control.clone());
    let edge = control.disk_edge_block().expect("edge").expect("committed");
    assert!(edge > FIRST_POS + 8, "the blocks compared are archived");

    for (mode, stride) in [(ArchiveMode::Full, None), (ArchiveMode::Sparse, Some(64))] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (store, _archive) = new_post_merge_node(dir.path(), mode, stride).await;
        full_sync(&store, &blocks[1..=SYNCED as usize]).await;
        follow_chain(&store, &blocks[SYNCED as usize + 1..]).await;
        assert_only_post_merge_payloads(&store, &blocks).await;
        let context = context_without_p2p(store.clone());

        for number in [
            0,
            1,
            2,
            DEPLOYMENT,
            9,
            10,
            127,
            FIRST_POS - 1,
            FIRST_POS,
            FIRST_POS + 1,
        ] {
            let hash = blocks[number as usize].hash();
            assert!(
                !store
                    .has_state_root(blocks[number as usize].header.state_root)
                    .expect("read"),
                "block {number} is no longer live"
            );
            for block in [json!(format!("{number:#x}")), json!({"blockHash": hash})] {
                for request in state_requests(&block) {
                    assert_eq!(
                        rpc_result(&context, &request).await,
                        rpc_result(&control_context, &request).await,
                        "{mode}: {request}"
                    );
                }
            }
            for request in [
                json!(["eth_getHeaderByNumber", [format!("{number:#x}")]]),
                json!(["eth_getHeaderByHash", [hash]]),
                json!(["debug_getRawHeader", [format!("{number:#x}")]]),
            ] {
                assert_eq!(
                    rpc_result(&context, &request).await,
                    rpc_result(&control_context, &request).await,
                    "{mode}: {request}"
                );
            }
        }

        for number in [1, 5, 9, 64, FIRST_POS - 2, FIRST_POS - 1] {
            let block = &blocks[number as usize];
            for request in payload_requests(&block.header) {
                // Answered on a node that keeps everything.
                rpc_result(&control_context, &request).await;
                let response = rpc_response(&context, &request).await;
                assert_eq!(
                    response["error"]["code"], 4444,
                    "{mode}: {request} answered {response}"
                );
            }
            for tx in &block.body.transactions {
                let hash = tx.hash(&NativeCrypto);
                for method in ["eth_getTransactionByHash", "eth_getTransactionReceipt"] {
                    let request = json!([method, [hash]]);
                    assert!(!rpc_result(&control_context, &request).await.is_null());
                    assert_eq!(rpc_result(&context, &request).await, Value::Null);
                }
            }
        }
        for request in [
            json!(["eth_getLogs", [{"fromBlock": "0x0", "toBlock": "latest"}]]),
            json!(["eth_getLogs", [{"fromBlock": format!("{:#x}", FIRST_POS - 1), "toBlock": format!("{:#x}", FIRST_POS + 1)}]]),
            json!([
                "debug_executionWitness",
                [format!("{:#x}", FIRST_POS - 1), format!("{FIRST_POS:#x}")]
            ]),
        ] {
            let response = rpc_response(&context, &request).await;
            assert_eq!(
                response["error"]["code"], 4444,
                "{mode}: {request} answered {response}"
            );
        }

        // Genesis and everything from the first proof-of-stake block on.
        for number in [0, FIRST_POS, FIRST_POS + 1, NETSPLIT, HEAD] {
            let header = &blocks[number as usize].header;
            for request in payload_requests(header) {
                assert_eq!(
                    normalized(&request, rpc_response(&context, &request).await),
                    normalized(&request, rpc_response(&control_context, &request).await),
                    "{mode}: {request}"
                );
            }
            for tx in &blocks[number as usize].body.transactions {
                let hash = tx.hash(&NativeCrypto);
                for request in [
                    json!(["eth_getTransactionByHash", [hash]]),
                    json!(["eth_getTransactionReceipt", [hash]]),
                    json!(["debug_traceTransaction", [hash, {"tracer": "callTracer"}]]),
                ] {
                    assert_eq!(
                        rpc_result(&context, &request).await,
                        rpc_result(&control_context, &request).await,
                        "{mode}: {request}"
                    );
                }
            }
        }
        let logs = json!(["eth_getLogs", [{"fromBlock": "earliest", "toBlock": "latest"}]]);
        let from_first_pos = json!([
            "eth_getLogs",
            [{"fromBlock": format!("{FIRST_POS:#x}"), "toBlock": "latest"}]
        ]);
        let served = rpc_result(&context, &logs).await;
        assert!(!served.as_array().expect("logs").is_empty());
        assert_eq!(served, rpc_result(&control_context, &from_first_pos).await);

        // `earliest` is the oldest state for a read of state, and the oldest body otherwise.
        for request in state_requests(&json!("earliest")) {
            assert_eq!(
                rpc_result(&context, &request).await,
                rpc_result(&control_context, &request).await,
                "{mode}: {request}"
            );
        }
        assert_eq!(
            rpc_result(
                &context,
                &json!(["eth_getBlockByNumber", ["earliest", false]])
            )
            .await["number"],
            json!(format!("{FIRST_POS:#x}"))
        );
        assert_eq!(
            rpc_result(&context, &json!(["eth_getBlockByNumber", ["0x0", false]])).await["hash"],
            json!(blocks[0].hash())
        );

        let capabilities = rpc_result(&context, &json!(["eth_capabilities", []])).await;
        assert_eq!(capabilities["state"]["oldestBlock"], "0x0");
        assert_eq!(capabilities["stateproofs"]["oldestBlock"], "0x0");
        for payload in ["blocks", "tx", "logs", "receipts"] {
            assert_eq!(
                capabilities[payload],
                json!({"disabled": false, "oldestBlock": format!("{FIRST_POS:#x}")}),
                "{payload}"
            );
        }
        assert_eq!(
            rpc_result(&context, &json!(["eth_config", []])).await,
            rpc_result(&control_context, &json!(["eth_config", []])).await
        );
        store.shutdown().await.expect("shutdown");
    }
    control.shutdown().await.expect("shutdown");
}

/// A node stopped among the blocks whose payloads it only replays SHALL recover its head
/// state from their replay rows, reject an ommer an earlier block already included (whose
/// body is there only), and go on to retire the rows. Without the bodies of the ancestors a
/// block's ommers are checked against, it SHALL fail rather than skip the check.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_stopped_before_the_merge_recovers_from_its_replay_rows() {
    /// The head the node stops at, high enough for a commit to have deleted the first rows.
    /// The block after the one on disk includes an ommer.
    const STOP: u64 = 256;
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _archive, blocks) = control_node(control_dir.path(), HEAD).await;

    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_post_merge_node(dir.path(), ArchiveMode::Full, None).await;
    full_sync(&store, &blocks[1..=STOP as usize]).await;
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    assert_eq!(edge % 4, 0, "block {} includes an ommer", edge + 1);
    store.shutdown().await.expect("shutdown");
    drop((store, archive));

    let (store, archive) = open_node(dir.path(), ArchiveMode::Full, None).await;
    assert_eq!(
        store.recorded_chain_history().expect("record"),
        Some(RecordedChainHistory::PostMerge {
            first_pos_block: FIRST_POS
        })
    );
    assert_eq!(store.get_latest_block_number().expect("head"), STOP);
    let head = &blocks[STOP as usize].header;
    assert!(!store.has_state_root(head.state_root).expect("read"));
    let pruned = store
        .fullsync_replay_pruned_through()
        .expect("read")
        .unwrap_or_default();
    assert!(
        pruned > 0 && pruned + 7 <= edge,
        "rows up to {pruned} are gone, with the state of block {edge} on disk"
    );
    assert_eq!(
        store.get_earliest_block_number().await.expect("earliest"),
        pruned + 1
    );
    for block in &blocks[pruned as usize + 1..=STOP as usize] {
        assert_eq!(
            store
                .get_block_by_hash(block.hash())
                .await
                .expect("read")
                .as_ref(),
            Some(block)
        );
        assert_eq!(
            store
                .get_receipts_for_block(&block.hash())
                .await
                .expect("read"),
            control
                .get_receipts_for_block(&block.hash())
                .await
                .expect("read")
        );
    }
    assert_eq!(
        regenerate_head_state(&store).await.expect("recovered"),
        edge
    );
    assert!(store.has_state_root(head.state_root).expect("read"));
    store.wait_for_persistence_idle().await.expect("flush");

    assert_included_ommer_is_refused(&store, &blocks[..=STOP as usize]);

    full_sync(&store, &blocks[STOP as usize + 1..=SYNCED as usize]).await;
    follow_chain(&store, &blocks[SYNCED as usize + 1..]).await;
    assert_only_post_merge_payloads(&store, &blocks).await;
    store.shutdown().await.expect("shutdown");
    drop((store, archive));

    // The same stop, with the rows of the blocks up to the one on disk lost.
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_post_merge_node(dir.path(), ArchiveMode::Full, None).await;
    full_sync(&store, &blocks[1..=STOP as usize]).await;
    store.shutdown().await.expect("shutdown");
    drop((store, archive));
    delete_replay_rows(&dir.path().join("db"), edge);
    let (store, _archive) = open_node(dir.path(), ArchiveMode::Full, None).await;
    let failed = regenerate_head_state(&store)
        .await
        .expect_err("an ancestor's body is missing");
    assert!(
        failed.to_string().contains("is missing"),
        "unexpected error: {failed}"
    );
}

/// Two blocks at one height whose payloads the node keeps only to execute them again SHALL
/// each answer `eth_getBlockReceipts` by its own hash with its own receipts, and the canonical
/// one by number.
#[tokio::test(flavor = "multi_thread")]
async fn blocks_at_one_height_answer_their_own_receipts_by_hash() {
    /// The height of the two blocks, well before the first proof-of-stake block.
    const HEIGHT: u64 = 9;
    let key = sender_key();
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _control_archive, blocks) = control_node(control_dir.path(), HEIGHT).await;

    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_post_merge_node(dir.path(), ArchiveMode::Full, None).await;
    full_sync(&store, &blocks[1..=HEIGHT as usize]).await;
    let canonical = &blocks[HEIGHT as usize];
    // The canonical block's sender, at the same nonce, writing another value.
    let transaction = common::sign(
        EIP1559Transaction {
            chain_id: CHAIN_ID,
            nonce: (HEIGHT - 1) - (HEIGHT - 1) / 5,
            max_priority_fee_per_gas: U256::from(GWEI),
            max_fee_per_gas: U256::from(100 * GWEI),
            gas_limit: 300_000,
            to: TxKind::Call(STORE_CONTRACT),
            data: Bytes::from([word(1).0, word(0xbeef).0].concat()),
            ..Default::default()
        },
        &key,
    );
    let blockchain = Blockchain::default_with_store(store.clone());
    let sibling = build_block(
        &store,
        &blockchain,
        &blocks[HEIGHT as usize - 1].header,
        vec![transaction.clone()],
        Vec::new(),
    );
    assert_ne!(sibling.hash(), canonical.hash());
    blockchain
        .add_block(sibling.clone())
        .expect("valid sibling");
    store.wait_for_persistence_idle().await.expect("flush");

    let context = context_without_p2p(store.clone());
    let control_context = context_without_p2p(control.clone());
    let receipts = |block: Value| json!(["eth_getBlockReceipts", [block]]);
    let expected = rpc_result(&control_context, &receipts(json!(canonical.hash()))).await;
    for block in [json!(canonical.hash()), json!(format!("{HEIGHT:#x}"))] {
        assert_eq!(
            rpc_result(&context, &receipts(block.clone())).await,
            expected,
            "{block}"
        );
    }
    let own = rpc_result(&context, &receipts(json!(sibling.hash()))).await;
    let own = own.as_array().expect("receipts");
    assert_eq!(own.len(), 1, "{own:?}");
    assert_eq!(own[0]["blockHash"], json!(sibling.hash()));
    assert_eq!(
        own[0]["transactionHash"],
        json!(transaction.hash(&NativeCrypto))
    );

    // Both blocks' payloads are in replay rows of their own.
    store.shutdown().await.expect("shutdown");
    drop((context, blockchain, store, archive));
    let path = dir.path().join("db");
    let options = rocksdb::Options::default();
    let tables = rocksdb::DB::list_cf(&options, &path).expect("column families");
    let db = rocksdb::DB::open_cf_for_read_only(&options, &path, tables, false).expect("open");
    let replay = db.cf_handle("fullsync_replay").expect("replay table");
    let mut at_height: Vec<Vec<u8>> = db
        .iterator_cf(replay, rocksdb::IteratorMode::Start)
        .map(|entry| entry.expect("read").0.to_vec())
        .filter(|key| key[..8] == HEIGHT.to_be_bytes())
        .collect();
    at_height.sort();
    let mut expected_keys: Vec<Vec<u8>> = [canonical.hash(), sibling.hash()]
        .iter()
        .map(|hash| [&HEIGHT.to_be_bytes()[..], hash.as_bytes()].concat())
        .collect();
    expected_keys.sort();
    assert_eq!(at_height, expected_keys);
}

/// Deletes the replay rows of the blocks up to `through` from the database at `path`.
fn delete_replay_rows(path: &Path, through: u64) {
    let options = rocksdb::Options::default();
    let tables = rocksdb::DB::list_cf(&options, path).expect("column families");
    let db = rocksdb::DB::open_cf(&options, path, tables).expect("open");
    let rows = db.cf_handle("fullsync_replay").expect("replay table");
    db.delete_range_cf(rows, 0u64.to_be_bytes(), (through + 1).to_be_bytes())
        .expect("delete");
}

/// A database that keeps no payload before the first proof-of-stake block SHALL verify state
/// only, every block of it, and report the checks left out: proven against each block's state
/// root with an archive that keeps tries, and failed, not passed, by a plain archive, which
/// cannot prove its historical blocks' values. The whole verification SHALL fail on exactly
/// the blocks without a body, and pass on a node that keeps everything.
#[tokio::test(flavor = "multi_thread")]
async fn state_only_verification_proves_state_without_the_pruned_payloads() {
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, control_archive, blocks) = control_node(control_dir.path(), HEAD).await;

    for (mode, stride) in [
        (ArchiveMode::Full, None),
        (ArchiveMode::Sparse, Some(64)),
        (ArchiveMode::Plain, None),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (store, archive) = new_post_merge_node(dir.path(), mode, stride).await;
        full_sync(&store, &blocks[1..=SYNCED as usize]).await;
        follow_chain(&store, &blocks[SYNCED as usize + 1..]).await;
        assert_only_post_merge_payloads(&store, &blocks).await;

        let edge = store.disk_edge_block().expect("edge").expect("committed");
        assert!(edge > FIRST_POS);
        assert_eq!(archive.oldest_archived_block().expect("bounds"), Some(0));
        let options = VerifyOptions {
            from: 0,
            to: edge,
            sample: 0,
            full_trie: true,
        };
        let report = verify_archive_state(&store, &archive, &options)
            .await
            .expect("verify");
        assert_eq!(report.blocks, (0..=edge).collect::<Vec<_>>());
        assert_eq!(report.payload_checks_skipped, edge + 1);
        assert!(report.accounts_read > 10 * edge, "{report:?}");
        assert!(report.slots_read > 5 * edge, "{report:?}");
        if mode == ArchiveMode::Plain {
            assert!(report.proofs_skipped > 10 * edge, "{report:?}");
            // Historical blocks have no trie to prove their values against: they fail.
            assert!(!report.is_ok(), "{report:?}");
            assert!(
                report
                    .failures
                    .iter()
                    .all(|(_, reason)| reason.contains("cannot be proven")),
                "{:?}",
                report.failures
            );
        } else {
            assert!(report.is_ok(), "{mode}: {:?}", report.failures);
            assert_eq!(report.proofs_skipped, 0);
            assert_eq!(report.proofs_checked, report.accounts_read);
            assert_eq!(report.slot_proofs_checked, report.slots_read);
            assert_eq!(report.tries_walked, edge + 1);
        }

        let report = verify_archive(
            &store,
            &VerifyOptions {
                full_trie: false,
                ..options
            },
        )
        .await
        .expect("verify");
        assert_eq!(
            report.failures,
            (1..FIRST_POS)
                .map(|number| (number, "no body".to_string()))
                .collect::<Vec<_>>(),
            "{mode}"
        );
        store.shutdown().await.expect("shutdown");
    }

    let edge = control.disk_edge_block().expect("edge").expect("committed");
    let options = VerifyOptions {
        from: 0,
        to: edge,
        sample: 16,
        full_trie: false,
    };
    for report in [
        verify_archive(&control, &options).await.expect("verify"),
        verify_archive_state(&control, &control_archive, &options)
            .await
            .expect("verify"),
    ] {
        assert!(report.is_ok(), "{:?}", report.failures);
        assert_eq!(report.blocks.len(), 16);
    }
}

/// A flat value of the archive that is not what the block's state trie proves SHALL fail the
/// state-only verification of the blocks that read it.
#[tokio::test(flavor = "multi_thread")]
async fn state_only_verification_catches_altered_history() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive, _blocks) = control_node(dir.path(), 160).await;
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    let options = VerifyOptions {
        from: 0,
        to: edge,
        sample: 0,
        full_trie: false,
    };
    let report = verify_archive_state(&store, &archive, &options)
        .await
        .expect("verify");
    assert!(report.is_ok(), "{:?}", report.failures);
    store.shutdown().await.expect("shutdown");
    drop((store, archive));

    alter_account_history(&dir.path().join("archive"));
    let (store, archive) = open_node(dir.path(), ArchiveMode::Full, None).await;
    let report = verify_archive_state(&store, &archive, &options)
        .await
        .expect("verify");
    assert!(
        report
            .failures
            .iter()
            .any(|(_, reason)| reason.contains("from the flat history and")),
        "{:?}",
        report.failures
    );
}

/// Gives every account entry of the archive at `path` the value of the longest one: an
/// account's value before a change, well formed but not its own.
fn alter_account_history(path: &Path) {
    let options = rocksdb::Options::default();
    let tables = rocksdb::DB::list_cf(&options, path).expect("column families");
    let db = rocksdb::DB::open_cf(&options, path, tables).expect("open");
    let history = db.cf_handle("account_flat_history").expect("history table");
    let entries: Vec<_> = db
        .iterator_cf(history, rocksdb::IteratorMode::Start)
        .map(|entry| entry.expect("read"))
        .collect();
    let longest = entries
        .iter()
        .map(|(_, value)| value)
        .max_by_key(|value| value.len())
        .expect("entries");
    for (key, _) in &entries {
        db.put_cf(history, key, longest).expect("write");
    }
}

/// Writes `blocks`, the first ones of the chain `control` holds, as the era1 file of the first
/// epoch in `dir`. Returns its accumulator, the only trusted root the files need.
async fn write_history(dir: &Path, control: &Store, blocks: &[Block]) -> [H256; 1] {
    let mut with_receipts = Vec::new();
    for block in blocks {
        let receipts = control
            .get_receipts_for_block(&block.hash())
            .await
            .expect("read");
        with_receipts.push((block, receipts));
    }
    let (accumulator, _) = write_era1(dir, 0, with_receipts, U256::zero());
    [accumulator]
}

/// Checks that no transaction of `blocks` is indexed.
async fn assert_not_indexed(store: &Store, blocks: &[Block]) {
    for block in blocks {
        for tx in &block.body.transactions {
            let location = store.get_transaction_location(tx.hash(&NativeCrypto)).await;
            let number = block.header.number;
            assert_eq!(location.expect("read"), None, "block {number}");
        }
    }
}

/// Shuts `store` down, the database in `dir`, and checks in its tables themselves that none of
/// the payloads of the blocks between genesis and [`FIRST_POS`] is kept for good. Returns the
/// heights it keeps a payload of to execute the block again.
async fn close_and_list_replayed(store: Store, dir: &Path, blocks: &[Block]) -> Vec<u64> {
    let head = store.get_latest_block_number().expect("head") as usize;
    assert_not_indexed(&store, &blocks[1..(head + 1).min(FIRST_POS as usize)]).await;
    store.shutdown().await.expect("shutdown");
    drop(store);
    let path = &dir.join("db");
    let options = rocksdb::Options::default();
    let tables = rocksdb::DB::list_cf(&options, path).expect("column families");
    let db = rocksdb::DB::open_cf_for_read_only(&options, path, tables, false).expect("open");
    let keys = |table: &str| -> Vec<Box<[u8]>> {
        let table = db.cf_handle(table).expect("table");
        db.iterator_cf(table, rocksdb::IteratorMode::Start)
            .map(|entry| entry.expect("read").0)
            .collect()
    };
    // Every key here holds the block's hash.
    let mut kept: HashSet<[u8; 32]> = HashSet::new();
    for table in ["bodies", "receipts_v2", "receipts_v3"] {
        for key in keys(table) {
            kept.extend(
                key.windows(32)
                    .map(|bytes| <[u8; 32]>::try_from(bytes).expect("32")),
            );
        }
    }
    assert!(kept.contains(&blocks[0].hash().0), "genesis is kept");
    for block in &blocks[1..FIRST_POS as usize] {
        let number = block.header.number;
        assert!(!kept.contains(&block.hash().0), "block {number} is kept");
    }
    let height = |key: &[u8]| u64::from_be_bytes(key[..8].try_into().expect("a height"));
    for table in ["bodies_v2", "receipts_v4"] {
        for key in keys(table) {
            let first = height(&key) * 64;
            assert!(first >= FIRST_POS, "{table} holds a row from block {first}");
        }
    }
    keys("fullsync_replay")
        .iter()
        .map(|key| height(key))
        .collect()
}

/// Checks that the payload of block `block` is kept whole, its transactions indexed.
async fn assert_kept_whole(store: &Store, block: &Block) {
    let hash = block.hash();
    assert_eq!(
        store.get_block_body_by_hash(hash).await.expect("read"),
        Some(block.body.clone())
    );
    let receipts = store.get_receipts_for_block(&hash).await.expect("read");
    assert_eq!(receipts.len(), block.body.transactions.len());
    for tx in &block.body.transactions {
        let location = store
            .get_transaction_location(tx.hash(&NativeCrypto))
            .await
            .expect("read");
        assert_eq!(location, Some((block.header.number, hash, 0)));
    }
}

/// A new database that executes its first blocks from era1 files SHALL know the first
/// proof-of-stake block before it reads the first of them, whether they end right before it or
/// earlier, and whether trusted roots vouch for them or only the sync head does. None of the
/// blocks before it is then ever kept for good, not even by a flush while the files execute,
/// and those the files hold are asked of no peer: the only one serves none of them. Every
/// block from it on is kept whole.
#[tokio::test(flavor = "multi_thread")]
async fn era1_postmerge_resolves_before_first_flush() {
    /// The block a batch of the files starts at, past the blocks whose state stays in memory.
    const FLUSHED: u64 = 192;
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _control_archive, blocks) = control_node(control_dir.path(), SYNCED).await;
    let genesis = genesis(sender_address(&sender_key()));

    for files_end in [FIRST_POS - 1, 240] {
        let files = tempfile::tempdir().expect("temp dir");
        let held = &blocks[..=files_end as usize];
        let roots = write_history(files.path(), &control, held).await;
        let peer = ServingNode::start(genesis.clone(), &blocks[files_end as usize + 1..]).await;
        for accumulators in [Some(roots.as_slice()), None] {
            let dir = tempfile::tempdir().expect("temp dir");
            let (store, archive) = new_awaiting_node(dir.path(), ArchiveMode::Full, None).await;
            let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
            let flush = {
                let (store, runtime) = (store.clone(), Handle::current());
                let executed = blocks[1..=FLUSHED as usize].to_vec();
                move |_: &CancellationToken| {
                    runtime.block_on(async {
                        store.wait_for_persistence_idle().await.expect("flush");
                        let edge = store.disk_edge_block().expect("edge");
                        assert!(edge.is_some_and(|edge| edge > 0), "nothing is committed");
                        for block in &executed {
                            let body = store.get_block_body_by_hash(block.hash()).await;
                            assert_eq!(body.expect("read").as_ref(), Some(&block.body));
                        }
                        assert_not_indexed(&store, &executed).await;
                    });
                }
            };
            let sync = FullSync::start_with(
                &store,
                &blockchain,
                files.path(),
                blocks[SYNCED as usize].hash(),
                SyncSetup {
                    accumulators,
                    batch_size: Some(BATCH as u64),
                    peer: Some(&peer),
                    before_batch: Some((FLUSHED + 1, Box::new(flush))),
                },
            )
            .await;
            let reads = sync.reads.clone();
            let recorded_at_first_read = sync.recorded_at_first_read.clone();
            assert_eq!(sync.finish().await, Vec::<String>::new());
            assert_eq!(*recorded_at_first_read.lock().expect("record"), RESOLVED);
            reads.assert_cover(1, files_end);

            assert_eq!(store.recorded_chain_history().expect("record"), RESOLVED);
            assert_eq!(store.get_latest_block_number().expect("head"), SYNCED);
            assert_eq!(
                store.get_tx_index_floor().await.expect("floor"),
                Some(FIRST_POS)
            );
            for block in &blocks[FIRST_POS as usize..] {
                assert_kept_whole(&store, block).await;
            }
            assert!(!blocks[FIRST_POS as usize + 1].body.transactions.is_empty());
            drop((blockchain, archive));
            // Nothing is final yet, so none of the blocks before has gone either.
            assert_eq!(
                close_and_list_replayed(store, dir.path(), &blocks).await,
                (1..FIRST_POS).collect::<Vec<_>>()
            );
        }
    }
}

/// A node stopped while it executes era1 files SHALL come back with the first proof-of-stake
/// block it recorded, recover its head from the rows it keeps for that, refuse an ommer only
/// those rows tell was included, and go on from the block after its head. The rows SHALL only
/// go as far below what a recovery may execute again as ommer checks reach, whatever the
/// head, and all of them in the end, with both bounds of the history at the first
/// proof-of-stake block.
#[tokio::test(flavor = "multi_thread")]
async fn era1_postmerge_restart_preserves_replay_overlap() {
    /// The head the node stops at, the last block of a batch of the files.
    const STOP: u64 = 256;
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _control_archive, blocks) = control_node(control_dir.path(), HEAD).await;
    let files = tempfile::tempdir().expect("temp dir");
    let roots = write_history(files.path(), &control, &blocks[..FIRST_POS as usize]).await;
    let peer = ServingNode::start(
        genesis(sender_address(&sender_key())),
        &blocks[FIRST_POS as usize..=SYNCED as usize],
    )
    .await;
    let sync_head = blocks[SYNCED as usize].hash();

    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_awaiting_node(dir.path(), ArchiveMode::Full, None).await;
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let sync = FullSync::start_with(
        &store,
        &blockchain,
        files.path(),
        sync_head,
        SyncSetup {
            accumulators: Some(&roots),
            batch_size: Some(BATCH as u64),
            peer: Some(&peer),
            before_batch: Some((STOP + 1, Box::new(CancellationToken::cancel))),
        },
    )
    .await;
    assert_eq!(sync.finish().await, Vec::<String>::new());
    assert_eq!(store.get_latest_block_number().expect("head"), STOP);
    store.shutdown().await.expect("shutdown");
    drop((blockchain, store, archive));

    let (store, archive) = open_node(dir.path(), ArchiveMode::Full, None).await;
    assert_eq!(store.recorded_chain_history().expect("record"), RESOLVED);
    let head = &blocks[STOP as usize].header;
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(
        0 < edge && edge < STOP,
        "the state of block {edge} is on disk"
    );
    assert!(!store.has_state_root(head.state_root).expect("read"));
    let pruned = store.fullsync_replay_pruned_through().expect("read");
    let pruned = pruned.unwrap_or_default();
    assert!(pruned == 0 || pruned + 7 <= edge, "{pruned} over {edge}");
    for block in &blocks[pruned as usize + 1..=STOP as usize] {
        let stored = store.get_block_by_hash(block.hash()).await.expect("read");
        assert_eq!(stored.as_ref(), Some(block));
    }
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    recover_head_state(&store, &blockchain, &Options::default())
        .await
        .expect("recovered");
    assert_eq!(store.get_latest_block_number().expect("head"), STOP);
    assert!(store.has_state_root(head.state_root).expect("read"));
    store.wait_for_persistence_idle().await.expect("flush");
    assert_included_ommer_is_refused(&store, &blocks[..=STOP as usize]);

    let sync = FullSync::start_with(
        &store,
        &blockchain,
        files.path(),
        sync_head,
        SyncSetup {
            accumulators: Some(&roots),
            peer: Some(&peer),
            ..Default::default()
        },
    )
    .await;
    let reads = sync.reads.clone();
    assert_eq!(sync.finish().await, Vec::<String>::new());
    assert_eq!(reads.all(), [(STOP + 1, FIRST_POS - 1)]);
    assert_eq!(store.get_latest_block_number().expect("head"), SYNCED);
    // Past the first proof-of-stake block, with the state on disk still below it.
    store.wait_for_persistence_idle().await.expect("flush");
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(edge < FIRST_POS, "{edge}");

    let mut seen = Vec::new();
    for block in &blocks[SYNCED as usize + 1..] {
        let number = block.header.number;
        let finalized = number - FINALITY_LAG;
        blockchain.add_block(block.clone()).expect("valid block");
        store
            .forkchoice_update(
                vec![],
                number,
                block.hash(),
                Some(finalized),
                Some(finalized),
            )
            .await
            .expect("forkchoice update");
        store.wait_for_persistence_idle().await.expect("flush");
        let Some(pruned) = store.fullsync_replay_pruned_through().expect("read") else {
            continue;
        };
        let edge = store.disk_edge_block().expect("edge").expect("committed");
        let journal = store.lowest_state_history_block_number().expect("journal");
        let safe = edge
            .min(finalized)
            .min(journal.map_or(edge, |lowest| lowest - 1));
        assert!(
            pruned <= (FIRST_POS - 1).min(safe - 7),
            "rows up to {pruned} are gone at block {number}, with {safe} the last one settled"
        );
        seen.push(pruned);
    }
    assert!(
        seen.first().is_some_and(|first| *first < FIRST_POS - 1),
        "the rows go as the chain settles, not at once: {seen:?}"
    );
    assert_only_post_merge_payloads(&store, &blocks).await;
    drop((blockchain, archive));
    assert_eq!(
        close_and_list_replayed(store, dir.path(), &blocks).await,
        Vec::<u64>::new()
    );
}

/// No block of era1 files SHALL execute before the first proof-of-stake block is read off
/// headers that hold: with none above files that end before it, or a stored chain broken in
/// the middle, the sync ends with an error a later one may not meet and the database stores
/// nothing, though trusted roots vouch for the files. Once the headers hold, it is found. One
/// recorded before SHALL need no header to go on from the files, and one among the files'
/// blocks SHALL be read off them, also when the sync head is too.
#[tokio::test(flavor = "multi_thread")]
async fn era1_postmerge_requires_authenticated_boundary() {
    /// A sync head above the files.
    const TARGET: u64 = 300;
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _control_archive, blocks) = control_node(control_dir.path(), SYNCED).await;
    let files = tempfile::tempdir().expect("temp dir");
    let roots = write_history(files.path(), &control, &blocks[..FIRST_POS as usize]).await;
    let peer = ServingNode::start(
        genesis(sender_address(&sender_key())),
        &blocks[FIRST_POS as usize..=TARGET as usize],
    )
    .await;
    let target = &blocks[TARGET as usize];
    let trusted = || SyncSetup {
        accumulators: Some(&roots),
        batch_size: Some(BATCH as u64),
        ..Default::default()
    };
    let refused = async |store: &Store| {
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let sync =
            FullSync::start_with(store, &blockchain, files.path(), target.hash(), trusted()).await;
        let reads = sync.reads.clone();
        // An error no later sync could get past would have ended the process.
        let errors = sync.finish().await;
        assert!(
            matches!(&errors[..], [error] if error.contains("the first proof-of-stake block")),
            "{errors:?}"
        );
        assert_eq!(reads.all(), []);
        assert_eq!(
            store.recorded_chain_history().expect("record"),
            Some(RecordedChainHistory::PostMergePending)
        );
        assert_eq!(store.get_latest_block_number().expect("head"), 0);
        assert!(!store.holds_payload_above_genesis().expect("read"));
    };

    // The consensus client's block tells the sync head is above the files, and no more.
    let without_headers = async {
        let dir = tempfile::tempdir().expect("temp dir");
        let (store, _archive) = new_awaiting_node(dir.path(), ArchiveMode::Plain, None).await;
        store.add_pending_block(target.clone()).expect("deliver");
        refused(&store).await;
        store.shutdown().await.expect("shutdown");
    };
    // The headers an earlier sync stored, one of them since replaced by another chain's.
    let with_broken_headers = async {
        let dir = tempfile::tempdir().expect("temp dir");
        let (store, _archive) = new_awaiting_node(dir.path(), ArchiveMode::Plain, None).await;
        let headers: Vec<BlockHeader> = blocks[FIRST_POS as usize..=TARGET as usize]
            .iter()
            .map(|block| block.header.clone())
            .collect();
        let lowest = &headers[0];
        let checkpoint = FullSyncHeadersCheckpoint {
            low_number: FIRST_POS,
            low_hash: lowest.hash(),
            low_parent_hash: lowest.parent_hash,
            high_number: TARGET,
            high_hash: target.hash(),
        };
        let mut broken = headers.clone();
        broken[20] = sibling_of(&headers[20]);
        for (headers, holds) in [(broken, false), (headers, true)] {
            store
                .add_fullsync_batch_with_checkpoint(headers, Some(checkpoint))
                .await
                .expect("store headers");
            if !holds {
                refused(&store).await;
                continue;
            }
            let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
            let setup = SyncSetup {
                peer: Some(&peer),
                ..trusted()
            };
            let sync =
                FullSync::start_with(&store, &blockchain, files.path(), target.hash(), setup).await;
            let recorded_at_first_read = sync.recorded_at_first_read.clone();
            assert_eq!(sync.finish().await, Vec::<String>::new());
            assert_eq!(*recorded_at_first_read.lock().expect("record"), RESOLVED);
            assert_eq!(store.get_latest_block_number().expect("head"), TARGET);
        }
        assert_eq!(
            close_and_list_replayed(store, dir.path(), &blocks).await,
            (1..FIRST_POS).collect::<Vec<_>>()
        );
    };
    // Stopped among the files' blocks with the block recorded, and restarted with no peer.
    let recorded_before = async {
        const STOP: u64 = 160;
        let dir = tempfile::tempdir().expect("temp dir");
        let (store, archive) = new_awaiting_node(dir.path(), ArchiveMode::Plain, None).await;
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let setup = SyncSetup {
            peer: Some(&peer),
            before_batch: Some((STOP + 1, Box::new(CancellationToken::cancel))),
            ..trusted()
        };
        let sync =
            FullSync::start_with(&store, &blockchain, files.path(), target.hash(), setup).await;
        assert_eq!(sync.finish().await, Vec::<String>::new());
        assert_eq!(store.recorded_chain_history().expect("record"), RESOLVED);
        // What ties the files to the sync head does not outlive the restart.
        store.clear_fullsync_headers().await.expect("clear");
        store.shutdown().await.expect("shutdown");
        drop((blockchain, store, archive));

        let (store, _archive) = open_node(dir.path(), ArchiveMode::Plain, None).await;
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        recover_head_state(&store, &blockchain, &Options::default())
            .await
            .expect("recovered");
        store.add_pending_block(target.clone()).expect("deliver");
        let sync =
            FullSync::start_with(&store, &blockchain, files.path(), target.hash(), trusted()).await;
        let reads = sync.reads.clone();
        assert_eq!(sync.finish().await, Vec::<String>::new());
        reads.assert_cover(STOP + 1, FIRST_POS - 1);
        assert_eq!(
            store.get_latest_block_number().expect("head"),
            FIRST_POS - 1
        );
        assert_eq!(store.recorded_chain_history().expect("record"), RESOLVED);
        drop(blockchain);
        assert_eq!(
            close_and_list_replayed(store, dir.path(), &blocks).await,
            (1..FIRST_POS).collect::<Vec<_>>()
        );
    };
    // Files that hold the first proof-of-stake block and the ones after it, with no peer.
    let among_the_files = async {
        const LAST: u64 = 299;
        let files = tempfile::tempdir().expect("temp dir");
        let roots = write_history(files.path(), &control, &blocks[..=LAST as usize]).await;
        for (accumulators, sync_head, delivered) in [
            // Among the files, which nothing else tells.
            (Some(roots.as_slice()), 280, false),
            (None, 280, true),
            // Above the files, which nothing ties to it but their roots.
            (Some(roots.as_slice()), 320, true),
        ] {
            let dir = tempfile::tempdir().expect("temp dir");
            let (store, _archive) = new_awaiting_node(dir.path(), ArchiveMode::Plain, None).await;
            let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
            let sync_head = &blocks[sync_head as usize];
            if delivered {
                store.add_pending_block(sync_head.clone()).expect("deliver");
            }
            let setup = SyncSetup {
                accumulators,
                batch_size: Some(BATCH as u64),
                ..Default::default()
            };
            let sync =
                FullSync::start_with(&store, &blockchain, files.path(), sync_head.hash(), setup)
                    .await;
            let recorded_at_first_read = sync.recorded_at_first_read.clone();
            assert_eq!(sync.finish().await, Vec::<String>::new());
            assert_eq!(*recorded_at_first_read.lock().expect("record"), RESOLVED);
            let head = sync_head.header.number.min(LAST);
            assert_eq!(store.get_latest_block_number().expect("head"), head);
            for block in &blocks[FIRST_POS as usize..=head as usize] {
                assert_kept_whole(&store, block).await;
            }
            drop(blockchain);
            assert_eq!(
                close_and_list_replayed(store, dir.path(), &blocks).await,
                (1..FIRST_POS).collect::<Vec<_>>()
            );
        }
    };
    tokio::join!(
        without_headers,
        with_broken_headers,
        recorded_before,
        among_the_files
    );
}

/// A header the node holds under the sync head's hash SHALL tell nothing of the sync head
/// unless it hashes to it, stored or delivered by the consensus client. A proof-of-work row
/// of another block there, as high as the sync head, SHALL not let era1 files that end before
/// the first proof-of-stake block execute without the headers above them: no body is read,
/// and no block before that one is kept for good. Delivered, it SHALL not stand in for the
/// sync head's block in the chain the headers lead to either.
#[tokio::test(flavor = "multi_thread")]
async fn era1_postmerge_ignores_another_block_under_the_sync_head_hash() {
    /// A sync head above the files.
    const TARGET: u64 = 300;
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _control_archive, blocks) = control_node(control_dir.path(), TARGET).await;
    let files = tempfile::tempdir().expect("temp dir");
    let roots = write_history(files.path(), &control, &blocks[..FIRST_POS as usize]).await;
    let peer = ServingNode::start(
        genesis(sender_address(&sender_key())),
        &blocks[FIRST_POS as usize..=TARGET as usize],
    )
    .await;
    let target = &blocks[TARGET as usize];
    // The sync head's header with difficulty and the already-present genesis state root: a
    // block the chain does not hold, whose state root would satisfy `has_state_root` if the
    // stored row's hash were not recomputed from its fields.
    let other = || BlockHeader {
        hash: Default::default(),
        difficulty: blocks[FIRST_POS as usize - 1].header.difficulty,
        state_root: blocks[0].header.state_root,
        ..target.header.clone()
    };
    assert_ne!(other().compute_block_hash(&NativeCrypto), target.hash());

    for (delivered, peer) in [
        (false, None),
        (false, Some(&peer)),
        (true, None),
        (true, Some(&peer)),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (store, _archive) = new_awaiting_node(dir.path(), ArchiveMode::Plain, None).await;
        if delivered {
            let row = Block::new(other(), target.body.clone());
            // Its cached hash names the key it is stored under.
            row.header
                .hash
                .set(target.hash())
                .expect("no hash cached yet");
            store.add_pending_block(row).expect("deliver");
        } else {
            store
                .add_block_header(target.hash(), other())
                .await
                .expect("store");
        }
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let setup = SyncSetup {
            accumulators: Some(&roots),
            batch_size: Some(BATCH as u64),
            peer,
            ..Default::default()
        };
        let sync =
            FullSync::start_with(&store, &blockchain, files.path(), target.hash(), setup).await;
        let reads = sync.reads.clone();
        let errors = sync.finish().await;
        if peer.is_none() {
            assert!(
                matches!(&errors[..], [error] if error.contains("but not the sync head")),
                "delivered: {delivered}, {errors:?}"
            );
            assert_eq!(reads.all(), [], "delivered: {delivered}");
            assert_eq!(
                store.recorded_chain_history().expect("record"),
                Some(RecordedChainHistory::PostMergePending)
            );
            assert_eq!(store.get_latest_block_number().expect("head"), 0);
            assert!(!store.holds_payload_above_genesis().expect("read"));
            store.shutdown().await.expect("shutdown");
            continue;
        }
        assert_eq!(errors, Vec::<String>::new());
        reads.assert_cover(1, FIRST_POS - 1);
        assert_eq!(store.recorded_chain_history().expect("record"), RESOLVED);
        assert_eq!(
            store.get_canonical_block_hash(TARGET).await.expect("read"),
            Some(target.hash())
        );
        drop(blockchain);
        assert_eq!(
            close_and_list_replayed(store, dir.path(), &blocks).await,
            (1..FIRST_POS).collect::<Vec<_>>()
        );
    }
}

/// A node that recorded as the first proof-of-stake block one read off a branch replaced
/// since, and stopped before it, SHALL record the chain's own once it restarts with era1 files
/// that hold the recorded block and end proof-of-work. Though trusted roots vouch for the
/// files and the first reply of headers does not reach them, they SHALL wait for the headers
/// above them, and the sync SHALL then reach its head with no block before the new one kept
/// for good.
#[tokio::test(flavor = "multi_thread")]
async fn era1_postmerge_replaces_a_recorded_block_the_files_disprove() {
    /// The first proof-of-stake block of the replaced branch.
    const REPLACED: u64 = 100;
    /// The head the node stopped at, below it.
    const STOP: u64 = 50;
    /// The last block of the files.
    const FILES_END: u64 = 150;
    /// A sync head farther above the files than one reply of headers reaches.
    const TARGET: u64 = FILES_END + BLOCK_HEADER_LIMIT + 32;
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _control_archive, blocks) = control_node(control_dir.path(), TARGET).await;
    let files = tempfile::tempdir().expect("temp dir");
    let roots = write_history(files.path(), &control, &blocks[..=FILES_END as usize]).await;
    let peer = ServingNode::start(
        genesis(sender_address(&sender_key())),
        &blocks[FILES_END as usize + 1..],
    )
    .await;

    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_awaiting_node(dir.path(), ArchiveMode::Plain, None).await;
    store
        .resolve_post_merge_retention(REPLACED)
        .await
        .expect("record");
    full_sync(&store, &blocks[1..=STOP as usize]).await;
    store.shutdown().await.expect("shutdown");
    drop((store, archive));

    let (store, _archive) = open_node(dir.path(), ArchiveMode::Plain, None).await;
    assert_eq!(
        store.recorded_chain_history().expect("record"),
        Some(RecordedChainHistory::PostMerge {
            first_pos_block: REPLACED
        })
    );
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    recover_head_state(&store, &blockchain, &Options::default())
        .await
        .expect("recovered");
    assert_eq!(store.get_latest_block_number().expect("head"), STOP);
    let setup = SyncSetup {
        accumulators: Some(&roots),
        batch_size: Some(BATCH as u64),
        peer: Some(&peer),
        ..Default::default()
    };
    let target = &blocks[TARGET as usize];
    let sync = FullSync::start_with(&store, &blockchain, files.path(), target.hash(), setup).await;
    let reads = sync.reads.clone();
    let recorded_at_first_read = sync.recorded_at_first_read.clone();
    assert_eq!(sync.finish().await, Vec::<String>::new());
    assert_eq!(*recorded_at_first_read.lock().expect("record"), RESOLVED);
    reads.assert_cover(STOP + 1, FILES_END);
    assert_eq!(store.recorded_chain_history().expect("record"), RESOLVED);
    assert_eq!(store.get_latest_block_number().expect("head"), TARGET);
    assert_eq!(
        store.get_canonical_block_hash(TARGET).await.expect("read"),
        Some(target.hash())
    );
    for block in &blocks[FIRST_POS as usize..] {
        assert_kept_whole(&store, block).await;
    }
    drop(blockchain);
    let pruned = store
        .fullsync_replay_pruned_through()
        .expect("pruned")
        .unwrap_or(0);
    assert!(
        pruned < FIRST_POS,
        "pruned frontier {pruned} must stay below FIRST_POS {FIRST_POS}"
    );
    assert_eq!(
        close_and_list_replayed(store, dir.path(), &blocks).await,
        (pruned + 1..FIRST_POS).collect::<Vec<_>>()
    );
}

/// A sparse archive built from era1 files and peers by a node that keeps no payload before the
/// first proof-of-stake block SHALL pass `ethrex archive verify --state-only` over every block
/// down to genesis without the files: each account and slot checked is proven against its
/// block's state root. The whole verification SHALL fail on exactly the blocks whose payloads
/// are gone, which RPC reports as pruned, and every other payload SHALL still be served.
#[tokio::test(flavor = "multi_thread")]
async fn era1_postmerge_sparse_state_only_verification() {
    const STRIDE: u64 = 64;
    let genesis = genesis(sender_address(&sender_key()));
    let control_dir = tempfile::tempdir().expect("temp dir");
    let (control, _control_archive, blocks) = control_node(control_dir.path(), HEAD).await;
    let files = tempfile::tempdir().expect("temp dir");
    let roots = write_history(files.path(), &control, &blocks[..FIRST_POS as usize]).await;
    let peer = ServingNode::start(
        genesis.clone(),
        &blocks[FIRST_POS as usize..=SYNCED as usize],
    )
    .await;

    let dir = tempfile::tempdir().expect("temp dir");
    let (mode, stride) = (ArchiveMode::Sparse, Some(STRIDE));
    let (store, archive) = new_awaiting_node(dir.path(), mode, stride).await;
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let sync = FullSync::start_with(
        &store,
        &blockchain,
        files.path(),
        blocks[SYNCED as usize].hash(),
        SyncSetup {
            accumulators: Some(&roots),
            peer: Some(&peer),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(sync.finish().await, Vec::<String>::new());
    follow_chain(&store, &blocks[SYNCED as usize + 1..]).await;
    assert_only_post_merge_payloads(&store, &blocks).await;
    store.shutdown().await.expect("shutdown");
    drop((blockchain, store, archive, files));

    // The command finds the database in a directory named after the network's chain.
    let network = dir.path().join("genesis.json");
    std::fs::write(&network, serde_json::to_vec(&genesis).expect("encode")).expect("write");
    let database = dir.path().join(format!("chain-{CHAIN_ID}"));
    std::os::unix::fs::symlink(dir.path().join("db"), database).expect("link");
    let archive_dir = dir.path().join("archive");
    let path = |path: &Path| path.to_str().expect("unicode").to_string();
    let command = ArchiveCommand::parse_from([
        "archive".to_string(),
        "verify".to_string(),
        "--state-only".to_string(),
        "--sample=0".to_string(),
        format!("--network={}", path(&network)),
        format!("--datadir={}", path(dir.path())),
        format!("--archive.datadir={}", path(&archive_dir)),
        "--log.level=error".to_string(),
    ]);
    command.run().await.expect("every block's state verifies");

    let (store, archive) = open_node(dir.path(), mode, stride).await;
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(edge > FIRST_POS);
    assert_eq!(archive.oldest_archived_block().expect("bounds"), Some(0));
    let options = VerifyOptions {
        from: 0,
        to: edge,
        sample: 0,
        full_trie: false,
    };
    let report = verify_archive_state(&store, &archive, &options)
        .await
        .expect("verify");
    assert!(report.is_ok(), "{:?}", report.failures);
    assert_eq!(report.blocks, (0..=edge).collect::<Vec<_>>());
    assert_eq!(report.payload_checks_skipped, edge + 1);
    assert_eq!(report.proofs_skipped, 0);
    assert!(report.proofs_checked > 10 * edge, "{report:?}");
    assert_eq!(report.proofs_checked, report.accounts_read);
    assert!(report.slot_proofs_checked > 5 * edge, "{report:?}");
    assert_eq!(report.slot_proofs_checked, report.slots_read);
    let report = verify_archive(&store, &options).await.expect("verify");
    assert_eq!(
        report.failures,
        (1..FIRST_POS)
            .map(|number| (number, "no body".to_string()))
            .collect::<Vec<_>>()
    );

    let (context, control) = (
        context_without_p2p(store.clone()),
        context_without_p2p(control.clone()),
    );
    for number in [1, 9, FIRST_POS - 1] {
        for request in payload_requests(&blocks[number as usize].header) {
            let response = rpc_response(&context, &request).await;
            assert_eq!(response["error"]["code"], 4444, "{request}: {response}");
        }
    }
    for number in [0, FIRST_POS, FIRST_POS + 1, SYNCED] {
        for request in payload_requests(&blocks[number as usize].header) {
            assert_eq!(
                normalized(&request, rpc_response(&context, &request).await),
                normalized(&request, rpc_response(&control, &request).await),
                "{request}"
            );
        }
    }
    store.shutdown().await.expect("shutdown");
}
