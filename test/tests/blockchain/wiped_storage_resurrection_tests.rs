//! A contract destroyed by SELFDESTRUCT before Cancun and deployed again at the same
//! address by CREATE2 starts from empty storage. A slot its first incarnation set and the
//! second never wrote must read zero.
//!
//! The storage wipe used to leave the dropped slots in the flat key-value tables and in the
//! layer cache, which execution reads by key without walking the storage trie. Once the
//! account's storage trie was non-empty again, SLOAD of such a slot returned the old value,
//! so the importing node computed a different post-state and rejected a valid block.
//!
//! Every block is built by ethrex's builder on a store whose flat tables were never
//! generated, so all its reads walk the trie: its state roots are the reference. The blocks
//! are then imported on a store whose flat tables are complete, as on a synced node, and
//! each is committed to disk once it is canonical, so the slot read after the redeploy
//! reaches the flat table instead of a wipe the layer cache still holds.

use std::{fs::File, io::BufReader, path::PathBuf, time::Duration};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER,
        Genesis, GenesisAccount, Transaction, TxKind,
    },
};
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_levm::utils::calculate_create2_address;
use ethrex_storage::{EngineType, Store};
use secp256k1::SecretKey;

const MAX_FEE_PER_GAS: u64 = 10_000_000_000;
const TX_GAS_LIMIT: u64 = 300_000;

/// CREATE2s the calldata as init code with salt 0, and reverts when the creation failed.
const FACTORY: Address = H160([
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0xfa, 0xc7,
]);
const FACTORY_CODE: [u8; 24] = [
    0x36, 0x60, 0x00, 0x60, 0x00, 0x37, 0x60, 0x00, 0x36, 0x60, 0x00, 0x60, 0x00, 0xf5, 0x60, 22,
    0x57, 0x60, 0x00, 0x60, 0x00, 0xfd, 0x5b, 0x00,
];
/// The init code branches on this account's balance, so one init code (one CREATE2
/// address) deploys the first incarnation and, once this account is funded, the second.
const MODE: Address = H160([0x0d; 20]);

/// Runtime: with no calldata `SELFDESTRUCT(CALLER)`; with calldata `SSTORE(3, SLOAD(1))`.
const RUNTIME: [u8; 14] = [
    0x36, 0x60, 0x06, 0x57, 0x33, 0xff, 0x5b, 0x60, 0x01, 0x54, 0x60, 0x03, 0x55, 0x00,
];

/// Init code: the first incarnation sets slot 1 to 7 and slot 2 to 8; the second, once
/// `MODE` is funded, sets only slot 2, to 9. Both deploy [`RUNTIME`].
fn init_code() -> Bytes {
    let mut code = vec![0x73];
    code.extend_from_slice(MODE.as_bytes());
    code.extend_from_slice(&[0x31, 0x60, 38, 0x57]); // BALANCE, JUMPI to 38
    code.extend_from_slice(&[0x60, 0x07, 0x60, 0x01, 0x55]); // SSTORE(1, 7)
    code.extend_from_slice(&[0x60, 0x08, 0x60, 0x02, 0x55]); // SSTORE(2, 8)
    code.extend_from_slice(&[0x60, 44, 0x56]); // JUMP to 44
    assert_eq!(code.len(), 38);
    code.push(0x5b);
    code.extend_from_slice(&[0x60, 0x09, 0x60, 0x02, 0x55]); // SSTORE(2, 9)
    assert_eq!(code.len(), 44);
    code.push(0x5b);
    code.push(0x6d); // PUSH14 runtime
    code.extend_from_slice(&RUNTIME);
    code.extend_from_slice(&[0x60, 0x00, 0x52]); // MSTORE(0, runtime)
    code.extend_from_slice(&[0x60, 14, 0x60, 18, 0xf3]); // RETURN(18, 14)
    Bytes::from(code)
}

