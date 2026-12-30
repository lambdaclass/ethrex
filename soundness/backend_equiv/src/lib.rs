#![forbid(unsafe_code)]

//! Cross-backend metamorphic equivalence suite (`P0.G2`).
//!
//! Proves bit-for-bit consensus equivalence across:
//! - `EngineType::InMemory`
//! - `EngineType::EthrexDbHybrid` (Format v6)
//! - `EngineType::EthrexDbHybrid` after clean shutdown & cold restart
//! - `EngineType::EthrexDbHybrid` after live multi-block reorg
//! - `build_payload` (`StateBranch` preview + competing candidate isolation)
//! - `generate_witness_for_blocks` + `ethrex_guest_program::l1::validate_blocks_statelessly`
//! - `IraReadArena` forced OFF vs forced ON + `CodeSlab` metadata parity
//!
//! Kept strictly inside the standalone `soundness/` workspace so zero
//! verification code or dependencies leak into production release builds.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use bytes::Bytes;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{
    AccountState, AuthorizationTuple, ChainConfig, Code, CodeMetadata, EIP7702Transaction,
    Transaction,
};
use ethrex_common::utils::backend_read_metrics::BatchReadCounts;
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_parallel_equiv::TestAccount;
use ethrex_storage::api::tables::{
    ACCOUNT_CODE_METADATA, MISC_VALUES, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
};
use ethrex_storage::api::{
    PrefixResult, StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch,
};
use ethrex_storage::backend::in_memory::InMemoryBackend;
use ethrex_storage::error::StoreError;
use ethrex_storage::{ETHREXDB_CODE_FILENAME, Store};
use ethrex_vm::{EvmError, VmAccountStateWithRootHint, VmDatabase};
use secp256k1::{Message, SECP256K1};

/// Dedicated contract address for a minimal factory deploying a runtime contract via `CREATE`
/// and probing `EXTCODESIZE` / `EXTCODEHASH` (exercising `CodeSlab` and `ACCOUNT_CODE_METADATA`).
pub const CODE_FACTORY_ADDR: Address = Address::repeat_byte(0x77);
/// Dedicated contract address for a packed-status + owner guarded batch-claim loop exercising
/// Tier-3 Per-Site Stable-Hit Value Oracle (`#7960`).
pub const BATCH_CLAIM_ADDR: Address = Address::repeat_byte(0x78);
/// Dedicated contract address for a varying-value pointer-chain traversal exercising `#7960`
/// `Varying` rejection & self-pointer loop protection.
pub const POINTER_CHAIN_ADDR: Address = Address::repeat_byte(0x79);

/// Sign an EIP-7702 authorization tuple with `authority`.
pub fn sign_eip7702_authorization(
    authority: &TestAccount,
    chain_id: u64,
    target: Address,
    nonce: u64,
) -> AuthorizationTuple {
    let mut rlp_buf = Vec::with_capacity(64);
    rlp_buf.push(0x05u8);
    (U256::from(chain_id), target, nonce).encode(&mut rlp_buf);
    let digest = ethrex_common::utils::keccak(&rlp_buf).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &authority.secret_key)
        .serialize_compact();
    AuthorizationTuple {
        chain_id: U256::from(chain_id),
        address: target,
        nonce,
        y_parity: U256::from(u8::from(i32::from(rec_id) != 0)),
        r_signature: U256::from_big_endian(&sig[..32]),
        s_signature: U256::from_big_endian(&sig[32..]),
    }
}

/// Sign an EIP-7702 Type-4 transaction with `sender`.
#[allow(clippy::too_many_arguments)]
pub fn sign_eip7702_tx(
    sender: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    data: Vec<u8>,
    gas_limit: u64,
    authorization_list: Vec<AuthorizationTuple>,
) -> Transaction {
    let mut tx = Transaction::EIP7702Transaction(EIP7702Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(2_000_000_000u64),
        max_fee_per_gas: U256::from(100_000_000_000u64),
        gas_limit,
        to,
        value,
        data: Bytes::from(data),
        access_list: Vec::new(),
        authorization_list,
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip7702 signing_payload error: {e}"))
        .unwrap_or_else(|| panic!("EIP-7702 tx must have signing payload"));
    let digest = ethrex_common::utils::keccak(&payload).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &sender.secret_key)
        .serialize_compact();
    if let Transaction::EIP7702Transaction(inner) = &mut tx {
        inner.signature_r = U256::from_big_endian(&sig[..32]);
        inner.signature_s = U256::from_big_endian(&sig[32..]);
        inner.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
    }
    tx
}

/// Runtime bytecode deployed by [`code_factory_code`]:
/// returns the 32-byte constant `0xdeadbeef` when called (13 bytes total).
pub fn deployed_child_runtime_code() -> Vec<u8> {
    // PUSH4 0xdeadbeef; PUSH1 0x00; MSTORE; PUSH1 0x20; PUSH1 0x00; RETURN
    vec![
        0x63, 0xde, 0xad, 0xbe, 0xef, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ]
}

