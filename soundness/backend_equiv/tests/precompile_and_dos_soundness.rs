#![forbid(unsafe_code)]

//! `P0.C3` + `P1.S3` — Exhaustive Precompile Differential Matrix (All 18 Precompiles vs `revm`),
//! Precompile Call-Mode & EIP-7702 Edge-Case Equivalence, and 36M-Gas Adversarial DoS Regression Suite.
//!
//! 1. **`p0c3_all_18_precompiles_differential_vs_revm_and_cache_parity`**:
//!    - Differentially tests ALL 18 live Ethereum precompiles (`0x01..0x11` + `0x100`) across BOTH
//!      `Fork::Prague` and `Fork::Osaka` against `revm 43.0.3` (`Precompiles::prague()` / `osaka()`),
//!      cold `LEVM` (`cache = None`), and a shared cross-fork `PrecompileCache`:
//!      - `0x01 ecrecover` (valid, high-`s` allowed in `ecrecover`, invalid `v`, `r=0`, `s=0`, `r>=N`, truncated, oversized)
//!      - `0x02 sha256` & `0x03 ripemd160` (incl. `511/512/513` & `4096/4097` `PrecompileCache` eligibility boundaries)
//!      - `0x04 identity` (empty, word boundaries, `4096/4097`)
//!      - `0x05 modexp` (zero lengths, `mod=0/1`, EIP-7883 large operands, EIP-7823 `1024` vs `1025` Prague-vs-Osaka fork split in the SAME `PrecompileCache`, huge `U256::MAX` lengths with clean OOG / zero overflow / zero OOM)
//!      - `0x06 ecAdd`, `0x07 ecMul`, `0x08 ecPairing` (identity, generators, `G1 + (-G1) = O`, pairing `1` & `0`, non-multiple-of-192, invalid curve points, `coord >= p`)
//!      - `0x09 blake2f` (0 rounds, 12 rounds, `u32::MAX` rounds OOG, bad `f=2/0xff`, wrong length `0/212/214`)
//!      - `0x0a kzg_point_evaluation` (valid zero-poly proof exact 64B output + 50,000 gas, `49_999` OOG, flipped `y`, bad version byte, wrong commitment hash, invalid G1, wrong length, `PrecompileCache` hit & OOG parity)
//!      - `0x0b..0x11` ALL 7 EIP-2537 BLS12-381 precompiles (`G1ADD`, `G1MSM`, `G2ADD`, `G2MSM`, `PAIRING_CHECK`, `MAP_FP_TO_G1`, `MAP_FP2_TO_G2`), including `FP2(0, 0)`, exact `p - 1` vs `p` field bounds, non-zero 16B top padding, AND mathematically constructed **on-curve off-subgroup** G1 `(0, 2)` and G2 `(-1, 2 + u)` points proving `G1ADD`/`G2ADD` accept while `G1MSM`/`G2MSM`/`PAIRING_CHECK` reject!
//!      - `0x100 P256VERIFY` (EIP-7951: inactive on Prague L1, active on Osaka L1; valid Wycheproof vector -> 32B `1`, invalid sig / `r=0` / `s=0` / `>= n` / `>= p` / `(0,0)` / truncated / oversized -> empty 0B output without halting)
//!      - Deterministic PRNG (`SplitMix64`) fuzz vectors across all precompiles
//!      - Exact `gas_used` vs `gas_used - 1` OOG boundary on cold LEVM, `revm`, AND warm `PrecompileCache` (proving a cached entry NEVER bypasses an OOG check!).
//!
//! 2. **`p0c3_precompile_call_modes_and_eip7702_edge_cases_vs_revm`**:
//!    - Full-block differential test (`EthrexDbHybrid` v6 + `FlatStateCache` + `PrecompileCache` + Warmer == cold sequential `in-memory MPT` == `revm 43.0.3`) across BOTH `Prague` and `Osaka`:
//!      - `CALL(value=0)`, `CALL(value>0)` to succeeding precompile (balance credited) AND halting precompile (value transfer rolled back!), `STATICCALL`, and `DELEGATECALL` to precompiles.
//!      - EIP-7702 authority edge cases (locking down the `test_set_code_to_non_empty_storage` Prague audit):
//!        - Authority with non-empty storage + `nonce == 1` (`test_set_code_to_non_empty_storage_non_zero_nonce`)
//!        - Non-existent authority (`nonce == 0`, zero balance/code/storage)
//!        - Existing funded EOA authority (`nonce == 0`, non-zero balance)
//!        - Duplicate authority tuples in a single tx (last valid wins + second observes existing authority)
//!        - 2-hop delegation chain (`EOA_A -> EOA_B -> Contract`) proving 1-hop stop!
//!
//! 3. **`p1s3_adversarial_36m_gas_bomb_dos_blocks_bounded_and_equiv`**:
//!    - Executes two valid worst-case `>= 36M`-gas-limit adversarial Osaka blocks (3× 10M–12M gas txs each, within EIP-7825 16,777,216 cap; burning `>= 20M` gas in B1 and `>= 14M` gas in B2) covering:
//!      - Heavy 256-byte succeeding `MODEXP` bomb (32-byte non-zero 65-bit exponent)
//!      - Heavy `BLAKE2F` + `256 KiB` memory-expansion `MCOPY`/`KECCAK256` bomb
//!      - Deep EIP-150 gas-bounded recursive `CALL` stack bomb (`>= 400` nested frames) + heavy `SSTORE` churn/refunds
//!      - 4,000× `LOG4` bloom-saturation bomb (verified via `receipt.logs.len() == 4000`)
//!      - 100-tuple EIP-7702 authorization-list bomb (all 50 authorities verified!)
//!      - 2,400-call `PrecompileCache`-flooding + `>4096 B` oversized-input bomb
//!    - Wrapped in a hard OS watchdog thread (`90s`, plus `timeout --kill-after=10s 180s` in `soundness/Makefile`) to guarantee termination on any hang, and verifies ZERO panics, ZERO stack overflow, and bit-for-bit parity (`state_root`, `verify_inline_merkle_v2`, `receipts_root`, `logs_bloom`, `gas_used`, receipts, independent naive MPT) across `EthrexDbHybrid` v6 and cold sequential `in-memory MPT`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::{Blockchain, BlockchainOptions};
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{
    AccountInfo, Block, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Fork, Genesis,
    GenesisAccount, Receipt, Transaction, TxKind,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, Bloom, H256, U256};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_levm::errors::{ExceptionalHalt, PrecompileError, VMError};
use ethrex_levm::precompiles::{
    BLAKE2F, BLS12_G1ADD, BLS12_G1MSM, BLS12_G2ADD, BLS12_G2MSM, BLS12_MAP_FP_TO_G1,
    BLS12_MAP_FP2_TO_G2, BLS12_PAIRING_CHECK, ECADD, ECMUL, ECPAIRING, ECRECOVER,
    G1_POINT_AT_INFINITY, G2_POINT_AT_INFINITY, IDENTITY, MODEXP, P256VERIFY, POINT_EVALUATION,
    PRECOMPILE_CACHE_MAX_INPUT_BYTES, PrecompileCache, RIPEMD_160, SHA2_256, execute_precompile,
    is_precompile,
};
use ethrex_levm::vm::VMType;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_backend_equiv::{
    assert_ethrexdb_code_slab_attached, sign_eip7702_authorization, sign_eip7702_tx,
};
use ethrex_soundness_parallel_equiv::{
    FEE_RECIPIENT, TestAccount, build_test_genesis, encode_u256,
    independently_reconstruct_state_root,
};
use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
use ethrex_storage::{EngineType, EthrexDbConfig, Store, StoreConfig};
use revm::context::{BlockEnv, CfgEnv, Context, TxEnv};
use revm::context_interface::block::BlobExcessGasAndPrice;
use revm::context_interface::either::Either;
use revm::context_interface::result::{ExecutionResult, HaltReason};
use revm::context_interface::transaction::{
    Authorization as RAuthorization, SignedAuthorization as RSignedAuthorization,
};
use revm::database::CacheDB;
use revm::database_interface::EmptyDB;
use revm::precompile::{
    PrecompileHalt, PrecompileSpecId, PrecompileStatus, Precompiles as RPrecompiles,
};
use revm::primitives::hardfork::SpecId;
use revm::primitives::{
    Address as RAddress, B256 as RB256, Bytes as RBytes, TxKind as RTxKind, U256 as RU256,
};
use revm::state::{AccountInfo as RAccountInfo, Bytecode as RBytecode};
use revm::{ExecuteCommitEvm, MainBuilder, MainContext};
use secp256k1::{Message, SECP256K1};

const VERSIONED_HASH_VERSION_KZG: u8 = 0x01;

/// secp256k1 curve order `N`.
const SECP256K1_N_BE: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];

/// BN254 base field prime `p`.
const BN254_P_BE: [u8; 32] = [
    0x30, 0x64, 0x4e, 0x72, 0xe1, 0x31, 0xa0, 0x29, 0xb8, 0x50, 0x45, 0xb6, 0x81, 0x81, 0x58, 0x5d,
    0x97, 0x81, 0x6a, 0x91, 0x68, 0x71, 0xca, 0x8d, 0x3c, 0x20, 0x8c, 0x16, 0xd8, 0x7c, 0xfd, 0x47,
];

/// BLS12-381 base field prime `p` (48 bytes big-endian).
const BLS12_381_P_BE: [u8; 48] = [
    0x1a, 0x01, 0x11, 0xea, 0x39, 0x7f, 0xe6, 0x9a, 0x4b, 0x1b, 0xa7, 0xb6, 0x43, 0x4b, 0xac, 0xd7,
    0x64, 0x77, 0x4b, 0x84, 0xf3, 0x85, 0x12, 0xbf, 0x67, 0x30, 0xd2, 0xa0, 0xf6, 0xb0, 0xf6, 0x24,
    0x1e, 0xab, 0xff, 0xfe, 0xb1, 0x53, 0xff, 0xff, 0xb9, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xaa, 0xab,
];

/// secp256r1 (P-256) base field prime `p` and subgroup order `n`.
const P256_P_BE: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];
const P256_N_BE: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2, 0xfc, 0x63, 0x25, 0x51,
];

/// EIP-4844 KZG point evaluation expected 64-byte return:
/// `FIELD_ELEMENTS_PER_BLOB (4096) || BLS_MODULUS`.
const KZG_EXPECTED_OUTPUT: [u8; 64] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00,
    0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1, 0xd8, 0x05,
    0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01,
];

/// Contract addresses for Tests 2 & 3.
const CALL_MODES_CONTRACT_ADDR: Address = Address::repeat_byte(0xa1);
const EIP7702_SSTORE_INC_ADDR: Address = Address::repeat_byte(0xa2);
const MODEXP_BOMB_ADDR: Address = Address::repeat_byte(0xb1);
const BLAKE_KECCAK_MEM_BOMB_ADDR: Address = Address::repeat_byte(0xb2);
const DEEP_CALL_SSTORE_BOMB_ADDR: Address = Address::repeat_byte(0xb3);
const LOG4_BLOOM_BOMB_ADDR: Address = Address::repeat_byte(0xb4);
const PRECOMPILE_FLOOD_BOMB_ADDR: Address = Address::repeat_byte(0xb5);

/// Deterministic SplitMix64 PRNG for zero-flakiness precompile fuzzing.
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn fill_bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let w = self.next_u64().to_le_bytes();
            let take = (len - out.len()).min(8);
            out.extend_from_slice(&w[..take]);
        }
        out
    }
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    let clean: Vec<u8> = hex.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    assert_eq!(clean.len() % 2, 0, "hex length must be even");
    let nibble = |b: u8| -> u8 {
        match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            other => panic!("invalid hex byte: {other}"),
        }
    };
    clean
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (nibble(pair[0]) << 4) | nibble(pair[1]))
        .collect()
}

/// Minimal bytecode assembler for deterministic consensus/DoS contracts.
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
        let b = v.to_be_bytes();
        self.code.push(0x62);
        self.code.extend_from_slice(&b[1..4]);
        self
    }
    fn pc(&self) -> usize {
        self.code.len()
    }
    fn finish(self) -> Bytes {
        Bytes::from(self.code)
    }
}

fn pad_bls_fp(val48: &[u8; 48]) -> [u8; 64] {
    let mut out = [0u8; 64];
    out[16..64].copy_from_slice(val48);
    out
}

fn bls_fp_u64(v: u64) -> [u8; 64] {
    let mut out = [0u8; 64];
    out[56..64].copy_from_slice(&v.to_be_bytes());
    out
}

/// Compute `BLS12_381_P - val` for a 64-byte padded `Fp` element (returns 0 if `val == 0`).
fn negate_bls_fp_padded(padded: &[u8]) -> [u8; 64] {
    assert_eq!(padded.len(), 64);
    if padded.iter().all(|&b| b == 0) {
        return [0u8; 64];
    }
    let mut out = [0u8; 64];
    let mut borrow: i16 = 0;
    for i in (0..48).rev() {
        let diff = i16::from(BLS12_381_P_BE[i]) - i16::from(padded[16 + i]) - borrow;
        if diff < 0 {
            out[16 + i] = u8::try_from(diff + 256).unwrap_or(0);
            borrow = 1;
        } else {
            out[16 + i] = u8::try_from(diff).unwrap_or(0);
            borrow = 0;
        }
    }
    assert_eq!(borrow, 0, "input Fp element must be < p");
    out
}

fn negate_bls_g1(g1: &[u8]) -> Vec<u8> {
    assert_eq!(g1.len(), 128);
    let mut out = g1.to_vec();
    let neg_y = negate_bls_fp_padded(&g1[64..128]);
    out[64..128].copy_from_slice(&neg_y);
    out
}

fn negate_bls_g2(g2: &[u8]) -> Vec<u8> {
    assert_eq!(g2.len(), 256);
    let mut out = g2.to_vec();
    let neg_y0 = negate_bls_fp_padded(&g2[128..192]);
    let neg_y1 = negate_bls_fp_padded(&g2[192..256]);
    out[128..192].copy_from_slice(&neg_y0);
    out[192..256].copy_from_slice(&neg_y1);
    out
}

fn build_modexp_input(base: &[u8], exp: &[u8], modulus: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(96 + base.len() + exp.len() + modulus.len());
    out.extend_from_slice(&encode_u256(u64::try_from(base.len()).unwrap_or(0)));
    out.extend_from_slice(&encode_u256(u64::try_from(exp.len()).unwrap_or(0)));
    out.extend_from_slice(&encode_u256(u64::try_from(modulus.len()).unwrap_or(0)));
    out.extend_from_slice(base);
    out.extend_from_slice(exp);
    out.extend_from_slice(modulus);
    out
}

fn build_valid_ecrecover_input(signer: &TestAccount, high_s: bool) -> Vec<u8> {
    let hash = keccak(b"ethrex-p0c3-ecrecover-vector").0;
    let msg = Message::from_digest(hash);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &signer.secret_key)
        .serialize_compact();
    let mut v = 27u64 + u64::try_from(i32::from(rec_id)).unwrap_or(0);
    let r = U256::from_big_endian(&sig[..32]);
    let mut s = U256::from_big_endian(&sig[32..]);
    if high_s {
        let n = U256::from_big_endian(&SECP256K1_N_BE);
        s = n - s;
        v = if v == 27 { 28 } else { 27 };
    }
    let r_be = r.to_big_endian();
    let s_be = s.to_big_endian();
    let mut input = Vec::with_capacity(128);
    input.extend_from_slice(&hash);
    input.extend_from_slice(&encode_u256(v));
    input.extend_from_slice(&r_be);
    input.extend_from_slice(&s_be);
    input
}

fn build_valid_kzg_point_eval_input() -> Vec<u8> {
    let mut commitment = [0u8; 48];
    commitment[0] = 0xc0; // BLS12-381 compressed G1 point at infinity (zero polynomial)
    let proof = commitment;
    let mut versioned_hash = NativeCrypto.sha256(&commitment);
    versioned_hash[0] = VERSIONED_HASH_VERSION_KZG;
    let mut input = Vec::with_capacity(192);
    input.extend_from_slice(&versioned_hash);
    input.extend_from_slice(&[0u8; 32]); // z = 0
    input.extend_from_slice(&[0u8; 32]); // y = 0
    input.extend_from_slice(&commitment);
    input.extend_from_slice(&proof);
    input
}

fn build_blake2f_input(rounds: u32, final_flag: u8) -> Vec<u8> {
    let mut input = vec![0u8; 213];
    input[0..4].copy_from_slice(&rounds.to_be_bytes());
    input[68..100].copy_from_slice(b"ethrex-p0c3-blake2f-message-data");
    input[212] = final_flag;
    input
}

fn bn254_g1_gen() -> [u8; 64] {
    let mut p = [0u8; 64];
    p[31] = 1;
    p[63] = 2;
    p
}

fn bn254_g1_neg_gen() -> [u8; 64] {
    let mut p = [0u8; 64];
    p[31] = 1;
    let neg_y = U256::from_big_endian(&BN254_P_BE) - U256::from(2u64);
    p[32..64].copy_from_slice(&neg_y.to_big_endian());
    p
}

fn bn254_g2_gen() -> Vec<u8> {
    hex_to_bytes(
        "198e9393920d483a7260bfb731fb5d25f1aa493335a9e71297e485b7aef312c2\
         1800deef121f1e76426a00665e5c4479674322d4f75edadd46debd5cd992f6ed\
         090689d0585ff075ec9e99ad690c3395bc4b313370b38ef355acdadcd122975b\
         12c85ea5db8c6deb4aab71808dcb408fe3d1e7690c43d37b4ce6cc0166fa7daa",
    )
}

/// Verified Wycheproof ECDSA secp256r1 SHA-256 #1 (`msg_hash || r || s || qx || qy`).
fn valid_p256_wycheproof_input() -> Vec<u8> {
    hex_to_bytes(
        "bb5a52f42f9c9261ed4361f59422a1e30036e7c32b270c8807a419feca605023\
         2ba3a8be6b94d5ec80a6d9d1190a436effe50d85a1eee859b8cc6af9bd5c2e18\
         4cd60b855d442f5b3c7b11eb6c4e0ae7525fe710fab9aa7c77a67f79e6fadd76\
         2927b10512bae3eddcfe467828128bad2903269919f7086069c8c4df6c732838\
         c7787964eaac00e5921fb1498a60f4606766b3d9685001558d1a974e7341513e",
    )
}

