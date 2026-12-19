#![forbid(unsafe_code)]

//! Shared helpers for the standalone archive metamorphic equivalence and fault-injection
//! soundness suite (`soundness/archive_equiv`).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use ethrex_archive::{ArchiveMode, RocksDbArchiveStore};
use ethrex_blockchain::Blockchain;
use ethrex_common::constants::{DEFAULT_OMMERS_HASH, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::{
    AccountState, Block, BlockBody, BlockHeader, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount,
    LegacyTransaction, Transaction, TxKind, calculate_base_fee_per_gas,
    compute_receipts_root_and_logs_bloom, compute_transactions_root,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::PayloadRLPEncode;
use ethrex_storage::store::AccountProof;
use ethrex_storage::{EngineType, IntermediateStateRoots, Store, StoreConfig};
use ethrex_trie::{Node, Trie};
use ethrex_vm::Evm;
use secp256k1::SecretKey;

pub const TEST_BLOCK_CACHE: usize = 16 * 1024 * 1024;

/// Deterministic test account secret key for `seed` (clamped to `>= 1`).
pub fn key_for(seed: u8) -> SecretKey {
    SecretKey::from_byte_array(&[seed.max(1); 32]).expect("valid deterministic secret key")
}

/// Address corresponding to [`key_for`].
pub fn addr_for(seed: u8) -> Address {
    let pk = key_for(seed).public_key(secp256k1::SECP256K1);
    let uncompressed = pk.serialize_uncompressed();
    let hash = keccak(&uncompressed[1..]);
    Address::from_slice(&hash.0[12..])
}

/// Loads `fixtures/genesis/l1.json` pinned to Shanghai (zero system calls so empty blocks
/// preserve identical state roots, while supporting withdrawals, storage wipes, and modern txs).
pub fn load_shanghai_genesis() -> Genesis {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let genesis_path = manifest_dir.join("../../fixtures/genesis/l1.json");
    let raw = std::fs::read_to_string(&genesis_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", genesis_path.display()));
    let mut genesis: Genesis =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse genesis: {e}"));
    genesis.config.shanghai_time = Some(0);
    genesis.config.cancun_time = None;
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis
}

/// Builds a rich genesis with funded EOAs and a storage-writing/selfdestructing contract.
pub fn build_archive_genesis() -> (Genesis, Address, Address, Address) {
    let mut genesis = load_shanghai_genesis();
    let sender = addr_for(1);
    let receiver = addr_for(2);
    let contract = Address::from_low_u64_be(0x0000_0000_0000_4242);

    // Contract runtime bytecode:
    //   calldata byte 0 == 0xff -> SELFDESTRUCT(caller)
    //   otherwise: slot = calldataload(0), value = calldataload(32), SSTORE(slot, value), STOP
    let runtime = Bytes::from(vec![
        0x60, 0x00, 0x35, 0x60, 0xf8, 0x1c, 0x60, 0xff, 0x14, 0x60, 0x16,
        0x57, // if byte0==0xff goto 0x16
        0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00, // SSTORE(slot, val); STOP
        0x5b, 0x33, 0xff, // JUMPDEST; CALLER; SELFDESTRUCT
    ]);
    let mut initial_storage = BTreeMap::new();
    initial_storage.insert(U256::from(1u64), U256::from(0x1111u64));
    initial_storage.insert(U256::from(2u64), U256::from(0x2222u64));

    genesis.alloc.insert(
        sender,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(100u64) * U256::exp10(18),
            nonce: 0,
        },
    );
    genesis.alloc.insert(
        receiver,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(10u64) * U256::exp10(18),
            nonce: 0,
        },
    );
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            code: runtime,
            storage: initial_storage,
            balance: U256::from(5u64) * U256::exp10(18),
            nonce: 1,
        },
    );
    (genesis, sender, receiver, contract)
}

/// Signs a legacy transaction with deterministic key `seed`.
pub fn sign_legacy_tx(
    nonce: u64,
    to: TxKind,
    value: U256,
    data: Bytes,
    gas: u64,
    seed: u8,
) -> Transaction {
    let key = key_for(seed);
    let mut tx = LegacyTransaction {
        nonce,
        gas_price: U256::from(20_000_000_000u64),
        gas,
        to,
        value,
        data,
        ..Default::default()
    };
    let hash = keccak(tx.encode_payload_to_vec());
    let msg = secp256k1::Message::from_digest(hash.0);
    let (rec_id, sig) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&msg, &key)
        .serialize_compact();
    tx.r = U256::from_big_endian(&sig[..32]);
    tx.s = U256::from_big_endian(&sig[32..]);
    tx.v = U256::from(27u8 + u8::try_from(i32::from(rec_id)).expect("recovery id"));
    Transaction::LegacyTransaction(tx)
}

