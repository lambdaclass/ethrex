#![forbid(unsafe_code)]

//! Cross-Backend Snap Sync Metamorphic Equivalence + Full-Block Multi-Tx Differential
//! Verification (`P0.G5`).
//!
//! Proves bit-for-bit consensus and storage equivalence across:
//! 1. **Real Snap Sync == Full Sync (EthrexDB v6 + `.lidx` + `CodeSlab` vs in-memory MPT & EthrexDB Full):**
//!    - Rich multi-block, multi-tx Prague chain (EOAs, storage-heavy contracts with writes &
//!      deletions, 4,200-slot large contract above the 4,096 streaming threshold, 32-slot medium
//!      contract above the 20-slot split threshold, small contracts, `CREATE`, `CREATE2`, EIP-6780
//!      same-tx `CREATE2`+`SELFDESTRUCT` empty account, pre-existing `SELFDESTRUCT`, EIP-7702
//!      delegation, withdrawals, EIP-4788/2935 system calls, and multiple unique bytecodes).
//!    - Brand-new empty `EthrexDbHybrid` v6 store synced via real production `Syncer::start_sync`
//!      (Phase 3 overlapped cold Snap/1 -> EthrexDB v6 + `.lidx` + `CodeSlab`) over localhost RLPx
//!      against the Reference in-memory MPT Full-Sync store, with positive Snap-specific diagnostics &
//!      headers-only pre-pivot proof (`has_block_body_sync(B1/B2) == false`, `B3 == true`).
//!    - Exhaustive verification: attached `.lidx` `LeafDirStats`, physical `CodeSlab` storage,
//!      direct `ACCOUNT_CODE_METADATA` + `get_account_code_no_cache` for EVERY live contract code
//!      hash, independent scratch MPT `state_root` & storage-trie recomputation, 100% world-state
//!      account map equality, and every non-zero & deleted storage slot.
//! 2. **Post-Snap Cold Restart + Live `newPayload` + Block-STM (`WarmedTxs`) + `build_payload` +
//!    Stateless Guest + Deep Multi-Block Reorg + Post-Restart Continuation Equivalence:**
//!    - Clean runtime drop & cold reopen from disk, verifying pivot root, attached `.lidx`,
//!      `CodeSlab`, bytecodes, and all 4,200 large-contract slots survive restart.
//!    - 4 subsequent live blocks (`B4..B7`) mutating & deleting snap-synced slots (including
//!      inside the 4,200-slot contract), deploying new `CREATE2` contracts, toggling EIP-7702
//!      delegation, verified across `add_block_pipeline` + explicit Block-STM `WarmedTxs`
//!      speculative pre-warm & reuse, `build_payload_with_transactions`, naive serial `add_block`
//!      on in-memory MPT reference, and `generate_witness_for_blocks` + `validate_blocks_statelessly`
//!      (+ negative 1-bit probe).
//!    - Multi-block reorg (`B4 -> B5..B7` reorged to `B4 -> C5..C8`) compared against BOTH a
//!      reorged in-memory MPT store AND a completely independent clean C-only in-memory MPT reference (which
//!      never executed `B5..B7`), verifying speculative `B7` canonical visibility prior to FCU,
//!      full winning lineage (`0..=8` + snapshots for `C5..C8`), second cold restart, and live
//!      continuation block `C9` on top of the restarted post-reorg store.
//! 3. **Chunked Snap/1 Multi-Range Proofs + Authenticated `GetTrieNodes` Delta Healing (`B2 -> B3`)
//!    + Amsterdam EIP-7928 / Snap/2 BAL Healing (`apply_bal_flat`) & Parallel BAL Equivalence:**
//!    - Exercises production Snap/1 server handlers (`process_account_range_request`,
//!      `process_storage_ranges_request` with 32 KiB budget forcing >= 8 verified chunked storage
//!      ranges across the 4,200-slot contract, `process_trie_nodes_request`, and
//!      `process_byte_codes_request`), verifies 100% completeness of B2's downloaded account &
//!      storage tries BEFORE advancing to B3, delta-heals mutated subtrees against B3, and
//!      reconstructs into `EthrexDbHybrid` v6 + `.lidx` via `snap2::reconstruct_and_verify`.
//!    - Exercises Amsterdam EIP-7928 `snap2::apply_bal_flat` across a partial `DownloadCursor`
//!      explicitly positioned so `STORAGE_RW_ADDR` slot-7 mutation & slot-8 deletion are applied
//!      by `apply_bal_flat` while an upper-keyspace contract is skipped, followed by live
//!      `add_block_pipeline_bal` + `validate_blocks_statelessly`.
//! 4. **Adversarial Byzantine Snap Proof, Bytecode, Incomplete/Forged Pivot, and BAL Rejection:**
//!    - Forged account & chunked storage proofs (`verify_range` / `verify_complete_range`),
//!      forged account & storage leaves + single-missing-slot incomplete pivot through
//!      `FlatState -> reconstruct_and_verify` (proving byte-identical preservation of `ethrexdb.dat`,
//!      `ethrexdb.dat.lidx`, durable head block, generation counter, and directory entries before
//!      and after cold reopen), wrong-hash bytecode rejection in `CodeSlab` with exact error check,
//!      cold-reopen absence, and valid-write positive control, plus tampered BAL rejection across
//!      BOTH `bal_healing::try_apply_bal_block` (with positive control & non-persistence check)
//!      AND `snap2::apply_bal_flat -> reconstruct_and_verify`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::requests::compute_requests_hash;
use ethrex_common::types::{
    AccountInfo, AccountState, Block, BlockBody, BlockHeader, Code, CodeMetadata,
    DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, Receipt, Transaction,
    Withdrawal, compute_receipts_root_and_logs_bloom, compute_transactions_root,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_guest_program::common::ExecutionError;
use ethrex_guest_program::l1::validate_blocks_statelessly;
use ethrex_p2p::network::P2PContext;
use ethrex_p2p::peer_handler::PeerHandler;
use ethrex_p2p::peer_table::{PeerTableServer, PeerTableServerProtocol as _};
use ethrex_p2p::rlpx::connection::server::PeerConnection;
use ethrex_p2p::rlpx::initiator::{RLPxInitiator, RlpxInitiatorProtocol as _};
use ethrex_p2p::rlpx::snap::{GetAccountRange, GetByteCodes, GetStorageRanges, GetTrieNodes};
use ethrex_p2p::snap::constants::{HASH_MAX, MIN_FULL_BLOCKS};
use ethrex_p2p::snap::{
    process_account_range_request, process_byte_codes_request, process_storage_ranges_request,
    process_trie_nodes_request,
};
use ethrex_p2p::sync::bal_healing::{ApplyBalError, try_apply_bal_block};
use ethrex_p2p::sync::snap2::{
    DownloadCursor, FlatState, HashRange, apply_bal_flat, reconstruct_and_verify,
};
use ethrex_p2p::sync::{SyncDiagnostics, SyncError, Syncer, validate_bytecodes};
use ethrex_p2p::types::{NetworkConfig, Node};
use ethrex_p2p::utils::{current_unix_time, public_key_from_signing_key};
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
    derive_create_address, encode_nested_call, encode_storage_rw_call, encode_u256,
    storage_rw_code, sweep_selfdestruct_bytecode,
};
use ethrex_storage::api::StorageBackend;
use ethrex_storage::api::tables::{ACCOUNT_CODE_METADATA, ACCOUNT_CODES, BODIES, HEADERS};
use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
use ethrex_storage::verification::Check;
use ethrex_storage::{
    ETHREXDB_CODE_FILENAME, ETHREXDB_PIVOT_MANIFEST_FILENAME, ETHREXDB_PREV_STATE_FILENAME,
    ETHREXDB_STATE_FILENAME, EngineType, Store, StoreConfig,
};
use ethrex_trie::{
    Nibbles, Node as TrieNodeEnum, NodeHash, NodeRef, Trie, verify_complete_range, verify_range,
};
use ethrex_vm::Evm;
use ethrex_vm::backends::VMType;
use ethrex_vm::backends::levm::{LEVM, WarmedTxs};
use secp256k1::SecretKey;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

const CREATE2_FACTORY_ADDR: Address = Address::repeat_byte(0x7a);
const MEDIUM_STORAGE_ADDR: Address = Address::repeat_byte(0x7b);
const LARGE_STORAGE_ADDR: Address = Address::repeat_byte(0x7c);

const EMPTY_EOA_ADDR: Address = Address::repeat_byte(0xee);
const WITHDRAWAL_ADDR_1: Address = Address::repeat_byte(0x91);
const WITHDRAWAL_ADDR_2: Address = Address::repeat_byte(0x92);
const WITHDRAWAL_ADDR_3: Address = Address::repeat_byte(0x93);
const WITHDRAWAL_ADDR_4: Address = Address::repeat_byte(0x94);
const COMPETING_FEE_RECIPIENT: Address = Address::repeat_byte(0xfd);
const ABSENT_CODE_HASH: H256 = H256::repeat_byte(0xde);

/// Exceeds EthrexDB v6's 4,096 large-contract streaming threshold AND forces multi-range
/// chunked storage proofs in Snap/1 while keeping test execution fast (< 15s total).
const LARGE_CONTRACT_INITIAL_SLOTS: u64 = 4_200;
/// Exceeds `V6_STORAGE_SPLIT_THRESHOLD = 20` without crossing the 4,096 large-contract threshold.
const MEDIUM_CONTRACT_INITIAL_SLOTS: u64 = 32;

const ETHREXDB_DATA_FILENAME: &str = "ethrexdb.dat";
const ETHREXDB_LIDX_FILENAME: &str = "ethrexdb.dat.lidx";
const SMALL_BLOCK_CACHE_BYTES: usize = 32 * 1024 * 1024;

fn small_store_config() -> StoreConfig {
    StoreConfig {
        history_cache_size: SMALL_BLOCK_CACHE_BYTES,
        ..Default::default()
    }
}

fn open_memory_store(path: &Path) -> Store {
    Store::new_with_config(path, EngineType::InMemory, small_store_config())
        .unwrap_or_else(|e| panic!("open in-memory MPT at {}: {e}", path.display()))
}

/// Fail closed if the caller's environment overrides managed EthrexDB sidecar paths so direct
/// `cargo test` invocations can never accidentally attach external `.code`/`.sflt`/`.lidx` paths.
fn assert_no_external_storage_path_overrides() {
    for var in [
        "ETHREXDB_CODE_SLAB_PATH",
        "ETHREXDB_SFLT_PATH",
        "ETHREXDB_LIDX_PATH",
    ] {
        assert!(
            std::env::var_os(var).is_none(),
            "external storage path override {var} must be unset for isolated EthrexDB soundness tests"
        );
    }
}

/// Open an `EthrexDbHybrid` v6 store while retaining a direct `Arc<EthrexDbHybridBackend>`
/// handle so tests can assert genuine in-memory `.lidx` attachment (`leaf_directory_stats()`).
fn open_hybrid_store(path: &Path) -> (Store, Arc<EthrexDbHybridBackend>) {
    assert_no_external_storage_path_overrides();
    let backend = Arc::new(
        EthrexDbHybridBackend::open(path, SMALL_BLOCK_CACHE_BYTES)
            .unwrap_or_else(|e| panic!("open EthrexDbHybridBackend at {}: {e}", path.display())),
    );
    let store = Store::from_backend_for_test(backend.clone(), path)
        .unwrap_or_else(|e| panic!("wrap EthrexDbHybrid Store at {}: {e}", path.display()));
    (store, backend)
}

/// Unique 13-byte runtime bytecode deployed by `CREATE2_FACTORY_ADDR` mode 0
/// (returns `0xc0ffee02`, distinct from `deployed_child_runtime_code`'s `0xdeadbeef`).
fn create2_child_runtime_code() -> Vec<u8> {
    vec![
        0x63, 0xc0, 0xff, 0xee, 0x02, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ]
}

/// 22-byte initcode returning `create2_child_runtime_code()`.
fn create2_child_initcode() -> [u8; 22] {
    let runtime = create2_child_runtime_code();
    assert_eq!(runtime.len(), 13);
    let mut initcode = [0u8; 22];
    initcode[0] = 0x6c; // PUSH13
    initcode[1..14].copy_from_slice(&runtime);
    initcode[14..22].copy_from_slice(&[0x60, 0x00, 0x52, 0x60, 0x0d, 0x60, 0x13, 0xf3]);
    initcode
}

/// Contract at `CREATE2_FACTORY_ADDR`:
/// - `calldata[0..32] == 0`: deploys `create2_child_initcode()` via `CREATE2` using
///   `salt = calldata[32..64]`, stores child address in slot 0 and `EXTCODEHASH(child)` in slot 1.
/// - `calldata[0..32] != 0`: deploys `sweep_selfdestruct_bytecode()` via `CREATE2` forwarding
///   `CALLVALUE` (EIP-6780 same-tx `CREATE2` + `SELFDESTRUCT` -> empty destroyed account!),
///   stores ephemeral address in slot 2.
fn create2_factory_code() -> Bytes {
    let persistent_init = create2_child_initcode();
    let ephemeral_init = sweep_selfdestruct_bytecode();
    let mut code = Vec::new();

    // mode = CALLDATALOAD(0); if mode == 0 jump to persistent
    code.extend_from_slice(&[0x60, 0x00, 0x35, 0x15, 0x61]);
    let patch_persistent = code.len();
    code.extend_from_slice(&[0x00, 0x00, 0x57]);

    // Ephemeral branch (mode != 0): MSTORE(0, ephemeral_init); CREATE2(value=CALLVALUE, offset=10, size=22, salt=CALLDATALOAD(32))
    code.push(0x75); // PUSH22
    code.extend_from_slice(&ephemeral_init);
    code.extend_from_slice(&[0x60, 0x00, 0x52]);
    // Stack top-to-bottom for CREATE2: [value, offset, size, salt]
    code.extend_from_slice(&[0x60, 0x20, 0x35, 0x60, 0x16, 0x60, 0x0a, 0x34, 0xf5]);
    code.extend_from_slice(&[0x60, 0x02, 0x55, 0x00]); // SSTORE(2, addr); STOP

    // Persistent branch (mode == 0): JUMPDEST
    let persistent_pc =
        u16::try_from(code.len()).unwrap_or_else(|e| panic!("create2 factory pc overflow: {e}"));
    let pc_bytes = persistent_pc.to_be_bytes();
    code[patch_persistent] = pc_bytes[0];
    code[patch_persistent + 1] = pc_bytes[1];
    code.push(0x5b); // JUMPDEST

    code.push(0x75); // PUSH22
    code.extend_from_slice(&persistent_init);
    code.extend_from_slice(&[0x60, 0x00, 0x52]);
    // Stack top-to-bottom for CREATE2: [value=0, offset=10, size=22, salt]
    code.extend_from_slice(&[0x60, 0x20, 0x35, 0x60, 0x16, 0x60, 0x0a, 0x60, 0x00, 0xf5]);
    // DUP1; SSTORE(0, child); EXTCODEHASH; SSTORE(1, code_hash); STOP
    code.extend_from_slice(&[0x80, 0x60, 0x00, 0x55, 0x3f, 0x60, 0x01, 0x55, 0x00]);

    Bytes::from(code)
}

fn encode_create2_call(mode: u64, salt: u64) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    out[0..32].copy_from_slice(&U256::from(mode).to_big_endian());
    out[32..64].copy_from_slice(&U256::from(salt).to_big_endian());
    out
}

fn derive_create2_address(sender: Address, salt: u64, initcode: &[u8]) -> Address {
    let mut buf = [0u8; 85];
    buf[0] = 0xff;
    buf[1..21].copy_from_slice(sender.as_bytes());
    buf[21..53].copy_from_slice(&U256::from(salt).to_big_endian());
    buf[53..85].copy_from_slice(keccak(initcode).as_bytes());
    let hash = keccak(buf);
    Address::from_slice(&hash.as_bytes()[12..])
}

/// Unique `storage_rw` bytecode tagged with an unreachable trailing marker so `MEDIUM_STORAGE_ADDR`,
/// `LARGE_STORAGE_ADDR`, and upper-keyspace Amsterdam contracts each carry a distinct `code_hash`.
fn tagged_storage_rw_code(tag: u8) -> Bytes {
    let mut code = storage_rw_code().to_vec();
    code.extend_from_slice(&[0xfe, 0x50, tag]);
    Bytes::from(code)
}

/// Verify BOTH on-disk `ethrexdb.dat.lidx` sidecar presence AND genuine in-memory `.lidx`
/// attachment via `EthrexDbHybridBackend::leaf_directory_stats()`.
fn assert_ethrexdb_lidx_attached(label: &str, datadir: &Path, backend: &EthrexDbHybridBackend) {
    let lidx_path = datadir.join(ETHREXDB_LIDX_FILENAME);
    let meta = std::fs::metadata(&lidx_path).unwrap_or_else(|e| {
        panic!(
            "{label}: expected EthrexDB .lidx sidecar at {} (run via `ETHREXDB_LIDX=1` / `make -C soundness backend-equiv`): {e}",
            lidx_path.display()
        )
    });
    assert!(
        meta.len() > 0,
        "{label}: EthrexDB .lidx sidecar {} is empty (0 bytes)",
        lidx_path.display()
    );
    let stats = backend.leaf_directory_stats().unwrap_or_else(|| {
        panic!(
            "{label}: EthrexDbHybridBackend::leaf_directory_stats() is None — .lidx sidecar is NOT attached in memory!"
        )
    });
    assert!(
        stats.leaf_count > 0 && stats.memory_bytes > 0,
        "{label}: attached .lidx LeafDirStats must report non-zero leaves & memory (got {stats:?})"
    );
}

/// Fail-closed check ensuring zero temporary Snap Sync staging, scratch, backup, or manifest files
/// remain in `dir`.
fn assert_no_snap_leftovers(label: &str, dir: &Path) {
    for forbidden_dir in [
        "snap1_trie_scratch",
        "snap1_flat_staging",
        "snap2_flat_staging",
    ] {
        let p = dir.join(forbidden_dir);
        assert!(
            !p.exists(),
            "{label}: leftover snap directory {} found",
            p.display()
        );
    }
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{label}: read_dir({}) failed: {e}", dir.display()));
    for entry_res in entries {
        let entry = entry_res
            .unwrap_or_else(|e| panic!("{label}: read_dir entry error in {}: {e}", dir.display()));
        let name = entry.file_name();
        let s = name.to_string_lossy();
        assert!(
            s.as_ref() != ETHREXDB_PIVOT_MANIFEST_FILENAME
                && s.as_ref() != ETHREXDB_PREV_STATE_FILENAME
                && !s.starts_with(ETHREXDB_PIVOT_MANIFEST_FILENAME)
                && !s.starts_with(ETHREXDB_PREV_STATE_FILENAME)
                && !s.starts_with(&format!("{ETHREXDB_STATE_FILENAME}.staging."))
                && !s.contains(".staging.")
                && !s.contains(".prev")
                && !s.contains(".tmp."),
            "{label}: leftover staging/backup/manifest file found in {}: {s}",
            dir.display()
        );
    }
}

