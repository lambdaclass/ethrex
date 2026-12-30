#![forbid(unsafe_code)]

//! `P0.C2` — Consensus Optimization-Independence & Comprehensive Invalid-Block + Non-Canonical
//! RLP Metamorphic Harness.
//!
//! Enforces two critical Ethereum consensus invariants with zero panics and zero state leakage:
//!
//! 1. **`p0c2_full_feature_optimization_independence_ethrexdb_vs_cold_serial`**:
//!    Executes a deterministic 3-block Osaka multi-tx corpus covering:
//!    - `REVERT` state/storage/transient/log/ETH rollback
//!    - `SSTORE` zero -> nonzero -> nonzero -> zero refunds & no-op resets
//!    - EIP-6780 `SELFDESTRUCT` (same-tx `CREATE` + `SELFDESTRUCT` vs prior-block contract)
//!    - EIP-1153 transient storage (`TSTORE`/`TLOAD` across nested calls & reverts)
//!    - EIP-7702 set-code delegation, delegated-EOA execution, invalid-nonce auth skip, and
//!      self-revocation (`address(0)`)
//!    - EIP-4844 Type-3 blob transactions (`BLOBHASH`, `BLOBBASEFEE`, `blob_gas_used`,
//!      `excess_blob_gas` progression across blocks)
//!    - EIP-2935 (`HISTORY_STORAGE_ADDR`) + EIP-4788 (`BEACON_ROOTS_ADDR`) system calls +
//!      EIP-4895 withdrawals (non-zero credit + zero-amount EIP-161 empty-account check)
//!    - Edge-case precompiles: `ecrecover` (`0x01`), `sha256` (`0x02`), `modexp` (`0x05`),
//!      `bn254_add`/`mul`/`pairing` (`0x06`–`0x08`), `blake2f` (`0x09`),
//!      `kzg_point_evaluation` (`0x0a`, valid + invalid proof), `bls12-381` (`0x0b` G1ADD +
//!      `0x0f` PAIRING valid + invalid length), and Osaka `p256verify` (`0x100`)
//!    - Multi-tx same-sender nonce chains, self-transfers, and mid-block `COINBASE.BALANCE` reads
//!
//!    Verifies bit-for-bit parity of `state_root`, `receipts_root`, `logs_bloom`, `gas_used`,
//!    `blob_gas_used`, `excess_blob_gas`, `requests_hash`, and EVERY account, storage, and code
//!    leaf across:
//!    - **(A)** Full optimized path: `EthrexDbHybrid` v6 (`.lidx` + `CodeSlab`) + `FlatStateCache`
//!      + precompile cache + parallel Warmer (`add_block_pipeline`)
//!    - **(B)** Strictly sequential unoptimized cold-store reference: `in-memory MPT` + zero
//!      `FlatStateCache` + precompile cache OFF + `add_block` + replay from genesis
//!    - **(C)** Independent naive MPT reconstruction from scratch!
//!
//! 2. **`p0c2_consensus_invalid_block_mutation_matrix_and_recovery`**:
//!    Tests **30 consensus-invalid block mutations** (header roots/bloom/gas ±1, gas-limit parent
//!    delta ±1 boundary, base-fee ±1, blob_gas_used / excess_blob_gas, EIP-2 high-`s` / zero `r,s`
//!    / invalid `v` tx signatures, nonce gap & replay, insufficient balance for value+max_fee AND
//!    isolated EIP-4844 blob-fee exhaustion, max_fee_per_blob_gas < blob_base_fee, empty blob
//!    hashes, EIP-7702 empty auth list, cumulative tx gas > block gas allowance AND Osaka EIP-7825
//!    per-tx gas cap, withdrawals_root, requests_hash, transactions_root, ommers_hash, non-empty
//!    ommers body, missing withdrawals body with `EMPTY_TRIE_HASH` root, bad block number,
//!    timestamp <= parent) PLUS an isolated `ParentNotFound` orphan check and a trusted-history
//!    `normalize_legacy_withdrawals` replay check on BOTH `EthrexDbHybrid` (`add_block_pipeline`)
//!    and `in-memory MPT` (`add_block`), asserting exact structured error parity, zero panics, zero
//!    state/cache/body/receipt leakage after every single mutation, and clean acceptance of
//!    subsequent valid blocks `B2` and `B3`.
//!
//! 3. **`p0c2_non_canonical_rlp_and_eip2718_decoder_rejection_matrix`**:
//!    Tests non-canonical RLP encodings (leading zeros, non-minimal short/long length prefixes,
//!    trailing garbage bytes, prefix truncations) and malformed EIP-2718 envelopes (unknown tx
//!    types, Create-kind EIP-4844 & EIP-7702 txs) against `Transaction`, `BlockHeader`, and
//!    `Block` decoders, asserting 100% clean `Err(...)` and zero panics.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::{Blockchain, BlockchainOptions};
use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH, GAS_PER_BLOB};
use ethrex_common::types::{
    AccountInfo, Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP4844Transaction,
    EIP7702Transaction, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, InvalidBlockBodyError,
    InvalidBlockHeaderError, LegacyTransaction, Receipt, Transaction, TxKind, Withdrawal,
    compute_transactions_root, normalize_legacy_withdrawals,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, Bloom, H256, U256};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_rlp::structs::Encoder;
use ethrex_soundness_backend_equiv::{
    assert_ethrexdb_code_slab_attached, sign_eip7702_authorization, sign_eip7702_tx,
};
use ethrex_soundness_parallel_equiv::{
    CREATE_DESTRUCT_ADDR, FEE_RECIPIENT, NESTED_CALLER_ADDR, PREEXISTING_DESTRUCT_ADDR,
    STORAGE_RW_ADDR, SWEEP_BENEFICIARY, TRANSIENT_BOX_ADDR, TestAccount, build_test_genesis,
    collect_state_leaves, derive_create_address, encode_nested_call, encode_storage_rw_call,
    encode_u256, independently_reconstruct_state_root,
};
use ethrex_storage::api::StorageBackend;
use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
use ethrex_storage::{EngineType, Store, StoreConfig};
use secp256k1::{Message, SECP256K1};

const BLOB_AND_COINBASE_PROBE_ADDR: Address = Address::repeat_byte(0xaa);
const PRECOMPILE_MATRIX_ADDR: Address = Address::repeat_byte(0xbb);
const EIP7702_DELEGATE_TARGET_ADDR: Address = Address::repeat_byte(0xcc);
const TSTORE_REVERT_CHECK_ADDR: Address = Address::repeat_byte(0xcd);
const GAS_BURNER_ADDR: Address = Address::repeat_byte(0xce);
const WITHDRAWAL_RECIPIENT_A: Address = Address::repeat_byte(0xd1);
const WITHDRAWAL_ZERO_EMPTY_ADDR: Address = Address::repeat_byte(0xd2);

const VERSIONED_HASH_VERSION_KZG: u8 = 0x01;
const BLOB_GAS_PER_BLOB_U64: u64 = GAS_PER_BLOB as u64;
const OSAKA_TX_GAS_CAP: u64 = 16_777_216;

fn make_payload_args(
    parent: H256,
    timestamp: u64,
    fee_recipient: Address,
    random: H256,
    withdrawals: Option<Vec<Withdrawal>>,
    beacon_root: Option<H256>,
) -> BuildPayloadArgs {
    BuildPayloadArgs {
        parent,
        timestamp,
        fee_recipient,
        random,
        withdrawals,
        beacon_root,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        slot_number: None,
    }
}

/// secp256k1 curve order `n` (for EIP-2 high-`s` malleability test).
const SECP256K1_N_BE: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];

fn small_store_config() -> StoreConfig {
    StoreConfig {
        history_cache_size: 32 * 1024 * 1024,
        ..Default::default()
    }
}

fn open_memory_cold_store(path: &Path) -> Store {
    Store::new_with_config(path, EngineType::InMemory, small_store_config())
        .unwrap_or_else(|e| panic!("open in-memory MPT at {}: {e}", path.display()))
}

fn open_ethrexdb_store(path: &Path) -> (Store, Arc<EthrexDbHybridBackend>) {
    let backend = Arc::new(
        EthrexDbHybridBackend::open(path, 32 * 1024 * 1024)
            .unwrap_or_else(|e| panic!("open EthrexDbHybrid at {}: {e}", path.display())),
    );
    let store = Store::from_backend_for_test(backend.clone(), path)
        .unwrap_or_else(|e| panic!("wrap EthrexDbHybrid Store at {}: {e}", path.display()));
    (store, backend)
}

fn build_cold_serial_blockchain(store: Store) -> Blockchain {
    let opts = BlockchainOptions {
        min_tip_wei: 0,
        mempool_prewarm_enabled: false,
        precompile_cache_enabled: false,
        bal_parallel_exec_enabled: false,
        bal_prefetch_enabled: false,
        ..Default::default()
    };
    Blockchain::new(store, opts).with_flat_state_cache(FlatStateCacheBudget::default())
}

fn build_optimized_blockchain(store: Store) -> Blockchain {
    let opts = BlockchainOptions {
        min_tip_wei: 0,
        mempool_prewarm_enabled: false,
        precompile_cache_enabled: true,
        bal_parallel_exec_enabled: true,
        bal_prefetch_enabled: true,
        ..Default::default()
    };
    Blockchain::new(store, opts).with_flat_state_cache(FlatStateCacheBudget {
        slot_bytes: 8 * 1024 * 1024,
        account_bytes: 4 * 1024 * 1024,
    })
}

/// Minimal bytecode assembler for deterministic consensus test contracts.
struct Asm {
    code: Vec<u8>,
}

