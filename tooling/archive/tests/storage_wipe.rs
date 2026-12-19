//! A self-destructed contract re-created at the same address must not read the slots of its
//! first incarnation: not live, not from the archive, not through a proof.
//!
//! Runs on a chain without Cancun, where `SELFDESTRUCT` still destroys a contract created
//! in an earlier block, through the payload builder and the block execution pipeline.

mod common;

use bytes::Bytes;
use common::{
    extend_chain, new_node, rpc_response, rpc_result, sender_address, sender_key, sign,
    verify_account_proof,
};
use ethrex_archive::ArchiveMode;
use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Address, H160, H256, U256,
    types::{BlockHeader, EIP1559Transaction, Genesis, GenesisAccount, TxKind},
    utils::keccak,
};
use ethrex_rpc::test_utils::context_without_p2p;
use ethrex_storage::{Store, store::AccountProof};
use serde_json::{Value, json};

/// CREATE2s its calldata as init code with salt 0, reverting if the creation fails.
const FACTORY: Address = H160([0xfa; 20]);
const FACTORY_CODE: [u8; 24] = [
    0x36, 0x60, 0x00, 0x60, 0x00, 0x37, 0x60, 0x00, 0x36, 0x60, 0x00, 0x60, 0x00, 0xf5, 0x60, 22,
    0x57, 0x60, 0x00, 0x60, 0x00, 0xfd, 0x5b, 0x00,
];
/// The init code writes slot 1 while this account holds nothing, slot 2 once it is funded, so
/// one init code (hence one CREATE2 address) gives two incarnations with different storage.
const MODE: Address = H160([0x0d; 20]);
/// Receives the self-destructed balance.
const BENEFICIARY: Address = H160([0xbe; 20]);

/// Runtime: empty calldata self-destructs to `BENEFICIARY`; otherwise returns
/// `SLOAD(calldata[0..32])`.
fn runtime() -> Vec<u8> {
    let mut code = vec![
        0x36, 0x15, 0x60, 0x11, 0x57, // CALLDATASIZE ISZERO PUSH1 0x11 JUMPI
        0x60, 0x00, 0x35, 0x54, // PUSH1 0 CALLDATALOAD SLOAD
        0x60, 0x00, 0x52, // PUSH1 0 MSTORE
        0x60, 0x20, 0x60, 0x00, 0xf3, // PUSH1 32 PUSH1 0 RETURN
        0x5b, 0x73, // JUMPDEST PUSH20
    ];
    code.extend_from_slice(BENEFICIARY.as_bytes());
    code.push(0xff); // SELFDESTRUCT
    code
}

/// Init code: `SSTORE(1, 100)` while `MODE` holds nothing, `SSTORE(2, 200)` once it does,
/// then deploys `runtime()`.
fn init_code() -> Bytes {
    let runtime = runtime();
    let mut code = vec![0x73];
    code.extend_from_slice(MODE.as_bytes());
    code.extend_from_slice(&[
        0x31, 0x60, 0x21, 0x57, // BALANCE PUSH1 0x21 JUMPI
        0x60, 0x64, 0x60, 0x01, 0x55, // SSTORE(1, 100)
        0x60, 0x27, 0x56, // PUSH1 0x27 JUMP
        0x5b, 0x60, 0xc8, 0x60, 0x02, 0x55, // JUMPDEST SSTORE(2, 200)
        0x5b, // JUMPDEST
        0x60,
    ]);
    let runtime_len = runtime.len() as u8;
    code.extend_from_slice(&[
        runtime_len,
        0x60,
        0x34,
        0x60,
        0x00,
        0x39, // CODECOPY(0, 0x34, len)
        0x60,
        runtime_len,
        0x60,
        0x00,
        0xf3, // RETURN(0, len)
    ]);
    assert_eq!(code.len(), 0x34, "runtime offset");
    code.extend_from_slice(&runtime);
    Bytes::from(code)
}

/// The address CREATE2 gives `init_code()` from `FACTORY` with salt 0.
fn contract_address() -> Address {
    let mut preimage = vec![0xff];
    preimage.extend_from_slice(FACTORY.as_bytes());
    preimage.extend_from_slice(&[0u8; 32]);
    preimage.extend_from_slice(keccak(init_code()).as_bytes());
    Address::from_slice(&keccak(&preimage).as_bytes()[12..])
}

/// The execution-apis genesis without Cancun and later forks, with the sender funded and
/// the factory deployed.
fn genesis(sender: Address) -> Genesis {
    let mut genesis = common::load_genesis();
    genesis.config.cancun_time = None;
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis.config.blob_schedule = Default::default();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10).pow(U256::from(20)),
            code: Bytes::new(),
            storage: Default::default(),
            nonce: 0,
        },
    );
    genesis.alloc.insert(
        FACTORY,
        GenesisAccount {
            balance: U256::zero(),
            code: Bytes::from(FACTORY_CODE.to_vec()),
            storage: Default::default(),
            nonce: 1,
        },
    );
    genesis
}

/// The transactions of block `n`: deploy (1), self-destruct (2), fund `MODE` (3), deploy
/// again (4), an unrelated transfer so the state moves on (5).
fn transactions_for(n: u64) -> Vec<(TxKind, u64, Bytes)> {
    match n {
        1 | 4 => vec![(TxKind::Call(FACTORY), 0, init_code())],
        2 => vec![(TxKind::Call(contract_address()), 0, Bytes::new())],
        3 => vec![(TxKind::Call(MODE), 1, Bytes::new())],
        5 => vec![(TxKind::Call(BENEFICIARY), 1, Bytes::new())],
        _ => Vec::new(),
    }
}