fn list_sorted_dir_names(label: &str, dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{label}: read_dir({}) failed: {e}", dir.display()));
    let mut names = Vec::new();
    for entry_res in entries {
        let entry = entry_res
            .unwrap_or_else(|e| panic!("{label}: read_dir entry error in {}: {e}", dir.display()));
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    names
}

fn file_keccak(label: &str, path: &Path) -> H256 {
    let bytes = std::fs::read(path)
        .unwrap_or_else(|e| panic!("{label}: read file {}: {e}", path.display()));
    keccak(&bytes)
}

fn build_p2p_context(key_byte: u8, store: Store) -> P2PContext {
    let signer = SecretKey::from_byte_array(&[key_byte; 32])
        .unwrap_or_else(|e| panic!("test secret key {key_byte}: {e}"));
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap_or_else(|e| panic!("bind localhost ephemeral port: {e}"))
        .local_addr()
        .unwrap_or_else(|e| panic!("ephemeral local_addr: {e}"))
        .port();
    let node = Node::new(
        Ipv4Addr::LOCALHOST.into(),
        port,
        port,
        public_key_from_signing_key(&signer),
    );
    let table = PeerTableServer::spawn(node.node_id(), 16, store.clone());
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    P2PContext::new(
        node.clone(),
        NetworkConfig::from_node(&node),
        TaskTracker::new(),
        signer,
        table,
        store,
        blockchain,
        "ethrex/p0g5-snap-metamorphic".into(),
        None,
        1000,
        100.0,
    )
    .unwrap_or_else(|e| panic!("construct P2PContext: {e}"))
}

async fn serve_localhost_rlpx(context: P2PContext, listener: tokio::net::TcpListener) {
    let admission = Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        let Ok((stream, peer_addr)) = listener.accept().await else {
            break;
        };
        let Ok(permit) = admission.clone().try_acquire_owned() else {
            continue;
        };
        let _ = PeerConnection::spawn_as_receiver(context.clone(), peer_addr, stream, permit);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct BlockCommitSnapshot {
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

async fn capture_block_snapshot(
    store: &Store,
    block: &Block,
    watched_accounts: &[Address],
    watched_slots: &[(Address, H256)],
) -> BlockCommitSnapshot {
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
        "canonical hash at height {block_num} diverged"
    );

    let hash_key = expected_hash.encode_to_vec();
    let raw_header = store
        .read(HEADERS, hash_key.clone())
        .unwrap_or_else(|e| panic!("read HEADERS {expected_hash:#x}: {e}"))
        .unwrap_or_else(|| panic!("HEADERS missing for {expected_hash:#x}"));
    assert_eq!(keccak(&raw_header), expected_hash);
    let stored_header = BlockHeader::decode(&raw_header)
        .unwrap_or_else(|e| panic!("decode header {expected_hash:#x}: {e}"));
    assert_eq!(stored_header, block.header);

    let raw_body = store
        .read(BODIES, hash_key)
        .unwrap_or_else(|e| panic!("read BODIES {expected_hash:#x}: {e}"))
        .unwrap_or_else(|| panic!("BODIES missing for {expected_hash:#x}"));
    let stored_body = BlockBody::decode(&raw_body)
        .unwrap_or_else(|e| panic!("decode body {expected_hash:#x}: {e}"));
    assert_eq!(stored_body, block.body);

    let computed_txs_root = compute_transactions_root(&stored_body.transactions, &NativeCrypto);
    assert_eq!(computed_txs_root, stored_header.transactions_root);

    let receipts = store
        .get_receipts_for_block(&expected_hash)
        .await
        .unwrap_or_else(|e| panic!("get_receipts_for_block {block_num}: {e}"));
    assert_eq!(receipts.len(), stored_body.transactions.len());
    let (computed_receipts_root, computed_logs_bloom) =
        compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
    assert_eq!(computed_receipts_root, stored_header.receipts_root);
    assert_eq!(computed_logs_bloom, stored_header.logs_bloom);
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
    BlockCommitSnapshot {
        block_hash: expected_hash,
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

/// Collect EVERY account from an EthrexDB v6 store's inline-Merkle tree.
fn collect_ethrexdb_all_accounts(label: &str, store: &Store) -> BTreeMap<H256, AccountState> {
    let mut accounts = BTreeMap::new();
    let visited = store
        .visit_inline_merkle_v2_accounts(&mut |acct_hash, state| {
            let prev = accounts.insert(acct_hash, state);
            assert!(
                prev.is_none(),
                "{label}: duplicate account hash {acct_hash:#x} in inline-Merkle v2 scan"
            );
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{label}: visit_inline_merkle_v2_accounts: {e}"));
    assert!(
        visited,
        "{label}: store did not report inline-Merkle v2 account scan"
    );
    accounts
}

/// Collect EVERY account from a in-memory MPT store's MPT at `state_root`.
fn collect_memory_all_accounts(
    label: &str,
    store: &Store,
    state_root: H256,
) -> BTreeMap<H256, AccountState> {
    let mut accounts = BTreeMap::new();
    let iter = store
        .iter_accounts(state_root)
        .unwrap_or_else(|e| panic!("{label}: memory iter_accounts({state_root:#x}): {e}"));
    for (acct_hash, state) in iter {
        let prev = accounts.insert(acct_hash, state);
        assert!(
            prev.is_none(),
            "{label}: duplicate account hash {acct_hash:#x} in in-memory MPT trie"
        );
    }
    accounts
}

/// Independently recompute the Yellow Paper MPT `state_root` from scratch in an ephemeral
/// in-memory `ethrex_trie::Trie` (proving `state_root` is NOT merely a cached header).
fn recompute_account_mpt_from_scratch(accounts: &BTreeMap<H256, AccountState>) -> H256 {
    let mut trie = Trie::empty_in_memory();
    for (&acct_hash, state) in accounts {
        trie.insert(acct_hash.0.to_vec(), state.encode_to_vec())
            .unwrap_or_else(|e| panic!("scratch account trie insert {acct_hash:#x}: {e}"));
    }
    trie.hash_no_commit(&NativeCrypto)
}

/// Independently recompute a contract's storage MPT root from scratch from `(slot_hash, val)`.
fn recompute_storage_mpt_from_scratch(slots: &BTreeMap<H256, U256>) -> H256 {
    if slots.is_empty() {
        return *EMPTY_TRIE_HASH;
    }
    let mut trie = Trie::empty_in_memory();
    for (&slot_hash, &val) in slots {
        assert!(
            !val.is_zero(),
            "storage trie must never contain zero values"
        );
        trie.insert(slot_hash.0.to_vec(), val.encode_to_vec())
            .unwrap_or_else(|e| panic!("scratch storage trie insert {slot_hash:#x}: {e}"));
    }
    trie.hash_no_commit(&NativeCrypto)
}

/// Verify hash-addressed physical `CodeSlab` residency for EVERY live contract code hash:
/// 1. Queries the live in-memory MPT `ACCOUNT_CODES` column family directly via
///    `ethrexdb_backend.begin_locked(ACCOUNT_CODES)` (which delegates straight to in-memory MPT without
///    CodeSlab fallback and avoids competing `open_read_only` handles racing against in-memory MPT
///    background compaction!) and proves `ACCOUNT_CODES` has `None` for EVERY live `code_hash`.
/// 2. Queries `ethrexdb_backend.get_raw_code_typed` + `get_pinned_with(ACCOUNT_CODE_METADATA)`
///    for EVERY live `code_hash` and asserts exact byte-for-byte, length, and keccak match.
/// 3. Verifies the managed `ethrexdb.code` file is large enough for a record per live bytecode. Bytecode
///    is compressed there, so its own length is no lower bound.
fn assert_codeslab_hash_addressed_residency(
    label: &str,
    ethrexdb_dir: &Path,
    ethrexdb_backend: &EthrexDbHybridBackend,
    live_codes: &BTreeMap<H256, Bytes>,
) {
    let serial_mpt_codes_view = ethrexdb_backend
        .begin_locked(ACCOUNT_CODES)
        .unwrap_or_else(|e| panic!("{label}: ethrexdb_backend.begin_locked(ACCOUNT_CODES): {e}"));

    for (&code_hash, expected_bytes) in live_codes {
        // 1. Prove in-memory MPT `ACCOUNT_CODES` CF holds NONE of the live bytecodes (zero fallback!).
        let serial_mpt_entry = serial_mpt_codes_view
            .get(code_hash.as_bytes())
            .unwrap_or_else(|e| panic!("{label}: serial_mpt ACCOUNT_CODES({code_hash:#x}): {e}"));
        assert!(
            serial_mpt_entry.is_none(),
            "{label}: live bytecode {code_hash:#x} unexpectedly persisted in in-memory MPT ACCOUNT_CODES instead of CodeSlab-only storage"
        );

        // 2. Hash-addressed lookup through `EthrexDbHybridBackend` MUST serve exact bytes & len
        //    directly from `CodeSlab` (since in-memory MPT `ACCOUNT_CODES` was just proved empty!).
        let raw_opt = ethrexdb_backend
            .get_raw_code_typed(&code_hash.0)
            .unwrap_or_else(|| {
                panic!("{label}: get_raw_code_typed returned None (CodeSlab disabled!)")
            })
            .unwrap_or_else(|e| panic!("{label}: get_raw_code_typed({code_hash:#x}): {e}"))
            .unwrap_or_else(|| {
                panic!("{label}: CodeSlab missing live bytecode for hash {code_hash:#x}")
            });
        assert_eq!(
            raw_opt.len(),
            expected_bytes.len(),
            "{label}: CodeSlab bytecode length mismatch for {code_hash:#x}"
        );
        assert_eq!(
            raw_opt.as_ref(),
            expected_bytes.as_ref(),
            "{label}: CodeSlab bytecode bytes mismatch for {code_hash:#x}"
        );
        assert_eq!(
            keccak(&raw_opt),
            code_hash,
            "{label}: CodeSlab bytecode keccak mismatch for {code_hash:#x}"
        );

        let mut seen_meta = None;
        let found_meta = ethrexdb_backend
            .get_pinned_with(ACCOUNT_CODE_METADATA, code_hash.as_bytes(), &mut |b| {
                seen_meta = Some(b.to_vec());
            })
            .unwrap_or_else(|e| {
                panic!("{label}: get_pinned_with(ACCOUNT_CODE_METADATA, {code_hash:#x}): {e}")
            });
        assert!(
            found_meta,
            "{label}: CodeSlab ACCOUNT_CODE_METADATA missing for {code_hash:#x}"
        );
        assert_eq!(
            seen_meta.as_deref(),
            Some((expected_bytes.len() as u64).to_be_bytes().as_slice()),
            "{label}: CodeSlab ACCOUNT_CODE_METADATA length mismatch for {code_hash:#x}"
        );
    }

    let slab_meta = std::fs::metadata(ethrexdb_dir.join(ETHREXDB_CODE_FILENAME))
        .unwrap_or_else(|e| panic!("{label}: stat ethrexdb.code: {e}"));
    // File header, and per record its header, a tag and at least one byte.
    let least = 64 + live_codes.len() as u64 * (40 + 4 + 1);
    assert!(
        slab_meta.len() >= least,
        "{label}: ethrexdb.code file size ({}) too small for {} live bytecodes ({least})",
        slab_meta.len(),
        live_codes.len()
    );
}

/// Exhaustive bit-identical equivalence oracle comparing an `EthrexDbHybrid` v6 store against a
/// Reference in-memory MPT Full-Sync store (and optionally a Reference EthrexDB Full-Sync store).
///
/// Proves:
/// 1. `verify_inline_merkle_v2() == Some(state_root)` AND live `.lidx` attachment (`leaf_directory_stats()`).
/// 2. 100% world-state account equality (`BTreeMap<H256, AccountState>`) across in-memory MPT Full Sync,
///    Snap EthrexDB, and (when provided) EthrexDB Full Sync.
/// 3. Exhaustive storage slot equivalence for EVERY non-empty storage-bearing account in world
///    state (including genesis allocations & EIP-4788/2935 system contracts, ZERO omissions!)
///    across all stores, plus bottom-up independent scratch MPT recomputation (recomputed storage
///    roots -> synthesized accounts -> recomputed `state_root` without trusting stored roots!).
/// 4. Explicit zero/deleted storage slot verification (`slot_preimages`) across flat & height APIs.
/// 5. Hash-addressed physical `CodeSlab` residency (with in-memory MPT `ACCOUNT_CODES` proved empty!),
///    direct persisted `ACCOUNT_CODE_METADATA`, and `verify_account_code_integrity` for EVERY
///    distinct non-empty `code_hash` in world state.
#[allow(clippy::too_many_arguments)]
async fn assert_full_state_bit_identical(
    label: &str,
    ethrexdb_dir: &Path,
    ethrexdb_backend: &EthrexDbHybridBackend,
    ethrexdb_store: &Store,
    serial_mpt_store: &Store,
    full_ethrexdb: Option<(&Store, &EthrexDbHybridBackend)>,
    block_num: u64,
    expected_state_root: H256,
    watched_addresses: &[Address],
    slot_preimages: &BTreeMap<Address, Vec<H256>>,
    expected_present_codes: &[(&str, H256, &[u8])],
) {
    // 1. EthrexDB v6 inline-Merkle self-verification + attached .lidx + CodeSlab attachment.
    assert_ethrexdb_lidx_attached(label, ethrexdb_dir, ethrexdb_backend);
    assert_ethrexdb_code_slab_attached(label, ethrexdb_dir, ethrexdb_store);
    assert_eq!(
        ethrexdb_store.inline_merkle_v2_head_root(),
        Some(expected_state_root),
        "{label}: inline_merkle_v2_head_root diverged"
    );
    assert_eq!(
        ethrexdb_store
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("{label}: verify_inline_merkle_v2: {e}")),
        Some(expected_state_root),
        "{label}: full disk verify_inline_merkle_v2 diverged"
    );

    // 2. 100% world-state account map equality across in-memory MPT trie, EthrexDB Snap, and EthrexDB Full.
    let serial_mpt_accounts =
        collect_memory_all_accounts(label, serial_mpt_store, expected_state_root);
    let snap_accounts = collect_ethrexdb_all_accounts(label, ethrexdb_store);
    assert!(
        !serial_mpt_accounts.is_empty(),
        "{label}: reference world state must be non-empty"
    );
    assert_eq!(
        snap_accounts, serial_mpt_accounts,
        "{label}: 100% world-state AccountState map diverged between EthrexDB v6 and in-memory MPT Full Sync"
    );
    if let Some((full_edb, _)) = full_ethrexdb {
        assert_eq!(
            full_edb
                .verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("{label}: full_edb verify_inline_merkle_v2: {e}")),
            Some(expected_state_root),
            "{label}: full_edb verify_inline_merkle_v2 diverged"
        );
        let full_edb_accounts = collect_ethrexdb_all_accounts(label, full_edb);
        assert_eq!(
            snap_accounts, full_edb_accounts,
            "{label}: 100% world-state AccountState map diverged between EthrexDB Snap and EthrexDB Full Sync"
        );
    }

    // 3. Exhaustive three-way storage equivalence for EVERY non-empty storage-bearing account in
    //    world state (including genesis allocations & EIP-4788/2935 system contracts!) + bottom-up
    //    scratch MPT recomputation (recomputed storage roots -> synthesized accounts -> state_root).
    let snap_raw_view = ethrexdb_backend
        .begin_snapshot_read()
        .unwrap_or_else(|e| panic!("{label}: ethrexdb begin_snapshot_read: {e}"));
    let full_edb_raw_view = full_ethrexdb.map(|(_, b)| {
        b.begin_snapshot_read()
            .unwrap_or_else(|e| panic!("{label}: full_edb begin_snapshot_read: {e}"))
    });
    let mut synthesized_accounts = BTreeMap::new();
    let mut non_empty_storage_accounts_checked = 0usize;
    for (&acct_hash, &ref_acct) in &serial_mpt_accounts {
        let recomputed_storage_root = if ref_acct.storage_root == *EMPTY_TRIE_HASH {
            *EMPTY_TRIE_HASH
        } else {
            non_empty_storage_accounts_checked += 1;
            let iter = serial_mpt_store
                .iter_storage_from(expected_state_root, acct_hash, H256::zero())
                .unwrap_or_else(|e| {
                    panic!("{label}: serial_mpt iter_storage_from({acct_hash:#x}): {e}")
                })
                .unwrap_or_else(|| {
                    panic!("{label}: serial_mpt missing non-empty storage trie for {acct_hash:#x}")
                });
            let mut snap_slots = BTreeMap::new();
            for (slot_hash, ref_val) in iter {
                let snap_val = snap_raw_view
                    .get_flat_storage_typed(&acct_hash.0, &slot_hash.0)
                    .unwrap_or_else(|| {
                        panic!("{label}: ethrexdb get_flat_storage_typed unsupported")
                    })
                    .unwrap_or_else(|e| {
                        panic!("{label}: ethrexdb flat slot({acct_hash:#x}, {slot_hash:#x}): {e}")
                    })
                    .filter(|v| !v.is_zero());
                assert_eq!(
                    snap_val,
                    Some(ref_val),
                    "{label}: ethrexdb flat storage diverged from in-memory MPT trie at ({acct_hash:#x}, {slot_hash:#x})"
                );
                if let Some(full_view) = &full_edb_raw_view {
                    let full_val = full_view
                        .get_flat_storage_typed(&acct_hash.0, &slot_hash.0)
                        .unwrap_or_else(|| {
                            panic!("{label}: full_edb get_flat_storage_typed unsupported")
                        })
                        .unwrap_or_else(|e| {
                            panic!(
                                "{label}: full_edb flat slot({acct_hash:#x}, {slot_hash:#x}): {e}"
                            )
                        })
                        .filter(|v| !v.is_zero());
                    assert_eq!(
                        full_val,
                        Some(ref_val),
                        "{label}: ethrexdb full-sync flat storage diverged at ({acct_hash:#x}, {slot_hash:#x})"
                    );
                }
                snap_slots.insert(slot_hash, ref_val);
            }
            assert!(
                !snap_slots.is_empty(),
                "{label}: non-empty storage_root account {acct_hash:#x} had 0 slots"
            );
            let recomputed = recompute_storage_mpt_from_scratch(&snap_slots);
            assert_eq!(
                recomputed, ref_acct.storage_root,
                "{label}: independently recomputed storage root disagreed for account {acct_hash:#x}"
            );
            recomputed
        };
        let mut synth = snap_accounts[&acct_hash];
        synth.storage_root = recomputed_storage_root;
        synthesized_accounts.insert(acct_hash, synth);
    }
    assert!(
        non_empty_storage_accounts_checked > 0,
        "{label}: expected at least one non-empty storage-bearing account in world state"
    );
    let bottom_up_state_root = recompute_account_mpt_from_scratch(&synthesized_accounts);
    assert_eq!(
        bottom_up_state_root, expected_state_root,
        "{label}: bottom-up independent scratch MPT state_root (from recomputed storage roots) disagreed with pivot state_root"
    );

    // 4. Flat state_view_no_cache + get_account_info parity for every watched address.
    let edb_view = ethrexdb_store
        .state_view_no_cache(expected_state_root)
        .unwrap_or_else(|e| panic!("{label}: ethrexdb state_view_no_cache: {e}"))
        .unwrap_or_else(|| {
            panic!("{label}: ethrexdb missing state_view for {expected_state_root:#x}")
        });
    let serial_mpt_view = serial_mpt_store
        .state_view_no_cache(expected_state_root)
        .unwrap_or_else(|e| panic!("{label}: serial_mpt state_view_no_cache: {e}"))
        .unwrap_or_else(|| {
            panic!("{label}: serial_mpt missing state_view for {expected_state_root:#x}")
        });
    let full_edb_view = full_ethrexdb.map(|(s, _)| {
        s.state_view_no_cache(expected_state_root)
            .unwrap_or_else(|e| panic!("{label}: full_edb state_view_no_cache: {e}"))
            .unwrap_or_else(|| {
                panic!("{label}: full_edb missing state_view for {expected_state_root:#x}")
            })
    });

    for &addr in watched_addresses {
        let acct_hash = keccak(addr.as_bytes());
        let expected_trie_state = serial_mpt_accounts.get(&acct_hash).copied();
        let edb_flat = edb_view
            .account_state(addr)
            .unwrap_or_else(|e| panic!("{label}: edb flat account_state({addr:?}): {e}"));
        let serial_mpt_flat = serial_mpt_view
            .account_state(addr)
            .unwrap_or_else(|e| panic!("{label}: serial_mpt flat account_state({addr:?}): {e}"));
        assert_eq!(
            edb_flat, expected_trie_state,
            "{label}: ethrexdb flat state_view disagreed with trie for {addr:?}"
        );
        assert_eq!(
            serial_mpt_flat, expected_trie_state,
            "{label}: memory flat state_view disagreed with trie for {addr:?}"
        );
        if let Some(full_v) = &full_edb_view {
            let full_flat = full_v
                .account_state(addr)
                .unwrap_or_else(|e| panic!("{label}: full_edb flat account_state({addr:?}): {e}"));
            assert_eq!(
                full_flat, expected_trie_state,
                "{label}: full_edb flat state_view disagreed with trie for {addr:?}"
            );
        }

        let edb_info = ethrexdb_store
            .get_account_info(block_num, addr)
            .await
            .unwrap_or_else(|e| panic!("{label}: edb get_account_info({addr:?}): {e}"));
        let serial_mpt_info = serial_mpt_store
            .get_account_info(block_num, addr)
            .await
            .unwrap_or_else(|e| panic!("{label}: serial_mpt get_account_info({addr:?}): {e}"));
        assert_eq!(
            edb_info, serial_mpt_info,
            "{label}: get_account_info diverged for {addr:?}"
        );
    }

    // 5. Explicit non-zero AND deleted storage slot verification (`slot_preimages`) across flat
    //    state views, height-indexed `get_storage_at`, and in-memory MPT trie (ensuring SSTORE-0 /
    //    SELFDESTRUCT deletions return None/0 across all three backends).
    for (&addr, slots) in slot_preimages {
        let acct_hash = keccak(addr.as_bytes());
        let mut serial_mpt_trie_slots = BTreeMap::new();
        if let Some(iter) = serial_mpt_store
            .iter_storage_from(expected_state_root, acct_hash, H256::zero())
            .unwrap_or_else(|e| panic!("{label}: serial_mpt iter_storage_from({addr:?}): {e}"))
        {
            for (slot_hash, val) in iter {
                serial_mpt_trie_slots.insert(slot_hash, val);
            }
        }

        let mut edb_reconstructed_slots = BTreeMap::new();
        for (idx, &slot) in slots.iter().enumerate() {
            let slot_hash = keccak(slot.as_bytes());
            let edb_flat_val = edb_view
                .storage_at(addr, slot)
                .unwrap_or_else(|e| {
                    panic!("{label}: edb view.storage_at({addr:?}, {slot:#x}): {e}")
                })
                .filter(|v| !v.is_zero());
            let serial_mpt_trie_val = serial_mpt_trie_slots.get(&slot_hash).copied();

            assert_eq!(
                edb_flat_val, serial_mpt_trie_val,
                "{label}: ethrexdb flat storage diverged from in-memory MPT trie at ({addr:?}, {slot:#x})"
            );
            if let Some(full_v) = &full_edb_view {
                let full_flat_val = full_v
                    .storage_at(addr, slot)
                    .unwrap_or_else(|e| {
                        panic!("{label}: full_edb view.storage_at({addr:?}, {slot:#x}): {e}")
                    })
                    .filter(|v| !v.is_zero());
                assert_eq!(
                    full_flat_val, serial_mpt_trie_val,
                    "{label}: full_edb flat storage diverged from in-memory MPT trie at ({addr:?}, {slot:#x})"
                );
            }
            // Cross-check height-indexed `get_storage_at` + in-memory MPT flat view on all small/medium
            // contracts and boundary/mutated/deleted slots of the 4,200-slot contract.
            if slots.len() <= 64
                || idx < 8
                || idx + 16 >= slots.len()
                || matches!(idx + 1, 2048 | 4096 | 4097)
            {
                let edb_api_val = ethrexdb_store
                    .get_storage_at(block_num, addr, slot)
                    .unwrap_or_else(|e| {
                        panic!("{label}: edb get_storage_at({addr:?}, {slot:#x}): {e}")
                    })
                    .filter(|v| !v.is_zero());
                let serial_mpt_flat_val = serial_mpt_view
                    .storage_at(addr, slot)
                    .unwrap_or_else(|e| {
                        panic!("{label}: serial_mpt view.storage_at({addr:?}, {slot:#x}): {e}")
                    })
                    .filter(|v| !v.is_zero());
                assert_eq!(
                    edb_api_val, serial_mpt_trie_val,
                    "{label}: ethrexdb get_storage_at diverged from in-memory MPT trie at ({addr:?}, {slot:#x})"
                );
                assert_eq!(
                    serial_mpt_flat_val, serial_mpt_trie_val,
                    "{label}: memory flat storage diverged from in-memory MPT trie at ({addr:?}, {slot:#x})"
                );
            }
            if let Some(v) = edb_flat_val {
                edb_reconstructed_slots.insert(slot_hash, v);
            }
        }
        assert_eq!(
            edb_reconstructed_slots, serial_mpt_trie_slots,
            "{label}: EthrexDB reconstructed non-zero slot set diverged from in-memory MPT trie for {addr:?}"
        );
    }

    // 6. Full bytecode & direct persisted `ACCOUNT_CODE_METADATA` completeness BEFORE calling
    //    `validate_bytecodes` (so metadata reads cannot piggyback on code cache warmed by
    //    `validate_bytecodes`). Covers EVERY distinct non-empty `code_hash` in world state!
    assert_code_and_metadata_parity(
        label,
        ethrexdb_store,
        serial_mpt_store,
        expected_present_codes,
        &[ABSENT_CODE_HASH],
    );
    let all_live_code_hashes: BTreeSet<H256> = snap_accounts
        .values()
        .map(|s| s.code_hash)
        .filter(|h| *h != *EMPTY_KECCAK_HASH)
        .collect();
    assert!(
        !all_live_code_hashes.is_empty(),
        "{label}: expected at least one non-empty contract code hash in world state"
    );
    let mut live_codes_map = BTreeMap::new();
    for code_hash in all_live_code_hashes {
        let serial_mpt_code = serial_mpt_store
            .get_account_code_no_cache(code_hash)
            .unwrap_or_else(|e| {
                panic!("{label}: serial_mpt get_account_code_no_cache({code_hash:#x}): {e}")
            })
            .unwrap_or_else(|| panic!("{label}: serial_mpt missing live code {code_hash:#x}"));
        let expected_len = serial_mpt_code.code().len() as u64;
        // Direct backend `ACCOUNT_CODE_METADATA` check (zero cache bypass) for EVERY live code hash!
        let raw_meta = ethrexdb_store
            .read(ACCOUNT_CODE_METADATA, code_hash.as_bytes().to_vec())
            .unwrap_or_else(|e| {
                panic!("{label}: direct ACCOUNT_CODE_METADATA({code_hash:#x}): {e}")
            })
            .unwrap_or_else(|| {
                panic!(
                    "{label}: missing persisted ACCOUNT_CODE_METADATA for live code {code_hash:#x}"
                )
            });
        let meta_bytes: [u8; 8] = raw_meta.as_slice().try_into().unwrap_or_else(|_| {
            panic!(
                "{label}: malformed ACCOUNT_CODE_METADATA len {} for {code_hash:#x}",
                raw_meta.len()
            )
        });
        assert_eq!(
            u64::from_be_bytes(meta_bytes),
            expected_len,
            "{label}: persisted ACCOUNT_CODE_METADATA length mismatch for live code {code_hash:#x}"
        );
        assert_eq!(
            ethrexdb_store
                .get_code_metadata(code_hash)
                .unwrap_or_else(|e| panic!("{label}: get_code_metadata({code_hash:#x}): {e}")),
            Some(CodeMetadata {
                length: expected_len
            }),
            "{label}: get_code_metadata mismatch for live code {code_hash:#x}"
        );
        let edb_code = ethrexdb_store
            .get_account_code_no_cache(code_hash)
            .unwrap_or_else(|e| {
                panic!("{label}: edb get_account_code_no_cache({code_hash:#x}): {e}")
            })
            .unwrap_or_else(|| panic!("{label}: edb missing live code {code_hash:#x}"));
        assert_eq!(
            edb_code.code(),
            serial_mpt_code.code(),
            "{label}: uncached bytecode bytes diverged for live code {code_hash:#x}"
        );
        assert!(
            ethrexdb_store
                .verify_account_code_integrity(code_hash)
                .unwrap_or_else(|e| panic!(
                    "{label}: verify_account_code_integrity({code_hash:#x}): {e}"
                )),
            "{label}: code integrity check failed for live code {code_hash:#x}"
        );
        live_codes_map.insert(code_hash, Bytes::copy_from_slice(serial_mpt_code.code()));
    }

    // Hash-addressed physical CodeSlab residency check (in-memory MPT `ACCOUNT_CODES` proved empty +
    // exact byte/length/hash lookup through `CodeSlab`).
    ethrexdb_store
        .flush_all_cfs()
        .unwrap_or_else(|e| panic!("{label}: flush_all_cfs: {e}"));
    ethrexdb_store
        .flush_code_slab()
        .unwrap_or_else(|e| panic!("{label}: flush_code_slab: {e}"));
    assert_codeslab_hash_addressed_residency(
        label,
        ethrexdb_dir,
        ethrexdb_backend,
        &live_codes_map,
    );

    assert!(
        validate_bytecodes(ethrexdb_store.clone(), expected_state_root),
        "{label}: validate_bytecodes failed on EthrexDB v6"
    );
}

async fn assert_stateless_guest_and_negative_probe(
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

    let mut corrupted = blocks.to_vec();
    let last = corrupted
        .last_mut()
        .unwrap_or_else(|| panic!("{label}: blocks must be non-empty"));
    let orig_hash = last.hash();
    let mut bad_root = last.header.state_root.0;
    bad_root[0] ^= 0x01;
    last.header.state_root = H256::from(bad_root);
    last.header.hash = Default::default();
    assert_ne!(last.hash(), orig_hash);
    match validate_blocks_statelessly(&corrupted, witness, Arc::new(NativeCrypto)) {
        Err(ExecutionError::InvalidFinalStateTrie) => {}
        Ok(()) => panic!("{label}: stateless guest VACUOUSLY ACCEPTED corrupted state_root"),
        Err(other) => {
            panic!("{label}: expected ExecutionError::InvalidFinalStateTrie, got: {other:?}")
        }
    }
}

struct PragueSnapCorpus {
    genesis: Genesis,
    /// Pre-pivot blocks `B1 -> B2 -> B3` (pivot = `B3`).
    pre_pivot: Vec<Block>,
    /// Post-snap live blocks `B4 -> B5 -> B6 -> B7` extending `B3`.
    post_snap: Vec<Block>,
    /// Inputs to reconstruct `B4` via `build_payload_with_transactions`.
    b4_args: BuildPayloadArgs,
    b4_txs: Vec<Transaction>,
    /// Competing post-snap fork `C5 -> C6 -> C7 -> C8` branching from `B4` (reorgs out `B5..B7`).
    reorg_branch: Vec<Block>,
    /// Post-second-restart continuation block `C9` extending `C8`.
    post_reorg_continuation: Block,
    watched_addresses: Vec<Address>,
    watched_slots: Vec<(Address, H256)>,
    slot_preimages: BTreeMap<Address, Vec<H256>>,
    pivot_codes: Vec<(&'static str, H256, Vec<u8>)>,
    ephemeral_create2_addr: Address,
    create2_child_salt1: Address,
    create2_child_salt2: Address,
    create2_child_salt3: Address,
    create2_child_fork_c: Address,
    deployed_create_child: Address,
    delegated_eoa: Address,
}

impl PragueSnapCorpus {
    fn pivot(&self) -> &Block {
        &self.pre_pivot[2]
    }

    fn pivot_code_refs(&self) -> Vec<(&str, H256, &[u8])> {
        self.pivot_codes
            .iter()
            .map(|(name, hash, bytes)| (*name, *hash, bytes.as_slice()))
            .collect()
    }
}

fn build_prague_snap_genesis(accounts: &[TestAccount]) -> Genesis {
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
    genesis.alloc.insert(
        CREATE2_FACTORY_ADDR,
        GenesisAccount {
            code: create2_factory_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );

    let medium_storage: BTreeMap<U256, U256> = (1..=MEDIUM_CONTRACT_INITIAL_SLOTS)
        .map(|i| (U256::from(i), U256::from(0x000a_0000u64 + i)))
        .collect();
    genesis.alloc.insert(
        MEDIUM_STORAGE_ADDR,
        GenesisAccount {
            code: tagged_storage_rw_code(0x01),
            storage: medium_storage,
            balance: U256::from(10_000u64),
            nonce: 1,
        },
    );

    let large_storage: BTreeMap<U256, U256> = (1..=LARGE_CONTRACT_INITIAL_SLOTS)
        .map(|i| (U256::from(i), U256::from(0x000b_0000u64 + i)))
        .collect();
    genesis.alloc.insert(
        LARGE_STORAGE_ADDR,
        GenesisAccount {
            code: tagged_storage_rw_code(0x02),
            storage: large_storage,
            balance: U256::from(20_000u64),
            nonce: 1,
        },
    );

    genesis
}

fn make_payload_args(
    parent: H256,
    timestamp: u64,
    fee_recipient: Address,
    random_byte: u8,
    withdrawals: Vec<Withdrawal>,
    beacon_byte: u8,
    slot_number: Option<u64>,
) -> BuildPayloadArgs {
    BuildPayloadArgs {
        parent,
        timestamp,
        fee_recipient,
        random: H256::repeat_byte(random_byte),
        withdrawals: Some(withdrawals),
        beacon_root: Some(H256::repeat_byte(beacon_byte)),
        slot_number,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    }
}

/// Build the immutable rich Prague corpus once per test binary (on a dedicated 8 MiB stack)
/// so all 4 tests share identical deterministic ground-truth blocks without rebuilding the
/// 4,200-slot genesis trie 4 separate times.
fn shared_prague_snap_corpus() -> Arc<PragueSnapCorpus> {
    static CORPUS: OnceLock<Arc<PragueSnapCorpus>> = OnceLock::new();
    Arc::clone(CORPUS.get_or_init(|| {
        std::thread::Builder::new()
            .name("p0g5-corpus-builder".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap_or_else(|e| panic!("corpus builder runtime: {e}"));
                Arc::new(rt.block_on(build_prague_snap_corpus()))
            })
            .unwrap_or_else(|e| panic!("spawn corpus builder thread: {e}"))
            .join()
            .unwrap_or_else(|_| panic!("corpus builder thread panicked"))
    }))
}

async fn build_prague_snap_corpus() -> PragueSnapCorpus {
    let s0 = TestAccount::from_seed_byte(1);
    let s1 = TestAccount::from_seed_byte(2);
    let s2 = TestAccount::from_seed_byte(3);
    let s3 = TestAccount::from_seed_byte(4);
    let delegated = TestAccount::from_seed_byte(5);
    let accounts = [
        s0.clone(),
        s1.clone(),
        s2.clone(),
        s3.clone(),
        delegated.clone(),
    ];
    let genesis = build_prague_snap_genesis(&accounts);
    let chain_id = genesis.config.chain_id;

    let mut builder_store =
        Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("builder store: {e}"));
    builder_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("builder add_initial_state: {e}"));
    let builder_bc = Blockchain::default_with_store(builder_store.clone());

    let genesis_header = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"));
    let genesis_hash = genesis_header.hash();

    // Fresh timestamps so real Syncer snap sync never treats pivot B3 as stale.
    let base_ts = current_unix_time()
        .saturating_sub(180)
        .max(genesis_header.timestamp.saturating_add(12));

    let deployed_create_child = derive_create_address(CODE_FACTORY_ADDR, 1);
    let persistent_init = create2_child_initcode();
    let ephemeral_init = sweep_selfdestruct_bytecode();
    let create2_child_salt1 = derive_create2_address(CREATE2_FACTORY_ADDR, 1, &persistent_init);
    let create2_child_salt2 = derive_create2_address(CREATE2_FACTORY_ADDR, 2, &persistent_init);
    let create2_child_salt3 = derive_create2_address(CREATE2_FACTORY_ADDR, 3, &persistent_init);
    let create2_child_fork_c = derive_create2_address(CREATE2_FACTORY_ADDR, 0xc5, &persistent_init);
    let ephemeral_create2_addr = derive_create2_address(CREATE2_FACTORY_ADDR, 99, &ephemeral_init);

    // --- B1 ---
    let auth_delegate = sign_eip7702_authorization(&delegated, chain_id, STORAGE_RW_ADDR, 0);
    let b1_txs = vec![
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
        // EIP-6780 same-tx CREATE+SELFDESTRUCT and pre-existing SELFDESTRUCT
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
        // CREATE child via CODE_FACTORY_ADDR
        s2.sign_eip1559(
            chain_id,
            2,
            CODE_FACTORY_ADDR,
            U256::zero(),
            vec![0u8; 32],
            1_000_000,
        ),
        // CREATE2 persistent child (salt 1) + CREATE2 ephemeral SELFDESTRUCT (salt 99)
        s3.sign_eip1559(
            chain_id,
            0,
            CREATE2_FACTORY_ADDR,
            U256::zero(),
            encode_create2_call(0, 1),
            1_000_000,
        ),
        s3.sign_eip1559(
            chain_id,
            1,
            CREATE2_FACTORY_ADDR,
            U256::from(750u64),
            encode_create2_call(1, 99),
            1_000_000,
        ),
        // EIP-7702 SetCode delegation + SSTORE in delegated EOA storage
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
        // Mutate & delete slots inside MEDIUM_STORAGE_ADDR and LARGE_STORAGE_ADDR
        s3.sign_eip1559(
            chain_id,
            2,
            MEDIUM_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 15, 0x1515),
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            3,
            MEDIUM_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 16, 0), // delete slot 16 -> 0
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            4,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0x1111_0001),
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            5,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 4097, 0x4097_0001),
            500_000,
        ),
    ];
    let b1_args = make_payload_args(
        genesis_hash,
        base_ts,
        FEE_RECIPIENT,
        0x11,
        vec![Withdrawal {
            index: 0,
            validator_index: 1,
            address: WITHDRAWAL_ADDR_1,
            amount: 1_500_000,
        }],
        0xa1,
        None,
    );
    let b1_tpl = create_payload(&b1_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B1: {e}"));
    let b1 = builder_bc
        .build_payload_with_transactions(b1_tpl, b1_txs)
        .unwrap_or_else(|e| panic!("build B1: {e}"))
        .payload;
    builder_bc
        .add_block(b1.clone())
        .unwrap_or_else(|e| panic!("builder add B1: {e}"));

    // --- B2 ---
    let b2_txs = vec![
        s0.sign_eip1559(
            chain_id,
            4,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 8, 0),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            3,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 2048, 0),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            3,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 4201, 0x4201_0002),
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            6,
            MEDIUM_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 33, 0x3333),
            500_000,
        ),
        s0.sign_eip1559(
            chain_id,
            5,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(create2_child_salt1),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            4,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(ephemeral_create2_addr),
            500_000,
        ),
    ];
    let b2_args = make_payload_args(
        b1.hash(),
        base_ts + 12,
        FEE_RECIPIENT,
        0x22,
        vec![Withdrawal {
            index: 1,
            validator_index: 2,
            address: WITHDRAWAL_ADDR_2,
            amount: 2_500_000,
        }],
        0xa2,
        None,
    );
    let b2_tpl = create_payload(&b2_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B2: {e}"));
    let b2 = builder_bc
        .build_payload_with_transactions(b2_tpl, b2_txs)
        .unwrap_or_else(|e| panic!("build B2: {e}"))
        .payload;
    builder_bc
        .add_block(b2.clone())
        .unwrap_or_else(|e| panic!("builder add B2: {e}"));

    // --- B3 (Snap Sync Pivot!) ---
    let b3_txs = vec![
        s0.sign_eip1559(
            chain_id,
            6,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 8, 0xbeef),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            5,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 4096, 0x4096_beef),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            4,
            MEDIUM_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0),
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            7,
            CREATE2_FACTORY_ADDR,
            U256::zero(),
            encode_create2_call(0, 2),
            1_000_000,
        ),
    ];
    let b3_args = make_payload_args(
        b2.hash(),
        base_ts + 24,
        FEE_RECIPIENT,
        0x33,
        vec![Withdrawal {
            index: 2,
            validator_index: 3,
            address: WITHDRAWAL_ADDR_3,
            amount: 3_500_000,
        }],
        0xa3,
        None,
    );
    let b3_tpl = create_payload(&b3_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B3: {e}"));
    let b3 = builder_bc
        .build_payload_with_transactions(b3_tpl, b3_txs)
        .unwrap_or_else(|e| panic!("build B3: {e}"))
        .payload;
    builder_bc
        .add_block(b3.clone())
        .unwrap_or_else(|e| panic!("builder add B3: {e}"));

    // --- Post-snap live blocks B4 -> B5 -> B6 -> B7 (multi-sender parallel + conflict mix!) ---
    let b4_txs = vec![
        s0.sign_eip1559(
            chain_id,
            7,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 4097, 0x10),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            6,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 2048, 0x2048_cafe),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            5,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 7, 0x05),
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            8,
            CREATE2_FACTORY_ADDR,
            U256::zero(),
            encode_create2_call(0, 3),
            1_000_000,
        ),
        // Additional independent & cross-sender txs to exercise Block-STM speculative capture & reuse
        s0.sign_eip1559(
            chain_id,
            8,
            create2_child_salt1,
            U256::from(111u64),
            vec![],
            200_000,
        ),
        s1.sign_eip1559(
            chain_id,
            7,
            MEDIUM_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 15, 0x01),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            6,
            TRANSIENT_BOX_ADDR,
            U256::zero(),
            encode_u256(0xb400),
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            9,
            create2_child_salt2,
            U256::from(222u64),
            vec![],
            200_000,
        ),
    ];
    let b4_args = make_payload_args(
        b3.hash(),
        base_ts + 36,
        FEE_RECIPIENT,
        0x44,
        vec![Withdrawal {
            index: 3,
            validator_index: 4,
            address: WITHDRAWAL_ADDR_4,
            amount: 4_500_000,
        }],
        0xa4,
        None,
    );
    let b4_tpl = create_payload(&b4_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B4: {e}"));
    let b4 = builder_bc
        .build_payload_with_transactions(b4_tpl, b4_txs.clone())
        .unwrap_or_else(|e| panic!("build B4: {e}"))
        .payload;
    builder_bc
        .add_block(b4.clone())
        .unwrap_or_else(|e| panic!("builder add B4: {e}"));

    // Clone a separate InMemory fork builder right at B4 to build competing branch C5..C9!
    let mut fork_store =
        Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("fork builder store: {e}"));
    fork_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("fork add_initial_state: {e}"));
    let fork_bc = Blockchain::default_with_store(fork_store.clone());
    for blk in [&b1, &b2, &b3, &b4] {
        fork_bc
            .add_block(blk.clone())
            .unwrap_or_else(|e| panic!("fork builder replay block {}: {e}", blk.header.number));
    }

    // B5: delete large slot 4200, write large slot 4202, clear EIP-7702 delegation
    let auth_clear = sign_eip7702_authorization(&delegated, chain_id, Address::zero(), 1);
    let b5_txs = vec![
        s0.sign_eip1559(
            chain_id,
            9,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 4200, 0),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            8,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 4202, 0x4202_0005),
            500_000,
        ),
        sign_eip7702_tx(
            &s2,
            chain_id,
            7,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(delegated.address),
            500_000,
            vec![auth_clear],
        ),
    ];
    let b5_args = make_payload_args(
        b4.hash(),
        base_ts + 48,
        FEE_RECIPIENT,
        0x55,
        vec![],
        0xa5,
        None,
    );
    let b5_tpl = create_payload(&b5_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B5: {e}"));
    let b5 = builder_bc
        .build_payload_with_transactions(b5_tpl, b5_txs)
        .unwrap_or_else(|e| panic!("build B5: {e}"))
        .payload;
    builder_bc
        .add_block(b5.clone())
        .unwrap_or_else(|e| panic!("builder add B5: {e}"));

    // B6: write STORAGE_RW slot 100, re-delegate delegated -> CODE_FACTORY_ADDR, delete medium slot 32
    let auth_redelegate = sign_eip7702_authorization(&delegated, chain_id, CODE_FACTORY_ADDR, 2);
    let b6_txs = vec![
        s0.sign_eip1559(
            chain_id,
            10,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 100, 0xb600),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            9,
            MEDIUM_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 32, 0),
            500_000,
        ),
        sign_eip7702_tx(
            &s3,
            chain_id,
            10,
            CODE_FACTORY_ADDR,
            U256::zero(),
            encode_code_probe_call(delegated.address),
            500_000,
            vec![auth_redelegate],
        ),
    ];
    let b6_args = make_payload_args(
        b5.hash(),
        base_ts + 60,
        FEE_RECIPIENT,
        0x66,
        vec![],
        0xa6,
        None,
    );
    let b6_tpl = create_payload(&b6_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B6: {e}"));
    let b6 = builder_bc
        .build_payload_with_transactions(b6_tpl, b6_txs)
        .unwrap_or_else(|e| panic!("build B6: {e}"))
        .payload;
    builder_bc
        .add_block(b6.clone())
        .unwrap_or_else(|e| panic!("builder add B6: {e}"));

    // B7: delete large slot 1, write large slot 4203, write STORAGE_RW slot 101
    let b7_txs = vec![
        s0.sign_eip1559(
            chain_id,
            11,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            10,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 4203, 0x4203_0007),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            8,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 101, 0xb701),
            500_000,
        ),
    ];
    let b7_args = make_payload_args(
        b6.hash(),
        base_ts + 72,
        FEE_RECIPIENT,
        0x77,
        vec![],
        0xa7,
        None,
    );
    let b7_tpl = create_payload(&b7_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload B7: {e}"));
    let b7 = builder_bc
        .build_payload_with_transactions(b7_tpl, b7_txs)
        .unwrap_or_else(|e| panic!("build B7: {e}"))
        .payload;

    // --- Competing fork C5 -> C6 -> C7 -> C8 -> C9 from B4 (reorgs out B5..B7!) ---
    let c5_txs = vec![
        s0.sign_eip1559(
            chain_id,
            9,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 200, 0xc500),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            8,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 4204, 0x0042_04c5),
            500_000,
        ),
        s3.sign_eip1559(
            chain_id,
            10,
            CREATE2_FACTORY_ADDR,
            U256::zero(),
            encode_create2_call(0, 0xc5),
            1_000_000,
        ),
    ];
    let c5_args = make_payload_args(
        b4.hash(),
        base_ts + 48,
        COMPETING_FEE_RECIPIENT,
        0xc5,
        vec![],
        0xe5,
        None,
    );
    let c5_tpl = create_payload(&c5_args, &fork_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload C5: {e}"));
    let c5 = fork_bc
        .build_payload_with_transactions(c5_tpl, c5_txs)
        .unwrap_or_else(|e| panic!("build C5: {e}"))
        .payload;
    fork_bc
        .add_block(c5.clone())
        .unwrap_or_else(|e| panic!("fork add C5: {e}"));

    let c6_txs = vec![
        s0.sign_eip1559(
            chain_id,
            10,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0x0011_11c6),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            7,
            MEDIUM_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 32, 0x0032_32c6),
            500_000,
        ),
    ];
    let c6_args = make_payload_args(
        c5.hash(),
        base_ts + 60,
        COMPETING_FEE_RECIPIENT,
        0xc6,
        vec![],
        0xe6,
        None,
    );
    let c6_tpl = create_payload(&c6_args, &fork_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload C6: {e}"));
    let c6 = fork_bc
        .build_payload_with_transactions(c6_tpl, c6_txs)
        .unwrap_or_else(|e| panic!("build C6: {e}"))
        .payload;
    fork_bc
        .add_block(c6.clone())
        .unwrap_or_else(|e| panic!("fork add C6: {e}"));

    let c7_txs = vec![s1.sign_eip1559(
        chain_id,
        9,
        LARGE_STORAGE_ADDR,
        U256::zero(),
        encode_storage_rw_call(0, 4200, 0x0042_00c7),
        500_000,
    )];
    let c7_args = make_payload_args(
        c6.hash(),
        base_ts + 72,
        COMPETING_FEE_RECIPIENT,
        0xc7,
        vec![],
        0xe7,
        None,
    );
    let c7_tpl = create_payload(&c7_args, &fork_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload C7: {e}"));
    let c7 = fork_bc
        .build_payload_with_transactions(c7_tpl, c7_txs)
        .unwrap_or_else(|e| panic!("build C7: {e}"))
        .payload;
    fork_bc
        .add_block(c7.clone())
        .unwrap_or_else(|e| panic!("fork add C7: {e}"));

    let c8_txs = vec![
        s0.sign_eip1559(
            chain_id,
            11,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 200, 0x08),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            8,
            create2_child_fork_c,
            U256::from(222u64),
            vec![],
            200_000,
        ),
    ];
    let c8_args = make_payload_args(
        c7.hash(),
        base_ts + 84,
        COMPETING_FEE_RECIPIENT,
        0xc8,
        vec![],
        0xe8,
        None,
    );
    let c8_tpl = create_payload(&c8_args, &fork_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload C8: {e}"));
    let c8 = fork_bc
        .build_payload_with_transactions(c8_tpl, c8_txs)
        .unwrap_or_else(|e| panic!("build C8: {e}"))
        .payload;
    fork_bc
        .add_block(c8.clone())
        .unwrap_or_else(|e| panic!("fork add C8: {e}"));

    // C9: post-second-restart live continuation block mutating reorged large & small slots!
    let c9_txs = vec![
        s0.sign_eip1559(
            chain_id,
            12,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 200, 0x01),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            10,
            LARGE_STORAGE_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 4204, 0x01),
            500_000,
        ),
    ];
    let c9_args = make_payload_args(
        c8.hash(),
        base_ts + 96,
        COMPETING_FEE_RECIPIENT,
        0xc9,
        vec![],
        0xe9,
        None,
    );
    let c9_tpl = create_payload(&c9_args, &fork_store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload C9: {e}"));
    let c9 = fork_bc
        .build_payload_with_transactions(c9_tpl, c9_txs)
        .unwrap_or_else(|e| panic!("build C9: {e}"))
        .payload;

    let watched_addresses = vec![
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
        CREATE2_FACTORY_ADDR,
        MEDIUM_STORAGE_ADDR,
        LARGE_STORAGE_ADDR,
        deployed_create_child,
        create2_child_salt1,
        create2_child_salt2,
        create2_child_salt3,
        create2_child_fork_c,
        ephemeral_create2_addr,
        EMPTY_EOA_ADDR,
        FEE_RECIPIENT,
        COMPETING_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_1,
        WITHDRAWAL_ADDR_2,
        WITHDRAWAL_ADDR_3,
        WITHDRAWAL_ADDR_4,
    ];

    let watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(100)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(101)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(200)),
        (NESTED_CALLER_ADDR, H256::from_low_u64_be(0)),
        (NESTED_CALLER_ADDR, H256::from_low_u64_be(1)),
        (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(0)),
        (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(1)),
        (CREATE_DESTRUCT_ADDR, H256::from_low_u64_be(0)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(0)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(1)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(2)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(3)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(4)),
        (CREATE2_FACTORY_ADDR, H256::from_low_u64_be(0)),
        (CREATE2_FACTORY_ADDR, H256::from_low_u64_be(1)),
        (CREATE2_FACTORY_ADDR, H256::from_low_u64_be(2)),
        (delegated.address, H256::from_low_u64_be(9)),
        (MEDIUM_STORAGE_ADDR, H256::from_low_u64_be(1)),
        (MEDIUM_STORAGE_ADDR, H256::from_low_u64_be(15)),
        (MEDIUM_STORAGE_ADDR, H256::from_low_u64_be(16)),
        (MEDIUM_STORAGE_ADDR, H256::from_low_u64_be(32)),
        (MEDIUM_STORAGE_ADDR, H256::from_low_u64_be(33)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(1)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(2048)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(4096)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(4097)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(4200)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(4201)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(4202)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(4203)),
        (LARGE_STORAGE_ADDR, H256::from_low_u64_be(4204)),
    ];

    let mut slot_preimages: BTreeMap<Address, Vec<H256>> = BTreeMap::new();
    slot_preimages.insert(
        STORAGE_RW_ADDR,
        [7u64, 8, 100, 101, 200]
            .into_iter()
            .map(H256::from_low_u64_be)
            .collect(),
    );
    slot_preimages.insert(
        NESTED_CALLER_ADDR,
        [0u64, 1].into_iter().map(H256::from_low_u64_be).collect(),
    );
    slot_preimages.insert(
        TRANSIENT_BOX_ADDR,
        [0u64, 1].into_iter().map(H256::from_low_u64_be).collect(),
    );
    slot_preimages.insert(CREATE_DESTRUCT_ADDR, vec![H256::from_low_u64_be(0)]);
    slot_preimages.insert(
        CODE_FACTORY_ADDR,
        (0u64..=4).map(H256::from_low_u64_be).collect(),
    );
    slot_preimages.insert(
        CREATE2_FACTORY_ADDR,
        (0u64..=2).map(H256::from_low_u64_be).collect(),
    );
    slot_preimages.insert(delegated.address, vec![H256::from_low_u64_be(9)]);
    slot_preimages.insert(
        MEDIUM_STORAGE_ADDR,
        (1u64..=33).map(H256::from_low_u64_be).collect(),
    );
    slot_preimages.insert(
        LARGE_STORAGE_ADDR,
        (1u64..=4204).map(H256::from_low_u64_be).collect(),
    );

    let mut delegation_designator = vec![0xef, 0x01, 0x00];
    delegation_designator.extend_from_slice(STORAGE_RW_ADDR.as_bytes());
    let child_code = deployed_child_runtime_code();
    let create2_child_code = create2_child_runtime_code();
    let factory_code = code_factory_code().to_vec();
    let c2_factory_code = create2_factory_code().to_vec();
    let medium_code = tagged_storage_rw_code(0x01).to_vec();
    let large_code = tagged_storage_rw_code(0x02).to_vec();
    let rw_code = storage_rw_code().to_vec();

    let pivot_codes = vec![
        ("storage_rw", keccak(&rw_code), rw_code),
        ("medium_storage", keccak(&medium_code), medium_code),
        ("large_storage", keccak(&large_code), large_code),
        ("code_factory", keccak(&factory_code), factory_code),
        ("create2_factory", keccak(&c2_factory_code), c2_factory_code),
        ("deployed_create_child", keccak(&child_code), child_code),
        (
            "deployed_create2_child",
            keccak(&create2_child_code),
            create2_child_code,
        ),
        (
            "eip7702_delegation_designator",
            keccak(&delegation_designator),
            delegation_designator,
        ),
    ];

    PragueSnapCorpus {
        genesis,
        pre_pivot: vec![b1, b2, b3],
        post_snap: vec![b4, b5, b6, b7],
        b4_args,
        b4_txs,
        reorg_branch: vec![c5, c6, c7, c8],
        post_reorg_continuation: c9,
        watched_addresses,
        watched_slots,
        slot_preimages,
        pivot_codes,
        ephemeral_create2_addr,
        create2_child_salt1,
        create2_child_salt2,
        create2_child_salt3,
        create2_child_fork_c,
        deployed_create_child,
        delegated_eoa: delegated.address,
    }
}