fn to_revm_addr(addr: Address) -> RAddress {
    RAddress::from_slice(&addr.0)
}

fn to_revm_u256(val: U256) -> RU256 {
    RU256::from_be_bytes(val.to_big_endian())
}

fn from_revm_u256(val: RU256) -> U256 {
    U256::from_big_endian(&val.to_be_bytes::<32>())
}

/// Run a single `(fork, addr, input)` vector through:
/// 1. Cold `LEVM::execute_precompile` (`cache = None`)
/// 2. `revm 43.0.3` `Precompiles` (mandatory differential oracle for ALL 18 precompiles, including `0x0a KZG` via `blst`!)
/// 3. Shared cross-fork `PrecompileCache` (verify actual cache admission via `get()` + hit parity)
/// 4. Exact `gas_used` vs `gas_used - 1` OOG boundary on ALL THREE: cold LEVM, `revm`, AND warm `PrecompileCache`,
///    asserting exact `PrecompileError::NotEnoughGas` / `PrecompileHalt::OutOfGas` classification!
#[allow(clippy::too_many_arguments)]
fn check_precompile_vector_parity(
    label: &str,
    fork: Fork,
    addr: Address,
    input: &[u8],
    gas_limit: u64,
    shared_cache: &PrecompileCache,
    revm_precompiles: &RPrecompiles,
    stats_succeeded: &mut usize,
    stats_halted: &mut usize,
) -> Option<(Bytes, u64)> {
    // 1. Cold LEVM execution
    let mut levm_gas_rem = gas_limit;
    let levm_res = execute_precompile(
        addr,
        input,
        &mut levm_gas_rem,
        fork,
        None,
        &NativeCrypto,
        None,
    );
    let levm_gas_used = gas_limit.checked_sub(levm_gas_rem).unwrap_or_else(|| {
        panic!(
            "[{fork:?}] `{label}` ({addr:#x}): cold LEVM increased gas_remaining ({levm_gas_rem} > {gas_limit})"
        )
    });

    // Reject internal / non-precompile LEVM errors unconditionally (never mask bugs behind Err(_))!
    // Only MODEXP gas-calculation overflow can legitimately return `ExceptionalHalt::OutOfGas`
    // (which is additionally cross-checked against `revm`'s `PrecompileHalt::OutOfGas` below);
    // every other precompile halt MUST be a typed `ExceptionalHalt::Precompile(_)`.
    if let Err(err) = &levm_res {
        let valid_err = matches!(
            err,
            VMError::ExceptionalHalt(ExceptionalHalt::Precompile(_))
        ) || (addr == MODEXP.address
            && matches!(err, VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas)));
        assert!(
            valid_err,
            "[{fork:?}] `{label}` ({addr:#x}): unexpected non-precompile LEVM error: {err:?}"
        );
    }

    // 2. Compare against revm 43.0.3 (unconditional mandatory oracle for ALL 18 precompiles, including 0x0a KZG!)
    let rp = revm_precompiles
        .get(&to_revm_addr(addr))
        .unwrap_or_else(|| {
            panic!(
                "[{fork:?}] `{label}` ({addr:#x}): revm oracle MUST provide precompile {addr:#x}"
            )
        });
    {
        let revm_out = rp.execute(input, gas_limit, 0).unwrap_or_else(|e| {
            panic!(
                "[{fork:?}] `{label}` ({addr:#x}): revm returned fatal error instead of PrecompileOutput: {e:?}"
            )
        });
        match &levm_res {
            Ok(levm_out) => {
                assert!(
                    revm_out.status.is_success(),
                    "[{fork:?}] `{label}` ({addr:#x}): LEVM succeeded (gas={levm_gas_used}) but revm halted/reverted: {:?}",
                    revm_out.status
                );
                assert_eq!(
                    levm_out.as_ref(),
                    revm_out.bytes.as_ref(),
                    "[{fork:?}] `{label}` ({addr:#x}): output mismatch between LEVM and revm!"
                );
                assert_eq!(
                    levm_gas_used, revm_out.gas_used,
                    "[{fork:?}] `{label}` ({addr:#x}): gas_used mismatch LEVM={levm_gas_used} vs revm={}",
                    revm_out.gas_used
                );
            }
            Err(err) => {
                assert!(
                    revm_out.status.is_halt(),
                    "[{fork:?}] `{label}` ({addr:#x}): LEVM halted ({err:?}) but revm returned {:?}",
                    revm_out.status
                );
                // Enforce bidirectional OOG classification parity (`levm_is_oog == revm_is_oog`) so
                // neither a generic OOG nor a malformed-input error can mask the other!
                // Sole documented exception: pre-Osaka MODEXP length headers exceeding `usize::MAX`
                // (`U256::MAX`), where LEVM returns `PrecompileError::ParsingInputError` and revm
                // returns `PrecompileHalt::OutOfGas` (both are consensus-identical exceptional halts
                // consuming 100% of forwarded gas).
                let levm_is_oog = matches!(
                    err,
                    VMError::ExceptionalHalt(
                        ExceptionalHalt::OutOfGas
                            | ExceptionalHalt::Precompile(PrecompileError::NotEnoughGas)
                    )
                );
                let revm_is_oog = matches!(
                    revm_out.status,
                    PrecompileStatus::Halt(PrecompileHalt::OutOfGas)
                );
                let prague_modexp_usize_overflow = fork < Fork::Osaka
                    && addr == MODEXP.address
                    && matches!(
                        err,
                        VMError::ExceptionalHalt(ExceptionalHalt::Precompile(
                            PrecompileError::ParsingInputError
                        ))
                    )
                    && revm_is_oog;
                assert!(
                    levm_is_oog == revm_is_oog || prague_modexp_usize_overflow,
                    "[{fork:?}] `{label}` ({addr:#x}): OOG classification mismatch LEVM={err:?} vs revm={:?}",
                    revm_out.status
                );
            }
        }
    }

    // 3. Shared PrecompileCache parity (pass 0 populates & verifies exact eligibility/exclusion,
    //    pass 1 verifies warm-hit parity; halted calls MUST return identical error & never cache!)
    let cache_eligible = addr != IDENTITY.address
        && !((addr == SHA2_256.address || addr == RIPEMD_160.address) && input.len() < 512)
        && input.len() <= PRECOMPILE_CACHE_MAX_INPUT_BYTES;
    for pass in 0..2 {
        let mut cached_gas_rem = gas_limit;
        let cached_res = execute_precompile(
            addr,
            input,
            &mut cached_gas_rem,
            fork,
            Some(shared_cache),
            &NativeCrypto,
            None,
        );
        let cached_gas_used = gas_limit.checked_sub(cached_gas_rem).unwrap_or_else(|| {
            panic!(
                "[{fork:?}] `{label}` ({addr:#x}) cache pass {pass}: LEVM increased gas_remaining ({cached_gas_rem} > {gas_limit})"
            )
        });
        match (&levm_res, &cached_res) {
            (Ok(exp_out), Ok(got_out)) => {
                assert_eq!(
                    got_out, exp_out,
                    "[{fork:?}] `{label}` ({addr:#x}) cache pass {pass}: output mismatch vs cold LEVM!"
                );
                assert_eq!(
                    cached_gas_used, levm_gas_used,
                    "[{fork:?}] `{label}` ({addr:#x}) cache pass {pass}: gas_used mismatch {cached_gas_used} vs {levm_gas_used}!"
                );
                if cache_eligible {
                    if pass == 0 {
                        let entry = shared_cache.get(&addr, fork, input).unwrap_or_else(|| {
                            panic!(
                                "[{fork:?}] `{label}` ({addr:#x}): eligible succeeding call was NOT admitted into PrecompileCache!"
                            )
                        });
                        assert_eq!(entry.0, *exp_out);
                        assert_eq!(entry.1, levm_gas_used);
                    }
                } else {
                    assert!(
                        shared_cache.get(&addr, fork, input).is_none(),
                        "[{fork:?}] `{label}` ({addr:#x}) pass {pass}: ineligible call (len={}) MUST NOT be admitted into PrecompileCache!",
                        input.len()
                    );
                }
            }
            (Err(cold_err), Err(cached_err)) => {
                assert_eq!(
                    cached_err, cold_err,
                    "[{fork:?}] `{label}` ({addr:#x}) cache pass {pass}: error classification mismatch cold={cold_err:?} vs cached={cached_err:?}"
                );
                assert!(
                    shared_cache.get(&addr, fork, input).is_none(),
                    "[{fork:?}] `{label}` ({addr:#x}): halted precompile call MUST NOT be admitted into PrecompileCache!"
                );
            }
            _ => panic!(
                "[{fork:?}] `{label}` ({addr:#x}) cache pass {pass}: cold={levm_res:?} vs cached={cached_res:?}"
            ),
        }
    }

    // 4. Exact gas boundary (`gas == gas_used` ALWAYS checked, including zero-cost BLAKE2F!;
    //    `gas == gas_used - 1` checked whenever `gas_used > 0`, asserting exact OOG / NotEnoughGas!)
    match levm_res {
        Ok(out) => {
            *stats_succeeded += 1;
            // Exact gas == gas_used MUST succeed with 0 gas remaining on ALL THREE paths (even gas_used == 0!)
            let mut exact_cold = levm_gas_used;
            let exact_cold_res = execute_precompile(
                addr,
                input,
                &mut exact_cold,
                fork,
                None,
                &NativeCrypto,
                None,
            )
            .unwrap_or_else(|e| {
                panic!(
                    "[{fork:?}] `{label}` ({addr:#x}): exact gas={levm_gas_used} cold failed: {e:?}"
                )
            });
            assert_eq!(exact_cold, 0);
            assert_eq!(exact_cold_res, out);

            let mut exact_cached = levm_gas_used;
            let exact_cached_res = execute_precompile(
                addr,
                input,
                &mut exact_cached,
                fork,
                Some(shared_cache),
                &NativeCrypto,
                None,
            )
            .unwrap_or_else(|e| {
                panic!(
                    "[{fork:?}] `{label}` ({addr:#x}): exact gas={levm_gas_used} cached failed: {e:?}"
                )
            });
            assert_eq!(exact_cached, 0);
            assert_eq!(exact_cached_res, out);
            if !cache_eligible {
                assert!(
                    shared_cache.get(&addr, fork, input).is_none(),
                    "[{fork:?}] `{label}` ({addr:#x}) exact-gas retry: ineligible call (len={}) MUST NOT be admitted into PrecompileCache!",
                    input.len()
                );
            }

            {
                let revm_exact = rp.execute(input, levm_gas_used, 0).unwrap_or_else(|e| {
                    panic!(
                        "[{fork:?}] `{label}` ({addr:#x}): exact gas={levm_gas_used} revm errored: {e:?}"
                    )
                });
                assert!(
                    revm_exact.status.is_success(),
                    "[{fork:?}] `{label}` ({addr:#x}): exact gas={levm_gas_used} revm did not succeed: {:?}",
                    revm_exact.status
                );
                assert_eq!(revm_exact.gas_used, levm_gas_used);
                assert_eq!(revm_exact.bytes.as_ref(), out.as_ref());
            }

            if levm_gas_used > 0 {
                // gas == gas_used - 1 MUST return exact NotEnoughGas / OutOfGas on ALL THREE paths!
                let oog_limit = levm_gas_used - 1;
                let mut oog_cold = oog_limit;
                let oog_cold_err = execute_precompile(
                    addr,
                    input,
                    &mut oog_cold,
                    fork,
                    None,
                    &NativeCrypto,
                    None,
                )
                .expect_err(&format!(
                    "[{fork:?}] `{label}` ({addr:#x}): cold LEVM did not OOG at gas_used-1 ({oog_limit})!"
                ));
                assert!(
                    matches!(
                        oog_cold_err,
                        VMError::ExceptionalHalt(ExceptionalHalt::Precompile(
                            PrecompileError::NotEnoughGas
                        ))
                    ),
                    "[{fork:?}] `{label}` ({addr:#x}): cold LEVM expected NotEnoughGas at {oog_limit}, got {oog_cold_err:?}"
                );
                let mut oog_cached = oog_limit;
                let oog_cached_err = execute_precompile(
                    addr,
                    input,
                    &mut oog_cached,
                    fork,
                    Some(shared_cache),
                    &NativeCrypto,
                    None,
                )
                .expect_err(&format!(
                    "[{fork:?}] `{label}` ({addr:#x}): warm PrecompileCache bypassed OOG at gas_used-1 ({oog_limit})!"
                ));
                assert!(
                    matches!(
                        oog_cached_err,
                        VMError::ExceptionalHalt(ExceptionalHalt::Precompile(
                            PrecompileError::NotEnoughGas
                        ))
                    ),
                    "[{fork:?}] `{label}` ({addr:#x}): cached LEVM expected NotEnoughGas at {oog_limit}, got {oog_cached_err:?}"
                );
                {
                    let revm_oog = rp.execute(input, oog_limit, 0).unwrap_or_else(|e| {
                        panic!(
                            "[{fork:?}] `{label}` ({addr:#x}): revm OOG at {oog_limit} returned fatal error: {e:?}"
                        )
                    });
                    assert!(
                        matches!(
                            revm_oog.status,
                            PrecompileStatus::Halt(PrecompileHalt::OutOfGas)
                        ),
                        "[{fork:?}] `{label}` ({addr:#x}): revm expected Halt(OutOfGas) at {oog_limit}, got {:?}",
                        revm_oog.status
                    );
                }
            }
            Some((out, levm_gas_used))
        }
        Err(_) => {
            *stats_halted += 1;
            None
        }
    }
}