/// Contract at [`CODE_FACTORY_ADDR`]:
/// - If calldata[0..32] == 0: deploys [`deployed_child_runtime_code`] via `CREATE`, stores the
///   deployed child address in slot 0, stores `EXTCODESIZE(child)` in slot 1, and stores
///   `EXTCODEHASH(child)` in slot 2.
/// - Otherwise: treats calldata[0..32] as an address `target`, stores `EXTCODESIZE(target)` in
///   slot 3 and `EXTCODEHASH(target)` in slot 4 (exercising `CodeSlab` / `ACCOUNT_CODE_METADATA`
///   reads on deployed contracts, EIP-7702 delegated EOAs, and empty accounts).
pub fn code_factory_code() -> Bytes {
    // Initcode that returns the 13-byte `deployed_child_runtime_code()`:
    // PUSH13 <13 bytes>; PUSH1 0x00; MSTORE; PUSH1 0x0d; PUSH1 0x13; RETURN
    // (14 + 3 + 5 = 22 bytes total)
    let runtime = deployed_child_runtime_code();
    assert_eq!(runtime.len(), 13);
    let mut initcode = Vec::with_capacity(22);
    initcode.push(0x6c); // PUSH13
    initcode.extend_from_slice(&runtime);
    initcode.extend_from_slice(&[0x60, 0x00, 0x52, 0x60, 0x0d, 0x60, 0x13, 0xf3]);
    assert_eq!(initcode.len(), 22);

    let mut code = Vec::new();
    // CALLDATALOAD(0)
    code.extend_from_slice(&[0x60, 0x00, 0x35]);
    // DUP1; ISZERO; PUSH2 <deploy_pc>; JUMPI
    code.extend_from_slice(&[0x80, 0x15, 0x61]);
    let patch_pos = code.len();
    code.extend_from_slice(&[0x00, 0x00, 0x57]);

    // Probe branch: stack = [target_addr]
    // DUP1; EXTCODESIZE; PUSH1 0x03; SSTORE
    code.extend_from_slice(&[0x80, 0x3b, 0x60, 0x03, 0x55]);
    // EXTCODEHASH; PUSH1 0x04; SSTORE; STOP
    code.extend_from_slice(&[0x3f, 0x60, 0x04, 0x55, 0x00]);

    // Deploy branch: JUMPDEST; POP
    let deploy_pc = u16::try_from(code.len()).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    let pc_bytes = deploy_pc.to_be_bytes();
    code[patch_pos] = pc_bytes[0];
    code[patch_pos + 1] = pc_bytes[1];
    code.extend_from_slice(&[0x5b, 0x50]);

    // PUSH22 <initcode>; PUSH1 0x00; MSTORE
    code.push(0x75);
    code.extend_from_slice(&initcode);
    code.extend_from_slice(&[0x60, 0x00, 0x52]);
    // CREATE(value=0, offset=10, size=22) -> [child]
    code.extend_from_slice(&[0x60, 0x16, 0x60, 0x0a, 0x60, 0x00, 0xf0]);
    // DUP1; PUSH1 0x00; SSTORE
    code.extend_from_slice(&[0x80, 0x60, 0x00, 0x55]);
    // DUP1; EXTCODESIZE; PUSH1 0x01; SSTORE
    code.extend_from_slice(&[0x80, 0x3b, 0x60, 0x01, 0x55]);
    // EXTCODEHASH; PUSH1 0x02; SSTORE; STOP
    code.extend_from_slice(&[0x3f, 0x60, 0x02, 0x55, 0x00]);

    Bytes::from(code)
}

/// Encode calldata for [`CODE_FACTORY_ADDR`] probe mode (`target != 0`).
pub fn encode_code_probe_call(target: Address) -> Vec<u8> {
    let mut out = vec![0u8; 32];
    out[12..32].copy_from_slice(target.as_bytes());
    out
}

/// Verify that `EthrexDbHybrid` genuinely attached its managed `CodeSlab` (`ethrexdb.code`)
/// and persisted the `ethrexdb_code_slab_path_v1` sentinel so bytecode/metadata checks cannot
/// silently fall back to RocksDB.
pub fn assert_ethrexdb_code_slab_attached(label: &str, datadir: &Path, store: &Store) {
    let slab_path = datadir.join(ETHREXDB_CODE_FILENAME);
    let slab_meta = std::fs::metadata(&slab_path).unwrap_or_else(|e| {
        panic!(
            "{label}: expected non-empty EthrexDB CodeSlab file {} (run via `ETHREXDB_CODE_SLAB=1` / `make -C soundness backend-equiv`): {e}",
            slab_path.display()
        )
    });
    assert!(
        slab_meta.len() > 0,
        "{label}: EthrexDB CodeSlab file {} is empty (0 bytes)",
        slab_path.display()
    );
    let sentinel = store
        .read(MISC_VALUES, b"ethrexdb_code_slab_path_v1".to_vec())
        .unwrap_or_else(|e| panic!("{label}: read MISC_VALUES ethrexdb_code_slab_path_v1: {e}"));
    assert_eq!(
        sentinel.as_deref(),
        Some(b"@datadir/code.slab".as_slice()),
        "{label}: EthrexDB CodeSlab metadata sentinel missing in MISC_VALUES (CodeSlab not attached)"
    );
}

