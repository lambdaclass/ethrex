//! Hegota activates EIP-8483 (post-quantum registration requests) and not EIP-8141 (frame
//! transactions).
//!
//! The registration requests queued in the predeploys leave a Hegota block as requests of
//! type 0x05 and 0x06, whether the block is built or imported, and a block without code at
//! either predeploy is invalid. A frame transaction is in no block: the builder drops it and
//! every import path rejects a block that carries one. No block installs the EIP-8141 expiry
//! verifier.

use std::sync::Arc;

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    error::{ChainError, MempoolError},
    payload::{BuildPayloadArgs, PayloadBuildResult, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        APPROVE_EXECUTION_AND_PAYMENT, Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL,
        EIP1559Transaction, ELASTICITY_MULTIPLIER, Fork, Frame, FrameMode, FrameTransaction,
        Genesis, GenesisAccount, MempoolTransaction, Transaction, TxKind,
        block_access_list::BlockAccessList, compute_transactions_root, requests::EncodedRequests,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_storage::{EngineType, Store};
use ethrex_vm::system_contracts::{
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS, EXPIRY_VERIFIER_PREDEPLOY,
    HEGOTA_REQUEST_PREDEPLOYS, VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
};
use secp256k1::SecretKey;

const HEGOTA_GENESIS: &str = include_str!("../../../fixtures/genesis/l1-hegota.json");
const PROOFS_OF_POSSESSION: &str =
    include_str!("../../../fixtures/eip8483/leanxmss_pop_chain_1.json");

/// The chain id the proofs of possession sign.
const CHAIN_ID: u64 = 1;
const GAS_LIMIT: u64 = 60_000_000;
const SLOT_SECONDS: u64 = 12;
const MAX_FEE_PER_GAS: u64 = 10_000_000_000;
/// The sender of the frame transactions, whose code approves them: `APPROVE(scope = 3)`.
const FRAME_SENDER: Address = H160([0xf8; 20]);
const APPROVE_BOTH_CODE: [u8; 8] = [0x60, 0x03, 0x60, 0x00, 0x60, 0x00, 0xaa, 0x00];

fn signer() -> Signer {
    LocalSigner::new(SecretKey::from_slice(&[7; 32]).unwrap()).into()
}

/// The Hegota genesis on chain 1, with a funded sender and a frame transaction sender.
fn genesis() -> Genesis {
    let mut genesis: Genesis = serde_json::from_str(HEGOTA_GENESIS).expect("parse the genesis");
    assert_eq!(genesis.config.fork(genesis.timestamp), Fork::Hegota);
    genesis.config.chain_id = CHAIN_ID;
    genesis.gas_limit = GAS_LIMIT;
    let ether = U256::from(10u64).pow(U256::from(18u64));
    for (address, code) in [
        (signer().address(), Bytes::new()),
        (FRAME_SENDER, Bytes::from_static(&APPROVE_BOTH_CODE)),
    ] {
        genesis.alloc.insert(
            address,
            GenesisAccount {
                code,
                storage: Default::default(),
                balance: ether,
                nonce: 0,
            },
        );
    }
    genesis
}

async fn store_with(genesis: Genesis) -> Store {
    let mut store = Store::new("store.db", EngineType::InMemory).expect("in-memory store");
    store.add_initial_state(genesis).await.expect("genesis");
    store
}

fn genesis_header(store: &Store) -> BlockHeader {
    store.get_block_header(0).unwrap().unwrap()
}

/// The template of the block after `parent`.
fn template(store: &Store, parent: &BlockHeader) -> Block {
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + SLOT_SECONDS,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(parent.number + 1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    create_payload(&args, store, Bytes::new()).unwrap()
}

fn build(
    store: &Store,
    parent: &BlockHeader,
    transactions: Vec<Transaction>,
) -> Result<PayloadBuildResult, ChainError> {
    Blockchain::new(store.clone(), BlockchainOptions::default())
        .build_payload_with_transactions(template(store, parent), transactions)
}

#[derive(Clone, Copy, Debug)]
enum ImportPath {
    Sequential,
    Pipeline,
    Parallel,
}

const IMPORT_PATHS: [ImportPath; 3] = [
    ImportPath::Sequential,
    ImportPath::Pipeline,
    ImportPath::Parallel,
];

fn import(
    store: &Store,
    block: Block,
    bal: &BlockAccessList,
    path: ImportPath,
) -> Result<(), ChainError> {
    let blockchain = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            bal_parallel_exec_enabled: matches!(path, ImportPath::Parallel),
            ..Default::default()
        },
    );
    match path {
        ImportPath::Sequential => blockchain.add_block(block),
        ImportPath::Pipeline => blockchain.add_block_pipeline(block, None).map(|_| ()),
        ImportPath::Parallel => blockchain
            .add_block_pipeline_bal(block, Some(Arc::new(bal.clone())))
            .map(|_| ()),
    }
}