/// Run real production `Syncer::start_sync` (Phase 3 overlapped cold Snap/1 into `EthrexDbHybrid`
/// v6 with `.lidx` and `CodeSlab`) over localhost RLPx peers serving `provider_store` up to `pivot`,
/// positively proving via `SyncDiagnostics` and headers-only pre-pivot persistence that Snap Sync
/// (NOT Full-Sync fallback!) actually executed and published the pivot.
async fn run_real_loopback_snap_sync(
    provider_store: Store,
    corpus: &PragueSnapCorpus,
    client_dir: &Path,
    key_base: u8,
) -> (Store, Arc<EthrexDbHybridBackend>) {
    let pivot = corpus.pivot();
    assert!(
        *MIN_FULL_BLOCKS <= pivot.header.number,
        "MIN_FULL_BLOCKS ({}) exceeds pivot height {}; run with `MIN_FULL_BLOCKS=1 ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1` or `make -C soundness backend-equiv`",
        *MIN_FULL_BLOCKS,
        pivot.header.number
    );

    let (mut client_store, client_backend) = open_hybrid_store(client_dir);
    client_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("client add_initial_state: {e}"));

    // Launch 6 localhost RLPx servers serving the in-memory MPT Full-Sync reference store,
    // binding each TcpListener BEFORE dialing so there is zero port-reuse race.
    let mut targets = Vec::with_capacity(6);
    let mut server_handles = Vec::with_capacity(6);
    for idx in 1u8..=6 {
        let key = key_base.saturating_add(idx);
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap_or_else(|e| panic!("bind localhost RLPx server {key}: {e}"));
        let port = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("server local_addr {key}: {e}"))
            .port();
        let signer = SecretKey::from_byte_array(&[key; 32])
            .unwrap_or_else(|e| panic!("server secret key {key}: {e}"));
        let node = Node::new(
            Ipv4Addr::LOCALHOST.into(),
            port,
            port,
            public_key_from_signing_key(&signer),
        );
        let table = PeerTableServer::spawn(node.node_id(), 16, provider_store.clone());
        let blockchain = Arc::new(Blockchain::default_with_store(provider_store.clone()));
        blockchain.set_synced();
        let server = P2PContext::new(
            node.clone(),
            NetworkConfig::from_node(&node),
            TaskTracker::new(),
            signer,
            table,
            provider_store.clone(),
            blockchain,
            "ethrex/p0g5-snap-server".into(),
            None,
            1000,
            100.0,
        )
        .unwrap_or_else(|e| panic!("server P2PContext {key}: {e}"));
        targets.push(node);
        server_handles.push(tokio::spawn(serve_localhost_rlpx(server, listener)));
    }

    let client_ctx = build_p2p_context(key_base.saturating_add(12), client_store.clone());
    // Mirror `SyncManager::new` startup: enable state-sync capability advertisement BEFORE
    // dialing peers so RLPx Hello negotiates `snap/1` on `EthrexDbHybrid`.
    client_ctx.blockchain.set_state_sync_active(true);
    client_ctx.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    for target in targets {
        initiator
            .initiate(target)
            .unwrap_or_else(|e| panic!("dial localhost peer: {e}"));
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        while client_ctx
            .table
            .peer_count()
            .await
            .unwrap_or_else(|e| panic!("peer_count: {e}"))
            < 6
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|e| panic!("localhost RLPx peer connect timeout: {e}"));

    let peers = PeerHandler::new(client_ctx.table.clone(), initiator);
    let snap_enabled = Arc::new(AtomicBool::new(true));
    let cancel_token = CancellationToken::new();
    let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));

    let mut syncer = Syncer::new(
        peers,
        snap_enabled.clone(),
        true,
        ethrex_p2p::sync::SnapVersion::Auto,
        cancel_token.clone(),
        client_ctx.blockchain.clone(),
        client_dir.to_path_buf(),
        diagnostics.clone(),
    );

    if let Err(elapsed) = tokio::time::timeout(
        Duration::from_secs(45),
        syncer.start_sync(pivot.hash(), client_store.clone()),
    )
    .await
    {
        let diag = diagnostics.read().await;
        panic!("real Syncer::start_sync timeout ({elapsed:?}); diagnostics={diag:?}");
    }

    cancel_token.cancel();
    for handle in server_handles {
        handle.abort();
        let _ = handle.await;
    }

    // Positive proof that REAL Snap Sync (and NOT Full-Sync fallback!) executed cleanly:
    let diag = diagnostics.read().await.clone();
    assert_eq!(
        diag.sync_mode, "snap",
        "SyncDiagnostics must confirm snap mode executed (got {diag:?})"
    );
    assert_eq!(
        diag.pivot_block_number,
        Some(pivot.header.number),
        "SyncDiagnostics must record exact pivot block number (got {diag:?})"
    );
    assert!(
        diag.recent_errors.is_empty(),
        "real Snap Sync must finish with zero recoverable errors in diagnostics (got {:?})",
        diag.recent_errors
    );
    assert!(
        !snap_enabled.load(Ordering::Acquire),
        "real Snap Sync must transition snap_enabled -> false after publishing pivot"
    );
    // Unforgeable Snap vs Full distinction: pre-pivot blocks B1 & B2 are headers-only (NO bodies!),
    // while pivot B3 has its body & canonical state committed!
    assert!(
        !client_store
            .has_block_body_sync(corpus.pre_pivot[0].hash())
            .unwrap_or_else(|e| panic!("check B1 body absence: {e}")),
        "Snap Sync must NOT store pre-pivot block B1 body (would indicate Full-Sync fallback)"
    );
    assert!(
        !client_store
            .has_block_body_sync(corpus.pre_pivot[1].hash())
            .unwrap_or_else(|e| panic!("check B2 body absence: {e}")),
        "Snap Sync must NOT store pre-pivot block B2 body (would indicate Full-Sync fallback)"
    );
    assert!(
        client_store
            .has_block_body_sync(pivot.hash())
            .unwrap_or_else(|e| panic!("check B3 pivot body presence: {e}")),
        "Snap Sync must persist pivot block B3 body"
    );
    assert_eq!(
        client_store
            .get_latest_canonical_block_hash()
            .await
            .unwrap_or_else(|e| panic!("read client head: {e}")),
        Some(pivot.hash()),
        "snap-synced client canonical head must equal pivot hash"
    );
    assert_eq!(
        client_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("read client block num: {e}")),
        pivot.header.number
    );
    assert_no_snap_leftovers("post_snap_sync", client_dir);
    client_store
        .flush_all_cfs()
        .unwrap_or_else(|e| panic!("flush_all_cfs: {e}"));
    (client_store, client_backend)
}