impl Asm {
    fn new() -> Self {
        Self { code: Vec::new() }
    }
    fn op(&mut self, b: u8) -> &mut Self {
        self.code.push(b);
        self
    }
    fn push1(&mut self, v: u8) -> &mut Self {
        self.code.push(0x60);
        self.code.push(v);
        self
    }
    fn push2(&mut self, v: u16) -> &mut Self {
        self.code.push(0x61);
        self.code.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn push3(&mut self, v: u32) -> &mut Self {
        let bytes = v.to_be_bytes();
        self.code.push(0x62);
        self.code.extend_from_slice(&bytes[1..4]);
        self
    }
    fn push4(&mut self, v: u32) -> &mut Self {
        self.code.push(0x63);
        self.code.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn finish(self) -> Bytes {
        Bytes::from(self.code)
    }
}

/// Contract at `BLOB_AND_COINBASE_PROBE_ADDR`:
/// - `SSTORE(0, BLOBHASH(0))`
/// - `SSTORE(1, BLOBBASEFEE)`
/// - `SSTORE(2, BALANCE(COINBASE))`
/// - `TSTORE(0, 0xbeef)`
/// - `LOG1(mem[0..32]=BLOBHASH(0), topic0=0x01)`
/// - If `CALLDATALOAD(0) != 0`: `REVERT(0, 0)` (rolling back all SSTORE/TSTORE/LOG/value!).
fn blob_and_coinbase_probe_code() -> Bytes {
    let mut a = Asm::new();
    // SSTORE(0, BLOBHASH(0)) & store in mem[0..32] for LOG1
    a.push1(0)
        .op(0x49) // BLOBHASH
        .op(0x80) // DUP1
        .push1(0)
        .op(0x52) // MSTORE(0, blobhash0)
        .push1(0)
        .op(0x55); // SSTORE(0, blobhash0)
    // SSTORE(1, BLOBBASEFEE)
    a.op(0x4a) // BLOBBASEFEE
        .push1(1)
        .op(0x55);
    // SSTORE(2, BALANCE(COINBASE))
    a.op(0x41) // COINBASE
        .op(0x31) // BALANCE
        .push1(2)
        .op(0x55);
    // TSTORE(0, 0xbeef)
    a.push2(0xbeef).push1(0).op(0x5d);
    // LOG1(offset=0, size=32, topic0=0x01)
    a.push1(1).push1(32).push1(0).op(0xa1);
    // If CALLDATALOAD(0) != 0 -> REVERT(0, 0)
    // Push PC of revert jumpdest (let's compute exact byte offsets via two-pass? Even simpler: JUMPI to STOP!)
    // Actually: ISZERO -> JUMPI to STOP_DEST; REVERT(0, 0); JUMPDEST; STOP
    a.push1(0).op(0x35).op(0x15); // ISZERO(CALLDATALOAD(0))
    let jump_target_pos = a.code.len() + 1;
    a.push1(0) // placeholder
        .op(0x57); // JUMPI
    a.push1(0).push1(0).op(0xfd); // REVERT(0, 0)
    let stop_pc = a.code.len();
    a.op(0x5b).op(0x00); // JUMPDEST; STOP
    a.code[jump_target_pos] =
        u8::try_from(stop_pc).unwrap_or_else(|e| panic!("probe bytecode exceeded 255 bytes: {e}"));
    a.finish()
}

/// Contract at `PRECOMPILE_MATRIX_ADDR`:
/// Calldata: `[slot_base (32B), precompile_addr (32B), input_bytes...]`
/// Calls `STATICCALL(GAS - 60_000, precompile_addr, input)` so both valid returns AND
/// exceptional precompile halts cleanly persist `(success, returndatasize, keccak256(returndata))`
/// at slots `(slot_base, slot_base + 1, slot_base + 2)` and emit `LOG2`.
fn precompile_matrix_code() -> Bytes {
    let mut a = Asm::new();
    // input_len = CALLDATASIZE - 64; copy calldata[64..] -> mem[0..input_len]
    a.push1(64)
        .op(0x36) // CALLDATASIZE
        .op(0x03) // SUB => input_len
        .op(0x80) // DUP1 (input_len)
        .push1(64) // srcOffset = 64
        .push1(0) // destOffset = 0
        .op(0x37); // CALLDATACOPY(0, 64, input_len)
    // Stack: [input_len]
    // STATICCALL(gas=GAS-60000, addr=CALLDATALOAD(32), argsOffset=0, argsSize=input_len, retOffset=0, retSize=0)
    a.push1(0) // retSize
        .push1(0) // retOffset
        .op(0x82) // DUP3 => input_len (argsSize)
        .push1(0) // argsOffset
        .push1(32)
        .op(0x35) // addr = CALLDATALOAD(32)
        .push4(60_000)
        .op(0x5a) // GAS
        .op(0x03) // GAS - 60_000
        .op(0xfa); // STATICCALL => success
    // Stack: [input_len, success]
    // slot_base = CALLDATALOAD(0)
    a.op(0x80) // DUP1 (success)
        .push1(0)
        .op(0x35) // slot_base
        .op(0x55); // SSTORE(slot_base, success)
    // SSTORE(slot_base + 1, RETURNDATASIZE)
    a.op(0x3d) // RETURNDATASIZE
        .push1(1)
        .push1(0)
        .op(0x35)
        .op(0x01) // slot_base + 1
        .op(0x55);
    // RETURNDATACOPY(0, 0, RETURNDATASIZE)
    a.op(0x3d) // RETURNDATASIZE
        .push1(0)
        .push1(0)
        .op(0x3e); // RETURNDATACOPY
    // SSTORE(slot_base + 2, KECCAK256(0, RETURNDATASIZE))
    a.op(0x3d) // size
        .push1(0) // offset
        .op(0x20) // KECCAK256
        .push1(2)
        .push1(0)
        .op(0x35)
        .op(0x01) // slot_base + 2
        .op(0x55);
    // LOG2(offset=0, size=RETURNDATASIZE, topic0=precompile_addr, topic1=success)
    a.op(0x80) // DUP1 (success) -> topic1
        .push1(32)
        .op(0x35) // precompile_addr -> topic0
        .op(0x3d) // size = RETURNDATASIZE
        .push1(0) // offset = 0
        .op(0xa2); // LOG2
    a.op(0x00); // STOP
    a.finish()
}

/// Contract at `EIP7702_DELEGATE_TARGET_ADDR`:
/// Writes `TSTORE(0, 0x7702)`, reads it back with `TLOAD(0)`, persists it to `SSTORE(0x77, val)`
/// and persists `ADDRESS` to `SSTORE(0x78, ADDRESS)` (proving delegation ran in the EOA's context),
/// plus emits `LOG1`.
fn eip7702_delegate_target_code() -> Bytes {
    let mut a = Asm::new();
    a.push2(0x7702).push1(0).op(0x5d); // TSTORE(0, 0x7702)
    a.push1(0).op(0x5c).push1(0x77).op(0x55); // SSTORE(0x77, TLOAD(0))
    a.op(0x30).push1(0x78).op(0x55); // SSTORE(0x78, ADDRESS)
    a.op(0x30).push1(0).op(0x52); // MSTORE(0, ADDRESS)
    a.push2(0x7702).push1(32).push1(0).op(0xa1); // LOG1
    a.op(0x00);
    a.finish()
}

/// Contract at `TSTORE_REVERT_CHECK_ADDR`:
/// - Child frame (`CALLDATALOAD(0) != 0`): overwrites `TSTORE(7, 0xdead)` and writes
///   `TSTORE(8, 0xbeef)`, then `REVERT(0, 0)`.
/// - Parent frame (`CALLDATALOAD(0) == 0`): writes `TSTORE(7, 0x1111)`, self-calls with
///   `calldata = 1` (which reverts), and persists:
///   - `slot 0`: child `CALL` return code (must be `0`)
///   - `slot 1`: `TLOAD(7)` (must still be `0x1111` — overwrite rolled back)
///   - `slot 2`: `TLOAD(8) + 1` (must be `1` — fresh write rolled back to `0`)
fn tstore_revert_check_code() -> Bytes {
    let mut a = Asm::new();
    // If CALLDATALOAD(0) == 0 -> jump to parent frame
    a.push1(0).op(0x35).op(0x15); // ISZERO(CALLDATALOAD(0))
    let parent_pc_pos = a.code.len() + 1;
    a.push1(0).op(0x57); // JUMPI parent_pc
    // Child frame: TSTORE(7, 0xdead); TSTORE(8, 0xbeef); REVERT(0, 0)
    a.push2(0xdead).push1(7).op(0x5d);
    a.push2(0xbeef).push1(8).op(0x5d);
    a.push1(0).push1(0).op(0xfd);
    // Parent frame:
    let parent_pc = a.code.len();
    a.op(0x5b); // JUMPDEST
    a.push2(0x1111).push1(7).op(0x5d); // TSTORE(7, 0x1111)
    a.push1(1).push1(0).op(0x52); // MSTORE(0, 1)
    // CALL(gas=GAS-20000, addr=ADDRESS, value=0, argsOffset=0, argsSize=32, retOffset=0, retSize=0)
    a.push1(0) // retSize
        .push1(0) // retOffset
        .push1(32) // argsSize
        .push1(0) // argsOffset
        .push1(0) // value
        .op(0x30) // ADDRESS
        .push2(20_000)
        .op(0x5a) // GAS
        .op(0x03) // GAS - 20_000
        .op(0xf1); // CALL => success
    a.push1(0).op(0x55); // SSTORE(0, success)
    a.push1(7).op(0x5c).push1(1).op(0x55); // SSTORE(1, TLOAD(7))
    a.push1(8).op(0x5c).push1(1).op(0x01).push1(2).op(0x55); // SSTORE(2, TLOAD(8) + 1)
    a.op(0x00); // STOP
    a.code[parent_pc_pos] = u8::try_from(parent_pc)
        .unwrap_or_else(|e| panic!("tstore revert check bytecode exceeded 255 bytes: {e}"));
    a.finish()
}

/// Contract at `GAS_BURNER_ADDR`: loops cleanly until `GAS <= 50_000`, then `STOP`.
/// Calling with `gas_limit = 350_000` consumes `~300_000` gas without reverting.
fn gas_burner_code() -> Bytes {
    let mut a = Asm::new();
    a.op(0x5b) // PC 0: JUMPDEST
        .push3(50_000)
        .op(0x5a) // GAS
        .op(0x11) // GT (GAS > 50_000)
        .push1(0)
        .op(0x57) // JUMPI 0
        .op(0x00); // STOP
    a.finish()
}

fn encode_precompile_call(slot_base: u64, precompile_addr: u16, input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + input.len());
    out.extend_from_slice(&encode_u256(slot_base));
    out.extend_from_slice(&encode_u256(u64::from(precompile_addr)));
    out.extend_from_slice(input);
    out
}

/// Build a mathematically valid 192-byte EIP-4844 KZG `point_evaluation` precompile input:
/// zero polynomial (`commitment = G1 infinity = 0xc0 00..00`, `proof = G1 infinity`, `z = 0`, `y = 0`).
fn build_valid_kzg_point_eval_input() -> (H256, Vec<u8>) {
    let mut commitment = [0u8; 48];
    commitment[0] = 0xc0; // BLS12-381 compressed G1 point at infinity
    let proof = commitment;
    let mut versioned_hash = NativeCrypto.sha256(&commitment);
    versioned_hash[0] = VERSIONED_HASH_VERSION_KZG;
    let mut input = Vec::with_capacity(192);
    input.extend_from_slice(&versioned_hash);
    input.extend_from_slice(&[0u8; 32]); // z = 0
    input.extend_from_slice(&[0u8; 32]); // y = 0
    input.extend_from_slice(&commitment);
    input.extend_from_slice(&proof);
    (H256::from(versioned_hash), input)
}

/// Build a valid 128-byte `ecrecover` (`0x01`) precompile input for `signer`.
fn build_valid_ecrecover_input(signer: &TestAccount) -> Vec<u8> {
    let hash = keccak(b"ethrex-p0c2-ecrecover-test-digest").0;
    let msg = Message::from_digest(hash);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &signer.secret_key)
        .serialize_compact();
    let v = 27u64 + u64::try_from(i32::from(rec_id)).unwrap_or(0);
    let mut input = Vec::with_capacity(128);
    input.extend_from_slice(&hash);
    input.extend_from_slice(&encode_u256(v));
    input.extend_from_slice(&sig[..32]);
    input.extend_from_slice(&sig[32..]);
    input
}

/// Build a valid `modexp` (`0x05`) input: `3^5 mod 13 = 9`.
fn build_valid_modexp_input() -> Vec<u8> {
    let mut input = Vec::with_capacity(99);
    input.extend_from_slice(&encode_u256(1)); // base_len = 1
    input.extend_from_slice(&encode_u256(1)); // exp_len = 1
    input.extend_from_slice(&encode_u256(1)); // mod_len = 1
    input.push(3);
    input.push(5);
    input.push(13);
    input
}

/// Build a valid `blake2f` (`0x09`) input (12 rounds, zero state/msg/offset, final=1).
fn build_valid_blake2f_input() -> Vec<u8> {
    let mut input = vec![0u8; 213];
    input[0..4].copy_from_slice(&12u32.to_be_bytes());
    input[212] = 1;
    input
}

/// Sign an EIP-4844 Type-3 blob transaction.
#[allow(clippy::too_many_arguments)]
fn sign_eip4844_tx(
    sender: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    data: Vec<u8>,
    gas: u64,
    max_fee_per_gas: u64,
    max_priority_fee_per_gas: u64,
    max_fee_per_blob_gas: U256,
    blob_versioned_hashes: Vec<H256>,
) -> Transaction {
    let mut tx = Transaction::EIP4844Transaction(EIP4844Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(max_priority_fee_per_gas),
        max_fee_per_gas: U256::from(max_fee_per_gas),
        gas,
        to,
        value,
        data: Bytes::from(data),
        access_list: Vec::new(),
        max_fee_per_blob_gas,
        blob_versioned_hashes,
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip4844 signing_payload error: {e}"))
        .unwrap_or_else(|| panic!("EIP-4844 tx must have signing payload"));
    let digest = keccak(&payload).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &sender.secret_key)
        .serialize_compact();
    if let Transaction::EIP4844Transaction(inner) = &mut tx {
        inner.signature_r = U256::from_big_endian(&sig[..32]);
        inner.signature_s = U256::from_big_endian(&sig[32..]);
        inner.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
    }
    tx
}

/// Sign a Legacy transaction (for EIP-2 high-`s` and invalid-`v` tests).
fn sign_legacy_tx(
    sender: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    gas: u64,
    gas_price: u64,
) -> Transaction {
    let mut tx = Transaction::LegacyTransaction(LegacyTransaction {
        nonce,
        gas_price: U256::from(gas_price),
        gas,
        to: TxKind::Call(to),
        value,
        data: Bytes::new(),
        v: U256::from(chain_id * 2 + 35),
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("legacy signing_payload error: {e}"))
        .unwrap_or_else(|| panic!("legacy tx must have signing payload"));
    let digest = keccak(&payload).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &sender.secret_key)
        .serialize_compact();
    let parity = u64::try_from(i32::from(rec_id)).unwrap_or(0);
    if let Transaction::LegacyTransaction(inner) = &mut tx {
        inner.r = U256::from_big_endian(&sig[..32]);
        inner.s = U256::from_big_endian(&sig[32..]);
        inner.v = U256::from(chain_id * 2 + 35 + parity);
    }
    tx
}

fn rebuild_block_with_header(mut header: BlockHeader, body: BlockBody) -> Block {
    header.hash = Default::default();
    Block::new(header, body)
}