fn decode_raw_code_metadata(label: &str, code_hash: H256, raw: &[u8]) -> CodeMetadata {
    let bytes: [u8; 8] = raw.try_into().unwrap_or_else(|_| {
        panic!(
            "{label}: invalid raw ACCOUNT_CODE_METADATA len {} for {code_hash:#x}",
            raw.len()
        )
    });
    CodeMetadata {
        length: u64::from_be_bytes(bytes),
    }
}

/// Verify non-vacuously that `store_a` and `store_b` return exact expected `CodeMetadata` and
/// `Code` bytes for every present hash, `None` everywhere for every absent hash, and length `0`
/// for `EMPTY_KECCAK_HASH`.
///
/// Order is strictly:
/// 1. Direct backend `ACCOUNT_CODE_METADATA` table read (bypasses `code_metadata_cache`,
///    `account_code_cache`, and auto-migration fallback).
/// 2. `get_code_metadata()` BEFORE `get_account_code()` (so metadata lookup cannot piggyback on
///    `account_code_cache` populated by bytecode reads).
/// 3. `get_account_code()` exact byte-for-byte comparison against ground truth.
pub fn assert_code_and_metadata_parity(
    label: &str,
    store_a: &Store,
    store_b: &Store,
    expected_present: &[(&str, H256, &[u8])],
    expected_absent: &[H256],
) {
    assert!(
        !expected_present.is_empty(),
        "{label}: expected_present must be non-empty"
    );
    assert!(
        !expected_absent.is_empty(),
        "{label}: expected_absent must be non-empty"
    );

    // 1. Present contracts & EIP-7702 delegation designators: exact bytes & backend metadata.
    for &(name, code_hash, expected_bytes) in expected_present {
        assert_ne!(
            code_hash, *EMPTY_KECCAK_HASH,
            "{label}: present entry '{name}' must not be EMPTY_KECCAK_HASH"
        );
        let expected_len = expected_bytes.len() as u64;
        let expected_meta = CodeMetadata {
            length: expected_len,
        };

        // Direct backend ACCOUNT_CODE_METADATA read (zero cache/fallback bypass).
        let raw_meta_a = store_a
            .read(ACCOUNT_CODE_METADATA, code_hash.as_bytes().to_vec())
            .unwrap_or_else(|e| {
                panic!("{label}: store_a backend read ACCOUNT_CODE_METADATA({name} {code_hash:#x}): {e}")
            })
            .unwrap_or_else(|| {
                panic!(
                    "{label}: store_a missing backend ACCOUNT_CODE_METADATA row for {name} ({code_hash:#x})"
                )
            });
        let raw_meta_b = store_b
            .read(ACCOUNT_CODE_METADATA, code_hash.as_bytes().to_vec())
            .unwrap_or_else(|e| {
                panic!("{label}: store_b backend read ACCOUNT_CODE_METADATA({name} {code_hash:#x}): {e}")
            })
            .unwrap_or_else(|| {
                panic!(
                    "{label}: store_b missing backend ACCOUNT_CODE_METADATA row for {name} ({code_hash:#x})"
                )
            });
        assert_eq!(
            decode_raw_code_metadata(label, code_hash, &raw_meta_a),
            expected_meta,
            "{label}: store_a direct backend ACCOUNT_CODE_METADATA mismatch for {name}"
        );
        assert_eq!(
            decode_raw_code_metadata(label, code_hash, &raw_meta_b),
            expected_meta,
            "{label}: store_b direct backend ACCOUNT_CODE_METADATA mismatch for {name}"
        );

        // Public get_code_metadata() MUST run BEFORE get_account_code().
        let meta_a = store_a
            .get_code_metadata(code_hash)
            .unwrap_or_else(|e| panic!("{label}: store_a get_code_metadata({name}): {e}"));
        let meta_b = store_b
            .get_code_metadata(code_hash)
            .unwrap_or_else(|e| panic!("{label}: store_b get_code_metadata({name}): {e}"));
        assert_eq!(
            meta_a,
            Some(expected_meta),
            "{label}: store_a get_code_metadata mismatch for {name}"
        );
        assert_eq!(
            meta_b,
            Some(expected_meta),
            "{label}: store_b get_code_metadata mismatch for {name}"
        );

        // Full bytecode check against exact ground-truth bytes.
        let code_a = store_a
            .get_account_code(code_hash)
            .unwrap_or_else(|e| panic!("{label}: store_a get_account_code({name}): {e}"))
            .unwrap_or_else(|| {
                panic!("{label}: store_a missing bytecode for {name} ({code_hash:#x})")
            });
        let code_b = store_b
            .get_account_code(code_hash)
            .unwrap_or_else(|e| panic!("{label}: store_b get_account_code({name}): {e}"))
            .unwrap_or_else(|| {
                panic!("{label}: store_b missing bytecode for {name} ({code_hash:#x})")
            });
        assert_eq!(
            code_a.code(),
            expected_bytes,
            "{label}: store_a bytecode diverged from expected bytes for {name}"
        );
        assert_eq!(
            code_b.code(),
            expected_bytes,
            "{label}: store_b bytecode diverged from expected bytes for {name}"
        );
    }

    // 2. Absent hashes: MUST return None across direct backend, metadata API, and code API.
    for &absent_hash in expected_absent {
        assert_ne!(
            absent_hash, *EMPTY_KECCAK_HASH,
            "{label}: absent hash must not be EMPTY_KECCAK_HASH"
        );
        assert_eq!(
            store_a
                .read(ACCOUNT_CODE_METADATA, absent_hash.as_bytes().to_vec())
                .unwrap_or_else(|e| panic!("{label}: store_a raw absent metadata: {e}")),
            None,
            "{label}: store_a backend returned metadata for absent hash {absent_hash:#x}"
        );
        assert_eq!(
            store_b
                .read(ACCOUNT_CODE_METADATA, absent_hash.as_bytes().to_vec())
                .unwrap_or_else(|e| panic!("{label}: store_b raw absent metadata: {e}")),
            None,
            "{label}: store_b backend returned metadata for absent hash {absent_hash:#x}"
        );
        assert_eq!(
            store_a
                .get_code_metadata(absent_hash)
                .unwrap_or_else(|e| panic!("{label}: store_a absent metadata: {e}")),
            None,
            "{label}: store_a get_code_metadata returned Some for absent hash {absent_hash:#x}"
        );
        assert_eq!(
            store_b
                .get_code_metadata(absent_hash)
                .unwrap_or_else(|e| panic!("{label}: store_b absent metadata: {e}")),
            None,
            "{label}: store_b get_code_metadata returned Some for absent hash {absent_hash:#x}"
        );
        assert!(
            store_a
                .get_account_code(absent_hash)
                .unwrap_or_else(|e| panic!("{label}: store_a absent code: {e}"))
                .is_none(),
            "{label}: store_a get_account_code returned Some for absent hash {absent_hash:#x}"
        );
        assert!(
            store_b
                .get_account_code(absent_hash)
                .unwrap_or_else(|e| panic!("{label}: store_b absent code: {e}"))
                .is_none(),
            "{label}: store_b get_account_code returned Some for absent hash {absent_hash:#x}"
        );
    }

    // 3. EMPTY_KECCAK_HASH: length == 0 metadata and empty/absent code on both stores.
    let empty_hash = *EMPTY_KECCAK_HASH;
    assert_eq!(
        store_a
            .get_code_metadata(empty_hash)
            .unwrap_or_else(|e| panic!("{label}: store_a empty metadata: {e}")),
        Some(CodeMetadata { length: 0 }),
        "{label}: store_a EMPTY_KECCAK_HASH metadata must report length 0"
    );
    assert_eq!(
        store_b
            .get_code_metadata(empty_hash)
            .unwrap_or_else(|e| panic!("{label}: store_b empty metadata: {e}")),
        Some(CodeMetadata { length: 0 }),
        "{label}: store_b EMPTY_KECCAK_HASH metadata must report length 0"
    );
    assert!(
        store_a
            .get_account_code(empty_hash)
            .unwrap_or_else(|e| panic!("{label}: store_a empty code: {e}"))
            .is_none_or(|c| c.code().is_empty()),
        "{label}: store_a returned non-empty code for EMPTY_KECCAK_HASH"
    );
    assert!(
        store_b
            .get_account_code(empty_hash)
            .unwrap_or_else(|e| panic!("{label}: store_b empty code: {e}"))
            .is_none_or(|c| c.code().is_empty()),
        "{label}: store_b returned non-empty code for EMPTY_KECCAK_HASH"
    );
}