/// 1. Real Snap Sync (`Syncer::start_sync` -> EthrexDB v6 + `.lidx` + `CodeSlab`) == Full Sync
///    (in-memory MPT AND EthrexDB v6) Metamorphic Equivalence across a rich multi-block Prague chain.
#[test]
fn snap1_real_sync_ethrexdb_v6_lidx_vs_full_sync_metamorphic_equiv() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("build rt: {e}"));
    let rt_out = rt.block_on(rt.spawn(async {
        let corpus = shared_prague_snap_corpus();

        // --- Reference 1: in-memory MPT Full Sync (B1 -> B2 -> B3) ---
        let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
        let mut serial_mpt_store = open_memory_store(serial_mpt_dir.path());
        serial_mpt_store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("serial_mpt init: {e}"));
        let genesis_hash = serial_mpt_store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("serial_mpt genesis header: {e}"))
            .unwrap_or_else(|| panic!("serial_mpt missing genesis"))
            .hash();
        let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
        for blk in &corpus.pre_pivot {
            serial_mpt_bc
                .add_block(blk.clone())
                .unwrap_or_else(|e| panic!("in-memory MPT full sync block {}: {e}", blk.header.number));
            apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("in-memory MPT FCU block {}: {e}", blk.header.number));
        }

        // --- Reference 2: EthrexDB v6 Full Sync (B1 -> B2 -> B3) ---
        let full_edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("full edb tempdir: {e}"));
        let (mut full_edb_store, full_edb_backend) = open_hybrid_store(full_edb_dir.path());
        full_edb_store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("full edb init: {e}"));
        let full_edb_bc = Blockchain::default_with_store(full_edb_store.clone());
        for blk in &corpus.pre_pivot {
            full_edb_bc
                .add_block_pipeline(blk.clone(), None)
                .unwrap_or_else(|e| panic!("EthrexDB full sync block {}: {e}", blk.header.number));
            apply_fork_choice_with_deep_reorg(&full_edb_bc, blk.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("EthrexDB full FCU block {}: {e}", blk.header.number));
        }
        full_edb_store
            .checkpoint_inline_merkle_v2_through(corpus.pivot().hash())
            .unwrap_or_else(|e| panic!("seal EthrexDB full sync pivot: {e}"));

        // --- Target: Brand-new empty EthrexDB v6 Store synced via REAL production Snap Sync ---
        let snap_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("snap tempdir: {e}"));
        let snap_dir_path = snap_dir.path().to_path_buf();
        let (snap_store, snap_backend) =
            run_real_loopback_snap_sync(serial_mpt_store.clone(), &corpus, &snap_dir_path, 10).await;

        // Non-vacuous semantic assertions on the synced pivot state:
        let pivot = corpus.pivot();
        let view = snap_store
            .state_view_no_cache(pivot.header.state_root)
            .unwrap_or_else(|e| panic!("snap state_view: {e}"))
            .unwrap_or_else(|| panic!("snap missing pivot state_view"));
        assert_eq!(
            view.storage_at(CREATE2_FACTORY_ADDR, H256::from_low_u64_be(2))
                .unwrap_or_else(|e| panic!("factory slot 2 lookup: {e}")),
            Some(U256::from_big_endian(corpus.ephemeral_create2_addr.as_bytes())),
            "CREATE2 factory slot 2 must record the ephemeral child address, proving CREATE2 actually succeeded prior to same-tx SELFDESTRUCT"
        );
        assert!(
            view.account_state(corpus.ephemeral_create2_addr)
                .unwrap_or_else(|e| panic!("ephemeral lookup: {e}"))
                .is_none(),
            "ephemeral CREATE2+SELFDESTRUCT address must be absent in snap-synced pivot state"
        );
        assert!(
            view.account_state(corpus.create2_child_salt1)
                .unwrap_or_else(|e| panic!("create2 salt1 lookup: {e}"))
                .is_some(),
            "persistent CREATE2 child salt 1 must exist in snap-synced pivot state"
        );
        assert!(
            view.account_state(corpus.create2_child_salt2)
                .unwrap_or_else(|e| panic!("create2 salt2 lookup: {e}"))
                .is_some(),
            "persistent CREATE2 child salt 2 must exist in snap-synced pivot state"
        );
        assert!(
            view.account_state(corpus.deployed_create_child)
                .unwrap_or_else(|e| panic!("create child lookup: {e}"))
                .is_some(),
            "CREATE child must exist in snap-synced pivot state"
        );
        assert_eq!(
            view.storage_at(corpus.delegated_eoa, H256::from_low_u64_be(9))
                .unwrap_or_else(|e| panic!("delegated EOA slot 9 lookup: {e}")),
            Some(U256::from(0x7702u64)),
            "EIP-7702 delegated EOA storage slot 9 must match after snap sync"
        );
        assert!(
            view.storage_at(LARGE_STORAGE_ADDR, H256::from_low_u64_be(2048))
                .unwrap_or_else(|e| panic!("deleted large slot lookup: {e}"))
                .is_none_or(|v| v.is_zero()),
            "deleted large-contract slot 2048 must remain deleted (None/0) after snap sync"
        );
        assert_eq!(
            view.storage_at(LARGE_STORAGE_ADDR, H256::from_low_u64_be(4096))
                .unwrap_or_else(|e| panic!("large slot 4096 lookup: {e}")),
            Some(U256::from(0x4096_beefu64))
        );
        assert_eq!(
            view.storage_at(LARGE_STORAGE_ADDR, H256::from_low_u64_be(4201))
                .unwrap_or_else(|e| panic!("large slot 4201 lookup: {e}")),
            Some(U256::from(0x4201_0002u64))
        );

        let code_refs = corpus.pivot_code_refs();
        assert_full_state_bit_identical(
            "snap1_real_sync_vs_full_sync_pivot_b3",
            snap_dir.path(),
            &snap_backend,
            &snap_store,
            &serial_mpt_store,
            Some((&full_edb_store, &full_edb_backend)),
            pivot.header.number,
            pivot.header.state_root,
            &corpus.watched_addresses,
            &corpus.slot_preimages,
            &code_refs,
        )
        .await;

        for height in 0..=pivot.header.number {
            assert_eq!(
                snap_store
                    .get_canonical_block_hash_sync(height)
                    .unwrap_or_else(|e| panic!("snap canonical hash {height}: {e}")),
                serial_mpt_store
                    .get_canonical_block_hash_sync(height)
                    .unwrap_or_else(|e| panic!("serial_mpt canonical hash {height}: {e}")),
                "canonical header hash mismatch at height {height}"
            );
        }

        // Return live code map + snap_dir so we can perform a clean cold-cache CodeSlab residency
        // verification AFTER `rt.shutdown_timeout` releases every background P2P actor handle.
        let live_codes_map: BTreeMap<H256, Bytes> =
            collect_memory_all_accounts("snap1_cold_codes", &serial_mpt_store, pivot.header.state_root)
                .values()
                .map(|a| a.code_hash)
                .filter(|h| *h != *EMPTY_KECCAK_HASH)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|h| {
                    let c = serial_mpt_store
                        .get_account_code_no_cache(h)
                        .unwrap_or_else(|e| panic!("serial_mpt code {h:#x}: {e}"))
                        .unwrap_or_else(|| panic!("serial_mpt missing code {h:#x}"));
                    (h, Bytes::copy_from_slice(c.code()))
                })
                .collect();
        (snap_dir, live_codes_map)
    }))
    .unwrap_or_else(|e| panic!("snap1 test join: {e}"));
    let (snap_dir, live_codes_map) = rt_out;
    rt.shutdown_timeout(Duration::from_secs(2));

    // Cold-cache CodeSlab physical residency check: all live stores & P2P actors have exited,
    // so reopening `EthrexDbHybridBackend` starts with 100% empty in-memory caches while
    // `begin_locked(ACCOUNT_CODES)` proves in-memory MPT `ACCOUNT_CODES` is completely empty!
    let (_cold_store, cold_backend) = open_hybrid_store(snap_dir.path());
    assert_codeslab_hash_addressed_residency(
        "snap1_cold_reopen_codeslab_residency",
        snap_dir.path(),
        &cold_backend,
        &live_codes_map,
    );
}