fn build_osaka_p0c2_genesis(accounts: &[TestAccount]) -> Genesis {
    let mut genesis = build_test_genesis("fixtures/genesis/l1.json", accounts);
    genesis.config.osaka_time = Some(0);
    genesis.config.amsterdam_time = None;
    genesis.gas_limit = 30_000_000;
    genesis.alloc.insert(
        BLOB_AND_COINBASE_PROBE_ADDR,
        GenesisAccount {
            code: blob_and_coinbase_probe_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        PRECOMPILE_MATRIX_ADDR,
        GenesisAccount {
            code: precompile_matrix_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        EIP7702_DELEGATE_TARGET_ADDR,
        GenesisAccount {
            code: eip7702_delegate_target_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        TSTORE_REVERT_CHECK_ADDR,
        GenesisAccount {
            code: tstore_revert_check_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        GAS_BURNER_ADDR,
        GenesisAccount {
            code: gas_burner_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis
}

/// Round-trip a block through canonical RLP encoding/decoding so all transient in-memory
/// transaction caches (`sender_cache`, `inner_hash`, `cached_canonical`) start cold.
fn decode_fresh_block(block: &Block) -> Block {
    let raw = block.encode_to_vec();
    Block::decode(&raw).unwrap_or_else(|e| panic!("fresh RLP decode of block failed: {e}"))
}

#[derive(Debug, PartialEq, Eq)]
struct BlockConsensusDigest {
    block_hash: H256,
    state_root: H256,
    receipts_root: H256,
    logs_bloom: Bloom,
    gas_used: u64,
    blob_gas_used: Option<u64>,
    excess_blob_gas: Option<u64>,
    requests_hash: Option<H256>,
    receipts: Vec<Receipt>,
    accounts: BTreeMap<Address, Option<AccountInfo>>,
    storage: BTreeMap<(Address, H256), Option<U256>>,
    codes: BTreeMap<H256, Option<Vec<u8>>>,
}

async fn capture_consensus_digest(
    label: &str,
    store: &Store,
    block_number: u64,
    watched_accounts: &[Address],
    watched_slots: &[(Address, H256)],
    watched_code_hashes: &[H256],
) -> BlockConsensusDigest {
    let header = store
        .get_block_header(block_number)
        .unwrap_or_else(|e| panic!("{label}: get_block_header({block_number}): {e}"))
        .unwrap_or_else(|| panic!("{label}: missing header #{block_number}"));
    let block_hash = header.hash();
    let receipts = store
        .get_receipts_for_block(&block_hash)
        .await
        .unwrap_or_else(|e| panic!("{label}: get_receipts_for_block: {e}"));
    let mut accounts = BTreeMap::new();
    for &addr in watched_accounts {
        let info = store
            .get_account_info(block_number, addr)
            .await
            .unwrap_or_else(|e| panic!("{label}: get_account_info({addr:#x}): {e}"));
        accounts.insert(addr, info);
    }
    let mut storage = BTreeMap::new();
    for &(addr, slot) in watched_slots {
        let val = store
            .get_storage_at(block_number, addr, slot)
            .unwrap_or_else(|e| panic!("{label}: get_storage_at({addr:#x}, {slot:#x}): {e}"));
        storage.insert((addr, slot), val);
    }
    let mut codes = BTreeMap::new();
    for &ch in watched_code_hashes {
        let code = store
            .get_account_code(ch)
            .unwrap_or_else(|e| panic!("{label}: get_account_code({ch:#x}): {e}"))
            .map(|c| c.code().to_vec());
        codes.insert(ch, code);
    }
    BlockConsensusDigest {
        block_hash,
        state_root: header.state_root,
        receipts_root: header.receipts_root,
        logs_bloom: header.logs_bloom,
        gas_used: header.gas_used,
        blob_gas_used: header.blob_gas_used,
        excess_blob_gas: header.excess_blob_gas,
        requests_hash: header.requests_hash,
        receipts,
        accounts,
        storage,
        codes,
    }
}

/// Build the full 3-block rich consensus corpus using an isolated reference builder store.
struct RichCorpus {
    genesis: Genesis,
    genesis_hash: H256,
    accounts: Vec<TestAccount>,
    blocks: Vec<Block>,
    watched_accounts: Vec<Address>,
    watched_slots: Vec<(Address, H256)>,
    watched_code_hashes: Vec<H256>,
    kzg_versioned_hash: H256,
}

async fn build_rich_3block_corpus() -> RichCorpus {
    let accounts: Vec<TestAccount> = (1u8..=8u8).map(TestAccount::from_seed_byte).collect();
    let genesis = build_osaka_p0c2_genesis(&accounts);
    let chain_id = genesis.config.chain_id;

    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("corpus tempdir: {e}"));
    let mut store = open_memory_cold_store(dir.path());
    store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("corpus genesis: {e}"));
    let bc = build_cold_serial_blockchain(store.clone());

    let genesis_hdr = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing genesis hdr"));
    let genesis_hash = genesis_hdr.hash();

    let (kzg_versioned_hash, kzg_valid_input) = build_valid_kzg_point_eval_input();
    let mut kzg_invalid_input = kzg_valid_input.clone();
    kzg_invalid_input[95] ^= 0x01; // flip 1 bit in y => KZG verification MUST fail cleanly!

    let blob_hash_1 = kzg_versioned_hash;
    let make_blob_hash = |tag: &[u8]| -> H256 {
        let mut h = keccak(tag);
        h.0[0] = VERSIONED_HASH_VERSION_KZG;
        h
    };
    let blob_hash_2 = make_blob_hash(b"ethrex-p0c2-blob-2");
    let blob_hash_3 = make_blob_hash(b"ethrex-p0c2-blob-3");
    let blob_hash_4 = make_blob_hash(b"ethrex-p0c2-blob-4");
    let blob_hash_5 = make_blob_hash(b"ethrex-p0c2-blob-5");
    let blob_hash_6 = make_blob_hash(b"ethrex-p0c2-blob-6");
    let blob_hash_7 = make_blob_hash(b"ethrex-p0c2-blob-7");

    let ecrecover_valid = build_valid_ecrecover_input(&accounts[0]);
    let mut ecrecover_invalid = ecrecover_valid.clone();
    ecrecover_invalid[63] = 99; // invalid v => returns empty bytes cleanly

    let sha256_input = b"ethrex-p0c2-sha256-precompile-input".to_vec();

    let modexp_valid = build_valid_modexp_input();
    let modexp_zero_mod = {
        let mut v = modexp_valid.clone();
        v[98] = 0; // mod = 0 => returns 0x00 cleanly
        v
    };

    // BN254 G1 generator (1, 2) + (1, 2)
    let mut bn254_add_valid = vec![0u8; 128];
    bn254_add_valid[31] = 1;
    bn254_add_valid[63] = 2;
    bn254_add_valid[95] = 1;
    bn254_add_valid[127] = 2;
    let mut bn254_add_invalid = bn254_add_valid.clone();
    bn254_add_invalid[63] = 3; // (1, 3) not on BN254 curve => halt!

    let mut bn254_mul_valid = vec![0u8; 96];
    bn254_mul_valid[31] = 1;
    bn254_mul_valid[63] = 2;
    bn254_mul_valid[95] = 7;

    let blake2f_valid = build_valid_blake2f_input();
    let mut blake2f_invalid = blake2f_valid.clone();
    blake2f_invalid[212] = 2; // final flag must be 0 or 1 => halt!

    let bls_g1_add_valid = vec![0u8; 256]; // infinity + infinity = infinity
    let bls_g1_add_invalid = vec![0u8; 255]; // wrong length => halt!
    let bls_pairing_valid = vec![0u8; 384]; // e(O, O) = 1
    let bls_pairing_invalid = vec![0u8; 383]; // wrong length (not multiple of 384) => halt!
    let p256_invalid_input = vec![0u8; 160]; // invalid sig => empty return (0 bytes)

    // --- Block 1: SSTORE zero->nonzero, REVERT rollback, TSTORE/TLOAD, EIP-6780 SELFDESTRUCT
    //     (both same-tx CREATE+DESTRUCT and pre-existing contract), EIP-7702 delegation + call,
    //     EIP-4844 blob tx, conflicting same-sender nonces, self-transfer, coinbase transfer + read,
    //     and EIP-4895 withdrawals (non-zero + zero-amount empty account)!
    let b1_args = make_payload_args(
        genesis_hash,
        1_790_000_012,
        FEE_RECIPIENT,
        H256::repeat_byte(0x11),
        Some(vec![
            Withdrawal {
                index: 0,
                validator_index: 1,
                address: WITHDRAWAL_RECIPIENT_A,
                amount: 1_000_000, // 1M gwei
            },
            Withdrawal {
                index: 1,
                validator_index: 2,
                address: WITHDRAWAL_ZERO_EMPTY_ADDR,
                amount: 0, // zero withdrawal to empty account (EIP-161 pruning)
            },
        ]),
        Some(H256::repeat_byte(0x47)),
    );

    let auth_valid =
        sign_eip7702_authorization(&accounts[5], chain_id, EIP7702_DELEGATE_TARGET_ADDR, 0);
    let auth_bad_nonce =
        sign_eip7702_authorization(&accounts[6], chain_id, EIP7702_DELEGATE_TARGET_ADDR, 99);

    let b1_txs = vec![
        // Same-sender nonce chain (accounts[0] nonces 0, 1, 2): SSTORE 0->X, self-transfer, coinbase transfer
        accounts[0].sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0xaaaa),
            200_000,
        ),
        accounts[0].sign_eip1559(
            chain_id,
            1,
            accounts[0].address, // self-transfer!
            U256::from(123_456u64),
            vec![],
            30_000,
        ),
        accounts[0].sign_eip1559(
            chain_id,
            2,
            FEE_RECIPIENT, // direct transfer to coinbase before probe reads COINBASE.BALANCE!
            U256::from(777_777u64),
            vec![],
            30_000,
        ),
        // EIP-4844 blob tx #1 (4 blobs) calling BLOB_AND_COINBASE_PROBE_ADDR (records BLOBHASH(0), BLOBBASEFEE, COINBASE.BALANCE)
        sign_eip4844_tx(
            &accounts[1],
            chain_id,
            0,
            BLOB_AND_COINBASE_PROBE_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            250_000,
            100_000_000_000,
            2_000_000_000,
            U256::from(100_000_000_000u64),
            vec![blob_hash_1, blob_hash_2, blob_hash_3, blob_hash_4],
        ),
        // REVERT rollback test: calls BLOB_AND_COINBASE_PROBE_ADDR with calldata=1 (writes SSTORE/TSTORE/LOG then REVERTs!)
        accounts[1].sign_eip1559(
            chain_id,
            1,
            BLOB_AND_COINBASE_PROBE_ADDR,
            U256::from(5_000u64),
            encode_u256(1).to_vec(),
            200_000,
        ),
        // Transient storage + nested call
        accounts[2].sign_eip1559(
            chain_id,
            0,
            NESTED_CALLER_ADDR,
            U256::zero(),
            encode_nested_call(TRANSIENT_BOX_ADDR, &encode_u256(0x5555)),
            250_000,
        ),
        // Observable nested-revert TSTORE/TLOAD rollback check
        accounts[2].sign_eip1559(
            chain_id,
            1,
            TSTORE_REVERT_CHECK_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            250_000,
        ),
        // EIP-4844 blob tx #2 (3 blobs) => total B1 = 7 blobs (> Osaka target 6) so B2 has excess_blob_gas > 0!
        sign_eip4844_tx(
            &accounts[2],
            chain_id,
            2,
            SWEEP_BENEFICIARY,
            U256::zero(),
            vec![],
            50_000,
            100_000_000_000,
            2_000_000_000,
            U256::from(100_000_000_000u64),
            vec![blob_hash_5, blob_hash_6, blob_hash_7],
        ),
        // EIP-6780 same-tx CREATE + SELFDESTRUCT (child code & storage destroyed!)
        accounts[3].sign_eip1559(
            chain_id,
            0,
            CREATE_DESTRUCT_ADDR,
            U256::from(10_000u64),
            vec![],
            250_000,
        ),
        // EIP-6780 pre-existing contract SELFDESTRUCT (sweeps ETH, preserves code!)
        accounts[3].sign_eip1559(
            chain_id,
            1,
            PREEXISTING_DESTRUCT_ADDR,
            U256::from(20_000u64),
            vec![],
            150_000,
        ),
        // EIP-7702 set-code: delegates accounts[5] -> EIP7702_DELEGATE_TARGET_ADDR (valid) + skips accounts[6] (bad nonce),
        // AND invokes accounts[5] in the same tx so accounts[5]'s storage slots 0x77 & 0x78 are populated!
        sign_eip7702_tx(
            &accounts[4],
            chain_id,
            0,
            accounts[5].address,
            U256::zero(),
            vec![],
            300_000,
            vec![auth_valid, auth_bad_nonce],
        ),
    ];

    let b1_tpl = create_payload(&b1_args, &store, Bytes::new())
        .unwrap_or_else(|e| panic!("b1 create_payload: {e}"));
    let b1 = bc
        .build_payload_with_transactions(b1_tpl, b1_txs)
        .unwrap_or_else(|e| panic!("b1 build_payload: {e}"))
        .payload;
    assert_eq!(b1.header.blob_gas_used, Some(7 * BLOB_GAS_PER_BLOB_U64));
    bc.add_block(b1.clone())
        .unwrap_or_else(|e| panic!("corpus add B1: {e}"));
    apply_fork_choice_with_deep_reorg(&bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("corpus FCU B1: {e}"));

    // --- Block 2: ALL edge-case precompiles (valid + invalid) + SSTORE nonzero->nonzero->zero refund
    //     + EIP-7702 delegation revocation + another EIP-4844 blob tx!
    let b2_args = make_payload_args(
        b1.hash(),
        1_790_000_024,
        FEE_RECIPIENT,
        H256::repeat_byte(0x22),
        Some(vec![Withdrawal {
            index: 2,
            validator_index: 1,
            address: WITHDRAWAL_RECIPIENT_A,
            amount: 500_000,
        }]),
        Some(H256::repeat_byte(0x48)),
    );

    let auth_revoke = sign_eip7702_authorization(&accounts[5], chain_id, Address::zero(), 1);
    let b2_txs = vec![
        // SSTORE nonzero -> nonzero, then nonzero -> zero (EIP-3529 refund!)
        accounts[0].sign_eip1559(
            chain_id,
            3,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0xbbbb),
            150_000,
        ),
        accounts[0].sign_eip1559(
            chain_id,
            4,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0),
            150_000,
        ),
        // ecrecover (0x01) valid + invalid, sha256 (0x02), BLS12-381 PAIRING (0x0f) invalid length
        accounts[2].sign_eip1559(
            chain_id,
            3,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(0, 0x01, &ecrecover_valid),
            200_000,
        ),
        accounts[2].sign_eip1559(
            chain_id,
            4,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(10, 0x01, &ecrecover_invalid),
            200_000,
        ),
        accounts[2].sign_eip1559(
            chain_id,
            5,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(160, 0x02, &sha256_input),
            200_000,
        ),
        accounts[2].sign_eip1559(
            chain_id,
            6,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(170, 0x0f, &bls_pairing_invalid),
            250_000,
        ),
        // modexp (0x05) valid + zero-modulus
        accounts[3].sign_eip1559(
            chain_id,
            2,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(20, 0x05, &modexp_valid),
            200_000,
        ),
        accounts[3].sign_eip1559(
            chain_id,
            3,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(30, 0x05, &modexp_zero_mod),
            200_000,
        ),
        // bn254 add (0x06) valid + invalid, mul (0x07), pairing (0x08 empty = 1)
        accounts[4].sign_eip1559(
            chain_id,
            1,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(40, 0x06, &bn254_add_valid),
            200_000,
        ),
        accounts[4].sign_eip1559(
            chain_id,
            2,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(50, 0x06, &bn254_add_invalid),
            200_000,
        ),
        accounts[4].sign_eip1559(
            chain_id,
            3,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(60, 0x07, &bn254_mul_valid),
            200_000,
        ),
        accounts[4].sign_eip1559(
            chain_id,
            4,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(70, 0x08, &[]),
            250_000,
        ),
        // blake2f (0x09) valid + invalid
        accounts[6].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(80, 0x09, &blake2f_valid),
            200_000,
        ),
        accounts[6].sign_eip1559(
            chain_id,
            1,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(90, 0x09, &blake2f_invalid),
            200_000,
        ),
        // KZG point_evaluation (0x0a) valid + invalid!
        accounts[7].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(100, 0x0a, &kzg_valid_input),
            300_000,
        ),
        accounts[7].sign_eip1559(
            chain_id,
            1,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(110, 0x0a, &kzg_invalid_input),
            300_000,
        ),
        // BLS12-381 G1ADD (0x0b) valid + invalid length, BLS12-381 PAIRING (0x0f), Osaka P256VERIFY (0x100)
        accounts[7].sign_eip1559(
            chain_id,
            2,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(120, 0x0b, &bls_g1_add_valid),
            250_000,
        ),
        accounts[7].sign_eip1559(
            chain_id,
            3,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(130, 0x0b, &bls_g1_add_invalid),
            250_000,
        ),
        accounts[7].sign_eip1559(
            chain_id,
            4,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(140, 0x0f, &bls_pairing_valid),
            300_000,
        ),
        accounts[7].sign_eip1559(
            chain_id,
            5,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(150, 0x100, &p256_invalid_input),
            200_000,
        ),
        // EIP-7702 delegation revocation (`address(0)`)
        sign_eip7702_tx(
            &accounts[1],
            chain_id,
            2,
            SWEEP_BENEFICIARY,
            U256::from(1u64),
            vec![],
            200_000,
            vec![auth_revoke],
        ),
        // EIP-4844 blob tx with 1 blob
        sign_eip4844_tx(
            &accounts[1],
            chain_id,
            3,
            BLOB_AND_COINBASE_PROBE_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            250_000,
            100_000_000_000,
            2_000_000_000,
            U256::from(100_000_000_000u64),
            vec![blob_hash_2],
        ),
    ];

    let b2_tpl = create_payload(&b2_args, &store, Bytes::new())
        .unwrap_or_else(|e| panic!("b2 create_payload: {e}"));
    let b2 = bc
        .build_payload_with_transactions(b2_tpl, b2_txs)
        .unwrap_or_else(|e| panic!("b2 build_payload: {e}"))
        .payload;
    assert_eq!(b2.header.blob_gas_used, Some(BLOB_GAS_PER_BLOB_U64));
    assert!(
        b2.header.excess_blob_gas.unwrap_or(0) > 0,
        "B1 carried 7 blobs (> Osaka target 6), so B2 must have non-zero excess_blob_gas"
    );
    bc.add_block(b2.clone())
        .unwrap_or_else(|e| panic!("corpus add B2: {e}"));
    apply_fork_choice_with_deep_reorg(&bc, b2.hash(), b1.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("corpus FCU B2: {e}"));

    // --- Block 3: Post-block follow-up verifying warm FlatStateCache + post-revocation EOA +
    //     EIP-2935 history ring buffer + repeated precompile cache hit!
    let b3_args = make_payload_args(
        b2.hash(),
        1_790_000_036,
        FEE_RECIPIENT,
        H256::repeat_byte(0x33),
        Some(vec![]),
        Some(H256::repeat_byte(0x49)),
    );
    let b3_txs = vec![
        accounts[0].sign_eip1559(
            chain_id,
            5,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0xcccc),
            150_000,
        ),
        // Duplicate valid KZG + ecrecover calls in the same block (exercises precompile cache hits!)
        accounts[2].sign_eip1559(
            chain_id,
            7,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(200, 0x0a, &kzg_valid_input),
            300_000,
        ),
        accounts[3].sign_eip1559(
            chain_id,
            4,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(210, 0x0a, &kzg_valid_input),
            300_000,
        ),
        accounts[4].sign_eip1559(
            chain_id,
            5,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(220, 0x01, &ecrecover_valid),
            200_000,
        ),
        accounts[6].sign_eip1559(
            chain_id,
            2,
            PRECOMPILE_MATRIX_ADDR,
            U256::zero(),
            encode_precompile_call(230, 0x01, &ecrecover_valid),
            200_000,
        ),
    ];
    let b3_tpl = create_payload(&b3_args, &store, Bytes::new())
        .unwrap_or_else(|e| panic!("b3 create_payload: {e}"));
    let b3 = bc
        .build_payload_with_transactions(b3_tpl, b3_txs)
        .unwrap_or_else(|e| panic!("b3 build_payload: {e}"))
        .payload;

    let ephemeral_child = derive_create_address(CREATE_DESTRUCT_ADDR, 1);
    let mut watched_accounts: Vec<Address> = accounts.iter().map(|a| a.address).collect();
    watched_accounts.extend([
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
        TRANSIENT_BOX_ADDR,
        CREATE_DESTRUCT_ADDR,
        PREEXISTING_DESTRUCT_ADDR,
        ephemeral_child,
        SWEEP_BENEFICIARY,
        FEE_RECIPIENT,
        BLOB_AND_COINBASE_PROBE_ADDR,
        PRECOMPILE_MATRIX_ADDR,
        EIP7702_DELEGATE_TARGET_ADDR,
        TSTORE_REVERT_CHECK_ADDR,
        GAS_BURNER_ADDR,
        WITHDRAWAL_RECIPIENT_A,
        WITHDRAWAL_ZERO_EMPTY_ADDR,
    ]);

    let mut watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(1)),
        (BLOB_AND_COINBASE_PROBE_ADDR, H256::from_low_u64_be(0)),
        (BLOB_AND_COINBASE_PROBE_ADDR, H256::from_low_u64_be(1)),
        (BLOB_AND_COINBASE_PROBE_ADDR, H256::from_low_u64_be(2)),
        (TSTORE_REVERT_CHECK_ADDR, H256::from_low_u64_be(0)),
        (TSTORE_REVERT_CHECK_ADDR, H256::from_low_u64_be(1)),
        (TSTORE_REVERT_CHECK_ADDR, H256::from_low_u64_be(2)),
        (accounts[5].address, H256::from_low_u64_be(0x77)),
        (accounts[5].address, H256::from_low_u64_be(0x78)),
    ];
    for base in [
        0u64, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150, 160, 170, 200, 210,
        220, 230,
    ] {
        for off in 0u64..=2 {
            watched_slots.push((PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(base + off)));
        }
    }

    let watched_code_hashes = vec![
        keccak(blob_and_coinbase_probe_code()),
        keccak(precompile_matrix_code()),
        keccak(eip7702_delegate_target_code()),
        keccak(tstore_revert_check_code()),
        keccak(gas_burner_code()),
    ];

    RichCorpus {
        genesis,
        genesis_hash,
        accounts,
        blocks: vec![b1, b2, b3],
        watched_accounts,
        watched_slots,
        watched_code_hashes,
        kzg_versioned_hash,
    }
}