#[test]
fn p0c3_all_18_precompiles_differential_vs_revm_and_cache_parity() {
    let signer = TestAccount::from_seed_byte(11);
    let shared_cache = PrecompileCache::new();
    let revm_prague = RPrecompiles::new(PrecompileSpecId::PRAGUE);
    let revm_osaka = RPrecompiles::new(PrecompileSpecId::OSAKA);

    // 0. Fork activation gate check for Osaka EIP-7951 P256VERIFY (0x100)
    assert!(
        !is_precompile(&P256VERIFY.address, Fork::Prague, VMType::L1),
        "P256VERIFY (0x100) must NOT be active on Prague L1"
    );
    assert!(
        revm_prague.get(&to_revm_addr(P256VERIFY.address)).is_none(),
        "revm Prague must NOT enable P256VERIFY (0x100)"
    );
    assert!(
        is_precompile(&P256VERIFY.address, Fork::Osaka, VMType::L1),
        "P256VERIFY (0x100) MUST be active on Osaka L1"
    );
    assert!(
        revm_osaka.get(&to_revm_addr(P256VERIFY.address)).is_some(),
        "revm Osaka MUST enable P256VERIFY (0x100)"
    );

    // Synthesize valid, non-infinity, prime-order subgroup BLS12-381 G1 & G2 points via MAP_FP_TO_G1 / MAP_FP2_TO_G2
    let mut tmp_gas = 1_000_000u64;
    let bls_g1_gen = execute_precompile(
        BLS12_MAP_FP_TO_G1.address,
        &bls_fp_u64(1),
        &mut tmp_gas,
        Fork::Prague,
        None,
        &NativeCrypto,
        None,
    )
    .unwrap_or_else(|e| panic!("derive valid BLS G1 point: {e:?}"));
    assert_eq!(bls_g1_gen.len(), 128);
    let bls_g1_neg = negate_bls_g1(&bls_g1_gen);

    let mut fp2_1_2 = Vec::with_capacity(128);
    fp2_1_2.extend_from_slice(&bls_fp_u64(1));
    fp2_1_2.extend_from_slice(&bls_fp_u64(2));
    tmp_gas = 1_000_000u64;
    let bls_g2_gen = execute_precompile(
        BLS12_MAP_FP2_TO_G2.address,
        &fp2_1_2,
        &mut tmp_gas,
        Fork::Prague,
        None,
        &NativeCrypto,
        None,
    )
    .unwrap_or_else(|e| panic!("derive valid BLS G2 point: {e:?}"));
    assert_eq!(bls_g2_gen.len(), 256);
    let bls_g2_neg = negate_bls_g2(&bls_g2_gen);

    // Mathematically proven ON-CURVE, OFF-SUBGROUP BLS12-381 G1 3-torsion point: (x=0, y=2) on y^2 = x^3 + 4.
    let mut bls_g1_off_subgroup = Vec::with_capacity(128);
    bls_g1_off_subgroup.extend_from_slice(&bls_fp_u64(0));
    bls_g1_off_subgroup.extend_from_slice(&bls_fp_u64(2));

    // Mathematically proven ON-CURVE, OFF-SUBGROUP BLS12-381 G2 twist point: (x=-1, y=2+u) on y^2 = x^3 + 4(1+u).
    let mut p_minus_1 = BLS12_381_P_BE;
    p_minus_1[47] -= 1;
    let mut bls_g2_off_subgroup = Vec::with_capacity(256);
    bls_g2_off_subgroup.extend_from_slice(&pad_bls_fp(&p_minus_1)); // x_c0 = p - 1
    bls_g2_off_subgroup.extend_from_slice(&bls_fp_u64(0)); // x_c1 = 0
    bls_g2_off_subgroup.extend_from_slice(&bls_fp_u64(2)); // y_c0 = 2
    bls_g2_off_subgroup.extend_from_slice(&bls_fp_u64(1)); // y_c1 = 1

    let mut total_succeeded = 0usize;
    let mut total_halted = 0usize;
    let mut prague_modexp_1025_succeeded = false;
    let mut osaka_modexp_1025_halted = false;
    let mut prague_modexp_gas_for_64b = 0u64;
    let mut osaka_modexp_gas_for_64b = 0u64;

    for (fork, revm_precompiles) in [(Fork::Prague, revm_prague), (Fork::Osaka, revm_osaka)] {
        let mut run =
            |label: &str, addr: Address, input: &[u8], gas: u64| -> Option<(Bytes, u64)> {
                check_precompile_vector_parity(
                    label,
                    fork,
                    addr,
                    input,
                    gas,
                    &shared_cache,
                    revm_precompiles,
                    &mut total_succeeded,
                    &mut total_halted,
                )
            };

        // --- 0x01 ECRECOVER ---
        let ec_valid = build_valid_ecrecover_input(&signer, false);
        let ec_high_s = build_valid_ecrecover_input(&signer, true);
        let ec_valid_res = run("ecrecover_valid", ECRECOVER.address, &ec_valid, 100_000)
            .unwrap_or_else(|| panic!("ecrecover_valid must succeed"));
        assert_eq!(ec_valid_res.0.len(), 32);
        assert_eq!(&ec_valid_res.0[12..32], &signer.address.0);
        // Note: ecrecover precompile allows high-s (0 < s < N) and recovers the same signer!
        let ec_high_s_res = run("ecrecover_high_s", ECRECOVER.address, &ec_high_s, 100_000)
            .unwrap_or_else(|| panic!("ecrecover_high_s must succeed"));
        assert_eq!(ec_high_s_res.0, ec_valid_res.0);
        for bad_v in [0u8, 26, 29, 255] {
            let mut v = ec_valid.clone();
            v[63] = bad_v;
            let res = run("ecrecover_bad_v", ECRECOVER.address, &v, 100_000)
                .unwrap_or_else(|| panic!("ecrecover_bad_v returns empty ok"));
            assert!(res.0.is_empty());
        }
        {
            let mut z = ec_valid.clone();
            z[64..128].fill(0);
            let res = run("ecrecover_zero_rs", ECRECOVER.address, &z, 100_000)
                .unwrap_or_else(|| panic!("ecrecover_zero_rs returns empty ok"));
            assert!(res.0.is_empty());
        }
        {
            let mut ge_n = ec_valid.clone();
            ge_n[64..96].copy_from_slice(&SECP256K1_N_BE);
            let res = run("ecrecover_r_eq_n", ECRECOVER.address, &ge_n, 100_000)
                .unwrap_or_else(|| panic!("ecrecover_r_eq_n returns empty ok"));
            assert!(res.0.is_empty());
        }
        for len in [0usize, 31, 64, 127, 129, 256] {
            let mut buf = vec![0u8; len];
            let copy = len.min(ec_valid.len());
            buf[..copy].copy_from_slice(&ec_valid[..copy]);
            run(
                &format!("ecrecover_len_{len}"),
                ECRECOVER.address,
                &buf,
                100_000,
            );
        }

        // --- 0x02 SHA256, 0x03 RIPEMD160, 0x04 IDENTITY (incl. cache threshold boundaries 511/512/513 & 4096/4097) ---
        for len in [
            0usize,
            1,
            31,
            32,
            33,
            63,
            64,
            65,
            511,
            512,
            513,
            PRECOMPILE_CACHE_MAX_INPUT_BYTES,
            PRECOMPILE_CACHE_MAX_INPUT_BYTES + 1,
        ] {
            let data: Vec<u8> = (0..len)
                .map(|i| u8::try_from(i % 251).unwrap_or(0))
                .collect();
            let sha_res = run(&format!("sha256_{len}"), SHA2_256.address, &data, 100_000)
                .unwrap_or_else(|| panic!("sha256 must succeed"));
            assert_eq!(sha_res.0.len(), 32);
            let rip_res = run(
                &format!("ripemd160_{len}"),
                RIPEMD_160.address,
                &data,
                100_000,
            )
            .unwrap_or_else(|| panic!("ripemd160 must succeed"));
            assert_eq!(rip_res.0.len(), 32);
            assert_eq!(&rip_res.0[..12], &[0u8; 12]);
            let id_res = run(&format!("identity_{len}"), IDENTITY.address, &data, 100_000)
                .unwrap_or_else(|| panic!("identity must succeed"));
            assert_eq!(id_res.0.as_ref(), data.as_slice());
        }

        // --- 0x05 MODEXP (zero lengths, EIP-7883 repricing, EIP-7823 1024 vs 1025, U256::MAX overflow/OOM guard) ---
        for (tag, inp) in [
            ("modexp_empty", vec![]),
            ("modexp_trunc_32", vec![0u8; 32]),
            ("modexp_trunc_95", vec![0u8; 95]),
            ("modexp_zero_all", build_modexp_input(&[], &[], &[])),
            (
                "modexp_zero_base_mod32",
                build_modexp_input(&[], &[], &[0x05; 32]),
            ),
            (
                "modexp_zero_exp",
                build_modexp_input(&[0x03; 32], &[], &[0x07; 32]),
            ),
            (
                "modexp_zero_mod_len",
                build_modexp_input(&[0x03; 32], &[0x05; 32], &[]),
            ),
            ("modexp_mod_zero", build_modexp_input(&[3], &[5], &[0])),
            ("modexp_mod_one", build_modexp_input(&[3], &[5], &[1])),
            (
                "modexp_3_pow_5_mod_13",
                build_modexp_input(&[3], &[5], &[13]),
            ),
            (
                "modexp_64b_eip7883",
                build_modexp_input(&[0xab; 64], &[0x01; 64], &[0xfe; 64]),
            ),
            (
                "modexp_1024b_exact_base",
                build_modexp_input(&[0x02; 1024], &[0x03], &[0x05; 32]),
            ),
            (
                "modexp_1024b_exact_exp",
                build_modexp_input(&[0x02; 32], &[0x01; 1024], &[0x05; 32]),
            ),
            (
                "modexp_1024b_exact_mod",
                build_modexp_input(&[0x02; 32], &[0x03], &[0x05; 1024]),
            ),
        ] {
            let res = run(tag, MODEXP.address, &inp, 5_000_000);
            if tag == "modexp_3_pow_5_mod_13" {
                assert_eq!(
                    res.as_ref().map(|(b, _)| b.as_ref()),
                    Some(&[9u8][..]),
                    "3^5 mod 13 must equal 9"
                );
            }
            if tag == "modexp_1024b_exact_base" || tag == "modexp_1024b_exact_exp" {
                let (out, _) = res.as_ref().unwrap_or_else(|| {
                    panic!("[{fork:?}] exact 1024-byte EIP-7823 boundary `{tag}` must succeed")
                });
                assert_eq!(out.len(), 32);
            }
            if tag == "modexp_1024b_exact_mod" {
                let (out, _) = res.as_ref().unwrap_or_else(|| {
                    panic!("[{fork:?}] exact 1024-byte EIP-7823 boundary `{tag}` must succeed")
                });
                assert_eq!(out.len(), 1024);
            }
            if tag == "modexp_64b_eip7883" {
                let g = res.unwrap_or_else(|| panic!("modexp 64b must succeed")).1;
                if fork == Fork::Prague {
                    prague_modexp_gas_for_64b = g;
                } else {
                    osaka_modexp_gas_for_64b = g;
                }
            }
        }
        // EIP-7823 1025-byte boundary on ALL THREE fields independently (`base`, `exp`, `mod`):
        // MUST succeed on Prague and MUST HALT on Osaka (even in shared PrecompileCache!)
        for (field_tag, inp_1025) in [
            (
                "base",
                build_modexp_input(&[0x02; 1025], &[0x03], &[0x05; 32]),
            ),
            (
                "exp",
                build_modexp_input(&[0x02; 32], &[0x01; 1025], &[0x05; 32]),
            ),
            (
                "mod",
                build_modexp_input(&[0x02; 32], &[0x03], &[0x05; 1025]),
            ),
        ] {
            let res_1025 = run(
                &format!("modexp_1025b_eip7823_over_{field_tag}"),
                MODEXP.address,
                &inp_1025,
                5_000_000,
            );
            if fork == Fork::Prague {
                assert!(
                    res_1025.is_some(),
                    "Prague must accept 1025-byte MODEXP ({field_tag})"
                );
                prague_modexp_1025_succeeded = true;
            } else {
                assert!(
                    res_1025.is_none(),
                    "Osaka EIP-7823 must reject 1025-byte MODEXP ({field_tag})"
                );
                osaka_modexp_1025_halted = true;
            }
        }
        // Huge U256::MAX length headers: ZERO overflow & ZERO OOM!
        // Note EIP-2565 vs EIP-7823 subtle fork difference:
        // - `(base_len=0, exp_len=U256::MAX, mod_len=0)` short-circuits to empty output (200 gas)
        //   on Prague, whereas Osaka EIP-7823 rejects `exp_len > 1024`!
        // - Non-zero `base_len` or `mod_len` with `U256::MAX` MUST halt/OOG on BOTH forks!
        for pos in [0usize, 32, 64] {
            let mut huge = vec![0u8; 96];
            huge[pos..pos + 32].fill(0xff);
            let res = run(
                &format!("modexp_u256_max_field_{pos}"),
                MODEXP.address,
                &huge,
                5_000_000,
            );
            if pos == 32 && fork == Fork::Prague {
                let (out, g) = res.unwrap_or_else(|| {
                    panic!("Prague EIP-2565 (base=0, exp=U256::MAX, mod=0) must short-circuit ok")
                });
                assert!(out.is_empty() && g == 200);
            } else {
                assert!(
                    res.is_none(),
                    "[{fork:?}] MODEXP with U256::MAX length at offset {pos} must halt/OOG cleanly"
                );
            }
        }
        {
            let mut huge_exp_nonzero_mod = vec![0u8; 98];
            huge_exp_nonzero_mod[31] = 1; // base_len = 1
            huge_exp_nonzero_mod[32..64].fill(0xff); // exp_len = U256::MAX
            huge_exp_nonzero_mod[95] = 1; // mod_len = 1
            huge_exp_nonzero_mod[96] = 3;
            huge_exp_nonzero_mod[97] = 5;
            assert!(
                run(
                    "modexp_u256_max_exp_nonzero_base_mod",
                    MODEXP.address,
                    &huge_exp_nonzero_mod,
                    5_000_000
                )
                .is_none(),
                "[{fork:?}] MODEXP with (base=1, exp=U256::MAX, mod=1) must halt/OOG cleanly"
            );
        }

        // --- 0x06 ECADD, 0x07 ECMUL, 0x08 ECPAIRING (BN254) ---
        let g1 = bn254_g1_gen();
        let neg_g1 = bn254_g1_neg_gen();
        let g2 = bn254_g2_gen();
        {
            let mut g1_plus_neg = Vec::with_capacity(128);
            g1_plus_neg.extend_from_slice(&g1);
            g1_plus_neg.extend_from_slice(&neg_g1);
            let res = run("ecadd_g1_plus_neg_g1", ECADD.address, &g1_plus_neg, 100_000)
                .unwrap_or_else(|| panic!("G1 + (-G1) must succeed"));
            assert_eq!(res.0.as_ref(), &[0u8; 64]);

            run("ecadd_zero_zero", ECADD.address, &[0u8; 128], 100_000);
            run("ecadd_trunc_0", ECADD.address, &[], 100_000);
            run("ecadd_trunc_64", ECADD.address, &g1, 100_000);
            run("ecadd_over_192", ECADD.address, &[0u8; 192], 100_000);
            let mut bad_pt = g1_plus_neg.clone();
            bad_pt[63] = 3; // (1, 3) not on BN254 curve
            assert!(run("ecadd_off_curve", ECADD.address, &bad_pt, 100_000).is_none());
            let mut ge_p = vec![0u8; 128];
            ge_p[0..32].copy_from_slice(&BN254_P_BE);
            assert!(run("ecadd_coord_eq_p", ECADD.address, &ge_p, 100_000).is_none());
        }
        {
            let mut mul_0 = Vec::with_capacity(96);
            mul_0.extend_from_slice(&g1);
            mul_0.extend_from_slice(&encode_u256(0));
            let res0 = run("ecmul_g1_times_0", ECMUL.address, &mul_0, 100_000)
                .unwrap_or_else(|| panic!("G1 * 0 must succeed"));
            assert_eq!(res0.0.as_ref(), &[0u8; 64]);

            let mut mul_7 = Vec::with_capacity(96);
            mul_7.extend_from_slice(&g1);
            mul_7.extend_from_slice(&encode_u256(7));
            run("ecmul_g1_times_7", ECMUL.address, &mul_7, 100_000);

            let mut mul_bad = mul_7.clone();
            mul_bad[63] = 3;
            assert!(run("ecmul_off_curve", ECMUL.address, &mul_bad, 100_000).is_none());
            run("ecmul_trunc_0", ECMUL.address, &[], 100_000);
            run("ecmul_trunc_64", ECMUL.address, &g1, 100_000);
        }
        {
            let p_empty = run("ecpairing_empty", ECPAIRING.address, &[], 200_000)
                .unwrap_or_else(|| panic!("empty pairing must succeed"));
            assert_eq!(p_empty.0.as_ref(), &encode_u256(1));

            let mut pair_cancel = Vec::with_capacity(384);
            pair_cancel.extend_from_slice(&g1);
            pair_cancel.extend_from_slice(&g2);
            pair_cancel.extend_from_slice(&neg_g1);
            pair_cancel.extend_from_slice(&g2);
            let p_one = run(
                "ecpairing_cancel_eq_1",
                ECPAIRING.address,
                &pair_cancel,
                500_000,
            )
            .unwrap_or_else(|| panic!("e(G1,G2)*e(-G1,G2) must succeed"));
            assert_eq!(p_one.0.as_ref(), &encode_u256(1));

            let p_zero = run(
                "ecpairing_single_eq_0",
                ECPAIRING.address,
                &pair_cancel[..192],
                500_000,
            )
            .unwrap_or_else(|| panic!("e(G1,G2) must succeed"));
            assert_eq!(p_zero.0.as_ref(), &encode_u256(0));

            for bad_len in [1usize, 191, 193, 383] {
                assert!(
                    run(
                        &format!("ecpairing_bad_len_{bad_len}"),
                        ECPAIRING.address,
                        &vec![0u8; bad_len],
                        500_000
                    )
                    .is_none()
                );
            }
            let mut bad_g2 = pair_cancel[..192].to_vec();
            bad_g2[191] ^= 0x01; // corrupt G2 y_re
            assert!(run("ecpairing_bad_g2", ECPAIRING.address, &bad_g2, 500_000).is_none());
        }

        // --- 0x09 BLAKE2F ---
        for (tag, flag) in [("blake2f_0_rounds_f0", 0u8), ("blake2f_0_rounds_f1", 1u8)] {
            let (out, gas) = run(tag, BLAKE2F.address, &build_blake2f_input(0, flag), 100_000)
                .unwrap_or_else(|| panic!("[{fork:?}] {tag} must succeed"));
            assert_eq!(out.len(), 64, "[{fork:?}] {tag} must output 64 bytes");
            assert_eq!(gas, 0, "[{fork:?}] {tag} must consume exactly 0 gas");
        }
        let b2_12 = run(
            "blake2f_12_rounds",
            BLAKE2F.address,
            &build_blake2f_input(12, 1),
            100_000,
        )
        .unwrap_or_else(|| panic!("blake2f 12 rounds must succeed"));
        assert_eq!(b2_12.0.len(), 64);
        assert_eq!(b2_12.1, 12);
        // u32::MAX rounds MUST OOG cleanly (zero hang!)
        assert!(
            run(
                "blake2f_max_rounds_oog",
                BLAKE2F.address,
                &build_blake2f_input(u32::MAX, 1),
                1_000_000
            )
            .is_none()
        );
        assert!(
            run(
                "blake2f_bad_f_2",
                BLAKE2F.address,
                &build_blake2f_input(12, 2),
                100_000
            )
            .is_none()
        );
        assert!(
            run(
                "blake2f_bad_f_ff",
                BLAKE2F.address,
                &build_blake2f_input(12, 0xff),
                100_000
            )
            .is_none()
        );
        for bad_len in [0usize, 212, 214] {
            assert!(
                run(
                    &format!("blake2f_bad_len_{bad_len}"),
                    BLAKE2F.address,
                    &vec![0u8; bad_len],
                    100_000
                )
                .is_none()
            );
        }

        // --- 0x0a KZG POINT_EVALUATION (exact known-answer + gas + cache + OOG parity) ---
        let kzg_valid = build_valid_kzg_point_eval_input();
        let kzg_ok = run(
            "kzg_valid_zero_poly",
            POINT_EVALUATION.address,
            &kzg_valid,
            200_000,
        )
        .unwrap_or_else(|| panic!("valid KZG proof must succeed"));
        assert_eq!(kzg_ok.0.as_ref(), &KZG_EXPECTED_OUTPUT);
        assert_eq!(kzg_ok.1, 50_000);
        {
            let mut bad_y = kzg_valid.clone();
            bad_y[95] ^= 0x01;
            assert!(run("kzg_bad_y", POINT_EVALUATION.address, &bad_y, 200_000).is_none());
            let mut bad_ver = kzg_valid.clone();
            bad_ver[0] = 0x02;
            assert!(
                run(
                    "kzg_bad_version",
                    POINT_EVALUATION.address,
                    &bad_ver,
                    200_000
                )
                .is_none()
            );
            let mut bad_hash = kzg_valid.clone();
            bad_hash[1] ^= 0xff;
            assert!(run("kzg_bad_hash", POINT_EVALUATION.address, &bad_hash, 200_000).is_none());
            // Malformed G1 commitment WITH matching recomputed versioned_hash (passes hash check,
            // MUST fail G1 point decoding inside KZG verification!)
            let mut bad_g1_commit = kzg_valid.clone();
            bad_g1_commit[96] = 0xff;
            let mut recomputed_vh = NativeCrypto.sha256(&bad_g1_commit[96..144]);
            recomputed_vh[0] = VERSIONED_HASH_VERSION_KZG;
            bad_g1_commit[0..32].copy_from_slice(&recomputed_vh);
            assert!(
                run(
                    "kzg_bad_g1_commitment_with_valid_vh",
                    POINT_EVALUATION.address,
                    &bad_g1_commit,
                    200_000
                )
                .is_none()
            );
            // Independently malformed G1 proof with valid commitment + valid versioned_hash!
            let mut bad_g1_proof = kzg_valid.clone();
            bad_g1_proof[144] = 0xff;
            assert!(
                run(
                    "kzg_bad_g1_proof",
                    POINT_EVALUATION.address,
                    &bad_g1_proof,
                    200_000
                )
                .is_none()
            );
            for bad_len in [0usize, 191, 193] {
                assert!(
                    run(
                        &format!("kzg_bad_len_{bad_len}"),
                        POINT_EVALUATION.address,
                        &vec![0u8; bad_len],
                        200_000
                    )
                    .is_none()
                );
            }
        }

        // --- 0x0b..0x11 ALL 7 EIP-2537 BLS12-381 PRECOMPILES ---
        // 0x0b G1ADD
        {
            let mut add_cancel = Vec::with_capacity(256);
            add_cancel.extend_from_slice(&bls_g1_gen);
            add_cancel.extend_from_slice(&bls_g1_neg);
            let res = run(
                "bls_g1add_cancel",
                BLS12_G1ADD.address,
                &add_cancel,
                100_000,
            )
            .unwrap_or_else(|| panic!("G1 + (-G1) must succeed"));
            assert_eq!(res.0.as_ref(), &G1_POINT_AT_INFINITY);

            run(
                "bls_g1add_inf_inf",
                BLS12_G1ADD.address,
                &[0u8; 256],
                100_000,
            );
            // ON-CURVE, OFF-SUBGROUP (0, 2): EIP-2537 G1ADD MUST ACCEPT (no subgroup check)!
            let mut add_off_sub = Vec::with_capacity(256);
            add_off_sub.extend_from_slice(&bls_g1_off_subgroup);
            add_off_sub.extend_from_slice(&bls_g1_off_subgroup);
            assert!(
                run(
                    "bls_g1add_off_subgroup_allowed",
                    BLS12_G1ADD.address,
                    &add_off_sub,
                    100_000
                )
                .is_some(),
                "EIP-2537 G1ADD must NOT reject on-curve off-subgroup points"
            );
            // Non-zero 16-byte top padding -> MUST HALT!
            let mut bad_pad = vec![0u8; 256];
            bad_pad[15] = 1;
            assert!(run("bls_g1add_bad_pad", BLS12_G1ADD.address, &bad_pad, 100_000).is_none());
            // Coord == p -> MUST HALT!
            let mut ge_p = vec![0u8; 256];
            ge_p[0..64].copy_from_slice(&pad_bls_fp(&BLS12_381_P_BE));
            assert!(run("bls_g1add_coord_eq_p", BLS12_G1ADD.address, &ge_p, 100_000).is_none());
            for bad_len in [0usize, 255, 257] {
                assert!(
                    run(
                        &format!("bls_g1add_len_{bad_len}"),
                        BLS12_G1ADD.address,
                        &vec![0u8; bad_len],
                        100_000
                    )
                    .is_none()
                );
            }
        }
        // 0x0c G1MSM
        {
            let mut msm_2 = Vec::with_capacity(320);
            msm_2.extend_from_slice(&bls_g1_gen);
            msm_2.extend_from_slice(&encode_u256(3));
            msm_2.extend_from_slice(&bls_g1_gen);
            msm_2.extend_from_slice(&encode_u256(4));
            let res_3_4 = run("bls_g1msm_3_plus_4", BLS12_G1MSM.address, &msm_2, 200_000)
                .unwrap_or_else(|| panic!("G1MSM 3+4 must succeed"));

            let mut msm_7 = Vec::with_capacity(160);
            msm_7.extend_from_slice(&bls_g1_gen);
            msm_7.extend_from_slice(&encode_u256(7));
            let res_7 = run("bls_g1msm_7", BLS12_G1MSM.address, &msm_7, 200_000)
                .unwrap_or_else(|| panic!("G1MSM 7 must succeed"));
            assert_eq!(res_3_4.0, res_7.0, "G1MSM linearity: 3*G1 + 4*G1 == 7*G1");

            // ON-CURVE, OFF-SUBGROUP (0, 2): EIP-2537 G1MSM MUST REJECT!
            let mut msm_off_sub = Vec::with_capacity(160);
            msm_off_sub.extend_from_slice(&bls_g1_off_subgroup);
            msm_off_sub.extend_from_slice(&encode_u256(1));
            assert!(
                run(
                    "bls_g1msm_off_subgroup_rejected",
                    BLS12_G1MSM.address,
                    &msm_off_sub,
                    200_000
                )
                .is_none(),
                "EIP-2537 G1MSM MUST reject off-subgroup G1 point (0, 2)"
            );
            for bad_len in [0usize, 159, 161] {
                assert!(
                    run(
                        &format!("bls_g1msm_len_{bad_len}"),
                        BLS12_G1MSM.address,
                        &vec![0u8; bad_len],
                        200_000
                    )
                    .is_none()
                );
            }
        }
        // 0x0d G2ADD
        {
            let mut add_cancel = Vec::with_capacity(512);
            add_cancel.extend_from_slice(&bls_g2_gen);
            add_cancel.extend_from_slice(&bls_g2_neg);
            let res = run(
                "bls_g2add_cancel",
                BLS12_G2ADD.address,
                &add_cancel,
                100_000,
            )
            .unwrap_or_else(|| panic!("G2 + (-G2) must succeed"));
            assert_eq!(res.0.as_ref(), &G2_POINT_AT_INFINITY);

            run(
                "bls_g2add_inf_inf",
                BLS12_G2ADD.address,
                &[0u8; 512],
                100_000,
            );
            // ON-CURVE, OFF-SUBGROUP (-1, 2+u): EIP-2537 G2ADD MUST ACCEPT!
            let mut add_off_sub = Vec::with_capacity(512);
            add_off_sub.extend_from_slice(&bls_g2_off_subgroup);
            add_off_sub.extend_from_slice(&bls_g2_off_subgroup);
            assert!(
                run(
                    "bls_g2add_off_subgroup_allowed",
                    BLS12_G2ADD.address,
                    &add_off_sub,
                    100_000
                )
                .is_some(),
                "EIP-2537 G2ADD must NOT reject on-curve off-subgroup points"
            );
            for bad_len in [0usize, 511, 513] {
                assert!(
                    run(
                        &format!("bls_g2add_len_{bad_len}"),
                        BLS12_G2ADD.address,
                        &vec![0u8; bad_len],
                        100_000
                    )
                    .is_none()
                );
            }
        }
        // 0x0e G2MSM
        {
            let mut msm_2 = Vec::with_capacity(576);
            msm_2.extend_from_slice(&bls_g2_gen);
            msm_2.extend_from_slice(&encode_u256(3));
            msm_2.extend_from_slice(&bls_g2_gen);
            msm_2.extend_from_slice(&encode_u256(4));
            let res_3_4 = run("bls_g2msm_3_plus_4", BLS12_G2MSM.address, &msm_2, 500_000)
                .unwrap_or_else(|| panic!("G2MSM 3+4 must succeed"));

            let mut msm_7 = Vec::with_capacity(288);
            msm_7.extend_from_slice(&bls_g2_gen);
            msm_7.extend_from_slice(&encode_u256(7));
            let res_7 = run("bls_g2msm_7", BLS12_G2MSM.address, &msm_7, 500_000)
                .unwrap_or_else(|| panic!("G2MSM 7 must succeed"));
            assert_eq!(res_3_4.0, res_7.0, "G2MSM linearity: 3*G2 + 4*G2 == 7*G2");

            // ON-CURVE, OFF-SUBGROUP (-1, 2+u): EIP-2537 G2MSM MUST REJECT!
            let mut msm_off_sub = Vec::with_capacity(288);
            msm_off_sub.extend_from_slice(&bls_g2_off_subgroup);
            msm_off_sub.extend_from_slice(&encode_u256(1));
            assert!(
                run(
                    "bls_g2msm_off_subgroup_rejected",
                    BLS12_G2MSM.address,
                    &msm_off_sub,
                    500_000
                )
                .is_none(),
                "EIP-2537 G2MSM MUST reject off-subgroup G2 point (-1, 2+u)"
            );
            for bad_len in [0usize, 287, 289] {
                assert!(
                    run(
                        &format!("bls_g2msm_len_{bad_len}"),
                        BLS12_G2MSM.address,
                        &vec![0u8; bad_len],
                        500_000
                    )
                    .is_none()
                );
            }
        }
        // 0x0f PAIRING_CHECK
        {
            let inf_pair = run(
                "bls_pairing_inf",
                BLS12_PAIRING_CHECK.address,
                &[0u8; 384],
                500_000,
            )
            .unwrap_or_else(|| panic!("e(O, O) must succeed"));
            assert_eq!(inf_pair.0.as_ref(), &encode_u256(1));

            let mut pair_cancel = Vec::with_capacity(768);
            pair_cancel.extend_from_slice(&bls_g1_gen);
            pair_cancel.extend_from_slice(&bls_g2_gen);
            pair_cancel.extend_from_slice(&bls_g1_neg);
            pair_cancel.extend_from_slice(&bls_g2_gen);
            let p_one = run(
                "bls_pairing_cancel_1",
                BLS12_PAIRING_CHECK.address,
                &pair_cancel,
                500_000,
            )
            .unwrap_or_else(|| panic!("BLS pairing cancel must succeed"));
            assert_eq!(p_one.0.as_ref(), &encode_u256(1));

            let p_zero = run(
                "bls_pairing_single_0",
                BLS12_PAIRING_CHECK.address,
                &pair_cancel[..384],
                500_000,
            )
            .unwrap_or_else(|| panic!("BLS single pairing must succeed"));
            assert_eq!(p_zero.0.as_ref(), &encode_u256(0));

            // Off-subgroup G1 or G2 -> MUST HALT!
            let mut bad_g1_pair = Vec::with_capacity(384);
            bad_g1_pair.extend_from_slice(&bls_g1_off_subgroup);
            bad_g1_pair.extend_from_slice(&bls_g2_gen);
            assert!(
                run(
                    "bls_pairing_off_sub_g1",
                    BLS12_PAIRING_CHECK.address,
                    &bad_g1_pair,
                    500_000
                )
                .is_none()
            );
            let mut bad_g2_pair = Vec::with_capacity(384);
            bad_g2_pair.extend_from_slice(&bls_g1_gen);
            bad_g2_pair.extend_from_slice(&bls_g2_off_subgroup);
            assert!(
                run(
                    "bls_pairing_off_sub_g2",
                    BLS12_PAIRING_CHECK.address,
                    &bad_g2_pair,
                    500_000
                )
                .is_none()
            );
            for bad_len in [0usize, 383, 385] {
                assert!(
                    run(
                        &format!("bls_pairing_len_{bad_len}"),
                        BLS12_PAIRING_CHECK.address,
                        &vec![0u8; bad_len],
                        500_000
                    )
                    .is_none()
                );
            }
        }
        // 0x10 MAP_FP_TO_G1 & 0x11 MAP_FP2_TO_G2 (incl. Fp(0), Fp(p-1), Fp(p), Fp2(0,0)!)
        {
            run(
                "bls_map_fp_0",
                BLS12_MAP_FP_TO_G1.address,
                &bls_fp_u64(0),
                100_000,
            )
            .unwrap_or_else(|| panic!("MAP_FP_TO_G1(0) must succeed"));
            run(
                "bls_map_fp_p_minus_1",
                BLS12_MAP_FP_TO_G1.address,
                &pad_bls_fp(&p_minus_1),
                100_000,
            )
            .unwrap_or_else(|| panic!("MAP_FP_TO_G1(p-1) must succeed"));
            assert!(
                run(
                    "bls_map_fp_eq_p",
                    BLS12_MAP_FP_TO_G1.address,
                    &pad_bls_fp(&BLS12_381_P_BE),
                    100_000
                )
                .is_none()
            );
            let mut bad_pad = bls_fp_u64(1);
            bad_pad[0] = 0x80;
            assert!(
                run(
                    "bls_map_fp_bad_pad",
                    BLS12_MAP_FP_TO_G1.address,
                    &bad_pad,
                    100_000
                )
                .is_none()
            );
            for bad_len in [0usize, 63, 65] {
                assert!(
                    run(
                        &format!("bls_map_fp_len_{bad_len}"),
                        BLS12_MAP_FP_TO_G1.address,
                        &vec![0u8; bad_len],
                        100_000
                    )
                    .is_none()
                );
            }

            // Explicitly verifies FP2_ZERO_MAPPED_TO_G2 constant vs revm blst!
            run(
                "bls_map_fp2_zero_zero",
                BLS12_MAP_FP2_TO_G2.address,
                &[0u8; 128],
                200_000,
            )
            .unwrap_or_else(|| panic!("MAP_FP2_TO_G2(0, 0) must succeed and match revm"));
            let mut fp2_p_minus_1 = Vec::with_capacity(128);
            fp2_p_minus_1.extend_from_slice(&pad_bls_fp(&p_minus_1));
            fp2_p_minus_1.extend_from_slice(&pad_bls_fp(&p_minus_1));
            run(
                "bls_map_fp2_p_minus_1",
                BLS12_MAP_FP2_TO_G2.address,
                &fp2_p_minus_1,
                200_000,
            )
            .unwrap_or_else(|| panic!("MAP_FP2_TO_G2(p-1, p-1) must succeed"));
            let mut fp2_eq_p = Vec::with_capacity(128);
            fp2_eq_p.extend_from_slice(&pad_bls_fp(&BLS12_381_P_BE));
            fp2_eq_p.extend_from_slice(&bls_fp_u64(0));
            assert!(
                run(
                    "bls_map_fp2_eq_p",
                    BLS12_MAP_FP2_TO_G2.address,
                    &fp2_eq_p,
                    200_000
                )
                .is_none()
            );
            for bad_len in [0usize, 127, 129] {
                assert!(
                    run(
                        &format!("bls_map_fp2_len_{bad_len}"),
                        BLS12_MAP_FP2_TO_G2.address,
                        &vec![0u8; bad_len],
                        200_000
                    )
                    .is_none()
                );
            }
        }

        // --- 0x100 P256VERIFY (EIP-7951, Osaka+) ---
        if fork >= Fork::Osaka {
            let p256_valid = valid_p256_wycheproof_input();
            let ok_res = run(
                "p256_valid_wycheproof",
                P256VERIFY.address,
                &p256_valid,
                100_000,
            )
            .unwrap_or_else(|| panic!("P256VERIFY valid Wycheproof must succeed"));
            assert_eq!(ok_res.0.as_ref(), &encode_u256(1));
            assert_eq!(ok_res.1, 6900);

            let mut bad_msg = p256_valid.clone();
            bad_msg[0] ^= 0x01;
            let bad_res = run("p256_flipped_msg", P256VERIFY.address, &bad_msg, 100_000)
                .unwrap_or_else(|| panic!("P256VERIFY invalid sig returns empty ok"));
            assert!(bad_res.0.is_empty());

            // Isolated single-field negative vectors (mutating ONLY one field of valid Wycheproof input!)
            for (tag, range, val) in [
                ("p256_zero_r", 32..64, &[0u8; 32][..]),
                ("p256_zero_s", 64..96, &[0u8; 32][..]),
                ("p256_r_eq_n", 32..64, &P256_N_BE[..]),
                ("p256_s_eq_n", 64..96, &P256_N_BE[..]),
                ("p256_qx_eq_p", 96..128, &P256_P_BE[..]),
                ("p256_qy_eq_p", 128..160, &P256_P_BE[..]),
                ("p256_zero_pubkey", 96..160, &[0u8; 64][..]),
            ] {
                let mut mutated = p256_valid.clone();
                mutated[range].copy_from_slice(val);
                assert!(
                    run(tag, P256VERIFY.address, &mutated, 100_000)
                        .unwrap_or_else(|| panic!("{tag} returns empty ok"))
                        .0
                        .is_empty(),
                    "{tag} must return empty output"
                );
            }
            for len in [0usize, 159, 161] {
                let res = run(
                    &format!("p256_len_{len}"),
                    P256VERIFY.address,
                    &vec![0x11u8; len],
                    100_000,
                )
                .unwrap_or_else(|| panic!("P256VERIFY wrong len returns empty ok"));
                assert!(res.0.is_empty());
            }
        }

        // --- Deterministic SplitMix64 fuzz sweep across ALL active precompiles ---
        let mut rng = SplitMix64::new(0x5030_4333_0000_0001 ^ u64::from(fork as u8));
        let mut all_addrs = vec![
            ECRECOVER.address,
            SHA2_256.address,
            RIPEMD_160.address,
            IDENTITY.address,
            MODEXP.address,
            ECADD.address,
            ECMUL.address,
            ECPAIRING.address,
            BLAKE2F.address,
            POINT_EVALUATION.address,
            BLS12_G1ADD.address,
            BLS12_G1MSM.address,
            BLS12_G2ADD.address,
            BLS12_G2MSM.address,
            BLS12_PAIRING_CHECK.address,
            BLS12_MAP_FP_TO_G1.address,
            BLS12_MAP_FP2_TO_G2.address,
        ];
        if fork >= Fork::Osaka {
            all_addrs.push(P256VERIFY.address);
        }
        for addr in all_addrs {
            for round in 0..12 {
                let len = usize::try_from(rng.next_u64() % 420).unwrap_or(0);
                let data = rng.fill_bytes(len);
                run(
                    &format!("fuzz_{addr:#x}_r{round}_len{len}"),
                    addr,
                    &data,
                    250_000,
                );
            }
        }
    }

    // Non-vacuous proof that fork-specific differences ACTUALLY occurred in the same shared PrecompileCache!
    assert!(prague_modexp_1025_succeeded && osaka_modexp_1025_halted);
    assert!(
        osaka_modexp_gas_for_64b > prague_modexp_gas_for_64b,
        "Osaka EIP-7883 64B MODEXP gas ({osaka_modexp_gas_for_64b}) must exceed Prague ({prague_modexp_gas_for_64b})"
    );
    assert!(total_succeeded >= 180 && total_halted >= 180);

    // Bounded PrecompileCache saturation check: set budget to fit EXACTLY 3 SHA256(512B -> 32B)
    // entries; verify first 3 are genuinely admitted (`get() == Some`), entries 3..32 are cleanly
    // rejected by budget (`get() == None`), byte usage stays pinned at `3 * entry_size`, AND all
    // 32 calls still return bit-identical cold output!
    let single_entry_bytes = PrecompileCache::entry_size(512, 32);
    let exact_3_budget = single_entry_bytes * 3;
    let tiny_cache = PrecompileCache::with_max_bytes(exact_3_budget);
    for i in 0u8..32u8 {
        let data = vec![i; 512];
        let mut g_cold = 100_000u64;
        let cold_out = execute_precompile(
            SHA2_256.address,
            &data,
            &mut g_cold,
            Fork::Osaka,
            None,
            &NativeCrypto,
            None,
        )
        .unwrap_or_else(|e| panic!("tiny cache cold sha256: {e:?}"));
        let mut g_tiny = 100_000u64;
        let tiny_out = execute_precompile(
            SHA2_256.address,
            &data,
            &mut g_tiny,
            Fork::Osaka,
            Some(&tiny_cache),
            &NativeCrypto,
            None,
        )
        .unwrap_or_else(|e| panic!("tiny cache sha256: {e:?}"));
        assert_eq!(tiny_out, cold_out);
        assert_eq!(g_tiny, g_cold);
        if i < 3 {
            assert!(
                tiny_cache
                    .get(&SHA2_256.address, Fork::Osaka, &data)
                    .is_some(),
                "entry {i} must be admitted into bounded PrecompileCache"
            );
        } else {
            assert!(
                tiny_cache
                    .get(&SHA2_256.address, Fork::Osaka, &data)
                    .is_none(),
                "entry {i} must be rejected once bounded PrecompileCache reaches capacity"
            );
        }
        assert!(
            tiny_cache.min_entries_bytes() <= exact_3_budget,
            "bounded PrecompileCache exceeded its budget ({exact_3_budget}): {}",
            tiny_cache.min_entries_bytes()
        );
    }
    assert_eq!(
        tiny_cache.min_entries_bytes(),
        exact_3_budget,
        "bounded PrecompileCache must retain exactly 3 admitted entries ({exact_3_budget} bytes)"
    );

    // Cache-consumption witness: insert a synthetic sentinel `(output, gas=777)` for Osaka
    // SHA256(512B), verify `execute_precompile` ACTUALLY consumes the cached entry on Osaka
    // (returning the sentinel output + charging exactly 777 gas), and verify Prague does NOT
    // observe Osaka's sentinel (fork-scoped cache key isolation!).
    let witness_cache = PrecompileCache::new();
    let witness_input = vec![0x42u8; 512];
    let sentinel_out = Bytes::from_static(b"PRECOMPILE_CACHE_HIT_WITNESS_V1!");
    witness_cache.insert(
        SHA2_256.address,
        Fork::Osaka,
        &witness_input,
        &sentinel_out,
        777,
    );
    let mut g_hit = 100_000u64;
    let hit_out = execute_precompile(
        SHA2_256.address,
        &witness_input,
        &mut g_hit,
        Fork::Osaka,
        Some(&witness_cache),
        &NativeCrypto,
        None,
    )
    .unwrap_or_else(|e| panic!("witness cache hit failed: {e:?}"));
    assert_eq!(
        hit_out, sentinel_out,
        "execute_precompile did not consume matching PrecompileCache entry!"
    );
    assert_eq!(100_000 - g_hit, 777);
    let mut g_other_fork = 100_000u64;
    let prague_out = execute_precompile(
        SHA2_256.address,
        &witness_input,
        &mut g_other_fork,
        Fork::Prague,
        Some(&witness_cache),
        &NativeCrypto,
        None,
    )
    .unwrap_or_else(|e| panic!("witness cache cross-fork check failed: {e:?}"));
    assert_ne!(
        prague_out, sentinel_out,
        "Prague must NEVER observe an Osaka-keyed PrecompileCache entry!"
    );
    assert_eq!(prague_out.as_ref(), &NativeCrypto.sha256(&witness_input));
}

