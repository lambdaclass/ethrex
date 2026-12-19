//! End to end from block 0 through every fork from Frontier to Paris: blocks built by
//! proof of work and then proof of stake are imported with full validation, then committed
//! past the cache edge into the archive, and every state-reading method answers at each
//! fork's blocks, genesis included, as it answered while they were live. Proofs are checked
//! node by node against each block's state root, and the answers against what each fork's
//! rules make of the chain: block and ommer rewards, the DAO drain, accounts that empty
//! calls bring into existence before EIP-161 and delete after it, contract nonces, receipts
//! with a state root before Byzantium and a status after.

mod common;

use std::{collections::BTreeMap, sync::Arc};

use bytes::Bytes;
use common::{
    full_sync::{FullSync, era1_options, regenerate_head_state, write_era1},
    new_counting_node, new_node, rpc_response, rpc_result, sender_address, sender_key, verify_path,
};
use ethrex_archive::{
    ArchiveMode,
    era1::{Era1Error, Era1ImportOptions, import_era1_dir},
    verify::{VerifyOptions, verify_archive},
};
use ethrex_blockchain::{Blockchain, vm::StoreVmDatabase};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::DEFAULT_OMMERS_HASH,
    evm::calculate_create_address,
    types::{
        AccountState, Block, BlockBody, BlockHeader, ChainConfig, DAO_FORK_EXTRA_DATA,
        DAO_FORK_EXTRA_RANGE, EIP1559Transaction, EIP2930Transaction, ELASTICITY_MULTIPLIER, Fork,
        Genesis, GenesisAccount, INITIAL_BASE_FEE, LegacyTransaction, Transaction, TxKind,
        calculate_base_fee_per_gas, calculate_block_difficulty,
        compute_receipts_root_and_logs_bloom, compute_transactions_root,
    },
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{
    decode::RLPDecode,
    encode::{PayloadRLPEncode, RLPEncode},
    structs::Encoder,
};
use ethrex_rpc::test_utils::context_without_p2p;
use ethrex_storage::{ArchiveBackend, DB_COMMIT_THRESHOLD, IntermediateStateRoots, Store};
use ethrex_vm::{
    EvmError, VmDatabase,
    backends::levm::proof_of_work::{DAO_ACCOUNTS, DAO_RECOVERY_ADDRESS},
};
use secp256k1::SecretKey;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const CHAIN_ID: u64 = 1337;
const HOMESTEAD: u64 = 2;
const DAO_FORK: u64 = 3;
const TANGERINE: u64 = 4;
const SPURIOUS_DRAGON: u64 = 5;
const BYZANTIUM: u64 = 6;
const CONSTANTINOPLE: u64 = 7;
const ISTANBUL: u64 = 8;
const BERLIN: u64 = 9;
const LONDON: u64 = 10;
const PARIS: u64 = 11;
/// The head. Every block up to about `HEAD - 128` ends up committed, and archived.
const HEAD: u64 = 150;
/// Head of the chain the era1 import exports: the import commits several times past its first
/// commit, and stops once in between at `ERA1_STOP`.
const ERA1_HEAD: u64 = 400;
const ERA1_STOP: u64 = 300;
const GAS_LIMIT: u64 = 10_000_000;
const GWEI: u64 = 1_000_000_000;
const ETHER: u128 = 1_000_000_000_000_000_000;

/// Pre-deployed contract: with 32 bytes of calldata it returns `SLOAD(calldata[0..32])`, with
/// 64 it runs `SSTORE(calldata[0..32], calldata[32..64])`. Only Frontier opcodes.
const STORE_CONTRACT: Address = H160([0x5e; 20]);
const STORE_CODE: [u8; 28] = [
    0x36, 0x60, 0x20, 0x14, 0x60, 0x0f, 0x57, 0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00, 0x5b,
    0x60, 0x00, 0x35, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
];
/// An empty call brings it into existence in Tangerine Whistle; another deletes it in
/// Spurious Dragon.
const EMPTY_TOUCHED: Address = H160([0xe7; 20]);
/// Empty from genesis, and never touched: it stays in the state, empty, through every fork.
const EMPTY_AT_GENESIS: Address = H160([0xe0; 20]);
/// Never exists.
const NEVER: Address = H160([0x99; 20]);
/// Receives a transfer in every block after the Merge.
const TRANSFER_RECIPIENT: Address = H160([0x7e; 20]);
/// Mines the ommer block 4 includes.
const OMMER_COINBASE: Address = H160([0x0c; 20]);
/// The `MODEXP` precompile (Byzantium).
const MODEXP: Address = H160([
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x05,
]);
/// The secp256k1 group order.
const SECP256K1_N: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];

/// The coinbase of block `n`, distinct per block so each one's reward reads alone.
fn coinbase(n: u64) -> Address {
    H160::from_low_u64_be(0xc0_0000 + n)
}