/// Guarded batch-claim loop contract (`#7960` Tier-3 Per-Site Stable-Hit Value Oracle):
/// For `i = 0..CALLDATALOAD(0)`:
/// - Requires `(SLOAD(2*i) >> 64) & 0xff == 1` (packed status word `1 << 64`; rejects synthetic 0/1).
/// - Requires `SLOAD(2*i + 1) == CALLER` (owner check; rejects synthetic 0/1/NONZERO).
/// - Writes `SSTORE(100 + i, 0x1000 + i)` and accumulates `acc += i + 1`.
/// - Persists `SSTORE(200, acc)` and emits `LOG1(offset=0, size=32, topic1=acc)`.
pub fn batch_claim_code() -> Bytes {
    let mut code = Vec::new();
    // count = CALLDATALOAD(0), acc = 0, i = 0 -> stack = [i=0, acc=0, count]
    code.extend_from_slice(&[0x60, 0x00, 0x35, 0x60, 0x00, 0x60, 0x00]);

    // loop_start: JUMPDEST
    let loop_start = u16::try_from(code.len()).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    code.push(0x5b);
    // DUP3, DUP2, LT, ISZERO, PUSH2 <loop_done>, JUMPI
    code.extend_from_slice(&[0x82, 0x81, 0x10, 0x15, 0x61]);
    let patch_done = code.len();
    code.extend_from_slice(&[0x00, 0x00, 0x57]);

    // Guard 1: (SLOAD(2*i) >> 64) & 0xff == 1
    code.extend_from_slice(&[0x80, 0x60, 0x02, 0x02, 0x54]);
    code.extend_from_slice(&[
        0x60, 0x40, 0x1c, 0x60, 0xff, 0x16, 0x60, 0x01, 0x14, 0x15, 0x61,
    ]);
    let patch_revert_1 = code.len();
    code.extend_from_slice(&[0x00, 0x00, 0x57]);

    // Guard 2: SLOAD(2*i + 1) == CALLER
    code.extend_from_slice(&[0x80, 0x60, 0x02, 0x02, 0x60, 0x01, 0x01, 0x54]);
    code.extend_from_slice(&[0x33, 0x14, 0x15, 0x61]);
    let patch_revert_2 = code.len();
    code.extend_from_slice(&[0x00, 0x00, 0x57]);

    // SSTORE(100 + i, 0x1000 + i)
    code.extend_from_slice(&[0x80, 0x61, 0x10, 0x00, 0x01]);
    code.extend_from_slice(&[0x81, 0x60, 0x64, 0x01, 0x55]);

    // acc = acc + i + 1; i = i + 1; JUMP loop_start
    code.extend_from_slice(&[
        0x90, 0x81, 0x01, 0x60, 0x01, 0x01, 0x90, 0x60, 0x01, 0x01, 0x61,
    ]);
    code.extend_from_slice(&loop_start.to_be_bytes());
    code.push(0x56);

    // loop_done: JUMPDEST; POP; DUP1; PUSH1 200; SSTORE; DUP1; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; LOG1; POP; STOP
    let loop_done = u16::try_from(code.len()).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    code.extend_from_slice(&[
        0x5b, 0x50, 0x80, 0x60, 0xc8, 0x55, 0x80, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xa1,
        0x50, 0x00,
    ]);

    // do_revert: JUMPDEST; PUSH1 0; PUSH1 0; REVERT
    let do_revert = u16::try_from(code.len()).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    code.extend_from_slice(&[0x5b, 0x60, 0x00, 0x60, 0x00, 0xfd]);

    let done_bytes = loop_done.to_be_bytes();
    code[patch_done] = done_bytes[0];
    code[patch_done + 1] = done_bytes[1];
    let rev_bytes = do_revert.to_be_bytes();
    code[patch_revert_1] = rev_bytes[0];
    code[patch_revert_1 + 1] = rev_bytes[1];
    code[patch_revert_2] = rev_bytes[0];
    code[patch_revert_2 + 1] = rev_bytes[1];

    Bytes::from(code)
}