fn contract() -> Address {
    calculate_create2_address(FACTORY, &init_code(), U256::zero()).expect("create2 address")
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn sender_key(index: usize) -> SecretKey {
    let mut bytes = [0u8; 32];
    bytes[24..].copy_from_slice(&(index as u64 + 1).to_be_bytes());
    SecretKey::from_slice(&bytes).expect("small scalars are valid secret keys")
}

/// A Shanghai store, where SELFDESTRUCT still removes any contract: the factory in the
/// genesis, and `senders` funded. With `flat_tables`, its flat key-value tables are
/// generated and trusted for storage reads before it returns, and it commits every block
/// as soon as a forkchoice update makes it canonical.
async fn setup_store(senders: &[Address], flat_tables: bool) -> Store {
    let file =
        File::open(workspace_root().join("fixtures/genesis/l1.json")).expect("open l1 genesis");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse l1 genesis");
    genesis.config.cancun_time = None;
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis.config.bpo1_time = None;
    genesis.config.bpo2_time = None;
    genesis.config.bpo3_time = None;
    genesis.config.bpo4_time = None;
    genesis.config.bpo5_time = None;
    genesis.config.amsterdam_time = None;
    genesis.alloc.insert(
        FACTORY,
        GenesisAccount {
            code: Bytes::copy_from_slice(&FACTORY_CODE),
            storage: Default::default(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    for sender in senders {
        genesis.alloc.insert(
            *sender,
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10u64).pow(U256::from(18u64)),
                nonce: 0,
            },
        );
    }
    let mut store = Store::new("store.db", EngineType::InMemory).expect("in-memory store");
    store.add_initial_state(genesis).await.expect("genesis");
    if flat_tables {
        store
            .set_commit_threshold_for_test(0)
            .expect("commit threshold");
        store.generate_flatkeyvalue().expect("start flat tables");
        let mut waited = Duration::ZERO;
        while !store.flatkeyvalue_fully_generated().expect("flat tables")
            || !store.storage_flat_reads_wipe_safe()
        {
            assert!(
                waited < Duration::from_secs(30),
                "flat tables never finished"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
            waited += Duration::from_millis(10);
        }
    }
    store
}

#[derive(Clone)]
enum Step {
    /// Funds `MODE`, switching the init code to the second incarnation.
    FlipMode,
    /// Has the factory CREATE2 the contract.
    Create,
    /// Calls the contract with no data: it self-destructs.
    Destroy,
    /// Calls the contract with data: it copies slot 1 to slot 3.
    CopySlot,
}

async fn transaction(chain_id: u64, signer: &Signer, step: &Step) -> Transaction {
    let (to, value, data) = match step {
        Step::FlipMode => (TxKind::Call(MODE), U256::one(), Bytes::new()),
        Step::Create => (TxKind::Call(FACTORY), U256::zero(), init_code()),
        Step::Destroy => (TxKind::Call(contract()), U256::zero(), Bytes::new()),
        Step::CopySlot => (
            TxKind::Call(contract()),
            U256::zero(),
            Bytes::from_static(&[1]),
        ),
    };
    let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id,
        nonce: 0,
        max_priority_fee_per_gas: U256::from(0u64),
        max_fee_per_gas: U256::from(MAX_FEE_PER_GAS),
        gas_limit: TX_GAS_LIMIT,
        to,
        value,
        data,
        ..Default::default()
    });
    tx.sign_inplace(signer).await.unwrap();
    tx
}

async fn build_block(
    store: &Store,
    parent: &BlockHeader,
    signers: &[Signer],
    steps: &[Step],
) -> Block {
    let chain_id = store.get_chain_config().chain_id;
    let mut txs = Vec::with_capacity(steps.len());
    for (signer, step) in signers.iter().zip(steps) {
        txs.push(transaction(chain_id, signer, step).await);
    }
    let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: None,
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    let result = blockchain
        .build_payload_with_transactions(payload, txs)
        .expect("the block builds");
    assert_eq!(
        result.payload.body.transactions.len(),
        steps.len(),
        "every transaction is included"
    );
    result.payload
}

/// Builds `blocks` on a store that reads through the trie, checks the contract's slots
/// there, and imports the blocks on a store with complete flat tables. With `restart`,
/// every block is imported by a new `Blockchain`, as after a restart, so no state cache
/// carried in memory from the parent block can answer for the store.
async fn build_and_import(
    blocks: &[Vec<Step>],
    pipeline: bool,
    restart: bool,
) -> Result<(), String> {
    let total: usize = blocks.iter().map(Vec::len).sum();
    let signers: Vec<Signer> = (0..total)
        .map(|i| LocalSigner::new(sender_key(i)).into())
        .collect();
    let senders: Vec<Address> = signers.iter().map(Signer::address).collect();

    let build_store = setup_store(&senders, false).await;
    let builder = Blockchain::new(build_store.clone(), BlockchainOptions::default());
    let mut parent = build_store.get_block_header(0).unwrap().unwrap();
    let mut built = Vec::with_capacity(blocks.len());
    let mut next_signer = 0;
    for steps in blocks {
        let block_signers = &signers[next_signer..next_signer + steps.len()];
        next_signer += steps.len();
        let block = build_block(&build_store, &parent, block_signers, steps).await;
        builder
            .add_block(block.clone())
            .expect("the builder's own block imports on its store");
        parent = block.header.clone();
        built.push(block);
    }
    // The reference: the second incarnation never wrote slot 1, so slot 3 stays zero.
    let head = parent.state_root;
    for (slot, expected) in [(1u64, 0u64), (2, 9), (3, 0)] {
        let value = build_store
            .get_storage_at_root(head, contract(), H256::from_low_u64_be(slot))
            .unwrap()
            .unwrap_or_default();
        assert_eq!(value, U256::from(expected), "reference slot {slot}");
    }

    let import_store = setup_store(&senders, true).await;
    let new_blockchain = || {
        Blockchain::new(
            import_store.clone(),
            BlockchainOptions {
                bal_parallel_exec_enabled: false,
                ..Default::default()
            },
        )
    };
    let mut blockchain = new_blockchain();
    for block in built {
        let number = block.header.number;
        let block_header = block.header.clone();
        if restart {
            blockchain = new_blockchain();
        }
        let result = if pipeline {
            blockchain.add_block_pipeline(block, None)
        } else {
            blockchain.add_block(block)
        };
        result.map_err(|e| format!("block {number}: {e:?}"))?;
        commit(&import_store, &block_header).await;
    }
    for (slot, expected) in [(1u64, 0u64), (2, 9), (3, 0)] {
        let value = import_store
            .get_storage_at_root(head, contract(), H256::from_low_u64_be(slot))
            .unwrap()
            .unwrap_or_default();
        assert_eq!(value, U256::from(expected), "imported slot {slot}");
    }
    Ok(())
}

/// Makes `header` the canonical head and waits until its state is on disk, so the next
/// block reads it through the flat tables rather than the layer cache.
async fn commit(store: &Store, header: &BlockHeader) {
    store
        .forkchoice_update(vec![], header.number, header.hash(), None, None)
        .await
        .expect("forkchoice update");
    store
        .wait_for_persistence_idle()
        .await
        .expect("persist worker");
    assert_eq!(
        store.disk_state_root_for_test().expect("disk root"),
        header.state_root,
        "block {} is committed",
        header.number
    );
    assert!(
        store.flatkeyvalue_reads_complete_for_test(),
        "the flat tables stay trusted after block {}",
        header.number
    );
}

/// Destroyed in one block, deployed again in the next, its old slot read in the third.
#[tokio::test]
async fn contract_redeployed_in_a_later_block_reads_no_old_slot() {
    for (pipeline, restart) in [(true, false), (true, true), (false, false), (false, true)] {
        build_and_import(
            &[
                vec![Step::Create],
                vec![Step::Destroy],
                vec![Step::FlipMode, Step::Create],
                vec![Step::CopySlot],
            ],
            pipeline,
            restart,
        )
        .await
        .unwrap_or_else(|e| {
            panic!("a valid chain must import (pipeline: {pipeline}, restart: {restart}): {e}")
        });
    }
}

/// Destroyed and deployed again in one block, its old slot read in the next.
#[tokio::test]
async fn contract_redeployed_in_the_same_block_reads_no_old_slot() {
    for (pipeline, restart) in [(true, false), (true, true), (false, false), (false, true)] {
        build_and_import(
            &[
                vec![Step::Create],
                vec![Step::Destroy, Step::FlipMode, Step::Create],
                vec![Step::CopySlot],
            ],
            pipeline,
            restart,
        )
        .await
        .unwrap_or_else(|e| {
            panic!("a valid chain must import (pipeline: {pipeline}, restart: {restart}): {e}")
        });
    }
}