// ============================================================================
// TEST 2: Precompile Call Modes (CALL value=0 / value>0 / halt rollback / STATICCALL / DELEGATECALL)
//         + EIP-7702 Authority Edge Cases (Non-empty storage, non-existent, funded, duplicate, 2-hop chain)
//         Full-block differential parity: EthrexDB v6 == Cold Serial in-memory MPT == revm 43.0.3!
// ============================================================================

/// Contract at `CALL_MODES_CONTRACT_ADDR` (funded with 1 ETH in genesis):
/// Executes 5 distinct precompile call modes and records `(success, returndatasize, keccak(returndata))`:
/// - Mode 0: `CALL(value=0)` to `0x02 SHA256("abc")` -> slots 0, 1, 2
/// - Mode 1: `CALL(value=1000)` to `0x02 SHA256("abc")` (succeeds -> credits 1000 wei to 0x02!) -> slots 10, 11, 12
/// - Mode 2: `CALL(value=2000)` to `0x06 ECADD((1,3), (1,2))` (halts -> MUST roll back 2000 wei transfer!) -> slots 20, 21, 22
/// - Mode 3: `STATICCALL` to `0x02 SHA256("abc")` -> slots 30, 31, 32
/// - Mode 4: `DELEGATECALL` to `0x02 SHA256("abc")` -> slots 40, 41, 42
fn call_modes_contract_code() -> Bytes {
    let mut a = Asm::new();
    // Write "abc" into mem[0..3] (0x61626300..00)
    a.push3(0x616263)
        .push1(232)
        .op(0x1b) // SHL(232, 0x616263) -> 0x616263 in top 3 bytes
        .push1(0)
        .op(0x52); // MSTORE(0, ...)
    // Helper macro-like emission for recording (success, rds, keccak(rd)) at (base, base+1, base+2)
    let emit_record = |a: &mut Asm, base: u8| {
        a.push1(base).op(0x55); // SSTORE(base, success)
        a.op(0x3d).push1(base + 1).op(0x55); // SSTORE(base+1, RETURNDATASIZE)
        a.op(0x3d).push1(0).push2(0x100).op(0x3e); // RETURNDATACOPY(0x100, 0, rds)
        a.op(0x3d).push2(0x100).op(0x20).push1(base + 2).op(0x55); // SSTORE(base+2, KECCAK256(0x100, rds))
    };

    // Mode 0: CALL(gas=50_000, to=0x02, value=0, in=0, inLen=3, out=0, outLen=0)
    a.push1(0)
        .push1(0)
        .push1(3)
        .push1(0)
        .push1(0)
        .push1(2)
        .push2(50_000)
        .op(0xf1);
    emit_record(&mut a, 0);

    // Mode 1: CALL(gas=50_000, to=0x02, value=1000, in=0, inLen=3, out=0, outLen=0)
    a.push1(0)
        .push1(0)
        .push1(3)
        .push1(0)
        .push2(1000)
        .push1(2)
        .push2(50_000)
        .op(0xf1);
    emit_record(&mut a, 10);

    // Mode 2: Write invalid BN254 point (1, 3) into mem[0x200..0x240], CALL(value=2000) to 0x06 ECADD -> MUST HALT & rollback 2000 wei!
    a.push1(1).push2(0x200).op(0x52); // x = 1
    a.push1(3).push2(0x220).op(0x52); // y = 3 (not on curve!)
    a.push1(0)
        .push1(0)
        .push1(128)
        .push2(0x200)
        .push2(2000)
        .push1(6)
        .push2(50_000)
        .op(0xf1);
    emit_record(&mut a, 20);

    // Mode 3: STATICCALL(gas=50_000, to=0x02, in=0, inLen=3, out=0, outLen=0)
    a.push1(0)
        .push1(0)
        .push1(3)
        .push1(0)
        .push1(2)
        .push2(50_000)
        .op(0xfa);
    emit_record(&mut a, 30);

    // Mode 4: DELEGATECALL(gas=50_000, to=0x02, in=0, inLen=3, out=0, outLen=0)
    a.push1(0)
        .push1(0)
        .push1(3)
        .push1(0)
        .push1(2)
        .push2(50_000)
        .op(0xf4);
    emit_record(&mut a, 40);

    a.op(0x00); // STOP
    a.finish()
}

