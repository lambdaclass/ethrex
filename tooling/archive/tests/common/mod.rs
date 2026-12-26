//! Shared harness for the archive integration tests.
//!
//! Every test runs a RocksDB main store, whose commit threshold (128 blocks) a test can
//! actually cross, with a [`RocksDbArchiveStore`] attached, both in a temporary directory.

#![allow(dead_code)]

pub mod eras;
pub mod full_sync;

use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ethrex_archive::{ArchiveMode, RocksDbArchiveStore};
use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, Block, BlockBody, BlockHeader, Genesis},
    utils::keccak,
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    ArchiveBackend, ArchiveCommitLayer, EngineType, HistoricalStateView, MissingArchive, StateView,
    Store, StoreConfig, UpdateBatch, api::StorageReadView, error::StoreError, store::AccountProof,
};
use ethrex_trie::{Node, Trie};

/// Main-store block cache for tests: small, and skips the host memory detection.
const TEST_BLOCK_CACHE: usize = 64 * 1024 * 1024;

pub fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The execution-apis genesis: every fork through Prague active at genesis, with the
/// system contracts deployed.
pub fn load_genesis() -> Genesis {
    let file = File::open(workspace_root().join("fixtures/genesis/execution-api.json"))
        .expect("open genesis file");
    serde_json::from_reader(BufReader::new(file)).expect("deserialize genesis file")
}