fn slot(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

fn word(n: u64) -> [u8; 32] {
    H256::from_low_u64_be(n).0
}

fn write_call(key: u64, value: u64) -> Bytes {
    Bytes::from([word(key), word(value)].concat())
}

fn read_call(key: u64) -> Bytes {
    Bytes::from(word(key).to_vec())
}

fn hex_bytes(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

fn ether(amount: u128) -> U256 {
    U256::from(amount) * U256::from(ETHER)
}

fn chain_config() -> ChainConfig {
    ChainConfig {
        chain_id: CHAIN_ID,
        homestead_block: Some(HOMESTEAD),
        dao_fork_block: Some(DAO_FORK),
        dao_fork_support: true,
        eip150_block: Some(TANGERINE),
        eip155_block: Some(SPURIOUS_DRAGON),
        eip158_block: Some(SPURIOUS_DRAGON),
        byzantium_block: Some(BYZANTIUM),
        constantinople_block: Some(CONSTANTINOPLE),
        petersburg_block: Some(CONSTANTINOPLE),
        istanbul_block: Some(ISTANBUL),
        muir_glacier_block: Some(ISTANBUL),
        berlin_block: Some(BERLIN),
        london_block: Some(LONDON),
        arrow_glacier_block: Some(LONDON),
        gray_glacier_block: Some(LONDON),
        merge_netsplit_block: Some(PARIS),
        ..Default::default()
    }
}

fn genesis(sender: Address) -> Genesis {
    let account = |balance: U256| GenesisAccount {
        balance,
        code: Bytes::new(),
        storage: Default::default(),
        nonce: 0,
    };
    let mut alloc = BTreeMap::new();
    alloc.insert(sender, account(ether(1000)));
    alloc.insert(DAO_ACCOUNTS[0], account(ether(7)));
    alloc.insert(DAO_ACCOUNTS[1], account(ether(3)));
    alloc.insert(EMPTY_AT_GENESIS, account(U256::zero()));
    alloc.insert(
        STORE_CONTRACT,
        GenesisAccount {
            balance: U256::zero(),
            code: Bytes::from(STORE_CODE.to_vec()),
            storage: BTreeMap::from([(U256::from(3), U256::from(0x3333))]),
            nonce: 1,
        },
    );
    Genesis {
        config: chain_config(),
        alloc,
        difficulty: U256::from(0x20000),
        gas_limit: GAS_LIMIT,
        nonce: 0x42,
        ..Default::default()
    }
}

/// Init code that deploys `STORE_CODE`.
fn deploy_code() -> Bytes {
    let mut code = vec![
        0x60, 0x1c, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x1c, 0x60, 0x00, 0xf3,
    ];
    code.extend_from_slice(&STORE_CODE);
    Bytes::from(code)
}

/// Init code returning 100 zero bytes, whose 20000-gas deposit a 25000-gas creation in
/// Frontier cannot pay: the contract is kept, without code.
fn unpaid_deposit_code() -> Bytes {
    Bytes::from(vec![0x60, 0x64, 0x60, 0x00, 0xf3])
}

/// MODEXP input: 3^2 mod 5, one byte each.
fn modexp_input() -> Bytes {
    let mut input = Vec::new();
    input.extend_from_slice(&word(1));
    input.extend_from_slice(&word(1));
    input.extend_from_slice(&word(1));
    input.extend_from_slice(&[3, 2, 5]);
    Bytes::from(input)
}

/// Signs a legacy transaction with no chain id (`v` is 27 or 28), as every fork accepts.
/// With `high_s`, the signature uses the upper `s` that only Frontier accepts.
fn sign_legacy(mut tx: LegacyTransaction, key: &SecretKey, high_s: bool) -> Transaction {
    let mut payload = Vec::new();
    Encoder::new(&mut payload)
        .encode_field(&tx.nonce)
        .encode_field(&tx.gas_price)
        .encode_field(&tx.gas)
        .encode_field(&tx.to)
        .encode_field(&tx.value)
        .encode_field(&tx.data)
        .finish();
    let message = secp256k1::Message::from_digest(keccak(&payload).0);
    let (recovery_id, signature) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&message, key)
        .serialize_compact();
    let mut s = U256::from_big_endian(&signature[32..]);
    let mut parity = u64::from(i32::from(recovery_id) == 1);
    if high_s {
        s = U256::from_big_endian(&SECP256K1_N) - s;
        parity ^= 1;
    }
    tx.r = U256::from_big_endian(&signature[..32]);
    tx.s = s;
    tx.v = U256::from(27 + parity);
    Transaction::LegacyTransaction(tx)
}

fn sign_access_list(mut tx: EIP2930Transaction, key: &SecretKey) -> Transaction {
    let mut payload = vec![0x01];
    payload.extend(tx.encode_payload_to_vec());
    let message = secp256k1::Message::from_digest(keccak(&payload).0);
    let (recovery_id, signature) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&message, key)
        .serialize_compact();
    tx.signature_r = U256::from_big_endian(&signature[..32]);
    tx.signature_s = U256::from_big_endian(&signature[32..]);
    tx.signature_y_parity = U256::from(i32::from(recovery_id));
    Transaction::EIP2930Transaction(tx)
}

fn legacy(nonce: u64, to: TxKind, value: u64, data: Bytes, gas: u64) -> LegacyTransaction {
    LegacyTransaction {
        nonce,
        gas_price: U256::from(GWEI),
        gas,
        to,
        value: U256::from(value),
        data,
        ..Default::default()
    }
}

fn fee_market(nonce: u64, key: &SecretKey, data: Bytes) -> Transaction {
    common::sign(
        EIP1559Transaction {
            chain_id: CHAIN_ID,
            nonce,
            max_priority_fee_per_gas: U256::from(GWEI),
            max_fee_per_gas: U256::from(10 * GWEI),
            gas_limit: 100_000,
            to: TxKind::Call(STORE_CONTRACT),
            data,
            ..Default::default()
        },
        key,
    )
}

/// The transactions of block `n`; the sender's nonce counts them from block 1.
fn transactions_for(n: u64, key: &SecretKey) -> Vec<Transaction> {
    let call = |nonce, data| {
        sign_legacy(
            legacy(nonce, TxKind::Call(STORE_CONTRACT), 0, data, 100_000),
            key,
            false,
        )
    };
    match n {
        1 => vec![
            sign_legacy(
                legacy(
                    0,
                    TxKind::Call(STORE_CONTRACT),
                    0,
                    write_call(1, 0x11),
                    100_000,
                ),
                key,
                true,
            ),
            sign_legacy(
                legacy(1, TxKind::Create, 0, unpaid_deposit_code(), 25_000),
                key,
                false,
            ),
        ],
        HOMESTEAD => vec![sign_legacy(
            legacy(2, TxKind::Create, 0, deploy_code(), 200_000),
            key,
            false,
        )],
        DAO_FORK => vec![call(3, write_call(2, 0x22))],
        TANGERINE => vec![sign_legacy(
            legacy(4, TxKind::Call(EMPTY_TOUCHED), 0, Bytes::new(), 21_000),
            key,
            false,
        )],
        SPURIOUS_DRAGON => vec![
            sign_legacy(
                legacy(5, TxKind::Call(EMPTY_TOUCHED), 0, Bytes::new(), 21_000),
                key,
                false,
            ),
            sign_legacy(
                legacy(6, TxKind::Create, 0, deploy_code(), 200_000),
                key,
                false,
            ),
        ],
        BYZANTIUM => vec![sign_legacy(
            legacy(7, TxKind::Call(MODEXP), 0, modexp_input(), 100_000),
            key,
            false,
        )],
        CONSTANTINOPLE => vec![call(8, write_call(1, 0x77))],
        ISTANBUL => vec![call(9, write_call(3, 0))],
        BERLIN => vec![sign_access_list(
            EIP2930Transaction {
                chain_id: CHAIN_ID,
                nonce: 10,
                gas_price: U256::from(GWEI),
                gas_limit: 100_000,
                to: TxKind::Call(STORE_CONTRACT),
                data: write_call(2, 0x99),
                access_list: vec![(STORE_CONTRACT, vec![slot(2)])],
                ..Default::default()
            },
            key,
        )],
        LONDON => vec![fee_market(11, key, write_call(1, 0xaa))],
        PARIS => vec![fee_market(12, key, write_call(4, 0xbb))],
        // A transfer moves the state on, so the blocks after the recorded ones commit them.
        _ => vec![sign_legacy(
            legacy(
                n + 1,
                TxKind::Call(TRANSFER_RECIPIENT),
                1,
                Bytes::new(),
                21_000,
            ),
            key,
            false,
        )],
    }
}