/// Varying-value pointer-chain contract (`#7960` `Varying` rejection & self-pointer loop guard):
/// Walks `cur = SLOAD(cur)` starting at `cur = 0` until `0`, accumulating visited pointers into
/// slot `99`.
pub fn pointer_chain_code() -> Bytes {
    let mut code = Vec::new();
    // [cur=0, acc=0]
    code.extend_from_slice(&[0x60, 0x00, 0x60, 0x00]);
    let loop_start = u16::try_from(code.len()).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    // JUMPDEST; SLOAD; DUP1; ISZERO; PUSH2 <done>; JUMPI
    code.extend_from_slice(&[0x5b, 0x54, 0x80, 0x15, 0x61]);
    let patch_done = code.len();
    code.extend_from_slice(&[0x00, 0x00, 0x57]);
    // SWAP1; DUP2; ADD; SWAP1; PUSH2 <loop_start>; JUMP
    code.extend_from_slice(&[0x90, 0x81, 0x01, 0x90, 0x61]);
    code.extend_from_slice(&loop_start.to_be_bytes());
    code.push(0x56);
    // done: JUMPDEST; POP; PUSH1 99; SSTORE; STOP
    let done = u16::try_from(code.len()).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    code.extend_from_slice(&[0x5b, 0x50, 0x60, 0x63, 0x55, 0x00]);
    let done_bytes = done.to_be_bytes();
    code[patch_done] = done_bytes[0];
    code[patch_done + 1] = done_bytes[1];
    Bytes::from(code)
}

/// Unique marker embedded in every `FaultableStorageBackend` error so tests can prove an
/// observed `EvmError::DB` originated from our injected user-contract storage fault.
pub const INJECTED_STORAGE_FAULT_MARKER: &str = "P0G3_INJECTED_STORAGE_READ_FAULT";