/// Opens the main store at `dir/db` with the archive at `dir/archive` attached.
pub fn open_store(dir: &Path, mode: ArchiveMode) -> (Store, Arc<RocksDbArchiveStore>) {
    let archive =
        Arc::new(RocksDbArchiveStore::open(dir.join("archive"), mode).expect("open archive"));
    let config = StoreConfig {
        archive: Some(archive.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    };
    let store = Store::new_with_config(dir.join("db"), EngineType::RocksDB, config)
        .expect("open main store");
    (store, archive)
}

/// Opens the database of an archive node without its archive, as the tools that only read it, or
/// bring it a new archive, do.
pub fn without_archive() -> StoreConfig {
    StoreConfig {
        missing_archive: MissingArchive::Allow,
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    }
}

/// The real archive, recording every commit the store hands it: per commit, each block's
/// number and the number of keys its layer wrote (in full mode every key gets a pre-image).
#[derive(Debug)]
pub struct CountingArchive {
    pub archive: Arc<RocksDbArchiveStore>,
    commits: Mutex<Vec<Vec<(u64, usize)>>>,
}

impl CountingArchive {
    /// Per archive write, the blocks it carried with the keys each one wrote.
    pub fn commits(&self) -> Vec<Vec<(u64, usize)>> {
        self.commits.lock().expect("commits lock").clone()
    }
}

impl ArchiveBackend for CountingArchive {
    fn on_before_commit(
        &self,
        reorg_heights: Option<(u64, u64)>,
        layers: &[ArchiveCommitLayer],
        disk_edge_block: Option<u64>,
        irreversible_upto: Option<u64>,
    ) -> Result<(), StoreError> {
        self.archive
            .on_before_commit(reorg_heights, layers, disk_edge_block, irreversible_upto)?;
        let blocks = layers
            .iter()
            .map(|layer| {
                let keys = layer.account_trie_diff.len()
                    + layer.storage_trie_diff.len()
                    + layer.account_flat_diff.len()
                    + layer.storage_flat_diff.len();
                (layer.block_number, keys)
            })
            .collect();
        self.commits.lock().expect("commits lock").push(blocks);
        Ok(())
    }

    fn on_after_commit(&self, reorg_heights: Option<(u64, u64)>) -> Result<(), StoreError> {
        self.archive.on_after_commit(reorg_heights)
    }

    fn reconcile_to(
        &self,
        disk_edge_block: u64,
        disk_edge_hash: Option<H256>,
    ) -> Result<(), StoreError> {
        self.archive.reconcile_to(disk_edge_block, disk_edge_hash)
    }

    fn oldest_archived_block(&self) -> Result<Option<u64>, StoreError> {
        self.archive.oldest_archived_block()
    }

    fn highest_archived_block(&self) -> Result<Option<u64>, StoreError> {
        self.archive.highest_archived_block()
    }

    fn supports_proofs(&self) -> bool {
        self.archive.supports_proofs()
    }

    fn needs_trie_diffs(&self) -> bool {
        self.archive.needs_trie_diffs()
    }

    fn known_storage_slot_hashes(&self, hashed_address: H256) -> Result<Vec<H256>, StoreError> {
        self.archive.known_storage_slot_hashes(hashed_address)
    }

    fn has_historical_state(
        &self,
        block_number: u64,
        state_root: H256,
        disk_edge_block: u64,
        disk_edge_hash: Option<H256>,
        live_snapshot: &dyn StorageReadView,
    ) -> Result<bool, StoreError> {
        self.archive.has_historical_state(
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot,
        )
    }

    fn state_view(
        &self,
        block_number: u64,
        state_root: H256,
        disk_edge_block: u64,
        disk_edge_hash: Option<H256>,
        live_snapshot: Arc<dyn StorageReadView>,
    ) -> Result<Option<Box<dyn HistoricalStateView>>, StoreError> {
        self.archive.state_view(
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot,
        )
    }
}

/// [`new_node`] with the archive behind a [`CountingArchive`].
pub async fn new_counting_node(
    dir: &Path,
    mode: ArchiveMode,
    genesis: Genesis,
) -> (Store, Arc<CountingArchive>) {
    let counting = Arc::new(CountingArchive {
        archive: Arc::new(
            RocksDbArchiveStore::open(dir.join("archive"), mode).expect("open archive"),
        ),
        commits: Mutex::new(Vec::new()),
    });
    let config = StoreConfig {
        archive: Some(counting.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    };
    let mut store = Store::new_with_config(dir.join("db"), EngineType::RocksDB, config)
        .expect("open main store");
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    wait_for_flat_key_values(&store).await;
    (store, counting)
}

/// Opens a fresh node at `dir` on `genesis`, with flat key-value generation complete, as the
/// node initializer leaves it in archive mode.
pub async fn new_node(
    dir: &Path,
    mode: ArchiveMode,
    genesis: Genesis,
) -> (Store, Arc<RocksDbArchiveStore>) {
    let (mut store, archive) = open_store(dir, mode);
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    wait_for_flat_key_values(&store).await;
    (store, archive)
}

pub async fn wait_for_flat_key_values(store: &Store) {
    store
        .generate_flatkeyvalue()
        .expect("trigger flat-KV generation");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !store
        .flatkeyvalue_fully_generated()
        .expect("read flat-KV completion marker")
    {
        assert!(
            Instant::now() < deadline,
            "flat-KV generation did not finish within 60s"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Stores a block on top of `parent` whose state change is `updates`, built without
/// execution: the store computes the state root, the block carries it.
pub fn add_synthetic_block(
    store: &Store,
    parent: &BlockHeader,
    updates: &[ethrex_common::types::AccountUpdate],
) -> BlockHeader {
    add_synthetic_block_with_commit_depth(store, parent, updates, None)
}

/// [`add_synthetic_block`] through the single-canonical-chain path of full sync, block import
/// and state regeneration, which commits by depth instead of on forkchoice updates.
pub fn add_bulk_synthetic_block(
    store: &Store,
    parent: &BlockHeader,
    updates: &[ethrex_common::types::AccountUpdate],
) -> BlockHeader {
    add_synthetic_block_with_commit_depth(
        store,
        parent,
        updates,
        Some(ethrex_storage::DB_COMMIT_THRESHOLD),
    )
}

fn add_synthetic_block_with_commit_depth(
    store: &Store,
    parent: &BlockHeader,
    updates: &[ethrex_common::types::AccountUpdate],
    commit_depth: Option<usize>,
) -> BlockHeader {
    let list = store
        .apply_account_updates_batch(parent.hash(), updates)
        .expect("apply account updates")
        .expect("parent state available");
    let header = BlockHeader {
        number: parent.number + 1,
        parent_hash: parent.hash(),
        state_root: list.state_trie_hash,
        timestamp: parent.timestamp + 12,
        gas_limit: parent.gas_limit,
        ..Default::default()
    };
    let block = Block::new(header.clone(), BlockBody::default());
    store
        .store_block_updates(UpdateBatch {
            account_updates: list.state_updates,
            storage_updates: list.storage_updates,
            wiped_storages: list.wiped_storages,
            receipts: vec![(block.hash(), Vec::new())],
            blocks: vec![block],
            code_updates: list.code_updates,
            commit_depth,
            wait_for_flush: false,
        })
        .expect("store block");
    header
}

/// Makes `headers` canonical up to the last one and waits for the commits that triggers.
pub async fn make_canonical(store: &Store, headers: &[BlockHeader]) {
    let head = headers.last().expect("at least one header");
    let canonical = headers[..headers.len() - 1]
        .iter()
        .map(|header| (header.number, header.hash()))
        .collect();
    store
        .forkchoice_update(canonical, head.number, head.hash(), None, None)
        .await
        .expect("forkchoice update");
    store
        .wait_for_persistence_idle()
        .await
        .expect("wait for persistence");
}

/// Accounts and slots a test reads back at every block.
#[derive(Clone, Debug, Default)]
pub struct Tracked {
    pub accounts: Vec<Address>,
    pub slots: Vec<(Address, H256)>,
}

/// Everything [`Tracked`] names, read from one block's state.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub accounts: Vec<Option<AccountState>>,
    pub slots: Vec<Option<U256>>,
}

/// Reads `tracked` through `view`. A slot of an account that does not exist, or has an
/// empty storage trie, reads as unset.
pub fn snapshot(view: &StateView, tracked: &Tracked) -> Snapshot {
    let accounts = tracked
        .accounts
        .iter()
        .map(|address| view.account_state(*address).expect("read account"))
        .collect();
    let slots = tracked
        .slots
        .iter()
        .map(|(address, slot)| {
            let account = view.account_state(*address).expect("read account");
            match account {
                Some(account) if account.storage_root != ethrex_trie::EMPTY_TRIE_HASH => {
                    view.storage_at(*address, *slot).expect("read slot")
                }
                _ => None,
            }
        })
        .collect();
    Snapshot { accounts, slots }
}

/// Checks `proof` against `state_root` from its nodes alone: every node the walk needs must
/// be in the proof and hash to what its parent names. Returns the proven account (`None` for
/// a proof of absence) and the proven value of each storage slot.
pub fn verify_account_proof(
    state_root: H256,
    address: Address,
    proof: &AccountProof,
) -> (Option<AccountState>, Vec<U256>) {
    let account = verify_path(
        state_root,
        &proof.proof,
        keccak(address.to_fixed_bytes()).as_bytes(),
    )
    .map(|encoded| AccountState::decode(&encoded).expect("decode proven account"));
    assert_eq!(account, proof.account, "proof proves a different account");
    let values = proof
        .storage_proof
        .iter()
        .map(|slot_proof| {
            let Some(account) = &account else {
                assert!(slot_proof.proof.is_empty());
                assert!(slot_proof.value.is_zero());
                return U256::zero();
            };
            let value = verify_path(
                account.storage_root,
                &slot_proof.proof,
                keccak(slot_proof.key.to_fixed_bytes()).as_bytes(),
            )
            .map(|encoded| U256::decode(&encoded).expect("decode proven slot"))
            .unwrap_or_default();
            assert_eq!(value, slot_proof.value, "proof proves a different value");
            value
        })
        .collect();
    (account, values)
}

/// Walks `path` from `root` through the nodes of `proof` alone, every node checked against
/// the hash its parent names, and returns the value found there, if any.
pub fn verify_path(root: H256, proof: &[Vec<u8>], path: &[u8]) -> Option<Vec<u8>> {
    let nodes: BTreeMap<H256, Node> = proof
        .iter()
        .map(|encoded| {
            let node = Node::decode(encoded).expect("decode proof node");
            (
                node.compute_hash(&ethrex_crypto::NativeCrypto)
                    .finalize(&ethrex_crypto::NativeCrypto),
                node,
            )
        })
        .collect();
    let root = Trie::get_embedded_root(&nodes, root).expect("proof holds the root");
    Trie::new_temp_with_root(root)
        .get(path)
        .expect("proof holds every node on the path")
}

/// Encodes an account the way the state trie stores it.
pub fn encode_account(account: &AccountState) -> Vec<u8> {
    account.encode_to_vec()
}

/// Block number to header, for lookups by number.
pub type Headers = HashMap<u64, BlockHeader>;

/// Builds and executes blocks `parent.number + 1 ..= up_to` on top of `parent` with the
/// payload builder, including whatever transactions the mempool holds, and returns the
/// headers in ascending order.
///
/// `timestamp_step` tells forks apart: the beacon-roots system contract keys its ring
/// buffer by timestamp, so two forks built with different steps write different slots.
pub fn extend_chain(
    store: &Store,
    blockchain: &ethrex_blockchain::Blockchain,
    parent: &BlockHeader,
    up_to: u64,
    timestamp_step: u64,
) -> Vec<Block> {
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_common::types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER};

    let chain_config = store.get_chain_config();
    let mut parent = parent.clone();
    let mut built = Vec::new();
    while parent.number < up_to {
        let timestamp = parent.timestamp + timestamp_step;
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: chain_config
                .is_cancun_activated(timestamp)
                .then(|| H256::repeat_byte(parent.number as u8)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let payload = create_payload(&args, store, bytes::Bytes::new()).expect("create payload");
        let block = blockchain
            .build_payload(payload)
            .expect("build payload")
            .payload;
        blockchain.add_block(block.clone()).expect("execute block");
        blockchain
            .remove_block_transactions_from_pool(&block)
            .expect("prune mempool");
        parent = block.header.clone();
        built.push(block);
    }
    built
}

/// The beacon-roots system contract (EIP-4788).
pub const BEACON_ROOTS: Address = ethrex_common::H160([
    0x00, 0x0f, 0x3d, 0xf6, 0xd7, 0x32, 0x80, 0x7e, 0xf1, 0x31, 0x9f, 0xb7, 0xb8, 0xbb, 0x85, 0x22,
    0xd0, 0xbe, 0xac, 0x02,
]);
/// The block-hash history system contract (EIP-2935).
pub const HISTORY_STORAGE: Address = ethrex_common::H160([
    0x00, 0x00, 0xf9, 0x08, 0x27, 0xf1, 0xc5, 0x3a, 0x10, 0xcb, 0x7a, 0x02, 0x33, 0x5b, 0x17, 0x53,
    0x20, 0x00, 0x29, 0x35,
]);
/// Length of the beacon-roots ring buffer.
pub const BEACON_ROOTS_BUFFER: u64 = 8191;

/// The system-contract slots blocks with these timestamps and numbers write.
pub fn system_contract_slots(timestamps: &[u64], numbers: &[u64]) -> Vec<(Address, H256)> {
    let mut slots: Vec<(Address, H256)> = Vec::new();
    for timestamp in timestamps {
        let index = timestamp % BEACON_ROOTS_BUFFER;
        slots.push((BEACON_ROOTS, H256::from_low_u64_be(index)));
        slots.push((
            BEACON_ROOTS,
            H256::from_low_u64_be(index + BEACON_ROOTS_BUFFER),
        ));
    }
    for number in numbers {
        slots.push((
            HISTORY_STORAGE,
            H256::from_low_u64_be(number.saturating_sub(1) % BEACON_ROOTS_BUFFER),
        ));
    }
    slots.sort();
    slots.dedup();
    slots
}

/// Key of the account that sends the tests' transactions.
pub fn sender_key() -> secp256k1::SecretKey {
    secp256k1::SecretKey::from_slice(&[0x42; 32]).expect("valid key")
}

pub fn sender_address(key: &secp256k1::SecretKey) -> Address {
    let public =
        secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, key).serialize_uncompressed();
    Address::from_slice(&keccak(&public[1..]).as_bytes()[12..])
}

/// Signs an EIP-1559 transaction.
pub fn sign(
    mut tx: ethrex_common::types::EIP1559Transaction,
    key: &secp256k1::SecretKey,
) -> ethrex_common::types::Transaction {
    use ethrex_rlp::encode::PayloadRLPEncode;
    let mut payload = vec![0x02];
    payload.extend(tx.encode_payload_to_vec());
    let message = secp256k1::Message::from_digest(keccak(&payload).0);
    let (recovery_id, signature) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&message, key)
        .serialize_compact();
    tx.signature_r = U256::from_big_endian(&signature[..32]);
    tx.signature_s = U256::from_big_endian(&signature[32..]);
    tx.signature_y_parity = U256::from(i32::from(recovery_id));
    ethrex_common::types::Transaction::EIP1559Transaction(tx)
}

/// Sends `request` (`[method, params]`) over JSON-RPC and returns the whole response.
pub async fn rpc_response(
    context: &ethrex_rpc::RpcApiContext,
    request: &serde_json::Value,
) -> serde_json::Value {
    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": request[0], "params": request[1],
    });
    ethrex_rpc::test_utils::call_http(context, body.to_string()).await
}

/// Sends `request` (`[method, params]`) over JSON-RPC and returns its result, failing the
/// test on an error response.
pub async fn rpc_result(
    context: &ethrex_rpc::RpcApiContext,
    request: &serde_json::Value,
) -> serde_json::Value {
    let response = rpc_response(context, request).await;
    assert!(
        response.get("error").is_none(),
        "{} {} failed: {response}",
        request[0],
        request[1]
    );
    response["result"].clone()
}