/// 2. Post-Snap Cold Restart + Live `newPayload` (4 blocks, sequential vs Block-STM `WarmedTxs` +
///    `build_payload` + `guest-program` stateless validation) + Multi-Block Reorg (via
///    `apply_fork_choice_with_deep_reorg`) vs BOTH reorged in-memory MPT AND an independent clean C-only
///    in-memory MPT reference + Second Cold Restart + Live Continuation Block `C9`.
#[test]
fn post_snap_cold_restart_live_blocks_block_stm_guest_and_deep_reorg_equiv() {
    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let clean_c_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("clean C tempdir: {e}"));
    let snap_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("snap tempdir: {e}"));

    // Phase 1: Sync in-memory MPT reference to pivot B3 and run real loopback Snap Sync into a
    // brand-new EthrexDB v6 store inside a dedicated Tokio runtime, then shut down the runtime
    // cleanly so every Store & backend handle drops before cold reopen.
    let rt1 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("build rt1: {e}"));
    let serial_mpt_path = serial_mpt_dir.path().to_path_buf();
    let snap_path = snap_dir.path().to_path_buf();
    let (corpus, serial_mpt_store) = rt1
        .block_on(rt1.spawn(async move {
            let corpus = shared_prague_snap_corpus();
            let mut serial_mpt_store = open_memory_store(&serial_mpt_path);
            serial_mpt_store
                .add_initial_state(corpus.genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("serial_mpt init: {e}"));
            let genesis_hash = serial_mpt_store
                .get_block_header(0)
                .unwrap_or_else(|e| panic!("serial_mpt genesis: {e}"))
                .unwrap_or_else(|| panic!("missing genesis"))
                .hash();
            let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
            for blk in &corpus.pre_pivot {
                serial_mpt_bc.add_block(blk.clone()).unwrap_or_else(|e| {
                    panic!("serial_mpt pivot block {}: {e}", blk.header.number)
                });
                apply_fork_choice_with_deep_reorg(
                    &serial_mpt_bc,
                    blk.hash(),
                    genesis_hash,
                    genesis_hash,
                )
                .await
                .unwrap_or_else(|e| panic!("serial_mpt pivot FCU {}: {e}", blk.header.number));
            }

            let (snap_store, snap_backend) =
                run_real_loopback_snap_sync(serial_mpt_store.clone(), &corpus, &snap_path, 40)
                    .await;
            drop(snap_store);
            drop(snap_backend);
            (corpus, serial_mpt_store)
        }))
        .unwrap_or_else(|e| panic!("rt1 join: {e}"));
    rt1.shutdown_timeout(Duration::from_secs(2));

    // Phase 2: Cold-reopen snap-synced EthrexDB v6 from disk, verify pivot + `.lidx`, run direct
    // Block-STM `WarmedTxs` + `build_payload` + 4 live blocks `B4..B7` + stateless guest +
    // multi-block reorg `B5..B7 -> C5..C8` verified against BOTH reorged in-memory MPT AND an
    // independent clean C-only in-memory MPT reference (which never executed `B5..B7`), then drop!
    let rt2 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("build rt2: {e}"));
    let snap_path_2 = snap_dir.path().to_path_buf();
    let clean_c_path = clean_c_dir.path().to_path_buf();
    let (corpus, clean_c_store) = rt2
        .block_on(rt2.spawn(async move {
            let (mut snap_reopened, snap_backend_2) = open_hybrid_store(&snap_path_2);
            snap_reopened
                .add_initial_state(corpus.genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("snap reopen genesis: {e}"));

            let pivot = corpus.pivot();
            assert_eq!(
                snap_reopened
                    .get_latest_block_number()
                    .unwrap_or_else(|e| panic!("reopened latest num: {e}")),
                pivot.header.number
            );
            let code_refs = corpus.pivot_code_refs();
            assert_full_state_bit_identical(
                "post_snap_cold_restart_at_pivot_b3",
                &snap_path_2,
                &snap_backend_2,
                &snap_reopened,
                &serial_mpt_store,
                None,
                pivot.header.number,
                pivot.header.state_root,
                &corpus.watched_addresses,
                &corpus.slot_preimages,
                &code_refs,
            )
            .await;

            let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
            let snap_bc = Blockchain::default_with_store(snap_reopened.clone())
                .with_flat_state_cache(FlatStateCacheBudget {
                    slot_bytes: 8 << 20,
                    account_bytes: 8 << 20,
                });

            // 0) A downloaded state is not built on before it is verified, also after a restart.
            let gate = Arc::clone(snap_reopened.verification_gate());
            assert!(gate.is_closed(), "gate open right after snap sync");
            let refused = create_payload(&corpus.b4_args, &snap_reopened, Bytes::new())
                .expect_err("payload built on an unverified state");
            assert!(
                refused.to_string().contains("not verified yet"),
                "refused for another reason: {refused}"
            );
            let record = gate.record().expect("snap sync left no record");
            assert_eq!(
                (record.block_number, record.block_hash),
                (pivot.header.number, pivot.hash())
            );
            let audited = snap_reopened
                .check_state()
                .unwrap_or_else(|e| panic!("check of the downloaded state: {e}"));
            assert_eq!(audited.state_root, pivot.header.state_root);
            snap_reopened
                .check_structure()
                .unwrap_or_else(|e| panic!("check of the downloaded records: {e}"));
            // The node also waits for finality and later blocks, which this test does not have.
            for check in Check::ALL {
                assert!(gate.is_closed(), "gate open before {check:?}");
                snap_reopened
                    .note_check(&record, Ok((check, record.block_number, record.block_hash)))
                    .await
                    .unwrap_or_else(|e| panic!("note {check:?}: {e}"));
            }
            assert!(!gate.is_closed(), "gate closed after all checks");

            // 1) Verify `build_payload_with_transactions` directly on top of the restarted
            //    snap-synced EthrexDB v6 store produces bit-identical B4 commitments vs Full Sync!
            let b4 = &corpus.post_snap[0];
            let b4_tpl = create_payload(&corpus.b4_args, &snap_reopened, Bytes::new())
                .unwrap_or_else(|e| panic!("create_payload B4 on snap store: {e}"));
            let built_b4 = snap_bc
                .build_payload_with_transactions(b4_tpl, corpus.b4_txs.clone())
                .unwrap_or_else(|e| panic!("build_payload B4 on snap store: {e}"))
                .payload;
            assert_eq!(
                built_b4.header, b4.header,
                "build_payload B4 on restarted snap-synced EthrexDB diverged from Full Sync reference"
            );
            assert_eq!(built_b4.hash(), b4.hash());

            // 2) Explicitly exercise Block-STM speculative pre-warming (`WarmedTxs`) + pipeline
            //    execution directly against the restarted snap-synced EthrexDB v6 state!
            //    B4 has 4 distinct senders x 2 txs each, so Wave 1 captures all 4 first-nonce txs
            //    against parent state (and Wave 2 / pipeline executes the remaining 4 cleanly).
            let b4_vm_db = StoreVmDatabase::new(snap_reopened.clone(), pivot.header.clone())
                .unwrap_or_else(|e| panic!("StoreVmDatabase for Block-STM B4: {e}"));
            let mut b4_evm = Evm::new_for_l1(b4_vm_db, Arc::new(NativeCrypto));
            let store_for_warm = Arc::clone(&b4_evm.db.store);
            let b4_tx_count = b4.body.transactions.len();
            let warmed = Arc::new(WarmedTxs::new(b4_tx_count));
            warmed.set_parent_store(&store_for_warm);
            let warmed_wait = Arc::clone(&warmed);
            let waiter = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while warmed_wait.warmed_count() < 4 && std::time::Instant::now() < deadline {
                    std::thread::yield_now();
                }
                warmed_wait.finish();
            });
            let cancelled = AtomicBool::new(false);
            LEVM::warm_block(
                b4,
                store_for_warm,
                VMType::L1,
                &NativeCrypto,
                &cancelled,
                None,
                Some(&warmed),
                false,
                None,
                None,
            )
            .unwrap_or_else(|e| panic!("LEVM::warm_block B4 on snap-synced EthrexDB: {e}"));
            waiter
                .join()
                .unwrap_or_else(|_| panic!("Block-STM B4 waiter panicked"));
            assert!(
                warmed.warmed_count() >= 4,
                "Block-STM must capture at least all 4 distinct-sender Wave-1 txs of post-snap B4 (got {})",
                warmed.warmed_count()
            );
            let queue_len = AtomicUsize::new(0);
            let (merkle_tx, merkle_rx) = std::sync::mpsc::channel();
            let (stm_res, _) = b4_evm
                .execute_block_pipeline(b4, Some(merkle_tx), &queue_len, None, false, Some(&warmed))
                .unwrap_or_else(|e| panic!("Block-STM execute_block_pipeline B4: {e}"));
            assert!(
                warmed.reused_holds_passed() >= 1,
                "Block-STM canonical execution MUST reuse at least 1 speculatively warmed capture (reused_holds_passed={})",
                warmed.reused_holds_passed()
            );
            assert!(
                !warmed.is_conflict_circuit_tripped(),
                "Block-STM conflict circuit breaker should not trip on clean B4"
            );
            let streamed_batches: Vec<_> = merkle_rx.into_iter().collect();
            assert!(
                !streamed_batches.is_empty(),
                "Block-STM execute_block_pipeline must stream incremental AccountUpdate batches to merkleizer"
            );
            let (stm_receipts_root, stm_logs_bloom) =
                compute_receipts_root_and_logs_bloom(&stm_res.receipts, &NativeCrypto);
            assert_eq!(stm_receipts_root, b4.header.receipts_root);
            assert_eq!(stm_logs_bloom, b4.header.logs_bloom);
            assert_eq!(stm_res.block_gas_used, b4.header.gas_used);

            // Independently execute B4 serially on the Full-Sync in-memory MPT reference at pivot B3
            // and prove the explicit Block-STM warmed execution produced bit-identical receipts,
            // EIP-7685 requests, AND cumulative AccountUpdate state transitions (balances, nonces,
            // deployed codes, removed flags, and every storage slot write)!
            let serial_vm_db = StoreVmDatabase::new(serial_mpt_store.clone(), pivot.header.clone())
                .unwrap_or_else(|e| panic!("StoreVmDatabase for serial B4 ref: {e}"));
            let mut serial_evm = Evm::new_for_l1(serial_vm_db, Arc::new(NativeCrypto));
            let (serial_res, _) = serial_evm
                .execute_block(b4)
                .unwrap_or_else(|e| panic!("serial execute_block B4 ref: {e}"));
            assert_eq!(
                stm_res.receipts, serial_res.receipts,
                "Block-STM warmed B4 receipts diverged from serial in-memory MPT execution"
            );
            let stm_encoded_requests: Vec<_> =
                stm_res.requests.iter().map(|r| r.encode()).collect();
            let serial_encoded_requests: Vec<_> =
                serial_res.requests.iter().map(|r| r.encode()).collect();
            let stm_req_bytes: Vec<&[u8]> =
                stm_encoded_requests.iter().map(|r| r.0.as_ref()).collect();
            let serial_req_bytes: Vec<&[u8]> = serial_encoded_requests
                .iter()
                .map(|r| r.0.as_ref())
                .collect();
            assert_eq!(
                stm_req_bytes, serial_req_bytes,
                "Block-STM warmed B4 EIP-7685 requests diverged from serial in-memory MPT execution"
            );
            assert_eq!(
                Some(compute_requests_hash(&stm_encoded_requests)),
                b4.header.requests_hash,
                "Block-STM warmed B4 requests_hash diverged from B4 header"
            );
            // Assert ZERO residual updates remain unstreamed in `b4_evm`, then fold the streamed
            // `merkle_rx` batches ALONE via production `AccountUpdate::merge` and compare EVERY
            // field (including `removed`, `removed_storage`, `info`, `(Code.hash, Code.code())`,
            // and every sorted storage write) bit-for-bit against naive serial execution on in-memory MPT!
            let residual_stm = b4_evm
                .get_state_transitions()
                .unwrap_or_else(|e| panic!("Block-STM B4 residual get_state_transitions: {e}"));
            assert!(
                residual_stm.is_empty(),
                "execute_block_pipeline must flush ALL transitions to merkle_rx with zero residual left in VM (got {} residual updates)",
                residual_stm.len()
            );
            #[derive(Debug, PartialEq, Eq)]
            struct CanonicalAccountUpdate {
                removed: bool,
                removed_storage: bool,
                info: Option<AccountInfo>,
                code: Option<(H256, Bytes)>,
                storage: BTreeMap<H256, U256>,
            }
            let merge_and_canonicalize =
                |batches: Vec<Vec<ethrex_common::types::AccountUpdate>>| {
                    let mut merged: BTreeMap<Address, ethrex_common::types::AccountUpdate> =
                        BTreeMap::new();
                    for batch in batches {
                        for u in batch {
                            merged
                                .entry(u.address)
                                .and_modify(|existing| existing.merge(u.clone()))
                                .or_insert(u);
                        }
                    }
                    let mut out = BTreeMap::new();
                    for (addr, u) in merged {
                        out.insert(
                            addr,
                            CanonicalAccountUpdate {
                                removed: u.removed,
                                removed_storage: u.removed_storage,
                                info: u.info,
                                code: u.code.map(|c| (c.hash, Bytes::copy_from_slice(c.code()))),
                                storage: u.added_storage.into_iter().collect(),
                            },
                        );
                    }
                    out
                };
            let stm_updates = merge_and_canonicalize(streamed_batches);
            let serial_updates = merge_and_canonicalize(vec![
                serial_evm
                    .get_state_transitions()
                    .unwrap_or_else(|e| panic!("serial B4 get_state_transitions: {e}")),
            ]);
            assert!(
                !stm_updates.is_empty(),
                "Block-STM B4 streamed merkle_rx state transitions must be non-empty"
            );
            assert_eq!(
                stm_updates, serial_updates,
                "Block-STM warmed B4 streamed state transitions diverged from naive serial execution on in-memory MPT!"
            );

            // 3) Execute 4 subsequent live blocks B4 -> B5 -> B6 -> B7:
            //    - in-memory MPT Reference: naive sequential `add_block`
            //    - Restarted Snap-Synced EthrexDB v6: optimized pipeline `add_block_pipeline`
            let pivot_hash = pivot.hash();
            for blk in &corpus.post_snap {
                serial_mpt_bc.add_block(blk.clone()).unwrap_or_else(|e| {
                    panic!("in-memory MPT serial live block {}: {e}", blk.header.number)
                });
                apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), pivot_hash, pivot_hash)
                    .await
                    .unwrap_or_else(|e| {
                        panic!("in-memory MPT FCU live block {}: {e}", blk.header.number)
                    });

                snap_bc
                    .add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| {
                        panic!(
                            "Snap-synced EthrexDB pipeline live block {}: {e}",
                            blk.header.number
                        )
                    });
                apply_fork_choice_with_deep_reorg(&snap_bc, blk.hash(), pivot_hash, pivot_hash)
                    .await
                    .unwrap_or_else(|e| {
                        panic!(
                            "Snap-synced EthrexDB FCU live block {}: {e}",
                            blk.header.number
                        )
                    });

                let snap_r = capture_block_snapshot(
                    &serial_mpt_store,
                    blk,
                    &corpus.watched_addresses,
                    &corpus.watched_slots,
                )
                .await;
                let snap_e = capture_block_snapshot(
                    &snap_reopened,
                    blk,
                    &corpus.watched_addresses,
                    &corpus.watched_slots,
                )
                .await;
                assert_eq!(
                    snap_e, snap_r,
                    "live block {} snapshot diverged between snap-synced EthrexDB and in-memory MPT Full Sync",
                    blk.header.number
                );
            }

            // 4) Stateless guest-program validation (+ negative 1-bit state_root mutation probe)
            //    on all 4 post-snap live blocks B4..B7!
            assert_stateless_guest_and_negative_probe(
                "post_snap_live_b4_b7_guest_validation",
                &snap_bc,
                &corpus.post_snap,
            )
            .await;

            let b7 = &corpus.post_snap[3];
            assert!(
                snap_reopened
                    .get_account_info(b7.header.number, corpus.create2_child_salt3)
                    .await
                    .unwrap_or_else(|e| panic!("lookup post-snap CREATE2 salt3: {e}"))
                    .is_some(),
                "post-snap CREATE2 child salt 3 must exist at B7"
            );
            assert_eq!(
                snap_reopened.inline_merkle_v2_head_root(),
                Some(b7.header.state_root),
                "post_snap_after_live_b7: inline_merkle_v2_head_root diverged"
            );
            let mut redeleg_designator = vec![0xef, 0x01, 0x00];
            redeleg_designator.extend_from_slice(CODE_FACTORY_ADDR.as_bytes());
            let mut b7_codes = corpus.pivot_code_refs();
            b7_codes.push((
                "eip7702_redelegation_code_factory",
                keccak(&redeleg_designator),
                redeleg_designator.as_slice(),
            ));
            assert_code_and_metadata_parity(
                "post_snap_after_live_b7_codes",
                &snap_reopened,
                &serial_mpt_store,
                &b7_codes,
                &[ABSENT_CODE_HASH],
            );

            // 5) Build a completely independent CLEAN C-only in-memory MPT reference (B1..B4 -> C5..C8,
            //    NEVER executed B5..B7!) so reorg verification cannot suffer from correlated bugs!
            let mut clean_c_store = open_memory_store(&clean_c_path);
            clean_c_store
                .add_initial_state(corpus.genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("clean C init: {e}"));
            let genesis_hash = clean_c_store
                .get_block_header(0)
                .unwrap_or_else(|e| panic!("clean C genesis: {e}"))
                .unwrap_or_else(|| panic!("clean C missing genesis"))
                .hash();
            let clean_c_bc = Blockchain::default_with_store(clean_c_store.clone());
            for blk in corpus
                .pre_pivot
                .iter()
                .chain(std::iter::once(&corpus.post_snap[0]))
                .chain(corpus.reorg_branch.iter())
            {
                clean_c_bc.add_block(blk.clone()).unwrap_or_else(|e| {
                    panic!("clean C reference block {}: {e}", blk.header.number)
                });
                apply_fork_choice_with_deep_reorg(
                    &clean_c_bc,
                    blk.hash(),
                    genesis_hash,
                    genesis_hash,
                )
                .await
                .unwrap_or_else(|e| panic!("clean C reference FCU {}: {e}", blk.header.number));
            }

            // 6) Multi-block reorg across post-snap blocks: import competing fork C5..C8
            //    speculatively FIRST, verifying canonical head remains B7 prior to FCU!
            let b4_hash = corpus.post_snap[0].hash();
            for blk in &corpus.reorg_branch {
                serial_mpt_bc
                    .add_block(blk.clone())
                    .unwrap_or_else(|e| panic!("in-memory MPT fork block {}: {e}", blk.header.number));
                snap_bc
                    .add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| {
                        panic!(
                            "Snap-synced EthrexDB fork block {}: {e}",
                            blk.header.number
                        )
                    });
            }
            assert_eq!(
                snap_reopened
                    .get_latest_block_number()
                    .unwrap_or_else(|e| panic!("pre-reorg latest block number check: {e}")),
                b7.header.number,
                "latest canonical block number MUST remain B7 (7) prior to FCU"
            );
            assert_eq!(
                snap_reopened
                    .get_canonical_block_hash_sync(b7.header.number)
                    .unwrap_or_else(|e| panic!("pre-reorg canonical B7 check: {e}")),
                Some(b7.hash()),
                "canonical head MUST remain B7 while competing C5..C8 blocks are only speculatively imported"
            );
            assert_eq!(
                snap_reopened
                    .get_canonical_block_hash_sync(b7.header.number + 1)
                    .unwrap_or_else(|e| panic!("pre-reorg canonical height 8 check: {e}")),
                None,
                "height 8 MUST remain non-canonical prior to FCU"
            );

            let c8 = &corpus.reorg_branch[3];
            apply_fork_choice_with_deep_reorg(&serial_mpt_bc, c8.hash(), b4_hash, b4_hash)
                .await
                .unwrap_or_else(|e| panic!("in-memory MPT multi-block reorg to C8: {e}"));
            apply_fork_choice_with_deep_reorg(&snap_bc, c8.hash(), b4_hash, b4_hash)
                .await
                .unwrap_or_else(|e| panic!("Snap-synced EthrexDB multi-block reorg to C8: {e}"));

            // Verify EVERY canonical height 0..=8 matches the independent clean C-only lineage!
            for height in 0..=c8.header.number {
                let expected = clean_c_store
                    .get_canonical_block_hash_sync(height)
                    .unwrap_or_else(|e| panic!("clean C canonical {height}: {e}"));
                assert_eq!(
                    snap_reopened
                        .get_canonical_block_hash_sync(height)
                        .unwrap_or_else(|e| panic!("reorged EthrexDB canonical {height}: {e}")),
                    expected,
                    "post-reorg canonical hash mismatch at height {height} vs clean C-only reference"
                );
                assert_eq!(
                    serial_mpt_store
                        .get_canonical_block_hash_sync(height)
                        .unwrap_or_else(|e| panic!("reorged chain history canonical {height}: {e}")),
                    expected,
                    "reorged chain history canonical hash mismatch at height {height}"
                );
            }

            // Verify stateless guest validation on the winning reorg branch C5..C8!
            assert_stateless_guest_and_negative_probe(
                "post_snap_reorg_c5_c8_guest_validation",
                &snap_bc,
                &corpus.reorg_branch,
            )
            .await;

            // Verify persisted headers/bodies/receipts for EVERY winning fork block C5..C8
            // against BOTH reorged in-memory MPT AND clean C-only in-memory MPT!
            for blk in &corpus.reorg_branch {
                let snap_clean = capture_block_snapshot(
                    &clean_c_store,
                    blk,
                    &corpus.watched_addresses,
                    &corpus.watched_slots,
                )
                .await;
                let snap_e = capture_block_snapshot(
                    &snap_reopened,
                    blk,
                    &corpus.watched_addresses,
                    &corpus.watched_slots,
                )
                .await;
                let snap_r = capture_block_snapshot(
                    &serial_mpt_store,
                    blk,
                    &corpus.watched_addresses,
                    &corpus.watched_slots,
                )
                .await;
                assert_eq!(
                    snap_e, snap_clean,
                    "post-reorg block {} diverged between snap-synced EthrexDB and clean C-only reference",
                    blk.header.number
                );
                assert_eq!(
                    snap_e, snap_r,
                    "post-reorg block {} diverged between snap-synced EthrexDB and reorged in-memory MPT",
                    blk.header.number
                );
            }

            // Non-vacuous stale-state checks at C8: B5..B7-only slots MUST be gone, C5..C8 slots
            // & fork-C CREATE2 contract MUST exist!
            let c8_snap = capture_block_snapshot(
                &snap_reopened,
                c8,
                &corpus.watched_addresses,
                &corpus.watched_slots,
            )
            .await;
            assert!(
                c8_snap.accounts[&corpus.create2_child_fork_c].is_some(),
                "fork-C CREATE2 child must exist after reorg to C8"
            );
            assert_eq!(
                c8_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(100))],
                None
            );
            assert_eq!(
                c8_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(101))],
                None
            );
            assert_eq!(
                c8_snap.storage[&(LARGE_STORAGE_ADDR, H256::from_low_u64_be(4202))],
                None
            );
            assert_eq!(
                c8_snap.storage[&(LARGE_STORAGE_ADDR, H256::from_low_u64_be(4203))],
                None
            );
            assert_eq!(
                c8_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(200))],
                Some(U256::from(0xc508u64))
            );
            assert_eq!(
                c8_snap.storage[&(LARGE_STORAGE_ADDR, H256::from_low_u64_be(1))],
                Some(U256::from(0x0011_11c6_u64))
            );
            assert_eq!(
                c8_snap.storage[&(LARGE_STORAGE_ADDR, H256::from_low_u64_be(4200))],
                Some(U256::from(0x0042_00c7_u64))
            );
            assert_eq!(
                c8_snap.storage[&(LARGE_STORAGE_ADDR, H256::from_low_u64_be(4204))],
                Some(U256::from(0x0042_04c5_u64))
            );

            snap_reopened
                .checkpoint_inline_merkle_v2_through(c8.hash())
                .unwrap_or_else(|e| panic!("seal C8 before second restart: {e}"));
            snap_reopened
                .flush_all_cfs()
                .unwrap_or_else(|e| panic!("flush before second restart: {e}"));
            drop(snap_reopened);
            drop(snap_backend_2);
            (corpus, clean_c_store)
        }))
        .unwrap_or_else(|e| panic!("rt2 join: {e}"));
    rt2.shutdown_timeout(Duration::from_secs(2));

    // Phase 3: Second cold restart AFTER the post-snap multi-block reorg + execute live
    // continuation block C9 on top of the restarted post-reorg store vs clean C-only in-memory MPT!
    let rt3 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("build rt3: {e}"));
    let snap_path_3 = snap_dir.path().to_path_buf();
    rt3.block_on(rt3.spawn(async move {
        let (mut snap_reopened_2, snap_backend_3) = open_hybrid_store(&snap_path_3);
        snap_reopened_2
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("snap second reopen genesis: {e}"));
        let c8 = &corpus.reorg_branch[3];
        let code_refs = corpus.pivot_code_refs();
        assert_full_state_bit_identical(
            "post_snap_second_cold_restart_after_reorg_c8",
            &snap_path_3,
            &snap_backend_3,
            &snap_reopened_2,
            &clean_c_store,
            None,
            c8.header.number,
            c8.header.state_root,
            &corpus.watched_addresses,
            &corpus.slot_preimages,
            &code_refs,
        )
        .await;

        // Execute live continuation block C9 AFTER second cold restart!
        let c9 = &corpus.post_reorg_continuation;
        let clean_c_bc = Blockchain::default_with_store(clean_c_store.clone());
        let snap_bc_3 = Blockchain::default_with_store(snap_reopened_2.clone());
        clean_c_bc
            .add_block(c9.clone())
            .unwrap_or_else(|e| panic!("clean C reference C9: {e}"));
        apply_fork_choice_with_deep_reorg(&clean_c_bc, c9.hash(), c8.hash(), c8.hash())
            .await
            .unwrap_or_else(|e| panic!("clean C reference FCU C9: {e}"));

        snap_bc_3
            .add_block_pipeline(c9.clone(), None)
            .unwrap_or_else(|e| panic!("restarted post-reorg EthrexDB C9: {e}"));
        apply_fork_choice_with_deep_reorg(&snap_bc_3, c9.hash(), c8.hash(), c8.hash())
            .await
            .unwrap_or_else(|e| panic!("restarted post-reorg EthrexDB FCU C9: {e}"));
        snap_reopened_2
            .checkpoint_inline_merkle_v2_through(c9.hash())
            .unwrap_or_else(|e| panic!("seal C9: {e}"));

        assert_full_state_bit_identical(
            "post_snap_post_reorg_continuation_c9",
            &snap_path_3,
            &snap_backend_3,
            &snap_reopened_2,
            &clean_c_store,
            None,
            c9.header.number,
            c9.header.state_root,
            &corpus.watched_addresses,
            &corpus.slot_preimages,
            &code_refs,
        )
        .await;
    }))
    .unwrap_or_else(|e| panic!("rt3 join: {e}"));
    rt3.shutdown_timeout(Duration::from_secs(2));
}

fn next_h256(h: H256) -> Option<H256> {
    let val = U256::from_big_endian(h.as_bytes());
    if val == U256::MAX {
        None
    } else {
        Some(H256::from((val + U256::one()).to_big_endian()))
    }
}