/// Encodes `keccak(address)` into the exact 66-byte storage-key prefix used by
/// `STORAGE_FLATKEYVALUE` and `STORAGE_TRIE_NODES` (`64` nibbles + leaf terminator `16` +
/// storage separator `17`).
pub fn storage_table_prefix_for_address(address: Address) -> [u8; 66] {
    let hashed = keccak(address.as_bytes());
    let mut out = [0u8; 66];
    for (i, &byte) in hashed.as_bytes().iter().enumerate() {
        out[i * 2] = byte >> 4;
        out[i * 2 + 1] = byte & 0x0f;
    }
    out[64] = 16;
    out[65] = 17;
    out
}

/// Minimal fault-injecting `StorageBackend` wrapper over `InMemoryBackend` for `P0.G3`
/// storage-error vs invalid-block classification and recovery testing.
///
/// When `fail_state_reads` is armed, reads against storage-slot tables
/// (`STORAGE_FLATKEYVALUE`, `STORAGE_TRIE_NODES`) matching the configured target contract
/// prefix (or any storage key when no target is set) fail with a `StoreError::Custom`
/// containing [`INJECTED_STORAGE_FAULT_MARKER`]. Header, chain, account-trie, and non-target
/// system-contract (EIP-4788 / EIP-2935) reads stay healthy so parent-state checks and
/// pre-user-tx system calls succeed and the injected fault hits directly inside the targeted
/// user contract's live EVM `SLOAD` (returning `ChainError::EvmError(EvmError::DB(..))`).
#[derive(Debug)]
pub struct FaultableStorageBackend {
    inner: InMemoryBackend,
    fail_state_reads: Arc<AtomicBool>,
    target_storage_prefix: Arc<Mutex<Option<[u8; 66]>>>,
    injected_faults: Arc<AtomicU64>,
}

impl FaultableStorageBackend {
    pub fn new() -> Result<Self, StoreError> {
        Ok(Self {
            inner: InMemoryBackend::open()?,
            fail_state_reads: Arc::new(AtomicBool::new(false)),
            target_storage_prefix: Arc::new(Mutex::new(None)),
            injected_faults: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn set_fail_state_reads(&self, enabled: bool) {
        self.fail_state_reads.store(enabled, Ordering::SeqCst);
    }

    pub fn set_target_storage_address(&self, address: Option<Address>) {
        if let Ok(mut guard) = self.target_storage_prefix.lock() {
            *guard = address.map(storage_table_prefix_for_address);
        }
    }

    pub fn injected_fault_count(&self) -> u64 {
        self.injected_faults.load(Ordering::SeqCst)
    }

    fn is_storage_slot_table(table: &str) -> bool {
        matches!(table, STORAGE_FLATKEYVALUE | STORAGE_TRIE_NODES)
    }
}

struct FaultableReadView {
    inner: Arc<dyn StorageReadView>,
    fail_state_reads: Arc<AtomicBool>,
    target_storage_prefix: Arc<Mutex<Option<[u8; 66]>>>,
    injected_faults: Arc<AtomicU64>,
}

impl FaultableReadView {
    fn key_matches_target(&self, key: Option<&[u8]>) -> bool {
        let target = self
            .target_storage_prefix
            .lock()
            .ok()
            .and_then(|guard| *guard);
        match (target, key) {
            (None, _) => true,
            (Some(prefix), Some(k)) => k.starts_with(&prefix),
            // Table-wide scans without a key prefix (e.g. `first_key` / `last_key`) are not
            // targeted user-contract SLOADs when an address filter is active.
            (Some(_), None) => false,
        }
    }

    fn maybe_fail(&self, table: &str, key: Option<&[u8]>) -> Result<(), StoreError> {
        if self.fail_state_reads.load(Ordering::SeqCst)
            && FaultableStorageBackend::is_storage_slot_table(table)
            && self.key_matches_target(key)
        {
            self.injected_faults.fetch_add(1, Ordering::SeqCst);
            return Err(StoreError::Custom(format!(
                "{INJECTED_STORAGE_FAULT_MARKER}: table={table}"
            )));
        }
        Ok(())
    }
}

impl StorageReadView for FaultableReadView {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.maybe_fail(table, Some(key))?;
        self.inner.get(table, key)
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.maybe_fail(table, Some(key))?;
        self.inner.get_pinned_with(table, key, f)
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        self.maybe_fail(table, Some(prefix))?;
        self.inner.prefix_iterator(table, prefix)
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.maybe_fail(table, None)?;
        self.inner.first_key(table)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.maybe_fail(table, None)?;
        self.inner.last_key(table)
    }
}

impl StorageBackend for FaultableStorageBackend {
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        self.inner.clear_table(table)
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(Arc::new(FaultableReadView {
            inner: self.inner.begin_read()?,
            fail_state_reads: self.fail_state_reads.clone(),
            target_storage_prefix: self.target_storage_prefix.clone(),
            injected_faults: self.injected_faults.clone(),
        }))
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        self.inner.begin_write()
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView>, StoreError> {
        let has_target = self
            .target_storage_prefix
            .lock()
            .ok()
            .is_some_and(|g| g.is_some());
        if !has_target
            && self.fail_state_reads.load(Ordering::SeqCst)
            && Self::is_storage_slot_table(table_name)
        {
            self.injected_faults.fetch_add(1, Ordering::SeqCst);
            return Err(StoreError::Custom(format!(
                "{INJECTED_STORAGE_FAULT_MARKER}: locked table={table_name}"
            )));
        }
        self.inner.begin_locked(table_name)
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        self.inner.create_checkpoint(path)
    }
}

/// Unwind-safe, bounded pause gate used to deterministically hold a speculative worker mid-read
/// across a live reorg without ever hanging CI on failure or panic.
pub struct BoundedPauseController {
    entered_rx: mpsc::Receiver<()>,
    release: Arc<(Mutex<bool>, Condvar)>,
    timed_out: Arc<AtomicBool>,
}

impl BoundedPauseController {
    pub fn wait_entered(&self, timeout: Duration) -> bool {
        self.entered_rx.recv_timeout(timeout).is_ok()
    }

    pub fn release(&self) {
        if let Ok(mut released) = self.release.0.lock() {
            *released = true;
            self.release.1.notify_all();
        }
    }

    /// Returns `true` if the worker's `wait_timeout_while` expired before explicit `release()`.
    pub fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst)
    }
}