/// Builds block `parent.number + 1` with `transactions` and `ommers`: the header follows
/// the block's fork (difficulty, gas limit, base fee, DAO marker), and the fields execution
/// decides come from running the block once on the parent's state without storing it.
fn build_block(
    store: &Store,
    blockchain: &Blockchain,
    parent: &BlockHeader,
    transactions: Vec<Transaction>,
    ommers: Vec<BlockHeader>,
) -> Block {
    let config = store.get_chain_config();
    let number = parent.number + 1;
    let timestamp = parent.timestamp + 13;
    let proof_of_stake = config.merge_netsplit_block.is_some_and(|b| number >= b);
    let fork = config.get_fork_at(number, timestamp, proof_of_stake);
    let gas_limit = if config.london_block == Some(number) {
        parent.gas_limit * ELASTICITY_MULTIPLIER
    } else {
        parent.gas_limit
    };
    let base_fee_per_gas = if config.london_block == Some(number) {
        Some(INITIAL_BASE_FEE)
    } else if fork >= Fork::London {
        calculate_base_fee_per_gas(
            gas_limit,
            parent.gas_limit,
            parent.gas_used,
            parent.base_fee_per_gas.expect("base fee from London on"),
            ELASTICITY_MULTIPLIER,
        )
    } else {
        None
    };
    let difficulty = if proof_of_stake {
        U256::zero()
    } else {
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
    let in_dao_range = number >= DAO_FORK && number - DAO_FORK < DAO_FORK_EXTRA_RANGE;
    let extra_data = if in_dao_range && !proof_of_stake {
        Bytes::from_static(DAO_FORK_EXTRA_DATA)
    } else {
        Bytes::new()
    };
    let mut header = BlockHeader {
        parent_hash: parent.hash(),
        ommers_hash: keccak(ommers.encode_to_vec()),
        coinbase: coinbase(number),
        difficulty,
        number,
        gas_limit,
        timestamp,
        extra_data,
        nonce: if proof_of_stake { 0 } else { number },
        base_fee_per_gas,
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
    let (result, _) = if fork < Fork::Byzantium {
        let mut roots = IntermediateStateRoots::new(store, parent.number, parent.state_root)
            .expect("pin parent state")
            .expect("parent state held");
        evm.execute_block_with_state_roots(&draft, &mut |updates| {
            roots
                .apply(updates)
                .map_err(|e| EvmError::DB(e.to_string()))
        })
    } else {
        evm.execute_block(&draft)
    }
    .expect("execute draft");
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

/// The ommer block 4 includes: block 3 as another miner could have found it.
fn ommer_of(block_3: &BlockHeader) -> BlockHeader {
    BlockHeader {
        coinbase: OMMER_COINBASE,
        // The header caches its hash; this is another header.
        hash: Default::default(),
        ..block_3.clone()
    }
}

/// Every request recorded at block `header`, with the hashes of its transactions.
fn requests(header: &BlockHeader, sender: Address, tx_hashes: &[H256]) -> Vec<Value> {
    let block = json!(format!("{:#x}", header.number));
    let unpaid = calculate_create_address(sender, 1);
    let homestead_contract = calculate_create_address(sender, 2);
    let spurious_contract = calculate_create_address(sender, 6);
    let read =
        |key| json!({"from": sender, "to": STORE_CONTRACT, "data": hex_bytes(&read_call(key))});
    let mut requests = vec![
        json!(["eth_getBalance", [sender, block]]),
        json!(["eth_getBalance", [coinbase(header.number), block]]),
        json!(["eth_getBalance", [OMMER_COINBASE, block]]),
        json!(["eth_getBalance", [DAO_ACCOUNTS[0], block]]),
        json!(["eth_getBalance", [DAO_ACCOUNTS[1], block]]),
        json!(["eth_getBalance", [DAO_RECOVERY_ADDRESS, block]]),
        json!(["eth_getStorageAt", [STORE_CONTRACT, slot(1), block]]),
        json!(["eth_getStorageAt", [STORE_CONTRACT, slot(2), block]]),
        json!(["eth_getStorageAt", [STORE_CONTRACT, slot(3), block]]),
        json!(["eth_getStorageAt", [STORE_CONTRACT, slot(4), block]]),
        json!(["eth_getTransactionCount", [sender, block]]),
        json!(["eth_getTransactionCount", [homestead_contract, block]]),
        json!(["eth_getTransactionCount", [spurious_contract, block]]),
        json!(["eth_getCode", [unpaid, block]]),
        json!(["eth_getCode", [homestead_contract, block]]),
        json!([
            "eth_getProof",
            [STORE_CONTRACT, [slot(1), slot(2), slot(3), slot(4)], block]
        ]),
        json!(["eth_getProof", [EMPTY_TOUCHED, [], block]]),
        json!(["eth_getProof", [EMPTY_AT_GENESIS, [], block]]),
        json!(["eth_getProof", [NEVER, [], block]]),
        json!(["eth_getProof", [unpaid, [], block]]),
        json!(["eth_getProof", [DAO_ACCOUNTS[0], [], block]]),
        json!(["eth_getProof", [coinbase(header.number), [], block]]),
        json!(["eth_call", [read(1), block]]),
        json!(["eth_call", [read(3), block]]),
        json!([
            "eth_call",
            [{"from": sender, "to": MODEXP, "data": hex_bytes(&modexp_input())}, block]
        ]),
        json!(["debug_traceCall", [read(1), block, {"tracer": "callTracer"}]]),
    ];
    if header.number > 0 {
        requests.push(json!([
            "debug_traceBlockByNumber",
            [block, {"tracer": "callTracer"}]
        ]));
    }
    for tx_hash in tx_hashes {
        requests.push(json!(["eth_getTransactionReceipt", [tx_hash]]));
        requests.push(json!(["eth_getTransactionByHash", [tx_hash]]));
        requests.push(json!(["debug_traceTransaction", [tx_hash]]));
        requests.push(json!([
            "debug_traceTransaction",
            [tx_hash, {"tracer": "callTracer"}]
        ]));
    }
    requests
}

fn quantity(value: &Value) -> U256 {
    U256::from_str_radix(
        value
            .as_str()
            .expect("hex quantity")
            .trim_start_matches("0x"),
        16,
    )
    .expect("parse quantity")
}

/// Checks an `eth_getProof` answer against `state_root` from its nodes alone and returns the
/// proven account (`None` when it is absent) and slot values.
fn verify_proof_json(
    state_root: H256,
    address: Address,
    answer: &Value,
) -> (Option<AccountState>, Vec<U256>) {
    let decode = |nodes: &Value| -> Vec<Vec<u8>> {
        nodes
            .as_array()
            .expect("proof nodes")
            .iter()
            .map(|node| {
                hex::decode(node.as_str().expect("node").trim_start_matches("0x"))
                    .expect("hex node")
            })
            .collect()
    };
    let account = verify_path(
        state_root,
        &decode(&answer["accountProof"]),
        keccak(address.to_fixed_bytes()).as_bytes(),
    )
    .map(|encoded| AccountState::decode(&encoded).expect("proven account"));
    let shown = AccountState {
        nonce: quantity(&answer["nonce"]).low_u64(),
        balance: quantity(&answer["balance"]),
        storage_root: answer["storageHash"]
            .as_str()
            .expect("storage hash")
            .parse()
            .expect("hash"),
        code_hash: answer["codeHash"]
            .as_str()
            .expect("code hash")
            .parse()
            .expect("hash"),
    };
    match &account {
        Some(account) => assert_eq!(
            account, &shown,
            "{address:#x}: the answer shows what the proof proves"
        ),
        // An absent account reads as zero nonce and balance; its hashes are reported as
        // zero.
        None => assert_eq!(
            shown,
            AccountState {
                nonce: 0,
                balance: U256::zero(),
                storage_root: H256::zero(),
                code_hash: H256::zero(),
            },
            "{address:#x}: the proof proves absence"
        ),
    }
    let values = answer["storageProof"]
        .as_array()
        .expect("storage proofs")
        .iter()
        .map(|slot_proof| {
            let key: H256 = slot_proof["key"]
                .as_str()
                .expect("key")
                .parse()
                .expect("slot key");
            let proven = account
                .as_ref()
                .and_then(|account| {
                    verify_path(
                        account.storage_root,
                        &decode(&slot_proof["proof"]),
                        keccak(key.to_fixed_bytes()).as_bytes(),
                    )
                })
                .map(|encoded| U256::decode(&encoded).expect("proven slot"))
                .unwrap_or_default();
            assert_eq!(
                proven,
                quantity(&slot_proof["value"]),
                "{address:#x} slot {key:#x}"
            );
            proven
        })
        .collect();
    (account, values)
}

/// A block's header, its transactions' hashes, and each request with its answer.
type Recorded = (BlockHeader, Vec<H256>, Vec<(Value, Value)>);

/// What the request `[method, [first, ...]]` named `method` answered in `answers`.
fn answer<'a>(answers: &'a [(Value, Value)], method: &str, first: Value) -> &'a Value {
    &answers
        .iter()
        .find(|(request, _)| request[0] == method && request[1][0] == first)
        .unwrap_or_else(|| panic!("{method} {first} was recorded"))
        .1
}

#[tokio::test(flavor = "multi_thread")]
async fn every_fork_from_frontier_answers_at_archived_blocks() {
    let key = sender_key();
    let sender = sender_address(&key);
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, _archive) = new_node(dir.path(), ArchiveMode::Full, genesis(sender)).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let context = context_without_p2p(store.clone());

    let genesis_header = store.get_block_header(0).expect("read").expect("genesis");
    // An empty account is in the state, and reads as present: from the flat key-value
    // table, which is complete here, and through the VM database that execution uses to
    // tell it apart from an absent one.
    assert_eq!(
        store
            .get_account_state_by_root(genesis_header.state_root, EMPTY_AT_GENESIS)
            .expect("read"),
        Some(AccountState::default())
    );
    assert_eq!(
        store
            .get_account_state_by_root(genesis_header.state_root, NEVER)
            .expect("read"),
        None
    );
    let presence = |header: &BlockHeader| {
        let vm_db = StoreVmDatabase::new_read_only(store.clone(), header.clone())
            .expect("read-only database");
        (
            vm_db.is_historical(),
            vm_db.get_account_state(EMPTY_AT_GENESIS).expect("read"),
            vm_db.get_account_state(NEVER).expect("read"),
        )
    };
    assert_eq!(
        presence(&genesis_header),
        (false, Some(AccountState::default()), None)
    );
    assert_eq!(
        store.get_chain_config().fork_for_header(&genesis_header),
        Fork::Frontier
    );
    let mut headers = vec![genesis_header.clone()];
    let mut recorded: Vec<Recorded> = Vec::new();
    let record = |header: BlockHeader, tx_hashes: Vec<H256>| {
        let context = &*context;
        async move {
            let mut answers = Vec::new();
            for request in requests(&header, sender, &tx_hashes) {
                let answer = rpc_result(context, &request).await;
                answers.push((request, answer));
            }
            (header, tx_hashes, answers)
        }
    };
    recorded.push(record(genesis_header.clone(), Vec::new()).await);

    for n in 1..=HEAD {
        let parent = headers.last().expect("non-empty").clone();
        let ommers = if n == TANGERINE {
            vec![ommer_of(
                &headers[usize::try_from(DAO_FORK).expect("index")],
            )]
        } else {
            Vec::new()
        };
        let transactions = transactions_for(n, &key);
        let tx_hashes: Vec<H256> = transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();
        let block = build_block(&store, &blockchain, &parent, transactions, ommers);
        let hash = block.hash();
        blockchain
            .add_block_pipeline(block.clone(), None)
            .unwrap_or_else(|e| panic!("block {n} imports: {e}"));
        store
            .forkchoice_update(vec![], n, hash, None, None)
            .await
            .expect("forkchoice update");
        store.wait_for_persistence_idle().await.expect("flush");
        headers.push(block.header.clone());
        if n <= PARIS + 1 {
            recorded.push(record(block.header.clone(), tx_hashes).await);
        }
    }

    // Each fork's rules, as the live answers saw them.
    let config = store.get_chain_config();
    let forks: Vec<Fork> = headers[..=13]
        .iter()
        .map(|header| config.fork_for_header(header))
        .collect();
    assert_eq!(
        forks,
        vec![
            Fork::Frontier,
            Fork::Frontier,
            Fork::Homestead,
            Fork::DaoFork,
            Fork::Tangerine,
            Fork::SpuriousDragon,
            Fork::Byzantium,
            Fork::Petersburg,
            Fork::MuirGlacier,
            Fork::Berlin,
            Fork::GrayGlacier,
            Fork::Paris,
            Fork::Paris,
            Fork::Paris,
        ]
    );
    for (header, tx_hashes, answers) in &recorded {
        let n = header.number;
        let at = |method: &str, first: Value| answer(answers, method, first).clone();

        // Every proof, checked against the block's own state root.
        for (request, proof) in answers
            .iter()
            .filter(|(request, _)| request[0] == "eth_getProof")
        {
            let address: Address = request[1][0]
                .as_str()
                .expect("address")
                .parse()
                .expect("address");
            verify_proof_json(header.state_root, address, proof);
        }
        let (store_account, store_slots) = verify_proof_json(
            header.state_root,
            STORE_CONTRACT,
            &at("eth_getProof", json!(STORE_CONTRACT)),
        );
        assert!(store_account.is_some(), "block {n}");
        let expected_slot_1 = match n {
            0 => 0,
            1..=6 => 0x11,
            7..=9 => 0x77,
            _ => 0xaa,
        };
        assert_eq!(
            store_slots[0],
            U256::from(expected_slot_1),
            "block {n} slot 1"
        );
        assert_eq!(
            store_slots[2],
            U256::from(if n >= ISTANBUL { 0 } else { 0x3333 }),
            "block {n} slot 3"
        );
        assert_eq!(
            at(
                "eth_call",
                json!({"from": sender, "to": STORE_CONTRACT, "data": hex_bytes(&read_call(1))})
            ),
            json!(hex_bytes(&word(expected_slot_1))),
            "block {n}: eth_call reads slot 1"
        );

        // Before EIP-161 an empty call brings an account into existence; after it, an empty
        // touched account is deleted.
        let (touched, _) = verify_proof_json(
            header.state_root,
            EMPTY_TOUCHED,
            &at("eth_getProof", json!(EMPTY_TOUCHED)),
        );
        assert_eq!(
            touched,
            (n == TANGERINE).then(AccountState::default),
            "block {n}: the account an empty call touched"
        );

        // An empty account in the state is told apart from an absent one.
        let (empty, _) = verify_proof_json(
            header.state_root,
            EMPTY_AT_GENESIS,
            &at("eth_getProof", json!(EMPTY_AT_GENESIS)),
        );
        assert_eq!(empty, Some(AccountState::default()), "block {n}");
        let (never, _) =
            verify_proof_json(header.state_root, NEVER, &at("eth_getProof", json!(NEVER)));
        assert_eq!(never, None, "block {n}");

        // Frontier keeps a contract that cannot pay its code deposit, without code. It
        // exists empty from then on, as nothing touches it once EIP-161 would delete it.
        let unpaid = calculate_create_address(sender, 1);
        let (unpaid_account, _) = verify_proof_json(
            header.state_root,
            unpaid,
            &at("eth_getProof", json!(unpaid)),
        );
        assert_eq!(
            unpaid_account,
            (n >= 1).then(AccountState::default),
            "block {n}: the contract that could not pay for its code"
        );
        if n >= 1 {
            assert_eq!(at("eth_getCode", json!(unpaid)), json!("0x"));
        }

        // Contracts start at nonce 0 before EIP-161 and at 1 after.
        if n >= HOMESTEAD {
            assert_eq!(
                at(
                    "eth_getTransactionCount",
                    json!(calculate_create_address(sender, 2))
                ),
                json!("0x0")
            );
            assert_eq!(
                at("eth_getCode", json!(calculate_create_address(sender, 2))),
                json!(hex_bytes(&STORE_CODE))
            );
        }
        if n >= SPURIOUS_DRAGON {
            assert_eq!(
                at(
                    "eth_getTransactionCount",
                    json!(calculate_create_address(sender, 6))
                ),
                json!("0x1")
            );
        }

        // The DAO fork drains its accounts into the recovery contract.
        let dao_0 = quantity(&at("eth_getBalance", json!(DAO_ACCOUNTS[0])));
        let recovery = quantity(&at("eth_getBalance", json!(DAO_RECOVERY_ADDRESS)));
        if n < DAO_FORK {
            assert_eq!((dao_0, recovery), (ether(7), U256::zero()), "block {n}");
        } else {
            assert_eq!((dao_0, recovery), (U256::zero(), ether(10)), "block {n}");
        }

        // Block and ommer rewards: 5, 3 and then 2 ether, none from the Merge.
        let reward = match n {
            0 => U256::zero(),
            n if n < BYZANTIUM => ether(5),
            n if n < CONSTANTINOPLE => ether(3),
            n if n < PARIS => ether(2),
            _ => U256::zero(),
        };
        let inclusion = if n == TANGERINE {
            ether(5) / 32
        } else {
            U256::zero()
        };
        // Every transaction pays 1 gwei per gas to the coinbase: the gas price before
        // London, the priority fee of the fee-market ones; the legacy transfers after the
        // Merge pay their price above the base fee.
        let price_to_coinbase = match header.base_fee_per_gas {
            Some(base_fee) if n > PARIS => GWEI - base_fee,
            _ => GWEI,
        };
        let fees = U256::from(header.gas_used) * U256::from(price_to_coinbase);
        assert_eq!(
            quantity(&at("eth_getBalance", json!(coinbase(n)))),
            if n == 0 {
                U256::zero()
            } else {
                reward + inclusion + fees
            },
            "block {n}: coinbase balance"
        );
        let ommer_reward = if n >= TANGERINE {
            ether(5) * 7 / 8
        } else {
            U256::zero()
        };
        assert_eq!(
            quantity(&at("eth_getBalance", json!(OMMER_COINBASE))),
            ommer_reward,
            "block {n}: ommer coinbase"
        );

        // MODEXP only answers from Byzantium on.
        let modexp = at(
            "eth_call",
            json!({"from": sender, "to": MODEXP, "data": hex_bytes(&modexp_input())}),
        );
        assert_eq!(
            modexp,
            json!(if n >= BYZANTIUM { "0x04" } else { "0x" }),
            "block {n}: MODEXP"
        );

        // Receipts carry a state root before Byzantium and a status after it.
        for tx_hash in tx_hashes {
            let receipt = at("eth_getTransactionReceipt", json!(tx_hash));
            if n < BYZANTIUM {
                assert!(receipt["root"].is_string(), "block {n}: {receipt}");
                assert!(receipt.get("status").is_none(), "block {n}: {receipt}");
            } else {
                assert_eq!(receipt["status"], json!("0x1"), "block {n}: {receipt}");
                assert!(receipt.get("root").is_none(), "block {n}: {receipt}");
            }
            assert_eq!(receipt["from"], json!(sender), "block {n}");
            let trace = at("debug_traceTransaction", json!(tx_hash));
            assert!(trace.is_object(), "block {n}: {trace}");
        }
    }
    // Block 1's receipts: the second one's root is not the block's state root, since the
    // block reward comes after the last transaction.
    let block_1 = &recorded[1];
    let last_root: H256 =
        answer(&block_1.2, "eth_getTransactionReceipt", json!(block_1.1[1]))["root"]
            .as_str()
            .expect("root")
            .parse()
            .expect("hash");
    assert_ne!(
        last_root, block_1.0.state_root,
        "the reward is not in the receipt's root"
    );
    // The high-s transaction recovers to the sender.
    assert_eq!(
        answer(&block_1.2, "eth_getTransactionByHash", json!(block_1.1[0]))["from"],
        json!(sender)
    );

    // Everything above is archived now, and answers as it did live.
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(
        edge > PARIS + 1,
        "every recorded block is archived (edge {edge})"
    );
    let mut compared = 0;
    for (header, _, answers) in &recorded {
        let n = header.number;
        assert!(
            !store.has_state_root(header.state_root).expect("has"),
            "block {n} is no longer live"
        );
        for (request, live_answer) in answers {
            let archived_answer = rpc_result(&context, request).await;
            assert_eq!(
                &archived_answer, live_answer,
                "block {n}: {} {} answered differently once archived",
                request[0], request[1]
            );
            compared += 1;
        }
    }
    assert!(compared > 300, "only {compared} answers compared");

    // The archive tells the empty account apart from an absent one too.
    assert_eq!(
        presence(&genesis_header),
        (true, Some(AccountState::default()), None)
    );
    assert_eq!(
        presence(&headers[usize::try_from(TANGERINE).expect("index")]),
        (true, Some(AccountState::default()), None)
    );
}