#[tokio::test]
async fn p0c2_full_feature_optimization_independence_ethrexdb_vs_cold_serial() {
    let corpus = build_rich_3block_corpus().await;

    // Path A: Full optimized path (EthrexDbHybrid v6 + FlatStateCache + precompile cache + parallel Warmer).
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let (mut edb_store, edb_backend) = open_ethrexdb_store(edb_dir.path());
    edb_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("edb genesis: {e}"));
    let edb_bc = build_optimized_blockchain(edb_store.clone());

    // Path B: Strictly sequential unoptimized cold-store reference (in-memory MPT + zero FlatStateCache + no precompile cache + add_block).
    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = open_memory_cold_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("serial_mpt genesis: {e}"));
    let serial_mpt_bc = build_cold_serial_blockchain(serial_mpt_store.clone());

    let mut parent_hash = corpus.genesis_hash;
    let mut edb_b3_pre_shutdown: Option<BlockConsensusDigest> = None;
    let mut serial_mpt_b3_pre_shutdown: Option<BlockConsensusDigest> = None;
    for (idx, block) in corpus.blocks.iter().enumerate() {
        let block_num = u64::try_from(idx + 1).unwrap_or(0);
        // Freshly RLP-decode each block so transient tx caches (`sender_cache`, `inner_hash`)
        // start genuinely cold on BOTH execution paths.
        let edb_block = decode_fresh_block(block);
        let serial_mpt_block = decode_fresh_block(block);

        edb_bc
            .add_block_pipeline(edb_block, None)
            .unwrap_or_else(|e| panic!("EthrexDB optimized pipeline failed on B{block_num}: {e}"));
        apply_fork_choice_with_deep_reorg(&edb_bc, block.hash(), parent_hash, corpus.genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("EthrexDB FCU B{block_num}: {e}"));
        edb_bc.flat_state_cache().settle();
        assert_eq!(
            edb_bc.flat_state_cache().tip(),
            Some(block.hash()),
            "FlatStateCache tip must track canonical head at B{block_num}"
        );

        serial_mpt_bc
            .add_block(serial_mpt_block)
            .unwrap_or_else(|e| panic!("in-memory MPT cold serial failed on B{block_num}: {e}"));
        apply_fork_choice_with_deep_reorg(
            &serial_mpt_bc,
            block.hash(),
            parent_hash,
            corpus.genesis_hash,
        )
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT FCU B{block_num}: {e}"));

        let edb_digest = capture_consensus_digest(
            &format!("edb_B{block_num}"),
            &edb_store,
            block_num,
            &corpus.watched_accounts,
            &corpus.watched_slots,
            &corpus.watched_code_hashes,
        )
        .await;
        let serial_mpt_digest = capture_consensus_digest(
            &format!("serial_mpt_B{block_num}"),
            &serial_mpt_store,
            block_num,
            &corpus.watched_accounts,
            &corpus.watched_slots,
            &corpus.watched_code_hashes,
        )
        .await;
        assert_eq!(
            edb_digest, serial_mpt_digest,
            "CONSENSUS DIVERGENCE at B{block_num}: optimized EthrexDB != cold sequential in-memory MPT!"
        );

        // Independent naive MPT reconstruction from scratch over ALL state leaves in in-memory MPT.
        let (reconstructed_root, acct_count, slot_count) =
            independently_reconstruct_state_root(&serial_mpt_store, block.header.state_root);
        assert_eq!(
            reconstructed_root, block.header.state_root,
            "independent naive MPT mismatch at B{block_num}"
        );
        assert!(acct_count >= 10 && slot_count >= 2);

        if block_num == 3 {
            edb_b3_pre_shutdown = Some(edb_digest);
            serial_mpt_b3_pre_shutdown = Some(serial_mpt_digest);
        }

        parent_hash = block.hash();
    }

    // Non-vacuous semantic checks proving every feature ACTUALLY executed cleanly!
    // 1. KZG point_evaluation (0x0a) valid call succeeded (slot 100 == 1, len == 64), invalid failed (slot 110 == 0, keccak("") at slot 112)!
    let empty_keccak_u256 = U256::from_big_endian(&EMPTY_KECCAK_HASH.0);
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(100))
            .unwrap_or_else(|e| panic!("read kzg valid ok: {e}")),
        Some(U256::one()),
        "valid KZG point_evaluation precompile must succeed"
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(101))
            .unwrap_or_else(|e| panic!("read kzg valid len: {e}")),
        Some(U256::from(64u64)),
        "valid KZG point_evaluation precompile must return 64 bytes"
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(110))
            .unwrap_or_else(|e| panic!("read kzg invalid ok: {e}"))
            .unwrap_or_default(),
        U256::zero(),
        "invalid KZG point_evaluation precompile must fail cleanly"
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(112))
            .unwrap_or_else(|e| panic!("read kzg invalid hash: {e}")),
        Some(empty_keccak_u256),
        "invalid KZG point_evaluation must record EMPTY_KECCAK_HASH non-vacuously"
    );
    // 2. BLS12-381 G1ADD valid (slot 120 == 1, len == 128), invalid len (slot 130 == 0, slot 132 == EMPTY_KECCAK_HASH), PAIRING valid (slot 140 == 1, len == 32)!
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(120))
            .unwrap_or_else(|e| panic!("read bls g1add ok: {e}")),
        Some(U256::one())
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(121))
            .unwrap_or_else(|e| panic!("read bls g1add len: {e}")),
        Some(U256::from(128u64))
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(130))
            .unwrap_or_else(|e| panic!("read bls g1add bad ok: {e}"))
            .unwrap_or_default(),
        U256::zero()
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(132))
            .unwrap_or_else(|e| panic!("read bls g1add bad hash: {e}")),
        Some(empty_keccak_u256)
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(140))
            .unwrap_or_else(|e| panic!("read bls pairing ok: {e}")),
        Some(U256::one())
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(141))
            .unwrap_or_else(|e| panic!("read bls pairing len: {e}")),
        Some(U256::from(32u64))
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(170))
            .unwrap_or_else(|e| panic!("read bls pairing bad ok: {e}"))
            .unwrap_or_default(),
        U256::zero()
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(172))
            .unwrap_or_else(|e| panic!("read bls pairing bad hash: {e}")),
        Some(empty_keccak_u256)
    );
    // 3. ecrecover valid (slot 0 == 1, len == 32), sha256 valid (slot 160 == 1, len == 32, exact digest hash),
    //    modexp valid (slot 20 == 1, len == 1), blake2f valid (slot 80 == 1, len == 64), invalid (slot 90 == 0, slot 92 == EMPTY_KECCAK_HASH)
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(0))
            .unwrap_or_else(|e| panic!("read ecrecover ok: {e}")),
        Some(U256::one())
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(1))
            .unwrap_or_else(|e| panic!("read ecrecover len: {e}")),
        Some(U256::from(32u64))
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(160))
            .unwrap_or_else(|e| panic!("read sha256 ok: {e}")),
        Some(U256::one())
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(161))
            .unwrap_or_else(|e| panic!("read sha256 len: {e}")),
        Some(U256::from(32u64))
    );
    let expected_sha256_hash = keccak(NativeCrypto.sha256(b"ethrex-p0c2-sha256-precompile-input"));
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(162))
            .unwrap_or_else(|e| panic!("read sha256 digest hash: {e}")),
        Some(U256::from_big_endian(&expected_sha256_hash.0))
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(20))
            .unwrap_or_else(|e| panic!("read modexp ok: {e}")),
        Some(U256::one())
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(21))
            .unwrap_or_else(|e| panic!("read modexp len: {e}")),
        Some(U256::one())
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(80))
            .unwrap_or_else(|e| panic!("read blake2f ok: {e}")),
        Some(U256::one())
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(81))
            .unwrap_or_else(|e| panic!("read blake2f len: {e}")),
        Some(U256::from(64u64))
    );
    // 3b. Observable nested-revert TSTORE/TLOAD rollback check:
    //     child reverted (slot 0 == 0), parent TSTORE(7) stayed 0x1111 (slot 1), child TSTORE(8) rolled back to 0 (slot 2 == 1).
    assert_eq!(
        edb_store
            .get_storage_at(1, TSTORE_REVERT_CHECK_ADDR, H256::from_low_u64_be(0))
            .unwrap_or_else(|e| panic!("read tstore revert child ok: {e}"))
            .unwrap_or_default(),
        U256::zero(),
        "nested child TSTORE+REVERT frame must return success=0"
    );
    assert_eq!(
        edb_store
            .get_storage_at(1, TSTORE_REVERT_CHECK_ADDR, H256::from_low_u64_be(1))
            .unwrap_or_else(|e| panic!("read tstore revert slot7: {e}")),
        Some(U256::from(0x1111u64)),
        "nested REVERT must roll back child overwrite of transient slot 7"
    );
    assert_eq!(
        edb_store
            .get_storage_at(1, TSTORE_REVERT_CHECK_ADDR, H256::from_low_u64_be(2))
            .unwrap_or_else(|e| panic!("read tstore revert slot8: {e}")),
        Some(U256::one()),
        "nested REVERT must roll back child fresh write of transient slot 8 to 0"
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(90))
            .unwrap_or_else(|e| panic!("read blake2f invalid ok: {e}"))
            .unwrap_or_default(),
        U256::zero()
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, PRECOMPILE_MATRIX_ADDR, H256::from_low_u64_be(92))
            .unwrap_or_else(|e| panic!("read blake2f invalid hash: {e}")),
        Some(empty_keccak_u256)
    );
    // 4. EIP-4844 BLOBHASH(0) persisted by B1 (and updated by B2) + EIP-7702 delegation wrote slot 0x77 == 0x7702 and then revoked cleanly!
    assert_eq!(
        edb_store
            .get_storage_at(1, BLOB_AND_COINBASE_PROBE_ADDR, H256::from_low_u64_be(0))
            .unwrap_or_else(|e| panic!("read B1 blobhash0: {e}")),
        Some(U256::from_big_endian(&corpus.kzg_versioned_hash.0))
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, corpus.accounts[5].address, H256::from_low_u64_be(0x77))
            .unwrap_or_else(|e| panic!("read 7702 slot 0x77: {e}")),
        Some(U256::from(0x7702u64))
    );
    let revoked_acct = edb_store
        .get_account_info(3, corpus.accounts[5].address)
        .await
        .unwrap_or_else(|e| panic!("read revoked 7702 acct: {e}"))
        .unwrap_or_else(|| panic!("missing revoked 7702 acct"));
    assert_eq!(
        revoked_acct.code_hash, *EMPTY_KECCAK_HASH,
        "EIP-7702 revocation to address(0) must clear delegation code_hash"
    );
    // 5. EIP-4895 zero-amount withdrawal to empty account must NOT leave an empty account (EIP-161)!
    assert_eq!(
        edb_store
            .get_account_info(3, WITHDRAWAL_ZERO_EMPTY_ADDR)
            .await
            .unwrap_or_else(|e| panic!("read zero withdrawal addr: {e}")),
        None
    );

    // 6. Full leaf-by-leaf state comparison across ALL accounts & storage slots in in-memory MPT vs EthrexDB!
    let b3_root = corpus.blocks[2].header.state_root;
    let serial_mpt_leaves = collect_state_leaves(&serial_mpt_store, b3_root);
    assert!(
        !serial_mpt_leaves.is_empty(),
        "in-memory MPT state leaves must be non-empty"
    );
    let edb_snap = edb_backend
        .begin_snapshot_read()
        .unwrap_or_else(|e| panic!("edb snapshot read: {e}"));
    for (hashed_address, expected_account, storage_slots) in &serial_mpt_leaves {
        let edb_acct = edb_snap
            .get_flat_account_typed(&hashed_address.0)
            .unwrap_or_else(|| panic!("EthrexDB must support typed flat account reads"))
            .unwrap_or_else(|e| panic!("EthrexDB flat account read: {e}"))
            .unwrap_or_else(|| panic!("EthrexDB missing account leaf {hashed_address:#x}"));
        assert_eq!(
            &edb_acct, expected_account,
            "account leaf mismatch for {hashed_address:#x}",
        );
        for &(hashed_slot, expected_val) in storage_slots {
            let edb_slot = edb_snap
                .get_flat_storage_typed(&hashed_address.0, &hashed_slot.0)
                .unwrap_or_else(|| panic!("EthrexDB must support typed flat storage reads"))
                .unwrap_or_else(|e| panic!("EthrexDB flat storage read: {e}"));
            assert_eq!(
                edb_slot,
                Some(expected_val),
                "storage leaf mismatch for ({hashed_address:#x}, {hashed_slot:#x})",
            );
        }
    }
    drop(edb_snap);

    // Finalize B3 on both paths before restarting the native store.
    let b3_hash = corpus.blocks[2].hash();
    apply_fork_choice_with_deep_reorg(&edb_bc, b3_hash, b3_hash, b3_hash)
        .await
        .unwrap_or_else(|e| panic!("edb finalize B3: {e}"));
    apply_fork_choice_with_deep_reorg(&serial_mpt_bc, b3_hash, b3_hash, b3_hash)
        .await
        .unwrap_or_else(|e| panic!("serial_mpt finalize B3: {e}"));
    serial_mpt_store
        .commit_state_root_to_disk(b3_root)
        .await
        .unwrap_or_else(|e| panic!("serial_mpt commit_state_root_to_disk(B3): {e}"));
    edb_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("edb wait_for_persistence_idle: {e}"));
    serial_mpt_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("serial_mpt wait_for_persistence_idle: {e}"));

    assert_ethrexdb_code_slab_attached(
        "p0c2_opt_indep_B3_pre_shutdown",
        edb_dir.path(),
        &edb_store,
    );

    // Cold reopen on disk, independent cold serial replay in memory. A shutdown leaves the last 128
    // blocks unsealed, so EthrexDB is sealed at the tip for its state to be read from disk.
    let tip = edb_store
        .get_latest_block_number()
        .unwrap_or_else(|e| panic!("edb latest block: {e}"));
    let tip_hash = edb_store
        .get_canonical_block_hash_sync(tip)
        .unwrap_or_else(|e| panic!("edb canonical hash of B{tip}: {e}"))
        .unwrap_or_else(|| panic!("edb missing canonical hash of B{tip}"));
    edb_store
        .checkpoint_inline_merkle_v2_through(tip_hash)
        .unwrap_or_else(|e| panic!("edb checkpoint B{tip}: {e}"));
    edb_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("edb shutdown: {e}"));
    serial_mpt_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("serial_mpt shutdown: {e}"));
    drop(edb_bc);
    drop(serial_mpt_bc);
    drop(edb_store);
    drop(edb_backend);
    drop(serial_mpt_store);

    let (edb_reopen, _edb_reopen_backend) = open_ethrexdb_store(edb_dir.path());
    let mut reference = open_memory_cold_store(serial_mpt_dir.path());
    reference
        .add_initial_state(corpus.genesis.clone())
        .await
        .expect("reference genesis");
    let serial = build_cold_serial_blockchain(reference.clone());
    for block in &corpus.blocks {
        serial
            .add_block(decode_fresh_block(block))
            .expect("cold serial replay");
        apply_fork_choice_with_deep_reorg(
            &serial,
            block.hash(),
            block.header.parent_hash,
            corpus.genesis_hash,
        )
        .await
        .expect("reference fork choice");
    }
    apply_fork_choice_with_deep_reorg(&serial, b3_hash, b3_hash, b3_hash)
        .await
        .expect("reference finality");
    reference
        .wait_for_persistence_idle()
        .await
        .expect("drain reference writes");
    assert_ethrexdb_code_slab_attached("p0c2_opt_indep_B3_reopen", edb_dir.path(), &edb_reopen);
    let edb_post = capture_consensus_digest(
        "edb_reopen_B3",
        &edb_reopen,
        3,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    let serial_mpt_post = capture_consensus_digest(
        "serial_replay_B3",
        &reference,
        3,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    assert_eq!(
        edb_post, serial_mpt_post,
        "post-reopen EthrexDB != in-memory MPT state at B3!"
    );
    assert_eq!(
        Some(&edb_post),
        edb_b3_pre_shutdown.as_ref(),
        "post-reopen EthrexDB diverged from pre-shutdown B3 digest!"
    );
    assert_eq!(
        Some(&serial_mpt_post),
        serial_mpt_b3_pre_shutdown.as_ref(),
        "replayed in-memory MPT diverged from pre-shutdown B3 digest!"
    );
}

#[derive(Debug, Clone, Copy)]
enum ExpectedInvalidError {
    StateRootMismatch,
    ReceiptsRootMismatch,
    LogsBloomMismatch,
    GasUsedMismatch { expected_minus_actual: i64 },
    GasLimitTooFarFromParent,
    BaseFeePerGasIncorrect,
    ExcessBlobGasIncorrect,
    BlockNumberNotOneGreater,
    TimestampNotGreaterThanParent,
    OmmersHashNotDefault,
    OmmersIsNotEmpty,
    TransactionsRootNotMatch,
    WithdrawalsRootNotMatch,
    BlobGasUsedMismatch,
    RequestsHashMismatch,
    InvalidTxContaining(&'static str),
}

impl ExpectedInvalidError {
    fn assert_matches(self, label: &str, backend: &str, err: &ChainError) {
        assert!(
            err.is_invalid_block(),
            "`{label}` ({backend}): expected consensus invalid-block error (never DB/local/internal failure), got: {err:?}"
        );
        let ok = match (self, err) {
            (
                Self::StateRootMismatch,
                ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch),
            )
            | (
                Self::ReceiptsRootMismatch,
                ChainError::InvalidBlock(InvalidBlockError::ReceiptsRootMismatch),
            )
            | (
                Self::LogsBloomMismatch,
                ChainError::InvalidBlock(InvalidBlockError::LogsBloomMismatch),
            )
            | (
                Self::GasLimitTooFarFromParent,
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::GasLimitTooFarFromParent,
                )),
            )
            | (
                Self::BaseFeePerGasIncorrect,
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::BaseFeePerGasIncorrect,
                )),
            )
            | (
                Self::ExcessBlobGasIncorrect,
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::ExcessBlobGasIncorrect,
                )),
            )
            | (
                Self::BlockNumberNotOneGreater,
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::BlockNumberNotOneGreater,
                )),
            )
            | (
                Self::TimestampNotGreaterThanParent,
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::TimestampNotGreaterThanParent,
                )),
            )
            | (
                Self::OmmersHashNotDefault,
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::OmmersHashNotDefault,
                )),
            )
            | (
                Self::OmmersIsNotEmpty,
                ChainError::InvalidBlock(InvalidBlockError::InvalidBody(
                    InvalidBlockBodyError::OmmersIsNotEmpty,
                )),
            )
            | (
                Self::TransactionsRootNotMatch,
                ChainError::InvalidBlock(InvalidBlockError::InvalidBody(
                    InvalidBlockBodyError::TransactionsRootNotMatch,
                )),
            )
            | (
                Self::WithdrawalsRootNotMatch,
                ChainError::InvalidBlock(InvalidBlockError::InvalidBody(
                    InvalidBlockBodyError::WithdrawalsRootNotMatch,
                )),
            )
            | (
                Self::BlobGasUsedMismatch,
                ChainError::InvalidBlock(InvalidBlockError::BlobGasUsedMismatch),
            )
            | (
                Self::RequestsHashMismatch,
                ChainError::InvalidBlock(InvalidBlockError::RequestsHashMismatch),
            ) => true,
            (
                Self::GasUsedMismatch {
                    expected_minus_actual,
                },
                ChainError::InvalidBlock(InvalidBlockError::GasUsedMismatch(actual, expected)),
            ) => i128::from(*expected) - i128::from(*actual) == i128::from(expected_minus_actual),
            (
                Self::InvalidTxContaining(needle),
                ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(msg)),
            ) => msg.contains(needle),
            _ => false,
        };
        assert!(
            ok,
            "`{label}` ({backend}): expected `{self:?}`, got unexpected error: {err:?}"
        );
    }
}