impl Drop for BoundedPauseController {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Clone)]
pub struct BoundedPauseGate {
    target_read: usize,
    fired: Arc<AtomicBool>,
    entered_tx: mpsc::SyncSender<()>,
    release: Arc<(Mutex<bool>, Condvar)>,
    timed_out: Arc<AtomicBool>,
    max_wait: Duration,
}

impl BoundedPauseGate {
    pub fn new(target_read: usize, max_wait: Duration) -> (Self, BoundedPauseController) {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let timed_out = Arc::new(AtomicBool::new(false));
        (
            Self {
                target_read,
                fired: Arc::new(AtomicBool::new(false)),
                entered_tx,
                release: release.clone(),
                timed_out: timed_out.clone(),
                max_wait,
            },
            BoundedPauseController {
                entered_rx,
                release,
                timed_out,
            },
        )
    }

    fn maybe_pause(&self, read_count: usize) {
        if read_count >= self.target_read && !self.fired.swap(true, Ordering::SeqCst) {
            let _ = self.entered_tx.try_send(());
            if let Ok(released) = self.release.0.lock()
                && !*released
                && let Ok((guard, wait_res)) =
                    self.release
                        .1
                        .wait_timeout_while(released, self.max_wait, |r| !*r)
                && wait_res.timed_out()
                && !*guard
            {
                self.timed_out.store(true, Ordering::SeqCst);
            }
        }
    }
}

/// Recorded sequence of discovery batch storage-slot fetch rounds.
pub type BatchStorageRounds = Arc<Mutex<Vec<Vec<(Address, H256)>>>>;
type CancelPredicate = Arc<dyn Fn(usize) -> bool + Send + Sync>;

/// Deterministic `VmDatabase` observer wrapper (`#![forbid(unsafe_code)]`) for `P0.G3`:
/// records point storage-slot lookups separately from discovery batch storage rounds
/// (`get_storage_slots_batch*` / `get_mixed_state_batch_counted_with_root_hints`), and
/// optionally triggers a deterministic mid-flight cancellation or bounded pause on point reads
/// (eliminating scheduler/timing races).
#[derive(Clone)]
pub struct ObservingVmDatabase<Inner> {
    inner: Inner,
    observed_slots: Arc<Mutex<BTreeSet<(Address, H256)>>>,
    point_storage_reads: Arc<Mutex<Vec<(Address, H256)>>>,
    batch_storage_rounds: BatchStorageRounds,
    slot_reads: Arc<AtomicUsize>,
    cancel_when: Option<(CancelPredicate, Arc<AtomicBool>)>,
    pause_on_read: Option<BoundedPauseGate>,
}

impl<Inner> ObservingVmDatabase<Inner> {
    pub fn new(inner: Inner) -> Self {
        Self {
            inner,
            observed_slots: Arc::new(Mutex::new(BTreeSet::new())),
            point_storage_reads: Arc::new(Mutex::new(Vec::new())),
            batch_storage_rounds: Arc::new(Mutex::new(Vec::new())),
            slot_reads: Arc::new(AtomicUsize::new(0)),
            cancel_when: None,
            pause_on_read: None,
        }
    }

    pub fn with_cancel_after_reads(mut self, threshold: usize, cancel: Arc<AtomicBool>) -> Self {
        self.cancel_when = Some((Arc::new(move |count| count >= threshold), cancel));
        self
    }

    pub fn with_cancel_when(
        mut self,
        cancel: Arc<AtomicBool>,
        predicate: impl Fn(usize) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.cancel_when = Some((Arc::new(predicate), cancel));
        self
    }

    pub fn with_pause_gate(mut self, gate: BoundedPauseGate) -> Self {
        self.pause_on_read = Some(gate);
        self
    }

    pub fn observed_slots_handle(&self) -> Arc<Mutex<BTreeSet<(Address, H256)>>> {
        self.observed_slots.clone()
    }