/// Contract at `EIP7702_SSTORE_INC_ADDR`: `SSTORE(0, SLOAD(0) + 1); STOP`.
/// Mirrors upstream EEST `test_set_code_to_non_empty_storage_non_zero_nonce`.
fn eip7702_sstore_inc_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(0)
        .op(0x54)
        .push1(1)
        .op(0x01)
        .push1(0)
        .op(0x55)
        .op(0x00);
    a.finish()
}

fn small_store_config() -> StoreConfig {
    StoreConfig {
        history_cache_size: 32 * 1024 * 1024,
        ..Default::default()
    }
}

fn assert_no_external_storage_path_overrides() {
    for var in [
        "ETHREXDB_CODE_SLAB_PATH",
        "ETHREXDB_SFLT_PATH",
        "ETHREXDB_LIDX_PATH",
        "ETHREX_STORAGE_BACKEND",
        "ETHREXDB_TIGHT_STREAM",
    ] {
        assert!(
            std::env::var_os(var).is_none(),
            "external storage/runtime override {var} must be unset for isolated EthrexDB soundness tests"
        );
    }
    if let Ok(raw) = std::env::var("ETHREXDB_CODE_SLAB") {
        let trimmed = raw.trim();
        assert!(
            trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                ),
            "ETHREXDB_CODE_SLAB={raw:?} disables CodeSlab required by this soundness suite"
        );
    }
}

fn open_memory_cold_store(path: &Path) -> Store {
    Store::new_with_config(path, EngineType::InMemory, small_store_config())
        .unwrap_or_else(|e| panic!("open in-memory MPT at {}: {e}", path.display()))
}

fn open_ethrexdb_store(path: &Path) -> (Store, Arc<EthrexDbHybridBackend>) {
    assert_no_external_storage_path_overrides();
    let cfg = EthrexDbConfig {
        code_slab: Some(true),
        ..Default::default()
    };
    let backend = Arc::new(
        EthrexDbHybridBackend::open_with_config(path, 32 * 1024 * 1024, &cfg)
            .unwrap_or_else(|e| panic!("open EthrexDbHybrid at {}: {e}", path.display())),
    );
    let store = Store::from_backend_for_test(backend.clone(), path)
        .unwrap_or_else(|e| panic!("wrap EthrexDbHybrid Store at {}: {e}", path.display()));
    (store, backend)
}

fn build_cold_serial_blockchain(store: Store) -> Blockchain {
    Blockchain::new(
        store,
        BlockchainOptions {
            min_tip_wei: 0,
            mempool_prewarm_enabled: false,
            precompile_cache_enabled: false,
            bal_parallel_exec_enabled: false,
            bal_prefetch_enabled: false,
            ..Default::default()
        },
    )
    .with_flat_state_cache(FlatStateCacheBudget::default())
}

fn build_optimized_blockchain(store: Store) -> Blockchain {
    Blockchain::new(
        store,
        BlockchainOptions {
            min_tip_wei: 0,
            mempool_prewarm_enabled: false,
            precompile_cache_enabled: true,
            bal_parallel_exec_enabled: true,
            bal_prefetch_enabled: true,
            ..Default::default()
        },
    )
    .with_flat_state_cache(FlatStateCacheBudget {
        slot_bytes: 8 * 1024 * 1024,
        account_bytes: 4 * 1024 * 1024,
    })
}

fn decode_fresh_block(block: &Block) -> Block {
    let raw = block.encode_to_vec();
    Block::decode(&raw).unwrap_or_else(|e| panic!("fresh RLP decode: {e}"))
}