/// Builds the chain the era1 import exports on `store` and returns its blocks from genesis
/// to `ERA1_HEAD`, each with the hashes of its transactions.
async fn build_chain(
    store: &Store,
    blockchain: &Blockchain,
    key: &SecretKey,
) -> Vec<(Block, Vec<H256>)> {
    let genesis_header = store.get_block_header(0).expect("read").expect("genesis");
    let genesis_body = store
        .get_block_body(0)
        .await
        .expect("read")
        .expect("genesis body");
    let mut chain = vec![(Block::new(genesis_header, genesis_body), Vec::new())];
    for n in 1..=ERA1_HEAD {
        let parent = chain.last().expect("non-empty").0.header.clone();
        let ommers = if n == TANGERINE {
            vec![ommer_of(
                &chain[usize::try_from(DAO_FORK).expect("index")].0.header,
            )]
        } else {
            Vec::new()
        };
        let transactions = transactions_for(n, key);
        let tx_hashes = transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();
        let block = build_block(store, blockchain, &parent, transactions, ommers);
        blockchain
            .add_block_pipeline(block.clone(), None)
            .unwrap_or_else(|e| panic!("block {n} imports: {e}"));
        store
            .forkchoice_update(vec![], n, block.hash(), None, None)
            .await
            .expect("forkchoice update");
        store.wait_for_persistence_idle().await.expect("flush");
        chain.push((block, tx_hashes));
    }
    chain
}