fn block_access_list(built: &PayloadBuildResult) -> &BlockAccessList {
    built
        .block_access_list
        .as_ref()
        .expect("a Hegota block has a block access list")
}

/// The data of the requests of `request_type`, `None` if the block has no such entry.
fn requests_of(requests: &[EncodedRequests], request_type: u8) -> Option<&[u8]> {
    requests
        .iter()
        .find_map(|request| request.0.strip_prefix(&[request_type]))
}

// ==================== EIP-8483 ====================

/// A validator and a builder registration with valid proofs of possession, and the records
/// they are dequeued as.
struct Registrations {
    transactions: Vec<Transaction>,
    validator_record: Vec<u8>,
    builder_record: Vec<u8>,
}

async fn registrations() -> Registrations {
    let vectors: serde_json::Value = serde_json::from_str(PROOFS_OF_POSSESSION).unwrap();
    let field = |role: &str, name: &str| {
        let hex = vectors[role][0][name].as_str().expect("a string");
        hex::decode(hex.trim_start_matches("0x")).expect("valid hex")
    };
    // Big-endian in calldata, little-endian in the record.
    let sweep_threshold = 0x1234_u16;
    let validator_pq_data = [field("validatorProofs", "xmssPubkey"), vec![0xa5; 40]].concat();
    let validator = [
        &field("validatorProofs", "blsPubkey")[..],
        &validator_pq_data,
        &sweep_threshold.to_be_bytes(),
        &field("validatorProofs", "signature"),
    ]
    .concat();
    let builder = [
        field("builderProofs", "blsPubkey"),
        field("builderProofs", "xmssPubkey"),
        field("builderProofs", "signature"),
    ]
    .concat();

    let signer = signer();
    let mut transactions = Vec::new();
    for (nonce, (predeploy, data)) in [
        (
            VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
            validator,
        ),
        (BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS, builder),
    ]
    .into_iter()
    .enumerate()
    {
        let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: CHAIN_ID,
            nonce: nonce as u64,
            max_priority_fee_per_gas: U256::from(1u64),
            max_fee_per_gas: U256::from(MAX_FEE_PER_GAS),
            gas_limit: 10_000_000,
            to: TxKind::Call(predeploy.address),
            data: Bytes::from(data),
            ..Default::default()
        });
        tx.sign_inplace(&signer).await.unwrap();
        transactions.push(tx);
    }
    let source = signer.address();
    Registrations {
        transactions,
        validator_record: [
            source.as_bytes(),
            &field("validatorProofs", "blsPubkey"),
            &validator_pq_data,
            &sweep_threshold.to_le_bytes(),
        ]
        .concat(),
        builder_record: [
            source.as_bytes(),
            &field("builderProofs", "blsPubkey"),
            &field("builderProofs", "xmssPubkey"),
        ]
        .concat(),
    }
}

/// The builder puts the registrations a Hegota block queued in the block's requests, and
/// every import path derives the same ones: the requests hash commits to them.
#[tokio::test]
async fn a_hegota_block_carries_the_registrations_it_queued() {
    let store = store_with(genesis()).await;
    let registrations = registrations().await;
    let built = build(
        &store,
        &genesis_header(&store),
        registrations.transactions.clone(),
    )
    .expect("build");
    assert!(built.receipts.iter().all(|receipt| receipt.succeeded));
    assert_eq!(registrations.validator_record.len(), 150);
    assert_eq!(registrations.builder_record.len(), 108);
    assert_eq!(
        requests_of(&built.requests, 0x05),
        Some(&registrations.validator_record[..])
    );
    assert_eq!(
        requests_of(&built.requests, 0x06),
        Some(&registrations.builder_record[..])
    );

    for path in IMPORT_PATHS {
        let result = import(
            &store_with(genesis()).await,
            built.payload.clone(),
            block_access_list(&built),
            path,
        );
        assert!(result.is_ok(), "{path:?}: {result:?}");
    }
}

