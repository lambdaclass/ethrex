#![forbid(unsafe_code)]

//! Cross-backend metamorphic equivalence suite (`P0.G2`).
//!
//! Proves bit-for-bit consensus equivalence across:
//! - `EngineType::RocksDB`
//! - `EngineType::EthrexDbHybrid` (Format v6)
//! - `EngineType::EthrexDbHybrid` after clean shutdown & cold restart
//! - `EngineType::EthrexDbHybrid` after live multi-block reorg
//! - `build_payload` (`StateBranch` preview + competing candidate isolation)
//! - `generate_witness_for_blocks` + `ethrex_guest_program::l1::validate_blocks_statelessly`
//! - `IraReadArena` forced OFF vs forced ON + `CodeSlab` metadata parity
//!
//! Kept strictly inside the standalone `soundness/` workspace so zero
//! verification code or dependencies leak into production release builds.

use std::path::Path;

use bytes::Bytes;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{AuthorizationTuple, CodeMetadata, EIP7702Transaction, Transaction};
use ethrex_common::{Address, H256, U256};
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_parallel_equiv::TestAccount;
use ethrex_storage::api::tables::{ACCOUNT_CODE_METADATA, MISC_VALUES};
use ethrex_storage::{ETHREXDB_CODE_FILENAME, Store};
use secp256k1::{Message, SECP256K1};

/// Dedicated contract address for a minimal factory deploying a runtime contract via `CREATE`
/// and probing `EXTCODESIZE` / `EXTCODEHASH` (exercising `CodeSlab` and `ACCOUNT_CODE_METADATA`).
pub const CODE_FACTORY_ADDR: Address = Address::repeat_byte(0x77);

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
        max_priority_fee_per_gas: 2_000_000_000,
        max_fee_per_gas: 100_000_000_000,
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