/// Exports `chain` as era1 history files, each block with the receipts `source` stored, and
/// returns their directory and the accumulator: one file holds it whole (an epoch holds 8192
/// blocks).
async fn export_era1(source: &Store, chain: &[(Block, Vec<H256>)]) -> (tempfile::TempDir, H256) {
    let mut blocks = Vec::with_capacity(chain.len());
    for (block, _) in chain {
        let receipts = source
            .get_receipts_for_block(&block.hash())
            .await
            .expect("read receipts");
        blocks.push((block, receipts));
    }
    let dir = tempfile::tempdir().expect("temp dir");
    let (accumulator, _) = write_era1(dir.path(), 0, blocks, U256::zero());
    (dir, accumulator)
}

/// The chain exported to era1 history files and imported into a fresh archive node: every
/// block executes again from block 0 (proof of work through the Merge, ommers, receipts
/// with a state root), the archive records each one and verifies, and the imported node
/// answers every request at every block as the node that built the chain does, every proof
/// checked against the block's state root.
#[tokio::test(flavor = "multi_thread")]
async fn era1_import_from_block_0_answers_like_the_chain_it_came_from() {
    check_era1_import(ArchiveMode::Full).await;
}

/// The same import into a plain archive: every block reads, executes and traces as on the
/// source; only proofs of archived blocks are refused.
#[tokio::test(flavor = "multi_thread")]
async fn era1_import_into_a_plain_archive_answers_like_the_chain_it_came_from() {
    check_era1_import(ArchiveMode::Plain).await;
}