/// The predeploys take registrations before Hegota, when no block dequeues them. The first
/// Hegota block does.
#[tokio::test]
async fn the_first_hegota_block_dequeues_the_registrations_queued_before_it() {
    let genesis = || {
        let mut genesis = genesis();
        genesis.config.hegota_time = Some(genesis.timestamp + 2 * SLOT_SECONDS);
        genesis
    };
    let store = store_with(genesis()).await;
    let registrations = registrations().await;

    let amsterdam = build(
        &store,
        &genesis_header(&store),
        registrations.transactions.clone(),
    )
    .expect("build the Amsterdam block");
    let header = &amsterdam.payload.header;
    let config = store.get_chain_config();
    assert_eq!(config.fork(header.timestamp), Fork::Amsterdam);
    assert!(amsterdam.receipts.iter().all(|receipt| receipt.succeeded));
    assert_eq!(requests_of(&amsterdam.requests, 0x05), None);
    assert_eq!(requests_of(&amsterdam.requests, 0x06), None);
    import(
        &store,
        amsterdam.payload.clone(),
        block_access_list(&amsterdam),
        ImportPath::Sequential,
    )
    .expect("import the Amsterdam block");

    let hegota = build(&store, header, Vec::new()).expect("build the Hegota block");
    assert_eq!(
        config.fork(hegota.payload.header.timestamp),
        Fork::Hegota,
        "the second block activates Hegota"
    );
    assert_eq!(
        requests_of(&hegota.requests, 0x05),
        Some(&registrations.validator_record[..])
    );
    assert_eq!(
        requests_of(&hegota.requests, 0x06),
        Some(&registrations.builder_record[..])
    );

    for path in IMPORT_PATHS {
        let store = store_with(genesis()).await;
        for built in [&amsterdam, &hegota] {
            let block = built.payload.clone();
            let number = block.header.number;
            let result = import(&store, block, block_access_list(built), path);
            assert!(result.is_ok(), "{path:?}, block {number}: {result:?}");
        }
    }
}

/// A Hegota block without code at either registration predeploy can be neither built nor
/// imported. The imported block is one that is valid but for that: the same chain without
/// Hegota builds it and accepts it.
#[tokio::test]
async fn a_registration_predeploy_without_code_invalidates_the_block() {
    let no_code = |result: Result<(), ChainError>, context: &str| {
        let error = result.expect_err(context).to_string();
        assert!(
            error.contains("has no code after deployment"),
            "{context}: {error}"
        );
    };
    for predeploy in HEGOTA_REQUEST_PREDEPLOYS {
        let genesis = |hegota_time| {
            let mut genesis = genesis();
            genesis.config.hegota_time = hegota_time;
            genesis.alloc.remove(&predeploy.address).expect("allocated");
            genesis
        };
        let name = predeploy.name;
        let store = store_with(genesis(Some(0))).await;
        let result = build(&store, &genesis_header(&store), Vec::new());
        no_code(result.map(|_| ()), &format!("build without {name}"));

        let amsterdam_store = store_with(genesis(None)).await;
        let built = build(
            &amsterdam_store,
            &genesis_header(&amsterdam_store),
            Vec::new(),
        )
        .expect("an Amsterdam block calls neither predeploy");
        for path in IMPORT_PATHS {
            let (block, bal) = (&built.payload, block_access_list(&built));
            import(&store_with(genesis(None)).await, block.clone(), bal, path)
                .expect("an Amsterdam block calls neither predeploy");
            let store = store_with(genesis(Some(0))).await;
            let result = import(&store, block.clone(), bal, path);
            no_code(result, &format!("{path:?} import without {name}"));
        }
    }
}

// ==================== EIP-8141 ====================

/// A frame transaction with one VERIFY frame, in which the sender's code approves execution
/// and payment.
fn frame_transaction() -> Transaction {
    Transaction::FrameTransaction(FrameTransaction {
        chain_id: CHAIN_ID,
        nonce: 0,
        sender: FRAME_SENDER,
        frames: vec![Frame {
            mode: FrameMode::Verify as u8,
            flags: APPROVE_EXECUTION_AND_PAYMENT,
            target: Some(FRAME_SENDER),
            gas_limit: 50_000,
            value: U256::zero(),
            data: Bytes::new(),
        }],
        max_priority_fee_per_gas: 1_000_000_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        ..Default::default()
    })
}

fn assert_frame_rejection(result: Result<(), ChainError>, context: &str) {
    let error = result.expect_err(context).to_string();
    assert!(
        error.contains("Frame transactions (EIP-8141) are not supported"),
        "{context}: {error}"
    );
}