#[tokio::test]
async fn p0c2_consensus_invalid_block_mutation_matrix_and_recovery() {
    let mut corpus = build_rich_3block_corpus().await;
    // Set block gas_limit to 17,000,000 (just above Osaka EIP-7825 per-tx cap 16,777,216) so
    // we can cleanly isolate BOTH cumulative block `GasAllowanceExceeded` (22a) AND per-tx
    // Osaka `TxMaxGasLimitExceeded` (22b).
    corpus.genesis.gas_limit = 17_000_000;
    let low_bal_acct = TestAccount::from_seed_byte(99);
    // 0.050 ETH balance:
    // - Covers value=0.049 ETH alone, but NOT value (0.049 ETH) + max_fee (0.003 ETH) = 0.052 ETH!
    // - Covers value=0 + max_fee (0.003 ETH), but NOT + blob fee (0.131 ETH)!
    corpus.genesis.alloc.insert(
        low_bal_acct.address,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(50_000_000_000_000_000u64),
            nonce: 0,
        },
    );
    corpus.watched_accounts.push(low_bal_acct.address);
    // Rebuild B1..B3 on the genesis that includes `low_bal_acct` and `gas_limit = 17_000_000`.
    let chain_id = corpus.genesis.config.chain_id;
    let builder_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("builder tempdir: {e}"));
    let mut builder_store = open_memory_cold_store(builder_dir.path());
    builder_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("builder genesis: {e}"));
    let builder_bc = build_cold_serial_blockchain(builder_store.clone());
    let genesis_hash = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing genesis hdr"))
        .hash();

    let mut rebuilt_blocks = Vec::with_capacity(3);
    let mut parent = genesis_hash;
    for orig in &corpus.blocks {
        let args = make_payload_args(
            parent,
            orig.header.timestamp,
            orig.header.coinbase,
            orig.header.prev_randao,
            orig.body.withdrawals.clone(),
            orig.header.parent_beacon_block_root,
        );
        let tpl = create_payload(&args, &builder_store, Bytes::new())
            .unwrap_or_else(|e| panic!("rebuild create_payload: {e}"));
        let blk = builder_bc
            .build_payload_with_transactions(tpl, orig.body.transactions.clone())
            .unwrap_or_else(|e| panic!("rebuild build_payload: {e}"))
            .payload;
        builder_bc
            .add_block(blk.clone())
            .unwrap_or_else(|e| panic!("rebuild add_block: {e}"));
        apply_fork_choice_with_deep_reorg(&builder_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("rebuild FCU: {e}"));
        parent = blk.hash();
        rebuilt_blocks.push(blk);
    }
    let b1 = &rebuilt_blocks[0];
    let b2 = &rebuilt_blocks[1];
    let b3 = &rebuilt_blocks[2];
    assert_eq!(b3.header.withdrawals_root, Some(*EMPTY_TRIE_HASH));
    assert_eq!(b3.body.withdrawals.as_deref(), Some(&[][..]));

    let fabricate_b2_with_txs = |txs: Vec<Transaction>, blob_gas_used: Option<u64>| -> Block {
        let mut body = b2.body.clone();
        body.transactions = txs;
        let mut hdr = b2.header.clone();
        hdr.transactions_root = compute_transactions_root(&body.transactions, &NativeCrypto);
        if let Some(bg) = blob_gas_used {
            hdr.blob_gas_used = Some(bg);
        }
        rebuild_block_with_header(hdr, body)
    };
    let fabricate_b2_with_tx = |tx: Transaction, blob_gas_used: Option<u64>| -> Block {
        fabricate_b2_with_txs(vec![tx], blob_gas_used)
    };

    // Build all 30 distinct consensus-invalid mutations on top of B1 with exact expected errors!
    let mut mutations: Vec<(&'static str, Block, ExpectedInvalidError)> = Vec::with_capacity(30);

    // 1. bad_state_root
    {
        let mut h = b2.header.clone();
        h.state_root.0[0] ^= 0x01;
        mutations.push((
            "01_bad_state_root",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::StateRootMismatch,
        ));
    }
    // 2. bad_receipts_root
    {
        let mut h = b2.header.clone();
        h.receipts_root.0[0] ^= 0x01;
        mutations.push((
            "02_bad_receipts_root",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::ReceiptsRootMismatch,
        ));
    }
    // 3. bad_logs_bloom
    {
        let mut h = b2.header.clone();
        h.logs_bloom.0[0] ^= 0x01;
        mutations.push((
            "03_bad_logs_bloom",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::LogsBloomMismatch,
        ));
    }
    // 4. gas_used_plus_1
    {
        let mut h = b2.header.clone();
        h.gas_used = h.gas_used.saturating_add(1);
        mutations.push((
            "04_gas_used_plus_1",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::GasUsedMismatch {
                expected_minus_actual: 1,
            },
        ));
    }
    // 5. gas_used_minus_1
    {
        let mut h = b2.header.clone();
        h.gas_used = h.gas_used.saturating_sub(1);
        mutations.push((
            "05_gas_used_minus_1",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::GasUsedMismatch {
                expected_minus_actual: -1,
            },
        ));
    }
    // 6. gas_limit_above_parent_delta_bound (`parent.gas_limit + parent.gas_limit / 1024`)
    {
        let mut h = b2.header.clone();
        h.gas_limit = b1.header.gas_limit + (b1.header.gas_limit / 1024);
        mutations.push((
            "06_gas_limit_too_high",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::GasLimitTooFarFromParent,
        ));
    }
    // 7. gas_limit_below_parent_delta_bound (`parent.gas_limit - parent.gas_limit / 1024`)
    {
        let mut h = b2.header.clone();
        h.gas_limit = b1.header.gas_limit - (b1.header.gas_limit / 1024);
        mutations.push((
            "07_gas_limit_too_low",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::GasLimitTooFarFromParent,
        ));
    }
    // 8. base_fee_plus_1
    {
        let mut h = b2.header.clone();
        h.base_fee_per_gas = h.base_fee_per_gas.map(|bf| bf.saturating_add(1));
        mutations.push((
            "08_base_fee_plus_1",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::BaseFeePerGasIncorrect,
        ));
    }
    // 9. base_fee_minus_1
    {
        let mut h = b2.header.clone();
        h.base_fee_per_gas = h.base_fee_per_gas.map(|bf| bf.saturating_sub(1));
        mutations.push((
            "09_base_fee_minus_1",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::BaseFeePerGasIncorrect,
        ));
    }
    // 10. blob_gas_used_mismatch
    {
        let mut h = b2.header.clone();
        h.blob_gas_used = Some(b2.header.blob_gas_used.unwrap_or(0) + BLOB_GAS_PER_BLOB_U64);
        mutations.push((
            "10_blob_gas_used_mismatch",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::BlobGasUsedMismatch,
        ));
    }
    // 11. excess_blob_gas_mismatch
    {
        let mut h = b2.header.clone();
        h.excess_blob_gas = Some(b2.header.excess_blob_gas.unwrap_or(0).saturating_add(1));
        mutations.push((
            "11_excess_blob_gas_mismatch",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::ExcessBlobGasIncorrect,
        ));
    }
    // 12. bad_tx_sig_high_s (EIP-2 malleable signature: s = N - s > N/2, keeping chain_id intact!)
    {
        let mut tx = sign_legacy_tx(
            &corpus.accounts[0],
            chain_id,
            3,
            SWEEP_BENEFICIARY,
            U256::from(1u64),
            30_000,
            100_000_000_000,
        );
        let n = U256::from_big_endian(&SECP256K1_N_BE);
        let eip155_base = U256::from(chain_id * 2 + 35);
        if let Transaction::LegacyTransaction(ref mut inner) = tx {
            inner.s = n - inner.s;
            // Flip parity within `{chain_id*2+35, chain_id*2+36}` so chain_id remains valid!
            inner.v = if inner.v == eip155_base {
                eip155_base + U256::one()
            } else {
                eip155_base
            };
            inner.inner_hash = Default::default();
            inner.sender_cache = Default::default();
        }
        assert_eq!(tx.chain_id(), Some(chain_id));
        mutations.push((
            "12_bad_tx_sig_high_s",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Couldn't recover addresses with error:"),
        ));
    }
    // 13. bad_tx_sig_zero_rs
    {
        let mut tx = corpus.accounts[0].sign_eip1559(
            chain_id,
            3,
            SWEEP_BENEFICIARY,
            U256::from(1u64),
            vec![],
            30_000,
        );
        if let Transaction::EIP1559Transaction(ref mut inner) = tx {
            inner.signature_r = U256::zero();
            inner.signature_s = U256::zero();
            inner.inner_hash = Default::default();
            inner.sender_cache = Default::default();
            inner.cached_canonical = Default::default();
        }
        mutations.push((
            "13_bad_tx_sig_zero_rs",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Couldn't recover addresses with error:"),
        ));
    }
    // 14. bad_tx_sig_invalid_v (v = 29: invalid recovery id, NOT a foreign EIP-155 chain_id!)
    {
        let mut tx = sign_legacy_tx(
            &corpus.accounts[0],
            chain_id,
            3,
            SWEEP_BENEFICIARY,
            U256::from(1u64),
            30_000,
            100_000_000_000,
        );
        if let Transaction::LegacyTransaction(ref mut inner) = tx {
            inner.v = U256::from(29u64);
            inner.inner_hash = Default::default();
            inner.sender_cache = Default::default();
        }
        assert_eq!(tx.chain_id(), None);
        mutations.push((
            "14_bad_tx_sig_invalid_v",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Couldn't recover addresses with error:"),
        ));
    }
    // 15. nonce_gap_too_high (accounts[0] is at nonce 3 after B1, sends nonce 5)
    {
        let tx = corpus.accounts[0].sign_eip1559(
            chain_id,
            5,
            SWEEP_BENEFICIARY,
            U256::from(1u64),
            vec![],
            30_000,
        );
        mutations.push((
            "15_nonce_gap_too_high",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Nonce mismatch: expected 3, got 5"),
        ));
    }
    // 16. nonce_replay_too_low (accounts[0] replays nonce 2)
    {
        let tx = corpus.accounts[0].sign_eip1559(
            chain_id,
            2,
            SWEEP_BENEFICIARY,
            U256::from(1u64),
            vec![],
            30_000,
        );
        mutations.push((
            "16_nonce_replay_too_low",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Nonce mismatch: expected 3, got 2"),
        ));
    }
    // 17. insufficient_balance_value_plus_max_fee (0.049 ETH value <= 0.050 ETH balance,
    //     but 0.049 ETH + 30k * 100 gwei (0.003 ETH) = 0.052 ETH > 0.050 ETH!)
    {
        let tx = low_bal_acct.sign_eip1559(
            chain_id,
            0,
            SWEEP_BENEFICIARY,
            U256::from(49_000_000_000_000_000u64),
            vec![],
            30_000,
        );
        mutations.push((
            "17_insufficient_balance_value_plus_max_fee",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Insufficient account funds"),
        ));
    }
    // 18. insufficient_balance_blob_fee (low_bal_acct covers value+max_fee (~0.003 ETH) BUT NOT + GAS_PER_BLOB * max_fee_per_blob_gas (~0.131 ETH)!)
    {
        let tx = sign_eip4844_tx(
            &low_bal_acct,
            chain_id,
            0,
            SWEEP_BENEFICIARY,
            U256::zero(),
            vec![],
            30_000,
            100_000_000_000, // 30k * 100 gwei = 0.003 ETH << 0.050 ETH
            2_000_000_000,
            U256::from(1_000_000_000_000u64), // 131072 * 1000 gwei = 0.131 ETH > 0.050 ETH!
            vec![corpus.kzg_versioned_hash],
        );
        mutations.push((
            "18_insufficient_balance_blob_fee",
            fabricate_b2_with_tx(tx, Some(BLOB_GAS_PER_BLOB_U64)),
            ExpectedInvalidError::InvalidTxContaining("Insufficient account funds"),
        ));
    }
    // 19. eip4844_max_fee_per_blob_gas_below_blob_base_fee (max_fee_per_blob_gas = 0 < min blob base fee 1)
    {
        let tx = sign_eip4844_tx(
            &corpus.accounts[1],
            chain_id,
            2,
            SWEEP_BENEFICIARY,
            U256::zero(),
            vec![],
            30_000,
            100_000_000_000,
            2_000_000_000,
            U256::zero(),
            vec![corpus.kzg_versioned_hash],
        );
        mutations.push((
            "19_eip4844_max_fee_per_blob_gas_below_blob_base_fee",
            fabricate_b2_with_tx(tx, Some(BLOB_GAS_PER_BLOB_U64)),
            ExpectedInvalidError::InvalidTxContaining("Insufficient max fee per blob gas"),
        ));
    }
    // 20. eip4844_empty_blob_versioned_hashes
    {
        let tx = sign_eip4844_tx(
            &corpus.accounts[1],
            chain_id,
            2,
            SWEEP_BENEFICIARY,
            U256::zero(),
            vec![],
            30_000,
            100_000_000_000,
            2_000_000_000,
            U256::from(100_000_000_000u64),
            vec![],
        );
        mutations.push((
            "20_eip4844_empty_blob_versioned_hashes",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Type 3 transaction without blobs"),
        ));
    }
    // 21. eip7702_empty_authorization_list
    {
        let tx = sign_eip7702_tx(
            &corpus.accounts[1],
            chain_id,
            2,
            SWEEP_BENEFICIARY,
            U256::zero(),
            vec![],
            50_000,
            vec![],
        );
        mutations.push((
            "21_eip7702_empty_authorization_list",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Empty authorization list"),
        ));
    }
    // 22a. cumulative tx gas exceeds block gas allowance (tx 0 burns ~300k gas; tx 1 uses legal Osaka cap 16,777,216 => ~17.08M > 17M!)
    {
        let burner_tx = corpus.accounts[0].sign_eip1559(
            chain_id,
            3,
            GAS_BURNER_ADDR,
            U256::zero(),
            vec![],
            350_000,
        );
        let overflow_tx = corpus.accounts[1].sign_eip1559(
            chain_id,
            2,
            SWEEP_BENEFICIARY,
            U256::zero(),
            vec![],
            OSAKA_TX_GAS_CAP,
        );
        mutations.push((
            "22a_tx_gas_exceeds_block_gas_allowance",
            fabricate_b2_with_txs(vec![burner_tx, overflow_tx], Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Gas allowance exceeded"),
        ));
    }
    // 22b. Osaka EIP-7825 per-tx gas cap exceeded (`16,777,217 < 17,000,000` block gas limit!)
    {
        let tx = corpus.accounts[0].sign_eip1559(
            chain_id,
            3,
            SWEEP_BENEFICIARY,
            U256::zero(),
            vec![],
            OSAKA_TX_GAS_CAP + 1,
        );
        mutations.push((
            "22b_tx_gas_exceeds_osaka_eip7825_cap",
            fabricate_b2_with_tx(tx, Some(0)),
            ExpectedInvalidError::InvalidTxContaining("Transaction gas limit exceeds maximum"),
        ));
    }
    // 23. invalid_withdrawals_root
    {
        let mut h = b2.header.clone();
        h.withdrawals_root = Some(H256::repeat_byte(0xee));
        mutations.push((
            "23_invalid_withdrawals_root",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::WithdrawalsRootNotMatch,
        ));
    }
    // 24. invalid_requests_hash
    {
        let mut h = b2.header.clone();
        h.requests_hash = Some(H256::repeat_byte(0xdd));
        mutations.push((
            "24_invalid_requests_hash",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::RequestsHashMismatch,
        ));
    }
    // 25. bad_block_number
    {
        let mut h = b2.header.clone();
        h.number = b1.header.number + 2;
        mutations.push((
            "25_bad_block_number",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::BlockNumberNotOneGreater,
        ));
    }
    // 26. bad_timestamp_not_greater_than_parent
    {
        let mut h = b2.header.clone();
        h.timestamp = b1.header.timestamp;
        mutations.push((
            "26_bad_timestamp_eq_parent",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::TimestampNotGreaterThanParent,
        ));
    }
    // 27. invalid_transactions_root (corrupted body commitment in header)
    {
        let mut h = b2.header.clone();
        h.transactions_root.0[0] ^= 0x01;
        mutations.push((
            "27_invalid_transactions_root",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::TransactionsRootNotMatch,
        ));
    }
    // 28. invalid_ommers_hash (corrupted ommers hash in header)
    {
        let mut h = b2.header.clone();
        h.ommers_hash.0[0] ^= 0x01;
        mutations.push((
            "28_invalid_ommers_hash",
            rebuild_block_with_header(h, b2.body.clone()),
            ExpectedInvalidError::OmmersHashNotDefault,
        ));
    }
    // 29. non_empty_ommers_body (valid DEFAULT_OMMERS_HASH header + non-empty body.ommers => InvalidBody::OmmersIsNotEmpty!)
    {
        let mut body = b2.body.clone();
        body.ommers.push(b1.header.clone());
        mutations.push((
            "29_non_empty_ommers_body",
            rebuild_block_with_header(b2.header.clone(), body),
            ExpectedInvalidError::OmmersIsNotEmpty,
        ));
    }
    assert_eq!(mutations.len(), 30);

    // Run ALL 30 mutations against BOTH EthrexDbHybrid (`add_block_pipeline` + FlatStateCache)
    // AND in-memory MPT (`add_block` cold sequential)!
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("inv edb tempdir: {e}"));
    let (mut edb_store, _edb_backend) = open_ethrexdb_store(edb_dir.path());
    edb_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("inv edb genesis: {e}"));
    let edb_bc = build_optimized_blockchain(edb_store.clone());

    let serial_mpt_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("inv serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = open_memory_cold_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("inv serial_mpt genesis: {e}"));
    let serial_mpt_bc = build_cold_serial_blockchain(serial_mpt_store.clone());

    // Advance both stores to valid B1.
    edb_bc
        .add_block_pipeline(decode_fresh_block(b1), None)
        .unwrap_or_else(|e| panic!("inv edb B1: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("inv edb FCU B1: {e}"));
    edb_bc.flat_state_cache().settle();
    serial_mpt_bc
        .add_block(decode_fresh_block(b1))
        .unwrap_or_else(|e| panic!("inv serial_mpt B1: {e}"));
    apply_fork_choice_with_deep_reorg(&serial_mpt_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("inv serial_mpt FCU B1: {e}"));

    let pre_edb = capture_consensus_digest(
        "pre_edb_B1",
        &edb_store,
        1,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    let pre_rocks = capture_consensus_digest(
        "pre_rocks_B1",
        &serial_mpt_store,
        1,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    assert_eq!(pre_edb, pre_rocks);
    assert_eq!(edb_bc.flat_state_cache().tip(), Some(b1.hash()));

    for (name, bad_block, expected) in &mutations {
        let bad_hash = bad_block.hash();
        let edb_res = edb_bc.add_block_pipeline(decode_fresh_block(bad_block), None);
        let serial_mpt_res = serial_mpt_bc.add_block(decode_fresh_block(bad_block));

        let edb_err = edb_res.expect_err(&format!(
            "CONSENSUS BUG: EthrexDB accepted invalid block `{name}`!"
        ));
        let serial_mpt_err = serial_mpt_res.expect_err(&format!(
            "CONSENSUS BUG: in-memory MPT accepted invalid block `{name}`!"
        ));

        expected.assert_matches(name, "ethrexdb", &edb_err);
        expected.assert_matches(name, "memory", &serial_mpt_err);
        assert_eq!(
            edb_err.to_string(),
            serial_mpt_err.to_string(),
            "`{name}`: EthrexDB and in-memory MPT returned different error messages"
        );

        // Zero state / canonical head / body / receipt / FlatStateCache leakage after EVERY mutation!
        edb_bc.flat_state_cache().settle();
        assert_eq!(
            edb_bc.flat_state_cache().tip(),
            Some(b1.hash()),
            "`{name}` corrupted EthrexDB FlatStateCache tip"
        );
        for (store_label, store) in [("ethrexdb", &edb_store), ("memory", &serial_mpt_store)] {
            assert_eq!(
                store
                    .get_latest_block_number()
                    .unwrap_or_else(|e| panic!("{name}/{store_label} latest: {e}")),
                1,
                "`{name}` corrupted `{store_label}` canonical height"
            );
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(1)
                    .unwrap_or_else(|e| panic!("{name}/{store_label} canon[1]: {e}")),
                Some(b1.hash())
            );
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(2)
                    .unwrap_or_else(|e| panic!("{name}/{store_label} canon[2]: {e}")),
                None
            );
            assert_eq!(
                store
                    .get_block_header_by_hash(bad_hash)
                    .unwrap_or_else(|e| panic!("{name}/{store_label} bad hdr: {e}")),
                None,
                "`{name}` leaked rejected header into `{store_label}`"
            );
            assert!(
                !store
                    .has_block_body_sync(bad_hash)
                    .unwrap_or_else(|e| panic!("{name}/{store_label} bad body: {e}")),
                "`{name}` leaked rejected body into `{store_label}`"
            );
            assert!(
                store
                    .get_receipts_for_block(&bad_hash)
                    .await
                    .unwrap_or_else(|e| panic!("{name}/{store_label} bad receipts: {e}"))
                    .is_empty(),
                "`{name}` leaked rejected receipts into `{store_label}`"
            );
        }
    }

    // Separate orphan (`ParentNotFound`) check: missing parent is NOT a consensus invalidity;
    // it queues into `PENDING_BLOCKS` while leaving canonical state & FlatStateCache untouched!
    {
        let mut h = b2.header.clone();
        h.parent_hash.0[0] ^= 0xff;
        let orphan_block = rebuild_block_with_header(h, b2.body.clone());
        let orphan_hash = orphan_block.hash();
        let edb_err = edb_bc
            .add_block_pipeline(decode_fresh_block(&orphan_block), None)
            .expect_err("orphan block must return ParentNotFound on EthrexDB");
        let serial_mpt_err = serial_mpt_bc
            .add_block(decode_fresh_block(&orphan_block))
            .expect_err("orphan block must return ParentNotFound on in-memory MPT");
        assert!(
            matches!(edb_err, ChainError::ParentNotFound) && !edb_err.is_invalid_block(),
            "EthrexDB orphan expected non-invalid ParentNotFound, got: {edb_err:?}"
        );
        assert!(
            matches!(serial_mpt_err, ChainError::ParentNotFound)
                && !serial_mpt_err.is_invalid_block(),
            "in-memory MPT orphan expected non-invalid ParentNotFound, got: {serial_mpt_err:?}"
        );
        assert_eq!(edb_bc.flat_state_cache().tip(), Some(b1.hash()));
        for (store_label, store) in [("ethrexdb", &edb_store), ("memory", &serial_mpt_store)] {
            assert!(
                store
                    .get_pending_block(orphan_hash)
                    .await
                    .unwrap_or_else(|e| panic!("orphan/{store_label} pending: {e}"))
                    .is_some(),
                "orphan block should be queued in pending store on `{store_label}`"
            );
            assert_eq!(
                store
                    .get_block_header_by_hash(orphan_hash)
                    .unwrap_or_else(|e| panic!("orphan/{store_label} hdr: {e}")),
                None
            );
            assert!(
                !store
                    .has_block_body_sync(orphan_hash)
                    .unwrap_or_else(|e| panic!("orphan/{store_label} body: {e}"))
            );
            assert!(
                store
                    .get_receipts_for_block(&orphan_hash)
                    .await
                    .unwrap_or_else(|e| panic!("orphan/{store_label} receipts: {e}"))
                    .is_empty()
            );
        }
    }

    // Verify full B1 state (including `low_bal_acct`) is STILL bit-identical after all 30 rejections + orphan!
    let post_rej_edb = capture_consensus_digest(
        "post_rej_edb_B1",
        &edb_store,
        1,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    let post_rej_rocks = capture_consensus_digest(
        "post_rej_rocks_B1",
        &serial_mpt_store,
        1,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    assert_eq!(post_rej_edb, pre_edb);
    assert_eq!(post_rej_rocks, pre_rocks);

    // Recovery proof step 1: accept valid sibling B2 cleanly on BOTH backends.
    edb_bc
        .add_block_pipeline(decode_fresh_block(b2), None)
        .unwrap_or_else(|e| panic!("recovery EthrexDB B2: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, b2.hash(), b1.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("recovery EthrexDB FCU B2: {e}"));
    edb_bc.flat_state_cache().settle();

    serial_mpt_bc
        .add_block(decode_fresh_block(b2))
        .unwrap_or_else(|e| panic!("recovery in-memory MPT B2: {e}"));
    apply_fork_choice_with_deep_reorg(&serial_mpt_bc, b2.hash(), b1.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("recovery in-memory MPT FCU B2: {e}"));

    let d_edb_b2 = capture_consensus_digest(
        "recovery_edb_B2",
        &edb_store,
        2,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    let d_rocks_b2 = capture_consensus_digest(
        "recovery_rocks_B2",
        &serial_mpt_store,
        2,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    assert_eq!(d_edb_b2, d_rocks_b2);
    assert_eq!(d_edb_b2.state_root, b2.header.state_root);

    // Mutation 31 (direct regression test for `execute_block` body validation fix!):
    // B3 has `withdrawals_root == Some(EMPTY_TRIE_HASH)`, `body.withdrawals = None` MUST be
    // rejected as `InvalidBody(WithdrawalsRootNotMatch)` on BOTH EthrexDB and in-memory MPT on fresh import!
    let normalized_legacy_b3 = {
        let mut missing_wd_b3 = b3.clone();
        missing_wd_b3.body.withdrawals = None;
        let bad_b3_hash = missing_wd_b3.hash();
        let edb_err = edb_bc
            .add_block_pipeline(missing_wd_b3.clone(), None)
            .expect_err("EthrexDB must reject post-Shanghai block with body.withdrawals == None");
        let serial_mpt_err = serial_mpt_bc.add_block(missing_wd_b3.clone()).expect_err(
            "in-memory MPT must reject post-Shanghai block with body.withdrawals == None",
        );
        ExpectedInvalidError::WithdrawalsRootNotMatch.assert_matches(
            "31_missing_withdrawals_body_with_empty_root",
            "ethrexdb",
            &edb_err,
        );
        ExpectedInvalidError::WithdrawalsRootNotMatch.assert_matches(
            "31_missing_withdrawals_body_with_empty_root",
            "memory",
            &serial_mpt_err,
        );
        assert_eq!(
            edb_err.to_string(),
            serial_mpt_err.to_string(),
            "`31_missing_withdrawals_body_with_empty_root`: backend error mismatch"
        );
        edb_bc.flat_state_cache().settle();
        assert_eq!(edb_bc.flat_state_cache().tip(), Some(b2.hash()));
        for (store_label, store) in [("ethrexdb", &edb_store), ("memory", &serial_mpt_store)] {
            assert_eq!(
                store
                    .get_latest_block_number()
                    .unwrap_or_else(|e| panic!("31/{store_label} latest: {e}")),
                2
            );
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(2)
                    .unwrap_or_else(|e| panic!("31/{store_label} canon[2]: {e}")),
                Some(b2.hash())
            );
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(3)
                    .unwrap_or_else(|e| panic!("31/{store_label} canon[3]: {e}")),
                None
            );
            assert_eq!(
                store
                    .get_block_header_by_hash(bad_b3_hash)
                    .unwrap_or_else(|e| panic!("31/{store_label} hdr: {e}")),
                None
            );
            assert!(
                !store
                    .has_block_body_sync(bad_b3_hash)
                    .unwrap_or_else(|e| panic!("31/{store_label} body: {e}"))
            );
            assert!(
                store
                    .get_receipts_for_block(&bad_b3_hash)
                    .await
                    .unwrap_or_else(|e| panic!("31/{store_label} receipts: {e}"))
                    .is_empty()
            );
        }

        // Trusted-history `normalize_legacy_withdrawals` regression check:
        // 1. With a NON-EMPTY/corrupted `withdrawals_root`, `normalize_legacy_withdrawals` MUST
        //    NOT fabricate `Some(vec![])` — validation still rejects it on BOTH backends with
        //    identical error strings and zero state/cache leakage!
        let mut bad_root_none_wd = missing_wd_b3.clone();
        bad_root_none_wd.header.withdrawals_root = Some(H256::repeat_byte(0xaa));
        bad_root_none_wd.header.hash = Default::default();
        let bad_root_hash = bad_root_none_wd.hash();
        normalize_legacy_withdrawals(&bad_root_none_wd.header, &mut bad_root_none_wd.body);
        assert_eq!(bad_root_none_wd.body.withdrawals, None);
        let edb_bad_err = edb_bc
            .add_block_pipeline(bad_root_none_wd.clone(), None)
            .expect_err(
                "EthrexDB must reject non-empty withdrawals_root + None body after normalize",
            );
        let serial_mpt_bad_err = serial_mpt_bc.add_block(bad_root_none_wd).expect_err(
            "in-memory MPT must reject non-empty withdrawals_root + None body after normalize",
        );
        ExpectedInvalidError::WithdrawalsRootNotMatch.assert_matches(
            "31b_normalize_legacy_withdrawals_does_not_mask_bad_root",
            "ethrexdb",
            &edb_bad_err,
        );
        ExpectedInvalidError::WithdrawalsRootNotMatch.assert_matches(
            "31b_normalize_legacy_withdrawals_does_not_mask_bad_root",
            "memory",
            &serial_mpt_bad_err,
        );
        assert_eq!(
            edb_bad_err.to_string(),
            serial_mpt_bad_err.to_string(),
            "`31b_normalize_legacy_withdrawals_does_not_mask_bad_root`: backend error mismatch"
        );
        edb_bc.flat_state_cache().settle();
        assert_eq!(edb_bc.flat_state_cache().tip(), Some(b2.hash()));
        for (store_label, store) in [("ethrexdb", &edb_store), ("memory", &serial_mpt_store)] {
            assert_eq!(
                store
                    .get_latest_block_number()
                    .unwrap_or_else(|e| panic!("31b/{store_label} latest: {e}")),
                2
            );
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(2)
                    .unwrap_or_else(|e| panic!("31b/{store_label} canon[2]: {e}")),
                Some(b2.hash())
            );
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(3)
                    .unwrap_or_else(|e| panic!("31b/{store_label} canon[3]: {e}")),
                None
            );
            assert_eq!(
                store
                    .get_block_header_by_hash(bad_root_hash)
                    .unwrap_or_else(|e| panic!("31b/{store_label} hdr: {e}")),
                None
            );
            assert!(
                !store
                    .has_block_body_sync(bad_root_hash)
                    .unwrap_or_else(|e| panic!("31b/{store_label} body: {e}"))
            );
            assert!(
                store
                    .get_receipts_for_block(&bad_root_hash)
                    .await
                    .unwrap_or_else(|e| panic!("31b/{store_label} receipts: {e}"))
                    .is_empty()
            );
        }
        // Re-verify full B2 state digest on BOTH backends is completely untouched after 31 & 31b!
        let post_31_edb = capture_consensus_digest(
            "post_31_edb_B2",
            &edb_store,
            2,
            &corpus.watched_accounts,
            &corpus.watched_slots,
            &corpus.watched_code_hashes,
        )
        .await;
        let post_31_rocks = capture_consensus_digest(
            "post_31_rocks_B2",
            &serial_mpt_store,
            2,
            &corpus.watched_accounts,
            &corpus.watched_slots,
            &corpus.watched_code_hashes,
        )
        .await;
        assert_eq!(post_31_edb, d_edb_b2);
        assert_eq!(post_31_rocks, d_rocks_b2);

        // 2. With `withdrawals_root == Some(EMPTY_TRIE_HASH)` and `body.withdrawals == None`,
        //    normalizing restores `Some(vec![])` and replays cleanly through `serial_mpt_bc.add_block` below!
        normalize_legacy_withdrawals(&missing_wd_b3.header, &mut missing_wd_b3.body);
        assert_eq!(missing_wd_b3.body.withdrawals.as_deref(), Some(&[][..]));
        missing_wd_b3
    };

    // Recovery proof step 2: accept valid B3 on EthrexDB AND the normalized legacy B3 on in-memory MPT,
    // verifying both execute cleanly and produce bit-identical state digests!
    edb_bc
        .add_block_pipeline(decode_fresh_block(b3), None)
        .unwrap_or_else(|e| panic!("recovery EthrexDB B3: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, b3.hash(), b2.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("recovery EthrexDB FCU B3: {e}"));
    edb_bc.flat_state_cache().settle();

    serial_mpt_bc
        .add_block(decode_fresh_block(&normalized_legacy_b3))
        .unwrap_or_else(|e| panic!("recovery in-memory MPT normalized legacy B3: {e}"));
    apply_fork_choice_with_deep_reorg(&serial_mpt_bc, b3.hash(), b2.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("recovery in-memory MPT FCU B3: {e}"));

    let d_edb_b3 = capture_consensus_digest(
        "recovery_edb_B3",
        &edb_store,
        3,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    let d_rocks_b3 = capture_consensus_digest(
        "recovery_rocks_B3",
        &serial_mpt_store,
        3,
        &corpus.watched_accounts,
        &corpus.watched_slots,
        &corpus.watched_code_hashes,
    )
    .await;
    assert_eq!(d_edb_b3, d_rocks_b3);
    assert_eq!(d_edb_b3.state_root, b3.header.state_root);
}

#[test]
fn p0c2_non_canonical_rlp_and_eip2718_decoder_rejection_matrix() {
    let sender = TestAccount::from_seed_byte(7);
    let valid_tx = sender.sign_eip1559(1, 0, SWEEP_BENEFICIARY, U256::from(1u64), vec![], 30_000);
    let valid_tx_rlp = valid_tx.encode_to_vec();
    let valid_tx_canonical = valid_tx.encode_canonical_to_vec();
    assert_eq!(
        Transaction::decode(&valid_tx_rlp).unwrap_or_else(|e| panic!("valid tx must decode: {e}")),
        valid_tx
    );
    assert_eq!(
        Transaction::decode_canonical(&valid_tx_canonical)
            .unwrap_or_else(|e| panic!("valid canonical tx must decode: {e}")),
        valid_tx
    );

    // 1. Leading zero in RLP scalars (`0x00` instead of `0x80` for 0, and `0x820001` for 1).
    assert!(u64::decode(&[0x00]).is_err(), "RLP u64 must reject 0x00");
    assert!(
        u64::decode(&[0x82, 0x00, 0x01]).is_err(),
        "RLP u64 must reject leading zero 0x820001"
    );
    assert!(U256::decode(&[0x00]).is_err(), "RLP U256 must reject 0x00");
    assert!(
        U256::decode(&[0x82, 0x00, 0x01]).is_err(),
        "RLP U256 must reject leading zero 0x820001"
    );

    // 2. Non-minimal RLP length encodings.
    assert!(
        Bytes::decode(&[0x81, 0x05]).is_err(),
        "non-minimal single-byte string 0x8105 must fail RLP decode"
    );
    assert!(
        Bytes::decode(&[0xb8, 0x01, 0x41]).is_err(),
        "non-minimal long-string prefix 0xb80141 must fail RLP decode"
    );
    assert!(
        Vec::<u8>::decode(&[0xf8, 0x02, 0x01, 0x02]).is_err(),
        "non-minimal long-list prefix 0xf802.. must fail RLP decode"
    );

    // 3. Trailing garbage bytes appended to valid RLP Transaction, BlockHeader, and Block.
    let mut tx_with_trailing = valid_tx_rlp.clone();
    tx_with_trailing.push(0x00);
    assert!(
        Transaction::decode(&tx_with_trailing).is_err(),
        "Transaction::decode must reject trailing bytes"
    );
    let mut tx_canonical_with_trailing = valid_tx_canonical.clone();
    tx_canonical_with_trailing.push(0x00);
    assert!(
        Transaction::decode_canonical(&tx_canonical_with_trailing).is_err(),
        "Transaction::decode_canonical must reject trailing bytes"
    );

    let header = BlockHeader {
        parent_hash: H256::zero(),
        ommers_hash: *EMPTY_KECCAK_HASH,
        coinbase: FEE_RECIPIENT,
        state_root: *EMPTY_TRIE_HASH,
        transactions_root: *EMPTY_TRIE_HASH,
        receipts_root: *EMPTY_TRIE_HASH,
        logs_bloom: Bloom::zero(),
        difficulty: U256::zero(),
        number: 1,
        gas_limit: 30_000_000,
        gas_used: 0,
        timestamp: 1_790_000_000,
        extra_data: Bytes::new(),
        prev_randao: H256::zero(),
        nonce: 0,
        base_fee_per_gas: Some(1_000_000_000),
        withdrawals_root: Some(*EMPTY_TRIE_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(H256::zero()),
        requests_hash: Some(*EMPTY_KECCAK_HASH),
        ..Default::default()
    };
    let valid_header_rlp = header.encode_to_vec();
    assert_eq!(
        BlockHeader::decode(&valid_header_rlp)
            .unwrap_or_else(|e| panic!("valid header must decode: {e}")),
        header
    );
    let mut header_with_trailing = valid_header_rlp.clone();
    header_with_trailing.push(0x80);
    assert!(
        BlockHeader::decode(&header_with_trailing).is_err(),
        "BlockHeader::decode must reject trailing bytes"
    );

    let valid_block = Block::new(
        header,
        BlockBody {
            transactions: vec![valid_tx],
            ommers: vec![],
            withdrawals: Some(vec![]),
        },
    );
    let valid_block_rlp = valid_block.encode_to_vec();
    assert_eq!(
        Block::decode(&valid_block_rlp).unwrap_or_else(|e| panic!("valid block must decode: {e}")),
        valid_block
    );
    let mut block_with_trailing = valid_block_rlp.clone();
    block_with_trailing.push(0x80);
    assert!(
        Block::decode(&block_with_trailing).is_err(),
        "Block::decode must reject trailing bytes"
    );

    // 4. Every prefix truncation of valid tx, canonical tx, header & block RLP must return Err (zero panics!).
    for cut in 0..valid_tx_rlp.len() {
        assert!(
            Transaction::decode(&valid_tx_rlp[..cut]).is_err(),
            "truncated tx prefix len={cut} must fail cleanly"
        );
    }
    for cut in 0..valid_tx_canonical.len() {
        assert!(
            Transaction::decode_canonical(&valid_tx_canonical[..cut]).is_err(),
            "truncated canonical tx prefix len={cut} must fail cleanly"
        );
    }
    for cut in 0..valid_header_rlp.len() {
        assert!(
            BlockHeader::decode(&valid_header_rlp[..cut]).is_err(),
            "truncated header prefix len={cut} must fail cleanly"
        );
    }
    for cut in 0..valid_block_rlp.len() {
        assert!(
            Block::decode(&valid_block_rlp[..cut]).is_err(),
            "truncated block prefix len={cut} must fail cleanly"
        );
    }

    // 5. Unknown EIP-2718 transaction type envelopes (0x05, 0x7f): mutate ONLY the type byte
    //    of an otherwise valid canonical EIP-1559 payload so the payload itself is well-formed!
    for unknown_type in [0x05u8, 0x7fu8] {
        let mut mutated_canonical = valid_tx_canonical.clone();
        mutated_canonical[0] = unknown_type;
        assert!(
            Transaction::decode_canonical(&mutated_canonical).is_err(),
            "Transaction::decode_canonical must reject unknown EIP-2718 type {unknown_type:#x}"
        );
        let mut wrapped_envelope = Vec::new();
        mutated_canonical.as_slice().encode(&mut wrapped_envelope);
        assert!(
            Transaction::decode(&wrapped_envelope).is_err(),
            "Transaction::decode must reject wrapped unknown EIP-2718 type {unknown_type:#x}"
        );
        assert!(
            Transaction::decode(&mutated_canonical).is_err(),
            "Transaction::decode must reject raw unknown EIP-2718 type {unknown_type:#x}"
        );
    }

    // 6. Malformed EIP-4844 (Type 3) and EIP-7702 (Type 4) transactions with `TxKind::Create` (`to = 0x80` empty bytes)!
    let empty_bytes = Bytes::new();
    let empty_access_list: Vec<(Address, Vec<H256>)> = Vec::new();
    let one_blob_hash = vec![H256::repeat_byte(0x01)];
    let empty_auth_list: Vec<u8> = Vec::new();
    let mut bad_4844_payload = Vec::new();
    Encoder::new(&mut bad_4844_payload)
        .encode_field(&1u64) // chain_id
        .encode_field(&0u64) // nonce
        .encode_field(&1_000_000_000u64) // max_priority_fee_per_gas
        .encode_field(&10_000_000_000u64) // max_fee_per_gas
        .encode_field(&30_000u64) // gas
        .encode_field(&empty_bytes) // INVALID: empty `to` (Create)!
        .encode_field(&U256::zero()) // value
        .encode_field(&empty_bytes) // data
        .encode_field(&empty_access_list)
        .encode_field(&U256::from(1u64)) // max_fee_per_blob_gas
        .encode_field(&one_blob_hash)
        .encode_field(&U256::zero())
        .encode_field(&U256::one())
        .encode_field(&U256::one())
        .finish();
    let mut bad_4844_typed = Vec::with_capacity(1 + bad_4844_payload.len());
    bad_4844_typed.push(0x03);
    bad_4844_typed.extend_from_slice(&bad_4844_payload);
    let mut bad_4844_rlp = Vec::new();
    bad_4844_typed.as_slice().encode(&mut bad_4844_rlp);
    assert!(
        Transaction::decode(&bad_4844_rlp).is_err(),
        "EIP-4844 Create tx (empty `to`) must be rejected by RLP decoder"
    );
    assert!(
        EIP4844Transaction::decode(&bad_4844_payload).is_err(),
        "EIP4844Transaction::decode must reject empty `to`"
    );

    let mut bad_7702_payload = Vec::new();
    Encoder::new(&mut bad_7702_payload)
        .encode_field(&1u64) // chain_id
        .encode_field(&0u64) // nonce
        .encode_field(&1_000_000_000u64) // max_priority_fee_per_gas
        .encode_field(&10_000_000_000u64) // max_fee_per_gas
        .encode_field(&30_000u64) // gas_limit
        .encode_field(&empty_bytes) // INVALID: empty `to` (Create)!
        .encode_field(&U256::zero()) // value
        .encode_field(&empty_bytes) // data
        .encode_field(&empty_access_list)
        .encode_field(&empty_auth_list)
        .encode_field(&U256::zero())
        .encode_field(&U256::one())
        .encode_field(&U256::one())
        .finish();
    let mut bad_7702_typed = Vec::with_capacity(1 + bad_7702_payload.len());
    bad_7702_typed.push(0x04);
    bad_7702_typed.extend_from_slice(&bad_7702_payload);
    let mut bad_7702_rlp = Vec::new();
    bad_7702_typed.as_slice().encode(&mut bad_7702_rlp);
    assert!(
        Transaction::decode(&bad_7702_rlp).is_err(),
        "EIP-7702 Create tx (empty `to`) must be rejected by RLP decoder"
    );
    assert!(
        EIP7702Transaction::decode(&bad_7702_payload).is_err(),
        "EIP7702Transaction::decode must reject empty `to`"
    );
}