async fn check_era1_import(mode: ArchiveMode) {
    let key = sender_key();
    let sender = sender_address(&key);
    let source_dir = tempfile::tempdir().expect("temp dir");
    let (source, _source_archive) =
        new_node(source_dir.path(), ArchiveMode::Full, genesis(sender)).await;
    let source_blockchain = Blockchain::default_with_store(source.clone());
    let chain = build_chain(&source, &source_blockchain, &key).await;

    let (era1_dir, accumulator) = export_era1(&source, &chain).await;
    let options = |max_block| Era1ImportOptions {
        max_block,
        ..era1_options(&[accumulator])
    };

    // A node of another chain refuses the files before executing anything.
    let other_dir = tempfile::tempdir().expect("temp dir");
    let (other, _other_archive) =
        new_node(other_dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    let other_blockchain = Blockchain::default_with_store(other.clone());
    let refused = import_era1_dir(
        &other,
        &other_blockchain,
        era1_dir.path(),
        &options(None),
        None,
        &CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(refused, Err(Era1Error::File { ref error, .. }) if matches!(**error, Era1Error::Import(_))),
        "{refused:?}"
    );
    assert_eq!(other.get_latest_block_number().expect("head"), 0);

    // Import into a fresh archive node, in two runs: the second resumes from the head the
    // first one left, inside the file. A cancelled import in between executes nothing.
    let target_dir = tempfile::tempdir().expect("temp dir");
    let (target, counting_archive) =
        new_counting_node(target_dir.path(), mode, genesis(sender)).await;
    let target_archive = counting_archive.archive.clone();
    let target_blockchain = Blockchain::default_with_store(target.clone());
    let first = import_era1_dir(
        &target,
        &target_blockchain,
        era1_dir.path(),
        &options(Some(60)),
        Some(&target_archive),
        &CancellationToken::new(),
    )
    .await
    .expect("first import");
    assert_eq!((first.head, first.blocks_imported), (60, 60));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = import_era1_dir(
        &target,
        &target_blockchain,
        era1_dir.path(),
        &options(None),
        Some(&target_archive),
        &cancel,
    )
    .await
    .expect("cancelled import");
    assert!(cancelled.interrupted);
    assert_eq!((cancelled.head, cancelled.blocks_imported), (60, 0));
    // The second run stops once it has committed; the third resumes from there. After each
    // stop the state is committed up to the commit threshold below the head, so a restart
    // re-executes no more than that.
    let second = import_era1_dir(
        &target,
        &target_blockchain,
        era1_dir.path(),
        &options(Some(ERA1_STOP)),
        Some(&target_archive),
        &CancellationToken::new(),
    )
    .await
    .expect("second import");
    assert_eq!(
        (second.head, second.blocks_imported),
        (ERA1_STOP, ERA1_STOP - 60)
    );
    let threshold = DB_COMMIT_THRESHOLD as u64;
    let edge = target.disk_edge_block().expect("edge").expect("committed");
    assert_eq!(ERA1_STOP - edge, threshold);
    // History writes no reorg journal: every commit of the import skipped it, and the disk
    // edge still names the block on disk.
    assert_eq!(
        target
            .highest_state_history_block_number()
            .expect("journal"),
        None,
        "era1 import writes no STATE_HISTORY entries"
    );
    assert_eq!(
        target
            .disk_edge_block_and_hash()
            .expect("disk edge")
            .map(|(number, _)| number),
        Some(edge)
    );
    let third = import_era1_dir(
        &target,
        &target_blockchain,
        era1_dir.path(),
        &options(None),
        Some(&target_archive),
        &CancellationToken::new(),
    )
    .await
    .expect("third import");
    assert_eq!(
        (third.head, third.blocks_imported),
        (ERA1_HEAD, ERA1_HEAD - ERA1_STOP)
    );
    assert!(!third.interrupted);
    assert_eq!(target.get_latest_block_number().expect("head"), ERA1_HEAD);
    assert_eq!(
        target
            .highest_state_history_block_number()
            .expect("journal"),
        None
    );
    for (block, _) in &chain {
        assert_eq!(
            target
                .get_canonical_block_hash(block.header.number)
                .await
                .expect("read"),
            Some(block.hash()),
            "block {}",
            block.header.number
        );
    }

    // Everything up to the disk edge is archived, from genesis on, and verifies.
    let edge = target.disk_edge_block().expect("edge").expect("committed");
    assert!(edge > PARIS + 1, "archived up to {edge}");
    assert_eq!(ERA1_HEAD - edge, threshold);
    // Each archive write commits, in order, the blocks after the last one committed: from
    // block 1 to the disk edge, once each, in far fewer writes than blocks, where committing
    // per block took one write each.
    let commits: Vec<Vec<u64>> = counting_archive
        .commits()
        .iter()
        .map(|batch| batch.iter().map(|(n, _)| *n).collect())
        .collect();
    let mut committed = 0;
    for batch in &commits {
        assert_eq!(batch.first(), Some(&(committed + 1)), "{commits:?}");
        assert!(
            batch.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "{commits:?}"
        );
        committed = batch.last().copied().unwrap_or(committed);
    }
    assert_eq!(committed, edge);
    assert!(
        (commits.len() as u64) * 8 <= committed,
        "commits gather their blocks: {commits:?}"
    );
    assert_eq!(
        target_archive.oldest_archived_block().expect("bounds"),
        Some(0)
    );
    let report = verify_archive(
        &target,
        &VerifyOptions {
            from: 0,
            to: ERA1_HEAD,
            sample: 0,
            full_trie: true,
        },
    )
    .await
    .expect("verify");
    assert!(report.is_ok(), "{:?}", report.failures);
    assert_eq!(report.blocks.len() as u64, ERA1_HEAD + 1);
    if mode == ArchiveMode::Full {
        assert!(report.proofs_checked > ERA1_HEAD);
        assert!(report.tries_walked > ERA1_HEAD);
    }

    // Every request at every block answers as on the source, proofs checked against the
    // block's own state root, receipts with a root before Byzantium and a status after.
    let source_rpc = context_without_p2p(source.clone());
    let target_rpc = context_without_p2p(target.clone());
    let mut compared = 0;
    for (block, tx_hashes) in &chain {
        let header = &block.header;
        let n = header.number;
        if n < edge {
            assert!(
                !target.has_state_root(header.state_root).expect("has"),
                "block {n} is served by the archive"
            );
        }
        for request in requests(header, sender, tx_hashes) {
            if mode == ArchiveMode::Plain && n < edge && request[0] == "eth_getProof" {
                // A plain archive keeps no trie nodes: proofs of archived blocks are refused,
                // not answered from some other state.
                let response = rpc_response(&target_rpc, &request).await;
                assert!(
                    response.get("error").is_some(),
                    "block {n}: {} answered from a plain archive: {response}",
                    request[1]
                );
                continue;
            }
            let expected = rpc_result(&source_rpc, &request).await;
            let answer = rpc_result(&target_rpc, &request).await;
            assert_eq!(
                answer, expected,
                "block {n}: {} {} answered differently after the era1 import",
                request[0], request[1]
            );
            if request[0] == "eth_getProof" {
                let address: Address = request[1][0]
                    .as_str()
                    .expect("address")
                    .parse()
                    .expect("address");
                verify_proof_json(header.state_root, address, &answer);
            }
            compared += 1;
        }
        for tx_hash in tx_hashes {
            let receipt = rpc_result(
                &target_rpc,
                &json!(["eth_getTransactionReceipt", [tx_hash]]),
            )
            .await;
            if n < BYZANTIUM {
                assert!(receipt["root"].is_string(), "block {n}: {receipt}");
                assert!(receipt.get("status").is_none(), "block {n}: {receipt}");
            } else {
                assert_eq!(receipt["status"], json!("0x1"), "block {n}: {receipt}");
                assert!(receipt.get("root").is_none(), "block {n}: {receipt}");
            }
        }
    }
    assert!(compared > 4000, "only {compared} answers compared");
}

/// The last block the era1 files full sync runs from hold; the consensus client delivers the
/// blocks after it.
const SEAM: u64 = 300;

/// A full sync with an era1 directory: an archive node executes every block the files hold,
/// stops in the middle, reopens its databases and carries on from the block after its head,
/// then goes on from the files' last block to the sync head. The archive verifies whole, and
/// the node answers at every block as the one that built the chain, every proof checked
/// against the block's state root.
#[tokio::test(flavor = "multi_thread")]
async fn full_sync_runs_an_era1_directory_across_a_restart_and_past_its_end() {
    let key = sender_key();
    let sender = sender_address(&key);
    let source_dir = tempfile::tempdir().expect("temp dir");
    let (source, _source_archive) =
        new_node(source_dir.path(), ArchiveMode::Full, genesis(sender)).await;
    let source_blockchain = Blockchain::default_with_store(source.clone());
    let chain = build_chain(&source, &source_blockchain, &key).await;
    let seam = usize::try_from(SEAM).expect("index");
    let (era1_dir, accumulator) = export_era1(&source, &chain[..=seam]).await;
    let head_hash = chain.last().expect("non-empty").0.hash();

    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_node(dir.path(), ArchiveMode::Full, genesis(sender)).await;
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    // The head block from the consensus client tells the files are below the sync head: they
    // execute without a peer.
    let (head, _) = chain.last().expect("non-empty");
    store
        .add_pending_block(head.clone())
        .expect("pending block");
    let first = FullSync::start(
        &store,
        &blockchain,
        era1_dir.path(),
        Some(&[accumulator]),
        Some(8),
        head_hash,
    )
    .await;
    first.cancel_at(160).await;
    let reads = first.reads.clone();
    first.finish().await;
    reads.assert_cover(1, reads.all().last().expect("read").1);
    let stopped_at = store.get_latest_block_number().expect("head");
    assert!((160..SEAM).contains(&stopped_at), "stopped at {stopped_at}");
    store.shutdown().await.expect("shut down");
    drop((store, archive, blockchain));

    let (store, _archive) = new_node(dir.path(), ArchiveMode::Full, genesis(sender)).await;
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let resumed_at = regenerate_head_state(&store, &blockchain).await;
    assert_eq!(resumed_at, stopped_at, "no block is lost");
    for (block, _) in &chain[seam + 1..] {
        store
            .add_pending_block(block.clone())
            .expect("pending block");
    }
    let second = FullSync::start(
        &store,
        &blockchain,
        era1_dir.path(),
        Some(&[accumulator]),
        Some(64),
        head_hash,
    )
    .await;
    let reads = second.reads.clone();
    assert_eq!(second.finish().await, Vec::<String>::new());
    reads.assert_cover(resumed_at + 1, SEAM);
    assert_eq!(store.get_latest_block_number().expect("head"), ERA1_HEAD);
    for (block, _) in &chain {
        let number = block.header.number;
        assert_eq!(
            store.get_canonical_block_hash(number).await.expect("read"),
            Some(block.hash()),
            "block {number}"
        );
    }
    store.wait_for_persistence_idle().await.expect("flush");
    // A full sync keeps the reorg journal of the last blocks before its target, which an
    // offline import does without.
    let edge = store.disk_edge_block().expect("edge");
    assert!(edge.is_some_and(|edge| edge > resumed_at), "{edge:?}");
    assert_eq!(
        store.highest_state_history_block_number().expect("journal"),
        edge
    );

    let report = verify_archive(
        &store,
        &VerifyOptions {
            from: 0,
            to: ERA1_HEAD,
            sample: 0,
            full_trie: true,
        },
    )
    .await
    .expect("verify");
    assert!(report.is_ok(), "{:?}", report.failures);
    assert_eq!(report.blocks.len() as u64, ERA1_HEAD + 1);

    let source_rpc = context_without_p2p(source.clone());
    let synced_rpc = context_without_p2p(store.clone());
    let mut proofs = 0;
    for (block, tx_hashes) in &chain {
        let header = &block.header;
        for request in requests(header, sender, tx_hashes) {
            let expected = rpc_result(&source_rpc, &request).await;
            let answer = rpc_result(&synced_rpc, &request).await;
            assert_eq!(
                answer, expected,
                "block {}: {} {} answered differently after the sync",
                header.number, request[0], request[1]
            );
            if request[0] == "eth_getProof" {
                let address: Address = request[1][0]
                    .as_str()
                    .expect("address")
                    .parse()
                    .expect("address");
                verify_proof_json(header.state_root, address, &answer);
                proofs += 1;
            }
        }
    }
    assert!(proofs > ERA1_HEAD, "only {proofs} proofs checked");
}