/// Download all accounts from `provider` at `root_hash` using production
/// `process_account_range_request` with a small `response_bytes` budget (forcing multi-chunk
/// pagination) and `verify_range` proof verification on EVERY chunk.
async fn download_verified_account_ranges_chunked(
    provider: &Store,
    root_hash: H256,
    response_bytes: u64,
) -> (BTreeMap<H256, AccountState>, usize) {
    let mut start = H256::zero();
    let mut accounts = BTreeMap::new();
    let mut chunks = 0usize;
    loop {
        let resp = process_account_range_request(
            GetAccountRange {
                id: chunks as u64 + 1,
                root_hash,
                starting_hash: start,
                limit_hash: HASH_MAX,
                response_bytes,
            },
            provider.clone(),
        )
        .await
        .unwrap_or_else(|e| panic!("process_account_range_request chunk {chunks}: {e}"));
        let keys: Vec<H256> = resp.accounts.iter().map(|u| u.hash).collect();
        let vals: Vec<Vec<u8>> = resp
            .accounts
            .iter()
            .map(|u| u.account.encode_to_vec())
            .collect();
        let proof: Vec<Vec<u8>> = resp.proof.iter().map(|b| b.to_vec()).collect();
        let has_more = verify_range(root_hash, &start, &keys, &vals, &proof)
            .unwrap_or_else(|e| panic!("verify_range account chunk {chunks} failed: {e}"));
        chunks += 1;
        for u in &resp.accounts {
            accounts.insert(u.hash, u.account);
        }
        if !has_more {
            break;
        }
        let last = resp
            .accounts
            .last()
            .unwrap_or_else(|| panic!("has_more=true with empty account range"))
            .hash;
        match next_h256(last) {
            Some(next) => start = next,
            None => break,
        }
    }
    (accounts, chunks)
}

/// Download all storage slots for a single account at `(state_root, storage_root)` using
/// production `process_storage_ranges_request` with small `response_bytes` (forcing chunked
/// multi-range proofs for large contracts) and `verify_range` on EVERY chunk.
async fn download_verified_storage_ranges_chunked(
    provider: &Store,
    state_root: H256,
    account_hash: H256,
    storage_root: H256,
    response_bytes: u64,
) -> (BTreeMap<H256, U256>, usize) {
    let mut start = H256::zero();
    let mut slots = BTreeMap::new();
    let mut chunks = 0usize;
    loop {
        let resp = process_storage_ranges_request(
            GetStorageRanges {
                id: chunks as u64 + 1,
                root_hash: state_root,
                account_hashes: vec![account_hash],
                starting_hash: start,
                limit_hash: HASH_MAX,
                response_bytes,
            },
            provider.clone(),
        )
        .await
        .unwrap_or_else(|e| panic!("process_storage_ranges_request chunk {chunks}: {e}"));
        let acct_slots = resp.slots.into_iter().next().unwrap_or_default();
        let keys: Vec<H256> = acct_slots.iter().map(|s| s.hash).collect();
        let vals: Vec<Vec<u8>> = acct_slots.iter().map(|s| s.data.encode_to_vec()).collect();
        let proof: Vec<Vec<u8>> = resp.proof.iter().map(|b| b.to_vec()).collect();
        let has_more = verify_range(storage_root, &start, &keys, &vals, &proof)
            .unwrap_or_else(|e| panic!("verify_range storage chunk {chunks} failed: {e}"));
        chunks += 1;
        for s in &acct_slots {
            slots.insert(s.hash, s.data);
        }
        if !has_more {
            break;
        }
        let last = acct_slots
            .last()
            .unwrap_or_else(|| panic!("has_more=true with empty storage chunk"))
            .hash;
        match next_h256(last) {
            Some(next) => start = next,
            None => break,
        }
    }
    (slots, chunks)
}

/// Authenticated Merkle trie delta-healing walk driving production `process_trie_nodes_request`:
/// walks down from `target_trie_root`, skips subtrees whose Merkle hash already matches the local
/// stale-pivot trie, fetches only mismatched/missing nodes via `GetTrieNodes`, authenticates every
/// returned node against its expected Merkle hash, and returns
/// `(healed_leaves, fetched_nodes, reused_subtrees)`.
async fn heal_trie_via_get_trie_nodes(
    provider: &Store,
    state_root: H256,
    account_hash: Option<H256>,
    target_trie_root: H256,
    stale_leaves: &BTreeMap<H256, Vec<u8>>,
) -> (BTreeMap<H256, Vec<u8>>, usize, usize) {
    if target_trie_root == *EMPTY_TRIE_HASH {
        return (BTreeMap::new(), 0, 0);
    }
    let mut stale_trie = Trie::empty_in_memory();
    for (&k, v) in stale_leaves {
        stale_trie
            .insert(k.0.to_vec(), v.clone())
            .unwrap_or_else(|e| panic!("stale trie insert: {e}"));
    }
    let (stale_root, stale_nodes) = stale_trie.collect_changes_since_last_hash(&NativeCrypto);
    if stale_root == target_trie_root {
        return (stale_leaves.clone(), 0, 1);
    }
    let mut local_hashes: BTreeMap<Vec<u8>, H256> = BTreeMap::new();
    for (path, rlp) in stale_nodes {
        local_hashes.insert(path.as_ref().to_vec(), keccak(&rlp));
    }

    let mut healed_leaves: BTreeMap<H256, Vec<u8>> = BTreeMap::new();
    let mut fetched_nodes = 0usize;
    let mut reused_subtrees = 0usize;

    let mut stack: Vec<(Nibbles, NodeRef)> = vec![(
        Nibbles::default(),
        NodeRef::Hash(NodeHash::Hashed(target_trie_root)),
    )];

    while let Some((prefix, node_ref)) = stack.pop() {
        let node = match node_ref {
            NodeRef::Hash(inline_hash @ NodeHash::Inline(_)) => {
                TrieNodeEnum::decode(inline_hash.as_ref())
                    .unwrap_or_else(|e| panic!("decode inline trie node: {e}"))
            }
            NodeRef::Hash(NodeHash::Hashed(expected_hash)) => {
                if local_hashes.get(prefix.as_ref()) == Some(&expected_hash) {
                    reused_subtrees += 1;
                    for (&k, v) in stale_leaves {
                        let k_nib = Nibbles::from_bytes(&k.0);
                        if k_nib.as_ref().starts_with(prefix.as_ref()) {
                            healed_leaves.insert(k, v.clone());
                        }
                    }
                    continue;
                }
                let path_bytes = if prefix.is_empty() {
                    Bytes::new()
                } else if prefix.len() == 64 {
                    Bytes::from(prefix.to_bytes())
                } else {
                    Bytes::from(prefix.encode_compact())
                };
                let pathset = match account_hash {
                    None => vec![path_bytes],
                    Some(acct) => vec![Bytes::copy_from_slice(acct.as_bytes()), path_bytes],
                };
                let resp = process_trie_nodes_request(
                    GetTrieNodes {
                        id: fetched_nodes as u64 + 1,
                        root_hash: state_root,
                        paths: vec![pathset],
                        bytes: 512 * 1024,
                    },
                    provider.clone(),
                )
                .await
                .unwrap_or_else(|e| panic!("process_trie_nodes_request: {e}"));
                assert_eq!(
                    resp.nodes.len(),
                    1,
                    "GetTrieNodes must return exactly 1 node for prefix {:?}",
                    prefix.as_ref()
                );
                let node_rlp = &resp.nodes[0];
                assert_eq!(
                    keccak(node_rlp),
                    expected_hash,
                    "healed trie node hash mismatch!"
                );
                fetched_nodes += 1;
                TrieNodeEnum::decode(node_rlp)
                    .unwrap_or_else(|e| panic!("decode fetched trie node: {e}"))
            }
            NodeRef::Node(arc_node, _) => (*arc_node).clone(),
        };

        match node {
            TrieNodeEnum::Leaf(leaf) => {
                let mut full = prefix.clone();
                full.extend(&leaf.partial);
                let raw_key = full.to_bytes();
                assert_eq!(raw_key.len(), 32, "leaf full path must be 32 bytes");
                healed_leaves.insert(H256::from_slice(&raw_key), leaf.value);
            }
            TrieNodeEnum::Extension(ext) => {
                let mut next_prefix = prefix.clone();
                next_prefix.extend(&ext.prefix);
                stack.push((next_prefix, ext.child));
            }
            TrieNodeEnum::Branch(branch) => {
                for (nibble, choice) in branch.choices.into_iter().enumerate() {
                    if choice.is_valid() {
                        let nibble_u8 =
                            u8::try_from(nibble).unwrap_or_else(|e| panic!("nibble overflow: {e}"));
                        stack.push((prefix.append_new(nibble_u8), choice));
                    }
                }
            }
        }
    }

    (healed_leaves, fetched_nodes, reused_subtrees)
}