/// Builds and executes one valid block on `store` + `blockchain`, returning the sealed [`Block`].
pub async fn build_and_seal_block(
    store: &Store,
    blockchain: &Blockchain,
    parent: &BlockHeader,
    txs: Vec<Transaction>,
    coinbase: Address,
    timestamp_delta: u64,
) -> Block {
    let gas_limit = parent.gas_limit;
    let base_fee_per_gas = calculate_base_fee_per_gas(
        gas_limit,
        parent.gas_limit,
        parent.gas_used,
        parent.base_fee_per_gas.unwrap_or(1_000_000_000),
        ELASTICITY_MULTIPLIER,
    )
    .expect("valid base fee");
    let header = BlockHeader {
        parent_hash: parent.hash(),
        ommers_hash: *DEFAULT_OMMERS_HASH,
        number: parent.number + 1,
        timestamp: parent.timestamp + timestamp_delta,
        gas_limit,
        coinbase,
        base_fee_per_gas: Some(base_fee_per_gas),
        difficulty: U256::zero(),
        transactions_root: compute_transactions_root(&txs, &NativeCrypto),
        withdrawals_root: Some(*EMPTY_TRIE_HASH),
        ..Default::default()
    };
    let body = BlockBody {
        transactions: txs,
        ommers: Vec::new(),
        withdrawals: Some(Vec::new()),
    };
    let mut block = Block::new(header, body);
    let crypto: Arc<dyn ethrex_crypto::Crypto> = Arc::new(NativeCrypto);
    let vm_db =
        ethrex_blockchain::vm::StoreVmDatabase::new_read_only(store.clone(), parent.clone())
            .expect("open vm db for block build");
    let mut evm = Evm::new_for_l1(vm_db, crypto);
    let (exec, _) = evm.execute_block(&block).expect("execute synthetic block");
    let transitions = evm
        .get_state_transitions()
        .expect("extract state transitions");
    let (receipts_root, logs_bloom) =
        compute_receipts_root_and_logs_bloom(&exec.receipts, &NativeCrypto);
    block.header.gas_used = exec.receipts.last().map_or(0, |r| r.cumulative_gas_used);
    block.header.receipts_root = receipts_root;
    block.header.logs_bloom = logs_bloom;
    let mut root_calc = IntermediateStateRoots::new_for_parent_hash(
        store,
        parent.number,
        parent.hash(),
        parent.state_root,
    )
    .expect("intermediate root calc")
    .expect("parent state present");
    block.header.state_root = root_calc.apply(&transitions).expect("compute state_root");

    blockchain
        .add_block(block.clone())
        .unwrap_or_else(|e| panic!("add_block {}: {e}", block.header.number));
    let hash = block.hash();
    let num = block.header.number;
    store
        .forkchoice_update(vec![], num, hash, Some(num), Some(num))
        .await
        .expect("fcu synthetic block");
    block
}