fn make_payload_args(
    parent: H256,
    timestamp: u64,
    fee_recipient: Address,
    random: H256,
    beacon_root: Option<H256>,
) -> BuildPayloadArgs {
    BuildPayloadArgs {
        parent,
        timestamp,
        fee_recipient,
        random,
        withdrawals: Some(vec![]),
        beacon_root,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        slot_number: None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RevmTxOutcome {
    Success,
    Revert,
    Halt(HaltReason),
}

impl RevmTxOutcome {
    fn is_success(&self) -> bool {
        matches!(self, Self::Success)
    }
}

/// Execute `block.body.transactions` independently in `revm 43.0.3` over `genesis` state
/// (tx-level differential oracle; full block-level system-calls/withdrawals/requests parity is
/// covered by `revm_multitx_diff.rs`), returning `(per_tx_gas_used, per_tx_outcome, watched_accounts, watched_slots)`.
#[allow(clippy::type_complexity)]
fn execute_single_block_in_revm(
    genesis: &Genesis,
    block: &Block,
    spec_id: SpecId,
    watched_accounts: &[Address],
    watched_slots: &[(Address, H256)],
) -> (
    Vec<(u64, RevmTxOutcome)>,
    BTreeMap<Address, Option<(u64, U256, H256)>>,
    BTreeMap<(Address, H256), U256>,
) {
    let mut cache_db = CacheDB::new(EmptyDB::default());
    for (&addr, acct) in &genesis.alloc {
        let code_hash = keccak(&acct.code);
        let r_addr = to_revm_addr(addr);
        let r_code = if acct.code.is_empty() {
            RBytecode::default()
        } else {
            RBytecode::new_raw(RBytes::copy_from_slice(&acct.code))
        };
        cache_db.insert_account_info(
            r_addr,
            RAccountInfo {
                balance: to_revm_u256(acct.balance),
                nonce: acct.nonce,
                code_hash: RB256::from_slice(&code_hash.0),
                code: Some(r_code),
                account_id: None,
            },
        );
        for (&k, &v) in &acct.storage {
            cache_db
                .insert_account_storage(r_addr, to_revm_u256(k), to_revm_u256(v))
                .unwrap_or_else(|e| panic!("revm insert storage: {e:?}"));
        }
    }

    let mut cfg = CfgEnv::new_with_spec(spec_id);
    cfg.chain_id = genesis.config.chain_id;
    let block_env = BlockEnv {
        number: RU256::from(block.header.number),
        beneficiary: to_revm_addr(block.header.coinbase),
        timestamp: RU256::from(block.header.timestamp),
        gas_limit: block.header.gas_limit,
        basefee: block.header.base_fee_per_gas.unwrap_or(0),
        difficulty: to_revm_u256(block.header.difficulty),
        prevrandao: Some(RB256::from_slice(&block.header.prev_randao.0)),
        blob_excess_gas_and_price: Some(BlobExcessGasAndPrice::new(
            block.header.excess_blob_gas.unwrap_or(0),
            5_007_716,
        )),
        slot_num: 0,
    };
    let mut evm = Context::mainnet()
        .with_db(cache_db)
        .with_cfg(cfg)
        .with_block(block_env)
        .build_mainnet();

    let mut tx_results = Vec::with_capacity(block.body.transactions.len());
    for tx in &block.body.transactions {
        let sender = tx
            .sender(&NativeCrypto)
            .unwrap_or_else(|e| panic!("recover tx sender: {e:?}"));
        let (tx_type, gas_price, max_priority_fee, auth_list) = match tx {
            Transaction::EIP1559Transaction(inner) => (
                2u8,
                u128::try_from(inner.max_fee_per_gas).expect("test fee caps are below 2^128"),
                Some(
                    u128::try_from(inner.max_priority_fee_per_gas)
                        .expect("test fee caps are below 2^128"),
                ),
                Vec::new(),
            ),
            Transaction::EIP7702Transaction(inner) => {
                assert!(
                    inner.access_list.is_empty(),
                    "Test 2 revm adapter expects empty access_list"
                );
                let auths: Vec<Either<RSignedAuthorization, _>> = inner
                    .authorization_list
                    .iter()
                    .map(|a| {
                        let raw_auth = RAuthorization {
                            chain_id: to_revm_u256(a.chain_id),
                            address: to_revm_addr(a.address),
                            nonce: a.nonce,
                        };
                        let y_parity = u8::try_from(a.y_parity).unwrap_or_else(|e| {
                            panic!("authorization y_parity exceeds u8: {} ({e})", a.y_parity)
                        });
                        Either::Left(RSignedAuthorization::new_unchecked(
                            raw_auth,
                            y_parity,
                            to_revm_u256(a.r_signature),
                            to_revm_u256(a.s_signature),
                        ))
                    })
                    .collect();
                (
                    4u8,
                    u128::try_from(inner.max_fee_per_gas).expect("test fee caps are below 2^128"),
                    Some(
                        u128::try_from(inner.max_priority_fee_per_gas)
                            .expect("test fee caps are below 2^128"),
                    ),
                    auths,
                )
            }
            other => panic!("unsupported tx type in Test 2 helper: {other:?}"),
        };
        assert!(
            tx.access_list().is_empty(),
            "Test 2 revm adapter expects empty access_list"
        );
        let kind = match tx.to() {
            TxKind::Call(to) => RTxKind::Call(to_revm_addr(to)),
            TxKind::Create => RTxKind::Create,
        };
        let tx_env = TxEnv {
            tx_type,
            caller: to_revm_addr(sender),
            gas_limit: tx.gas_limit(),
            gas_price,
            kind,
            value: to_revm_u256(tx.value()),
            data: RBytes::copy_from_slice(tx.data()),
            nonce: tx.nonce(),
            chain_id: tx.chain_id(),
            access_list: Default::default(),
            gas_priority_fee: max_priority_fee,
            blob_hashes: Vec::new(),
            max_fee_per_blob_gas: 0,
            authorization_list: auth_list,
        };
        let exec = evm
            .transact_commit(tx_env)
            .unwrap_or_else(|e| panic!("revm transact_commit failed: {e:?}"));
        let gas_used = exec.tx_gas_used();
        let outcome = match exec {
            ExecutionResult::Success { .. } => RevmTxOutcome::Success,
            ExecutionResult::Revert { .. } => RevmTxOutcome::Revert,
            ExecutionResult::Halt { reason, .. } => RevmTxOutcome::Halt(reason),
        };
        tx_results.push((gas_used, outcome));
    }

    let db = &evm.ctx.journaled_state.database;
    let mut accts = BTreeMap::new();
    for &addr in watched_accounts {
        let info = db.cache.accounts.get(&to_revm_addr(addr)).and_then(|a| {
            let empty = a.info.nonce == 0
                && a.info.balance.is_zero()
                && a.info.code_hash == revm::primitives::KECCAK_EMPTY;
            if empty && a.storage.values().all(RU256::is_zero) {
                None
            } else {
                Some((
                    a.info.nonce,
                    from_revm_u256(a.info.balance),
                    H256::from_slice(a.info.code_hash.as_slice()),
                ))
            }
        });
        accts.insert(addr, info);
    }
    let mut slots = BTreeMap::new();
    for &(addr, slot) in watched_slots {
        let val = db
            .cache
            .accounts
            .get(&to_revm_addr(addr))
            .and_then(|a| a.storage.get(&to_revm_u256(U256::from_big_endian(&slot.0))))
            .map(|&v| from_revm_u256(v))
            .unwrap_or_default();
        slots.insert((addr, slot), val);
    }

    (tx_results, accts, slots)
}

#[tokio::test]
async fn p0c3_precompile_call_modes_and_eip7702_edge_cases_vs_revm() {
    let senders: Vec<TestAccount> = (20u8..=26u8).map(TestAccount::from_seed_byte).collect();
    // Dedicated EIP-7702 authority accounts:
    let auth_non_empty_storage = TestAccount::from_seed_byte(30); // nonce=1, balance=0, storage={0: 1}
    let auth_nonexistent = TestAccount::from_seed_byte(31); // NOT in genesis!
    let auth_funded_zero_nonce = TestAccount::from_seed_byte(32); // nonce=0, balance=1000
    let auth_dup = TestAccount::from_seed_byte(33); // NOT in genesis, receives 2 tuples in 1 tx!
    let auth_chain_a = TestAccount::from_seed_byte(34); // A -> B
    let auth_chain_b = TestAccount::from_seed_byte(35); // B -> EIP7702_SSTORE_INC_ADDR

    for (fork_label, osaka_time, spec_id) in [
        ("prague", None, SpecId::PRAGUE),
        ("osaka", Some(0u64), SpecId::OSAKA),
    ] {
        let mut genesis = build_test_genesis("fixtures/genesis/l1.json", &senders);
        genesis.config.osaka_time = osaka_time;
        genesis.config.amsterdam_time = None;
        genesis.gas_limit = 30_000_000;
        let chain_id = genesis.config.chain_id;

        genesis.alloc.insert(
            CALL_MODES_CONTRACT_ADDR,
            GenesisAccount {
                code: call_modes_contract_code(),
                storage: BTreeMap::new(),
                balance: U256::from(1_000_000_000_000_000_000u64), // 1 ETH for value transfers to precompiles!
                nonce: 1,
            },
        );
        genesis.alloc.insert(
            EIP7702_SSTORE_INC_ADDR,
            GenesisAccount {
                code: eip7702_sstore_inc_code(),
                storage: BTreeMap::new(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
        // Upstream `test_set_code_to_non_empty_storage_non_zero_nonce` equivalent:
        let mut non_empty_storage = BTreeMap::new();
        non_empty_storage.insert(U256::zero(), U256::one());
        genesis.alloc.insert(
            auth_non_empty_storage.address,
            GenesisAccount {
                code: Bytes::new(),
                storage: non_empty_storage,
                balance: U256::zero(),
                nonce: 1,
            },
        );
        // Existing funded EOA with nonce == 0:
        genesis.alloc.insert(
            auth_funded_zero_nonce.address,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(1000u64),
                nonce: 0,
            },
        );

        let builder_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let mut builder_store = open_memory_cold_store(builder_dir.path());
        builder_store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("genesis: {e}"));
        let builder_bc = build_cold_serial_blockchain(builder_store.clone());
        let genesis_hash = builder_store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("genesis hdr: {e}"))
            .unwrap_or_else(|| panic!("missing genesis hdr"))
            .hash();

        let txs = vec![
            // Tx 0: Precompile call modes (CALL value=0, CALL value=1000 ok, CALL value=2000 halt rollback, STATICCALL, DELEGATECALL)
            senders[0].sign_eip1559(
                chain_id,
                0,
                CALL_MODES_CONTRACT_ADDR,
                U256::zero(),
                vec![],
                500_000,
            ),
            // Tx 1: EIP-7702 authority with non-empty storage & nonce=1 (`SSTORE(0, 1 + 1 = 2)`)
            sign_eip7702_tx(
                &senders[1],
                chain_id,
                0,
                auth_non_empty_storage.address,
                U256::zero(),
                vec![],
                200_000,
                vec![sign_eip7702_authorization(
                    &auth_non_empty_storage,
                    chain_id,
                    EIP7702_SSTORE_INC_ADDR,
                    1,
                )],
            ),
            // Tx 2: EIP-7702 non-existent authority (`nonce=0`, zero existing-account refund!)
            sign_eip7702_tx(
                &senders[2],
                chain_id,
                0,
                auth_nonexistent.address,
                U256::zero(),
                vec![],
                200_000,
                vec![sign_eip7702_authorization(
                    &auth_nonexistent,
                    chain_id,
                    EIP7702_SSTORE_INC_ADDR,
                    0,
                )],
            ),
            // Tx 3: EIP-7702 funded EOA (`nonce=0`, gets existing-account refund!)
            sign_eip7702_tx(
                &senders[3],
                chain_id,
                0,
                auth_funded_zero_nonce.address,
                U256::zero(),
                vec![],
                200_000,
                vec![sign_eip7702_authorization(
                    &auth_funded_zero_nonce,
                    chain_id,
                    EIP7702_SSTORE_INC_ADDR,
                    0,
                )],
            ),
            // Tx 4: Duplicate authority tuples in 1 tx (tuple 0 sets dummy 0xdead -> exists=true, nonce=1;
            //       tuple 1 with nonce=1 overrides to EIP7702_SSTORE_INC_ADDR and gets existing-account refund!)
            sign_eip7702_tx(
                &senders[4],
                chain_id,
                0,
                auth_dup.address,
                U256::zero(),
                vec![],
                250_000,
                vec![
                    sign_eip7702_authorization(&auth_dup, chain_id, Address::repeat_byte(0xde), 0),
                    sign_eip7702_authorization(&auth_dup, chain_id, EIP7702_SSTORE_INC_ADDR, 1),
                ],
            ),
            // Tx 5: 2-hop EIP-7702 delegation chain: A -> B, B -> EIP7702_SSTORE_INC_ADDR;
            //       calling A MUST stop after 1 hop (does NOT execute EIP7702_SSTORE_INC_ADDR, so A's slot 0 stays 0!).
            sign_eip7702_tx(
                &senders[5],
                chain_id,
                0,
                auth_chain_a.address,
                U256::zero(),
                vec![],
                250_000,
                vec![
                    sign_eip7702_authorization(&auth_chain_b, chain_id, EIP7702_SSTORE_INC_ADDR, 0),
                    sign_eip7702_authorization(&auth_chain_a, chain_id, auth_chain_b.address, 0),
                ],
            ),
        ];

        let args = make_payload_args(
            genesis_hash,
            1_790_000_012,
            FEE_RECIPIENT,
            H256::repeat_byte(0x51),
            Some(H256::repeat_byte(0x52)),
        );
        let tpl = create_payload(&args, &builder_store, Bytes::new())
            .unwrap_or_else(|e| panic!("{fork_label} create_payload: {e}"));
        let block = builder_bc
            .build_payload_with_transactions(tpl, txs)
            .unwrap_or_else(|e| panic!("{fork_label} build_payload: {e}"))
            .payload;

        let watched_accounts = vec![
            CALL_MODES_CONTRACT_ADDR,
            SHA2_256.address,
            ECADD.address,
            auth_non_empty_storage.address,
            auth_nonexistent.address,
            auth_funded_zero_nonce.address,
            auth_dup.address,
            auth_chain_a.address,
            auth_chain_b.address,
            FEE_RECIPIENT,
        ];
        let mut watched_slots = vec![
            (auth_non_empty_storage.address, H256::zero()),
            (auth_nonexistent.address, H256::zero()),
            (auth_funded_zero_nonce.address, H256::zero()),
            (auth_dup.address, H256::zero()),
            (auth_chain_a.address, H256::zero()),
            (auth_chain_b.address, H256::zero()),
        ];
        for base in [0u64, 10, 20, 30, 40] {
            for off in 0u64..=2 {
                watched_slots.push((CALL_MODES_CONTRACT_ADDR, H256::from_low_u64_be(base + off)));
            }
        }

        // Run Path A (EthrexDB v6 optimized), Path B (cold sequential in-memory MPT), and Path C (revm 43.0.3)!
        let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
        let (mut edb_store, _edb_backend) = open_ethrexdb_store(edb_dir.path());
        edb_store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("{fork_label} edb genesis: {e}"));
        let edb_bc = build_optimized_blockchain(edb_store.clone());

        let serial_mpt_dir =
            tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
        let mut serial_mpt_store = open_memory_cold_store(serial_mpt_dir.path());
        serial_mpt_store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("{fork_label} serial_mpt genesis: {e}"));
        let serial_mpt_bc = build_cold_serial_blockchain(serial_mpt_store.clone());

        edb_bc
            .add_block_pipeline(decode_fresh_block(&block), None)
            .unwrap_or_else(|e| panic!("{fork_label} edb add_block_pipeline: {e}"));
        apply_fork_choice_with_deep_reorg(&edb_bc, block.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("{fork_label} edb FCU: {e}"));
        edb_bc.flat_state_cache().settle();
        assert_eq!(edb_bc.flat_state_cache().tip(), Some(block.hash()));
        assert_ethrexdb_code_slab_attached(fork_label, edb_dir.path(), &edb_store);

        serial_mpt_bc
            .add_block(decode_fresh_block(&block))
            .unwrap_or_else(|e| panic!("{fork_label} serial_mpt add_block: {e}"));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, block.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("{fork_label} serial_mpt FCU: {e}"));

        let (revm_tx_res, revm_accts, revm_slots) = execute_single_block_in_revm(
            &genesis,
            &block,
            spec_id,
            &watched_accounts,
            &watched_slots,
        );

        let edb_receipts = edb_store
            .get_receipts_for_block(&block.hash())
            .await
            .unwrap_or_else(|e| panic!("{fork_label} edb receipts: {e}"));
        let serial_mpt_receipts = serial_mpt_store
            .get_receipts_for_block(&block.hash())
            .await
            .unwrap_or_else(|e| panic!("{fork_label} serial_mpt receipts: {e}"));
        assert_eq!(edb_receipts, serial_mpt_receipts);
        assert_eq!(
            edb_receipts.len(),
            6,
            "[{fork_label}] expected all 6 txs included"
        );
        assert_eq!(edb_receipts.len(), revm_tx_res.len());
        // Txs 0..=4 must succeed; Tx 5 calls a 2-hop EIP-7702 chain (A -> B -> C),
        // which per EIP-7702 stops after 1 hop and executes B's `0xef0100...`
        // delegation designator as code, halting on invalid opcode `0xef`!
        for (i, r) in edb_receipts.iter().enumerate() {
            let expected_ok = i != 5;
            assert_eq!(
                r.succeeded, expected_ok,
                "[{fork_label}] tx {i} unexpected receipt status: got {}, expected {expected_ok}",
                r.succeeded
            );
        }

        // Exact per-tx gas_used + status + revm halt-reason parity!
        let mut prev_cum = 0u64;
        for (i, (rcpt, (revm_gas, revm_outcome))) in
            edb_receipts.iter().zip(&revm_tx_res).enumerate()
        {
            let tx_gas = rcpt.cumulative_gas_used - prev_cum;
            prev_cum = rcpt.cumulative_gas_used;
            assert_eq!(
                (tx_gas, rcpt.succeeded),
                (*revm_gas, revm_outcome.is_success()),
                "[{fork_label}] tx {i}: gas/status mismatch LEVM=({tx_gas}, {}) vs revm=({revm_gas}, {revm_outcome:?})",
                rcpt.succeeded
            );
            if i == 5 {
                assert_eq!(
                    *revm_outcome,
                    RevmTxOutcome::Halt(HaltReason::OpcodeNotFound),
                    "[{fork_label}] tx 5 (2-hop EIP-7702 chain) must halt on invalid 0xef opcode, got {revm_outcome:?}"
                );
                assert_eq!(
                    tx_gas,
                    block.body.transactions[5].gas_limit(),
                    "[{fork_label}] tx 5 invalid-opcode halt must consume full gas_limit"
                );
            } else {
                assert_eq!(
                    *revm_outcome,
                    RevmTxOutcome::Success,
                    "[{fork_label}] tx {i} must succeed in revm, got {revm_outcome:?}"
                );
            }
        }

        // Exact watched account & storage parity across EthrexDB == in-memory MPT == revm!
        for &addr in &watched_accounts {
            let edb_acct = edb_store
                .get_account_info(1, addr)
                .await
                .unwrap_or_else(|e| panic!("{fork_label} edb acct {addr:#x}: {e}"));
            let serial_mpt_acct = serial_mpt_store
                .get_account_info(1, addr)
                .await
                .unwrap_or_else(|e| panic!("{fork_label} serial_mpt acct {addr:#x}: {e}"));
            assert_eq!(
                edb_acct, serial_mpt_acct,
                "[{fork_label}] edb != serial_mpt for {addr:#x}"
            );
            let edb_tuple = edb_acct.map(|a: AccountInfo| (a.nonce, a.balance, a.code_hash));
            assert_eq!(
                edb_tuple, revm_accts[&addr],
                "[{fork_label}] LEVM != revm for account {addr:#x}"
            );
        }
        for &(addr, slot) in &watched_slots {
            let edb_v = edb_store
                .get_storage_at(1, addr, slot)
                .unwrap_or_else(|e| panic!("{fork_label} edb slot: {e}"))
                .unwrap_or_default();
            let serial_mpt_v = serial_mpt_store
                .get_storage_at(1, addr, slot)
                .unwrap_or_else(|e| panic!("{fork_label} serial_mpt slot: {e}"))
                .unwrap_or_default();
            assert_eq!(
                edb_v, serial_mpt_v,
                "[{fork_label}] edb != serial_mpt slot ({addr:#x}, {slot:#x})"
            );
            assert_eq!(
                edb_v,
                revm_slots[&(addr, slot)],
                "[{fork_label}] LEVM != revm slot ({addr:#x}, {slot:#x})"
            );
        }

        // Non-vacuous semantic checks:
        // - SHA256 (0x02) received 1000 wei from Mode 1 CALL(value=1000)!
        assert_eq!(
            revm_accts[&SHA2_256.address].map(|(_, b, _)| b),
            Some(U256::from(1000u64)),
            "[{fork_label}] SHA256 precompile must receive 1000 wei on succeeding CALL"
        );
        // - ECADD (0x06) received 0 wei because Mode 2 halted and rolled back value=2000!
        assert_eq!(
            revm_accts[&ECADD.address], None,
            "[{fork_label}] ECADD precompile must NOT keep 2000 wei on halting CALL"
        );
        // - Mode 0, 1, 3, 4 succeeded with exact keccak(sha256("abc")); Mode 2 halted (success=0, keccak(""))!
        let exp_sha_abc_hash = U256::from_big_endian(&keccak(NativeCrypto.sha256(b"abc")).0);
        for base in [0u64, 10, 30, 40] {
            assert_eq!(
                revm_slots[&(CALL_MODES_CONTRACT_ADDR, H256::from_low_u64_be(base))],
                U256::one()
            );
            assert_eq!(
                revm_slots[&(CALL_MODES_CONTRACT_ADDR, H256::from_low_u64_be(base + 2))],
                exp_sha_abc_hash
            );
        }
        assert_eq!(
            revm_slots[&(CALL_MODES_CONTRACT_ADDR, H256::from_low_u64_be(20))],
            U256::zero()
        );
        assert_eq!(
            revm_slots[&(CALL_MODES_CONTRACT_ADDR, H256::from_low_u64_be(22))],
            U256::from_big_endian(&EMPTY_KECCAK_HASH.0)
        );
        // - EIP-7702 non-empty storage authority incremented slot 0 from 1 -> 2!
        assert_eq!(
            revm_slots[&(auth_non_empty_storage.address, H256::zero())],
            U256::from(2u64)
        );
        // - Non-existent, funded-zero-nonce, and duplicate authorities all executed SSTORE(0, 1)!
        assert_eq!(
            revm_slots[&(auth_nonexistent.address, H256::zero())],
            U256::one()
        );
        assert_eq!(
            revm_slots[&(auth_funded_zero_nonce.address, H256::zero())],
            U256::one()
        );
        assert_eq!(revm_slots[&(auth_dup.address, H256::zero())], U256::one());
        // - 2-hop delegation chain A -> B -> Contract: verify BOTH delegations actually succeeded
        //   (nonces == 1 and exact EIP-7702 delegation code hashes), AND calling A stopped at 1 hop
        //   without executing `EIP7702_SSTORE_INC_ADDR` (A's slot 0 stays 0)!
        let delegation_code_hash = |target: Address| -> H256 {
            let mut d = Vec::with_capacity(23);
            d.extend_from_slice(&[0xef, 0x01, 0x00]);
            d.extend_from_slice(&target.0);
            keccak(&d)
        };
        assert_eq!(
            revm_accts[&auth_chain_a.address],
            Some((1, U256::zero(), delegation_code_hash(auth_chain_b.address))),
            "[{fork_label}] auth_chain_a must hold delegation to auth_chain_b with nonce=1"
        );
        assert_eq!(
            revm_accts[&auth_chain_b.address],
            Some((
                1,
                U256::zero(),
                delegation_code_hash(EIP7702_SSTORE_INC_ADDR)
            )),
            "[{fork_label}] auth_chain_b must hold delegation to EIP7702_SSTORE_INC_ADDR with nonce=1"
        );
        assert_eq!(
            revm_slots[&(auth_chain_a.address, H256::zero())],
            U256::zero()
        );

        // Explicit EthrexDB v6 checkpoint + inline-Merkle root verification + independent in-memory MPT MPT reconstruction!
        edb_store
            .checkpoint_inline_merkle_v2_through(block.hash())
            .unwrap_or_else(|e| panic!("{fork_label} edb checkpoint: {e}"));
        assert_eq!(
            edb_store
                .verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("{fork_label} edb verify_inline_merkle_v2: {e}")),
            Some(block.header.state_root),
            "[{fork_label}] EthrexDB v6 inline-Merkle root diverged from block state_root!"
        );
        let (reconstructed, _, _) =
            independently_reconstruct_state_root(&serial_mpt_store, block.header.state_root);
        assert_eq!(reconstructed, block.header.state_root);
    }
}