    pub fn point_storage_reads_handle(&self) -> Arc<Mutex<Vec<(Address, H256)>>> {
        self.point_storage_reads.clone()
    }

    pub fn batch_storage_rounds_handle(&self) -> BatchStorageRounds {
        self.batch_storage_rounds.clone()
    }

    pub fn slot_reads_handle(&self) -> Arc<AtomicUsize> {
        self.slot_reads.clone()
    }

    fn record_point_slot_read(&self, address: Address, key: H256) {
        let count = self.slot_reads.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut set) = self.observed_slots.lock() {
            set.insert((address, key));
        }
        if let Ok(mut list) = self.point_storage_reads.lock() {
            list.push((address, key));
        }
        if let Some((ref pred, ref cancel)) = self.cancel_when
            && pred(count)
        {
            cancel.store(true, Ordering::Release);
        }
        if let Some(ref gate) = self.pause_on_read {
            gate.maybe_pause(count);
        }
    }

    fn record_batch_storage_round(&self, keys: &[(Address, H256)]) {
        if keys.is_empty() {
            return;
        }
        if let Ok(mut set) = self.observed_slots.lock() {
            for &pair in keys {
                set.insert(pair);
            }
        }
        if let Ok(mut rounds) = self.batch_storage_rounds.lock() {
            rounds.push(keys.to_vec());
        }
    }
}

impl<Inner: VmDatabase + Clone> VmDatabase for ObservingVmDatabase<Inner> {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        self.inner.get_account_state(address)
    }

    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<VmAccountStateWithRootHint, EvmError> {
        self.inner.get_account_state_with_root_hint(address)
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        self.record_point_slot_read(address, key);
        self.inner.get_storage_slot(address, key)
    }

    fn get_storage_slot_with_root(
        &self,
        address: Address,
        key: H256,
        storage_root: H256,
        hashed_address: Option<H256>,
    ) -> Result<Option<U256>, EvmError> {
        self.record_point_slot_read(address, key);
        self.inner
            .get_storage_slot_with_root(address, key, storage_root, hashed_address)
    }

    fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        self.inner.peek_account_code(code_hash)
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        self.inner.get_block_hash(block_number)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.inner.get_chain_config()
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        self.inner.get_account_code(code_hash)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        self.inner.get_code_metadata(code_hash)
    }

    fn get_account_states_batch(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<Option<AccountState>>, EvmError> {
        self.inner.get_account_states_batch(addresses)
    }

    fn get_account_states_batch_counted(
        &self,
        addresses: &[Address],
    ) -> Result<(Vec<Option<AccountState>>, BatchReadCounts), EvmError> {
        self.inner.get_account_states_batch_counted(addresses)
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<VmAccountStateWithRootHint>, EvmError> {
        self.inner
            .get_account_states_batch_with_root_hints(addresses)
    }

    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<(Vec<VmAccountStateWithRootHint>, BatchReadCounts), EvmError> {
        self.inner
            .get_account_states_batch_counted_with_root_hints(addresses)
    }

    fn get_account_codes_batch(&self, code_hashes: &[H256]) -> Result<Vec<Option<Code>>, EvmError> {
        self.inner.get_account_codes_batch(code_hashes)
    }

    fn get_account_codes_batch_counted(
        &self,
        code_hashes: &[H256],
    ) -> Result<(Vec<Option<Code>>, BatchReadCounts), EvmError> {
        self.inner.get_account_codes_batch_counted(code_hashes)
    }

    fn get_storage_slots_batch(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<Vec<Option<U256>>, EvmError> {
        self.record_batch_storage_round(keys);
        self.inner.get_storage_slots_batch(keys)
    }

    fn get_storage_slots_batch_counted(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<(Vec<Option<U256>>, BatchReadCounts), EvmError> {
        self.record_batch_storage_round(keys);
        self.inner.get_storage_slots_batch_counted(keys)
    }

    fn supports_ira_read_arena(&self) -> bool {
        self.inner.supports_ira_read_arena()
    }

    fn ira_arena_recommended(&self) -> bool {
        self.inner.ira_arena_recommended()
    }

    fn prepare_ira_primary(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        cancel: &AtomicBool,
    ) -> Result<BatchReadCounts, EvmError> {
        self.inner.prepare_ira_primary(accounts, slots, cancel)
    }

    #[allow(clippy::type_complexity)]
    fn get_mixed_state_batch_counted_with_root_hints(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        measure_io: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<
        Option<(
            Vec<VmAccountStateWithRootHint>,
            Vec<Option<U256>>,
            BatchReadCounts,
        )>,
        EvmError,
    > {
        self.record_batch_storage_round(slots);
        self.inner
            .get_mixed_state_batch_counted_with_root_hints(accounts, slots, measure_io, cancel)
    }

    fn cancel_ira_arena(&self) {
        self.inner.cancel_ira_arena();
    }

    fn is_ira_arena_cancelled(&self) -> bool {
        self.inner.is_ira_arena_cancelled()
    }
}