/// 3. Chunked Snap/1 Multi-Range Proofs + Authenticated `GetTrieNodes` Delta Healing (`B2 -> B3`)
///    + Amsterdam EIP-7928 / Snap/2 BAL Healing (`apply_bal_flat`) & Parallel BAL Equivalence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_sync_pivot_advance_chunked_healing_and_amsterdam_bal_snap2_equiv() {
    // =========================================================================
    // Part A: Production Snap/1 range servers (`process_account_range_request` +
    // `process_storage_ranges_request` with >= 8 verified chunked storage ranges on the
    // 4,200-slot contract) -> verify 100% B2 trie completeness BEFORE pivot advance ->
    // advance reference B2 -> B3 -> authenticated `process_trie_nodes_request` delta healing ->
    // `process_byte_codes_request` into CodeSlab -> `snap2::reconstruct_and_verify` into
    // EthrexDbHybrid v6 + .lidx == Full Sync at B3!
    // =========================================================================
    let corpus = shared_prague_snap_corpus();

    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = open_memory_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("serial_mpt init: {e}"));
    let genesis_hash = serial_mpt_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("serial_mpt genesis: {e}"))
        .unwrap_or_else(|| panic!("missing genesis"))
        .hash();
    let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());

    for blk in &corpus.pre_pivot[..2] {
        serial_mpt_bc
            .add_block(blk.clone())
            .unwrap_or_else(|e| panic!("serial_mpt B{}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("serial_mpt FCU B{}: {e}", blk.header.number));
    }
    let b2 = &corpus.pre_pivot[1];

    // 1. Download verified multi-chunk account ranges at B2 (512 B budget -> multiple chunks!)
    let (b2_accounts, acct_chunks) =
        download_verified_account_ranges_chunked(&serial_mpt_store, b2.header.state_root, 512)
            .await;
    assert!(
        acct_chunks >= 2,
        "account range test must exercise multi-chunk pagination (got {acct_chunks} chunks)"
    );
    // Authenticate 100% completeness of B2 account download BEFORE advancing to B3!
    assert_eq!(
        recompute_account_mpt_from_scratch(&b2_accounts),
        b2.header.state_root,
        "B2 chunked account range download must be 100% complete before B3 healing"
    );

    // 2. Download verified chunked storage ranges at B2 (32 KiB budget -> >= 8 verified chunks
    //    across the 4,200-slot contract) and authenticate EVERY contract's complete B2 storage root!
    let large_acct_hash = keccak(LARGE_STORAGE_ADDR.as_bytes());
    let mut b2_storages: BTreeMap<H256, BTreeMap<H256, U256>> = BTreeMap::new();
    let mut large_chunks = 0usize;
    for (&acct_hash, acct) in &b2_accounts {
        if acct.storage_root == *EMPTY_TRIE_HASH {
            continue;
        }
        let (slots, chunks) = download_verified_storage_ranges_chunked(
            &serial_mpt_store,
            b2.header.state_root,
            acct_hash,
            acct.storage_root,
            32 * 1024,
        )
        .await;
        assert_eq!(
            recompute_storage_mpt_from_scratch(&slots),
            acct.storage_root,
            "B2 chunked storage download for {acct_hash:#x} must be 100% complete before B3 healing"
        );
        if acct_hash == large_acct_hash {
            large_chunks = chunks;
        }
        b2_storages.insert(acct_hash, slots);
    }
    assert!(
        large_chunks >= 8,
        "large contract must span >= 8 verified chunked storage ranges (got {large_chunks})"
    );

    // 3. Pivot advances B2 -> B3!
    let b3 = &corpus.pre_pivot[2];
    serial_mpt_bc
        .add_block(b3.clone())
        .unwrap_or_else(|e| panic!("serial_mpt B3: {e}"));
    apply_fork_choice_with_deep_reorg(&serial_mpt_bc, b3.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("serial_mpt FCU B3: {e}"));
    assert_ne!(
        b2.header.state_root, b3.header.state_root,
        "pivot B3 must mutate state root relative to B2"
    );

    // 4. Heal stale B2 account trie against B3 via authenticated `process_trie_nodes_request`.
    let stale_acct_rlps: BTreeMap<H256, Vec<u8>> = b2_accounts
        .iter()
        .map(|(&h, a)| (h, a.encode_to_vec()))
        .collect();
    let (healed_acct_rlps, state_nodes_fetched, state_subtrees_reused) =
        heal_trie_via_get_trie_nodes(
            &serial_mpt_store,
            b3.header.state_root,
            None,
            b3.header.state_root,
            &stale_acct_rlps,
        )
        .await;
    assert!(
        state_nodes_fetched > 0 && state_subtrees_reused > 0,
        "pivot advance B2->B3 must fetch >= 1 mutated state node AND reuse >= 1 unchanged state subtree (fetched={state_nodes_fetched}, reused={state_subtrees_reused})"
    );
    let healed_accounts: BTreeMap<H256, AccountState> = healed_acct_rlps
        .into_iter()
        .map(|(h, rlp)| {
            (
                h,
                AccountState::decode(&rlp).unwrap_or_else(|e| panic!("decode healed acct: {e}")),
            )
        })
        .collect();

    // 5. Delta-heal ONLY contracts whose `storage_root` changed between B2 and B3.
    let mut healed_storages = b2_storages;
    let mut total_storage_nodes_fetched = 0usize;
    let mut large_storage_subtrees_reused = 0usize;
    let mut healed_contract_hashes = BTreeSet::new();
    let large_hash = keccak(LARGE_STORAGE_ADDR.as_bytes());
    for (&acct_hash, new_acct) in &healed_accounts {
        let old_root = b2_accounts
            .get(&acct_hash)
            .map_or(*EMPTY_TRIE_HASH, |a| a.storage_root);
        if old_root == new_acct.storage_root {
            continue;
        }
        healed_contract_hashes.insert(acct_hash);
        let stale_slot_rlps: BTreeMap<H256, Vec<u8>> = healed_storages
            .get(&acct_hash)
            .into_iter()
            .flat_map(|m| m.iter())
            .map(|(&k, &v)| (k, v.encode_to_vec()))
            .collect();
        let (healed_slot_rlps, nodes_fetched, subtrees_reused) = heal_trie_via_get_trie_nodes(
            &serial_mpt_store,
            b3.header.state_root,
            Some(acct_hash),
            new_acct.storage_root,
            &stale_slot_rlps,
        )
        .await;
        total_storage_nodes_fetched += nodes_fetched;
        if acct_hash == large_hash {
            large_storage_subtrees_reused = subtrees_reused;
        }
        let decoded_slots: BTreeMap<H256, U256> = healed_slot_rlps
            .into_iter()
            .map(|(k, rlp)| {
                (
                    k,
                    U256::decode(&rlp).unwrap_or_else(|e| panic!("decode healed slot: {e}")),
                )
            })
            .collect();
        if decoded_slots.is_empty() {
            healed_storages.remove(&acct_hash);
        } else {
            healed_storages.insert(acct_hash, decoded_slots);
        }
    }
    let b3_ref_accounts = collect_memory_all_accounts(
        "b3_expected_mutated_contracts",
        &serial_mpt_store,
        b3.header.state_root,
    );
    let expected_mutated_contracts: BTreeSet<H256> = b3_ref_accounts
        .iter()
        .filter_map(|(&acct_hash, new_acct)| {
            let old_root = b2_accounts
                .get(&acct_hash)
                .map_or(*EMPTY_TRIE_HASH, |a| a.storage_root);
            (old_root != new_acct.storage_root).then_some(acct_hash)
        })
        .collect();
    assert_eq!(
        healed_contract_hashes, expected_mutated_contracts,
        "B2->B3 delta healing must heal the EXACT set of contracts whose storage_root changed"
    );
    for (name, addr) in [
        ("STORAGE_RW_ADDR", STORAGE_RW_ADDR),
        ("MEDIUM_STORAGE_ADDR", MEDIUM_STORAGE_ADDR),
        ("LARGE_STORAGE_ADDR", LARGE_STORAGE_ADDR),
    ] {
        assert!(
            healed_contract_hashes.contains(&keccak(addr.as_bytes())),
            "B2->B3 delta healing must heal mutated contract {name}"
        );
    }
    assert!(
        total_storage_nodes_fetched > 0 && large_storage_subtrees_reused > 0,
        "B2->B3 storage delta healing must fetch mutated nodes AND reuse unchanged subtrees in LARGE_STORAGE_ADDR (nodes={total_storage_nodes_fetched}, large_reused={large_storage_subtrees_reused})"
    );

    // 6. Populate `snap2::FlatState`, ingest verified bytecodes into `CodeSlab`, reconstruct &
    //    activate pivot B3 in a brand-new `EthrexDbHybrid` v6 + `.lidx` store.
    let healed_work_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("healed work tempdir: {e}"));
    let flat_dir = healed_work_dir.path().join("flat");
    std::fs::create_dir_all(&flat_dir).unwrap_or_else(|e| panic!("create flat dir: {e}"));
    let flat = FlatState::open(&flat_dir).unwrap_or_else(|e| panic!("open FlatState: {e}"));
    for (&acct_hash, acct) in &healed_accounts {
        flat.put_account(acct_hash, acct)
            .unwrap_or_else(|e| panic!("flat.put_account: {e}"));
        if let Some(slots) = healed_storages.get(&acct_hash) {
            for (&slot_hash, &val) in slots {
                flat.put_slot(acct_hash, slot_hash, val)
                    .unwrap_or_else(|e| panic!("flat.put_slot: {e}"));
            }
        }
    }

    let healed_edb_dir = healed_work_dir.path().join("ethrexdb_healed");
    let (mut healed_edb, healed_backend) = open_hybrid_store(&healed_edb_dir);
    healed_edb
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("healed_edb genesis: {e}"));

    let required_code_hashes: Vec<H256> = healed_accounts
        .values()
        .map(|a| a.code_hash)
        .filter(|h| *h != *EMPTY_KECCAK_HASH)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let bc_resp = process_byte_codes_request(
        GetByteCodes {
            id: 1,
            hashes: required_code_hashes.clone(),
            bytes: 512 * 1024,
        },
        serial_mpt_store.clone(),
    )
    .await
    .unwrap_or_else(|e| panic!("process_byte_codes_request: {e}"));
    assert_eq!(
        bc_resp.codes.len(),
        required_code_hashes.len(),
        "provider must serve every required bytecode"
    );
    let mut code_batch = Vec::with_capacity(bc_resp.codes.len());
    for (expected_hash, raw_code) in required_code_hashes.iter().zip(bc_resp.codes) {
        assert_eq!(
            keccak(&raw_code),
            *expected_hash,
            "served bytecode hash mismatch"
        );
        code_batch.push((*expected_hash, Code::from_bytecode(raw_code, &NativeCrypto)));
    }
    healed_edb
        .write_account_code_batch(code_batch)
        .await
        .unwrap_or_else(|e| panic!("write_account_code_batch: {e}"));

    reconstruct_and_verify(&healed_edb, &flat, &b3.header)
        .await
        .unwrap_or_else(|e| panic!("reconstruct_and_verify healed pivot B3: {e}"));
    flat.destroy()
        .await
        .unwrap_or_else(|e| panic!("destroy flat: {e}"));

    healed_edb
        .add_block_headers(corpus.pre_pivot.iter().map(|b| b.header.clone()).collect())
        .await
        .unwrap_or_else(|e| panic!("add healed headers: {e}"));
    healed_edb
        .add_block(b3.clone())
        .await
        .unwrap_or_else(|e| panic!("add healed pivot body: {e}"));
    let canon_chain: Vec<(u64, H256)> = corpus
        .pre_pivot
        .iter()
        .rev()
        .map(|b| (b.header.number, b.hash()))
        .collect();
    healed_edb
        .forkchoice_update(canon_chain, b3.header.number, b3.hash(), None, None)
        .await
        .unwrap_or_else(|e| panic!("healed pivot FCU: {e}"));
    assert_no_snap_leftovers("healed_pivot_b3", &healed_edb_dir);

    let code_refs = corpus.pivot_code_refs();
    assert_full_state_bit_identical(
        "mid_sync_pivot_advance_healed_b3",
        &healed_edb_dir,
        &healed_backend,
        &healed_edb,
        &serial_mpt_store,
        None,
        b3.header.number,
        b3.header.state_root,
        &corpus.watched_addresses,
        &corpus.slot_preimages,
        &code_refs,
    )
    .await;

    // =========================================================================
    // Part B: Amsterdam EIP-7928 / Snap/2 BAL Healing (`apply_bal_flat` across a
    // partial `DownloadCursor` explicitly splitting `STORAGE_RW_ADDR` (BELOW cursor ->
    // slot-7 mutation + slot-8 deletion applied via `apply_bal_flat`!) from
    // `upper_storage_addr` (ABOVE cursor -> skipped by `apply_bal_flat` and fetched
    // from AB2!)) -> `EthrexDbHybrid` v6 + `.lidx` -> live `add_block_pipeline_bal` +
    // `validate_blocks_statelessly` == in-memory MPT Full Sync!
    // =========================================================================
    let s0 = TestAccount::from_seed_byte(11);
    let s1 = TestAccount::from_seed_byte(12);
    let s2 = TestAccount::from_seed_byte(13);
    let ams_accounts = [s0.clone(), s1.clone(), s2.clone()];

    // Deterministically pick `upper_storage_addr` with `keccak(upper_storage_addr) > keccak(STORAGE_RW_ADDR)`
    // so setting `midpoint = keccak(STORAGE_RW_ADDR)` puts `STORAGE_RW_ADDR` strictly in the
    // fetched lower half and `upper_storage_addr` strictly in the unfetched upper half!
    let rw_acct_hash = keccak(STORAGE_RW_ADDR.as_bytes());
    let upper_storage_addr = (1u64..10_000)
        .map(|n| Address::from_low_u64_be(0x5500_0000 + n))
        .find(|addr| keccak(addr.as_bytes()) > rw_acct_hash)
        .unwrap_or_else(|| panic!("find deterministic upper-keyspace contract address"));
    let upper_acct_hash = keccak(upper_storage_addr.as_bytes());
    assert!(upper_acct_hash > rw_acct_hash);

    let mut ams_genesis = build_test_genesis("fixtures/genesis/l1-bal.json", &ams_accounts);
    ams_genesis.alloc.insert(
        CREATE2_FACTORY_ADDR,
        GenesisAccount {
            code: create2_factory_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    ams_genesis.alloc.insert(
        upper_storage_addr,
        GenesisAccount {
            code: tagged_storage_rw_code(0x03),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    let ams_chain_id = ams_genesis.config.chain_id;

    let ams_rocks_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("ams serial_mpt tempdir: {e}"));
    let mut ams_rocks = open_memory_store(ams_rocks_dir.path());
    ams_rocks
        .add_initial_state(ams_genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("ams serial_mpt init: {e}"));
    let ams_gen_hdr = ams_rocks
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("ams genesis header: {e}"))
        .unwrap_or_else(|| panic!("missing ams genesis"));
    let ams_gen_hash = ams_gen_hdr.hash();
    let ams_rocks_bc = Blockchain::default_with_store(ams_rocks.clone());

    let mut ams_blocks: Vec<(Block, BlockAccessList)> = Vec::with_capacity(4);
    let mut prev_hdr = ams_gen_hdr.clone();

    let ams_tx_batches: [Vec<Transaction>; 4] = [
        // AB1 (initial pivot): write STORAGE_RW slots 7 & 8, upper_storage slot 1, deploy CREATE2 salt 10
        vec![
            s0.sign_eip1559(
                ams_chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 7, 0x111),
                500_000,
            ),
            s1.sign_eip1559(
                ams_chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 8, 0x222),
                500_000,
            ),
            s2.sign_eip1559(
                ams_chain_id,
                0,
                CREATE2_FACTORY_ADDR,
                U256::zero(),
                encode_create2_call(0, 10),
                1_000_000,
            ),
            s0.sign_eip1559(
                ams_chain_id,
                1,
                upper_storage_addr,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0xaaa),
                500_000,
            ),
        ],
        // AB2 (mid-sync BAL catch-up target!):
        // - STORAGE_RW (<= midpoint): delete slot 8 -> 0 AND mutate slot 7 (+0x333)
        // - upper_storage_addr (> midpoint): mutate slot 1 -> 0xbbb (MUST be skipped by apply_bal_flat!)
        // - CREATE2_FACTORY (<= midpoint): deploy salt 11 (code & storage change!)
        vec![
            s0.sign_eip1559(
                ams_chain_id,
                2,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 8, 0),
                500_000,
            ),
            s1.sign_eip1559(
                ams_chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(1, 7, 0x333),
                500_000,
            ),
            s1.sign_eip1559(
                ams_chain_id,
                2,
                upper_storage_addr,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0xbbb),
                500_000,
            ),
            s2.sign_eip1559(
                ams_chain_id,
                1,
                CREATE2_FACTORY_ADDR,
                U256::zero(),
                encode_create2_call(0, 11),
                1_000_000,
            ),
        ],
        // AB3 (post-snap live parallel BAL block)
        vec![
            s0.sign_eip1559(
                ams_chain_id,
                3,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 8, 0x888),
                500_000,
            ),
            s1.sign_eip1559(
                ams_chain_id,
                3,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 9, 0x999),
                500_000,
            ),
        ],
        // AB4 (post-snap live parallel BAL block)
        vec![
            s0.sign_eip1559(
                ams_chain_id,
                4,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(1, 9, 0x111),
                500_000,
            ),
            s2.sign_eip1559(
                ams_chain_id,
                2,
                CREATE2_FACTORY_ADDR,
                U256::zero(),
                encode_create2_call(0, 12),
                1_000_000,
            ),
        ],
    ];

    for (idx, txs) in ams_tx_batches.into_iter().enumerate() {
        let num = (idx + 1) as u64;
        let args = make_payload_args(
            prev_hdr.hash(),
            prev_hdr.timestamp + 12,
            FEE_RECIPIENT,
            0x80 + idx as u8,
            vec![Withdrawal {
                index: idx as u64,
                validator_index: num,
                address: WITHDRAWAL_ADDR_1,
                amount: 100_000 * num,
            }],
            0xb0 + idx as u8,
            Some(num),
        );
        let tpl = create_payload(&args, &ams_rocks, Bytes::new())
            .unwrap_or_else(|e| panic!("ams create_payload AB{num}: {e}"));
        let built = ams_rocks_bc
            .build_payload_with_transactions(tpl, txs)
            .unwrap_or_else(|e| panic!("ams build AB{num}: {e}"));
        let bal = built
            .block_access_list
            .unwrap_or_else(|| panic!("Amsterdam AB{num} must produce BlockAccessList"));
        let blk = built.payload;
        let ret = ams_rocks_bc
            .add_block_pipeline_bal(blk.clone(), Some(Arc::new(bal.clone())))
            .unwrap_or_else(|e| panic!("ams serial_mpt add_block_pipeline_bal AB{num}: {e}"));
        assert!(
            ret.is_none(),
            "in-memory MPT Amsterdam AB{num} must use parallel BAL execution"
        );
        apply_fork_choice_with_deep_reorg(&ams_rocks_bc, blk.hash(), ams_gen_hash, ams_gen_hash)
            .await
            .unwrap_or_else(|e| panic!("ams serial_mpt FCU AB{num}: {e}"));
        prev_hdr = blk.header.clone();
        ams_blocks.push((blk, bal));
    }

    let midpoint = rw_acct_hash;
    let (ab1, _) = &ams_blocks[0];
    let (ab2, bal_ab2) = &ams_blocks[1];

    let ams_snap_work = tempfile::tempdir().unwrap_or_else(|e| panic!("ams snap work: {e}"));
    let ams_flat_dir = ams_snap_work.path().join("flat");
    std::fs::create_dir_all(&ams_flat_dir).unwrap_or_else(|e| panic!("ams flat dir: {e}"));
    let ams_flat = FlatState::open(&ams_flat_dir).unwrap_or_else(|e| panic!("ams FlatState: {e}"));

    let ams_edb_dir = ams_snap_work.path().join("ethrexdb_ams");
    let (mut ams_edb, ams_backend_1) = open_hybrid_store(&ams_edb_dir);
    ams_edb
        .add_initial_state(ams_genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("ams edb init: {e}"));

    let mut cursor = DownloadCursor::new(1);
    let ab1_accounts = collect_memory_all_accounts("ab1_source", &ams_rocks, ab1.header.state_root);
    let mut code_hashes_needed = BTreeSet::new();
    for (&acct_hash, acct) in &ab1_accounts {
        if acct_hash > midpoint {
            continue;
        }
        ams_flat
            .put_account(acct_hash, acct)
            .unwrap_or_else(|e| panic!("ams flat put lower acct: {e}"));
        if acct.code_hash != *EMPTY_KECCAK_HASH {
            code_hashes_needed.insert(acct.code_hash);
        }
        if acct.storage_root != *EMPTY_TRIE_HASH {
            let (slots, _) = download_verified_storage_ranges_chunked(
                &ams_rocks,
                ab1.header.state_root,
                acct_hash,
                acct.storage_root,
                64 * 1024,
            )
            .await;
            for (slot_hash, val) in slots {
                ams_flat
                    .put_slot(acct_hash, slot_hash, val)
                    .unwrap_or_else(|e| panic!("ams flat put lower slot: {e}"));
            }
            cursor.open_storage_ranges(acct_hash, vec![HashRange::new(H256::zero(), HASH_MAX)]);
            cursor.complete_storage(acct_hash);
        }
    }
    cursor.advance_accounts(midpoint);

    // Apply AB2's BAL across the partial cursor: MUST explicitly mutate slot 7 AND delete slot 8
    // on STORAGE_RW_ADDR (<= midpoint) while skipping upper_storage_addr (> midpoint)!
    let bal_stats = apply_bal_flat(&ams_flat, &cursor, &ams_edb, bal_ab2)
        .unwrap_or_else(|e| panic!("apply_bal_flat AB2: {e}"));
    assert!(
        bal_stats.slots_written >= 1 && bal_stats.slots_deleted >= 1,
        "apply_bal_flat must both write AND delete fetched storage slots in lower half: {bal_stats:?}"
    );
    assert!(
        bal_stats.accounts_skipped >= 1 && bal_stats.slots_skipped >= 1,
        "apply_bal_flat must skip unfetched upper-half contract account & slot: {bal_stats:?}"
    );
    // Direct non-vacuous post-BAL flat-state assertions BEFORE downloading upper half!
    let slot7_hash = keccak(H256::from_low_u64_be(7).as_bytes());
    let slot8_hash = keccak(H256::from_low_u64_be(8).as_bytes());
    let upper_slot1_hash = keccak(H256::from_low_u64_be(1).as_bytes());
    assert_eq!(
        ams_flat
            .get_slot(rw_acct_hash, slot7_hash)
            .unwrap_or_else(|e| panic!("flat get rw slot 7: {e}")),
        Some(U256::from(0x111u64 + 0x333u64)),
        "apply_bal_flat must have mutated STORAGE_RW slot 7 directly in FlatState"
    );
    assert_eq!(
        ams_flat
            .get_slot(rw_acct_hash, slot8_hash)
            .unwrap_or_else(|e| panic!("flat get rw slot 8: {e}")),
        None,
        "apply_bal_flat must have deleted STORAGE_RW slot 8 directly in FlatState"
    );
    assert_eq!(
        ams_flat
            .get_slot(upper_acct_hash, upper_slot1_hash)
            .unwrap_or_else(|e| panic!("flat get upper slot 1: {e}")),
        None,
        "apply_bal_flat must NOT write unfetched upper_storage_addr slot 1"
    );

    // Download upper half `(midpoint, HASH_MAX]` at AB2!
    let ab2_accounts = collect_memory_all_accounts("ab2_source", &ams_rocks, ab2.header.state_root);
    for (&acct_hash, acct) in &ab2_accounts {
        if acct_hash <= midpoint {
            continue;
        }
        ams_flat
            .put_account(acct_hash, acct)
            .unwrap_or_else(|e| panic!("ams flat put upper acct: {e}"));
        if acct.code_hash != *EMPTY_KECCAK_HASH {
            code_hashes_needed.insert(acct.code_hash);
        }
        if acct.storage_root != *EMPTY_TRIE_HASH {
            let (slots, _) = download_verified_storage_ranges_chunked(
                &ams_rocks,
                ab2.header.state_root,
                acct_hash,
                acct.storage_root,
                64 * 1024,
            )
            .await;
            for (slot_hash, val) in slots {
                ams_flat
                    .put_slot(acct_hash, slot_hash, val)
                    .unwrap_or_else(|e| panic!("ams flat put upper slot: {e}"));
            }
        }
    }
    cursor.advance_accounts(HASH_MAX);
    assert!(cursor.is_complete());

    let bc_hashes: Vec<H256> = code_hashes_needed.into_iter().collect();
    let bc_resp = process_byte_codes_request(
        GetByteCodes {
            id: 2,
            hashes: bc_hashes.clone(),
            bytes: 512 * 1024,
        },
        ams_rocks.clone(),
    )
    .await
    .unwrap_or_else(|e| panic!("ams process_byte_codes_request: {e}"));
    assert_eq!(
        bc_resp.codes.len(),
        bc_hashes.len(),
        "Amsterdam bytecode provider must return every requested bytecode"
    );
    let code_batch: Vec<(H256, Code)> = bc_hashes
        .iter()
        .zip(bc_resp.codes)
        .map(|(&h, raw)| {
            assert_eq!(keccak(&raw), h);
            (h, Code::from_bytecode(raw, &NativeCrypto))
        })
        .collect();
    ams_edb
        .write_account_code_batch(code_batch)
        .await
        .unwrap_or_else(|e| panic!("ams write_account_code_batch: {e}"));

    reconstruct_and_verify(&ams_edb, &ams_flat, &ab2.header)
        .await
        .unwrap_or_else(|e| panic!("ams reconstruct_and_verify AB2: {e}"));
    ams_flat
        .destroy()
        .await
        .unwrap_or_else(|e| panic!("ams destroy flat: {e}"));

    ams_edb
        .add_block_headers(vec![ab1.header.clone(), ab2.header.clone()])
        .await
        .unwrap_or_else(|e| panic!("ams add pivot headers: {e}"));
    ams_edb
        .add_block(ab2.clone())
        .await
        .unwrap_or_else(|e| panic!("ams add AB2 body: {e}"));
    ams_edb
        .forkchoice_update(
            vec![(2, ab2.hash()), (1, ab1.hash())],
            2,
            ab2.hash(),
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("ams pivot FCU: {e}"));
    ams_edb
        .flush_all_cfs()
        .unwrap_or_else(|e| panic!("ams flush: {e}"));
    drop(ams_edb);
    drop(ams_backend_1);

    // Cold-reopen snap/2-synced Amsterdam EthrexDB v6 and execute live parallel BAL blocks AB3 -> AB4!
    let (mut ams_edb_reopened, ams_backend_2) = open_hybrid_store(&ams_edb_dir);
    ams_edb_reopened
        .add_initial_state(ams_genesis)
        .await
        .unwrap_or_else(|e| panic!("ams reopen genesis: {e}"));
    let ams_edb_bc = Blockchain::default_with_store(ams_edb_reopened.clone());

    for (blk, bal) in &ams_blocks[2..4] {
        let ret = ams_edb_bc
            .add_block_pipeline_bal(blk.clone(), Some(Arc::new(bal.clone())))
            .unwrap_or_else(|e| {
                panic!(
                    "ams snap/2 EthrexDB add_block_pipeline_bal AB{}: {e}",
                    blk.header.number
                )
            });
        assert!(
            ret.is_none(),
            "snap/2-synced EthrexDB Amsterdam AB{} must execute on parallel BAL path",
            blk.header.number
        );
        apply_fork_choice_with_deep_reorg(&ams_edb_bc, blk.hash(), ab2.hash(), ab2.hash())
            .await
            .unwrap_or_else(|e| panic!("ams edb FCU AB{}: {e}", blk.header.number));
    }

    let live_ams_blocks: Vec<Block> = ams_blocks[2..4].iter().map(|(b, _)| b.clone()).collect();
    assert_stateless_guest_and_negative_probe(
        "amsterdam_post_snap2_ab3_ab4_guest",
        &ams_edb_bc,
        &live_ams_blocks,
    )
    .await;

    let (ab4, _) = &ams_blocks[3];
    ams_edb_reopened
        .checkpoint_inline_merkle_v2_through(ab4.hash())
        .unwrap_or_else(|e| panic!("ams seal AB4: {e}"));
    let ams_watched = vec![
        s0.address,
        s1.address,
        s2.address,
        STORAGE_RW_ADDR,
        upper_storage_addr,
        CREATE2_FACTORY_ADDR,
        FEE_RECIPIENT,
        WITHDRAWAL_ADDR_1,
    ];
    let mut ams_slot_preimages = BTreeMap::new();
    ams_slot_preimages.insert(
        STORAGE_RW_ADDR,
        [7u64, 8, 9]
            .into_iter()
            .map(H256::from_low_u64_be)
            .collect(),
    );
    ams_slot_preimages.insert(upper_storage_addr, vec![H256::from_low_u64_be(1)]);
    ams_slot_preimages.insert(
        CREATE2_FACTORY_ADDR,
        (0u64..=2).map(H256::from_low_u64_be).collect(),
    );
    let rw_code = storage_rw_code().to_vec();
    let upper_code = tagged_storage_rw_code(0x03).to_vec();
    let c2_factory_code = create2_factory_code().to_vec();
    let c2_child = create2_child_runtime_code();
    let ams_codes = vec![
        ("storage_rw", keccak(&rw_code), rw_code.as_slice()),
        ("upper_storage", keccak(&upper_code), upper_code.as_slice()),
        (
            "create2_factory",
            keccak(&c2_factory_code),
            c2_factory_code.as_slice(),
        ),
        ("create2_child", keccak(&c2_child), c2_child.as_slice()),
    ];
    assert_full_state_bit_identical(
        "amsterdam_snap2_bal_after_live_ab4",
        &ams_edb_dir,
        &ams_backend_2,
        &ams_edb_reopened,
        &ams_rocks,
        None,
        ab4.header.number,
        ab4.header.state_root,
        &ams_watched,
        &ams_slot_preimages,
        &ams_codes,
    )
    .await;
}