/// Head of the chain: a forkchoice update at this height commits every state-changing block
/// above, so blocks 1 to 4 are archived and below the disk edge.
const HEAD: u64 = 140;

fn slot(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

async fn build(mode: ArchiveMode) -> (tempfile::TempDir, Store, Vec<BlockHeader>) {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, _archive) = new_node(dir.path(), mode, genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());

    let mut headers = vec![store.get_block_header(0).expect("read").expect("genesis")];
    let mut nonce = 0;
    for n in 1..=HEAD {
        for (to, value, data) in transactions_for(n) {
            let tx = sign(
                EIP1559Transaction {
                    chain_id,
                    nonce,
                    max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                    max_fee_per_gas: U256::from(10_000_000_000u64),
                    gas_limit: 300_000,
                    to,
                    value: U256::from(value),
                    data,
                    ..Default::default()
                },
                &key,
            );
            nonce += 1;
            blockchain
                .add_transaction_to_pool(tx)
                .await
                .expect("transaction enters the pool");
        }
        let parent = headers.last().expect("non-empty").clone();
        let block = extend_chain(&store, &blockchain, &parent, n, 12)
            .pop()
            .expect("block built");
        assert_eq!(
            block.body.transactions.len(),
            transactions_for(n).len(),
            "block {n} carries its transactions"
        );
        store
            .forkchoice_update(vec![], n, block.hash(), None, None)
            .await
            .expect("forkchoice update");
        store.wait_for_persistence_idle().await.expect("flush");
        headers.push(block.header);
    }
    (dir, store, headers)
}

fn word(value: u64) -> Value {
    json!(format!("{value:#066x}"))
}

/// What every way of reading the contract's two slots must answer at each block.
fn expected(n: u64) -> Option<(u64, u64)> {
    match n {
        1 => Some((100, 0)),
        2 | 3 => None,
        _ => Some((0, 200)),
    }
}

async fn check(mode: ArchiveMode) {
    let (_dir, store, headers) = build(mode).await;
    let context = context_without_p2p(store.clone());
    let contract = contract_address();
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(edge >= 5, "blocks 1 to 4 must be archived, edge {edge}");

    for n in 1..=6u64 {
        let header = &headers[n as usize];
        let block = json!(format!("{n:#x}"));
        let (slot1, slot2) = expected(n).unwrap_or((0, 0));
        let context_n = format!("block {n} ({mode})");

        // Direct reads, live or archived.
        let view = store
            .state_view_at(n, header.state_root)
            .expect("open")
            .unwrap_or_else(|| panic!("{context_n}: state readable"));
        assert_eq!(view.is_historical(), n < edge, "{context_n}");
        assert_eq!(
            view.account_state(contract).expect("read").is_some(),
            expected(n).is_some(),
            "{context_n}: the contract exists"
        );
        let read = |key| {
            view.storage_at(contract, slot(key))
                .expect("read")
                .unwrap_or_default()
        };
        assert_eq!(read(1), U256::from(slot1), "{context_n}: slot 1");
        assert_eq!(read(2), U256::from(slot2), "{context_n}: slot 2");
        drop(view);

        // JSON-RPC: storage and an `eth_call` that runs SLOAD in the contract.
        for (key, value) in [(1, slot1), (2, slot2)] {
            let answer = rpc_result(
                &context,
                &json!(["eth_getStorageAt", [contract, slot(key), block]]),
            )
            .await;
            assert_eq!(
                answer,
                word(value),
                "{context_n}: eth_getStorageAt slot {key}"
            );
            if expected(n).is_some() {
                let call = json!({"to": contract, "data": format!("{:#066x}", key)});
                let answer = rpc_result(&context, &json!(["eth_call", [call, block]])).await;
                assert_eq!(
                    answer,
                    word(value),
                    "{context_n}: eth_call reads slot {key}"
                );
            }
        }

        // Proofs: verified node by node against the block's state root.
        let request = json!(["eth_getProof", [contract, [slot(1), slot(2)], block]]);
        if mode == ArchiveMode::Plain && n < edge {
            let response = rpc_response(&context, &request).await;
            let message = response["error"]["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("archive keeps no trie nodes"),
                "{context_n}: plain archives cannot prove: {response}"
            );
            continue;
        }
        let proof = store
            .get_account_proof_at(n, header.state_root, contract, &[slot(1), slot(2)])
            .await
            .expect("proof")
            .unwrap_or_else(|| panic!("{context_n}: proof available"));
        let (account, values) = verify_account_proof(header.state_root, contract, &proof);
        assert_eq!(account.is_some(), expected(n).is_some(), "{context_n}");
        assert_eq!(
            values,
            vec![U256::from(slot1), U256::from(slot2)],
            "{context_n}: proven slots"
        );
        let answer = rpc_result(&context, &request).await;
        assert_proof_json(&answer, &proof, &context_n);
    }
}

/// The JSON-RPC proof reports the values the proof nodes prove.
fn assert_proof_json(answer: &Value, proof: &AccountProof, context: &str) {
    for (index, slot_proof) in proof.storage_proof.iter().enumerate() {
        assert_eq!(
            answer["storageProof"][index]["value"],
            json!(format!("{:#x}", slot_proof.value)),
            "{context}: eth_getProof value of slot {:#x}",
            slot_proof.key
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn recreated_contract_has_no_old_slots_full_mode() {
    check(ArchiveMode::Full).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn recreated_contract_has_no_old_slots_plain_mode() {
    check(ArchiveMode::Plain).await;
}