// ============================================================================
// TEST 3 (`P1.S3`): Adversarial 36M-Gas Bomb / Worst-Case Block Execution DoS Suite
// ============================================================================

/// Heavy `MODEXP` bomb: repeatedly invokes `0x05 MODEXP` on full-width 256-byte base (`base[0]=0xab`)
/// / 32-byte non-zero 65-bit exponent / full-width 256-byte odd modulus (`mod[0]=0x07`, within
/// EIP-7823 1024B cap, genuinely exercising big-int modular exponentiation without leading zeros
/// or zero-exponent short-circuit!) until `GAS <= 600_000`, storing the real count of succeeding
/// MODEXP subcalls at slot 0.
fn modexp_bomb_code() -> Bytes {
    let mut a = Asm::new();
    // Prepare MODEXP input at mem[0..640]:
    //   [0..32)    base_len = 256
    //   [32..64)   exp_len  = 32
    //   [64..96)   mod_len  = 256
    //   [96..352)  base (256B, full-width: byte 0 = 0xab via MSTORE8, byte 255 = 0x05)
    //   [352..384) exp  (32B, non-zero 65-bit value `1<<64 | (counter + 3)` — NEVER zero!)
    //   [384..640) mod  (256B, full-width odd: byte 0 = 0x07 via MSTORE8, byte 255 = 0x03)
    a.push2(256).push1(0).op(0x52); // base_len = 256
    a.push1(32).push1(32).op(0x52); // exp_len = 32
    a.push2(256).push1(64).op(0x52); // mod_len = 256
    a.push1(0xab).push1(96).op(0x53); // MSTORE8(96, 0xab): full-width 256B base MSB!
    a.push1(0x05).push2(96 + 256 - 32).op(0x52); // base LSB word
    // Initial non-zero 65-bit exponent at [352..384): `(1 << 64) | 3`
    a.push1(1)
        .push1(64)
        .op(0x1b)
        .push1(3)
        .op(0x17)
        .push2(96 + 256)
        .op(0x52);
    // Full-width odd 256-byte modulus at [384..640)
    a.push1(0x07).push2(96 + 256 + 32).op(0x53); // MSTORE8(384, 0x07): full-width 256B mod MSB!
    a.push1(0x03).push2(96 + 256 + 32 + 256 - 32).op(0x52);
    a.push1(0); // counter = 0 on stack
    let loop_pc = a.pc();
    a.op(0x5b); // JUMPDEST
    // If GAS < 600_000 -> exit
    a.push3(600_000).op(0x5a).op(0x10); // LT(GAS, 600_000)
    let exit_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI exit
    // STATICCALL(gas=500_000, addr=0x05, in=0, inLen=640, out=0x800, outLen=32)
    a.push1(32)
        .push2(0x800)
        .push2(96 + 256 + 32 + 256)
        .push1(0)
        .push1(5)
        .push3(500_000)
        .op(0xfa);
    // Accumulate `success` directly into `counter` (only succeeding MODEXP calls increment slot 0!)
    a.op(0x01); // counter += success (1 on success, 0 on failure)
    // Vary 32-byte exponent at [352..384) to `(1 << 64) | (counter + 3)` (stays strictly non-zero
    // AND misses PrecompileCache every iteration, without touching modulus [384..640)!)
    a.op(0x80)
        .push1(3)
        .op(0x01)
        .push1(1)
        .push1(64)
        .op(0x1b)
        .op(0x17)
        .push2(96 + 256)
        .op(0x52);
    a.push1(u8::try_from(loop_pc).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56); // JUMP loop_pc
    let exit_pc = a.pc();
    a.op(0x5b); // JUMPDEST exit
    a.push1(0).op(0x55); // SSTORE(0, counter)
    a.op(0x00); // STOP
    a.code[exit_pos] = u8::try_from(exit_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

/// Heavy `BLAKE2F` + `256 KiB` memory-expansion `MCOPY`/`KECCAK256` bomb.
fn blake_keccak_mem_bomb_code() -> Bytes {
    let mut a = Asm::new();
    // Expand memory to 256 KiB (0x40000) cleanly
    a.push1(0x42).push3(0x3ffe0).op(0x52);
    // Prepare BLAKE2F 2000-round input at mem[0..213] (rounds=2000 in top 4 bytes of word 0, f=1 at byte 212)
    a.push2(2000).push1(224).op(0x1b).push1(0).op(0x52);
    a.push1(1).push1(212).op(0x53); // MSTORE8(212, 1)
    a.push1(0); // counter = 0
    let loop_pc = a.pc();
    a.op(0x5b); // JUMPDEST
    a.push3(200_000).op(0x5a).op(0x10); // LT(GAS, 200_000)
    let exit_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI exit
    // MCOPY(dst=0x10000, src=0x0, size=0x10000) (64 KiB copy!)
    a.push3(0x10000).push1(0).push3(0x10000).op(0x5e);
    // KECCAK256(offset=0x10000, size=0x10000) -> mix into BLAKE2F message
    a.push3(0x10000).push3(0x10000).op(0x20);
    a.push1(68).op(0x52); // MSTORE(68, digest)
    // STATICCALL(gas=10_000, addr=0x09, in=0, inLen=213, out=0x400, outLen=64)
    a.push1(64)
        .push2(0x400)
        .push1(213)
        .push1(0)
        .push1(9)
        .push2(10_000)
        .op(0xfa);
    a.op(0x01); // counter += success (only succeeding BLAKE2F calls increment slot 0!)
    a.push1(u8::try_from(loop_pc).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56);
    let exit_pc = a.pc();
    a.op(0x5b);
    a.push1(0).op(0x55); // SSTORE(0, counter)
    a.op(0x00);
    a.code[exit_pos] = u8::try_from(exit_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

/// Deep recursive `CALL` stack bomb (recursing up to EIP-150's ~500+ frame gas ceiling under
/// Osaka's 16.77M per-tx cap without Rust stack overflow!) + heavy `SSTORE` create/modify/wipe churn!
/// - When `CALLDATALOAD(0) == 0` (outer entry, depth 0):
///   1. Recurses into self passing `depth = 1` -> ... until `GAS < 8000` (so every frame unwinds cleanly!)
///      or `CALL` fails at EVM depth 1024.
///   2. Stores max depth observed at slot 0.
///   3. Churns 150 storage slots (slots 10..160: 0 -> nonzero -> nonzero2 -> 0) exercising EIP-3529 refunds!
fn deep_call_and_sstore_bomb_code() -> Bytes {
    let mut a = Asm::new();
    // depth = CALLDATALOAD(0)
    a.push1(0).op(0x35); // [depth]
    // If GAS < 8000 -> use_depth (leave enough gas to RETURN cleanly under EIP-150 63/64!)
    a.push2(8000).op(0x5a).op(0x10); // LT(GAS, 8000)
    let low_gas_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI use_depth
    // MSTORE(0, depth + 1)
    a.op(0x80).push1(1).op(0x01).push1(0).op(0x52);
    // CALL(gas=GAS, addr=ADDRESS, val=0, in=0, inLen=32, out=32, outLen=32) — EIP-150 forwards 63/64
    a.push1(32)
        .push1(32)
        .push1(32)
        .push1(0)
        .push1(0)
        .op(0x30) // ADDRESS
        .op(0x5a) // GAS (EIP-150 caps at 63/64)
        .op(0xf1); // CALL => [depth, success]
    // If success == 0 -> use_depth; else result = MLOAD(32)
    a.op(0x15); // ISZERO(success)
    let use_depth_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI use_depth
    a.push1(32).op(0x51); // [depth, child_max_depth]
    let merge_pos = a.pc() + 1;
    a.push1(0).op(0x56); // JUMP merge
    let use_depth_pc = a.pc();
    a.op(0x5b).op(0x80); // JUMPDEST; [depth, depth]
    let merge_pc = a.pc();
    a.op(0x5b); // JUMPDEST; stack = [depth, max_depth]
    // If depth == 0 -> outer; else RETURN(max_depth)
    a.op(0x81).op(0x15); // ISZERO(depth)
    let outer_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI outer
    a.push1(0).op(0x52).push1(32).push1(0).op(0xf3); // MSTORE(0, max_depth); RETURN(0, 32)

    // Outer frame (depth == 0): store max_depth at slot 0, then churn 150 storage slots!
    let outer_pc = a.pc();
    a.op(0x5b); // JUMPDEST; stack = [0, max_depth]
    a.push1(0).op(0x55); // SSTORE(0, max_depth); stack = [0]
    a.op(0x50); // POP 0
    // Loop i from 10 to 159: SSTORE(i, i), SSTORE(i, i+1000), SSTORE(i, 0)
    a.push1(10); // [i]
    let sstore_loop_pc = a.pc();
    a.op(0x5b);
    a.push1(160).op(0x81).op(0x10); // LT(i, 160)
    a.op(0x15); // !(i < 160)
    let done_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI done
    a.op(0x80).op(0x81).op(0x55); // SSTORE(i, i)
    a.op(0x80).push2(1000).op(0x01).op(0x81).op(0x55); // SSTORE(i, i + 1000)
    a.push1(0).op(0x81).op(0x55); // SSTORE(i, 0) (EIP-3529 refund!)
    a.push1(1).op(0x01); // i += 1
    a.push1(u8::try_from(sstore_loop_pc).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56);
    let done_pc = a.pc();
    a.op(0x5b); // JUMPDEST done; stack = [160]
    a.push1(10).op(0x90).op(0x03); // SWAP1; SUB(160, 10) = 150 slots churned
    a.push1(1).op(0x55); // SSTORE(1, 150): proves full 150-slot churn loop completed!
    a.op(0x00); // STOP

    a.code[low_gas_pos] = u8::try_from(use_depth_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[use_depth_pos] =
        u8::try_from(use_depth_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[merge_pos] = u8::try_from(merge_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[outer_pos] = u8::try_from(outer_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[done_pos] = u8::try_from(done_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

/// `LOG4` Bloom-saturation bomb: emits 4,000 `LOG4` events (~8.5M gas) with distinct keccak-derived topics!
fn log4_bloom_bomb_code() -> Bytes {
    let mut a = Asm::new();
    a.push2(4000); // counter = 4000 down to 1
    let loop_pc = a.pc();
    a.op(0x5b);
    a.op(0x80).op(0x15); // ISZERO(counter)
    let done_pos = a.pc() + 1;
    a.push1(0).op(0x57);
    // Compute 4 distinct topics from counter via KECCAK256
    a.op(0x80).push1(0).op(0x52); // MSTORE(0, counter)
    a.push1(32).push1(0).op(0x20); // t3 = keccak(counter)
    a.op(0x80).push1(1).op(0x01); // t2 = t3 + 1
    a.op(0x80).push1(1).op(0x01); // t1 = t2 + 1
    a.op(0x80).push1(1).op(0x01); // t0 = t1 + 1
    // LOG4(offset=0, size=32, t0, t1, t2, t3)
    a.push1(32).push1(0).op(0xa4);
    a.push1(1).op(0x90).op(0x03); // counter = counter - 1 (SUB pops a=counter, b=1)
    a.push1(u8::try_from(loop_pc).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56);
    let done_pc = a.pc();
    a.op(0x5b).push2(4000).push1(0).op(0x55).op(0x00); // SSTORE(0, 4000); STOP
    a.code[done_pos] = u8::try_from(done_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

/// `PrecompileCache`-flooding & oversized-input bomb:
/// Calls `SHA256` (512B distinct inputs × 1000), `RIPEMD160` (512B × 500), oversized `5000 B`
/// (`> PRECOMPILE_CACHE_MAX_INPUT_BYTES`) `SHA256` calls (× 400), and `BLS12_G1ADD` (× 500),
/// accumulating `success` across all 2,400 subcalls and storing the real success count at slot 0!
fn precompile_flood_bomb_code() -> Bytes {
    let mut a = Asm::new();
    // Expand memory to 5120 bytes
    a.push1(0xaa).push2(5088).op(0x52);
    a.push1(0); // ok_count = 0 on bottom of stack

    // Helper: `[ok, c, s] -> [ok + s, c]`
    let accum_ok = |a: &mut Asm| {
        a.op(0x90).op(0x91).op(0x01).op(0x90);
    };

    // 1. 1000 distinct 512B SHA256 calls (eligible for PrecompileCache)
    a.push2(1000);
    let sha_loop = a.pc();
    a.op(0x5b);
    a.op(0x80).op(0x15);
    let sha_done = a.pc() + 1;
    a.push1(0).op(0x57);
    a.op(0x80).push1(0).op(0x52); // vary input word 0
    a.push1(32)
        .push2(0x1500)
        .push2(512)
        .push1(0)
        .push1(2)
        .push2(10_000)
        .op(0xfa);
    accum_ok(&mut a);
    a.push1(1).op(0x90).op(0x03); // counter - 1
    a.push1(u8::try_from(sha_loop).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56);
    let sha_done_pc = a.pc();
    a.op(0x5b).op(0x50); // POP 0

    // 2. 500 distinct 512B RIPEMD160 calls
    a.push2(500);
    let rip_loop = a.pc();
    a.op(0x5b);
    a.op(0x80).op(0x15);
    let rip_done = a.pc() + 1;
    a.push1(0).op(0x57);
    a.op(0x80).push1(0).op(0x52);
    a.push1(32)
        .push2(0x1500)
        .push2(512)
        .push1(0)
        .push1(3)
        .push2(10_000)
        .op(0xfa);
    accum_ok(&mut a);
    a.push1(1).op(0x90).op(0x03);
    a.push1(u8::try_from(rip_loop).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56);
    let rip_done_pc = a.pc();
    a.op(0x5b).op(0x50);

    // 3. 400 oversized 5000B (> PRECOMPILE_CACHE_MAX_INPUT_BYTES=4096) SHA256 calls
    a.push2(400);
    let big_loop = a.pc();
    a.op(0x5b);
    a.op(0x80).op(0x15);
    let big_done = a.pc() + 1;
    a.push1(0).op(0x57);
    a.op(0x80).push1(0).op(0x52);
    a.push1(32)
        .push2(0x1500)
        .push2(5000)
        .push1(0)
        .push1(2)
        .push2(20_000)
        .op(0xfa);
    accum_ok(&mut a);
    a.push1(1).op(0x90).op(0x03);
    a.push1(u8::try_from(big_loop).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56);
    let big_done_pc = a.pc();
    a.op(0x5b).op(0x50);

    // 4. 500 BLS12_G1ADD calls on infinity (hits PrecompileCache repeatedly!)
    a.push1(0).push1(0).op(0x52); // clear word 0 -> all zeros [0..256]
    a.push2(500);
    let bls_loop = a.pc();
    a.op(0x5b);
    a.op(0x80).op(0x15);
    let bls_done = a.pc() + 1;
    a.push1(0).op(0x57);
    a.push1(128)
        .push2(0x1500)
        .push2(256)
        .push1(0)
        .push1(0x0b)
        .push2(5000)
        .op(0xfa);
    accum_ok(&mut a);
    a.push1(1).op(0x90).op(0x03);
    a.push1(u8::try_from(bls_loop).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56);
    let bls_done_pc = a.pc();
    a.op(0x5b).op(0x50);

    // Store real accumulated `ok_count` at slot 0!
    a.push1(0).op(0x55).op(0x00); // SSTORE(0, ok_count); STOP

    a.code[sha_done] = u8::try_from(sha_done_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[rip_done] = u8::try_from(rip_done_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[big_done] = u8::try_from(big_done_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[bls_done] = u8::try_from(bls_done_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

#[derive(Debug, PartialEq, Eq)]
struct DosBlockDigest {
    block_hash: H256,
    state_root: H256,
    receipts_root: H256,
    logs_bloom: Bloom,
    gas_used: u64,
    receipts: Vec<Receipt>,
}

/// Hard OS watchdog guard: guarantees process termination via `std::process::abort()` if a
/// synchronous `spawn_blocking`, FCU, or DB call ever hangs past `deadline`, avoiding Tokio's
/// blocking-pool `Drop` wait-forever pitfall.
struct HardWatchdogGuard {
    cancel_tx: Option<mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HardWatchdogGuard {
    fn start(deadline: Duration, label: &'static str) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("p1s3-hard-watchdog".to_string())
            .spawn(move || {
                if matches!(
                    rx.recv_timeout(deadline),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    eprintln!(
                        "FATAL WATCHDOG TIMEOUT: {label} hung past {deadline:?} — aborting process!"
                    );
                    std::process::abort();
                }
            })
            .unwrap_or_else(|e| panic!("spawn watchdog thread: {e}"));
        Self {
            cancel_tx: Some(tx),
            handle: Some(handle),
        }
    }
}

impl Drop for HardWatchdogGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn p1s3_adversarial_36m_gas_bomb_dos_blocks_bounded_and_equiv() {
    // Watchdog is constructed BEFORE the Tokio runtime so its Drop runs AFTER `rt` finishes
    // shutting down — covering both async execution AND blocking-pool teardown against hangs!
    let _watchdog =
        HardWatchdogGuard::start(Duration::from_secs(90), "P1.S3 adversarial DoS suite");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("build tokio runtime for P1.S3: {e}"));
    rt.block_on(run_p1s3_adversarial_dos_blocks());
    drop(rt);
}

async fn run_p1s3_adversarial_dos_blocks() {
    let senders: Vec<TestAccount> = (40u8..=45u8).map(TestAccount::from_seed_byte).collect();
    let eip7702_auths: Vec<TestAccount> = (50u8..=99u8).map(TestAccount::from_seed_byte).collect();

    let mut genesis = build_test_genesis("fixtures/genesis/l1.json", &senders);
    genesis.config.osaka_time = Some(0);
    genesis.config.amsterdam_time = None;
    genesis.gas_limit = 36_000_000;
    let chain_id = genesis.config.chain_id;

    for (addr, code) in [
        (MODEXP_BOMB_ADDR, modexp_bomb_code()),
        (BLAKE_KECCAK_MEM_BOMB_ADDR, blake_keccak_mem_bomb_code()),
        (DEEP_CALL_SSTORE_BOMB_ADDR, deep_call_and_sstore_bomb_code()),
        (LOG4_BLOOM_BOMB_ADDR, log4_bloom_bomb_code()),
        (PRECOMPILE_FLOOD_BOMB_ADDR, precompile_flood_bomb_code()),
        (EIP7702_SSTORE_INC_ADDR, eip7702_sstore_inc_code()),
    ] {
        genesis.alloc.insert(
            addr,
            GenesisAccount {
                code,
                storage: BTreeMap::new(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
    }

    // Build 2 heavy >=36M-gas-limit adversarial Osaka blocks using an isolated reference builder.
    let builder_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("builder tempdir: {e}"));
    let mut builder_store = open_memory_cold_store(builder_dir.path());
    builder_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("builder genesis: {e}"));
    let builder_bc = Arc::new(build_cold_serial_blockchain(builder_store.clone()));
    let genesis_hash = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing genesis hdr"))
        .hash();

    // Block 1: MODEXP bomb (11M gas) + BLAKE2F/KECCAK256/MCOPY 256KiB bomb (11M gas) + deep CALL + SSTORE churn bomb (12M gas)
    let b1_txs = vec![
        senders[0].sign_eip1559(
            chain_id,
            0,
            MODEXP_BOMB_ADDR,
            U256::zero(),
            vec![],
            11_000_000,
        ),
        senders[1].sign_eip1559(
            chain_id,
            0,
            BLAKE_KECCAK_MEM_BOMB_ADDR,
            U256::zero(),
            vec![],
            11_000_000,
        ),
        senders[2].sign_eip1559(
            chain_id,
            0,
            DEEP_CALL_SSTORE_BOMB_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            12_000_000,
        ),
    ];
    let b1_args = make_payload_args(
        genesis_hash,
        1_790_000_012,
        FEE_RECIPIENT,
        H256::repeat_byte(0x61),
        Some(H256::repeat_byte(0x62)),
    );
    let b1_tpl = create_payload(&b1_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("b1 create_payload: {e}"));
    let b1 = {
        let bc = builder_bc.clone();
        tokio::task::spawn_blocking(move || {
            let blk = bc
                .build_payload_with_transactions(b1_tpl, b1_txs)
                .unwrap_or_else(|e| panic!("b1 build_payload: {e}"))
                .payload;
            bc.add_block(blk.clone())
                .unwrap_or_else(|e| panic!("builder add B1: {e}"));
            blk
        })
        .await
        .unwrap_or_else(|e| panic!("b1 build join: {e}"))
    };
    apply_fork_choice_with_deep_reorg(&builder_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("builder FCU B1: {e}"));

    // Block 2: LOG4 Bloom-saturation bomb + 100-tuple EIP-7702 bomb + PrecompileCache flood/oversized bomb
    let mut big_auth_list = Vec::with_capacity(100);
    for (i, acct) in eip7702_auths.iter().enumerate() {
        // First tuple sets delegation; second tuple either revokes, duplicates with bad nonce, or uses wrong chain_id!
        big_auth_list.push(sign_eip7702_authorization(
            acct,
            chain_id,
            EIP7702_SSTORE_INC_ADDR,
            0,
        ));
        if i % 3 == 0 {
            big_auth_list.push(sign_eip7702_authorization(
                acct,
                chain_id,
                Address::zero(),
                1,
            ));
        } else if i % 3 == 1 {
            big_auth_list.push(sign_eip7702_authorization(
                acct,
                chain_id,
                EIP7702_SSTORE_INC_ADDR,
                99, // bad nonce -> skipped!
            ));
        } else {
            big_auth_list.push(sign_eip7702_authorization(
                acct,
                chain_id + 777, // wrong chain_id -> skipped!
                EIP7702_SSTORE_INC_ADDR,
                1,
            ));
        }
    }
    assert_eq!(big_auth_list.len(), 100);

    let b2_txs = vec![
        senders[3].sign_eip1559(
            chain_id,
            0,
            LOG4_BLOOM_BOMB_ADDR,
            U256::zero(),
            vec![],
            12_000_000,
        ),
        sign_eip7702_tx(
            &senders[4],
            chain_id,
            0,
            eip7702_auths[1].address, // delegated (i=1 -> skipped bad-nonce second tuple, stays delegated!)
            U256::zero(),
            vec![],
            10_000_000,
            big_auth_list,
        ),
        senders[5].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_FLOOD_BOMB_ADDR,
            U256::zero(),
            vec![],
            12_000_000,
        ),
    ];
    let b2_args = make_payload_args(
        b1.hash(),
        1_790_000_024,
        FEE_RECIPIENT,
        H256::repeat_byte(0x63),
        Some(H256::repeat_byte(0x64)),
    );
    let b2_tpl = create_payload(&b2_args, &builder_store, Bytes::new())
        .unwrap_or_else(|e| panic!("b2 create_payload: {e}"));
    let b2 = {
        let bc = builder_bc.clone();
        tokio::task::spawn_blocking(move || {
            bc.build_payload_with_transactions(b2_tpl, b2_txs)
                .unwrap_or_else(|e| panic!("b2 build_payload: {e}"))
                .payload
        })
        .await
        .unwrap_or_else(|e| panic!("b2 build join: {e}"))
    };

    // Non-vacuous check that BOTH adversarial blocks genuinely burned heavy Mainnet-scale gas!
    assert!(
        b1.header.gas_limit >= 36_000_000 && b2.header.gas_limit >= 36_000_000,
        "adversarial DoS blocks must have >= 36M gas_limit"
    );
    assert!(
        b1.header.gas_used >= 20_000_000,
        "Block 1 adversarial bomb should consume >= 20M gas, got {}",
        b1.header.gas_used
    );
    assert!(
        b2.header.gas_used >= 14_000_000,
        "Block 2 adversarial bomb should consume >= 14M gas, got {}",
        b2.header.gas_used
    );

    // Execute BOTH adversarial blocks on EthrexDB v6 (optimized pipeline) AND cold sequential in-memory MPT!
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("dos edb tempdir: {e}"));
    let (mut edb_store, _edb_backend) = open_ethrexdb_store(edb_dir.path());
    edb_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("dos edb genesis: {e}"));
    let edb_bc = Arc::new(build_optimized_blockchain(edb_store.clone()));

    let serial_mpt_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("dos serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = open_memory_cold_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("dos serial_mpt genesis: {e}"));
    let serial_mpt_bc = Arc::new(build_cold_serial_blockchain(serial_mpt_store.clone()));

    let mut exec_only_elapsed = Duration::ZERO;
    let mut parent = genesis_hash;
    let mut b1_receipts: Vec<Receipt> = Vec::new();
    let mut b2_receipts: Vec<Receipt> = Vec::new();
    for (idx, blk) in [&b1, &b2].iter().enumerate() {
        let block_num = u64::try_from(idx + 1).unwrap_or(0);
        let import_start = Instant::now();
        {
            let bc = edb_bc.clone();
            let fresh = decode_fresh_block(blk);
            tokio::task::spawn_blocking(move || {
                bc.add_block_pipeline(fresh, None)
                    .unwrap_or_else(|e| panic!("dos edb B{block_num}: {e}"));
            })
            .await
            .unwrap_or_else(|e| panic!("dos edb join B{block_num}: {e}"));
        }
        apply_fork_choice_with_deep_reorg(&edb_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("dos edb FCU B{block_num}: {e}"));
        edb_bc.flat_state_cache().settle();
        assert_eq!(edb_bc.flat_state_cache().tip(), Some(blk.hash()));

        {
            let bc = serial_mpt_bc.clone();
            let fresh = decode_fresh_block(blk);
            tokio::task::spawn_blocking(move || {
                bc.add_block(fresh)
                    .unwrap_or_else(|e| panic!("dos serial_mpt B{block_num}: {e}"));
            })
            .await
            .unwrap_or_else(|e| panic!("dos serial_mpt join B{block_num}: {e}"));
        }
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("dos serial_mpt FCU B{block_num}: {e}"));
        exec_only_elapsed += import_start.elapsed();

        // Explicit EthrexDB v6 durable checkpoint + inline-Merkle root verification!
        edb_store
            .checkpoint_inline_merkle_v2_through(blk.hash())
            .unwrap_or_else(|e| panic!("dos edb checkpoint B{block_num}: {e}"));
        assert_eq!(
            edb_store
                .verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("dos edb verify_inline_merkle_v2 B{block_num}: {e}")),
            Some(blk.header.state_root),
            "DoS block B{block_num}: EthrexDB v6 inline-Merkle root diverged from block state_root!"
        );

        let edb_hdr = edb_store
            .get_block_header(block_num)
            .unwrap_or_else(|e| panic!("edb hdr: {e}"))
            .unwrap_or_else(|| panic!("missing edb hdr"));
        let serial_mpt_hdr = serial_mpt_store
            .get_block_header(block_num)
            .unwrap_or_else(|e| panic!("serial_mpt hdr: {e}"))
            .unwrap_or_else(|| panic!("missing serial_mpt hdr"));
        let edb_digest = DosBlockDigest {
            block_hash: edb_hdr.hash(),
            state_root: edb_hdr.state_root,
            receipts_root: edb_hdr.receipts_root,
            logs_bloom: edb_hdr.logs_bloom,
            gas_used: edb_hdr.gas_used,
            receipts: edb_store
                .get_receipts_for_block(&edb_hdr.hash())
                .await
                .unwrap_or_else(|e| panic!("edb receipts: {e}")),
        };
        let serial_mpt_digest = DosBlockDigest {
            block_hash: serial_mpt_hdr.hash(),
            state_root: serial_mpt_hdr.state_root,
            receipts_root: serial_mpt_hdr.receipts_root,
            logs_bloom: serial_mpt_hdr.logs_bloom,
            gas_used: serial_mpt_hdr.gas_used,
            receipts: serial_mpt_store
                .get_receipts_for_block(&serial_mpt_hdr.hash())
                .await
                .unwrap_or_else(|e| panic!("serial_mpt receipts: {e}")),
        };
        assert_eq!(
            edb_digest, serial_mpt_digest,
            "DoS block B{block_num}: EthrexDB != in-memory MPT consensus divergence!"
        );
        assert_eq!(
            edb_digest.receipts.len(),
            3,
            "DoS block B{block_num}: expected all 3 adversarial bomb txs included"
        );
        assert!(
            edb_digest.receipts.iter().all(|r| r.succeeded),
            "DoS block B{block_num}: every adversarial bomb tx must terminate cleanly without unexpected OOG/revert"
        );
        if block_num == 1 {
            b1_receipts = edb_digest.receipts;
        } else {
            b2_receipts = edb_digest.receipts;
        }

        let (reconstructed, _, _) =
            independently_reconstruct_state_root(&serial_mpt_store, blk.header.state_root);
        assert_eq!(reconstructed, blk.header.state_root);
        parent = blk.hash();
    }
    assert!(
        exec_only_elapsed < Duration::from_secs(60),
        "adversarial >=36M-gas-limit DoS block execution took too long ({exec_only_elapsed:?} >= 60s)"
    );
    assert_ethrexdb_code_slab_attached("p1s3_dos_B2", edb_dir.path(), &edb_store);

    // Per-tx gas proof for B1 (ensures EVERY bomb tx individually burned real heavy gas!):
    let b1_tx0_gas = b1_receipts[0].cumulative_gas_used;
    let b1_tx1_gas = b1_receipts[1].cumulative_gas_used - b1_receipts[0].cumulative_gas_used;
    let b1_tx2_gas = b1_receipts[2].cumulative_gas_used - b1_receipts[1].cumulative_gas_used;
    assert!(
        b1_tx0_gas >= 10_000_000,
        "MODEXP bomb tx 0 must burn >= 10M gas, got {b1_tx0_gas}"
    );
    assert!(
        b1_tx1_gas >= 10_000_000,
        "BLAKE2F+KECCAK+MCOPY bomb tx 1 must burn >= 10M gas, got {b1_tx1_gas}"
    );
    assert!(
        b1_tx2_gas >= 2_500_000,
        "Deep CALL + 150-slot SSTORE churn tx 2 must burn >= 2.5M gas (net of EIP-3529 refund), got {b1_tx2_gas}"
    );

    // Non-vacuous semantic checks proving every bomb actually executed its full workload
    // (read at head block 2 after durable EthrexDB checkpoint; B2 does not touch B1 contracts):
    let modexp_iters = edb_store
        .get_storage_at(2, MODEXP_BOMB_ADDR, H256::zero())
        .unwrap_or_else(|e| panic!("read modexp iters: {e}"))
        .unwrap_or_default();
    assert!(
        modexp_iters >= U256::from(10u64),
        "MODEXP bomb must execute >= 10 succeeding full-width 256B non-zero-exponent iterations, got {modexp_iters}"
    );
    let blake_iters = edb_store
        .get_storage_at(2, BLAKE_KECCAK_MEM_BOMB_ADDR, H256::zero())
        .unwrap_or_else(|e| panic!("read blake iters: {e}"))
        .unwrap_or_default();
    assert!(
        blake_iters >= U256::from(20u64),
        "BLAKE2F+KECCAK+MCOPY bomb must execute >= 20 succeeding heavy iterations, got {blake_iters}"
    );
    let max_call_depth = edb_store
        .get_storage_at(2, DEEP_CALL_SSTORE_BOMB_ADDR, H256::zero())
        .unwrap_or_else(|e| panic!("read max_call_depth: {e}"))
        .unwrap_or_default();
    assert!(
        max_call_depth >= U256::from(400u64),
        "Deep CALL bomb must reach >= 400 nested frames (EIP-150 gas-bounded ceiling under 12M gas) without stack overflow, got {max_call_depth}"
    );
    // Verify the 150-slot SSTORE create/modify/wipe churn loop actually completed and wiped all 150 slots
    // in BOTH EthrexDB and in-memory MPT!
    let edb_churn_done = edb_store
        .get_storage_at(2, DEEP_CALL_SSTORE_BOMB_ADDR, H256::from_low_u64_be(1))
        .unwrap_or_else(|e| panic!("edb read churn_done: {e}"))
        .unwrap_or_default();
    let serial_mpt_churn_done = serial_mpt_store
        .get_storage_at(2, DEEP_CALL_SSTORE_BOMB_ADDR, H256::from_low_u64_be(1))
        .unwrap_or_else(|e| panic!("serial_mpt read churn_done: {e}"))
        .unwrap_or_default();
    assert_eq!(
        (edb_churn_done, serial_mpt_churn_done),
        (U256::from(150u64), U256::from(150u64)),
        "Deep CALL + SSTORE bomb must complete all 150 SSTORE create/modify/wipe churn iterations in both EthrexDB and in-memory MPT"
    );
    for slot_i in 10u64..160u64 {
        let key = H256::from_low_u64_be(slot_i);
        let edb_v = edb_store
            .get_storage_at(2, DEEP_CALL_SSTORE_BOMB_ADDR, key)
            .unwrap_or_else(|e| panic!("edb read churn slot {slot_i}: {e}"))
            .unwrap_or_default();
        let serial_mpt_v = serial_mpt_store
            .get_storage_at(2, DEEP_CALL_SSTORE_BOMB_ADDR, key)
            .unwrap_or_else(|e| panic!("serial_mpt read churn slot {slot_i}: {e}"))
            .unwrap_or_default();
        assert_eq!(
            (edb_v, serial_mpt_v),
            (U256::zero(), U256::zero()),
            "churned slot {slot_i} must be wiped to 0 in both EthrexDB and in-memory MPT"
        );
    }
    // Exact receipt log count proof: 4,000 genuine LOG4 events in B2 tx 0 receipt!
    assert_eq!(
        b2_receipts[0].logs.len(),
        4000,
        "LOG4 bomb tx 0 receipt must contain exactly 4,000 emitted LOG4 logs"
    );
    assert!(
        b2_receipts[0].logs.iter().all(|l| l.topics.len() == 4),
        "every emitted log in LOG4 bomb must carry 4 topics"
    );
    let log4_count = edb_store
        .get_storage_at(2, LOG4_BLOOM_BOMB_ADDR, H256::zero())
        .unwrap_or_else(|e| panic!("read log4_count: {e}"))
        .unwrap_or_default();
    assert_eq!(log4_count, U256::from(4000u64));
    // Bloom filter MUST be heavily populated (> 240 non-zero bytes out of 256!)
    let nonzero_bloom_bytes = b2.header.logs_bloom.0.iter().filter(|&&b| b != 0).count();
    assert!(
        nonzero_bloom_bytes >= 240,
        "4000 LOG4 events must saturate logs_bloom (>= 240 non-zero bytes), got {nonzero_bloom_bytes}"
    );
    // EIP-7702 100-tuple bomb: verify ALL 50 authorities' exact post-state!
    let mut expected_delegation = Vec::with_capacity(23);
    expected_delegation.extend_from_slice(&[0xef, 0x01, 0x00]);
    expected_delegation.extend_from_slice(&EIP7702_SSTORE_INC_ADDR.0);
    let expected_delegation_hash = keccak(&expected_delegation);
    for (i, acct) in eip7702_auths.iter().enumerate() {
        let info = edb_store
            .get_account_info(2, acct.address)
            .await
            .unwrap_or_else(|e| panic!("read 7702 bomb acct[{i}]: {e}"))
            .unwrap_or_else(|| panic!("missing 7702 bomb acct[{i}]"));
        if i % 3 == 0 {
            assert_eq!(
                (info.nonce, info.code_hash),
                (2, *EMPTY_KECCAK_HASH),
                "7702 bomb acct[{i}] (delegated then revoked) must have nonce=2 and empty code_hash"
            );
        } else {
            assert_eq!(
                (info.nonce, info.code_hash),
                (1, expected_delegation_hash),
                "7702 bomb acct[{i}] (delegated, 2nd tuple skipped) must have nonce=1 and delegation code_hash"
            );
        }
    }
    assert_eq!(
        edb_store
            .get_storage_at(2, eip7702_auths[1].address, H256::zero())
            .unwrap_or_else(|e| panic!("read 7702 bomb slot 0: {e}")),
        Some(U256::one())
    );
    // Precompile flood bomb genuinely succeeded on all 2,400 subcalls!
    assert_eq!(
        edb_store
            .get_storage_at(2, PRECOMPILE_FLOOD_BOMB_ADDR, H256::zero())
            .unwrap_or_else(|e| panic!("read flood bomb count: {e}")),
        Some(U256::from(2400u64))
    );
}