/// 4. Adversarial Byzantine Snap Proof, Wrong-Hash Bytecode, Incomplete/Forged Pivot, and Forged
///    BAL Rejection (Fail-Closed): proves corrupt/truncated data is rejected at BOTH the range
///    verifier boundary AND EthrexDB v6 staging/activation, leaving every persistent file &
///    sidecar byte-for-byte identical before and after cold restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adversarial_byzantine_snap_proof_bytecode_and_incomplete_pivot_rejection() {
    let corpus = shared_prague_snap_corpus();

    let mut provider = Store::new("", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("adv in-memory provider store: {e}"));
    provider
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("adv provider init: {e}"));
    let genesis_hash = provider
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("adv genesis: {e}"))
        .unwrap_or_else(|| panic!("missing adv genesis"))
        .hash();
    let provider_bc = Blockchain::default_with_store(provider.clone());
    for blk in &corpus.pre_pivot {
        provider_bc
            .add_block(blk.clone())
            .unwrap_or_else(|e| panic!("provider B{}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&provider_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("provider FCU B{}: {e}", blk.header.number));
    }
    let pivot = corpus.pivot();
    let pivot_root = pivot.header.state_root;

    // --- 4.1 Forged Account Range Proofs MUST fail closed ---
    let acct_resp = process_account_range_request(
        GetAccountRange {
            id: 1,
            root_hash: pivot_root,
            starting_hash: H256::zero(),
            limit_hash: HASH_MAX,
            response_bytes: 512,
        },
        provider.clone(),
    )
    .await
    .unwrap_or_else(|e| panic!("fetch partial account range: {e}"));
    assert!(
        acct_resp.accounts.len() >= 3 && !acct_resp.proof.is_empty(),
        "partial account range must have >= 3 accounts and non-empty edge proof"
    );
    let valid_keys: Vec<H256> = acct_resp.accounts.iter().map(|u| u.hash).collect();
    let valid_vals: Vec<Vec<u8>> = acct_resp
        .accounts
        .iter()
        .map(|u| u.account.encode_to_vec())
        .collect();
    let valid_proof: Vec<Vec<u8>> = acct_resp.proof.iter().map(|b| b.to_vec()).collect();
    assert!(
        verify_range(
            pivot_root,
            &H256::zero(),
            &valid_keys,
            &valid_vals,
            &valid_proof
        )
        .unwrap_or_else(|e| panic!("baseline valid account range must verify: {e}")),
        "partial account range must report has_more == true"
    );

    // (a) 1-bit balance mutation in an account leaf
    let mut forged_vals = valid_vals.clone();
    let mut tampered_acct = acct_resp.accounts[1].account;
    tampered_acct.balance = tampered_acct.balance.saturating_add(U256::one());
    forged_vals[1] = tampered_acct.encode_to_vec();
    assert!(
        verify_range(
            pivot_root,
            &H256::zero(),
            &valid_keys,
            &forged_vals,
            &valid_proof
        )
        .is_err(),
        "forged account balance MUST be rejected by verify_range"
    );

    // (b) 1-bit proof node corruption on deduplicated root & right-edge proof nodes
    let mut dedup_seen = BTreeSet::new();
    let dedup_proof: Vec<Vec<u8>> = valid_proof
        .iter()
        .filter(|n| dedup_seen.insert(keccak(n)))
        .cloned()
        .collect();
    assert!(
        verify_range(
            pivot_root,
            &H256::zero(),
            &valid_keys,
            &valid_vals,
            &dedup_proof
        )
        .unwrap_or_else(|e| panic!("deduplicated valid proof must verify: {e}")),
        "deduplicated valid account proof must still verify"
    );
    let mut forged_root_proof = dedup_proof.clone();
    let root_last = forged_root_proof[0]
        .last_mut()
        .unwrap_or_else(|| panic!("root proof node must be non-empty"));
    *root_last ^= 0x01;
    assert!(
        verify_range(
            pivot_root,
            &H256::zero(),
            &valid_keys,
            &valid_vals,
            &forged_root_proof
        )
        .is_err(),
        "corrupted root proof node MUST be rejected by verify_range"
    );
    let mut forged_edge_proof = dedup_proof;
    let edge_last = forged_edge_proof
        .last_mut()
        .and_then(|n| n.last_mut())
        .unwrap_or_else(|| panic!("edge proof node must be non-empty"));
    *edge_last ^= 0x01;
    assert!(
        verify_range(
            pivot_root,
            &H256::zero(),
            &valid_keys,
            &valid_vals,
            &forged_edge_proof
        )
        .is_err(),
        "corrupted right-edge proof node MUST be rejected by verify_range"
    );

    // (c) Middle-leaf omission attack
    let mut omitted_keys = valid_keys.clone();
    let mut omitted_vals = valid_vals.clone();
    omitted_keys.remove(1);
    omitted_vals.remove(1);
    assert!(
        verify_range(
            pivot_root,
            &H256::zero(),
            &omitted_keys,
            &omitted_vals,
            &valid_proof
        )
        .is_err(),
        "omitted middle account leaf MUST be rejected by verify_range"
    );

    // (d) Duplicate / non-monotonic key attack
    let mut dup_keys = valid_keys.clone();
    dup_keys[1] = dup_keys[0];
    assert!(
        verify_range(
            pivot_root,
            &H256::zero(),
            &dup_keys,
            &valid_vals,
            &valid_proof
        )
        .is_err(),
        "non-monotonic duplicate account key MUST be rejected by verify_range"
    );

    // (e) Empty proof on partial range
    assert!(
        verify_range(pivot_root, &H256::zero(), &valid_keys, &valid_vals, &[]).is_err(),
        "empty proof on partial account range MUST be rejected by verify_range"
    );

    // --- 4.2 Forged Chunked Storage Range Proofs MUST fail closed ---
    let large_acct_hash = keccak(LARGE_STORAGE_ADDR.as_bytes());
    let large_storage_root = collect_memory_all_accounts("adv_large", &provider, pivot_root)
        .get(&large_acct_hash)
        .unwrap_or_else(|| panic!("missing LARGE_STORAGE_ADDR"))
        .storage_root;
    let stor_resp = process_storage_ranges_request(
        GetStorageRanges {
            id: 2,
            root_hash: pivot_root,
            account_hashes: vec![large_acct_hash],
            starting_hash: H256::zero(),
            limit_hash: HASH_MAX,
            response_bytes: 4 * 1024,
        },
        provider.clone(),
    )
    .await
    .unwrap_or_else(|e| panic!("fetch partial large storage range: {e}"));
    let stor_slots = stor_resp
        .slots
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("expected large contract slots"));
    assert!(stor_slots.len() >= 10 && !stor_resp.proof.is_empty());
    let s_keys: Vec<H256> = stor_slots.iter().map(|s| s.hash).collect();
    let s_vals: Vec<Vec<u8>> = stor_slots.iter().map(|s| s.data.encode_to_vec()).collect();
    let s_proof: Vec<Vec<u8>> = stor_resp.proof.iter().map(|b| b.to_vec()).collect();
    assert!(
        verify_range(
            large_storage_root,
            &H256::zero(),
            &s_keys,
            &s_vals,
            &s_proof
        )
        .unwrap_or_else(|e| panic!("baseline valid storage range must verify: {e}")),
        "partial storage range must report has_more == true"
    );

    let mut forged_s_vals = s_vals.clone();
    forged_s_vals[3] = (stor_slots[3].data ^ U256::one()).encode_to_vec();
    assert!(
        verify_range(
            large_storage_root,
            &H256::zero(),
            &s_keys,
            &forged_s_vals,
            &s_proof
        )
        .is_err(),
        "forged storage slot value MUST be rejected by verify_range"
    );
    let truncated_proof = &s_proof[..s_proof.len() - 1];
    assert!(
        verify_range(
            large_storage_root,
            &H256::zero(),
            &s_keys,
            &s_vals,
            truncated_proof
        )
        .is_err(),
        "truncated storage edge proof MUST be rejected by verify_range"
    );
    assert!(
        verify_complete_range(large_storage_root, &s_keys, &s_vals).is_err(),
        "incomplete storage range MUST be rejected by verify_complete_range"
    );

    // --- 4.3 Wrong-Hash Bytecode Payload MUST fail closed with exact hash-mismatch error,
    //         persist zero metadata/code across cold restart, AND allow valid bytecode control ---
    let valid_code_bytes = create2_factory_code();
    let target_code_hash = keccak(valid_code_bytes.as_ref());
    let bc_resp = process_byte_codes_request(
        GetByteCodes {
            id: 3,
            hashes: vec![target_code_hash],
            bytes: 64 * 1024,
        },
        provider.clone(),
    )
    .await
    .unwrap_or_else(|e| panic!("fetch valid bytecode: {e}"));
    assert_eq!(bc_resp.codes.len(), 1);
    assert_eq!(bc_resp.codes[0].as_ref(), valid_code_bytes.as_ref());

    let mut poisoned_code = bc_resp.codes[0].to_vec();
    poisoned_code[0] ^= 0xff;
    assert_ne!(keccak(&poisoned_code), target_code_hash);

    let adv_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("adv tempdir: {e}"));
    let poison_dir = adv_dir.path().join("ethrexdb_poison_probe");
    {
        let (poison_edb, _) = open_hybrid_store(&poison_dir);
        let wrong_hash_code =
            Code::from_bytecode_unchecked(Bytes::from(poisoned_code), target_code_hash);

        let err1 = poison_edb
            .add_account_code(wrong_hash_code.clone())
            .await
            .expect_err("EthrexDbHybrid CodeSlab add_account_code MUST reject wrong-hash bytecode");
        assert!(
            err1.to_string().contains("bytecode hash mismatch"),
            "expected explicit 'bytecode hash mismatch' error on add_account_code, got: {err1}"
        );
        let err2 = poison_edb
            .write_account_code_batch(vec![(target_code_hash, wrong_hash_code)])
            .await
            .expect_err(
                "EthrexDbHybrid CodeSlab write_account_code_batch MUST reject wrong-hash bytecode",
            );
        assert!(
            err2.to_string().contains("bytecode hash mismatch"),
            "expected explicit 'bytecode hash mismatch' error on write_account_code_batch, got: {err2}"
        );

        assert_eq!(
            poison_edb
                .read(ACCOUNT_CODE_METADATA, target_code_hash.as_bytes().to_vec())
                .unwrap_or_else(|e| panic!("read absent metadata: {e}")),
            None,
            "rejected wrong-hash bytecode must NOT write ACCOUNT_CODE_METADATA"
        );
        assert!(
            poison_edb
                .get_account_code_no_cache(target_code_hash)
                .unwrap_or_else(|e| panic!("read rejected code: {e}"))
                .is_none(),
            "rejected wrong-hash bytecode must NOT be persisted in CodeSlab"
        );
        assert!(
            !poison_edb
                .verify_account_code_integrity(target_code_hash)
                .unwrap_or_else(|e| panic!("verify rejected code integrity: {e}")),
            "rejected wrong-hash bytecode must not pass verify_account_code_integrity"
        );
        poison_edb
            .flush_all_cfs()
            .unwrap_or_else(|e| panic!("flush poison_edb: {e}"));
    }

    // Cold-reopen `poison_edb`, confirm rejected hash is STILL absent, then run valid-write control!
    {
        let (poison_reopened, _) = open_hybrid_store(&poison_dir);
        assert_eq!(
            poison_reopened
                .read(ACCOUNT_CODE_METADATA, target_code_hash.as_bytes().to_vec())
                .unwrap_or_else(|e| panic!("reopened absent metadata: {e}")),
            None
        );
        assert!(
            poison_reopened
                .get_account_code_no_cache(target_code_hash)
                .unwrap_or_else(|e| panic!("reopened absent code: {e}"))
                .is_none()
        );
        // Valid-write positive control on the exact same store:
        poison_reopened
            .add_account_code(Code::from_bytecode(valid_code_bytes.clone(), &NativeCrypto))
            .await
            .unwrap_or_else(|e| panic!("valid bytecode control write must succeed: {e}"));
        assert!(
            poison_reopened
                .verify_account_code_integrity(target_code_hash)
                .unwrap_or_else(|e| panic!("valid control integrity: {e}")),
            "valid bytecode control must pass verify_account_code_integrity"
        );
        assert_eq!(
            poison_reopened
                .get_code_metadata(target_code_hash)
                .unwrap_or_else(|e| panic!("valid control metadata: {e}")),
            Some(CodeMetadata {
                length: valid_code_bytes.len() as u64
            })
        );
        let read_back = poison_reopened
            .get_account_code_no_cache(target_code_hash)
            .unwrap_or_else(|e| panic!("valid control readback: {e}"))
            .unwrap_or_else(|| panic!("valid control missing code"));
        assert_eq!(read_back.code(), valid_code_bytes.as_ref());
    }

    // --- 4.4 Missing-Slot Incomplete Pivot & Forged-Leaf Pivots MUST fail closed through
    //         EthrexDbHybrid staging/activation AND leave EVERY persistent file, sidecar,
    //         generation counter, durable head block, and canonical pointer byte-identical! ---
    let edb_dir = adv_dir.path().join("ethrexdb_adv");
    let (mut edb, edb_backend) = open_hybrid_store(&edb_dir);
    edb.add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("adv edb genesis: {e}"));
    let genesis_hdr = edb
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("adv genesis header: {e}"))
        .unwrap_or_else(|| panic!("missing adv genesis"));
    let genesis_root = genesis_hdr.state_root;
    edb.flush_all_cfs()
        .unwrap_or_else(|e| panic!("flush adv genesis: {e}"));

    // Capture full pre-rejection durable snapshot of `edb`!
    assert_ethrexdb_lidx_attached("adv_pre_rejection", &edb_dir, &edb_backend);
    let pre_durable_head = edb.inline_merkle_v2_durable_head_block();
    let pre_generation = edb.inline_merkle_v2_generation();
    let pre_latest_num = edb
        .get_latest_block_number()
        .unwrap_or_else(|e| panic!("pre latest num: {e}"));
    let pre_canon_0 = edb
        .get_canonical_block_hash_sync(0)
        .unwrap_or_else(|e| panic!("pre canonical[0]: {e}"));
    assert_eq!(pre_canon_0, Some(genesis_hdr.hash()));
    let pre_dat_hash = file_keccak("pre ethrexdb.dat", &edb_dir.join(ETHREXDB_DATA_FILENAME));
    let pre_lidx_hash = file_keccak(
        "pre ethrexdb.dat.lidx",
        &edb_dir.join(ETHREXDB_LIDX_FILENAME),
    );
    let pre_code_hash = file_keccak("pre ethrexdb.code", &edb_dir.join(ETHREXDB_CODE_FILENAME));
    let pre_dir_entries = list_sorted_dir_names("pre edb_dir", &edb_dir);

    let all_pivot_accounts = collect_memory_all_accounts("adv_incomplete", &provider, pivot_root);
    let dropped_slot_hash = keccak(H256::from_low_u64_be(4097).as_bytes());

    // Attack A: Missing 1 single storage slot out of 4,200!
    // Attack B: Forged 1-bit account balance in FlatState!
    // Attack C: Forged 1-bit storage slot value in FlatState!
    for (attack_name, drop_slot, forge_acct_bal, forge_slot_val) in [
        ("missing_single_slot", true, false, false),
        ("forged_account_balance", false, true, false),
        ("forged_storage_slot", false, false, true),
    ] {
        let flat_dir = adv_dir.path().join(format!("flat_{attack_name}"));
        std::fs::create_dir_all(&flat_dir)
            .unwrap_or_else(|e| panic!("create flat_{attack_name}: {e}"));
        let flat =
            FlatState::open(&flat_dir).unwrap_or_else(|e| panic!("open flat_{attack_name}: {e}"));
        let mut mutated = false;
        for (&acct_hash, &acct) in &all_pivot_accounts {
            let mut acct_to_put = acct;
            if forge_acct_bal && acct_hash == large_acct_hash {
                acct_to_put.balance = acct_to_put.balance.saturating_add(U256::one());
                mutated = true;
            }
            flat.put_account(acct_hash, &acct_to_put)
                .unwrap_or_else(|e| panic!("put acct ({attack_name}): {e}"));
            if let Some(iter) = provider
                .iter_storage_from(pivot_root, acct_hash, H256::zero())
                .unwrap_or_else(|e| panic!("iter storage ({attack_name}): {e}"))
            {
                for (slot_hash, val) in iter {
                    if acct_hash == large_acct_hash && slot_hash == dropped_slot_hash {
                        if drop_slot {
                            mutated = true;
                            continue;
                        }
                        if forge_slot_val {
                            mutated = true;
                            flat.put_slot(acct_hash, slot_hash, val ^ U256::one())
                                .unwrap_or_else(|e| panic!("put forged slot: {e}"));
                            continue;
                        }
                    }
                    flat.put_slot(acct_hash, slot_hash, val)
                        .unwrap_or_else(|e| panic!("put slot ({attack_name}): {e}"));
                }
            }
        }
        assert!(mutated, "{attack_name}: attack must mutate target entry");

        let err = reconstruct_and_verify(&edb, &flat, &pivot.header)
            .await
            .expect_err(&format!(
                "{attack_name}: corrupted/incomplete pivot MUST fail closed"
            ));
        assert!(
            matches!(err, SyncError::StateRootMismatch(expected, actual) if expected == pivot_root && actual != pivot_root),
            "{attack_name}: expected SyncError::StateRootMismatch, got: {err:?}"
        );
        flat.destroy()
            .await
            .unwrap_or_else(|e| panic!("destroy flat_{attack_name}: {e}"));

        // Immediately after rejection: EVERY persistent artifact & metadata counter MUST be
        // byte-for-byte identical to pre-rejection state!
        assert_no_snap_leftovers(attack_name, &edb_dir);
        assert_eq!(edb.inline_merkle_v2_head_root(), Some(genesis_root));
        assert_eq!(edb.inline_merkle_v2_durable_head_block(), pre_durable_head);
        assert_eq!(edb.inline_merkle_v2_generation(), pre_generation);
        assert_eq!(
            edb.get_latest_block_number()
                .unwrap_or_else(|e| panic!("{attack_name} latest num: {e}")),
            pre_latest_num
        );
        assert_eq!(
            edb.get_canonical_block_hash_sync(0)
                .unwrap_or_else(|e| panic!("{attack_name} canonical[0]: {e}")),
            pre_canon_0
        );
        assert_eq!(
            file_keccak(attack_name, &edb_dir.join(ETHREXDB_DATA_FILENAME)),
            pre_dat_hash,
            "{attack_name}: ethrexdb.dat bytes MUST remain untouched on rejected pivot"
        );
        assert_eq!(
            file_keccak(attack_name, &edb_dir.join(ETHREXDB_LIDX_FILENAME)),
            pre_lidx_hash,
            "{attack_name}: ethrexdb.dat.lidx bytes MUST remain untouched on rejected pivot"
        );
        assert_eq!(
            file_keccak(attack_name, &edb_dir.join(ETHREXDB_CODE_FILENAME)),
            pre_code_hash,
            "{attack_name}: ethrexdb.code bytes MUST remain untouched on rejected pivot"
        );
        assert_eq!(
            list_sorted_dir_names(attack_name, &edb_dir),
            pre_dir_entries,
            "{attack_name}: directory entries MUST remain identical on rejected pivot"
        );
        assert_eq!(
            edb.verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("{attack_name} verify genesis: {e}")),
            Some(genesis_root)
        );
    }
    drop(edb);
    drop(edb_backend);

    // Cold-reopen from disk and confirm EVERY persistent artifact & attached `.lidx` survived
    // all 3 rejected pivots byte-for-byte intact!
    let (mut reopened, reopened_backend) = open_hybrid_store(&edb_dir);
    let raw_genesis_hdr = reopened
        .read(HEADERS, genesis_hdr.hash().encode_to_vec())
        .unwrap_or_else(|e| panic!("reopened raw HEADERS[genesis]: {e}"))
        .unwrap_or_else(|| panic!("reopened missing raw HEADERS[genesis]"));
    assert_eq!(keccak(&raw_genesis_hdr), genesis_hdr.hash());
    reopened
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("reopened adv boot with existing genesis: {e}"));
    assert_ethrexdb_lidx_attached(
        "adv_reopened_after_rejected_pivots",
        &edb_dir,
        &reopened_backend,
    );
    assert_eq!(reopened.inline_merkle_v2_head_root(), Some(genesis_root));
    assert_eq!(
        reopened.inline_merkle_v2_durable_head_block(),
        pre_durable_head
    );
    assert_eq!(
        reopened
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("reopened latest num: {e}")),
        pre_latest_num
    );
    assert_eq!(
        reopened
            .get_canonical_block_hash_sync(0)
            .unwrap_or_else(|e| panic!("reopened canonical[0]: {e}")),
        pre_canon_0
    );
    assert_eq!(
        file_keccak(
            "reopened ethrexdb.dat",
            &edb_dir.join(ETHREXDB_DATA_FILENAME)
        ),
        pre_dat_hash
    );
    assert_eq!(
        file_keccak(
            "reopened ethrexdb.dat.lidx",
            &edb_dir.join(ETHREXDB_LIDX_FILENAME)
        ),
        pre_lidx_hash
    );
    assert_eq!(
        file_keccak(
            "reopened ethrexdb.code",
            &edb_dir.join(ETHREXDB_CODE_FILENAME)
        ),
        pre_code_hash
    );
    assert_no_snap_leftovers("reopened_after_rejected_pivots", &edb_dir);
    assert_eq!(
        reopened
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("verify reopened genesis: {e}")),
        Some(genesis_root)
    );
    drop(reopened);
    drop(reopened_backend);

    // --- 4.5 Forged Amsterdam BAL Rejection across BOTH `bal_healing::try_apply_bal_block`
    //         (with positive control & non-persistence checks) AND `snap2::apply_bal_flat ->
    //         reconstruct_and_verify` (the exact Snap/2 healing path exercised in Test 3B)! ---
    let s0 = TestAccount::from_seed_byte(21);
    let ams_genesis = build_test_genesis("fixtures/genesis/l1-bal.json", std::slice::from_ref(&s0));
    let ams_chain_id = ams_genesis.config.chain_id;
    let mut ams_store =
        Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("ams in-mem store: {e}"));
    ams_store
        .add_initial_state(ams_genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("ams in-mem init: {e}"));
    let ams_gen_hdr = ams_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("ams gen hdr: {e}"))
        .unwrap_or_else(|| panic!("missing ams gen hdr"));
    let ams_bc = Blockchain::default_with_store(ams_store.clone());
    let tx = s0.sign_eip1559(
        ams_chain_id,
        0,
        STORAGE_RW_ADDR,
        U256::zero(),
        encode_storage_rw_call(0, 7, 0x4242),
        500_000,
    );
    let args = make_payload_args(
        ams_gen_hdr.hash(),
        ams_gen_hdr.timestamp + 12,
        FEE_RECIPIENT,
        0x99,
        vec![],
        0xc1,
        Some(1),
    );
    let tpl = create_payload(&args, &ams_store, Bytes::new())
        .unwrap_or_else(|e| panic!("ams adv create_payload: {e}"));
    let built = ams_bc
        .build_payload_with_transactions(tpl, vec![tx])
        .unwrap_or_else(|e| panic!("ams adv build: {e}"));
    let valid_bal = built
        .block_access_list
        .unwrap_or_else(|| panic!("missing BAL"));
    let valid_hdr = built.payload.header;

    // Construct tampered BAL (1-bit storage post-value flip).
    let mut bad_accounts = valid_bal.accounts().to_vec();
    let mut flipped = false;
    for acct in &mut bad_accounts {
        if acct.address == STORAGE_RW_ADDR {
            for slot in &mut acct.storage_changes {
                if let Some(last) = slot.slot_changes.last_mut() {
                    last.post_value ^= U256::one();
                    flipped = true;
                }
            }
        }
    }
    assert!(flipped, "must flip at least one BAL storage post_value");
    let bad_bal = BlockAccessList::from_accounts(bad_accounts);

    // (a) `bal_healing::try_apply_bal_block` rejects `bad_bal` with `BadHash` and persists nothing!
    let bad_hash_err = try_apply_bal_block(
        &ams_store,
        &valid_hdr,
        &bad_bal,
        ams_gen_hdr.state_root,
        ams_gen_hdr.hash(),
    )
    .expect_err("tampered BAL must be rejected by try_apply_bal_block");
    assert!(
        matches!(bad_hash_err, ApplyBalError::BadHash { .. }),
        "expected ApplyBalError::BadHash, got: {bad_hash_err:?}"
    );
    assert!(
        ams_store
            .get_block_access_list_no_cache(valid_hdr.hash())
            .unwrap_or_else(|e| panic!("check unpersisted bad BAL: {e}"))
            .is_none(),
        "rejected BadHash BAL must NOT be persisted"
    );

    // (b) Forged header matching `bad_bal` hash STILL fails with `BadStateRoot` and persists nothing!
    let mut forged_hdr = valid_hdr.clone();
    forged_hdr.block_access_list_hash = Some(bad_bal.compute_hash(&NativeCrypto));
    forged_hdr.hash = Default::default();
    let bad_root_err = try_apply_bal_block(
        &ams_store,
        &forged_hdr,
        &bad_bal,
        ams_gen_hdr.state_root,
        ams_gen_hdr.hash(),
    )
    .expect_err("forged BAL with matching header hash must still fail state root check");
    assert!(
        matches!(bad_root_err, ApplyBalError::BadStateRoot { .. }),
        "expected ApplyBalError::BadStateRoot, got: {bad_root_err:?}"
    );
    assert!(
        ams_store
            .get_block_access_list_no_cache(forged_hdr.hash())
            .unwrap_or_else(|e| panic!("check unpersisted forged BAL: {e}"))
            .is_none(),
        "rejected BadStateRoot BAL must NOT be persisted"
    );

    // Snapshot genesis accounts & storage slots before (c) advances `ams_store`'s trie to block 1.
    let ams_gen_snapshot: Vec<_> =
        collect_memory_all_accounts("ams_adv_gen", &ams_store, ams_gen_hdr.state_root)
            .into_iter()
            .map(|(acct_hash, acct)| {
                let mut slots = Vec::new();
                if acct.storage_root != *EMPTY_TRIE_HASH
                    && let Some(iter) = ams_store
                        .iter_storage_from(ams_gen_hdr.state_root, acct_hash, H256::zero())
                        .unwrap_or_else(|e| panic!("ams adv iter storage: {e}"))
                {
                    for (slot_hash, val) in iter {
                        slots.push((slot_hash, val));
                    }
                }
                (acct_hash, acct, slots)
            })
            .collect();

    // (c) Positive control through the exact same `try_apply_bal_block` succeeds & persists BAL!
    let applied_root = try_apply_bal_block(
        &ams_store,
        &valid_hdr,
        &valid_bal,
        ams_gen_hdr.state_root,
        ams_gen_hdr.hash(),
    )
    .unwrap_or_else(|e| panic!("positive control try_apply_bal_block must succeed: {e}"));
    assert_eq!(applied_root, valid_hdr.state_root);
    assert_eq!(
        ams_store
            .get_block_access_list_no_cache(valid_hdr.hash())
            .unwrap_or_else(|e| panic!("read persisted valid BAL: {e}")),
        Some(valid_bal.clone())
    );

    // (d) Negative test AND matching positive control on the EXACT Snap/2 path
    //     (`apply_bal_flat` -> `reconstruct_and_verify` into `EthrexDbHybrid` v6):
    //     - `bad_bal` MUST fail closed with `StateRootMismatch` without mutating `ams_adv_edb`.
    //     - `valid_bal` on the exact same genesis snapshot + `full_cursor` MUST succeed and
    //       verify to `valid_hdr.state_root`!
    let ams_adv_edb_dir = adv_dir.path().join("ethrexdb_ams_adv");
    let (mut ams_adv_edb, _) = open_hybrid_store(&ams_adv_edb_dir);
    ams_adv_edb
        .add_initial_state(ams_genesis)
        .await
        .unwrap_or_else(|e| panic!("ams adv edb init: {e}"));
    let populate_ams_flat = |dir: &Path| {
        std::fs::create_dir_all(dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        let flat = FlatState::open(dir).unwrap_or_else(|e| panic!("open {}: {e}", dir.display()));
        let mut cursor = DownloadCursor::new(1);
        for (acct_hash, acct, slots) in &ams_gen_snapshot {
            flat.put_account(*acct_hash, acct)
                .unwrap_or_else(|e| panic!("ams adv put acct: {e}"));
            if !slots.is_empty() {
                for (slot_hash, val) in slots {
                    flat.put_slot(*acct_hash, *slot_hash, *val)
                        .unwrap_or_else(|e| panic!("ams adv put slot: {e}"));
                }
                cursor
                    .open_storage_ranges(*acct_hash, vec![HashRange::new(H256::zero(), HASH_MAX)]);
                cursor.complete_storage(*acct_hash);
            }
        }
        cursor.advance_accounts(HASH_MAX);
        (flat, cursor)
    };
    let (ams_adv_flat, full_cursor_bad) = populate_ams_flat(&adv_dir.path().join("flat_ams_adv"));
    apply_bal_flat(&ams_adv_flat, &full_cursor_bad, &ams_adv_edb, &bad_bal)
        .unwrap_or_else(|e| panic!("apply_bal_flat bad_bal: {e}"));
    let snap2_bal_err = reconstruct_and_verify(&ams_adv_edb, &ams_adv_flat, &valid_hdr)
        .await
        .expect_err("Snap/2 reconstruct_and_verify after tampered apply_bal_flat MUST fail closed");
    assert!(
        matches!(snap2_bal_err, SyncError::StateRootMismatch(expected, actual) if expected == valid_hdr.state_root && actual != valid_hdr.state_root),
        "expected SyncError::StateRootMismatch on tampered Snap/2 BAL, got: {snap2_bal_err:?}"
    );
    ams_adv_flat
        .destroy()
        .await
        .unwrap_or_else(|e| panic!("destroy flat_ams_adv: {e}"));
    assert_eq!(
        ams_adv_edb.inline_merkle_v2_head_root(),
        Some(ams_gen_hdr.state_root),
        "tampered Snap/2 BAL must leave EthrexDbHybrid untouched at genesis root"
    );
    assert_eq!(
        ams_adv_edb
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("verify ams adv genesis: {e}")),
        Some(ams_gen_hdr.state_root)
    );

    // Matching valid-BAL positive control on the exact same genesis snapshot + cursor:
    let (ams_valid_flat, full_cursor_ok) =
        populate_ams_flat(&adv_dir.path().join("flat_ams_adv_valid"));
    apply_bal_flat(&ams_valid_flat, &full_cursor_ok, &ams_adv_edb, &valid_bal)
        .unwrap_or_else(|e| panic!("apply_bal_flat valid_bal control: {e}"));
    reconstruct_and_verify(&ams_adv_edb, &ams_valid_flat, &valid_hdr)
        .await
        .unwrap_or_else(|e| panic!("valid-BAL Snap/2 positive control must succeed: {e}"));
    ams_valid_flat
        .destroy()
        .await
        .unwrap_or_else(|e| panic!("destroy flat_ams_adv_valid: {e}"));
    assert_eq!(
        ams_adv_edb
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("verify ams adv valid control: {e}")),
        Some(valid_hdr.state_root)
    );
}