/// Opens a [`Store`] with the given [`EngineType`] and [`ArchiveMode`] + sparse stride.
pub fn open_store_with_archive(
    dir: &Path,
    engine: EngineType,
    mode: ArchiveMode,
    sparse_stride: Option<u64>,
) -> (Store, Arc<RocksDbArchiveStore>) {
    let archive = Arc::new(
        RocksDbArchiveStore::open_with_options(
            dir.join("archive"),
            mode,
            TEST_BLOCK_CACHE,
            sparse_stride,
        )
        .expect("open archive store"),
    );
    let config = StoreConfig {
        archive: Some(archive.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    };
    let store = Store::new_with_config(dir.join("db"), engine, config).expect("open store");
    (store, archive)
}

/// Ensures RocksDB flat key-value tables are generated before executing blocks into an archive
/// (EthrexDB v6 is flat-native and returns immediately).
pub async fn ensure_flat_state_ready(store: &Store) {
    if store.flatkeyvalue_fully_generated().expect("fkv status") {
        return;
    }
    store
        .generate_flatkeyvalue()
        .expect("trigger flat-KV generation");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !store.flatkeyvalue_fully_generated().expect("fkv status") {
        assert!(
            std::time::Instant::now() < deadline,
            "flat-KV generation did not complete within 30s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

fn prove_path(root: H256, path: &[u8], proof: &[Vec<u8>]) -> Result<Option<Vec<u8>>, String> {
    let mut nodes = BTreeMap::new();
    for encoded in proof {
        let node = Node::decode(encoded).map_err(|e| format!("undecodable node: {e}"))?;
        nodes.insert(keccak(encoded), node);
    }
    let embedded =
        Trie::get_embedded_root(&nodes, root).map_err(|e| format!("proof lacks root: {e}"))?;
    Trie::new_temp_with_root(embedded)
        .get(path)
        .map_err(|e| format!("proof lacks path node: {e}"))
}

/// Verifies an [`AccountProof`] node-by-node against `expected_state_root` and returns the
/// decoded [`AccountState`] (or `None` for a proven non-existent account).
pub fn verify_account_proof_cryptographically(
    expected_state_root: H256,
    address: Address,
    proof: &AccountProof,
) -> Option<AccountState> {
    let key = keccak(address.to_fixed_bytes());
    let verified = prove_path(expected_state_root, key.as_bytes(), &proof.proof)
        .unwrap_or_else(|e| panic!("account proof failed for {address:#x}: {e}"));
    let decoded = verified.map(|rlp| {
        AccountState::decode(&rlp)
            .unwrap_or_else(|e| panic!("decode AccountState for {address:#x}: {e}"))
    });
    assert_eq!(
        decoded, proof.account,
        "proven AccountState mismatch for {address:#x}"
    );
    if let Some(st) = &decoded {
        for sp in &proof.storage_proof {
            let skey = keccak(sp.key.as_bytes());
            let s_verified = prove_path(st.storage_root, skey.as_bytes(), &sp.proof)
                .unwrap_or_else(|e| {
                    panic!(
                        "storage proof failed for {address:#x} slot {:#x}: {e}",
                        sp.key
                    )
                });
            let decoded_val = s_verified
                .map(|raw| U256::decode(&raw).expect("decode storage value"))
                .unwrap_or_default();
            assert_eq!(
                decoded_val, sp.value,
                "storage proof value mismatch for {address:#x} slot {:#x}",
                sp.key
            );
        }
    } else {
        for sp in &proof.storage_proof {
            assert_eq!(sp.value, U256::zero());
            assert!(sp.proof.is_empty());
        }
    }
    decoded
}

/// Snapshot of historical state at a single block number across watched accounts and slots.
#[derive(Debug, PartialEq)]
pub struct HistoricalBlockSnapshot {
    pub block_number: u64,
    pub state_root: H256,
    pub accounts: BTreeMap<Address, Option<AccountState>>,
    pub codes: BTreeMap<Address, Option<Bytes>>,
    pub storage: BTreeMap<(Address, H256), Option<U256>>,
}

/// Captures a complete historical state snapshot at `(block_number, state_root)`.
pub fn capture_historical_snapshot(
    store: &Store,
    block_number: u64,
    state_root: H256,
    watched_accounts: &[Address],
    watched_slots: &[(Address, H256)],
) -> HistoricalBlockSnapshot {
    let view = store
        .state_view_at(block_number, state_root)
        .unwrap_or_else(|e| panic!("state_view_at({block_number}): {e}"))
        .unwrap_or_else(|| panic!("state_view_at({block_number}) returned None"));
    let mut accounts = BTreeMap::new();
    let mut codes = BTreeMap::new();
    for &addr in watched_accounts {
        let info = view
            .account_info(addr)
            .unwrap_or_else(|e| panic!("account_info({addr:#x}) at {block_number}: {e}"));
        let code = info.as_ref().and_then(|i| {
            if i.code_hash == *EMPTY_KECCAK_HASH {
                None
            } else {
                store
                    .get_account_code(i.code_hash)
                    .expect("read account code")
                    .map(|c| Bytes::copy_from_slice(c.code()))
            }
        });
        accounts.insert(addr, info);
        codes.insert(addr, code);
    }
    let mut storage = BTreeMap::new();
    for &(addr, slot) in watched_slots {
        let val = view
            .storage_at(addr, slot)
            .unwrap_or_else(|e| panic!("storage_at({addr:#x}, {slot:#x}) at {block_number}: {e}"));
        storage.insert((addr, slot), val);
    }
    HistoricalBlockSnapshot {
        block_number,
        state_root,
        accounts,
        codes,
        storage,
    }
}

/// Executes a pre-built chain sequentially through `Blockchain::add_block` + `forkchoice_update`.
pub async fn replay_chain_sequential(store: &Store, blockchain: &Blockchain, blocks: &[Block]) {
    for block in blocks {
        blockchain
            .add_block(block.clone())
            .unwrap_or_else(|e| panic!("add_block {}: {e}", block.header.number));
        let hash = block.hash();
        let num = block.header.number;
        store
            .forkchoice_update(vec![], num, hash, Some(num), Some(num))
            .await
            .unwrap_or_else(|e| panic!("fcu {num}: {e}"));
    }
    store
        .wait_for_persistence_idle()
        .await
        .expect("wait_for_persistence_idle");
}