/// The builder drops a pooled frame transaction, from the block and from the pool, and goes
/// on with the others. Admission rejects frame transactions, so the test puts one in the
/// pool directly.
#[tokio::test]
async fn the_builder_drops_and_evicts_a_pooled_frame_transaction() {
    let store = store_with(genesis()).await;
    let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());
    let frame_tx = frame_transaction();
    let result = blockchain.add_transaction_to_pool(frame_tx.clone()).await;
    assert!(
        matches!(result, Err(MempoolError::FrameTxPreFork)),
        "{result:?}"
    );
    let frame_hash = frame_tx.hash(&NativeCrypto);
    blockchain
        .mempool
        .add_transaction(
            frame_hash,
            FRAME_SENDER,
            MempoolTransaction::new(frame_tx, FRAME_SENDER),
            None,
            None,
        )
        .expect("the pool itself takes it");
    // Its tip is lower, so the builder reaches the frame transaction first.
    let mut transfer = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: CHAIN_ID,
        max_priority_fee_per_gas: U256::from(1u64),
        max_fee_per_gas: U256::from(MAX_FEE_PER_GAS),
        gas_limit: 100_000,
        to: TxKind::Call(signer().address()),
        ..Default::default()
    });
    transfer.sign_inplace(&signer()).await.unwrap();
    let transfer_hash = blockchain
        .add_transaction_to_pool(transfer.clone())
        .await
        .expect("a transfer is admitted");

    let built = blockchain
        .build_payload(template(&store, &genesis_header(&store)))
        .expect("build");
    assert_eq!(built.payload.body.transactions, [transfer]);
    assert!(!blockchain.mempool.contains_tx(frame_hash).unwrap());
    assert!(blockchain.mempool.contains_tx(transfer_hash).unwrap());
}

/// A build from an explicit list fails on a frame transaction, and so does the import of a
/// block that carries one.
#[tokio::test]
async fn no_hegota_block_carries_a_frame_transaction() {
    let store = store_with(genesis()).await;
    let parent = genesis_header(&store);
    let result = build(&store, &parent, vec![frame_transaction()]);
    assert_frame_rejection(result.map(|_| ()), "explicit build");

    let built = build(&store, &parent, Vec::new()).expect("build");
    let mut block = built.payload.clone();
    block.body.transactions.push(frame_transaction());
    block.header.transactions_root =
        compute_transactions_root(&block.body.transactions, &NativeCrypto);
    block.header.hash = Default::default();
    for path in IMPORT_PATHS {
        let result = import(
            &store_with(genesis()).await,
            block.clone(),
            block_access_list(&built),
            path,
        );
        assert_frame_rejection(result, &format!("{path:?} import"));
    }
}

/// Neither the builder nor any import path installs the expiry verifier, in the first Hegota
/// block or in the next one: it is in no block access list and not in the state.
#[tokio::test]
async fn hegota_blocks_do_not_install_the_expiry_verifier() {
    let expiry_verifier = EXPIRY_VERIFIER_PREDEPLOY.address;
    let assert_absent = |store: &Store, block: &Block, context: &str| {
        let account = store
            .get_account_info_by_hash(block.hash(), expiry_verifier)
            .expect("read the state of the block");
        assert_eq!(account, None, "{context}, block {}", block.header.number);
    };

    let store = store_with(genesis()).await;
    let mut parent = genesis_header(&store);
    let mut chain = Vec::new();
    for _ in 0..2 {
        let built = build(&store, &parent, Vec::new()).expect("build");
        let bal = block_access_list(&built);
        assert!(
            bal.accounts().iter().any(|account| account.address
                == VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address),
            "the list records the system calls"
        );
        assert!(
            bal.accounts()
                .iter()
                .all(|account| account.address != expiry_verifier),
            "block {}",
            built.payload.header.number
        );
        assert!(
            built
                .account_updates
                .iter()
                .all(|update| update.address != expiry_verifier)
        );
        import(&store, built.payload.clone(), bal, ImportPath::Sequential).expect("import");
        assert_absent(&store, &built.payload, "the builder's chain");
        parent = built.payload.header.clone();
        chain.push(built);
    }

    for path in IMPORT_PATHS {
        let store = store_with(genesis()).await;
        for built in &chain {
            let result = import(
                &store,
                built.payload.clone(),
                block_access_list(built),
                path,
            );
            assert!(result.is_ok(), "{path:?}: {result:?}");
            assert_absent(&store, &built.payload, &format!("{path:?} import"));
        }
    }
}
